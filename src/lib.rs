//! Embeddable asynchronous TFTP server, and the library behind the `tftp-rs`
//! dashboard.
//!
//! The server implements TFTP from scratch on
//! [tokio](https://docs.rs/tokio): RFC 1350, the option extension
//! (RFC 2347), and the blksize (RFC 2348), timeout and tsize (RFC 2349) and
//! windowsize (RFC 7440) options. It serves downloads (RRQ) and uploads
//! (WRQ), in octet and netascii mode. RFC 1350's obsolete mail mode is
//! accepted and handled as octet. Files come from one directory and its
//! subdirectories, or from any source you plug in.
//!
//! The server itself lives in [`server`]:
//!
//! - [`run`](server::run) serves on one local address, and
//!   [`run_on_interface`](server::run_on_interface) also pins every socket to
//!   one network interface.
//! - [`ServerConfig`](server::ServerConfig) holds the settings: timeouts,
//!   block and window sizes, read and write access, overwrite protection, and
//!   limits on concurrent transfers and upload size.
//! - [`ServerEvent`](server::ServerEvent) reports log lines and transfer
//!   progress, for callers that want to show them.
//! - [`run_with_handler`](server::run_with_handler) and
//!   [`run_on_interface_with_handler`](server::run_on_interface_with_handler)
//!   serve from a [`Handler`](handler::Handler) of your own.
//! - [`run_with_socket`](server::run_with_socket) serves on a UDP socket you
//!   bound yourself: for socket activation, or to bind port 69 and then drop
//!   privileges.
//!
//! [`handler`] defines where the bytes come from:
//! [`Handler`](handler::Handler) to serve from a database, an object store or
//! content generated per request, and [`FsHandler`](handler::FsHandler) for
//! the directory [`run`](server::run) serves.
//!
//! # Quick start
//!
//! ```no_run
//! use std::net::SocketAddr;
//!
//! use tftp_rs::server::{run, ServerConfig, ServerEvent};
//! use tokio::sync::{mpsc, watch};
//!
//! #[tokio::main]
//! async fn main() -> anyhow::Result<()> {
//!     let bind: SocketAddr = "192.0.2.1:69".parse()?;
//!     let (events, mut event_rx) = mpsc::unbounded_channel();
//!     // Send `true` to stop the server. Dropping the sender stops it too,
//!     // so keep it alive for as long as the server should run.
//!     let (_shutdown_tx, shutdown_rx) = watch::channel(false);
//!
//!     // Print what the server logs. Leave this out, and drop `event_rx`,
//!     // if you do not need it: the server runs the same either way.
//!     tokio::spawn(async move {
//!         while let Some(event) = event_rx.recv().await {
//!             if let ServerEvent::Log(line) = event {
//!                 println!("{line}");
//!             }
//!         }
//!     });
//!
//!     let config = ServerConfig {
//!         max_window_size: 8,
//!         ..ServerConfig::default()
//!     };
//!     run(bind, "/srv/tftp".into(), events, shutdown_rx, config).await
//! }
//! ```
//!
//! # Examples
//!
//! The repository has runnable examples in
//! [`examples/`](https://github.com/mhajder/tftp-rs/tree/main/examples):
//!
//! - `serve_dir`: the smallest embedded server, serving one directory
//! - `generated`: a [`Handler`](handler::Handler) that builds files for each
//!   request, such as a per-client iPXE boot script
//! - `in_memory`: a handler that keeps files and uploads in memory
//! - `pre_bound_socket`: serving on a socket from systemd socket activation,
//!   or one bound before dropping privileges
//! - `progress`: following transfers through
//!   [`ServerEvent`](server::ServerEvent)s, then shutting down cleanly
//! - `hardened`: a locked-down, read-only setup with every check done first
//!
//! ```sh
//! cargo run --example generated -- 127.0.0.1:6969
//! ```
//!
//! # Feature flags
//!
//! - `tui` (default): builds the `tftp-rs` binary, with its terminal
//!   dashboard and HTTP file server. The library does not use it, so
//!   embedders can turn it off and skip those dependencies:
//!
//!   ```sh
//!   cargo add tftp-rs --no-default-features
//!   ```
//!
//! # Platform support
//!
//! Linux, macOS and Windows. Binding to a named interface
//! ([`run_on_interface`](server::run_on_interface),
//! [`validate_interface`](server::validate_interface), and the `interface`
//! argument of [`probe_bind`](server::probe_bind) and
//! [`bind_tcp_listener`](server::bind_tcp_listener)) works on Linux and macOS
//! only, and returns an error elsewhere rather than binding to every
//! interface.
//!
//! On Linux the default TFTP port, 69, is privileged: serving it needs root
//! or `CAP_NET_BIND_SERVICE`. Other Unix systems may need root as well;
//! macOS and Windows let any user bind it.
//!
//! # Security
//!
//! TFTP has no authentication and no encryption. Anyone who can reach the
//! port can download every file in the served directory and, unless
//! [`enable_write`](server::ServerConfig::enable_write) is off, upload files.
//! Limit who can reach it with the bind address, the interface and a
//! firewall.
//!
//! What the server does enforce: the limits in
//! [`ServerConfig`](server::ServerConfig) bound what clients can make it hold
//! open or write. Upload size is unlimited by default: set
//! [`max_upload_bytes`](server::ServerConfig::max_upload_bytes) to cap it.
//!
//! When serving a directory ([`FsHandler`](handler::FsHandler), and so
//! [`run`](server::run) and [`run_on_interface`](server::run_on_interface)),
//! every requested path also stays inside it
//! ([`sanitize_path`](server::sanitize_path)), and an upload is written under
//! a staging name ([`is_upload_staging_name`](server::is_upload_staging_name))
//! and appears under its own name only once it is complete. A
//! [`Handler`](handler::Handler) of your own receives filenames exactly as
//! clients sent them, and decides for itself what they may refer to.

#![warn(missing_docs)]

pub mod handler;
pub mod server;

mod tftp_protocol;
