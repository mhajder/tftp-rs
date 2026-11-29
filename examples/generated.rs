//! Files that exist nowhere on disk: built for each request by a handler.
//!
//! The server answers two names. `boot.ipxe` is an iPXE boot script written
//! for the client that asks, the kind of per-machine configuration a PXE
//! setup needs. `hello.txt` is a greeting. Anything else is "file not
//! found", and uploads are refused.
//!
//! ```sh
//! cargo run --example generated -- 127.0.0.1:6969
//! # then, from another terminal:
//! tftp 127.0.0.1 6969 -c get boot.ipxe
//! ```
//!
//! The address is optional and defaults to `127.0.0.1:6969`. Stop the server
//! with Ctrl+C.

use std::io::Cursor;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::task::{Context, Poll};

use anyhow::anyhow;
use tftp_rs::handler::{Handler, HandlerError, ReadRequest, Upload, WriteRequest};
use tftp_rs::server::{ServerConfig, ServerEvent, run_with_handler};
use tokio::io::AsyncWrite;
use tokio::sync::{mpsc, watch};

/// Builds every file from the request: who asked, and for what.
struct Generated;

impl Handler for Generated {
    type Reader = Cursor<Vec<u8>>;
    type Writer = NoUploads;

    async fn read(
        &self,
        request: ReadRequest<'_>,
    ) -> Result<(Self::Reader, Option<u64>), HandlerError> {
        // The name arrives exactly as the client sent it. Matching it against
        // a fixed set of names, rather than using it as a path, is all the
        // validation a handler like this needs.
        let contents = match request.filename {
            "boot.ipxe" => boot_script(request.peer),
            "hello.txt" => format!("Hello, {}!\n", request.peer.ip()),
            other => {
                return Err(HandlerError::not_found(anyhow!(
                    "nothing is generated for {other:?}"
                )));
            }
        };
        let contents = contents.into_bytes();
        // Knowing the size up front lets the server answer the tsize option.
        let size = contents.len() as u64;
        Ok((Cursor::new(contents), Some(size)))
    }

    async fn write(&self, request: WriteRequest<'_>) -> Result<Self::Writer, HandlerError> {
        Err(HandlerError::access_violation(anyhow!(
            "uploads are not accepted: {:?}",
            request.filename
        )))
    }
}

/// An iPXE script for one client, named after its address.
fn boot_script(peer: SocketAddr) -> String {
    // An IPv4 client of a dual-stack listener arrives as `::ffff:a.b.c.d`;
    // unmapped, it gets the same name as over IPv4.
    let ip = peer.ip().to_canonical();
    // A host name may hold letters, digits and inner hyphens only, so every
    // part of the address is written out, IPv6 `::` included.
    let parts: Vec<String> = match ip {
        IpAddr::V4(ip) => ip.octets().iter().map(u8::to_string).collect(),
        IpAddr::V6(ip) => ip.segments().iter().map(|s| format!("{s:x}")).collect(),
    };
    let host = format!("pc-{}", parts.join("-"));
    format!(
        "#!ipxe\n\
         echo Booting {host} ({ip})\n\
         set hostname {host}\n\
         chain http://boot.example/images/${{hostname}}.ipxe || shell\n",
    )
}

/// The writer of a handler that never accepts an upload. An enum with no
/// variants has no values, so the compiler knows none is ever created.
enum NoUploads {}

impl AsyncWrite for NoUploads {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match *self {}
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match *self {}
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match *self {}
    }
}

impl Upload for NoUploads {
    async fn commit(self) -> Result<(), HandlerError> {
        match self {}
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let bind: SocketAddr = std::env::args()
        .nth(1)
        .as_deref()
        .unwrap_or("127.0.0.1:6969")
        .parse()?;

    let (events, mut event_rx) = mpsc::unbounded_channel();
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    tokio::spawn(async move {
        while let Some(event) = event_rx.recv().await {
            if let ServerEvent::Log(line) = event {
                println!("{line}");
            }
        }
    });

    let config = ServerConfig {
        // Turned away before the handler is even asked.
        enable_write: false,
        ..ServerConfig::default()
    };
    run_with_handler(bind, Generated, events, shutdown_rx, config).await
}
