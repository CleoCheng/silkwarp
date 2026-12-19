use crate::pump::AbortOnDrop;
use crate::transfer::{
    inspect_unsafe_raw_offer_name, send_ft_packets, verify_download_dir_for_offer,
};
use crate::types::{filter_ipv4_relays, reconnect_backoff, rtt_scaled_net_stall_timeout};
use crate::*;
use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr, CString};
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use sw_proto::{
    audio::{decode_ima_adpcm, encode_ima_adpcm, AudioCodec, AudioFramePacket},
    clipboard_image::{
        split_clipboard_image, ClipboardImageAssembler, ClipboardImageChunk, PNG_MAGIC,
    },
    cursor::{normalize_dxgi_cursor, RawCursorFormat},
    file_transfer::{
        is_host_originated, FileTransferPacket, FileTransferStatus, TransferDirection,
        TRANSFER_ID_HOST_BIT,
    },
    frame_flags,
    relay::{parse_relay_forward, wrap_relay_forward, DialStatus, RelayMessage},
    ControlReconfig, PacketKind, RemoteSystemAction, TouchEvent, TouchPhase, VideoCodec,
};
use sw_transport::{
    accept_client, accept_client_with_capabilities, accept_client_with_secret, bind_udp_socket,
    complete_pending_host_handshake_with_capabilities,
    file_transfer::{FileReceiver, FileReceiverEvent, FileSender},
    now_us, resolve_endpoints_dual_stack, HostCapabilities, HostRecvEvent, HostRelayConfig,
    RouteMode,
};
use tokio::net::UdpSocket;

fn unique_temp_dir(tag: &str) -> PathBuf {
    static CTR: AtomicU64 = AtomicU64::new(1);
    let id = CTR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "sw_ffi_test_{}_{}_{}",
        tag,
        std::process::id(),
        id
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct TempDirCleanup(PathBuf);
impl Drop for TempDirCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

type FtEventRecord = (u32, u8, u8, u64, u64, String);

#[derive(Default)]
struct TestCtx {
    video_rx: AtomicU32,
    audio_rx: AtomicU32,
    cursor_rx: AtomicU32,
    conn_events: Mutex<Vec<(u8, u8, i32)>>,
    clip_images: Mutex<Vec<Vec<u8>>>,
    ft_events: Mutex<Vec<FtEventRecord>>,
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
        (*(ud as *const TestCtx))
            .video_rx
            .fetch_add(1, Ordering::Relaxed);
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
        (*(ud as *const TestCtx))
            .audio_rx
            .fetch_add(1, Ordering::Relaxed);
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
        (*(ud as *const TestCtx))
            .cursor_rx
            .fetch_add(1, Ordering::Relaxed);
    }
}

unsafe extern "C" fn on_conn_state(
    ud: *mut c_void,
    state: u8,
    route_mode: u8,
    reason_code: i32,
) {
    let ctx = &*(ud as *const TestCtx);
    ctx.conn_events
        .lock()
        .unwrap()
        .push((state, route_mode, reason_code));
}

unsafe extern "C" fn on_clip_img(ud: *mut c_void, png_data: *const u8, png_len: usize) {
    if png_data.is_null() || png_len == 0 {
        return;
    }
    let ctx = &*(ud as *const TestCtx);
    let bytes = std::slice::from_raw_parts(png_data, png_len).to_vec();
    ctx.clip_images.lock().unwrap().push(bytes);
}

unsafe extern "C" fn on_ft_progress(
    ud: *mut c_void,
    transfer_id: u32,
    direction: u8,
    state: u8,
    bytes_done: u64,
    bytes_total: u64,
    _speed_bps: u64,
    filename_utf8: *const c_char,
) {
    let ctx = &*(ud as *const TestCtx);
    let name = if filename_utf8.is_null() {
        String::new()
    } else {
        CStr::from_ptr(filename_utf8).to_string_lossy().into_owned()
    };
    ctx.ft_events
        .lock()
        .unwrap()
        .push((transfer_id, direction, state, bytes_done, bytes_total, name));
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
            sess.send_packet(PacketKind::AudioFrame, 0, &abuf)
                .await
                .unwrap();
            let raw_cur = [0b0011_1111, 0b1111_1111, 0b0100_0000, 0b0000_0000];
            let shape =
                normalize_dxgi_cursor(RawCursorFormat::Monochrome, 8, 4, 1, 0, 0, &raw_cur)
                    .unwrap();
            let mut cbuf = Vec::new();
            shape.encode(&mut cbuf);
            sess.send_packet(PacketKind::CursorShape, 0, &cbuf)
                .await
                .unwrap();

            let mut rx = vec![0u8; 2048];
            let mut got_touch = false;
            for _ in 0..8 {
                if let Ok(Ok((hdr, body))) =
                    tokio::time::timeout(Duration::from_millis(400), sess.recv_packet(&mut rx))
                        .await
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
            sw_client_connect(
                handle,
                host_c.as_ptr(),
                port,
                2,
                1920,
                1080,
                60,
                20_000,
                cbs,
                ctx_ptr
            ),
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

#[test]
fn legacy_17_c_api_abi_and_struct_size_guards() {
    // Exact ABI sizes locked by arch_b26_spec.md
    assert_eq!(std::mem::size_of::<SwClientStats>(), 48);
    assert_eq!(std::mem::size_of::<SwClientDiagnostics>(), 80);
    #[cfg(target_pointer_width = "64")]
    {
        assert_eq!(std::mem::size_of::<SwConnectConfig>(), 64);
        assert_eq!(std::mem::size_of::<SwClientCallbacksEx>(), 72);
        assert_eq!(std::mem::size_of::<SwClientCallbacks>(), 40);
    }

    let handle = sw_client_create();
    assert!(!handle.is_null());

    unsafe {
        // Null checks
        assert_eq!(
            sw_client_connect_ex(
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null_mut()
            ),
            SW_ERR_INVALID_ARG
        );
        assert_eq!(
            sw_client_connect_ex(
                handle,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null_mut()
            ),
            SW_ERR_INVALID_ARG
        );
        assert_eq!(
            sw_client_get_diagnostics(std::ptr::null_mut(), std::ptr::null_mut()),
            SW_ERR_INVALID_ARG
        );
        assert_eq!(
            sw_client_get_diagnostics(handle, std::ptr::null_mut()),
            SW_ERR_INVALID_ARG
        );

        // Truncated buffer tests (ONLY 4 bytes allocated to verify no out-of-bounds read!)
        let mut tiny_zero: u32 = 0;
        let tiny_minus1: u32 = (std::mem::size_of::<SwConnectConfig>() - 1) as u32;
        let mut huge: u32 = 100_000;
        assert_eq!(
            sw_client_connect_ex(
                handle,
                (&tiny_zero as *const u32).cast::<SwConnectConfig>(),
                std::ptr::null(),
                std::ptr::null_mut()
            ),
            SW_ERR_INVALID_ARG
        );
        assert_eq!(
            sw_client_connect_ex(
                handle,
                (&tiny_minus1 as *const u32).cast::<SwConnectConfig>(),
                std::ptr::null(),
                std::ptr::null_mut()
            ),
            SW_ERR_INVALID_ARG
        );
        assert_eq!(
            sw_client_connect_ex(
                handle,
                (&huge as *const u32).cast::<SwConnectConfig>(),
                std::ptr::null(),
                std::ptr::null_mut()
            ),
            SW_ERR_INVALID_ARG
        );

        // Valid config, invalid callbacks_ex struct_size (4-byte truncated buffer)
        let valid_host = CString::new("127.0.0.1").unwrap();
        let valid_cfg = SwConnectConfig {
            direct_host_utf8: valid_host.as_ptr(),
            ..SwConnectConfig::default()
        };
        let cb_too_small: u32 = (std::mem::size_of::<SwClientCallbacksEx>() - 1) as u32;
        assert_eq!(
            sw_client_connect_ex(
                handle,
                &valid_cfg,
                (&cb_too_small as *const u32).cast::<SwClientCallbacksEx>(),
                std::ptr::null_mut()
            ),
            SW_ERR_INVALID_ARG
        );
        assert_eq!(
            sw_client_connect_ex(
                handle,
                &valid_cfg,
                (&huge as *const u32).cast::<SwClientCallbacksEx>(),
                std::ptr::null_mut()
            ),
            SW_ERR_INVALID_ARG
        );

        // Diagnostics struct_size guard (4-byte truncated buffer)
        let mut diag_small: u32 = (std::mem::size_of::<SwClientDiagnostics>() - 1) as u32;
        assert_eq!(
            sw_client_get_diagnostics(
                handle,
                (&mut tiny_zero as *mut u32).cast::<SwClientDiagnostics>()
            ),
            SW_ERR_INVALID_ARG
        );
        assert_eq!(
            sw_client_get_diagnostics(
                handle,
                (&mut diag_small as *mut u32).cast::<SwClientDiagnostics>()
            ),
            SW_ERR_INVALID_ARG
        );
        assert_eq!(
            sw_client_get_diagnostics(
                handle,
                (&mut huge as *mut u32).cast::<SwClientDiagnostics>()
            ),
            SW_ERR_INVALID_ARG
        );

        // Invalid UTF-8 string check
        let bad_utf8: [u8; 3] = [0xFF, 0xFE, 0x00];
        let bad_cfg = SwConnectConfig {
            direct_host_utf8: bad_utf8.as_ptr().cast::<c_char>(),
            ..SwConnectConfig::default()
        };
        assert_eq!(
            sw_client_connect_ex(handle, &bad_cfg, std::ptr::null(), std::ptr::null_mut()),
            SW_ERR_INVALID_FORMAT
        );

        // All endpoints empty -> SW_ERR_INVALID_ARG
        let empty_cfg = SwConnectConfig::default();
        assert_eq!(
            sw_client_connect_ex(handle, &empty_cfg, std::ptr::null(), std::ptr::null_mut()),
            SW_ERR_INVALID_ARG
        );

        // Unconnected calls return SW_ERR_NOT_CONNECTED
        assert_eq!(sw_client_reconnect(handle), SW_ERR_NOT_CONNECTED);
        assert_eq!(sw_client_pull_clipboard_files(handle), SW_ERR_NOT_CONNECTED);
        assert_eq!(sw_client_cancel_file_transfer(handle), SW_ERR_NOT_CONNECTED);

        // Valid diagnostics when disconnected
        let mut diag = SwClientDiagnostics::default();
        assert_eq!(sw_client_get_diagnostics(handle, &mut diag), SW_OK);
        assert_eq!(
            diag.struct_size,
            std::mem::size_of::<SwClientDiagnostics>() as u32
        );
        assert_eq!(diag.connection_state, SW_CONN_DISCONNECTED);

        sw_client_destroy(handle);
    }
}

#[test]
fn connect_ex_direct_psk_auth_and_reject_wrong_secret() {
    const PSK: &str = "psk-test-26";
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (port, server_handle) = rt.block_on(async {
        let sock = bind_udp_socket("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let port = sock.local_addr().unwrap().port();
        let h = tokio::spawn(async move {
            let sess = accept_client_with_secret(
                sock,
                VideoCodec::Hevc,
                1920,
                1080,
                60,
                20_000,
                PSK,
            )
            .await
            .expect("server accepts valid PSK client");
            let mut rx = vec![0u8; 2048];
            let _ = tokio::time::timeout(Duration::from_millis(600), sess.recv_packet(&mut rx))
                .await;
        });
        (port, h)
    });

    let ctx = Box::new(TestCtx::default());
    let ctx_ptr = &*ctx as *const TestCtx as *mut c_void;
    let handle = sw_client_create();
    let host_c = CString::new("127.0.0.1").unwrap();
    let wrong_secret = CString::new("wrong-psk-999").unwrap();
    let empty_secret = CString::new("").unwrap();
    let right_secret = CString::new(PSK).unwrap();
    let cbs = SwClientCallbacksEx {
        on_connection_state: Some(on_conn_state),
        ..SwClientCallbacksEx::default()
    };

    unsafe {
        // 1. Wrong PSK rejected
        let bad_cfg = SwConnectConfig {
            direct_port: port,
            direct_host_utf8: host_c.as_ptr(),
            secret_utf8: wrong_secret.as_ptr(),
            connect_timeout_ms: 1000,
            ..SwConnectConfig::default()
        };
        assert_eq!(
            sw_client_connect_ex(handle, &bad_cfg, &cbs, ctx_ptr),
            SW_ERR_CONNECT_FAILED
        );

        // 2. Empty PSK rejected
        let empty_cfg = SwConnectConfig {
            direct_port: port,
            direct_host_utf8: host_c.as_ptr(),
            secret_utf8: empty_secret.as_ptr(),
            connect_timeout_ms: 1000,
            ..SwConnectConfig::default()
        };
        assert_eq!(
            sw_client_connect_ex(handle, &empty_cfg, &cbs, ctx_ptr),
            SW_ERR_CONNECT_FAILED
        );

        ctx.conn_events.lock().unwrap().clear();

        // 3. Correct PSK connects cleanly and fires CONNECTING -> CONNECTED
        let ok_cfg = SwConnectConfig {
            direct_port: port,
            direct_host_utf8: host_c.as_ptr(),
            secret_utf8: right_secret.as_ptr(),
            connect_timeout_ms: 2000,
            ..SwConnectConfig::default()
        };
        assert_eq!(sw_client_connect_ex(handle, &ok_cfg, &cbs, ctx_ptr), SW_OK);

        let events = ctx.conn_events.lock().unwrap().clone();
        assert!(
            events.len() >= 2
                && events[0].0 == SW_CONN_CONNECTING
                && events[1].0 == SW_CONN_CONNECTED,
            "expected CONNECTING -> CONNECTED, got {:?}",
            events
        );

        sw_client_destroy(handle);
    }
    rt.block_on(server_handle).unwrap();
}

#[test]
fn relay_csv_filters_out_ipv6_endpoints_strictly() {
    let mixed: Vec<SocketAddr> = vec![
        "[::1]:19851".parse().unwrap(),
        "127.0.0.1:19851".parse().unwrap(),
        "[2001:db8::1]:19851".parse().unwrap(),
        "10.0.0.5:19851".parse().unwrap(),
    ];
    let filtered = filter_ipv4_relays(mixed);
    assert_eq!(
        filtered,
        vec![
            "127.0.0.1:19851".parse::<SocketAddr>().unwrap(),
            "10.0.0.5:19851".parse::<SocketAddr>().unwrap(),
        ]
    );
    assert!(filtered.iter().all(SocketAddr::is_ipv4));

    // Async resolve_ipv4_endpoints + filter_ipv4_relays on mixed CSV
    let rt = tokio::runtime::Runtime::new().unwrap();
    let raw_relays =
        parse_relay_raw_list("[::1]:19851, 127.0.0.1:19851, [2001:db8::1]:19851");
    let resolved_relays =
        rt.block_on(async { filter_ipv4_relays(resolve_ipv4_endpoints(&raw_relays).await) });
    assert_eq!(
        resolved_relays,
        vec!["127.0.0.1:19851".parse::<SocketAddr>().unwrap()]
    );

    // Dual-stack direct endpoint formatting supports both IPv4 and bare/bracketed IPv6
    let raw_direct = parse_direct_raw_list("::1, [2001:db8::1]:20000, 127.0.0.1", 19850);
    assert_eq!(
        raw_direct,
        vec![
            "[::1]:19850".to_string(),
            "[2001:db8::1]:20000".to_string(),
            "127.0.0.1:19850".to_string(),
        ]
    );
    let dual_resolved =
        rt.block_on(async { resolve_endpoints_dual_stack(&raw_direct).await });
    assert!(dual_resolved.iter().any(SocketAddr::is_ipv6));
    assert!(dual_resolved.iter().any(SocketAddr::is_ipv4));
}

#[test]
fn reconfig_stream_and_diagnostics_roundtrip() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (port, server_handle) = rt.block_on(async {
        let sock = bind_udp_socket("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let port = sock.local_addr().unwrap().port();
        let h = tokio::spawn(async move {
            let sess = accept_client_with_capabilities(
                sock,
                None,
                "",
                HostCapabilities {
                    default_codec: VideoCodec::Av1,
                    supports_av1: true,
                    supports_hevc: true,
                    supports_yuv444: true,
                },
                2560,
                1440,
                144,
                30_000,
            )
            .await
            .unwrap();

            let mut rx = vec![0u8; 2048];
            let mut got_reconfig = false;
            for _ in 0..20 {
                if let Ok(Ok((hdr, body))) =
                    tokio::time::timeout(Duration::from_millis(250), sess.recv_packet(&mut rx))
                        .await
                {
                    if hdr.kind == PacketKind::ControlReconfig {
                        let rc = ControlReconfig::decode(&body).unwrap();
                        if rc.target_width == 1920 && rc.target_height == 1080 {
                            assert_eq!(body.len(), ControlReconfig::ENCODED_LEN);
                            assert_eq!(rc.target_fps, 120);
                            assert_eq!(rc.target_bitrate_kbps, 25_000);
                            assert_eq!(rc.ars_mode, 2);
                            assert_eq!(rc.chroma_mode, SW_CHROMA_YUV444);
                            assert!(rc.force_keyframe);
                            got_reconfig = true;
                            break;
                        }
                    } else if hdr.kind == PacketKind::Ping {
                        let _ = sess.send_packet(PacketKind::Pong, 0, &body).await;
                    }
                }
            }
            assert!(got_reconfig, "host must receive exact 16B ControlReconfig");

            // Send video frame with YUV444 | PRIVACY_CURTAIN_ACTIVE | CAPTURE_WGC_GPU
            let payload = vec![0x33u8; 2048];
            for fid in 1..=3 {
                sess.send_video_frame(
                    fid,
                    VideoCodec::Av1,
                    frame_flags::KEYFRAME
                        | frame_flags::YUV444
                        | frame_flags::PRIVACY_CURTAIN_ACTIVE
                        | frame_flags::CAPTURE_WGC_GPU,
                    1920,
                    1080,
                    now_us(),
                    &payload,
                    100,
                )
                .await
                .unwrap();
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        });
        (port, h)
    });

    let ctx = Box::new(TestCtx::default());
    let ctx_ptr = &*ctx as *const TestCtx as *mut c_void;
    let handle = sw_client_create();
    let host_c = CString::new("127.0.0.1").unwrap();
    let cfg = SwConnectConfig {
        direct_port: port,
        direct_host_utf8: host_c.as_ptr(),
        preferred_codec: VideoCodec::Av1 as u8,
        target_fps: 144,
        prefer_yuv444: true,
        ..SwConnectConfig::default()
    };
    let cbs = SwClientCallbacksEx {
        on_video_frame: Some(on_video),
        ..SwClientCallbacksEx::default()
    };

    unsafe {
        assert_eq!(sw_client_connect_ex(handle, &cfg, &cbs, ctx_ptr), SW_OK);

        // Invalid reconfig params rejected
        assert_eq!(
            sw_client_reconfig_stream(handle, 1920, 1080, 60, 10_000, false, 9, false),
            SW_ERR_INVALID_FORMAT
        );
        assert_eq!(
            sw_client_reconfig_stream(handle, 320, 240, 60, 10_000, false, 0, false),
            SW_ERR_INVALID_ARG
        );

        // Valid 16B reconfig
        assert_eq!(
            sw_client_reconfig_stream(
                handle,
                1920,
                1080,
                120,
                25_000,
                true,
                SW_CHROMA_YUV444,
                true
            ),
            SW_OK
        );

        for _ in 0..50 {
            if ctx.video_rx.load(Ordering::Relaxed) >= 3 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        let mut diag = SwClientDiagnostics::default();
        assert_eq!(sw_client_get_diagnostics(handle, &mut diag), SW_OK);
        assert_eq!(diag.struct_size, 80);
        assert_eq!(diag.connection_state, SW_CONN_CONNECTED);
        assert_eq!(diag.route_mode, SW_ROUTE_DIRECT_LAN);
        assert_eq!(diag.width, 1920);
        assert_eq!(diag.height, 1080);
        assert_eq!(diag.codec, VideoCodec::Av1 as u8);
        assert_eq!(diag.is_yuv444, 1);
        assert_eq!(diag.privacy_curtain_active, 1);
        assert_eq!(diag.capture_backend, SW_CAPTURE_BACKEND_WGC);
        assert!(diag.video_frames >= 3);
        assert!(diag.actual_fps_x10 > 0);
        assert_eq!(diag.dropped_frames, 0);

        sw_client_destroy(handle);
    }
    rt.block_on(server_handle).unwrap();
}

#[test]
fn auto_reconnect_backoff_state_machine_and_manual_reconnect() {
    // 1. Deterministic exponential backoff & stall timeout checks
    let expected_secs = [1, 2, 4, 8, 8, 8];
    for (attempt, &secs) in expected_secs.iter().enumerate() {
        assert_eq!(
            reconnect_backoff(attempt as u32),
            Duration::from_secs(secs)
        );
    }
    assert_eq!(rtt_scaled_net_stall_timeout(0), Duration::from_millis(4500));
    assert_eq!(
        rtt_scaled_net_stall_timeout(500),
        Duration::from_millis(6000)
    );
    assert_eq!(
        rtt_scaled_net_stall_timeout(2000),
        Duration::from_millis(7500)
    );

    // 2. End-to-end reconnect: Server 1 -> Server 2 on same port, preserving clarity_lock,
    //    prefer_yuv444, download_dir, and monotonic mic_seq!
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (port, s1_ready_rx, s2_done_handle) = rt.block_on(async {
        let sock1 = bind_udp_socket("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let port = sock1.local_addr().unwrap().port();
        let (tx_s1_done, rx_s1_done) = tokio::sync::oneshot::channel::<()>();

        let h = tokio::spawn(async move {
            // Server 1 accepts initial session and records mic_seq #1
            let sess1 = accept_client_with_capabilities(
                sock1.clone(),
                None,
                "reconn-psk",
                HostCapabilities {
                    default_codec: VideoCodec::Hevc,
                    supports_av1: false,
                    supports_hevc: true,
                    supports_yuv444: true,
                },
                1920,
                1080,
                60,
                20_000,
            )
            .await
            .unwrap();

            let mut rx = vec![0u8; 2048];
            let mut seq1 = 0u32;
            for _ in 0..30 {
                if let Ok(Ok((hdr, body))) =
                    tokio::time::timeout(Duration::from_millis(150), sess1.recv_packet(&mut rx))
                        .await
                {
                    if hdr.kind == PacketKind::MicAudioFrame {
                        let ap = AudioFramePacket::decode(&body).unwrap();
                        seq1 = ap.seq;
                        break;
                    } else if hdr.kind == PacketKind::Ping {
                        let _ = sess1.send_packet(PacketKind::Pong, 0, &body).await;
                    }
                }
            }
            assert!(seq1 >= 1, "Server 1 must receive mic frame before reconnect");

            // Shut down Server 1 and bring up Server 2 on the exact same port!
            drop(sess1);
            drop(sock1);
            let _ = tx_s1_done.send(());

            let sock2 = bind_udp_socket(SocketAddr::new(
                IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                port,
            ))
            .await
            .unwrap();
            let sess2 = accept_client_with_capabilities(
                sock2,
                None,
                "reconn-psk",
                HostCapabilities {
                    default_codec: VideoCodec::Hevc,
                    supports_av1: false,
                    supports_hevc: true,
                    supports_yuv444: true,
                },
                1920,
                1080,
                60,
                20_000,
            )
            .await
            .unwrap();

            let mut got_init_rc = false;
            let mut seq2 = 0u32;
            for _ in 0..40 {
                if let Ok(Ok((hdr, body))) =
                    tokio::time::timeout(Duration::from_millis(150), sess2.recv_packet(&mut rx))
                        .await
                {
                    if hdr.kind == PacketKind::ControlReconfig {
                        let rc = ControlReconfig::decode(&body).unwrap();
                        if rc.force_keyframe && rc.request_cursor_shape {
                            assert_eq!(rc.ars_mode, 2, "clarity_lock must survive reconnect");
                            assert_eq!(
                                rc.chroma_mode, SW_CHROMA_YUV444,
                                "prefer_yuv444 must survive reconnect"
                            );
                            got_init_rc = true;
                        }
                    } else if hdr.kind == PacketKind::MicAudioFrame {
                        let ap = AudioFramePacket::decode(&body).unwrap();
                        seq2 = ap.seq;
                    } else if hdr.kind == PacketKind::Ping {
                        let _ = sess2.send_packet(PacketKind::Pong, 0, &body).await;
                    }
                    if got_init_rc && seq2 > seq1 {
                        break;
                    }
                }
            }
            assert!(got_init_rc, "Server 2 must receive initial 16B ControlReconfig");
            assert!(
                seq2 > seq1,
                "mic_seq must remain strictly monotonic across reconnect ({seq1} -> {seq2})"
            );
        });
        (port, rx_s1_done, h)
    });

    let dl_dir = unique_temp_dir("reconn_dl");
    let _dl_cleanup = TempDirCleanup(dl_dir.clone());
    let dl_c = CString::new(dl_dir.to_string_lossy().as_ref()).unwrap();

    let ctx = Box::new(TestCtx::default());
    let ctx_ptr = &*ctx as *const TestCtx as *mut c_void;
    let handle = sw_client_create();
    let host_c = CString::new("127.0.0.1").unwrap();
    let secret_c = CString::new("reconn-psk").unwrap();
    let cfg = SwConnectConfig {
        direct_port: port,
        direct_host_utf8: host_c.as_ptr(),
        secret_utf8: secret_c.as_ptr(),
        clarity_lock: true,
        prefer_yuv444: true,
        enable_auto_reconnect: true,
        connect_timeout_ms: 2000,
        ..SwConnectConfig::default()
    };
    let cbs = SwClientCallbacksEx {
        on_connection_state: Some(on_conn_state),
        ..SwClientCallbacksEx::default()
    };

    unsafe {
        assert_eq!(sw_client_set_download_dir(handle, dl_c.as_ptr()), SW_OK);
        assert_eq!(sw_client_connect_ex(handle, &cfg, &cbs, ctx_ptr), SW_OK);

        // Send speech PCM frame #1 to Server 1
        let speech = vec![3000i16; 480];
        assert_eq!(
            sw_client_send_mic_pcm(handle, 48_000, 1, speech.as_ptr(), speech.len()),
            SW_OK
        );

        // Wait until Server 1 has shut down and Server 2 is bound
        rt.block_on(s1_ready_rx).unwrap();
        std::thread::sleep(Duration::from_millis(60));

        // Trigger immediate manual reconnect (0ms initial backoff)
        assert_eq!(sw_client_reconnect(handle), SW_OK);

        // Wait for RECONNECTING -> CONNECTED transition
        let mut reconnected = false;
        for _ in 0..80 {
            let evs = ctx.conn_events.lock().unwrap();
            if let Some(pos) = evs.iter().position(|e| e.0 == SW_CONN_RECONNECTING) {
                if evs[pos + 1..].iter().any(|e| e.0 == SW_CONN_CONNECTED) {
                    reconnected = true;
                    break;
                }
            }
            drop(evs);
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(reconnected, "client must emit RECONNECTING -> CONNECTED");

        let mut diag = SwClientDiagnostics::default();
        assert_eq!(sw_client_get_diagnostics(handle, &mut diag), SW_OK);
        assert!(diag.reconnect_attempts >= 1);
        assert_eq!(diag.connection_state, SW_CONN_CONNECTED);

        // Download dir preserved across reconnect
        let preserved_dl = (&*handle).download_dir.read().unwrap().clone();
        assert_eq!(preserved_dl, fs::canonicalize(&dl_dir).unwrap());

        // Send speech PCM frame #2 to Server 2 -> mic_seq strictly monotonic
        assert_eq!(
            sw_client_send_mic_pcm(handle, 48_000, 1, speech.as_ptr(), speech.len()),
            SW_OK
        );
    }
    rt.block_on(s2_done_handle).unwrap();

    // 3. Verify calling sw_client_disconnect during reconnect backoff exits cleanly in <200ms!
    unsafe {
        // Trigger reconnect against now-closed port so pump enters backoff wait
        (&*handle)
            .saved_config
            .write()
            .unwrap()
            .as_mut()
            .unwrap()
            .connect_timeout = Duration::from_millis(500);
        assert_eq!(sw_client_reconnect(handle), SW_OK);
        std::thread::sleep(Duration::from_millis(60));
        let t0 = Instant::now();
        sw_client_disconnect(handle);
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_millis(200),
            "disconnect during reconnect must abort immediately, took {:?}",
            elapsed
        );
        sw_client_destroy(handle);
    }
}

#[test]
fn background_relay_to_direct_sw5u_upgrade_and_failure_isolation() {
    const SECRET: &str = "b26-ffi-upg-psk";
    const HOST_ID: &str = "host-ffi-upg-01";

    let rt = tokio::runtime::Runtime::new().unwrap();
    let (relay_addr, host_direct_addr, host_task, relay_task) = rt.block_on(async {
        let relay_sock = bind_udp_socket("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let relay_addr = relay_sock.local_addr().unwrap();
        // Mini sw-relay that injects realistic 50ms WAN RTT on relayed traffic so loopback
        // direct (<5ms) genuinely satisfies `should_commit_direct_upgrade(relay_rtt, direct_rtt)`.
        let relay_task = tokio::spawn(async move {
            let mut host_map: HashMap<u64, SocketAddr> = HashMap::new();
            let mut routes: HashMap<u64, (SocketAddr, SocketAddr)> = HashMap::new();
            let mut next_tok: u64 = 900;
            let mut buf = vec![0u8; 4096];
            loop {
                let Ok((n, from)) = relay_sock.recv_from(&mut buf).await else {
                    break;
                };
                let raw = &buf[..n];
                if let Some((tok, payload)) = parse_relay_forward(raw) {
                    if let Some(&(h_addr, c_addr)) = routes.get(&tok) {
                        let target = if from == h_addr { c_addr } else { h_addr };
                        let mut out = Vec::with_capacity(payload.len() + 16);
                        wrap_relay_forward(tok, payload, &mut out);
                        let s = relay_sock.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(30)).await;
                            let _ = s.send_to(&out, target).await;
                        });
                    }
                    continue;
                }
                if let Ok(msg) = RelayMessage::decode(raw) {
                    match msg {
                        RelayMessage::HostRegister { host_id_hash, .. } => {
                            host_map.insert(host_id_hash, from);
                            let mut ack = Vec::new();
                            RelayMessage::HostRegisterAck {
                                observed_ip: [127, 0, 0, 1],
                                observed_port: from.port(),
                            }
                            .encode(&mut ack);
                            let _ = relay_sock.send_to(&ack, from).await;
                        }
                        RelayMessage::ClientDial { host_id_hash, .. } => {
                            let mut resp = Vec::new();
                            if let Some(&h_addr) = host_map.get(&host_id_hash) {
                                let tok = next_tok;
                                next_tok += 1;
                                routes.insert(tok, (h_addr, from));
                                RelayMessage::DialResponse {
                                    status: DialStatus::Ok,
                                    route_token: tok,
                                    peer_ip: [0, 0, 0, 0],
                                    peer_port: 0,
                                }
                                .encode(&mut resp);
                            } else {
                                RelayMessage::DialResponse {
                                    status: DialStatus::HostOffline,
                                    route_token: 0,
                                    peer_ip: [0, 0, 0, 0],
                                    peer_port: 0,
                                }
                                .encode(&mut resp);
                            }
                            let _ = relay_sock.send_to(&resp, from).await;
                        }
                        _ => {}
                    }
                }
            }
        });

        let host_sock = bind_udp_socket("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let host_direct_addr = host_sock.local_addr().unwrap();
        let host_relay_cfg = HostRelayConfig {
            relay_addrs: vec![relay_addr],
            relay_hostnames: Vec::new(),
            host_id: HOST_ID.to_string(),
            secret: SECRET.to_string(),
        };

        let host_sock_clone = host_sock.clone();
        let cfg_clone = host_relay_cfg.clone();
        let host_task = tokio::spawn(async move {
            let s1 = accept_client_with_capabilities(
                host_sock_clone.clone(),
                Some(&cfg_clone),
                SECRET,
                HostCapabilities::from_codec(VideoCodec::Hevc),
                1920,
                1080,
                60,
                20_000,
            )
            .await
            .expect("host accept relay session");
            assert_eq!(s1.route_mode(), RouteMode::PublicRelay);

            let mut buf = [0u8; 4096];
            let pending = loop {
                match tokio::time::timeout(
                    Duration::from_secs(5),
                    s1.recv_packet_host_dual_stack(&mut buf, Some(&cfg_clone), None),
                )
                .await
                .expect("host recv timeout waiting for SW5U upgrade")
                .expect("host recv")
                {
                    HostRecvEvent::Packet(hdr, body) => {
                        if hdr.kind == PacketKind::Ping {
                            let _ = s1.send_packet(PacketKind::Pong, 0, &body).await;
                        }
                    }
                    HostRecvEvent::NewHandshake(p) => break p,
                }
            };
            assert_eq!(pending.route_mode(), RouteMode::DirectLan);

            let s2 = complete_pending_host_handshake_with_capabilities(
                host_sock_clone,
                pending,
                SECRET,
                HostCapabilities::from_codec(VideoCodec::Hevc),
                1920,
                1080,
                60,
                20_000,
            )
            .await
            .expect("complete direct upgrade");
            assert_eq!(s2.route_mode(), RouteMode::DirectLan);

            // Answer pings on upgraded direct session
            for _ in 0..10 {
                if let Ok(Ok((hdr, body))) =
                    tokio::time::timeout(Duration::from_millis(120), s2.recv_packet(&mut buf))
                        .await
                {
                    if hdr.kind == PacketKind::Ping {
                        let _ = s2.send_packet(PacketKind::Pong, 0, &body).await;
                        break;
                    }
                }
            }
        });

        tokio::time::sleep(Duration::from_millis(80)).await;
        (relay_addr, host_direct_addr, host_task, relay_task)
    });

    let ctx = Box::new(TestCtx::default());
    let ctx_ptr = &*ctx as *const TestCtx as *mut c_void;
    let handle = sw_client_create();
    unsafe {
        let client = &*handle;
        client
            .test_overrides
            .upgrade_initial_delay_ms
            .store(120, Ordering::Relaxed);
        client
            .test_overrides
            .upgrade_backoff_ms
            .store(120, Ordering::Relaxed);
    }

    // Start via relay only (unreachable direct dummy at initial connect), then inject real
    // direct hint to simulate initial relay fallback followed by background SW5U upgrade!
    let relay_c = CString::new(relay_addr.to_string()).unwrap();
    let host_id_c = CString::new(HOST_ID).unwrap();
    let secret_c = CString::new(SECRET).unwrap();
    let unreachable_c = CString::new("127.0.0.1:1").unwrap();
    let cbs = SwClientCallbacksEx {
        on_connection_state: Some(on_conn_state),
        ..SwClientCallbacksEx::default()
    };

    unsafe {
        let cfg = SwConnectConfig {
            direct_port: 1,
            direct_host_utf8: unreachable_c.as_ptr(),
            relay_csv_utf8: relay_c.as_ptr(),
            host_id_utf8: host_id_c.as_ptr(),
            secret_utf8: secret_c.as_ptr(),
            enable_relay_upgrade: true,
            force_relay_only: false,
            connect_timeout_ms: 4000,
            ..SwConnectConfig::default()
        };
        assert_eq!(sw_client_connect_ex(handle, &cfg, &cbs, ctx_ptr), SW_OK);

        // Initial connection must be PublicRelay
        let mut diag = SwClientDiagnostics::default();
        assert_eq!(sw_client_get_diagnostics(handle, &mut diag), SW_OK);
        assert_eq!(diag.route_mode, SW_ROUTE_PUBLIC_RELAY);
        assert_eq!(diag.relay_upgrade_count, 0);

        // First probe against unreachable 127.0.0.1:1 must fail silently with ZERO disruption!
        std::thread::sleep(Duration::from_millis(280));
        assert_eq!(sw_client_get_diagnostics(handle, &mut diag), SW_OK);
        assert_eq!(diag.connection_state, SW_CONN_CONNECTED);
        assert_eq!(diag.route_mode, SW_ROUTE_PUBLIC_RELAY);
        assert_eq!(diag.relay_upgrade_count, 0);

        // Second probe against REAL host_direct_addr with WRONG PSK must also fail silently
        // with ZERO host preemption and ZERO relay disruption!
        {
            let client = &*handle;
            let mut sc = client.saved_config.write().unwrap();
            let cfg_mut = sc.as_mut().unwrap();
            cfg_mut.raw_direct = vec![host_direct_addr.to_string()];
            cfg_mut.secret = "wrong-psk-upgrade-probe".to_string();
        }
        std::thread::sleep(Duration::from_millis(320));
        assert_eq!(sw_client_get_diagnostics(handle, &mut diag), SW_OK);
        assert_eq!(diag.connection_state, SW_CONN_CONNECTED);
        assert_eq!(diag.route_mode, SW_ROUTE_PUBLIC_RELAY);
        assert_eq!(diag.relay_upgrade_count, 0);

        // Restore valid PSK -> background SW5U probe upgrades seamlessly to DirectLan!
        {
            let client = &*handle;
            let mut sc = client.saved_config.write().unwrap();
            sc.as_mut().unwrap().secret = SECRET.to_string();
        }

        let mut upgraded = false;
        for _ in 0..80 {
            assert_eq!(sw_client_get_diagnostics(handle, &mut diag), SW_OK);
            if diag.route_mode == SW_ROUTE_DIRECT_LAN && diag.relay_upgrade_count >= 1 {
                upgraded = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            upgraded,
            "expected seamless SW5U upgrade to DirectLan, got route={} count={}",
            diag.route_mode, diag.relay_upgrade_count
        );

        let events = ctx.conn_events.lock().unwrap().clone();
        assert!(
            events.iter().any(|&(st, rt, rsn)| {
                st == SW_CONN_CONNECTED
                    && rt == SW_ROUTE_DIRECT_LAN
                    && rsn == SW_CONN_REASON_RELAY_UPGRADED
            }),
            "must fire SW_CONN_REASON_RELAY_UPGRADED, got {:?}",
            events
        );

        sw_client_destroy(handle);
    }

    rt.block_on(host_task).unwrap();
    relay_task.abort();
}

#[test]
fn clipboard_image_png_bidirectional_and_limits() {
    let mut client_png = Vec::with_capacity(3200);
    client_png.extend_from_slice(&PNG_MAGIC);
    client_png.resize(3200, 0x42);

    let mut host_png = Vec::with_capacity(2800);
    host_png.extend_from_slice(&PNG_MAGIC);
    host_png.resize(2800, 0x77);

    let host_png_tx = host_png.clone();
    let expected_client_png = client_png.clone();

    let rt = tokio::runtime::Runtime::new().unwrap();
    let (port, server_handle) = rt.block_on(async move {
        let sock = bind_udp_socket("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let port = sock.local_addr().unwrap().port();
        let h = tokio::spawn(async move {
            let sess = accept_client(sock, VideoCodec::Hevc, 1920, 1080, 60, 20_000)
                .await
                .unwrap();

            // 1. Send PNG chunks Host -> Client
            let chunks = split_clipboard_image(99, &host_png_tx).unwrap();
            let mut cbuf = Vec::new();
            for c in chunks {
                cbuf.clear();
                c.encode(&mut cbuf);
                sess.send_packet(PacketKind::ClipboardImage, 0, &cbuf)
                    .await
                    .unwrap();
            }

            // 2. Receive PNG chunks Client -> Host and reassemble
            let mut asm = ClipboardImageAssembler::new();
            let mut rx = vec![0u8; 4096];
            let mut got_png = None;
            for _ in 0..40 {
                if let Ok(Ok((hdr, body))) =
                    tokio::time::timeout(Duration::from_millis(200), sess.recv_packet(&mut rx))
                        .await
                {
                    if hdr.kind == PacketKind::ClipboardImage {
                        let chunk = ClipboardImageChunk::decode(&body).unwrap();
                        if let Ok(Some(done)) = asm.push_chunk(&chunk) {
                            got_png = Some(done.png_bytes);
                            break;
                        }
                    }
                }
            }
            assert_eq!(got_png, Some(expected_client_png));
        });
        (port, h)
    });

    let ctx = Box::new(TestCtx::default());
    let ctx_ptr = &*ctx as *const TestCtx as *mut c_void;
    let handle = sw_client_create();
    let host_c = CString::new("127.0.0.1").unwrap();
    let cfg = SwConnectConfig {
        direct_port: port,
        direct_host_utf8: host_c.as_ptr(),
        ..SwConnectConfig::default()
    };
    let cbs = SwClientCallbacksEx {
        on_clipboard_image_png: Some(on_clip_img),
        ..SwClientCallbacksEx::default()
    };

    unsafe {
        assert_eq!(sw_client_connect_ex(handle, &cfg, &cbs, ctx_ptr), SW_OK);

        // Reject non-PNG magic (-6) and > 4 MiB (-5)
        let bad_magic = [0x01u8; 32];
        assert_eq!(
            sw_client_send_clipboard_image_png(handle, bad_magic.as_ptr(), bad_magic.len()),
            SW_ERR_INVALID_FORMAT
        );
        assert_eq!(
            sw_client_send_clipboard_image_png(
                handle,
                client_png.as_ptr(),
                CLIPBOARD_IMAGE_MAX_BYTES + 1
            ),
            SW_ERR_TOO_LARGE
        );

        // Valid PNG Client -> Host
        assert_eq!(
            sw_client_send_clipboard_image_png(handle, client_png.as_ptr(), client_png.len()),
            SW_OK
        );

        // Wait for Host -> Client PNG callback
        for _ in 0..50 {
            if !ctx.clip_images.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let rx_imgs = ctx.clip_images.lock().unwrap().clone();
        assert_eq!(rx_imgs.len(), 1);
        assert_eq!(rx_imgs[0], host_png);

        sw_client_destroy(handle);
    }
    rt.block_on(server_handle).unwrap();
}

#[test]
fn file_transfer_upload_download_cancel_and_path_traversal_guards() {
    let work_dir = unique_temp_dir("ft_work");
    let _work_cleanup = TempDirCleanup(work_dir.clone());
    let dl_dir = work_dir.join("downloads");
    let host_rx_dir = work_dir.join("host_rx");
    let host_tx_dir = work_dir.join("host_tx");
    fs::create_dir_all(&dl_dir).unwrap();
    fs::create_dir_all(&host_rx_dir).unwrap();
    fs::create_dir_all(&host_tx_dir).unwrap();

    // Prepare upload file, download file, and cancel-in-flight partial download
    let up_file = work_dir.join("client_upload.txt");
    let up_bytes: Vec<u8> = (0..6000u32).map(|i| (i % 251) as u8).collect();
    fs::write(&up_file, &up_bytes).unwrap();

    let dn_file = host_tx_dir.join("host_download.bin");
    let dn_bytes: Vec<u8> = (0..5000u32).map(|i| ((i * 7) % 251) as u8).collect();
    fs::write(&dn_file, &dn_bytes).unwrap();

    let handle = sw_client_create();

    // 1. Path traversal & invalid path guards
    unsafe {
        let rel_c = CString::new("relative/downloads").unwrap();
        let trav_c = CString::new(format!("{}/../escape", dl_dir.display())).unwrap();
        let missing_c =
            CString::new(work_dir.join("does_not_exist.bin").to_string_lossy().as_ref())
                .unwrap();
        assert_eq!(sw_client_set_download_dir(handle, rel_c.as_ptr()), SW_ERR_PATH_REJECTED);
        assert_eq!(sw_client_set_download_dir(handle, trav_c.as_ptr()), SW_ERR_PATH_REJECTED);
        assert_eq!(sw_client_send_file(handle, trav_c.as_ptr()), SW_ERR_PATH_REJECTED);
        assert_eq!(sw_client_send_file(handle, missing_c.as_ptr()), SW_ERR_PATH_REJECTED);

        let dl_c = CString::new(dl_dir.to_string_lossy().as_ref()).unwrap();
        assert_eq!(sw_client_set_download_dir(handle, dl_c.as_ptr()), SW_OK);
    }

    // 2. Full bidirectional upload + download + PullClipboardFiles + Cancel (.swpart cleanup)
    let host_rx_dir_clone = host_rx_dir.clone();
    let dn_file_clone = dn_file.clone();
    let up_bytes_expected = up_bytes.clone();

    let rt = tokio::runtime::Runtime::new().unwrap();
    let (port, cancel_ready_rx, server_handle) = rt.block_on(async move {
        let sock = bind_udp_socket("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let port = sock.local_addr().unwrap().port();
        let (tx_cancel_ready, rx_cancel_ready) = tokio::sync::oneshot::channel::<()>();
        let mut tx_cancel_ready = Some(tx_cancel_ready);

        let h = tokio::spawn(async move {
            let sess = accept_client(sock, VideoCodec::Hevc, 1920, 1080, 60, 20_000)
                .await
                .unwrap();
            let mut host_rx = FileReceiver::new(host_rx_dir_clone.clone());
            let mut host_tx = FileSender::new(TransferDirection::HostToClient, "client");
            let mut rx = vec![0u8; 4096];
            let mut upload_done = false;
            let mut got_pull_action = false;
            let mut started_download = false;
            let mut download_done = false;
            let mut sent_cancel_offer = false;
            let mut got_cancel_from_client = false;

            let deadline = Instant::now() + Duration::from_secs(8);
            while Instant::now() < deadline && !got_cancel_from_client {
                let step = host_tx.poll_outbound(Instant::now(), RouteMode::DirectLan, 5, false);
                if !step.packets.is_empty() {
                    send_ft_packets(&sess, &step.packets).await;
                }

                if let Ok(Ok((hdr, body))) =
                    tokio::time::timeout(Duration::from_millis(15), sess.recv_packet(&mut rx))
                        .await
                {
                    match hdr.kind {
                        PacketKind::SystemAction => {
                            if body.first()
                                == Some(&(RemoteSystemAction::PullClipboardFiles as u8))
                            {
                                got_pull_action = true;
                                if !started_download {
                                    started_download = true;
                                    let s = host_tx.enqueue_files(vec![dn_file_clone.clone()]);
                                    if !s.packets.is_empty() {
                                        send_ft_packets(&sess, &s.packets).await;
                                    }
                                }
                            }
                        }
                        PacketKind::FileTransfer => {
                            let pkt = FileTransferPacket::decode(&body).unwrap();
                            match &pkt {
                                FileTransferPacket::Offer { transfer_id, .. }
                                | FileTransferPacket::Chunk { transfer_id, .. }
                                    if !is_host_originated(*transfer_id) =>
                                {
                                    let out = host_rx.handle_packet(pkt);
                                    if !out.packets.is_empty() {
                                        send_ft_packets(&sess, &out.packets).await;
                                    }
                                    if let Some(FileReceiverEvent::Completed {
                                        saved_path,
                                        ..
                                    }) = out.event
                                    {
                                        assert_eq!(
                                            fs::read(&saved_path).unwrap(),
                                            up_bytes_expected
                                        );
                                        upload_done = true;
                                    }
                                }
                                FileTransferPacket::Ack {
                                    transfer_id,
                                    status,
                                    ..
                                } if is_host_originated(*transfer_id) => {
                                    let tid = *transfer_id;
                                    let st = *status;
                                    let s = host_tx.on_packet(pkt, Instant::now(), 5);
                                    if !s.packets.is_empty() {
                                        send_ft_packets(&sess, &s.packets).await;
                                    }
                                    if st == FileTransferStatus::Complete {
                                        download_done = true;
                                    }
                                    // Once partial download Offer (tid 0x8000_0099) is Accepted,
                                    // send chunk 0 only (creating `.swpart` on client) and signal cancel!
                                    if tid == (TRANSFER_ID_HOST_BIT | 0x99)
                                        && st == FileTransferStatus::Accept
                                    {
                                        let chunk0 = FileTransferPacket::Chunk {
                                            transfer_id: tid,
                                            chunk_idx: 0,
                                            data: vec![0xAAu8; 1024],
                                        };
                                        send_ft_packets(&sess, &[chunk0]).await;
                                    }
                                }
                                FileTransferPacket::Cancel { transfer_id }
                                    if *transfer_id == (TRANSFER_ID_HOST_BIT | 0x99) =>
                                {
                                    got_cancel_from_client = true;
                                }
                                _ => {}
                            }
                        }
                        _ => {}
                    }
                }

                if upload_done && download_done && !sent_cancel_offer {
                    sent_cancel_offer = true;
                    // Offer a 4-chunk file that will be cancelled mid-flight
                    let partial_offer = FileTransferPacket::Offer {
                        transfer_id: TRANSFER_ID_HOST_BIT | 0x99,
                        total_size: 4096,
                        chunk_size: 1024,
                        total_chunks: 4,
                        sha256: [0x11; 32],
                        file_name: "will_cancel.bin".to_string(),
                    };
                    send_ft_packets(&sess, &[partial_offer]).await;
                    if let Some(tx) = tx_cancel_ready.take() {
                        let _ = tx.send(());
                    }
                }
            }
            assert!(upload_done, "upload must complete");
            assert!(got_pull_action, "PullClipboardFiles action(9) must arrive");
            assert!(download_done, "download must complete");
            assert!(got_cancel_from_client, "host must receive Cancel packet");
        });
        (port, rx_cancel_ready, h)
    });

    let ctx = Box::new(TestCtx::default());
    let ctx_ptr = &*ctx as *const TestCtx as *mut c_void;
    let host_c = CString::new("127.0.0.1").unwrap();
    let cfg = SwConnectConfig {
        direct_port: port,
        direct_host_utf8: host_c.as_ptr(),
        ..SwConnectConfig::default()
    };
    let cbs = SwClientCallbacksEx {
        on_file_transfer_progress: Some(on_ft_progress),
        ..SwClientCallbacksEx::default()
    };

    unsafe {
        assert_eq!(sw_client_connect_ex(handle, &cfg, &cbs, ctx_ptr), SW_OK);

        // Start upload + pull clipboard files
        let up_c = CString::new(up_file.to_string_lossy().as_ref()).unwrap();
        assert_eq!(sw_client_send_file(handle, up_c.as_ptr()), SW_OK);
        assert_eq!(sw_client_pull_clipboard_files(handle), SW_OK);

        // Wait until partial transfer Offer is sent and `.swpart` is created on disk
        rt.block_on(cancel_ready_rx).unwrap();
        let mut saw_swpart = false;
        for _ in 0..40 {
            if fs::read_dir(&dl_dir)
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().ends_with(".swpart"))
            {
                saw_swpart = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(saw_swpart, "partial download must create .swpart before cancel");

        // Cancel mid-flight -> immediately sends Cancel, closes handle, deletes .swpart!
        assert_eq!(sw_client_cancel_file_transfer(handle), SW_OK);
        for _ in 0..40 {
            let any_part = fs::read_dir(&dl_dir)
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().ends_with(".swpart"));
            if !any_part {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !fs::read_dir(&dl_dir)
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().ends_with(".swpart")),
            ".swpart file must be immediately cleaned up on cancel"
        );

        // Verify downloaded file content matches byte-for-byte
        let saved_dn = dl_dir.join("host_download.bin");
        assert_eq!(fs::read(&saved_dn).unwrap(), dn_bytes);

        // Verify progress callbacks observed upload complete, download complete, and cancel
        let evs = ctx.ft_events.lock().unwrap().clone();
        assert!(
            evs.iter()
                .any(|e| e.1 == SW_FT_DIR_UPLOAD && e.2 == SW_FT_STATE_COMPLETED),
            "missing upload COMPLETED callback: {:?}",
            evs
        );
        assert!(
            evs.iter()
                .any(|e| e.1 == SW_FT_DIR_DOWNLOAD && e.2 == SW_FT_STATE_COMPLETED),
            "missing download COMPLETED callback: {:?}",
            evs
        );
        assert!(
            evs.iter()
                .any(|e| e.1 == SW_FT_DIR_DOWNLOAD && e.2 == SW_FT_STATE_CANCELLED),
            "missing download CANCELLED callback: {:?}",
            evs
        );

        sw_client_destroy(handle);
    }
    rt.block_on(server_handle).unwrap();
}

#[test]
fn mic_pcm_dtx_silence_suppression_adpcm_and_monotonic_seq() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (port, server_handle) = rt.block_on(async {
        let sock = bind_udp_socket("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let port = sock.local_addr().unwrap().port();
        let h = tokio::spawn(async move {
            let sess = accept_client(sock, VideoCodec::Hevc, 1920, 1080, 60, 20_000)
                .await
                .unwrap();
            let mut rx = vec![0u8; 2048];
            let mut received: Vec<AudioFramePacket> = Vec::new();
            let deadline = Instant::now() + Duration::from_millis(900);
            while Instant::now() < deadline && received.len() < 2 {
                if let Ok(Ok((hdr, body))) =
                    tokio::time::timeout(Duration::from_millis(120), sess.recv_packet(&mut rx))
                        .await
                {
                    if hdr.kind == PacketKind::MicAudioFrame {
                        assert_eq!(body.len(), 256, "10ms mono IMA-ADPCM frame must be 256B");
                        let pkt = AudioFramePacket::decode(&body).unwrap();
                        assert_eq!(pkt.sample_rate, 48_000);
                        assert_eq!(pkt.channels, 1);
                        assert_eq!(pkt.codec, AudioCodec::ImaAdpcm);
                        assert_eq!(pkt.samples_per_channel, 480);
                        let pcm =
                            decode_ima_adpcm(&pkt.payload, pkt.channels, pkt.samples_per_channel)
                                .unwrap();
                        assert_eq!(pcm.len(), 480);
                        received.push(pkt);
                    }
                }
            }
            assert_eq!(
                received.len(),
                2,
                "only 2 speech frames (1 mono + 1 stereo downmixed) should transmit; silence frames must be suppressed"
            );
            assert_eq!(received[0].seq, 1);
            assert_eq!(received[1].seq, 2);
        });
        (port, h)
    });

    let handle = sw_client_create();
    let host_c = CString::new("127.0.0.1").unwrap();
    let cfg = SwConnectConfig {
        direct_port: port,
        direct_host_utf8: host_c.as_ptr(),
        ..SwConnectConfig::default()
    };

    unsafe {
        assert_eq!(
            sw_client_connect_ex(handle, &cfg, std::ptr::null(), std::ptr::null_mut()),
            SW_OK
        );

        // Reject invalid sample rates, channels, odd stereo count, or > 96_000 cap
        let dummy = [1000i16; 480];
        assert_eq!(
            sw_client_send_mic_pcm(handle, 44_100, 1, dummy.as_ptr(), 480),
            SW_ERR_INVALID_FORMAT
        );
        assert_eq!(
            sw_client_send_mic_pcm(handle, 48_000, 3, dummy.as_ptr(), 480),
            SW_ERR_INVALID_FORMAT
        );
        assert_eq!(
            sw_client_send_mic_pcm(handle, 48_000, 2, dummy.as_ptr(), 479),
            SW_ERR_INVALID_ARG
        );
        assert_eq!(
            sw_client_send_mic_pcm(handle, 48_000, 1, dummy.as_ptr(), 96_001),
            SW_ERR_INVALID_ARG
        );

        // 1. Pure silence frames -> DTX suppresses completely (0 packets sent, returns SW_OK)
        let silence = [0i16; 480];
        for _ in 0..5 {
            assert_eq!(
                sw_client_send_mic_pcm(handle, 48_000, 1, silence.as_ptr(), silence.len()),
                SW_OK
            );
        }

        // 2. Mono speech frame (seq = 1)
        let mono_speech: Vec<i16> = (0..480)
            .map(|i| (((i as f64) * 0.1).sin() * 6000.0) as i16)
            .collect();
        assert_eq!(
            sw_client_send_mic_pcm(handle, 48_000, 1, mono_speech.as_ptr(), mono_speech.len()),
            SW_OK
        );

        // 3. Stereo speech frame downmixed to mono (seq = 2)
        let mut stereo_speech = Vec::with_capacity(960);
        for i in 0..480 {
            let s = (((i as f64) * 0.15).sin() * 8000.0) as i16;
            stereo_speech.push(s);
            stereo_speech.push(s);
        }
        assert_eq!(
            sw_client_send_mic_pcm(
                handle,
                48_000,
                2,
                stereo_speech.as_ptr(),
                stereo_speech.len()
            ),
            SW_OK
        );

        rt.block_on(server_handle).unwrap();
        sw_client_destroy(handle);
    }
}

#[test]
fn disconnect_and_destroy_no_uaf_no_deadlock_on_reentrant_callback() {
    struct ReentrantCtx {
        handle_ptr: AtomicU64,
        after_disconnect_flag: AtomicBool,
        callbacks_seen: AtomicUsize,
        callbacks_after_disconnect: AtomicUsize,
        reentrant_disconnect_triggered: AtomicBool,
    }

    unsafe extern "C" fn reentrant_on_video(
        ud: *mut c_void,
        _fid: u32,
        _codec: u8,
        _flags: u16,
        _w: u16,
        _h: u16,
        _ts: u64,
        _data: *const u8,
        _len: usize,
    ) {
        let ctx = &*(ud as *const ReentrantCtx);
        let n = ctx.callbacks_seen.fetch_add(1, Ordering::SeqCst);
        if ctx.after_disconnect_flag.load(Ordering::SeqCst) {
            ctx.callbacks_after_disconnect
                .fetch_add(1, Ordering::SeqCst);
        }
        if n == 2 && !ctx.reentrant_disconnect_triggered.swap(true, Ordering::SeqCst) {
            let h = ctx.handle_ptr.load(Ordering::SeqCst) as *mut SwClientHandle;
            // Reentrant call from inside pump callback thread MUST NOT deadlock!
            sw_client_disconnect(h);
        }
    }

    let rt = tokio::runtime::Runtime::new().unwrap();
    let (port, server_handle) = rt.block_on(async {
        let sock = bind_udp_socket("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let port = sock.local_addr().unwrap().port();
        let h = tokio::spawn(async move {
            let sess = accept_client(sock, VideoCodec::Hevc, 1280, 720, 60, 10_000)
                .await
                .unwrap();
            let payload = vec![0x99u8; 2048];
            for fid in 1..=40 {
                let _ = sess
                    .send_video_frame(
                        fid,
                        VideoCodec::Hevc,
                        frame_flags::KEYFRAME,
                        1280,
                        720,
                        now_us(),
                        &payload,
                        100,
                    )
                    .await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        (port, h)
    });

    let handle = sw_client_create();
    let ctx = Box::new(ReentrantCtx {
        handle_ptr: AtomicU64::new(handle as usize as u64),
        after_disconnect_flag: AtomicBool::new(false),
        callbacks_seen: AtomicUsize::new(0),
        callbacks_after_disconnect: AtomicUsize::new(0),
        reentrant_disconnect_triggered: AtomicBool::new(false),
    });
    let ctx_ptr = &*ctx as *const ReentrantCtx as *mut c_void;
    let host_c = CString::new("127.0.0.1").unwrap();
    let cfg = SwConnectConfig {
        direct_port: port,
        direct_host_utf8: host_c.as_ptr(),
        ..SwConnectConfig::default()
    };
    let cbs = SwClientCallbacksEx {
        on_video_frame: Some(reentrant_on_video),
        ..SwClientCallbacksEx::default()
    };

    unsafe {
        assert_eq!(sw_client_connect_ex(handle, &cfg, &cbs, ctx_ptr), SW_OK);
        for _ in 0..50 {
            if ctx.reentrant_disconnect_triggered.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(
            ctx.reentrant_disconnect_triggered.load(Ordering::SeqCst),
            "reentrant callback should have fired and called sw_client_disconnect without deadlock"
        );

        // Outer disconnect awaits full pump termination; zero callbacks may fire afterwards!
        sw_client_disconnect(handle);
        ctx.after_disconnect_flag.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(
            ctx.callbacks_after_disconnect.load(Ordering::SeqCst),
            0,
            "zero callbacks permitted after sw_client_disconnect returns (no UAF)"
        );
        sw_client_destroy(handle);
    }
    rt.block_on(server_handle).unwrap();
}

#[test]
fn passive_stall_timeout_triggers_auto_reconnect() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (port, server_handle) = rt.block_on(async {
        let sock = bind_udp_socket("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let port = sock.local_addr().unwrap().port();
        let h = tokio::spawn(async move {
            // Accept connection #1, then go silent (never send Pong) to trigger passive stall!
            let sess1 = accept_client(sock.clone(), VideoCodec::Hevc, 1280, 720, 60, 10_000)
                .await
                .unwrap();
            let mut rx = vec![0u8; 2048];
            let _ = tokio::time::timeout(Duration::from_millis(80), sess1.recv_packet(&mut rx))
                .await;
            drop(sess1);

            // Accept reconnected session #2 on same socket
            let sess2 = accept_client(sock, VideoCodec::Hevc, 1280, 720, 60, 10_000)
                .await
                .unwrap();
            let _ = tokio::time::timeout(Duration::from_millis(200), sess2.recv_packet(&mut rx))
                .await;
        });
        (port, h)
    });

    let ctx = Box::new(TestCtx::default());
    let ctx_ptr = &*ctx as *const TestCtx as *mut c_void;
    let handle = sw_client_create();
    unsafe {
        (&*handle)
            .test_overrides
            .stall_timeout_ms
            .store(150, Ordering::Relaxed);
    }
    let host_c = CString::new("127.0.0.1").unwrap();
    let cfg = SwConnectConfig {
        direct_port: port,
        direct_host_utf8: host_c.as_ptr(),
        enable_auto_reconnect: true,
        connect_timeout_ms: 2000,
        ..SwConnectConfig::default()
    };
    let cbs = SwClientCallbacksEx {
        on_connection_state: Some(on_conn_state),
        ..SwClientCallbacksEx::default()
    };

    unsafe {
        assert_eq!(sw_client_connect_ex(handle, &cfg, &cbs, ctx_ptr), SW_OK);

        let mut recovered = false;
        for _ in 0..80 {
            let evs = ctx.conn_events.lock().unwrap();
            if let Some(pos) = evs
                .iter()
                .position(|&(st, _, rsn)| st == SW_CONN_RECONNECTING && rsn == SW_CONN_REASON_STALL_TIMEOUT)
            {
                if evs[pos + 1..].iter().any(|&(st, _, _)| st == SW_CONN_CONNECTED) {
                    recovered = true;
                    break;
                }
            }
            drop(evs);
            std::thread::sleep(Duration::from_millis(40));
        }
        assert!(
            recovered,
            "passive stall must emit RECONNECTING(STALL_TIMEOUT) -> CONNECTED, got {:?}",
            ctx.conn_events.lock().unwrap()
        );
        sw_client_destroy(handle);
    }
    rt.block_on(server_handle).unwrap();
}

#[test]
fn abort_on_drop_cancels_child_task_on_drop_and_parent_abort() {
    struct DropFlag(Arc<AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        // 1. Dropping AbortOnDrop directly aborts the held child task immediately.
        let child1_dropped = Arc::new(AtomicBool::new(false));
        let (tx1, rx1) = tokio::sync::oneshot::channel();
        {
            let mut guard: AbortOnDrop<()> = AbortOnDrop::none();
            let flag = child1_dropped.clone();
            guard.replace(tokio::spawn(async move {
                let _df = DropFlag(flag);
                let _ = tx1.send(());
                std::future::pending::<()>().await;
            }));
            rx1.await.unwrap();
            assert!(!child1_dropped.load(Ordering::SeqCst));
        }
        for _ in 0..50 {
            if child1_dropped.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            child1_dropped.load(Ordering::SeqCst),
            "AbortOnDrop::drop must abort held child task immediately"
        );

        // 2. When a parent task owning AbortOnDrop is cancelled via `parent.abort()`,
        //    the nested child task (e.g. SW5U probe) MUST also be aborted, never detached!
        let child2_dropped = Arc::new(AtomicBool::new(false));
        let (tx2, rx2) = tokio::sync::oneshot::channel();
        let child2_flag = child2_dropped.clone();
        let parent_jh = tokio::spawn(async move {
            let mut upgrade_guard: AbortOnDrop<()> = AbortOnDrop::none();
            upgrade_guard.replace(tokio::spawn(async move {
                let _df = DropFlag(child2_flag);
                let _ = tx2.send(());
                std::future::pending::<()>().await;
            }));
            std::future::pending::<()>().await;
        });
        rx2.await.unwrap();
        assert!(!child2_dropped.load(Ordering::SeqCst));

        parent_jh.abort();
        let _ = parent_jh.await;

        for _ in 0..50 {
            if child2_dropped.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            child2_dropped.load(Ordering::SeqCst),
            "aborting parent pump task must unwind AbortOnDrop and abort nested upgrade task"
        );

        // 3. replace() aborts the previously held handle, and abort_now() cancels cleanly.
        let old_dropped = Arc::new(AtomicBool::new(false));
        let new_dropped = Arc::new(AtomicBool::new(false));
        let (tx_old, rx_old) = tokio::sync::oneshot::channel();
        let (tx_new, rx_new) = tokio::sync::oneshot::channel();
        let mut guard: AbortOnDrop<()> = AbortOnDrop::none();
        let f_old = old_dropped.clone();
        guard.replace(tokio::spawn(async move {
            let _df = DropFlag(f_old);
            let _ = tx_old.send(());
            std::future::pending::<()>().await;
        }));
        rx_old.await.unwrap();

        let f_new = new_dropped.clone();
        guard.replace(tokio::spawn(async move {
            let _df = DropFlag(f_new);
            let _ = tx_new.send(());
            std::future::pending::<()>().await;
        }));
        rx_new.await.unwrap();

        for _ in 0..50 {
            if old_dropped.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(old_dropped.load(Ordering::SeqCst), "replace() must abort previous task");
        assert!(!new_dropped.load(Ordering::SeqCst));

        guard.abort_now().await;
        assert!(guard.is_none());
        assert!(new_dropped.load(Ordering::SeqCst), "abort_now() must abort & await task");
    });
}

#[test]
fn connecting_and_connected_reentrant_and_concurrent_disconnect_zero_uaf() {
    // --- Subcase A: Reentrant sw_client_disconnect inside SW_CONN_CONNECTING aborts handshake immediately ---
    struct ConnectingCancelCtx {
        handle_ptr: AtomicU64,
        events: Mutex<Vec<(u8, u8, i32)>>,
    }
    unsafe extern "C" fn cancel_in_connecting_cb(
        ud: *mut c_void,
        state: u8,
        route_mode: u8,
        reason_code: i32,
    ) {
        let ctx = &*(ud as *const ConnectingCancelCtx);
        ctx.events.lock().unwrap().push((state, route_mode, reason_code));
        if state == SW_CONN_CONNECTING {
            let h = ctx.handle_ptr.load(Ordering::SeqCst) as *mut SwClientHandle;
            sw_client_disconnect(h);
        }
    }

    let rt = tokio::runtime::Runtime::new().unwrap();
    // Bind a silent UDP socket that never replies so handshake would otherwise block for 5000ms.
    let silent_sock = rt.block_on(bind_udp_socket("127.0.0.1:0".parse().unwrap())).unwrap();
    let silent_port = silent_sock.local_addr().unwrap().port();

    let handle_a = sw_client_create();
    let ctx_a = Box::new(ConnectingCancelCtx {
        handle_ptr: AtomicU64::new(handle_a as usize as u64),
        events: Mutex::new(Vec::new()),
    });
    let host_c = CString::new("127.0.0.1").unwrap();
    let cfg_a = SwConnectConfig {
        direct_port: silent_port,
        direct_host_utf8: host_c.as_ptr(),
        connect_timeout_ms: 5000,
        ..SwConnectConfig::default()
    };
    let cbs_a = SwClientCallbacksEx {
        on_connection_state: Some(cancel_in_connecting_cb),
        ..SwClientCallbacksEx::default()
    };
    unsafe {
        let t0 = Instant::now();
        let rc = sw_client_connect_ex(
            handle_a,
            &cfg_a,
            &cbs_a,
            &*ctx_a as *const ConnectingCancelCtx as *mut c_void,
        );
        let elapsed = t0.elapsed();
        assert_eq!(
            rc, SW_ERR_CONNECT_FAILED,
            "reentrant disconnect inside SW_CONN_CONNECTING must abort handshake"
        );
        assert!(
            elapsed < Duration::from_millis(1000),
            "aborted handshake must return immediately, took {:?}",
            elapsed
        );
        let evs = ctx_a.events.lock().unwrap().clone();
        assert_eq!(
            evs,
            vec![
                (SW_CONN_CONNECTING, SW_ROUTE_DIRECT_LAN, SW_CONN_REASON_NORMAL),
                (SW_CONN_DISCONNECTED, SW_ROUTE_DIRECT_LAN, SW_CONN_REASON_NORMAL),
            ]
        );
        assert!((&*handle_a).lifecycle.lock().unwrap().pump_task.is_none());
        sw_client_destroy(handle_a);
    }
    drop(silent_sock);

    // --- Subcase B: Reentrant sw_client_disconnect inside SW_CONN_CONNECTED leaves zero orphan pump ---
    struct ConnectedCancelCtx {
        handle_ptr: AtomicU64,
        events: Mutex<Vec<(u8, u8, i32)>>,
        video_seen: AtomicUsize,
    }
    unsafe extern "C" fn cancel_in_connected_cb(
        ud: *mut c_void,
        state: u8,
        route_mode: u8,
        reason_code: i32,
    ) {
        let ctx = &*(ud as *const ConnectedCancelCtx);
        ctx.events.lock().unwrap().push((state, route_mode, reason_code));
        if state == SW_CONN_CONNECTED {
            let h = ctx.handle_ptr.load(Ordering::SeqCst) as *mut SwClientHandle;
            sw_client_disconnect(h);
        }
    }
    unsafe extern "C" fn count_video_cb(
        ud: *mut c_void,
        _fid: u32,
        _codec: u8,
        _flags: u16,
        _w: u16,
        _h: u16,
        _ts: u64,
        _data: *const u8,
        _len: usize,
    ) {
        let ctx = &*(ud as *const ConnectedCancelCtx);
        ctx.video_seen.fetch_add(1, Ordering::SeqCst);
    }

    let (port_b, srv_b) = rt.block_on(async {
        let sock = bind_udp_socket("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let port = sock.local_addr().unwrap().port();
        let h = tokio::spawn(async move {
            let sess = accept_client(sock, VideoCodec::Hevc, 1280, 720, 60, 10_000)
                .await
                .unwrap();
            let payload = vec![0x42u8; 1024];
            for fid in 1..=10 {
                let _ = sess
                    .send_video_frame(
                        fid,
                        VideoCodec::Hevc,
                        frame_flags::KEYFRAME,
                        1280,
                        720,
                        now_us(),
                        &payload,
                        100,
                    )
                    .await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        (port, h)
    });

    let handle_b = sw_client_create();
    let ctx_b = Box::new(ConnectedCancelCtx {
        handle_ptr: AtomicU64::new(handle_b as usize as u64),
        events: Mutex::new(Vec::new()),
        video_seen: AtomicUsize::new(0),
    });
    let cfg_b = SwConnectConfig {
        direct_port: port_b,
        direct_host_utf8: host_c.as_ptr(),
        ..SwConnectConfig::default()
    };
    let cbs_b = SwClientCallbacksEx {
        on_video_frame: Some(count_video_cb),
        on_connection_state: Some(cancel_in_connected_cb),
        ..SwClientCallbacksEx::default()
    };
    unsafe {
        assert_eq!(
            sw_client_connect_ex(
                handle_b,
                &cfg_b,
                &cbs_b,
                &*ctx_b as *const ConnectedCancelCtx as *mut c_void,
            ),
            SW_OK
        );
        assert!(
            (&*handle_b).lifecycle.lock().unwrap().pump_task.is_none(),
            "reentrant disconnect in SW_CONN_CONNECTED must NOT spawn an orphan pump task"
        );
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(
            ctx_b.video_seen.load(Ordering::SeqCst),
            0,
            "zero video callbacks permitted when disconnected in SW_CONN_CONNECTED"
        );
        let evs = ctx_b.events.lock().unwrap().clone();
        assert!(evs.iter().any(|e| e.0 == SW_CONN_CONNECTED));
        assert_eq!(evs.last().map(|e| e.0), Some(SW_CONN_DISCONNECTED));
        sw_client_destroy(handle_b);
    }
    rt.block_on(srv_b).unwrap();

    // --- Subcase C: Concurrent thread racing sw_client_disconnect at SW_CONN_CONNECTED -> spawn ---
    struct RaceCtx {
        wake_disconnect: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        closed: AtomicBool,
        callbacks_after_closed: AtomicUsize,
    }
    unsafe extern "C" fn race_conn_cb(
        ud: *mut c_void,
        state: u8,
        _route_mode: u8,
        _reason_code: i32,
    ) {
        let ctx = &*(ud as *const RaceCtx);
        if ctx.closed.load(Ordering::SeqCst) {
            ctx.callbacks_after_closed.fetch_add(1, Ordering::SeqCst);
        }
        if state == SW_CONN_CONNECTED {
            if let Some(tx) = ctx.wake_disconnect.lock().unwrap().take() {
                let _ = tx.send(());
            }
        }
    }
    unsafe extern "C" fn race_video_cb(
        ud: *mut c_void,
        _fid: u32,
        _codec: u8,
        _flags: u16,
        _w: u16,
        _h: u16,
        _ts: u64,
        _data: *const u8,
        _len: usize,
    ) {
        let ctx = &*(ud as *const RaceCtx);
        if ctx.closed.load(Ordering::SeqCst) {
            ctx.callbacks_after_closed.fetch_add(1, Ordering::SeqCst);
        }
    }

    for _ in 0..8 {
        let (port_c, srv_c) = rt.block_on(async {
            let sock = bind_udp_socket("127.0.0.1:0".parse().unwrap()).await.unwrap();
            let port = sock.local_addr().unwrap().port();
            let h = tokio::spawn(async move {
                if let Ok(sess) =
                    accept_client(sock, VideoCodec::Hevc, 1280, 720, 60, 10_000).await
                {
                    let payload = vec![0x77u8; 1024];
                    for fid in 1..=15 {
                        let _ = sess
                            .send_video_frame(
                                fid,
                                VideoCodec::Hevc,
                                frame_flags::KEYFRAME,
                                1280,
                                720,
                                now_us(),
                                &payload,
                                100,
                            )
                            .await;
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                }
            });
            (port, h)
        });

        let handle_c = sw_client_create();
        let handle_addr = handle_c as usize;
        let (wake_tx, wake_rx) = std::sync::mpsc::channel::<()>();
        let ctx_c = Box::new(RaceCtx {
            wake_disconnect: Mutex::new(Some(wake_tx)),
            closed: AtomicBool::new(false),
            callbacks_after_closed: AtomicUsize::new(0),
        });

        let racer = std::thread::spawn(move || {
            let _ = wake_rx.recv();
            unsafe {
                sw_client_disconnect(handle_addr as *mut SwClientHandle);
            }
        });

        let cfg_c = SwConnectConfig {
            direct_port: port_c,
            direct_host_utf8: host_c.as_ptr(),
            ..SwConnectConfig::default()
        };
        let cbs_c = SwClientCallbacksEx {
            on_video_frame: Some(race_video_cb),
            on_connection_state: Some(race_conn_cb),
            ..SwClientCallbacksEx::default()
        };
        unsafe {
            let _ = sw_client_connect_ex(
                handle_c,
                &cfg_c,
                &cbs_c,
                &*ctx_c as *const RaceCtx as *mut c_void,
            );
            racer.join().unwrap();
            // Ensure any pump task created before disconnect has completely exited
            sw_client_disconnect(handle_c);
            ctx_c.closed.store(true, Ordering::SeqCst);
            assert!(
                (&*handle_c).lifecycle.lock().unwrap().pump_task.is_none(),
                "no orphan pump_task may remain after concurrent connect/disconnect race"
            );
            std::thread::sleep(Duration::from_millis(50));
            assert_eq!(
                ctx_c.callbacks_after_closed.load(Ordering::SeqCst),
                0,
                "zero callbacks permitted after connect + disconnect race finishes (no UAF)"
            );
            sw_client_destroy(handle_c);
        }
        rt.block_on(srv_c).unwrap();
    }
}

#[test]
fn inbound_malicious_offer_filename_symlink_dir_and_reconnect_cleans_swpart() {
    // 1. Unit-test raw Offer wire inspection & filename predicate
    let build_raw_offer = |tid: u32, raw_name: &[u8]| -> Vec<u8> {
        let mut out = Vec::new();
        out.push(1u8); // TAG_OFFER
        out.extend_from_slice(&tid.to_le_bytes());
        out.extend_from_slice(&1024u64.to_le_bytes());
        out.extend_from_slice(&1024u16.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&[0x22u8; 32]);
        out.extend_from_slice(&(raw_name.len() as u16).to_le_bytes());
        out.extend_from_slice(raw_name);
        out
    };

    let host_tid = TRANSFER_ID_HOST_BIT | 0x42;
    for evil in [
        b"../evil.exe".as_slice(),
        b"../../Windows/System32/evil.dll".as_slice(),
        b"sub/evil.txt".as_slice(),
        b"sub\\evil.txt".as_slice(),
        b"C:\\evil.txt".as_slice(),
        b"foo:ads".as_slice(),
        b"evil\0.txt".as_slice(),
        b"..".as_slice(),
        b".".as_slice(),
        b"".as_slice(),
        &[0xFF, 0xFE, 0x00],
    ] {
        let wire = build_raw_offer(host_tid, evil);
        assert_eq!(
            inspect_unsafe_raw_offer_name(&wire),
            Some(host_tid),
            "malicious raw offer name must be explicitly rejected: {:?}",
            evil
        );
    }
    for safe in [
        b"report_2026.pdf".as_slice(),
        "测试🚀文档.txt".as_bytes(),
    ] {
        let wire = build_raw_offer(host_tid, safe);
        assert_eq!(inspect_unsafe_raw_offer_name(&wire), None);
    }
    // Non-host-originated offer is not intercepted by host-inbound guard
    assert_eq!(inspect_unsafe_raw_offer_name(&build_raw_offer(1, b"../x")), None);

    // 2. Unit-test `verify_download_dir_for_offer` (rejects relative, `..`, file-as-dir, and symlink/junction)
    let base_dir = unique_temp_dir("p2_2_sec");
    let _cleanup = TempDirCleanup(base_dir.clone());
    let valid_dl = base_dir.join("dl");
    fs::create_dir_all(&valid_dl).unwrap();
    assert!(verify_download_dir_for_offer(&valid_dl).is_ok());
    assert_eq!(
        verify_download_dir_for_offer(Path::new("relative/dir")),
        Err(SW_ERR_PATH_REJECTED)
    );
    assert_eq!(
        verify_download_dir_for_offer(&base_dir.join("..").join("escape")),
        Err(SW_ERR_PATH_REJECTED)
    );
    let file_as_dir = base_dir.join("not_a_dir.txt");
    fs::write(&file_as_dir, b"file").unwrap();
    assert_eq!(
        verify_download_dir_for_offer(&file_as_dir),
        Err(SW_ERR_PATH_REJECTED)
    );

    let real_target = base_dir.join("real_target");
    fs::create_dir_all(&real_target).unwrap();
    let sym_link_dir = base_dir.join("sym_dl");
    #[cfg(windows)]
    let sym_created = std::process::Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            sym_link_dir.to_str().unwrap(),
            real_target.to_str().unwrap(),
        ])
        .output()
        .is_ok_and(|o| o.status.success());
    #[cfg(unix)]
    let sym_created = std::os::unix::fs::symlink(&real_target, &sym_link_dir).is_ok();
    if sym_created {
        assert_eq!(
            verify_download_dir_for_offer(&sym_link_dir),
            Err(SW_ERR_PATH_REJECTED),
            "symlink / NTFS junction download_dir MUST be rejected by symlink_metadata re-check"
        );
    }

    // 3. End-to-end UDP test:
    //    (a) Malicious raw Offer is explicitly rejected (Ack::RejectIoError, 0 files written)
    //    (b) Symlink/invalid download_dir Offer is rejected (Ack::RejectIoError, 0 files written)
    //    (c) In-flight `.swpart` download is IMMEDIATELY cleaned up on auto-reconnect (no 30s wait)
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (tx_part_ready, rx_part_ready) = tokio::sync::oneshot::channel::<()>();
    let (tx_drop_sess1, rx_drop_sess1) = tokio::sync::oneshot::channel::<()>();
    let bad_wire1 = build_raw_offer(TRANSFER_ID_HOST_BIT | 0x101, b"../../escape.bin");
    let bad_wire2 = build_raw_offer(TRANSFER_ID_HOST_BIT | 0x102, b"sub/evil.txt");
    let bad_wire3 = build_raw_offer(TRANSFER_ID_HOST_BIT | 0x103, b"file:ads.bin");

    let (port, server_handle) = rt.block_on(async {
        let sock = bind_udp_socket("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let port = sock.local_addr().unwrap().port();
        let h = tokio::spawn(async move {
            let sess1 = accept_client(sock.clone(), VideoCodec::Hevc, 1280, 720, 60, 10_000)
                .await
                .unwrap();

            // Send 3 malicious raw offers
            for raw in [&bad_wire1, &bad_wire2, &bad_wire3] {
                sess1
                    .send_packet(PacketKind::FileTransfer, 0, raw)
                    .await
                    .unwrap();
            }

            // Collect RejectIoError acks for all 3 malicious offers
            let mut rx_buf = vec![0u8; 2048];
            let mut rejected_ids = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline && rejected_ids.len() < 3 {
                if let Ok(Ok((hdr, body))) =
                    tokio::time::timeout(Duration::from_millis(80), sess1.recv_packet(&mut rx_buf))
                        .await
                {
                    if hdr.kind == PacketKind::FileTransfer {
                        if let Ok(FileTransferPacket::Ack {
                            transfer_id,
                            status: FileTransferStatus::RejectIoError,
                            ..
                        }) = FileTransferPacket::decode(&body)
                        {
                            if !rejected_ids.contains(&transfer_id) {
                                rejected_ids.push(transfer_id);
                            }
                        }
                    }
                }
            }
            assert_eq!(
                rejected_ids.len(),
                3,
                "all 3 malicious raw Offers must receive RejectIoError Ack, got {:?}",
                rejected_ids
            );

            // Now send a legitimate 4-chunk Offer + chunk 0 so client creates `.swpart`
            let legit_tid = TRANSFER_ID_HOST_BIT | 0x201;
            let legit_offer = FileTransferPacket::Offer {
                transfer_id: legit_tid,
                total_size: 4096,
                chunk_size: 1024,
                total_chunks: 4,
                sha256: [0x33; 32],
                file_name: "in_flight_reconnect.bin".to_string(),
            };
            send_ft_packets(&sess1, &[legit_offer]).await;

            let mut accepted = false;
            let deadline2 = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline2 && !accepted {
                if let Ok(Ok((hdr, body))) =
                    tokio::time::timeout(Duration::from_millis(80), sess1.recv_packet(&mut rx_buf))
                        .await
                {
                    if hdr.kind == PacketKind::FileTransfer {
                        if let Ok(FileTransferPacket::Ack {
                            transfer_id,
                            status: FileTransferStatus::Accept,
                            ..
                        }) = FileTransferPacket::decode(&body)
                        {
                            if transfer_id == legit_tid {
                                accepted = true;
                            }
                        }
                    }
                }
            }
            assert!(accepted, "legitimate Offer must be accepted");

            let chunk0 = FileTransferPacket::Chunk {
                transfer_id: legit_tid,
                chunk_idx: 0,
                data: vec![0xCCu8; 1024],
            };
            send_ft_packets(&sess1, &[chunk0]).await;
            let _ = tx_part_ready.send(());

            // Wait until client confirms `.swpart` is on disk, then drop sess1 to force stall->reconnect!
            let _ = rx_drop_sess1.await;
            drop(sess1);

            // Accept reconnected session 2
            let sess2 = accept_client(sock, VideoCodec::Hevc, 1280, 720, 60, 10_000)
                .await
                .unwrap();
            let _ = tokio::time::timeout(Duration::from_millis(200), sess2.recv_packet(&mut rx_buf))
                .await;
        });
        (port, h)
    });

    let handle = sw_client_create();
    unsafe {
        let dir_c = CString::new(valid_dl.to_string_lossy().as_ref()).unwrap();
        assert_eq!(sw_client_set_download_dir(handle, dir_c.as_ptr()), SW_OK);
        (&*handle)
            .test_overrides
            .stall_timeout_ms
            .store(150, Ordering::Relaxed);
    }

    let ctx = Box::new(TestCtx::default());
    let ctx_ptr = &*ctx as *const TestCtx as *mut c_void;
    let host_c = CString::new("127.0.0.1").unwrap();
    let cfg = SwConnectConfig {
        direct_port: port,
        direct_host_utf8: host_c.as_ptr(),
        enable_auto_reconnect: true,
        connect_timeout_ms: 2000,
        ..SwConnectConfig::default()
    };
    let cbs = SwClientCallbacksEx {
        on_file_transfer_progress: Some(on_ft_progress),
        on_connection_state: Some(on_conn_state),
        ..SwClientCallbacksEx::default()
    };

    unsafe {
        assert_eq!(sw_client_connect_ex(handle, &cfg, &cbs, ctx_ptr), SW_OK);
        rt.block_on(rx_part_ready).unwrap();

        // Wait until `.swpart` for the legitimate download exists, and verify ZERO evil files exist
        let mut saw_part = false;
        for _ in 0..40 {
            let entries: Vec<String> = fs::read_dir(&valid_dl)
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            assert!(
                !entries.iter().any(|n| n.contains("escape") || n.contains("evil") || n.contains("ads")),
                "malicious filenames must never create files in download_dir: {:?}",
                entries
            );
            if entries.iter().any(|n| n.ends_with(".swpart")) {
                saw_part = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(saw_part, "legitimate partial download must create .swpart");

        // Drop session 1 -> trigger auto-reconnect -> `.swpart` must be deleted IMMEDIATELY!
        let _ = tx_drop_sess1.send(());

        let mut cleaned_and_reconnected = false;
        for _ in 0..100 {
            let has_part = fs::read_dir(&valid_dl)
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().ends_with(".swpart"));
            let evs = ctx.conn_events.lock().unwrap();
            let reconnected = evs
                .iter()
                .position(|&(st, _, _)| st == SW_CONN_RECONNECTING)
                .is_some_and(|pos| evs[pos + 1..].iter().any(|&(st, _, _)| st == SW_CONN_CONNECTED));
            drop(evs);
            if !has_part && reconnected {
                cleaned_and_reconnected = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        assert!(
            cleaned_and_reconnected,
            "auto-reconnect must immediately delete in-flight .swpart and reconnect cleanly"
        );

        let ft_evs = ctx.ft_events.lock().unwrap().clone();
        assert!(
            ft_evs
                .iter()
                .any(|e| e.1 == SW_FT_DIR_DOWNLOAD && e.2 == SW_FT_STATE_FAILED),
            "malicious offers must emit SW_FT_STATE_FAILED: {:?}",
            ft_evs
        );
        assert!(
            ft_evs.iter().any(|e| {
                e.1 == SW_FT_DIR_DOWNLOAD
                    && e.2 == SW_FT_STATE_CANCELLED
                    && e.5 == "in_flight_reconnect.bin"
            }),
            "auto-reconnect must emit SW_FT_STATE_CANCELLED for aborted download: {:?}",
            ft_evs
        );

        sw_client_destroy(handle);
    }
    rt.block_on(server_handle).unwrap();
}
