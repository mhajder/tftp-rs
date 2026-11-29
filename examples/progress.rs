//! Follow transfers through the server's events, and shut down cleanly.
//!
//! Prints a line when a transfer starts, its progress as a percentage when
//! its size is known (or a byte count when it is not), and how it ended.
//! Given a number of seconds, the server then stops by itself: the shutdown
//! signal ends the listener, and transfers already running finish.
//!
//! ```sh
//! cargo run --example progress -- 127.0.0.1:6969 /srv/tftp 60
//! ```
//!
//! All three arguments are optional: the address defaults to
//! `127.0.0.1:6969`, the directory to the current one, and without a number
//! of seconds the server runs until Ctrl+C.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use tftp_rs::server::{ServerConfig, ServerEvent, TransferKind, run, single_line};
use tokio::sync::{mpsc, watch};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let bind: SocketAddr = args.next().as_deref().unwrap_or("127.0.0.1:6969").parse()?;
    let dir = PathBuf::from(args.next().unwrap_or_else(|| ".".into()));
    let stop_after = args.next().map(|s| s.parse::<u64>()).transpose()?;

    let (events, mut event_rx) = mpsc::unbounded_channel();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let printer = tokio::spawn(async move {
        // Name, and last whole percentage printed, for each running transfer.
        let mut running: HashMap<u64, (String, Option<u64>)> = HashMap::new();
        while let Some(event) = event_rx.recv().await {
            match event {
                ServerEvent::TransferStarted(info) => {
                    let verb = match info.kind {
                        TransferKind::Download => "download",
                        TransferKind::Upload => "upload",
                    };
                    // The name is what the client sent, so escape it before
                    // it reaches a terminal.
                    let name = single_line(&info.filename);
                    let size = if info.size_known {
                        format!("{} bytes", info.total_bytes)
                    } else {
                        "size unknown".to_string()
                    };
                    println!(
                        "#{} {verb} of {name} from {} started ({size})",
                        info.id, info.peer
                    );
                    running.insert(info.id, (name, None));
                }
                ServerEvent::TransferProgress {
                    id,
                    transferred,
                    total_bytes,
                } => {
                    let Some((name, last)) = running.get_mut(&id) else {
                        continue;
                    };
                    // Without a known size the server reports the bytes so
                    // far as the total, so there is no percentage to give.
                    if total_bytes > transferred {
                        let percent = transferred * 100 / total_bytes;
                        // Every ten percent is plenty for a log.
                        if last.is_none_or(|last| percent / 10 > last / 10) {
                            println!("#{id} {name}: {percent}%");
                            *last = Some(percent);
                        }
                    }
                }
                ServerEvent::TransferComplete(id) => {
                    if let Some((name, _)) = running.remove(&id) {
                        println!("#{id} {name}: done");
                    }
                }
                ServerEvent::TransferFailed { id, error } => {
                    // The error can quote an ERROR packet the client sent,
                    // so it is escaped like the name.
                    let error = single_line(&error);
                    // A request that failed before its transfer started,
                    // such as one for a missing file, was never announced.
                    match running.remove(&id) {
                        Some((name, _)) => println!("#{id} {name}: failed: {error}"),
                        None => println!("#{id} failed: {error}"),
                    }
                }
                ServerEvent::Log(_) => {}
            }
        }
    });

    println!("serving {} on {bind}", dir.display());
    let mut server = tokio::spawn(run(bind, dir, events, shutdown_rx, ServerConfig::default()));

    // The sender stays here, alive for as long as main runs: dropping it
    // would stop the server as well.
    if let Some(seconds) = stop_after {
        tokio::select! {
            // A server that fails early, say because the port is taken,
            // reports it now rather than after the wait.
            result = &mut server => {
                result??;
            }
            _ = tokio::time::sleep(Duration::from_secs(seconds)) => {
                println!("stopping after {seconds}s");
                // Only `true` stops the server. The send fails only if the
                // server has already stopped, and `server.await` then says why.
                let _ = shutdown_tx.send(true);
                server.await??;
            }
        }
    } else {
        server.await??;
    }
    // Once the last transfer ends, every sender of events is gone, so the
    // printer finishes too.
    printer.await?;
    println!("stopped");
    Ok(())
}
