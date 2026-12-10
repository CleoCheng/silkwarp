//! Non-blocking encrypted UDP drag-and-drop file sender state machine for `sw-client`.
//!
//! Engineered so video rendering and `<1ms` mouse/keyboard input are NEVER stalled:
//! - Serial `VecDeque<PathBuf>` queue rejects directories & files `> MAX_FILE_TRANSFER_BYTES (512 MiB)`.
//! - SHA-256 is computed incrementally on a background `std::thread` (64 KiB read buffer);
//!   the main Win32/D3D11 loop polls the `mpsc::Receiver` non-blockingly.
//! - Chunks are streamed directly from disk via `Seek + Read` (`FILE_CHUNK_SIZE = 1024 B`)
//!   without ever loading a 512 MiB file into RAM.
//! - Small sliding window (`WINDOW_CHUNKS = 32`), max 6 chunks/tick, and route-aware byte token
//!   bucket (`~6 MB/s` LAN, `~1.5 MB/s` P2P/Relay, auto-throttled to `~300 KB/s` when video is
//!   recovering a keyframe or `< 2.5 Mbps`).

use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};
use sw_proto::file_transfer::{
    sanitize_file_name, FileTransferPacket, FileTransferStatus, FILE_CHUNK_SIZE,
    MAX_FILE_TRANSFER_BYTES,
};
use sw_transport::RouteMode;

const WINDOW_CHUNKS: u32 = 32;
const MAX_CHUNKS_PER_TICK: usize = 6;
const OFFER_RETRY_INTERVAL: Duration = Duration::from_millis(500);
const MAX_OFFER_RETRIES: u8 = 6;
const MAX_CONSECUTIVE_TIMEOUTS: u8 = 15;
const PROGRESS_TOAST_INTERVAL: Duration = Duration::from_millis(600);

/// Result of a single non-blocking step of `FileSender`.
#[derive(Debug, Default)]
pub struct FileSenderStep {
    pub packets: Vec<FileTransferPacket>,
    pub toast: Option<String>,
}

struct HashingState {
    transfer_id: u32,
    path: PathBuf,
    file_name: String,
    total_size: u64,
    chunk_size: u16,
    total_chunks: u32,
    cancel_flag: Arc<AtomicBool>,
    rx: Receiver<Result<[u8; 32], String>>,
}

impl Drop for HashingState {
    fn drop(&mut self) {
        self.cancel_flag.store(true, Ordering::Relaxed);
    }
}

struct OfferingState {
    transfer_id: u32,
    file: File,
    file_name: String,
    total_size: u64,
    chunk_size: u16,
    total_chunks: u32,
    sha256: [u8; 32],
    retries_sent: u8,
    last_offer_at: Instant,
}

struct SendingState {
    transfer_id: u32,
    file: File,
    file_name: String,
    total_size: u64,
    chunk_size: u16,
    total_chunks: u32,
    acked_chunk: u32,
    next_send_chunk: u32,
    last_progress_at: Instant,
    last_fast_retransmit_at: Option<Instant>,
    last_toast_at: Instant,
    consecutive_timeouts: u8,
    token_bytes: f64,
    last_token_refill: Instant,
}

enum SenderState {
    Idle,
    Hashing(HashingState),
    Offering(OfferingState),
    Sending(SendingState),
}

pub struct FileSender {
    queue: VecDeque<PathBuf>,
    state: SenderState,
    next_transfer_id: u32,
}

impl Default for FileSender {
    fn default() -> Self {
        Self::new()
    }
}

impl FileSender {
    pub fn new() -> Self {
        Self {
            queue: VecDeque::new(),
            state: SenderState::Idle,
            next_transfer_id: 1,
        }
    }

    pub fn is_active_or_queued(&self) -> bool {
        !matches!(self.state, SenderState::Idle) || !self.queue.is_empty()
    }

    /// Computes route-aware file transfer pacing rate in bytes/sec.
    pub fn pacing_rate_bps(route_mode: RouteMode, video_congested: bool) -> f64 {
        if video_congested {
            300_000.0
        } else {
            match route_mode {
                RouteMode::DirectLan => 6_000_000.0,
                RouteMode::PublicP2P | RouteMode::PublicRelay => 1_500_000.0,
            }
        }
    }

    pub fn enqueue_files(&mut self, paths: Vec<PathBuf>) -> FileSenderStep {
        let mut step = FileSenderStep::default();
        let mut accepted_count = 0usize;
        let mut last_error_toast: Option<String> = None;

        for path in paths {
            let display_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("未知文件")
                .to_string();
            let meta = match std::fs::metadata(&path) {
                Ok(m) => m,
                Err(_) => {
                    last_error_toast = Some(format!("⚠ 无法读取文件：{display_name}"));
                    continue;
                }
            };
            if meta.is_dir() {
                last_error_toast = Some(format!("⚠ 暂不支持拖拽文件夹：{display_name}"));
                continue;
            }
            if meta.len() > MAX_FILE_TRANSFER_BYTES {
                last_error_toast = Some(format!("⚠ 文件超过 512 MB 上限：{display_name}"));
                continue;
            }
            if sanitize_file_name(&display_name).is_none() {
                last_error_toast = Some(format!("⚠ 文件名无效，已跳过：{display_name}"));
                continue;
            }
            if File::open(&path).is_err() {
                last_error_toast = Some(format!("⚠ 无法打开文件：{display_name}"));
                continue;
            }
            self.queue.push_back(path);
            accepted_count += 1;
        }

        if matches!(self.state, SenderState::Idle) {
            let started = self.kick_next_file();
            step.packets.extend(started.packets);
            step.toast = started.toast.or(last_error_toast);
        } else if accepted_count > 0 {
            step.toast = Some(format!("📤 已加入传输队列（共 {} 个待传）", self.queue.len()));
        } else {
            step.toast = last_error_toast;
        }
        step
    }

    pub fn on_packet(
        &mut self,
        pkt: FileTransferPacket,
        now: Instant,
        rtt_ms: u32,
    ) -> FileSenderStep {
        let mut step = FileSenderStep::default();
        let FileTransferPacket::Ack {
            transfer_id,
            next_expected_chunk,
            status,
        } = pkt
        else {
            return step;
        };

        let mut finish_toast: Option<String> = None;
        let mut advance_to_sending: Option<SendingState> = None;

        match &mut self.state {
            SenderState::Offering(off) if off.transfer_id == transfer_id => match status {
                FileTransferStatus::Complete => {
                    finish_toast = Some(format!("✓ 已传至远端桌面：{}", off.file_name));
                }
                FileTransferStatus::Accept | FileTransferStatus::Progress => {
                    let acked = next_expected_chunk.min(off.total_chunks);
                    let file_res = off.file.try_clone();
                    match file_res {
                        Ok(file) => {
                            let init_burst = f64::from(off.chunk_size) * (MAX_CHUNKS_PER_TICK as f64);
                            advance_to_sending = Some(SendingState {
                                transfer_id: off.transfer_id,
                                file,
                                file_name: off.file_name.clone(),
                                total_size: off.total_size,
                                chunk_size: off.chunk_size,
                                total_chunks: off.total_chunks,
                                acked_chunk: acked,
                                next_send_chunk: acked,
                                last_progress_at: now,
                                last_fast_retransmit_at: None,
                                last_toast_at: now,
                                consecutive_timeouts: 0,
                                token_bytes: init_burst,
                                last_token_refill: now,
                            });
                        }
                        Err(_) => {
                            step.packets.push(FileTransferPacket::Cancel { transfer_id });
                            finish_toast = Some(format!("⚠ 读取文件失败：{}", off.file_name));
                        }
                    }
                }
                FileTransferStatus::RejectTooLarge => {
                    finish_toast = Some(format!("⚠ 远端拒绝（超限）：{}", off.file_name));
                }
                FileTransferStatus::RejectHashMismatch => {
                    finish_toast = Some(format!("⚠ 远端校验失败：{}", off.file_name));
                }
                FileTransferStatus::RejectIoError => {
                    finish_toast = Some(format!("⚠ 远端写入桌面失败：{}", off.file_name));
                }
                FileTransferStatus::Cancelled => {
                    finish_toast = Some(format!("已取消传输：{}", off.file_name));
                }
            },
            SenderState::Sending(st) if st.transfer_id == transfer_id => match status {
                FileTransferStatus::Complete => {
                    finish_toast = Some(format!("✓ 已传至远端桌面：{}", st.file_name));
                }
                FileTransferStatus::Accept | FileTransferStatus::Progress => {
                    let acked = next_expected_chunk.min(st.total_chunks);
                    if acked > st.acked_chunk {
                        st.acked_chunk = acked;
                        if st.next_send_chunk < st.acked_chunk {
                            st.next_send_chunk = st.acked_chunk;
                        }
                        st.consecutive_timeouts = 0;
                        st.last_progress_at = now;
                        if st.total_chunks > 0
                            && now.saturating_duration_since(st.last_toast_at)
                                >= PROGRESS_TOAST_INTERVAL
                        {
                            let pct = ((u64::from(st.acked_chunk) * 100)
                                / u64::from(st.total_chunks))
                            .min(99);
                            step.toast = Some(format!("📤 传输中 {} · {}%", st.file_name, pct));
                            st.last_toast_at = now;
                        }
                    } else if acked == st.acked_chunk && st.next_send_chunk > st.acked_chunk {
                        let min_gap = Duration::from_millis(u64::from(rtt_ms.max(80)));
                        if st
                            .last_fast_retransmit_at
                            .is_none_or(|t| now.saturating_duration_since(t) >= min_gap)
                        {
                            st.next_send_chunk = st.acked_chunk;
                            st.last_fast_retransmit_at = Some(now);
                        }
                    }
                }
                FileTransferStatus::RejectTooLarge => {
                    finish_toast = Some(format!("⚠ 远端拒绝（超限）：{}", st.file_name));
                }
                FileTransferStatus::RejectHashMismatch => {
                    finish_toast = Some(format!("⚠ 文件校验失败（SHA-256 不一致）：{}", st.file_name));
                }
                FileTransferStatus::RejectIoError => {
                    finish_toast = Some(format!("⚠ 远端写入桌面失败：{}", st.file_name));
                }
                FileTransferStatus::Cancelled => {
                    finish_toast = Some(format!("已取消传输：{}", st.file_name));
                }
            },
            _ => {}
        }

        if let Some(sending) = advance_to_sending {
            self.state = SenderState::Sending(sending);
            return step;
        }
        if let Some(msg) = finish_toast {
            self.state = SenderState::Idle;
            let next = self.kick_next_file();
            step.packets.extend(next.packets);
            // Keep completion/error message prominent over the next file's "preparing" toast.
            step.toast = Some(msg);
        }
        step
    }

    pub fn poll_outbound(
        &mut self,
        now: Instant,
        route_mode: RouteMode,
        rtt_ms: u32,
        video_congested: bool,
    ) -> FileSenderStep {
        let mut step = FileSenderStep::default();

        if matches!(self.state, SenderState::Idle) {
            return self.kick_next_file();
        }

        // 1. Poll background SHA-256 completion (non-blocking).
        let hash_transition = if let SenderState::Hashing(h) = &self.state {
            match h.rx.try_recv() {
                Ok(Ok(sha256)) => Some(Ok(sha256)),
                Ok(Err(e)) => Some(Err(e)),
                Err(TryRecvError::Disconnected) => Some(Err("hash thread disconnected".into())),
                Err(TryRecvError::Empty) => None,
            }
        } else {
            None
        };
        if let Some(res) = hash_transition {
            let SenderState::Hashing(mut h) = std::mem::replace(&mut self.state, SenderState::Idle)
            else {
                unreachable!();
            };
            match res.and_then(|sha256| {
                File::open(&h.path)
                    .map(|f| (f, sha256))
                    .map_err(|e| e.to_string())
            }) {
                Ok((file, sha256)) => {
                    let file_name = std::mem::take(&mut h.file_name);
                    let offer = FileTransferPacket::Offer {
                        transfer_id: h.transfer_id,
                        total_size: h.total_size,
                        chunk_size: h.chunk_size,
                        total_chunks: h.total_chunks,
                        sha256,
                        file_name: file_name.clone(),
                    };
                    step.packets.push(offer);
                    self.state = SenderState::Offering(OfferingState {
                        transfer_id: h.transfer_id,
                        file,
                        file_name,
                        total_size: h.total_size,
                        chunk_size: h.chunk_size,
                        total_chunks: h.total_chunks,
                        sha256,
                        retries_sent: 1,
                        last_offer_at: now,
                    });
                }
                Err(_) => {
                    step.toast = Some(format!("⚠ 读取文件失败：{}", h.file_name));
                    let next = self.kick_next_file();
                    step.packets.extend(next.packets);
                }
            }
            return step;
        }

        // 2. Retry Offer if awaiting Accept/Complete.
        let mut offer_failed: Option<(u32, String)> = None;
        if let SenderState::Offering(off) = &mut self.state {
            if now.saturating_duration_since(off.last_offer_at) >= OFFER_RETRY_INTERVAL {
                if off.retries_sent >= MAX_OFFER_RETRIES {
                    offer_failed = Some((off.transfer_id, off.file_name.clone()));
                } else {
                    off.retries_sent += 1;
                    off.last_offer_at = now;
                    step.packets.push(FileTransferPacket::Offer {
                        transfer_id: off.transfer_id,
                        total_size: off.total_size,
                        chunk_size: off.chunk_size,
                        total_chunks: off.total_chunks,
                        sha256: off.sha256,
                        file_name: off.file_name.clone(),
                    });
                }
            }
        }
        if let Some((tid, name)) = offer_failed {
            self.state = SenderState::Idle;
            step.packets.push(FileTransferPacket::Cancel { transfer_id: tid });
            step.toast = Some(format!("⚠ 文件传输握手超时：{name}"));
            let next = self.kick_next_file();
            step.packets.extend(next.packets);
            return step;
        }

        // 3. Sliding-window paced chunk transmission (non-blocking, bounded to MAX_CHUNKS_PER_TICK).
        let mut send_abort: Option<(u32, String)> = None;
        if let SenderState::Sending(st) = &mut self.state {
            let dt = now
                .saturating_duration_since(st.last_token_refill)
                .as_secs_f64();
            st.last_token_refill = now;
            let rate_bps = Self::pacing_rate_bps(route_mode, video_congested);
            let max_burst = f64::from(st.chunk_size) * (MAX_CHUNKS_PER_TICK as f64) * 2.0;
            st.token_bytes = (st.token_bytes + dt * rate_bps).min(max_burst);

            let rto = Duration::from_millis(u64::from(rtt_ms.clamp(120, 600)) * 2);
            let in_flight = st.next_send_chunk > st.acked_chunk
                || (st.total_chunks > 0 && st.next_send_chunk >= st.total_chunks);
            if in_flight && now.saturating_duration_since(st.last_progress_at) >= rto {
                st.consecutive_timeouts = st.consecutive_timeouts.saturating_add(1);
                if st.consecutive_timeouts >= MAX_CONSECUTIVE_TIMEOUTS {
                    send_abort = Some((
                        st.transfer_id,
                        format!("⚠ 文件传输超时中断：{}", st.file_name),
                    ));
                } else {
                    st.last_progress_at = now;
                    if st.acked_chunk < st.total_chunks {
                        st.next_send_chunk = st.acked_chunk;
                    } else if st.total_chunks > 0 {
                        // Re-send final chunk to re-trigger cached Complete Ack if lost on UDP.
                        st.next_send_chunk = st.total_chunks - 1;
                    }
                }
            }

            if send_abort.is_none() {
                let win_end = st
                    .acked_chunk
                    .saturating_add(WINDOW_CHUNKS)
                    .min(st.total_chunks);
                let mut sent_this_tick = 0usize;
                while sent_this_tick < MAX_CHUNKS_PER_TICK && st.next_send_chunk < win_end {
                    let idx = st.next_send_chunk;
                    let offset = u64::from(idx) * u64::from(st.chunk_size);
                    if offset >= st.total_size {
                        break;
                    }
                    let chunk_len = ((st.total_size - offset).min(u64::from(st.chunk_size))) as usize;
                    if st.token_bytes < (chunk_len as f64) {
                        break;
                    }
                    let mut buf = vec![0u8; chunk_len];
                    if st.file.seek(SeekFrom::Start(offset)).is_err()
                        || st.file.read_exact(&mut buf).is_err()
                    {
                        send_abort = Some((
                            st.transfer_id,
                            format!("⚠ 本地文件读取失败：{}", st.file_name),
                        ));
                        break;
                    }
                    st.token_bytes -= chunk_len as f64;
                    if idx == st.acked_chunk {
                        st.last_progress_at = now;
                    }
                    st.next_send_chunk = st.next_send_chunk.saturating_add(1);
                    sent_this_tick += 1;
                    step.packets.push(FileTransferPacket::Chunk {
                        transfer_id: st.transfer_id,
                        chunk_idx: idx,
                        data: buf,
                    });
                }
            }
        }

        if let Some((tid, msg)) = send_abort {
            self.state = SenderState::Idle;
            step.packets.push(FileTransferPacket::Cancel { transfer_id: tid });
            step.toast = Some(msg);
            let next = self.kick_next_file();
            step.packets.extend(next.packets);
        }

        step
    }

    /// Cancels any active transfer and clears queued files (called before disconnect / reconnect).
    pub fn cancel_all(&mut self) -> Option<FileTransferPacket> {
        self.queue.clear();
        let active_id = match &self.state {
            SenderState::Idle => None,
            SenderState::Hashing(h) => {
                h.cancel_flag.store(true, Ordering::Relaxed);
                Some(h.transfer_id)
            }
            SenderState::Offering(o) => Some(o.transfer_id),
            SenderState::Sending(s) => Some(s.transfer_id),
        };
        self.state = SenderState::Idle;
        active_id.map(|transfer_id| FileTransferPacket::Cancel { transfer_id })
    }

    fn alloc_transfer_id(&mut self) -> u32 {
        let id = self.next_transfer_id;
        self.next_transfer_id = self.next_transfer_id.wrapping_add(1).max(1);
        id
    }

    fn kick_next_file(&mut self) -> FileSenderStep {
        let mut step = FileSenderStep::default();
        while let Some(path) = self.queue.pop_front() {
            let raw_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file")
                .to_string();
            let Ok(meta) = std::fs::metadata(&path) else {
                step.toast = Some(format!("⚠ 文件已不存在：{raw_name}"));
                continue;
            };
            if meta.is_dir() || meta.len() > MAX_FILE_TRANSFER_BYTES {
                continue;
            }
            let Some(file_name) = sanitize_file_name(&raw_name) else {
                continue;
            };
            let total_size = meta.len();
            let chunk_size = FILE_CHUNK_SIZE;
            let total_chunks = if total_size == 0 {
                0
            } else {
                total_size.div_ceil(u64::from(chunk_size)) as u32
            };
            let transfer_id = self.alloc_transfer_id();
            let cancel_flag = Arc::new(AtomicBool::new(false));
            let thread_cancel = Arc::clone(&cancel_flag);
            let (tx, rx) = mpsc::channel();
            let hash_path = path.clone();
            std::thread::spawn(move || {
                let res = compute_file_sha256(&hash_path, &thread_cancel).map_err(|e| e.to_string());
                let _ = tx.send(res);
            });
            step.toast = Some(format!("📤 准备传输：{file_name}"));
            self.state = SenderState::Hashing(HashingState {
                transfer_id,
                path,
                file_name,
                total_size,
                chunk_size,
                total_chunks,
                cancel_flag,
                rx,
            });
            break;
        }
        step
    }
}

fn compute_file_sha256(path: &Path, cancel_flag: &AtomicBool) -> std::io::Result<[u8; 32]> {
    if cancel_flag.load(Ordering::Relaxed) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "file hashing cancelled",
        ));
    }
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if cancel_flag.load(Ordering::Relaxed) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "file hashing cancelled",
            ));
        }
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::AtomicU64;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(tag: &str) -> Self {
            let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "silkwarp_ft_tx_{}_{}_{}",
                tag,
                std::process::id(),
                id
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn wait_for_offer(sender: &mut FileSender) -> FileTransferPacket {
        for _ in 0..100 {
            let step = sender.poll_outbound(Instant::now(), RouteMode::DirectLan, 10, false);
            if let Some(pkt) = step.packets.into_iter().next() {
                return pkt;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("expected Offer after background SHA-256");
    }

    #[test]
    fn sender_rejects_directories_and_missing_files() {
        let td = TempDirGuard::new("reject");
        let sub = td.0.join("folder");
        fs::create_dir_all(&sub).unwrap();
        let mut sender = FileSender::new();
        let step = sender.enqueue_files(vec![sub, td.0.join("missing.bin")]);
        assert!(!sender.is_active_or_queued());
        assert!(step.packets.is_empty());
        assert!(step.toast.is_some());
    }

    #[test]
    fn sender_streams_chunks_respects_tick_cap_retransmits_on_dup_ack_and_completes() {
        let td = TempDirGuard::new("stream");
        let file_path = td.0.join("sample.bin");
        let payload: Vec<u8> = (0..10_000u32).map(|i| ((i * 17) & 0xFF) as u8).collect();
        fs::write(&file_path, &payload).unwrap();

        let mut sender = FileSender::new();
        let enq = sender.enqueue_files(vec![file_path]);
        assert!(sender.is_active_or_queued());
        assert!(enq.toast.as_deref().unwrap_or("").contains("sample.bin"));

        let offer = wait_for_offer(&mut sender);
        let (tid, total_chunks) = match offer {
            FileTransferPacket::Offer {
                transfer_id,
                total_size,
                total_chunks,
                ..
            } => {
                assert_eq!(total_size, payload.len() as u64);
                assert_eq!(total_chunks, 10);
                (transfer_id, total_chunks)
            }
            other => panic!("expected Offer, got {other:?}"),
        };

        let t0 = Instant::now();
        let _ = sender.on_packet(
            FileTransferPacket::Ack {
                transfer_id: tid,
                next_expected_chunk: 0,
                status: FileTransferStatus::Accept,
            },
            t0,
            20,
        );

        // First tick must cap burst at MAX_CHUNKS_PER_TICK (6 chunks) so video/input never stalls.
        let s1 = sender.poll_outbound(t0 + Duration::from_millis(5), RouteMode::DirectLan, 20, false);
        assert_eq!(s1.packets.len(), MAX_CHUNKS_PER_TICK);
        assert!(matches!(
            s1.packets[0],
            FileTransferPacket::Chunk { chunk_idx: 0, .. }
        ));

        // Simulate chunk 2 lost -> receiver sends cumulative Ack(2) twice; second triggers rollback to 2.
        let _ = sender.on_packet(
            FileTransferPacket::Ack {
                transfer_id: tid,
                next_expected_chunk: 2,
                status: FileTransferStatus::Progress,
            },
            t0 + Duration::from_millis(20),
            20,
        );
        let _ = sender.on_packet(
            FileTransferPacket::Ack {
                transfer_id: tid,
                next_expected_chunk: 2,
                status: FileTransferStatus::Progress,
            },
            t0 + Duration::from_millis(120),
            20,
        );
        let s2 = sender.poll_outbound(t0 + Duration::from_millis(130), RouteMode::DirectLan, 20, false);
        assert!(matches!(
            s2.packets.first(),
            Some(FileTransferPacket::Chunk { chunk_idx: 2, .. })
        ));

        // Receiver confirms Complete -> sender returns success toast and becomes idle.
        let done = sender.on_packet(
            FileTransferPacket::Ack {
                transfer_id: tid,
                next_expected_chunk: total_chunks,
                status: FileTransferStatus::Complete,
            },
            t0 + Duration::from_millis(200),
            20,
        );
        assert!(done.toast.as_deref().unwrap_or("").contains("✓"));
        assert!(!sender.is_active_or_queued());
    }

    #[test]
    fn sender_handles_zero_byte_file_serial_queue_and_cancel() {
        let td = TempDirGuard::new("queue");
        let f1 = td.0.join("empty.txt");
        let f2 = td.0.join("second.txt");
        fs::write(&f1, b"").unwrap();
        fs::write(&f2, b"second payload").unwrap();

        let mut sender = FileSender::new();
        let _ = sender.enqueue_files(vec![f1, f2]);
        let offer1 = wait_for_offer(&mut sender);
        let tid1 = match offer1 {
            FileTransferPacket::Offer {
                transfer_id,
                total_size,
                total_chunks,
                ..
            } => {
                assert_eq!(total_size, 0);
                assert_eq!(total_chunks, 0);
                transfer_id
            }
            other => panic!("expected Offer, got {other:?}"),
        };

        // Receiver completes empty file directly; sender should automatically kick off second.txt!
        let _ = sender.on_packet(
            FileTransferPacket::Ack {
                transfer_id: tid1,
                next_expected_chunk: 0,
                status: FileTransferStatus::Complete,
            },
            Instant::now(),
            10,
        );
        assert!(sender.is_active_or_queued());
        let offer2 = wait_for_offer(&mut sender);
        let tid2 = match offer2 {
            FileTransferPacket::Offer {
                transfer_id,
                file_name,
                ..
            } => {
                assert_eq!(file_name, "second.txt");
                transfer_id
            }
            other => panic!("expected second Offer, got {other:?}"),
        };

        // Cancel cleans queue and emits Cancel packet.
        assert_eq!(
            sender.cancel_all(),
            Some(FileTransferPacket::Cancel { transfer_id: tid2 })
        );
        assert!(!sender.is_active_or_queued());
    }

    #[test]
    fn sender_throttles_pacing_rate_under_video_congestion() {
        assert_eq!(
            FileSender::pacing_rate_bps(RouteMode::DirectLan, false),
            6_000_000.0
        );
        assert_eq!(
            FileSender::pacing_rate_bps(RouteMode::PublicRelay, false),
            1_500_000.0
        );
        assert_eq!(
            FileSender::pacing_rate_bps(RouteMode::DirectLan, true),
            300_000.0
        );
    }

    #[test]
    fn hashing_respects_cancel_flag_and_cancel_all_sets_it() {
        let td = TempDirGuard::new("hash_cancel");
        let file_path = td.0.join("large.bin");
        fs::write(&file_path, vec![0x5Au8; 256 * 1024]).unwrap();

        // Direct cancellation check before/during read aborts immediately with Interrupted.
        let cancelled = AtomicBool::new(true);
        let err = compute_file_sha256(&file_path, &cancelled)
            .expect_err("cancelled SHA-256 computation must abort");
        assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);

        // cancel_all() while in Hashing state must flip the shared AtomicBool flag and return Cancel.
        let mut sender = FileSender::new();
        let _ = sender.enqueue_files(vec![file_path]);
        let shared_flag = match &sender.state {
            SenderState::Hashing(h) => Arc::clone(&h.cancel_flag),
            _ => panic!("expected FileSender to enter Hashing state"),
        };
        assert!(!shared_flag.load(Ordering::Relaxed));
        let cancel_pkt = sender.cancel_all();
        assert!(matches!(cancel_pkt, Some(FileTransferPacket::Cancel { .. })));
        assert!(shared_flag.load(Ordering::Relaxed));
        assert!(!sender.is_active_or_queued());
    }
}
