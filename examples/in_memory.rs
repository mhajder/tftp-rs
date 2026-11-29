//! A handler that keeps every file in memory, uploads included.
//!
//! Downloads come from a map of names to contents, and an upload lands in
//! that map once it is complete, so it can be downloaded straight after.
//! Nothing touches the disk, and everything is gone when the server stops.
//!
//! ```sh
//! cargo run --example in_memory -- 127.0.0.1:6969
//! # then, from another terminal:
//! curl tftp://127.0.0.1:6969/readme.txt
//! curl -T notes.txt tftp://127.0.0.1:6969/notes.txt
//! curl tftp://127.0.0.1:6969/notes.txt
//! ```
//!
//! The address is optional and defaults to `127.0.0.1:6969`. Stop the server
//! with Ctrl+C.

use std::collections::HashMap;
use std::io::Cursor;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use anyhow::anyhow;
use tftp_rs::handler::{Handler, HandlerError, ReadRequest, Upload, WriteRequest};
use tftp_rs::server::{ServerConfig, ServerEvent, run_with_handler};
use tokio::io::AsyncWrite;
use tokio::sync::{mpsc, watch};

/// The most all stored files together may take up.
const MAX_TOTAL_BYTES: usize = 256 * 1024 * 1024;

/// The files, shared by every transfer.
#[derive(Clone, Default)]
struct Memory {
    files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
}

impl Handler for Memory {
    type Reader = Cursor<Vec<u8>>;
    type Writer = MemoryUpload;

    async fn read(
        &self,
        request: ReadRequest<'_>,
    ) -> Result<(Self::Reader, Option<u64>), HandlerError> {
        let files = self.files.lock().unwrap();
        let contents = files
            .get(request.filename)
            .cloned()
            .ok_or_else(|| HandlerError::not_found(anyhow!("no file {:?}", request.filename)))?;
        let size = contents.len() as u64;
        Ok((Cursor::new(contents), Some(size)))
    }

    async fn write(&self, request: WriteRequest<'_>) -> Result<Self::Writer, HandlerError> {
        // Refusing here, before the first acknowledgment, tells the client
        // straight away. The same check runs again at commit, because the
        // name can be taken while the upload is under way.
        if !request.allow_overwrite && self.files.lock().unwrap().contains_key(request.filename) {
            return Err(HandlerError::already_exists(anyhow!(
                "{:?} exists",
                request.filename
            )));
        }
        Ok(MemoryUpload {
            store: self.clone(),
            name: request.filename.to_owned(),
            allow_overwrite: request.allow_overwrite,
            // The declared size is only the client's word: reserve no more
            // than a little of it before any data has arrived.
            data: Vec::with_capacity(request.size.unwrap_or(0).min(64 * 1024) as usize),
        })
    }
}

/// One upload in progress. Its data is visible to downloads only after
/// [`Upload::commit`], so a failed or abandoned upload leaves nothing behind.
struct MemoryUpload {
    store: Memory,
    name: String,
    allow_overwrite: bool,
    data: Vec<u8>,
}

impl AsyncWrite for MemoryUpload {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.get_mut().data.extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

impl Upload for MemoryUpload {
    async fn commit(self) -> Result<(), HandlerError> {
        let mut files = self.store.files.lock().unwrap();
        if !self.allow_overwrite && files.contains_key(&self.name) {
            return Err(HandlerError::already_exists(anyhow!(
                "{:?} appeared during the upload",
                self.name
            )));
        }
        // The per-upload cap alone leaves room for any number of uploads.
        let held: usize = files
            .iter()
            .filter(|(name, _)| **name != self.name)
            .map(|(_, data)| data.len())
            .sum();
        if held + self.data.len() > MAX_TOTAL_BYTES {
            return Err(HandlerError::disk_full(anyhow!(
                "no room for {:?}: {held} of {MAX_TOTAL_BYTES} bytes in use",
                self.name
            )));
        }
        println!("stored {:?} ({} bytes)", self.name, self.data.len());
        files.insert(self.name, self.data);
        Ok(())
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let bind: SocketAddr = std::env::args()
        .nth(1)
        .as_deref()
        .unwrap_or("127.0.0.1:6969")
        .parse()?;

    let memory = Memory::default();
    memory.files.lock().unwrap().insert(
        "readme.txt".into(),
        b"Served from memory. Upload a file and download it back.\n".to_vec(),
    );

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
        allow_overwrite: false,
        // Every upload is held in memory, so cap it. Commit caps the total.
        max_upload_bytes: 16 * 1024 * 1024,
        ..ServerConfig::default()
    };
    run_with_handler(bind, memory, events, shutdown_rx, config).await
}
