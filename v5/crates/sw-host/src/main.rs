//! SilkWarp v5 Native Host Daemon (`sw-host`).
//!
//! Pipeline:
//!   DXGI Desktop Duplication (cursor excluded from video surface!)
//!     -> D3D11 GPU BGRA->NV12
//!     -> Media Foundation Hardware H.264/HEVC Encoder (live ICodecAPI ABR)
//!     -> Adaptive Striped FEC + X25519/ChaCha20-Poly1305 Encrypted UDP
//!   Independent Cursor Channel:
//!     -> DXGI GetFramePointerShape -> 64-bit hash dedup + RLE BGRA -> UDP
//!   Reverse Control & Input Channel:
//!     -> FeedbackReport -> GCC-ABR live bitrate/FEC adaptation (zero restart!)
//!     -> ControlReconfig -> live user quality switch / PLI keyframe
//!     -> InputEvent -> Win32 SendInput zero-latency mouse & keyboard injection

use anyhow::Result;
use clap::Parser;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use sw_capture_win::DxgiCapture;
use sw_codec_win::MfHardwareEncoder;
use sw_proto::{
    abr::{AbrConfig, AbrController},
    cursor::CursorShapeCache,
    frame_flags, ControlReconfig, FeedbackReport, InputEvent, PacketKind, VideoCodec,
};
use sw_transport::{accept_client, now_us};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

#[derive(Parser, Debug)]
#[command(name = "sw-host", about = "SilkWarp v5 Native Hardware Streaming Host")]
struct Args {
    /// UDP bind address (default 0.0.0.0:19850)
    #[arg(long, default_value = "0.0.0.0:19850")]
    bind: SocketAddr,
    /// Video codec: hevc (default) or h264
    #[arg(long, default_value = "hevc")]
    codec: String,
    /// Target frame rate
    #[arg(long, default_value_t = 60)]
    fps: u16,
    /// Initial target bitrate in kbps
    #[arg(long, default_value_t = 20_000)]
    bitrate_kbps: u32,
    /// Monitor output index
    #[arg(long, default_value_t = 0)]
    monitor: u32,
    /// Disable OS input injection (safe for localhost loopback benchmarks!)
    #[arg(long, default_value_t = false)]
    no_input_inject: bool,
    /// Exit after serving one client session (useful for automated benchmarks)
    #[arg(long, default_value_t = false)]
    oneshot: bool,
}

enum HostControlMsg {
    Feedback(FeedbackReport),
    Reconfig(ControlReconfig),
    Input(InputEvent),
    Disconnected,
}

#[cfg(windows)]
fn inject_win_input(ev: InputEvent) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
        KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
        MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
        MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL,
        MOUSEINPUT,
    };
    let input = match ev {
        InputEvent::MouseMoveAbs { x, y } => INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: i32::from(x),
                    dy: i32::from(y),
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE,
                    ..Default::default()
                },
            },
        },
        InputEvent::MouseMoveRel { dx, dy } => INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: i32::from(dx),
                    dy: i32::from(dy),
                    dwFlags: MOUSEEVENTF_MOVE,
                    ..Default::default()
                },
            },
        },
        InputEvent::MouseButton { button, down } => {
            let flags = match (button, down) {
                (0, true) => MOUSEEVENTF_LEFTDOWN,
                (0, false) => MOUSEEVENTF_LEFTUP,
                (1, true) => MOUSEEVENTF_RIGHTDOWN,
                (1, false) => MOUSEEVENTF_RIGHTUP,
                (2, true) => MOUSEEVENTF_MIDDLEDOWN,
                (2, false) => MOUSEEVENTF_MIDDLEUP,
                _ => return,
            };
            INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dwFlags: flags,
                        ..Default::default()
                    },
                },
            }
        }
        InputEvent::MouseWheel { dx, dy } => {
            let (flags, data) = if dy != 0 {
                (MOUSEEVENTF_WHEEL, dy as i32 as u32)
            } else {
                (MOUSEEVENTF_HWHEEL, dx as i32 as u32)
            };
            INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        mouseData: data,
                        dwFlags: flags,
                        ..Default::default()
                    },
                },
            }
        }
        InputEvent::Key {
            scancode,
            extended,
            down,
        } => {
            let mut flags = KEYEVENTF_SCANCODE;
            if !down {
                flags |= KEYEVENTF_KEYUP;
            }
            if extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wScan: scancode,
                        dwFlags: flags,
                        ..Default::default()
                    },
                },
            }
        }
    };
    unsafe {
        let _ = SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();
    let codec = match args.codec.to_ascii_lowercase().as_str() {
        "hevc" | "h265" | "h.265" => VideoCodec::Hevc,
        _ => VideoCodec::H264,
    };

    let mut capture = DxgiCapture::new(args.monitor)?;
    let (width, height) = capture.dimensions();
    let socket = Arc::new(UdpSocket::bind(args.bind).await?);
    tracing::info!(
        bind = %socket.local_addr()?,
        width,
        height,
        codec = codec.name(),
        fps = args.fps,
        bitrate_kbps = args.bitrate_kbps,
        "SilkWarp v5 native host ready; waiting for client handshake"
    );

    loop {
        let session = Arc::new(
            accept_client(
                socket.clone(),
                codec,
                width as u16,
                height as u16,
                args.fps,
                args.bitrate_kbps,
            )
            .await?,
        );
        let neg = session.negotiated.clone();
        tracing::info!(
            peer = %session.peer_addr(),
            codec = neg.preferred_codec.name(),
            fps = neg.target_fps,
            bitrate_kbps = neg.target_bitrate_kbps,
            cursor_channel = neg.supports_independent_cursor,
            "Client connected via 1-RTT X25519 AEAD handshake"
        );

        let mut encoder = MfHardwareEncoder::new(
            capture.device().clone(),
            capture.context().clone(),
            neg.preferred_codec,
            width,
            height,
            u32::from(neg.target_fps.max(1)),
            neg.target_bitrate_kbps.max(2_500),
        )?;

        let mut abr = AbrController::new(AbrConfig {
            min_bitrate_kbps: 2_500,
            max_bitrate_kbps: 60_000,
            initial_bitrate_kbps: neg.target_bitrate_kbps.max(2_500),
            ..Default::default()
        });

        let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<HostControlMsg>(256);
        let rx_session = session.clone();
        let rx_task = tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            loop {
                match tokio::time::timeout(Duration::from_secs(6), rx_session.recv_packet(&mut buf)).await {
                    Ok(Ok((hdr, body))) => match hdr.kind {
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
                            if let Ok(ev) = InputEvent::decode(&body) {
                                let _ = ctrl_tx.try_send(HostControlMsg::Input(ev));
                            }
                        }
                        PacketKind::Ping => {
                            let _ = rx_session.send_packet(PacketKind::Pong, 0, &body).await;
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

        let mut cursor_cache = CursorShapeCache::new(64);
        let mut last_cursor_shape_payload: Option<Vec<u8>> = None;
        let frame_interval = Duration::from_micros(1_000_000 / u64::from(neg.target_fps.max(1)));
        let mut frame_id: u32 = 1;
        let mut next_force_idr = true;
        let mut disconnect = false;
        let mut last_encode_at = Instant::now();

        while !disconnect {
            while let Ok(msg) = ctrl_rx.try_recv() {
                match msg {
                    HostControlMsg::Feedback(fb) => {
                        let decision = abr.on_feedback(&fb);
                        if decision.should_reconfigure_encoder {
                            let ok = encoder.set_bitrate_kbps(decision.target_bitrate_kbps);
                            tracing::info!(
                                bitrate_kbps = decision.target_bitrate_kbps,
                                fec_permille = decision.fec_ratio_permille,
                                state = ?decision.state,
                                applied_live = ok,
                                "GCC-ABR live bitrate adjustment (zero restart)"
                            );
                        }
                        if decision.force_keyframe {
                            next_force_idr = true;
                        }
                    }
                    HostControlMsg::Reconfig(rc) => {
                        if rc.target_bitrate_kbps > 0 {
                            let d = abr.set_user_target_bitrate(rc.target_bitrate_kbps);
                            let ok = encoder.set_bitrate_kbps(d.target_bitrate_kbps);
                            tracing::info!(
                                target_bitrate_kbps = d.target_bitrate_kbps,
                                applied_live = ok,
                                "Client requested live bitrate reconfigure (zero restart)"
                            );
                        }
                        if rc.force_keyframe {
                            next_force_idr = true;
                        }
                        if rc.request_cursor_shape {
                            if let Some(payload) = &last_cursor_shape_payload {
                                let _ = session.send_packet(PacketKind::CursorShape, 0, payload).await;
                            }
                        }
                    }
                    HostControlMsg::Input(ev) => {
                        if !args.no_input_inject {
                            #[cfg(windows)]
                            inject_win_input(ev);
                        }
                    }
                    HostControlMsg::Disconnected => {
                        disconnect = true;
                        break;
                    }
                }
            }
            if disconnect {
                break;
            }

            let timeout_ms = frame_interval
                .saturating_sub(last_encode_at.elapsed())
                .as_millis()
                .clamp(1, 16) as u32;

            let captured = capture.capture_next(timeout_ms)?;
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
                    let mut buf = Vec::with_capacity(16);
                    state.encode(&mut buf);
                    let _ = session.send_packet(PacketKind::CursorState, 0, &buf).await;
                }
                tex_to_encode = frame.texture;
            }

            // Keep steady pacing even on a static desktop so receiver gets frames & keyframes smoothly.
            if tex_to_encode.is_none() && (next_force_idr || last_encode_at.elapsed() >= frame_interval) {
                tex_to_encode = capture.last_texture();
            }

            if let Some(tex) = tex_to_encode {
                let capture_ts = now_us();
                let force_idr = next_force_idr || frame_id == 1 || frame_id % (u32::from(neg.target_fps) * 2) == 0;
                next_force_idr = false;
                let packets = encoder.encode_bgra(&tex, force_idr)?;
                last_encode_at = Instant::now();
                for pkt in packets {
                    if pkt.bytes.is_empty() {
                        continue;
                    }
                    let mut flags = frame_flags::CURSOR_SEPARATED;
                    if pkt.is_keyframe {
                        flags |= frame_flags::KEYFRAME;
                    }
                    let _ = session
                        .send_video_frame(
                            frame_id,
                            encoder.codec,
                            flags,
                            width as u16,
                            height as u16,
                            capture_ts,
                            &pkt.bytes,
                            abr.fec_ratio_permille(),
                        )
                        .await;
                    frame_id = frame_id.wrapping_add(1);
                }
            }
        }

        rx_task.abort();
        tracing::info!(frames_sent = frame_id.saturating_sub(1), "Client session ended");
        if args.oneshot {
            break;
        }
    }

    Ok(())
}
