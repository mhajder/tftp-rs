//! The smallest useful embedded server: serve one directory.
//!
//! ```sh
//! cargo run --example serve_dir -- 127.0.0.1:6969 /srv/tftp
//! ```
//!
//! Both arguments are optional and default to `127.0.0.1:6969` and the
//! current directory. Port 69 is the standard one, but binding it needs root
//! on Linux. Stop the server with Ctrl+C.

use std::net::SocketAddr;
use std::path::PathBuf;

use tftp_rs::server::{ServerConfig, ServerEvent, run, single_line};
use tokio::sync::{mpsc, watch};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let bind: SocketAddr = args.next().as_deref().unwrap_or("127.0.0.1:6969").parse()?;
    let dir = PathBuf::from(args.next().unwrap_or_else(|| ".".into()));

    let (events, mut event_rx) = mpsc::unbounded_channel();
    // Sending `true` stops the server. Keep the sender alive for as long as
    // it should run: dropping it stops the server too.
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);

    tokio::spawn(async move {
        while let Some(event) = event_rx.recv().await {
            match event {
                ServerEvent::Log(line) => println!("{line}"),
                ServerEvent::TransferComplete(id) => println!("transfer #{id} complete"),
                ServerEvent::TransferFailed { id, error } => {
                    // The error can quote an ERROR packet the client sent,
                    // so escape it before it reaches a terminal.
                    println!("transfer #{id} failed: {}", single_line(&error));
                }
                _ => {}
            }
        }
    });

    let config = ServerConfig {
        // Reject uploads that would replace a file already being served.
        allow_overwrite: false,
        ..ServerConfig::default()
    };
    run(bind, dir, events, shutdown_rx, config).await
}
