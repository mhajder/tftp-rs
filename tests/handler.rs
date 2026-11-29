//! Serving from a custom [`Handler`] instead of a directory.

use std::collections::HashMap;
use std::io::Cursor;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use tftp_rs::handler::{
    ErrorKind, FsHandler, Handler, HandlerError, ReadRequest, Upload, WriteRequest,
};
use tftp_rs::server::{ServerConfig, ServerEvent, run_with_handler};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

mod common;

use common::{
    ack, block, data, next_event, oack_options, opcode, recv, rrq, rrq_with_options,
    wait_until_listening, wrq,
};

/// Files kept in memory.
#[derive(Clone, Default)]
struct Memory {
    files: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    /// Answer downloads without a size.
    hide_size: bool,
    /// Fail every commit as if the name had been taken meanwhile.
    refuse_commit: bool,
    /// Panic in every `read`.
    panic_in_read: bool,
    /// Panic in every `commit`.
    panic_in_commit: bool,
}

impl Memory {
    fn with_file(name: &str, contents: &[u8]) -> Self {
        let memory = Self::default();
        memory.insert(name, contents);
        memory
    }

    fn insert(&self, name: &str, contents: &[u8]) {
        self.files
            .lock()
            .unwrap()
            .insert(name.to_owned(), contents.to_vec());
    }

    fn get(&self, name: &str) -> Option<Vec<u8>> {
        self.files.lock().unwrap().get(name).cloned()
    }
}

struct MemoryUpload {
    store: Memory,
    name: String,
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
        assert!(!self.store.panic_in_commit, "commit blew up");
        if self.store.refuse_commit {
            return Err(HandlerError::already_exists(anyhow::anyhow!(
                "{} appeared meanwhile",
                self.name
            )));
        }
        self.store.insert(&self.name, &self.data);
        Ok(())
    }
}

impl Handler for Memory {
    type Reader = Cursor<Vec<u8>>;
    type Writer = MemoryUpload;

    async fn read(
        &self,
        request: ReadRequest<'_>,
    ) -> Result<(Self::Reader, Option<u64>), HandlerError> {
        assert!(!self.panic_in_read, "read blew up");
        let contents = self
            .get(request.filename)
            .ok_or_else(|| HandlerError::not_found(anyhow::anyhow!("not in memory")))?;
        let size = (!self.hide_size).then_some(contents.len() as u64);
        Ok((Cursor::new(contents), size))
    }

    async fn write(&self, request: WriteRequest<'_>) -> Result<Self::Writer, HandlerError> {
        Ok(MemoryUpload {
            store: self.clone(),
            name: request.filename.to_owned(),
            data: Vec::new(),
        })
    }
}

async fn start(
    handler: Memory,
) -> (
    SocketAddr,
    watch::Sender<bool>,
    JoinHandle<anyhow::Result<()>>,
    mpsc::UnboundedReceiver<ServerEvent>,
) {
    let (events, mut event_rx) = mpsc::unbounded_channel();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let server = tokio::spawn(run_with_handler(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        handler,
        events,
        shutdown_rx,
        ServerConfig::default(),
    ));
    let address = wait_until_listening(&mut event_rx).await;
    (address, shutdown_tx, server, event_rx)
}

async fn stop(shutdown_tx: watch::Sender<bool>, server: JoinHandle<anyhow::Result<()>>) {
    shutdown_tx.send(true).expect("shutdown signal");
    server.await.expect("server task").expect("server result");
}

#[tokio::test]
async fn downloads_come_from_the_handler_with_its_size() {
    let contents: Vec<u8> = (0..700_u32).map(|i| i as u8).collect();
    let (address, shutdown_tx, server, mut events) =
        start(Memory::with_file("fw.bin", &contents)).await;

    let client = UdpSocket::bind("127.0.0.1:0").await.expect("client socket");
    client
        .send_to(&rrq_with_options("fw.bin", &[("tsize", "0")]), address)
        .await
        .expect("RRQ");

    let (oack, from) = recv(&client).await;
    assert_eq!(opcode(&oack), 6, "expected an OACK");
    assert_eq!(
        oack_options(&oack).get("tsize").map(String::as_str),
        Some("700")
    );
    client.send_to(&ack(0), from).await.expect("ACK 0");

    let mut received = Vec::new();
    for expected in 1..=2_u16 {
        let (packet, _) = recv(&client).await;
        assert_eq!(opcode(&packet), 3, "expected DATA");
        assert_eq!(block(&packet), expected);
        received.extend_from_slice(&packet[4..]);
        client.send_to(&ack(expected), from).await.expect("ACK");
    }
    assert_eq!(received, contents);

    next_event(&mut events, |e| {
        matches!(e, ServerEvent::TransferComplete(_))
    })
    .await;
    stop(shutdown_tx, server).await;
}

#[tokio::test]
async fn a_download_of_unknown_size_leaves_tsize_unacknowledged() {
    let handler = Memory {
        hide_size: true,
        ..Memory::with_file("generated.txt", b"made up on the spot")
    };
    let (address, shutdown_tx, server, mut events) = start(handler).await;

    let client = UdpSocket::bind("127.0.0.1:0").await.expect("client socket");
    client
        .send_to(
            &rrq_with_options("generated.txt", &[("tsize", "0"), ("blksize", "1024")]),
            address,
        )
        .await
        .expect("RRQ");

    let started = next_event(&mut events, |e| {
        matches!(e, ServerEvent::TransferStarted(_))
    })
    .await;
    let ServerEvent::TransferStarted(info) = started else {
        unreachable!()
    };
    assert!(!info.size_known);

    let (oack, from) = recv(&client).await;
    assert_eq!(opcode(&oack), 6, "expected an OACK");
    let options = oack_options(&oack);
    assert_eq!(options.get("blksize").map(String::as_str), Some("1024"));
    assert!(!options.contains_key("tsize"), "{options:?}");
    client.send_to(&ack(0), from).await.expect("ACK 0");

    let (packet, _) = recv(&client).await;
    assert_eq!(opcode(&packet), 3, "expected DATA");
    assert_eq!(&packet[4..], b"made up on the spot");
    client.send_to(&ack(1), from).await.expect("ACK 1");

    next_event(&mut events, |e| {
        matches!(e, ServerEvent::TransferComplete(_))
    })
    .await;
    stop(shutdown_tx, server).await;
}

#[tokio::test]
async fn a_handler_error_reaches_the_client() {
    let (address, shutdown_tx, server, _events) = start(Memory::default()).await;

    let client = UdpSocket::bind("127.0.0.1:0").await.expect("client socket");
    client
        .send_to(&rrq("absent.bin"), address)
        .await
        .expect("RRQ");

    let (packet, _) = recv(&client).await;
    assert_eq!(opcode(&packet), 5, "expected ERROR");
    assert_eq!(block(&packet), 1, "expected file not found");

    stop(shutdown_tx, server).await;
}

#[tokio::test]
async fn an_upload_is_committed_before_the_last_block_is_acknowledged() {
    let handler = Memory::default();
    let (address, shutdown_tx, server, _events) = start(handler.clone()).await;

    let client = UdpSocket::bind("127.0.0.1:0").await.expect("client socket");
    client.send_to(&wrq("new.cfg"), address).await.expect("WRQ");

    let (ack0, from) = recv(&client).await;
    assert_eq!((opcode(&ack0), block(&ack0)), (4, 0));
    client
        .send_to(&data(1, b"hostname sw1\n"), from)
        .await
        .expect("DATA");

    let (ack1, _) = recv(&client).await;
    assert_eq!((opcode(&ack1), block(&ack1)), (4, 1));
    assert_eq!(
        handler.get("new.cfg").as_deref(),
        Some(&b"hostname sw1\n"[..])
    );

    stop(shutdown_tx, server).await;
}

#[tokio::test]
async fn a_failed_commit_is_reported_instead_of_the_last_ack() {
    let handler = Memory {
        refuse_commit: true,
        ..Memory::default()
    };
    let (address, shutdown_tx, server, mut events) = start(handler.clone()).await;

    let client = UdpSocket::bind("127.0.0.1:0").await.expect("client socket");
    client
        .send_to(&wrq("taken.cfg"), address)
        .await
        .expect("WRQ");

    let (ack0, from) = recv(&client).await;
    assert_eq!((opcode(&ack0), block(&ack0)), (4, 0));
    client
        .send_to(&data(1, b"short"), from)
        .await
        .expect("DATA");

    let (packet, _) = recv(&client).await;
    assert_eq!(opcode(&packet), 5, "expected ERROR, not the final ACK");
    assert_eq!(block(&packet), 6, "expected file already exists");
    assert!(handler.get("taken.cfg").is_none());

    let failed = next_event(&mut events, |e| {
        matches!(e, ServerEvent::TransferFailed { .. })
    })
    .await;
    let ServerEvent::TransferFailed { error, .. } = failed else {
        unreachable!()
    };
    assert!(error.contains("appeared meanwhile"), "{error}");

    stop(shutdown_tx, server).await;
}

/// Serves one block of data, then fails, as a network source that loses its
/// connection mid-download would.
struct Flaky;

struct FlakyReader {
    sent: bool,
}

impl tokio::io::AsyncRead for FlakyReader {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if this.sent {
            return Poll::Ready(Err(std::io::Error::other("connection lost")));
        }
        this.sent = true;
        buf.put_slice(&[0x55; 512]);
        Poll::Ready(Ok(()))
    }
}

impl Handler for Flaky {
    type Reader = FlakyReader;
    type Writer = MemoryUpload;

    async fn read(&self, _: ReadRequest<'_>) -> Result<(Self::Reader, Option<u64>), HandlerError> {
        Ok((FlakyReader { sent: false }, None))
    }

    async fn write(&self, _: WriteRequest<'_>) -> Result<Self::Writer, HandlerError> {
        Err(HandlerError::access_violation(anyhow::anyhow!("read only")))
    }
}

#[tokio::test]
async fn a_source_that_fails_mid_download_is_reported_to_the_client() {
    let (events, mut event_rx) = mpsc::unbounded_channel();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let server = tokio::spawn(run_with_handler(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        Flaky,
        events,
        shutdown_rx,
        ServerConfig::default(),
    ));
    let address = wait_until_listening(&mut event_rx).await;

    let client = UdpSocket::bind("127.0.0.1:0").await.expect("client socket");
    client
        .send_to(&rrq("stream.bin"), address)
        .await
        .expect("RRQ");

    let (first, from) = recv(&client).await;
    assert_eq!((opcode(&first), block(&first)), (3, 1), "expected DATA 1");
    client.send_to(&ack(1), from).await.expect("ACK 1");

    let (packet, error_from) = recv(&client).await;
    assert_eq!(opcode(&packet), 5, "expected ERROR, not silence");
    assert_eq!(
        error_from, from,
        "the error has to come from the transfer socket"
    );

    let failed = next_event(&mut event_rx, |e| {
        matches!(e, ServerEvent::TransferFailed { .. })
    })
    .await;
    let ServerEvent::TransferFailed { error, .. } = failed else {
        unreachable!()
    };
    assert!(error.contains("connection lost"), "{error}");

    stop(shutdown_tx, server).await;
}

#[tokio::test]
async fn a_handler_can_be_called_directly_from_outside_the_crate() {
    let dir = tempfile::tempdir().expect("temporary directory");
    let handler = FsHandler::new(dir.path());
    let peer = SocketAddr::from(([192, 0, 2, 7], 4000));

    let mut request = WriteRequest::new(peer, "sub/fw.bin");
    request.id = 3;
    let mut upload = handler.write(request).await.expect("upload starts");
    upload.write_all(b"firmware").await.expect("write");
    upload.shutdown().await.expect("shutdown");
    upload.commit().await.expect("commit");

    let (mut reader, size) = handler
        .read(ReadRequest::new(peer, "sub/fw.bin"))
        .await
        .expect("download opens");
    assert_eq!(size, Some(8));
    let mut contents = Vec::new();
    reader.read_to_end(&mut contents).await.expect("read");
    assert_eq!(contents, b"firmware");

    let mut again = WriteRequest::new(peer, "sub/fw.bin");
    again.allow_overwrite = false;
    let refused = handler.write(again).await.expect_err("name is taken");
    assert_eq!(refused.kind(), ErrorKind::AlreadyExists);

    let missing = handler
        .read(ReadRequest::new(peer, "absent.bin"))
        .await
        .expect_err("no such file");
    assert_eq!(missing.kind(), ErrorKind::NotFound);
}

#[tokio::test]
async fn a_handler_that_panics_before_the_transfer_tells_the_client() {
    let handler = Memory {
        panic_in_read: true,
        ..Memory::with_file("fw.bin", b"firmware")
    };
    let (address, shutdown_tx, server, mut events) = start(handler).await;

    let client = UdpSocket::bind("127.0.0.1:0").await.expect("client socket");
    client.send_to(&rrq("fw.bin"), address).await.expect("RRQ");

    let (packet, _) = recv(&client).await;
    assert_eq!(opcode(&packet), 5, "expected ERROR");
    assert_eq!(block(&packet), 0, "expected error 0, not defined");

    let failed = next_event(&mut events, |e| {
        matches!(e, ServerEvent::TransferFailed { .. })
    })
    .await;
    let ServerEvent::TransferFailed { error, .. } = failed else {
        unreachable!()
    };
    assert!(error.contains("read blew up"), "{error}");

    // The server is still serving.
    client
        .send_to(&rrq("absent.bin"), address)
        .await
        .expect("RRQ");
    let (packet, _) = recv(&client).await;
    assert_eq!(opcode(&packet), 5, "expected ERROR");

    stop(shutdown_tx, server).await;
}

#[tokio::test]
async fn a_commit_that_panics_is_reported_on_the_transfer_socket() {
    let handler = Memory {
        panic_in_commit: true,
        ..Memory::default()
    };
    let (address, shutdown_tx, server, _events) = start(handler.clone()).await;

    let client = UdpSocket::bind("127.0.0.1:0").await.expect("client socket");
    client.send_to(&wrq("fw.bin"), address).await.expect("WRQ");

    let (ack0, transfer) = recv(&client).await;
    assert_eq!((opcode(&ack0), block(&ack0)), (4, 0));
    client
        .send_to(&data(1, b"short"), transfer)
        .await
        .expect("DATA");

    let (packet, from) = recv(&client).await;
    assert_eq!(
        from, transfer,
        "the error must come from the transfer socket"
    );
    assert_eq!(opcode(&packet), 5, "expected ERROR, not the final ACK");
    assert_eq!(block(&packet), 0, "expected error 0, not defined");
    assert!(handler.get("fw.bin").is_none());

    stop(shutdown_tx, server).await;
}
