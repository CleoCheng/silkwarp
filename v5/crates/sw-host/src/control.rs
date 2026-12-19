//! Host control-plane messaging, async NACK retransmission limiter, display/encoder topology
//! synchronization, ARS/IDR policy predicates, dedicated RX task, and main control-message handler.

use crate::cli::Args;
use crate::file_receiver::HostFileTransferCmd;
#[cfg(windows)]
use crate::input::{
    decorate_displays_with_input_status, execute_system_action, inject_touch_as_mouse,
    inject_win_input, sync_active_monitor_rect,
};
use crate::input::host_on_secure_desktop;
use crate::privacy_curtain;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use sw_audio_win::set_host_master_mute;
use sw_capture_win::{DxgiCapture, ResolutionSwitchOutcome};
use sw_codec_win::MfHardwareEncoder;
use sw_proto::{
    abr::{AbrController, CongestionState, ResolutionScale},
    audio::AudioFramePacket,
    clipboard_image::{ClipboardImageAssembler, ClipboardImageChunk},
    cursor::CursorShapeCache,
    file_transfer::FileTransferPacket,
    ArsModeRequest, ChromaModeRequest, ClipboardTextPacket, ControlReconfig, DisplayInfo,
    DisplayListPacket, FeedbackReport, InputEvent, NackPacket, PacketKind, RemoteSystemAction,
    ResolutionRequest, TouchEvent, VideoCodec,
};
use sw_transport::{
    clipboard::ClipboardSync, EncryptedUdpSession, HostCapabilities, HostRecvEvent,
    HostRelayConfig, PendingHostHandshake,
};
use tokio::sync::{mpsc, Semaphore};

/// Asymmetric ARS switching cooldowns: resist rapid downscale churn (8s) while restoring crisp
/// native resolution 2x faster (3s) once network bandwidth recovers.
pub(crate) const ARS_DOWNSCALE_COOLDOWN: Duration = Duration::from_secs(8);
pub(crate) const ARS_UPSCALE_COOLDOWN: Duration = Duration::from_secs(3);
pub(crate) const MAX_CONCURRENT_NACK_TASKS: usize = 2;
pub(crate) const HOST_RX_IDLE_TIMEOUT: Duration = Duration::from_secs(12);
pub(crate) const HOST_ACTIVE_RELAY_KEEPALIVE: Duration = Duration::from_secs(8);

/// Spawns selective NACK shard retransmission onto a detached Tokio task bounded by `Semaphore(2)`
/// using non-blocking `try_acquire_owned()`, guaranteeing `rx_task` NEVER suffers head-of-line
/// blocking on `Ping`/`Pong`, `InputEvent`, `ControlReconfig`, or `NewHandshake`!
pub(crate) fn spawn_nack_retransmit(
    session: Arc<EncryptedUdpSession>,
    sem: &Arc<Semaphore>,
    nack: NackPacket,
) -> bool {
    let Ok(permit) = sem.clone().try_acquire_owned() else {
        tracing::debug!(
            frame_id = nack.frame_id,
            missing = nack.missing_shards.len(),
            "NACK retransmit concurrency cap (2) reached; shedding excess NACK"
        );
        return false;
    };
    tokio::spawn(async move {
        let _permit = permit;
        let _ = session.retransmit_nack(&nack).await;
    });
    true
}


pub(crate) enum HostControlMsg {
    Feedback(FeedbackReport),
    Reconfig(ControlReconfig),
    Clipboard(ClipboardTextPacket),
    ClipboardImage(ClipboardImageChunk),
    SystemAction(RemoteSystemAction),
    Preempted(PendingHostHandshake),
    Disconnected,
}

pub(crate) async fn send_display_list(
    session: &EncryptedUdpSession,
    active_index: u8,
    displays: &[DisplayInfo],
) {
    let pkt = DisplayListPacket {
        active_index,
        displays: displays.to_vec(),
    };
    let mut dl_buf = Vec::new();
    pkt.encode(&mut dl_buf);
    let _ = session.send_packet(PacketKind::DisplayList, 0, &dl_buf).await;
}

pub(crate) fn elapsed_since_or_ready(last: Option<Instant>) -> Duration {
    last.map(|t| t.elapsed()).unwrap_or(Duration::MAX)
}

pub(crate) fn needs_topology_encoder_rebuild(
    width: u32,
    height: u32,
    encoder_dev_gen: u64,
    live_w: u32,
    live_h: u32,
    live_gen: u64,
) -> bool {
    live_w != width || live_h != height || live_gen != encoder_dev_gen
}

/// Synchronizes encoder topology tracking after creating an encoder directly on the live capture
/// device (e.g. GPU-scale fallback after an unsupported OS resolution switch), preventing the next
/// loop iteration's topology guard from immediately wiping out `manual_gpu_scale_override`.
pub(crate) fn sync_encoder_topology_tracking(
    encoder_dev_gen: &mut u64,
    last_backend_name: &mut &'static str,
    live_gen: u64,
    live_backend: &'static str,
) {
    *encoder_dev_gen = live_gen;
    *last_backend_name = live_backend;
}

/// Resolves the target encode dimensions when rebuilding the hardware encoder after consecutive
/// encode errors, preferring an active manual GPU-scale override over ABR/ARS scaling.
pub(crate) fn resolve_recovery_encode_dims(
    manual_gpu_scale_override: Option<(u32, u32)>,
    active_ars_scale: ResolutionScale,
    width: u32,
    height: u32,
) -> (u32, u32) {
    manual_gpu_scale_override
        .unwrap_or_else(|| active_ars_scale.scale_dimensions(width, height))
}


#[allow(clippy::too_many_arguments)]
pub(crate) async fn rebuild_encoder_native_and_sync_displays(
    capture: &DxgiCapture,
    session: &EncryptedUdpSession,
    codec: VideoCodec,
    target_fps: u16,
    active_monitor_idx: u8,
    prefer_yuv444: bool,
    abr: &mut AbrController,
    encoder: &mut MfHardwareEncoder,
    width: &mut u32,
    height: &mut u32,
    active_ars_scale: &mut ResolutionScale,
    last_ars_switch_at: &mut Option<Instant>,
    encoder_dev_gen: &mut u64,
    last_backend_name: &mut &'static str,
    consecutive_encode_errors: &mut u32,
    next_force_idr: &mut bool,
    last_idr_at: &mut Option<Instant>,
    displays: &mut Vec<DisplayInfo>,
    reason: &'static str,
) -> bool {
    abr.reset_resolution_scale();
    let (live_w, live_h) = capture.dimensions();
    let live_gen = capture.device_generation();
    match MfHardwareEncoder::new_scaled_with_chroma(
        capture.device().clone(),
        capture.context().clone(),
        codec,
        live_w,
        live_h,
        live_w,
        live_h,
        u32::from(target_fps.max(1)),
        abr.current_bitrate_kbps().max(800),
        prefer_yuv444,
    ) {
        Ok(rebuilt) => {
            *encoder = rebuilt;
            *width = live_w;
            *height = live_h;
            *active_ars_scale = ResolutionScale::Full;
            *last_ars_switch_at = Some(Instant::now());
            #[cfg(windows)]
            sync_active_monitor_rect(capture.active_monitor_rect());
            *encoder_dev_gen = live_gen;
            *last_backend_name = capture.backend_name;
            *consecutive_encode_errors = 0;
            *next_force_idr = true;
            *last_idr_at = None;
            *displays = capture.list_displays();
            #[cfg(windows)]
            decorate_displays_with_input_status(displays);
            send_display_list(session, active_monitor_idx, displays).await;
            true
        }
        Err(err) => {
            tracing::warn!(
                %err,
                live_w,
                live_h,
                reason,
                "Failed to rebuild native encoder; topology guard will retry"
            );
            false
        }
    }
}

pub(crate) fn should_trigger_ars_switch(
    ars_enabled: bool,
    active: ResolutionScale,
    recommended: ResolutionScale,
    elapsed_since_last: Duration,
) -> Option<ResolutionScale> {
    let desired = if ars_enabled {
        recommended
    } else {
        ResolutionScale::Full
    };
    if desired == active {
        return None;
    }
    let required_cooldown = if desired > active {
        ARS_UPSCALE_COOLDOWN
    } else {
        ARS_DOWNSCALE_COOLDOWN
    };
    if elapsed_since_last >= required_cooldown {
        Some(desired)
    } else {
        None
    }
}

/// Computes route-aware periodic IDR interval in frames:
/// - Ultra-low-latency direct LAN (`< 35ms` RTT): refresh clean IDR every `4s` to clear drift cleanly;
/// - WAN / Public P2P / Public Relay / High-RTT Mesh (`>= 35ms`): keep `10s` interval to avoid bursts.
pub(crate) fn periodic_idr_interval_frames(target_fps: u16, is_fast_lan: bool) -> u32 {
    let fps = u32::from(target_fps.max(1));
    let secs = if is_fast_lan { 4 } else { 10 };
    fps.saturating_mul(secs)
}

/// Applies a client-requested `ArsModeRequest` to the current session's ARS flag while
/// respecting the host's `--no-ars` policy ceiling.
pub(crate) fn apply_ars_mode_request(host_no_ars: bool, current_enabled: bool, req: ArsModeRequest) -> bool {
    match req {
        ArsModeRequest::Unchanged => current_enabled,
        ArsModeRequest::ClarityLockNative => false,
        ArsModeRequest::AutoArs => !host_no_ars,
    }
}

/// Determines whether `--mute-host` should be applied on session accept.
/// Only applies on a fresh idle -> active transition so mid-session reconnect / Relay -> Direct
/// preemptions never overwrite a user's manual unmute!
pub(crate) fn should_apply_initial_host_mute(
    is_fresh_session: bool,
    mute_host_flag: bool,
    cur_host_muted: bool,
) -> bool {
    is_fresh_session && mute_host_flag && !cur_host_muted
}

/// Spawns the dedicated host RX task that dispatches `<0.1ms` direct Win32 input injection,
/// `Semaphore(2)` bounded async NACK retransmissions, non-blocking voice/file channels,
/// and control messages back to the main capture-encode loop.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_host_rx_task(
    rx_session: Arc<EncryptedUdpSession>,
    rx_relay_cfg: Arc<std::sync::RwLock<Option<Arc<HostRelayConfig>>>>,
    rx_companion_sock: Option<Arc<tokio::net::UdpSocket>>,
    rx_no_input_inject: bool,
    rx_ft_tx: mpsc::Sender<HostFileTransferCmd>,
    rx_mic_tx: std::sync::mpsc::SyncSender<AudioFramePacket>,
    ctrl_tx: mpsc::Sender<HostControlMsg>,
) -> tokio::task::JoinHandle<()> {
    let nack_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_NACK_TASKS));
    let rx_task = tokio::spawn(async move {
        let mut buf = vec![0u8; 65536];
        loop {
            let relay_snap = rx_relay_cfg.read().ok().and_then(|g| g.clone());
            match tokio::time::timeout(
                HOST_RX_IDLE_TIMEOUT,
                rx_session.recv_packet_host_dual_stack(
                    &mut buf,
                    relay_snap.as_deref(),
                    rx_companion_sock.as_ref(),
                ),
            )
            .await
            {
                Ok(Ok(HostRecvEvent::NewHandshake(pending))) => {
                    let _ = ctrl_tx.send(HostControlMsg::Preempted(pending)).await;
                    break;
                }
                Ok(Ok(HostRecvEvent::Packet(hdr, body))) => match hdr.kind {
                    PacketKind::Nack => {
                        // Non-blocking Semaphore(2) async NACK dispatch so paced shard retransmits
                        // NEVER stall Ping/Pong or <0.1ms mouse/keyboard InputEvent injection!
                        if let Ok(nack) = NackPacket::decode(&body) {
                            let _ = spawn_nack_retransmit(rx_session.clone(), &nack_sem, nack);
                        }
                    }
                    PacketKind::MicAudioFrame => {
                        // Strictly non-blocking try_send into bounded queue (16): drops excess voice
                        // packets instead of ever blocking input injection, NACKs, or video!
                        if let Ok(apkt) = AudioFramePacket::decode(&body) {
                            let _ = rx_mic_tx.try_send(apkt);
                        }
                    }
                    PacketKind::FeedbackReport => {
                        if let Ok(fb) = FeedbackReport::decode(&body) {
                            let _ = ctrl_tx.try_send(HostControlMsg::Feedback(fb));
                        }
                    }
                    PacketKind::ControlReconfig => {
                        if let Ok(rc) = ControlReconfig::decode(&body) {
                            let _ = ctrl_tx.try_send(HostControlMsg::Reconfig(rc));
                        }
                    }
                    PacketKind::InputEvent => {
                        // Inject mouse & keyboard IMMEDIATELY on rx_task (<0.1ms!) so video capture/encode/pacing
                        // can NEVER delay, queue-drop, or stall right-clicks or pointer movement!
                        if !rx_no_input_inject {
                            if let Ok(ev) = InputEvent::decode(&body) {
                                #[cfg(windows)]
                                inject_win_input(ev);
                            }
                        }
                    }
                    PacketKind::TouchEvent => {
                        if !rx_no_input_inject {
                            if let Ok(te) = TouchEvent::decode(&body) {
                                #[cfg(windows)]
                                inject_touch_as_mouse(te);
                            }
                        }
                    }
                    PacketKind::ClipboardText => {
                        if let Ok(cp) = ClipboardTextPacket::decode(&body) {
                            let _ = ctrl_tx.try_send(HostControlMsg::Clipboard(cp));
                        }
                    }
                    PacketKind::ClipboardImage => {
                        if let Ok(chunk) = ClipboardImageChunk::decode(&body) {
                            let _ = ctrl_tx.try_send(HostControlMsg::ClipboardImage(chunk));
                        }
                    }
                    PacketKind::SystemAction => {
                        if let Some(&code) = body.first() {
                            if let Ok(act) = RemoteSystemAction::from_u8(code) {
                                let _ = ctrl_tx.try_send(HostControlMsg::SystemAction(act));
                            }
                        }
                    }
                    PacketKind::FileTransfer => {
                        // Non-blocking try_send isolates disk I/O completely from the <0.1ms input/NACK hot path!
                        if let Ok(fp) = FileTransferPacket::decode(&body) {
                            let _ = rx_ft_tx.try_send(HostFileTransferCmd::IncomingPacket(fp));
                        }
                    }
                    PacketKind::Ping => {
                        let _ = rx_session.send_packet(PacketKind::Pong, 0, &body).await;
                    }
                    PacketKind::Disconnect => {
                        let _ = ctrl_tx.send(HostControlMsg::Disconnected).await;
                        break;
                    }
                    _ => {}
                },
                Ok(Err(_)) | Err(_) => {
                    let _ = ctrl_tx.send(HostControlMsg::Disconnected).await;
                    break;
                }
            }
        }
    });

    rx_task
}

pub(crate) struct HostControlCtx<'a> {
    pub(crate) args: &'a Args,
    pub(crate) session: &'a Arc<EncryptedUdpSession>,
    pub(crate) capture: &'a mut DxgiCapture,
    pub(crate) encoder: &'a mut MfHardwareEncoder,
    pub(crate) abr: &'a mut AbrController,
    pub(crate) host_caps: HostCapabilities,
    pub(crate) session_codec: VideoCodec,
    pub(crate) session_prefer_yuv444: &'a mut bool,
    pub(crate) width: &'a mut u32,
    pub(crate) height: &'a mut u32,
    pub(crate) encoder_dev_gen: &'a mut u64,
    pub(crate) last_backend_name: &'a mut &'static str,
    pub(crate) displays: &'a mut Vec<DisplayInfo>,
    pub(crate) active_monitor_idx: &'a mut u8,
    pub(crate) session_ars_enabled: &'a mut bool,
    pub(crate) active_ars_scale: &'a mut ResolutionScale,
    pub(crate) last_ars_switch_at: &'a mut Option<Instant>,
    pub(crate) manual_gpu_scale_override: &'a mut Option<(u32, u32)>,
    pub(crate) shared_rtt_ms: &'a Arc<AtomicU32>,
    pub(crate) shared_video_congested: &'a Arc<AtomicBool>,
    pub(crate) ft_tx: &'a mpsc::Sender<HostFileTransferCmd>,
    pub(crate) cursor_cache: &'a mut CursorShapeCache,
    pub(crate) last_cursor_shape_payload: &'a mut Option<Vec<u8>>,
    pub(crate) clipboard_sync: &'a mut ClipboardSync,
    pub(crate) clip_img_asm: &'a mut ClipboardImageAssembler,
    pub(crate) active_target_fps: &'a mut u16,
    pub(crate) frame_interval: &'a mut Duration,
    pub(crate) frame_id: u32,
    pub(crate) next_force_idr: &'a mut bool,
    pub(crate) last_idr_at: &'a mut Option<Instant>,
    pub(crate) consecutive_encode_errors: &'a mut u32,
    pub(crate) cur_host_muted: &'a mut bool,
    pub(crate) privacy_curtain: &'a mut privacy_curtain::PrivacyCurtain,
    pub(crate) pending_handshake: &'a mut Option<PendingHostHandshake>,
}

/// Processes one `HostControlMsg` from the RX channel (ABR feedback, bitrate/FPS/resolution/chroma
/// reconfig, monitor switching, privacy curtain, clipboard, system actions, preemption/disconnect).
/// Returns `true` when the active session loop must terminate (`Preempted` or `Disconnected`).
pub(crate) async fn process_host_control_msg(
    msg: HostControlMsg,
    ctx: &mut HostControlCtx<'_>,
) -> bool {
    match msg {
        HostControlMsg::Feedback(fb) => {
            let rtt_ms = (fb.rtt_us / 1000).max(4);
            // High-RTT Mesh/VPN or WAN links need stronger baseline FEC so 2-4 shard burst
            // drops heal in 0ms via XOR parity instead of waiting a full 200-300ms NACK RTT!
            let baseline_fec = if rtt_ms >= 150 {
                160
            } else if rtt_ms >= 60
                || ctx.session.route_mode() == sw_transport::RouteMode::PublicRelay
            {
                140
            } else {
                80
            };
            ctx.abr.set_baseline_fec_permille(baseline_fec);
            let decision = ctx.abr.on_feedback(&fb);
            ctx.shared_rtt_ms.store(rtt_ms, Ordering::Relaxed);
            ctx.session.set_estimated_rtt_ms(rtt_ms);
            ctx.shared_video_congested.store(
                decision.state == CongestionState::Overusing
                    || (fb.rx_bitrate_kbps > 0 && fb.rx_bitrate_kbps < 2_500),
                Ordering::Relaxed,
            );
            let mut rebuilt_for_ars = false;
            if ctx.manual_gpu_scale_override.is_none() {
                if let Some(desired_scale) = should_trigger_ars_switch(
                    *ctx.session_ars_enabled,
                    *ctx.active_ars_scale,
                    decision.recommended_scale,
                    elapsed_since_or_ready(*ctx.last_ars_switch_at),
                ) {
                    let (enc_w, enc_h) = desired_scale.scale_dimensions(*ctx.width, *ctx.height);
                    if (enc_w, enc_h) == ctx.encoder.encoded_dimensions() {
                        *ctx.active_ars_scale = desired_scale;
                        *ctx.last_ars_switch_at = Some(Instant::now());
                    } else {
                        // CRITICAL: keep `width`/`height` as capture source size and NEVER
                        // touch `ACTIVE_MON_*` physical rect so mouse clicks stay pixel-exact!
                        match MfHardwareEncoder::new_scaled_with_chroma(
                            ctx.capture.device().clone(),
                            ctx.capture.context().clone(),
                            ctx.session_codec,
                            *ctx.width,
                            *ctx.height,
                            enc_w,
                            enc_h,
                            u32::from(*ctx.active_target_fps),
                            decision.target_bitrate_kbps.max(800),
                            *ctx.session_prefer_yuv444,
                        ) {
                            Ok(rebuilt) => {
                                tracing::info!(
                                    src_w = *ctx.width,
                                    src_h = *ctx.height,
                                    enc_w,
                                    enc_h,
                                    old_scale = ctx.active_ars_scale.percent(),
                                    new_scale = desired_scale.percent(),
                                    bitrate_kbps = decision.target_bitrate_kbps,
                                    "ARS dynamic resolution switch applied (zero-copy GPU scale)"
                                );
                                *ctx.encoder = rebuilt;
                                *ctx.active_ars_scale = desired_scale;
                                *ctx.last_ars_switch_at = Some(Instant::now());
                                *ctx.consecutive_encode_errors = 0;
                                *ctx.next_force_idr = true;
                                *ctx.last_idr_at = None;
                                rebuilt_for_ars = true;
                            }
                            Err(err) => {
                                tracing::warn!(
                                    %err,
                                    enc_w,
                                    enc_h,
                                    "ARS encoder rebuild failed; keeping current scale"
                                );
                                *ctx.last_ars_switch_at = Some(Instant::now());
                            }
                        }
                    }
                }
            }
            if !rebuilt_for_ars && decision.should_reconfigure_encoder {
                let ok = ctx.encoder.set_bitrate_kbps(decision.target_bitrate_kbps);
                tracing::info!(
                    bitrate_kbps = decision.target_bitrate_kbps,
                    fec_permille = decision.fec_ratio_permille,
                    state = ?decision.state,
                    scale_pct = ctx.active_ars_scale.percent(),
                    applied_live = ok,
                    "GCC-ABR live bitrate adjustment (zero restart)"
                );
            }
            if decision.force_keyframe {
                *ctx.next_force_idr = true;
            }
        }
        HostControlMsg::Reconfig(rc) => {
            if rc.target_fps > 0 {
                let req_fps = sw_proto::clamp_target_fps(rc.target_fps)
                    .min(sw_proto::clamp_target_fps(ctx.args.fps));
                if req_fps != *ctx.active_target_fps {
                    let (enc_w, enc_h) = resolve_recovery_encode_dims(
                        *ctx.manual_gpu_scale_override,
                        *ctx.active_ars_scale,
                        *ctx.width,
                        *ctx.height,
                    );
                    match MfHardwareEncoder::new_scaled_with_chroma(
                        ctx.capture.device().clone(),
                        ctx.capture.context().clone(),
                        ctx.session_codec,
                        *ctx.width,
                        *ctx.height,
                        enc_w,
                        enc_h,
                        u32::from(req_fps),
                        ctx.abr.current_bitrate_kbps().max(800),
                        *ctx.session_prefer_yuv444,
                    ) {
                        Ok(rebuilt) => {
                            *ctx.encoder = rebuilt;
                            *ctx.active_target_fps = req_fps;
                            *ctx.frame_interval = Duration::from_micros(
                                1_000_000 / u64::from(*ctx.active_target_fps),
                            );
                            *ctx.consecutive_encode_errors = 0;
                            *ctx.next_force_idr = true;
                            *ctx.last_idr_at = None;
                            tracing::info!(
                                target_fps = *ctx.active_target_fps,
                                enc_w,
                                enc_h,
                                "Client requested live target_fps reconfigure; rebuilt hardware encoder"
                            );
                        }
                        Err(err) => {
                            tracing::warn!(
                                %err,
                                req_fps,
                                "Failed to rebuild encoder for live target_fps change; keeping current fps"
                            );
                        }
                    }
                }
            }
            if rc.target_bitrate_kbps > 0 {
                let d = ctx.abr.set_user_target_bitrate(rc.target_bitrate_kbps);
                // When user explicitly raises bitrate >= 3500 kbps, bypass 6s cooldown and snap back to Full!
                if ctx.manual_gpu_scale_override.is_none()
                    && d.recommended_scale == ResolutionScale::Full
                    && *ctx.active_ars_scale != ResolutionScale::Full
                {
                    match MfHardwareEncoder::new_scaled_with_chroma(
                        ctx.capture.device().clone(),
                        ctx.capture.context().clone(),
                        ctx.session_codec,
                        *ctx.width,
                        *ctx.height,
                        *ctx.width,
                        *ctx.height,
                        u32::from(*ctx.active_target_fps),
                        d.target_bitrate_kbps.max(800),
                        *ctx.session_prefer_yuv444,
                    ) {
                        Ok(rebuilt) => {
                            *ctx.encoder = rebuilt;
                            *ctx.active_ars_scale = ResolutionScale::Full;
                            *ctx.last_ars_switch_at = Some(Instant::now());
                            *ctx.consecutive_encode_errors = 0;
                            *ctx.next_force_idr = true;
                            *ctx.last_idr_at = None;
                            tracing::info!(
                                target_bitrate_kbps = d.target_bitrate_kbps,
                                width = *ctx.width,
                                height = *ctx.height,
                                "Client raised bitrate; restored native resolution immediately"
                            );
                        }
                        Err(err) => {
                            tracing::warn!(%err, "Failed to restore native resolution on user bitrate increase");
                            let _ = ctx.encoder.set_bitrate_kbps(d.target_bitrate_kbps);
                        }
                    }
                } else {
                    let ok = ctx.encoder.set_bitrate_kbps(d.target_bitrate_kbps);
                    tracing::info!(
                        target_bitrate_kbps = d.target_bitrate_kbps,
                        applied_live = ok,
                        "Client requested live bitrate reconfigure (zero restart)"
                    );
                }
            }
            if rc.host_mute_mode == 1 {
                *ctx.cur_host_muted = false;
                let _ = set_host_master_mute(false);
            } else if rc.host_mute_mode == 2 {
                *ctx.cur_host_muted = true;
                let _ = set_host_master_mute(true);
            }
            if rc.monitor_index != 0xFF
                && rc.monitor_index != *ctx.active_monitor_idx
                && ctx.capture.switch_monitor(u32::from(rc.monitor_index)).unwrap_or(false)
            {
                *ctx.manual_gpu_scale_override = None;
                *ctx.active_monitor_idx = rc.monitor_index;
                let rebuilt_ok = rebuild_encoder_native_and_sync_displays(
                    &*ctx.capture,
                    ctx.session,
                    ctx.session_codec,
                    *ctx.active_target_fps,
                    *ctx.active_monitor_idx,
                    *ctx.session_prefer_yuv444,
                    ctx.abr,
                    ctx.encoder,
                    ctx.width,
                    ctx.height,
                    ctx.active_ars_scale,
                    ctx.last_ars_switch_at,
                    ctx.encoder_dev_gen,
                    ctx.last_backend_name,
                    ctx.consecutive_encode_errors,
                    ctx.next_force_idr,
                    ctx.last_idr_at,
                    ctx.displays,
                    "monitor_select",
                )
                .await;
                ctx.privacy_curtain.refresh_geometry();
                tracing::info!(
                    monitor = *ctx.active_monitor_idx,
                    rebuilt_ok,
                    "Switched active host monitor live"
                );
            }
            let res_req = rc.resolution_request();
            match res_req {
                ResolutionRequest::Unchanged => {}
                ResolutionRequest::RestoreOriginal => {
                    *ctx.manual_gpu_scale_override = None;
                    let restored_os = ctx.capture.restore_display_resolution(true);
                    if restored_os
                        || ctx.encoder.encoded_dimensions() != ctx.capture.dimensions()
                        || ctx.capture.device_generation() != *ctx.encoder_dev_gen
                    {
                        let rebuilt_ok = rebuild_encoder_native_and_sync_displays(
                            &*ctx.capture,
                            ctx.session,
                            ctx.session_codec,
                            *ctx.active_target_fps,
                            *ctx.active_monitor_idx,
                            *ctx.session_prefer_yuv444,
                            ctx.abr,
                            ctx.encoder,
                            ctx.width,
                            ctx.height,
                            ctx.active_ars_scale,
                            ctx.last_ars_switch_at,
                            ctx.encoder_dev_gen,
                            ctx.last_backend_name,
                            ctx.consecutive_encode_errors,
                            ctx.next_force_idr,
                            ctx.last_idr_at,
                            ctx.displays,
                            "resolution_restore",
                        )
                        .await;
                        ctx.privacy_curtain.refresh_geometry();
                        tracing::info!(
                            restored_os,
                            width = *ctx.width,
                            height = *ctx.height,
                            rebuilt_ok,
                            "Restored original host display resolution"
                        );
                    } else {
                        *ctx.displays = ctx.capture.list_displays();
                        #[cfg(windows)]
                        decorate_displays_with_input_status(ctx.displays);
                        send_display_list(ctx.session, *ctx.active_monitor_idx, &*ctx.displays)
                            .await;
                        *ctx.next_force_idr = true;
                    }
                }
                ResolutionRequest::Set {
                    width: tw,
                    height: th,
                } => {
                    *ctx.manual_gpu_scale_override = None;
                    let req_w = u32::from(tw);
                    let req_h = u32::from(th);
                    match ctx.capture.set_display_resolution(req_w, req_h) {
                        ResolutionSwitchOutcome::AppliedOsMode {
                            width: mw,
                            height: mh,
                            refresh_hz,
                            tier,
                        } => {
                            let rebuilt_ok = rebuild_encoder_native_and_sync_displays(
                                &*ctx.capture,
                                ctx.session,
                                ctx.session_codec,
                                *ctx.active_target_fps,
                                *ctx.active_monitor_idx,
                                *ctx.session_prefer_yuv444,
                                ctx.abr,
                                ctx.encoder,
                                ctx.width,
                                ctx.height,
                                ctx.active_ars_scale,
                                ctx.last_ars_switch_at,
                                ctx.encoder_dev_gen,
                                ctx.last_backend_name,
                                ctx.consecutive_encode_errors,
                                ctx.next_force_idr,
                                ctx.last_idr_at,
                                ctx.displays,
                                "resolution_switch",
                            )
                            .await;
                            if !rebuilt_ok {
                                tracing::warn!(
                                    req_w,
                                    req_h,
                                    applied_w = mw,
                                    applied_h = mh,
                                    "Hardware encoder rebuild failed after OS resolution switch; rolling back to original display resolution immediately"
                                );
                                let _ = ctx.capture.restore_display_resolution(true);
                                let rollback_ok =
                                    rebuild_encoder_native_and_sync_displays(
                                        &*ctx.capture,
                                        ctx.session,
                                        ctx.session_codec,
                                        *ctx.active_target_fps,
                                        *ctx.active_monitor_idx,
                                        *ctx.session_prefer_yuv444,
                                        ctx.abr,
                                        ctx.encoder,
                                        ctx.width,
                                        ctx.height,
                                        ctx.active_ars_scale,
                                        ctx.last_ars_switch_at,
                                        ctx.encoder_dev_gen,
                                        ctx.last_backend_name,
                                        ctx.consecutive_encode_errors,
                                        ctx.next_force_idr,
                                        ctx.last_idr_at,
                                        ctx.displays,
                                        "resolution_switch_rollback",
                                    )
                                    .await;
                                ctx.privacy_curtain.refresh_geometry();
                                tracing::warn!(
                                    rollback_ok,
                                    width = *ctx.width,
                                    height = *ctx.height,
                                    "Rolled back host display resolution after encoder rebuild failure"
                                );
                            } else {
                                ctx.privacy_curtain.refresh_geometry();
                                tracing::info!(
                                    req_w,
                                    req_h,
                                    applied_w = mw,
                                    applied_h = mh,
                                    refresh_hz,
                                    ?tier,
                                    rebuilt_ok,
                                    "Switched remote display resolution live (session temporary)"
                                );
                            }
                        }
                        ResolutionSwitchOutcome::AlreadyAtTarget { .. } => {
                            if *ctx.active_ars_scale != ResolutionScale::Full
                                || ctx.encoder.encoded_dimensions() != ctx.capture.dimensions()
                            {
                                let _ = rebuild_encoder_native_and_sync_displays(
                                    &*ctx.capture,
                                    ctx.session,
                                    ctx.session_codec,
                                    *ctx.active_target_fps,
                                    *ctx.active_monitor_idx,
                                    *ctx.session_prefer_yuv444,
                                    ctx.abr,
                                    ctx.encoder,
                                    ctx.width,
                                    ctx.height,
                                    ctx.active_ars_scale,
                                    ctx.last_ars_switch_at,
                                    ctx.encoder_dev_gen,
                                    ctx.last_backend_name,
                                    ctx.consecutive_encode_errors,
                                    ctx.next_force_idr,
                                    ctx.last_idr_at,
                                    ctx.displays,
                                    "resolution_already_at_target",
                                )
                                .await;
                            } else {
                                *ctx.displays = ctx.capture.list_displays();
                                #[cfg(windows)]
                                decorate_displays_with_input_status(ctx.displays);
                                send_display_list(
                                    ctx.session,
                                    *ctx.active_monitor_idx,
                                    &*ctx.displays,
                                )
                                .await;
                                *ctx.next_force_idr = true;
                            }
                        }
                        outcome @ (ResolutionSwitchOutcome::RejectedSecureDesktop
                        | ResolutionSwitchOutcome::UnsupportedOrFailed { .. }) => {
                            let (live_w, live_h) = ctx.capture.dimensions();
                            if req_w <= live_w
                                && req_h <= live_h
                                && (req_w, req_h) != (live_w, live_h)
                            {
                                let sw = (req_w & !1).clamp(640.min(live_w), live_w);
                                let sh = (req_h & !1).clamp(480.min(live_h), live_h);
                                match MfHardwareEncoder::new_scaled_with_chroma(
                                    ctx.capture.device().clone(),
                                    ctx.capture.context().clone(),
                                    ctx.session_codec,
                                    live_w,
                                    live_h,
                                    sw,
                                    sh,
                                    u32::from(*ctx.active_target_fps),
                                    ctx.abr.current_bitrate_kbps().max(800),
                                    *ctx.session_prefer_yuv444,
                                ) {
                                    Ok(rebuilt) => {
                                        tracing::info!(
                                            ?outcome,
                                            src_w = live_w,
                                            src_h = live_h,
                                            enc_w = sw,
                                            enc_h = sh,
                                            "OS resolution switch unavailable; degraded safely to zero-copy GPU scale"
                                        );
                                        *ctx.encoder = rebuilt;
                                        *ctx.width = live_w;
                                        *ctx.height = live_h;
                                        #[cfg(windows)]
                                        sync_active_monitor_rect(
                                            ctx.capture.active_monitor_rect(),
                                        );
                                        sync_encoder_topology_tracking(
                                            ctx.encoder_dev_gen,
                                            ctx.last_backend_name,
                                            ctx.capture.device_generation(),
                                            ctx.capture.backend_name,
                                        );
                                        *ctx.manual_gpu_scale_override = Some((sw, sh));
                                        *ctx.active_ars_scale = ResolutionScale::Full;
                                        *ctx.last_ars_switch_at = Some(Instant::now());
                                        *ctx.consecutive_encode_errors = 0;
                                        *ctx.next_force_idr = true;
                                        *ctx.last_idr_at = None;
                                    }
                                    Err(err) => {
                                        tracing::warn!(
                                            %err,
                                            ?outcome,
                                            req_w,
                                            req_h,
                                            "GPU scale fallback after unsupported OS mode also failed; keeping current resolution"
                                        );
                                    }
                                }
                            } else {
                                tracing::warn!(
                                    ?outcome,
                                    req_w,
                                    req_h,
                                    width = live_w,
                                    height = live_h,
                                    "Requested resolution unsupported by active display; keeping current resolution"
                                );
                            }
                            *ctx.displays = ctx.capture.list_displays();
                            #[cfg(windows)]
                            decorate_displays_with_input_status(ctx.displays);
                            send_display_list(ctx.session, *ctx.active_monitor_idx, &*ctx.displays)
                                .await;
                        }
                    }
                }
            }
            let ars_req = rc.ars_mode_request();
            *ctx.session_ars_enabled =
                apply_ars_mode_request(ctx.args.no_ars, *ctx.session_ars_enabled, ars_req);
            if ars_req == ArsModeRequest::ClarityLockNative {
                ctx.abr.reset_resolution_scale();
                if *ctx.active_ars_scale != ResolutionScale::Full
                    && ctx.manual_gpu_scale_override.is_none()
                {
                    match MfHardwareEncoder::new_scaled_with_chroma(
                        ctx.capture.device().clone(),
                        ctx.capture.context().clone(),
                        ctx.session_codec,
                        *ctx.width,
                        *ctx.height,
                        *ctx.width,
                        *ctx.height,
                        u32::from(*ctx.active_target_fps),
                        ctx.abr.current_bitrate_kbps().max(800),
                        *ctx.session_prefer_yuv444,
                    ) {
                        Ok(rebuilt) => {
                            *ctx.encoder = rebuilt;
                            *ctx.active_ars_scale = ResolutionScale::Full;
                            *ctx.last_ars_switch_at = Some(Instant::now());
                            *ctx.consecutive_encode_errors = 0;
                            *ctx.next_force_idr = true;
                            *ctx.last_idr_at = None;
                            tracing::info!(
                                width = *ctx.width,
                                height = *ctx.height,
                                "Client locked native clarity (ars_mode=2); restored native 100% resolution immediately"
                            );
                        }
                        Err(err) => {
                            tracing::warn!(
                                %err,
                                "Failed to rebuild native encoder on clarity-lock request"
                            );
                        }
                    }
                }
            }
            let chroma_req = rc.chroma_mode_request();
            let desired_444 = match chroma_req {
                ChromaModeRequest::Unchanged => None,
                ChromaModeRequest::Yuv420 => Some(false),
                ChromaModeRequest::Yuv444 => Some(true),
            };
            if let Some(want_444) = desired_444 {
                let target_444 = want_444 && ctx.host_caps.supports_yuv444;
                if target_444 != *ctx.session_prefer_yuv444 || target_444 != ctx.encoder.is_yuv444()
                {
                    *ctx.session_prefer_yuv444 = target_444;
                    let (enc_w, enc_h) = resolve_recovery_encode_dims(
                        *ctx.manual_gpu_scale_override,
                        *ctx.active_ars_scale,
                        *ctx.width,
                        *ctx.height,
                    );
                    match MfHardwareEncoder::new_scaled_with_chroma(
                        ctx.capture.device().clone(),
                        ctx.capture.context().clone(),
                        ctx.session_codec,
                        *ctx.width,
                        *ctx.height,
                        enc_w,
                        enc_h,
                        u32::from(*ctx.active_target_fps),
                        ctx.abr.current_bitrate_kbps().max(800),
                        *ctx.session_prefer_yuv444,
                    ) {
                        Ok(rebuilt) => {
                            let actual_444 = rebuilt.is_yuv444();
                            *ctx.encoder = rebuilt;
                            *ctx.session_prefer_yuv444 = actual_444;
                            *ctx.consecutive_encode_errors = 0;
                            *ctx.next_force_idr = true;
                            *ctx.last_idr_at = None;
                            tracing::info!(
                                requested_444 = want_444,
                                actual_444,
                                "Applied live chroma subsampling reconfigure"
                            );
                        }
                        Err(err) => {
                            tracing::warn!(
                                %err,
                                requested_444 = want_444,
                                "Failed to rebuild encoder on chroma reconfigure; keeping current stream"
                            );
                        }
                    }
                }
            }
            if rc.force_keyframe {
                *ctx.next_force_idr = true;
                // When a PLI arrives mid-stream (not initial startup) without an explicit user bitrate/monitor/resolution/ARS change,
                // gently pre-trim bitrate & raise FEC so the recovery IDR stays compact and arrives cleanly!
                if rc.target_bitrate_kbps == 0
                    && !rc.request_cursor_shape
                    && rc.monitor_index == 0xFF
                    && res_req == ResolutionRequest::Unchanged
                    && ars_req == ArsModeRequest::Unchanged
                    && ctx.frame_id > 15
                    && (ctx.abr.state() == CongestionState::Overusing
                        || ctx.last_idr_at
                            .is_some_and(|t| t.elapsed() < Duration::from_secs(4)))
                {
                    let d = ctx.abr.on_pli_loss_hint();
                    if d.should_reconfigure_encoder {
                        let _ = ctx.encoder.set_bitrate_kbps(d.target_bitrate_kbps);
                    }
                }
            }
            if rc.request_cursor_shape {
                if ctx.last_cursor_shape_payload.is_none() {
                    if let Some(shape) = ctx.capture.extract_current_cursor() {
                        ctx.cursor_cache.insert(shape.clone());
                        let mut buf = Vec::new();
                        shape.encode(&mut buf);
                        *ctx.last_cursor_shape_payload = Some(buf);
                    }
                }
                if let Some(payload) = &*ctx.last_cursor_shape_payload {
                    let _ = ctx.session.send_packet(PacketKind::CursorShape, 0, payload).await;
                }
            }
        }
        HostControlMsg::Clipboard(cp) => {
            let applied = ctx.clipboard_sync.apply_remote(&cp.text);
            tracing::info!(
                seq = cp.seq,
                bytes = cp.text.len(),
                applied,
                "Synced incoming remote clipboard text to host"
            );
        }
        HostControlMsg::ClipboardImage(chunk) => {
            match ctx.clip_img_asm.push_chunk(&chunk) {
                Ok(Some(img)) => {
                    let applied = ctx.clipboard_sync.apply_remote_image(&img.png_bytes);
                    tracing::info!(
                        image_id = img.image_id,
                        bytes = img.png_bytes.len(),
                        applied,
                        "Synced incoming remote clipboard PNG image to host"
                    );
                }
                Ok(None) => {}
                Err(err) => {
                    tracing::debug!(%err, "Dropped malformed clipboard image chunk");
                }
            }
        }
        HostControlMsg::SystemAction(act) => {
            if act == RemoteSystemAction::PullClipboardFiles {
                let _ = ctx.ft_tx.try_send(HostFileTransferCmd::PullClipboardFiles);
            } else if matches!(
                act,
                RemoteSystemAction::TogglePrivacyCurtain
                    | RemoteSystemAction::EnablePrivacyCurtain
                    | RemoteSystemAction::DisablePrivacyCurtain
            ) {
                let sec_desktop = host_on_secure_desktop();
                let res = match act {
                    RemoteSystemAction::TogglePrivacyCurtain => {
                        ctx.privacy_curtain.toggle(ctx.capture.backend_name, sec_desktop)
                    }
                    RemoteSystemAction::EnablePrivacyCurtain => ctx.privacy_curtain
                        .enable(ctx.capture.backend_name, sec_desktop)
                        .map(|()| true),
                    RemoteSystemAction::DisablePrivacyCurtain => {
                        ctx.privacy_curtain.disable();
                        Ok(false)
                    }
                    _ => unreachable!(),
                };
                match res {
                    Ok(active) => {
                        tracing::info!(
                            active,
                            backend = ctx.capture.backend_name,
                            "Handled remote privacy curtain action"
                        );
                    }
                    Err(reason) => {
                        tracing::warn!(
                            %reason,
                            backend = ctx.capture.backend_name,
                            sec_desktop,
                            "Rejected privacy curtain activation safely"
                        );
                    }
                }
                // Force an immediate frame so the client HUD receives updated PRIVACY_CURTAIN_ACTIVE flag.
                *ctx.next_force_idr = true;
            } else if !ctx.args.no_input_inject {
                if matches!(
                    act,
                    RemoteSystemAction::CtrlAltDel | RemoteSystemAction::LockScreen
                ) {
                    // Safety invariant: ALWAYS destroy physical-screen curtain BEFORE entering SAS/Lock/Secure Desktop!
                    ctx.privacy_curtain.disable();
                }
                if act == RemoteSystemAction::SwitchNextMonitor {
                    *ctx.displays = ctx.capture.list_displays();
                    if ctx.displays.len() > 1 {
                        let next_mon = (*ctx.active_monitor_idx + 1) % (ctx.displays.len() as u8);
                        if ctx.capture.switch_monitor(u32::from(next_mon)).unwrap_or(false) {
                            *ctx.manual_gpu_scale_override = None;
                            *ctx.active_monitor_idx = next_mon;
                            let rebuilt_ok = rebuild_encoder_native_and_sync_displays(
                                &*ctx.capture,
                                ctx.session,
                                ctx.session_codec,
                                *ctx.active_target_fps,
                                *ctx.active_monitor_idx,
                                *ctx.session_prefer_yuv444,
                                ctx.abr,
                                ctx.encoder,
                                ctx.width,
                                ctx.height,
                                ctx.active_ars_scale,
                                ctx.last_ars_switch_at,
                                ctx.encoder_dev_gen,
                                ctx.last_backend_name,
                                ctx.consecutive_encode_errors,
                                ctx.next_force_idr,
                                ctx.last_idr_at,
                                ctx.displays,
                                "switch_next_monitor",
                            )
                            .await;
                            ctx.privacy_curtain.refresh_geometry();
                            tracing::info!(
                                monitor = *ctx.active_monitor_idx,
                                rebuilt_ok,
                                "Switched to next host monitor live"
                            );
                        }
                    }
                } else {
                    #[cfg(windows)]
                    execute_system_action(act, ctx.cur_host_muted);
                }
            }
        }
        HostControlMsg::Preempted(pending) => {
            tracing::info!(
                route = pending.route_mode().label(),
                "Client reconnect handshake arrived during active session; preempting immediately"
            );
            *ctx.pending_handshake = Some(pending);
            return true;
        }
        HostControlMsg::Disconnected => {
            return true;
        }
    }

    false
}
