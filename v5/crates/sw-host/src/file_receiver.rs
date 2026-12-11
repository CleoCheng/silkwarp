//! Bidirectional encrypted file transfer worker for `sw-host`.
//!
//! Runs in a dedicated async task isolated from the `<0.1ms` input/NACK UDP receive hot path:
//! - Incoming (`Client -> Host`, bit 31 = `0`): reuses `sw_transport::file_transfer::FileReceiver`
//!   with dynamic per-transfer Desktop resolution (`resolve_desktop_dir(service_worker)`).
//!   When running as a Windows `LocalSystem` service worker, resolves the active interactive
//!   user's real Desktop via `WTSGetActiveConsoleSessionId` + `WTSQueryUserToken` +
//!   `SHGetKnownFolderPath(&FOLDERID_Desktop, ..., user_token)` (NEVER `systemprofile\Desktop`!),
//!   falling back to `FOLDERID_PublicDesktop` when locked.
//! - Outgoing (`Host -> Client`, bit 31 = `1`): handles `RemoteSystemAction::PullClipboardFiles`,
//!   reads remote Windows clipboard `CF_HDROP` files/folders, automatically packs folders via
//!   pure-Rust Store-mode ZIP32, and streams them back to the client with full-duplex ID isolation.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use sw_proto::file_transfer::{
    is_host_originated, FileTransferPacket, FileTransferStatus, TransferDirection,
    TRANSFER_ID_HOST_BIT,
};
use sw_proto::PacketKind;
use sw_transport::clipboard::read_clipboard_files;
use sw_transport::file_transfer::{FileReceiver, FileSender};
use sw_transport::EncryptedUdpSession;
use tokio::sync::mpsc;

/// Commands dispatched to the dedicated per-session host file transfer task.
pub enum HostFileTransferCmd {
    IncomingPacket(FileTransferPacket),
    PullClipboardFiles,
}

/// Validates that a resolved destination directory exists and is NEVER the Windows `systemprofile`
/// directory (guards `LocalSystem` services from writing user files into `System32\config\systemprofile`).
pub fn is_valid_non_systemprofile_dir(path: &Path) -> bool {
    if !path.is_dir() {
        return false;
    }
    !path
        .to_string_lossy()
        .to_ascii_lowercase()
        .contains("systemprofile")
}

#[cfg(windows)]
fn resolve_known_folder(
    folder_id: &windows::core::GUID,
    token: windows::Win32::Foundation::HANDLE,
) -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{SHGetKnownFolderPath, KF_FLAG_DEFAULT};

    unsafe {
        let pwstr = SHGetKnownFolderPath(folder_id, KF_FLAG_DEFAULT, token).ok()?;
        let resolved = if !pwstr.is_null() {
            let mut len = 0usize;
            while *pwstr.0.add(len) != 0 {
                len += 1;
            }
            let wide = std::slice::from_raw_parts(pwstr.0, len);
            Some(PathBuf::from(OsString::from_wide(wide)))
        } else {
            None
        };
        CoTaskMemFree(Some(pwstr.0.cast()));
        resolved
    }
}

/// Resolves the destination Desktop directory for incoming dragged files.
///
/// - `service_worker == true` (Windows `LocalSystem` service): queries the active console user's
///   impersonation token via `WTSQueryUserToken(WTSGetActiveConsoleSessionId())` and resolves their
///   real `FOLDERID_Desktop` (supporting OneDrive redirection), strictly refusing `systemprofile`.
///   When on a lock screen with no logged-in interactive user, falls back to `FOLDERID_PublicDesktop`
///   (`C:\Users\Public\Desktop`) and finally `std::env::temp_dir()`.
/// - `service_worker == false`: preserves standard user-mode `FOLDERID_Desktop` -> `%USERPROFILE%\Desktop`
///   -> `temp_dir()` behavior identically.
#[cfg(windows)]
pub fn resolve_desktop_dir(service_worker: bool) -> PathBuf {
    use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};
    use windows::Win32::UI::Shell::{FOLDERID_Desktop, FOLDERID_PublicDesktop};

    if service_worker {
        struct TokenGuard(HANDLE);
        impl Drop for TokenGuard {
            fn drop(&mut self) {
                if !self.0.is_invalid() && self.0 != INVALID_HANDLE_VALUE {
                    unsafe {
                        let _ = CloseHandle(self.0);
                    }
                }
            }
        }

        let sid = unsafe { WTSGetActiveConsoleSessionId() };
        if sid != 0xFFFF_FFFF {
            let mut user_token = HANDLE::default();
            if unsafe { WTSQueryUserToken(sid, &mut user_token) }.is_ok() {
                let guard = TokenGuard(user_token);
                if let Some(dir) = resolve_known_folder(&FOLDERID_Desktop, guard.0) {
                    if is_valid_non_systemprofile_dir(&dir) {
                        return dir;
                    }
                }
            }
        }
        if let Some(pub_desk) = resolve_known_folder(&FOLDERID_PublicDesktop, HANDLE::default()) {
            if is_valid_non_systemprofile_dir(&pub_desk) {
                return pub_desk;
            }
        }
        let tmp = std::env::temp_dir();
        if is_valid_non_systemprofile_dir(&tmp) {
            return tmp;
        }
        let fallback = crate::service::default_program_data_dir().join("Incoming");
        let _ = std::fs::create_dir_all(&fallback);
        return fallback;
    }

    if let Some(dir) = resolve_known_folder(&FOLDERID_Desktop, HANDLE::default()) {
        if dir.is_dir() {
            return dir;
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
pub fn resolve_desktop_dir(_service_worker: bool) -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        let p = PathBuf::from(home).join("Desktop");
        if p.is_dir() {
            return p;
        }
    }
    std::env::temp_dir()
}

async fn send_ft_packets(
    session: &EncryptedUdpSession,
    buf: &mut Vec<u8>,
    packets: Vec<FileTransferPacket>,
) {
    for pkt in packets {
        buf.clear();
        pkt.encode(buf);
        let _ = session.send_packet(PacketKind::FileTransfer, 0, buf).await;
    }
}

/// Dedicated per-session async worker handling BOTH `Client -> Host` (receive to Desktop)
/// and `Host -> Client` (`PullClipboardFiles` send back to Client) completely off the hot path.
pub async fn run_host_file_transfer_task(
    mut cmd_rx: mpsc::Receiver<HostFileTransferCmd>,
    session: Arc<EncryptedUdpSession>,
    service_worker: bool,
    shared_rtt_ms: Arc<AtomicU32>,
    shared_video_congested: Arc<AtomicBool>,
) {
    let mut receiver =
        FileReceiver::new_with_resolver(Box::new(move || resolve_desktop_dir(service_worker)));
    let mut sender = FileSender::new(TransferDirection::HostToClient, "主控端");
    let mut pkt_buf = Vec::with_capacity(1200);
    let mut poll_tick = tokio::time::interval(Duration::from_millis(8));
    poll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_idle_check = Instant::now();

    loop {
        tokio::select! {
            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    break;
                };
                match cmd {
                    HostFileTransferCmd::IncomingPacket(fp) => {
                        let now = Instant::now();
                        let rtt_ms = shared_rtt_ms.load(Ordering::Relaxed).max(4);
                        match &fp {
                            FileTransferPacket::Offer { transfer_id, .. }
                            | FileTransferPacket::Chunk { transfer_id, .. } => {
                                if !is_host_originated(*transfer_id) {
                                    let outcome = receiver.handle_packet(fp);
                                    send_ft_packets(&session, &mut pkt_buf, outcome.packets).await;
                                }
                            }
                            FileTransferPacket::Cancel { transfer_id } => {
                                if !is_host_originated(*transfer_id) {
                                    let outcome = receiver.handle_packet(fp);
                                    send_ft_packets(&session, &mut pkt_buf, outcome.packets).await;
                                } else {
                                    let step = sender.on_packet(fp, now, rtt_ms);
                                    send_ft_packets(&session, &mut pkt_buf, step.packets).await;
                                }
                            }
                            FileTransferPacket::Ack { transfer_id, .. } => {
                                if is_host_originated(*transfer_id) {
                                    let step = sender.on_packet(fp, now, rtt_ms);
                                    send_ft_packets(&session, &mut pkt_buf, step.packets).await;
                                }
                            }
                        }
                    }
                    HostFileTransferCmd::PullClipboardFiles => {
                        #[cfg(windows)]
                        if service_worker {
                            let _ = sw_capture_win::desktop::sync_thread_to_input_desktop();
                        }
                        let paths = read_clipboard_files();
                        if paths.is_empty() {
                            tracing::info!("PullClipboardFiles requested, but host clipboard has no CF_HDROP files");
                            let reply = FileTransferPacket::Ack {
                                transfer_id: TRANSFER_ID_HOST_BIT,
                                next_expected_chunk: 0,
                                status: FileTransferStatus::NoClipboardFiles,
                            };
                            send_ft_packets(&session, &mut pkt_buf, vec![reply]).await;
                        } else {
                            tracing::info!(
                                count = paths.len(),
                                "PullClipboardFiles enqueuing remote clipboard files/folders to client"
                            );
                            let step = sender.enqueue_files(paths);
                            send_ft_packets(&session, &mut pkt_buf, step.packets).await;
                        }
                    }
                }
            }
            _ = poll_tick.tick() => {
                if sender.is_active_or_queued() {
                    let rtt_ms = shared_rtt_ms.load(Ordering::Relaxed).max(4);
                    let congested = shared_video_congested.load(Ordering::Relaxed);
                    let step = sender.poll_outbound(
                        Instant::now(),
                        session.route_mode(),
                        rtt_ms,
                        congested,
                    );
                    if !step.packets.is_empty() {
                        send_ft_packets(&session, &mut pkt_buf, step.packets).await;
                    }
                }
                if last_idle_check.elapsed() >= Duration::from_secs(2) {
                    last_idle_check = Instant::now();
                    let outcome = receiver.poll_idle_timeout();
                    if !outcome.packets.is_empty() {
                        send_ft_packets(&session, &mut pkt_buf, outcome.packets).await;
                    }
                }
            }
        }
    }

    // Session ended: cancel any in-flight host->client send (deletes `.swzip.tmp`) and drop `receiver` (deletes `.swpart`).
    let _ = sender.cancel_all();
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::fs;
    use std::sync::atomic::AtomicU64;
    use sw_proto::file_transfer::{FILE_CHUNK_SIZE, MAX_FILE_TRANSFER_BYTES};
    use sw_transport::file_transfer::unique_destination_path;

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
    fn non_systemprofile_guard_rejects_systemprofile_paths_and_resolves_real_desktop() {
        assert!(!is_valid_non_systemprofile_dir(Path::new(
            r"C:\Windows\System32\config\systemprofile\Desktop"
        )));
        assert!(!is_valid_non_systemprofile_dir(Path::new(
            r"C:\WINDOWS\SYSWOW64\CONFIG\SYSTEMPROFILE\Desktop"
        )));
        let td = TempDirGuard::new("sysprof_ok");
        assert!(is_valid_non_systemprofile_dir(td.path()));

        let desktop = resolve_desktop_dir(false);
        assert!(desktop.is_dir());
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
        let offer_acks = rx
            .handle_packet(FileTransferPacket::Offer {
                transfer_id: 7,
                total_size: payload.len() as u64,
                chunk_size,
                total_chunks,
                sha256: digest,
                file_name: "../../nested/notes.txt".into(),
            })
            .packets;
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
        let done_acks = rx
            .handle_packet(FileTransferPacket::Chunk {
                transfer_id: 7,
                chunk_idx: 0,
                data: chunks[0].clone(),
            })
            .packets;
        assert_eq!(done_acks.len(), 2);
        assert_eq!(
            done_acks[0],
            FileTransferPacket::Ack {
                transfer_id: 7,
                next_expected_chunk: 4,
                status: FileTransferStatus::Complete,
            }
        );

        assert_eq!(
            fs::read(td.path().join("notes.txt")).unwrap(),
            b"existing desktop file"
        );
        assert_eq!(fs::read(td.path().join("notes (1).txt")).unwrap(), payload);
        assert!(!td.path().join(".silkwarp_7_notes.txt.swpart").exists());

        let dup_acks = rx
            .handle_packet(FileTransferPacket::Offer {
                transfer_id: 7,
                total_size: payload.len() as u64,
                chunk_size,
                total_chunks,
                sha256: digest,
                file_name: "notes.txt".into(),
            })
            .packets;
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

        let empty_acks = rx
            .handle_packet(FileTransferPacket::Offer {
                transfer_id: 1,
                total_size: 0,
                chunk_size: FILE_CHUNK_SIZE,
                total_chunks: 0,
                sha256: sha256_bytes(b""),
                file_name: "empty.txt".into(),
            })
            .packets;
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

        let big_acks = rx
            .handle_packet(FileTransferPacket::Offer {
                transfer_id: 2,
                total_size: MAX_FILE_TRANSFER_BYTES + 1,
                chunk_size: FILE_CHUNK_SIZE,
                total_chunks: 600_000,
                sha256: [0u8; 32],
                file_name: "huge.bin".into(),
            })
            .packets;
        assert_eq!(
            big_acks,
            vec![FileTransferPacket::Ack {
                transfer_id: 2,
                next_expected_chunk: 0,
                status: FileTransferStatus::RejectTooLarge,
            }]
        );

        let _ = rx.handle_packet(FileTransferPacket::Offer {
            transfer_id: 3,
            total_size: 5,
            chunk_size: FILE_CHUNK_SIZE,
            total_chunks: 1,
            sha256: [0xFF; 32],
            file_name: "bad.bin".into(),
        });
        let bad_acks = rx
            .handle_packet(FileTransferPacket::Chunk {
                transfer_id: 3,
                chunk_idx: 0,
                data: b"hello".to_vec(),
            })
            .packets;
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
            let bad_chunks = rx
                .handle_packet(FileTransferPacket::Offer {
                    transfer_id: 9,
                    total_size: 200_000,
                    chunk_size: FILE_CHUNK_SIZE,
                    total_chunks: 200,
                    sha256: [0u8; 32],
                    file_name: "bad_chunks.bin".into(),
                })
                .packets;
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

            for idx in 1..150u32 {
                let _ = rx.handle_packet(FileTransferPacket::Chunk {
                    transfer_id: 10,
                    chunk_idx: idx,
                    data: vec![1u8; 16],
                });
            }
            assert!(rx.active_reorder_len() <= 64);

            let cancel_acks = rx
                .handle_packet(FileTransferPacket::Cancel { transfer_id: 10 })
                .packets;
            assert_eq!(
                cancel_acks,
                vec![FileTransferPacket::Ack {
                    transfer_id: 10,
                    next_expected_chunk: 0,
                    status: FileTransferStatus::Cancelled,
                }]
            );
            assert!(!part_cancel.exists());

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

        assert!(!part_drop.exists());
    }
}
