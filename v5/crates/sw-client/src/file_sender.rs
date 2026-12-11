//! Client-side bidirectional file transfer helpers for `sw-client`.
//!
//! Re-exports the shared `sw_transport::file_transfer` engine (`FileSender` with automatic
//! folder ZIP32 packing + `FileReceiver` with incremental SHA-256 & RAII `.swpart` cleanup)
//! and resolves the local pull destination `%USERPROFILE%\Downloads\SilkWarp\`.

use std::path::PathBuf;
use sw_proto::file_transfer::FileTransferStatus;
pub use sw_transport::file_transfer::{
    FileReceiver, FileReceiverEvent, FileReceiverOutcome, FileSender, FileSenderStep,
};

/// Resolves the local client download folder (`<Downloads>\SilkWarp\`) for files/folders
/// pulled from the remote host clipboard.
#[cfg(windows)]
pub fn resolve_downloads_silkwarp_dir() -> PathBuf {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_Downloads, SHGetKnownFolderPath, KF_FLAG_DEFAULT};

    unsafe {
        if let Ok(pwstr) = SHGetKnownFolderPath(&FOLDERID_Downloads, KF_FLAG_DEFAULT, None) {
            let resolved = if !pwstr.is_null() {
                let mut len = 0usize;
                while *pwstr.0.add(len) != 0 {
                    len += 1;
                }
                let wide = std::slice::from_raw_parts(pwstr.0, len);
                let base = PathBuf::from(OsString::from_wide(wide));
                if !base.as_os_str().is_empty() {
                    Some(base.join("SilkWarp"))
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
        if !profile.trim().is_empty() {
            return PathBuf::from(profile).join("Downloads").join("SilkWarp");
        }
    }
    std::env::temp_dir().join("SilkWarp")
}

#[cfg(not(windows))]
pub fn resolve_downloads_silkwarp_dir() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home).join("Downloads").join("SilkWarp");
        }
    }
    std::env::temp_dir().join("SilkWarp")
}

/// Formats a `FileReceiverEvent` from a `Host -> Client` pull into a concise HUD toast message.
pub fn format_receiver_event_toast(ev: &FileReceiverEvent) -> String {
    match ev {
        FileReceiverEvent::Started { file_name, .. } => format!("📥 开始拉取：{file_name}"),
        FileReceiverEvent::Progress {
            file_name, percent, ..
        } => format!("📥 拉取中 {file_name} · {percent}%"),
        FileReceiverEvent::Completed { file_name, .. } => {
            format!("✓ 已保存到 Downloads\\SilkWarp\\{file_name}")
        }
        FileReceiverEvent::Failed {
            file_name, status, ..
        } => match status {
            FileTransferStatus::RejectTooLarge => format!("⚠ 远端文件超过 512 MB 上限：{file_name}"),
            FileTransferStatus::RejectHashMismatch => {
                format!("⚠ 拉取校验失败（SHA-256 不一致）：{file_name}")
            }
            _ => format!("⚠ 保存拉取文件失败：{file_name}"),
        },
        FileReceiverEvent::Cancelled { file_name, .. } => format!("已取消拉取：{file_name}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::{Duration, Instant};
    use sw_proto::file_transfer::{FileTransferPacket, TransferDirection};
    use sw_transport::file_transfer::compute_file_sha256;
    use sw_transport::RouteMode;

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
        panic!("expected Offer after background preparation");
    }

    #[test]
    fn downloads_silkwarp_dir_resolves_with_silkwarp_leaf() {
        let dir = resolve_downloads_silkwarp_dir();
        assert_eq!(
            dir.file_name().and_then(|n| n.to_str()),
            Some("SilkWarp")
        );
    }

    #[test]
    fn sender_accepts_folders_as_zip_and_rejects_missing_files() {
        let td = TempDirGuard::new("folder_pack");
        let sub = td.0.join("报表目录");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("a.txt"), b"folder content").unwrap();

        let mut sender = FileSender::new(TransferDirection::ClientToHost, "远端桌面");
        let step = sender.enqueue_files(vec![td.0.join("missing.bin"), sub]);
        assert!(sender.is_active_or_queued());
        assert!(step.toast.as_deref().unwrap_or("").contains("正在打包文件夹"));

        let offer = wait_for_offer(&mut sender);
        match offer {
            FileTransferPacket::Offer {
                file_name,
                total_size,
                ..
            } => {
                assert_eq!(file_name, "报表目录.zip");
                assert!(total_size > 22);
            }
            other => panic!("expected Offer for packed folder zip, got {other:?}"),
        }
        let _ = sender.cancel_all();
    }

    #[test]
    fn sender_streams_chunks_respects_tick_cap_retransmits_on_dup_ack_and_completes() {
        let td = TempDirGuard::new("stream");
        let file_path = td.0.join("sample.bin");
        let payload: Vec<u8> = (0..10_000u32).map(|i| ((i * 17) & 0xFF) as u8).collect();
        fs::write(&file_path, &payload).unwrap();

        let mut sender = FileSender::new(TransferDirection::ClientToHost, "远端桌面");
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

        let s1 = sender.poll_outbound(t0 + Duration::from_millis(5), RouteMode::DirectLan, 20, false);
        assert_eq!(s1.packets.len(), 6);
        assert!(matches!(
            s1.packets[0],
            FileTransferPacket::Chunk { chunk_idx: 0, .. }
        ));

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

        let mut sender = FileSender::new(TransferDirection::ClientToHost, "远端桌面");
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

        assert_eq!(
            sender.cancel_all(),
            Some(FileTransferPacket::Cancel { transfer_id: tid2 })
        );
        assert!(!sender.is_active_or_queued());
    }

    #[test]
    fn sender_throttles_pacing_rate_under_video_congestion_and_respects_cancel_flag() {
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

        let td = TempDirGuard::new("hash_cancel");
        let file_path = td.0.join("large.bin");
        fs::write(&file_path, vec![0x5Au8; 256 * 1024]).unwrap();

        let cancelled = AtomicBool::new(true);
        let err = compute_file_sha256(&file_path, &cancelled)
            .expect_err("cancelled SHA-256 computation must abort");
        assert_eq!(err.kind(), std::io::ErrorKind::Interrupted);
    }
}
