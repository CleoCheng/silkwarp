//! SilkWarp v5 Native Host Daemon (`sw-host`).
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
#![allow(unknown_lints, clippy::manual_is_multiple_of)]
//!
//! Full end-to-end native streaming host:
//!   - Video: DXGI Desktop Duplication (cursor excluded!) -> GPU BGRA->NV12 -> Media Foundation HW HEVC/H.264 (live ICodecAPI ABR) -> Striped FEC + AEAD UDP
//!   - Audio: WASAPI 48kHz stereo loopback -> 10ms IMA-ADPCM (~390 kbps) -> AEAD UDP + automatic host mute guard
//!   - Cursor: Independent cursor shape bitmap (RLE + 64-bit hash dedup) & state channel
//!   - Multi-Platform Control: Multi-monitor live switch, Android/HarmonyOS multi-touch translation, bidirectional clipboard, remote system actions

mod cli;
mod control;
mod file_receiver;
mod input;
mod privacy_curtain;
mod service;
#[cfg(test)]
mod tests;

#[cfg(windows)]
use crate::cli::{spawn_user_host_stop_listener, HighResTimerGuard};
use crate::cli::{
    apply_service_config_to_args, build_fallback_service_config, init_tracing,
    resolve_host_secret, resolve_mic_output_device_id, Args,
};
use crate::control::{
    needs_topology_encoder_rebuild, periodic_idr_interval_frames, process_host_control_msg,
    rebuild_encoder_native_and_sync_displays, resolve_recovery_encode_dims, send_display_list,
    should_apply_initial_host_mute, spawn_host_rx_task, HostControlCtx, HostControlMsg,
    HOST_ACTIVE_RELAY_KEEPALIVE,
};
#[cfg(windows)]
use crate::input::{
    current_input_status_tag, decorate_displays_with_input_status, is_current_process_elevated,
    nudge_desktop_repaint, set_display_awake_guard, sync_active_monitor_rect, wake_remote_display,
    HOST_ELEVATED_CACHE, INPUT_ACTIVITY_SEQ, INPUT_FAIL_COUNT, INPUT_LAST_ERR,
};
use crate::input::{host_on_secure_desktop, SERVICE_WORKER_MODE};
use anyhow::Result;
use clap::Parser;
use file_receiver::HostFileTransferCmd;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use sw_audio_win::{
    get_host_master_mute, list_audio_output_devices, set_host_master_mute, WasapiAudioPlayer,
    WasapiLoopbackCapture,
};
use sw_capture_win::DxgiCapture;
use sw_codec_win::{is_hardware_encoder_available, MfHardwareEncoder};
use sw_proto::{
    abr::{AbrConfig, AbrController, CongestionState, ResolutionScale},
    audio::AudioFramePacket,
    clipboard_image::ClipboardImageAssembler,
    cursor::CursorShapeCache,
    frame_flags,
    relay::{hash_auth_secret, hash_host_id, RelayMessage},
    DisplayListPacket, PacketKind, VideoCodec,
};
use sw_transport::{
    accept_client_dual_stack, bind_udp_socket, bind_udp_socket_v6_only,
    clipboard::{ClipboardImageTxQueue, ClipboardPayload, ClipboardSync},
    complete_pending_host_handshake_with_capabilities, now_us, resolve_ipv4_endpoints,
    HostCapabilities, HostRelayConfig, PendingHostHandshake,
};
use tokio::sync::mpsc;

fn main() -> Result<()> {
    // Panic guard: guarantee any active privacy curtain HWND is destroyed immediately even on panic.
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        privacy_curtain::PrivacyCurtain::emergency_destroy_global();
        prev_hook(info);
    }));

    let mut args = Args::parse();
    args.fps = sw_proto::clamp_target_fps(args.fps);
    let svc_cfg_path = args
        .service_config
        .clone()
        .unwrap_or_else(service::default_service_config_path);

    if args.service_status {
        let report = service::query_service_status(&svc_cfg_path);
        println!("{}", serde_json::to_string(&report)?);
        return Ok(());
    }
    if args.install_service {
        let fallback_cfg = build_fallback_service_config(&args);
        return service::install_or_update_service(
            &svc_cfg_path,
            args.import_config.as_deref(),
            &fallback_cfg,
        );
    }
    if args.uninstall_service {
        return service::uninstall_service(&svc_cfg_path);
    }
    if args.service_run {
        return service::run_service_dispatcher(svc_cfg_path);
    }

    #[cfg(windows)]
    let _timer_guard = {
        HOST_ELEVATED_CACHE.store(is_current_process_elevated(), Ordering::Relaxed);
        HighResTimerGuard::acquire()
    };

    init_tracing(args.service_worker);

    let worker_stop = Arc::new(AtomicBool::new(false));
    let _svc_mutex_guard: Option<service::ServiceMutexGuard> = if args.service_worker {
        SERVICE_WORKER_MODE.store(true, Ordering::Relaxed);
        let cfg = service::load_service_config(&svc_cfg_path)?;
        tracing::info!(config = ?cfg, path = %svc_cfg_path.display(), "Loaded ACL-protected Windows service host config");
        apply_service_config_to_args(&mut args, &cfg)?;
        let guard = service::acquire_service_worker_mutex()?;
        service::spawn_worker_stop_listener(worker_stop.clone());
        Some(guard)
    } else {
        if !args.oneshot && service::is_service_worker_mutex_active() {
            tracing::info!(
                "SilkWarpV5HostSvc system service worker is already active; exiting user-mode sw-host cleanly to avoid conflict"
            );
            return Ok(());
        }
        #[cfg(windows)]
        spawn_user_host_stop_listener(worker_stop.clone());
        None
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(run_host_runtime(args, worker_stop))
}

async fn run_host_runtime(args: Args, worker_stop: Arc<AtomicBool>) -> Result<()> {
    if !args.service_worker {
        let stop_sig = worker_stop.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                tracing::info!("Ctrl+C received; stopping sw-host cleanly and restoring display/audio state");
                stop_sig.store(true, Ordering::Relaxed);
            }
        });
    }

    let requested_codec = match args.codec.to_ascii_lowercase().as_str() {
        "av1" => VideoCodec::Av1,
        "h264" | "avc" => VideoCodec::H264,
        _ => VideoCodec::Hevc,
    };

    let mut capture = DxgiCapture::new(args.monitor)?;
    let (mut width, mut height) = capture.dimensions();

    // Probe hardware encoder capabilities once at startup (AV1 strictly hardware-only, HEVC, YUV 4:4:4)
    // with automatic seamless downward fallback: AV1 -> HEVC -> H.264.
    let probe_hw_enc = |target: VideoCodec| -> bool {
        if target == VideoCodec::Av1 && !is_hardware_encoder_available(VideoCodec::Av1) {
            return false;
        }
        MfHardwareEncoder::new(
            capture.device().clone(),
            capture.context().clone(),
            target,
            width,
            height,
            u32::from(args.fps.max(1)),
            args.bitrate_kbps.max(800),
        )
        .is_ok()
    };
    let supports_av1 = probe_hw_enc(VideoCodec::Av1);
    let supports_hevc = probe_hw_enc(VideoCodec::Hevc);
    let codec = match requested_codec {
        VideoCodec::Av1 => {
            if supports_av1 {
                VideoCodec::Av1
            } else if supports_hevc {
                tracing::warn!("AV1 hardware encoder unavailable on this GPU; automatically falling back to HEVC");
                VideoCodec::Hevc
            } else {
                tracing::warn!("AV1/HEVC hardware encoders unavailable on this GPU; falling back to H.264");
                VideoCodec::H264
            }
        }
        VideoCodec::Hevc => {
            if supports_hevc {
                VideoCodec::Hevc
            } else {
                tracing::warn!("HEVC hardware encoder unavailable on this GPU; falling back to H.264");
                VideoCodec::H264
            }
        }
        VideoCodec::H264 => VideoCodec::H264,
    };
    let supports_yuv444 =
        MfHardwareEncoder::is_yuv444_encoder_supported(capture.device(), capture.context(), codec);
    let host_caps = HostCapabilities {
        default_codec: codec,
        supports_av1,
        supports_hevc,
        supports_yuv444,
    };

    // In `--service-worker` mode, retry preferred UDP port up to 5 x 300ms in case user-mode sw-host is exiting.
    let bind_attempts = if args.service_worker { 5 } else { 1 };
    let mut socket_opt = None;
    let mut last_bind_err = None;
    for attempt in 0..bind_attempts {
        match bind_udp_socket(args.bind).await {
            Ok(s) => {
                socket_opt = Some(s);
                break;
            }
            Err(err) => {
                last_bind_err = Some(err);
                if attempt + 1 < bind_attempts {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
            }
        }
    }
    let socket = match socket_opt {
        Some(s) => s,
        None if !args.relay.is_empty() => {
            let err = last_bind_err.unwrap();
            tracing::warn!(bind = %args.bind, %err, "Preferred UDP bind port busy; falling back to ephemeral port for public sw-relay");
            bind_udp_socket("0.0.0.0:0".parse()?).await?
        }
        None => return Err(last_bind_err.unwrap()),
    };
    // Best-effort companion IPv6-only (`IPV6_V6ONLY`) listener on `[::]:<port>` when primary socket
    // is IPv4 `0.0.0.0:<port>`, enabling zero-collision dual-stack IPv6 + IPv4 direct connections!
    let companion_v6_sock = match socket.local_addr() {
        Ok(SocketAddr::V4(v4)) if v4.ip().is_unspecified() && v4.port() > 0 => {
            let v6_addr = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), v4.port());
            match bind_udp_socket_v6_only(v6_addr).await {
                Ok(s) => {
                    tracing::info!(ipv6_bind = %v6_addr, "Companion IPv6-only UDP listener active");
                    Some(s)
                }
                Err(err) => {
                    tracing::debug!(%err, ipv6_bind = %v6_addr, "Companion IPv6 UDP listener unavailable; continuing IPv4-only");
                    None
                }
            }
        }
        _ => None,
    };
    let mut resolved_relays: Vec<SocketAddr> = Vec::new();
    for attempt in 0..5 {
        if worker_stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        resolved_relays = resolve_ipv4_endpoints(&args.relay).await;
        if !resolved_relays.is_empty() || args.relay.is_empty() {
            break;
        }
        tracing::warn!(attempt = attempt + 1, "Waiting for DNS resolution of public sw-relay endpoint...");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let effective_secret = resolve_host_secret(&args.secret);
    let relay_cfg = if (!resolved_relays.is_empty() || !args.relay.is_empty())
        && !args.host_id.trim().is_empty()
    {
        Some(HostRelayConfig {
            relay_addrs: resolved_relays.clone(),
            relay_hostnames: args.relay.clone(),
            host_id: args.host_id.trim().to_string(),
            secret: effective_secret.clone(),
        })
    } else {
        None
    };

    tracing::info!(
        bind = %socket.local_addr()?,
        ipv6_dual_stack = companion_v6_sock.is_some(),
        width,
        height,
        codec = codec.name(),
        supports_av1,
        supports_hevc,
        supports_yuv444,
        fps = args.fps,
        bitrate_kbps = args.bitrate_kbps,
        audio = !args.no_audio,
        ars = !args.no_ars,
        psk_auth = !effective_secret.is_empty(),
        public_relays = resolved_relays.len(),
        host_id = %args.host_id,
        "SilkWarp v5 native host ready; waiting for client handshake"
    );

    let mut pending_handshake: Option<PendingHostHandshake> = None;
    // Hoisted across seamless background Relay->Direct upgrade & reconnect preemptions so we
    // preserve host mute state, active privacy curtain (zero flicker!), active monitor index,
    // display resolution, and SudoVDA virtual display across preemption, while ALWAYS destroying
    // privacy curtain & releasing every resource on any non-resuming exit / failure / panic!
    let mut session_resources_active = false;
    let mut saved_orig_host_muted: Option<bool> = None;
    let mut cur_host_muted = false;
    let mut privacy_curtain = privacy_curtain::PrivacyCurtain::new();
    let mut active_monitor_idx: u8 = args.monitor as u8;
    let cleanup_session_resources =
        |capture: &mut DxgiCapture,
         curtain: &mut privacy_curtain::PrivacyCurtain,
         resources_active: &mut bool,
         orig_muted: &mut Option<bool>,
         cur_muted: &mut bool| {
            // Unconditionally guarantee any active physical-screen privacy curtain is destroyed first!
            curtain.disable();
            privacy_curtain::PrivacyCurtain::emergency_destroy_global();
            // Mandatory display resolution restore BEFORE unplugging virtual display or early return!
            if capture.has_modified_resolution() {
                capture.restore_display_resolution(false);
            }
            if !*resources_active {
                return;
            }
            if let Some(orig) = orig_muted.take() {
                if *cur_muted != orig {
                    let _ = set_host_master_mute(orig);
                }
            }
            *cur_muted = false;
            #[cfg(windows)]
            set_display_awake_guard(false);
            capture.release_virtual_display();
            *resources_active = false;
        };
    let shared_relay_cfg: Arc<std::sync::RwLock<Option<Arc<HostRelayConfig>>>> =
        Arc::new(std::sync::RwLock::new(relay_cfg.clone().map(Arc::new)));

    let mut idle_restore_retries: u32 = 0;
    loop {
        if worker_stop.load(Ordering::Relaxed) {
            cleanup_session_resources(
                &mut capture,
                &mut privacy_curtain,
                &mut session_resources_active,
                &mut saved_orig_host_muted,
                &mut cur_host_muted,
            );
            tracing::info!("Stop requested while idle; exiting host cleanly");
            break;
        }
        // Auto-retry any deferred display resolution restore once back on the Default desktop
        // (e.g. previous client disconnected while host was locked or on UAC Secure Desktop).
        if !session_resources_active && capture.has_modified_resolution() {
            if capture.restore_display_resolution(false) {
                idle_restore_retries = 0;
                tracing::info!("Automatically restored deferred host display resolution while idle");
            } else {
                idle_restore_retries = idle_restore_retries.saturating_add(1);
            }
        } else {
            idle_restore_retries = 0;
        }
        // Refresh capture dimensions while idle if display topology / UU 超级屏 changed before client dial
        // (skip during seamless preemption so active monitor / resolution stays untouched!)
        if !session_resources_active {
            capture.refresh_for_new_session(args.monitor);
        }
        let (cur_w, cur_h) = capture.dimensions();
        width = cur_w;
        height = cur_h;

        let session = if let Some(pending) = pending_handshake.take() {
            match complete_pending_host_handshake_with_capabilities(
                socket.clone(),
                pending,
                &effective_secret,
                host_caps,
                width as u16,
                height as u16,
                sw_proto::clamp_target_fps(args.fps),
                args.bitrate_kbps,
            )
            .await
            {
                Ok(s) => Arc::new(s),
                Err(err) => {
                    tracing::warn!(%err, "Failed to complete preempted reconnect handshake; releasing session resources and returning to accept loop");
                    cleanup_session_resources(
                        &mut capture,
                        &mut privacy_curtain,
                        &mut session_resources_active,
                        &mut saved_orig_host_muted,
                        &mut cur_host_muted,
                    );
                    continue;
                }
            }
        } else {
            let accept_fut = accept_client_dual_stack(
                socket.clone(),
                companion_v6_sock.clone(),
                relay_cfg.as_ref(),
                &effective_secret,
                host_caps,
                width as u16,
                height as u16,
                sw_proto::clamp_target_fps(args.fps),
                args.bitrate_kbps,
            );
            let stop_watch = async {
                loop {
                    if worker_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            };
            let pending_idle_restore =
                !session_resources_active && capture.has_modified_resolution();
            let idle_restore_delay = if idle_restore_retries <= 1 {
                Duration::from_secs(1)
            } else {
                Duration::from_secs(4)
            };
            let idle_restore_watch = async move {
                if !pending_idle_restore {
                    std::future::pending::<()>().await;
                }
                loop {
                    tokio::time::sleep(idle_restore_delay).await;
                    let on_default = sw_capture_win::desktop::current_input_desktop_name()
                        .as_deref()
                        .is_some_and(|name| !sw_capture_win::desktop::is_secure_desktop_name(name));
                    if on_default {
                        break;
                    }
                }
            };
            tokio::select! {
                _ = stop_watch => {
                    tracing::info!("Stop requested during accept wait; exiting host cleanly");
                    break;
                }
                _ = idle_restore_watch => {
                    continue;
                }
                res = accept_fut => match res {
                    Ok(s) => Arc::new(s),
                    Err(err) => {
                        tracing::warn!(%err, "Transient accept error; retrying accept loop");
                        tokio::time::sleep(Duration::from_millis(400)).await;
                        continue;
                    }
                }
            }
        };

        let neg = session.negotiated.clone();
        // Capture pre-session mute state & monitor index ONCE when transitioning idle -> active
        // (never overwrite across instant reconnect / direct-upgrade preemptions so privacy curtain,
        // host mute, active monitor, and virtual display stay 100% intact with zero flicker!).
        let is_fresh_session = !session_resources_active;
        if is_fresh_session {
            if capture.has_modified_resolution() {
                let _ = capture.restore_display_resolution(false);
            }
            saved_orig_host_muted = get_host_master_mute().ok();
            cur_host_muted = saved_orig_host_muted.unwrap_or(false);
            active_monitor_idx = args.monitor as u8;
            session_resources_active = true;
        }
        // Wake sleeping display / recover headless 0-monitor host (e.g. closed lid or UU 超级屏 detached)
        // immediately upon client connection, plugging in a session-scoped SudoVDA virtual display if needed!
        #[cfg(windows)]
        {
            set_display_awake_guard(true);
            // CRITICAL: NEVER broadcast SC_MONITORPOWER when SudoVDA is already active across a
            // preempted reconnect (causes DWM DXGI_ERROR_ACCESS_LOST!).
            if !capture.virtual_display_active() {
                wake_remote_display(!args.no_input_inject);
            }
        }
        capture.ensure_live_display_for_session(
            u32::from(active_monitor_idx),
            width,
            height,
            neg.target_fps,
        );
        #[cfg(windows)]
        if capture.virtual_display_active() {
            // Never broadcast SC_MONITORPOWER after attaching SudoVDA (causes DWM DXGI_ERROR_ACCESS_LOST!);
            // only nudge DWM repaint cleanly.
            nudge_desktop_repaint(!args.no_input_inject);
        }
        let (nw, nh) = capture.dimensions();
        width = nw;
        height = nh;
        #[cfg(windows)]
        {
            capture.reset_cursor_for_new_session();
            sync_active_monitor_rect(capture.active_monitor_rect());
            INPUT_FAIL_COUNT.store(0, Ordering::Relaxed);
            INPUT_LAST_ERR.store(0, Ordering::Relaxed);
        }
        let mut encoder_dev_gen = capture.device_generation();
        let mut last_backend_name = capture.backend_name;

        tracing::info!(
            peer = %session.peer_addr(),
            route = session.route_mode().label(),
            codec = neg.preferred_codec.name(),
            prefer_yuv444 = neg.prefer_yuv444,
            width,
            height,
            backend = capture.backend_name,
            virtual_display = capture.virtual_display_active(),
            fps = neg.target_fps,
            bitrate_kbps = neg.target_bitrate_kbps,
            cursor_channel = neg.supports_independent_cursor,
            "Client connected via 1-RTT X25519 AEAD handshake"
        );

        // Only apply `--mute-host` on a fresh idle -> active session; never re-mute across
        // mid-session reconnect / Relay -> Direct preemptions if the user manually unmuted!
        if should_apply_initial_host_mute(is_fresh_session, args.mute_host, cur_host_muted)
            && set_host_master_mute(true).is_ok()
        {
            cur_host_muted = true;
        }

        // Send initial host display list for multi-monitor switcher on Win/macOS/Android/HarmonyOS
        let mut displays = capture.list_displays();
        #[cfg(windows)]
        decorate_displays_with_input_status(&mut displays);
        #[cfg(windows)]
        let mut last_input_status_tag = current_input_status_tag();
        #[cfg(windows)]
        let mut last_input_status_check = Instant::now();
        {
            let pkt = DisplayListPacket {
                active_index: active_monitor_idx,
                displays: displays.clone(),
            };
            let mut dl_buf = Vec::new();
            pkt.encode(&mut dl_buf);
            let _ = session.send_packet(PacketKind::DisplayList, 0, &dl_buf).await;
        }

        // Spawn low-latency 48kHz WASAPI loopback audio streaming worker
        let audio_stop = Arc::new(AtomicBool::new(false));
        let audio_task = if !args.no_audio {
            let stop_flag = audio_stop.clone();
            let audio_session = session.clone();
            let rt_handle = tokio::runtime::Handle::current();
            Some(std::thread::spawn(move || {
                let Ok(mut cap) = WasapiLoopbackCapture::new() else {
                    tracing::warn!("WASAPI loopback audio unavailable; continuing video-only");
                    return;
                };
                tracing::info!("WASAPI 48kHz stereo IMA-ADPCM loopback streaming active");
                let mut pkt_buf = Vec::with_capacity(600);
                while !stop_flag.load(Ordering::Relaxed) {
                    if let Ok(pkts) = cap.poll_packets() {
                        for pkt in pkts {
                            pkt_buf.clear();
                            pkt.encode(&mut pkt_buf);
                            let _ = rt_handle.block_on(
                                audio_session.send_packet(PacketKind::AudioFrame, 0, &pkt_buf),
                            );
                        }
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }))
        } else {
            None
        };

        // Strictly respect the negotiated bitrate ceiling, while allowing ABR to dip down to 800 kbps
        // during severe Wi-Fi/ISP fluctuations so video stays smooth instead of saturating queues & freezing!
        let ceiling_kbps = if session.route_mode() == sw_transport::RouteMode::PublicRelay {
            neg.target_bitrate_kbps.clamp(1_500, 25_000)
        } else {
            neg.target_bitrate_kbps.clamp(1_500, 45_000)
        };
        // Gentle slow-start initial bitrate prevents frame #1 from instantly saturating a weak WAN/VPN
        // tunnel with a giant 20-45 Mbps IDR burst; ABR ramps smoothly up to `ceiling_kbps` in ~1.5-2.5s!
        let initial_bitrate_kbps = match session.route_mode() {
            sw_transport::RouteMode::PublicRelay => ceiling_kbps.min(6_000),
            sw_transport::RouteMode::PublicP2P => ceiling_kbps.min(10_000),
            sw_transport::RouteMode::DirectLan => ceiling_kbps.min(14_000),
        };

        let mut session_prefer_yuv444 = neg.prefer_yuv444;
        let init_codec_candidates: &[VideoCodec] = match neg.preferred_codec {
            VideoCodec::Av1 => &[VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264],
            VideoCodec::Hevc => &[VideoCodec::Hevc, VideoCodec::H264],
            VideoCodec::H264 => &[VideoCodec::H264],
        };
        let mut enc_init_res: Option<MfHardwareEncoder> = None;
        let mut last_enc_err: Option<anyhow::Error> = None;
        for &cand in init_codec_candidates {
            match MfHardwareEncoder::new_scaled_with_chroma(
                capture.device().clone(),
                capture.context().clone(),
                cand,
                width,
                height,
                width,
                height,
                u32::from(neg.target_fps.max(1)),
                initial_bitrate_kbps.max(800),
                session_prefer_yuv444,
            ) {
                Ok(enc) => {
                    if cand != neg.preferred_codec {
                        tracing::warn!(
                            requested = neg.preferred_codec.name(),
                            fallback = cand.name(),
                            "Session encoder seamlessly downgraded to fallback hardware codec"
                        );
                    }
                    enc_init_res = Some(enc);
                    break;
                }
                Err(err) => {
                    last_enc_err = Some(err);
                }
            }
        }
        let mut encoder = match enc_init_res {
            Some(enc) => enc,
            None => {
                let err = last_enc_err
                    .unwrap_or_else(|| anyhow::anyhow!("hardware encoder init failed"));
                tracing::error!(%err, "Failed to initialize encoder for session; returning to accept loop");
                audio_stop.store(true, Ordering::Relaxed);
                if let Some(t) = audio_task {
                    let _ = t.join();
                }
                cleanup_session_resources(
                    &mut capture,
                    &mut privacy_curtain,
                    &mut session_resources_active,
                    &mut saved_orig_host_muted,
                    &mut cur_host_muted,
                );
                if args.oneshot {
                    return Err(err);
                }
                continue;
            }
        };
        let session_codec = encoder.codec;
        session_prefer_yuv444 = encoder.is_yuv444();

        let mut abr = AbrController::new(AbrConfig {
            min_bitrate_kbps: 800,
            max_bitrate_kbps: ceiling_kbps,
            initial_bitrate_kbps,
            ..Default::default()
        });
        if session.route_mode() == sw_transport::RouteMode::PublicRelay {
            // Keep >=14% striped XOR FEC floor on public relay so single/double packet jitter recovers in 0ms!
            abr.set_baseline_fec_permille(140);
        }

        let mut session_ars_enabled = !args.no_ars;
        let mut active_ars_scale = ResolutionScale::Full;
        let mut last_ars_switch_at: Option<Instant> = None;
        let mut manual_gpu_scale_override: Option<(u32, u32)> = None;

        let shared_rtt_ms = Arc::new(AtomicU32::new(20));
        let shared_video_congested = Arc::new(AtomicBool::new(false));
        let (ft_tx, ft_rx) = mpsc::channel::<HostFileTransferCmd>(256);
        let ft_task = tokio::spawn(file_receiver::run_host_file_transfer_task(
            ft_rx,
            session.clone(),
            args.service_worker,
            shared_rtt_ms.clone(),
            shared_video_congested.clone(),
        ));

        // Bidirectional voice playback worker: strictly isolated from rx_task via bounded
        // sync_channel(16) + non-blocking try_send so voice traffic NEVER stalls input or video!
        // Lazily opens WASAPI output device only when the client actually unmutes & sends audio,
        // and 100% releases the device when `mic_tx` drops on session end.
        let (mic_tx, mic_rx) = std::sync::mpsc::sync_channel::<AudioFramePacket>(16);
        let mic_device_sel = args.mic_device.clone();
        let mic_player_task = std::thread::spawn(move || {
            let mut player: Option<WasapiAudioPlayer> = None;
            let mut last_init_fail: Option<Instant> = None;
            while let Ok(apkt) = mic_rx.recv() {
                if player.is_none()
                    && last_init_fail.is_none_or(|t| t.elapsed() >= Duration::from_secs(5))
                {
                    let dev_id =
                        resolve_mic_output_device_id(&mic_device_sel, &list_audio_output_devices());
                    match WasapiAudioPlayer::new_for_device(dev_id.as_deref(), 100) {
                        Ok(p) => {
                            tracing::info!(
                                device = p.device_name(),
                                "Bidirectional client voice playback initialized on host"
                            );
                            player = Some(p);
                            last_init_fail = None;
                        }
                        Err(err) => {
                            tracing::debug!(
                                %err,
                                selector = %mic_device_sel,
                                "Host WASAPI render device unavailable for incoming client voice; retrying in 5s"
                            );
                            last_init_fail = Some(Instant::now());
                        }
                    }
                }
                if let Some(p) = player.as_mut() {
                    if let Err(err) = p.play_packet(&apkt) {
                        tracing::debug!(%err, "Host voice playback error; resetting WASAPI player");
                        player = None;
                        last_init_fail = Some(Instant::now());
                    }
                }
            }
            drop(player);
        });

        let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<HostControlMsg>(512);
        let rx_companion_sock = if session.peer_addr().is_ipv6() {
            Some(socket.clone())
        } else {
            companion_v6_sock.clone()
        };
        let rx_task = spawn_host_rx_task(
            session.clone(),
            shared_relay_cfg.clone(),
            rx_companion_sock,
            args.no_input_inject,
            ft_tx.clone(),
            mic_tx.clone(),
            ctrl_tx,
        );
        let mut cursor_cache = CursorShapeCache::new(64);
        let mut last_cursor_shape_payload: Option<Vec<u8>> = None;
        let mut clipboard_sync = ClipboardSync::new();
        let mut clip_img_asm = ClipboardImageAssembler::new();
        let mut clip_img_tx = ClipboardImageTxQueue::new();
        let mut clip_img_buf = Vec::with_capacity(1100);
        let mut last_clipboard_poll = Instant::now();
        let mut active_target_fps: u16 = sw_proto::clamp_target_fps(neg.target_fps);
        let mut frame_interval = Duration::from_micros(1_000_000 / u64::from(active_target_fps));
        let mut frame_id: u32 = 1;
        let mut next_force_idr = true;
        let mut last_idr_at: Option<Instant> = None;
        let mut disconnect = false;
        let mut last_encode_at = Instant::now();
        let mut last_relay_keepalive = Instant::now();
        let mut last_relay_dns_refresh = Instant::now();
        let mut active_relay_addrs: Vec<SocketAddr> = relay_cfg
            .as_ref()
            .map(|c| c.relay_addrs.clone())
            .unwrap_or_default();
        let mut reg_buf = Vec::with_capacity(32);
        let mut cursor_state_buf = Vec::with_capacity(16);
        let mut last_display_keepawake = Instant::now();
        let mut last_black_wake: Option<Instant> = None;
        let mut consecutive_encode_errors: u32 = 0;
        let local_port = socket.local_addr().map(|a| a.port()).unwrap_or(19850);

        while !disconnect {
            if worker_stop.load(Ordering::Relaxed) {
                break;
            }
            #[cfg(windows)]
            if last_display_keepawake.elapsed() >= Duration::from_secs(20) {
                last_display_keepawake = Instant::now();
                set_display_awake_guard(true);
            }
            #[cfg(windows)]
            if last_input_status_check.elapsed() >= Duration::from_millis(500) {
                last_input_status_check = Instant::now();
                let cur_tag = current_input_status_tag();
                if cur_tag != last_input_status_tag {
                    last_input_status_tag = cur_tag;
                    displays = capture.list_displays();
                    decorate_displays_with_input_status(&mut displays);
                    let pkt = DisplayListPacket {
                        active_index: active_monitor_idx,
                        displays: displays.clone(),
                    };
                    let mut dl_buf = Vec::new();
                    pkt.encode(&mut dl_buf);
                    let _ = session.send_packet(PacketKind::DisplayList, 0, &dl_buf).await;
                }
            }
            if last_clipboard_poll.elapsed() >= Duration::from_millis(450) {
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
                                "Queued local host clipboard PNG image for paced sync"
                            );
                        }
                    }
                }
            }
            // Non-blocking route- & congestion-aware paced outbound clipboard image chunks (never stalls video/input!)
            if !clip_img_tx.is_empty() {
                let video_congested = shared_video_congested.load(Ordering::Relaxed);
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
            if let Some(cfg) = relay_cfg.as_ref() {
                if !cfg.relay_hostnames.is_empty()
                    && last_relay_dns_refresh.elapsed() >= Duration::from_secs(60)
                {
                    last_relay_dns_refresh = Instant::now();
                    let fresh = resolve_ipv4_endpoints(&cfg.relay_hostnames).await;
                    if !fresh.is_empty() {
                        active_relay_addrs = fresh.clone();
                        if let Ok(mut guard) = shared_relay_cfg.write() {
                            *guard = Some(Arc::new(HostRelayConfig {
                                relay_addrs: fresh,
                                relay_hostnames: cfg.relay_hostnames.clone(),
                                host_id: cfg.host_id.clone(),
                                secret: cfg.secret.clone(),
                            }));
                        }
                    }
                }
                if !active_relay_addrs.is_empty()
                    && last_relay_keepalive.elapsed() >= HOST_ACTIVE_RELAY_KEEPALIVE
                {
                    last_relay_keepalive = Instant::now();
                    reg_buf.clear();
                    RelayMessage::HostRegister {
                        host_id_hash: hash_host_id(&cfg.host_id),
                        auth_hash: hash_auth_secret(&cfg.secret),
                        local_port,
                    }
                    .encode(&mut reg_buf);
                    for &r_addr in &active_relay_addrs {
                        let _ = socket.send_to(&reg_buf, r_addr).await;
                    }
                }
            }
            while let Ok(msg) = ctrl_rx.try_recv() {
                let mut hctx = HostControlCtx {
                    args: &args, session: &session, capture: &mut capture, encoder: &mut encoder,
                    abr: &mut abr, host_caps, session_codec,
                    session_prefer_yuv444: &mut session_prefer_yuv444,
                    width: &mut width, height: &mut height,
                    encoder_dev_gen: &mut encoder_dev_gen,
                    last_backend_name: &mut last_backend_name, displays: &mut displays,
                    active_monitor_idx: &mut active_monitor_idx,
                    session_ars_enabled: &mut session_ars_enabled,
                    active_ars_scale: &mut active_ars_scale,
                    last_ars_switch_at: &mut last_ars_switch_at,
                    manual_gpu_scale_override: &mut manual_gpu_scale_override,
                    shared_rtt_ms: &shared_rtt_ms,
                    shared_video_congested: &shared_video_congested, ft_tx: &ft_tx,
                    cursor_cache: &mut cursor_cache,
                    last_cursor_shape_payload: &mut last_cursor_shape_payload,
                    clipboard_sync: &mut clipboard_sync, clip_img_asm: &mut clip_img_asm,
                    active_target_fps: &mut active_target_fps,
                    frame_interval: &mut frame_interval, frame_id,
                    next_force_idr: &mut next_force_idr, last_idr_at: &mut last_idr_at,
                    consecutive_encode_errors: &mut consecutive_encode_errors,
                    cur_host_muted: &mut cur_host_muted,
                    privacy_curtain: &mut privacy_curtain,
                    pending_handshake: &mut pending_handshake,
                };
                if process_host_control_msg(msg, &mut hctx).await {
                    disconnect = true;
                    break;
                }
            }
            if disconnect {
                break;
            }

            let effective_frame_interval =
                frame_interval.saturating_mul(abr.recommended_fps_divisor().clamp(1, 2));
            let timeout_ms = effective_frame_interval
                .saturating_sub(last_encode_at.elapsed())
                .as_millis()
                .clamp(1, 33) as u32;

            #[cfg(windows)]
            capture.observe_input_seq(INPUT_ACTIVITY_SEQ.load(Ordering::Relaxed));

            let mut capture_errored = false;
            let mut captured = match capture.capture_next(timeout_ms) {
                Ok(c) => c,
                Err(err) => {
                    capture_errored = true;
                    tracing::warn!(%err, "Transient capture error; guarded capture self-heal");
                    capture.handle_dxgi_failure(u32::from(active_monitor_idx), 0x8000_4005);
                    None
                }
            };

            // Privacy curtain continuous safety circuit breaker:
            // Auto-destroys the curtain if capture degrades to Tier-3 GDI, switches to Secure Desktop,
            // or suffers 3 consecutive capture errors / likely-black frames.
            if privacy_curtain.is_active() {
                let sec_desktop = host_on_secure_desktop();
                #[cfg(windows)]
                let black_detected = capture.is_likely_black_screen();
                #[cfg(not(windows))]
                let black_detected = false;
                let frame_healthy = !capture_errored && !black_detected;
                if privacy_curtain.record_capture_health(
                    capture.backend_name,
                    sec_desktop,
                    frame_healthy,
                ) {
                    next_force_idr = true;
                }
            }

            // Live hot-plug resilience: whenever UU 超级屏 attaches/detaches, monitor resolution changes,
            // or DXGI <-> GDI switches adapters, immediately rebuild the hardware encoder on the new device & size!
            let (live_w, live_h) = capture.dimensions();
            let live_gen = capture.device_generation();
            if needs_topology_encoder_rebuild(
                width,
                height,
                encoder_dev_gen,
                live_w,
                live_h,
                live_gen,
            ) {
                tracing::info!(
                    old_w = width,
                    old_h = height,
                    live_w,
                    live_h,
                    old_gen = encoder_dev_gen,
                    live_gen,
                    backend = capture.backend_name,
                    "Display topology / resolution changed live; rebuilding hardware encoder seamlessly"
                );
                // Discard any frame captured before the device/topology transition so an old
                // ID3D11Device texture can never be passed into the newly rebuilt encoder.
                captured = None;
                manual_gpu_scale_override = None;
                let _ = rebuild_encoder_native_and_sync_displays(
                    &capture,
                    &session,
                    session_codec,
                    active_target_fps,
                    active_monitor_idx,
                    session_prefer_yuv444,
                    &mut abr,
                    &mut encoder,
                    &mut width,
                    &mut height,
                    &mut active_ars_scale,
                    &mut last_ars_switch_at,
                    &mut encoder_dev_gen,
                    &mut last_backend_name,
                    &mut consecutive_encode_errors,
                    &mut next_force_idr,
                    &mut last_idr_at,
                    &mut displays,
                    "topology_change",
                )
                .await;
                privacy_curtain.refresh_geometry();
            } else if capture.backend_name != last_backend_name {
                last_backend_name = capture.backend_name;
                displays = capture.list_displays();
                #[cfg(windows)]
                decorate_displays_with_input_status(&mut displays);
                send_display_list(&session, active_monitor_idx, &displays).await;
            }

            // If capture detects a sustained solid-black / sleeping output (e.g. closed lid or sleeping virtual screen),
            // fire a gentle display-wake impulse every 3 seconds and probe alternate attached displays if present!
            #[cfg(windows)]
            if capture.is_likely_black_screen()
                && last_black_wake.is_none_or(|t| t.elapsed() >= Duration::from_secs(3))
            {
                last_black_wake = Some(Instant::now());
                tracing::warn!(
                    backend = capture.backend_name,
                    attached = capture.has_attached_dxgi_output(),
                    virtual_display = capture.virtual_display_active(),
                    "Sustained black/empty capture detected; recovering remote display"
                );
                if !capture.has_attached_dxgi_output() {
                    capture.ensure_live_display_for_session(
                        u32::from(active_monitor_idx),
                        width,
                        height,
                        active_target_fps,
                    );
                }
                if capture.virtual_display_active() {
                    nudge_desktop_repaint(!args.no_input_inject);
                } else {
                    wake_remote_display(!args.no_input_inject);
                }
                displays = capture.list_displays();
                if displays.len() > 1 {
                    let alt = (active_monitor_idx + 1) % (displays.len() as u8);
                    if capture.switch_monitor(u32::from(alt)).unwrap_or(false) {
                        manual_gpu_scale_override = None;
                        active_monitor_idx = alt;
                        // Discard stale frame captured on the previous device before rebuilding encoder.
                        captured = None;
                        let rebuilt_ok = rebuild_encoder_native_and_sync_displays(
                            &capture,
                            &session,
                            session_codec,
                            active_target_fps,
                            active_monitor_idx,
                            session_prefer_yuv444,
                            &mut abr,
                            &mut encoder,
                            &mut width,
                            &mut height,
                            &mut active_ars_scale,
                            &mut last_ars_switch_at,
                            &mut encoder_dev_gen,
                            &mut last_backend_name,
                            &mut consecutive_encode_errors,
                            &mut next_force_idr,
                            &mut last_idr_at,
                            &mut displays,
                            "black_screen_auto_switch",
                        )
                        .await;
                        tracing::info!(
                            monitor = alt,
                            rebuilt_ok,
                            "Auto-switched away from black/inactive output to alternate display"
                        );
                    }
                }
            }
            let mut tex_to_encode = None;

            if let Some(frame) = captured {
                if let Some(shape) = frame.cursor_shape {
                    let is_new = cursor_cache.insert(shape.clone());
                    let mut buf = Vec::new();
                    shape.encode(&mut buf);
                    last_cursor_shape_payload = Some(buf.clone());
                    if is_new {
                        let _ = session.send_packet(PacketKind::CursorShape, 0, &buf).await;
                    }
                }
                if let Some(state) = frame.cursor_state {
                    cursor_state_buf.clear();
                    state.encode(&mut cursor_state_buf);
                    let _ = session
                        .send_packet(PacketKind::CursorState, 0, &cursor_state_buf)
                        .await;
                }
                tex_to_encode = frame.texture;
            }

            if tex_to_encode.is_none()
                && (next_force_idr || last_encode_at.elapsed() >= effective_frame_interval)
            {
                tex_to_encode = capture.last_texture();
            } else if !next_force_idr
                && abr.recommended_fps_divisor() > 1
                && last_encode_at.elapsed() < effective_frame_interval
            {
                // Under sustained severe congestion (30fps divisor), hold non-IDR encode cadence
                // cleanly to cut router PPS pressure in half while still passing cursor updates!
                tex_to_encode = None;
            }

            if let Some(tex) = tex_to_encode {
                let capture_ts = now_us();
                // Route-aware periodic IDR: refresh every 4s on <35ms direct LAN to clear drift cleanly;
                // keep 10s interval on WAN/P2P/Relay/high-RTT Mesh to preserve zero-stutter pacing!
                let is_fast_lan = session.route_mode() == sw_transport::RouteMode::DirectLan
                    && shared_rtt_ms.load(Ordering::Relaxed) < 35;
                let idr_interval = periodic_idr_interval_frames(active_target_fps, is_fast_lan);
                let periodic_idr = frame_id == 1 || frame_id % idr_interval == 0;
                let idr_cooldown_ms =
                    u64::from(shared_rtt_ms.load(Ordering::Relaxed)).clamp(160, 450);
                let force_idr = periodic_idr
                    || (next_force_idr
                        && last_idr_at
                            .is_none_or(|t| t.elapsed() >= Duration::from_millis(idr_cooldown_ms)));
                if force_idr {
                    next_force_idr = false;
                    last_idr_at = Some(Instant::now());
                }
                let packets = match encoder.encode_bgra(&tex, force_idr) {
                    Ok(pkts) => {
                        consecutive_encode_errors = 0;
                        pkts
                    }
                    Err(err) => {
                        consecutive_encode_errors = consecutive_encode_errors.saturating_add(1);
                        tracing::warn!(%err, consecutive_encode_errors, "Transient encode error; forcing next IDR");
                        next_force_idr = true;
                        if consecutive_encode_errors >= 3 {
                            tracing::warn!("Recreating MF hardware encoder cleanly after consecutive encode errors");
                            let (enc_w, enc_h) = resolve_recovery_encode_dims(
                                manual_gpu_scale_override,
                                active_ars_scale,
                                width,
                                height,
                            );
                            if let Ok(rebuilt) = MfHardwareEncoder::new_scaled_with_chroma(
                                capture.device().clone(),
                                capture.context().clone(),
                                session_codec,
                                width,
                                height,
                                enc_w,
                                enc_h,
                                u32::from(active_target_fps),
                                abr.current_bitrate_kbps().max(800),
                                session_prefer_yuv444,
                            ) {
                                encoder = rebuilt;
                                consecutive_encode_errors = 0;
                            }
                        }
                        Vec::new()
                    }
                };
                last_encode_at = Instant::now();
                let (enc_w, enc_h) = encoder.encoded_dimensions();
                for pkt in packets {
                    if pkt.bytes.is_empty() {
                        continue;
                    }
                    let mut flags = frame_flags::CURSOR_SEPARATED;
                    if encoder.is_yuv444() {
                        flags |= frame_flags::YUV444;
                    }
                    if active_ars_scale != ResolutionScale::Full
                        && manual_gpu_scale_override.is_none()
                    {
                        flags |= frame_flags::ARS_SCALED;
                    }
                    if capture.backend_name == "gdi_gpu_fallback" {
                        flags |= frame_flags::CAPTURE_GDI_FALLBACK;
                    } else if capture.backend_name == "wgc_gpu_capture" {
                        flags |= frame_flags::CAPTURE_WGC_GPU;
                    }
                    if manual_gpu_scale_override.is_some() {
                        flags |= frame_flags::MANUAL_GPU_SCALED;
                    }
                    if privacy_curtain.is_active() {
                        flags |= frame_flags::PRIVACY_CURTAIN_ACTIVE;
                    }
                    let mut frame_fec = abr.fec_ratio_permille();
                    if pkt.is_keyframe {
                        flags |= frame_flags::KEYFRAME;
                        // Strong IDR protection (20–35% FEC) + ABR-paced transmission keeps recovery keyframes unbroken!
                        let idr_floor = if abr.state() == CongestionState::Overusing
                            || session.route_mode() == sw_transport::RouteMode::PublicRelay
                        {
                            240
                        } else {
                            180
                        };
                        frame_fec = frame_fec.max(idr_floor).min(350);
                    }
                    let _ = session
                        .send_video_frame_paced(
                            frame_id,
                            encoder.codec,
                            flags,
                            enc_w as u16,
                            enc_h as u16,
                            capture_ts,
                            &pkt.bytes,
                            frame_fec,
                            abr.current_bitrate_kbps(),
                        )
                        .await;
                    frame_id = frame_id.wrapping_add(1);
                }
            }
        }

        audio_stop.store(true, Ordering::Relaxed);
        if let Some(t) = audio_task {
            let _ = t.join();
        }
        rx_task.abort();
        let _ = rx_task.await;
        // Drop mic_tx AFTER rx_task exits so mic_player_task exits immediately and 100% releases WASAPI!
        drop(mic_tx);
        let _ = mic_player_task.join();
        // Drop our `ft_tx` handle AFTER `rx_task` exits so `ft_task`'s channel closes immediately
        // and RAII deletes any incomplete `.swpart` / `.swzip.tmp` without waiting for timeout!
        drop(ft_tx);
        let _ = tokio::time::timeout(Duration::from_millis(500), ft_task).await;
        let will_resume_preempted =
            pending_handshake.is_some() && !args.oneshot && !worker_stop.load(Ordering::Relaxed);
        // CRITICAL safety invariant: preserve hoisted privacy_curtain / host mute / active monitor
        // ONLY across a seamless reconnect / Relay->Direct upgrade preemption; on EVERY genuine
        // disconnect, oneshot exit, or worker stop, unconditionally destroy privacy curtain & release all resources!
        if !will_resume_preempted {
            cleanup_session_resources(
                &mut capture,
                &mut privacy_curtain,
                &mut session_resources_active,
                &mut saved_orig_host_muted,
                &mut cur_host_muted,
            );
        }
        tracing::info!(
            frames_sent = frame_id.saturating_sub(1),
            preempted = will_resume_preempted,
            "Client session ended"
        );
        if args.oneshot || worker_stop.load(Ordering::Relaxed) {
            break;
        }
    }

    cleanup_session_resources(
        &mut capture,
        &mut privacy_curtain,
        &mut session_resources_active,
        &mut saved_orig_host_muted,
        &mut cur_host_muted,
    );
    Ok(())
}
