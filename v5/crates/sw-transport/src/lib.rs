//! Async encrypted UDP transport with 1-RTT X25519 handshake, adaptive FEC
//! video frame transmission, receiver-side queuing-delay/loss feedback, and
//! public-internet 3-path connection (Direct LAN/Mesh -> Public P2P NAT Hole-Punch -> Zero-Knowledge Relay).

pub mod clipboard;
pub mod crypto;
pub mod file_transfer;
pub mod zip_packer;

/// 4-byte LAN zero-config discovery magic `"SW5L"`.
const LAN_DISC_MAGIC: [u8; 4] = *b"SW5L";
const LAN_DISC_QUERY: u8 = 1;
const LAN_DISC_REPLY: u8 = 2;
const DEFAULT_HOST_UDP_PORT: u16 = 19850;

/// 29-byte stateless PSK-authenticated direct-upgrade probe (`"SW5U"`).
/// Layout: `magic[4] | op[1] | nonce_le[8] | hmac_tag_16[16]` = 29 bytes.
const DIRECT_UPGRADE_MAGIC: [u8; 4] = *b"SW5U";
const DIRECT_UPGRADE_QUERY: u8 = 1;
const DIRECT_UPGRADE_REPLY: u8 = 2;
const DIRECT_UPGRADE_PKT_LEN: usize = 29;
const UPGRADE_PROBE_DOMAIN: &[u8] = b"SW5-UPG-PROBE-v1";
const UPGRADE_REPLY_DOMAIN: &[u8] = b"SW5-UPG-REPLY-v1";

use crate::crypto::{EphemeralKeypair, Role, SessionCipher};
use anyhow::{anyhow, Context, Result};
use rand_core::{OsRng, RngCore};
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use sw_proto::{
    fec::encode_frame_shards,
    relay::{
        hash_auth_secret, hash_host_id, is_relay_packet, parse_relay_forward, wrap_relay_forward,
        DialStatus, RelayMessage, RelayOp, RELAY_FORWARD_HEADER_LEN, RELAY_MAGIC,
    },
    FeedbackReport, HandshakePayload, NackPacket, PacketKind, VideoCodec, WireHeader,
    DEFAULT_MAX_SHARD_PAYLOAD, PROTOCOL_VERSION,
};
use tokio::net::{lookup_host, UdpSocket};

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
enum PeerRoute {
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

fn compute_direct_probe_tag(domain: &[u8], nonce: u64, secret: &str) -> [u8; 16] {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        return [0u8; 16];
    }
    let mut msg = Vec::with_capacity(domain.len() + 8);
    msg.extend_from_slice(domain);
    msg.extend_from_slice(&nonce.to_le_bytes());
    let full = sw_proto::auth::hmac_sha256(trimmed.as_bytes(), &msg);
    let mut out = [0u8; 16];
    out.copy_from_slice(&full[..16]);
    out
}

fn encode_direct_probe_query(nonce: u64, secret: &str) -> [u8; DIRECT_UPGRADE_PKT_LEN] {
    let mut buf = [0u8; DIRECT_UPGRADE_PKT_LEN];
    buf[0..4].copy_from_slice(&DIRECT_UPGRADE_MAGIC);
    buf[4] = DIRECT_UPGRADE_QUERY;
    buf[5..13].copy_from_slice(&nonce.to_le_bytes());
    let tag = compute_direct_probe_tag(UPGRADE_PROBE_DOMAIN, nonce, secret);
    buf[13..29].copy_from_slice(&tag);
    buf
}

fn encode_direct_probe_reply(nonce: u64, secret: &str) -> [u8; DIRECT_UPGRADE_PKT_LEN] {
    let mut buf = [0u8; DIRECT_UPGRADE_PKT_LEN];
    buf[0..4].copy_from_slice(&DIRECT_UPGRADE_MAGIC);
    buf[4] = DIRECT_UPGRADE_REPLY;
    buf[5..13].copy_from_slice(&nonce.to_le_bytes());
    let tag = compute_direct_probe_tag(UPGRADE_REPLY_DOMAIN, nonce, secret);
    buf[13..29].copy_from_slice(&tag);
    buf
}

#[inline(never)]
fn ct_eq_16(a: &[u8], b: &[u8; 16]) -> bool {
    if a.len() != 16 {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..16 {
        diff |= a[i] ^ b[i];
    }
    std::hint::black_box(diff) == 0
}

fn verify_direct_probe_query(raw: &[u8], secret: &str) -> Option<u64> {
    if raw.len() != DIRECT_UPGRADE_PKT_LEN
        || raw[0..4] != DIRECT_UPGRADE_MAGIC
        || raw[4] != DIRECT_UPGRADE_QUERY
    {
        return None;
    }
    let nonce = u64::from_le_bytes(raw[5..13].try_into().ok()?);
    let trimmed = secret.trim();
    if !trimmed.is_empty() {
        let expected = compute_direct_probe_tag(UPGRADE_PROBE_DOMAIN, nonce, trimmed);
        if !ct_eq_16(&raw[13..29], &expected) {
            return None;
        }
    }
    Some(nonce)
}

fn verify_direct_probe_reply(raw: &[u8], expected_nonce: u64, secret: &str) -> bool {
    if raw.len() != DIRECT_UPGRADE_PKT_LEN
        || raw[0..4] != DIRECT_UPGRADE_MAGIC
        || raw[4] != DIRECT_UPGRADE_REPLY
    {
        return false;
    }
    let Ok(nonce_bytes) = raw[5..13].try_into() else {
        return false;
    };
    if u64::from_le_bytes(nonce_bytes) != expected_nonce {
        return false;
    }
    let trimmed = secret.trim();
    if !trimmed.is_empty() {
        let expected = compute_direct_probe_tag(UPGRADE_REPLY_DOMAIN, expected_nonce, trimmed);
        if !ct_eq_16(&raw[13..29], &expected) {
            return false;
        }
    }
    true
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

/// Cached encrypted/framed shard list for one video frame (`(shard_idx, body)`).
type CachedFrameShards = Arc<Vec<(u16, Vec<u8>)>>;

/// Bounded ring buffer of recently transmitted video shards so the host can answer
/// client `PacketKind::Nack` requests in <0.1ms (1-RTT recovery without huge IDR keyframes!).
/// Also pins the latest keyframe until a newer keyframe arrives so high-RTT (250–600ms)
/// clients never suffer a NACK cache miss even after 30+ subsequent P-frames.
struct FrameShardCache {
    max_frames: usize,
    order: VecDeque<u32>,
    frames: HashMap<u32, CachedFrameShards>,
    pinned_keyframe: Option<(u32, CachedFrameShards)>,
}

impl FrameShardCache {
    fn new(max_frames: usize) -> Self {
        Self {
            max_frames: max_frames.max(4),
            order: VecDeque::with_capacity(max_frames + 1),
            frames: HashMap::with_capacity(max_frames + 1),
            pinned_keyframe: None,
        }
    }

    fn insert_frame(&mut self, frame_id: u32, is_keyframe: bool, shards: CachedFrameShards) {
        if is_keyframe {
            self.pinned_keyframe = Some((frame_id, Arc::clone(&shards)));
        }
        if self.frames.insert(frame_id, shards).is_none() {
            self.order.push_back(frame_id);
        }
        while self.order.len() > self.max_frames {
            if let Some(old_id) = self.order.pop_front() {
                self.frames.remove(&old_id);
            }
        }
    }

    fn lookup(&self, frame_id: u32, shard_indices: &[u16]) -> Vec<(u16, Vec<u8>)> {
        let shards = match self.frames.get(&frame_id) {
            Some(s) => s,
            None => match &self.pinned_keyframe {
                Some((kf_id, s)) if *kf_id == frame_id => s,
                _ => return Vec::new(),
            },
        };
        let mut out = Vec::with_capacity(shard_indices.len());
        for &idx in shard_indices {
            if let Some((flags, bytes)) = shards.get(usize::from(idx)) {
                out.push((*flags, bytes.clone()));
            }
        }
        out
    }
}

/// An incoming `HandshakeHello` intercepted on the host's active UDP socket so a reconnecting
/// client (background auto-reconnect or quick restart) preempts a stale session in <1 RTT
/// instead of deadlocking for 10 seconds!
#[derive(Debug, Clone)]
pub struct PendingHostHandshake {
    route: PeerRoute,
    route_mode: RouteMode,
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
    route_mode: RouteMode,
    cipher: Arc<SessionCipher>,
    tx_seq: AtomicU32,
    estimated_rtt_ms: AtomicU32,
    initial_rtt_us: u32,
    /// Host-side active client handshake credential `(ephemeral_pubkey, session_nonce)` so
    /// retransmitted `HandshakeHello` packets on >=220ms RTT links are answered idempotently
    /// with `cached_ack_wire` instead of self-preempting and desynchronizing session keys!
    peer_hello_id: Option<([u8; 32], [u8; 16])>,
    cached_ack_wire: Option<Vec<u8>>,
    /// Trimmed pre-shared network secret bound to this host session so unauthorized
    /// `HandshakeHello` preemption packets are rejected in constant time inside `recv_packet_host`.
    handshake_secret: String,
    shard_cache: Mutex<FrameShardCache>,
    pub negotiated: HandshakePayload,
}

impl EncryptedUdpSession {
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
    async fn send_packet_into(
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

    /// Packetizes a video frame with adaptive striped FEC and sends all shards using
    /// default pacing (24 Mbps ceiling). Prefer `send_video_frame_paced` when driving live ABR.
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
        self.send_video_frame_paced(
            frame_id,
            codec,
            frame_flags,
            width,
            height,
            capture_ts_us,
            frame_bytes,
            fec_ratio_permille,
            24_000,
        )
        .await
    }

    /// Packetizes a video frame with adaptive striped FEC, caches all shards for instant 1-RTT
    /// `PacketKind::Nack` retransmission, and paces every packet strictly according to the live
    /// ABR target bitrate (eliminating router/Wi-Fi queue overflow & 24ms cliff-drop bursts!).
    #[allow(clippy::too_many_arguments)]
    pub async fn send_video_frame_paced(
        &self,
        frame_id: u32,
        codec: VideoCodec,
        frame_flags: u16,
        width: u16,
        height: u16,
        capture_ts_us: u64,
        frame_bytes: &[u8],
        fec_ratio_permille: u16,
        pacing_bitrate_kbps: u32,
    ) -> Result<usize> {
        // Path-MTU-safe adaptive shard payload size:
        // - True low-latency LAN (`DirectLan` AND RTT < 35ms): 1140B payload (~1230B wire) for peak efficiency.
        // - High-RTT Mesh/VPN (`RTT >= 35ms`), PublicP2P, or PublicRelay: 1024B payload (~1126B outer IP+UDP+SWR5+AEAD),
        //   guaranteed fragmentation-free through WireGuard / EasyTier / Tailscale / IPsec / PPPoE / 4G/5G 1280-byte tunnels!
        let live_rtt_ms = self.estimated_rtt_ms.load(Ordering::Relaxed);
        let use_fast_lan_pacing = self.route_mode == RouteMode::DirectLan && live_rtt_ms < 35;
        let max_shard_payload = if use_fast_lan_pacing {
            DEFAULT_MAX_SHARD_PAYLOAD
        } else {
            1024
        };

        let shards = encode_frame_shards(
            frame_id,
            codec,
            frame_flags,
            width,
            height,
            capture_ts_us,
            frame_bytes,
            max_shard_payload,
            fec_ratio_permille,
        );
        let count = shards.len();
        let mut cached_shards: Vec<(u16, Vec<u8>)> = Vec::with_capacity(count);
        for shard in shards {
            let mut payload = Vec::with_capacity(sw_proto::VideoShardHeader::ENCODED_LEN + shard.payload.len());
            shard.header.encode(&mut payload);
            payload.extend_from_slice(&shard.payload);
            cached_shards.push((shard.header.frame_flags, payload));
        }

        let is_kf = (frame_flags & sw_proto::frame_flags::KEYFRAME) != 0;
        let cached_shards = Arc::new(cached_shards);

        // Store in the 48-frame ring cache + pinned keyframe slot via Arc (zero deep clone!)
        // BEFORE pacing finishes so early AND high-RTT (270ms+) NACKs hit immediately!
        if let Ok(mut cache) = self.shard_cache.lock() {
            cache.insert_frame(frame_id, is_kf, Arc::clone(&cached_shards));
        }

        // Route- and RTT-aware dynamic token-bucket pacing:
        // - True low-latency LAN (`DirectLan` AND RTT < 35ms): gigabit links fly unthrottled for
        //   normal frames; only pace giant >28-shard bursts (>=60 Mbps).
        // - High-RTT private Mesh/VPN (`DirectLan` with RTT >= 35ms) OR PublicP2P / PublicRelay:
        //   smooth at ~2.0x live ABR bitrate with 2-shard micro-batches on weak/high-RTT links and
        //   up to 120ms keyframe budget so IDR tails NEVER burst-dump into router/VPN queues!
        let (pace_enabled, batch_shards, pace_kbps, max_budget_us) = if use_fast_lan_pacing {
            (
                count > 28,
                6usize,
                (u64::from(pacing_bitrate_kbps.max(20_000)) * 3).clamp(60_000, 120_000),
                if is_kf { 22_000u64 } else { 14_000u64 },
            )
        } else {
            let target_pace = if pacing_bitrate_kbps < 4_500 {
                (u64::from(pacing_bitrate_kbps.max(800)) * 20 / 10).clamp(3_200, 9_000)
            } else {
                (u64::from(pacing_bitrate_kbps) * 20 / 10).clamp(9_000, 50_000)
            };
            let batch = if pacing_bitrate_kbps < 8_000 || live_rtt_ms >= 60 {
                2usize
            } else {
                4usize
            };
            (
                count > 6,
                batch,
                target_pace,
                if is_kf { 120_000u64 } else { 32_000u64 },
            )
        };
        let frame_start = Instant::now();
        let mut bytes_sent: u64 = 0;
        let mut wire_buf = Vec::with_capacity(DEFAULT_MAX_SHARD_PAYLOAD + 128);

        for (idx, (flags, payload)) in cached_shards.iter().enumerate() {
            self.send_packet_into(PacketKind::VideoShard, *flags, payload, &mut wire_buf)
                .await?;
            bytes_sent = bytes_sent.saturating_add(payload.len() as u64 + 64);

            if pace_enabled && (idx + 1) % batch_shards == 0 && idx + 1 < count {
                let elapsed_us = frame_start.elapsed().as_micros() as u64;
                if elapsed_us < max_budget_us {
                    let ideal_us = (bytes_sent * 8_000) / pace_kbps;
                    if ideal_us > elapsed_us + 1_200 {
                        let sleep_ms = ((ideal_us - elapsed_us) / 1000).clamp(1, 3);
                        tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
                    }
                }
            }
        }
        Ok(count)
    }

    /// Answers a client `NackPacket` immediately (<0.1ms lookup) from the 48-frame shard ring cache,
    /// selectively retransmitting ONLY the lost shards instead of triggering a giant IDR keyframe!
    pub async fn retransmit_nack(&self, nack: &NackPacket) -> Result<usize> {
        let to_send = self
            .shard_cache
            .lock()
            .map(|c| c.lookup(nack.frame_id, &nack.missing_shards))
            .unwrap_or_default();
        let sent = to_send.len();
        let live_rtt_ms = self.estimated_rtt_ms.load(Ordering::Relaxed);
        let pace_batch = if self.route_mode == RouteMode::DirectLan && live_rtt_ms < 35 {
            6usize
        } else {
            3usize
        };
        let mut wire_buf = Vec::with_capacity(DEFAULT_MAX_SHARD_PAYLOAD + 128);
        for (idx, (flags, payload)) in to_send.into_iter().enumerate() {
            self.send_packet_into(PacketKind::VideoShard, flags, &payload, &mut wire_buf)
                .await?;
            if (idx + 1) % pace_batch == 0 && idx + 1 < sent {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
        Ok(sent)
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
                                return Ok(EncryptedUdpSession {
                                    socket,
                                    route: RwLock::new(route),
                                    route_mode,
                                    cipher,
                                    tx_seq: AtomicU32::new(1),
                                    estimated_rtt_ms: AtomicU32::new((rtt_us / 1000).max(4)),
                                    initial_rtt_us: rtt_us,
                                    peer_hello_id: None,
                                    cached_ack_wire: None,
                                    handshake_secret: String::new(),
                                    shard_cache: Mutex::new(FrameShardCache::new(48)),
                                    negotiated: ack,
                                });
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

fn encode_lan_query(host_id_hash: u64, auth_hash: u64) -> [u8; 21] {
    let mut buf = [0u8; 21];
    buf[0..4].copy_from_slice(&LAN_DISC_MAGIC);
    buf[4] = LAN_DISC_QUERY;
    buf[5..13].copy_from_slice(&host_id_hash.to_le_bytes());
    buf[13..21].copy_from_slice(&auth_hash.to_le_bytes());
    buf
}

fn encode_lan_reply(host_id_hash: u64, port: u16) -> [u8; 15] {
    let mut buf = [0u8; 15];
    buf[0..4].copy_from_slice(&LAN_DISC_MAGIC);
    buf[4] = LAN_DISC_REPLY;
    buf[5..13].copy_from_slice(&host_id_hash.to_le_bytes());
    buf[13..15].copy_from_slice(&port.to_le_bytes());
    buf
}

fn parse_lan_query(raw: &[u8]) -> Option<(u64, u64)> {
    if raw.len() < 21 || raw[0..4] != LAN_DISC_MAGIC || raw[4] != LAN_DISC_QUERY {
        return None;
    }
    let host_hash = u64::from_le_bytes(raw[5..13].try_into().ok()?);
    let auth_hash = u64::from_le_bytes(raw[13..21].try_into().ok()?);
    Some((host_hash, auth_hash))
}

fn parse_lan_reply(raw: &[u8]) -> Option<(u64, u16)> {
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
fn compute_relay_handshake_budget(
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

async fn run_single_sw5u_probe(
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

/// Reorder grace threshold (packets) before declaring a sequence gap genuinely lost.
/// Prevents harmless Wi-Fi / Mesh VPN out-of-order deliveries straddling 100ms feedback windows
/// from triggering false massive packet-loss spikes and ABR bitrate crashes!
const REORDER_LOSS_GRACE_PKTS: i32 = 8;
const REORDER_LOSS_GRACE_TIME: Duration = Duration::from_millis(60);
const MAX_PENDING_GAPS: usize = 64;

/// Tracks packet loss, throughput, and inter-arrival queuing delay gradient on
/// the client so periodic `FeedbackReport`s drive the host's live GCC-ABR loop.
#[derive(Debug)]
pub struct ReceiverTelemetry {
    last_tx_ts_us: Option<u64>,
    last_rx_at: Option<Instant>,
    gradient_accum_us: i64,
    gradient_samples: u32,
    highest_seq: Option<u32>,
    /// Recently skipped sequence numbers waiting briefly to distinguish reordering from real loss.
    pending_gaps: VecDeque<(u32, Instant)>,
    window_received: u32,
    window_lost: u32,
    window_bytes: u64,
    window_started: Instant,
    rtt_initialized: bool,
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
            pending_gaps: VecDeque::with_capacity(MAX_PENDING_GAPS + 4),
            window_received: 0,
            window_lost: 0,
            window_bytes: 0,
            window_started: Instant::now(),
            rtt_initialized: false,
            last_rtt_us: 1_000,
        }
    }

    /// Seeds the initial RTT estimate (e.g. from the 1-RTT handshake measurement) and marks the
    /// EWMA filter initialized so subsequent 1ms LAN samples never fall back into direct assignment.
    pub fn seed_rtt_us(&mut self, rtt_us: u32) {
        self.last_rtt_us = rtt_us.clamp(1_000, 1_500_000);
        self.rtt_initialized = true;
    }

    /// Updates smoothed RTT (EWMA 0.25/0.75) so single-packet jitter spikes never thrash
    /// NACK/PLI timers or HUD telemetry while real route changes converge within ~4 pings.
    pub fn update_rtt_ewma(&mut self, sample_us: u32) {
        let clamped = sample_us.clamp(1_000, 1_500_000);
        if !self.rtt_initialized {
            self.last_rtt_us = clamped;
            self.rtt_initialized = true;
        } else {
            self.last_rtt_us = ((u64::from(self.last_rtt_us) * 3 + u64::from(clamped)) / 4) as u32;
        }
    }

    fn flush_matured_gaps(&mut self, now: Instant) {
        let Some(high) = self.highest_seq else {
            return;
        };
        while let Some(&(gap_seq, seen_at)) = self.pending_gaps.front() {
            let behind = high.wrapping_sub(gap_seq) as i32;
            if behind >= REORDER_LOSS_GRACE_PKTS
                || now.saturating_duration_since(seen_at) >= REORDER_LOSS_GRACE_TIME
            {
                self.pending_gaps.pop_front();
                self.window_lost = self.window_lost.saturating_add(1);
            } else {
                break;
            }
        }
    }

    pub fn observe_packet(&mut self, seq: u32, tx_ts_us: u64, payload_len: usize) {
        let now = Instant::now();
        let is_in_order = match self.highest_seq {
            None => {
                self.highest_seq = Some(seq);
                true
            }
            Some(high) => {
                let diff = seq.wrapping_sub(high) as i32;
                if diff > 0 {
                    let gap_count = (diff as u32).saturating_sub(1).min(512);
                    if gap_count > MAX_PENDING_GAPS as u32 {
                        // Huge burst drop (>64 consecutive packets): count excess lost immediately,
                        // keep only the newest MAX_PENDING_GAPS in the reorder grace buffer.
                        let direct_lost = gap_count - MAX_PENDING_GAPS as u32;
                        self.window_lost = self.window_lost.saturating_add(direct_lost);
                        let start = seq.wrapping_sub(MAX_PENDING_GAPS as u32);
                        for k in 0..MAX_PENDING_GAPS as u32 {
                            self.pending_gaps.push_back((start.wrapping_add(k), now));
                        }
                    } else {
                        for k in 1..=gap_count {
                            self.pending_gaps.push_back((high.wrapping_add(k), now));
                        }
                    }
                    while self.pending_gaps.len() > MAX_PENDING_GAPS {
                        self.pending_gaps.pop_front();
                        self.window_lost = self.window_lost.saturating_add(1);
                    }
                    self.highest_seq = Some(seq);
                    self.flush_matured_gaps(now);
                    true
                } else {
                    // Out-of-order delayed packet arrived: cancel its pending gap if still within grace!
                    if let Some(pos) = self.pending_gaps.iter().position(|&(s, _)| s == seq) {
                        self.pending_gaps.remove(pos);
                    }
                    false
                }
            }
        };

        // Only update inter-arrival queuing delay gradient on strictly advancing in-order packets!
        // Out-of-order late packets carry an older `tx_ts_us` that would clamp `tx_delta` to 0
        // and inject fake queuing-delay spikes into ABR.
        if is_in_order {
            if let (Some(prev_tx), Some(prev_rx)) = (self.last_tx_ts_us, self.last_rx_at) {
                if tx_ts_us >= prev_tx {
                    let rx_delta = now.saturating_duration_since(prev_rx).as_micros() as i64;
                    let tx_delta = (tx_ts_us - prev_tx) as i64;
                    // Exclude sparse inter-frame gaps (>150ms, e.g. static 8fps desktop) where
                    // OS scheduler wakeups create fake delay-gradient spikes.
                    if tx_delta <= 150_000 && rx_delta < 500_000 {
                        self.gradient_accum_us += rx_delta - tx_delta;
                        self.gradient_samples += 1;
                    }
                }
            }
            self.last_tx_ts_us = Some(tx_ts_us);
            self.last_rx_at = Some(now);
        }

        self.window_received = self.window_received.saturating_add(1);
        self.window_bytes = self.window_bytes.saturating_add(payload_len as u64);
    }

    pub fn build_report(&mut self, acked_frame_id: u32, request_pli: bool) -> FeedbackReport {
        let now = Instant::now();
        self.flush_matured_gaps(now);
        let elapsed = now.saturating_duration_since(self.window_started).as_secs_f64().max(0.05);
        let rx_bitrate_kbps = ((self.window_bytes as f64 * 8.0) / elapsed / 1000.0).round() as u32;
        let total = self.window_received.saturating_add(self.window_lost);
        let loss_permille = if self.window_lost > 0 && total > 0 {
            ((u64::from(self.window_lost) * 1000) / u64::from(total)).min(1000) as u16
        } else {
            0
        };
        // Require >= 3 inter-arrival samples per window so 1-2 sparse packets on static desktops
        // never manufacture a fake queuing-delay gradient.
        let delay_gradient_us = if self.gradient_samples >= 3 {
            (self.gradient_accum_us / i64::from(self.gradient_samples)).clamp(-250_000, 250_000) as i32
        } else {
            0
        };

        self.gradient_accum_us = 0;
        self.gradient_samples = 0;
        self.window_received = 0;
        self.window_lost = 0;
        self.window_bytes = 0;
        self.window_started = now;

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
}
