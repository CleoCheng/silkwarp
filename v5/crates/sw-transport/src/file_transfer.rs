//! Shared bidirectional encrypted file transfer engine (`FileSender` + `FileReceiver`).
//!
//! Pure cross-platform Rust shared by both `sw-client` and `sw-host`:
//! - Full-duplex namespace isolation via `TransferDirection` (`TRANSFER_ID_HOST_BIT = 0x8000_0000`).
//! - Seamless support for BOTH regular files and folders (folders are packed into `<Folder>.zip`
//!   on a background thread using the pure-Rust Store-mode ZIP32 packer, with RAII `.swzip.tmp`
//!   cleanup and strict drop ordering `file` before `_temp_zip` for Windows compatibility).
//! - Non-blocking sliding-window sender (`WINDOW_CHUNKS = 32`, max 6 chunks/tick, route-aware
//!   token bucket that yields to video under congestion).
//! - Dynamic target-directory resolver on `FileReceiver` (supports `SYSTEM`-mode real active
//!   user Desktop resolution on `sw-host` and `Downloads\SilkWarp` on `sw-client`), 64-chunk
//!   bounded reorder buffer, incremental SHA-256 verification, non-overwriting atomic rename,
//!   30s idle timeout, and RAII `.swpart` cleanup.

use crate::zip_packer::{
    is_symlink_or_reparse, pack_directory_to_zip, TempZipGuard, ZipPackError, ZipPackLimits,
};
use crate::RouteMode;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};
use sw_proto::file_transfer::{
    sanitize_file_name, FileTransferPacket, FileTransferStatus, TransferDirection, FILE_CHUNK_SIZE,
    MAX_FILE_TRANSFER_BYTES, TRANSFER_ID_HOST_BIT,
};

const WINDOW_CHUNKS: u32 = 32;
const MAX_CHUNKS_PER_TICK: usize = 6;
const OFFER_RETRY_INTERVAL: Duration = Duration::from_millis(500);
const MAX_OFFER_RETRIES: u8 = 6;
const MAX_CONSECUTIVE_TIMEOUTS: u8 = 15;
const PROGRESS_TOAST_INTERVAL: Duration = Duration::from_millis(600);

const MAX_REORDER_CHUNKS: usize = 64;
const ACK_EVERY_CHUNKS: u32 = 8;
const ACK_MAX_INTERVAL: Duration = Duration::from_millis(80);
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const COMPLETED_CACHE_TTL: Duration = Duration::from_secs(10);

/// Computes a non-overwriting destination path inside `dir` (`foo.pdf` -> `foo (1).pdf`).
pub fn unique_destination_path(dir: &Path, file_name: &str) -> PathBuf {
    let direct = dir.join(file_name);
    if !direct.exists() {
        return direct;
    }
    let path = Path::new(file_name);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(file_name);
    let ext = path.extension().and_then(|e| e.to_str());
    for n in 1u32..=10_000 {
        let candidate_name = match ext {
            Some(e) if !e.is_empty() => format!("{stem} ({n}).{e}"),
            _ => format!("{stem} ({n})"),
        };
        let candidate = dir.join(candidate_name);
        if !candidate.exists() {
            return candidate;
        }
    }
    let fallback_ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    match ext {
        Some(e) if !e.is_empty() => dir.join(format!("{stem} ({fallback_ts}).{e}")),
        _ => dir.join(format!("{stem} ({fallback_ts})")),
    }
}

/// Live progress snapshot exposed to HUD toolbar rendering (both outbound upload & inbound download).
#[derive(Debug, Clone, PartialEq)]
pub struct FileTransferProgressSnapshot {
    pub transfer_id: u32,
    pub file_name: String,
    /// `true` = upload (Client -> Host), `false` = download (Host -> Client).
    pub is_upload: bool,
    pub bytes_done: u64,
    pub total_bytes: u64,
    /// `0..=100`
    pub progress_pct: u8,
    /// Live average throughput in MB/s (`>= 0.0`).
    pub speed_mbps: f64,
    pub preparing: bool,
}

/// Result of a single non-blocking step of `FileSender`.
#[derive(Debug, Default)]
pub struct FileSenderStep {
    pub packets: Vec<FileTransferPacket>,
    pub toast: Option<String>,
}

struct PreparedTransfer {
    open_path: PathBuf,
    file_name: String,
    total_size: u64,
    chunk_size: u16,
    total_chunks: u32,
    sha256: [u8; 32],
    temp_zip: Option<Arc<TempZipGuard>>,
}

enum PrepareError {
    TooLarge(String),
    Other(String),
}

struct PreparingState {
    transfer_id: u32,
    display_name: String,
    cancel_flag: Arc<AtomicBool>,
    rx: Receiver<Result<PreparedTransfer, PrepareError>>,
}

impl Drop for PreparingState {
    fn drop(&mut self) {
        self.cancel_flag.store(true, Ordering::Relaxed);
    }
}

struct OfferingState {
    transfer_id: u32,
    /// CRITICAL Windows drop order: `file` MUST be declared before `_temp_zip` so the OS file
    /// handle closes before `TempZipGuard::drop` unlinks `.swzip.tmp`!
    file: File,
    _temp_zip: Option<Arc<TempZipGuard>>,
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
    /// CRITICAL Windows drop order: `file` MUST be declared before `_temp_zip`!
    file: File,
    _temp_zip: Option<Arc<TempZipGuard>>,
    file_name: String,
    total_size: u64,
    chunk_size: u16,
    total_chunks: u32,
    acked_chunk: u32,
    next_send_chunk: u32,
    started_at: Instant,
    last_progress_at: Instant,
    last_fast_retransmit_at: Option<Instant>,
    last_toast_at: Instant,
    consecutive_timeouts: u8,
    token_bytes: f64,
    last_token_refill: Instant,
}

enum SenderState {
    Idle,
    Preparing(PreparingState),
    Offering(OfferingState),
    Sending(SendingState),
}

pub struct FileSender {
    direction: TransferDirection,
    peer_label: &'static str,
    queue: VecDeque<PathBuf>,
    state: SenderState,
    next_seq: u32,
}

impl FileSender {
    pub fn new(direction: TransferDirection, peer_label: &'static str) -> Self {
        Self {
            direction,
            peer_label,
            queue: VecDeque::new(),
            state: SenderState::Idle,
            next_seq: 1,
        }
    }

    pub fn direction(&self) -> TransferDirection {
        self.direction
    }

    pub fn is_active_or_queued(&self) -> bool {
        !matches!(self.state, SenderState::Idle) || !self.queue.is_empty()
    }

    /// Returns a lightweight progress snapshot for HUD rendering, or `None` when idle.
    pub fn active_progress(&self) -> Option<FileTransferProgressSnapshot> {
        let is_upload = self.direction == TransferDirection::ClientToHost;
        match &self.state {
            SenderState::Idle => None,
            SenderState::Preparing(p) => Some(FileTransferProgressSnapshot {
                transfer_id: p.transfer_id,
                file_name: p.display_name.clone(),
                is_upload,
                bytes_done: 0,
                total_bytes: 0,
                progress_pct: 0,
                speed_mbps: 0.0,
                preparing: true,
            }),
            SenderState::Offering(o) => Some(FileTransferProgressSnapshot {
                transfer_id: o.transfer_id,
                file_name: o.file_name.clone(),
                is_upload,
                bytes_done: 0,
                total_bytes: o.total_size,
                progress_pct: 0,
                speed_mbps: 0.0,
                preparing: false,
            }),
            SenderState::Sending(s) => {
                let done_chunks = s.acked_chunk.max(s.next_send_chunk);
                let bytes_done =
                    (u64::from(done_chunks) * u64::from(s.chunk_size)).min(s.total_size);
                let progress_pct = bytes_done
                    .saturating_mul(100)
                    .checked_div(s.total_size)
                    .map_or(100, |p| p.min(100) as u8);
                let elapsed_secs = s.started_at.elapsed().as_secs_f64().max(0.05);
                let speed_mbps = (bytes_done as f64) / elapsed_secs / 1_048_576.0;
                Some(FileTransferProgressSnapshot {
                    transfer_id: s.transfer_id,
                    file_name: s.file_name.clone(),
                    is_upload,
                    bytes_done,
                    total_bytes: s.total_size,
                    progress_pct,
                    speed_mbps,
                    preparing: false,
                })
            }
        }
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

    /// Enqueues files and/or folders for serial background preparation (SHA-256 or ZIP32 pack)
    /// and paced encrypted UDP transmission.
    pub fn enqueue_files(&mut self, paths: Vec<PathBuf>) -> FileSenderStep {
        let mut step = FileSenderStep::default();
        let mut accepted_count = 0usize;
        let mut rejected_too_large = false;
        let mut last_error_toast: Option<String> = None;

        for path in paths {
            let display_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("未知文件")
                .to_string();
            let sym_meta = match fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(_) => {
                    last_error_toast = Some(format!("⚠ 无法读取路径：{display_name}"));
                    continue;
                }
            };
            if sanitize_file_name(&display_name).is_none() {
                last_error_toast = Some(format!("⚠ 文件名无效，已跳过：{display_name}"));
                continue;
            }
            let is_dir_reparse_link = is_symlink_or_reparse(&sym_meta) && {
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0010;
                    sym_meta.is_dir()
                        || (sym_meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY) != 0
                }
                #[cfg(not(windows))]
                {
                    sym_meta.is_dir() || fs::metadata(&path).map(|m| m.is_dir()).unwrap_or(false)
                }
            };
            if is_dir_reparse_link {
                last_error_toast = Some(format!("⚠ 为防符号链接环，已跳过链接目录：{display_name}"));
                continue;
            }
            if sym_meta.is_dir() {
                if fs::read_dir(&path).is_err() {
                    last_error_toast = Some(format!("⚠ 无法读取文件夹：{display_name}"));
                    continue;
                }
                self.queue.push_back(path);
                accepted_count += 1;
                continue;
            }

            let meta = match fs::metadata(&path) {
                Ok(m) => m,
                Err(_) => {
                    last_error_toast = Some(format!("⚠ 无法读取文件：{display_name}"));
                    continue;
                }
            };
            if meta.is_dir() {
                // Symlink pointing to a directory
                last_error_toast = Some(format!("⚠ 为防符号链接环，已跳过链接目录：{display_name}"));
                continue;
            }
            if meta.len() > MAX_FILE_TRANSFER_BYTES {
                rejected_too_large = true;
                last_error_toast = Some(format!("⚠ 文件超过 512 MB 上限：{display_name}"));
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
            if self.direction == TransferDirection::HostToClient && !self.is_active_or_queued() {
                let status = if accepted_count == 0 && rejected_too_large {
                    FileTransferStatus::RejectTooLarge
                } else {
                    FileTransferStatus::RejectIoError
                };
                step.packets.push(FileTransferPacket::Ack {
                    transfer_id: TRANSFER_ID_HOST_BIT,
                    next_expected_chunk: 0,
                    status,
                });
            }
        } else if accepted_count > 0 {
            step.toast = Some(format!("📤 已加入传输队列（共 {} 项待传）", self.queue.len()));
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
        match pkt {
            FileTransferPacket::Cancel { transfer_id } => {
                if TransferDirection::from_transfer_id(transfer_id) != self.direction {
                    return step;
                }
                let matched_name = match &self.state {
                    SenderState::Preparing(p) if p.transfer_id == transfer_id => {
                        p.cancel_flag.store(true, Ordering::Relaxed);
                        Some(p.display_name.clone())
                    }
                    SenderState::Offering(o) if o.transfer_id == transfer_id => {
                        Some(o.file_name.clone())
                    }
                    SenderState::Sending(s) if s.transfer_id == transfer_id => {
                        Some(s.file_name.clone())
                    }
                    _ => None,
                };
                if let Some(name) = matched_name {
                    self.state = SenderState::Idle;
                    let next = self.kick_next_file();
                    step.packets.extend(next.packets);
                    step.toast = Some(format!("已取消传输：{name}"));
                }
                step
            }
            FileTransferPacket::Ack {
                transfer_id,
                next_expected_chunk,
                status,
            } => {
                if TransferDirection::from_transfer_id(transfer_id) != self.direction {
                    return step;
                }
                let mut finish_toast: Option<String> = None;
                let mut promote_offering = false;
                let mut promote_acked = 0u32;

                match &mut self.state {
                    SenderState::Offering(off) if off.transfer_id == transfer_id => match status {
                        FileTransferStatus::Complete => {
                            finish_toast =
                                Some(format!("✓ 已传至{}：{}", self.peer_label, off.file_name));
                        }
                        FileTransferStatus::Accept | FileTransferStatus::Progress => {
                            promote_offering = true;
                            promote_acked = next_expected_chunk.min(off.total_chunks);
                        }
                        FileTransferStatus::RejectTooLarge => {
                            finish_toast =
                                Some(format!("⚠ 对端拒绝（超限）：{}", off.file_name));
                        }
                        FileTransferStatus::RejectHashMismatch => {
                            finish_toast =
                                Some(format!("⚠ 对端校验失败：{}", off.file_name));
                        }
                        FileTransferStatus::RejectIoError => {
                            finish_toast = Some(format!(
                                "⚠ 对端写入{}失败：{}",
                                self.peer_label, off.file_name
                            ));
                        }
                        FileTransferStatus::Cancelled => {
                            finish_toast = Some(format!("已取消传输：{}", off.file_name));
                        }
                        FileTransferStatus::NoClipboardFiles => {}
                    },
                    SenderState::Sending(st) if st.transfer_id == transfer_id => match status {
                        FileTransferStatus::Complete => {
                            finish_toast =
                                Some(format!("✓ 已传至{}：{}", self.peer_label, st.file_name));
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
                            } else if acked == st.acked_chunk && st.next_send_chunk > st.acked_chunk
                            {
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
                            finish_toast =
                                Some(format!("⚠ 对端拒绝（超限）：{}", st.file_name));
                        }
                        FileTransferStatus::RejectHashMismatch => {
                            finish_toast = Some(format!(
                                "⚠ 文件校验失败（SHA-256 不一致）：{}",
                                st.file_name
                            ));
                        }
                        FileTransferStatus::RejectIoError => {
                            finish_toast = Some(format!(
                                "⚠ 对端写入{}失败：{}",
                                self.peer_label, st.file_name
                            ));
                        }
                        FileTransferStatus::Cancelled => {
                            finish_toast = Some(format!("已取消传输：{}", st.file_name));
                        }
                        FileTransferStatus::NoClipboardFiles => {}
                    },
                    _ => {}
                }

                if promote_offering {
                    let SenderState::Offering(off) =
                        std::mem::replace(&mut self.state, SenderState::Idle)
                    else {
                        unreachable!();
                    };
                    let init_burst = f64::from(off.chunk_size) * (MAX_CHUNKS_PER_TICK as f64);
                    self.state = SenderState::Sending(SendingState {
                        transfer_id: off.transfer_id,
                        file: off.file,
                        _temp_zip: off._temp_zip,
                        file_name: off.file_name,
                        total_size: off.total_size,
                        chunk_size: off.chunk_size,
                        total_chunks: off.total_chunks,
                        acked_chunk: promote_acked,
                        next_send_chunk: promote_acked,
                        started_at: now,
                        last_progress_at: now,
                        last_fast_retransmit_at: None,
                        last_toast_at: now,
                        consecutive_timeouts: 0,
                        token_bytes: init_burst,
                        last_token_refill: now,
                    });
                    return step;
                }
                if let Some(msg) = finish_toast {
                    self.state = SenderState::Idle;
                    let next = self.kick_next_file();
                    step.packets.extend(next.packets);
                    step.toast = Some(msg);
                }
                step
            }
            FileTransferPacket::Offer { .. } | FileTransferPacket::Chunk { .. } => step,
        }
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

        // 1. Poll background preparation (SHA-256 or folder ZIP32 packing) non-blockingly.
        let prep_transition = if let SenderState::Preparing(p) = &self.state {
            match p.rx.try_recv() {
                Ok(res) => Some(res),
                Err(TryRecvError::Disconnected) => Some(Err(PrepareError::Other(format!(
                    "⚠ 准备文件失败：{}",
                    p.display_name
                )))),
                Err(TryRecvError::Empty) => None,
            }
        } else {
            None
        };
        if let Some(res) = prep_transition {
            let SenderState::Preparing(p) = std::mem::replace(&mut self.state, SenderState::Idle)
            else {
                unreachable!();
            };
            match res {
                Ok(prepared) => match File::open(&prepared.open_path) {
                    Ok(file) => {
                        let offer = FileTransferPacket::Offer {
                            transfer_id: p.transfer_id,
                            total_size: prepared.total_size,
                            chunk_size: prepared.chunk_size,
                            total_chunks: prepared.total_chunks,
                            sha256: prepared.sha256,
                            file_name: prepared.file_name.clone(),
                        };
                        step.packets.push(offer);
                        if prepared.temp_zip.is_some() {
                            step.toast = Some(format!(
                                "📤 已打包完成，开始传输：{}",
                                prepared.file_name
                            ));
                        }
                        self.state = SenderState::Offering(OfferingState {
                            transfer_id: p.transfer_id,
                            file,
                            _temp_zip: prepared.temp_zip,
                            file_name: prepared.file_name,
                            total_size: prepared.total_size,
                            chunk_size: prepared.chunk_size,
                            total_chunks: prepared.total_chunks,
                            sha256: prepared.sha256,
                            retries_sent: 1,
                            last_offer_at: now,
                        });
                    }
                    Err(_) => {
                        // Drop `prepared` here so `TempZipGuard` cleans up `.swzip.tmp` immediately.
                        drop(prepared);
                        step.toast = Some(format!("⚠ 打开待传文件失败：{}", p.display_name));
                        let next = self.kick_next_file();
                        step.packets.extend(next.packets);
                        if self.direction == TransferDirection::HostToClient
                            && !self.is_active_or_queued()
                        {
                            step.packets.push(FileTransferPacket::Ack {
                                transfer_id: TRANSFER_ID_HOST_BIT,
                                next_expected_chunk: 0,
                                status: FileTransferStatus::RejectIoError,
                            });
                        }
                    }
                },
                Err(PrepareError::TooLarge(msg)) => {
                    step.toast = Some(msg);
                    let next = self.kick_next_file();
                    step.packets.extend(next.packets);
                    if self.direction == TransferDirection::HostToClient && !self.is_active_or_queued() {
                        step.packets.push(FileTransferPacket::Ack {
                            transfer_id: TRANSFER_ID_HOST_BIT,
                            next_expected_chunk: 0,
                            status: FileTransferStatus::RejectTooLarge,
                        });
                    }
                }
                Err(PrepareError::Other(msg)) => {
                    step.toast = Some(msg);
                    let next = self.kick_next_file();
                    step.packets.extend(next.packets);
                    if self.direction == TransferDirection::HostToClient && !self.is_active_or_queued() {
                        step.packets.push(FileTransferPacket::Ack {
                            transfer_id: TRANSFER_ID_HOST_BIT,
                            next_expected_chunk: 0,
                            status: FileTransferStatus::RejectIoError,
                        });
                    }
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
                    let chunk_len =
                        ((st.total_size - offset).min(u64::from(st.chunk_size))) as usize;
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

    /// Cancels any active transfer, cancels background packing/hashing, and clears queued items.
    pub fn cancel_all(&mut self) -> Option<FileTransferPacket> {
        self.queue.clear();
        let active_id = match &self.state {
            SenderState::Idle => None,
            SenderState::Preparing(p) => {
                p.cancel_flag.store(true, Ordering::Relaxed);
                Some(p.transfer_id)
            }
            SenderState::Offering(o) => Some(o.transfer_id),
            SenderState::Sending(s) => Some(s.transfer_id),
        };
        self.state = SenderState::Idle;
        active_id.map(|transfer_id| FileTransferPacket::Cancel { transfer_id })
    }

    fn alloc_transfer_id(&mut self) -> u32 {
        let seq = self.next_seq;
        self.next_seq = (self.next_seq.wrapping_add(1) & !TRANSFER_ID_HOST_BIT).max(1);
        self.direction.tag_transfer_id(seq)
    }

    fn kick_next_file(&mut self) -> FileSenderStep {
        let mut step = FileSenderStep::default();
        while let Some(path) = self.queue.pop_front() {
            let raw_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file")
                .to_string();
            let Ok(sym_meta) = fs::symlink_metadata(&path) else {
                step.toast = Some(format!("⚠ 路径已不存在：{raw_name}"));
                continue;
            };
            if is_symlink_or_reparse(&sym_meta) {
                #[cfg(windows)]
                {
                    use std::os::windows::fs::MetadataExt;
                    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0010;
                    if sym_meta.is_dir()
                        || (sym_meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY) != 0
                    {
                        continue;
                    }
                }
                #[cfg(not(windows))]
                if sym_meta.is_dir() {
                    continue;
                }
            }
            let is_dir = sym_meta.is_dir();
            let Some(safe_name) = sanitize_file_name(&raw_name) else {
                continue;
            };

            let transfer_id = self.alloc_transfer_id();
            let cancel_flag = Arc::new(AtomicBool::new(false));
            let thread_cancel = Arc::clone(&cancel_flag);
            let (tx, rx) = mpsc::channel();

            if is_dir {
                let dir_path = path.clone();
                let dir_label = safe_name.clone();
                std::thread::spawn(move || {
                    let res = match pack_directory_to_zip(
                        &dir_path,
                        ZipPackLimits::default(),
                        &thread_cancel,
                    ) {
                        Ok(packed) => {
                            let chunk_size = FILE_CHUNK_SIZE;
                            let total_chunks = if packed.total_size == 0 {
                                0
                            } else {
                                packed.total_size.div_ceil(u64::from(chunk_size)) as u32
                            };
                            let open_path = packed.temp_file.path().to_path_buf();
                            Ok(PreparedTransfer {
                                open_path,
                                file_name: packed.archive_name,
                                total_size: packed.total_size,
                                chunk_size,
                                total_chunks,
                                sha256: packed.sha256,
                                temp_zip: Some(Arc::new(packed.temp_file)),
                            })
                        }
                        Err(ZipPackError::TooLarge { .. }) => Err(PrepareError::TooLarge(format!(
                            "⚠ 文件夹打包超过 512 MB 上限：{dir_label}"
                        ))),
                        Err(ZipPackError::MaxDepthExceeded { .. }) => Err(PrepareError::Other(
                            format!("⚠ 文件夹嵌套超过 32 层上限：{dir_label}"),
                        )),
                        Err(ZipPackError::MaxEntriesExceeded { .. }) => Err(PrepareError::Other(
                            format!("⚠ 文件夹内文件数超过 16384 上限：{dir_label}"),
                        )),
                        Err(ZipPackError::Cancelled) => {
                            Err(PrepareError::Other(format!("已取消打包：{dir_label}")))
                        }
                        Err(_) => Err(PrepareError::Other(format!(
                            "⚠ 打包文件夹失败：{dir_label}"
                        ))),
                    };
                    let _ = tx.send(res);
                });
                step.toast = Some(format!("📦 正在打包文件夹：{safe_name}..."));
            } else {
                let Ok(meta) = fs::metadata(&path) else {
                    step.toast = Some(format!("⚠ 文件已不存在：{raw_name}"));
                    continue;
                };
                if meta.is_dir() || meta.len() > MAX_FILE_TRANSFER_BYTES {
                    continue;
                }
                let total_size = meta.len();
                let chunk_size = FILE_CHUNK_SIZE;
                let total_chunks = if total_size == 0 {
                    0
                } else {
                    total_size.div_ceil(u64::from(chunk_size)) as u32
                };
                let hash_path = path.clone();
                let fname = safe_name.clone();
                std::thread::spawn(move || {
                    let res = compute_file_sha256(&hash_path, &thread_cancel)
                        .map(|sha256| PreparedTransfer {
                            open_path: hash_path,
                            file_name: fname.clone(),
                            total_size,
                            chunk_size,
                            total_chunks,
                            sha256,
                            temp_zip: None,
                        })
                        .map_err(|_| PrepareError::Other(format!("⚠ 读取文件失败：{fname}")));
                    let _ = tx.send(res);
                });
                step.toast = Some(format!("📤 准备传输：{safe_name}"));
            }

            self.state = SenderState::Preparing(PreparingState {
                transfer_id,
                display_name: safe_name,
                cancel_flag,
                rx,
            });
            break;
        }
        step
    }
}

pub fn compute_file_sha256(path: &Path, cancel_flag: &AtomicBool) -> std::io::Result<[u8; 32]> {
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

/// Lifecycle events emitted by `FileReceiver` (used by `sw-client` HUD toasts and logging).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileReceiverEvent {
    Started {
        transfer_id: u32,
        file_name: String,
        total_size: u64,
    },
    Progress {
        transfer_id: u32,
        file_name: String,
        bytes_received: u64,
        total_size: u64,
        percent: u8,
    },
    Completed {
        transfer_id: u32,
        file_name: String,
        saved_path: PathBuf,
        total_size: u64,
    },
    Failed {
        transfer_id: u32,
        file_name: String,
        status: FileTransferStatus,
    },
    Cancelled {
        transfer_id: u32,
        file_name: String,
    },
}

/// Output of a `FileReceiver` packet/timeout handling step.
#[derive(Debug, Default)]
pub struct FileReceiverOutcome {
    pub packets: Vec<FileTransferPacket>,
    pub event: Option<FileReceiverEvent>,
}

struct ActiveIncoming {
    transfer_id: u32,
    file_name: String,
    target_dir: PathBuf,
    part_path: PathBuf,
    total_size: u64,
    chunk_size: u16,
    total_chunks: u32,
    expected_sha256: [u8; 32],
    writer: Option<BufWriter<File>>,
    hasher: Sha256,
    bytes_written: u64,
    next_expected_chunk: u32,
    started_at: Instant,
    reorder_buf: BTreeMap<u32, Vec<u8>>,
    chunks_since_ack: u32,
    last_ack_at: Instant,
    last_progress_event_at: Instant,
    last_activity_at: Instant,
    completed: bool,
}

impl Drop for ActiveIncoming {
    fn drop(&mut self) {
        // Always release OS file handle BEFORE unlinking `.swpart` on Windows!
        let _ = self.writer.take();
        if !self.completed && self.part_path.exists() {
            let _ = fs::remove_file(&self.part_path);
        }
    }
}

pub struct FileReceiver {
    dir_resolver: Box<dyn Fn() -> PathBuf + Send>,
    active: Option<ActiveIncoming>,
    /// Recent completion cache `(transfer_id, total_chunks, completed_at)` to answer late retransmits idempotently.
    last_completed: Option<(u32, u32, Instant)>,
}

impl FileReceiver {
    pub fn new(fixed_dir: PathBuf) -> Self {
        Self::new_with_resolver(Box::new(move || fixed_dir.clone()))
    }

    pub fn new_with_resolver(dir_resolver: Box<dyn Fn() -> PathBuf + Send>) -> Self {
        Self {
            dir_resolver,
            active: None,
            last_completed: None,
        }
    }

    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    /// Returns a lightweight progress snapshot for HUD rendering, or `None` when no incoming transfer is active.
    pub fn active_progress(&self) -> Option<FileTransferProgressSnapshot> {
        self.active.as_ref().map(|inc| {
            let bytes_done = inc.bytes_written.min(inc.total_size);
            let progress_pct = bytes_done
                .saturating_mul(100)
                .checked_div(inc.total_size)
                .map_or(100, |p| p.min(100) as u8);
            let elapsed_secs = inc.started_at.elapsed().as_secs_f64().max(0.05);
            let speed_mbps = (bytes_done as f64) / elapsed_secs / 1_048_576.0;
            FileTransferProgressSnapshot {
                transfer_id: inc.transfer_id,
                file_name: inc.file_name.clone(),
                is_upload: false,
                bytes_done,
                total_bytes: inc.total_size,
                progress_pct,
                speed_mbps,
                preparing: false,
            }
        })
    }

    pub fn active_reorder_len(&self) -> usize {
        self.active
            .as_ref()
            .map(|inc| inc.reorder_buf.len())
            .unwrap_or(0)
    }

    /// Aborts any active incoming transfer (deleting `.swpart` via RAII Drop) and returns a
    /// `Cancel` packet to notify the peer.
    pub fn cancel_active(&mut self) -> Option<FileTransferPacket> {
        self.active
            .take()
            .map(|inc| FileTransferPacket::Cancel {
                transfer_id: inc.transfer_id,
            })
    }

    pub fn handle_packet(&mut self, pkt: FileTransferPacket) -> FileReceiverOutcome {
        let now = Instant::now();
        match pkt {
            FileTransferPacket::Offer {
                transfer_id,
                total_size,
                chunk_size,
                total_chunks,
                sha256,
                file_name,
            } => self.on_offer(
                now,
                transfer_id,
                total_size,
                chunk_size,
                total_chunks,
                sha256,
                file_name,
            ),
            FileTransferPacket::Chunk {
                transfer_id,
                chunk_idx,
                data,
            } => self.on_chunk(now, transfer_id, chunk_idx, data),
            FileTransferPacket::Cancel { transfer_id } => self.on_cancel(transfer_id),
            FileTransferPacket::Ack { .. } => FileReceiverOutcome::default(),
        }
    }

    pub fn poll_idle_timeout(&mut self) -> FileReceiverOutcome {
        let expired = self
            .active
            .as_ref()
            .is_some_and(|inc| inc.last_activity_at.elapsed() >= IDLE_TIMEOUT);
        if expired {
            if let Some(inc) = self.active.take() {
                tracing::warn!(
                    transfer_id = inc.transfer_id,
                    file = %inc.file_name,
                    "File transfer timed out after 30s idle; cleaning up .swpart"
                );
                return FileReceiverOutcome {
                    packets: vec![FileTransferPacket::Ack {
                        transfer_id: inc.transfer_id,
                        next_expected_chunk: inc.next_expected_chunk,
                        status: FileTransferStatus::Cancelled,
                    }],
                    event: Some(FileReceiverEvent::Cancelled {
                        transfer_id: inc.transfer_id,
                        file_name: inc.file_name.clone(),
                    }),
                };
            }
        }
        FileReceiverOutcome::default()
    }

    #[allow(clippy::too_many_arguments)]
    fn on_offer(
        &mut self,
        now: Instant,
        transfer_id: u32,
        total_size: u64,
        chunk_size: u16,
        total_chunks: u32,
        sha256: [u8; 32],
        file_name: String,
    ) -> FileReceiverOutcome {
        if let Some((cid, ctotal, at)) = self.last_completed {
            if cid == transfer_id && now.saturating_duration_since(at) < COMPLETED_CACHE_TTL {
                return FileReceiverOutcome {
                    packets: vec![FileTransferPacket::Ack {
                        transfer_id,
                        next_expected_chunk: ctotal,
                        status: FileTransferStatus::Complete,
                    }],
                    event: None,
                };
            }
        }
        if let Some(inc) = self.active.as_mut() {
            if inc.transfer_id == transfer_id {
                inc.last_activity_at = now;
                return FileReceiverOutcome {
                    packets: vec![FileTransferPacket::Ack {
                        transfer_id,
                        next_expected_chunk: inc.next_expected_chunk,
                        status: FileTransferStatus::Accept,
                    }],
                    event: None,
                };
            }
        }
        if total_size > MAX_FILE_TRANSFER_BYTES {
            tracing::warn!(transfer_id, total_size, "Rejecting oversized file offer");
            return FileReceiverOutcome {
                packets: vec![FileTransferPacket::Ack {
                    transfer_id,
                    next_expected_chunk: 0,
                    status: FileTransferStatus::RejectTooLarge,
                }],
                event: Some(FileReceiverEvent::Failed {
                    transfer_id,
                    file_name,
                    status: FileTransferStatus::RejectTooLarge,
                }),
            };
        }
        if chunk_size == 0 || chunk_size > 4096 {
            return FileReceiverOutcome {
                packets: vec![FileTransferPacket::Ack {
                    transfer_id,
                    next_expected_chunk: 0,
                    status: FileTransferStatus::RejectIoError,
                }],
                event: Some(FileReceiverEvent::Failed {
                    transfer_id,
                    file_name,
                    status: FileTransferStatus::RejectIoError,
                }),
            };
        }
        let expected_chunks = if total_size == 0 {
            0u64
        } else {
            total_size.div_ceil(u64::from(chunk_size))
        };
        if u64::from(total_chunks) != expected_chunks {
            tracing::warn!(
                transfer_id,
                total_size,
                chunk_size,
                total_chunks,
                expected_chunks,
                "Rejecting inconsistent file offer chunk count"
            );
            return FileReceiverOutcome {
                packets: vec![FileTransferPacket::Ack {
                    transfer_id,
                    next_expected_chunk: 0,
                    status: FileTransferStatus::RejectIoError,
                }],
                event: Some(FileReceiverEvent::Failed {
                    transfer_id,
                    file_name,
                    status: FileTransferStatus::RejectIoError,
                }),
            };
        }
        let Some(safe_name) = sanitize_file_name(&file_name) else {
            tracing::warn!(transfer_id, raw = %file_name, "Rejecting unsafe file name");
            return FileReceiverOutcome {
                packets: vec![FileTransferPacket::Ack {
                    transfer_id,
                    next_expected_chunk: 0,
                    status: FileTransferStatus::RejectIoError,
                }],
                event: Some(FileReceiverEvent::Failed {
                    transfer_id,
                    file_name,
                    status: FileTransferStatus::RejectIoError,
                }),
            };
        };

        // Drop any previous unfinished transfer first so its `.swpart` is cleanly deleted.
        let _ = self.active.take();

        // Dynamically resolve target directory per transfer (supports active user switch in service mode!).
        let target_dir = (self.dir_resolver)();
        if let Err(err) = fs::create_dir_all(&target_dir) {
            tracing::warn!(%err, dir = %target_dir.display(), "Failed to ensure file transfer target dir");
            return FileReceiverOutcome {
                packets: vec![FileTransferPacket::Ack {
                    transfer_id,
                    next_expected_chunk: 0,
                    status: FileTransferStatus::RejectIoError,
                }],
                event: Some(FileReceiverEvent::Failed {
                    transfer_id,
                    file_name: safe_name,
                    status: FileTransferStatus::RejectIoError,
                }),
            };
        }

        let part_path = target_dir.join(format!(".silkwarp_{transfer_id}_{safe_name}.swpart"));
        let file = match File::create(&part_path) {
            Ok(f) => f,
            Err(err) => {
                tracing::warn!(%err, path = %part_path.display(), "Failed to create .swpart file");
                return FileReceiverOutcome {
                    packets: vec![FileTransferPacket::Ack {
                        transfer_id,
                        next_expected_chunk: 0,
                        status: FileTransferStatus::RejectIoError,
                    }],
                    event: Some(FileReceiverEvent::Failed {
                        transfer_id,
                        file_name: safe_name,
                        status: FileTransferStatus::RejectIoError,
                    }),
                };
            }
        };

        tracing::info!(
            transfer_id,
            file = %safe_name,
            total_size,
            total_chunks,
            dir = %target_dir.display(),
            "Accepted incoming encrypted file offer"
        );

        let started_event = FileReceiverEvent::Started {
            transfer_id,
            file_name: safe_name.clone(),
            total_size,
        };
        self.active = Some(ActiveIncoming {
            transfer_id,
            file_name: safe_name,
            target_dir,
            part_path,
            total_size,
            chunk_size,
            total_chunks,
            expected_sha256: sha256,
            writer: Some(BufWriter::with_capacity(64 * 1024, file)),
            hasher: Sha256::new(),
            bytes_written: 0,
            next_expected_chunk: 0,
            started_at: now,
            reorder_buf: BTreeMap::new(),
            chunks_since_ack: 0,
            last_ack_at: now,
            last_progress_event_at: now,
            last_activity_at: now,
            completed: false,
        });

        if total_chunks == 0 {
            return self.finalize_active(now);
        }

        FileReceiverOutcome {
            packets: vec![FileTransferPacket::Ack {
                transfer_id,
                next_expected_chunk: 0,
                status: FileTransferStatus::Accept,
            }],
            event: Some(started_event),
        }
    }

    fn on_chunk(
        &mut self,
        now: Instant,
        transfer_id: u32,
        chunk_idx: u32,
        data: Vec<u8>,
    ) -> FileReceiverOutcome {
        if let Some((cid, ctotal, at)) = self.last_completed {
            if cid == transfer_id && now.saturating_duration_since(at) < COMPLETED_CACHE_TTL {
                return FileReceiverOutcome {
                    packets: vec![FileTransferPacket::Ack {
                        transfer_id,
                        next_expected_chunk: ctotal,
                        status: FileTransferStatus::Complete,
                    }],
                    event: None,
                };
            }
        }
        let Some(inc) = self.active.as_mut() else {
            return FileReceiverOutcome::default();
        };
        if inc.transfer_id != transfer_id {
            return FileReceiverOutcome::default();
        }
        inc.last_activity_at = now;

        if chunk_idx >= inc.total_chunks || data.len() > usize::from(inc.chunk_size) {
            return FileReceiverOutcome::default();
        }

        if chunk_idx < inc.next_expected_chunk {
            if now.saturating_duration_since(inc.last_ack_at) >= ACK_MAX_INTERVAL {
                inc.last_ack_at = now;
                return FileReceiverOutcome {
                    packets: vec![FileTransferPacket::Ack {
                        transfer_id,
                        next_expected_chunk: inc.next_expected_chunk,
                        status: FileTransferStatus::Progress,
                    }],
                    event: None,
                };
            }
            return FileReceiverOutcome::default();
        }

        if chunk_idx > inc.next_expected_chunk {
            let max_window_idx = inc
                .next_expected_chunk
                .saturating_add(MAX_REORDER_CHUNKS as u32);
            if chunk_idx < max_window_idx && inc.reorder_buf.len() < MAX_REORDER_CHUNKS {
                inc.reorder_buf.entry(chunk_idx).or_insert(data);
            }
            if now.saturating_duration_since(inc.last_ack_at) >= ACK_MAX_INTERVAL {
                inc.last_ack_at = now;
                return FileReceiverOutcome {
                    packets: vec![FileTransferPacket::Ack {
                        transfer_id,
                        next_expected_chunk: inc.next_expected_chunk,
                        status: FileTransferStatus::Progress,
                    }],
                    event: None,
                };
            }
            return FileReceiverOutcome::default();
        }

        // In-order chunk arrived: write sequentially and flush any buffered contiguous successors.
        if Self::write_chunk_to_active(inc, &data).is_err() {
            let tid = inc.transfer_id;
            let next_exp = inc.next_expected_chunk;
            let fname = inc.file_name.clone();
            let _ = self.active.take();
            return FileReceiverOutcome {
                packets: vec![
                    FileTransferPacket::Ack {
                        transfer_id: tid,
                        next_expected_chunk: next_exp,
                        status: FileTransferStatus::RejectIoError,
                    },
                    FileTransferPacket::Ack {
                        transfer_id: tid,
                        next_expected_chunk: next_exp,
                        status: FileTransferStatus::RejectIoError,
                    },
                ],
                event: Some(FileReceiverEvent::Failed {
                    transfer_id: tid,
                    file_name: fname,
                    status: FileTransferStatus::RejectIoError,
                }),
            };
        }

        while let Some(buffered) = inc.reorder_buf.remove(&inc.next_expected_chunk) {
            if Self::write_chunk_to_active(inc, &buffered).is_err() {
                let tid = inc.transfer_id;
                let next_exp = inc.next_expected_chunk;
                let fname = inc.file_name.clone();
                let _ = self.active.take();
                return FileReceiverOutcome {
                    packets: vec![
                        FileTransferPacket::Ack {
                            transfer_id: tid,
                            next_expected_chunk: next_exp,
                            status: FileTransferStatus::RejectIoError,
                        },
                        FileTransferPacket::Ack {
                            transfer_id: tid,
                            next_expected_chunk: next_exp,
                            status: FileTransferStatus::RejectIoError,
                        },
                    ],
                    event: Some(FileReceiverEvent::Failed {
                        transfer_id: tid,
                        file_name: fname,
                        status: FileTransferStatus::RejectIoError,
                    }),
                };
            }
        }

        if inc.next_expected_chunk == inc.total_chunks {
            return self.finalize_active(now);
        }

        let mut progress_event = None;
        if inc.total_chunks > 0
            && now.saturating_duration_since(inc.last_progress_event_at) >= PROGRESS_TOAST_INTERVAL
        {
            inc.last_progress_event_at = now;
            let percent = ((u64::from(inc.next_expected_chunk) * 100) / u64::from(inc.total_chunks))
                .min(99) as u8;
            progress_event = Some(FileReceiverEvent::Progress {
                transfer_id,
                file_name: inc.file_name.clone(),
                bytes_received: inc.bytes_written,
                total_size: inc.total_size,
                percent,
            });
        }

        if inc.chunks_since_ack >= ACK_EVERY_CHUNKS
            || now.saturating_duration_since(inc.last_ack_at) >= ACK_MAX_INTERVAL
        {
            inc.chunks_since_ack = 0;
            inc.last_ack_at = now;
            return FileReceiverOutcome {
                packets: vec![FileTransferPacket::Ack {
                    transfer_id,
                    next_expected_chunk: inc.next_expected_chunk,
                    status: FileTransferStatus::Progress,
                }],
                event: progress_event,
            };
        }
        FileReceiverOutcome {
            packets: Vec::new(),
            event: progress_event,
        }
    }

    fn write_chunk_to_active(inc: &mut ActiveIncoming, data: &[u8]) -> std::io::Result<()> {
        let next_bytes = inc.bytes_written.saturating_add(data.len() as u64);
        if next_bytes > inc.total_size {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "chunk overflows declared file size",
            ));
        }
        let writer = inc
            .writer
            .as_mut()
            .ok_or_else(|| std::io::Error::other("missing file writer"))?;
        writer.write_all(data)?;
        inc.hasher.update(data);
        inc.bytes_written = next_bytes;
        inc.next_expected_chunk = inc.next_expected_chunk.saturating_add(1);
        inc.chunks_since_ack = inc.chunks_since_ack.saturating_add(1);
        Ok(())
    }

    fn finalize_active(&mut self, now: Instant) -> FileReceiverOutcome {
        let Some(mut inc) = self.active.take() else {
            return FileReceiverOutcome::default();
        };
        let tid = inc.transfer_id;
        let total_chunks = inc.total_chunks;
        let fname = inc.file_name.clone();

        // Flush and explicitly drop the file handle before verifying & renaming on Windows.
        if let Some(mut w) = inc.writer.take() {
            if let Err(err) = w.flush() {
                tracing::warn!(%err, transfer_id = tid, "Failed to flush .swpart before rename");
                drop(w);
                return FileReceiverOutcome {
                    packets: vec![
                        FileTransferPacket::Ack {
                            transfer_id: tid,
                            next_expected_chunk: inc.next_expected_chunk,
                            status: FileTransferStatus::RejectIoError,
                        },
                        FileTransferPacket::Ack {
                            transfer_id: tid,
                            next_expected_chunk: inc.next_expected_chunk,
                            status: FileTransferStatus::RejectIoError,
                        },
                    ],
                    event: Some(FileReceiverEvent::Failed {
                        transfer_id: tid,
                        file_name: fname,
                        status: FileTransferStatus::RejectIoError,
                    }),
                };
            }
            drop(w);
        }

        let digest: [u8; 32] = inc.hasher.finalize_reset().into();
        if inc.bytes_written != inc.total_size || digest != inc.expected_sha256 {
            tracing::warn!(
                transfer_id = tid,
                written = inc.bytes_written,
                expected = inc.total_size,
                file = %inc.file_name,
                "Received file failed SHA-256/size verification; discarding .swpart"
            );
            return FileReceiverOutcome {
                packets: vec![
                    FileTransferPacket::Ack {
                        transfer_id: tid,
                        next_expected_chunk: inc.next_expected_chunk,
                        status: FileTransferStatus::RejectHashMismatch,
                    },
                    FileTransferPacket::Ack {
                        transfer_id: tid,
                        next_expected_chunk: inc.next_expected_chunk,
                        status: FileTransferStatus::RejectHashMismatch,
                    },
                ],
                event: Some(FileReceiverEvent::Failed {
                    transfer_id: tid,
                    file_name: fname,
                    status: FileTransferStatus::RejectHashMismatch,
                }),
            };
        }

        let dest_path = unique_destination_path(&inc.target_dir, &inc.file_name);
        match fs::rename(&inc.part_path, &dest_path) {
            Ok(()) => {
                inc.completed = true;
                self.last_completed = Some((tid, total_chunks, now));
                tracing::info!(
                    transfer_id = tid,
                    bytes = inc.total_size,
                    dest = %dest_path.display(),
                    "Completed encrypted file transfer"
                );
                let final_name = dest_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(&inc.file_name)
                    .to_string();
                FileReceiverOutcome {
                    packets: vec![
                        FileTransferPacket::Ack {
                            transfer_id: tid,
                            next_expected_chunk: total_chunks,
                            status: FileTransferStatus::Complete,
                        },
                        FileTransferPacket::Ack {
                            transfer_id: tid,
                            next_expected_chunk: total_chunks,
                            status: FileTransferStatus::Complete,
                        },
                    ],
                    event: Some(FileReceiverEvent::Completed {
                        transfer_id: tid,
                        file_name: final_name,
                        saved_path: dest_path,
                        total_size: inc.total_size,
                    }),
                }
            }
            Err(err) => {
                tracing::warn!(
                    %err,
                    src = %inc.part_path.display(),
                    dst = %dest_path.display(),
                    "Failed to atomically rename .swpart to destination"
                );
                FileReceiverOutcome {
                    packets: vec![
                        FileTransferPacket::Ack {
                            transfer_id: tid,
                            next_expected_chunk: inc.next_expected_chunk,
                            status: FileTransferStatus::RejectIoError,
                        },
                        FileTransferPacket::Ack {
                            transfer_id: tid,
                            next_expected_chunk: inc.next_expected_chunk,
                            status: FileTransferStatus::RejectIoError,
                        },
                    ],
                    event: Some(FileReceiverEvent::Failed {
                        transfer_id: tid,
                        file_name: fname,
                        status: FileTransferStatus::RejectIoError,
                    }),
                }
            }
        }
    }

    fn on_cancel(&mut self, transfer_id: u32) -> FileReceiverOutcome {
        if self
            .active
            .as_ref()
            .is_some_and(|inc| inc.transfer_id == transfer_id)
        {
            if let Some(inc) = self.active.take() {
                tracing::info!(
                    transfer_id,
                    file = %inc.file_name,
                    "Cancelled incoming file transfer and removed .swpart"
                );
                return FileReceiverOutcome {
                    packets: vec![FileTransferPacket::Ack {
                        transfer_id,
                        next_expected_chunk: 0,
                        status: FileTransferStatus::Cancelled,
                    }],
                    event: Some(FileReceiverEvent::Cancelled {
                        transfer_id,
                        file_name: inc.file_name.clone(),
                    }),
                };
            }
        }
        FileReceiverOutcome::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;
    use sw_proto::file_transfer::is_host_originated;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(tag: &str) -> Self {
            let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "silkwarp_shared_ft_{}_{}_{}",
                tag,
                std::process::id(),
                id
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn drive_duplex_step(
        c_tx: &mut FileSender,
        c_rx: &mut FileReceiver,
        h_tx: &mut FileSender,
        h_rx: &mut FileReceiver,
        now: Instant,
    ) {
        let mut to_host = c_tx
            .poll_outbound(now, RouteMode::DirectLan, 10, false)
            .packets;
        let mut to_client = h_tx
            .poll_outbound(now, RouteMode::DirectLan, 10, false)
            .packets;

        while !to_host.is_empty() || !to_client.is_empty() {
            let mut next_to_client = Vec::new();
            for pkt in to_host.drain(..) {
                match &pkt {
                    FileTransferPacket::Offer { transfer_id, .. }
                    | FileTransferPacket::Chunk { transfer_id, .. }
                        if !is_host_originated(*transfer_id) =>
                    {
                        next_to_client.extend(h_rx.handle_packet(pkt).packets);
                    }
                    FileTransferPacket::Cancel { transfer_id } => {
                        if !is_host_originated(*transfer_id) {
                            next_to_client.extend(h_rx.handle_packet(pkt).packets);
                        } else {
                            next_to_client.extend(h_tx.on_packet(pkt, now, 10).packets);
                        }
                    }
                    FileTransferPacket::Ack { transfer_id, .. }
                        if is_host_originated(*transfer_id) =>
                    {
                        next_to_client.extend(h_tx.on_packet(pkt, now, 10).packets);
                    }
                    _ => {}
                }
            }

            let mut next_to_host = Vec::new();
            for pkt in to_client.drain(..) {
                match &pkt {
                    FileTransferPacket::Offer { transfer_id, .. }
                    | FileTransferPacket::Chunk { transfer_id, .. }
                        if is_host_originated(*transfer_id) =>
                    {
                        next_to_host.extend(c_rx.handle_packet(pkt).packets);
                    }
                    FileTransferPacket::Cancel { transfer_id } => {
                        if is_host_originated(*transfer_id) {
                            next_to_host.extend(c_rx.handle_packet(pkt).packets);
                        } else {
                            next_to_host.extend(c_tx.on_packet(pkt, now, 10).packets);
                        }
                    }
                    FileTransferPacket::Ack { transfer_id, .. }
                        if !is_host_originated(*transfer_id) =>
                    {
                        next_to_host.extend(c_tx.on_packet(pkt, now, 10).packets);
                    }
                    _ => {}
                }
            }

            to_host = next_to_host;
            to_client = next_to_client;
        }
    }

    #[test]
    fn full_duplex_concurrent_folder_upload_and_file_pull_never_crosstalk() {
        let src = TempDirGuard::new("duplex_src");
        let host_desktop = TempDirGuard::new("duplex_host_desk");
        let client_dl = TempDirGuard::new("duplex_client_dl");

        // Client -> Host: a folder with Chinese filename + nested file (packed automatically as ZIP!)
        let folder = src.path().join("设计稿件");
        fs::create_dir_all(folder.join("子目录")).unwrap();
        let folder_file_data = b"hello from client folder!".repeat(120);
        fs::write(folder.join("子目录").join("说明.txt"), &folder_file_data).unwrap();

        // Host -> Client: a regular file pulled from remote clipboard
        let host_file = src.path().join("远端报表.bin");
        let host_payload: Vec<u8> = (0..18_000u32).map(|i| ((i * 23 + 5) & 0xFF) as u8).collect();
        fs::write(&host_file, &host_payload).unwrap();

        let mut c_tx = FileSender::new(TransferDirection::ClientToHost, "远端桌面");
        let mut c_rx = FileReceiver::new(client_dl.path().to_path_buf());
        let mut h_tx = FileSender::new(TransferDirection::HostToClient, "主控端");
        let mut h_rx = FileReceiver::new(host_desktop.path().to_path_buf());

        let c_enq = c_tx.enqueue_files(vec![folder]);
        assert!(c_enq.toast.as_deref().unwrap_or("").contains("正在打包文件夹"));
        let _ = h_tx.enqueue_files(vec![host_file]);

        let mut tick = Instant::now();
        for _ in 0..400 {
            drive_duplex_step(&mut c_tx, &mut c_rx, &mut h_tx, &mut h_rx, tick);
            if !c_tx.is_active_or_queued()
                && !h_tx.is_active_or_queued()
                && !c_rx.is_active()
                && !h_rx.is_active()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(4));
            tick = Instant::now();
        }

        assert!(!c_tx.is_active_or_queued(), "client sender must finish folder zip transfer");
        assert!(!h_tx.is_active_or_queued(), "host sender must finish pull transfer");
        assert!(!c_rx.is_active());
        assert!(!h_rx.is_active());

        // Host desktop received `<Folder>.zip` cleanly with valid ZIP magic!
        let arrived_zip = host_desktop.path().join("设计稿件.zip");
        assert!(arrived_zip.exists(), "packed folder zip must arrive on host desktop");
        let zip_bytes = fs::read(&arrived_zip).unwrap();
        assert_eq!(&zip_bytes[0..4], &0x0403_4B50u32.to_le_bytes());

        // Client downloads received exact byte-for-byte remote file!
        let arrived_pull = client_dl.path().join("远端报表.bin");
        assert_eq!(fs::read(&arrived_pull).unwrap(), host_payload);
    }

    #[test]
    fn sender_and_receiver_cancel_isolates_directions_and_cleans_swpart() {
        let src = TempDirGuard::new("cancel_src");
        let dst = TempDirGuard::new("cancel_dst");
        let f = src.path().join("big.bin");
        fs::write(&f, vec![0x33u8; 32 * 1024]).unwrap();

        let mut c_tx = FileSender::new(TransferDirection::ClientToHost, "远端桌面");
        let mut h_rx = FileReceiver::new(dst.path().to_path_buf());
        let _ = c_tx.enqueue_files(vec![f]);

        // Wait for Offer
        let mut offer = None;
        for _ in 0..100 {
            let s = c_tx.poll_outbound(Instant::now(), RouteMode::DirectLan, 10, false);
            if let Some(p) = s.packets.into_iter().next() {
                offer = Some(p);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let offer = offer.expect("expected Offer");
        let tid = match &offer {
            FileTransferPacket::Offer { transfer_id, .. } => {
                assert!(!is_host_originated(*transfer_id));
                *transfer_id
            }
            _ => panic!("expected Offer"),
        };
        let _ = h_rx.handle_packet(offer);
        assert!(h_rx.is_active());

        // Host-direction Cancel (MSB set) MUST NOT cancel ClientToHost sender!
        let wrong_dir = c_tx.on_packet(
            FileTransferPacket::Cancel {
                transfer_id: tid | TRANSFER_ID_HOST_BIT,
            },
            Instant::now(),
            10,
        );
        assert!(wrong_dir.toast.is_none());
        assert!(c_tx.is_active_or_queued());

        // Matching Cancel terminates cleanly and cleans `.swpart`.
        let cancel_pkt = c_tx.cancel_all().expect("cancel packet");
        let _ = h_rx.handle_packet(cancel_pkt);
        assert!(!h_rx.is_active());
        assert!(!dst.path().join(format!(".silkwarp_{tid}_big.bin.swpart")).exists());
    }

    #[test]
    fn host_to_client_pull_emits_reject_io_error_when_all_paths_fail_or_empty() {
        let mut h_tx = FileSender::new(TransferDirection::HostToClient, "主控端");

        // 1. Empty path list must emit RejectIoError Ack so client never hangs waiting.
        let empty_step = h_tx.enqueue_files(Vec::new());
        assert!(empty_step.packets.iter().any(|p| matches!(
            p,
            FileTransferPacket::Ack {
                transfer_id,
                next_expected_chunk: 0,
                status: FileTransferStatus::RejectIoError,
            } if *transfer_id == TRANSFER_ID_HOST_BIT
        )));

        // 2. Non-existent path list must also emit RejectIoError Ack.
        let missing = std::env::temp_dir().join("silkwarp_definitely_missing_pull_file_987654.bin");
        let missing_step = h_tx.enqueue_files(vec![missing]);
        assert!(missing_step.packets.iter().any(|p| matches!(
            p,
            FileTransferPacket::Ack {
                transfer_id,
                next_expected_chunk: 0,
                status: FileTransferStatus::RejectIoError,
            } if *transfer_id == TRANSFER_ID_HOST_BIT
        )));

        // 3. Background PrepareError::Other (e.g. depth > 32) on last item emits RejectIoError Ack.
        let td = TempDirGuard::new("deep_pull");
        let deep_root = td.path().join("too_deep");
        let mut cur = deep_root.clone();
        for i in 0..34 {
            cur = cur.join(format!("d{i}"));
        }
        fs::create_dir_all(&cur).unwrap();
        let enq = h_tx.enqueue_files(vec![deep_root]);
        assert!(enq.packets.is_empty(), "preparing in background first");
        let mut got_reject_io = false;
        for _ in 0..200 {
            let s = h_tx.poll_outbound(Instant::now(), RouteMode::DirectLan, 10, false);
            if s.packets.iter().any(|p| matches!(
                p,
                FileTransferPacket::Ack {
                    transfer_id,
                    next_expected_chunk: 0,
                    status: FileTransferStatus::RejectIoError,
                } if *transfer_id == TRANSFER_ID_HOST_BIT
            )) {
                got_reject_io = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            got_reject_io,
            "HostToClient PrepareError::Other with empty queue must emit RejectIoError Ack"
        );
    }

    #[cfg(windows)]
    #[test]
    fn enqueue_files_rejects_ntfs_junction_early_with_link_dir_toast() {
        let td = TempDirGuard::new("junction_enq");
        let target = td.path().join("real_dir");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("a.txt"), b"hello").unwrap();
        let junction = td.path().join("dir_junction");

        let ok = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&target)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        assert!(ok, "mklink /J must succeed on Windows temp directory");

        let mut h_tx = FileSender::new(TransferDirection::HostToClient, "主控端");
        let step = h_tx.enqueue_files(vec![junction.clone()]);
        assert!(!h_tx.is_active_or_queued(), "junction must not be enqueued");
        assert!(
            step.toast.as_deref().unwrap_or("").contains("链接目录"),
            "expected link-dir toast, got: {:?}",
            step.toast
        );
        assert!(step.packets.iter().any(|p| matches!(
            p,
            FileTransferPacket::Ack {
                transfer_id,
                next_expected_chunk: 0,
                status: FileTransferStatus::RejectIoError,
            } if *transfer_id == TRANSFER_ID_HOST_BIT
        )));

        let _ = fs::remove_dir(&junction);
    }

    #[test]
    fn progress_snapshot_tracks_active_send_receive_and_clears_on_cancel() {
        let td = TempDirGuard::new("progress_snap");
        let src_file = td.path().join("sample.bin");
        let payload = vec![0x5Au8; 64 * 1024];
        fs::write(&src_file, &payload).unwrap();
        let recv_dir = td.path().join("recv");
        fs::create_dir_all(&recv_dir).unwrap();

        let mut sender = FileSender::new(TransferDirection::ClientToHost, "远端");
        let mut receiver = FileReceiver::new(recv_dir.clone());
        assert!(sender.active_progress().is_none());
        assert!(receiver.active_progress().is_none());

        let _ = sender.enqueue_files(vec![src_file]);
        // Wait briefly for Preparing -> Offering
        let mut offer_pkts = Vec::new();
        for _ in 0..200 {
            let step = sender.poll_outbound(Instant::now(), RouteMode::DirectLan, 10, false);
            if !step.packets.is_empty() {
                offer_pkts.extend(step.packets);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!offer_pkts.is_empty(), "sender must emit Offer");
        let offer_snap = sender.active_progress().expect("offering snapshot");
        assert_eq!(offer_snap.file_name, "sample.bin");
        assert_eq!(offer_snap.total_bytes, payload.len() as u64);
        assert!(offer_snap.is_upload);

        // Feed Offer to receiver -> receiver emits Ack & has active snapshot
        let out = receiver.handle_packet(offer_pkts.remove(0));
        assert!(receiver.active_progress().is_some());
        let now = Instant::now();
        for ack in out.packets {
            let _ = sender.on_packet(ack, now, 10);
        }
        // Pump one tick so sender sends chunks
        let s_step = sender.poll_outbound(Instant::now(), RouteMode::DirectLan, 10, false);
        assert!(!s_step.packets.is_empty());
        for pkt in s_step.packets.into_iter().take(2) {
            let _ = receiver.handle_packet(pkt);
        }
        let rx_snap = receiver.active_progress().expect("receiving snapshot");
        assert!(rx_snap.bytes_done > 0);
        assert_eq!(rx_snap.total_bytes, payload.len() as u64);
        assert!(!rx_snap.is_upload);

        // Cancel both sides -> snapshots immediately clear to None and emit Cancel packets
        assert!(matches!(
            sender.cancel_all(),
            Some(FileTransferPacket::Cancel { .. })
        ));
        assert!(matches!(
            receiver.cancel_active(),
            Some(FileTransferPacket::Cancel { .. })
        ));
        assert!(sender.active_progress().is_none());
        assert!(receiver.active_progress().is_none());
    }
}
