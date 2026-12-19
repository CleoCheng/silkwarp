//! Asynchronous session I/O pump, FEC/NACK video & IMA-ADPCM audio pipeline,
//! RAII `AbortOnDrop` SW5U direct-upgrade task management, and auto/manual reconnect state machine.

use crate::transfer::TransferSessionState;
use crate::types::{
    filter_ipv4_relays, is_in_ffi_callback, reconnect_backoff, rtt_scaled_net_stall_timeout,
    CallbackGuard, OutboundCmd, SavedConnectConfig, SendUserData, SwClientCallbacksEx,
    SwClientHandle, SW_CAPTURE_BACKEND_DXGI, SW_CAPTURE_BACKEND_GDI, SW_CAPTURE_BACKEND_WGC,
    SW_CONN_CONNECTED, SW_CONN_DISCONNECTED, SW_CONN_REASON_HANDSHAKE_FAILED,
    SW_CONN_REASON_MANUAL_RECONNECT, SW_CONN_REASON_NORMAL, SW_CONN_REASON_RELAY_UPGRADED,
    SW_CONN_REASON_STALL_TIMEOUT, SW_CONN_RECONNECTING,
};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use sw_proto::{
    audio::{decode_ima_adpcm, AudioCodec, AudioFramePacket},
    cursor::{CursorShape, CursorState},
    fec::{FecFrameAssembler, ReassembledFrame},
    frame_flags, ClipboardTextPacket, ControlReconfig, PacketKind, TouchPhase, VideoShardHeader,
};
use sw_transport::{
    connect_client, connect_client_smart_with_options, direct_upgrade_backoff, now_us,
    probe_direct_upgrade_session, resolve_endpoints_dual_stack, resolve_ipv4_endpoints,
    DirectUpgradeResult, EncryptedUdpSession, ReceiverTelemetry, RouteMode,
};
use tokio::sync::{mpsc, Notify};

pub(crate) const DISCONNECT_WAIT_TIMEOUT: Duration = Duration::from_millis(400);

#[inline]
pub(crate) fn fire_connection_state(
    callbacks: &SwClientCallbacksEx,
    ud: SendUserData,
    state: u8,
    route_mode: u8,
    reason_code: i32,
) {
    if let Some(cb) = callbacks.on_connection_state {
        let _guard = CallbackGuard::enter();
        unsafe {
            cb(ud.ptr(), state, route_mode, reason_code);
        }
    }
}


pub(crate) async fn connect_from_saved_config(
    cfg: &SavedConnectConfig,
    demoted_relay: Option<SocketAddr>,
) -> Result<EncryptedUdpSession, String> {
    let direct_addrs = resolve_endpoints_dual_stack(&cfg.raw_direct).await;
    let relay_addrs = filter_ipv4_relays(resolve_ipv4_endpoints(&cfg.raw_relays).await);

    if cfg.legacy_direct_only && relay_addrs.is_empty() && cfg.host_id.is_empty() && cfg.secret.is_empty() {
        let Some(&addr) = direct_addrs.first() else {
            return Err("no direct address available for reconnect".to_string());
        };
        return connect_client(
            addr,
            cfg.codec,
            cfg.max_width,
            cfg.max_height,
            cfg.target_fps,
            cfg.target_bitrate_kbps,
            cfg.connect_timeout,
        )
        .await
        .map_err(|e| e.to_string());
    }

    connect_client_smart_with_options(
        &direct_addrs,
        &relay_addrs,
        &cfg.host_id,
        &cfg.secret,
        cfg.force_relay_only,
        cfg.codec,
        cfg.max_width,
        cfg.max_height,
        cfg.target_fps,
        cfg.target_bitrate_kbps,
        cfg.prefer_yuv444,
        cfg.connect_timeout,
        demoted_relay,
    )
    .await
    .map_err(|e| e.to_string())
}

pub(crate) fn disconnect_client(client: &SwClientHandle) {
    let in_cb = is_in_ffi_callback();
    let pump_task = {
        let mut lc = client
            .lifecycle
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        lc.stop_flag.store(true, Ordering::SeqCst);
        lc.stop_notify.notify_waiters();
        if let Some(tx) = lc.cmd_tx.take() {
            let _ = tx.send(OutboundCmd::Disconnect);
        }
        if in_cb {
            // Reentrant disconnect from inside a callback: never block_on or take pump_task,
            // so the outer disconnect/destroy call still awaits full task termination!
            None
        } else {
            lc.pump_task.take()
        }
    };

    if !in_cb {
        if let Some(mut jh) = pump_task {
            if let Some(rt) = client.rt.as_ref() {
                rt.block_on(async {
                    if tokio::time::timeout(DISCONNECT_WAIT_TIMEOUT, &mut jh)
                        .await
                        .is_err()
                    {
                        jh.abort();
                        let _ = jh.await;
                    }
                });
            }
        }
        client.stats.connected.store(false, Ordering::SeqCst);
        client
            .stats
            .connection_state
            .store(u32::from(SW_CONN_DISCONNECTED), Ordering::SeqCst);
    }
}

/// RAII guard wrapping a spawned `tokio::task::JoinHandle<T>` that unconditionally aborts the
/// child task on drop (normal return, parent task `.abort()` cancellation, or panic unwind),
/// preventing background probes (e.g. `probe_direct_upgrade_session`) from detaching and hanging.
pub(crate) struct AbortOnDrop<T>(Option<tokio::task::JoinHandle<T>>);

impl<T> AbortOnDrop<T> {
    #[inline]
    pub(crate) fn none() -> Self {
        Self(None)
    }

    #[inline]
    pub(crate) fn is_none(&self) -> bool {
        self.0.is_none()
    }

    #[inline]
    pub(crate) fn is_finished(&self) -> bool {
        self.0.as_ref().is_some_and(tokio::task::JoinHandle::is_finished)
    }

    #[inline]
    pub(crate) fn take(&mut self) -> Option<tokio::task::JoinHandle<T>> {
        self.0.take()
    }

    /// Replaces the held handle, aborting any previously held task immediately.
    #[inline]
    pub(crate) fn replace(&mut self, handle: tokio::task::JoinHandle<T>) {
        if let Some(prev) = self.0.replace(handle) {
            prev.abort();
        }
    }

    /// Aborts any held task immediately and awaits its cancellation.
    pub(crate) async fn abort_now(&mut self) {
        if let Some(h) = self.0.take() {
            h.abort();
            let _ = h.await;
        }
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            h.abort();
        }
    }
}

/// Starts the session pump task after handshake succeeds.
/// Returns `false` only if a pre-registered `pre_stop` token was already cancelled BEFORE
/// emitting `SW_CONN_CONNECTED`; returns `true` otherwise.
pub(crate) fn start_session_pump(
    client: &SwClientHandle,
    session: Arc<EncryptedUdpSession>,
    callbacks: SwClientCallbacksEx,
    user_data: *mut c_void,
    saved_cfg: SavedConnectConfig,
    pre_stop: Option<(Arc<AtomicBool>, Arc<Notify>)>,
) -> bool {
    let initial_route = session.route_mode() as u8;
    let ud = SendUserData::from_ptr(user_data);

    let (stop, stop_notify, had_pre_stop) = match pre_stop {
        Some((s, n)) => (s, n, true),
        None => (Arc::new(AtomicBool::new(false)), Arc::new(Notify::new()), false),
    };
    let (tx, mut rx) = mpsc::unbounded_channel::<OutboundCmd>();

    let cancelled_before_connected = {
        let mut lc = client
            .lifecycle
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if had_pre_stop && (stop.load(Ordering::SeqCst) || lc.stop_flag.load(Ordering::SeqCst)) {
            lc.cmd_tx = None;
            lc.pump_task = None;
            client.stats.connected.store(false, Ordering::SeqCst);
            client
                .stats
                .connection_state
                .store(u32::from(SW_CONN_DISCONNECTED), Ordering::SeqCst);
            true
        } else {
            lc.stop_flag = stop.clone();
            lc.stop_notify = stop_notify.clone();
            lc.cmd_tx = Some(tx);
            lc.pump_task = None;
            false
        }
    };

    if cancelled_before_connected {
        client.runtime().block_on(async {
            let _ = tokio::time::timeout(
                Duration::from_millis(20),
                session.send_packet(PacketKind::Disconnect, 0, &[]),
            )
            .await;
        });
        drop(session);
        fire_connection_state(
            &callbacks,
            ud,
            SW_CONN_DISCONNECTED,
            initial_route,
            SW_CONN_REASON_NORMAL,
        );
        return false;
    }

    {
        let mut cfg_guard = client
            .saved_config
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *cfg_guard = Some(saved_cfg);
    }

    client.stats.reset_for_new_connection(&session);

    // Emit CONNECTED synchronously before spawning the pump so callers always observe
    // CONNECTING -> CONNECTED strictly before the first video/audio/cursor callback, while
    // reentrant send_* or disconnect inside CONNECTED safely enqueue into `cmd_tx` / `stop_flag`.
    fire_connection_state(
        &callbacks,
        ud,
        SW_CONN_CONNECTED,
        initial_route,
        SW_CONN_REASON_NORMAL,
    );

    let stats = client.stats.clone();
    let download_dir = client.download_dir.clone();
    let saved_config = client.saved_config.clone();
    #[cfg(test)]
    let test_overrides = client.test_overrides.clone();

    let mut session_opt = Some(session);

    // Acquire `lifecycle` lock and perform BOTH the second `stop_flag` check AND
    // `runtime().spawn(...)` + `lc.pump_task = Some(jh)` atomically inside the microsecond
    // critical section. This eliminates the spawn-vs-disconnect UAF race window completely:
    // - Concurrent disconnect arriving BEFORE this lock sets `stop_flag = true`, preventing spawn.
    // - Concurrent disconnect arriving AFTER this lock is guaranteed to observe `Some(jh)` and
    //   await full pump exit before returning.
    let cancelled_before_spawn = {
        let mut lc = client
            .lifecycle
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if stop.load(Ordering::SeqCst) || lc.stop_flag.load(Ordering::SeqCst) {
            lc.cmd_tx = None;
            lc.pump_task = None;
            client.stats.connected.store(false, Ordering::SeqCst);
            client
                .stats
                .connection_state
                .store(u32::from(SW_CONN_DISCONNECTED), Ordering::SeqCst);
            true
        } else {
            let mut session = session_opt.take().expect("session available for pump");
            let jh = client.runtime().spawn(async move {
        let mut assembler = FecFrameAssembler::new(12);
        let mut telemetry = ReceiverTelemetry::new();
        let init_rtt_us = session.initial_rtt_us().clamp(4_000, 1_500_000);
        telemetry.seed_rtt_us(init_rtt_us);
        assembler.set_rtt_ms((init_rtt_us / 1000).max(4));

        // Send initial 16-byte ControlReconfig (IDR + cursor shape + clarity_lock + chroma_mode).
        {
            let init_rc = saved_config
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .map(SavedConnectConfig::build_initial_reconfig)
                .unwrap_or_else(|| ControlReconfig {
                    force_keyframe: true,
                    request_cursor_shape: true,
                    ..ControlReconfig::default()
                });
            let mut init_buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
            init_rc.encode(&mut init_buf);
            let _ = session
                .send_packet(PacketKind::ControlReconfig, 0, &init_buf)
                .await;
        }

        let mut transfer = TransferSessionState::new(download_dir.clone());

        let mut buf = vec![0u8; 65536];
        let mut last_fb = Instant::now();
        let mut last_ping = Instant::now();
        let mut last_pli: Option<Instant> = None;
        let mut last_rx_packet_at = Instant::now();
        let mut last_video_frame_at = Instant::now();
        let mut session_fps_start = Instant::now();
        let mut fps_window: VecDeque<Instant> = VecDeque::with_capacity(180);
        let mut decoded_frames: u64 = 0;
        let mut acked_frame_id = 0u32;
        let mut pending_pli = false;
        let mut last_loss_permille: u16 = 0;

        let mut connected_at = Instant::now();
        let mut upgrade_failures: u32 = 0;
        let mut last_upgrade_attempt_at: Option<Instant> = None;
        let mut upgrade_task: AbortOnDrop<Option<DirectUpgradeResult>> = AbortOnDrop::none();

        let mut final_disconnect_reason = SW_CONN_REASON_NORMAL;

        'pump: while !stop.load(Ordering::SeqCst) {
            // 1. Drain outbound command queue (coalesce high-frequency pointer/touch moves).
            let mut latest_mouse_move: Option<Vec<u8>> = None;
            let mut latest_touch_move: Option<(u8, Vec<u8>)> = None;
            let mut want_disconnect = false;
            let mut reconnect_trigger: Option<(i32, bool)> = None; // (reason, skip_first_backoff)

            while let Ok(cmd) = rx.try_recv() {
                match cmd {
                    OutboundCmd::Packet { kind, payload } => {
                        if kind == PacketKind::InputEvent && payload.first() == Some(&1) {
                            latest_mouse_move = Some(payload);
                            continue;
                        }
                        if kind == PacketKind::TouchEvent
                            && payload.len() >= 2
                            && payload[1] == TouchPhase::Move as u8
                        {
                            let pid = payload[0];
                            if let Some((prev_pid, prev_payload)) = latest_touch_move.take() {
                                if prev_pid != pid {
                                    let _ = session
                                        .send_packet(PacketKind::TouchEvent, 0, &prev_payload)
                                        .await;
                                }
                            }
                            latest_touch_move = Some((pid, payload));
                            continue;
                        }
                        if let Some(mv) = latest_mouse_move.take() {
                            let _ = session
                                .send_packet(PacketKind::InputEvent, 0, &mv)
                                .await;
                        }
                        if let Some((_, tmv)) = latest_touch_move.take() {
                            let _ = session
                                .send_packet(PacketKind::TouchEvent, 0, &tmv)
                                .await;
                        }
                        let _ = session.send_packet(kind, 0, &payload).await;
                    }
                    OutboundCmd::SendClipboardImagePng(png_bytes) => {
                        transfer.handle_send_clipboard_image(&png_bytes);
                    }
                    OutboundCmd::SendFile(path) => {
                        transfer.handle_send_file(&session, &callbacks, ud, path).await;
                    }
                    OutboundCmd::CancelFileTransfer => {
                        transfer.handle_cancel(&session, &callbacks, ud).await;
                    }
                    OutboundCmd::ReconnectNow => {
                        reconnect_trigger = Some((SW_CONN_REASON_MANUAL_RECONNECT, true));
                        break;
                    }
                    OutboundCmd::Disconnect => {
                        want_disconnect = true;
                        break;
                    }
                }
            }

            if want_disconnect || stop.load(Ordering::SeqCst) {
                transfer.cancel_and_send(&session).await;
                let _ = session.send_packet(PacketKind::Disconnect, 0, &[]).await;
                stop.store(true, Ordering::SeqCst);
                break 'pump;
            }

            if let Some(mv) = latest_mouse_move.take() {
                let _ = session.send_packet(PacketKind::InputEvent, 0, &mv).await;
            }
            if let Some((_, tmv)) = latest_touch_move.take() {
                let _ = session.send_packet(PacketKind::TouchEvent, 0, &tmv).await;
            }

            // 2. Check finished background Relay -> Direct SW5U upgrade task.
            if upgrade_task.is_finished() {
                if let Some(jh) = upgrade_task.take() {
                    match jh.await {
                        Ok(Some(upgraded)) => {
                            let new_sess = Arc::new(upgraded.session);
                            let new_route = new_sess.route_mode() as u8;
                            session = new_sess;
                            assembler = FecFrameAssembler::new(12);
                            telemetry = ReceiverTelemetry::new();
                            let seed_us = upgraded.direct_rtt_ms.max(1).saturating_mul(1000);
                            telemetry.seed_rtt_us(seed_us);
                            assembler.set_rtt_ms(upgraded.direct_rtt_ms.max(4));
                            last_rx_packet_at = Instant::now();
                            last_video_frame_at = Instant::now();
                            pending_pli = false;
                            last_pli = None;
                            upgrade_failures = 0;
                            last_upgrade_attempt_at = None;
                            connected_at = Instant::now();

                            let init_rc = saved_config
                                .read()
                                .unwrap_or_else(|e| e.into_inner())
                                .as_ref()
                                .map(SavedConnectConfig::build_initial_reconfig)
                                .unwrap_or_else(|| ControlReconfig {
                                    force_keyframe: true,
                                    request_cursor_shape: true,
                                    ..ControlReconfig::default()
                                });
                            let mut rc_buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
                            init_rc.encode(&mut rc_buf);
                            let _ = session
                                .send_packet(PacketKind::ControlReconfig, 0, &rc_buf)
                                .await;
                            let _ = session
                                .send_packet(PacketKind::Ping, 0, &now_us().to_le_bytes())
                                .await;
                            last_ping = Instant::now();

                            stats.relay_upgrade_count.fetch_add(1, Ordering::Relaxed);
                            stats
                                .route_mode
                                .store(u32::from(new_route), Ordering::Relaxed);
                            stats.rtt_us.store(seed_us, Ordering::Relaxed);

                            fire_connection_state(
                                &callbacks,
                                ud,
                                SW_CONN_CONNECTED,
                                new_route,
                                SW_CONN_REASON_RELAY_UPGRADED,
                            );
                        }
                        _ => {
                            upgrade_failures = upgrade_failures.saturating_add(1);
                            last_upgrade_attempt_at = Some(Instant::now());
                        }
                    }
                }
            }

            // 3. Maybe trigger background SW5U Relay -> Direct seamless upgrade probe.
            if reconnect_trigger.is_none()
                && upgrade_task.is_none()
                && session.route_mode() == RouteMode::PublicRelay
                && !transfer.is_file_transfer_busy()
            {
                let cfg_snap = saved_config
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if let Some(cfg) = cfg_snap {
                    let has_direct_hint = !cfg.raw_direct.is_empty() || !cfg.host_id.is_empty();
                    #[cfg(test)]
                    let initial_settle = {
                        let ov = test_overrides.upgrade_initial_delay_ms.load(Ordering::Relaxed);
                        if ov > 0 {
                            Duration::from_millis(u64::from(ov))
                        } else {
                            Duration::from_secs(30)
                        }
                    };
                    #[cfg(not(test))]
                    let initial_settle = Duration::from_secs(30);

                    #[cfg(test)]
                    let retry_backoff = {
                        let ov = test_overrides.upgrade_backoff_ms.load(Ordering::Relaxed);
                        if ov > 0 {
                            Duration::from_millis(u64::from(ov))
                        } else {
                            direct_upgrade_backoff(upgrade_failures)
                        }
                    };
                    #[cfg(not(test))]
                    let retry_backoff = direct_upgrade_backoff(upgrade_failures);

                    if cfg.enable_relay_upgrade
                        && !cfg.force_relay_only
                        && has_direct_hint
                        && connected_at.elapsed() >= initial_settle
                        && last_upgrade_attempt_at.is_none_or(|t| t.elapsed() >= retry_backoff)
                    {
                        let relay_rtt_ms = (telemetry.last_rtt_us / 1000).max(1);
                        upgrade_task.replace(tokio::spawn(async move {
                            let direct_addrs =
                                resolve_endpoints_dual_stack(&cfg.raw_direct).await;
                            probe_direct_upgrade_session(
                                &direct_addrs,
                                &cfg.host_id,
                                &cfg.secret,
                                relay_rtt_ms,
                                cfg.codec,
                                cfg.max_width,
                                cfg.max_height,
                                cfg.target_fps,
                                cfg.target_bitrate_kbps,
                                cfg.prefer_yuv444,
                            )
                            .await
                            .ok()
                            .flatten()
                        }));
                    }
                }
            }

            // 4. Normal connected tick when not entering reconnect.
            if reconnect_trigger.is_none() {
                let rtt_ms = (telemetry.last_rtt_us / 1000).max(1);
                let video_congested =
                    last_loss_permille >= 15 || rtt_ms >= 120 || pending_pli;

                // Video-stall PLI watchdog: recover frozen stream in <0.7s.
                if decoded_frames > 0
                    && last_video_frame_at.elapsed() >= Duration::from_millis(650)
                    && last_pli.is_none_or(|t| t.elapsed() >= Duration::from_millis(320))
                {
                    last_pli = Some(Instant::now());
                    let rc = ControlReconfig {
                        force_keyframe: true,
                        ..ControlReconfig::default()
                    };
                    let mut pli_buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
                    rc.encode(&mut pli_buf);
                    let _ = session
                        .send_packet(PacketKind::ControlReconfig, 0, &pli_buf)
                        .await;
                }

                // Periodic Ping (400ms) & FeedbackReport (100ms).
                if last_ping.elapsed() >= Duration::from_millis(400) {
                    last_ping = Instant::now();
                    let _ = session
                        .send_packet(PacketKind::Ping, 0, &now_us().to_le_bytes())
                        .await;
                }
                if last_fb.elapsed() >= Duration::from_millis(100) {
                    last_fb = Instant::now();
                    let report = telemetry.build_report(acked_frame_id, pending_pli);
                    last_loss_permille = report.loss_permille;
                    stats
                        .rx_bitrate_kbps
                        .store(report.rx_bitrate_kbps, Ordering::Relaxed);
                    stats.rtt_us.store(report.rtt_us, Ordering::Relaxed);
                    stats
                        .loss_permille
                        .store(u32::from(report.loss_permille), Ordering::Relaxed);
                    pending_pli = false;
                    let mut fb_buf = Vec::new();
                    report.encode(&mut fb_buf);
                    let _ = session
                        .send_packet(PacketKind::FeedbackReport, 0, &fb_buf)
                        .await;
                }

                transfer
                    .tick_outbound_and_idle(&session, &callbacks, ud, rtt_ms, video_congested)
                    .await;

                // Receive incoming encrypted packets (racing with stop_notify for instant shutdown).
                let prev_drops = assembler.dropped_frames;
                let mut ready_batch: Vec<ReassembledFrame> = Vec::new();
                let mut recv_fatal_err = false;
                let mut remote_disconnect = false;

                let first_pkt = tokio::select! {
                    biased;
                    _ = stop_notify.notified() => {
                        None
                    }
                    res = tokio::time::timeout(Duration::from_millis(6), session.recv_packet(&mut buf)) => {
                        match res {
                            Ok(Ok(pkt)) => Some(pkt),
                            Ok(Err(_)) => {
                                recv_fatal_err = true;
                                None
                            }
                            Err(_) => None,
                        }
                    }
                };

                if stop.load(Ordering::SeqCst) {
                    transfer.cancel_and_send(&session).await;
                    let _ = session.send_packet(PacketKind::Disconnect, 0, &[]).await;
                    break 'pump;
                }

                let mut next_pkt = first_pkt;
                let mut drained = 0usize;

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
                                let pcm_opt = match apkt.codec {
                                    AudioCodec::ImaAdpcm => decode_ima_adpcm(
                                        &apkt.payload,
                                        apkt.channels,
                                        apkt.samples_per_channel,
                                    )
                                    .ok(),
                                    AudioCodec::Pcm16 => Some(
                                        apkt.payload
                                            .chunks_exact(2)
                                            .map(|c| i16::from_le_bytes([c[0], c[1]]))
                                            .collect(),
                                    ),
                                    AudioCodec::Opus => None,
                                };
                                if let Some(pcm) = pcm_opt {
                                    stats.audio_frames.fetch_add(1, Ordering::Relaxed);
                                    if !stop.load(Ordering::SeqCst) {
                                        if let Some(cb) = callbacks.on_audio_pcm {
                                            let _guard = CallbackGuard::enter();
                                            unsafe {
                                                cb(
                                                    ud.ptr(),
                                                    apkt.sample_rate,
                                                    apkt.channels,
                                                    apkt.samples_per_channel,
                                                    pcm.as_ptr(),
                                                    pcm.len(),
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        PacketKind::CursorShape => {
                            if let Ok(shape) = CursorShape::decode(&body) {
                                if !stop.load(Ordering::SeqCst) {
                                    if let Some(cb) = callbacks.on_cursor_shape {
                                        let _guard = CallbackGuard::enter();
                                        unsafe {
                                            cb(
                                                ud.ptr(),
                                                shape.shape_id,
                                                shape.width,
                                                shape.height,
                                                shape.hotspot_x,
                                                shape.hotspot_y,
                                                shape.bgra.as_ptr(),
                                                shape.bgra.len(),
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        PacketKind::CursorState => {
                            if let Ok(cs) = CursorState::decode(&body) {
                                if !stop.load(Ordering::SeqCst) {
                                    if let Some(cb) = callbacks.on_cursor_state {
                                        let _guard = CallbackGuard::enter();
                                        unsafe {
                                            cb(ud.ptr(), cs.shape_id, cs.x, cs.y, cs.visible);
                                        }
                                    }
                                }
                            }
                        }
                        PacketKind::ClipboardText => {
                            if let Ok(cp) = ClipboardTextPacket::decode(&body) {
                                if !stop.load(Ordering::SeqCst) {
                                    if let Some(cb) = callbacks.on_clipboard {
                                        let b = cp.text.as_bytes();
                                        let _guard = CallbackGuard::enter();
                                        unsafe {
                                            cb(ud.ptr(), b.as_ptr(), b.len());
                                        }
                                    }
                                }
                            }
                        }
                        PacketKind::ClipboardImage => {
                            transfer.handle_inbound_clipboard_image(&body, &callbacks, ud, &stop);
                        }
                        PacketKind::FileTransfer => {
                            let ft_rtt_ms = (telemetry.last_rtt_us / 1000).max(1);
                            transfer
                                .handle_inbound_file_transfer(
                                    &body, &session, &callbacks, ud, &stop, ft_rtt_ms,
                                )
                                .await;
                        }
                        PacketKind::Pong => {
                            if body.len() >= 8 {
                                let sent = u64::from_le_bytes(body[0..8].try_into().unwrap());
                                let rtt = now_us().saturating_sub(sent);
                                if rtt < 5_000_000 {
                                    telemetry.update_rtt_ewma(rtt as u32);
                                    stats.rtt_us.store(telemetry.last_rtt_us, Ordering::Relaxed);
                                    assembler.set_rtt_ms((telemetry.last_rtt_us / 1000).max(4));
                                }
                            }
                        }
                        PacketKind::Disconnect => {
                            remote_disconnect = true;
                            break;
                        }
                        _ => {}
                    }
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    if drained < 128 {
                        drained += 1;
                        next_pkt = session.try_recv_packet(&mut buf);
                    } else {
                        next_pkt = None;
                    }
                }

                let now_tick = Instant::now();
                for nack in assembler.poll_nacks(now_tick) {
                    let mut nbuf = Vec::with_capacity(6 + nack.missing_shards.len() * 2);
                    nack.encode(&mut nbuf);
                    let _ = session.send_packet(PacketKind::Nack, 0, &nbuf).await;
                }
                ready_batch.extend(assembler.drain_ready(now_tick));

                let batch_has_kf = ready_batch
                    .iter()
                    .any(|f| (f.frame_flags & frame_flags::KEYFRAME) != 0);
                if assembler.dropped_frames > prev_drops && !batch_has_kf {
                    pending_pli = true;
                    if last_pli.is_none_or(|t| t.elapsed() >= Duration::from_millis(200)) {
                        last_pli = Some(Instant::now());
                        let rc = ControlReconfig {
                            force_keyframe: true,
                            ..ControlReconfig::default()
                        };
                        let mut pli_buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
                        rc.encode(&mut pli_buf);
                        let _ = session
                            .send_packet(PacketKind::ControlReconfig, 0, &pli_buf)
                            .await;
                    }
                }

                for frame in ready_batch {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    acked_frame_id = frame.frame_id;
                    decoded_frames += 1;
                    let frame_now = Instant::now();
                    last_video_frame_at = frame_now;
                    fps_window.push_back(frame_now);
                    while fps_window
                        .front()
                        .is_some_and(|t| frame_now.saturating_duration_since(*t) > Duration::from_secs(1))
                    {
                        fps_window.pop_front();
                    }
                    let fps_x10 = compute_fps_x10(fps_window.len(), session_fps_start.elapsed());
                    stats.actual_fps_x10.store(fps_x10, Ordering::Relaxed);

                    stats.video_frames.fetch_add(1, Ordering::Relaxed);
                    stats.width.store(u32::from(frame.width), Ordering::Relaxed);
                    stats
                        .height
                        .store(u32::from(frame.height), Ordering::Relaxed);
                    stats
                        .codec
                        .store(u32::from(frame.codec as u8), Ordering::Relaxed);
                    stats
                        .is_yuv444
                        .store((frame.frame_flags & frame_flags::YUV444) != 0, Ordering::Relaxed);
                    stats.privacy_curtain_active.store(
                        (frame.frame_flags & frame_flags::PRIVACY_CURTAIN_ACTIVE) != 0,
                        Ordering::Relaxed,
                    );
                    let backend = if (frame.frame_flags & frame_flags::CAPTURE_GDI_FALLBACK) != 0 {
                        SW_CAPTURE_BACKEND_GDI
                    } else if (frame.frame_flags & frame_flags::CAPTURE_WGC_GPU) != 0 {
                        SW_CAPTURE_BACKEND_WGC
                    } else {
                        SW_CAPTURE_BACKEND_DXGI
                    };
                    stats
                        .capture_backend
                        .store(u32::from(backend), Ordering::Relaxed);
                    stats
                        .fec_recovered_shards
                        .store(assembler.total_recovered_shards, Ordering::Relaxed);
                    stats
                        .nack_recovered_frames
                        .store(assembler.nack_recovered_frames, Ordering::Relaxed);
                    stats
                        .dropped_frames
                        .store(assembler.dropped_frames, Ordering::Relaxed);

                    if let Some(cb) = callbacks.on_video_frame {
                        let _guard = CallbackGuard::enter();
                        unsafe {
                            cb(
                                ud.ptr(),
                                frame.frame_id,
                                frame.codec as u8,
                                frame.frame_flags,
                                frame.width,
                                frame.height,
                                frame.capture_ts_us,
                                frame.bytes.as_ptr(),
                                frame.bytes.len(),
                            );
                        }
                    }
                }

                // Zero out actual_fps_x10 when no video frame arrived for >= 1500ms.
                if decoded_frames > 0
                    && last_video_frame_at.elapsed() >= Duration::from_millis(1500)
                {
                    fps_window.clear();
                    stats.actual_fps_x10.store(0, Ordering::Relaxed);
                }

                if stop.load(Ordering::SeqCst) {
                    transfer.cancel_and_send(&session).await;
                    let _ = session.send_packet(PacketKind::Disconnect, 0, &[]).await;
                    break 'pump;
                }

                // Passive stall / remote disconnect / fatal I/O error check.
                let auto_reconnect_enabled = saved_config
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                    .is_some_and(|c| c.enable_auto_reconnect);

                #[cfg(test)]
                let stall_timeout = {
                    let ov = test_overrides.stall_timeout_ms.load(Ordering::Relaxed);
                    if ov > 0 {
                        Duration::from_millis(u64::from(ov))
                    } else {
                        rtt_scaled_net_stall_timeout((telemetry.last_rtt_us / 1000).max(1))
                    }
                };
                #[cfg(not(test))]
                let stall_timeout =
                    rtt_scaled_net_stall_timeout((telemetry.last_rtt_us / 1000).max(1));

                if remote_disconnect {
                    if auto_reconnect_enabled {
                        reconnect_trigger = Some((SW_CONN_REASON_NORMAL, false));
                    } else {
                        final_disconnect_reason = SW_CONN_REASON_NORMAL;
                        break 'pump;
                    }
                } else if recv_fatal_err {
                    if auto_reconnect_enabled {
                        reconnect_trigger = Some((SW_CONN_REASON_STALL_TIMEOUT, false));
                    } else {
                        final_disconnect_reason = SW_CONN_REASON_STALL_TIMEOUT;
                        break 'pump;
                    }
                } else if auto_reconnect_enabled && last_rx_packet_at.elapsed() >= stall_timeout {
                    reconnect_trigger = Some((SW_CONN_REASON_STALL_TIMEOUT, false));
                }
            }

            // 5. Auto-reconnect / manual-reconnect state machine.
            if let Some((reason, skip_first_backoff)) = reconnect_trigger {
                upgrade_task.abort_now().await;

                // Immediately cancel and clean up any in-flight file transfer belonging to the
                // dead session (close OS handles and delete `.swpart`/`.swzip.tmp` immediately,
                // never waiting 30s for idle timeout and never blocking subsequent SW5U upgrades).
                transfer
                    .cancel_and_cleanup_for_reset(&session, &callbacks, ud, &stop)
                    .await;

                if stop.load(Ordering::SeqCst) {
                    final_disconnect_reason = SW_CONN_REASON_NORMAL;
                    break 'pump;
                }

                let prev_route = session.route_mode() as u8;
                let demoted_relay = if session.route_mode() == RouteMode::PublicRelay {
                    session.active_relay_addr()
                } else {
                    None
                };
                // Best-effort notify peer to free previous slot immediately; pause Ping/Feedback.
                let _ = tokio::time::timeout(
                    Duration::from_millis(40),
                    session.send_packet(PacketKind::Disconnect, 0, &[]),
                )
                .await;

                stats.connected.store(false, Ordering::SeqCst);
                stats
                    .connection_state
                    .store(u32::from(SW_CONN_RECONNECTING), Ordering::SeqCst);
                fire_connection_state(&callbacks, ud, SW_CONN_RECONNECTING, prev_route, reason);

                let mut attempt: u32 = 0;
                loop {
                    if stop.load(Ordering::SeqCst) {
                        final_disconnect_reason = SW_CONN_REASON_NORMAL;
                        break 'pump;
                    }

                    let need_sleep = attempt > 0 || !skip_first_backoff;
                    if need_sleep {
                        let backoff_idx = if skip_first_backoff {
                            attempt.saturating_sub(1)
                        } else {
                            attempt
                        };
                        let wait_dur = reconnect_backoff(backoff_idx);
                        let sleep_fut = tokio::time::sleep(wait_dur);
                        tokio::pin!(sleep_fut);
                        let mut abort_pump = false;
                        loop {
                            tokio::select! {
                                biased;
                                _ = stop_notify.notified() => {
                                    abort_pump = true;
                                    break;
                                }
                                cmd = rx.recv() => {
                                    match cmd {
                                        Some(OutboundCmd::Disconnect) | None => {
                                            stop.store(true, Ordering::SeqCst);
                                            abort_pump = true;
                                            break;
                                        }
                                        Some(OutboundCmd::ReconnectNow) => {
                                            // Break backoff wait early for immediate manual retry.
                                            break;
                                        }
                                        Some(OutboundCmd::CancelFileTransfer) => {
                                            transfer.cancel_quiet();
                                        }
                                        _ => {}
                                    }
                                }
                                _ = &mut sleep_fut => {
                                    break;
                                }
                            }
                        }
                        if abort_pump || stop.load(Ordering::SeqCst) {
                            final_disconnect_reason = SW_CONN_REASON_NORMAL;
                            break 'pump;
                        }
                    }

                    let Some(cfg_snap) = saved_config
                        .read()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone()
                    else {
                        final_disconnect_reason = SW_CONN_REASON_HANDSHAKE_FAILED;
                        break 'pump;
                    };

                    stats.reconnect_attempts.fetch_add(1, Ordering::Relaxed);
                    let connect_fut = connect_from_saved_config(&cfg_snap, demoted_relay);
                    tokio::pin!(connect_fut);

                    let outcome = loop {
                        tokio::select! {
                            biased;
                            _ = stop_notify.notified() => {
                                break None;
                            }
                            cmd = rx.recv() => {
                                match cmd {
                                    Some(OutboundCmd::Disconnect) | None => {
                                        stop.store(true, Ordering::SeqCst);
                                        break None;
                                    }
                                    Some(OutboundCmd::CancelFileTransfer) => {
                                        transfer.cancel_quiet();
                                    }
                                    _ => {}
                                }
                            }
                            res = &mut connect_fut => {
                                break Some(res);
                            }
                        }
                    };

                    match outcome {
                        None => {
                            final_disconnect_reason = SW_CONN_REASON_NORMAL;
                            break 'pump;
                        }
                        Some(Ok(new_sess)) => {
                            session = Arc::new(new_sess);
                            assembler = FecFrameAssembler::new(12);
                            telemetry = ReceiverTelemetry::new();
                            let init_rtt_us = session.initial_rtt_us().clamp(4_000, 1_500_000);
                            telemetry.seed_rtt_us(init_rtt_us);
                            assembler.set_rtt_ms((init_rtt_us / 1000).max(4));
                            transfer.reset_clipboard_assembler();
                            fps_window.clear();
                            session_fps_start = Instant::now();
                            last_rx_packet_at = Instant::now();
                            last_video_frame_at = Instant::now();
                            connected_at = Instant::now();
                            last_upgrade_attempt_at = None;
                            upgrade_failures = 0;
                            decoded_frames = 0;
                            acked_frame_id = 0;
                            pending_pli = false;
                            last_pli = None;

                            stats.apply_reconnected_session(&session);

                            let init_rc = saved_config
                                .read()
                                .unwrap_or_else(|e| e.into_inner())
                                .as_ref()
                                .map(SavedConnectConfig::build_initial_reconfig)
                                .unwrap_or_else(|| ControlReconfig {
                                    force_keyframe: true,
                                    request_cursor_shape: true,
                                    ..ControlReconfig::default()
                                });
                            let mut rc_buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
                            init_rc.encode(&mut rc_buf);
                            let _ = session
                                .send_packet(PacketKind::ControlReconfig, 0, &rc_buf)
                                .await;
                            let _ = session
                                .send_packet(PacketKind::Ping, 0, &now_us().to_le_bytes())
                                .await;
                            last_ping = Instant::now();
                            last_fb = Instant::now();

                            fire_connection_state(
                                &callbacks,
                                ud,
                                SW_CONN_CONNECTED,
                                session.route_mode() as u8,
                                SW_CONN_REASON_NORMAL,
                            );
                            break;
                        }
                        Some(Err(_)) => {
                            attempt = attempt.saturating_add(1);
                            if !cfg_snap.enable_auto_reconnect {
                                final_disconnect_reason = SW_CONN_REASON_HANDSHAKE_FAILED;
                                break 'pump;
                            }
                        }
                    }
                }
            }
        }

        // Clean exit path: abort any in-flight upgrade task, close file handles & clean .swpart/.swzip.tmp.
        upgrade_task.abort_now().await;
        transfer.cancel_quiet();
        drop(transfer);

        let last_route = stats.route_mode.load(Ordering::Relaxed) as u8;
        stats.connected.store(false, Ordering::SeqCst);
        stats
            .connection_state
            .store(u32::from(SW_CONN_DISCONNECTED), Ordering::SeqCst);
        fire_connection_state(
            &callbacks,
            ud,
            SW_CONN_DISCONNECTED,
            last_route,
            final_disconnect_reason,
        );
            });
            lc.pump_task = Some(jh);
            false
        }
    };

    if cancelled_before_spawn {
        if let Some(sess) = session_opt.take() {
            client.runtime().block_on(async {
                let _ = tokio::time::timeout(
                    Duration::from_millis(20),
                    sess.send_packet(PacketKind::Disconnect, 0, &[]),
                )
                .await;
            });
        }
        fire_connection_state(
            &callbacks,
            ud,
            SW_CONN_DISCONNECTED,
            initial_route,
            SW_CONN_REASON_NORMAL,
        );
    }

    true
}

#[inline]
pub(crate) fn compute_fps_x10(window_frames: usize, elapsed_since_start: Duration) -> u32 {
    if window_frames == 0 {
        return 0;
    }
    let elapsed_ms = elapsed_since_start.as_millis() as u64;
    let val = if elapsed_ms < 1000 {
        let denom = elapsed_ms.max(250);
        ((window_frames as u64).saturating_mul(10_000) / denom).max(1)
    } else {
        (window_frames as u64).saturating_mul(10)
    };
    val.min(u64::from(u16::MAX)) as u32
}

