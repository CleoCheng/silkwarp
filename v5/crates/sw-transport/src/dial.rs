//! Dual-stack UDP socket setup, LAN zero-config discovery (`SW5L`), 3-path Happy-Eyeballs
//! client dialing (`Direct -> P2P -> Multi-Relay`), and `SW5U` Relay -> Direct background upgrade.

use crate::crypto::{
    encode_direct_probe_query, verify_direct_probe_reply, EphemeralKeypair, Role,
};
use crate::{now_us, EncryptedUdpSession, PeerRoute, RouteMode};
use anyhow::{anyhow, Context, Result};
use rand_core::{OsRng, RngCore};
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use sw_proto::{
    relay::{
        hash_auth_secret, hash_host_id, parse_relay_forward, wrap_relay_forward, DialStatus,
        RelayMessage,
    },
    HandshakePayload, PacketKind, VideoCodec, WireHeader, PROTOCOL_VERSION,
};
use tokio::net::{lookup_host, UdpSocket};

/// 4-byte LAN zero-config discovery magic `"SW5L"`.
const LAN_DISC_MAGIC: [u8; 4] = *b"SW5L";
const LAN_DISC_QUERY: u8 = 1;
const LAN_DISC_REPLY: u8 = 2;
pub(crate) const DEFAULT_HOST_UDP_PORT: u16 = 19850;

/// Disables Windows `SIO_UDP_CONNRESET` (`WSAECONNRESET = 10054`) on UDP sockets so an
/// ICMP Port Unreachable reply from any probed/closed peer never poisons `recv_from`.
#[cfg(windows)]
fn disable_windows_udp_connreset(sock: &UdpSocket) {
    use std::os::windows::io::AsRawSocket;
    const SIO_UDP_CONNRESET: u32 = 0x9800_000C;
    #[link(name = "ws2_32")]
    extern "system" {
        fn WSAIoctl(
            s: usize,
            dw_io_control_code: u32,
            lpv_in_buffer: *const core::ffi::c_void,
            cb_in_buffer: u32,
            lpv_out_buffer: *mut core::ffi::c_void,
            cb_out_buffer: u32,
            lpcb_bytes_returned: *mut u32,
            lp_overlapped: *mut core::ffi::c_void,
            lp_completion_routine: *mut core::ffi::c_void,
        ) -> i32;
    }
    let raw = sock.as_raw_socket() as usize;
    let mut new_behavior: u32 = 0; // FALSE
    let mut bytes_returned: u32 = 0;
    unsafe {
        let _ = WSAIoctl(
            raw,
            SIO_UDP_CONNRESET,
            (&mut new_behavior as *mut u32).cast(),
            std::mem::size_of::<u32>() as u32,
            std::ptr::null_mut(),
            0,
            &mut bytes_returned,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
    }
}

#[cfg(not(windows))]
fn disable_windows_udp_connreset(_sock: &UdpSocket) {}

/// Binds an async UDP socket with 4 MB OS send/recv buffers (preventing 2K/4K burst tail-drop)
/// and hardened against Windows ICMP `WSAECONNRESET (10054)`.
pub async fn bind_udp_socket(addr: SocketAddr) -> Result<Arc<UdpSocket>> {
    bind_udp_socket_inner(addr, false).await
}

/// Binds an IPv6-only (`IPV6_V6ONLY = true`) async UDP socket so IPv4 `0.0.0.0:<port>` and
/// IPv6 `[::]:<port>` sockets coexist cleanly on Windows/Linux/macOS with zero IPv4 pollution.
pub async fn bind_udp_socket_v6_only(addr: SocketAddr) -> Result<Arc<UdpSocket>> {
    bind_udp_socket_inner(addr, true).await
}

async fn bind_udp_socket_inner(addr: SocketAddr, v6_only: bool) -> Result<Arc<UdpSocket>> {
    let domain = match addr {
        SocketAddr::V4(_) => Domain::IPV4,
        SocketAddr::V6(_) => Domain::IPV6,
    };
    let raw = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))
        .context("create UDP socket2 failed")?;
    if v6_only && addr.is_ipv6() {
        raw.set_only_v6(true)
            .context("set IPV6_V6ONLY on UDP socket failed")?;
    }
    let _ = raw.set_recv_buffer_size(4 * 1024 * 1024);
    let _ = raw.set_send_buffer_size(4 * 1024 * 1024);
    raw.bind(&addr.into()).context("UDP socket bind failed")?;
    raw.set_nonblocking(true)
        .context("set UDP nonblocking failed")?;
    let std_sock: std::net::UdpSocket = raw.into();
    let sock = UdpSocket::from_std(std_sock).context("convert UDP socket to tokio failed")?;
    disable_windows_udp_connreset(&sock);
    Ok(Arc::new(sock))
}

async fn bind_client_udp_for_target(target: SocketAddr) -> Result<Arc<UdpSocket>> {
    if target.is_ipv6() {
        bind_udp_socket_v6_only("[::]:0".parse().unwrap()).await
    } else {
        bind_udp_socket("0.0.0.0:0".parse().unwrap()).await
    }
}

/// Safely formats an IPv4 address, hostname, or bare/bracketed IPv6 literal with `:port`.
pub fn format_host_port(host: &str, port: u16) -> String {
    let h = host.trim();
    if h.is_empty() {
        return String::new();
    }
    if h.starts_with('[') {
        if h.contains("]:") {
            return h.to_string();
        }
        return format!("{h}:{port}");
    }
    if h.matches(':').count() >= 2 {
        return format!("[{h}]:{port}");
    }
    if h.contains(':') {
        return h.to_string();
    }
    format!("{h}:{port}")
}

/// Resolves raw `host:port` (or comma-separated) endpoint strings to deduplicated IPv4 `SocketAddr`s.
pub async fn resolve_ipv4_endpoints(raw_list: &[String]) -> Vec<SocketAddr> {
    let mut out = Vec::new();
    for raw in raw_list {
        for item in raw.split(',') {
            let trimmed = item.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(mut iter) = lookup_host(trimmed).await {
                if let Some(addr) = iter.find(|a| a.is_ipv4()) {
                    if !out.contains(&addr) {
                        out.push(addr);
                    }
                }
            }
        }
    }
    out
}

/// Orders dual-stack candidate addresses per RFC 8305 Happy Eyeballs v2:
/// loopback / private / LAN / IPv6 ULA / link-local candidates first, followed by global
/// candidates, strictly interleaving `[v6_0, v4_0, v6_1, v4_1, ...]` within each tier with zero duplicates.
pub fn interleave_dual_stack_addrs(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let mut seen: HashSet<SocketAddr> = HashSet::with_capacity(addrs.len());
    let mut local_v6 = Vec::new();
    let mut local_v4 = Vec::new();
    let mut global_v6 = Vec::new();
    let mut global_v4 = Vec::new();
    for addr in addrs {
        if !seen.insert(addr) {
            continue;
        }
        let is_local = classify_direct_addr(addr) == RouteMode::DirectLan;
        match (is_local, addr.is_ipv6()) {
            (true, true) => local_v6.push(addr),
            (true, false) => local_v4.push(addr),
            (false, true) => global_v6.push(addr),
            (false, false) => global_v4.push(addr),
        }
    }
    let mut out = Vec::with_capacity(seen.len());
    let interleave = |v6: Vec<SocketAddr>, v4: Vec<SocketAddr>, dst: &mut Vec<SocketAddr>| {
        let mut i6 = v6.into_iter();
        let mut i4 = v4.into_iter();
        loop {
            let a = i6.next();
            let b = i4.next();
            if a.is_none() && b.is_none() {
                break;
            }
            if let Some(x) = a {
                dst.push(x);
            }
            if let Some(y) = b {
                dst.push(y);
            }
        }
    };
    interleave(local_v6, local_v4, &mut out);
    interleave(global_v6, global_v4, &mut out);
    out
}

/// Resolves raw `host:port` / `[ipv6]:port` (or comma-separated) endpoint strings to deduplicated
/// dual-stack (IPv6 AAAA + IPv4 A) `SocketAddr`s ordered by [`interleave_dual_stack_addrs`].
pub async fn resolve_endpoints_dual_stack(raw_list: &[String]) -> Vec<SocketAddr> {
    let mut raw_addrs = Vec::new();
    for raw in raw_list {
        for item in raw.split(',') {
            let trimmed = item.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(iter) = lookup_host(trimmed).await {
                for addr in iter {
                    if !raw_addrs.contains(&addr) {
                        raw_addrs.push(addr);
                    }
                }
            }
        }
    }
    interleave_dual_stack_addrs(raw_addrs)
}

/// Classifies a direct socket address into `DirectLan` (loopback, RFC 1918, IPv4 link-local,
/// IPv6 ULA `fc00::/7`, IPv6 link-local `fe80::/10`, IPv4-mapped local) vs `PublicP2P`.
pub fn classify_direct_addr(addr: SocketAddr) -> RouteMode {
    match addr.ip() {
        IpAddr::V4(v4) => {
            if v4.is_loopback() || v4.is_private() || v4.is_link_local() {
                RouteMode::DirectLan
            } else {
                RouteMode::PublicP2P
            }
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return classify_direct_addr(SocketAddr::new(IpAddr::V4(v4), addr.port()));
            }
            let seg0 = v6.segments()[0];
            let is_ula = (seg0 & 0xfe00) == 0xfc00;
            let is_link_local = (seg0 & 0xffc0) == 0xfe80;
            if v6.is_loopback() || is_ula || is_link_local {
                RouteMode::DirectLan
            } else {
                RouteMode::PublicP2P
            }
        }
    }
}

/// Deterministic backoff schedule for background Relay -> Direct upgrade probes:
/// `0 -> 30s`, `1 -> 60s`, `>= 2 -> 120s` (never floods the network).
pub fn direct_upgrade_backoff(consecutive_failures: u32) -> Duration {
    match consecutive_failures {
        0 => Duration::from_secs(30),
        1 => Duration::from_secs(60),
        _ => Duration::from_secs(120),
    }
}

/// Decides whether a probed direct path (`direct_rtt_ms`) is materially better than the current
/// relay path (`relay_rtt_ms`) and warrants committing Stage 2 full handshake preemption.
/// Requires measured non-zero RTTs and either strictly >25% RTT reduction (`direct < 0.75 * relay`)
/// or low-latency direct (`< 25ms`) over a higher-latency relay (`>= 35ms`).
pub fn should_commit_direct_upgrade(relay_rtt_ms: u32, direct_rtt_ms: u32) -> bool {
    if relay_rtt_ms == 0 || direct_rtt_ms == 0 {
        return false;
    }
    direct_rtt_ms.saturating_mul(4) < relay_rtt_ms.saturating_mul(3)
        || (direct_rtt_ms < 25 && relay_rtt_ms >= 35)
}

/// Result returned when a background Relay -> Direct upgrade probe succeeds and completes Stage 2 handshake.
pub struct DirectUpgradeResult {
    pub session: EncryptedUdpSession,
    pub direct_rtt_ms: u32,
}

pub(crate) const HANDSHAKE_RETRANSMIT_SCHEDULE_MS: [u64; 3] = [260, 380, 520];

/// Deterministic exponential-like handshake retransmission delay schedule: `260ms -> 380ms -> 520ms`.
pub(crate) fn handshake_retransmit_delay(attempt: usize) -> Duration {
    let idx = attempt.min(HANDSHAKE_RETRANSMIT_SCHEDULE_MS.len() - 1);
    Duration::from_millis(HANDSHAKE_RETRANSMIT_SCHEDULE_MS[idx])
}

/// Reorders public relay candidates with order-preserving deduplication, demoting `demoted`
/// to the tail when multiple relays exist (never dropping the sole relay).
pub fn prioritize_relays(relays: &[SocketAddr], demoted: Option<SocketAddr>) -> Vec<SocketAddr> {
    let mut ordered = Vec::with_capacity(relays.len());
    for &addr in relays {
        if !ordered.contains(&addr) {
            ordered.push(addr);
        }
    }
    if let Some(bad) = demoted {
        if ordered.len() > 1 {
            if let Some(pos) = ordered.iter().position(|&a| a == bad) {
                let item = ordered.remove(pos);
                ordered.push(item);
            }
        }
    }
    ordered
}

#[allow(clippy::too_many_arguments)]
async fn perform_client_handshake_with_identity(
    socket: Arc<UdpSocket>,
    route: PeerRoute,
    route_mode: RouteMode,
    kp: Arc<EphemeralKeypair>,
    client_nonce: [u8; 16],
    preferred_codec: VideoCodec,
    max_width: u16,
    max_height: u16,
    target_fps: u16,
    target_bitrate_kbps: u32,
    prefer_yuv444: bool,
    timeout: Duration,
    secret: &str,
) -> Result<EncryptedUdpSession> {
    let trimmed_secret = secret.trim();
    let auth_tag = if trimmed_secret.is_empty() {
        None
    } else {
        Some(sw_proto::auth::compute_handshake_hello_tag(
            trimmed_secret,
            &kp.public,
            &client_nonce,
        ))
    };
    let hello = HandshakePayload {
        ephemeral_pubkey: kp.public,
        session_nonce: client_nonce,
        preferred_codec,
        max_width,
        max_height,
        target_fps,
        target_bitrate_kbps,
        supports_independent_cursor: true,
        prefer_yuv444,
        auth_tag,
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

    let mut wrapped = Vec::with_capacity(hello_pkt.len() + 16);
    let handshake_started = Instant::now();
    let deadline = handshake_started + timeout;
    let mut rx_buf = vec![0u8; 2048];
    let mut attempt: usize = 0;

    loop {
        let remain = deadline.saturating_duration_since(Instant::now());
        if remain.is_zero() {
            return Err(anyhow!(
                "handshake timed out over {:?} (verify shared network secret)",
                route_mode
            ));
        }
        match route {
            PeerRoute::Direct(addr) => {
                socket.send_to(&hello_pkt, addr).await?;
            }
            PeerRoute::Relayed {
                relay_addr,
                route_token,
            } => {
                wrap_relay_forward(route_token, &hello_pkt, &mut wrapped);
                socket.send_to(&wrapped, relay_addr).await?;
            }
        }

        let step_deadline = (Instant::now() + handshake_retransmit_delay(attempt)).min(deadline);
        while Instant::now() < step_deadline {
            let wait = step_deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(wait, socket.recv_from(&mut rx_buf)).await {
                Ok(Ok((n, from))) => {
                    let raw = &rx_buf[..n];
                    let inner = match route {
                        PeerRoute::Direct(addr) if from == addr => raw,
                        PeerRoute::Relayed {
                            relay_addr,
                            route_token,
                        } if from == relay_addr => match parse_relay_forward(raw) {
                            Some((tok, payload)) if tok == route_token => payload,
                            _ => continue,
                        },
                        _ => continue,
                    };
                    if let Ok((hdr, body)) = WireHeader::decode(inner) {
                        if hdr.kind == PacketKind::HandshakeAck {
                            if let Ok(ack) = HandshakePayload::decode(body) {
                                if !sw_proto::auth::verify_handshake_ack_tag(
                                    trimmed_secret,
                                    &ack.ephemeral_pubkey,
                                    &ack.session_nonce,
                                    &client_nonce,
                                    ack.auth_tag.as_ref(),
                                ) {
                                    tracing::warn!(
                                        "Rejected HandshakeAck with invalid or missing PSK authentication tag"
                                    );
                                    continue;
                                }
                                let rtt_us = (handshake_started.elapsed().as_micros() as u32)
                                    .clamp(1_000, 1_500_000);
                                let cipher = Arc::new(kp.derive_cipher(
                                    Role::Client,
                                    ack.ephemeral_pubkey,
                                    client_nonce,
                                    ack.session_nonce,
                                ));
                                return Ok(EncryptedUdpSession::from_client_established(
                                    socket,
                                    route,
                                    route_mode,
                                    cipher,
                                    rtt_us,
                                    ack,
                                ));
                            }
                        }
                    }
                }
                Ok(Err(err)) if err.kind() == std::io::ErrorKind::ConnectionReset => continue,
                _ => break,
            }
        }
        attempt = attempt.saturating_add(1);
    }
}

#[allow(clippy::too_many_arguments)]
async fn perform_client_handshake_on_route(
    socket: Arc<UdpSocket>,
    route: PeerRoute,
    route_mode: RouteMode,
    preferred_codec: VideoCodec,
    max_width: u16,
    max_height: u16,
    target_fps: u16,
    target_bitrate_kbps: u32,
    prefer_yuv444: bool,
    timeout: Duration,
    secret: &str,
) -> Result<EncryptedUdpSession> {
    let kp = Arc::new(EphemeralKeypair::generate());
    let mut client_nonce = [0u8; 16];
    OsRng.fill_bytes(&mut client_nonce);
    perform_client_handshake_with_identity(
        socket,
        route,
        route_mode,
        kp,
        client_nonce,
        preferred_codec,
        max_width,
        max_height,
        target_fps,
        target_bitrate_kbps,
        prefer_yuv444,
        timeout,
        secret,
    )
    .await
}

/// Performs a 1-RTT X25519 handshake from client to host directly over UDP (no PSK).
pub async fn connect_client(
    host_addr: SocketAddr,
    preferred_codec: VideoCodec,
    max_width: u16,
    max_height: u16,
    target_fps: u16,
    target_bitrate_kbps: u32,
    timeout: Duration,
) -> Result<EncryptedUdpSession> {
    connect_client_with_secret(
        host_addr,
        "",
        preferred_codec,
        max_width,
        max_height,
        target_fps,
        target_bitrate_kbps,
        timeout,
    )
    .await
}

/// Performs a 1-RTT X25519 handshake from client to host directly over UDP with optional
/// mutual PSK HMAC-SHA256 authentication (`secret` empty = open/loopback compatibility mode).
#[allow(clippy::too_many_arguments)]
pub async fn connect_client_with_secret(
    host_addr: SocketAddr,
    secret: &str,
    preferred_codec: VideoCodec,
    max_width: u16,
    max_height: u16,
    target_fps: u16,
    target_bitrate_kbps: u32,
    timeout: Duration,
) -> Result<EncryptedUdpSession> {
    connect_client_with_options(
        host_addr,
        secret,
        preferred_codec,
        max_width,
        max_height,
        target_fps,
        target_bitrate_kbps,
        false,
        timeout,
    )
    .await
}

/// Performs a 1-RTT X25519 direct UDP handshake with optional PSK authentication and YUV 4:4:4 preference.
/// Uses `IPV6_V6ONLY` on `[::]:0` for IPv6 targets so IPv4 paths are never polluted.
#[allow(clippy::too_many_arguments)]
pub async fn connect_client_with_options(
    host_addr: SocketAddr,
    secret: &str,
    preferred_codec: VideoCodec,
    max_width: u16,
    max_height: u16,
    target_fps: u16,
    target_bitrate_kbps: u32,
    prefer_yuv444: bool,
    timeout: Duration,
) -> Result<EncryptedUdpSession> {
    let socket = bind_client_udp_for_target(host_addr)
        .await
        .context("bind client UDP socket")?;
    perform_client_handshake_on_route(
        socket,
        PeerRoute::Direct(host_addr),
        classify_direct_addr(host_addr),
        preferred_codec,
        max_width,
        max_height,
        target_fps,
        target_bitrate_kbps,
        prefer_yuv444,
        timeout,
        secret,
    )
    .await
}

pub(crate) fn encode_lan_query(host_id_hash: u64, auth_hash: u64) -> [u8; 21] {
    let mut buf = [0u8; 21];
    buf[0..4].copy_from_slice(&LAN_DISC_MAGIC);
    buf[4] = LAN_DISC_QUERY;
    buf[5..13].copy_from_slice(&host_id_hash.to_le_bytes());
    buf[13..21].copy_from_slice(&auth_hash.to_le_bytes());
    buf
}

pub(crate) fn encode_lan_reply(host_id_hash: u64, port: u16) -> [u8; 15] {
    let mut buf = [0u8; 15];
    buf[0..4].copy_from_slice(&LAN_DISC_MAGIC);
    buf[4] = LAN_DISC_REPLY;
    buf[5..13].copy_from_slice(&host_id_hash.to_le_bytes());
    buf[13..15].copy_from_slice(&port.to_le_bytes());
    buf
}

pub(crate) fn parse_lan_query(raw: &[u8]) -> Option<(u64, u64)> {
    if raw.len() < 21 || raw[0..4] != LAN_DISC_MAGIC || raw[4] != LAN_DISC_QUERY {
        return None;
    }
    let host_hash = u64::from_le_bytes(raw[5..13].try_into().ok()?);
    let auth_hash = u64::from_le_bytes(raw[13..21].try_into().ok()?);
    Some((host_hash, auth_hash))
}

pub(crate) fn parse_lan_reply(raw: &[u8]) -> Option<(u64, u16)> {
    if raw.len() < 15 || raw[0..4] != LAN_DISC_MAGIC || raw[4] != LAN_DISC_REPLY {
        return None;
    }
    let host_hash = u64::from_le_bytes(raw[5..13].try_into().ok()?);
    let port = u16::from_le_bytes(raw[13..15].try_into().ok()?);
    Some((host_hash, port))
}

/// Zero-config LAN UDP broadcast probe: locates a same-LAN `sw-host` in ~1ms so
/// same-home/office PCs automatically upgrade from public relay (30ms) to Direct LAN (<2ms)!
pub async fn discover_lan_host(
    host_id: &str,
    secret: &str,
    probe_port: u16,
    budget: Duration,
) -> Option<SocketAddr> {
    if host_id.trim().is_empty() {
        return None;
    }
    let sock = bind_udp_socket("0.0.0.0:0".parse().unwrap()).await.ok()?;
    let _ = sock.set_broadcast(true);
    let target_hash = hash_host_id(host_id);
    let auth_hash = hash_auth_secret(secret);
    let query = encode_lan_query(target_hash, auth_hash);
    let bcast = SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), probe_port);

    let deadline = Instant::now() + budget;
    let mut rx = [0u8; 64];
    for attempt in 0..2 {
        if attempt == 0 || Instant::now() < deadline {
            let _ = sock.send_to(&query, bcast).await;
        }
        let step = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(55));
        if step.is_zero() {
            break;
        }
        if let Ok(Ok((n, from))) = tokio::time::timeout(step, sock.recv_from(&mut rx)).await {
            if let Some((reply_hash, port)) = parse_lan_reply(&rx[..n]) {
                if reply_hash == target_hash && port > 0 {
                    return Some(SocketAddr::new(from.ip(), port));
                }
            }
        }
    }
    None
}

/// Computes the per-relay RelayForward handshake budget so a single blackhole relay in a
/// multi-node healthy batch (`remaining_in_batch >= 1`) cannot consume the entire batch quota
/// and cause premature fallback to a demoted relay batch.
pub(crate) fn compute_relay_handshake_budget(
    batch_rem: Duration,
    overall_rem: Duration,
    remaining_in_batch: usize,
    has_next_batch: bool,
) -> Duration {
    if remaining_in_batch > 0 {
        let slots = (remaining_in_batch + 1) as u32;
        let fair_share = batch_rem / slots;
        fair_share
            .max(batch_rem.min(Duration::from_millis(450)))
            .min(Duration::from_millis(1100))
            .min(batch_rem)
            .min(overall_rem)
    } else if has_next_batch {
        batch_rem
            .min(Duration::from_millis(1600))
            .min(overall_rem)
    } else {
        overall_rem
    }
}

/// Smart 3-path public-internet connector:
/// 1. Concurrent Happy-Eyeballs LAN UDP Broadcast Discovery + Direct LAN / EasyTier Mesh race (<2ms fast path,
///    sharing one ephemeral identity so late-arriving secondary paths never self-preempt the winner!)
/// 2. Public-Internet UDP NAT Hole-Punching via `sw-relay` (zero-hop direct P2P)
/// 3. Zero-Knowledge Encrypted Relay through `sw-relay` with automatic multi-relay failover & demotion rotation.
#[allow(clippy::too_many_arguments)]
pub async fn connect_client_smart(
    direct_addrs: &[SocketAddr],
    relay_addrs: &[SocketAddr],
    host_id: &str,
    secret: &str,
    force_relay_only: bool,
    preferred_codec: VideoCodec,
    max_width: u16,
    max_height: u16,
    target_fps: u16,
    target_bitrate_kbps: u32,
    timeout: Duration,
) -> Result<EncryptedUdpSession> {
    connect_client_smart_with_relay_hint(
        direct_addrs,
        relay_addrs,
        host_id,
        secret,
        force_relay_only,
        preferred_codec,
        max_width,
        max_height,
        target_fps,
        target_bitrate_kbps,
        timeout,
        None,
    )
    .await
}

/// Smart 3-path connector with optional `demoted_relay` hint: healthy backup relays are dialed in an
/// isolated priority batch before falling back to a recently failed/stalled relay node.
#[allow(clippy::too_many_arguments)]
pub async fn connect_client_smart_with_relay_hint(
    direct_addrs: &[SocketAddr],
    relay_addrs: &[SocketAddr],
    host_id: &str,
    secret: &str,
    force_relay_only: bool,
    preferred_codec: VideoCodec,
    max_width: u16,
    max_height: u16,
    target_fps: u16,
    target_bitrate_kbps: u32,
    timeout: Duration,
    demoted_relay: Option<SocketAddr>,
) -> Result<EncryptedUdpSession> {
    connect_client_smart_with_options(
        direct_addrs,
        relay_addrs,
        host_id,
        secret,
        force_relay_only,
        preferred_codec,
        max_width,
        max_height,
        target_fps,
        target_bitrate_kbps,
        false,
        timeout,
        demoted_relay,
    )
    .await
}

/// Full-featured smart dual-stack 3-path connector supporting RFC 8305 IPv6+IPv4 Happy Eyeballs,
/// YUV 4:4:4 chroma negotiation, PSK authentication, and relay demotion failover.
#[allow(clippy::too_many_arguments)]
pub async fn connect_client_smart_with_options(
    direct_addrs: &[SocketAddr],
    relay_addrs: &[SocketAddr],
    host_id: &str,
    secret: &str,
    force_relay_only: bool,
    preferred_codec: VideoCodec,
    max_width: u16,
    max_height: u16,
    target_fps: u16,
    target_bitrate_kbps: u32,
    prefer_yuv444: bool,
    timeout: Duration,
    demoted_relay: Option<SocketAddr>,
) -> Result<EncryptedUdpSession> {
    // Anchor the entire smart-connect budget at function entry so total elapsed time never
    // silently expands beyond `timeout` across Phase 1 + Phase 2-4.
    let overall_deadline = Instant::now() + timeout;

    // Phase 2-4 public sw-relay (`SWR5` protocol + `0.0.0.0:0` socket) is strictly IPv4-only.
    // Filter out any IPv6 relay entries up front so they never shorten direct_budget, halve
    // dial_cap, or burn a demoted-relay failover batch on guaranteed-failing IPv4->IPv6 sends.
    let ipv4_relays: Vec<SocketAddr> = relay_addrs
        .iter()
        .copied()
        .filter(SocketAddr::is_ipv4)
        .collect();

    // Phase 1: Concurrent Happy-Eyeballs race (LAN discovery + RFC 8305 dual-stack direct candidates)
    // sharing ONE (EphemeralKeypair, client_nonce) so a slower path arriving at the same host
    // is idempotently absorbed by `peer_hello_id` and NEVER self-preempts the winning session!
    if !force_relay_only {
        let unique_direct = interleave_dual_stack_addrs(direct_addrs.to_vec());
        let known_direct: HashSet<SocketAddr> = unique_direct.iter().copied().collect();
        let has_lan_task = !host_id.trim().is_empty();
        let phase1_rem = overall_deadline.saturating_duration_since(Instant::now());
        if (has_lan_task || !unique_direct.is_empty()) && !phase1_rem.is_zero() {
            let direct_budget = if ipv4_relays.is_empty() {
                phase1_rem
            } else {
                phase1_rem.min(Duration::from_millis(700))
            };
            let phase1_deadline = Instant::now() + direct_budget;
            let shared_kp = Arc::new(EphemeralKeypair::generate());
            let mut shared_nonce = [0u8; 16];
            OsRng.fill_bytes(&mut shared_nonce);

            let mut join_set: tokio::task::JoinSet<Result<EncryptedUdpSession>> =
                tokio::task::JoinSet::new();

            if has_lan_task {
                let probe_port = unique_direct
                    .first()
                    .map(|a| a.port())
                    .filter(|&p| p > 0)
                    .unwrap_or(DEFAULT_HOST_UDP_PORT);
                let host_id_owned = host_id.to_string();
                let secret_owned = secret.to_string();
                let known_clone = known_direct.clone();
                let kp_lan = shared_kp.clone();
                join_set.spawn(async move {
                    let disc_budget = direct_budget.min(Duration::from_millis(150));
                    let Some(lan_addr) =
                        discover_lan_host(&host_id_owned, &secret_owned, probe_port, disc_budget)
                            .await
                    else {
                        return Err(anyhow!("LAN broadcast discovery found no host"));
                    };
                    if known_clone.contains(&lan_addr) {
                        return Err(anyhow!("LAN discovered address already racing directly"));
                    }
                    let rem = phase1_deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Err(anyhow!("Phase 1 direct budget expired"));
                    }
                    let sock = bind_client_udp_for_target(lan_addr).await?;
                    perform_client_handshake_with_identity(
                        sock,
                        PeerRoute::Direct(lan_addr),
                        classify_direct_addr(lan_addr),
                        kp_lan,
                        shared_nonce,
                        preferred_codec,
                        max_width,
                        max_height,
                        target_fps,
                        target_bitrate_kbps,
                        prefer_yuv444,
                        rem,
                        &secret_owned,
                    )
                    .await
                });
            }

            for addr in unique_direct {
                let kp_direct = shared_kp.clone();
                let secret_direct = secret.to_string();
                // RFC 8305 style 25ms LAN head-start for non-loopback addresses when LAN discovery runs
                let head_start = if has_lan_task && !addr.ip().is_loopback() {
                    Some(Duration::from_millis(25))
                } else {
                    None
                };
                join_set.spawn(async move {
                    if let Some(delay) = head_start {
                        tokio::time::sleep(delay).await;
                    }
                    let rem = phase1_deadline.saturating_duration_since(Instant::now());
                    if rem.is_zero() {
                        return Err(anyhow!("Phase 1 direct budget expired"));
                    }
                    let sock = bind_client_udp_for_target(addr).await?;
                    perform_client_handshake_with_identity(
                        sock,
                        PeerRoute::Direct(addr),
                        classify_direct_addr(addr),
                        kp_direct,
                        shared_nonce,
                        preferred_codec,
                        max_width,
                        max_height,
                        target_fps,
                        target_bitrate_kbps,
                        prefer_yuv444,
                        rem,
                        &secret_direct,
                    )
                    .await
                });
            }

            while let Some(joined) = join_set.join_next().await {
                if let Ok(Ok(sess)) = joined {
                    join_set.abort_all();
                    return Ok(sess);
                }
            }
        }
    }

    if ipv4_relays.is_empty() || host_id.trim().is_empty() {
        return Err(anyhow!(
            "Direct connection failed and no public sw-relay configured"
        ));
    }

    // Phase 2-4: Multi-relay prioritized batch dialing + P2P punch + RelayForward failover.
    // Every Phase 2-4 handshake generates a brand-new EphemeralKeypair + client_nonce (never reuses Phase 1 keys).
    let demoted_ipv4 = demoted_relay.filter(SocketAddr::is_ipv4);
    let ordered = prioritize_relays(&ipv4_relays, demoted_ipv4);
    let mut batches: Vec<Vec<SocketAddr>> = Vec::with_capacity(2);
    if demoted_ipv4.is_some() && ordered.len() > 1 && ordered.last().copied() == demoted_ipv4 {
        batches.push(ordered[..ordered.len() - 1].to_vec());
        batches.push(ordered[ordered.len() - 1..].to_vec());
    } else {
        batches.push(ordered);
    }

    let host_id_hash = hash_host_id(host_id);
    let auth_hash = hash_auth_secret(secret);
    let mut last_err = anyhow!(
        "Target host '{host_id}' is currently offline on public sw-relay"
    );

    for (batch_idx, batch) in batches.iter().enumerate() {
        let has_next_batch = batch_idx + 1 < batches.len();
        let overall_rem = overall_deadline.saturating_duration_since(Instant::now());
        if overall_rem.is_zero() {
            break;
        }
        let batch_budget = if has_next_batch {
            let cap_ms = if batch.len() >= 2 { 2200 } else { 1800 };
            let reserved_for_next = (overall_rem / 3).min(Duration::from_millis(1200));
            overall_rem
                .saturating_sub(reserved_for_next)
                .min(Duration::from_millis(cap_ms))
                .max(overall_rem.min(Duration::from_millis(900)))
        } else {
            overall_rem
        };
        let batch_deadline = Instant::now() + batch_budget;
        let mut remaining_relays = batch.clone();

        while !remaining_relays.is_empty() && Instant::now() < batch_deadline {
            let socket = bind_udp_socket("0.0.0.0:0".parse().unwrap())
                .await
                .context("bind smart UDP socket")?;
            let dial_nonce = OsRng.next_u64();
            let mut dial_buf = Vec::with_capacity(48);
            RelayMessage::ClientDial {
                host_id_hash,
                auth_hash,
                client_nonce: dial_nonce,
            }
            .encode(&mut dial_buf);

            let dial_rem = batch_deadline.saturating_duration_since(Instant::now());
            if dial_rem.is_zero() {
                break;
            }
            let dial_cap = if remaining_relays.len() > 1 || has_next_batch {
                Duration::from_millis(900)
            } else {
                Duration::from_secs(3)
            };
            let dial_deadline = Instant::now() + dial_rem.min(dial_cap);
            let mut rx_buf = vec![0u8; 2048];
            let mut selected: Option<(SocketAddr, u64, SocketAddr)> = None;

            while Instant::now() < dial_deadline && selected.is_none() {
                for &r_addr in &remaining_relays {
                    let _ = socket.send_to(&dial_buf, r_addr).await;
                }
                let step_deadline = (Instant::now() + Duration::from_millis(300)).min(dial_deadline);
                while Instant::now() < step_deadline {
                    let wait = step_deadline.saturating_duration_since(Instant::now());
                    match tokio::time::timeout(wait, socket.recv_from(&mut rx_buf)).await {
                        Ok(Ok((n, from))) => {
                            if !remaining_relays.contains(&from) {
                                continue;
                            }
                            if let Ok(RelayMessage::DialResponse {
                                status,
                                route_token,
                                peer_ip,
                                peer_port,
                            }) = RelayMessage::decode(&rx_buf[..n])
                            {
                                match status {
                                    DialStatus::Ok if route_token != 0 => {
                                        let peer_addr = SocketAddr::new(
                                            IpAddr::V4(Ipv4Addr::from(peer_ip)),
                                            peer_port,
                                        );
                                        selected = Some((from, route_token, peer_addr));
                                        break;
                                    }
                                    DialStatus::Unauthorized => {
                                        return Err(anyhow!(
                                            "Relay rejected connection: network secret mismatch"
                                        ));
                                    }
                                    DialStatus::HostOffline => {
                                        // Keep waiting briefly in case another relay node has the host registered
                                    }
                                    _ => {}
                                }
                            }
                        }
                        Ok(Err(err)) if err.kind() == std::io::ErrorKind::ConnectionReset => {
                            continue;
                        }
                        _ => break,
                    }
                }
            }

            let Some((relay_addr, route_token, host_pub_addr)) = selected else {
                break;
            };
            remaining_relays.retain(|&a| a != relay_addr);
            let has_more_relays = !remaining_relays.is_empty() || has_next_batch;

            // Phase 3: Simultaneous UDP NAT Hole-Punching attempt (380ms race) unless forced relay
            let mut p2p_punched = false;
            if !force_relay_only
                && host_pub_addr.port() != 0
                && !host_pub_addr.ip().is_unspecified()
            {
                let mut probe_buf = Vec::with_capacity(16);
                RelayMessage::PunchProbe { route_token }.encode(&mut probe_buf);

                let punch_deadline = (Instant::now() + Duration::from_millis(380))
                    .min(batch_deadline)
                    .min(overall_deadline);
                for _ in 0..3 {
                    let _ = socket.send_to(&probe_buf, host_pub_addr).await;
                }
                while Instant::now() < punch_deadline {
                    let step_deadline =
                        (Instant::now() + Duration::from_millis(120)).min(punch_deadline);
                    let mut got_timeout = false;
                    while Instant::now() < step_deadline {
                        let wait = step_deadline.saturating_duration_since(Instant::now());
                        match tokio::time::timeout(wait, socket.recv_from(&mut rx_buf)).await {
                            Ok(Ok((n, from))) if from == host_pub_addr => {
                                if let Ok(RelayMessage::PunchAck { route_token: tok })
                                | Ok(RelayMessage::PunchProbe { route_token: tok }) =
                                    RelayMessage::decode(&rx_buf[..n])
                                {
                                    if tok == route_token {
                                        let mut ack_buf = Vec::with_capacity(16);
                                        RelayMessage::PunchAck { route_token }
                                            .encode(&mut ack_buf);
                                        let _ = socket.send_to(&ack_buf, host_pub_addr).await;
                                        p2p_punched = true;
                                        break;
                                    }
                                }
                            }
                            Ok(Ok(_)) => continue,
                            Ok(Err(err))
                                if err.kind() == std::io::ErrorKind::ConnectionReset =>
                            {
                                continue;
                            }
                            _ => {
                                got_timeout = true;
                                break;
                            }
                        }
                    }
                    if p2p_punched {
                        break;
                    }
                    if got_timeout {
                        let _ = socket.send_to(&probe_buf, host_pub_addr).await;
                    }
                }
            }

            if p2p_punched {
                let p2p_rem = if has_more_relays {
                    batch_deadline.saturating_duration_since(Instant::now())
                } else {
                    overall_deadline.saturating_duration_since(Instant::now())
                };
                if !p2p_rem.is_zero() {
                    if let Ok(sess) = perform_client_handshake_on_route(
                        socket.clone(),
                        PeerRoute::Direct(host_pub_addr),
                        RouteMode::PublicP2P,
                        preferred_codec,
                        max_width,
                        max_height,
                        target_fps,
                        target_bitrate_kbps,
                        prefer_yuv444,
                        p2p_rem.min(Duration::from_millis(1200)),
                        secret,
                    )
                    .await
                    {
                        return Ok(sess);
                    }
                }
            }

            // Phase 4: Zero-knowledge encrypted relay fallback; if this relay fails handshake,
            // automatically fail over to remaining healthy relays instead of aborting early!
            let batch_rem = batch_deadline.saturating_duration_since(Instant::now());
            let overall_rem_now = overall_deadline.saturating_duration_since(Instant::now());
            let hs_rem = compute_relay_handshake_budget(
                batch_rem,
                overall_rem_now,
                remaining_relays.len(),
                has_next_batch,
            );
            if hs_rem.is_zero() {
                break;
            }
            match perform_client_handshake_on_route(
                socket,
                PeerRoute::Relayed {
                    relay_addr,
                    route_token,
                },
                RouteMode::PublicRelay,
                preferred_codec,
                max_width,
                max_height,
                target_fps,
                target_bitrate_kbps,
                prefer_yuv444,
                hs_rem,
                secret,
            )
            .await
            {
                Ok(sess) => return Ok(sess),
                Err(err) => {
                    tracing::warn!(
                        %relay_addr,
                        %err,
                        remaining_in_batch = remaining_relays.len(),
                        has_next_batch,
                        "RelayForward handshake failed; failing over to next healthy relay candidate"
                    );
                    last_err = err;
                    if batch_deadline.saturating_duration_since(Instant::now())
                        < Duration::from_millis(400)
                    {
                        break;
                    }
                }
            }
        }
    }

    Err(last_err)
}

pub(crate) async fn run_single_sw5u_probe(
    addr: SocketAddr,
    secret: &str,
    deadline: Instant,
) -> Option<(SocketAddr, u32)> {
    let sock = bind_client_udp_for_target(addr).await.ok()?;
    let mut rx = [0u8; 64];
    for attempt in 0..2 {
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        // Generate a fresh nonce per attempt to prevent Karn's algorithm RTT distortion
        // (a delayed attempt-0 reply must never be misattributed to attempt-1's `sent_at`!).
        let nonce = OsRng.next_u64();
        let pkt = encode_direct_probe_query(nonce, secret);
        let sent_at = Instant::now();
        if sock.send_to(&pkt, addr).await.is_err() {
            return None;
        }
        let step_cap = if attempt == 0 {
            Duration::from_millis(260)
        } else {
            Duration::from_millis(540)
        };
        let step_deadline = (sent_at + step_cap).min(deadline);
        while Instant::now() < step_deadline {
            let wait = step_deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(wait, sock.recv_from(&mut rx)).await {
                Ok(Ok((n, from))) if from == addr => {
                    if verify_direct_probe_reply(&rx[..n], nonce, secret) {
                        let rtt_ms = sent_at.elapsed().as_millis().max(1) as u32;
                        return Some((addr, rtt_ms));
                    }
                }
                Ok(Ok(_)) => continue,
                Ok(Err(err)) if err.kind() == std::io::ErrorKind::ConnectionReset => continue,
                _ => break,
            }
        }
    }
    None
}

/// Two-stage zero-side-effect background Relay -> Direct seamless upgrade prober:
/// - **Stage 1 (800ms, ZERO host preemption)**: races stateless PSK-authenticated 29B `SW5U`
///   probes over dual-stack IPv6/IPv4 candidates (+ optional 150ms LAN discovery). If no reply
///   arrives or `should_commit_direct_upgrade(relay_rtt_ms, direct_rtt_ms)` is `false`, returns
///   `Ok(None)` immediately and drops all temporary sockets with zero effect on the active relay.
/// - **Stage 2 (1500ms)**: only after Stage 1 proves direct connectivity & superior RTT, binds
///   one fresh socket for the winning candidate and executes full 1-RTT PSK handshake.
#[allow(clippy::too_many_arguments)]
pub async fn probe_direct_upgrade_session(
    direct_addrs: &[SocketAddr],
    host_id: &str,
    secret: &str,
    relay_rtt_ms: u32,
    preferred_codec: VideoCodec,
    max_width: u16,
    max_height: u16,
    target_fps: u16,
    target_bitrate_kbps: u32,
    prefer_yuv444: bool,
) -> Result<Option<DirectUpgradeResult>> {
    let unique_direct = interleave_dual_stack_addrs(direct_addrs.to_vec());
    let has_lan_task = !host_id.trim().is_empty();
    if unique_direct.is_empty() && !has_lan_task {
        return Ok(None);
    }

    let stage1_deadline = Instant::now() + Duration::from_millis(800);
    let known: HashSet<SocketAddr> = unique_direct.iter().copied().collect();
    let mut join_set: tokio::task::JoinSet<Option<(SocketAddr, u32)>> = tokio::task::JoinSet::new();

    if has_lan_task {
        let probe_port = unique_direct
            .first()
            .map(|a| a.port())
            .filter(|&p| p > 0)
            .unwrap_or(DEFAULT_HOST_UDP_PORT);
        let host_id_owned = host_id.to_string();
        let secret_owned = secret.to_string();
        let known_clone = known.clone();
        join_set.spawn(async move {
            let lan_addr = discover_lan_host(
                &host_id_owned,
                &secret_owned,
                probe_port,
                Duration::from_millis(150),
            )
            .await?;
            if known_clone.contains(&lan_addr) {
                return None;
            }
            run_single_sw5u_probe(lan_addr, &secret_owned, stage1_deadline).await
        });
    }

    for addr in unique_direct {
        let secret_owned = secret.to_string();
        join_set.spawn(async move {
            run_single_sw5u_probe(addr, &secret_owned, stage1_deadline).await
        });
    }

    let mut winner: Option<(SocketAddr, u32)> = None;
    while let Some(joined) = join_set.join_next().await {
        if let Ok(Some(hit)) = joined {
            winner = Some(hit);
            join_set.abort_all();
            break;
        }
    }

    let Some((best_addr, best_rtt_ms)) = winner else {
        return Ok(None);
    };
    if !should_commit_direct_upgrade(relay_rtt_ms, best_rtt_ms) {
        tracing::debug!(
            %best_addr,
            best_rtt_ms,
            relay_rtt_ms,
            "Direct SW5U probe succeeded but RTT does not beat relay threshold; keeping active relay session"
        );
        return Ok(None);
    }

    let sock = match bind_client_udp_for_target(best_addr).await {
        Ok(s) => s,
        Err(_) => return Ok(None),
    };
    match perform_client_handshake_on_route(
        sock,
        PeerRoute::Direct(best_addr),
        classify_direct_addr(best_addr),
        preferred_codec,
        max_width,
        max_height,
        target_fps,
        target_bitrate_kbps,
        prefer_yuv444,
        Duration::from_millis(1500),
        secret,
    )
    .await
    {
        Ok(session) => Ok(Some(DirectUpgradeResult {
            session,
            direct_rtt_ms: best_rtt_ms,
        })),
        Err(err) => {
            tracing::debug!(
                %best_addr,
                %err,
                "Stage 2 direct-upgrade handshake failed; keeping active relay session untouched"
            );
            Ok(None)
        }
    }
}
