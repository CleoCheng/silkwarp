//! Cross-platform file path / symlink security validation, 48 kHz microphone DTX + IMA-ADPCM
//! packetization, and per-session clipboard PNG & bidirectional file transfer state machine.

use crate::types::{
    speed_mbps_to_bps, CallbackGuard, MicTxState, SendUserData, SwClientCallbacksEx,
    SW_ERR_INVALID_ARG, SW_ERR_IO, SW_ERR_PATH_REJECTED, SW_ERR_TOO_LARGE, SW_FT_DIR_DOWNLOAD,
    SW_FT_DIR_UPLOAD, SW_FT_STATE_ACTIVE, SW_FT_STATE_CANCELLED, SW_FT_STATE_COMPLETED,
    SW_FT_STATE_FAILED, SW_FT_STATE_NO_FILES, SW_FT_STATE_OFFERING, SW_FT_STATE_PREPARING,
    SW_MIC_FRAME_SAMPLES, SW_MIC_SAMPLE_RATE_HZ,
};
use std::ffi::CString;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use sw_proto::{
    audio::{encode_ima_adpcm, AudioCodec, AudioFramePacket},
    clipboard_image::{ClipboardImageAssembler, ClipboardImageChunk},
    file_transfer::{
        is_host_originated, sanitize_file_name, FileTransferPacket, FileTransferStatus,
        TransferDirection, MAX_FILE_TRANSFER_BYTES, TRANSFER_ID_HOST_BIT,
    },
    PacketKind,
};
use sw_transport::{
    clipboard::ClipboardImageTxQueue,
    file_transfer::{FileReceiver, FileReceiverEvent, FileSender},
    EncryptedUdpSession,
};

/// Cross-platform symlink / Windows NTFS reparse-point detector (zero Windows crate deps).
pub(crate) fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

pub(crate) fn default_download_dir() -> PathBuf {
    #[cfg(windows)]
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let trimmed = profile.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("Downloads").join("SilkWarp");
        }
    }
    #[cfg(not(windows))]
    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("Downloads").join("SilkWarp");
        }
    }
    std::env::temp_dir().join("SilkWarpDownloads")
}

/// Validates and ensures the local download directory used by incoming `Host -> Client` transfers.
pub(crate) fn validate_download_dir(raw: &str) -> Result<PathBuf, i32> {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return Err(SW_ERR_INVALID_ARG);
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SW_ERR_INVALID_ARG);
    }
    verify_download_dir_for_offer(Path::new(trimmed))
}

/// Re-validates a download directory (both custom and default) via `symlink_metadata` right before
/// accepting an inbound `Host -> Client` file transfer Offer, rejecting symlinks, NTFS junctions /
/// reparse points, relative paths, and parent-dir traversal.
pub(crate) fn verify_download_dir_for_offer(path: &Path) -> Result<PathBuf, i32> {
    if !path.is_absolute() {
        return Err(SW_ERR_PATH_REJECTED);
    }
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(SW_ERR_PATH_REJECTED);
    }

    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if is_symlink_or_reparse(&meta) || !meta.is_dir() {
                return Err(SW_ERR_PATH_REJECTED);
            }
        }
        Err(_) => {
            // Walk up to the nearest existing ancestor and verify it is a real directory,
            // never a symlink / NTFS junction / reparse point.
            let mut ancestor = path.parent();
            while let Some(a) = ancestor {
                if let Ok(meta) = fs::symlink_metadata(a) {
                    if is_symlink_or_reparse(&meta) || !meta.is_dir() {
                        return Err(SW_ERR_PATH_REJECTED);
                    }
                    break;
                }
                ancestor = a.parent();
            }
            fs::create_dir_all(path).map_err(|_| SW_ERR_IO)?;
            let created_meta = fs::symlink_metadata(path).map_err(|_| SW_ERR_IO)?;
            if is_symlink_or_reparse(&created_meta) || !created_meta.is_dir() {
                return Err(SW_ERR_PATH_REJECTED);
            }
        }
    }

    let canon = fs::canonicalize(path).map_err(|_| SW_ERR_IO)?;
    let canon_meta = fs::symlink_metadata(&canon).map_err(|_| SW_ERR_IO)?;
    if is_symlink_or_reparse(&canon_meta) || !canon_meta.is_dir() {
        return Err(SW_ERR_PATH_REJECTED);
    }
    Ok(canon)
}

/// Explicitly rejects raw inbound `Host -> Client` file transfer filenames containing path
/// traversal or path/stream separators (`..`, `/`, `\`, `:`, `\0`) or control characters.
pub(crate) fn is_unsafe_inbound_offer_filename(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.is_empty()
        || trimmed == "."
        || raw.contains("..")
        || raw.contains('/')
        || raw.contains('\\')
        || raw.contains(':')
        || raw.contains('\0')
        || raw.chars().any(char::is_control)
}

/// Inspects raw wire bytes of a `PacketKind::FileTransfer` payload BEFORE `FileTransferPacket::decode`
/// strips prefixes via `sanitize_file_name`. Returns `Some(transfer_id)` if this is a
/// host-originated `Offer` (`tag == 1`) carrying an unsafe raw filename (containing `..`, `/`,
/// `\`, `:`, `\0`, control chars, invalid UTF-8, or empty/`.` name) that MUST be rejected explicitly.
pub(crate) fn inspect_unsafe_raw_offer_name(body: &[u8]) -> Option<u32> {
    const TAG_OFFER: u8 = 1;
    if body.len() < 53 || body[0] != TAG_OFFER {
        return None;
    }
    let transfer_id = u32::from_le_bytes([body[1], body[2], body[3], body[4]]);
    if !is_host_originated(transfer_id) {
        return None;
    }
    let nlen = usize::from(u16::from_le_bytes([body[51], body[52]]));
    if body.len() < 53 + nlen {
        return None;
    }
    let raw_bytes = &body[53..53 + nlen];
    match std::str::from_utf8(raw_bytes) {
        Ok(raw_str) if !is_unsafe_inbound_offer_filename(raw_str) => None,
        _ => Some(transfer_id),
    }
}

/// Validates a local regular file or directory path for `sw_client_send_file`.
pub(crate) fn validate_send_file_path(raw: &str) -> Result<PathBuf, i32> {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return Err(SW_ERR_INVALID_ARG);
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SW_ERR_INVALID_ARG);
    }
    let path = Path::new(trimmed);
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(SW_ERR_PATH_REJECTED);
    }
    let meta = fs::symlink_metadata(path).map_err(|_| SW_ERR_PATH_REJECTED)?;
    if is_symlink_or_reparse(&meta) || (!meta.is_file() && !meta.is_dir()) {
        return Err(SW_ERR_PATH_REJECTED);
    }
    if meta.is_file() && meta.len() > MAX_FILE_TRANSFER_BYTES {
        return Err(SW_ERR_TOO_LARGE);
    }
    let canon = fs::canonicalize(path).map_err(|_| SW_ERR_IO)?;
    let file_name = canon
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or(SW_ERR_PATH_REJECTED)?;
    if sanitize_file_name(file_name).is_none() {
        return Err(SW_ERR_PATH_REJECTED);
    }
    Ok(canon)
}


#[allow(clippy::too_many_arguments)]
pub(crate) fn fire_file_transfer_progress(
    callbacks: &SwClientCallbacksEx,
    ud: SendUserData,
    transfer_id: u32,
    direction: u8,
    state: u8,
    bytes_done: u64,
    bytes_total: u64,
    speed_bps: u64,
    filename: &str,
) {
    let Some(cb) = callbacks.on_file_transfer_progress else {
        return;
    };
    let clean = sanitize_file_name(filename).unwrap_or_default();
    let nul_free = clean.replace('\0', "");
    let c_name = CString::new(nul_free).unwrap_or_default();
    let _guard = CallbackGuard::enter();
    unsafe {
        cb(
            ud.ptr(),
            transfer_id,
            direction,
            state,
            bytes_done,
            bytes_total,
            speed_bps,
            c_name.as_ptr(),
        );
    }
}

pub(crate) async fn send_ft_packets(session: &EncryptedUdpSession, packets: &[FileTransferPacket]) {
    let mut enc = Vec::with_capacity(1100);
    for pkt in packets {
        enc.clear();
        pkt.encode(&mut enc);
        let _ = session
            .send_packet(PacketKind::FileTransfer, 0, &enc)
            .await;
    }
}


pub(crate) const SW_MIC_MAX_CALL_SAMPLES: usize = 96_000; // 1 second stereo safety cap
pub(crate) const FT_PROGRESS_THROTTLE: Duration = Duration::from_millis(120);

/// Encodes mono or interleaved stereo 48 kHz PCM into 10ms DTX-gated IMA-ADPCM
/// `AudioFramePacket` wire payloads while advancing `mic.seq` monotonically across calls.
pub(crate) fn encode_mic_pcm_packets(
    mic: &mut MicTxState,
    channels: u8,
    samples: &[i16],
) -> Vec<Vec<u8>> {
    let mut encoded_packets: Vec<Vec<u8>> = Vec::new();
    if channels == 1 {
        mic.pending_mono.extend_from_slice(samples);
    } else {
        for pair in samples.chunks_exact(2) {
            let mono = ((i32::from(pair[0]) + i32::from(pair[1])) / 2) as i16;
            mic.pending_mono.push(mono);
        }
    }
    while mic.pending_mono.len() >= SW_MIC_FRAME_SAMPLES {
        let frame: Vec<i16> = mic.pending_mono.drain(..SW_MIC_FRAME_SAMPLES).collect();
        if mic.dtx.should_transmit(&frame) {
            let adpcm = encode_ima_adpcm(&frame, 1);
            mic.seq = mic.seq.wrapping_add(1);
            let pkt = AudioFramePacket {
                seq: mic.seq,
                sample_rate: SW_MIC_SAMPLE_RATE_HZ,
                channels: 1,
                codec: AudioCodec::ImaAdpcm,
                samples_per_channel: SW_MIC_FRAME_SAMPLES as u16,
                payload: adpcm,
            };
            let mut wire = Vec::with_capacity(AudioFramePacket::HEADER_LEN + pkt.payload.len());
            pkt.encode(&mut wire);
            encoded_packets.push(wire);
        }
    }
    encoded_packets
}

/// Encapsulates per-session PNG clipboard image queues/reassemblers and bidirectional
/// encrypted UDP file transfer state (`FileSender` / `FileReceiver`) plus progress throttling.
pub(crate) struct TransferSessionState {
    download_dir: Arc<RwLock<PathBuf>>,
    clip_img_tx: ClipboardImageTxQueue,
    clip_img_asm: ClipboardImageAssembler,
    next_clip_img_id: u32,
    file_sender: FileSender,
    file_receiver: FileReceiver,
    last_up_offered_tid: Option<u32>,
    last_up_progress_at: Option<Instant>,
    last_dn_progress_at: Option<Instant>,
}

impl TransferSessionState {
    pub(crate) fn new(download_dir: Arc<RwLock<PathBuf>>) -> Self {
        let dl_dir_for_rx = download_dir.clone();
        let file_receiver = FileReceiver::new_with_resolver(Box::new(move || {
            dl_dir_for_rx
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        }));
        Self {
            download_dir,
            clip_img_tx: ClipboardImageTxQueue::new(),
            clip_img_asm: ClipboardImageAssembler::new(),
            next_clip_img_id: 1,
            file_sender: FileSender::new(TransferDirection::ClientToHost, "remote"),
            file_receiver,
            last_up_offered_tid: None,
            last_up_progress_at: None,
            last_dn_progress_at: None,
        }
    }

    #[inline]
    pub(crate) fn is_file_transfer_busy(&self) -> bool {
        self.file_sender.is_active_or_queued() || self.file_receiver.is_active()
    }

    pub(crate) fn reset_clipboard_assembler(&mut self) {
        self.clip_img_asm = ClipboardImageAssembler::new();
    }

    pub(crate) fn handle_send_clipboard_image(&mut self, png_bytes: &[u8]) {
        let id = self.next_clip_img_id;
        self.next_clip_img_id = self.next_clip_img_id.wrapping_add(1).max(1);
        let _ = self.clip_img_tx.enqueue(id, png_bytes);
    }

    pub(crate) async fn handle_send_file(
        &mut self,
        session: &EncryptedUdpSession,
        callbacks: &SwClientCallbacksEx,
        ud: SendUserData,
        path: PathBuf,
    ) {
        let step = self.file_sender.enqueue_files(vec![path]);
        if !step.packets.is_empty() {
            send_ft_packets(session, &step.packets).await;
        }
        if let Some(snap) = self.file_sender.active_progress() {
            let st = if snap.preparing {
                SW_FT_STATE_PREPARING
            } else {
                SW_FT_STATE_OFFERING
            };
            fire_file_transfer_progress(
                callbacks, ud, snap.transfer_id, SW_FT_DIR_UPLOAD, st,
                snap.bytes_done, snap.total_bytes, speed_mbps_to_bps(snap.speed_mbps), &snap.file_name,
            );
        }
    }

    pub(crate) async fn handle_cancel(
        &mut self,
        session: &EncryptedUdpSession,
        callbacks: &SwClientCallbacksEx,
        ud: SendUserData,
    ) {
        let prev_up = self.file_sender.active_progress();
        let prev_dn = self.file_receiver.active_progress();
        if let Some(cancel_pkt) = self.file_sender.cancel_all() {
            send_ft_packets(session, &[cancel_pkt]).await;
            if let Some(p) = prev_up {
                fire_file_transfer_progress(
                    callbacks, ud, p.transfer_id, SW_FT_DIR_UPLOAD, SW_FT_STATE_CANCELLED,
                    p.bytes_done, p.total_bytes, 0, &p.file_name,
                );
            }
            self.last_up_offered_tid = None;
        }
        if let Some(cancel_pkt) = self.file_receiver.cancel_active() {
            send_ft_packets(session, &[cancel_pkt]).await;
            if let Some(p) = prev_dn {
                fire_file_transfer_progress(
                    callbacks, ud, p.transfer_id, SW_FT_DIR_DOWNLOAD, SW_FT_STATE_CANCELLED,
                    p.bytes_done, p.total_bytes, 0, &p.file_name,
                );
            }
        }
    }

    pub(crate) fn cancel_quiet(&mut self) {
        let _ = self.file_sender.cancel_all();
        let _ = self.file_receiver.cancel_active();
    }

    pub(crate) async fn cancel_and_send(&mut self, session: &EncryptedUdpSession) {
        if let Some(cancel_pkt) = self.file_sender.cancel_all() {
            send_ft_packets(session, &[cancel_pkt]).await;
        }
        if let Some(cancel_pkt) = self.file_receiver.cancel_active() {
            send_ft_packets(session, &[cancel_pkt]).await;
        }
    }

    /// Immediately cancels and cleans up any in-flight file transfer belonging to a dead/resetting
    /// session (closes OS handles and deletes `.swpart`/`.swzip.tmp` immediately without waiting 30s).
    pub(crate) async fn cancel_and_cleanup_for_reset(
        &mut self,
        session: &EncryptedUdpSession,
        callbacks: &SwClientCallbacksEx,
        ud: SendUserData,
        stop: &AtomicBool,
    ) {
        let prev_up = self.file_sender.active_progress();
        let prev_dn = self.file_receiver.active_progress();
        if let Some(cancel_pkt) = self.file_sender.cancel_all() {
            let _ = tokio::time::timeout(
                Duration::from_millis(30),
                send_ft_packets(session, &[cancel_pkt]),
            )
            .await;
            self.last_up_offered_tid = None;
            self.last_up_progress_at = None;
            if let Some(p) = prev_up {
                if !stop.load(Ordering::SeqCst) {
                    fire_file_transfer_progress(
                        callbacks, ud, p.transfer_id, SW_FT_DIR_UPLOAD, SW_FT_STATE_CANCELLED,
                        p.bytes_done, p.total_bytes, 0, &p.file_name,
                    );
                }
            }
        }
        if let Some(cancel_pkt) = self.file_receiver.cancel_active() {
            let _ = tokio::time::timeout(
                Duration::from_millis(30),
                send_ft_packets(session, &[cancel_pkt]),
            )
            .await;
            self.last_dn_progress_at = None;
            if let Some(p) = prev_dn {
                if !stop.load(Ordering::SeqCst) {
                    fire_file_transfer_progress(
                        callbacks, ud, p.transfer_id, SW_FT_DIR_DOWNLOAD, SW_FT_STATE_CANCELLED,
                        p.bytes_done, p.total_bytes, 0, &p.file_name,
                    );
                }
            }
        }
    }

    pub(crate) async fn tick_outbound_and_idle(
        &mut self,
        session: &EncryptedUdpSession,
        callbacks: &SwClientCallbacksEx,
        ud: SendUserData,
        rtt_ms: u32,
        video_congested: bool,
    ) {
        // Paced clipboard image TX & GC expired RX.
        let now_tx = Instant::now();
        self.clip_img_asm.gc_expired(now_tx);
        let img_chunks =
            self.clip_img_tx
                .drain_paced_for_route(now_tx, session.route_mode(), video_congested);
        if !img_chunks.is_empty() {
            let mut cbuf = Vec::with_capacity(1100);
            for chunk in img_chunks {
                cbuf.clear();
                chunk.encode(&mut cbuf);
                let _ = session
                    .send_packet(PacketKind::ClipboardImage, 0, &cbuf)
                    .await;
            }
        }

        // Paced file upload TX & idle-timeout check on RX.
        let prev_up = self.file_sender.active_progress();
        let up_step = self.file_sender.poll_outbound(
            now_tx,
            session.route_mode(),
            rtt_ms,
            video_congested,
        );
        let mut up_failed_emitted = false;
        if !up_step.packets.is_empty() {
            for pkt in &up_step.packets {
                match pkt {
                    FileTransferPacket::Offer {
                        transfer_id,
                        total_size,
                        file_name,
                        ..
                    } => {
                        if self.last_up_offered_tid != Some(*transfer_id) {
                            self.last_up_offered_tid = Some(*transfer_id);
                            fire_file_transfer_progress(
                                callbacks, ud, *transfer_id, SW_FT_DIR_UPLOAD, SW_FT_STATE_OFFERING,
                                0, *total_size, 0, file_name,
                            );
                        }
                    }
                    FileTransferPacket::Cancel { transfer_id } => {
                        up_failed_emitted = true;
                        let fname = prev_up
                            .as_ref()
                            .filter(|p| p.transfer_id == *transfer_id)
                            .map(|p| p.file_name.as_str())
                            .unwrap_or("");
                        fire_file_transfer_progress(
                            callbacks, ud, *transfer_id, SW_FT_DIR_UPLOAD, SW_FT_STATE_FAILED,
                            0, prev_up.as_ref().map(|p| p.total_bytes).unwrap_or(0), 0, fname,
                        );
                    }
                    _ => {}
                }
            }
            send_ft_packets(session, &up_step.packets).await;
        }
        let cur_up = self.file_sender.active_progress();
        if let Some(p) = &prev_up {
            let vanished = cur_up
                .as_ref()
                .is_none_or(|c| c.transfer_id != p.transfer_id);
            if vanished && !up_failed_emitted && up_step.toast.is_some() {
                fire_file_transfer_progress(
                    callbacks, ud, p.transfer_id, SW_FT_DIR_UPLOAD, SW_FT_STATE_FAILED,
                    p.bytes_done, p.total_bytes, 0, &p.file_name,
                );
            }
        }
        if let Some(snap) = cur_up {
            if !snap.preparing
                && snap.bytes_done > 0
                && self
                    .last_up_progress_at
                    .is_none_or(|t| t.elapsed() >= FT_PROGRESS_THROTTLE)
            {
                self.last_up_progress_at = Some(now_tx);
                fire_file_transfer_progress(
                    callbacks, ud, snap.transfer_id, SW_FT_DIR_UPLOAD, SW_FT_STATE_ACTIVE,
                    snap.bytes_done, snap.total_bytes, speed_mbps_to_bps(snap.speed_mbps), &snap.file_name,
                );
            }
        }

        let rx_idle = self.file_receiver.poll_idle_timeout();
        if !rx_idle.packets.is_empty() {
            send_ft_packets(session, &rx_idle.packets).await;
        }
        if let Some(FileReceiverEvent::Cancelled {
            transfer_id,
            file_name,
        }) = rx_idle.event
        {
            fire_file_transfer_progress(
                callbacks, ud, transfer_id, SW_FT_DIR_DOWNLOAD, SW_FT_STATE_CANCELLED,
                0, 0, 0, &file_name,
            );
        }
    }

    pub(crate) fn handle_inbound_clipboard_image(
        &mut self,
        body: &[u8],
        callbacks: &SwClientCallbacksEx,
        ud: SendUserData,
        stop: &AtomicBool,
    ) {
        if let Ok(chunk) = ClipboardImageChunk::decode(body) {
            if let Ok(Some(done)) = self.clip_img_asm.push_chunk_at(&chunk, Instant::now()) {
                if !stop.load(Ordering::SeqCst) {
                    if let Some(cb) = callbacks.on_clipboard_image_png {
                        let _guard = CallbackGuard::enter();
                        unsafe {
                            cb(ud.ptr(), done.png_bytes.as_ptr(), done.png_bytes.len());
                        }
                    }
                }
            }
        }
    }

    pub(crate) async fn handle_inbound_file_transfer(
        &mut self,
        body: &[u8],
        session: &EncryptedUdpSession,
        callbacks: &SwClientCallbacksEx,
        ud: SendUserData,
        stop: &AtomicBool,
        rtt_ms: u32,
    ) {
        if let Some(tid) = inspect_unsafe_raw_offer_name(body) {
            // Explicitly reject malicious raw filenames (`..`, `/`, `\`, `:`, ` `)
            // BEFORE `FileTransferPacket::decode` strips prefixes via `sanitize_file_name`.
            let reject_ack = FileTransferPacket::Ack {
                transfer_id: tid,
                next_expected_chunk: 0,
                status: FileTransferStatus::RejectIoError,
            };
            send_ft_packets(session, &[reject_ack]).await;
            if !stop.load(Ordering::SeqCst) {
                fire_file_transfer_progress(
                    callbacks, ud, tid, SW_FT_DIR_DOWNLOAD, SW_FT_STATE_FAILED,
                    0, 0, 0, "",
                );
            }
        } else if let Ok(ft_pkt) = FileTransferPacket::decode(body) {
            let now_ft = Instant::now();
            match &ft_pkt {
                FileTransferPacket::Ack {
                    transfer_id,
                    status,
                    ..
                } if *transfer_id == TRANSFER_ID_HOST_BIT => {
                    let st = match status {
                        FileTransferStatus::NoClipboardFiles => SW_FT_STATE_NO_FILES,
                        FileTransferStatus::Cancelled => SW_FT_STATE_CANCELLED,
                        _ => SW_FT_STATE_FAILED,
                    };
                    if !stop.load(Ordering::SeqCst) {
                        fire_file_transfer_progress(
                            callbacks, ud, TRANSFER_ID_HOST_BIT, SW_FT_DIR_DOWNLOAD, st,
                            0, 0, 0, "",
                        );
                    }
                }
                FileTransferPacket::Ack { transfer_id, .. }
                | FileTransferPacket::Cancel { transfer_id }
                    if !is_host_originated(*transfer_id) =>
                {
                    let tid = *transfer_id;
                    let ack_status = match &ft_pkt {
                        FileTransferPacket::Ack { status, .. } => Some(*status),
                        _ => None,
                    };
                    let prev_up = self.file_sender.active_progress();
                    let step = self.file_sender.on_packet(ft_pkt, now_ft, rtt_ms);
                    if !step.packets.is_empty() {
                        send_ft_packets(session, &step.packets).await;
                    }
                    if let Some(p) = prev_up {
                        if p.transfer_id == tid && !stop.load(Ordering::SeqCst) {
                            match ack_status {
                                Some(FileTransferStatus::Complete) => {
                                    self.last_up_offered_tid = None;
                                    fire_file_transfer_progress(
                                        callbacks, ud, tid, SW_FT_DIR_UPLOAD, SW_FT_STATE_COMPLETED,
                                        p.total_bytes, p.total_bytes, speed_mbps_to_bps(p.speed_mbps), &p.file_name,
                                    );
                                }
                                Some(FileTransferStatus::Cancelled) | None => {
                                    self.last_up_offered_tid = None;
                                    fire_file_transfer_progress(
                                        callbacks, ud, tid, SW_FT_DIR_UPLOAD, SW_FT_STATE_CANCELLED,
                                        p.bytes_done, p.total_bytes, 0, &p.file_name,
                                    );
                                }
                                Some(
                                    FileTransferStatus::RejectTooLarge
                                    | FileTransferStatus::RejectHashMismatch
                                    | FileTransferStatus::RejectIoError,
                                ) => {
                                    self.last_up_offered_tid = None;
                                    fire_file_transfer_progress(
                                        callbacks, ud, tid, SW_FT_DIR_UPLOAD, SW_FT_STATE_FAILED,
                                        p.bytes_done, p.total_bytes, 0, &p.file_name,
                                    );
                                }
                                Some(
                                    FileTransferStatus::Accept | FileTransferStatus::Progress,
                                ) => {
                                    if self
                                        .last_up_progress_at
                                        .is_none_or(|t| t.elapsed() >= FT_PROGRESS_THROTTLE)
                                    {
                                        self.last_up_progress_at = Some(now_ft);
                                        if let Some(cur) = self.file_sender.active_progress() {
                                            fire_file_transfer_progress(
                                                callbacks, ud, cur.transfer_id, SW_FT_DIR_UPLOAD, SW_FT_STATE_ACTIVE,
                                                cur.bytes_done, cur.total_bytes, speed_mbps_to_bps(cur.speed_mbps), &cur.file_name,
                                            );
                                        }
                                    }
                                }
                                Some(FileTransferStatus::NoClipboardFiles) => {}
                            }
                        }
                    }
                }
                FileTransferPacket::Offer { transfer_id, .. }
                | FileTransferPacket::Chunk { transfer_id, .. }
                | FileTransferPacket::Cancel { transfer_id }
                    if is_host_originated(*transfer_id) =>
                {
                    // Defense-in-depth on every inbound Offer: verify decoded filename
                    // AND re-validate `download_dir` (including default dir) via
                    // `symlink_metadata` before allowing `.swpart` file creation.
                    let offer_rejected = if let FileTransferPacket::Offer {
                        transfer_id: tid,
                        file_name,
                        ..
                    } = &ft_pkt
                    {
                        let cur_dir = self
                            .download_dir
                            .read()
                            .unwrap_or_else(|e| e.into_inner())
                            .clone();
                        if is_unsafe_inbound_offer_filename(file_name)
                            || verify_download_dir_for_offer(&cur_dir).is_err()
                        {
                            Some(*tid)
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if let Some(tid) = offer_rejected {
                        let reject_ack = FileTransferPacket::Ack {
                            transfer_id: tid,
                            next_expected_chunk: 0,
                            status: FileTransferStatus::RejectIoError,
                        };
                        send_ft_packets(session, &[reject_ack]).await;
                        if !stop.load(Ordering::SeqCst) {
                            fire_file_transfer_progress(
                                callbacks, ud, tid, SW_FT_DIR_DOWNLOAD, SW_FT_STATE_FAILED,
                                0, 0, 0, "",
                            );
                        }
                    } else {
                        let outcome = self.file_receiver.handle_packet(ft_pkt);
                        if !outcome.packets.is_empty() {
                            send_ft_packets(session, &outcome.packets).await;
                        }
                        if !stop.load(Ordering::SeqCst) {
                            match outcome.event {
                                Some(FileReceiverEvent::Started {
                                    transfer_id,
                                    file_name,
                                    total_size,
                                }) => {
                                    self.last_dn_progress_at = Some(now_ft);
                                    fire_file_transfer_progress(
                                        callbacks, ud, transfer_id, SW_FT_DIR_DOWNLOAD, SW_FT_STATE_ACTIVE,
                                        0, total_size, 0, &file_name,
                                    );
                                }
                                Some(FileReceiverEvent::Progress {
                                    transfer_id,
                                    file_name,
                                    bytes_received,
                                    total_size,
                                    ..
                                }) => {
                                    if self
                                        .last_dn_progress_at
                                        .is_none_or(|t| t.elapsed() >= FT_PROGRESS_THROTTLE)
                                    {
                                        self.last_dn_progress_at = Some(now_ft);
                                        let spd = self
                                            .file_receiver
                                            .active_progress()
                                            .map(|s| speed_mbps_to_bps(s.speed_mbps))
                                            .unwrap_or(0);
                                        fire_file_transfer_progress(
                                            callbacks, ud, transfer_id, SW_FT_DIR_DOWNLOAD, SW_FT_STATE_ACTIVE,
                                            bytes_received, total_size, spd, &file_name,
                                        );
                                    }
                                }
                                Some(FileReceiverEvent::Completed {
                                    transfer_id,
                                    file_name,
                                    total_size,
                                    ..
                                }) => {
                                    fire_file_transfer_progress(
                                        callbacks, ud, transfer_id, SW_FT_DIR_DOWNLOAD, SW_FT_STATE_COMPLETED,
                                        total_size, total_size, 0, &file_name,
                                    );
                                }
                                Some(FileReceiverEvent::Failed {
                                    transfer_id,
                                    file_name,
                                    ..
                                }) => {
                                    fire_file_transfer_progress(
                                        callbacks, ud, transfer_id, SW_FT_DIR_DOWNLOAD, SW_FT_STATE_FAILED,
                                        0, 0, 0, &file_name,
                                    );
                                }
                                Some(FileReceiverEvent::Cancelled {
                                    transfer_id,
                                    file_name,
                                }) => {
                                    fire_file_transfer_progress(
                                        callbacks, ud, transfer_id, SW_FT_DIR_DOWNLOAD, SW_FT_STATE_CANCELLED,
                                        0, 0, 0, &file_name,
                                    );
                                }
                                None => {}
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
}
