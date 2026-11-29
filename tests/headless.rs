//! The `tftp-rs` binary without a terminal, as a service manager runs it.

#![cfg(all(feature = "tui", any(target_os = "linux", target_os = "macos")))]

use std::io::{BufRead, BufReader};
use std::net::{SocketAddr, UdpSocket};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

const WAIT: Duration = Duration::from_secs(5);

/// The binary, killed if a test fails before stopping it.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Start the binary with piped stdio, and hand back every line it prints.
fn start(dir: &std::path::Path) -> (Server, mpsc::Receiver<String>) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_tftp-rs"))
        .args(["--bind", "127.0.0.1", "--port", "0", "--dir"])
        .arg(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("binary");
    let stdout = child.stdout.take().expect("stdout");
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    (Server(child), rx)
}

/// Wait for a line containing `text`, collecting everything up to it.
fn expect_line(lines: &mpsc::Receiver<String>, text: &str, seen: &mut Vec<String>) -> String {
    loop {
        let line = lines
            .recv_timeout(WAIT)
            .unwrap_or_else(|_| panic!("no line containing {text:?}; got {seen:#?}"));
        seen.push(line.clone());
        if line.contains(text) {
            return line;
        }
    }
}

#[test]
fn without_a_terminal_it_logs_to_stdout_serves_and_stops_on_sigterm() {
    let dir = tempfile::tempdir().expect("temporary directory");
    std::fs::write(dir.path().join("hello.txt"), b"headless").expect("test file");
    let (mut server, lines) = start(dir.path());
    let mut seen = Vec::new();

    expect_line(
        &lines,
        "No terminal: running without the dashboard",
        &mut seen,
    );
    let listening = expect_line(&lines, "Listening on ", &mut seen);
    let address: SocketAddr = listening
        .split("Listening on ")
        .nth(1)
        .and_then(|rest| rest.split(' ').next())
        .and_then(|address| address.parse().ok())
        .expect("listener address");

    // It serves.
    let client = UdpSocket::bind("127.0.0.1:0").expect("client socket");
    client.set_read_timeout(Some(WAIT)).expect("timeout");
    let mut rrq = vec![0, 1];
    rrq.extend_from_slice(b"hello.txt\0octet\0");
    client.send_to(&rrq, address).expect("RRQ");
    let mut buf = [0_u8; 600];
    let (n, transfer) = client.recv_from(&mut buf).expect("DATA");
    assert_eq!(&buf[..4], &[0, 3, 0, 1], "expected DATA 1");
    assert_eq!(&buf[4..n], b"headless");
    client.send_to(&[0, 4, 0, 1], transfer).expect("ACK");
    expect_line(&lines, "complete", &mut seen);

    // SIGTERM shuts it down cleanly.
    let pid = libc::pid_t::try_from(server.0.id()).expect("pid");
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    expect_line(&lines, "Stop requested by signal", &mut seen);
    expect_line(&lines, "Shutting down...", &mut seen);

    let deadline = std::time::Instant::now() + WAIT;
    let status = loop {
        if let Some(status) = server.0.try_wait().expect("wait") {
            break status;
        }
        assert!(std::time::Instant::now() < deadline, "never exited");
        thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success(), "{status}");

    // Nothing meant for a terminal ends up in the log.
    while let Ok(line) = lines.recv_timeout(Duration::from_millis(200)) {
        seen.push(line);
    }
    assert!(
        seen.iter().all(|line| !line.contains('\u{1b}')),
        "escape sequences in the log: {seen:#?}"
    );
}
