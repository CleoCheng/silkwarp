//! Universal Cross-Platform C-ABI Engine (`sw-ffi`) for SilkWarp v5.
#![allow(
    unknown_lints,
    clippy::chunks_exact_to_as_chunks,
    clippy::missing_safety_doc,
    clippy::single_match,
    clippy::collapsible_match
)]
//!
//! Powers native clients across:
//! - **macOS** (Swift -> `libsw_ffi.a` -> VideoToolbox + Metal + `NSCursor` + `AVAudioEngine`)
//! - **Android** (Kotlin/JNI -> `libsw_ffi.so` -> `MediaCodec` Surface + `AudioTrack` + Multi-Touch)
//! - **HarmonyOS NEXT** (ArkTS/C++ NAPI -> `libsw_ffi.so` -> `OH_VideoDecoder` + `XComponent` + `OHAudioRenderer`)
//! - **Windows** (`sw_ffi.dll` / embedded)

use std::ffi::{c_char, c_void, CStr};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use sw_proto::{
    audio::{decode_ima_adpcm, AudioCodec, AudioFramePacket},
    cursor::{CursorShape, CursorState},
    fec::{FecFrameAssembler, ReassembledFrame},
    frame_flags, ClipboardTextPacket, ControlReconfig, InputEvent, PacketKind, RemoteSystemAction,
    TouchEvent, TouchPhase, VideoCodec, VideoShardHeader,
};
use sw_transport::{
    connect_client, connect_client_smart, now_us, EncryptedUdpSession, ReceiverTelemetry,
};
use tokio::net::lookup_host;
use tokio::runtime::Runtime;
use tokio::sync::mpsc;

pub type SwOnVideoFrameFn = Option<
    unsafe extern "C" fn(
        user_data: *mut c_void,
        frame_id: u32,
        codec: u8,
        flags: u16,
        width: u16,
        height: u16,
        capture_ts_us: u64,
        data: *const u8,
        len: usize,
    ),
>;

pub type SwOnAudioPcmFn = Option<
    unsafe extern "C" fn(
        user_data: *mut c_void,
        sample_rate: u32,
        channels: u8,
        samples_per_channel: u16,
        pcm_interleaved: *const i16,
        sample_count: usize,
    ),
>;

pub type SwOnCursorShapeFn = Option<
    unsafe extern "C" fn(
        user_data: *mut c_void,
        shape_id: u64,
        width: u16,
        height: u16,
        hotspot_x: u16,
        hotspot_y: u16,
        bgra: *const u8,
        bgra_len: usize,
    ),
>;

pub type SwOnCursorStateFn = Option<
    unsafe extern "C" fn(user_data: *mut c_void, shape_id: u64, x: i16, y: i16, visible: bool),
>;

pub type SwOnClipboardFn =
    Option<unsafe extern "C" fn(user_data: *mut c_void, utf8: *const u8, len: usize)>;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SwClientCallbacks {
    pub on_video_frame: SwOnVideoFrameFn,
    pub on_audio_pcm: SwOnAudioPcmFn,
    pub on_cursor_shape: SwOnCursorShapeFn,
    pub on_cursor_state: SwOnCursorStateFn,
    pub on_clipboard: SwOnClipboardFn,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct SwClientStats {
    pub rtt_us: u32,
    pub rx_bitrate_kbps: u32,
    pub video_frames: u64,
    pub audio_frames: u64,
    pub fec_recovered_shards: u64,
    pub dropped_frames: u64,
    pub width: u16,
    pub height: u16,
    pub codec: u8,
    pub connected: u8,
    pub route_mode: u8,
}

enum OutboundCmd {
    Packet { kind: PacketKind, payload: Vec<u8> },
    Disconnect,
}

#[derive(Default)]
struct AtomicStats {
    rtt_us: AtomicU32,
    rx_bitrate_kbps: AtomicU32,
    video_frames: AtomicU64,
    audio_frames: AtomicU64,
    fec_recovered_shards: AtomicU64,
    dropped_frames: AtomicU64,
    width: AtomicU32,
    height: AtomicU32,
    codec: AtomicU32,
    connected: AtomicBool,
    route_mode: AtomicU32,
}

pub struct SwClientHandle {
    rt: Runtime,
    cmd_tx: Option<mpsc::UnboundedSender<OutboundCmd>>,
    stop_flag: Arc<AtomicBool>,
    stats: Arc<AtomicStats>,
    clip_seq: AtomicU32,
}

#[derive(Clone, Copy)]
struct SendUserData(usize);
impl SendUserData {
    #[inline]
    fn from_ptr(p: *mut c_void) -> Self {
        Self(p as usize)
    }
    #[inline]
    fn ptr(self) -> *mut c_void {
        self.0 as *mut c_void
    }
}

#[no_mangle]
pub extern "C" fn sw_client_create() -> *mut SwClientHandle {
    let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    else {
        return std::ptr::null_mut();
    };
    Box::into_raw(Box::new(SwClientHandle {
        rt,
        cmd_tx: None,
        stop_flag: Arc::new(AtomicBool::new(false)),
        stats: Arc::new(AtomicStats::default()),
        clip_seq: AtomicU32::new(1),
    }))
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_destroy(handle: *mut SwClientHandle) {
    if handle.is_null() {
        return;
    }
    sw_client_disconnect(handle);
    drop(Box::from_raw(handle));
}

fn start_session_pump(
    client: &mut SwClientHandle,
    session: Arc<EncryptedUdpSession>,
    callbacks: SwClientCallbacks,
    user_data: *mut c_void,
) {
    let neg = session.negotiated.clone();
    client.stop_flag = Arc::new(AtomicBool::new(false));
    client.stats.width.store(u32::from(neg.max_width), Ordering::Relaxed);
    client.stats.height.store(u32::from(neg.max_height), Ordering::Relaxed);
    client.stats.codec.store(u32::from(neg.preferred_codec as u8), Ordering::Relaxed);
    client.stats.route_mode.store(u32::from(session.route_mode() as u8), Ordering::Relaxed);
    client.stats.connected.store(true, Ordering::Relaxed);

    let (tx, mut rx) = mpsc::unbounded_channel::<OutboundCmd>();
    client.cmd_tx = Some(tx);

    let stop = client.stop_flag.clone();
    let stats = client.stats.clone();
    let ud = SendUserData::from_ptr(user_data);

    client.rt.spawn(async move {
        // Request an immediate IDR + active cursor bitmap upon connection (mirrors sw-client).
        {
            let init_rc = ControlReconfig {
                target_bitrate_kbps: 0,
                target_fps: 0,
                force_keyframe: true,
                request_cursor_shape: true,
                monitor_index: 0xFF,
                host_mute_mode: 0,
            };
            let mut init_buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
            init_rc.encode(&mut init_buf);
            let _ = session
                .send_packet(PacketKind::ControlReconfig, 0, &init_buf)
                .await;
        }

        let mut assembler = FecFrameAssembler::new(12);
        let mut telemetry = ReceiverTelemetry::new();
        let init_rtt_us = session.initial_rtt_us().clamp(4_000, 1_500_000);
        telemetry.seed_rtt_us(init_rtt_us);
        assembler.set_rtt_ms((init_rtt_us / 1000).max(4));
        let mut buf = vec![0u8; 65536];
        let mut last_fb = Instant::now();
        let mut last_ping = Instant::now();
        let mut last_pli: Option<Instant> = None;
        let mut last_video_frame_at = Instant::now();
        let mut decoded_frames: u64 = 0;
        let mut acked_frame_id = 0u32;
        let mut pending_pli = false;

        while !stop.load(Ordering::Relaxed) {
            // Coalesce high-frequency pointer/touch moves while flushing immediately before clicks/keys!
            let mut latest_mouse_move: Option<Vec<u8>> = None;
            let mut latest_touch_move: Option<(u8, Vec<u8>)> = None;
            let mut want_disconnect = false;
            while let Ok(cmd) = rx.try_recv() {
                match cmd {
                    OutboundCmd::Packet { kind, payload } => {
                        if kind == PacketKind::InputEvent && payload.first() == Some(&1) {
                            latest_mouse_move = Some(payload);
                            continue;
                        }
                        if kind == PacketKind::TouchEvent && payload.len() >= 2 && payload[1] == TouchPhase::Move as u8 {
                            let pid = payload[0];
                            if let Some((prev_pid, prev_payload)) = latest_touch_move.take() {
                                if prev_pid != pid {
                                    let _ = session.send_packet(PacketKind::TouchEvent, 0, &prev_payload).await;
                                }
                            }
                            latest_touch_move = Some((pid, payload));
                            continue;
                        }
                        if let Some(mv) = latest_mouse_move.take() {
                            let _ = session.send_packet(PacketKind::InputEvent, 0, &mv).await;
                        }
                        if let Some((_, tmv)) = latest_touch_move.take() {
                            let _ = session.send_packet(PacketKind::TouchEvent, 0, &tmv).await;
                        }
                        let _ = session.send_packet(kind, 0, &payload).await;
                    }
                    OutboundCmd::Disconnect => {
                        want_disconnect = true;
                        break;
                    }
                }
            }
            if want_disconnect {
                let _ = session.send_packet(PacketKind::Disconnect, 0, &[]).await;
                stop.store(true, Ordering::Relaxed);
                break;
            }
            if let Some(mv) = latest_mouse_move.take() {
                let _ = session.send_packet(PacketKind::InputEvent, 0, &mv).await;
            }
            if let Some((_, tmv)) = latest_touch_move.take() {
                let _ = session.send_packet(PacketKind::TouchEvent, 0, &tmv).await;
            }
            if stop.load(Ordering::Relaxed) {
                break;
            }

            // Video-stall watchdog for mobile & macOS clients: recover frozen stream in <0.7s!
            if decoded_frames > 0
                && last_video_frame_at.elapsed() >= Duration::from_millis(650)
                && last_pli.is_none_or(|t| t.elapsed() >= Duration::from_millis(320))
            {
                last_pli = Some(Instant::now());
                let rc = ControlReconfig {
                    target_bitrate_kbps: 0,
                    target_fps: 0,
                    force_keyframe: true,
                    request_cursor_shape: false,
                    monitor_index: 0xFF,
                    host_mute_mode: 0,
                };
                let mut pli_buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
                rc.encode(&mut pli_buf);
                let _ = session.send_packet(PacketKind::ControlReconfig, 0, &pli_buf).await;
            }

            if last_ping.elapsed() >= Duration::from_millis(400) {
                last_ping = Instant::now();
                let _ = session.send_packet(PacketKind::Ping, 0, &now_us().to_le_bytes()).await;
            }
            if last_fb.elapsed() >= Duration::from_millis(100) {
                last_fb = Instant::now();
                let report = telemetry.build_report(acked_frame_id, pending_pli);
                stats.rx_bitrate_kbps.store(report.rx_bitrate_kbps, Ordering::Relaxed);
                stats.rtt_us.store(report.rtt_us, Ordering::Relaxed);
                pending_pli = false;
                let mut fb_buf = Vec::new();
                report.encode(&mut fb_buf);
                let _ = session.send_packet(PacketKind::FeedbackReport, 0, &fb_buf).await;
            }

            let prev_drops = assembler.dropped_frames;
            let mut ready_batch: Vec<ReassembledFrame> = Vec::new();
            let first_pkt =
                match tokio::time::timeout(Duration::from_millis(6), session.recv_packet(&mut buf)).await {
                    Ok(Ok(pkt)) => Some(pkt),
                    _ => None,
                };
            let mut next_pkt = first_pkt;
            let mut drained = 0usize;

            while let Some((hdr, body)) = next_pkt {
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
                                if let Some(cb) = callbacks.on_audio_pcm {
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
                    PacketKind::CursorShape => {
                        if let Ok(shape) = CursorShape::decode(&body) {
                            if let Some(cb) = callbacks.on_cursor_shape {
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
                    PacketKind::CursorState => {
                        if let Ok(cs) = CursorState::decode(&body) {
                            if let Some(cb) = callbacks.on_cursor_state {
                                unsafe {
                                    cb(ud.ptr(), cs.shape_id, cs.x, cs.y, cs.visible);
                                }
                            }
                        }
                    }
                    PacketKind::ClipboardText => {
                        if let Ok(cp) = ClipboardTextPacket::decode(&body) {
                            if let Some(cb) = callbacks.on_clipboard {
                                let b = cp.text.as_bytes();
                                unsafe {
                                    cb(ud.ptr(), b.as_ptr(), b.len());
                                }
                            }
                        }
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
                    _ => {}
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
                        target_bitrate_kbps: 0,
                        target_fps: 0,
                        force_keyframe: true,
                        request_cursor_shape: false,
                        monitor_index: 0xFF,
                        host_mute_mode: 0,
                    };
                    let mut pli_buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
                    rc.encode(&mut pli_buf);
                    let _ = session.send_packet(PacketKind::ControlReconfig, 0, &pli_buf).await;
                }
            }

            for frame in ready_batch {
                acked_frame_id = frame.frame_id;
                decoded_frames += 1;
                last_video_frame_at = Instant::now();
                stats.video_frames.fetch_add(1, Ordering::Relaxed);
                stats.fec_recovered_shards.store(assembler.total_recovered_shards, Ordering::Relaxed);
                stats.dropped_frames.store(assembler.dropped_frames, Ordering::Relaxed);
                if let Some(cb) = callbacks.on_video_frame {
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
        }
        stats.connected.store(false, Ordering::Relaxed);
    });
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_connect(
    handle: *mut SwClientHandle,
    host_ip_utf8: *const c_char,
    port: u16,
    preferred_codec: u8,
    max_width: u16,
    max_height: u16,
    target_fps: u16,
    target_bitrate_kbps: u32,
    callbacks: SwClientCallbacks,
    user_data: *mut c_void,
) -> i32 {
    if handle.is_null() || host_ip_utf8.is_null() {
        return -1;
    }
    let client = &mut *handle;
    sw_client_disconnect(handle);

    let Ok(host_str) = CStr::from_ptr(host_ip_utf8).to_str() else {
        return -2;
    };
    let Ok(ip) = host_str.parse::<IpAddr>() else {
        return -3;
    };
    let addr = SocketAddr::new(ip, port);
    let codec = VideoCodec::from_u8(preferred_codec).unwrap_or(VideoCodec::Hevc);

    let session = match client.rt.block_on(connect_client(
        addr,
        codec,
        max_width.max(640),
        max_height.max(360),
        target_fps.clamp(30, 144),
        target_bitrate_kbps.clamp(2_500, 80_000),
        Duration::from_secs(4),
    )) {
        Ok(s) => Arc::new(s),
        Err(_) => return -4,
    };

    start_session_pump(client, session, callbacks, user_data);
    0
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_connect_public(
    handle: *mut SwClientHandle,
    direct_host_utf8: *const c_char,
    direct_port: u16,
    relay_csv_utf8: *const c_char,
    host_id_utf8: *const c_char,
    secret_utf8: *const c_char,
    force_relay_only: bool,
    preferred_codec: u8,
    max_width: u16,
    max_height: u16,
    target_fps: u16,
    target_bitrate_kbps: u32,
    callbacks: SwClientCallbacks,
    user_data: *mut c_void,
) -> i32 {
    if handle.is_null() {
        return -1;
    }
    let client = &mut *handle;
    sw_client_disconnect(handle);

    let direct_host = if direct_host_utf8.is_null() {
        ""
    } else {
        CStr::from_ptr(direct_host_utf8).to_str().unwrap_or("")
    };
    let relay_csv = if relay_csv_utf8.is_null() {
        ""
    } else {
        CStr::from_ptr(relay_csv_utf8).to_str().unwrap_or("")
    };
    let host_id = if host_id_utf8.is_null() {
        ""
    } else {
        CStr::from_ptr(host_id_utf8).to_str().unwrap_or("")
    };
    let secret = if secret_utf8.is_null() {
        ""
    } else {
        CStr::from_ptr(secret_utf8).to_str().unwrap_or("")
    };
    let codec = VideoCodec::from_u8(preferred_codec).unwrap_or(VideoCodec::Hevc);

    let session = match client.rt.block_on(async {
        let mut direct_addrs: Vec<SocketAddr> = Vec::new();
        let d_trimmed = direct_host.trim();
        if !d_trimmed.is_empty() && direct_port > 0 {
            let target = format!("{d_trimmed}:{direct_port}");
            if let Ok(mut iter) = lookup_host(&target).await {
                if let Some(a) = iter.find(|x| x.is_ipv4()) {
                    direct_addrs.push(a);
                }
            };
        }
        let mut relay_addrs: Vec<SocketAddr> = Vec::new();
        for item in relay_csv.split(',') {
            let t = item.trim();
            if t.is_empty() {
                continue;
            }
            if let Ok(mut iter) = lookup_host(t).await {
                if let Some(a) = iter.find(|x| x.is_ipv4()) {
                    relay_addrs.push(a);
                }
            }
        }
        connect_client_smart(
            &direct_addrs,
            &relay_addrs,
            host_id,
            secret,
            force_relay_only,
            codec,
            max_width.max(640),
            max_height.max(360),
            target_fps.clamp(30, 144),
            target_bitrate_kbps.clamp(2_500, 80_000),
            Duration::from_secs(6),
        )
        .await
    }) {
        Ok(s) => Arc::new(s),
        Err(_) => return -4,
    };

    start_session_pump(client, session, callbacks, user_data);
    0
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_disconnect(handle: *mut SwClientHandle) {
    if handle.is_null() {
        return;
    }
    let client = &mut *handle;
    if let Some(tx) = client.cmd_tx.take() {
        // Let the pump task transmit PacketKind::Disconnect before exiting so the host frees the session in <50ms!
        let _ = tx.send(OutboundCmd::Disconnect);
        std::thread::sleep(Duration::from_millis(15));
    }
    client.stop_flag.store(true, Ordering::Relaxed);
    client.stats.connected.store(false, Ordering::Relaxed);
}

fn send_cmd(handle: *mut SwClientHandle, kind: PacketKind, payload: Vec<u8>) -> i32 {
    if handle.is_null() {
        return -1;
    }
    let client = unsafe { &*handle };
    let Some(tx) = &client.cmd_tx else {
        return -2;
    };
    if tx.send(OutboundCmd::Packet { kind, payload }).is_ok() {
        0
    } else {
        -3
    }
}

#[no_mangle]
pub extern "C" fn sw_client_send_mouse_abs(handle: *mut SwClientHandle, norm_x: u16, norm_y: u16) -> i32 {
    let mut buf = Vec::with_capacity(8);
    InputEvent::MouseMoveAbs { x: norm_x, y: norm_y }.encode(&mut buf);
    send_cmd(handle, PacketKind::InputEvent, buf)
}

#[no_mangle]
pub extern "C" fn sw_client_send_mouse_rel(handle: *mut SwClientHandle, dx: i16, dy: i16) -> i32 {
    let mut buf = Vec::with_capacity(8);
    InputEvent::MouseMoveRel { dx, dy }.encode(&mut buf);
    send_cmd(handle, PacketKind::InputEvent, buf)
}

#[no_mangle]
pub extern "C" fn sw_client_send_mouse_button(handle: *mut SwClientHandle, button: u8, down: bool) -> i32 {
    let mut buf = Vec::with_capacity(4);
    InputEvent::MouseButton { button, down }.encode(&mut buf);
    send_cmd(handle, PacketKind::InputEvent, buf)
}

#[no_mangle]
pub extern "C" fn sw_client_send_mouse_wheel(handle: *mut SwClientHandle, dx: i16, dy: i16) -> i32 {
    let mut buf = Vec::with_capacity(8);
    InputEvent::MouseWheel { dx, dy }.encode(&mut buf);
    send_cmd(handle, PacketKind::InputEvent, buf)
}

#[no_mangle]
pub extern "C" fn sw_client_send_key(
    handle: *mut SwClientHandle,
    scancode: u16,
    extended: bool,
    down: bool,
) -> i32 {
    let mut buf = Vec::with_capacity(8);
    InputEvent::Key {
        scancode,
        extended,
        down,
    }
    .encode(&mut buf);
    send_cmd(handle, PacketKind::InputEvent, buf)
}

#[no_mangle]
pub extern "C" fn sw_client_send_touch(
    handle: *mut SwClientHandle,
    pointer_id: u8,
    phase: u8,
    norm_x: u16,
    norm_y: u16,
    pressure: u16,
) -> i32 {
    let Ok(phase) = TouchPhase::from_u8(phase) else {
        return -4;
    };
    let mut buf = Vec::with_capacity(8);
    TouchEvent {
        pointer_id,
        phase,
        x: norm_x,
        y: norm_y,
        pressure,
    }
    .encode(&mut buf);
    send_cmd(handle, PacketKind::TouchEvent, buf)
}

#[no_mangle]
pub extern "C" fn sw_client_set_bitrate_live(
    handle: *mut SwClientHandle,
    bitrate_kbps: u32,
    force_keyframe: bool,
) -> i32 {
    let mut buf = Vec::with_capacity(12);
    ControlReconfig {
        target_bitrate_kbps: bitrate_kbps,
        target_fps: 0,
        force_keyframe,
        request_cursor_shape: false,
        monitor_index: 0xFF,
        host_mute_mode: 0,
    }
    .encode(&mut buf);
    send_cmd(handle, PacketKind::ControlReconfig, buf)
}

#[no_mangle]
pub extern "C" fn sw_client_switch_monitor(handle: *mut SwClientHandle, monitor_index: u8) -> i32 {
    let mut buf = Vec::with_capacity(12);
    ControlReconfig {
        target_bitrate_kbps: 0,
        target_fps: 0,
        force_keyframe: true,
        request_cursor_shape: false,
        monitor_index,
        host_mute_mode: 0,
    }
    .encode(&mut buf);
    send_cmd(handle, PacketKind::ControlReconfig, buf)
}

#[no_mangle]
pub extern "C" fn sw_client_set_host_mute(handle: *mut SwClientHandle, muted: bool) -> i32 {
    let mut buf = Vec::with_capacity(12);
    ControlReconfig {
        target_bitrate_kbps: 0,
        target_fps: 0,
        force_keyframe: false,
        request_cursor_shape: false,
        monitor_index: 0xFF,
        host_mute_mode: if muted { 2 } else { 1 },
    }
    .encode(&mut buf);
    send_cmd(handle, PacketKind::ControlReconfig, buf)
}

#[no_mangle]
pub extern "C" fn sw_client_send_system_action(handle: *mut SwClientHandle, action_code: u8) -> i32 {
    if RemoteSystemAction::from_u8(action_code).is_err() {
        return -4;
    }
    send_cmd(handle, PacketKind::SystemAction, vec![action_code])
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_send_clipboard(
    handle: *mut SwClientHandle,
    utf8: *const u8,
    len: usize,
) -> i32 {
    if handle.is_null() || utf8.is_null() || len == 0 {
        return -1;
    }
    let client = &*handle;
    let slice = std::slice::from_raw_parts(utf8, len.min(ClipboardTextPacket::MAX_BYTES));
    let seq = client.clip_seq.fetch_add(1, Ordering::Relaxed);
    let mut buf = Vec::with_capacity(slice.len() + 8);
    ClipboardTextPacket {
        seq,
        text: String::from_utf8_lossy(slice).into_owned(),
    }
    .encode(&mut buf);
    send_cmd(handle, PacketKind::ClipboardText, buf)
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_get_stats(
    handle: *mut SwClientHandle,
    out_stats: *mut SwClientStats,
) -> i32 {
    if handle.is_null() || out_stats.is_null() {
        return -1;
    }
    let s = &(*handle).stats;
    *out_stats = SwClientStats {
        rtt_us: s.rtt_us.load(Ordering::Relaxed),
        rx_bitrate_kbps: s.rx_bitrate_kbps.load(Ordering::Relaxed),
        video_frames: s.video_frames.load(Ordering::Relaxed),
        audio_frames: s.audio_frames.load(Ordering::Relaxed),
        fec_recovered_shards: s.fec_recovered_shards.load(Ordering::Relaxed),
        dropped_frames: s.dropped_frames.load(Ordering::Relaxed),
        width: s.width.load(Ordering::Relaxed) as u16,
        height: s.height.load(Ordering::Relaxed) as u16,
        codec: s.codec.load(Ordering::Relaxed) as u8,
        connected: u8::from(s.connected.load(Ordering::Relaxed)),
        route_mode: s.route_mode.load(Ordering::Relaxed) as u8,
    };
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use sw_proto::{
        audio::encode_ima_adpcm,
        cursor::{normalize_dxgi_cursor, RawCursorFormat},
        frame_flags,
    };
    use sw_transport::accept_client;
    use tokio::net::UdpSocket;

    #[derive(Default)]
    struct TestCtx {
        video_rx: AtomicU32,
        audio_rx: AtomicU32,
        cursor_rx: AtomicU32,
    }

    unsafe extern "C" fn on_video(
        ud: *mut c_void,
        _fid: u32,
        _codec: u8,
        _flags: u16,
        _w: u16,
        _h: u16,
        _ts: u64,
        _data: *const u8,
        len: usize,
    ) {
        if len > 0 {
            (*(ud as *const TestCtx)).video_rx.fetch_add(1, Ordering::Relaxed);
        }
    }

    unsafe extern "C" fn on_audio(
        ud: *mut c_void,
        _sr: u32,
        _ch: u8,
        _spc: u16,
        _pcm: *const i16,
        count: usize,
    ) {
        if count == 960 {
            (*(ud as *const TestCtx)).audio_rx.fetch_add(1, Ordering::Relaxed);
        }
    }

    unsafe extern "C" fn on_cursor(
        ud: *mut c_void,
        _id: u64,
        _w: u16,
        _h: u16,
        _hx: u16,
        _hy: u16,
        _bgra: *const u8,
        len: usize,
    ) {
        if len > 0 {
            (*(ud as *const TestCtx)).cursor_rx.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn c_abi_end_to_end_video_audio_cursor_and_touch() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (port, server_handle) = rt.block_on(async {
            let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
            let port = sock.local_addr().unwrap().port();
            let h = tokio::spawn(async move {
                let sess = accept_client(sock, VideoCodec::Hevc, 1920, 1080, 60, 20_000)
                    .await
                    .unwrap();
                // 1. Send video frame
                let video = vec![0x5Au8; 4096];
                sess.send_video_frame(
                    1,
                    VideoCodec::Hevc,
                    frame_flags::KEYFRAME | frame_flags::CURSOR_SEPARATED,
                    1920,
                    1080,
                    now_us(),
                    &video,
                    100,
                )
                .await
                .unwrap();
                // 2. Send 10ms 48kHz stereo IMA-ADPCM audio frame
                let pcm = vec![1200i16; 960];
                let apkt = AudioFramePacket {
                    seq: 1,
                    sample_rate: 48_000,
                    channels: 2,
                    codec: AudioCodec::ImaAdpcm,
                    samples_per_channel: 480,
                    payload: encode_ima_adpcm(&pcm, 2),
                };
                let mut abuf = Vec::new();
                apkt.encode(&mut abuf);
                sess.send_packet(PacketKind::AudioFrame, 0, &abuf).await.unwrap();
                // 3. Send independent monochrome cursor bitmap
                let raw_cur = [0b0011_1111, 0b1111_1111, 0b0100_0000, 0b0000_0000];
                let shape = normalize_dxgi_cursor(RawCursorFormat::Monochrome, 8, 4, 1, 0, 0, &raw_cur).unwrap();
                let mut cbuf = Vec::new();
                shape.encode(&mut cbuf);
                sess.send_packet(PacketKind::CursorShape, 0, &cbuf).await.unwrap();

                // 4. Verify Android/HarmonyOS TouchEvent arrives from C ABI client
                let mut rx = vec![0u8; 2048];
                let mut got_touch = false;
                for _ in 0..8 {
                    if let Ok(Ok((hdr, body))) =
                        tokio::time::timeout(Duration::from_millis(400), sess.recv_packet(&mut rx)).await
                    {
                        if hdr.kind == PacketKind::TouchEvent {
                            let te = TouchEvent::decode(&body).unwrap();
                            assert_eq!(te.pointer_id, 0);
                            assert_eq!(te.phase, TouchPhase::Down);
                            got_touch = true;
                            break;
                        }
                    }
                }
                assert!(got_touch, "host must receive TouchEvent sent through C ABI");
            });
            (port, h)
        });

        let ctx = Box::new(TestCtx::default());
        let ctx_ptr = &*ctx as *const TestCtx as *mut c_void;
        let handle = sw_client_create();
        assert!(!handle.is_null());

        let host_c = CString::new("127.0.0.1").unwrap();
        let cbs = SwClientCallbacks {
            on_video_frame: Some(on_video),
            on_audio_pcm: Some(on_audio),
            on_cursor_shape: Some(on_cursor),
            on_cursor_state: None,
            on_clipboard: None,
        };
        unsafe {
            assert_eq!(
                sw_client_connect(handle, host_c.as_ptr(), port, 2, 1920, 1080, 60, 20_000, cbs, ctx_ptr),
                0
            );
            assert_eq!(sw_client_send_touch(handle, 0, 1, 32768, 32768, 65535), 0);
            assert_eq!(sw_client_set_bitrate_live(handle, 12_000, false), 0);

            for _ in 0..40 {
                if ctx.video_rx.load(Ordering::Relaxed) >= 1
                    && ctx.audio_rx.load(Ordering::Relaxed) >= 1
                    && ctx.cursor_rx.load(Ordering::Relaxed) >= 1
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let mut stats = SwClientStats::default();
            assert_eq!(sw_client_get_stats(handle, &mut stats), 0);
            assert_eq!(stats.connected, 1);
            assert!(stats.video_frames >= 1);
            assert!(stats.audio_frames >= 1);
            assert!(ctx.cursor_rx.load(Ordering::Relaxed) >= 1);

            sw_client_destroy(handle);
        }
        rt.block_on(server_handle).unwrap();
    }
}
