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

mod pump;
#[cfg(test)]
mod tests;
mod transfer;
mod types;

pub use types::{
    SwClientCallbacks, SwClientCallbacksEx, SwClientDiagnostics, SwClientHandle, SwClientStats,
    SwConnectConfig, SwOnAudioPcmFn, SwOnClipboardFn, SwOnClipboardImagePngFn,
    SwOnConnectionStateFn, SwOnCursorShapeFn, SwOnCursorStateFn, SwOnFileTransferProgressFn,
    SwOnVideoFrameFn, SW_CAPTURE_BACKEND_DXGI, SW_CAPTURE_BACKEND_GDI, SW_CAPTURE_BACKEND_WGC,
    SW_CHROMA_UNCHANGED, SW_CHROMA_YUV420, SW_CHROMA_YUV444, SW_CONN_CONNECTED,
    SW_CONN_CONNECTING, SW_CONN_DISCONNECTED, SW_CONN_REASON_HANDSHAKE_FAILED,
    SW_CONN_REASON_MANUAL_RECONNECT, SW_CONN_REASON_NORMAL, SW_CONN_REASON_RELAY_UPGRADED,
    SW_CONN_REASON_STALL_TIMEOUT, SW_CONN_RECONNECTING, SW_ERR_CHANNEL_CLOSED,
    SW_ERR_CONNECT_FAILED, SW_ERR_INTERNAL_PANIC, SW_ERR_INVALID_ARG, SW_ERR_INVALID_FORMAT,
    SW_ERR_IO, SW_ERR_NOT_CONNECTED, SW_ERR_PATH_REJECTED, SW_ERR_TOO_LARGE, SW_FT_DIR_DOWNLOAD,
    SW_FT_DIR_UPLOAD, SW_FT_STATE_ACTIVE, SW_FT_STATE_CANCELLED, SW_FT_STATE_COMPLETED,
    SW_FT_STATE_FAILED, SW_FT_STATE_NO_FILES, SW_FT_STATE_OFFERING, SW_FT_STATE_PREPARING,
    SW_MIC_SAMPLE_RATE_HZ, SW_OK, SW_ROUTE_DIRECT_LAN, SW_ROUTE_PUBLIC_P2P, SW_ROUTE_PUBLIC_RELAY,
};

use crate::pump::{disconnect_client, fire_connection_state, start_session_pump};
use crate::transfer::{
    default_download_dir, encode_mic_pcm_packets, validate_download_dir, validate_send_file_path,
    SW_MIC_MAX_CALL_SAMPLES,
};
use crate::types::{
    ffi_guard_i32, ffi_guard_void, filter_ipv4_relays, is_in_ffi_callback, parse_direct_raw_list,
    parse_relay_raw_list, read_opt_cstr, validate_struct_size, AtomicStats, LifecycleState,
    MicTxState, OutboundCmd, SavedConnectConfig, SendUserData,
};
#[cfg(test)]
use crate::types::TestOverrides;
use std::ffi::{c_char, c_void, CStr};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use sw_proto::{
    clipboard_image::{CLIPBOARD_IMAGE_MAX_BYTES, PNG_MAGIC},
    ClipboardTextPacket, ControlReconfig, InputEvent, PacketKind, RemoteSystemAction, TouchEvent,
    TouchPhase, VideoCodec,
};
use sw_transport::{
    connect_client, connect_client_smart_with_options, format_host_port,
    resolve_endpoints_dual_stack, resolve_ipv4_endpoints,
};
use tokio::sync::Notify;

fn send_cmd(handle: *mut SwClientHandle, kind: PacketKind, payload: Vec<u8>) -> i32 {
    if handle.is_null() {
        return SW_ERR_INVALID_ARG;
    }
    let client = unsafe { &*handle };
    let tx_opt = client
        .lifecycle
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .cmd_tx
        .clone();
    let Some(tx) = tx_opt else {
        return SW_ERR_NOT_CONNECTED;
    };
    if tx.send(OutboundCmd::Packet { kind, payload }).is_ok() {
        SW_OK
    } else {
        SW_ERR_CHANNEL_CLOSED
    }
}

fn send_outbound_cmd(handle: *mut SwClientHandle, cmd: OutboundCmd) -> i32 {
    if handle.is_null() {
        return SW_ERR_INVALID_ARG;
    }
    let client = unsafe { &*handle };
    let tx_opt = client
        .lifecycle
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .cmd_tx
        .clone();
    let Some(tx) = tx_opt else {
        return SW_ERR_NOT_CONNECTED;
    };
    if tx.send(cmd).is_ok() {
        SW_OK
    } else {
        SW_ERR_CHANNEL_CLOSED
    }
}

/* ========================================================================== */
/* Legacy 17 Exported C-ABI Functions (100% Backward Compatible)              */
/* ========================================================================== */

#[no_mangle]
pub extern "C" fn sw_client_create() -> *mut SwClientHandle {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
        else {
            return std::ptr::null_mut();
        };
        Box::into_raw(Box::new(SwClientHandle {
            rt: Some(rt),
            lifecycle: Mutex::new(LifecycleState::default()),
            stats: Arc::new(AtomicStats::default()),
            clip_seq: AtomicU32::new(1),
            download_dir: Arc::new(RwLock::new(default_download_dir())),
            mic_state: Mutex::new(MicTxState::default()),
            saved_config: Arc::new(RwLock::new(None)),
            #[cfg(test)]
            test_overrides: Arc::new(TestOverrides::default()),
        }))
    }))
    .unwrap_or(std::ptr::null_mut())
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_destroy(handle: *mut SwClientHandle) {
    ffi_guard_void(|| {
        if handle.is_null() {
            return;
        }
        let mut boxed = Box::from_raw(handle);
        disconnect_client(&boxed);
        if let Some(rt) = boxed.rt.take() {
            if is_in_ffi_callback() || tokio::runtime::Handle::try_current().is_ok() {
                rt.shutdown_background();
            } else {
                drop(rt);
            }
        }
        drop(boxed);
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
    ffi_guard_i32(|| {
        if handle.is_null() || host_ip_utf8.is_null() {
            return -1;
        }
        let client = &*handle;
        disconnect_client(client);

        let Ok(host_str) = CStr::from_ptr(host_ip_utf8).to_str() else {
            return -2;
        };
        let Ok(ip) = host_str.parse::<IpAddr>() else {
            return -3;
        };
        let addr = SocketAddr::new(ip, port);
        let codec = VideoCodec::from_u8(preferred_codec).unwrap_or(VideoCodec::Hevc);
        let eff_w = max_width.max(640);
        let eff_h = max_height.max(360);
        let eff_fps = target_fps.clamp(30, 144);
        let eff_bitrate = target_bitrate_kbps.clamp(2_500, 80_000);

        let session = match client.runtime().block_on(connect_client(
            addr,
            codec,
            eff_w,
            eff_h,
            eff_fps,
            eff_bitrate,
            Duration::from_secs(4),
        )) {
            Ok(s) => Arc::new(s),
            Err(_) => return -4,
        };

        let saved_cfg = SavedConnectConfig {
            raw_direct: vec![addr.to_string()],
            raw_relays: Vec::new(),
            host_id: String::new(),
            secret: String::new(),
            force_relay_only: false,
            codec,
            max_width: eff_w,
            max_height: eff_h,
            target_fps: eff_fps,
            target_bitrate_kbps: eff_bitrate,
            clarity_lock: false,
            prefer_yuv444: false,
            chroma_mode_override: SW_CHROMA_UNCHANGED,
            enable_auto_reconnect: false,
            enable_relay_upgrade: false,
            connect_timeout: Duration::from_secs(4),
            legacy_direct_only: true,
        };

        start_session_pump(client, session, callbacks.into(), user_data, saved_cfg, None);
        0
    })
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
    ffi_guard_i32(|| {
        if handle.is_null() {
            return -1;
        }
        let client = &*handle;
        disconnect_client(client);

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
        let eff_w = max_width.max(640);
        let eff_h = max_height.max(360);
        let eff_fps = target_fps.clamp(30, 144);
        let eff_bitrate = target_bitrate_kbps.clamp(2_500, 80_000);

        let mut raw_direct: Vec<String> = Vec::new();
        let d_trimmed = direct_host.trim();
        if !d_trimmed.is_empty() && direct_port > 0 {
            raw_direct.push(format_host_port(d_trimmed, direct_port));
        }
        let raw_relays = parse_relay_raw_list(relay_csv);

        let session = match client.runtime().block_on(async {
            let direct_addrs = resolve_endpoints_dual_stack(&raw_direct).await;
            let relay_addrs = filter_ipv4_relays(resolve_ipv4_endpoints(&raw_relays).await);
            connect_client_smart_with_options(
                &direct_addrs,
                &relay_addrs,
                host_id,
                secret,
                force_relay_only,
                codec,
                eff_w,
                eff_h,
                eff_fps,
                eff_bitrate,
                false,
                Duration::from_secs(6),
                None,
            )
            .await
        }) {
            Ok(s) => Arc::new(s),
            Err(_) => return -4,
        };

        let saved_cfg = SavedConnectConfig {
            raw_direct,
            raw_relays,
            host_id: host_id.to_string(),
            secret: secret.to_string(),
            force_relay_only,
            codec,
            max_width: eff_w,
            max_height: eff_h,
            target_fps: eff_fps,
            target_bitrate_kbps: eff_bitrate,
            clarity_lock: false,
            prefer_yuv444: false,
            chroma_mode_override: SW_CHROMA_UNCHANGED,
            enable_auto_reconnect: false,
            enable_relay_upgrade: false,
            connect_timeout: Duration::from_secs(6),
            legacy_direct_only: false,
        };

        start_session_pump(client, session, callbacks.into(), user_data, saved_cfg, None);
        0
    })
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_disconnect(handle: *mut SwClientHandle) {
    ffi_guard_void(|| {
        if handle.is_null() {
            return;
        }
        let client = &*handle;
        disconnect_client(client);
    });
}

#[no_mangle]
pub extern "C" fn sw_client_send_mouse_abs(
    handle: *mut SwClientHandle,
    norm_x: u16,
    norm_y: u16,
) -> i32 {
    ffi_guard_i32(|| {
        let mut buf = Vec::with_capacity(8);
        InputEvent::MouseMoveAbs {
            x: norm_x,
            y: norm_y,
        }
        .encode(&mut buf);
        send_cmd(handle, PacketKind::InputEvent, buf)
    })
}

#[no_mangle]
pub extern "C" fn sw_client_send_mouse_rel(
    handle: *mut SwClientHandle,
    dx: i16,
    dy: i16,
) -> i32 {
    ffi_guard_i32(|| {
        let mut buf = Vec::with_capacity(8);
        InputEvent::MouseMoveRel { dx, dy }.encode(&mut buf);
        send_cmd(handle, PacketKind::InputEvent, buf)
    })
}

#[no_mangle]
pub extern "C" fn sw_client_send_mouse_button(
    handle: *mut SwClientHandle,
    button: u8,
    down: bool,
) -> i32 {
    ffi_guard_i32(|| {
        let mut buf = Vec::with_capacity(4);
        InputEvent::MouseButton { button, down }.encode(&mut buf);
        send_cmd(handle, PacketKind::InputEvent, buf)
    })
}

#[no_mangle]
pub extern "C" fn sw_client_send_mouse_wheel(
    handle: *mut SwClientHandle,
    dx: i16,
    dy: i16,
) -> i32 {
    ffi_guard_i32(|| {
        let mut buf = Vec::with_capacity(8);
        InputEvent::MouseWheel { dx, dy }.encode(&mut buf);
        send_cmd(handle, PacketKind::InputEvent, buf)
    })
}

#[no_mangle]
pub extern "C" fn sw_client_send_key(
    handle: *mut SwClientHandle,
    scancode: u16,
    extended: bool,
    down: bool,
) -> i32 {
    ffi_guard_i32(|| {
        let mut buf = Vec::with_capacity(8);
        InputEvent::Key {
            scancode,
            extended,
            down,
        }
        .encode(&mut buf);
        send_cmd(handle, PacketKind::InputEvent, buf)
    })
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
    ffi_guard_i32(|| {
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
    })
}

#[no_mangle]
pub extern "C" fn sw_client_set_bitrate_live(
    handle: *mut SwClientHandle,
    bitrate_kbps: u32,
    force_keyframe: bool,
) -> i32 {
    ffi_guard_i32(|| {
        let mut buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
        ControlReconfig {
            target_bitrate_kbps: bitrate_kbps,
            force_keyframe,
            ..ControlReconfig::default()
        }
        .encode(&mut buf);
        send_cmd(handle, PacketKind::ControlReconfig, buf)
    })
}

#[no_mangle]
pub extern "C" fn sw_client_switch_monitor(handle: *mut SwClientHandle, monitor_index: u8) -> i32 {
    ffi_guard_i32(|| {
        let mut buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
        ControlReconfig {
            force_keyframe: true,
            monitor_index,
            ..ControlReconfig::default()
        }
        .encode(&mut buf);
        send_cmd(handle, PacketKind::ControlReconfig, buf)
    })
}

#[no_mangle]
pub extern "C" fn sw_client_set_host_mute(handle: *mut SwClientHandle, muted: bool) -> i32 {
    ffi_guard_i32(|| {
        let mut buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
        ControlReconfig {
            host_mute_mode: if muted { 2 } else { 1 },
            ..ControlReconfig::default()
        }
        .encode(&mut buf);
        send_cmd(handle, PacketKind::ControlReconfig, buf)
    })
}

#[no_mangle]
pub extern "C" fn sw_client_send_system_action(
    handle: *mut SwClientHandle,
    action_code: u8,
) -> i32 {
    ffi_guard_i32(|| {
        if RemoteSystemAction::from_u8(action_code).is_err() {
            return -4;
        }
        send_cmd(handle, PacketKind::SystemAction, vec![action_code])
    })
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_send_clipboard(
    handle: *mut SwClientHandle,
    utf8: *const u8,
    len: usize,
) -> i32 {
    ffi_guard_i32(|| {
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
    })
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_get_stats(
    handle: *mut SwClientHandle,
    out_stats: *mut SwClientStats,
) -> i32 {
    ffi_guard_i32(|| {
        if handle.is_null() || out_stats.is_null() {
            return -1;
        }
        let s = &(*handle).stats;
        std::ptr::write_unaligned(
            out_stats,
            SwClientStats {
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
            },
        );
        0
    })
}

/* ========================================================================== */
/* Extended Cross-Platform Parity C-ABI Functions (v5.0.0-beta.26+)           */
/* ========================================================================== */

#[no_mangle]
pub unsafe extern "C" fn sw_client_connect_ex(
    handle: *mut SwClientHandle,
    config: *const SwConnectConfig,
    callbacks_ex: *const SwClientCallbacksEx,
    user_data: *mut c_void,
) -> i32 {
    ffi_guard_i32(|| {
        if handle.is_null() || config.is_null() {
            return SW_ERR_INVALID_ARG;
        }
        // Strictly read the 4-byte `struct_size` header BEFORE dereferencing the full struct
        // so truncated callers never cause out-of-bounds UB!
        let reported_cfg_size = std::ptr::read_unaligned(config as *const u32);
        if !validate_struct_size::<SwConnectConfig>(reported_cfg_size) {
            return SW_ERR_INVALID_ARG;
        }
        let cfg = std::ptr::read_unaligned(config);

        let cbs = if callbacks_ex.is_null() {
            SwClientCallbacksEx::default()
        } else {
            let reported_cb_size = std::ptr::read_unaligned(callbacks_ex as *const u32);
            if !validate_struct_size::<SwClientCallbacksEx>(reported_cb_size) {
                return SW_ERR_INVALID_ARG;
            }
            std::ptr::read_unaligned(callbacks_ex)
        };

        let direct_host = match read_opt_cstr(cfg.direct_host_utf8) {
            Ok(s) => s,
            Err(code) => return code,
        };
        let relay_csv = match read_opt_cstr(cfg.relay_csv_utf8) {
            Ok(s) => s,
            Err(code) => return code,
        };
        let host_id = match read_opt_cstr(cfg.host_id_utf8) {
            Ok(s) => s,
            Err(code) => return code,
        };
        let secret = match read_opt_cstr(cfg.secret_utf8) {
            Ok(s) => s,
            Err(code) => return code,
        };

        if direct_host.trim().is_empty()
            && relay_csv.trim().is_empty()
            && host_id.trim().is_empty()
        {
            return SW_ERR_INVALID_ARG;
        }

        let client = &*handle;
        disconnect_client(client);

        let codec = VideoCodec::from_u8(cfg.preferred_codec).unwrap_or(VideoCodec::Hevc);
        let max_width = if cfg.max_width == 0 {
            2560
        } else {
            cfg.max_width.clamp(640, 7680)
        };
        let max_height = if cfg.max_height == 0 {
            1440
        } else {
            cfg.max_height.clamp(360, 4320)
        };
        let target_fps = if cfg.target_fps == 0 {
            60
        } else {
            cfg.target_fps.clamp(30, 144)
        };
        let target_bitrate_kbps = if cfg.target_bitrate_kbps == 0 {
            20_000
        } else {
            cfg.target_bitrate_kbps.clamp(800, 80_000)
        };
        let connect_timeout = Duration::from_millis(u64::from(if cfg.connect_timeout_ms == 0 {
            6000
        } else {
            cfg.connect_timeout_ms.clamp(1000, 30_000)
        }));

        let raw_direct = parse_direct_raw_list(&direct_host, cfg.direct_port);
        let raw_relays = parse_relay_raw_list(&relay_csv);

        // Refresh `stop_flag` / `stop_notify` BEFORE emitting `SW_CONN_CONNECTING` so a reentrant
        // `sw_client_disconnect(handle)` inside the `CONNECTING` callback (or from another thread
        // during handshake) immediately aborts the handshake without waiting for `connect_timeout`.
        let connect_stop = Arc::new(AtomicBool::new(false));
        let connect_stop_notify = Arc::new(Notify::new());
        {
            let mut lc = client
                .lifecycle
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            lc.stop_flag = connect_stop.clone();
            lc.stop_notify = connect_stop_notify.clone();
            lc.cmd_tx = None;
            lc.pump_task = None;
        }

        let ud = SendUserData::from_ptr(user_data);
        client
            .stats
            .connection_state
            .store(u32::from(SW_CONN_CONNECTING), Ordering::SeqCst);
        fire_connection_state(
            &cbs,
            ud,
            SW_CONN_CONNECTING,
            SW_ROUTE_DIRECT_LAN,
            SW_CONN_REASON_NORMAL,
        );

        if connect_stop.load(Ordering::SeqCst) {
            client.stats.connected.store(false, Ordering::SeqCst);
            client
                .stats
                .connection_state
                .store(u32::from(SW_CONN_DISCONNECTED), Ordering::SeqCst);
            fire_connection_state(
                &cbs,
                ud,
                SW_CONN_DISCONNECTED,
                SW_ROUTE_DIRECT_LAN,
                SW_CONN_REASON_NORMAL,
            );
            return SW_ERR_CONNECT_FAILED;
        }

        let handshake_res = client.runtime().block_on(async {
            let notified = connect_stop_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if connect_stop.load(Ordering::SeqCst) {
                return Err(true);
            }
            let fut = async {
                let direct_addrs = resolve_endpoints_dual_stack(&raw_direct).await;
                let relay_addrs = filter_ipv4_relays(resolve_ipv4_endpoints(&raw_relays).await);
                connect_client_smart_with_options(
                    &direct_addrs,
                    &relay_addrs,
                    &host_id,
                    &secret,
                    cfg.force_relay_only,
                    codec,
                    max_width,
                    max_height,
                    target_fps,
                    target_bitrate_kbps,
                    cfg.prefer_yuv444,
                    connect_timeout,
                    None,
                )
                .await
            };
            tokio::select! {
                biased;
                _ = &mut notified => Err(true),
                res = fut => match res {
                    Ok(s) => Ok(s),
                    Err(_) => Err(false),
                }
            }
        });

        let session = match handshake_res {
            Ok(s) => {
                if connect_stop.load(Ordering::SeqCst) {
                    client.runtime().block_on(async {
                        let _ = tokio::time::timeout(
                            Duration::from_millis(20),
                            s.send_packet(PacketKind::Disconnect, 0, &[]),
                        )
                        .await;
                    });
                    client.stats.connected.store(false, Ordering::SeqCst);
                    client
                        .stats
                        .connection_state
                        .store(u32::from(SW_CONN_DISCONNECTED), Ordering::SeqCst);
                    fire_connection_state(
                        &cbs,
                        ud,
                        SW_CONN_DISCONNECTED,
                        SW_ROUTE_DIRECT_LAN,
                        SW_CONN_REASON_NORMAL,
                    );
                    return SW_ERR_CONNECT_FAILED;
                }
                Arc::new(s)
            }
            Err(cancelled) => {
                client.stats.connected.store(false, Ordering::SeqCst);
                client
                    .stats
                    .connection_state
                    .store(u32::from(SW_CONN_DISCONNECTED), Ordering::SeqCst);
                fire_connection_state(
                    &cbs,
                    ud,
                    SW_CONN_DISCONNECTED,
                    SW_ROUTE_DIRECT_LAN,
                    if cancelled {
                        SW_CONN_REASON_NORMAL
                    } else {
                        SW_CONN_REASON_HANDSHAKE_FAILED
                    },
                );
                return SW_ERR_CONNECT_FAILED;
            }
        };

        let saved_cfg = SavedConnectConfig {
            raw_direct,
            raw_relays,
            host_id,
            secret,
            force_relay_only: cfg.force_relay_only,
            codec,
            max_width,
            max_height,
            target_fps,
            target_bitrate_kbps,
            clarity_lock: cfg.clarity_lock,
            prefer_yuv444: cfg.prefer_yuv444,
            chroma_mode_override: if cfg.prefer_yuv444 {
                SW_CHROMA_YUV444
            } else {
                SW_CHROMA_UNCHANGED
            },
            enable_auto_reconnect: cfg.enable_auto_reconnect,
            enable_relay_upgrade: cfg.enable_relay_upgrade,
            connect_timeout,
            legacy_direct_only: false,
        };

        if !start_session_pump(
            client,
            session,
            cbs,
            user_data,
            saved_cfg,
            Some((connect_stop, connect_stop_notify)),
        ) {
            return SW_ERR_CONNECT_FAILED;
        }
        SW_OK
    })
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_reconnect(handle: *mut SwClientHandle) -> i32 {
    ffi_guard_i32(|| {
        if handle.is_null() {
            return SW_ERR_INVALID_ARG;
        }
        let client = &*handle;
        let has_saved = client
            .saved_config
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        if !has_saved {
            return SW_ERR_NOT_CONNECTED;
        }
        send_outbound_cmd(handle, OutboundCmd::ReconnectNow)
    })
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_get_diagnostics(
    handle: *mut SwClientHandle,
    out_diag: *mut SwClientDiagnostics,
) -> i32 {
    ffi_guard_i32(|| {
        if handle.is_null() || out_diag.is_null() {
            return SW_ERR_INVALID_ARG;
        }
        let reported_size = std::ptr::read_unaligned(out_diag as *const u32);
        if !validate_struct_size::<SwClientDiagnostics>(reported_size) {
            return SW_ERR_INVALID_ARG;
        }
        let s = &(*handle).stats;
        let diag = SwClientDiagnostics {
            struct_size: std::mem::size_of::<SwClientDiagnostics>() as u32,
            rtt_us: s.rtt_us.load(Ordering::Relaxed),
            rx_bitrate_kbps: s.rx_bitrate_kbps.load(Ordering::Relaxed),
            reconnect_attempts: s.reconnect_attempts.load(Ordering::Relaxed),
            relay_upgrade_count: s.relay_upgrade_count.load(Ordering::Relaxed),
            loss_permille: s.loss_permille.load(Ordering::Relaxed) as u16,
            actual_fps_x10: s.actual_fps_x10.load(Ordering::Relaxed) as u16,
            video_frames: s.video_frames.load(Ordering::Relaxed),
            audio_frames: s.audio_frames.load(Ordering::Relaxed),
            nack_recovered_frames: s.nack_recovered_frames.load(Ordering::Relaxed),
            fec_recovered_shards: s.fec_recovered_shards.load(Ordering::Relaxed),
            dropped_frames: s.dropped_frames.load(Ordering::Relaxed),
            width: s.width.load(Ordering::Relaxed) as u16,
            height: s.height.load(Ordering::Relaxed) as u16,
            codec: s.codec.load(Ordering::Relaxed) as u8,
            is_yuv444: u8::from(s.is_yuv444.load(Ordering::Relaxed)),
            privacy_curtain_active: u8::from(s.privacy_curtain_active.load(Ordering::Relaxed)),
            capture_backend: s.capture_backend.load(Ordering::Relaxed) as u8,
            connection_state: s.connection_state.load(Ordering::Relaxed) as u8,
            route_mode: s.route_mode.load(Ordering::Relaxed) as u8,
            _reserved: [0; 6],
        };
        std::ptr::write_unaligned(out_diag, diag);
        SW_OK
    })
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_reconfig_stream(
    handle: *mut SwClientHandle,
    width: u16,
    height: u16,
    target_fps: u16,
    bitrate_kbps: u32,
    clarity_lock: bool,
    chroma_mode: u8,
    force_keyframe: bool,
) -> i32 {
    ffi_guard_i32(|| {
        if handle.is_null() {
            return SW_ERR_INVALID_ARG;
        }
        if chroma_mode > SW_CHROMA_YUV444 {
            return SW_ERR_INVALID_FORMAT;
        }
        let is_unchanged_res = width == 0 && height == 0;
        let is_restore_res = width == 0xFFFF && height == 0xFFFF;
        if !is_unchanged_res
            && !is_restore_res
            && (!(640..=7680).contains(&width) || !(480..=4320).contains(&height))
        {
            return SW_ERR_INVALID_ARG;
        }
        let eff_fps = if target_fps == 0 {
            0
        } else {
            target_fps.clamp(30, 144)
        };
        let eff_bitrate = if bitrate_kbps == 0 {
            0
        } else {
            bitrate_kbps.clamp(800, 80_000)
        };

        let rc = ControlReconfig {
            target_bitrate_kbps: eff_bitrate,
            target_fps: eff_fps,
            force_keyframe,
            request_cursor_shape: false,
            monitor_index: 0xFF,
            host_mute_mode: 0,
            target_width: width,
            target_height: height,
            ars_mode: if clarity_lock { 2 } else { 1 },
            chroma_mode,
        };
        let mut buf = Vec::with_capacity(ControlReconfig::ENCODED_LEN);
        rc.encode(&mut buf);

        let send_res = send_cmd(handle, PacketKind::ControlReconfig, buf);
        if send_res == SW_OK {
            let client = &*handle;
            let mut guard = client
                .saved_config
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(cfg) = guard.as_mut() {
                cfg.clarity_lock = clarity_lock;
                if eff_fps != 0 {
                    cfg.target_fps = eff_fps;
                }
                if eff_bitrate != 0 {
                    cfg.target_bitrate_kbps = eff_bitrate;
                }
                match chroma_mode {
                    SW_CHROMA_YUV420 => {
                        cfg.prefer_yuv444 = false;
                        cfg.chroma_mode_override = SW_CHROMA_YUV420;
                    }
                    SW_CHROMA_YUV444 => {
                        cfg.prefer_yuv444 = true;
                        cfg.chroma_mode_override = SW_CHROMA_YUV444;
                    }
                    _ => {}
                }
            }
        }
        send_res
    })
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_send_clipboard_image_png(
    handle: *mut SwClientHandle,
    png_data: *const u8,
    len: usize,
) -> i32 {
    ffi_guard_i32(|| {
        if handle.is_null() || png_data.is_null() || len == 0 {
            return SW_ERR_INVALID_ARG;
        }
        if len > CLIPBOARD_IMAGE_MAX_BYTES {
            return SW_ERR_TOO_LARGE;
        }
        if len < PNG_MAGIC.len() {
            return SW_ERR_INVALID_FORMAT;
        }
        let slice = std::slice::from_raw_parts(png_data, len);
        if slice[..PNG_MAGIC.len()] != PNG_MAGIC {
            return SW_ERR_INVALID_FORMAT;
        }
        send_outbound_cmd(handle, OutboundCmd::SendClipboardImagePng(slice.to_vec()))
    })
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_set_download_dir(
    handle: *mut SwClientHandle,
    dir_utf8: *const c_char,
) -> i32 {
    ffi_guard_i32(|| {
        if handle.is_null() || dir_utf8.is_null() {
            return SW_ERR_INVALID_ARG;
        }
        let raw = match read_opt_cstr(dir_utf8) {
            Ok(s) => s,
            Err(code) => return code,
        };
        let validated = match validate_download_dir(&raw) {
            Ok(p) => p,
            Err(code) => return code,
        };
        let client = &*handle;
        let mut guard = client
            .download_dir
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = validated;
        SW_OK
    })
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_send_file(
    handle: *mut SwClientHandle,
    local_path_utf8: *const c_char,
) -> i32 {
    ffi_guard_i32(|| {
        if handle.is_null() || local_path_utf8.is_null() {
            return SW_ERR_INVALID_ARG;
        }
        let raw = match read_opt_cstr(local_path_utf8) {
            Ok(s) => s,
            Err(code) => return code,
        };
        let canonical = match validate_send_file_path(&raw) {
            Ok(p) => p,
            Err(code) => return code,
        };
        send_outbound_cmd(handle, OutboundCmd::SendFile(canonical))
    })
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_pull_clipboard_files(handle: *mut SwClientHandle) -> i32 {
    ffi_guard_i32(|| {
        send_cmd(
            handle,
            PacketKind::SystemAction,
            vec![RemoteSystemAction::PullClipboardFiles as u8],
        )
    })
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_cancel_file_transfer(handle: *mut SwClientHandle) -> i32 {
    ffi_guard_i32(|| send_outbound_cmd(handle, OutboundCmd::CancelFileTransfer))
}

#[no_mangle]
pub unsafe extern "C" fn sw_client_send_mic_pcm(
    handle: *mut SwClientHandle,
    sample_rate: u32,
    channels: u8,
    pcm_i16: *const i16,
    sample_count: usize,
) -> i32 {
    ffi_guard_i32(|| {
        if handle.is_null() || pcm_i16.is_null() || sample_count == 0 {
            return SW_ERR_INVALID_ARG;
        }
        if sample_rate != SW_MIC_SAMPLE_RATE_HZ {
            return SW_ERR_INVALID_FORMAT;
        }
        if channels != 1 && channels != 2 {
            return SW_ERR_INVALID_FORMAT;
        }
        if !sample_count.is_multiple_of(usize::from(channels))
            || sample_count > SW_MIC_MAX_CALL_SAMPLES
        {
            return SW_ERR_INVALID_ARG;
        }

        let client = &*handle;
        let tx_opt = client
            .lifecycle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cmd_tx
            .clone();
        let Some(tx) = tx_opt else {
            return SW_ERR_NOT_CONNECTED;
        };

        let samples = std::slice::from_raw_parts(pcm_i16, sample_count);
        let encoded_packets = {
            let mut mic = client.mic_state.lock().unwrap_or_else(|e| e.into_inner());
            encode_mic_pcm_packets(&mut mic, channels, samples)
        };

        for payload in encoded_packets {
            if tx
                .send(OutboundCmd::Packet {
                    kind: PacketKind::MicAudioFrame,
                    payload,
                })
                .is_err()
            {
                return SW_ERR_CHANNEL_CLOSED;
            }
        }
        SW_OK
    })
}

