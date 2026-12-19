//! Async encrypted UDP transport with 1-RTT X25519 handshake, adaptive FEC
//! video frame transmission, receiver-side queuing-delay/loss feedback, and
//! public-internet 3-path connection (Direct LAN/Mesh -> Public P2P NAT Hole-Punch -> Zero-Knowledge Relay).

pub mod clipboard;
pub mod crypto;
mod dial;
mod fec;
pub mod file_transfer;
pub mod zip_packer;
#[cfg(test)]
mod tests;

pub use dial::{
    bind_udp_socket, bind_udp_socket_v6_only, classify_direct_addr, connect_client,
    connect_client_smart, connect_client_smart_with_options, connect_client_smart_with_relay_hint,
    connect_client_with_options, connect_client_with_secret, direct_upgrade_backoff,
    discover_lan_host, format_host_port, interleave_dual_stack_addrs, prioritize_relays,
    probe_direct_upgrade_session, resolve_endpoints_dual_stack, resolve_ipv4_endpoints,
    should_commit_direct_upgrade, DirectUpgradeResult,
};
pub use fec::ReceiverTelemetry;

use crate::crypto::{
    encode_direct_probe_reply, verify_direct_probe_query, EphemeralKeypair, Role, SessionCipher,
};
use crate::dial::{encode_lan_reply, parse_lan_query};
use crate::fec::FrameShardCache;
use anyhow::{anyhow, Context, Result};
use rand_core::{OsRng, RngCore};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use sw_proto::{
    relay::{
        hash_auth_secret, hash_host_id, is_relay_packet, parse_relay_forward, wrap_relay_forward,
        RelayMessage, RelayOp, RELAY_FORWARD_HEADER_LEN, RELAY_MAGIC,
    },
    HandshakePayload, PacketKind, VideoCodec, WireHeader, PROTOCOL_VERSION,
};
use tokio::net::UdpSocket;

/// Host hardware encoding capabilities advertised during 1-RTT codec & chroma negotiation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostCapabilities {
    pub default_codec: VideoCodec,
    pub supports_av1: bool,
    pub supports_hevc: bool,
    pub supports_yuv444: bool,
}

impl HostCapabilities {
    pub fn from_codec(host_codec: VideoCodec) -> Self {
        Self {
            default_codec: host_codec,
            supports_av1: host_codec == VideoCodec::Av1,
            supports_hevc: matches!(host_codec, VideoCodec::Hevc | VideoCodec::Av1),
            supports_yuv444: false,
        }
    }
}

/// Negotiates the session video codec honoring the client's ceiling (`client_preferred`) and
/// downgrading strictly downward (`AV1 -> HEVC -> H.264`) when the host lacks hardware encoding.
/// When the host explicitly locks `default_codec == VideoCodec::H264`, always returns `H264`.
/// Legacy clients requesting `Hevc` or `H264` are NEVER forced up to `Av1`.
pub fn negotiate_codec(client_preferred: VideoCodec, host_caps: HostCapabilities) -> VideoCodec {
    if host_caps.default_codec == VideoCodec::H264 {
        return VideoCodec::H264;
    }
    match client_preferred {
        VideoCodec::Av1 => {
            if host_caps.supports_av1 {
                VideoCodec::Av1
            } else if host_caps.supports_hevc {
                VideoCodec::Hevc
            } else {
                VideoCodec::H264
            }
        }
        VideoCodec::Hevc => {
            if host_caps.supports_hevc {
                VideoCodec::Hevc
            } else {
                VideoCodec::H264
            }
        }
        VideoCodec::H264 => VideoCodec::H264,
    }
}

static MONO_EPOCH_ANCHOR: OnceLock<(u64, Instant)> = OnceLock::new();

/// Rate-limits warning logs on rejected unauthorized `HandshakeHello` packets to at most once
/// every 3 seconds so a LAN flood of spoofed packets cannot spam `sw-host.log`.
fn should_warn_unauth_handshake() -> bool {
    static LAST_WARN_US: AtomicU64 = AtomicU64::new(0);
    let now = now_us();
    let prev = LAST_WARN_US.load(Ordering::Relaxed);
    now.saturating_sub(prev) >= 3_000_000
        && LAST_WARN_US
            .compare_exchange(prev, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
}

/// Strictly monotonic microsecond clock anchored to the initial Unix epoch at process startup.
/// Immune to NTP wall-clock jumps while remaining comparable across loopback processes on one host.
pub fn now_us() -> u64 {
    let &(base_us, base_inst) = MONO_EPOCH_ANCHOR.get_or_init(|| {
        let unix_us = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros() as u64;
        (unix_us, Instant::now())
    });
    base_us.saturating_add(base_inst.elapsed().as_micros() as u64)
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteMode {
    DirectLan = 0,
    PublicP2P = 1,
    PublicRelay = 2,
}

impl RouteMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::DirectLan => "direct_lan",
            Self::PublicP2P => "public_p2p",
            Self::PublicRelay => "public_relay",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum PeerRoute {
    Direct(SocketAddr),
    Relayed {
        relay_addr: SocketAddr,
        route_token: u64,
    },
}

#[derive(Clone)]
pub struct HostRelayConfig {
    pub relay_addrs: Vec<SocketAddr>,
    /// Optional raw `host:port` endpoints for periodic DDNS re-resolution if relay IP rotates.
    pub relay_hostnames: Vec<String>,
    pub host_id: String,
    pub secret: String,
}

impl std::fmt::Debug for HostRelayConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostRelayConfig")
            .field("relay_addrs", &self.relay_addrs)
            .field("relay_hostnames", &self.relay_hostnames)
            .field("host_id", &self.host_id)
            .field(
                "secret",
                if self.secret.trim().is_empty() {
                    &""
                } else {
                    &"[REDACTED]"
                },
            )
            .finish()
    }
}

/// An incoming `HandshakeHello` intercepted on the host's active UDP socket so a reconnecting
/// client (background auto-reconnect or quick restart) preempts a stale session in <1 RTT
/// instead of deadlocking for 10 seconds!
#[derive(Debug, Clone)]
pub struct PendingHostHandshake {
    route: PeerRoute,
    pub(crate) route_mode: RouteMode,
    hello: HandshakePayload,
    socket: Option<Arc<UdpSocket>>,
}

impl PendingHostHandshake {
    pub fn route_mode(&self) -> RouteMode {
        self.route_mode
    }
}

/// Event yielded by `EncryptedUdpSession::recv_packet_host`.
pub enum HostRecvEvent {
    Packet(WireHeader, Vec<u8>),
    NewHandshake(PendingHostHandshake),
}

pub struct EncryptedUdpSession {
    socket: Arc<UdpSocket>,
    route: RwLock<PeerRoute>,
    pub(crate) route_mode: RouteMode,
    cipher: Arc<SessionCipher>,
    tx_seq: AtomicU32,
    pub(crate) estimated_rtt_ms: AtomicU32,
    initial_rtt_us: u32,
    /// Host-side active client handshake credential `(ephemeral_pubkey, session_nonce)` so
    /// retransmitted `HandshakeHello` packets on >=220ms RTT links are answered idempotently
    /// with `cached_ack_wire` instead of self-preempting and desynchronizing session keys!
    peer_hello_id: Option<([u8; 32], [u8; 16])>,
    cached_ack_wire: Option<Vec<u8>>,
    /// Trimmed pre-shared network secret bound to this host session so unauthorized
    /// `HandshakeHello` preemption packets are rejected in constant time inside `recv_packet_host`.
    handshake_secret: String,
    pub(crate) shard_cache: Mutex<FrameShardCache>,
    pub negotiated: HandshakePayload,
}

impl EncryptedUdpSession {
    pub(crate) fn from_client_established(
        socket: Arc<UdpSocket>,
        route: PeerRoute,
        route_mode: RouteMode,
        cipher: Arc<SessionCipher>,
        initial_rtt_us: u32,
        negotiated: HandshakePayload,
    ) -> Self {
        Self {
            socket,
            route: RwLock::new(route),
            route_mode,
            cipher,
            tx_seq: AtomicU32::new(1),
            estimated_rtt_ms: AtomicU32::new((initial_rtt_us / 1000).max(4)),
            initial_rtt_us,
            peer_hello_id: None,
            cached_ack_wire: None,
            handshake_secret: String::new(),
            shard_cache: Mutex::new(FrameShardCache::new(48)),
            negotiated,
        }
    }

    fn active_route(&self) -> PeerRoute {
        self.route
            .read()
            .map(|r| *r)
            .unwrap_or_else(|e| *e.into_inner())
    }

    pub fn peer_addr(&self) -> SocketAddr {
        match self.active_route() {
            PeerRoute::Direct(addr) => addr,
            PeerRoute::Relayed { relay_addr, .. } => relay_addr,
        }
    }

    /// Returns the active public `sw-relay` address when this session is routed via relay, or `None` for direct/P2P.
    pub fn active_relay_addr(&self) -> Option<SocketAddr> {
        match self.active_route() {
            PeerRoute::Relayed { relay_addr, .. } => Some(relay_addr),
            PeerRoute::Direct(_) => None,
        }
    }

    /// Measured 1-RTT handshake duration in microseconds (excluding local GUI/D3D11/LAN-broadcast overhead).
    pub fn initial_rtt_us(&self) -> u32 {
        self.initial_rtt_us
    }

    /// Updates live smoothed RTT (ms) used to adapt pacing when a private Mesh/VPN route
    /// (classified as `DirectLan`) actually traverses a high-latency WAN link.
    pub fn set_estimated_rtt_ms(&self, rtt_ms: u32) {
        self.estimated_rtt_ms
            .store(rtt_ms.clamp(1, 2_000), Ordering::Relaxed);
    }

    pub fn estimated_rtt_ms(&self) -> u32 {
        self.estimated_rtt_ms.load(Ordering::Relaxed)
    }

    pub fn route_mode(&self) -> RouteMode {
        self.route_mode
    }

    /// Seals and transmits a packet using a caller-owned scratch buffer (zero per-packet heap allocation!).
    pub(crate) async fn send_packet_into(
        &self,
        kind: PacketKind,
        flags: u16,
        payload: &[u8],
        wire_buf: &mut Vec<u8>,
    ) -> Result<()> {
        let seq = self.tx_seq.fetch_add(1, Ordering::Relaxed);
        let hdr = WireHeader {
            version: PROTOCOL_VERSION,
            kind,
            flags,
            seq,
            timestamp_us: now_us(),
        };
        match self.active_route() {
            PeerRoute::Direct(peer) => {
                self.cipher.seal_into(&[], &hdr, payload, wire_buf)?;
                self.socket
                    .send_to(wire_buf, peer)
                    .await
                    .context("UDP direct send_to failed")?;
            }
            PeerRoute::Relayed {
                relay_addr,
                route_token,
            } => {
                let mut prefix = [0u8; RELAY_FORWARD_HEADER_LEN];
                prefix[0..4].copy_from_slice(&RELAY_MAGIC);
                prefix[4] = RelayOp::RelayForward as u8;
                prefix[5..13].copy_from_slice(&route_token.to_le_bytes());
                self.cipher.seal_into(&prefix, &hdr, payload, wire_buf)?;
                self.socket
                    .send_to(wire_buf, relay_addr)
                    .await
                    .context("UDP relayed send_to failed")?;
            }
        }
        Ok(())
    }

    pub async fn send_packet(&self, kind: PacketKind, flags: u16, payload: &[u8]) -> Result<()> {
        let mut wire_buf = Vec::with_capacity(
            RELAY_FORWARD_HEADER_LEN + sw_proto::WIRE_HEADER_LEN + payload.len() + crate::crypto::AEAD_TAG_LEN,
        );
        self.send_packet_into(kind, flags, payload, &mut wire_buf)
            .await
    }


    /// Non-blocking drain helper so receivers can batch-consume all queued UDP shards in <0.1ms.
    pub fn try_recv_packet(&self, buf: &mut [u8]) -> Option<(WireHeader, Vec<u8>)> {
        let route = self.active_route();
        loop {
            let (n, from) = match self.socket.try_recv_from(buf) {
                Ok(pair) => pair,
                Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => continue,
                Err(_) => return None,
            };
            let raw = &buf[..n];
            let cipher_bytes = match route {
                PeerRoute::Direct(peer) => {
                    if from != peer {
                        continue;
                    }
                    raw
                }
                PeerRoute::Relayed {
                    relay_addr,
                    route_token,
                } => {
                    if from != relay_addr {
                        continue;
                    }
                    let Some((tok, inner)) = parse_relay_forward(raw) else {
                        continue;
                    };
                    if tok != route_token {
                        continue;
                    }
                    inner
                }
            };
            if let Ok(pkt) = self.cipher.open(cipher_bytes) {
                return Some(pkt);
            }
        }
    }

    pub async fn recv_packet(&self, buf: &mut [u8]) -> Result<(WireHeader, Vec<u8>)> {
        loop {
            let (n, from) = match self.socket.recv_from(buf).await {
                Ok(pair) => pair,
                Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => continue,
                Err(err) => return Err(err).context("UDP recv_from failed"),
            };
            let raw = &buf[..n];
            let cipher_bytes = match self.active_route() {
                PeerRoute::Direct(peer) => {
                    if from != peer {
                        continue;
                    }
                    raw
                }
                PeerRoute::Relayed {
                    relay_addr,
                    route_token,
                } => {
                    if from != relay_addr {
                        continue;
                    }
                    let Some((tok, inner)) = parse_relay_forward(raw) else {
                        continue;
                    };
                    if tok != route_token {
                        continue;
                    }
                    inner
                }
            };
            match self.cipher.open(cipher_bytes) {
                Ok(pkt) => return Ok(pkt),
                Err(_) => continue,
            }
        }
    }

    /// Host-side receive loop that decrypts active-session packets while simultaneously
    /// handling LAN discovery probes, `SW5U` stateless direct-upgrade probes, relay hole-punch
    /// notifications, zero-downtime direct NAT port rebinding (strictly AEAD-authenticated),
    /// and incoming `HandshakeHello` packets so a reconnecting or upgrading client preempts cleanly!
    pub async fn recv_packet_host(
        &self,
        buf: &mut [u8],
        relay_cfg: Option<&HostRelayConfig>,
    ) -> Result<HostRecvEvent> {
        self.recv_packet_host_dual_stack(buf, relay_cfg, None).await
    }

    /// Dual-stack host-side receive loop listening simultaneously on this session's active UDP
    /// socket AND an optional companion UDP socket (e.g. IPv6 `[::]:19850` while active session
    /// is IPv4/Relay, or IPv4 `0.0.0.0:19850` while active session is IPv6).
    pub async fn recv_packet_host_dual_stack(
        &self,
        buf: &mut [u8],
        relay_cfg: Option<&HostRelayConfig>,
        companion_sock: Option<&Arc<UdpSocket>>,
    ) -> Result<HostRecvEvent> {
        let local_port = self.socket.local_addr().map(|a| a.port()).unwrap_or(19850);
        let extra_sock = companion_sock.filter(|c| !Arc::ptr_eq(&self.socket, c));
        let mut comp_buf = if extra_sock.is_some() {
            vec![0u8; buf.len().max(2048)]
        } else {
            Vec::new()
        };
        let effective_secret = if !self.handshake_secret.is_empty() {
            self.handshake_secret.as_str()
        } else {
            relay_cfg.map(|c| c.secret.trim()).unwrap_or("")
        };

        loop {
            let current_route = self.active_route();
            let active_direct_peer_ip = match current_route {
                PeerRoute::Direct(p) => Some(p.ip()),
                PeerRoute::Relayed { .. } => None,
            };

            let (from_companion, n, from) = if let Some(comp) = extra_sock {
                tokio::select! {
                    r1 = self.socket.recv_from(buf) => match r1 {
                        Ok((n, from)) => (false, n, from),
                        Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => continue,
                        Err(err) => return Err(err).context("UDP recv_from failed"),
                    },
                    r2 = comp.recv_from(&mut comp_buf) => match r2 {
                        Ok((n, from)) => (true, n, from),
                        Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => continue,
                        Err(err) => return Err(err).context("companion UDP recv_from failed"),
                    },
                }
            } else {
                match self.socket.recv_from(buf).await {
                    Ok((n, from)) => (false, n, from),
                    Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => continue,
                    Err(err) => return Err(err).context("UDP recv_from failed"),
                }
            };

            let recv_sock: &Arc<UdpSocket> = if from_companion {
                extra_sock.unwrap_or(&self.socket)
            } else {
                &self.socket
            };
            let raw: &[u8] = if from_companion {
                &comp_buf[..n]
            } else {
                &buf[..n]
            };

            // 0. Answer stateless PSK-authenticated `SW5U` direct-upgrade RTT probes on EITHER
            //    socket with ZERO preemption and ZERO impact on the active session!
            if let Some(probe_nonce) = verify_direct_probe_query(raw, effective_secret) {
                let reply = encode_direct_probe_reply(probe_nonce, effective_secret);
                let _ = recv_sock.send_to(&reply, from).await;
                continue;
            }

            // 1. Answer authenticated same-LAN `SW5L` discovery probes even during an active session
            //    so a reconnecting LAN client immediately discovers this host.
            if let Some((q_host_hash, q_auth_hash)) = parse_lan_query(raw) {
                if let Some(cfg) = relay_cfg {
                    if q_host_hash == hash_host_id(&cfg.host_id)
                        && q_auth_hash == hash_auth_secret(&cfg.secret)
                    {
                        let reply = encode_lan_reply(q_host_hash, local_port);
                        let _ = recv_sock.send_to(&reply, from).await;
                    }
                }
                continue;
            }

            // 2. Handle SWR5 relay control / NAT punch / relayed reconnect HandshakeHello
            if is_relay_packet(raw) {
                let is_trusted_relay = relay_cfg.is_some_and(|cfg| cfg.relay_addrs.contains(&from))
                    || matches!(current_route, PeerRoute::Relayed { relay_addr, .. } if relay_addr == from);
                if let Some((tok, inner)) = parse_relay_forward(raw) {
                    if !is_trusted_relay {
                        continue;
                    }
                    // Check for a fresh relayed HandshakeHello (defense-in-depth PSK auth check)
                    if let Ok((hdr, body)) = WireHeader::decode(inner) {
                        if hdr.kind == PacketKind::HandshakeHello {
                            if let Ok(hello) = HandshakePayload::decode(body) {
                                if !sw_proto::auth::verify_handshake_hello_tag(
                                    effective_secret,
                                    &hello.ephemeral_pubkey,
                                    &hello.session_nonce,
                                    hello.auth_tag.as_ref(),
                                ) {
                                    if should_warn_unauth_handshake() {
                                        tracing::warn!(
                                            %from,
                                            "Rejected unauthorized relayed HandshakeHello preemption (PSK auth failed)"
                                        );
                                    } else {
                                        tracing::debug!(
                                            %from,
                                            "Rejected unauthorized relayed HandshakeHello preemption (rate-limited)"
                                        );
                                    }
                                    continue;
                                }
                                // CRITICAL (high-RTT >=220ms idempotency): if the current active
                                // client retransmitted the EXACT SAME HandshakeHello while Ack #1
                                // was still in flight, NEVER self-preempt / re-key — resend the
                                // cached HandshakeAck verbatim and stay on the active cipher!
                                if self.peer_hello_id
                                    == Some((hello.ephemeral_pubkey, hello.session_nonce))
                                {
                                    if let Some(ack_wire) = &self.cached_ack_wire {
                                        let mut wrapped = Vec::with_capacity(ack_wire.len() + 16);
                                        wrap_relay_forward(tok, ack_wire, &mut wrapped);
                                        let _ = recv_sock.send_to(&wrapped, from).await;
                                    }
                                    continue;
                                }
                                return Ok(HostRecvEvent::NewHandshake(PendingHostHandshake {
                                    route: PeerRoute::Relayed {
                                        relay_addr: from,
                                        route_token: tok,
                                    },
                                    route_mode: RouteMode::PublicRelay,
                                    hello,
                                    socket: Some(recv_sock.clone()),
                                }));
                            }
                        }
                    }
                    if !from_companion {
                        if let PeerRoute::Relayed {
                            relay_addr,
                            route_token,
                        } = current_route
                        {
                            if from == relay_addr && tok == route_token {
                                if let Ok(pkt) = self.cipher.open(inner) {
                                    return Ok(HostRecvEvent::Packet(pkt.0, pkt.1));
                                }
                            }
                        }
                    }
                    continue;
                }
                if let Ok(msg) = RelayMessage::decode(raw) {
                    match msg {
                        RelayMessage::HostPunchNotify {
                            route_token,
                            peer_ip,
                            peer_port,
                        } => {
                            if is_trusted_relay && peer_port != 0 {
                                let target = SocketAddr::new(
                                    IpAddr::V4(Ipv4Addr::from(peer_ip)),
                                    peer_port,
                                );
                                let mut probe = Vec::with_capacity(16);
                                RelayMessage::PunchProbe { route_token }.encode(&mut probe);
                                for _ in 0..3 {
                                    let _ = recv_sock.send_to(&probe, target).await;
                                }
                            }
                        }
                        RelayMessage::PunchProbe { route_token } => {
                            let mut ack = Vec::with_capacity(16);
                            RelayMessage::PunchAck { route_token }.encode(&mut ack);
                            let _ = recv_sock.send_to(&ack, from).await;
                        }
                        _ => {}
                    }
                }
                continue;
            }

            // 3. Fast path for active direct-peer encrypted packets + zero-downtime NAT port rebinding:
            //    if the client's NAT rebinds to a new port on the same IP and the packet passes full
            //    ChaCha20-Poly1305 AEAD authentication, seamlessly migrate the active direct route!
            if !from_companion {
                if let PeerRoute::Direct(peer) = current_route {
                    if from == peer {
                        if let Ok(pkt) = self.cipher.open(raw) {
                            return Ok(HostRecvEvent::Packet(pkt.0, pkt.1));
                        }
                    } else if from.ip() == peer.ip() {
                        if let Ok(pkt) = self.cipher.open(raw) {
                            if let Ok(mut w) = self.route.write() {
                                *w = PeerRoute::Direct(from);
                            }
                            return Ok(HostRecvEvent::Packet(pkt.0, pkt.1));
                        }
                    }
                }
            }

            // 4. Direct reconnect / background Relay->Direct upgrade HandshakeHello:
            //    - When PSK secret is configured: allow any direct source (LAN, IPv6 public, IPv4 public)
            //      provided constant-time HMAC-SHA256 PSK auth passes.
            //    - When open mode (empty secret): restrict to same active direct IP or DirectLan.
            if let Ok((hdr, body)) = WireHeader::decode(raw) {
                if hdr.kind == PacketKind::HandshakeHello {
                    let direct_mode = classify_direct_addr(from);
                    let allow_direct_preempt = !effective_secret.is_empty()
                        || active_direct_peer_ip == Some(from.ip())
                        || direct_mode == RouteMode::DirectLan;
                    if allow_direct_preempt {
                        if let Ok(hello) = HandshakePayload::decode(body) {
                            if !sw_proto::auth::verify_handshake_hello_tag(
                                effective_secret,
                                &hello.ephemeral_pubkey,
                                &hello.session_nonce,
                                hello.auth_tag.as_ref(),
                            ) {
                                if should_warn_unauth_handshake() {
                                    tracing::warn!(
                                        %from,
                                        "Rejected unauthorized direct HandshakeHello preemption (PSK auth failed)"
                                    );
                                } else {
                                    tracing::debug!(
                                        %from,
                                        "Rejected unauthorized direct HandshakeHello preemption (rate-limited)"
                                    );
                                }
                                continue;
                            }
                            // CRITICAL (high-RTT >=220ms idempotency): ignore duplicate retransmits
                            // of the current session's HandshakeHello and resend the cached Ack!
                            if self.peer_hello_id
                                == Some((hello.ephemeral_pubkey, hello.session_nonce))
                            {
                                if let Some(ack_wire) = &self.cached_ack_wire {
                                    let _ = recv_sock.send_to(ack_wire, from).await;
                                }
                                continue;
                            }
                            return Ok(HostRecvEvent::NewHandshake(PendingHostHandshake {
                                route: PeerRoute::Direct(from),
                                route_mode: direct_mode,
                                hello,
                                socket: Some(recv_sock.clone()),
                            }));
                        }
                    }
                }
            }
        }
    }
}

/// Accepts one client handshake on a bound host UDP socket (direct LAN/Mesh only, no PSK).
pub async fn accept_client(
    socket: Arc<UdpSocket>,
    host_codec: VideoCodec,
    host_width: u16,
    host_height: u16,
    host_fps: u16,
    host_bitrate_kbps: u32,
) -> Result<EncryptedUdpSession> {
    accept_client_with_auth(
        socket,
        None,
        "",
        host_codec,
        host_width,
        host_height,
        host_fps,
        host_bitrate_kbps,
    )
    .await
}

/// Accepts one client handshake on a bound host UDP socket with optional PSK authentication.
#[allow(clippy::too_many_arguments)]
pub async fn accept_client_with_secret(
    socket: Arc<UdpSocket>,
    host_codec: VideoCodec,
    host_width: u16,
    host_height: u16,
    host_fps: u16,
    host_bitrate_kbps: u32,
    secret: &str,
) -> Result<EncryptedUdpSession> {
    accept_client_with_auth(
        socket,
        None,
        secret,
        host_codec,
        host_width,
        host_height,
        host_fps,
        host_bitrate_kbps,
    )
    .await
}

/// Accepts a client handshake over Direct LAN/Mesh, Public P2P NAT Hole-Punch, OR Public `sw-relay`.
/// Automatically enforces PSK authentication when `relay_cfg.secret` is non-empty.
#[allow(clippy::too_many_arguments)]
pub async fn accept_client_with_relay(
    socket: Arc<UdpSocket>,
    relay_cfg: Option<&HostRelayConfig>,
    host_codec: VideoCodec,
    host_width: u16,
    host_height: u16,
    host_fps: u16,
    host_bitrate_kbps: u32,
) -> Result<EncryptedUdpSession> {
    let secret = relay_cfg.map(|c| c.secret.as_str()).unwrap_or("");
    accept_client_with_auth(
        socket,
        relay_cfg,
        secret,
        host_codec,
        host_width,
        host_height,
        host_fps,
        host_bitrate_kbps,
    )
    .await
}

/// Accepts a client handshake over Direct LAN/Mesh, Public P2P NAT Hole-Punch, OR Public `sw-relay`,
/// enforcing constant-time PSK HMAC-SHA256 authentication whenever `auth_secret` or `relay_cfg.secret`
/// is non-empty.
#[allow(clippy::too_many_arguments)]
pub async fn accept_client_with_auth(
    socket: Arc<UdpSocket>,
    relay_cfg: Option<&HostRelayConfig>,
    auth_secret: &str,
    host_codec: VideoCodec,
    host_width: u16,
    host_height: u16,
    host_fps: u16,
    host_bitrate_kbps: u32,
) -> Result<EncryptedUdpSession> {
    accept_client_dual_stack(
        socket,
        None,
        relay_cfg,
        auth_secret,
        HostCapabilities::from_codec(host_codec),
        host_width,
        host_height,
        host_fps,
        host_bitrate_kbps,
    )
    .await
}

/// Accepts a client handshake with explicit [`HostCapabilities`] (AV1/HEVC/H.264 + YUV 4:4:4 negotiation).
#[allow(clippy::too_many_arguments)]
pub async fn accept_client_with_capabilities(
    socket: Arc<UdpSocket>,
    relay_cfg: Option<&HostRelayConfig>,
    auth_secret: &str,
    host_caps: HostCapabilities,
    host_width: u16,
    host_height: u16,
    host_fps: u16,
    host_bitrate_kbps: u32,
) -> Result<EncryptedUdpSession> {
    accept_client_dual_stack(
        socket,
        None,
        relay_cfg,
        auth_secret,
        host_caps,
        host_width,
        host_height,
        host_fps,
        host_bitrate_kbps,
    )
    .await
}

/// Dual-stack host acceptor listening simultaneously on `primary_socket` (typically IPv4 `0.0.0.0:19850`)
/// and an optional `companion_socket` (typically IPv6-only `[::]:19850`), answering `SW5U` probes,
/// LAN discovery, Relay registration/forwarding, and full codec/chroma capability negotiation.
#[allow(clippy::too_many_arguments)]
pub async fn accept_client_dual_stack(
    socket: Arc<UdpSocket>,
    companion_socket: Option<Arc<UdpSocket>>,
    relay_cfg: Option<&HostRelayConfig>,
    auth_secret: &str,
    host_caps: HostCapabilities,
    host_width: u16,
    host_height: u16,
    host_fps: u16,
    host_bitrate_kbps: u32,
) -> Result<EncryptedUdpSession> {
    let effective_secret = if !auth_secret.trim().is_empty() {
        auth_secret.trim()
    } else {
        relay_cfg.map(|c| c.secret.trim()).unwrap_or("")
    };
    let extra_sock = companion_socket.filter(|c| !Arc::ptr_eq(&socket, c));
    let mut rx_buf = vec![0u8; 4096];
    let mut comp_buf = if extra_sock.is_some() {
        vec![0u8; 4096]
    } else {
        Vec::new()
    };
    let mut last_reg: Option<Instant> = None;
    let mut last_relay_ack = Instant::now();
    let mut last_dns_refresh = Instant::now();
    let mut live_relays: Vec<SocketAddr> = relay_cfg
        .map(|c| c.relay_addrs.clone())
        .unwrap_or_default();
    let local_port = socket.local_addr().map(|a| a.port()).unwrap_or(19850);

    loop {
        if let Some(cfg) = relay_cfg {
            // Re-resolve DDNS relay hostnames automatically if no HostRegisterAck arrived for >= 30s
            // (handles dynamic residential/DDNS relay IP rotations cleanly without restarting sw-host!).
            if !cfg.relay_hostnames.is_empty()
                && last_relay_ack.elapsed() >= Duration::from_secs(30)
                && last_dns_refresh.elapsed() >= Duration::from_secs(30)
            {
                last_dns_refresh = Instant::now();
                let refreshed = resolve_ipv4_endpoints(&cfg.relay_hostnames).await;
                if !refreshed.is_empty() {
                    live_relays = refreshed;
                }
            }
            if !live_relays.is_empty()
                && last_reg.is_none_or(|t| t.elapsed() >= Duration::from_secs(8))
            {
                last_reg = Some(Instant::now());
                let mut reg_buf = Vec::with_capacity(32);
                RelayMessage::HostRegister {
                    host_id_hash: hash_host_id(&cfg.host_id),
                    auth_hash: hash_auth_secret(&cfg.secret),
                    local_port,
                }
                .encode(&mut reg_buf);
                for &r_addr in &live_relays {
                    let _ = socket.send_to(&reg_buf, r_addr).await;
                }
            }
        }

        let (from_companion, n, peer) = if let Some(comp) = extra_sock.as_ref() {
            let wait_res = tokio::time::timeout(Duration::from_secs(2), async {
                tokio::select! {
                    r1 = socket.recv_from(&mut rx_buf) => r1.map(|(n, p)| (false, n, p)),
                    r2 = comp.recv_from(&mut comp_buf) => r2.map(|(n, p)| (true, n, p)),
                }
            })
            .await;
            let Ok(Ok(triple)) = wait_res else {
                continue;
            };
            triple
        } else {
            let wait_res =
                tokio::time::timeout(Duration::from_secs(2), socket.recv_from(&mut rx_buf)).await;
            let Ok(Ok((n, peer))) = wait_res else {
                continue;
            };
            (false, n, peer)
        };

        let recv_sock: Arc<UdpSocket> = if from_companion {
            extra_sock.as_ref().cloned().unwrap_or_else(|| socket.clone())
        } else {
            socket.clone()
        };
        let raw = if from_companion {
            &comp_buf[..n]
        } else {
            &rx_buf[..n]
        };

        // 0. Answer stateless PSK-authenticated `SW5U` direct-upgrade probes immediately
        if let Some(probe_nonce) = verify_direct_probe_query(raw, effective_secret) {
            let reply = encode_direct_probe_reply(probe_nonce, effective_secret);
            let _ = recv_sock.send_to(&reply, peer).await;
            continue;
        }

        // Respond to authenticated same-LAN `SW5L` discovery probes (<1ms direct LAN upgrade!)
        if let Some((q_host_hash, q_auth_hash)) = parse_lan_query(raw) {
            if let Some(cfg) = relay_cfg {
                if q_host_hash == hash_host_id(&cfg.host_id)
                    && q_auth_hash == hash_auth_secret(&cfg.secret)
                {
                    let reply = encode_lan_reply(q_host_hash, local_port);
                    let _ = recv_sock.send_to(&reply, peer).await;
                }
            }
            continue;
        }

        // Handle SWR5 relay control / NAT hole-punching packets
        if is_relay_packet(raw) {
            if let Some((route_token, inner)) = parse_relay_forward(raw) {
                if let Ok((hdr, body)) = WireHeader::decode(inner) {
                    if hdr.kind == PacketKind::HandshakeHello {
                        if let Ok(hello) = HandshakePayload::decode(body) {
                            if !sw_proto::auth::verify_handshake_hello_tag(
                                effective_secret,
                                &hello.ephemeral_pubkey,
                                &hello.session_nonce,
                                hello.auth_tag.as_ref(),
                            ) {
                                if should_warn_unauth_handshake() {
                                    tracing::warn!(
                                        %peer,
                                        "Rejected unauthorized relayed HandshakeHello (PSK auth failed)"
                                    );
                                } else {
                                    tracing::debug!(
                                        %peer,
                                        "Rejected unauthorized relayed HandshakeHello (rate-limited)"
                                    );
                                }
                                continue;
                            }
                            return finish_host_handshake_with_caps(
                                recv_sock,
                                PeerRoute::Relayed {
                                    relay_addr: peer,
                                    route_token,
                                },
                                RouteMode::PublicRelay,
                                hello,
                                host_caps,
                                host_width,
                                host_height,
                                host_fps,
                                host_bitrate_kbps,
                                effective_secret,
                            )
                            .await;
                        }
                    }
                }
                continue;
            }

            if let Ok(msg) = RelayMessage::decode(raw) {
                match msg {
                    RelayMessage::HostPunchNotify {
                        route_token,
                        peer_ip,
                        peer_port,
                    } => {
                        if peer_port != 0 {
                            let target =
                                SocketAddr::new(IpAddr::V4(Ipv4Addr::from(peer_ip)), peer_port);
                            let mut probe = Vec::with_capacity(16);
                            RelayMessage::PunchProbe { route_token }.encode(&mut probe);
                            for _ in 0..3 {
                                let _ = recv_sock.send_to(&probe, target).await;
                            }
                        }
                    }
                    RelayMessage::PunchProbe { route_token } => {
                        let mut ack = Vec::with_capacity(16);
                        RelayMessage::PunchAck { route_token }.encode(&mut ack);
                        let _ = recv_sock.send_to(&ack, peer).await;
                    }
                    RelayMessage::HostRegisterAck { .. } => {
                        last_relay_ack = Instant::now();
                    }
                    RelayMessage::PunchAck { .. } => {}
                    _ => {}
                }
            }
            continue;
        }

        let Ok((hdr, body)) = WireHeader::decode(raw) else {
            continue;
        };
        if hdr.kind != PacketKind::HandshakeHello {
            continue;
        }
        let Ok(hello) = HandshakePayload::decode(body) else {
            continue;
        };
        if !sw_proto::auth::verify_handshake_hello_tag(
            effective_secret,
            &hello.ephemeral_pubkey,
            &hello.session_nonce,
            hello.auth_tag.as_ref(),
        ) {
            if should_warn_unauth_handshake() {
                tracing::warn!(
                    %peer,
                    "Rejected unauthorized direct HandshakeHello (PSK auth failed)"
                );
            } else {
                tracing::debug!(
                    %peer,
                    "Rejected unauthorized direct HandshakeHello (rate-limited)"
                );
            }
            continue;
        }

        return finish_host_handshake_with_caps(
            recv_sock,
            PeerRoute::Direct(peer),
            classify_direct_addr(peer),
            hello,
            host_caps,
            host_width,
            host_height,
            host_fps,
            host_bitrate_kbps,
            effective_secret,
        )
        .await;
    }
}

/// Completes a `PendingHostHandshake` captured during an active session preemption (no PSK).
#[allow(clippy::too_many_arguments)]
pub async fn complete_pending_host_handshake(
    socket: Arc<UdpSocket>,
    pending: PendingHostHandshake,
    host_codec: VideoCodec,
    host_width: u16,
    host_height: u16,
    host_fps: u16,
    host_bitrate_kbps: u32,
) -> Result<EncryptedUdpSession> {
    complete_pending_host_handshake_with_auth(
        socket,
        pending,
        "",
        host_codec,
        host_width,
        host_height,
        host_fps,
        host_bitrate_kbps,
    )
    .await
}

/// Completes a `PendingHostHandshake` captured during an active session preemption,
/// enforcing PSK verification and signing `HandshakeAck` when `auth_secret` is non-empty.
#[allow(clippy::too_many_arguments)]
pub async fn complete_pending_host_handshake_with_auth(
    socket: Arc<UdpSocket>,
    pending: PendingHostHandshake,
    auth_secret: &str,
    host_codec: VideoCodec,
    host_width: u16,
    host_height: u16,
    host_fps: u16,
    host_bitrate_kbps: u32,
) -> Result<EncryptedUdpSession> {
    complete_pending_host_handshake_with_capabilities(
        socket,
        pending,
        auth_secret,
        HostCapabilities::from_codec(host_codec),
        host_width,
        host_height,
        host_fps,
        host_bitrate_kbps,
    )
    .await
}

/// Completes a `PendingHostHandshake` with full [`HostCapabilities`] (AV1/HEVC/H.264 + YUV 4:4:4)
/// and binds the resulting session to whichever dual-stack socket received the handshake.
#[allow(clippy::too_many_arguments)]
pub async fn complete_pending_host_handshake_with_capabilities(
    socket: Arc<UdpSocket>,
    pending: PendingHostHandshake,
    auth_secret: &str,
    host_caps: HostCapabilities,
    host_width: u16,
    host_height: u16,
    host_fps: u16,
    host_bitrate_kbps: u32,
) -> Result<EncryptedUdpSession> {
    let trimmed = auth_secret.trim();
    if !sw_proto::auth::verify_handshake_hello_tag(
        trimmed,
        &pending.hello.ephemeral_pubkey,
        &pending.hello.session_nonce,
        pending.hello.auth_tag.as_ref(),
    ) {
        return Err(anyhow!("pending handshake failed PSK authentication"));
    }
    let target_socket = pending.socket.unwrap_or(socket);
    finish_host_handshake_with_caps(
        target_socket,
        pending.route,
        pending.route_mode,
        pending.hello,
        host_caps,
        host_width,
        host_height,
        host_fps,
        host_bitrate_kbps,
        trimmed,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn finish_host_handshake_with_caps(
    socket: Arc<UdpSocket>,
    route: PeerRoute,
    route_mode: RouteMode,
    hello: HandshakePayload,
    host_caps: HostCapabilities,
    host_width: u16,
    host_height: u16,
    host_fps: u16,
    host_bitrate_kbps: u32,
    secret: &str,
) -> Result<EncryptedUdpSession> {
    let kp = EphemeralKeypair::generate();
    let mut host_nonce = [0u8; 16];
    OsRng.fill_bytes(&mut host_nonce);

    // Strictly honor client's codec ceiling and downgrade AV1 -> HEVC -> H.264 per host hardware caps.
    let negotiated_codec = negotiate_codec(hello.preferred_codec, host_caps);
    let negotiated_yuv444 = hello.prefer_yuv444 && host_caps.supports_yuv444;

    // Honor client requested bitrate ceiling above default 20 Mbps (e.g. 35 Mbps Ultra preset)
    // while still respecting explicit high-cap host ceilings up to 80 Mbps.
    let negotiated_ceiling = host_bitrate_kbps.clamp(45_000, 80_000);
    let requested_kbps = if hello.target_bitrate_kbps == 0 {
        host_bitrate_kbps
    } else {
        hello.target_bitrate_kbps
    };
    let target_bitrate_kbps = requested_kbps.clamp(2_500, negotiated_ceiling);
    let trimmed_secret = secret.trim();
    let ack_auth_tag = if trimmed_secret.is_empty() {
        None
    } else {
        Some(sw_proto::auth::compute_handshake_ack_tag(
            trimmed_secret,
            &kp.public,
            &host_nonce,
            &hello.session_nonce,
        ))
    };

    let ack = HandshakePayload {
        ephemeral_pubkey: kp.public,
        session_nonce: host_nonce,
        preferred_codec: negotiated_codec,
        max_width: host_width,
        max_height: host_height,
        target_fps: sw_proto::clamp_target_fps(host_fps)
            .min(sw_proto::clamp_target_fps(hello.target_fps)),
        target_bitrate_kbps,
        supports_independent_cursor: hello.supports_independent_cursor,
        prefer_yuv444: negotiated_yuv444,
        auth_tag: ack_auth_tag,
    };

    let mut ack_pkt = Vec::with_capacity(128);
    WireHeader {
        version: PROTOCOL_VERSION,
        kind: PacketKind::HandshakeAck,
        flags: 0,
        seq: 0,
        timestamp_us: now_us(),
    }
    .encode(&mut ack_pkt);
    ack.encode(&mut ack_pkt);

    match route {
        PeerRoute::Direct(peer) => {
            socket.send_to(&ack_pkt, peer).await?;
        }
        PeerRoute::Relayed {
            relay_addr,
            route_token,
        } => {
            let mut wrapped = Vec::with_capacity(ack_pkt.len() + 16);
            wrap_relay_forward(route_token, &ack_pkt, &mut wrapped);
            socket.send_to(&wrapped, relay_addr).await?;
        }
    }

    let cipher = Arc::new(kp.derive_cipher(
        Role::Host,
        hello.ephemeral_pubkey,
        hello.session_nonce,
        host_nonce,
    ));
    Ok(EncryptedUdpSession {
        socket,
        route: RwLock::new(route),
        route_mode,
        cipher,
        tx_seq: AtomicU32::new(1),
        estimated_rtt_ms: AtomicU32::new(10),
        initial_rtt_us: 10_000,
        peer_hello_id: Some((hello.ephemeral_pubkey, hello.session_nonce)),
        cached_ack_wire: Some(ack_pkt),
        handshake_secret: trimmed_secret.to_string(),
        shard_cache: Mutex::new(FrameShardCache::new(48)),
        negotiated: ack,
    })
}
