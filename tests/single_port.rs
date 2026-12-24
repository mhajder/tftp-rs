//! Transfers with `ServerConfig::single_port`: everything the server sends
//! leaves from the listening port.
//!
//! The clients are connected to that port, so the operating system discards
//! anything arriving from another one, as a stateful firewall would.

mod common;

use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use common::{
    WAIT, ack, block, data, error, expect_log, next_event, oack_options, opcode, rrq,
    rrq_with_options, start, wait_until_listening, wrq, wrq_with_options,
};
use tftp_rs::handler::FsHandler;
use tftp_rs::server::{ServerConfig, ServerEvent, run_with_socket};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};

fn single_port() -> ServerConfig {
    ServerConfig {
        single_port: true,
        ..ServerConfig::default()
    }
}

/// A client that only hears from the port it sends requests to.
async fn client(server: SocketAddr) -> UdpSocket {
    let client = UdpSocket::bind("127.0.0.1:0").await.expect("client socket");
    client.connect(server).await.expect("connect");
    client
}

async fn send(client: &UdpSocket, packet: &[u8]) {
    client.send(packet).await.expect("send");
}

async fn receive(client: &UdpSocket) -> Vec<u8> {
    let mut buffer = vec![0_u8; 70_000];
    let length = tokio::time::timeout(WAIT, client.recv(&mut buffer))
        .await
        .expect("nothing from the listening port")
        .expect("datagram");
    buffer.truncate(length);
    buffer
}

async fn silent(client: &UdpSocket, within: Duration) -> bool {
    tokio::time::timeout(within, client.recv(&mut [0_u8; 1024]))
        .await
        .is_err()
}

/// Receive DATA blocks from `first` on, acknowledging each, to the short one.
async fn finish_download(client: &UdpSocket, first: u16, blksize: usize) -> Vec<u8> {
    let mut received = Vec::new();
    for expected in first.. {
        let packet = receive(client).await;
        assert_eq!((opcode(&packet), block(&packet)), (3, expected));
        received.extend_from_slice(&packet[4..]);
        send(client, &ack(expected)).await;
        if packet.len() - 4 < blksize {
            break;
        }
    }
    received
}

fn write(dir: &Path, name: &str, len: usize, seed: u8) -> Vec<u8> {
    let content: Vec<u8> = (0..len).map(|i| (i % 251) as u8 ^ seed).collect();
    std::fs::write(dir.join(name), &content).expect("file");
    content
}

#[tokio::test]
async fn a_download_stays_on_the_listening_port() {
    let dir = tempfile::tempdir().expect("dir");
    let content = write(dir.path(), "boot.efi", 10_000, 0);
    let (server, _shutdown, _task, _events) = start(dir.path(), single_port()).await;

    let plain = client(server).await;
    send(&plain, &rrq("boot.efi")).await;
    assert_eq!(finish_download(&plain, 1, 512).await, content);

    let negotiating = client(server).await;
    let request = rrq_with_options("boot.efi", &[("blksize", "1400"), ("tsize", "0")]);
    send(&negotiating, &request).await;
    let oack = receive(&negotiating).await;
    assert_eq!(opcode(&oack), 6);
    assert_eq!(oack_options(&oack)["tsize"], "10000");
    send(&negotiating, &ack(0)).await;
    assert_eq!(finish_download(&negotiating, 1, 1400).await, content);
}

#[tokio::test]
async fn an_upload_stays_on_the_listening_port() {
    let dir = tempfile::tempdir().expect("dir");
    let (server, _shutdown, _task, mut events) = start(dir.path(), single_port()).await;

    let client = client(server).await;
    send(&client, &wrq("up.bin")).await;
    assert_eq!(receive(&client).await, ack(0));
    send(&client, &data(1, &[7; 512])).await;
    assert_eq!(receive(&client).await, ack(1));
    send(&client, &data(2, b"end")).await;
    assert_eq!(receive(&client).await, ack(2));

    // The final ACK is repeated for a client that missed it.
    send(&client, &data(2, b"end")).await;
    assert_eq!(receive(&client).await, ack(2));

    next_event(&mut events, |event| {
        matches!(event, ServerEvent::TransferComplete(_))
    })
    .await;
    let stored = std::fs::read(dir.path().join("up.bin")).expect("upload");
    assert_eq!(stored, [&[7; 512][..], b"end"].concat());
}

/// A whole window is in flight at once here, and has to wait for the
/// transfer without being dropped.
#[tokio::test]
async fn a_windowed_upload_of_large_blocks_arrives_whole() {
    const BLKSIZE: usize = 8192;
    const WINDOW: u16 = 8;
    let dir = tempfile::tempdir().expect("dir");
    let config = ServerConfig {
        max_window_size: WINDOW,
        ..single_port()
    };
    let (server, _shutdown, _task, _events) = start(dir.path(), config).await;

    let client = client(server).await;
    let options = [("blksize", "8192"), ("windowsize", "8")];
    send(&client, &wrq_with_options("up.bin", &options)).await;
    let oack = receive(&client).await;
    assert_eq!(oack_options(&oack)["blksize"], "8192");
    assert_eq!(oack_options(&oack)["windowsize"], "8");

    for window in 0..4 {
        for i in 1..=WINDOW {
            send(
                &client,
                &data(window * WINDOW + i, &[window as u8; BLKSIZE]),
            )
            .await;
        }
        assert_eq!(receive(&client).await, ack((window + 1) * WINDOW));
    }
    send(&client, &data(4 * WINDOW + 1, &[])).await;
    assert_eq!(receive(&client).await, ack(4 * WINDOW + 1));
    let stored = std::fs::read(dir.path().join("up.bin")).expect("upload");
    let sent: Vec<u8> = (0..4)
        .flat_map(|window| vec![window; BLKSIZE * usize::from(WINDOW)])
        .collect();
    assert!(stored == sent, "the upload was stored as sent");
}

#[tokio::test]
async fn clients_sharing_the_port_get_their_own_files() {
    let dir = tempfile::tempdir().expect("dir");
    let mut downloads = tokio::task::JoinSet::new();
    let (server, _shutdown, _task, _events) = start(dir.path(), single_port()).await;
    for i in 0..20_u8 {
        let name = format!("{i}.bin");
        let content = write(dir.path(), &name, 20_000 + usize::from(i), i);
        downloads.spawn(async move {
            let client = client(server).await;
            send(&client, &rrq(&name)).await;
            assert!(finish_download(&client, 1, 512).await == content, "{name}");
        });
    }
    while let Some(result) = downloads.join_next().await {
        result.expect("download");
    }
}

#[tokio::test]
async fn refusals_come_from_the_listening_port() {
    let dir = tempfile::tempdir().expect("dir");
    let config = ServerConfig {
        enable_write: false,
        ..single_port()
    };
    let (server, _shutdown, _task, _events) = start(dir.path(), config).await;

    // A missing file, a disabled request, and an unreadable packet.
    for (request, code) in [(rrq("missing"), 1), (wrq("up"), 2), (vec![0, 9], 4)] {
        let client = client(server).await;
        send(&client, &request).await;
        let reply = receive(&client).await;
        assert_eq!((opcode(&reply), block(&reply)), (5, code));
    }
}

#[tokio::test]
async fn a_client_error_ends_the_transfer_and_frees_the_client() {
    let dir = tempfile::tempdir().expect("dir");
    let content = write(dir.path(), "boot.efi", 600, 0);
    let (server, _shutdown, _task, mut events) = start(dir.path(), single_port()).await;

    // As PXE firmware does: ask for the size, abort, then download.
    let client = client(server).await;
    send(&client, &rrq_with_options("boot.efi", &[("tsize", "0")])).await;
    assert_eq!(opcode(&receive(&client).await), 6);
    send(&client, &error(8, "only asking")).await;
    expect_log(&mut events, "client error 8: only asking").await;

    send(&client, &rrq("boot.efi")).await;
    assert_eq!(finish_download(&client, 1, 512).await, content);
}

/// The last packet of one transfer and the next request can reach the server
/// before it has acted on the first of them.
#[tokio::test]
async fn a_request_straight_after_a_transfer_is_served() {
    let dir = tempfile::tempdir().expect("dir");
    let first = write(dir.path(), "first", 100, 1);
    let second = write(dir.path(), "second", 100, 2);
    // Long enough that only an answer to the request itself is in time.
    let config = ServerConfig {
        timeout_ms: 10_000,
        ..single_port()
    };
    let (server, _shutdown, _task, _events) = start(dir.path(), config).await;

    let client = client(server).await;
    for _ in 0..50 {
        send(&client, &rrq_with_options("first", &[("tsize", "0")])).await;
        assert_eq!(opcode(&receive(&client).await), 6);
        send(&client, &error(8, "only asking")).await;

        send(&client, &rrq("first")).await;
        assert_eq!(receive(&client).await, data(1, &first));
        send(&client, &ack(1)).await;

        send(&client, &rrq("second")).await;
        assert_eq!(receive(&client).await, data(1, &second));
        send(&client, &ack(1)).await;
    }
}

/// A repeat that arrives behind an ACK is still a repeat: it must not start
/// the download over once the transfer has ended.
#[tokio::test]
async fn a_repeated_request_behind_an_ack_is_not_served_again() {
    let dir = tempfile::tempdir().expect("dir");
    let content = write(dir.path(), "boot.efi", 600, 0);
    let (server, _shutdown, _task, _events) = start(dir.path(), single_port()).await;

    let client = client(server).await;
    send(&client, &rrq("boot.efi")).await;
    let first = receive(&client).await;
    send(&client, &ack(1)).await;
    send(&client, &rrq("boot.efi")).await;
    let rest = finish_download(&client, 2, 512).await;
    assert_eq!([&first[4..], &rest].concat(), content);
    assert!(silent(&client, Duration::from_millis(200)).await);
}

#[tokio::test]
async fn a_repeated_request_does_not_disturb_the_transfer() {
    let dir = tempfile::tempdir().expect("dir");
    let content = write(dir.path(), "boot.efi", 600, 0);
    let (server, _shutdown, _task, mut events) = start(dir.path(), single_port()).await;

    let client = client(server).await;
    send(&client, &rrq("boot.efi")).await;
    send(&client, &rrq("boot.efi")).await;
    expect_log(&mut events, "duplicate RRQ ignored").await;
    assert_eq!(finish_download(&client, 1, 512).await, content);
}

#[tokio::test]
async fn a_transfer_outlives_the_server_and_then_frees_the_port() {
    let dir = tempfile::tempdir().expect("dir");
    let content = write(dir.path(), "boot.efi", 2000, 0);
    let (server, shutdown, task, _events) = start(dir.path(), single_port()).await;

    let busy = client(server).await;
    send(&busy, &rrq("boot.efi")).await;
    let first = receive(&busy).await;
    shutdown.send(true).expect("shutdown");
    tokio::time::timeout(WAIT, task)
        .await
        .expect("run returns without waiting for the transfer")
        .expect("task")
        .expect("server");

    let late = client(server).await;
    send(&late, &rrq("boot.efi")).await;
    assert!(silent(&late, Duration::from_millis(200)).await);

    send(&busy, &ack(1)).await;
    let rest = finish_download(&busy, 2, 512).await;
    assert_eq!([&first[4..], &rest].concat(), content);

    tokio::time::timeout(WAIT, async {
        while UdpSocket::bind(server).await.is_err() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the port is free once the transfer has ended");
}

/// Dropping the server's future is no reason for transfers to be cut off:
/// with sockets of their own they carry on, so they have to here too.
#[tokio::test]
async fn a_transfer_outlives_an_aborted_server() {
    let dir = tempfile::tempdir().expect("dir");
    let content = write(dir.path(), "boot.efi", 2000, 0);
    let (server, _shutdown, task, _events) = start(dir.path(), single_port()).await;

    let client = client(server).await;
    send(&client, &rrq("boot.efi")).await;
    let first = receive(&client).await;
    task.abort();
    assert!(task.await.expect_err("aborted").is_cancelled());

    send(&client, &ack(1)).await;
    let rest = finish_download(&client, 2, 512).await;
    assert_eq!([&first[4..], &rest].concat(), content);
}

#[tokio::test]
async fn a_pre_bound_socket_carries_the_transfers_too() {
    let dir = tempfile::tempdir().expect("dir");
    let content = write(dir.path(), "boot.efi", 2000, 0);
    let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("socket");
    let (events, mut event_rx) = mpsc::unbounded_channel();
    let (_shutdown, shutdown_rx) = watch::channel(false);
    tokio::spawn(run_with_socket(
        socket,
        FsHandler::new(dir.path()),
        events,
        shutdown_rx,
        single_port(),
    ));
    let server = wait_until_listening(&mut event_rx).await;

    let client = client(server).await;
    send(&client, &rrq("boot.efi")).await;
    assert_eq!(finish_download(&client, 1, 512).await, content);
}
