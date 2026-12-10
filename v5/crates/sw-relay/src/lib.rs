//! SilkWarp v5 Public-Internet Rendezvous, NAT Hole-Punching & Zero-Knowledge Relay Core.

use anyhow::Result;
use rand_core::{OsRng, RngCore};
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use sw_proto::relay::{
    hash_auth_secret, parse_relay_forward, DialStatus, RelayMessage,
};
use tokio::net::UdpSocket;

const HOST_TTL: Duration = Duration::from_secs(25);
const ROUTE_TTL: Duration = Duration::from_secs(90);
const MAX_HOSTS: usize = 10_000;
const MAX_ROUTES: usize = 50_000;

struct RegisteredHost {
    addr: SocketAddr,
    auth_hash: u64,
    last_seen: Instant,
}

struct ActiveRoute {
    host_addr: SocketAddr,
    client_addr: SocketAddr,
    last_active: Instant,
}

fn ipv4_octets(addr: SocketAddr) -> [u8; 4] {
    match addr.ip() {
        IpAddr::V4(v4) => v4.octets(),
        IpAddr::V6(v6) => v6.to_ipv4_mapped().unwrap_or(Ipv4Addr::UNSPECIFIED).octets(),
    }
}

/// Configures a high-throughput UDP socket with 8 MB kernel buffers.
pub fn bind_relay_socket(bind_addr: SocketAddr) -> Result<Arc<UdpSocket>> {
    let domain = match bind_addr {
        SocketAddr::V4(_) => Domain::IPV4,
        SocketAddr::V6(_) => Domain::IPV6,
    };
    let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    let _ = sock.set_reuse_address(true);
    let _ = sock.set_recv_buffer_size(8 * 1024 * 1024);
    let _ = sock.set_send_buffer_size(8 * 1024 * 1024);
    sock.bind(&bind_addr.into())?;
    sock.set_nonblocking(true)?;
    let std_sock: std::net::UdpSocket = sock.into();
    Ok(Arc::new(UdpSocket::from_std(std_sock)?))
}

/// Runs the SilkWarp v5 public UDP rendezvous + zero-knowledge relay loop forever.
pub async fn run_relay_loop(
    socket: Arc<UdpSocket>,
    required_secret: Option<String>,
) -> Result<()> {
    let required_auth_hash = required_secret
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(hash_auth_secret);

    let mut hosts: HashMap<u64, RegisteredHost> = HashMap::new();
    let mut routes: HashMap<u64, ActiveRoute> = HashMap::new();
    let mut rx_buf = vec![0u8; 65536];
    let mut tx_buf = Vec::with_capacity(256);

    let mut gc_interval = tokio::time::interval(Duration::from_secs(15));
    gc_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Consume the immediate first tick so GC starts 15s after launch.
    gc_interval.tick().await;
    let mut relayed_pkts: u64 = 0;
    let mut relayed_bytes: u64 = 0;

    loop {
        let (n, src) = tokio::select! {
            biased;
            res = socket.recv_from(&mut rx_buf) => match res {
                Ok(pair) => pair,
                Err(_) => continue,
            },
            _ = gc_interval.tick() => {
                let now = Instant::now();
                hosts.retain(|_, h| now.duration_since(h.last_seen) <= HOST_TTL);
                routes.retain(|_, r| now.duration_since(r.last_active) <= ROUTE_TTL);
                tracing::info!(
                    hosts_online = hosts.len(),
                    active_routes = routes.len(),
                    relayed_pkts,
                    relayed_mb = format_args!("{:.2}", relayed_bytes as f64 / (1024.0 * 1024.0)),
                    "sw-relay health summary"
                );
                continue;
            }
        };
        let pkt = &rx_buf[..n];

        // Hot path: zero-allocation encrypted packet forwarding with NAT port-rebinding resilience!
        if let Some((route_token, _)) = parse_relay_forward(pkt) {
            if let Some(route) = routes.get_mut(&route_token) {
                route.last_active = Instant::now();
                let dst = if src == route.host_addr {
                    Some(route.client_addr)
                } else if src == route.client_addr {
                    Some(route.host_addr)
                } else if route.client_addr.ip() != route.host_addr.ip()
                    && src.ip() == route.client_addr.ip()
                {
                    // Seamless NAT port rebinding (Wi-Fi / cellular NAT refresh): migrate client port in 0ms!
                    route.client_addr = src;
                    Some(route.host_addr)
                } else if route.client_addr.ip() != route.host_addr.ip()
                    && src.ip() == route.host_addr.ip()
                {
                    route.host_addr = src;
                    Some(route.client_addr)
                } else {
                    None
                };
                if let Some(target) = dst {
                    // Non-blocking fast path avoids async poll overhead on >99.9% of forwarded datagrams.
                    if let Err(err) = socket.try_send_to(pkt, target) {
                        if err.kind() == std::io::ErrorKind::WouldBlock {
                            let _ = socket.send_to(pkt, target).await;
                        }
                    }
                    relayed_pkts += 1;
                    relayed_bytes += n as u64;
                }
            }
            continue;
        }

        let Ok(msg) = RelayMessage::decode(pkt) else {
            continue;
        };

        match msg {
            RelayMessage::HostRegister {
                host_id_hash,
                auth_hash,
                ..
            } => {
                if let Some(req) = required_auth_hash {
                    if auth_hash != req {
                        continue;
                    }
                }
                if hosts.len() >= MAX_HOSTS && !hosts.contains_key(&host_id_hash) {
                    let now = Instant::now();
                    hosts.retain(|_, h| now.duration_since(h.last_seen) <= HOST_TTL);
                    if hosts.len() >= MAX_HOSTS {
                        continue;
                    }
                }
                hosts.insert(
                    host_id_hash,
                    RegisteredHost {
                        addr: src,
                        auth_hash,
                        last_seen: Instant::now(),
                    },
                );
                tx_buf.clear();
                RelayMessage::HostRegisterAck {
                    observed_ip: ipv4_octets(src),
                    observed_port: src.port(),
                }
                .encode(&mut tx_buf);
                let _ = socket.send_to(&tx_buf, src).await;
            }
            RelayMessage::ClientDial {
                host_id_hash,
                auth_hash,
                ..
            } => {
                if let Some(req) = required_auth_hash {
                    if auth_hash != req {
                        tx_buf.clear();
                        RelayMessage::DialResponse {
                            status: DialStatus::Unauthorized,
                            route_token: 0,
                            peer_ip: [0; 4],
                            peer_port: 0,
                        }
                        .encode(&mut tx_buf);
                        let _ = socket.send_to(&tx_buf, src).await;
                        continue;
                    }
                }

                let now = Instant::now();
                let Some(host) = hosts.get(&host_id_hash) else {
                    tracing::debug!(host_hash = format_args!("{host_id_hash:016x}"), "ClientDial -> HostOffline");
                    tx_buf.clear();
                    RelayMessage::DialResponse {
                        status: DialStatus::HostOffline,
                        route_token: 0,
                        peer_ip: [0; 4],
                        peer_port: 0,
                    }
                    .encode(&mut tx_buf);
                    let _ = socket.send_to(&tx_buf, src).await;
                    continue;
                };

                if now.duration_since(host.last_seen) > HOST_TTL {
                    tx_buf.clear();
                    RelayMessage::DialResponse {
                        status: DialStatus::HostOffline,
                        route_token: 0,
                        peer_ip: [0; 4],
                        peer_port: 0,
                    }
                    .encode(&mut tx_buf);
                    let _ = socket.send_to(&tx_buf, src).await;
                    continue;
                }

                if host.auth_hash != auth_hash {
                    tx_buf.clear();
                    RelayMessage::DialResponse {
                        status: DialStatus::Unauthorized,
                        route_token: 0,
                        peer_ip: [0; 4],
                        peer_port: 0,
                    }
                    .encode(&mut tx_buf);
                    let _ = socket.send_to(&tx_buf, src).await;
                    continue;
                }

                let host_addr = host.addr;
                if routes.len() >= MAX_ROUTES {
                    routes.retain(|_, r| now.duration_since(r.last_active) <= ROUTE_TTL);
                    if routes.len() >= MAX_ROUTES {
                        continue;
                    }
                }
                let mut route_token = OsRng.next_u64();
                if route_token == 0 {
                    route_token = 1;
                }
                routes.insert(
                    route_token,
                    ActiveRoute {
                        host_addr,
                        client_addr: src,
                        last_active: now,
                    },
                );
                tracing::info!(
                    host_hash = format_args!("{host_id_hash:016x}"),
                    route_token = format_args!("{route_token:016x}"),
                    "Allocated public P2P/relay route"
                );

                // 1. Notify Host with Client's public endpoint + route_token so it begins simultaneous NAT hole-punching!
                tx_buf.clear();
                RelayMessage::HostPunchNotify {
                    route_token,
                    peer_ip: ipv4_octets(src),
                    peer_port: src.port(),
                }
                .encode(&mut tx_buf);
                let _ = socket.send_to(&tx_buf, host_addr).await;

                // 2. Reply to Client with Host's public endpoint + route_token for simultaneous P2P punch + instant relay!
                tx_buf.clear();
                RelayMessage::DialResponse {
                    status: DialStatus::Ok,
                    route_token,
                    peer_ip: ipv4_octets(host_addr),
                    peer_port: host_addr.port(),
                }
                .encode(&mut tx_buf);
                let _ = socket.send_to(&tx_buf, src).await;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sw_proto::{PacketKind, VideoCodec};
    use sw_transport::{accept_client_with_relay, connect_client_smart, HostRelayConfig, RouteMode};

    #[tokio::test]
    async fn relay_supports_both_p2p_hole_punch_and_forced_zero_knowledge_relay() {
        let relay_sock = bind_relay_socket("127.0.0.1:0".parse().unwrap()).unwrap();
        let relay_addr = relay_sock.local_addr().unwrap();
        let relay_task = tokio::spawn(run_relay_loop(relay_sock, Some("team-secret-123".into())));

        // 1. Test forced zero-knowledge encrypted relay (simulating strict symmetric NAT / 4G/5G!)
        let host_sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let relay_cfg = HostRelayConfig {
            relay_addrs: vec![relay_addr],
            relay_hostnames: vec![],
            host_id: "device-alpha".into(),
            secret: "team-secret-123".into(),
        };
        let host_task = tokio::spawn({
            let hs = host_sock.clone();
            let cfg = relay_cfg.clone();
            async move {
                let sess = accept_client_with_relay(hs, Some(&cfg), VideoCodec::Hevc, 1920, 1080, 60, 15_000)
                    .await
                    .unwrap();
                assert_eq!(sess.route_mode(), RouteMode::PublicRelay);
                sess.send_packet(PacketKind::Ping, 0, b"hello-via-relay").await.unwrap();
            }
        });

        tokio::time::sleep(Duration::from_millis(80)).await;
        let client_sess = connect_client_smart(
            &[],
            &[relay_addr],
            "device-alpha",
            "team-secret-123",
            true, // Force zero-knowledge encrypted relay mode!
            VideoCodec::Hevc,
            1920,
            1080,
            60,
            15_000,
            Duration::from_secs(3),
        )
        .await
        .unwrap();
        assert_eq!(client_sess.route_mode(), RouteMode::PublicRelay);
        let mut rx = vec![0u8; 2048];
        let (hdr, body) = client_sess.recv_packet(&mut rx).await.unwrap();
        assert_eq!(hdr.kind, PacketKind::Ping);
        assert_eq!(body, b"hello-via-relay");
        host_task.await.unwrap();

        // 2. Test simultaneous NAT hole-punching upgrade to Direct P2P!
        let host_sock2 = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let relay_cfg2 = HostRelayConfig {
            relay_addrs: vec![relay_addr],
            relay_hostnames: vec![],
            host_id: "device-beta".into(),
            secret: "team-secret-123".into(),
        };
        let host_task2 = tokio::spawn({
            let hs = host_sock2.clone();
            let cfg = relay_cfg2.clone();
            async move {
                let sess = accept_client_with_relay(hs, Some(&cfg), VideoCodec::Hevc, 1920, 1080, 60, 15_000)
                    .await
                    .unwrap();
                sess.send_packet(PacketKind::Ping, 0, b"hello-via-p2p").await.unwrap();
            }
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        let client_sess2 = connect_client_smart(
            &[],
            &[relay_addr],
            "device-beta",
            "team-secret-123",
            false, // Allow P2P hole-punch!
            VideoCodec::Hevc,
            1920,
            1080,
            60,
            15_000,
            Duration::from_secs(3),
        )
        .await
        .unwrap();
        assert_eq!(client_sess2.route_mode(), RouteMode::PublicP2P);
        let (hdr2, body2) = client_sess2.recv_packet(&mut rx).await.unwrap();
        assert_eq!(hdr2.kind, PacketKind::Ping);
        assert_eq!(body2, b"hello-via-p2p");
        host_task2.await.unwrap();

        relay_task.abort();
    }
}
