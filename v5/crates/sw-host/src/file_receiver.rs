//! Encrypted drag-and-drop file receiver state machine for `sw-host`.
//!
//! Runs in a dedicated async task isolated from the `<0.1ms` input/NACK UDP receive hot path:
//! - Resolves the true Windows Desktop folder via `SHGetKnownFolderPath(&FOLDERID_Desktop)`
//!   (handles OneDrive Desktop redirection cleanly) with `%USERPROFILE%\Desktop` fallback.
//! - Double-sanitizes filenames via `sw_proto::file_transfer::sanitize_file_name`.
//! - Writes incoming chunks sequentially to `<Desktop>/.silkwarp_<id>_<name>.swpart` through a
//!   64 KiB `BufWriter` with a bounded 64-chunk out-of-order `BTreeMap` buffer (64 KiB OOM cap)
//!   and incremental SHA-256 hashing.
//! - On completion: flushes & drops the OS file handle before verifying SHA-256 and atomically
//!   renaming into a non-overwriting path (`name (1).ext`).
//! - RAII `Drop` + `Cancel` + 30s idle timeout guarantee zero leftover `.swpart` files on disconnect.

use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use sw_proto::file_transfer::{
    sanitize_file_name, FileTransferPacket, FileTransferStatus, MAX_FILE_TRANSFER_BYTES,
};
use sw_proto::PacketKind;
use sw_transport::EncryptedUdpSession;
use tokio::sync::mpsc;

const MAX_REORDER_CHUNKS: usize = 64;
const ACK_EVERY_CHUNKS: u32 = 8;
const ACK_MAX_INTERVAL: Duration = Duration::from_millis(80);
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const COMPLETED_CACHE_TTL: Duration = Duration::from_secs(10);

/// Resolves the current user's real Desktop directory (including OneDrive-redirected desktops).
#[cfg(windows)]
pub fn resolve_desktop_dir() -> PathBuf {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_Desktop, SHGetKnownFolderPath, KF_FLAG_DEFAULT};

    unsafe {
        if let Ok(pwstr) = SHGetKnownFolderPath(&FOLDERID_Desktop, KF_FLAG_DEFAULT, None) {
            let resolved = if !pwstr.is_null() {
                let mut len = 0usize;
                while *pwstr.0.add(len) != 0 {
                    len += 1;
                }
                let wide = std::slice::from_raw_parts(pwstr.0, len);
                let path = PathBuf::from(OsString::from_wide(wide));
                if path.is_dir() {
                    Some(path)
                } else {
                    None
                }
            } else {
                None
            };
            CoTaskMemFree(Some(pwstr.0.cast()));
            if let Some(dir) = resolved {
                return dir;
            }
        }
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let p = PathBuf::from(profile).join("Desktop");
        if p.is_dir() {
            return p;
        }
    }
    std::env::temp_dir()
}

#[cfg(not(windows))]
pub fn resolve_desktop_dir() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        let p = PathBuf::from(home).join("Desktop");
        if p.is_dir() {
            return p;
        }
    }
    std::env::temp_dir()
}

/// Computes a non-overwriting destination path inside `dir` (`foo.pdf` -> `foo (1).pdf` -> `foo (2).pdf`).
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

struct ActiveIncoming {
    transfer_id: u32,
    file_name: String,
    part_path: PathBuf,
    total_size: u64,
    chunk_size: u16,
    total_chunks: u32,
    expected_sha256: [u8; 32],
    writer: Option<BufWriter<File>>,
    hasher: Sha256,
    bytes_written: u64,
    next_expected_chunk: u32,
    reorder_buf: BTreeMap<u32, Vec<u8>>,
    chunks_since_ack: u32,
    last_ack_at: Instant,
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
    target_dir: PathBuf,
    active: Option<ActiveIncoming>,
    /// Recent completion cache `(transfer_id, total_chunks, completed_at)` to answer late retransmits idempotently.
    last_completed: Option<(u32, u32, Instant)>,
}

impl FileReceiver {
    pub fn new(target_dir: PathBuf) -> Self {
        Self {
            target_dir,
            active: None,
            last_completed: None,
        }
    }

    pub fn handle_packet(&mut self, pkt: FileTransferPacket) -> Vec<FileTransferPacket> {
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
            FileTransferPacket::Ack { .. } => Vec::new(),
        }
    }

    pub fn poll_idle_timeout(&mut self) -> Vec<FileTransferPacket> {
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
                return vec![FileTransferPacket::Ack {
                    transfer_id: inc.transfer_id,
                    next_expected_chunk: inc.next_expected_chunk,
                    status: FileTransferStatus::Cancelled,
                }];
            }
        }
        Vec::new()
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
    ) -> Vec<FileTransferPacket> {
        if let Some((cid, ctotal, at)) = self.last_completed {
            if cid == transfer_id && now.saturating_duration_since(at) < COMPLETED_CACHE_TTL {
                return vec![FileTransferPacket::Ack {
                    transfer_id,
                    next_expected_chunk: ctotal,
                    status: FileTransferStatus::Complete,
                }];
            }
        }
        if let Some(inc) = self.active.as_mut() {
            if inc.transfer_id == transfer_id {
                inc.last_activity_at = now;
                return vec![FileTransferPacket::Ack {
                    transfer_id,
                    next_expected_chunk: inc.next_expected_chunk,
                    status: FileTransferStatus::Accept,
                }];
            }
        }
        if total_size > MAX_FILE_TRANSFER_BYTES {
            tracing::warn!(transfer_id, total_size, "Rejecting oversized drag-and-drop file offer");
            return vec![FileTransferPacket::Ack {
                transfer_id,
                next_expected_chunk: 0,
                status: FileTransferStatus::RejectTooLarge,
            }];
        }
        if chunk_size == 0 || chunk_size > 4096 {
            return vec![FileTransferPacket::Ack {
                transfer_id,
                next_expected_chunk: 0,
                status: FileTransferStatus::RejectIoError,
            }];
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
            return vec![FileTransferPacket::Ack {
                transfer_id,
                next_expected_chunk: 0,
                status: FileTransferStatus::RejectIoError,
            }];
        }
        let Some(safe_name) = sanitize_file_name(&file_name) else {
            tracing::warn!(transfer_id, raw = %file_name, "Rejecting unsafe file name");
            return vec![FileTransferPacket::Ack {
                transfer_id,
                next_expected_chunk: 0,
                status: FileTransferStatus::RejectIoError,
            }];
        };

        // Drop any previous unfinished transfer first so its `.swpart` is cleanly deleted.
        let _ = self.active.take();

        if let Err(err) = fs::create_dir_all(&self.target_dir) {
            tracing::warn!(%err, dir = %self.target_dir.display(), "Failed to ensure file transfer target dir");
            return vec![FileTransferPacket::Ack {
                transfer_id,
                next_expected_chunk: 0,
                status: FileTransferStatus::RejectIoError,
            }];
        }

        let part_path = self
            .target_dir
            .join(format!(".silkwarp_{transfer_id}_{safe_name}.swpart"));
        let file = match File::create(&part_path) {
            Ok(f) => f,
            Err(err) => {
                tracing::warn!(%err, path = %part_path.display(), "Failed to create .swpart file");
                return vec![FileTransferPacket::Ack {
                    transfer_id,
                    next_expected_chunk: 0,
                    status: FileTransferStatus::RejectIoError,
                }];
            }
        };

        tracing::info!(
            transfer_id,
            file = %safe_name,
            total_size,
            total_chunks,
            "Accepted incoming encrypted drag-and-drop file offer"
        );

        self.active = Some(ActiveIncoming {
            transfer_id,
            file_name: safe_name,
            part_path,
            total_size,
            chunk_size,
            total_chunks,
            expected_sha256: sha256,
            writer: Some(BufWriter::with_capacity(64 * 1024, file)),
            hasher: Sha256::new(),
            bytes_written: 0,
            next_expected_chunk: 0,
            reorder_buf: BTreeMap::new(),
            chunks_since_ack: 0,
            last_ack_at: now,
            last_activity_at: now,
            completed: false,
        });

        if total_chunks == 0 {
            return self.finalize_active(now);
        }

        vec![FileTransferPacket::Ack {
            transfer_id,
            next_expected_chunk: 0,
            status: FileTransferStatus::Accept,
        }]
    }

    fn on_chunk(
        &mut self,
        now: Instant,
        transfer_id: u32,
        chunk_idx: u32,
        data: Vec<u8>,
    ) -> Vec<FileTransferPacket> {
        if let Some((cid, ctotal, at)) = self.last_completed {
            if cid == transfer_id && now.saturating_duration_since(at) < COMPLETED_CACHE_TTL {
                return vec![FileTransferPacket::Ack {
                    transfer_id,
                    next_expected_chunk: ctotal,
                    status: FileTransferStatus::Complete,
                }];
            }
        }
        let Some(inc) = self.active.as_mut() else {
            return Vec::new();
        };
        if inc.transfer_id != transfer_id {
            return Vec::new();
        }
        inc.last_activity_at = now;

        if chunk_idx >= inc.total_chunks || data.len() > usize::from(inc.chunk_size) {
            return Vec::new();
        }

        if chunk_idx < inc.next_expected_chunk {
            if now.saturating_duration_since(inc.last_ack_at) >= ACK_MAX_INTERVAL {
                inc.last_ack_at = now;
                return vec![FileTransferPacket::Ack {
                    transfer_id,
                    next_expected_chunk: inc.next_expected_chunk,
                    status: FileTransferStatus::Progress,
                }];
            }
            return Vec::new();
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
                return vec![FileTransferPacket::Ack {
                    transfer_id,
                    next_expected_chunk: inc.next_expected_chunk,
                    status: FileTransferStatus::Progress,
                }];
            }
            return Vec::new();
        }

        // In-order chunk arrived: write sequentially and flush any buffered contiguous successors.
        if Self::write_chunk_to_active(inc, &data).is_err() {
            let tid = inc.transfer_id;
            let next_exp = inc.next_expected_chunk;
            let _ = self.active.take();
            return vec![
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
            ];
        }

        while let Some(buffered) = inc.reorder_buf.remove(&inc.next_expected_chunk) {
            if Self::write_chunk_to_active(inc, &buffered).is_err() {
                let tid = inc.transfer_id;
                let next_exp = inc.next_expected_chunk;
                let _ = self.active.take();
                return vec![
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
                ];
            }
        }

        if inc.next_expected_chunk == inc.total_chunks {
            return self.finalize_active(now);
        }

        if inc.chunks_since_ack >= ACK_EVERY_CHUNKS
            || now.saturating_duration_since(inc.last_ack_at) >= ACK_MAX_INTERVAL
        {
            inc.chunks_since_ack = 0;
            inc.last_ack_at = now;
            return vec![FileTransferPacket::Ack {
                transfer_id,
                next_expected_chunk: inc.next_expected_chunk,
                status: FileTransferStatus::Progress,
            }];
        }
        Vec::new()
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

    fn finalize_active(&mut self, now: Instant) -> Vec<FileTransferPacket> {
        let Some(mut inc) = self.active.take() else {
            return Vec::new();
        };
        let tid = inc.transfer_id;
        let total_chunks = inc.total_chunks;

        // Flush and explicitly drop the file handle before verifying & renaming on Windows.
        if let Some(mut w) = inc.writer.take() {
            if let Err(err) = w.flush() {
                tracing::warn!(%err, transfer_id = tid, "Failed to flush .swpart before rename");
                drop(w);
                return vec![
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
                ];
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
            return vec![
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
            ];
        }

        let dest_path = unique_destination_path(&self.target_dir, &inc.file_name);
        match fs::rename(&inc.part_path, &dest_path) {
            Ok(()) => {
                inc.completed = true;
                self.last_completed = Some((tid, total_chunks, now));
                tracing::info!(
                    transfer_id = tid,
                    bytes = inc.total_size,
                    dest = %dest_path.display(),
                    "Completed encrypted file transfer to Desktop"
                );
                vec![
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
                ]
            }
            Err(err) => {
                tracing::warn!(
                    %err,
                    src = %inc.part_path.display(),
                    dst = %dest_path.display(),
                    "Failed to atomically rename .swpart to Desktop"
                );
                vec![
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
                ]
            }
        }
    }

    fn on_cancel(&mut self, transfer_id: u32) -> Vec<FileTransferPacket> {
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
            }
            return vec![FileTransferPacket::Ack {
                transfer_id,
                next_expected_chunk: 0,
                status: FileTransferStatus::Cancelled,
            }];
        }
        Vec::new()
    }
}

/// Dedicated async worker processing `PacketKind::FileTransfer` off the input/NACK hot path.
pub async fn run_file_receiver_task(
    mut rx: mpsc::Receiver<FileTransferPacket>,
    session: Arc<EncryptedUdpSession>,
) {
    let mut receiver = FileReceiver::new(resolve_desktop_dir());
    let mut ack_buf = Vec::with_capacity(16);
    let mut idle_tick = tokio::time::interval(Duration::from_secs(2));
    idle_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        let replies = tokio::select! {
            maybe_pkt = rx.recv() => {
                match maybe_pkt {
                    Some(pkt) => receiver.handle_packet(pkt),
                    None => break,
                }
            }
            _ = idle_tick.tick() => {
                receiver.poll_idle_timeout()
            }
        };
        for reply in replies {
            ack_buf.clear();
            reply.encode(&mut ack_buf);
            let _ = session
                .send_packet(PacketKind::FileTransfer, 0, &ack_buf)
                .await;
        }
    }
    // Dropping `receiver` here automatically drops any unfinished `ActiveIncoming` and removes `.swpart`.
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use sw_proto::file_transfer::FILE_CHUNK_SIZE;

    static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(tag: &str) -> Self {
            let id = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "silkwarp_ft_rx_{}_{}_{}",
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

    fn sha256_bytes(data: &[u8]) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(data);
        h.finalize().into()
    }

    #[test]
    fn unique_destination_path_avoids_overwriting_existing_files() {
        let td = TempDirGuard::new("unique");
        let p0 = unique_destination_path(td.path(), "report.pdf");
        assert_eq!(p0, td.path().join("report.pdf"));
        fs::write(&p0, b"v0").unwrap();

        let p1 = unique_destination_path(td.path(), "report.pdf");
        assert_eq!(p1, td.path().join("report (1).pdf"));
        fs::write(&p1, b"v1").unwrap();

        let p2 = unique_destination_path(td.path(), "report.pdf");
        assert_eq!(p2, td.path().join("report (2).pdf"));

        let no_ext = td.path().join("README");
        fs::write(&no_ext, b"a").unwrap();
        assert_eq!(
            unique_destination_path(td.path(), "README"),
            td.path().join("README (1)")
        );
    }

    #[test]
    fn receiver_reassembles_out_of_order_chunks_verifies_sha256_and_renames_without_overwrite() {
        let td = TempDirGuard::new("ooo");
        fs::write(td.path().join("notes.txt"), b"existing desktop file").unwrap();

        let payload: Vec<u8> = (0..3500u32).map(|i| ((i * 31) & 0xFF) as u8).collect();
        let digest = sha256_bytes(&payload);
        let chunk_size = FILE_CHUNK_SIZE;
        let total_chunks = payload.len().div_ceil(usize::from(chunk_size)) as u32;
        assert_eq!(total_chunks, 4);

        let mut rx = FileReceiver::new(td.path().to_path_buf());
        let offer_acks = rx.handle_packet(FileTransferPacket::Offer {
            transfer_id: 7,
            total_size: payload.len() as u64,
            chunk_size,
            total_chunks,
            sha256: digest,
            file_name: "../../nested/notes.txt".into(),
        });
        assert_eq!(
            offer_acks,
            vec![FileTransferPacket::Ack {
                transfer_id: 7,
                next_expected_chunk: 0,
                status: FileTransferStatus::Accept,
            }]
        );

        let chunks: Vec<Vec<u8>> = payload
            .chunks(usize::from(chunk_size))
            .map(|c| c.to_vec())
            .collect();
        // Send chunks out of order: 2, 1, 3, then 0 to trigger cascade drain + finalize!
        let _ = rx.handle_packet(FileTransferPacket::Chunk {
            transfer_id: 7,
            chunk_idx: 2,
            data: chunks[2].clone(),
        });
        let _ = rx.handle_packet(FileTransferPacket::Chunk {
            transfer_id: 7,
            chunk_idx: 1,
            data: chunks[1].clone(),
        });
        let _ = rx.handle_packet(FileTransferPacket::Chunk {
            transfer_id: 7,
            chunk_idx: 3,
            data: chunks[3].clone(),
        });
        let done_acks = rx.handle_packet(FileTransferPacket::Chunk {
            transfer_id: 7,
            chunk_idx: 0,
            data: chunks[0].clone(),
        });
        assert_eq!(done_acks.len(), 2);
        assert_eq!(
            done_acks[0],
            FileTransferPacket::Ack {
                transfer_id: 7,
                next_expected_chunk: 4,
                status: FileTransferStatus::Complete,
            }
        );

        // Original file untouched; new file placed at "notes (1).txt"; zero `.swpart` left.
        assert_eq!(fs::read(td.path().join("notes.txt")).unwrap(), b"existing desktop file");
        assert_eq!(fs::read(td.path().join("notes (1).txt")).unwrap(), payload);
        assert!(!td.path().join(".silkwarp_7_notes.txt.swpart").exists());

        // Late duplicate Offer hits 10s completion cache idempotently.
        let dup_acks = rx.handle_packet(FileTransferPacket::Offer {
            transfer_id: 7,
            total_size: payload.len() as u64,
            chunk_size,
            total_chunks,
            sha256: digest,
            file_name: "notes.txt".into(),
        });
        assert_eq!(
            dup_acks,
            vec![FileTransferPacket::Ack {
                transfer_id: 7,
                next_expected_chunk: 4,
                status: FileTransferStatus::Complete,
            }]
        );
    }

    #[test]
    fn receiver_handles_zero_byte_file_and_rejects_oversized_or_corrupt_hash() {
        let td = TempDirGuard::new("edge");
        let mut rx = FileReceiver::new(td.path().to_path_buf());

        // 1. 0-byte empty file completes directly on Offer.
        let empty_acks = rx.handle_packet(FileTransferPacket::Offer {
            transfer_id: 1,
            total_size: 0,
            chunk_size: FILE_CHUNK_SIZE,
            total_chunks: 0,
            sha256: sha256_bytes(b""),
            file_name: "empty.txt".into(),
        });
        assert_eq!(empty_acks.len(), 2);
        assert_eq!(
            empty_acks[0],
            FileTransferPacket::Ack {
                transfer_id: 1,
                next_expected_chunk: 0,
                status: FileTransferStatus::Complete,
            }
        );
        assert_eq!(fs::read(td.path().join("empty.txt")).unwrap(), b"");

        // 2. Oversized (> 512 MiB) Offer is rejected immediately.
        let big_acks = rx.handle_packet(FileTransferPacket::Offer {
            transfer_id: 2,
            total_size: MAX_FILE_TRANSFER_BYTES + 1,
            chunk_size: FILE_CHUNK_SIZE,
            total_chunks: 600_000,
            sha256: [0u8; 32],
            file_name: "huge.bin".into(),
        });
        assert_eq!(
            big_acks,
            vec![FileTransferPacket::Ack {
                transfer_id: 2,
                next_expected_chunk: 0,
                status: FileTransferStatus::RejectTooLarge,
            }]
        );

        // 3. Corrupt SHA-256 rejects and deletes `.swpart` without creating target file.
        let _ = rx.handle_packet(FileTransferPacket::Offer {
            transfer_id: 3,
            total_size: 5,
            chunk_size: FILE_CHUNK_SIZE,
            total_chunks: 1,
            sha256: [0xFF; 32],
            file_name: "bad.bin".into(),
        });
        let bad_acks = rx.handle_packet(FileTransferPacket::Chunk {
            transfer_id: 3,
            chunk_idx: 0,
            data: b"hello".to_vec(),
        });
        assert_eq!(bad_acks.len(), 2);
        assert_eq!(
            bad_acks[0],
            FileTransferPacket::Ack {
                transfer_id: 3,
                next_expected_chunk: 1,
                status: FileTransferStatus::RejectHashMismatch,
            }
        );
        assert!(!td.path().join("bad.bin").exists());
        assert!(!td.path().join(".silkwarp_3_bad.bin.swpart").exists());
    }

    #[test]
    fn receiver_cleans_swpart_on_cancel_and_disconnect_drop_and_caps_reorder_buffer() {
        let td = TempDirGuard::new("cleanup");
        let part_cancel = td.path().join(".silkwarp_10_cancel.bin.swpart");
        let part_drop = td.path().join(".silkwarp_11_drop.bin.swpart");

        {
            let mut rx = FileReceiver::new(td.path().to_path_buf());
            // Inconsistent total_chunks vs total_size must be rejected cleanly.
            let bad_chunks = rx.handle_packet(FileTransferPacket::Offer {
                transfer_id: 9,
                total_size: 200_000,
                chunk_size: FILE_CHUNK_SIZE,
                total_chunks: 200,
                sha256: [0u8; 32],
                file_name: "bad_chunks.bin".into(),
            });
            assert_eq!(
                bad_chunks,
                vec![FileTransferPacket::Ack {
                    transfer_id: 9,
                    next_expected_chunk: 0,
                    status: FileTransferStatus::RejectIoError,
                }]
            );

            let _ = rx.handle_packet(FileTransferPacket::Offer {
                transfer_id: 10,
                total_size: 200 * u64::from(FILE_CHUNK_SIZE),
                chunk_size: FILE_CHUNK_SIZE,
                total_chunks: 200,
                sha256: [0u8; 32],
                file_name: "cancel.bin".into(),
            });
            assert!(part_cancel.exists());

            // Flood out-of-order chunks past window cap -> must stay bounded <= MAX_REORDER_CHUNKS!
            for idx in 1..150u32 {
                let _ = rx.handle_packet(FileTransferPacket::Chunk {
                    transfer_id: 10,
                    chunk_idx: idx,
                    data: vec![1u8; 16],
                });
            }
            assert!(rx.active.as_ref().unwrap().reorder_buf.len() <= MAX_REORDER_CHUNKS);

            let cancel_acks = rx.handle_packet(FileTransferPacket::Cancel { transfer_id: 10 });
            assert_eq!(
                cancel_acks,
                vec![FileTransferPacket::Ack {
                    transfer_id: 10,
                    next_expected_chunk: 0,
                    status: FileTransferStatus::Cancelled,
                }]
            );
            assert!(!part_cancel.exists());

            // Start another transfer and drop `rx` (simulating sudden disconnect).
            let _ = rx.handle_packet(FileTransferPacket::Offer {
                transfer_id: 11,
                total_size: 4096,
                chunk_size: FILE_CHUNK_SIZE,
                total_chunks: 4,
                sha256: [0u8; 32],
                file_name: "drop.bin".into(),
            });
            assert!(part_drop.exists());
        }

        // RAII Drop must have closed handle and deleted `.swpart`.
        assert!(!part_drop.exists());
    }
}
