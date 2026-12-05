//! SilkWarp v5 Public-Internet Rendezvous & Zero-Knowledge Relay Daemon (`sw-relay`).

use anyhow::Result;
use clap::Parser;
use std::net::SocketAddr;
use sw_proto::relay::DEFAULT_RELAY_PORT;
use sw_relay::{bind_relay_socket, run_relay_loop};

#[derive(Parser, Debug)]
#[command(name = "sw-relay", about = "SilkWarp v5 Public-Internet Rendezvous, NAT Hole-Punching & Zero-Knowledge Relay")]
struct Args {
    /// UDP bind address (default 0.0.0.0:19851)
    #[arg(long, default_value_t = format!("0.0.0.0:{DEFAULT_RELAY_PORT}"))]
    bind: String,

    /// Optional shared cluster secret (or set SILKWARP_NETWORK_SECRET env var) to restrict relay access
    #[arg(long)]
    secret: Option<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let args = Args::parse();
    let secret = args
        .secret
        .or_else(|| std::env::var("SILKWARP_NETWORK_SECRET").ok());
    let bind_addr: SocketAddr = args.bind.parse()?;
    let sock = bind_relay_socket(bind_addr)?;
    tracing::info!(
        bind = %bind_addr,
        auth_restricted = secret.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false),
        "SilkWarp v5 public UDP rendezvous & zero-knowledge relay listening"
    );
    run_relay_loop(sock, secret).await
}
