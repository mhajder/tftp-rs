//! A locked-down, read-only server, set up the way a production deployment
//! would want it, with every check done before it starts serving.
//!
//! ```sh
//! cargo run --example hardened -- 192.0.2.1:69 /srv/tftp eth0
//! ```
//!
//! The address and directory default to `127.0.0.1:6969` and the current
//! directory. The interface is optional, and Linux and macOS only.
//!
//! What it does differently from the defaults:
//!
//! - refuses a wildcard address, so replies always leave from the address
//!   clients contacted
//! - optionally pins every socket to one network interface
//! - serves downloads only: uploads are refused before anything is written
//! - caps how long and how many transfers an unanswered client can hold
//! - keeps blocks within one 1500-byte Ethernet frame
//! - reports a bad address, interface or setting before it starts, rather
//!   than as a log line once it is running

use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::Context;
use tftp_rs::server::{
    ServerConfig, ServerEvent, probe_bind, run, run_on_interface, validate_bind_addr,
    validate_interface,
};
use tokio::sync::{mpsc, watch};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let bind: SocketAddr = args.next().as_deref().unwrap_or("127.0.0.1:6969").parse()?;
    let dir = PathBuf::from(args.next().unwrap_or_else(|| ".".into()));
    let interface = args.next();

    let config = ServerConfig {
        enable_write: false,
        // Fewer slots, each held for less time, than the defaults: an
        // unanswered request holds its slot for max_retries + 1 timeouts.
        max_concurrent_transfers: 64,
        max_retries: 5,
        max_timeout_secs: 5,
        // 1500-byte MTU, less the IP, UDP and TFTP headers. An IPv6 header
        // is 20 bytes longer than an IPv4 one.
        max_block_size: if bind.is_ipv4() { 1468 } else { 1448 },
        ..ServerConfig::default()
    };

    // Every check that can fail does so here, with a clear message, before
    // anything is served.
    config.validate()?;
    validate_bind_addr(bind)?;
    if let Some(interface) = interface.as_deref() {
        validate_interface(interface)?;
    }
    probe_bind(bind, interface.as_deref())?;
    let dir =
        std::fs::canonicalize(&dir).with_context(|| format!("cannot serve {}", dir.display()))?;
    if !dir.is_dir() {
        anyhow::bail!("{} is not a directory", dir.display());
    }

    let (events, mut event_rx) = mpsc::unbounded_channel();
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    tokio::spawn(async move {
        while let Some(event) = event_rx.recv().await {
            if let ServerEvent::Log(line) = event {
                println!("{line}");
            }
        }
    });

    match interface {
        Some(interface) => {
            run_on_interface(bind, &interface, dir, events, shutdown_rx, config).await
        }
        None => run(bind, dir, events, shutdown_rx, config).await,
    }
}
