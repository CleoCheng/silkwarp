//! SilkWarp v5 Native Single-Process Client (`sw-client`).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
#![allow(clippy::single_match, clippy::collapsible_match)]
//!
//! Full end-to-end native streaming viewer:
//!   - Video: AEAD UDP -> Striped FEC recovery -> MF Hardware Decoder -> D3D11 Flip-Model Waitable SwapChain
//!   - Audio: 48kHz stereo IMA-ADPCM -> WASAPI low-latency playback
//!   - Cursor: True 0ms zero-ghosting native Win32 `HCURSOR`
//!   - Live Controls: `Ctrl+Alt+M` host mute, `Ctrl+Alt+1..4` live 5M/10M/20M/35M bitrate, `Ctrl+Alt+S` switch monitor, `Ctrl+Alt+R` switch resolution, `Ctrl+Alt+P` full-key passthrough (bare `F5..F9` pass through to remote)

mod cli;
mod file_sender;
mod session_ops;
#[cfg(test)]
mod tests;

use crate::cli::{
    classify_stream_scale, format_codec_badge,
    format_title_scale_tag, is_active_display_gdi, resolve_client_secret, select_supported_codec,
    Args, HighResTimerGuard,
};
use crate::session_ops::{
    build_hud_telemetry, dispatch_hud_actions, format_relative_mouse_title_prefix,
    format_title_hotkey_hint, init_viewer_window, initial_control_reconfig_chroma,
    pending_resolution_settle_delay, plan_decoder_rebuild, poll_reconnect_and_direct_upgrade,
    poll_win32_events_and_hotkeys, rtt_scaled_keyframe_wait, rtt_scaled_pli_cooldown,
    rtt_scaled_video_stall_watchdog, send_file_step, send_receiver_outcome,
    should_settle_unchanged_resolution, ClientMicWorker, PendingResolutionChange,
    ReconnectUpgradeCtx, ViewerControlFlow, ViewerEventCtx,
};
use anyhow::Result;
use clap::Parser;
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use sw_audio_win::WasapiAudioPlayer;
use sw_codec_win::{create_hardware_d3d11_device, MfHardwareDecoder};
use sw_proto::{
    audio::{decode_ima_adpcm, AudioCodec, AudioFramePacket},
    clipboard_image::{ClipboardImageAssembler, ClipboardImageChunk},
    cursor::{CursorShape, CursorState},
    fec::{FecFrameAssembler, ReassembledFrame},
    file_transfer::{
        is_host_originated, FileTransferPacket, FileTransferStatus, TransferDirection,
        TRANSFER_ID_HOST_BIT,
    },
    frame_flags, ArsModeRequest, ChromaModeRequest, ClipboardTextPacket, ControlReconfig,
    DisplayInfo, DisplayListPacket, PacketKind, VideoShardHeader,
};
use sw_render_win::{
    emergency_release_cursor_clip,
    hotkeys::{load_hotkey_overrides, HotkeyFileWatcher, HotkeyOverrides, ResolvedHotkeys},
    StreamScaleReason,
};
use sw_transport::{
    clipboard::{ClipboardImageTxQueue, ClipboardPayload, ClipboardSync},
    connect_client_smart_with_options, now_us, resolve_endpoints_dual_stack,
    resolve_ipv4_endpoints, DirectUpgradeResult, ReceiverTelemetry,
};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    // Anti-lockout path #9: unconditionally release any active ClipCursor on panic!
    {
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            emergency_release_cursor_clip();
            prev_hook(info);
        }));
    }

    #[cfg(windows)]
    let _timer_guard = HighResTimerGuard::acquire();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();
    let (requested_codec, codec) = select_supported_codec(&args.codec);

    let raw_direct_list: Vec<String> = args.connect.iter().cloned().collect();
    let mut direct_addrs: Vec<SocketAddr> = resolve_endpoints_dual_stack(&raw_direct_list).await;
    let relay_addrs: Vec<SocketAddr> = resolve_ipv4_endpoints(&args.relay).await;
    if direct_addrs.is_empty() && relay_addrs.is_empty() {
        direct_addrs.push("127.0.0.1:19850".parse()?);
    }

    let effective_secret = resolve_client_secret(&args.secret);
    let requested_fps = sw_proto::clamp_target_fps(args.fps);
    let t0 = Instant::now();
    let mut session = connect_client_smart_with_options(
        &direct_addrs,
        &relay_addrs,
        args.host_id.trim(),
        &effective_secret,
        args.force_relay,
        codec,
        3840,
        2160,
        requested_fps,
        args.bitrate_kbps,
        args.yuv444,
        Duration::from_secs(6),
        None,
    )
    .await?;
    let handshake_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let neg = session.negotiated.clone();
    let mut active_codec = neg.preferred_codec;
    let mut active_yuv444 = neg.prefer_yuv444;
    let mut active_codec_label = format_codec_badge(active_codec, active_yuv444);
    tracing::info!(
        host = %session.peer_addr(),
        route = session.route_mode().label(),
        handshake_ms = format!("{handshake_ms:.2}"),
        width = neg.max_width,
        height = neg.max_height,
        codec = active_codec.name(),
        yuv444 = active_yuv444,
        fps = neg.target_fps,
        bitrate_kbps = neg.target_bitrate_kbps,
        psk_auth = !effective_secret.is_empty(),
        "Connected via SilkWarp v5 AEAD UDP"
    );

    let mut route_cn = match session.route_mode() {
        sw_transport::RouteMode::DirectLan => "局域网直连",
        sw_transport::RouteMode::PublicP2P => "公网P2P",
        sw_transport::RouteMode::PublicRelay => "公网中继",
    };

    let mut audio_volume: u8 = args.audio_volume.min(150);
    let mut audio_device_id: Option<String> = Some(args.audio_device.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut audio_player = if args.bench_seconds == 0 && !args.no_audio {
        WasapiAudioPlayer::new_for_device(audio_device_id.as_deref(), audio_volume)
            .or_else(|_| WasapiAudioPlayer::new_for_device(None, audio_volume))
            .ok()
    } else {
        None
    };
    if let Some(id) = audio_player
        .as_ref()
        .map(|p| p.device_id())
        .filter(|s| !s.is_empty())
    {
        audio_device_id = Some(id.to_string());
    }
    let mut audio_device_label = audio_player
        .as_ref()
        .map(|p| p.device_name().to_string())
        .unwrap_or_else(|| {
            if args.no_audio {
                "已禁用音频".to_string()
            } else {
                "默认输出".to_string()
            }
        });

    let hk_overrides = if args.bench_seconds == 0 {
        load_hotkey_overrides()
    } else {
        HotkeyOverrides::default()
    };
    let mut resolved_hotkeys = ResolvedHotkeys::from_overrides(&hk_overrides);
    let mut hotkey_watcher = HotkeyFileWatcher::new(resolved_hotkeys.clone());
    let mut last_hotkey_watch = Instant::now();
    let mut title_hotkey_hint = format_title_hotkey_hint(&resolved_hotkeys);

    let (mut viewer, startup_hotkey_conflict, mut yuv444_downgrade_toast_shown) = init_viewer_window(
        &args, &neg, route_cn, &title_hotkey_hint, &resolved_hotkeys, &hk_overrides,
        audio_volume, &audio_device_label, &active_codec_label,
        requested_codec, codec, active_codec, active_yuv444,
    )?;

    let headless_dev = if viewer.is_none() {
        create_hardware_d3d11_device().ok()
    } else {
        None
    };
    let mut yuv444_fallback_requested = false;
    let mut force_hud_refresh = false;
    let mut decoder = match MfHardwareDecoder::new_with_chroma(
        viewer.as_ref().map(|v| v.device()).or(headless_dev.as_ref()),
        active_codec,
        u32::from(neg.max_width),
        u32::from(neg.max_height),
        active_yuv444,
    ) {
        Ok(d) => d,
        Err(err) if active_yuv444 => {
            tracing::warn!(%err, "Initial YUV 4:4:4 decoder init failed; falling back to 4:2:0");
            active_yuv444 = false;
            yuv444_fallback_requested = true;
            active_codec_label = format_codec_badge(active_codec, active_yuv444);
            force_hud_refresh = true;
            if !startup_hotkey_conflict && !yuv444_downgrade_toast_shown {
                yuv444_downgrade_toast_shown = true;
                if let Some(v) = viewer.as_mut() {
                    v.show_hud_toast_for(
                        "ℹ 当前显卡/驱动不支持 4:4:4，已自动使用 BT.709 4:2:0",
                        Duration::from_millis(4000),
                    );
                }
            }
            MfHardwareDecoder::new_with_chroma(
                viewer.as_ref().map(|v| v.device()).or(headless_dev.as_ref()),
                active_codec,
                u32::from(neg.max_width),
                u32::from(neg.max_height),
                false,
            )?
        }
        Err(err) => return Err(err),
    };

    let mut assembler = FecFrameAssembler::new(32);
    let mut telemetry = ReceiverTelemetry::new();
    // Use exact 1-RTT measured inside `perform_client_handshake_on_route` (excludes local GUI/D3D11/MF
    // init and LAN broadcast wait so low-latency LAN never gets misclassified as high-RTT!).
    let init_rtt_us = session.initial_rtt_us().clamp(4_000, 1_500_000);
    telemetry.seed_rtt_us(init_rtt_us);
    assembler.set_rtt_ms((init_rtt_us / 1000).max(4));
    let mut rx_buf = vec![0u8; 65536];

    // Flush stale VideoShard/AudioFrame packets that queued during GUI window / D3D11 / decoder init (~300-800ms),
    // while preserving initial DisplayList & CursorShape/CursorState metadata!
    let mut initial_display_list: Option<DisplayListPacket> = None;
    while let Some((hdr, body)) = session.try_recv_packet(&mut rx_buf) {
        match hdr.kind {
            PacketKind::DisplayList => {
                if let Ok(dl) = DisplayListPacket::decode(&body) {
                    initial_display_list = Some(dl);
                }
            }
            PacketKind::CursorShape => {
                if let Ok(shape) = CursorShape::decode(&body) {
                    if let Some(v) = viewer.as_ref() {
                        v.update_cursor_shape(&shape);
                    }
                }
            }
            PacketKind::CursorState => {
                if let Ok(cs) = CursorState::decode(&body) {
                    if let Some(v) = viewer.as_ref() {
                        v.update_cursor_state(cs.shape_id, cs.visible);
                    }
                }
            }
            _ => {}
        }
    }
    let mut display_list: Vec<DisplayInfo> = Vec::new();
    let mut active_display_index: u8 = 0;
    let mut native_w: u16 = neg.max_width;
    let mut native_h: u16 = neg.max_height;
    let mut initial_display_count: usize = 0;
    if let Some(dl) = initial_display_list {
        initial_display_count = dl.displays.len();
        active_display_index = dl.active_index;
        display_list = dl.displays.clone();
        if let Some(active_d) = display_list
            .iter()
            .find(|d| d.index == active_display_index)
            .or_else(|| display_list.first())
        {
            if active_d.width >= 64 && active_d.height >= 64 {
                native_w = active_d.width;
                native_h = active_d.height;
            }
        }
        let uipi = display_list.iter().any(|d| d.name.contains("[UIPI]"));
        tracing::info!(
            active = active_display_index,
            displays = display_list.len(),
            details = ?display_list,
            "Received initial host multi-monitor display list"
        );
        if let Some(v) = viewer.as_mut() {
            v.set_displays(&display_list, active_display_index);
            if uipi && !startup_hotkey_conflict {
                v.show_hud_toast("⚠ 远端前景窗口为管理员权限，请在被控端开启「管理员权限受控」");
            }
        }
    }
    let mut session_clarity_lock = args.no_ars;
    {
        let init_rc = ControlReconfig {
            force_keyframe: true,
            request_cursor_shape: true,
            ars_mode: if session_clarity_lock {
                ArsModeRequest::ClarityLockNative as u8
            } else {
                ArsModeRequest::Unchanged as u8
            },
            chroma_mode: initial_control_reconfig_chroma(
                args.yuv444,
                active_yuv444,
                yuv444_fallback_requested,
            ) as u8,
            ..ControlReconfig::default()
        };
        let mut init_buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
        init_rc.encode(&mut init_buf);
        let _ = session
            .send_packet(PacketKind::ControlReconfig, 0, &init_buf)
            .await;
        // Seed host pacing immediately with the measured 1-RTT handshake duration + fire immediate Ping
        // so high-RTT Mesh/VPN routes engage smooth token-bucket pacing from frame #1!
        let init_fb = telemetry.build_report(0, false);
        let mut init_fb_buf = Vec::with_capacity(32);
        init_fb.encode(&mut init_fb_buf);
        let _ = session
            .send_packet(PacketKind::FeedbackReport, 0, &init_fb_buf)
            .await;
        let _ = session
            .send_packet(PacketKind::Ping, 0, &now_us().to_le_bytes())
            .await;
    }

    let started = Instant::now();
    let mut session_started_at = Instant::now();
    let mut last_feedback = Instant::now();
    let mut last_ping = Instant::now();
    let mut last_title_update = Instant::now();
    let mut last_pli_sent: Option<Instant> = None;
    let mut last_rx_packet_at = Instant::now();
    let mut last_video_frame_at = Instant::now();
    let mut clipboard_sync = ClipboardSync::new();
    let mut clip_img_asm = ClipboardImageAssembler::new();
    let mut clip_img_tx = ClipboardImageTxQueue::new();
    let mut clip_img_buf: Vec<u8> = Vec::with_capacity(1100);
    let mut last_clipboard_poll = Instant::now();
    let mut last_loss_permille: u16 = 0;
    let mut privacy_curtain_active = false;
    let mut pending_curtain_enable_at: Option<Instant> = None;
    let mut last_transfer_hud_refresh = Instant::now();
    let mut last_transfer_active_hud = false;
    let mut awaiting_keyframe = false;
    let mut awaiting_keyframe_since: Option<Instant> = None;
    let mut consecutive_decode_errors: u32 = 0;
    let mut reconnect_rx: Option<
        std::sync::mpsc::Receiver<Result<sw_transport::EncryptedUdpSession>>,
    > = None;
    let mut last_reconnect_attempt: Option<Instant> = None;
    let mut consecutive_reconnect_attempts: u32 = 0;
    let mut last_failed_relay: Option<SocketAddr> = None;
    let mut frames_since_reconnect: u64 = 0;
    let mut active_bitrate_kbps = neg.target_bitrate_kbps;
    let mut stream_w: u16 = neg.max_width;
    let mut stream_h: u16 = neg.max_height;
    let mut last_frame_flags: u16 = 0;
    let mut remote_res_modified = false;
    let mut resolution_cycle_idx: usize = 0;
    let mut pending_res: Option<PendingResolutionChange> = None;
    let mut passthrough_mode = false;
    let mut relative_mouse_mode = false;
    // Bidirectional voice: strictly default MUTED (zero mic handle, zero traffic until user opts in!)
    // Session-level monotonic `mic_seq` persists across mute/unmute toggles so host audio reorder
    // buffer never sees a reset-to-zero drop storm.
    let mut mic_enabled = false;
    let mut mic_worker: Option<ClientMicWorker> = None;
    let mic_seq = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    // Background mid-session Relay -> Direct seamless upgrade state machine (30s -> 60s -> 120s backoff)
    let mut upgrade_failures: u32 = 0;
    let mut last_upgrade_attempt: Option<Instant> = None;
    let mut upgrade_rx: Option<std::sync::mpsc::Receiver<Option<DirectUpgradeResult>>> = None;
    let mut wake_toast_shown = false;
    let mut host_muted = false;
    let mut window_frames_in_period: u64 = 0;
    let mut acked_frame_id: u32 = 0;
    let mut pending_pli = false;
    let mut decoded_frames: u64 = 0;
    let mut audio_frames_rx: u64 = 0;
    let mut display_count: usize = initial_display_count;
    let mut cursor_separated_frames: u64 = 0;
    let mut cursor_shapes_received: u64 = 0;
    let mut cursor_states_received: u64 = 0;
    let mut total_decode_us: u64 = 0;
    let mut total_e2e_us: u64 = 0;
    let mut mid_bench_reconfig_sent = false;
    let mut current_rx_kbps: u32 = 0;
    let mut input_buf: Vec<u8> = Vec::with_capacity(16);
    let mut nack_buf: Vec<u8> = Vec::with_capacity(64);
    let mut fb_buf: Vec<u8> = Vec::with_capacity(32);
    let mut ft_buf: Vec<u8> = Vec::with_capacity(1200);
    let mut file_sender = file_sender::FileSender::new(TransferDirection::ClientToHost, "远端桌面");
    let mut file_receiver = file_sender::FileReceiver::new_with_resolver(Box::new(
        file_sender::resolve_downloads_silkwarp_dir,
    ));
    let mut last_ft_rx_idle_check = Instant::now();

    loop {
        if args.bench_seconds > 0 {
            let elapsed = started.elapsed();
            if !mid_bench_reconfig_sent
                && elapsed >= Duration::from_secs(args.bench_seconds / 2).max(Duration::from_secs(1))
            {
                mid_bench_reconfig_sent = true;
                let rc = ControlReconfig {
                    target_bitrate_kbps: (args.bitrate_kbps / 2).max(6_000),
                    force_keyframe: true,
                    request_cursor_shape: true,
                    ..ControlReconfig::default()
                };
                let mut buf = Vec::new();
                rc.encode(&mut buf);
                let _ = session.send_packet(PacketKind::ControlReconfig, 0, &buf).await;
                tracing::info!(
                    new_bitrate_kbps = rc.target_bitrate_kbps,
                    "Sent mid-stream live bitrate reconfigure (zero restart test)"
                );
            }
            if elapsed >= Duration::from_secs(args.bench_seconds) {
                break;
            }
        }

        let mut dropped_files_batch: Vec<std::path::PathBuf> = Vec::new();
        if let Some(v) = viewer.as_mut() {
            let mut hud_needs_refresh = false;
            let mut vctx = ViewerEventCtx {
                args: &args, session: &mut session, active_codec_label: &active_codec_label, route_cn,
                audio_volume: &mut audio_volume, audio_device_id: &mut audio_device_id,
                audio_player: &mut audio_player, audio_device_label: &mut audio_device_label,
                resolved_hotkeys: &mut resolved_hotkeys, hotkey_watcher: &mut hotkey_watcher,
                last_hotkey_watch: &mut last_hotkey_watch, title_hotkey_hint: &mut title_hotkey_hint,
                force_hud_refresh: &mut force_hud_refresh, assembler: &assembler, telemetry: &telemetry,
                display_list: &mut display_list, active_display_index: &mut active_display_index,
                native_w: &mut native_w, native_h: &mut native_h,
                session_clarity_lock: &mut session_clarity_lock, clipboard_sync: &mut clipboard_sync,
                clip_img_tx: &mut clip_img_tx, last_title_update: &mut last_title_update,
                last_loss_permille, privacy_curtain_active: &mut privacy_curtain_active,
                pending_curtain_enable_at: &mut pending_curtain_enable_at,
                last_transfer_hud_refresh: &mut last_transfer_hud_refresh,
                last_transfer_active_hud: &mut last_transfer_active_hud, reconnect_rx: &reconnect_rx,
                active_bitrate_kbps: &mut active_bitrate_kbps, stream_w: &mut stream_w,
                stream_h: &mut stream_h, last_frame_flags,
                remote_res_modified: &mut remote_res_modified,
                resolution_cycle_idx: &mut resolution_cycle_idx, pending_res: &mut pending_res,
                passthrough_mode: &mut passthrough_mode,
                relative_mouse_mode: &mut relative_mouse_mode, mic_enabled: &mut mic_enabled,
                mic_worker: &mut mic_worker, mic_seq: &mic_seq, host_muted: &mut host_muted,
                window_frames_in_period: &mut window_frames_in_period, decoded_frames,
                current_rx_kbps, input_buf: &mut input_buf, ft_buf: &mut ft_buf,
                file_sender: &mut file_sender, file_receiver: &mut file_receiver,
                dropped_files_batch: &mut dropped_files_batch,
            };
            match dispatch_hud_actions(v, &mut vctx, &mut hud_needs_refresh).await {
                ViewerControlFlow::ExitOk => return Ok(()),
                ViewerControlFlow::BreakLoop => break,
                ViewerControlFlow::Continue => {}
            }
            match poll_win32_events_and_hotkeys(v, &mut vctx, &mut hud_needs_refresh).await {
                ViewerControlFlow::ExitOk => return Ok(()),
                ViewerControlFlow::BreakLoop => break,
                ViewerControlFlow::Continue => {}
            }
        }
        // Bidirectional client microphone worker drain (non-blocking bounded sync_channel(8), zero loop jitter)
        if args.bench_seconds == 0 && mic_enabled {
            let mut mic_failed = false;
            if let Some(worker) = mic_worker.as_ref() {
                loop {
                    match worker.rx.try_recv() {
                        Ok(Ok(pkt_bytes)) => {
                            if reconnect_rx.is_none() {
                                let _ = session
                                    .send_packet(PacketKind::MicAudioFrame, 0, &pkt_bytes)
                                    .await;
                            }
                        }
                        Ok(Err(err)) => {
                            tracing::warn!(%err, "Client WASAPI microphone capture error; muting safely");
                            mic_failed = true;
                            break;
                        }
                        Err(std::sync::mpsc::TryRecvError::Empty) => break,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            tracing::warn!("Client WASAPI microphone worker disconnected; muting safely");
                            mic_failed = true;
                            break;
                        }
                    }
                }
            }
            if mic_failed {
                if let Some(w) = mic_worker.take() {
                    w.stop_and_join();
                }
                mic_enabled = false;
                force_hud_refresh = true;
                if let Some(v) = viewer.as_mut() {
                    v.show_hud_toast("⚠ 麦克风设备已断开，已自动闭麦");
                }
            }
        }
        // Pending resolution feedback timeout & delayed unchanged-DisplayList evaluation
        if let Some(p) = pending_res.as_ref() {
            let rtt_ms = (telemetry.last_rtt_us / 1000).max(4);
            let expire_limit = Duration::from_millis(3000)
                .max(pending_resolution_settle_delay(rtt_ms) + Duration::from_millis(1500));
            if p.sent_at.elapsed() >= expire_limit {
                pending_res = None;
            } else if should_settle_unchanged_resolution(
                p.sent_at.elapsed(),
                p.unchanged_display_list_at.map(|t| t.elapsed()),
                rtt_ms,
            ) {
                let p = pending_res.take().unwrap();
                if let Some(v) = viewer.as_mut() {
                    if p.is_restore {
                        remote_res_modified = false;
                        v.show_hud_toast(&format!(
                            "✓ 已恢复远端原始分辨率 {native_w}×{native_h}"
                        ));
                    } else if native_w == p.target_w && native_h == p.target_h {
                        v.show_hud_toast(&format!("当前已是 {native_w}×{native_h}"));
                    } else if stream_w != native_w || stream_h != native_h {
                        remote_res_modified = true;
                        v.show_hud_toast(&format!(
                            "⚠ 远端不支持系统切换，已自动启用 GPU 缩放 {stream_w}×{stream_h}"
                        ));
                    } else {
                        v.show_hud_toast(&format!(
                            "⚠ 远端屏幕不支持 {}×{}，保持当前 {native_w}×{native_h}",
                            p.target_w, p.target_h
                        ));
                    }
                }
            }
        }
        if !dropped_files_batch.is_empty() {
            let step = file_sender.enqueue_files(dropped_files_batch);
            send_file_step(&session, &mut viewer, &mut ft_buf, step).await;
        }
        if args.bench_seconds == 0 && reconnect_rx.is_none() && file_sender.is_active_or_queued() {
            let rtt_ms = (telemetry.last_rtt_us / 1000).max(4);
            let video_congested =
                awaiting_keyframe || (current_rx_kbps > 0 && current_rx_kbps < 2_500);
            let step = file_sender.poll_outbound(
                Instant::now(),
                session.route_mode(),
                rtt_ms,
                video_congested,
            );
            send_file_step(&session, &mut viewer, &mut ft_buf, step).await;
        }
        if args.bench_seconds == 0
            && reconnect_rx.is_none()
            && file_receiver.is_active()
            && last_ft_rx_idle_check.elapsed() >= Duration::from_secs(2)
        {
            last_ft_rx_idle_check = Instant::now();
            let outcome = file_receiver.poll_idle_timeout();
            send_receiver_outcome(&session, &mut viewer, &mut ft_buf, outcome).await;
        }

        // Automatic bidirectional local -> remote UTF-8 text & PNG image clipboard sync (loop-free)
        if args.bench_seconds == 0
            && reconnect_rx.is_none()
            && last_clipboard_poll.elapsed() >= Duration::from_millis(450)
        {
            last_clipboard_poll = Instant::now();
            clip_img_asm.gc_expired(Instant::now());
            if let Some(payload) = clipboard_sync.poll_local_payload() {
                match payload {
                    ClipboardPayload::Text(cp) => {
                        let mut cp_buf = Vec::with_capacity(cp.text.len() + 12);
                        cp.encode(&mut cp_buf);
                        let _ = session
                            .send_packet(PacketKind::ClipboardText, 0, &cp_buf)
                            .await;
                    }
                    ClipboardPayload::Image {
                        image_id,
                        png_bytes,
                        ..
                    } => {
                        let chunks = clip_img_tx.enqueue(image_id, &png_bytes);
                        tracing::info!(
                            image_id,
                            bytes = png_bytes.len(),
                            chunks,
                            "Queued local client clipboard PNG image for paced sync"
                        );
                    }
                }
            }
        }
        // Non-blocking route- & congestion-aware paced outbound clipboard image chunks (never stalls 0ms input/video!)
        if args.bench_seconds == 0 && reconnect_rx.is_none() && !clip_img_tx.is_empty() {
            let video_congested =
                awaiting_keyframe || (current_rx_kbps > 0 && current_rx_kbps < 2_500);
            for chunk in clip_img_tx.drain_paced_for_route(
                Instant::now(),
                session.route_mode(),
                video_congested,
            ) {
                clip_img_buf.clear();
                chunk.encode(&mut clip_img_buf);
                let _ = session
                    .send_packet(PacketKind::ClipboardImage, 0, &clip_img_buf)
                    .await;
            }
        }

        // Non-blocking background auto-reconnect & SW5U Relay -> Direct upgrade: NEVER blocks Win32 pump!
        if args.bench_seconds == 0 {
            let mut rctx = ReconnectUpgradeCtx {
                args: &args, codec, direct_addrs: &mut direct_addrs, relay_addrs: &relay_addrs,
                effective_secret: &effective_secret, requested_fps, session: &mut session,
                active_codec: &mut active_codec, active_yuv444: &mut active_yuv444,
                active_codec_label: &mut active_codec_label, route_cn: &mut route_cn,
                viewer: &mut viewer, yuv444_fallback_requested: &mut yuv444_fallback_requested,
                force_hud_refresh: &mut force_hud_refresh, decoder: &mut decoder,
                assembler: &mut assembler, telemetry: &mut telemetry, session_clarity_lock,
                session_started_at: &mut session_started_at, last_pli_sent: &mut last_pli_sent,
                last_rx_packet_at: &mut last_rx_packet_at,
                last_video_frame_at: &mut last_video_frame_at, clip_img_asm: &mut clip_img_asm,
                clip_img_tx: &mut clip_img_tx, privacy_curtain_active: &mut privacy_curtain_active,
                pending_curtain_enable_at: &mut pending_curtain_enable_at,
                awaiting_keyframe: &mut awaiting_keyframe,
                awaiting_keyframe_since: &mut awaiting_keyframe_since,
                consecutive_decode_errors: &mut consecutive_decode_errors,
                reconnect_rx: &mut reconnect_rx, last_reconnect_attempt: &mut last_reconnect_attempt,
                consecutive_reconnect_attempts: &mut consecutive_reconnect_attempts,
                last_failed_relay: &mut last_failed_relay,
                frames_since_reconnect: &mut frames_since_reconnect,
                active_bitrate_kbps: &mut active_bitrate_kbps, stream_w: &mut stream_w,
                stream_h: &mut stream_h, upgrade_failures: &mut upgrade_failures,
                last_upgrade_attempt: &mut last_upgrade_attempt, upgrade_rx: &mut upgrade_rx,
                wake_toast_shown: &mut wake_toast_shown, acked_frame_id: &mut acked_frame_id,
                decoded_frames, fb_buf: &mut fb_buf, ft_buf: &mut ft_buf,
                file_sender: &mut file_sender, file_receiver: &mut file_receiver,
            };
            poll_reconnect_and_direct_upgrade(&mut rctx, |vw, c, w, h, yuv| {
                MfHardwareDecoder::new_with_chroma(
                    vw.map(|win| win.device()).or(headless_dev.as_ref()),
                    c, w, h, yuv,
                )
            })
            .await;
        }

        let live_rtt_ms = (telemetry.last_rtt_us / 1000).max(4);
        let pli_cooldown = rtt_scaled_pli_cooldown(live_rtt_ms);
        let kf_wait_limit = rtt_scaled_keyframe_wait(live_rtt_ms);
        let stall_watchdog = rtt_scaled_video_stall_watchdog(live_rtt_ms);

        // Continuous PLI keep-pumping while awaiting a recovery IDR (active in both GUI & bench modes!)
        if awaiting_keyframe && reconnect_rx.is_none() {
            if awaiting_keyframe_since.is_some_and(|t| t.elapsed() >= kf_wait_limit) {
                decoder.flush();
                awaiting_keyframe = false;
                awaiting_keyframe_since = None;
            } else if last_pli_sent.is_none_or(|t| t.elapsed() >= pli_cooldown) {
                last_pli_sent = Some(Instant::now());
                let rc = ControlReconfig {
                    force_keyframe: true,
                    ..ControlReconfig::default()
                };
                let mut pli_buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
                rc.encode(&mut pli_buf);
                let _ = session.send_packet(PacketKind::ControlReconfig, 0, &pli_buf).await;
                let _ = session.send_packet(PacketKind::ControlReconfig, 0, &pli_buf).await;
            }
        }

        // Video-stall watchdog: recover frozen frames in ~0.65s on LAN and ~1.15s on 270ms WAN/Mesh!
        if decoded_frames > 0
            && reconnect_rx.is_none()
            && last_video_frame_at.elapsed() >= stall_watchdog
            && last_pli_sent.is_none_or(|t| t.elapsed() >= pli_cooldown)
        {
            last_pli_sent = Some(Instant::now());
            if last_video_frame_at.elapsed() >= stall_watchdog + Duration::from_millis(750) {
                decoder.flush();
            }
            awaiting_keyframe = false;
            awaiting_keyframe_since = None;
            let rc = ControlReconfig {
                force_keyframe: true,
                ..ControlReconfig::default()
            };
            let mut pli_buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
            rc.encode(&mut pli_buf);
            let _ = session.send_packet(PacketKind::ControlReconfig, 0, &pli_buf).await;
            let _ = session.send_packet(PacketKind::ControlReconfig, 0, &pli_buf).await;
        }

        // CRITICAL: pause old-session Ping & FeedbackReport while background auto-reconnect is in flight
        // so we NEVER keep resetting the old session's host idle timeout during reconnect!
        // Proactive fast keepalive (200ms) when RX has been silent >=1.5s probes NAT mappings and
        // heals transient Wi-Fi micro-hiccups before the stall threshold ever triggers reconnect!
        let ping_interval = if last_rx_packet_at.elapsed() >= Duration::from_millis(1500) {
            Duration::from_millis(200)
        } else {
            Duration::from_millis(250)
        };
        if reconnect_rx.is_none() && last_ping.elapsed() >= ping_interval {
            last_ping = Instant::now();
            let _ = session.send_packet(PacketKind::Ping, 0, &now_us().to_le_bytes()).await;
        }

        if reconnect_rx.is_none() && last_feedback.elapsed() >= Duration::from_millis(100) {
            last_feedback = Instant::now();
            let report = telemetry.build_report(acked_frame_id, pending_pli);
            current_rx_kbps = report.rx_bitrate_kbps;
            last_loss_permille = report.loss_permille;
            pending_pli = false;
            tracing::debug!(
                acked = report.acked_frame_id,
                loss_pm = report.loss_permille,
                grad_us = report.delay_gradient_us,
                rx_kbps = report.rx_bitrate_kbps,
                dropped = assembler.dropped_frames,
                nacks = assembler.total_nacks_sent,
                nack_ok = assembler.nack_recovered_frames,
                await_kf = awaiting_keyframe,
                decoded = decoded_frames,
                "rx telemetry tick"
            );
            fb_buf.clear();
            report.encode(&mut fb_buf);
            let _ = session.send_packet(PacketKind::FeedbackReport, 0, &fb_buf).await;
        }

        if let Some(v) = viewer.as_mut() {
            if reconnect_rx.is_none() && last_title_update.elapsed() >= Duration::from_millis(500) {
                let dt = last_title_update.elapsed().as_secs_f64().max(0.1);
                let fps_recent = window_frames_in_period as f64 / dt;
                window_frames_in_period = 0;
                last_title_update = Instant::now();
                let rtt_ms = telemetry.last_rtt_us as f64 / 1000.0;
                let gdi_disp = is_active_display_gdi(&display_list, active_display_index);
                let (scale_reason, scale_pct) = if decoded_frames > 0 {
                    classify_stream_scale(
                        last_frame_flags,
                        stream_w,
                        native_w,
                        remote_res_modified,
                        gdi_disp,
                    )
                } else {
                    (StreamScaleReason::None, 100)
                };
                let scale_tag = format_title_scale_tag(scale_reason, scale_pct);
                let rel_prefix = if relative_mouse_mode {
                    format_relative_mouse_title_prefix(&resolved_hotkeys)
                } else {
                    String::new()
                };
                v.set_title(&format!(
                    "{rel_prefix}SilkWarp v5 | {} {}x{}{} | {:.0} FPS | {:.1} Mbps | RTT {:.0}ms | {}",
                    route_cn,
                    stream_w,
                    stream_h,
                    scale_tag,
                    fps_recent,
                    current_rx_kbps as f64 / 1000.0,
                    rtt_ms,
                    title_hotkey_hint
                ));
                v.update_hud_telemetry(build_hud_telemetry(
                    route_cn, rtt_ms, fps_recent, active_bitrate_kbps, v.is_fullscreen(),
                    host_muted, audio_volume, &audio_device_label, stream_w, stream_h,
                    scale_pct, scale_reason, passthrough_mode, remote_res_modified,
                    last_loss_permille, &assembler, &active_codec_label, last_frame_flags,
                    gdi_disp, current_rx_kbps, privacy_curtain_active, relative_mouse_mode,
                    mic_enabled, &file_sender, &file_receiver,
                ));
            }
        }

        // Batch-drain UDP receive queue: await first packet (4ms max), then drain up to 256 queued shards
        // immediately so post-fluctuation burst deliveries never build up latency in OS UDP buffers!
        let first_pkt =
            match tokio::time::timeout(Duration::from_millis(4), session.recv_packet(&mut rx_buf)).await {
                Ok(Ok(pkt)) => Some(pkt),
                _ => None,
            };

        let mut next_pkt = first_pkt;
        let mut drained_count = 0usize;
        let prev_drops_batch = assembler.dropped_frames;
        let prev_kf_drops_batch = assembler.dropped_keyframes;
        let mut ready_batch: Vec<ReassembledFrame> = Vec::new();
        let mut ft_rx_batch: Vec<FileTransferPacket> = Vec::new();

        while let Some((hdr, body)) = next_pkt {
            last_rx_packet_at = Instant::now();
            telemetry.observe_packet(hdr.seq, hdr.timestamp_us, body.len());
            match hdr.kind {
                PacketKind::VideoShard => {
                    if let Ok((sh, payload)) = VideoShardHeader::decode(&body) {
                        if let Ok(Some(frame)) = assembler.push_shard(&sh, payload) {
                            ready_batch.push(frame);
                        }
                    }
                }
                PacketKind::AudioFrame => {
                    if let Ok(apkt) = AudioFramePacket::decode(&body) {
                        audio_frames_rx += 1;
                        if let Some(player) = audio_player.as_mut() {
                            let _ = player.play_packet(&apkt);
                        } else if apkt.codec == AudioCodec::ImaAdpcm {
                            let _ = decode_ima_adpcm(
                                &apkt.payload,
                                apkt.channels,
                                apkt.samples_per_channel,
                            );
                        }
                    }
                }
                PacketKind::DisplayList => {
                    if let Ok(dl) = DisplayListPacket::decode(&body) {
                        display_count = dl.displays.len();
                        active_display_index = dl.active_index;
                        display_list = dl.displays.clone();
                        let mut new_active_dims: Option<(u16, u16)> = None;
                        if let Some(active_d) = display_list
                            .iter()
                            .find(|d| d.index == active_display_index)
                            .or_else(|| display_list.first())
                        {
                            if active_d.width >= 64 && active_d.height >= 64 {
                                native_w = active_d.width;
                                native_h = active_d.height;
                                new_active_dims = Some((active_d.width, active_d.height));
                            }
                        }
                        let uipi = display_list.iter().any(|d| d.name.contains("[UIPI]"));
                        tracing::info!(
                            active = active_display_index,
                            displays = display_count,
                            details = ?display_list,
                            "Received host multi-monitor display list"
                        );
                        if let Some(v) = viewer.as_mut() {
                            v.set_displays(&display_list, active_display_index);
                            let mut handled_res_toast = false;
                            if let Some((new_w, new_h)) = new_active_dims {
                                if let Some(p) = pending_res.as_mut() {
                                    if (new_w, new_h) != (p.prev_native_w, p.prev_native_h) {
                                        let p = pending_res.take().unwrap();
                                        remote_res_modified = !p.is_restore;
                                        handled_res_toast = true;
                                        if p.is_restore {
                                            v.show_hud_toast(&format!(
                                                "✓ 已恢复远端原始分辨率 {new_w}×{new_h}"
                                            ));
                                        } else if new_w == p.target_w && new_h == p.target_h {
                                            v.show_hud_toast(&format!(
                                                "✓ 远程分辨率已切换至 {new_w}×{new_h}（断开自动恢复）"
                                            ));
                                        } else {
                                            v.show_hud_toast(&format!(
                                                "✓ 已切换至最接近支持分辨率 {new_w}×{new_h}（断开自动恢复）"
                                            ));
                                        }
                                        let rtt_ms = telemetry.last_rtt_us as f64 / 1000.0;
                                        let gdi_disp = is_active_display_gdi(
                                            &display_list,
                                            active_display_index,
                                        );
                                        let (dl_scale_reason, dl_scale_pct) =
                                            classify_stream_scale(
                                                last_frame_flags,
                                                new_w,
                                                new_w,
                                                remote_res_modified,
                                                gdi_disp,
                                            );
                                        let dl_fps = (window_frames_in_period as f64)
                                            / last_title_update.elapsed().as_secs_f64().max(0.1);
                                        v.update_hud_telemetry(build_hud_telemetry(
                                            route_cn, rtt_ms, dl_fps, active_bitrate_kbps, v.is_fullscreen(),
                                            host_muted, audio_volume, &audio_device_label, new_w, new_h,
                                            dl_scale_pct, dl_scale_reason, passthrough_mode, remote_res_modified,
                                            last_loss_permille, &assembler, &active_codec_label, last_frame_flags,
                                            gdi_disp, current_rx_kbps, privacy_curtain_active, relative_mouse_mode,
                                            mic_enabled, &file_sender, &file_receiver,
                                        ));
                                    } else {
                                        let rtt_ms = (telemetry.last_rtt_us / 1000).max(4);
                                        let dl_at = *p
                                            .unchanged_display_list_at
                                            .get_or_insert_with(Instant::now);
                                        if should_settle_unchanged_resolution(
                                            p.sent_at.elapsed(),
                                            Some(dl_at.elapsed()),
                                            rtt_ms,
                                        ) {
                                            let p = pending_res.take().unwrap();
                                            handled_res_toast = true;
                                            if p.is_restore {
                                                remote_res_modified = false;
                                                v.show_hud_toast(&format!(
                                                    "✓ 已恢复远端原始分辨率 {new_w}×{new_h}"
                                                ));
                                            } else if new_w == p.target_w && new_h == p.target_h {
                                                v.show_hud_toast(&format!(
                                                    "当前已是 {new_w}×{new_h}"
                                                ));
                                            } else if stream_w != new_w || stream_h != new_h {
                                                remote_res_modified = true;
                                                v.show_hud_toast(&format!(
                                                    "⚠ 远端不支持系统切换，已自动启用 GPU 缩放 {stream_w}×{stream_h}"
                                                ));
                                            } else {
                                                v.show_hud_toast(&format!(
                                                    "⚠ 远端屏幕不支持 {}×{}，保持当前 {new_w}×{new_h}",
                                                    p.target_w, p.target_h
                                                ));
                                            }
                                        }
                                    }
                                }
                            }
                            if uipi && !handled_res_toast {
                                v.show_hud_toast("⚠ 远端前景窗口为管理员权限，请在被控端开启「管理员权限受控」");
                            }
                        }
                    }
                }
                PacketKind::CursorShape => {
                    if let Ok(shape) = CursorShape::decode(&body) {
                        cursor_shapes_received += 1;
                        if let Some(v) = viewer.as_ref() {
                            v.update_cursor_shape(&shape);
                        }
                    }
                }
                PacketKind::CursorState => {
                    if let Ok(cs) = CursorState::decode(&body) {
                        cursor_states_received += 1;
                        if let Some(v) = viewer.as_ref() {
                            v.update_cursor_state(cs.shape_id, cs.visible);
                        }
                    }
                }
                PacketKind::ClipboardText => {
                    if args.bench_seconds == 0 {
                        if let Ok(cp) = ClipboardTextPacket::decode(&body) {
                            if clipboard_sync.apply_remote(&cp.text) {
                                if let Some(v) = viewer.as_mut() {
                                    v.show_hud_toast("✓ 已同步远程剪贴板");
                                }
                            }
                        }
                    }
                }
                PacketKind::ClipboardImage => {
                    if args.bench_seconds == 0 {
                        if let Ok(chunk) = ClipboardImageChunk::decode(&body) {
                            match clip_img_asm.push_chunk(&chunk) {
                                Ok(Some(img)) => {
                                    if clipboard_sync.apply_remote_image(&img.png_bytes) {
                                        if let Some(v) = viewer.as_mut() {
                                            v.show_hud_toast(&format!(
                                                "✓ 已同步远程剪贴板图片（{} KB）",
                                                (img.png_bytes.len() / 1024).max(1)
                                            ));
                                        }
                                    }
                                }
                                Ok(None) => {}
                                Err(err) => {
                                    tracing::debug!(%err, "Dropped malformed incoming clipboard image chunk");
                                }
                            }
                        }
                    }
                }
                PacketKind::FileTransfer => {
                    if args.bench_seconds == 0 {
                        if let Ok(fp) = FileTransferPacket::decode(&body) {
                            ft_rx_batch.push(fp);
                        }
                    }
                }
                PacketKind::Pong => {
                    if body.len() >= 8 {
                        let sent = u64::from_le_bytes(body[0..8].try_into().unwrap());
                        let rtt = now_us().saturating_sub(sent);
                        if rtt < 5_000_000 {
                            telemetry.update_rtt_ewma(rtt as u32);
                            assembler.set_rtt_ms((telemetry.last_rtt_us / 1000).max(4));
                        }
                    }
                }
                _ => {}
            }

            if drained_count < 256 {
                drained_count += 1;
                next_pkt = session.try_recv_packet(&mut rx_buf);
            } else {
                next_pkt = None;
            }
        }

        if !ft_rx_batch.is_empty() {
            let rtt_ms = (telemetry.last_rtt_us / 1000).max(4);
            let now_ft = Instant::now();
            for fp in ft_rx_batch {
                match &fp {
                    FileTransferPacket::Offer { transfer_id, .. }
                    | FileTransferPacket::Chunk { transfer_id, .. } => {
                        if is_host_originated(*transfer_id) {
                            let outcome = file_receiver.handle_packet(fp);
                            send_receiver_outcome(&session, &mut viewer, &mut ft_buf, outcome)
                                .await;
                        }
                    }
                    FileTransferPacket::Cancel { transfer_id } => {
                        if is_host_originated(*transfer_id) {
                            let outcome = file_receiver.handle_packet(fp);
                            send_receiver_outcome(&session, &mut viewer, &mut ft_buf, outcome)
                                .await;
                        } else {
                            let step = file_sender.on_packet(fp, now_ft, rtt_ms);
                            send_file_step(&session, &mut viewer, &mut ft_buf, step).await;
                        }
                    }
                    FileTransferPacket::Ack {
                        transfer_id,
                        status,
                        ..
                    } => {
                        if *transfer_id == TRANSFER_ID_HOST_BIT
                            || *status == FileTransferStatus::NoClipboardFiles
                        {
                            let msg = match status {
                                FileTransferStatus::NoClipboardFiles => {
                                    "远端剪贴板暂无可拉取的文件或文件夹"
                                }
                                FileTransferStatus::RejectTooLarge => {
                                    "⚠ 远端剪贴板文件/文件夹超过 512 MB 上限"
                                }
                                _ => "⚠ 远端剪贴板拉取请求未能启动",
                            };
                            if let Some(v) = viewer.as_mut() {
                                v.show_hud_toast(msg);
                            }
                        } else if !is_host_originated(*transfer_id) {
                            let step = file_sender.on_packet(fp, now_ft, rtt_ms);
                            send_file_step(&session, &mut viewer, &mut ft_buf, step).await;
                        }
                    }
                }
            }
        }

        // 1. Emit selective 1-RTT NACK requests for any gapped/stalled partial frames before evicting!
        let now_tick = Instant::now();
        let nacks = assembler.poll_nacks(now_tick);
        if reconnect_rx.is_none() {
            for nack in nacks {
                nack_buf.clear();
                nack.encode(&mut nack_buf);
                let _ = session.send_packet(PacketKind::Nack, 0, &nack_buf).await;
            }
        }

        // 2. Evict only genuinely expired partial frames and drain newly unblocked ordered frames!
        ready_batch.extend(assembler.drain_ready(now_tick));

        // 3. If a frame genuinely expired even after FEC + NACK, trigger immediate compact PLI!
        let batch_has_kf = ready_batch
            .iter()
            .any(|f| (f.frame_flags & frame_flags::KEYFRAME) != 0);
        if assembler.dropped_frames > prev_drops_batch && !batch_has_kf {
            let new_drops = assembler.dropped_frames - prev_drops_batch;
            let new_kf_drops = assembler.dropped_keyframes - prev_kf_drops_batch;
            pending_pli = true;
            if new_kf_drops > 0 || new_drops >= 3 {
                awaiting_keyframe = true;
                awaiting_keyframe_since.get_or_insert_with(Instant::now);
            }
            if reconnect_rx.is_none() && last_pli_sent.is_none_or(|t| t.elapsed() >= pli_cooldown) {
                last_pli_sent = Some(Instant::now());
                let rc = ControlReconfig {
                    force_keyframe: true,
                    ..ControlReconfig::default()
                };
                let mut pli_buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
                rc.encode(&mut pli_buf);
                let _ = session.send_packet(PacketKind::ControlReconfig, 0, &pli_buf).await;
            }
        }

        // 4. Decode & present all ready frames in strict frame order
        let batch_len = ready_batch.len();
        for (batch_idx, frame) in ready_batch.into_iter().enumerate() {
            acked_frame_id = frame.frame_id;
            let prev_frame_flags = last_frame_flags;
            last_frame_flags = frame.frame_flags;
            let curtain_now = (frame.frame_flags & frame_flags::PRIVACY_CURTAIN_ACTIVE) != 0;
            if curtain_now {
                pending_curtain_enable_at = None;
            } else if pending_curtain_enable_at
                .is_some_and(|t| t.elapsed() >= Duration::from_millis(800))
            {
                pending_curtain_enable_at = None;
                if let Some(v) = viewer.as_mut() {
                    v.show_hud_toast(
                        "⚠ 远端为 GDI 兼容采集或系统不支持防窥黑屏，已安全拒绝开启",
                    );
                }
            }
            if curtain_now != privacy_curtain_active {
                privacy_curtain_active = curtain_now;
                force_hud_refresh = true;
                if let Some(v) = viewer.as_mut() {
                    v.show_hud_toast(if privacy_curtain_active {
                        "🛡 已开启远端防窥黑屏（物理屏已遮蔽，断开自动恢复）"
                    } else {
                        "✓ 已关闭远端防窥黑屏"
                    });
                }
            }
            let is_kf = (frame.frame_flags & frame_flags::KEYFRAME) != 0;
            let frame_is_yuv444 = (frame.frame_flags & frame_flags::YUV444) != 0;
            if frame_is_yuv444 != active_yuv444 {
                active_yuv444 = frame_is_yuv444;
                active_codec_label = format_codec_badge(active_codec, active_yuv444);
                force_hud_refresh = true;
            }
            if args.yuv444 && !frame_is_yuv444 && !yuv444_downgrade_toast_shown {
                yuv444_downgrade_toast_shown = true;
                if let Some(v) = viewer.as_mut() {
                    v.show_hud_toast_for(
                        "ℹ 当前显卡/驱动不支持 4:4:4，已自动使用 BT.709 4:2:0",
                        Duration::from_millis(4000),
                    );
                }
            }
            if (frame.frame_flags & frame_flags::CURSOR_SEPARATED) != 0 {
                cursor_separated_frames += 1;
            }
            if awaiting_keyframe {
                let timed_out = awaiting_keyframe_since.is_some_and(|t| t.elapsed() >= kf_wait_limit);
                if is_kf || timed_out {
                    decoder.flush();
                    awaiting_keyframe = false;
                    awaiting_keyframe_since = None;
                } else {
                    continue;
                }
            }
            // Live mid-session resolution, chroma subsampling (4:4:4 <-> 4:2:0), or codec switch:
            // Wait for an IDR keyframe before rebuilding the hardware decoder so we never feed
            // a P-frame of the new format into a freshly reset MFT!
            // CRITICAL: compare `frame_is_yuv444` against `decoder.prefer_yuv444()` (target config),
            // NOT `decoder.is_yuv444()` (negotiated output), so a 4:4:4 host streaming to an NV12-fallback
            // client never enters a keyframe rebuild / P-frame drop infinite loop and allows
            // `consecutive_decode_errors >= 2` to cleanly request `ChromaModeRequest::Yuv420`.
            let rebuild_plan = plan_decoder_rebuild(
                frame.codec,
                active_codec,
                frame_is_yuv444,
                decoder.prefer_yuv444(),
                frame.width,
                frame.height,
                stream_w,
                stream_h,
            );
            if rebuild_plan.needs_rebuild() {
                if !is_kf {
                    awaiting_keyframe = true;
                    awaiting_keyframe_since.get_or_insert_with(Instant::now);
                    pending_pli = true;
                    continue;
                }
                let target_w = if frame.width >= 64 { frame.width } else { stream_w };
                let target_h = if frame.height >= 64 { frame.height } else { stream_h };
                let target_codec = frame.codec;
                tracing::info!(
                    old_w = stream_w,
                    old_h = stream_h,
                    new_w = target_w,
                    new_h = target_h,
                    old_codec = active_codec.name(),
                    new_codec = target_codec.name(),
                    native_w,
                    yuv444 = frame_is_yuv444,
                    "Remote host resolution/chroma/codec changed mid-session; rebuilding hardware decoder on keyframe"
                );
                match MfHardwareDecoder::new_with_chroma(
                    viewer.as_ref().map(|v| v.device()).or(headless_dev.as_ref()),
                    target_codec,
                    u32::from(target_w),
                    u32::from(target_h),
                    frame_is_yuv444,
                ) {
                    Ok(rebuilt) => {
                        let gdi_display =
                            is_active_display_gdi(&display_list, active_display_index);
                        let (prev_reason, prev_pct) = classify_stream_scale(
                            prev_frame_flags,
                            stream_w,
                            native_w,
                            remote_res_modified,
                            gdi_display,
                        );
                        decoder = rebuilt;
                        stream_w = target_w;
                        stream_h = target_h;
                        if rebuild_plan.codec_changed {
                            active_codec = target_codec;
                            active_codec_label = format_codec_badge(active_codec, active_yuv444);
                            force_hud_refresh = true;
                        }
                        consecutive_decode_errors = 0;
                        let (new_reason, new_pct) = classify_stream_scale(
                            last_frame_flags,
                            stream_w,
                            native_w,
                            remote_res_modified,
                            gdi_display,
                        );
                        if let Some(v) = viewer.as_mut() {
                            let gpu_fallback_res = pending_res.as_ref().is_some_and(|p| {
                                !p.is_restore && (stream_w != native_w || stream_h != native_h)
                            });
                            if rebuild_plan.res_changed && gpu_fallback_res {
                                pending_res = None;
                                remote_res_modified = true;
                                v.show_hud_toast(&format!(
                                    "⚠ 远端不支持系统切换，已自动启用 GPU 缩放 {stream_w}×{stream_h}"
                                ));
                            } else if rebuild_plan.res_changed
                                && new_reason == StreamScaleReason::NetworkArs
                                && new_pct < 100
                                && !remote_res_modified
                            {
                                v.show_hud_toast(&format!(
                                    "⚡ 弱网自适应流畅模式：{stream_w}×{stream_h}（{new_pct}%）"
                                ));
                            } else if rebuild_plan.res_changed
                                && new_reason == StreamScaleReason::GdiFallback
                                && !remote_res_modified
                            {
                                v.show_hud_toast(&format!(
                                    "ℹ 远端切换至兼容采集模式：{stream_w}×{stream_h}"
                                ));
                            } else if rebuild_plan.res_changed
                                && prev_reason == StreamScaleReason::NetworkArs
                                && prev_pct < 100
                                && !remote_res_modified
                            {
                                v.show_hud_toast(&format!(
                                    "✓ 网络恢复，已切回原生 {stream_w}×{stream_h}"
                                ));
                            } else if rebuild_plan.res_changed && pending_res.is_none() {
                                v.show_hud_toast(&format!("✓ 远程画面已自适应 {stream_w}×{stream_h}"));
                            }
                            let rtt_ms = telemetry.last_rtt_us as f64 / 1000.0;
                            let cur_fps = (window_frames_in_period as f64)
                                / last_title_update.elapsed().as_secs_f64().max(0.1);
                            v.update_hud_telemetry(build_hud_telemetry(
                                route_cn, rtt_ms, cur_fps, active_bitrate_kbps, v.is_fullscreen(),
                                host_muted, audio_volume, &audio_device_label, stream_w, stream_h,
                                new_pct, new_reason, passthrough_mode, remote_res_modified,
                                last_loss_permille, &assembler, &active_codec_label, last_frame_flags,
                                gdi_display, current_rx_kbps, privacy_curtain_active, relative_mouse_mode,
                                mic_enabled, &file_sender, &file_receiver,
                            ));
                        }
                    }
                    Err(err) => {
                        tracing::warn!(
                            %err,
                            old_w = stream_w,
                            old_h = stream_h,
                            new_w = target_w,
                            new_h = target_h,
                            old_codec = active_codec.name(),
                            new_codec = target_codec.name(),
                            yuv444 = frame_is_yuv444,
                            "Failed to rebuild hardware decoder on mid-session switch; requesting recovery keyframe"
                        );
                        if frame_is_yuv444 && !yuv444_fallback_requested {
                            yuv444_fallback_requested = true;
                            active_yuv444 = false;
                            active_codec_label = format_codec_badge(active_codec, active_yuv444);
                            force_hud_refresh = true;
                            let rc = ControlReconfig {
                                force_keyframe: true,
                                chroma_mode: ChromaModeRequest::Yuv420 as u8,
                                ..ControlReconfig::default()
                            };
                            let mut buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
                            rc.encode(&mut buf);
                            let _ = session.send_packet(PacketKind::ControlReconfig, 0, &buf).await;
                            if let Some(v) = viewer.as_mut() {
                                v.show_hud_toast("⚠ 本机解码不支持 YUV 4:4:4，已自动降级为 4:2:0");
                            }
                        }
                        pending_pli = true;
                        awaiting_keyframe = true;
                        awaiting_keyframe_since.get_or_insert_with(Instant::now);
                        continue;
                    }
                }
            }
            let dec_t0 = Instant::now();
            match decoder.decode(&frame.bytes) {
                Ok(nv12_frames) => {
                    consecutive_decode_errors = 0;
                    let dec_us = dec_t0.elapsed().as_micros() as u64;
                    let is_latest_in_burst = batch_idx + 1 == batch_len;
                    for nv12 in nv12_frames {
                        decoded_frames += 1;
                        frames_since_reconnect = frames_since_reconnect.saturating_add(1);
                        consecutive_reconnect_attempts = 0;
                        if last_failed_relay.is_some()
                            && (frames_since_reconnect >= 30
                                || session_started_at.elapsed() >= Duration::from_secs(10))
                        {
                            last_failed_relay = None;
                        }
                        window_frames_in_period += 1;
                        last_video_frame_at = Instant::now();
                        total_decode_us += dec_us;
                        let e2e = now_us().saturating_sub(frame.capture_ts_us);
                        if e2e < 2_000_000 {
                            total_e2e_us += e2e;
                        }
                        // If a burst delivered multiple frames at once, decode all (keeping references intact)
                        // and present the freshest frame immediately so we never display stale queued frames!
                        if is_latest_in_burst || batch_len <= 2 {
                            if let Some(v) = viewer.as_mut() {
                                if let Err(err) = v.present_nv12(&nv12) {
                                    tracing::warn!(%err, width = nv12.width, height = nv12.height, chroma = ?nv12.chroma, "present_nv12 frame error");
                                    if frame_is_yuv444 && !yuv444_fallback_requested {
                                        yuv444_fallback_requested = true;
                                        active_yuv444 = false;
                                        active_codec_label =
                                            format_codec_badge(active_codec, active_yuv444);
                                        force_hud_refresh = true;
                                        let rc = ControlReconfig {
                                            force_keyframe: true,
                                            chroma_mode: ChromaModeRequest::Yuv420 as u8,
                                            ..ControlReconfig::default()
                                        };
                                        let mut buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
                                        rc.encode(&mut buf);
                                        let _ = session
                                            .send_packet(PacketKind::ControlReconfig, 0, &buf)
                                            .await;
                                        v.show_hud_toast(
                                            "⚠ 本机显卡呈现不支持 YUV 4:4:4，已自动降级为 4:2:0",
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                Err(err) => {
                    consecutive_decode_errors = consecutive_decode_errors.saturating_add(1);
                    tracing::warn!(%err, frame_id = frame.frame_id, bytes = frame.bytes.len(), is_kf, consecutive_decode_errors, "decoder.decode error");
                    if frame_is_yuv444
                        && consecutive_decode_errors >= 2
                        && !yuv444_fallback_requested
                    {
                        yuv444_fallback_requested = true;
                        active_yuv444 = false;
                        active_codec_label = format_codec_badge(active_codec, active_yuv444);
                        force_hud_refresh = true;
                        let rc = ControlReconfig {
                            force_keyframe: true,
                            chroma_mode: ChromaModeRequest::Yuv420 as u8,
                            ..ControlReconfig::default()
                        };
                        let mut buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
                        rc.encode(&mut buf);
                        let _ = session.send_packet(PacketKind::ControlReconfig, 0, &buf).await;
                        if let Some(v) = viewer.as_mut() {
                            v.show_hud_toast("⚠ 本机解码 YUV 4:4:4 异常，已自动降级为 4:2:0");
                        }
                    }
                    if consecutive_decode_errors >= 2 {
                        pending_pli = true;
                        if consecutive_decode_errors >= 3 {
                            let rebuild_yuv444 = active_yuv444 && !yuv444_fallback_requested;
                            match MfHardwareDecoder::new_with_chroma(
                                viewer.as_ref().map(|v| v.device()).or(headless_dev.as_ref()),
                                active_codec,
                                u32::from(stream_w),
                                u32::from(stream_h),
                                rebuild_yuv444,
                            ) {
                                Ok(rebuilt) => {
                                    decoder = rebuilt;
                                    consecutive_decode_errors = 0;
                                }
                                Err(rebuild_err) => {
                                    tracing::warn!(
                                        %rebuild_err,
                                        stream_w,
                                        stream_h,
                                        "Failed to rebuild hardware decoder after consecutive decode errors"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Anti-lockout & resource cleanup: unconditionally release cursor clip & drop mic handle on exit!
    if let Some(v) = viewer.as_mut() {
        let _ = v.set_relative_mouse_mode(false);
    }
    if let Some(w) = mic_worker.take() {
        w.stop_and_join();
    }
    emergency_release_cursor_clip();

    // Cancel any in-flight file transfer before disconnecting so both sides clean `.swpart`/`.swzip.tmp` immediately.
    if let Some(cancel) = file_sender.cancel_all() {
        ft_buf.clear();
        cancel.encode(&mut ft_buf);
        let _ = session.send_packet(PacketKind::FileTransfer, 0, &ft_buf).await;
    }
    if let Some(cancel) = file_receiver.cancel_active() {
        ft_buf.clear();
        cancel.encode(&mut ft_buf);
        let _ = session.send_packet(PacketKind::FileTransfer, 0, &ft_buf).await;
    }
    // Notify host immediately so subsequent reconnects take <50ms instead of waiting for idle timeout.
    let _ = session.send_packet(PacketKind::Disconnect, 0, &[]).await;

    if args.bench_seconds > 0 {
        let secs = started.elapsed().as_secs_f64().max(0.1);
        let avg_fps = decoded_frames as f64 / secs;
        let avg_dec_ms = if decoded_frames > 0 {
            (total_decode_us as f64 / decoded_frames as f64) / 1000.0
        } else {
            0.0
        };
        let avg_e2e_ms = if decoded_frames > 0 {
            (total_e2e_us as f64 / decoded_frames as f64) / 1000.0
        } else {
            0.0
        };
        println!("=== SILKWARP V5 NATIVE LOOPBACK BENCHMARK ===");
        println!("HANDSHAKE_MS={handshake_ms:.2}");
        println!("RESOLUTION={}x{}", neg.max_width, neg.max_height);
        println!("CODEC={}", active_codec.name());
        println!("YUV444={active_yuv444}");
        println!("DISPLAYS_DETECTED={display_count}");
        println!("DECODED_FRAMES={decoded_frames}");
        println!("AUDIO_FRAMES_RX={audio_frames_rx}");
        println!("AVG_FPS={avg_fps:.2}");
        println!("AVG_DECODE_MS={avg_dec_ms:.2}");
        println!("AVG_E2E_MS={avg_e2e_ms:.2}");
        println!("CURSOR_SEPARATED_FRAMES={cursor_separated_frames}");
        println!("CURSOR_SHAPES_RX={cursor_shapes_received}");
        println!("CURSOR_STATES_RX={cursor_states_received}");
        println!("FEC_RECOVERED_SHARDS={}", assembler.total_recovered_shards);
        println!("NACK_SENT={}", assembler.total_nacks_sent);
        println!("NACK_RECOVERED_FRAMES={}", assembler.nack_recovered_frames);
        println!("DROPPED_FRAMES={}", assembler.dropped_frames);
        println!("LIVE_RECONFIG_SENT={mid_bench_reconfig_sent}");
    }

    Ok(())
}

