use crate::crypto::{
    encode_direct_probe_query, encode_direct_probe_reply, verify_direct_probe_query,
    verify_direct_probe_reply,
};
use crate::dial::{
    compute_relay_handshake_budget, encode_lan_query, encode_lan_reply, handshake_retransmit_delay,
    parse_lan_query, parse_lan_reply, run_single_sw5u_probe,
};
use crate::fec::{FrameShardCache, MAX_PENDING_GAPS};
use crate::*;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use sw_proto::{
    relay::{hash_auth_secret, hash_host_id, parse_relay_forward, DialStatus, RelayMessage},
    HandshakePayload, NackPacket, PacketKind, VideoCodec, WireHeader, PROTOCOL_VERSION,
};
use tokio::net::UdpSocket;
use sw_proto::{
    cursor::{normalize_dxgi_cursor, CursorShape, RawCursorFormat},
    fec::FecFrameAssembler,
    frame_flags, VideoShardHeader,
};

#[tokio::test]
async fn full_encrypted_udp_loopback_video_and_independent_cursor() {
    let host_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let host_addr = host_sock.local_addr().unwrap();

    let host_task = tokio::spawn(async move {
        let session = accept_client(host_sock, VideoCodec::H264, 1920, 1080, 60, 20_000)
            .await
            .unwrap();

        let raw_cursor = [0b0011_1111, 0b1111_1111, 0b0100_0000, 0b0000_0000];
        let shape = normalize_dxgi_cursor(RawCursorFormat::Monochrome, 8, 4, 1, 0, 0, &raw_cursor).unwrap();
        let mut cur_buf = Vec::new();
        shape.encode(&mut cur_buf);
        session.send_packet(PacketKind::CursorShape, 0, &cur_buf).await.unwrap();

        let frame: Vec<u8> = (0..12_000u32).map(|i| (i % 251) as u8).collect();
        let sent = session
            .send_video_frame(
                1,
                VideoCodec::H264,
                frame_flags::KEYFRAME | frame_flags::CURSOR_SEPARATED,
                1920,
                1080,
                now_us(),
                &frame,
                200,
            )
            .await
            .unwrap();
        assert!(sent >= 12);
        (shape, frame)
    });

    let client = connect_client(
        host_addr,
        VideoCodec::H264,
        1920,
        1080,
        60,
        20_000,
        Duration::from_secs(2),
    )
    .await
    .unwrap();

    let mut rx = vec![0u8; 4096];
    let mut asm = FecFrameAssembler::new(4);
    let mut got_cursor = None;
    let mut got_frame = None;
    let mut dropped_one = false;

    while got_cursor.is_none() || got_frame.is_none() {
        let (hdr, body) = client.recv_packet(&mut rx).await.unwrap();
        match hdr.kind {
            PacketKind::CursorShape => {
                got_cursor = Some(CursorShape::decode(&body).unwrap());
            }
            PacketKind::VideoShard => {
                let (sh, payload) = VideoShardHeader::decode(&body).unwrap();
                if sh.shard_idx == 2 && !dropped_one {
                    dropped_one = true;
                    continue;
                }
                if let Some(frame) = asm.push_shard(&sh, payload).unwrap() {
                    got_frame = Some(frame);
                }
            }
            _ => {}
        }
    }

    let (expected_cursor, expected_frame) = host_task.await.unwrap();
    assert_eq!(got_cursor.unwrap(), expected_cursor);
    let recovered = got_frame.unwrap();
    assert_eq!(recovered.bytes, expected_frame);
    assert_eq!(recovered.recovered_shards, 1);
}

#[test]
fn telemetry_ignores_out_of_order_packets_for_delay_gradient() {
    let mut t = ReceiverTelemetry::new();
    t.observe_packet(10, 1_000_000, 1100);
    t.observe_packet(12, 1_005_000, 1100);
    std::thread::sleep(Duration::from_millis(12));
    // Packet seq=11 arrives 12ms late with an older tx timestamp (1_002_000 < 1_005_000):
    // must NOT manufacture a false +12ms queuing-delay spike!
    t.observe_packet(11, 1_002_000, 1100);
    let report = t.build_report(1, false);
    assert!(
        report.delay_gradient_us < 4_000,
        "out-of-order packet must not spike delay_gradient_us (got {})",
        report.delay_gradient_us
    );
    assert_eq!(report.loss_permille, 0);
}

#[test]
fn lan_discovery_packet_round_trips_and_validates_magic() {
    let h = hash_host_id("sw5-host-lan-test");
    let a = hash_auth_secret("secret-lan-xyz");
    let q = encode_lan_query(h, a);
    assert_eq!(parse_lan_query(&q), Some((h, a)));
    let r = encode_lan_reply(h, 19850);
    assert_eq!(parse_lan_reply(&r), Some((h, 19850)));
    assert_eq!(parse_lan_query(&r), None);
    assert_eq!(parse_lan_reply(&q), None);
}

#[tokio::test]
async fn nack_retransmission_heals_heavy_packet_loss_over_aead_udp() {
    let host_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let host_addr = host_sock.local_addr().unwrap();

    let frame_bytes: Vec<u8> = (0..18_000u32).map(|i| ((i * 37 + 13) & 0xff) as u8).collect();
    let expected = frame_bytes.clone();

    let host_task = tokio::spawn(async move {
        let session = accept_client(host_sock, VideoCodec::Hevc, 1920, 1080, 60, 12_000)
            .await
            .unwrap();
        session
            .send_video_frame_paced(
                1,
                VideoCodec::Hevc,
                frame_flags::KEYFRAME,
                1920,
                1080,
                now_us(),
                &frame_bytes,
                100, // ~2 parity shards
                12_000,
            )
            .await
            .unwrap();

        // Wait for client's NACK packet and selectively retransmit missing shards!
        let mut buf = vec![0u8; 4096];
        let (hdr, body) = tokio::time::timeout(Duration::from_secs(2), session.recv_packet(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(hdr.kind, PacketKind::Nack);
        let nack = NackPacket::decode(&body).unwrap();
        let resent = session.retransmit_nack(&nack).await.unwrap();
        assert!(resent >= 4, "host must retransmit missing shards from ring cache");
    });

    let client = connect_client(
        host_addr,
        VideoCodec::Hevc,
        1920,
        1080,
        60,
        12_000,
        Duration::from_secs(2),
    )
    .await
    .unwrap();

    let mut rx = vec![0u8; 4096];
    let mut asm = FecFrameAssembler::new(8);
    let mut dropped_count = 0usize;
    let mut completed = None;
    let t0 = Instant::now();

    // Drop 5 consecutive shards (indices 2..=6) — far exceeding 10% FEC capacity!
    while let Ok(Ok((hdr, body))) =
        tokio::time::timeout(Duration::from_millis(80), client.recv_packet(&mut rx)).await
    {
        if hdr.kind == PacketKind::VideoShard {
            let (sh, payload) = VideoShardHeader::decode(&body).unwrap();
            if matches!(sh.shard_idx, 2..=6) && dropped_count < 5 {
                dropped_count += 1;
                continue;
            }
            if let Some(frame) = asm.push_shard_at(&sh, payload, t0).unwrap() {
                completed = Some(frame);
                break;
            }
        }
    }
    assert!(completed.is_none(), "frame must still be incomplete before NACK");

    // Trigger NACK after 25ms -> host selectively retransmits ONLY the lost shards!
    let nacks = asm.poll_nacks(t0 + Duration::from_millis(25));
    assert_eq!(nacks.len(), 1);
    let mut nb = Vec::new();
    nacks[0].encode(&mut nb);
    client.send_packet(PacketKind::Nack, 0, &nb).await.unwrap();

    while completed.is_none() {
        let (hdr, body) = tokio::time::timeout(Duration::from_secs(2), client.recv_packet(&mut rx))
            .await
            .unwrap()
            .unwrap();
        if hdr.kind == PacketKind::VideoShard {
            let (sh, payload) = VideoShardHeader::decode(&body).unwrap();
            if let Some(frame) = asm.push_shard_at(&sh, payload, t0 + Duration::from_millis(35)).unwrap() {
                completed = Some(frame);
            }
        }
    }

    host_task.await.unwrap();
    let frame = completed.expect("NACK retransmission must complete frame cleanly");
    assert_eq!(frame.bytes, expected);
    assert_eq!(asm.dropped_frames, 0);
    assert_eq!(asm.nack_recovered_frames, 1);
}

#[tokio::test]
async fn sustained_network_fluctuation_recovers_all_30_frames_in_order_with_zero_drops() {
    let host_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let host_addr = host_sock.local_addr().unwrap();

    let total_frames: u32 = 30;
    let host_task = tokio::spawn(async move {
        let session = Arc::new(
            accept_client(host_sock, VideoCodec::Hevc, 1920, 1080, 60, 12_000)
                .await
                .unwrap(),
        );
        let rx_sess = session.clone();
        let rx_handle = tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            while let Ok(Ok((hdr, body))) =
                tokio::time::timeout(Duration::from_millis(900), rx_sess.recv_packet(&mut buf)).await
            {
                if hdr.kind == PacketKind::Nack {
                    if let Ok(nack) = NackPacket::decode(&body) {
                        let _ = rx_sess.retransmit_nack(&nack).await;
                    }
                }
            }
        });

        for fid in 1..=total_frames {
            let len = if fid == 1 { 20_480 } else { 10_240 };
            let payload: Vec<u8> = (0..len).map(|i| ((i as u32 * 13 + fid * 7) & 0xff) as u8).collect();
            let flags = if fid == 1 {
                frame_flags::KEYFRAME | frame_flags::CURSOR_SEPARATED
            } else {
                frame_flags::CURSOR_SEPARATED
            };
            session
                .send_video_frame_paced(fid, VideoCodec::Hevc, flags, 1920, 1080, now_us(), &payload, 140, 12_000)
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(8)).await;
        }
        let _ = rx_handle.await;
    });

    let client = connect_client(
        host_addr,
        VideoCodec::Hevc,
        1920,
        1080,
        60,
        12_000,
        Duration::from_secs(2),
    )
    .await
    .unwrap();

    let mut rx = vec![0u8; 4096];
    let mut asm = FecFrameAssembler::new(24);
    // Use 60ms simulated RTT budget (especially resilient to macOS CI VM scheduler stalls)
    // while still verifying strict in-order 1-RTT NACK recovery of all 5 burst drops.
    asm.set_rtt_ms(if std::env::var_os("CI").is_some() { 100 } else { 40 });
    let mut delivered_ids: Vec<u32> = Vec::new();
    let mut injected_drops = std::collections::HashSet::<(u32, u16)>::new();
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut last_delivery = Instant::now();
    let mut max_gap = Duration::ZERO;

    while delivered_ids.len() < total_frames as usize && Instant::now() < deadline {
        let mut next_pkt =
            match tokio::time::timeout(Duration::from_millis(5), client.recv_packet(&mut rx)).await {
                Ok(Ok(pkt)) => Some(pkt),
                _ => None,
            };
        let mut drained = 0usize;
        while let Some((hdr, body)) = next_pkt {
            if hdr.kind == PacketKind::VideoShard {
                let (sh, payload) = VideoShardHeader::decode(&body).unwrap();
                // Inject severe burst loss (> FEC capacity) on frames 5, 10, 15, 20, 25 once per shard!
                let burst_target = matches!(sh.frame_id, 5 | 10 | 15 | 20 | 25)
                    && matches!(sh.shard_idx, 1..=4);
                if burst_target && injected_drops.insert((sh.frame_id, sh.shard_idx)) {
                    // drop first arrival once to force 1-RTT NACK recovery
                } else if let Some(frame) = asm.push_shard(&sh, payload).unwrap() {
                    let gap = last_delivery.elapsed();
                    if gap > max_gap {
                        max_gap = gap;
                    }
                    last_delivery = Instant::now();
                    delivered_ids.push(frame.frame_id);
                }
            }
            if drained < 64 {
                drained += 1;
                next_pkt = client.try_recv_packet(&mut rx);
            } else {
                next_pkt = None;
            }
        }
        let now_tick = Instant::now();
        for nack in asm.poll_nacks(now_tick) {
            let mut nb = Vec::with_capacity(6 + nack.missing_shards.len() * 2);
            nack.encode(&mut nb);
            let _ = client.send_packet(PacketKind::Nack, 0, &nb).await;
        }
        for frame in asm.drain_ready(now_tick) {
            let gap = last_delivery.elapsed();
            if gap > max_gap {
                max_gap = gap;
            }
            last_delivery = Instant::now();
            delivered_ids.push(frame.frame_id);
        }
    }

    host_task.await.unwrap();
    let expected_ids: Vec<u32> = (1..=total_frames).collect();
    assert_eq!(delivered_ids, expected_ids, "all 30 frames must deliver in strict order despite 5 heavy burst drops");
    assert_eq!(asm.dropped_frames, 0, "zero frames may drop during burst fluctuation");
    assert!(asm.nack_recovered_frames >= 5, "all 5 heavy burst-drop frames must heal via 1-RTT NACK (got {})", asm.nack_recovered_frames);
    let max_gap_limit = if std::env::var_os("CI").is_some() {
        Duration::from_millis(600)
    } else {
        Duration::from_millis(250)
    };
    assert!(max_gap < max_gap_limit, "max recovery gap must stay under {:?} (got {:?})", max_gap_limit, max_gap);
}

#[tokio::test]
async fn host_active_session_immediately_preempts_on_client_reconnect_handshake() {
    let host_sock = bind_udp_socket("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let host_addr = host_sock.local_addr().unwrap();

    let host_task = tokio::spawn(async move {
        let sess1 = accept_client(
            host_sock.clone(),
            VideoCodec::Hevc,
            2560,
            1440,
            60,
            20_000,
        )
        .await
        .unwrap();

        // Active Session #1 waits on recv_packet_host: when client #2 reconnects from a new
        // UDP port, host MUST immediately intercept NewHandshake (no 10s deadlock!).
        let mut rx = vec![0u8; 4096];
        let pending = match tokio::time::timeout(
            Duration::from_secs(2),
            sess1.recv_packet_host(&mut rx, None),
        )
        .await
        .expect("host must not time out waiting for reconnect preemption")
        .unwrap()
        {
            HostRecvEvent::NewHandshake(p) => p,
            HostRecvEvent::Packet(..) => panic!("expected NewHandshake preemption event"),
        };

        let sess2 = complete_pending_host_handshake(
            host_sock,
            pending,
            VideoCodec::Hevc,
            2560,
            1440,
            60,
            20_000,
        )
        .await
        .unwrap();
        sess2.send_packet(PacketKind::Pong, 0, b"reconnected").await.unwrap();
    });

    let _client1 = connect_client(
        host_addr,
        VideoCodec::Hevc,
        2560,
        1440,
        60,
        20_000,
        Duration::from_secs(2),
    )
    .await
    .unwrap();

    // Simulate abrupt background reconnect from a brand-new ephemeral UDP port WITHOUT sending Disconnect!
    let t0 = Instant::now();
    let client2 = connect_client(
        host_addr,
        VideoCodec::Hevc,
        2560,
        1440,
        60,
        20_000,
        Duration::from_secs(2),
    )
    .await
    .expect("reconnecting client must preempt active stale host session immediately");
    assert!(
        t0.elapsed() < Duration::from_millis(500),
        "reconnect preemption must finish in <500ms, took {:?}",
        t0.elapsed()
    );

    let mut rx = vec![0u8; 1024];
    let (hdr, body) = tokio::time::timeout(Duration::from_secs(1), client2.recv_packet(&mut rx))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(hdr.kind, PacketKind::Pong);
    assert_eq!(body, b"reconnected");

    host_task.await.unwrap();
}

#[test]
fn frame_shard_cache_pins_latest_keyframe_beyond_ring_capacity() {
    let mut cache = FrameShardCache::new(8);
    let kf_shards = Arc::new(vec![(0u16, b"kf-shard-0".to_vec()), (0u16, b"kf-shard-1".to_vec())]);
    cache.insert_frame(1, true, kf_shards);
    for fid in 2..=30u32 {
        cache.insert_frame(fid, false, Arc::new(vec![(0u16, vec![fid as u8])]));
    }
    // Even after 29 subsequent P-frames overflowed the 8-frame ring, Frame #1 (pinned IDR) MUST still hit!
    let hit = cache.lookup(1, &[0, 1]);
    assert_eq!(hit.len(), 2);
    assert_eq!(hit[0].1, b"kf-shard-0");
    assert_eq!(hit[1].1, b"kf-shard-1");
}

#[tokio::test]
async fn host_active_session_ignores_retransmitted_same_hello_and_resends_ack() {
    // Reproduces >=220ms RTT: client transmits Hello #1, then retransmits the EXACT SAME
    // HandshakeHello (same ephemeral_pubkey + session_nonce) while Ack #1 is still in flight.
    // Host MUST NOT self-preempt / re-key; instead it resends the original Ack verbatim and
    // continues decrypting packets on the original session cipher!
    let host_sock = bind_udp_socket("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let host_addr = host_sock.local_addr().unwrap();

    let client_sock = bind_udp_socket("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let kp = EphemeralKeypair::generate();
    let mut client_nonce = [0u8; 16];
    OsRng.fill_bytes(&mut client_nonce);
    let hello = HandshakePayload {
        ephemeral_pubkey: kp.public,
        session_nonce: client_nonce,
        preferred_codec: VideoCodec::Hevc,
        max_width: 2560,
        max_height: 1440,
        target_fps: 60,
        target_bitrate_kbps: 20_000,
        supports_independent_cursor: true,
        prefer_yuv444: false,
        auth_tag: None,
    };
    let mut hello_pkt = Vec::with_capacity(128);
    WireHeader {
        version: PROTOCOL_VERSION,
        kind: PacketKind::HandshakeHello,
        flags: 0,
        seq: 0,
        timestamp_us: now_us(),
    }
    .encode(&mut hello_pkt);
    hello.encode(&mut hello_pkt);

    let host_sock_clone = host_sock.clone();
    let host_task = tokio::spawn(async move {
        let sess1 = accept_client(
            host_sock_clone.clone(),
            VideoCodec::Hevc,
            2560,
            1440,
            60,
            20_000,
        )
        .await
        .unwrap();

        // Next event MUST be the encrypted Ping from client #1 (duplicate Hello #2 was absorbed
        // idempotently without self-preempting!).
        let mut rx = vec![0u8; 4096];
        match tokio::time::timeout(
            Duration::from_secs(2),
            sess1.recv_packet_host(&mut rx, None),
        )
        .await
        .expect("host must receive encrypted Ping without self-preempting")
        .unwrap()
        {
            HostRecvEvent::Packet(hdr, body) => {
                assert_eq!(hdr.kind, PacketKind::Ping);
                assert_eq!(body, b"same-key-alive");
            }
            HostRecvEvent::NewHandshake(_) => {
                panic!("duplicate HandshakeHello from same client must NEVER self-preempt!")
            }
        }

        // A genuinely new client (different pubkey + nonce) MUST still preempt immediately!
        let pending = match tokio::time::timeout(
            Duration::from_secs(2),
            sess1.recv_packet_host(&mut rx, None),
        )
        .await
        .expect("host must preempt on genuinely new client handshake")
        .unwrap()
        {
            HostRecvEvent::NewHandshake(p) => p,
            HostRecvEvent::Packet(..) => panic!("expected NewHandshake for new client"),
        };
        let _sess2 = complete_pending_host_handshake(
            host_sock_clone,
            pending,
            VideoCodec::Hevc,
            2560,
            1440,
            60,
            20_000,
        )
        .await
        .unwrap();
    });

    // 1. Send Hello #1 and receive Ack #1
    client_sock.send_to(&hello_pkt, host_addr).await.unwrap();
    let mut ack1_buf = vec![0u8; 2048];
    let (n1, _) = tokio::time::timeout(Duration::from_secs(1), client_sock.recv_from(&mut ack1_buf))
        .await
        .unwrap()
        .unwrap();
    let (hdr1, body1) = WireHeader::decode(&ack1_buf[..n1]).unwrap();
    assert_eq!(hdr1.kind, PacketKind::HandshakeAck);
    let ack1 = HandshakePayload::decode(body1).unwrap();

    // 2. Retransmit the EXACT SAME Hello #2 (simulating 220ms retransmit arriving at 355ms)
    client_sock.send_to(&hello_pkt, host_addr).await.unwrap();
    let mut ack2_buf = vec![0u8; 2048];
    let (n2, _) = tokio::time::timeout(Duration::from_secs(1), client_sock.recv_from(&mut ack2_buf))
        .await
        .unwrap()
        .unwrap();
    let (hdr2, body2) = WireHeader::decode(&ack2_buf[..n2]).unwrap();
    assert_eq!(hdr2.kind, PacketKind::HandshakeAck);
    let ack2 = HandshakePayload::decode(body2).unwrap();
    assert_eq!(ack1.ephemeral_pubkey, ack2.ephemeral_pubkey, "idempotent Ack must reuse host pubkey");
    assert_eq!(ack1.session_nonce, ack2.session_nonce, "idempotent Ack must reuse host nonce");

    // 3. Encrypt and send a Ping using Cipher #1 -> host MUST decrypt cleanly!
    let cipher1 = kp.derive_cipher(
        Role::Client,
        ack1.ephemeral_pubkey,
        client_nonce,
        ack1.session_nonce,
    );
    let sealed = cipher1
        .seal(
            &WireHeader {
                version: PROTOCOL_VERSION,
                kind: PacketKind::Ping,
                flags: 0,
                seq: 1,
                timestamp_us: now_us(),
            },
            b"same-key-alive",
        )
        .unwrap();
    client_sock.send_to(&sealed, host_addr).await.unwrap();

    // 4. Now connect a genuinely new client with fresh keys -> must preempt immediately!
    let _client2 = connect_client(
        host_addr,
        VideoCodec::Hevc,
        2560,
        1440,
        60,
        20_000,
        Duration::from_secs(2),
    )
    .await
    .expect("fresh client handshake must preempt active session");

    host_task.await.unwrap();
}

#[test]
fn telemetry_does_not_report_false_loss_on_cross_window_reordering() {
    let mut t = ReceiverTelemetry::new();
    t.observe_packet(100, 1_000, 1000);
    // Packet 105 arrives right before the 100ms feedback boundary while 101..104 are 3ms late
    t.observe_packet(105, 6_000, 1000);
    let r1 = t.build_report(1, false);
    assert_eq!(
        r1.loss_permille, 0,
        "harmless 4-packet reordering across window boundary must NOT trigger false loss"
    );
    // Delayed 101..104 arrive right after boundary
    for s in 101..=104 {
        t.observe_packet(s, u64::from(s) * 1000, 1000);
    }
    for s in 106..=115 {
        t.observe_packet(s, u64::from(s) * 1000, 1000);
    }
    let r2 = t.build_report(2, false);
    assert_eq!(r2.loss_permille, 0);

    // Now genuinely drop 116..118 while 119..130 arrive -> must accurately report loss!
    for s in 119..=130 {
        t.observe_packet(s, u64::from(s) * 1000, 1000);
    }
    let r3 = t.build_report(3, false);
    assert!(
        r3.loss_permille >= 150 && r3.loss_permille <= 300,
        "genuine 3-of-15 packet loss must report ~200 permille (got {})",
        r3.loss_permille
    );
}

#[test]
fn telemetry_ewma_stays_active_at_1ms_lan_and_absorbs_single_45ms_spike() {
    let mut t = ReceiverTelemetry::new();
    t.seed_rtt_us(4_000);
    // Simulate 30 steady sub-ms LAN pings so EWMA converges all the way to the 1_000us floor.
    for _ in 0..30 {
        t.update_rtt_ewma(500);
    }
    assert_eq!(t.last_rtt_us, 1_000);

    // A single 45ms OS/NIC scheduling spike MUST stay EWMA-smoothed (12_000us), NEVER jump to 45_000us!
    t.update_rtt_ewma(45_000);
    assert_eq!(
        t.last_rtt_us, 12_000,
        "1ms LAN EWMA must smooth single 45ms spike to 12ms instead of jumping directly"
    );
}

#[test]
fn telemetry_pending_gaps_handles_u32_wraparound_large_jump_and_idle_expiry() {
    let mut t = ReceiverTelemetry::new();
    // 1. u32::MAX -> 0 wraparound with minor out-of-order delivery across the wrap boundary
    t.observe_packet(u32::MAX - 1, 1_000, 1000);
    t.observe_packet(1, 3_000, 1000); // skips u32::MAX and 0
    t.observe_packet(u32::MAX, 2_000, 1000);
    t.observe_packet(0, 2_500, 1000);
    let r_wrap = t.build_report(1, false);
    assert_eq!(r_wrap.loss_permille, 0, "u32 wraparound reorder must report 0 loss");

    // 2. Huge sequence jump (>64 and >512) must cap pending_gaps memory and account for direct loss
    t.observe_packet(1000, 10_000, 1000);
    assert!(t.pending_gaps.len() <= MAX_PENDING_GAPS);
    let r_jump = t.build_report(2, false);
    assert!(r_jump.loss_permille > 900, "huge burst jump must report severe loss");

    // 3. Idle tail-drop: gap ages out cleanly after REORDER_LOSS_GRACE_TIME (60ms)
    t.pending_gaps.clear();
    t.observe_packet(1001, 20_000, 1000);
    t.observe_packet(1003, 22_000, 1000); // seq 1002 missing
    std::thread::sleep(Duration::from_millis(75));
    let r_idle = t.build_report(3, false);
    assert!(
        r_idle.loss_permille >= 300,
        "tail-dropped seq 1002 must mature after 60ms idle grace (got {})",
        r_idle.loss_permille
    );
}

#[tokio::test]
async fn host_active_session_migrates_seamlessly_on_direct_nat_port_rebind() {
    let host_sock = bind_udp_socket("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let host_addr = host_sock.local_addr().unwrap();

    let client_sock1 = bind_udp_socket("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let client_sock2 = bind_udp_socket("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let rebound_addr = client_sock2.local_addr().unwrap();

    let kp = EphemeralKeypair::generate();
    let mut client_nonce = [0u8; 16];
    OsRng.fill_bytes(&mut client_nonce);
    let hello = HandshakePayload {
        ephemeral_pubkey: kp.public,
        session_nonce: client_nonce,
        preferred_codec: VideoCodec::Hevc,
        max_width: 1920,
        max_height: 1080,
        target_fps: 60,
        target_bitrate_kbps: 10_000,
        supports_independent_cursor: true,
        prefer_yuv444: false,
        auth_tag: None,
    };
    let mut hello_pkt = Vec::with_capacity(128);
    WireHeader {
        version: PROTOCOL_VERSION,
        kind: PacketKind::HandshakeHello,
        flags: 0,
        seq: 0,
        timestamp_us: now_us(),
    }
    .encode(&mut hello_pkt);
    hello.encode(&mut hello_pkt);

    let host_task = tokio::spawn(async move {
        let sess = accept_client(
            host_sock,
            VideoCodec::Hevc,
            1920,
            1080,
            60,
            10_000,
        )
        .await
        .unwrap();
        let mut rx = vec![0u8; 4096];
        match tokio::time::timeout(
            Duration::from_secs(2),
            sess.recv_packet_host(&mut rx, None),
        )
        .await
        .unwrap()
        .unwrap()
        {
            HostRecvEvent::Packet(hdr, body) => {
                assert_eq!(hdr.kind, PacketKind::Ping);
                assert_eq!(body, b"nat-rebound");
            }
            HostRecvEvent::NewHandshake(_) => panic!("authenticated NAT rebind must not preempt"),
        }
        // Route must now point at the client's rebound UDP port!
        assert_eq!(sess.peer_addr(), rebound_addr);
        sess.send_packet(PacketKind::Pong, 0, b"migrated-ok").await.unwrap();
    });

    client_sock1.send_to(&hello_pkt, host_addr).await.unwrap();
    let mut ack_buf = vec![0u8; 2048];
    let (n, _) = tokio::time::timeout(Duration::from_secs(1), client_sock1.recv_from(&mut ack_buf))
        .await
        .unwrap()
        .unwrap();
    let (_, body) = WireHeader::decode(&ack_buf[..n]).unwrap();
    let ack = HandshakePayload::decode(body).unwrap();
    let cipher = kp.derive_cipher(
        Role::Client,
        ack.ephemeral_pubkey,
        client_nonce,
        ack.session_nonce,
    );

    // Client's NAT suddenly rebinds to `client_sock2` (same IP, brand-new UDP port):
    let sealed = cipher
        .seal(
            &WireHeader {
                version: PROTOCOL_VERSION,
                kind: PacketKind::Ping,
                flags: 0,
                seq: 1,
                timestamp_us: now_us(),
            },
            b"nat-rebound",
        )
        .unwrap();
    client_sock2.send_to(&sealed, host_addr).await.unwrap();

    // Host must send the encrypted Pong straight back to `client_sock2` with ZERO reconnect!
    let mut pong_buf = vec![0u8; 2048];
    let (pn, _) = tokio::time::timeout(Duration::from_secs(1), client_sock2.recv_from(&mut pong_buf))
        .await
        .unwrap()
        .unwrap();
    let (phdr, pbody) = cipher.open(&pong_buf[..pn]).unwrap();
    assert_eq!(phdr.kind, PacketKind::Pong);
    assert_eq!(pbody, b"migrated-ok");

    host_task.await.unwrap();
}

#[test]
fn handshake_retransmit_backoff_follows_260_380_520_schedule() {
    assert_eq!(handshake_retransmit_delay(0), Duration::from_millis(260));
    assert_eq!(handshake_retransmit_delay(1), Duration::from_millis(380));
    assert_eq!(handshake_retransmit_delay(2), Duration::from_millis(520));
    assert_eq!(handshake_retransmit_delay(3), Duration::from_millis(520));
    assert_eq!(handshake_retransmit_delay(5), Duration::from_millis(520));
}

#[test]
fn prioritize_relays_demotes_failed_relay_to_tail_and_preserves_single() {
    let r1: SocketAddr = "127.0.0.1:19851".parse().unwrap();
    let r2: SocketAddr = "127.0.0.1:19852".parse().unwrap();
    let r3: SocketAddr = "127.0.0.1:19853".parse().unwrap();

    // Deduplicates & preserves order when no demoted hint
    assert_eq!(prioritize_relays(&[r1, r2, r1, r3], None), vec![r1, r2, r3]);
    // Moves demoted relay strictly to tail while preserving healthy order
    assert_eq!(
        prioritize_relays(&[r1, r2, r3, r1], Some(r1)),
        vec![r2, r3, r1]
    );
    assert_eq!(prioritize_relays(&[r1, r2], Some(r1)), vec![r2, r1]);
    // Single relay is preserved and NEVER dropped
    assert_eq!(prioritize_relays(&[r1], Some(r1)), vec![r1]);
    // Unknown demoted address leaves list untouched
    assert_eq!(prioritize_relays(&[r1, r2], Some(r3)), vec![r1, r2]);
    assert!(prioritize_relays(&[], Some(r1)).is_empty());
}

#[tokio::test]
async fn happy_eyeballs_races_dead_and_live_direct_addrs_under_250ms() {
    // 3 silent blackhole UDP sockets (receive nothing, send nothing) + 1 live local host
    let dead1 = bind_udp_socket("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let dead2 = bind_udp_socket("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let dead3 = bind_udp_socket("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let host_sock = bind_udp_socket("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let host_addr = host_sock.local_addr().unwrap();

    let host_task = tokio::spawn(async move {
        let sess = accept_client(host_sock, VideoCodec::Hevc, 1920, 1080, 60, 20_000)
            .await
            .unwrap();
        let mut rx = vec![0u8; 2048];
        match tokio::time::timeout(
            Duration::from_secs(1),
            sess.recv_packet_host(&mut rx, None),
        )
        .await
        .unwrap()
        .unwrap()
        {
            HostRecvEvent::Packet(hdr, body) => {
                assert_eq!(hdr.kind, PacketKind::Ping);
                assert_eq!(body, b"happy-ok");
                sess.send_packet(PacketKind::Pong, 0, b"happy-pong")
                    .await
                    .unwrap();
            }
            HostRecvEvent::NewHandshake(_) => {
                panic!("Happy-Eyeballs shared identity must never self-preempt!")
            }
        }
    });

    let addrs = [
        dead1.local_addr().unwrap(),
        dead2.local_addr().unwrap(),
        dead3.local_addr().unwrap(),
        host_addr,
    ];
    let t0 = Instant::now();
    let client_sess = connect_client_smart(
        &addrs,
        &[],
        "",
        "",
        false,
        VideoCodec::Hevc,
        1920,
        1080,
        60,
        20_000,
        Duration::from_secs(3),
    )
    .await
    .expect("Happy-Eyeballs race must succeed on the live 4th candidate");
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_millis(250),
        "Happy-Eyeballs must beat serial 3x650ms dead timeout (<250ms, got {:?})",
        elapsed
    );
    assert!(client_sess.active_relay_addr().is_none());

    client_sess
        .send_packet(PacketKind::Ping, 0, b"happy-ok")
        .await
        .unwrap();
    let mut rx = vec![0u8; 2048];
    let (hdr, body) = tokio::time::timeout(
        Duration::from_secs(1),
        client_sess.recv_packet(&mut rx),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(hdr.kind, PacketKind::Pong);
    assert_eq!(body, b"happy-pong");
    host_task.await.unwrap();
}

#[tokio::test]
async fn multi_relay_connect_skips_demoted_or_blackhole_relay_to_healthy_backup() {
    /// Minimal in-process UDP relay test harness (`blackhole_data == true` answers ClientDial OK
    /// immediately to simulate a control-plane-alive / data-plane-dead relay!).
    async fn spawn_mock_relay(
        blackhole_data: bool,
        dial_delay: Duration,
    ) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let sock = bind_udp_socket("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = sock.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let mut host_map: HashMap<u64, SocketAddr> = HashMap::new();
            let mut routes: HashMap<u64, (SocketAddr, SocketAddr)> = HashMap::new();
            let mut next_tok: u64 = 100;
            let mut buf = vec![0u8; 4096];
            loop {
                let Ok((n, from)) = sock.recv_from(&mut buf).await else {
                    break;
                };
                let raw = &buf[..n];
                if let Some((tok, payload)) = parse_relay_forward(raw) {
                    if blackhole_data {
                        continue;
                    }
                    if let Some(&(h_addr, c_addr)) = routes.get(&tok) {
                        let target = if from == h_addr { c_addr } else { h_addr };
                        let mut out = Vec::with_capacity(payload.len() + 16);
                        wrap_relay_forward(tok, payload, &mut out);
                        let _ = sock.send_to(&out, target).await;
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
                            let _ = sock.send_to(&ack, from).await;
                        }
                        RelayMessage::ClientDial { host_id_hash, .. } => {
                            if !dial_delay.is_zero() {
                                tokio::time::sleep(dial_delay).await;
                            }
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
                            let _ = sock.send_to(&resp, from).await;
                        }
                        _ => {}
                    }
                }
            }
        });
        (addr, handle)
    }

    let (bad_relay, bad_h) = spawn_mock_relay(true, Duration::ZERO).await;
    let (good_relay, good_h) = spawn_mock_relay(false, Duration::ZERO).await;
    let host_id = "test-multi-relay-host";
    let secret = "test-secret";

    // Case 1: `bad_relay` is demoted -> healthy backup `good_relay` is dialed exclusively first!
    {
        let host_sock = bind_udp_socket("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let relay_cfg = HostRelayConfig {
            relay_addrs: vec![bad_relay, good_relay],
            relay_hostnames: vec![],
            host_id: host_id.to_string(),
            secret: secret.to_string(),
        };
        let host_task = tokio::spawn(async move {
            accept_client_with_relay(
                host_sock,
                Some(&relay_cfg),
                VideoCodec::Hevc,
                1920,
                1080,
                60,
                20_000,
            )
            .await
            .unwrap()
        });
        tokio::time::sleep(Duration::from_millis(60)).await;

        let t0 = Instant::now();
        let client = connect_client_smart_with_relay_hint(
            &[],
            &[bad_relay, good_relay],
            host_id,
            secret,
            true,
            VideoCodec::Hevc,
            1920,
            1080,
            60,
            20_000,
            Duration::from_secs(4),
            Some(bad_relay),
        )
        .await
        .expect("demoted bad_relay must allow instant connect via healthy backup");
        assert_eq!(client.active_relay_addr(), Some(good_relay));
        assert!(
            t0.elapsed() < Duration::from_millis(800),
            "healthy priority batch must skip demoted relay immediately (got {:?})",
            t0.elapsed()
        );
        let _host_sess = host_task.await.unwrap();
    }

    // Case 2: No demoted hint — even if `bad_relay` answers ClientDial first and blackholes data,
    // client automatically fails over to `good_relay`!
    {
        let host_sock = bind_udp_socket("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let relay_cfg = HostRelayConfig {
            relay_addrs: vec![bad_relay, good_relay],
            relay_hostnames: vec![],
            host_id: host_id.to_string(),
            secret: secret.to_string(),
        };
        let host_task = tokio::spawn(async move {
            accept_client_with_relay(
                host_sock,
                Some(&relay_cfg),
                VideoCodec::Hevc,
                1920,
                1080,
                60,
                20_000,
            )
            .await
            .unwrap()
        });
        tokio::time::sleep(Duration::from_millis(60)).await;

        let client = connect_client_smart_with_relay_hint(
            &[],
            &[bad_relay, good_relay],
            host_id,
            secret,
            true,
            VideoCodec::Hevc,
            1920,
            1080,
            60,
            20_000,
            Duration::from_secs(5),
            None,
        )
        .await
        .expect("blackhole relay handshake timeout must fail over to healthy backup relay");
        assert_eq!(client.active_relay_addr(), Some(good_relay));
        let _host_sess = host_task.await.unwrap();
    }

    // Case 3: 3 relays with 1 demoted (`demoted_healthy`) and 2 healthy (`bad_relay` blackhole + `good_sibling`):
    // Force `bad_relay` to answer ClientDial first (good_sibling delays 40ms) and blackhole data;
    // per-node budget tightening MUST leave sufficient batch quota to reach sibling `good_sibling`
    // instead of skipping it and falling back to `demoted_healthy`!
    {
        let (demoted_healthy, demoted_h) = spawn_mock_relay(false, Duration::ZERO).await;
        let (good_sibling, good_sib_h) =
            spawn_mock_relay(false, Duration::from_millis(40)).await;
        let host_sock = bind_udp_socket("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let relay_cfg = HostRelayConfig {
            relay_addrs: vec![demoted_healthy, bad_relay, good_sibling],
            relay_hostnames: vec![],
            host_id: host_id.to_string(),
            secret: secret.to_string(),
        };
        let host_task = tokio::spawn(async move {
            accept_client_with_relay(
                host_sock,
                Some(&relay_cfg),
                VideoCodec::Hevc,
                1920,
                1080,
                60,
                20_000,
            )
            .await
            .unwrap()
        });
        tokio::time::sleep(Duration::from_millis(60)).await;

        let client = connect_client_smart_with_relay_hint(
            &[],
            &[demoted_healthy, bad_relay, good_sibling],
            host_id,
            secret,
            true,
            VideoCodec::Hevc,
            1920,
            1080,
            60,
            20_000,
            Duration::from_secs(5),
            Some(demoted_healthy),
        )
        .await
        .expect("blackhole sibling in healthy batch must fail over to healthy sibling, not demoted relay");
        assert_eq!(
            client.active_relay_addr(),
            Some(good_sibling),
            "must select healthy sibling good_sibling rather than skipping to demoted_healthy"
        );
        let _host_sess = host_task.await.unwrap();
        demoted_h.abort();
        good_sib_h.abort();
    }

    bad_h.abort();
    good_h.abort();
}

#[tokio::test]
async fn smart_connect_overall_deadline_and_multi_relay_budget_split() {
    // 1. Verify multi-node handshake budget caps at 1100ms and splits fairly across siblings
    assert_eq!(
        compute_relay_handshake_budget(
            Duration::from_millis(2200),
            Duration::from_millis(4500),
            1,
            true
        ),
        Duration::from_millis(1100)
    );
    assert_eq!(
        compute_relay_handshake_budget(
            Duration::from_millis(1800),
            Duration::from_millis(4000),
            1,
            true
        ),
        Duration::from_millis(900)
    );
    assert_eq!(
        compute_relay_handshake_budget(
            Duration::from_millis(1800),
            Duration::from_millis(4000),
            2,
            true
        ),
        Duration::from_millis(600)
    );
    assert_eq!(
        compute_relay_handshake_budget(
            Duration::from_millis(900),
            Duration::from_millis(3000),
            0,
            true
        ),
        Duration::from_millis(900)
    );
    assert_eq!(
        compute_relay_handshake_budget(
            Duration::from_millis(3000),
            Duration::from_millis(3000),
            0,
            false
        ),
        Duration::from_millis(3000)
    );

    // 2. Verify overall_deadline is anchored at entry (Phase 1 + Phase 2-4 do NOT exceed timeout + small jitter)
    let dead_direct = bind_udp_socket("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let dead_relay = bind_udp_socket("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let timeout = Duration::from_millis(1100);
    let t0 = Instant::now();
    let res = connect_client_smart_with_relay_hint(
        &[dead_direct.local_addr().unwrap()],
        &[dead_relay.local_addr().unwrap()],
        "nonexistent-host",
        "secret",
        false,
        VideoCodec::Hevc,
        1920,
        1080,
        60,
        20_000,
        timeout,
        None,
    )
    .await;
    assert!(res.is_err());
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_millis(1500),
        "overall_deadline anchored at entry must keep Phase 1 + Phase 2-4 within ~1100ms (got {:?})",
        elapsed
    );
}

#[test]
fn telemetry_filters_sparse_interframe_gradient_but_preserves_loss() {
    // 1. Only 2 packets 125ms apart with ~12ms jitter (<3 gradient samples) -> delay_gradient_us == 0
    let mut t = ReceiverTelemetry::new();
    t.observe_packet(1, 1_000_000, 1100);
    std::thread::sleep(Duration::from_millis(137));
    t.observe_packet(2, 1_125_000, 1100);
    let r_sparse = t.build_report(1, false);
    assert_eq!(
        r_sparse.delay_gradient_us, 0,
        "2 sparse packets must not manufacture a fake queuing-delay gradient"
    );
    assert_eq!(r_sparse.loss_permille, 0);

    // 2. Even with 4 packets, inter-frame gaps >150ms are excluded from gradient accumulation
    let mut t_gap = ReceiverTelemetry::new();
    t_gap.observe_packet(10, 1_000_000, 1100);
    for k in 1..=3u32 {
        std::thread::sleep(Duration::from_millis(20));
        t_gap.observe_packet(10 + k, 1_000_000 + u64::from(k) * 200_000, 1100);
    }
    let r_gap = t_gap.build_report(2, false);
    assert_eq!(r_gap.delay_gradient_us, 0);

    // 3. >= 4 closely spaced packets (10ms tx delta, ~25ms rx delta) accurately report positive gradient
    let mut t_queue = ReceiverTelemetry::new();
    t_queue.observe_packet(100, 5_000_000, 1100);
    for k in 1..=4u32 {
        std::thread::sleep(Duration::from_millis(22));
        t_queue.observe_packet(100 + k, 5_000_000 + u64::from(k) * 5_000, 1100);
    }
    let r_queue = t_queue.build_report(3, false);
    assert!(
        r_queue.delay_gradient_us >= 8_000,
        "genuine multi-packet queuing buildup must report positive gradient (got {})",
        r_queue.delay_gradient_us
    );
}

#[tokio::test]
async fn handshake_honors_client_35m_above_host_default_20m() {
    // Case 1: Host default 20_000 kbps + client Ultra 35_000 kbps -> negotiated 35_000 kbps!
    {
        let host_sock = bind_udp_socket("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let host_addr = host_sock.local_addr().unwrap();
        let host_task = tokio::spawn(async move {
            accept_client(host_sock, VideoCodec::Hevc, 3840, 2160, 60, 20_000)
                .await
                .unwrap()
        });
        let client = connect_client(
            host_addr,
            VideoCodec::Hevc,
            3840,
            2160,
            60,
            35_000,
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        let host = host_task.await.unwrap();
        assert_eq!(client.negotiated.target_bitrate_kbps, 35_000);
        assert_eq!(host.negotiated.target_bitrate_kbps, 35_000);
    }

    // Case 2: Host default 20_000 kbps + client 5_000 kbps -> negotiated 5_000 kbps
    {
        let host_sock = bind_udp_socket("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let host_addr = host_sock.local_addr().unwrap();
        let host_task = tokio::spawn(async move {
            accept_client(host_sock, VideoCodec::Hevc, 1920, 1080, 60, 20_000)
                .await
                .unwrap()
        });
        let client = connect_client(
            host_addr,
            VideoCodec::Hevc,
            1920,
            1080,
            60,
            5_000,
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        let host = host_task.await.unwrap();
        assert_eq!(client.negotiated.target_bitrate_kbps, 5_000);
        assert_eq!(host.negotiated.target_bitrate_kbps, 5_000);
    }

    // Case 3: Host explicitly configured to 60_000 kbps + client 60_000 kbps -> 60_000 kbps
    {
        let host_sock = bind_udp_socket("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let host_addr = host_sock.local_addr().unwrap();
        let host_task = tokio::spawn(async move {
            accept_client(host_sock, VideoCodec::Hevc, 3840, 2160, 60, 60_000)
                .await
                .unwrap()
        });
        let client = connect_client(
            host_addr,
            VideoCodec::Hevc,
            3840,
            2160,
            60,
            60_000,
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        let host = host_task.await.unwrap();
        assert_eq!(client.negotiated.target_bitrate_kbps, 60_000);
        assert_eq!(host.negotiated.target_bitrate_kbps, 60_000);
    }
}

#[tokio::test]
async fn t_auth_03_direct_psk_mutual_auth_and_preemption_protection() {
    const SECRET: &str = "sw5-beta24-super-secret-psk";

    // 0. HostRelayConfig Debug must NEVER print plaintext secret
    let cfg_dbg = format!(
        "{:?}",
        HostRelayConfig {
            relay_addrs: vec![],
            relay_hostnames: vec![],
            host_id: "host-a".to_string(),
            secret: SECRET.to_string(),
        }
    );
    assert!(!cfg_dbg.contains(SECRET));
    assert!(cfg_dbg.contains("[REDACTED]"));

    // 1. Wrong secret & empty secret rejected; matching secret succeeds; unauthorized preemption
    //    during active session is dropped while active session stays healthy; authorized preemption succeeds.
    let host_sock = bind_udp_socket("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let host_addr = host_sock.local_addr().unwrap();

    let host_sock_srv = host_sock.clone();
    let host_task = tokio::spawn(async move {
        let sess1 = accept_client_with_secret(
            host_sock_srv.clone(),
            VideoCodec::Hevc,
            2560,
            1440,
            144,
            35_000,
            SECRET,
        )
        .await
        .expect("host must accept client with matching PSK");
        assert_eq!(sess1.negotiated.target_fps, 120);

        // Receive Ping from client #1 AFTER an attacker fires forged preemption Hellos!
        let mut rx = vec![0u8; 4096];
        match tokio::time::timeout(
            Duration::from_secs(3),
            sess1.recv_packet_host(&mut rx, None),
        )
        .await
        .expect("active session must still receive Ping after forged preemption attempts")
        .unwrap()
        {
            HostRecvEvent::Packet(hdr, body) => {
                assert_eq!(hdr.kind, PacketKind::Ping);
                assert_eq!(body, b"still-alive-under-attack");
            }
            HostRecvEvent::NewHandshake(_) => {
                panic!("forged/unauthenticated HandshakeHello must NEVER preempt an active session!");
            }
        }

        // Now an authorized client with matching PSK MUST preempt cleanly!
        let pending = match tokio::time::timeout(
            Duration::from_secs(3),
            sess1.recv_packet_host(&mut rx, None),
        )
        .await
        .expect("authorized client must be able to preempt")
        .unwrap()
        {
            HostRecvEvent::NewHandshake(p) => p,
            HostRecvEvent::Packet(..) => panic!("expected authorized NewHandshake"),
        };
        let sess2 = complete_pending_host_handshake_with_auth(
            host_sock_srv,
            pending,
            SECRET,
            VideoCodec::Hevc,
            2560,
            1440,
            144,
            35_000,
        )
        .await
        .expect("authorized preemption must complete");
        assert_eq!(sess2.negotiated.target_fps, 144);
    });

    // 1a. Unauthenticated client (empty secret) MUST be rejected by PSK host
    let err_empty = connect_client_with_secret(
        host_addr,
        "",
        VideoCodec::Hevc,
        2560,
        1440,
        120,
        20_000,
        Duration::from_millis(550),
    )
    .await
    .err()
    .expect("empty secret client must be rejected by PSK host");
    assert!(
        !err_empty.to_string().contains(SECRET),
        "error message must never leak PSK plaintext"
    );

    // 1b. Wrong-secret client MUST be rejected by PSK host
    let err_wrong = connect_client_with_secret(
        host_addr,
        "wrong-psk-value",
        VideoCodec::Hevc,
        2560,
        1440,
        120,
        20_000,
        Duration::from_millis(550),
    )
    .await
    .err()
    .expect("wrong secret client must be rejected by PSK host");
    assert!(!err_wrong.to_string().contains("wrong-psk-value"));

    // 1c. Matching-secret client succeeds (including whitespace trimming compatibility)
    let client1 = connect_client_with_secret(
        host_addr,
        &format!("  {SECRET}  "),
        VideoCodec::Hevc,
        2560,
        1440,
        120,
        35_000,
        Duration::from_secs(2),
    )
    .await
    .expect("matching PSK client must connect");
    assert_eq!(client1.negotiated.target_fps, 120);

    // 1d. Attacker tries to preempt active session with wrong secret AND empty secret
    assert!(connect_client_with_secret(
        host_addr,
        "attacker-wrong-secret",
        VideoCodec::Hevc,
        1920,
        1080,
        60,
        10_000,
        Duration::from_millis(450),
    )
    .await
    .is_err());
    assert!(connect_client_with_secret(
        host_addr,
        "",
        VideoCodec::Hevc,
        1920,
        1080,
        60,
        10_000,
        Duration::from_millis(450),
    )
    .await
    .is_err());

    // Active client #1 sends encrypted Ping -> host must still decrypt cleanly!
    client1
        .send_packet(PacketKind::Ping, 0, b"still-alive-under-attack")
        .await
        .unwrap();

    // 1e. Authorized client #2 with matching secret preempts cleanly
    let client2 = connect_client_with_secret(
        host_addr,
        SECRET,
        VideoCodec::Hevc,
        2560,
        1440,
        144,
        35_000,
        Duration::from_secs(2),
    )
    .await
    .expect("authorized client #2 must preempt cleanly");
    assert_eq!(client2.negotiated.target_fps, 144);

    host_task.await.unwrap();

    // 2. Mutual auth (Client verifies Host Ack tag): spoofed/legacy host with NO secret
    //    or WRONG secret MUST be rejected by a client configured with a non-empty secret!
    let rogue_sock = bind_udp_socket("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let rogue_addr = rogue_sock.local_addr().unwrap();
    let rogue_task = tokio::spawn(async move {
        let _ = accept_client_with_secret(
            rogue_sock,
            VideoCodec::Hevc,
            1920,
            1080,
            60,
            20_000,
            "",
        )
        .await;
    });
    let err_mitm = connect_client_with_secret(
        rogue_addr,
        SECRET,
        VideoCodec::Hevc,
        1920,
        1080,
        60,
        20_000,
        Duration::from_millis(600),
    )
    .await
    .err()
    .expect("PSK client must reject unauthenticated HandshakeAck from rogue/legacy host");
    assert!(!err_mitm.to_string().contains(SECRET));
    rogue_task.abort();
}

#[test]
fn dual_stack_format_resolve_interleave_and_ipv6_classify() {
    // 1. format_host_port covering bare IPv6, bracketed IPv6, IPv4, hostnames, existing ports
    assert_eq!(format_host_port("2001:db8::1", 19850), "[2001:db8::1]:19850");
    assert_eq!(format_host_port("[2001:db8::1]", 19850), "[2001:db8::1]:19850");
    assert_eq!(format_host_port("[2001:db8::1]:19999", 19850), "[2001:db8::1]:19999");
    assert_eq!(format_host_port("::1", 19850), "[::1]:19850");
    assert_eq!(format_host_port("10.0.0.1", 19850), "10.0.0.1:19850");
    assert_eq!(format_host_port("10.0.0.1:20000", 19850), "10.0.0.1:20000");
    assert_eq!(format_host_port("localhost", 19850), "localhost:19850");
    assert_eq!(format_host_port("localhost:21000", 19850), "localhost:21000");
    assert_eq!(format_host_port("   ", 19850), "");

    // 2. IPv6 classification: loopback, ULA fc00::/7, link-local fe80::/10, IPv4-mapped vs Global
    assert_eq!(
        classify_direct_addr("[::1]:19850".parse().unwrap()),
        RouteMode::DirectLan
    );
    assert_eq!(
        classify_direct_addr("[fd12:3456::1]:19850".parse().unwrap()),
        RouteMode::DirectLan
    );
    assert_eq!(
        classify_direct_addr("[fc00::42]:19850".parse().unwrap()),
        RouteMode::DirectLan
    );
    assert_eq!(
        classify_direct_addr("[fe80::1]:19850".parse().unwrap()),
        RouteMode::DirectLan
    );
    assert_eq!(
        classify_direct_addr("[::ffff:192.168.1.10]:19850".parse().unwrap()),
        RouteMode::DirectLan
    );
    assert_eq!(
        classify_direct_addr("[::ffff:1.1.1.1]:19850".parse().unwrap()),
        RouteMode::PublicP2P
    );
    assert_eq!(
        classify_direct_addr("[2001:db8:8207::1]:19850".parse().unwrap()),
        RouteMode::PublicP2P
    );

    // 3. RFC 8305 Happy-Eyeballs interleaving: local/LAN precedes global, alternating v6/v4, deduped
    let g4_a: SocketAddr = "8.8.8.8:19850".parse().unwrap();
    let g6_a: SocketAddr = "[2001:db8::1]:19850".parse().unwrap();
    let g6_b: SocketAddr = "[2001:db8::2]:19850".parse().unwrap();
    let g4_b: SocketAddr = "1.1.1.1:19850".parse().unwrap();
    let l4_a: SocketAddr = "192.168.1.5:19850".parse().unwrap();
    let l6_a: SocketAddr = "[fd00::5]:19850".parse().unwrap();
    let ordered = interleave_dual_stack_addrs(vec![
        g4_a, g6_a, l4_a, g6_b, l6_a, g4_b, g6_a, l4_a,
    ]);
    assert_eq!(ordered, vec![l6_a, l4_a, g6_a, g4_a, g6_b, g4_b]);
}

#[tokio::test]
async fn ipv6_loopback_handshake_and_codec_negotiation_matrix() {
    // 1. Exhaustive codec negotiation matrix (honors client ceiling; never pushes AV1 to legacy clients)
    let full_caps = HostCapabilities {
        default_codec: VideoCodec::Av1,
        supports_av1: true,
        supports_hevc: true,
        supports_yuv444: true,
    };
    let hevc_caps = HostCapabilities {
        default_codec: VideoCodec::Hevc,
        supports_av1: false,
        supports_hevc: true,
        supports_yuv444: false,
    };
    let h264_caps = HostCapabilities {
        default_codec: VideoCodec::H264,
        supports_av1: false,
        supports_hevc: false,
        supports_yuv444: false,
    };

    let h264_locked_caps = HostCapabilities {
        default_codec: VideoCodec::H264,
        supports_av1: true,
        supports_hevc: true,
        supports_yuv444: false,
    };

    assert_eq!(negotiate_codec(VideoCodec::Av1, full_caps), VideoCodec::Av1);
    assert_eq!(negotiate_codec(VideoCodec::Hevc, full_caps), VideoCodec::Hevc);
    assert_eq!(negotiate_codec(VideoCodec::H264, full_caps), VideoCodec::H264);

    assert_eq!(negotiate_codec(VideoCodec::Av1, hevc_caps), VideoCodec::Hevc);
    assert_eq!(negotiate_codec(VideoCodec::Hevc, hevc_caps), VideoCodec::Hevc);
    assert_eq!(negotiate_codec(VideoCodec::H264, hevc_caps), VideoCodec::H264);

    assert_eq!(negotiate_codec(VideoCodec::Av1, h264_caps), VideoCodec::H264);
    assert_eq!(negotiate_codec(VideoCodec::Hevc, h264_caps), VideoCodec::H264);
    assert_eq!(negotiate_codec(VideoCodec::H264, h264_caps), VideoCodec::H264);

    // Host explicitly locked to H.264 always negotiates H.264 even if GPU supports AV1/HEVC
    assert_eq!(negotiate_codec(VideoCodec::Av1, h264_locked_caps), VideoCodec::H264);
    assert_eq!(negotiate_codec(VideoCodec::Hevc, h264_locked_caps), VideoCodec::H264);
    assert_eq!(negotiate_codec(VideoCodec::H264, h264_locked_caps), VideoCodec::H264);

    // 2. Real IPv6-only loopback [::1] 1-RTT PSK handshake + AV1->HEVC downgrade & YUV444 bit
    //    Gracefully skip if the runner OS disables IPv6 loopback.
    let Ok(host_v6) = bind_udp_socket_v6_only("[::1]:0".parse().unwrap()).await else {
        return;
    };
    let v6_addr = host_v6.local_addr().unwrap();
    let resolved = resolve_endpoints_dual_stack(&[format_host_port("::1", v6_addr.port())]).await;
    assert!(resolved.contains(&v6_addr));

    const SECRET: &str = "ipv6-b25-psk";
    let host_task = tokio::spawn(async move {
        let sess = accept_client_with_capabilities(
            host_v6,
            None,
            SECRET,
            HostCapabilities {
                default_codec: VideoCodec::Hevc,
                supports_av1: false,
                supports_hevc: true,
                supports_yuv444: true,
            },
            2560,
            1440,
            144,
            35_000,
        )
        .await
        .expect("IPv6 host accept");
        assert_eq!(sess.negotiated.preferred_codec, VideoCodec::Hevc);
        assert!(sess.negotiated.prefer_yuv444);
        let mut rx = [0u8; 512];
        let (hdr, body) = sess.recv_packet(&mut rx).await.expect("IPv6 recv");
        assert_eq!(hdr.kind, PacketKind::Ping);
        assert_eq!(body, b"v6-ok");
    });

    let client = connect_client_with_options(
        v6_addr,
        SECRET,
        VideoCodec::Av1,
        2560,
        1440,
        144,
        35_000,
        true,
        Duration::from_secs(2),
    )
    .await
    .expect("IPv6 client connect");
    assert_eq!(client.route_mode(), RouteMode::DirectLan);
    assert_eq!(client.negotiated.preferred_codec, VideoCodec::Hevc);
    assert!(client.negotiated.prefer_yuv444);
    client
        .send_packet(PacketKind::Ping, 0, b"v6-ok")
        .await
        .expect("IPv6 send");
    host_task.await.unwrap();
}

#[test]
fn sw5u_probe_psk_auth_and_direct_upgrade_decision_and_backoff() {
    const SECRET: &str = "sw5u-secret-b25";
    let nonce = 0x1122_3344_5566_7788u64;

    let q = encode_direct_probe_query(nonce, SECRET);
    assert_eq!(q.len(), 29);
    assert_eq!(verify_direct_probe_query(&q, SECRET), Some(nonce));
    assert_eq!(verify_direct_probe_query(&q, "wrong-secret"), None);

    // Domain separation: query must NOT verify as reply, nor reply as query
    let r = encode_direct_probe_reply(nonce, SECRET);
    assert_eq!(r.len(), 29);
    assert!(verify_direct_probe_reply(&r, nonce, SECRET));
    assert!(!verify_direct_probe_reply(&r, nonce ^ 1, SECRET));
    assert!(!verify_direct_probe_reply(&r, nonce, "wrong-secret"));
    assert!(!verify_direct_probe_reply(&q, nonce, SECRET));
    assert_eq!(verify_direct_probe_query(&r, SECRET), None);

    // Tampered tag byte rejected
    let mut tampered = q;
    tampered[28] ^= 0x01;
    assert_eq!(verify_direct_probe_query(&tampered, SECRET), None);

    // Decision threshold: non-zero RTTs, strictly < 0.75 * relay OR (direct < 25 && relay >= 35)
    assert!(!should_commit_direct_upgrade(0, 10));
    assert!(!should_commit_direct_upgrade(50, 0));
    assert!(!should_commit_direct_upgrade(0, 0));
    assert!(!should_commit_direct_upgrade(30, 35)); // direct slower than relay -> NEVER downgrade!
    assert!(!should_commit_direct_upgrade(50, 50)); // equal RTT -> no pointless preemption
    assert!(!should_commit_direct_upgrade(60, 55)); // < 25% gain -> keep relay
    assert!(!should_commit_direct_upgrade(100, 75)); // exact 75% boundary -> not strictly < 75%
    assert!(should_commit_direct_upgrade(100, 74)); // > 25% faster -> upgrade
    assert!(should_commit_direct_upgrade(80, 59)); // > 25% faster -> upgrade
    assert!(should_commit_direct_upgrade(35, 24)); // low-latency direct (<25) vs relay (>=35)
    assert!(!should_commit_direct_upgrade(32, 24)); // relay already fast (<35) & 24*4 == 32*3 (not < 75%)
    assert!(!should_commit_direct_upgrade(35, 27)); // direct not < 25 and 27*4 (108) >= 35*3 (105)

    // Backoff schedule: 30s -> 60s -> 120s
    assert_eq!(direct_upgrade_backoff(0), Duration::from_secs(30));
    assert_eq!(direct_upgrade_backoff(1), Duration::from_secs(60));
    assert_eq!(direct_upgrade_backoff(2), Duration::from_secs(120));
    assert_eq!(direct_upgrade_backoff(99), Duration::from_secs(120));
}

#[tokio::test]
async fn relay_to_direct_background_upgrade_zero_side_effect_and_preempt() {
    const SECRET: &str = "b25-upgrade-psk";
    const HOST_ID: &str = "host-upg-01";

    let relay_sock = bind_udp_socket("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let relay_addr = relay_sock.local_addr().unwrap();
    let relay_task = tokio::spawn(async move {
        let mut host_map: HashMap<u64, SocketAddr> = HashMap::new();
        let mut routes: HashMap<u64, (SocketAddr, SocketAddr)> = HashMap::new();
        let mut next_tok: u64 = 700;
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
                    let _ = relay_sock.send_to(&out, target).await;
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

    let host_sock = bind_udp_socket("127.0.0.1:0".parse().unwrap()).await.unwrap();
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
        .expect("host accept initial relay session");
        assert_eq!(s1.route_mode(), RouteMode::PublicRelay);

        let mut buf = [0u8; 2048];
        let mut got_ping_after_wrong_probe = false;
        let pending = loop {
            match s1
                .recv_packet_host_dual_stack(&mut buf, Some(&cfg_clone), None)
                .await
                .expect("host recv")
            {
                HostRecvEvent::Packet(hdr, body) => {
                    if hdr.kind == PacketKind::Ping && body == b"relay-still-healthy" {
                        got_ping_after_wrong_probe = true;
                        let _ = s1.send_packet(PacketKind::Pong, 0, b"relay-pong").await;
                    }
                }
                HostRecvEvent::NewHandshake(p) => break p,
            }
        };
        assert!(
            got_ping_after_wrong_probe,
            "wrong-PSK probe must NEVER preempt or disrupt active relay session"
        );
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
        .expect("complete direct-upgrade preemption");
        assert_eq!(s2.route_mode(), RouteMode::DirectLan);

        let (hdr, body) = s2.recv_packet(&mut buf).await.expect("direct ping recv");
        assert_eq!(hdr.kind, PacketKind::Ping);
        assert_eq!(body, b"upgraded-direct");
    });

    tokio::time::sleep(Duration::from_millis(60)).await;

    // 1. Client connects via force_relay_only = true (simulating initial relay fallback)
    let relay_client = connect_client_smart_with_options(
        &[host_direct_addr],
        &[relay_addr],
        HOST_ID,
        SECRET,
        true,
        VideoCodec::Hevc,
        1920,
        1080,
        60,
        20_000,
        false,
        Duration::from_secs(3),
        None,
    )
    .await
    .expect("initial relay connect");
    assert_eq!(relay_client.route_mode(), RouteMode::PublicRelay);

    // 2. Wrong-PSK SW5U upgrade probe returns Ok(None) with ZERO host preemption!
    let bad_upg = probe_direct_upgrade_session(
        &[host_direct_addr],
        "",
        "wrong-secret-zzz",
        100,
        VideoCodec::Hevc,
        1920,
        1080,
        60,
        20_000,
        false,
    )
    .await
    .expect("bad probe returns Ok(None)");
    assert!(bad_upg.is_none());

    // Verify the active relay session is 100% undisturbed after rejected probe!
    relay_client
        .send_packet(PacketKind::Ping, 0, b"relay-still-healthy")
        .await
        .unwrap();
    let mut rx = [0u8; 512];
    let (hdr, body) = tokio::time::timeout(Duration::from_secs(1), relay_client.recv_packet(&mut rx))
        .await
        .expect("relay pong timeout")
        .expect("relay pong recv");
    assert_eq!(hdr.kind, PacketKind::Pong);
    assert_eq!(body, b"relay-pong");

    // 3. Valid-PSK SW5U upgrade probe succeeds -> Stage 2 preempts seamlessly to DirectLan!
    let upgraded = probe_direct_upgrade_session(
        &[host_direct_addr],
        "",
        SECRET,
        100,
        VideoCodec::Hevc,
        1920,
        1080,
        60,
        20_000,
        false,
    )
    .await
    .expect("upgrade probe ok")
    .expect("valid direct upgrade must return Some(DirectUpgradeResult)");
    assert_eq!(upgraded.session.route_mode(), RouteMode::DirectLan);
    assert!(upgraded.direct_rtt_ms <= 100);
    upgraded
        .session
        .send_packet(PacketKind::Ping, 0, b"upgraded-direct")
        .await
        .unwrap();

    host_task.await.unwrap();
    relay_task.abort();
}

#[tokio::test]
async fn smart_connect_filters_ipv6_relay_addrs_and_preserves_ipv4_budget() {
    const HOST_ID: &str = "sw-relay-v4-filter-host";
    const SECRET: &str = "sw-relay-v4-filter-secret";

    // 1. IPv6-only relay list with no direct endpoints fails immediately (no timeout waste!).
    let v6_dummy: SocketAddr = "[::1]:19999".parse().unwrap();
    let t_err = Instant::now();
    let err = connect_client_smart_with_options(
        &[],
        &[v6_dummy],
        HOST_ID,
        SECRET,
        true,
        VideoCodec::Hevc,
        1920,
        1080,
        60,
        20_000,
        false,
        Duration::from_secs(3),
        None,
    )
    .await;
    assert!(err.is_err(), "IPv6-only relay list must fail immediately");
    assert!(
        t_err.elapsed() < Duration::from_millis(500),
        "IPv6-only relay rejection must not burn timeout budget (elapsed {:?})",
        t_err.elapsed()
    );

    // 2. Mixed [v6, v4] relays + demoted_relay = Some(v4):
    //    Before the fix, demoted_relay split batches into [[v6], [v4]] and burned 1.8s on v6!
    //    After the fix, v6 is filtered out up front so v4 connects immediately and v6 receives 0 packets!
    let v6_trap = bind_udp_socket_v6_only("[::1]:0".parse().unwrap()).await.ok();
    let v6_addr = v6_trap
        .as_ref()
        .and_then(|s| s.local_addr().ok())
        .unwrap_or(v6_dummy);
    let v6_rx_count = Arc::new(AtomicU64::new(0));
    let v6_trap_task = v6_trap.map(|sock| {
        let cnt = v6_rx_count.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 256];
            while sock.recv_from(&mut buf).await.is_ok() {
                cnt.fetch_add(1, Ordering::Relaxed);
            }
        })
    });

    let relay_sock = bind_udp_socket("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let v4_relay_addr = relay_sock.local_addr().unwrap();
    let relay_task = tokio::spawn(async move {
        let mut host_map: HashMap<u64, SocketAddr> = HashMap::new();
        let mut routes: HashMap<u64, (SocketAddr, SocketAddr)> = HashMap::new();
        let mut next_tok: u64 = 7001;
        let mut buf = vec![0u8; 4096];
        while let Ok((n, from)) = relay_sock.recv_from(&mut buf).await {
            let raw = &buf[..n];
            if let Some((tok, payload)) = parse_relay_forward(raw) {
                if let Some(&(h_addr, c_addr)) = routes.get(&tok) {
                    let target = if from == h_addr { c_addr } else { h_addr };
                    let mut out = Vec::with_capacity(payload.len() + 16);
                    wrap_relay_forward(tok, payload, &mut out);
                    let _ = relay_sock.send_to(&out, target).await;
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

    let host_sock = bind_udp_socket("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let host_relay_cfg = HostRelayConfig {
        relay_addrs: vec![v4_relay_addr],
        relay_hostnames: Vec::new(),
        host_id: HOST_ID.to_string(),
        secret: SECRET.to_string(),
    };
    let host_task = tokio::spawn(async move {
        let sess = accept_client_with_capabilities(
            host_sock,
            Some(&host_relay_cfg),
            SECRET,
            HostCapabilities::from_codec(VideoCodec::Hevc),
            1920,
            1080,
            60,
            20_000,
        )
        .await
        .expect("host accept via v4 relay");
        assert_eq!(sess.route_mode(), RouteMode::PublicRelay);
    });

    tokio::time::sleep(Duration::from_millis(60)).await;

    let t0 = Instant::now();
    let mixed_relays = [v6_addr, v4_relay_addr];
    let sess = connect_client_smart_with_options(
        &[],
        &mixed_relays,
        HOST_ID,
        SECRET,
        true,
        VideoCodec::Hevc,
        1920,
        1080,
        60,
        20_000,
        false,
        Duration::from_secs(4),
        Some(v4_relay_addr),
    )
    .await
    .expect("mixed [v6, v4] relays must connect cleanly via IPv4 relay");
    let elapsed = t0.elapsed();
    assert_eq!(sess.route_mode(), RouteMode::PublicRelay);
    assert_eq!(sess.peer_addr(), v4_relay_addr);
    assert!(
        elapsed < Duration::from_millis(1200),
        "IPv4 relay must connect immediately without wasting 1.8s on IPv6 batch (elapsed {elapsed:?})"
    );
    assert_eq!(
        v6_rx_count.load(Ordering::Relaxed),
        0,
        "IPv6 relay candidate must NEVER be dialed on IPv4-only relay path"
    );

    host_task.await.unwrap();
    relay_task.abort();
    if let Some(t) = v6_trap_task {
        t.abort();
    }
}

#[tokio::test]
async fn sw5u_probe_uses_fresh_nonce_per_retry_to_prevent_karn_rtt_distortion() {
    const SECRET: &str = "sw5u-karn-nonce-secret";
    let peer_sock = bind_udp_socket("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let peer_addr = peer_sock.local_addr().unwrap();

    let nonces_seen = Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
    let nonces_bg = nonces_seen.clone();
    let peer_task = tokio::spawn(async move {
        let mut buf = [0u8; 64];
        // Receive attempt 0 query, intentionally withhold reply until attempt 1 arrives!
        let (n0, from0) = peer_sock.recv_from(&mut buf).await.unwrap();
        let nonce0 = verify_direct_probe_query(&buf[..n0], SECRET).expect("valid query 0");
        nonces_bg.lock().unwrap().push(nonce0);

        // Receive attempt 1 query (after 260ms step timeout)
        let (n1, from1) = peer_sock.recv_from(&mut buf).await.unwrap();
        let nonce1 = verify_direct_probe_query(&buf[..n1], SECRET).expect("valid query 1");
        nonces_bg.lock().unwrap().push(nonce1);

        // First send STALE reply for attempt 0's nonce -> client MUST reject it!
        let stale_reply = encode_direct_probe_reply(nonce0, SECRET);
        let _ = peer_sock.send_to(&stale_reply, from0).await;

        // Then after a short delay send valid reply for attempt 1's nonce -> client accepts it!
        tokio::time::sleep(Duration::from_millis(30)).await;
        let fresh_reply = encode_direct_probe_reply(nonce1, SECRET);
        let _ = peer_sock.send_to(&fresh_reply, from1).await;
    });

    let res = run_single_sw5u_probe(
        peer_addr,
        SECRET,
        Instant::now() + Duration::from_millis(900),
    )
    .await;
    peer_task.await.unwrap();

    let (matched_addr, rtt_ms) = res.expect("probe must succeed on fresh attempt-1 reply");
    assert_eq!(matched_addr, peer_addr);
    let seen = nonces_seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2, "expected 2 probe attempts");
    assert_ne!(
        seen[0], seen[1],
        "each SW5U retry attempt MUST generate a distinct nonce"
    );
    assert!(
        rtt_ms >= 20,
        "stale attempt-0 reply must be rejected so RTT reflects attempt-1's >=30ms delay (got {rtt_ms}ms)"
    );
}
