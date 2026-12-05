//! Async encrypted UDP transport with 1-RTT X25519 handshake, adaptive FEC
//! video frame transmission, and receiver-side queuing-delay / loss feedback.

pub mod crypto;

use crate::crypto::{EphemeralKeypair, Role, SessionCipher};
use anyhow::{anyhow, Context, Result};
use rand_core::{OsRng, RngCore};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use sw_proto::{
    fec::encode_frame_shards, FeedbackReport, HandshakePayload, PacketKind, VideoCodec, WireHeader,
    DEFAULT_MAX_SHARD_PAYLOAD, PROTOCOL_VERSION,
};
use tokio::net::UdpSocket;

pub fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

pub struct EncryptedUdpSession {
    socket: Arc<UdpSocket>,
    peer: SocketAddr,
    cipher: Arc<SessionCipher>,
    tx_seq: AtomicU32,
    pub negotiated: HandshakePayload,
}

impl EncryptedUdpSession {
    pub fn peer_addr(&self) -> SocketAddr {
        self.peer
    }

    pub async fn send_packet(&self, kind: PacketKind, flags: u16, payload: &[u8]) -> Result<()> {
        let seq = self.tx_seq.fetch_add(1, Ordering::Relaxed);
        let hdr = WireHeader {
            version: PROTOCOL_VERSION,
            kind,
            flags,
            seq,
            timestamp_us: now_us(),
        };
        let sealed = self.cipher.seal(&hdr, payload)?;
        self.socket
            .send_to(&sealed, self.peer)
            .await
            .context("UDP send_to failed")?;
        Ok(())
    }

    /// Packetizes a video frame with adaptive striped FEC and sends all shards.
    #[allow(clippy::too_many_arguments)]
    pub async fn send_video_frame(
        &self,
        frame_id: u32,
        codec: VideoCodec,
        frame_flags: u16,
        width: u16,
        height: u16,
        capture_ts_us: u64,
        frame_bytes: &[u8],
        fec_ratio_permille: u16,
    ) -> Result<usize> {
        let shards = encode_frame_shards(
            frame_id,
            codec,
            frame_flags,
            width,
            height,
            capture_ts_us,
            frame_bytes,
            DEFAULT_MAX_SHARD_PAYLOAD,
            fec_ratio_permille,
        );
        let count = shards.len();
        let mut payload = Vec::with_capacity(DEFAULT_MAX_SHARD_PAYLOAD + 32);
        for shard in shards {
            payload.clear();
            shard.header.encode(&mut payload);
            payload.extend_from_slice(&shard.payload);
            self.send_packet(PacketKind::VideoShard, shard.header.frame_flags, &payload)
                .await?;
        }
        Ok(count)
    }

    pub async fn recv_packet(&self, buf: &mut [u8]) -> Result<(WireHeader, Vec<u8>)> {
        loop {
            let (n, from) = self.socket.recv_from(buf).await.context("UDP recv_from failed")?;
            if from != self.peer {
                continue;
            }
            match self.cipher.open(&buf[..n]) {
                Ok(pkt) => return Ok(pkt),
                Err(_) => continue,
            }
        }
    }
}

/// Performs a 1-RTT X25519 handshake from client to host over UDP.
pub async fn connect_client(
    host_addr: SocketAddr,
    preferred_codec: VideoCodec,
    max_width: u16,
    max_height: u16,
    target_fps: u16,
    target_bitrate_kbps: u32,
    timeout: Duration,
) -> Result<EncryptedUdpSession> {
    let bind_addr: SocketAddr = if host_addr.is_ipv6() {
        "[::]:0".parse().unwrap()
    } else {
        "0.0.0.0:0".parse().unwrap()
    };
    let socket = Arc::new(UdpSocket::bind(bind_addr).await.context("bind client UDP socket")?);
    let kp = EphemeralKeypair::generate();
    let mut client_nonce = [0u8; 16];
    OsRng.fill_bytes(&mut client_nonce);

    let hello = HandshakePayload {
        ephemeral_pubkey: kp.public,
        session_nonce: client_nonce,
        preferred_codec,
        max_width,
        max_height,
        target_fps,
        target_bitrate_kbps,
        supports_independent_cursor: true,
    };

    let mut pkt = Vec::with_capacity(128);
    WireHeader {
        version: PROTOCOL_VERSION,
        kind: PacketKind::HandshakeHello,
        flags: 0,
        seq: 0,
        timestamp_us: now_us(),
    }
    .encode(&mut pkt);
    hello.encode(&mut pkt);

    let deadline = Instant::now() + timeout;
    let mut rx_buf = vec![0u8; 2048];
    loop {
        socket.send_to(&pkt, host_addr).await?;
        let remain = deadline.saturating_duration_since(Instant::now());
        if remain.is_zero() {
            return Err(anyhow!("handshake timed out waiting for host {host_addr}"));
        }
        let step = remain.min(Duration::from_millis(250));
        match tokio::time::timeout(step, socket.recv_from(&mut rx_buf)).await {
            Ok(Ok((n, from))) if from == host_addr => {
                if let Ok((hdr, body)) = WireHeader::decode(&rx_buf[..n]) {
                    if hdr.kind == PacketKind::HandshakeAck {
                        if let Ok(ack) = HandshakePayload::decode(body) {
                            let cipher = Arc::new(kp.derive_cipher(
                                Role::Client,
                                ack.ephemeral_pubkey,
                                client_nonce,
                                ack.session_nonce,
                            ));
                            return Ok(EncryptedUdpSession {
                                socket,
                                peer: host_addr,
                                cipher,
                                tx_seq: AtomicU32::new(1),
                                negotiated: ack,
                            });
                        }
                    }
                }
            }
            _ => continue,
        }
    }
}

/// Accepts one client handshake on a bound host UDP socket.
pub async fn accept_client(
    socket: Arc<UdpSocket>,
    host_codec: VideoCodec,
    host_width: u16,
    host_height: u16,
    host_fps: u16,
    host_bitrate_kbps: u32,
) -> Result<EncryptedUdpSession> {
    let mut rx_buf = vec![0u8; 2048];
    loop {
        let (n, peer) = socket.recv_from(&mut rx_buf).await?;
        let Ok((hdr, body)) = WireHeader::decode(&rx_buf[..n]) else {
            continue;
        };
        if hdr.kind != PacketKind::HandshakeHello {
            continue;
        }
        let Ok(hello) = HandshakePayload::decode(body) else {
            continue;
        };

        let kp = EphemeralKeypair::generate();
        let mut host_nonce = [0u8; 16];
        OsRng.fill_bytes(&mut host_nonce);

        let ack = HandshakePayload {
            ephemeral_pubkey: kp.public,
            session_nonce: host_nonce,
            preferred_codec: host_codec,
            max_width: host_width,
            max_height: host_height,
            target_fps: host_fps.min(hello.target_fps.max(30)),
            target_bitrate_kbps: host_bitrate_kbps.min(hello.target_bitrate_kbps.max(2_500)),
            supports_independent_cursor: hello.supports_independent_cursor,
        };

        let mut pkt = Vec::with_capacity(128);
        WireHeader {
            version: PROTOCOL_VERSION,
            kind: PacketKind::HandshakeAck,
            flags: 0,
            seq: 0,
            timestamp_us: now_us(),
        }
        .encode(&mut pkt);
        ack.encode(&mut pkt);
        socket.send_to(&pkt, peer).await?;

        let cipher = Arc::new(kp.derive_cipher(
            Role::Host,
            hello.ephemeral_pubkey,
            hello.session_nonce,
            host_nonce,
        ));
        return Ok(EncryptedUdpSession {
            socket,
            peer,
            cipher,
            tx_seq: AtomicU32::new(1),
            negotiated: ack,
        });
    }
}

/// Tracks packet loss, throughput, and inter-arrival queuing delay gradient on
/// the client so periodic `FeedbackReport`s drive the host's live GCC-ABR loop.
#[derive(Debug)]
pub struct ReceiverTelemetry {
    last_tx_ts_us: Option<u64>,
    last_rx_at: Option<Instant>,
    gradient_accum_us: i64,
    gradient_samples: u32,
    highest_seq: Option<u32>,
    window_received: u32,
    window_expected: u32,
    window_bytes: u64,
    window_started: Instant,
    pub last_rtt_us: u32,
}

impl Default for ReceiverTelemetry {
    fn default() -> Self {
        Self::new()
    }
}

impl ReceiverTelemetry {
    pub fn new() -> Self {
        Self {
            last_tx_ts_us: None,
            last_rx_at: None,
            gradient_accum_us: 0,
            gradient_samples: 0,
            highest_seq: None,
            window_received: 0,
            window_expected: 0,
            window_bytes: 0,
            window_started: Instant::now(),
            last_rtt_us: 1_000,
        }
    }

    pub fn observe_packet(&mut self, seq: u32, tx_ts_us: u64, payload_len: usize) {
        let now = Instant::now();
        if let (Some(prev_tx), Some(prev_rx)) = (self.last_tx_ts_us, self.last_rx_at) {
            let rx_delta = now.saturating_duration_since(prev_rx).as_micros() as i64;
            let tx_delta = tx_ts_us.saturating_sub(prev_tx) as i64;
            if tx_delta < 500_000 && rx_delta < 500_000 {
                self.gradient_accum_us += rx_delta - tx_delta;
                self.gradient_samples += 1;
            }
        }
        self.last_tx_ts_us = Some(tx_ts_us);
        self.last_rx_at = Some(now);

        match self.highest_seq {
            None => {
                self.highest_seq = Some(seq);
                self.window_expected += 1;
            }
            Some(high) if seq > high => {
                let step = seq - high;
                self.window_expected = self.window_expected.saturating_add(step.min(512));
                self.highest_seq = Some(seq);
            }
            _ => {}
        }
        self.window_received = self.window_received.saturating_add(1);
        self.window_bytes = self.window_bytes.saturating_add(payload_len as u64);
    }

    pub fn build_report(&mut self, acked_frame_id: u32, request_pli: bool) -> FeedbackReport {
        let elapsed = self.window_started.elapsed().as_secs_f64().max(0.05);
        let rx_bitrate_kbps = ((self.window_bytes as f64 * 8.0) / elapsed / 1000.0).round() as u32;
        let loss_permille = if self.window_expected > self.window_received && self.window_expected > 0 {
            let lost = self.window_expected - self.window_received;
            ((u64::from(lost) * 1000) / u64::from(self.window_expected)).min(1000) as u16
        } else {
            0
        };
        let delay_gradient_us = if self.gradient_samples > 0 {
            (self.gradient_accum_us / i64::from(self.gradient_samples)).clamp(-250_000, 250_000) as i32
        } else {
            0
        };

        self.gradient_accum_us = 0;
        self.gradient_samples = 0;
        self.window_received = 0;
        self.window_expected = 0;
        self.window_bytes = 0;
        self.window_started = Instant::now();

        FeedbackReport {
            acked_frame_id,
            rtt_us: self.last_rtt_us,
            delay_gradient_us,
            loss_permille,
            rx_bitrate_kbps,
            request_pli,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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

            // Send an independent monochrome cursor shape
            let raw_cursor = [0b0011_1111, 0b1111_1111, 0b0100_0000, 0b0000_0000];
            let shape = normalize_dxgi_cursor(RawCursorFormat::Monochrome, 8, 4, 1, 0, 0, &raw_cursor).unwrap();
            let mut cur_buf = Vec::new();
            shape.encode(&mut cur_buf);
            session.send_packet(PacketKind::CursorShape, 0, &cur_buf).await.unwrap();

            // Send an encrypted FEC-protected video frame (12 KB)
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
                    // Intentionally drop shard #2 on the wire to prove live FEC recovery over encrypted UDP!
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
}
