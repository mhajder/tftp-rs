//! Serve on a socket bound before the server starts: systemd socket
//! activation, or binding port 69 and then dropping privileges.
//!
//! Started by systemd with socket activation, the example takes the socket
//! systemd passes in, so it never needs the privilege to bind port 69
//! itself. Otherwise it binds the address given on the command line.
//!
//! ```sh
//! cargo run --example pre_bound_socket -- 127.0.0.1:6969 /srv/tftp
//! ```
//!
//! Both arguments are optional and default to `127.0.0.1:6969` and the
//! current directory. With systemd, two units do it, `tftp.socket`:
//!
//! ```ini
//! [Socket]
//! ListenDatagram=69
//!
//! [Install]
//! WantedBy=sockets.target
//! ```
//!
//! and `tftp.service`, which runs as an unprivileged user:
//!
//! ```ini
//! [Service]
//! ExecStart=/usr/local/bin/pre_bound_socket 0.0.0.0:69 /srv/tftp
//! User=tftp
//! ```
//!
//! The same handover covers dropping privileges by hand: bind the socket
//! while privileged, give the privileges up, then pass the socket to
//! `run_with_socket`. Each transfer gets a socket of its own on an
//! unprivileged ephemeral port, so nothing needs them back.

use std::net::UdpSocket;
use std::path::PathBuf;

use tftp_rs::handler::FsHandler;
use tftp_rs::server::{ServerConfig, ServerEvent, run_with_socket};
use tokio::sync::{mpsc, watch};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let bind = args.next().unwrap_or_else(|| "127.0.0.1:6969".into());
    let dir = PathBuf::from(args.next().unwrap_or_else(|| ".".into()));

    let socket = match activated_socket() {
        Some(socket) => {
            println!("using the socket systemd passed in");
            socket
        }
        None => UdpSocket::bind(&bind)?,
    };

    let (events, mut event_rx) = mpsc::unbounded_channel();
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    tokio::spawn(async move {
        while let Some(event) = event_rx.recv().await {
            if let ServerEvent::Log(line) = event {
                println!("{line}");
            }
        }
    });

    run_with_socket(
        socket,
        FsHandler::new(dir),
        events,
        shutdown_rx,
        ServerConfig::default(),
    )
    .await
}

/// The socket systemd passed in, if it started this process with socket
/// activation: the first one is file descriptor 3, `LISTEN_FDS` says how
/// many there are, and `LISTEN_PID` names the process they are meant for.
#[cfg(unix)]
fn activated_socket() -> Option<UdpSocket> {
    use std::os::fd::FromRawFd;

    let for_us = std::env::var("LISTEN_PID").ok()?.parse::<u32>().ok()? == std::process::id();
    let count = std::env::var("LISTEN_FDS").ok()?.parse::<u32>().ok()?;
    if !for_us || count == 0 {
        return None;
    }
    // SAFETY: under socket activation, systemd hands this process its
    // sockets as file descriptors from 3 up, and nothing else owns them.
    // run_with_socket checks that it really is a bound UDP socket.
    Some(unsafe { UdpSocket::from_raw_fd(3) })
}

#[cfg(not(unix))]
fn activated_socket() -> Option<UdpSocket> {
    None
}
