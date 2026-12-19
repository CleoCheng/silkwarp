use crate::cli::*;
use crate::control::*;
use crate::service;
use clap::Parser;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use sw_audio_win::AudioOutputDevice;
use sw_proto::{
    abr::ResolutionScale, frame_flags, ArsModeRequest, NackPacket, PacketKind, VideoCodec,
};
use sw_transport::{bind_udp_socket, now_us, HostRecvEvent};
use tokio::sync::Semaphore;

#[test]
fn ars_switch_gating_respects_cooldown_and_no_ars_flag() {
    // Downscale requires >= 8s cooldown
    assert_eq!(
        should_trigger_ars_switch(
            true,
            ResolutionScale::Full,
            ResolutionScale::Medium,
            Duration::from_secs(7)
        ),
        None
    );
    assert_eq!(
        should_trigger_ars_switch(
            true,
            ResolutionScale::Full,
            ResolutionScale::Medium,
            Duration::from_secs(8)
        ),
        Some(ResolutionScale::Medium)
    );
    // Upscale recovery only requires >= 3s cooldown (2x faster crisp restoration!)
    assert_eq!(
        should_trigger_ars_switch(
            true,
            ResolutionScale::Medium,
            ResolutionScale::Full,
            Duration::from_secs(2)
        ),
        None
    );
    assert_eq!(
        should_trigger_ars_switch(
            true,
            ResolutionScale::Medium,
            ResolutionScale::Full,
            Duration::from_secs(3)
        ),
        Some(ResolutionScale::Full)
    );
    // Same scale -> no rebuild
    assert_eq!(
        should_trigger_ars_switch(
            true,
            ResolutionScale::Medium,
            ResolutionScale::Medium,
            Duration::from_secs(30)
        ),
        None
    );
    // --no-ars forces Full (never downscales)
    assert_eq!(
        should_trigger_ars_switch(
            false,
            ResolutionScale::Full,
            ResolutionScale::Low,
            Duration::from_secs(30)
        ),
        None
    );
    // If somehow downscaled while disabled, snaps back to Full once 3s upscale cooldown allows
    assert_eq!(
        should_trigger_ars_switch(
            false,
            ResolutionScale::Medium,
            ResolutionScale::Low,
            Duration::from_secs(3)
        ),
        Some(ResolutionScale::Full)
    );
}

#[test]
fn route_aware_periodic_idr_and_ars_mode_override_behave_as_specified() {
    // Fast LAN (<35ms direct) -> 4s periodic IDR; WAN/Relay/High-RTT -> 10s periodic IDR
    assert_eq!(periodic_idr_interval_frames(60, true), 240);
    assert_eq!(periodic_idr_interval_frames(60, false), 600);
    assert_eq!(periodic_idr_interval_frames(120, true), 480);
    assert_eq!(periodic_idr_interval_frames(120, false), 1200);
    assert_eq!(periodic_idr_interval_frames(0, true), 4);

    // Client ars_mode=2 (ClarityLockNative) disables ARS immediately;
    // ars_mode=1 (AutoArs) re-enables only when host was not launched with --no-ars.
    assert!(!apply_ars_mode_request(
        false,
        true,
        ArsModeRequest::ClarityLockNative
    ));
    assert!(apply_ars_mode_request(false, false, ArsModeRequest::AutoArs));
    assert!(!apply_ars_mode_request(true, false, ArsModeRequest::AutoArs));
    assert!(apply_ars_mode_request(
        false,
        true,
        ArsModeRequest::Unchanged
    ));
    assert!(!apply_ars_mode_request(
        false,
        false,
        ArsModeRequest::Unchanged
    ));
}

#[test]
fn host_cli_parses_no_ars_default_false_and_explicit_true() {
    let def = Args::try_parse_from(["sw-host"]).expect("default args");
    assert!(!def.no_ars);
    assert!(!def.service_run);
    assert!(!def.service_worker);
    assert!(!def.install_service);
    assert!(!def.uninstall_service);
    assert!(!def.service_status);
    let disabled = Args::try_parse_from(["sw-host", "--no-ars"]).expect("--no-ars flag");
    assert!(disabled.no_ars);
}

#[test]
fn host_cli_parses_all_service_mode_flags_cleanly() {
    let status = Args::try_parse_from(["sw-host", "--service-status"]).expect("--service-status");
    assert!(status.service_status);

    let install = Args::try_parse_from([
        "sw-host",
        "--install-service",
        "--import-config",
        r"C:\Users\demo\AppData\Roaming\SilkWarpV5\service-config.staging.json",
        "--service-config",
        r"C:\ProgramData\SilkWarpV5\service-config.json",
    ])
    .expect("--install-service args");
    assert!(install.install_service);
    assert!(install.import_config.is_some());
    assert!(install.service_config.is_some());

    let uninstall =
        Args::try_parse_from(["sw-host", "--uninstall-service"]).expect("--uninstall-service");
    assert!(uninstall.uninstall_service);

    let run = Args::try_parse_from([
        "sw-host",
        "--service-run",
        "--service-config",
        r"C:\ProgramData\SilkWarpV5\service-config.json",
    ])
    .expect("--service-run");
    assert!(run.service_run);

    let worker = Args::try_parse_from([
        "sw-host",
        "--service-worker",
        "--service-config",
        r"C:\ProgramData\SilkWarpV5\service-config.json",
    ])
    .expect("--service-worker");
    assert!(worker.service_worker);
}

#[test]
fn cold_start_elapsed_or_ready_triggers_without_instant_underflow() {
    assert!(elapsed_since_or_ready(None) >= ARS_DOWNSCALE_COOLDOWN);
    assert!(elapsed_since_or_ready(None) >= ARS_UPSCALE_COOLDOWN);
    assert_eq!(
        should_trigger_ars_switch(
            true,
            ResolutionScale::Full,
            ResolutionScale::Medium,
            elapsed_since_or_ready(None)
        ),
        Some(ResolutionScale::Medium)
    );
    assert!(elapsed_since_or_ready(Some(Instant::now())) < ARS_UPSCALE_COOLDOWN);
}

#[test]
fn topology_rebuild_predicate_prevents_double_rebuild_when_gen_is_synced() {
    // After monitor switch rebuilds native encoder and syncs encoder_dev_gen = live_gen:
    assert!(!needs_topology_encoder_rebuild(1920, 1080, 2, 1920, 1080, 2));
    // If monitor switch rebuild failed and left encoder_dev_gen stale -> topology guard retries:
    assert!(needs_topology_encoder_rebuild(1920, 1080, 1, 1920, 1080, 2));
    // Dimension change always triggers rebuild:
    assert!(needs_topology_encoder_rebuild(1920, 1080, 2, 2560, 1440, 2));
}

#[tokio::test]
async fn nack_retransmit_async_cap_2_and_zero_blocking_on_ping() {
    assert_eq!(HOST_RX_IDLE_TIMEOUT, Duration::from_secs(12));
    assert_eq!(HOST_ACTIVE_RELAY_KEEPALIVE, Duration::from_secs(8));
    assert_eq!(MAX_CONCURRENT_NACK_TASKS, 2);

    let host_sock = bind_udp_socket("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let host_addr = host_sock.local_addr().unwrap();

    let host_accept = tokio::spawn(async move {
        sw_transport::accept_client(host_sock, VideoCodec::Hevc, 1920, 1080, 60, 20_000)
            .await
            .unwrap()
    });
    let client_sess = sw_transport::connect_client(
        host_addr,
        VideoCodec::Hevc,
        1920,
        1080,
        60,
        20_000,
        Duration::from_secs(2),
    )
    .await
    .unwrap();
    let host_sess = Arc::new(host_accept.await.unwrap());

    // Seed a 35 KiB video frame (>30 shards) into the host's shard ring cache and set high RTT
    // so `retransmit_nack` paces every 3 shards with 1ms sleeps (would block rx_task >=10ms if awaited inline!).
    host_sess.set_estimated_rtt_ms(60);
    let big_frame = vec![0xA5u8; 36 * 1024];
    let shard_count = host_sess
        .send_video_frame(
            1,
            VideoCodec::Hevc,
            frame_flags::KEYFRAME,
            1920,
            1080,
            now_us(),
            &big_frame,
            0,
        )
        .await
        .unwrap();
    assert!(shard_count >= 30);

    // Drain initial shards on client so receive buffer is clean
    let mut drain_buf = vec![0u8; 4096];
    for _ in 0..(shard_count + 5) {
        if tokio::time::timeout(
            Duration::from_millis(5),
            client_sess.recv_packet(&mut drain_buf),
        )
        .await
        .is_err()
        {
            break;
        }
    }

    // 1. Verify hard Semaphore(2) cap: holding 2 permits causes the 3rd NACK to be shed immediately.
    let cap_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_NACK_TASKS));
    let p1 = cap_sem.clone().try_acquire_owned().unwrap();
    let p2 = cap_sem.clone().try_acquire_owned().unwrap();
    let shed_nack = NackPacket {
        frame_id: 1,
        missing_shards: vec![0, 1, 2],
    };
    assert!(
        !spawn_nack_retransmit(host_sess.clone(), &cap_sem, shed_nack.clone()),
        "3rd concurrent NACK must be shed immediately without blocking"
    );
    drop(p1);
    drop(p2);
    assert!(spawn_nack_retransmit(host_sess.clone(), &cap_sem, shed_nack));

    // 2. Verify zero head-of-line blocking: spawn rx_task-equivalent loop, send 30-shard NACK
    //    immediately followed by Ping, and assert Pong arrives in <5ms!
    let rx_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_NACK_TASKS));
    let rx_sess = host_sess.clone();
    let rx_loop = tokio::spawn(async move {
        let mut buf = vec![0u8; 65536];
        while let Ok(HostRecvEvent::Packet(hdr, body)) =
            rx_sess.recv_packet_host(&mut buf, None).await
        {
            match hdr.kind {
                PacketKind::Nack => {
                    if let Ok(nack) = NackPacket::decode(&body) {
                        let _ = spawn_nack_retransmit(rx_sess.clone(), &rx_sem, nack);
                    }
                }
                PacketKind::Ping => {
                    let _ = rx_sess.send_packet(PacketKind::Pong, 0, &body).await;
                }
                PacketKind::Disconnect => break,
                _ => {}
            }
        }
    });

    // Warm up scheduler with one Ping/Pong before timed measurement
    client_sess
        .send_packet(PacketKind::Ping, 0, b"warmup")
        .await
        .unwrap();
    let mut rx_buf = vec![0u8; 4096];
    loop {
        let (hdr, body) = tokio::time::timeout(
            Duration::from_millis(200),
            client_sess.recv_packet(&mut rx_buf),
        )
        .await
        .unwrap()
        .unwrap();
        if hdr.kind == PacketKind::Pong && body == b"warmup" {
            break;
        }
    }

    // Fire 30-shard NACK immediately followed by Ping
    let nack_30 = NackPacket {
        frame_id: 1,
        missing_shards: (0u16..30).collect(),
    };
    let mut nbuf = Vec::new();
    nack_30.encode(&mut nbuf);
    client_sess
        .send_packet(PacketKind::Nack, 0, &nbuf)
        .await
        .unwrap();
    let ping_sent = Instant::now();
    client_sess
        .send_packet(PacketKind::Ping, 0, b"probe-after-nack")
        .await
        .unwrap();

    let pong_elapsed = loop {
        let (hdr, body) = tokio::time::timeout(
            Duration::from_millis(200),
            client_sess.recv_packet(&mut rx_buf),
        )
        .await
        .unwrap()
        .unwrap();
        if hdr.kind == PacketKind::Pong && body == b"probe-after-nack" {
            break ping_sent.elapsed();
        }
    };
    assert!(
        pong_elapsed < Duration::from_millis(5),
        "Pong after 30-shard NACK must arrive in <5ms with zero HOL blocking (got {:?})",
        pong_elapsed
    );

    let _ = client_sess.send_packet(PacketKind::Disconnect, 0, &[]).await;
    let _ = rx_loop.await;
}

#[test]
fn gpu_scale_fallback_syncs_encoder_dev_gen_and_recovery_preserves_manual_override() {
    // Simulate set_display_resolution failing after dropping & reinitializing DXGI duplication,
    // which increments live_gen (1 -> 2) and may switch backend name.
    let mut encoder_dev_gen = 1u64;
    let mut last_backend_name = "dxgi_duplication";
    let live_w = 2560u32;
    let live_h = 1440u32;
    let live_gen = 2u64;
    let live_backend = "dxgi_duplication";

    // Before syncing, topology guard would falsely trigger and wipe manual_gpu_scale_override!
    assert!(needs_topology_encoder_rebuild(
        live_w,
        live_h,
        encoder_dev_gen,
        live_w,
        live_h,
        live_gen
    ));

    // After GPU-scale encoder rebuild syncs encoder_dev_gen & last_backend_name,
    // topology guard stays false so manual_gpu_scale_override is preserved on subsequent frames.
    sync_encoder_topology_tracking(
        &mut encoder_dev_gen,
        &mut last_backend_name,
        live_gen,
        live_backend,
    );
    assert_eq!(encoder_dev_gen, 2);
    assert_eq!(last_backend_name, "dxgi_duplication");
    assert!(!needs_topology_encoder_rebuild(
        live_w,
        live_h,
        encoder_dev_gen,
        live_w,
        live_h,
        live_gen
    ));

    // P2-4: consecutive encode-error recovery must prefer manual_gpu_scale_override over ARS scale
    assert_eq!(
        resolve_recovery_encode_dims(Some((1920, 1080)), ResolutionScale::Full, 2560, 1440),
        (1920, 1080)
    );
    assert_eq!(
        resolve_recovery_encode_dims(Some((1600, 900)), ResolutionScale::Low, 2560, 1440),
        (1600, 900)
    );
    assert_eq!(
        resolve_recovery_encode_dims(None, ResolutionScale::Full, 2560, 1440),
        (2560, 1440)
    );
    assert_eq!(
        resolve_recovery_encode_dims(None, ResolutionScale::Medium, 2560, 1440),
        ResolutionScale::Medium.scale_dimensions(2560, 1440)
    );
}

#[test]
fn user_host_stop_event_name_and_live_win32_signal_sets_worker_stop() {
    assert_eq!(
        user_host_stop_event_name(9876),
        r"Local\SilkWarpV5UserHostStop_9876"
    );

    #[cfg(windows)]
    {
        use windows::core::PCWSTR;
        use windows::Win32::System::Threading::{OpenEventW, SetEvent, EVENT_MODIFY_STATE};

        let synthetic_pid = std::process::id().wrapping_add(0x3000_0000);
        let ev_name = user_host_stop_event_name(synthetic_pid);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let handle = spawn_user_host_stop_listener_for_name(&ev_name, stop_flag.clone())
            .expect("user stop listener must create event and spawn thread");
        assert!(!stop_flag.load(Ordering::SeqCst));

        let wide: Vec<u16> = ev_name.encode_utf16().chain(std::iter::once(0)).collect();
        let ev = unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(wide.as_ptr())) }
            .expect("OpenEventW must find Local\\SilkWarpV5UserHostStop_<pid>");
        let ev_guard = OwnedWinHandle(ev);
        let t0 = Instant::now();
        unsafe {
            SetEvent(ev_guard.0).expect("SetEvent must succeed");
        }

        let deadline = Instant::now() + Duration::from_millis(500);
        while !stop_flag.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            stop_flag.load(Ordering::SeqCst),
            "signaling user stop event must set worker_stop within 500ms (elapsed {:?})",
            t0.elapsed()
        );
        let _ = handle.join();
    }
}

#[test]
fn mic_device_selector_resolution_and_service_config_av1_roundtrip() {
    let devices = vec![
        AudioOutputDevice {
            id: "{0.0.0.00000000}.{11111111-1111-1111-1111-111111111111}".to_string(),
            name: "Speakers (Realtek High Definition Audio)".to_string(),
            is_default: true,
        },
        AudioOutputDevice {
            id: "{0.0.0.00000000}.{22222222-2222-2222-2222-222222222222}".to_string(),
            name: "CABLE Input (VB-Audio Virtual Cable)".to_string(),
            is_default: false,
        },
    ];

    assert_eq!(resolve_mic_output_device_id("", &devices), None);
    assert_eq!(resolve_mic_output_device_id("   ", &devices), None);
    assert_eq!(
        resolve_mic_output_device_id("cable input", &devices),
        Some("{0.0.0.00000000}.{22222222-2222-2222-2222-222222222222}".to_string())
    );
    assert_eq!(
        resolve_mic_output_device_id(
            "{0.0.0.00000000}.{11111111-1111-1111-1111-111111111111}",
            &devices
        ),
        Some("{0.0.0.00000000}.{11111111-1111-1111-1111-111111111111}".to_string())
    );
    assert_eq!(resolve_mic_output_device_id("NonExistentDevice", &devices), None);

    // Verify ServiceHostConfig normalizes "av1" and preserves mic_device
    let mut cfg = service::ServiceHostConfig {
        codec: "AV1".to_string(),
        mic_device: "  CABLE Input  ".to_string(),
        ..service::ServiceHostConfig::default()
    };
    cfg.validate_and_normalize().expect("valid service config");
    assert_eq!(cfg.codec, "av1");
    assert_eq!(cfg.mic_device, "CABLE Input");

    // Fresh idle -> active session applies --mute-host when currently unmuted,
    // whereas mid-session preempted reconnect / Relay->Direct upgrade MUST preserve manual unmute!
    assert!(should_apply_initial_host_mute(true, true, false));
    assert!(!should_apply_initial_host_mute(true, true, true));
    assert!(!should_apply_initial_host_mute(true, false, false));
    assert!(!should_apply_initial_host_mute(false, true, false));
    assert!(!should_apply_initial_host_mute(false, true, true));
}
