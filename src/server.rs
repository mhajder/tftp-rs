//! The TFTP server: entry points, configuration and the events it reports.
//!
//! Start the server with [`run`], or [`run_on_interface`] to keep it on one
//! network interface, and tune it with [`ServerConfig`]. While it runs it
//! sends [`ServerEvent`]s describing what it is doing.
//!
//! [`run`] and [`run_on_interface`] serve one directory. To serve files from
//! anywhere else, implement [`Handler`] and use
//! [`run_with_handler`] or [`run_on_interface_with_handler`]. To serve on a
//! socket you bound yourself, use [`run_with_socket`].
//!
//! The other functions help a host application check its setup before
//! starting the server ([`validate_bind_addr`], [`validate_interface`],
//! [`probe_bind`]), run companion services the same way
//! ([`bind_tcp_listener`]), or serve the same directory safely over another
//! protocol ([`sanitize_path`], [`is_upload_staging_name`], [`single_line`]).

use std::collections::HashMap;
use std::collections::hash_map::Entry;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::ffi::CString;
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Instant;

use anyhow::{Context, Result, anyhow};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::UdpSocket;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::time::{Duration, timeout, timeout_at};

use crate::handler::{FsHandler, Handler, HandlerError, ReadRequest, Upload, WriteRequest};
use crate::tftp_protocol::{
    BLOCK_SIZE, DEFAULT_WINDOWSIZE, MAX_BLKSIZE, MAX_TIMEOUT, MIN_BLKSIZE, MIN_TIMEOUT,
    NetasciiDecoder, NetasciiEncoder, Packet, encode_data,
};

/// Maximum UDP datagram size we ever expect (4-byte header + max blksize).
const MAX_PACKET: usize = 4 + MAX_BLKSIZE;

/// Receive buffer for the listener, larger than the largest UDP payload over
/// either IPv4 or IPv6.
const LISTENER_BUFFER: usize = 65536;

/// How long the listener waits after a failed receive before the next one.
const LISTENER_ERROR_PAUSE: Duration = Duration::from_millis(10);

/// Failed receives in a row, with nothing received in between, after which
/// the listener is taken to be broken rather than hit by a bad datagram:
/// about a second of nothing but errors.
const LISTENER_MAX_CONSECUTIVE_ERRORS: u32 = 100;

/// Smallest buffer given to a transfer for packets it has yet to read.
const MIN_TRANSFER_BUFFER: usize = 256 * 1024;

/// What a packet waiting for a transfer counts for on top of its length, so
/// that a stream of empty datagrams still fills the buffer.
const PACKET_OVERHEAD: usize = 64;

/// Socket buffer sizes to try for a listener that carries every transfer,
/// largest first. Some systems refuse a size above their limit outright
/// instead of settling for the limit.
const SINGLE_PORT_BUFFERS: [usize; 3] = [4 * 1024 * 1024, 1024 * 1024, MIN_TRANSFER_BUFFER];

/// Default timeout before retransmitting (milliseconds).
const DEFAULT_TIMEOUT_MS: u64 = 500;

/// Maximum retransmission attempts before giving up.
const MAX_RETRIES: u32 = 10;

/// Largest RFC 2349 timeout a client may ask for, in seconds.
///
/// An unanswered transfer holds its slot for `max_retries + 1` timeouts, so
/// this bounds that at under two minutes with the default retries, where
/// the 255 seconds the option allows would make it 47.
const DEFAULT_MAX_TIMEOUT_SECS: u8 = 10;

/// How many transfers may run at once before further requests are turned away.
///
/// Two file descriptors per transfer, so this leaves a wide margin under the
/// 1024-descriptor limit a service is commonly given, while being far more
/// than the number of clients a TFTP server is ever asked to serve at once.
const DEFAULT_MAX_CONCURRENT_TRANSFERS: usize = 256;

/// The largest TFTP blksize the OS will allow in a single UDP send.
/// Detected once at startup by probing the kernel.
static MAX_SENDABLE_BLKSIZE: OnceLock<usize> = OnceLock::new();

// ---------------------------------------------------------------------------
// Server configuration
// ---------------------------------------------------------------------------

/// Runtime-configurable server settings.
///
/// Start from [`ServerConfig::default`] and change what you need:
///
/// ```
/// use tftp_rs::server::ServerConfig;
///
/// let config = ServerConfig {
///     max_window_size: 8,                  // RFC 7440 windowed transfers
///     max_block_size: 1468,                // fit a 1500-byte MTU over IPv4
///     allow_overwrite: false,              // refuse to replace existing files
///     max_upload_bytes: 512 * 1024 * 1024, // 512 MiB per upload
///     ..ServerConfig::default()
/// };
/// assert!(config.validate().is_ok());
/// ```
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Reply timeout in milliseconds (default 500).
    /// Can be overridden by client via RFC 2349 timeout option, up to
    /// [`max_timeout_secs`](Self::max_timeout_secs).
    pub timeout_ms: u64,
    /// Largest timeout, in seconds, a client may ask for with the RFC 2349
    /// timeout option (default 10), unless it is no longer than
    /// [`timeout_ms`](Self::timeout_ms). 0 refuses the option altogether.
    ///
    /// An unanswered transfer holds its slot, a socket and an open file for
    /// `max_retries + 1` timeouts. Uncapped, one request asking for the
    /// option's maximum of 255 seconds would hold them for 47 minutes, and a
    /// few hundred such requests would lock every client out for that long.
    /// The option has to be answered with the value asked for or not at all,
    /// so a request above the cap is left unacknowledged and the transfer
    /// keeps [`timeout_ms`](Self::timeout_ms). A request no longer than
    /// `timeout_ms` is accepted whatever the cap: it can only shorten that
    /// hold.
    pub max_timeout_secs: u8,
    /// Maximum allowed blksize. Useful when serving behind a VPN.
    /// 0 means use OS-detected maximum.
    pub max_block_size: usize,
    /// Maximum allowed window size (RFC 7440). 0 or 1 disables windowing.
    pub max_window_size: u16,
    /// Whether to allow file overwrites on WRQ. When false, WRQ for
    /// existing files returns an error. A custom [`Handler`] receives this
    /// in [`WriteRequest::allow_overwrite`] and is responsible for applying
    /// it; [`FsHandler`] does.
    pub allow_overwrite: bool,
    /// Maximum retransmission attempts before giving up.
    pub max_retries: u32,
    /// Whether to enable read (RRQ) requests.
    pub enable_read: bool,
    /// Whether to enable write (WRQ) requests.
    pub enable_write: bool,
    /// How many transfers may be in flight at once. 0 means no limit.
    ///
    /// Every transfer holds a socket and an open file until it finishes or
    /// runs out of retries, so an unanswered request costs two file
    /// descriptors for `max_retries` timeouts. Without a limit, enough
    /// unanswered requests exhaust the process's descriptor table, and from
    /// then on no client can be given a transfer socket.
    pub max_concurrent_transfers: usize,
    /// Largest upload accepted, in bytes. 0 means no limit.
    ///
    /// Defaults to no limit: this server exists to hand out firmware and
    /// configuration, and a ceiling low enough to be worth having for one
    /// deployment would cut off ordinary uploads in another. Set it where
    /// uploads land on storage shared with something that must not run out
    /// of space: the served directory's filesystem, or a handler's backend.
    pub max_upload_bytes: u64,
    /// Whether to keep every transfer on the listening port (default false).
    ///
    /// RFC 1350 has the server answer each request from a port of its own,
    /// which a stateful firewall or a NAT between client and server sees as
    /// an unrelated flow and may drop. With this on, all replies leave from
    /// the listening port instead, so only that port has to be let through.
    /// Clients are told apart by address and port alone.
    ///
    /// This departs from the RFC. Clients that follow it cope, since they
    /// answer whichever port the first reply came from, but the server's port
    /// no longer tells a late packet of one transfer from a packet of the
    /// next, nor is it something an attacker forging packets has to guess.
    ///
    /// The transfers share the listener's socket, so on a wildcard address
    /// the operating system still picks the source address of replies. Listen
    /// on an explicit address if the host has several, or a reply may leave
    /// from one the firewall does not expect.
    ///
    /// Transfers still running at shutdown need the socket until they end, so
    /// the port stays in use for that long after the server returns.
    pub single_port: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            timeout_ms: DEFAULT_TIMEOUT_MS,
            max_timeout_secs: DEFAULT_MAX_TIMEOUT_SECS,
            max_block_size: 0,
            max_window_size: 1,
            allow_overwrite: true,
            max_retries: MAX_RETRIES,
            enable_read: true,
            enable_write: true,
            max_concurrent_transfers: DEFAULT_MAX_CONCURRENT_TRANSFERS,
            max_upload_bytes: 0,
            single_port: false,
        }
    }
}

impl ServerConfig {
    /// Check the settings for values no transfer could work with.
    ///
    /// [`run`], [`run_on_interface`], [`run_with_handler`],
    /// [`run_on_interface_with_handler`] and [`run_with_socket`] call this
    /// before binding or serving anything.
    /// A `timeout_ms` of 0 makes every wait for a reply expire at once, so a
    /// transfer spends all its retries in microseconds and fails on any real
    /// network. RFC 2348 puts the smallest block size at 8 bytes.
    pub fn validate(&self) -> Result<()> {
        if self.timeout_ms == 0 {
            return Err(anyhow!("the reply timeout must be at least 1 ms"));
        }
        if self.max_block_size != 0 && self.max_block_size < MIN_BLKSIZE {
            return Err(anyhow!(
                "the maximum block size must be 0 (no limit) or at least {MIN_BLKSIZE} bytes, not {}",
                self.max_block_size
            ));
        }
        Ok(())
    }
}

/// A current operating-system network interface resolved by name.
#[derive(Debug, Clone)]
struct InterfaceBinding {
    name: String,
    #[cfg(target_os = "macos")]
    index: NonZeroU32,
}

impl InterfaceBinding {
    fn from_name(name: &str) -> Result<Self> {
        if name.is_empty() {
            return Err(anyhow!("network interface name must not be empty"));
        }

        #[cfg(target_os = "macos")]
        let index = resolve_interface_index(name)?;
        #[cfg(not(target_os = "macos"))]
        let _ = resolve_interface_index(name)?;

        Ok(Self {
            name: name.to_owned(),
            #[cfg(target_os = "macos")]
            index,
        })
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn apply_to(&self, socket: &socket2::Socket, local_addr: SocketAddr) -> Result<()> {
        #[cfg(target_os = "linux")]
        {
            let _ = local_addr;
            socket
                .bind_device(Some(self.name.as_bytes()))
                .with_context(|| {
                    format!(
                        "cannot bind socket to network interface '{}' (SO_BINDTODEVICE)",
                        self.name
                    )
                })
        }

        #[cfg(target_os = "macos")]
        {
            let result = if local_addr.is_ipv4() {
                socket.bind_device_by_index_v4(Some(self.index))
            } else {
                socket.bind_device_by_index_v6(Some(self.index))
            };
            result.with_context(|| {
                format!(
                    "cannot bind socket to network interface '{}' (IP_BOUND_IF/IPV6_BOUND_IF)",
                    self.name
                )
            })
        }

        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            let _ = socket;
            let _ = local_addr;
            Err(anyhow!(
                "interface-bound sockets are currently supported only on macOS and Linux"
            ))
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn resolve_interface_index(name: &str) -> Result<NonZeroU32> {
    let name_c = CString::new(name).context("network interface name contains a NUL byte")?;
    let index = unsafe { libc::if_nametoindex(name_c.as_ptr()) };
    NonZeroU32::new(index).ok_or_else(|| {
        anyhow!(
            "network interface '{name}' was not found: {}",
            std::io::Error::last_os_error()
        )
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn resolve_interface_index(_name: &str) -> Result<NonZeroU32> {
    Err(anyhow!(
        "interface-bound sockets are currently supported only on macOS and Linux"
    ))
}

/// Groups the per-transfer "infrastructure" parameters passed to RRQ/WRQ
/// handlers, keeping the argument count within the linter threshold.
struct TransferContext<H> {
    id: u64,
    peer: SocketAddr,
    endpoint: Endpoint,
    /// Where this transfer's packets arrive when it shares the listener's
    /// socket.
    inbox: Option<Inbox>,
    handler: Arc<H>,
    tx: mpsc::UnboundedSender<ServerEvent>,
    config: Arc<ServerConfig>,
}

/// Probe the kernel for the largest UDP datagram it will accept in a
/// single `sendto` call, then subtract the 4-byte TFTP header.
///
/// On macOS the limit is `net.inet.udp.maxdgram` (default 9216 bytes).
/// `SO_SNDBUF` only controls queue depth, not per-datagram size.
/// On Linux the practical limit is much higher (~65507).
fn detect_max_blksize() -> usize {
    let sock = match socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    ) {
        Ok(s) => s,
        Err(_) => return BLOCK_SIZE,
    };

    let _ = sock.set_send_buffer_size(256 * 1024);

    if sock
        .bind(&"127.0.0.1:0".parse::<SocketAddr>().unwrap().into())
        .is_err()
    {
        return BLOCK_SIZE;
    }

    // Send to the discard port on loopback.  The kernel validates the
    // datagram size synchronously before queueing so this never leaves
    // the machine.
    let dest: socket2::SockAddr = "127.0.0.1:9".parse::<SocketAddr>().unwrap().into();

    // Try from largest to smallest.  The first size the kernel accepts
    // (or rejects for a non-size reason like ECONNREFUSED) is our cap.
    let candidates = [
        MAX_BLKSIZE + 4, // 65468
        32768,
        16384,
        9216,
        8192,
        4096,
        1024,
        516,
    ];

    let buf = vec![0u8; candidates[0]];
    for &size in &candidates {
        match sock.send_to(&buf[..size], &dest) {
            Ok(_) => return size.saturating_sub(4),
            Err(e) => {
                // The datagram is too large: try smaller.
                if is_too_large_to_send(&e) {
                    continue;
                }
                // Any other error (e.g. ECONNREFUSED) means the kernel
                // accepted the datagram size — delivery just failed.
                return size.saturating_sub(4);
            }
        }
    }

    BLOCK_SIZE
}

/// Whether a send failed because the datagram is too large: EMSGSIZE, or on
/// macOS and the BSDs ENOBUFS, which they report for a datagram above the
/// send buffer.
///
/// Elsewhere ENOBUFS only means the queue is momentarily full. Taken for a
/// size limit there, one at startup would cache a smaller block size for as
/// long as the process runs.
fn is_too_large_to_send(error: &std::io::Error) -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    const EMSGSIZE: i32 = libc::EMSGSIZE;
    #[cfg(target_os = "android")]
    const EMSGSIZE: i32 = 90; // as on Linux
    #[cfg(windows)]
    const EMSGSIZE: i32 = 10040; // WSAEMSGSIZE
    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "android",
        windows
    )))]
    const EMSGSIZE: i32 = 40; // the BSDs
    const BUFFER_FULL_MEANS_TOO_LARGE: bool = cfg!(not(any(
        target_os = "linux",
        target_os = "android",
        windows
    )));
    error.raw_os_error() == Some(EMSGSIZE)
        || (BUFFER_FULL_MEANS_TOO_LARGE && is_no_buffer_space(error))
}

/// Return the maximum blksize the OS can send in one UDP datagram.
fn max_blksize() -> usize {
    *MAX_SENDABLE_BLKSIZE.get_or_init(detect_max_blksize)
}

/// The largest blksize the server will agree to: the OS limit, lowered to
/// `config.max_block_size` when that is set.
fn effective_max_blksize(config: &ServerConfig) -> usize {
    let os_max = max_blksize();
    if config.max_block_size > 0 {
        config.max_block_size.min(os_max)
    } else {
        os_max
    }
}

/// Maximum number of retries when the kernel returns ENOBUFS because the
/// outgoing buffer is temporarily full.
const ENOBUFS_MAX_RETRIES: u32 = 50;

/// Whether a send failed only because the outgoing buffer is momentarily full.
///
/// The number differs by platform: 55 on macOS, 105 on Linux, and
/// `WSAENOBUFS` (10055) on Windows. Matching macOS's alone would end a Linux
/// or Windows transfer on the first full queue instead of waiting it out.
fn is_no_buffer_space(error: &std::io::Error) -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    const ENOBUFS: i32 = libc::ENOBUFS;
    #[cfg(target_os = "android")]
    const ENOBUFS: i32 = 105; // as on Linux
    #[cfg(windows)]
    const ENOBUFS: i32 = 10055;
    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "android",
        windows
    )))]
    const ENOBUFS: i32 = 55;
    error.raw_os_error() == Some(ENOBUFS)
}

/// Send a datagram, retrying transparently on transient ENOBUFS errors
/// produced when the outgoing buffer is momentarily full.
async fn send_resilient(sock: &TransferSocket, buf: &[u8]) -> Result<()> {
    for attempt in 0..ENOBUFS_MAX_RETRIES {
        match sock.send(buf).await {
            Ok(_) => return Ok(()),
            Err(e) if is_no_buffer_space(&e) => {
                // ENOBUFS — back off briefly with exponential delay
                // (1 ms, 2 ms, 4 ms … capped at 50 ms).
                let delay_ms = (1u64 << attempt.min(5)).min(50);
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            Err(e) => return Err(e.into()),
        }
    }
    Err(anyhow!(
        "send failed: no buffer space available after {ENOBUFS_MAX_RETRIES} retries"
    ))
}

/// Create a UDP socket on an explicit address, optionally constrained to one
/// operating-system network interface.
///
/// The interface option is applied before `bind`, so this helper can be used
/// for the listener, temporary error replies, and every per-transfer socket.
fn bind_udp_socket(
    local_addr: SocketAddr,
    interface: Option<&InterfaceBinding>,
    buffer_size: Option<usize>,
) -> Result<UdpSocket> {
    let raw = bind_raw_udp_socket(local_addr, interface, buffer_size)?;
    raw.set_nonblocking(true)?;

    let std_sock: std::net::UdpSocket = raw.into();
    Ok(UdpSocket::from_std(std_sock)?)
}

/// The `socket2` half of [`bind_udp_socket`], split out so a caller can open
/// the same socket without a tokio runtime in scope.
fn bind_raw_udp_socket(
    local_addr: SocketAddr,
    interface: Option<&InterfaceBinding>,
    buffer_size: Option<usize>,
) -> Result<socket2::Socket> {
    let domain = if local_addr.is_ipv6() {
        socket2::Domain::IPV6
    } else {
        socket2::Domain::IPV4
    };
    let raw = socket2::Socket::new(domain, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))?;
    serve_both_families_on_wildcard(&raw, local_addr);

    if let Some(buffer_size) = buffer_size {
        let _ = raw.set_send_buffer_size(buffer_size);
        let _ = raw.set_recv_buffer_size(buffer_size);
    }

    if let Some(interface) = interface {
        interface.apply_to(&raw, local_addr)?;
    }

    raw.bind(&local_addr.into())?;

    Ok(raw)
}

/// Have an IPv6 wildcard socket (`[::]`) take IPv4 traffic as well.
///
/// Whether it does by default is up to the operating system: Linux and macOS
/// say yes, Windows and the BSDs no, and Linux follows a sysctl. Left to
/// that, `--bind ::` would serve IPv4 clients on one host and silently not on
/// another. The transfer sockets inherit the listener's address, so they
/// need it too, or a transfer to an IPv4 client could not even be connected.
/// Where dual-stack does not exist at all, as on OpenBSD, the call fails and
/// the socket stays IPv6 only.
fn serve_both_families_on_wildcard(socket: &socket2::Socket, addr: SocketAddr) {
    if addr.is_ipv6() && addr.ip().is_unspecified() {
        let _ = socket.set_only_v6(false);
    }
}

/// Create a listening TCP socket on one local address, optionally constrained
/// to one named network interface.
///
/// TFTP itself never needs this. It exists so a host application that scopes
/// its TFTP service to an interface can scope its companion TCP services the
/// same way, instead of leaving them reachable on every interface. The
/// returned listener is non-blocking and ready for
/// `tokio::net::TcpListener::from_std`.
///
/// Interface binding is Linux and macOS only; elsewhere a non-`None`
/// `interface` returns an error rather than silently binding everywhere.
pub fn bind_tcp_listener(
    addr: SocketAddr,
    interface: Option<&str>,
) -> Result<std::net::TcpListener> {
    let domain = if addr.is_ipv6() {
        socket2::Domain::IPV6
    } else {
        socket2::Domain::IPV4
    };
    let raw = socket2::Socket::new(domain, socket2::Type::STREAM, Some(socket2::Protocol::TCP))?;
    serve_both_families_on_wildcard(&raw, addr);
    // Matches what std does for `TcpListener::bind`. On Windows SO_REUSEADDR
    // lets an unrelated process bind an address already in use and steal
    // connections, so it is deliberately left off there.
    #[cfg(not(windows))]
    raw.set_reuse_address(true)?;

    if let Some(name) = interface {
        InterfaceBinding::from_name(name)?.apply_to(&raw, addr)?;
    }

    raw.bind(&addr.into())?;
    raw.listen(1024)?;
    raw.set_nonblocking(true)?;

    Ok(raw.into())
}

/// Where the server's replies come from: fresh sockets on the listener's
/// address, or the listener's own socket in single-port mode.
#[derive(Clone)]
struct Endpoint {
    local_addr: SocketAddr,
    interface: Option<InterfaceBinding>,
    /// The listening socket, when [`ServerConfig::single_port`] is on.
    shared: Option<Arc<UdpSocket>>,
}

impl Endpoint {
    /// The socket for one transfer. `inbox` is where the listener delivers
    /// its packets in single-port mode, and unused otherwise.
    async fn transfer_socket(
        &self,
        peer: SocketAddr,
        inbox: Option<Inbox>,
        blksize: usize,
    ) -> Result<TransferSocket> {
        if let (Some(sock), Some(inbox)) = (&self.shared, inbox) {
            inbox.grow(transfer_buffer_size(blksize));
            return Ok(TransferSocket::Shared {
                sock: Arc::clone(sock),
                peer,
                inbox,
            });
        }
        bind_transfer_socket(self.local_addr, self.interface.as_ref(), peer, blksize)
            .await
            .map(TransferSocket::Own)
    }

    /// Answer a request that never became a transfer with an error.
    async fn send_error(&self, peer: SocketAddr, code: u16, message: &str) {
        let error = Packet::ERROR {
            code,
            msg: message.to_string(),
        }
        .to_bytes();
        if let Some(sock) = &self.shared {
            let _ = sock.send_to(&error, peer).await;
        } else if let Ok(sock) =
            bind_udp_socket(with_port(self.local_addr, 0), self.interface.as_ref(), None)
        {
            let _ = sock.send_to(&error, peer).await;
        }
    }
}

/// What a transfer exchanges packets with its client through.
enum TransferSocket {
    /// A socket of its own, connected to the client.
    Own(UdpSocket),
    /// The listener's socket. The listener reads it, and passes on what the
    /// client sends.
    Shared {
        sock: Arc<UdpSocket>,
        peer: SocketAddr,
        inbox: Inbox,
    },
}

impl TransferSocket {
    async fn send(&self, packet: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Own(sock) => sock.send(packet).await,
            Self::Shared { sock, peer, .. } => sock.send_to(packet, *peer).await,
        }
    }

    /// Receive the client's next packet. Like a socket's own `recv`, it can
    /// be cancelled without losing a packet.
    async fn recv(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Own(sock) => sock.recv(buf).await,
            Self::Shared { inbox, .. } => inbox.recv(buf).await,
        }
    }
}

/// Packets the listener has received for one transfer.
///
/// It holds a limited number of bytes, as a socket's receive buffer does, and
/// packets that do not fit are dropped the same way. A transfer slow to read,
/// on a slow disk for instance, can therefore neither hold up the listener
/// nor have a client fill the server's memory.
struct Inbox {
    packets: mpsc::UnboundedReceiver<Delivery>,
    room: Arc<Semaphore>,
    next: Arc<Mutex<NextRequest>>,
}

/// The listener's end of an [`Inbox`].
struct InboxSender {
    packets: mpsc::UnboundedSender<Delivery>,
    room: Arc<Semaphore>,
    next: Arc<Mutex<NextRequest>>,
}

/// A request that arrived while its client's transfer still had packets to
/// act on.
///
/// The client may have sent it because one of those packets ends the
/// transfer: the last ACK, or an ERROR. If the transfer does end, the request
/// goes back to the listener. If it waits for more packets instead, the
/// request was a repeat, and is forgotten.
#[derive(Default)]
struct NextRequest {
    /// Whether the transfer has been sent a packet since it last ran out.
    transfer_is_behind: bool,
    datagram: Option<Vec<u8>>,
}

/// A packet in an [`Inbox`], and the room it takes up there until dropped.
struct Delivery {
    packet: Vec<u8>,
    _room: OwnedSemaphorePermit,
}

impl Inbox {
    fn new() -> (InboxSender, Self) {
        let (sender, packets) = mpsc::unbounded_channel();
        let room = Arc::new(Semaphore::new(MIN_TRANSFER_BUFFER));
        let next = Arc::<Mutex<NextRequest>>::default();
        (
            InboxSender {
                packets: sender,
                room: Arc::clone(&room),
                next: Arc::clone(&next),
            },
            Self {
                packets,
                room,
                next,
            },
        )
    }

    /// Make room for `size` bytes, once the block size is known. Called once.
    fn grow(&self, size: usize) {
        self.room
            .add_permits(size.saturating_sub(MIN_TRANSFER_BUFFER));
    }

    async fn recv(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        {
            let mut next = self.next.lock().unwrap_or_else(PoisonError::into_inner);
            if self.packets.is_empty() {
                *next = NextRequest::default();
            }
        }
        let Some(Delivery { packet, _room }) = self.packets.recv().await else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "the listener is gone",
            ));
        };
        let len = packet.len().min(buf.len());
        buf[..len].copy_from_slice(&packet[..len]);
        Ok(len)
    }
}

impl InboxSender {
    /// Hand a packet to the transfer, or drop it if there is no room.
    fn deliver(&self, packet: &[u8]) {
        let size = (packet.len() + PACKET_OVERHEAD) as u32;
        if let Ok(room) = Arc::clone(&self.room).try_acquire_many_owned(size) {
            let mut next = self.next.lock().unwrap_or_else(PoisonError::into_inner);
            next.transfer_is_behind = true;
            let _ = self.packets.send(Delivery {
                packet: packet.to_vec(),
                _room: room,
            });
        }
    }

    /// Keep a request until it is clear whether the transfer has ended.
    /// Returns `false` if it plainly has not, being up to date and waiting.
    fn hold(&self, request: &[u8]) -> bool {
        let mut next = self.next.lock().unwrap_or_else(PoisonError::into_inner);
        if next.transfer_is_behind {
            next.datagram = Some(request.to_vec());
        }
        next.transfer_is_behind
    }

    /// The request kept by [`hold`](Self::hold), once the transfer has ended.
    fn held(&self) -> Option<Vec<u8>> {
        self.next
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .datagram
            .take()
    }
}

/// Room for a comfortable number of packets in flight.
fn transfer_buffer_size(blksize: usize) -> usize {
    ((4 + blksize) * 16).max(MIN_TRANSFER_BUFFER)
}

/// Enlarge the buffers of a listener that is to carry every transfer. The
/// default is sized for the odd request, and one the caller already made
/// larger is left alone.
fn enlarge_listener_buffers(sock: &UdpSocket) {
    let Ok(spare) = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None) else {
        return;
    };
    let sock = socket2::SockRef::from(sock);
    enlarge_buffer(
        &sock,
        &spare,
        socket2::Socket::recv_buffer_size,
        socket2::Socket::set_recv_buffer_size,
    );
    enlarge_buffer(
        &sock,
        &spare,
        socket2::Socket::send_buffer_size,
        socket2::Socket::set_send_buffer_size,
    );
}

/// Enlarge one of a listener's buffers, never leaving it smaller than it was.
///
/// Linux accepts any size and settles for its limit, which can be below what
/// the buffer already has: systemd, for one, sets a socket's `ReceiveBuffer=`
/// past the limit. So each size is tried on `spare` first.
fn enlarge_buffer(
    sock: &socket2::Socket,
    spare: &socket2::Socket,
    get: fn(&socket2::Socket) -> std::io::Result<usize>,
    set: fn(&socket2::Socket, usize) -> std::io::Result<()>,
) {
    let Ok(current) = get(sock) else { return };
    for size in SINGLE_PORT_BUFFERS {
        if current >= size {
            return;
        }
        if set(spare, size).is_ok() {
            if get(spare).is_ok_and(|granted| granted > current) {
                let _ = set(sock, size);
            }
            return;
        }
    }
}

/// Create an ephemeral UDP socket with send/receive buffers sized for the
/// negotiated block size.  The OS default buffer (~9 KB on macOS) is too
/// small for blksize values above ~8 KB and causes "No buffer space
/// available" (ENOBUFS / os error 55).
async fn bind_transfer_socket(
    local_addr: SocketAddr,
    interface: Option<&InterfaceBinding>,
    peer: SocketAddr,
    blksize: usize,
) -> Result<UdpSocket> {
    if local_addr.is_ipv4() != peer.is_ipv4() {
        return Err(anyhow!(
            "client address family does not match the configured local bind address"
        ));
    }

    // Each transfer retains the listener's local address and only makes the
    // port ephemeral. An explicit listener address must never widen into a
    // wildcard bind here; a wildcard listener stays a wildcard.
    let sock = bind_udp_socket(
        with_port(local_addr, 0),
        interface,
        Some(transfer_buffer_size(blksize)),
    )?;
    sock.connect(peer).await?;

    Ok(sock)
}

/// Reject wildcard listeners.
///
/// An opt-in helper for embedders that want the TFTP service scoped to an
/// explicitly selected local address rather than exposed on every host
/// interface. [`run`] does not apply it on its own.
pub fn validate_bind_addr(addr: SocketAddr) -> Result<()> {
    if addr.ip().is_unspecified() {
        return Err(anyhow!(
            "wildcard bind address '{addr}' is not allowed; choose an explicit local interface address"
        ));
    }
    Ok(())
}

fn with_port(mut addr: SocketAddr, port: u16) -> SocketAddr {
    addr.set_port(port);
    addr
}

// ---------------------------------------------------------------------------
// Shared state exposed to the TUI
// ---------------------------------------------------------------------------

/// Direction of a transfer, from the client's point of view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferKind {
    /// A read request (RRQ): the client downloads a file from the server.
    Download,
    /// A write request (WRQ): the client uploads a file to the server.
    Upload,
}

/// A transfer that has just started, as reported by
/// [`ServerEvent::TransferStarted`].
#[derive(Debug, Clone)]
pub struct TransferInfo {
    /// Identifies the transfer in later events. Assigned in request order,
    /// starting at 1, and unique for the life of one server.
    pub id: u64,
    /// The client's address and port.
    pub peer: SocketAddr,
    /// The file name as the client sent it: relative to the served directory,
    /// or whatever a custom [`Handler`] makes of it.
    ///
    /// Kept verbatim, control characters included. Pass it through
    /// [`single_line`] before writing it to a log or a terminal.
    pub filename: String,
    /// Whether the client is downloading or uploading.
    pub kind: TransferKind,
    /// Size of the transfer in bytes: for a download the file size, or 0 if
    /// the [`Handler`] gave none, and for an upload the size the client
    /// declared with the `tsize` option, or 0 if it declared none.
    pub total_bytes: u64,
    /// Bytes transferred so far. Always 0 here;
    /// [`ServerEvent::TransferProgress`] carries the running count.
    pub transferred: u64,
    /// When the transfer started.
    pub started: Instant,
    /// Whether `total_bytes` is meaningful: for a download whenever the
    /// [`Handler`] gave a size, which [`FsHandler`] always does, and for an
    /// upload only when the client declared a nonzero size. A declared size of
    /// 0, or one that is not a number, counts as none.
    pub size_known: bool,
}

/// Something the server reports while it runs.
///
/// Events are for display only. Dropping the receiver stops them and changes
/// nothing else: the server goes on serving files.
///
/// A transfer starts with [`TransferStarted`](Self::TransferStarted), reports
/// [`TransferProgress`](Self::TransferProgress) as blocks are acknowledged,
/// and ends with [`TransferComplete`](Self::TransferComplete) or
/// [`TransferFailed`](Self::TransferFailed). A request that fails before its
/// transfer starts, for example because the file does not exist, still
/// produces a `TransferFailed`, with an id no `TransferStarted` announced. A
/// request the listener turns away without starting a transfer, because reads
/// or writes are disabled, too many transfers are in progress or the peer
/// already has one, gets no id and produces only a [`Log`](Self::Log) line.
///
/// ```no_run
/// use tftp_rs::server::ServerEvent;
/// use tokio::sync::mpsc;
///
/// async fn show(mut events: mpsc::UnboundedReceiver<ServerEvent>) {
///     while let Some(event) = events.recv().await {
///         match event {
///             ServerEvent::Log(line) => println!("{line}"),
///             ServerEvent::TransferStarted(info) => {
///                 println!("#{} {:?} from {}", info.id, info.kind, info.peer)
///             }
///             ServerEvent::TransferProgress { id, transferred, total_bytes } => {
///                 println!("#{id}: {transferred}/{total_bytes} bytes")
///             }
///             ServerEvent::TransferComplete(id) => println!("#{id} done"),
///             ServerEvent::TransferFailed { id, error } => println!("#{id} failed: {error}"),
///         }
///     }
/// }
/// ```
#[derive(Debug, Clone)]
pub enum ServerEvent {
    /// A human-readable log line, already passed through [`single_line`].
    /// The server also cuts lines longer than 1024 characters, which then end
    /// in `...`; [`single_line`] itself does not shorten anything.
    Log(String),
    /// A transfer has started.
    TransferStarted(TransferInfo),
    /// How far a transfer has got, sent after each acknowledged block or
    /// window.
    TransferProgress {
        /// The transfer, as in [`TransferInfo::id`].
        id: u64,
        /// Bytes transferred so far. This can end above `total_bytes`: a
        /// netascii download counts the encoded bytes it sends, and an upload
        /// can carry more than the client declared with `tsize`.
        transferred: u64,
        /// As in [`TransferInfo::total_bytes`], except that a transfer of
        /// unknown size (an upload with no declared size, or a download the
        /// handler gave no size for) reports `transferred` here.
        total_bytes: u64,
    },
    /// A transfer finished successfully. Carries its id.
    TransferComplete(u64),
    /// A transfer, or a request before its transfer started, failed. A
    /// transfer whose handler panics is reported here too.
    TransferFailed {
        /// The transfer, as in [`TransferInfo::id`].
        id: u64,
        /// What went wrong, for display. Not passed through [`single_line`]:
        /// it can quote the resolved path on the server's filesystem, or the
        /// message from an ERROR packet the client sent.
        error: String,
    },
}

/// Render text as a single line, with control characters escaped.
///
/// Filenames arrive from the network, and a log is read a line at a time. A
/// client asking for a file whose name holds a newline would otherwise end the
/// entry early and have everything after it read as a second, entirely
/// invented entry: a forged request, from a forged address, needing no valid
/// file and no write access. Terminals read control characters as instructions
/// of their own, which is the same problem wearing a different hat.
///
/// Every [`ServerEvent::Log`] this crate emits has already been passed through
/// here. It is public for callers that build log lines of their own from a
/// [`TransferInfo::filename`], which is kept verbatim because it is the name of
/// a file rather than a message about one.
///
/// ```
/// use tftp_rs::server::single_line;
///
/// assert_eq!(single_line("fw.bin"), "fw.bin");
/// assert_eq!(
///     single_line("fw.bin\n10.0.0.9: WRQ \"forged\""),
///     "fw.bin\\n10.0.0.9: WRQ \"forged\"",
/// );
/// assert_eq!(single_line("\u{1b}[2J"), "\\u{001b}[2J");
/// ```
pub fn single_line(text: &str) -> String {
    if !text.contains(|c: char| c.is_control()) {
        return text.to_string();
    }

    let mut out = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{{{:04x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Longest [`ServerEvent::Log`] line this crate emits, in characters.
///
/// Log lines quote what clients sent, a filename or a transfer mode, and one
/// datagram can carry 64 KiB of it. Kept whole, a few thousand such requests
/// would put hundreds of megabytes into the dashboard's history and the log
/// file.
const MAX_LOG_CHARS: usize = 1024;

/// Build a [`ServerEvent::Log`] that is safe to write to a log a line at a time.
fn log_event(message: String) -> ServerEvent {
    let mut line = single_line(&message);
    if let Some((cut, _)) = line.char_indices().nth(MAX_LOG_CHARS) {
        line.truncate(cut);
        line.push_str("...");
    }
    ServerEvent::Log(line)
}

// ---------------------------------------------------------------------------
// Option negotiation helpers
// ---------------------------------------------------------------------------

/// Negotiated transfer parameters.
#[derive(Debug, Clone)]
struct NegotiatedOptions {
    /// Block size for DATA payloads.
    blksize: usize,
    /// Transfer timeout in milliseconds.
    timeout_ms: u64,
    /// Window size (number of DATA packets sent before waiting for ACK).
    windowsize: u16,
    /// Options to send in OACK.
    oack: HashMap<String, String>,
}

/// Negotiate all RFC options from client request.
/// `config` provides the server-side limits.
fn negotiate_options(
    client_options: &HashMap<String, String>,
    config: &ServerConfig,
) -> NegotiatedOptions {
    let mut acked = HashMap::new();
    let mut blksize = BLOCK_SIZE;
    let mut timeout_ms = config.timeout_ms;
    let mut windowsize = DEFAULT_WINDOWSIZE;

    // RFC 2348: blksize option.
    if let Some(val) = client_options.get("blksize")
        && let Ok(requested) = val.parse::<usize>()
        && (MIN_BLKSIZE..=MAX_BLKSIZE).contains(&requested)
    {
        blksize = requested.min(effective_max_blksize(config));
        acked.insert("blksize".to_string(), blksize.to_string());
    }

    // RFC 2349: timeout option (in seconds). It cannot be answered with a
    // smaller value, so one above the configured cap is not acknowledged.
    // One no longer than the server's own timeout is always fine: it only
    // ever shortens how long an unanswered transfer holds its slot.
    if let Some(val) = client_options.get("timeout")
        && let Ok(requested) = val.parse::<u8>()
        && (MIN_TIMEOUT..=MAX_TIMEOUT).contains(&requested)
        && config.max_timeout_secs > 0
        && (requested <= config.max_timeout_secs
            || u64::from(requested) * 1000 <= config.timeout_ms)
    {
        timeout_ms = (requested as u64) * 1000;
        acked.insert("timeout".to_string(), requested.to_string());
    }

    // RFC 7440: windowsize option.
    if let Some(val) = client_options.get("windowsize")
        && let Ok(requested) = val.parse::<u16>()
        && requested >= 1
    {
        let max_win = if config.max_window_size > 0 {
            config.max_window_size
        } else {
            1
        };
        windowsize = requested.min(max_win);
        if windowsize > 1 {
            acked.insert("windowsize".to_string(), windowsize.to_string());
        }
    }

    // tsize option: signal that we should report tsize; the caller fills in the value.
    if client_options.contains_key("tsize") {
        acked.insert("tsize".to_string(), "0".to_string());
    }

    NegotiatedOptions {
        blksize,
        timeout_ms,
        windowsize,
        oack: acked,
    }
}

/// What a transfer negotiated away from the defaults, for its log line: empty,
/// or a bracketed list with a leading space.
fn describe_options(
    blksize: usize,
    windowsize: u16,
    timeout_ms: u64,
    default_timeout_ms: u64,
    is_netascii: bool,
) -> String {
    let mut detail_parts = Vec::new();
    if blksize != BLOCK_SIZE {
        detail_parts.push(format!("blksize={blksize}"));
    }
    if windowsize > 1 {
        detail_parts.push(format!("windowsize={windowsize}"));
    }
    if timeout_ms != default_timeout_ms {
        detail_parts.push(format!("timeout={timeout_ms}ms"));
    }
    if is_netascii {
        detail_parts.push("netascii".to_string());
    }
    if detail_parts.is_empty() {
        String::new()
    } else {
        format!(" [{}]", detail_parts.join(", "))
    }
}

// ---------------------------------------------------------------------------
// Server entry-point
// ---------------------------------------------------------------------------

/// Run the TFTP server on one local address.
///
/// Every transfer socket reuses the listener's local address with an
/// ephemeral port, unless [`ServerConfig::single_port`] keeps transfers on
/// the listener's own socket. Pass an explicit address, and replies are guaranteed to
/// leave from the address the client contacted, which matters on a host with
/// several interfaces. Pass a wildcard such as `0.0.0.0` or `::`, and the
/// transfer sockets are wildcard-bound too, leaving the source address to the
/// operating system.
///
/// Callers that want to refuse wildcard listeners can check with
/// [`validate_bind_addr`] first.
///
/// `tx` carries progress and log events for a caller that wants to display
/// them. It is not part of the transfer path: dropping the receiver stops the
/// events and nothing else, and the server goes on serving files.
///
/// # Shutdown
///
/// Returns `Ok(())` once `shutdown` reads `true`, including when it already
/// does as `run` starts, or once its sender is dropped. Keep the sender alive
/// for as long as the server should run; sending `false` does nothing.
/// Transfers already in progress are not cancelled: each one carries on until
/// it completes or runs out of retries. With [`ServerConfig::single_port`]
/// the port stays in use until the last of them has.
///
/// # Errors
///
/// Fails before serving anything if `config` does not pass
/// [`ServerConfig::validate`] or `bind_addr` cannot be bound, for example
/// because the port is in use or needs privileges. Once serving, it fails if
/// receiving on the listening socket fails 100 times in a row.
///
/// # Example
///
/// ```no_run
/// use tftp_rs::server::{run, ServerConfig};
/// use tokio::sync::{mpsc, watch};
///
/// # async fn example() -> anyhow::Result<()> {
/// let (events, _) = mpsc::unbounded_channel();
/// let (shutdown_tx, shutdown_rx) = watch::channel(false);
/// let server = tokio::spawn(run(
///     "192.0.2.1:69".parse()?,
///     "/srv/tftp".into(),
///     events,
///     shutdown_rx,
///     ServerConfig::default(),
/// ));
///
/// // ... later, stop accepting requests. The send fails only if the server
/// // has already stopped, and `server.await` then reports why.
/// let _ = shutdown_tx.send(true);
/// server.await??;
/// # Ok(())
/// # }
/// ```
pub async fn run(
    bind_addr: SocketAddr,
    dir: PathBuf,
    tx: mpsc::UnboundedSender<ServerEvent>,
    shutdown: tokio::sync::watch::Receiver<bool>,
    config: ServerConfig,
) -> Result<()> {
    run_inner(bind_addr, None, FsHandler::new(dir), tx, shutdown, config).await
}

/// Run the TFTP server on one local address, serving files from `handler`.
///
/// The same as [`run`], except that downloads are read from and uploads
/// written to whatever `handler` provides instead of one directory: a
/// database, an object store, content generated per request.
/// [`run`] is this with an [`FsHandler`].
///
/// [`ServerConfig::enable_read`] and [`ServerConfig::enable_write`] are
/// enforced before the handler is asked. So is
/// [`ServerConfig::max_upload_bytes`] for an upload that declares its size
/// with `tsize`; one that does not is cut off once it grows past the limit,
/// by which point the handler's writer has received the blocks before it.
/// [`ServerConfig::allow_overwrite`] is passed to it in
/// [`WriteRequest::allow_overwrite`], for the handler to apply.
///
/// # Security
///
/// The handler receives every filename exactly as the client sent it. It is
/// up to the handler to decide what a name may refer to: see
/// [`sanitize_path`] for the check [`FsHandler`] applies.
///
/// # Errors
///
/// As for [`run`].
///
/// # Example
///
/// See [`handler`](crate::handler) for a handler that serves from memory.
///
/// ```no_run
/// use tftp_rs::handler::FsHandler;
/// use tftp_rs::server::{run_with_handler, ServerConfig};
/// use tokio::sync::{mpsc, watch};
///
/// # async fn example() -> anyhow::Result<()> {
/// let (events, _) = mpsc::unbounded_channel();
/// let (_shutdown_tx, shutdown_rx) = watch::channel(false);
/// run_with_handler(
///     "192.0.2.1:69".parse()?,
///     FsHandler::new("/srv/tftp"),
///     events,
///     shutdown_rx,
///     ServerConfig::default(),
/// )
/// .await?;
/// # Ok(())
/// # }
/// ```
pub async fn run_with_handler<H: Handler>(
    bind_addr: SocketAddr,
    handler: H,
    tx: mpsc::UnboundedSender<ServerEvent>,
    shutdown: tokio::sync::watch::Receiver<bool>,
    config: ServerConfig,
) -> Result<()> {
    run_inner(bind_addr, None, handler, tx, shutdown, config).await
}

/// Check that a named network interface exists and can be bound on this
/// platform.
///
/// Returns the same error [`run_on_interface`] would, but without opening a
/// socket, so a caller can reject a bad `--interface` before it starts doing
/// real work. On targets other than Linux and macOS this always fails.
pub fn validate_interface(name: &str) -> Result<()> {
    InterfaceBinding::from_name(name).map(|_| ())
}

/// Check that the server could take `bind_addr`, optionally on `interface`.
///
/// Opens and immediately closes the same socket [`run`] and
/// [`run_on_interface`] would, so a caller can report an unusable address up
/// front instead of discovering it once the server is already running in the
/// background. Binding the real listener is a separate step, so the address
/// can still be taken in between.
///
/// The interface is applied to the probe as well. Two servers on different
/// interfaces may legitimately share one address and port, and a probe
/// without the interface would wrongly reject the second one.
///
/// This is not [`validate_bind_addr`], which refuses wildcard addresses. A
/// wildcard address the host can bind passes here.
pub fn probe_bind(bind_addr: SocketAddr, interface: Option<&str>) -> Result<()> {
    let interface = interface.map(InterfaceBinding::from_name).transpose()?;
    bind_raw_udp_socket(bind_addr, interface.as_ref(), None).map(|_| ())
}

/// Run the TFTP server on one local address and one named network interface.
///
/// On Linux, the listener, temporary error sockets, and every transfer socket
/// use `SO_BINDTODEVICE`. On macOS they use `IP_BOUND_IF` or `IPV6_BOUND_IF`.
/// This is intentionally a fail-closed operation: a missing interface or a
/// socket-option failure returns an error and never falls back to an unbound
/// socket.
///
/// A wildcard `bind_addr` is accepted, since the interface binding already
/// scopes the service to one link. Combine it with an explicit address when
/// the source address of replies has to be pinned as well.
///
/// # Privileges
///
/// On Linux, `SO_BINDTODEVICE` needs no capability here. The kernel gates it
/// on `CAP_NET_RAW` in the socket's user namespace only when the socket is
/// already bound to a device (`net/core/sock.c`, `sock_bindtoindex_locked`),
/// and every socket this function binds is freshly created and bound once.
/// Re-binding or clearing an existing device binding would require that
/// capability. Binding the default TFTP port 69 still needs root or
/// `CAP_NET_BIND_SERVICE`, exactly as with [`run`].
///
/// # Platform support
///
/// Linux and macOS only. Other targets return an error.
///
/// # Shutdown and errors
///
/// As for [`run`], plus an error if `interface_name` does not name a current
/// interface or the socket option cannot be applied.
///
/// # Example
///
/// ```no_run
/// use tftp_rs::server::{run_on_interface, validate_interface, ServerConfig};
/// use tokio::sync::{mpsc, watch};
///
/// # async fn example() -> anyhow::Result<()> {
/// // Reject a typo before starting anything.
/// validate_interface("eth0")?;
///
/// let (events, _) = mpsc::unbounded_channel();
/// let (_shutdown_tx, shutdown_rx) = watch::channel(false);
/// run_on_interface(
///     "0.0.0.0:69".parse()?,
///     "eth0",
///     "/srv/tftp".into(),
///     events,
///     shutdown_rx,
///     ServerConfig::default(),
/// )
/// .await?;
/// # Ok(())
/// # }
/// ```
pub async fn run_on_interface(
    bind_addr: SocketAddr,
    interface_name: &str,
    dir: PathBuf,
    tx: mpsc::UnboundedSender<ServerEvent>,
    shutdown: tokio::sync::watch::Receiver<bool>,
    config: ServerConfig,
) -> Result<()> {
    run_on_interface_with_handler(
        bind_addr,
        interface_name,
        FsHandler::new(dir),
        tx,
        shutdown,
        config,
    )
    .await
}

/// Run the TFTP server on one local address and one named network interface,
/// serving files from `handler`.
///
/// [`run_on_interface`] with a [`Handler`] of your own, as
/// [`run_with_handler`] is to [`run`]. Everything said there about the
/// interface binding, and in [`run_with_handler`] about the handler, applies.
pub async fn run_on_interface_with_handler<H: Handler>(
    bind_addr: SocketAddr,
    interface_name: &str,
    handler: H,
    tx: mpsc::UnboundedSender<ServerEvent>,
    shutdown: tokio::sync::watch::Receiver<bool>,
    config: ServerConfig,
) -> Result<()> {
    let interface = InterfaceBinding::from_name(interface_name)?;
    run_inner(bind_addr, Some(interface), handler, tx, shutdown, config).await
}

/// Run the TFTP server on a UDP socket the caller has already bound,
/// serving files from `handler`.
///
/// The server listens for requests on `socket` as it is, instead of binding
/// one itself. That covers what binding by address cannot:
///
/// - **Socket activation.** systemd, or any service manager, binds the port
///   and passes the socket in, so the server never needs the privilege to
///   bind port 69 itself.
/// - **Dropping privileges.** Bind port 69 while privileged, give up the
///   privileges, then serve. Transfers use fresh sockets on unprivileged
///   ephemeral ports, so nothing later needs them back.
/// - **Socket options** the server does not set, applied by the caller
///   before handing the socket over.
///
/// Otherwise the same as [`run_with_handler`]. Each transfer gets its own
/// socket on the listener's local address and an ephemeral port. A socket
/// bound to a network interface keeps that binding, but the transfer
/// sockets are not bound to it: use [`run_on_interface_with_handler`] when
/// they have to be. With [`ServerConfig::single_port`] there are no transfer
/// sockets, and everything goes through `socket`.
///
/// One more difference: [`run_with_handler`] makes a wildcard IPv6 listener
/// (`[::]`) take IPv4 clients too, but that has to be set before the socket
/// is bound, so here it is up to the caller. Whether a `[::]` socket takes
/// IPv4 by default depends on the operating system: Linux and macOS say yes,
/// Windows and the BSDs no.
///
/// The socket is switched to non-blocking mode, which tokio needs.
///
/// # Errors
///
/// Fails before serving anything if `config` does not pass
/// [`ServerConfig::validate`], the socket is not a UDP socket bound to an
/// address, or it cannot be used with tokio. Once serving, as for [`run`].
///
/// # Example
///
/// ```no_run
/// use std::net::UdpSocket;
///
/// use tftp_rs::handler::FsHandler;
/// use tftp_rs::server::{run_with_socket, ServerConfig};
/// use tokio::sync::{mpsc, watch};
///
/// # async fn example() -> anyhow::Result<()> {
/// // Bound here, for instance while still privileged; or, under systemd
/// // socket activation, taken from the file descriptor it passes in.
/// let socket = UdpSocket::bind("192.0.2.1:69")?;
///
/// let (events, _) = mpsc::unbounded_channel();
/// let (_shutdown_tx, shutdown_rx) = watch::channel(false);
/// run_with_socket(
///     socket,
///     FsHandler::new("/srv/tftp"),
///     events,
///     shutdown_rx,
///     ServerConfig::default(),
/// )
/// .await?;
/// # Ok(())
/// # }
/// ```
pub async fn run_with_socket<H: Handler>(
    socket: std::net::UdpSocket,
    handler: H,
    tx: mpsc::UnboundedSender<ServerEvent>,
    shutdown: tokio::sync::watch::Receiver<bool>,
    config: ServerConfig,
) -> Result<()> {
    config.validate()?;
    // An unbound socket reports a wildcard address on port 0 rather than
    // failing, and would wait for requests that can never reach it. A stream
    // socket handed over by mistake would fail every receive.
    let kind = socket2::SockRef::from(&socket)
        .r#type()
        .context("cannot read the socket type")?;
    if kind != socket2::Type::DGRAM {
        return Err(anyhow!("the socket is not a UDP socket"));
    }
    let local_addr = socket
        .local_addr()
        .context("the socket has no local address")?;
    if local_addr.port() == 0 {
        return Err(anyhow!("the socket is not bound to an address"));
    }
    socket
        .set_nonblocking(true)
        .context("cannot make the socket non-blocking")?;
    let sock = UdpSocket::from_std(socket).context("cannot use the socket with tokio")?;
    serve(sock, None, handler, tx, shutdown, config).await
}

async fn run_inner<H: Handler>(
    bind_addr: SocketAddr,
    interface: Option<InterfaceBinding>,
    handler: H,
    tx: mpsc::UnboundedSender<ServerEvent>,
    shutdown: tokio::sync::watch::Receiver<bool>,
    config: ServerConfig,
) -> Result<()> {
    config.validate()?;
    let sock = bind_udp_socket(bind_addr, interface.as_ref(), None)?;
    serve(sock, interface, handler, tx, shutdown, config).await
}

/// Serve requests arriving on the listening socket `sock` until shutdown.
async fn serve<H: Handler>(
    sock: UdpSocket,
    interface: Option<InterfaceBinding>,
    handler: H,
    tx: mpsc::UnboundedSender<ServerEvent>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
    config: ServerConfig,
) -> Result<()> {
    let local_addr = sock
        .local_addr()
        .context("the listening socket has no local address")?;
    let listener_description = match &interface {
        Some(interface) => format!(
            "Listening on {local_addr} via interface {}",
            interface.name()
        ),
        None => format!("Listening on {local_addr}"),
    };
    let _ = tx.send(log_event(listener_description));

    let sock = Arc::new(sock);
    if config.single_port {
        enlarge_listener_buffers(&sock);
        let _ = tx.send(log_event(format!(
            "Single port: transfers stay on port {}",
            local_addr.port()
        )));
    }
    let endpoint = Endpoint {
        local_addr,
        interface,
        shared: config.single_port.then(|| Arc::clone(&sock)),
    };

    let _ = tx.send(log_event(format!(
        "Max negotiable blksize: {}",
        effective_max_blksize(&config)
    )));
    if config.max_window_size > 1 {
        let _ = tx.send(log_event(format!(
            "Max window size: {}",
            config.max_window_size
        )));
    }
    let _ = tx.send(log_event(format!(
        "Default timeout: {}ms",
        config.timeout_ms
    )));

    let handler = Arc::new(handler);
    let config = Arc::new(config);
    // Larger than any UDP payload. Windows reports a datagram that does not
    // fit the buffer as an error instead of truncating it, and a request has
    // to be read whole to be answered at all.
    let mut buf = vec![0u8; LISTENER_BUFFER];
    let mut consecutive_errors = 0u32;
    let mut next_id: u64 = 1;
    let mut malformed_replies = ReplyBudget::new();

    // Track in-progress transfers to reject duplicate requests from the same peer.
    // A std mutex: the lock is never held across an await, and the guard that
    // releases a peer has to take it from `Drop`.
    // In single-port mode it is also how their packets find them.
    let (transfers, mut held_requests) = TransfersInProgress::new();

    // Transfers in progress carry on after this function returns or its
    // future is dropped. Those sharing the listener's socket still need
    // someone to read it for them.
    let handover = config
        .single_port
        .then(|| ListenerHandover::new(Arc::clone(&sock), transfers.clone()));

    // One permit per transfer in flight, released when its task ends.
    let transfer_slots = Arc::new(Semaphore::new(if config.max_concurrent_transfers == 0 {
        Semaphore::MAX_PERMITS
    } else {
        config.max_concurrent_transfers
    }));

    loop {
        tokio::select! {
            result = next_datagram(&sock, &mut held_requests, &mut buf) => {
                let (n, peer) = match result {
                    Ok(received) => {
                        consecutive_errors = 0;
                        received
                    }
                    // Windows reports a client that has gone away on the
                    // socket that last sent to it, which in single-port mode
                    // is this one. That client's transfer times out by
                    // itself, and the others must not be held up for it.
                    Err(e) if config.single_port && is_from_a_gone_client(&e) => continue,
                    // Whatever went wrong usually went wrong for one datagram,
                    // which anyone can send, and returning would stop the
                    // whole service. The pause keeps an error that does repeat
                    // from spinning the loop. One that never clears, from a
                    // socket that is gone, is fatal after all: carrying on
                    // would log a hundred lines a second for ever while
                    // serving nothing and looking alive.
                    Err(e) => {
                        consecutive_errors += 1;
                        if consecutive_errors >= LISTENER_MAX_CONSECUTIVE_ERRORS {
                            return Err(anyhow!(
                                "listener failed {consecutive_errors} times in a row: {e}"
                            ));
                        }
                        let _ = tx.send(log_event(format!("receive error on listener: {e}")));
                        tokio::time::sleep(LISTENER_ERROR_PAUSE).await;
                        continue;
                    }
                };
                if transfers.deliver(peer, &buf[..n]) {
                    continue;
                }
                let pkt = match Packet::from_bytes(&buf[..n]) {
                    Ok(p) => p,
                    Err(e) => {
                        let _ = tx.send(log_event(format!("{peer}: bad packet: {e}")));
                        // Say so, rather than leaving the client to retransmit
                        // an unparsable request until its own timeout. The
                        // budget keeps that from turning a well-known UDP port
                        // into an amplifier: the reply is longer than the two
                        // bytes needed to provoke it, and the source address
                        // is not verified.
                        if malformed_replies.take() {
                            endpoint.send_error(peer, 4, "Illegal TFTP operation").await;
                        }
                        continue;
                    }
                };

                let (kind, filename, mode, options) = match pkt {
                    Packet::RRQ { filename, mode, options } => (TransferKind::Download, filename, mode, options),
                    Packet::WRQ { filename, mode, options } => (TransferKind::Upload, filename, mode, options),
                    // Only the kind is logged. The Debug form of a DATA packet
                    // spells out every payload byte, so one 64 KiB datagram
                    // would become a log line of several hundred kilobytes.
                    other => {
                        let _ = tx.send(log_event(format!(
                            "{peer}: unexpected {} packet on listener",
                            other.kind()
                        )));
                        continue;
                    }
                };
                let (request, enabled, disabled, denied) = match kind {
                    TransferKind::Download => ("RRQ", config.enable_read, "reads disabled", "Read access denied"),
                    TransferKind::Upload => ("WRQ", config.enable_write, "writes disabled", "Write access denied"),
                };

                if !enabled {
                    let _ = tx.send(log_event(format!("{peer}: {request} rejected ({disabled})")));
                    // The same unverified source as a malformed request, and
                    // the same longer-than-the-request reply, so the same
                    // budget applies.
                    if malformed_replies.take() {
                        endpoint.send_error(peer, 2, denied).await;
                    }
                    continue;
                }

                // Take a slot before anything is allocated for this
                // transfer. Turning the request away silently keeps a
                // flood from being answered packet for packet; a real
                // client retransmits and gets in once a slot frees.
                let Ok(slot) = Arc::clone(&transfer_slots).try_acquire_owned() else {
                    let _ = tx.send(log_event(format!("{peer}: {request} refused (too many transfers in progress)")));
                    continue;
                };

                let (inbox_sender, inbox) = if config.single_port {
                    let (sender, inbox) = Inbox::new();
                    (Some(sender), Some(inbox))
                } else {
                    (None, None)
                };
                // Reject duplicate request from same peer.
                let Some(in_progress) = PeerInProgress::claim(&transfers, peer, inbox_sender) else {
                    if transfers.hold(peer, &buf[..n]) {
                        continue;
                    }
                    let _ = tx.send(log_event(format!("{peer}: duplicate {request} ignored (transfer in progress)")));
                    continue;
                };

                let id = next_id;
                next_id += 1;
                let ctx = TransferContext {
                    id,
                    peer,
                    endpoint: endpoint.clone(),
                    inbox,
                    handler: Arc::clone(&handler),
                    tx: tx.clone(),
                    config: Arc::clone(&config),
                };
                let tx2 = tx.clone();
                let running = handover.as_ref().and_then(ListenerHandover::running);
                tokio::spawn(async move {
                    let result = run_catching_panics(async move {
                        match kind {
                            TransferKind::Download => handle_rrq(ctx, &filename, &mode, &options).await,
                            TransferKind::Upload => handle_wrq(ctx, &filename, &mode, &options).await,
                        }
                    })
                    .await;
                    // The slot first: a request held for this client goes
                    // back to the listener with `in_progress`, and needs one.
                    drop(slot);
                    drop(in_progress);
                    drop(running);
                    if let Err(e) = result {
                        let _ = tx2.send(ServerEvent::TransferFailed { id, error: e.to_string() });
                        let _ = tx2.send(log_event(format!("{peer}: {request} error: {e}")));
                    }
                });
            }
            // `wait_for` looks at the current value before waiting, so a
            // receiver that already reads `true` stops the server straight
            // away. A dropped sender ends the wait with an error, which stops
            // it too: nothing could ever signal it otherwise. The guard
            // `wait_for` returns is not `Send`, so it is dropped in here.
            _ = async { shutdown.wait_for(|&stop| stop).await.map(drop) } => {
                let _ = tx.send(log_event("Shutting down".into()));
                break;
            }
        }
    }
    Ok(())
}

/// Leaves a task reading the listener's socket when the server stops, for as
/// long as there are transfers sharing it.
///
/// It does so on drop, so that it makes no difference to them whether the
/// server returned or its future was dropped, as when its task is aborted.
struct ListenerHandover {
    sock: Arc<UdpSocket>,
    transfers: TransfersInProgress,
    runtime: tokio::runtime::Handle,
    /// Every transfer task holds a clone of the sender, so that the receiver
    /// ends once they have. Taken on drop.
    running: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
}

impl ListenerHandover {
    fn new(sock: Arc<UdpSocket>, transfers: TransfersInProgress) -> Self {
        Self {
            sock,
            transfers,
            runtime: tokio::runtime::Handle::current(),
            running: Some(mpsc::channel(1)),
        }
    }

    /// For a transfer task to hold until it ends.
    fn running(&self) -> Option<mpsc::Sender<()>> {
        self.running.as_ref().map(|(running, _)| running.clone())
    }
}

impl Drop for ListenerHandover {
    fn drop(&mut self) {
        let Some((running, mut all_done)) = self.running.take() else {
            return;
        };
        drop(running);
        if all_done.try_recv() == Err(mpsc::error::TryRecvError::Disconnected) {
            return;
        }
        let sock = Arc::clone(&self.sock);
        let transfers = self.transfers.clone();
        self.runtime.spawn(async move {
            tokio::select! {
                () = deliver_only(&sock, &transfers) => {}
                _ = all_done.recv() => {}
            }
        });
    }
}

/// The next datagram for the listener: a request that had to wait for its
/// client's previous transfer to end, or else one from the socket.
async fn next_datagram(
    sock: &UdpSocket,
    held_requests: &mut mpsc::UnboundedReceiver<(Vec<u8>, SocketAddr)>,
    buf: &mut [u8],
) -> std::io::Result<(usize, SocketAddr)> {
    tokio::select! {
        biased;
        Some((request, peer)) = held_requests.recv() => {
            buf[..request.len()].copy_from_slice(&request);
            Ok((request.len(), peer))
        }
        result = sock.recv_from(buf) => result,
    }
}

/// Keep passing packets to the transfers in progress, taking no new requests.
async fn deliver_only(sock: &UdpSocket, transfers: &TransfersInProgress) {
    let mut buf = vec![0u8; LISTENER_BUFFER];
    loop {
        match sock.recv_from(&mut buf).await {
            Ok((n, peer)) => {
                transfers.deliver(peer, &buf[..n]);
            }
            Err(e) if is_from_a_gone_client(&e) => {}
            Err(_) => tokio::time::sleep(LISTENER_ERROR_PAUSE).await,
        }
    }
}

/// Whether a failed receive reports that an earlier reply reached a closed
/// port, rather than anything wrong with the socket.
fn is_from_a_gone_client(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::ConnectionReset
}

/// Run a transfer handler as a task of its own, turning a panic in it into an
/// error.
///
/// Without this a panicking handler would end its task silently: a started
/// transfer would never be reported as finished, and whoever watches the
/// events would show it as running forever.
async fn run_catching_panics<F>(handler: F) -> Result<()>
where
    F: std::future::Future<Output = Result<()>> + Send + 'static,
{
    tokio::spawn(handler)
        .await
        .unwrap_or_else(|e| Err(anyhow!("internal error: {e}")))
}

/// What the client is told when handler code panics: TFTP error 0, which
/// RFC 1350 defines as "not defined, see error message".
const PANIC_REPLY: (u16, &str) = (0, "Internal error");

/// Run `future`, turning a panic while it is polled into an error.
///
/// Handler code runs inside a transfer: [`Handler`] methods, the reader and
/// writer they return, and [`Upload::commit`]. Caught only at the task
/// boundary, by [`run_catching_panics`], a panic there would end the transfer
/// without a word to the client, which would retransmit until its own
/// timeout, and a request it retransmits would start a new transfer that
/// panics again. Caught here, the transfer can still send an ERROR on the
/// socket the client is listening to.
///
/// The future is dropped after a panic and never polled again. Only what it
/// owns goes with it: a reader or writer it borrowed is still dropped
/// afterwards, and a handler's shared state stays in use by other transfers,
/// in whatever condition the panic left it.
///
/// Only the polling is guarded. A [`Handler`] method or [`Upload::commit`]
/// may do work before returning its future, so call it inside an `async`
/// block passed here, not as the argument itself.
async fn catch_panic<F: std::future::Future>(future: F) -> Result<F::Output> {
    let mut future = std::pin::pin!(future);
    std::future::poll_fn(move |cx| {
        let polled =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| future.as_mut().poll(cx)));
        match polled {
            Ok(std::task::Poll::Ready(output)) => std::task::Poll::Ready(Ok(output)),
            Ok(std::task::Poll::Pending) => std::task::Poll::Pending,
            Err(payload) => {
                let message = payload
                    .downcast_ref::<&str>()
                    .map(|s| s.to_string())
                    .or_else(|| payload.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "unknown panic".to_string());
                std::task::Poll::Ready(Err(anyhow!("handler panicked: {message}")))
            }
        }
    })
    .await
}

/// A [`Handler::read`] or [`Handler::write`] result, as [`catch_panic`]
/// returns it, turned into what to tell the client if it failed.
fn request_outcome<T>(
    caught: Result<std::result::Result<T, HandlerError>>,
) -> std::result::Result<T, RequestFailure> {
    match caught {
        Ok(result) => result.map_err(RequestFailure::from),
        Err(panic) => Err(RequestFailure::new(PANIC_REPLY.0, PANIC_REPLY.1, panic)),
    }
}

/// The clients with a transfer in progress and, in single-port mode, where
/// each one's packets go.
#[derive(Clone)]
struct TransfersInProgress {
    peers: Arc<Mutex<HashMap<SocketAddr, Option<InboxSender>>>>,
    /// Where a held request goes once its client's transfer has ended.
    held_requests: mpsc::UnboundedSender<(Vec<u8>, SocketAddr)>,
}

impl TransfersInProgress {
    /// Also returns the receiver for the requests that had to be held.
    fn new() -> (Self, mpsc::UnboundedReceiver<(Vec<u8>, SocketAddr)>) {
        let (held_requests, receiver) = mpsc::unbounded_channel();
        let transfers = Self {
            peers: Arc::default(),
            held_requests,
        };
        (transfers, receiver)
    }

    /// Hold a request from a client with a transfer in progress, if that
    /// transfer may be about to end. See [`NextRequest`].
    fn hold(&self, peer: SocketAddr, request: &[u8]) -> bool {
        match self
            .peers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&peer)
        {
            Some(Some(inbox)) => inbox.hold(request),
            Some(None) => false,
            // The transfer ended since the claim failed.
            None => self.held_requests.send((request.to_vec(), peer)).is_ok(),
        }
    }

    /// Pass a datagram from `peer` to its transfer. Returns `false`, leaving
    /// it to the listener, when there is none sharing the listener's socket,
    /// or when it is a request, which never belongs to a running transfer.
    fn deliver(&self, peer: SocketAddr, datagram: &[u8]) -> bool {
        if matches!(datagram, [0, 1 | 2, ..]) {
            return false;
        }
        let transfers = self.peers.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(Some(inbox)) = transfers.get(&peer) else {
            return false;
        };
        inbox.deliver(datagram);
        true
    }
}

/// A peer's entry among the transfers in progress, released on drop.
///
/// Releasing on drop rather than after the handler returns means a handler
/// that panics still frees the peer. Otherwise every later request from that
/// address would be ignored as a duplicate for as long as the server runs.
struct PeerInProgress {
    transfers: TransfersInProgress,
    peer: SocketAddr,
}

impl PeerInProgress {
    /// Mark `peer` as busy, or return `None` if it already is.
    fn claim(
        transfers: &TransfersInProgress,
        peer: SocketAddr,
        inbox: Option<InboxSender>,
    ) -> Option<Self> {
        match transfers
            .peers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(peer)
        {
            Entry::Occupied(_) => return None,
            Entry::Vacant(entry) => entry.insert(inbox),
        };
        Some(Self {
            transfers: transfers.clone(),
            peer,
        })
    }
}

impl Drop for PeerInProgress {
    fn drop(&mut self) {
        let inbox = self
            .transfers
            .peers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.peer)
            .flatten();
        if let Some(request) = inbox.and_then(|inbox| inbox.held()) {
            // Fails once the server has stopped, and takes no more requests.
            let _ = self.transfers.held_requests.send((request, self.peer));
        }
    }
}

/// A token bucket limiting how often the listener answers a datagram it could
/// not parse.
///
/// Those replies go to an unverified source address and are longer than the
/// request that triggers them, so answering every one turns the server into a
/// reflector. Legitimate clients send one malformed request at most.
struct ReplyBudget {
    tokens: u32,
    refilled_at: Instant,
}

impl ReplyBudget {
    /// Replies allowed in a burst, and restored per second.
    const RATE: u32 = 16;

    fn new() -> Self {
        Self {
            tokens: Self::RATE,
            refilled_at: Instant::now(),
        }
    }

    fn take(&mut self) -> bool {
        let elapsed = self.refilled_at.elapsed();
        if elapsed >= Duration::from_secs(1) {
            let restored = elapsed.as_secs().min(u64::from(Self::RATE)) as u32 * Self::RATE;
            self.tokens = self.tokens.saturating_add(restored).min(Self::RATE);
            self.refilled_at = Instant::now();
        }
        if self.tokens == 0 {
            return false;
        }
        self.tokens -= 1;
        true
    }
}

/// Longest the server will wait after a completed upload for the client to
/// tell it the final acknowledgment went missing.
const MAX_DALLY: Duration = Duration::from_secs(1);

/// Whether a retransmitted block means the client missed the closing ACK.
///
/// A classic transfer can only resend the last block. A windowed one resends
/// from its first unacknowledged block, so any block in the final window says
/// the same thing.
fn is_in_closing_window(block_num: u16, last_block_num: u16, windowsize: u16) -> bool {
    let span = windowsize.max(1);
    (0..span).any(|back| block_num == last_block_num.wrapping_sub(back))
}

/// Whether `name` is the staging file of an upload still in progress: the
/// target name, a transfer id, and `.part`, as in `fw.bin.7.part`.
///
/// A staging file holds a partial upload, or one that is about to be
/// discarded. The TFTP server neither reads nor writes one by that name, and
/// anything else that serves the same directory should not hand it out as a
/// file either.
///
/// The match ignores ASCII case, and trailing dots and spaces. macOS and
/// Windows, and FAT everywhere, ignore case in a name, and Windows drops
/// trailing dots and spaces, so `fw.bin.7.PART` and `fw.bin.7.part.` name the
/// same file as `fw.bin.7.part` there.
///
/// ```
/// use tftp_rs::server::is_upload_staging_name;
///
/// assert!(is_upload_staging_name("fw.bin.7.part"));
/// assert!(is_upload_staging_name("fw.bin.7.PART"));
/// assert!(!is_upload_staging_name("fw.bin"));
/// assert!(!is_upload_staging_name("notes.part"));
/// ```
pub fn is_upload_staging_name(name: &str) -> bool {
    let name = name.trim_end_matches(['.', ' ']);
    let suffix = name.len().saturating_sub(".part".len());
    if !name.as_bytes()[suffix..].eq_ignore_ascii_case(b".part") {
        return false;
    }
    // The suffix is ASCII, so this cuts on a character boundary.
    let rest = &name[..suffix];
    let Some((target, id)) = rest.rsplit_once('.') else {
        return false;
    };
    !target.is_empty() && !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())
}

/// A request that failed before the transfer started, carrying the TFTP error
/// code the client should be told about.
///
/// Without this the client is told nothing at all: it retransmits its request
/// until its own timeout, and the retransmission is swallowed by the
/// duplicate-request guard.
struct RequestFailure {
    code: u16,
    message: &'static str,
    error: anyhow::Error,
}

impl RequestFailure {
    fn new(code: u16, message: &'static str, error: anyhow::Error) -> Self {
        Self {
            code,
            message,
            error,
        }
    }
}

impl From<HandlerError> for RequestFailure {
    fn from(error: HandlerError) -> Self {
        let (code, message) = error.kind().reply();
        Self::new(code, message, error.into_error())
    }
}

/// Tell the client why its request failed, then hand the error back to the
/// caller for logging.
async fn report_failure(
    endpoint: &Endpoint,
    peer: SocketAddr,
    failure: RequestFailure,
) -> anyhow::Error {
    endpoint
        .send_error(peer, failure.code, failure.message)
        .await;
    failure.error
}

// ---------------------------------------------------------------------------
// RRQ handler  (client downloads a file from us)
// ---------------------------------------------------------------------------

async fn handle_rrq<H: Handler>(
    ctx: TransferContext<H>,
    filename: &str,
    mode: &str,
    options: &HashMap<String, String>,
) -> Result<()> {
    let TransferContext {
        id,
        peer,
        endpoint,
        inbox,
        handler,
        tx,
        config,
    } = ctx;
    let config = config.as_ref();

    let request = ReadRequest {
        id,
        peer,
        filename,
        mode,
    };
    let (mut reader, size) =
        match request_outcome(catch_panic(async { handler.read(request).await }).await) {
            Ok(opened) => opened,
            Err(failure) => {
                return Err(report_failure(&endpoint, peer, failure).await);
            }
        };
    let total_bytes = size.unwrap_or(0);

    let is_netascii = mode == "netascii";

    // Negotiate options (blksize, timeout, windowsize, tsize).
    let negotiated = negotiate_options(options, config);
    let blksize = negotiated.blksize;
    let timeout_dur = Duration::from_millis(negotiated.timeout_ms);
    let windowsize = negotiated.windowsize;
    let mut oack_options = negotiated.oack;

    // Fill in tsize if the client requested it.
    //
    // RFC 2349 defines tsize as the size of the transfer, which in netascii is
    // not the size of the file: every LF and every CR becomes two bytes on the
    // wire. Answering with the file size tells the client to expect fewer bytes
    // than will arrive, and a client that sizes a buffer or a flash partition
    // from it, or checks the total when the transfer ends, is misled. The true
    // figure cannot be had without encoding the whole file first, which would
    // mean reading every byte twice for an option that is only advisory, so the
    // option is left unacknowledged instead. RFC 2347 has the client carry on
    // without it.
    //
    // A handler that cannot tell the size in advance leaves it unacknowledged
    // for the same reason.
    if oack_options.contains_key("tsize") {
        match size {
            Some(size) if !is_netascii => {
                oack_options.insert("tsize".to_string(), size.to_string());
            }
            _ => {
                oack_options.remove("tsize");
            }
        }
    }

    let detail_str = describe_options(
        blksize,
        windowsize,
        negotiated.timeout_ms,
        config.timeout_ms,
        is_netascii,
    );

    let size_description = match size {
        Some(size) => format!("{size} bytes"),
        None => "size unknown".to_string(),
    };
    let _ = tx.send(log_event(format!(
        "{peer}: RRQ \"{filename}\" ({size_description}){detail_str}"
    )));
    let _ = tx.send(ServerEvent::TransferStarted(TransferInfo {
        id,
        peer,
        filename: filename.to_string(),
        kind: TransferKind::Download,
        total_bytes,
        transferred: 0,
        started: Instant::now(),
        size_known: size.is_some(),
    }));

    let mut sock = endpoint.transfer_socket(peer, inbox, blksize).await?;
    let mut recv_buf = vec![0u8; MAX_PACKET];
    let max_retries = config.max_retries;

    // Copies of the OACK sent after the first. A client may answer each with
    // ACK 0, and a windowed download takes a repeated ACK 0 for a request to
    // resend its first window, so it needs to know how many to expect.
    let mut oack_copies = 0u32;

    // Send OACK if we have negotiated options, then wait for ACK 0.
    if !oack_options.is_empty() {
        let oack_pkt = Packet::OACK {
            options: oack_options,
        };
        let oack_bytes = oack_pkt.to_bytes();

        let mut retries = 0u32;
        send_resilient(&sock, &oack_bytes).await?;
        let mut deadline = tokio::time::Instant::now() + timeout_dur;
        loop {
            match timeout_at(deadline, sock.recv(&mut recv_buf)).await {
                Ok(Ok(n)) => match Packet::from_bytes(&recv_buf[..n]) {
                    Ok(Packet::ACK { block_num: 0 }) => break,
                    Ok(Packet::ERROR { code, msg }) => {
                        return Err(anyhow!("client error {code}: {msg}"));
                    }
                    // Only a timeout resends, as everywhere else in a
                    // download. Answering stray packets with the OACK would
                    // let them buy copies of it, and every copy is one more
                    // ACK 0 the first window must expect, so enough strays
                    // would have it ignore a real request to resend. They do
                    // not move the deadline, so they cannot hold the
                    // transfer open either.
                    _ => {}
                },
                Ok(Err(e)) => return Err(e.into()),
                Err(_) => {
                    retries += 1;
                    if retries > max_retries {
                        return Err(anyhow!("timeout waiting for OACK acknowledgment"));
                    }
                    send_resilient(&sock, &oack_bytes).await?;
                    oack_copies += 1;
                    deadline = tokio::time::Instant::now() + timeout_dur;
                }
            }
        }
    }

    // What progress is measured against: the size when the handler gave
    // one, otherwise everything so far.
    let report_total = |transferred: u64| size.unwrap_or(transferred);
    let mut block_buf = vec![0u8; blksize];
    let mut block_num: u16 = 1;
    let mut transferred: u64 = 0;
    let mut encoder = if is_netascii {
        Some(NetasciiEncoder::new())
    } else {
        None
    };

    // --- Windowed transfer (RFC 7440) ---
    if windowsize > 1 {
        // Read and send `windowsize` DATA blocks, then wait for ACK.
        // The ACK may acknowledge any block in the window.
        //
        // Late ACKs for the block before the current window that are still
        // expected, one per extra copy of the window that came before it.
        let mut stale_acks = oack_copies;
        loop {
            let mut window: Vec<(u16, Vec<u8>)> = Vec::with_capacity(windowsize as usize);
            let mut last_block = false;

            // Fill the window.
            for _ in 0..windowsize {
                let payload = loaded(
                    &sock,
                    filename,
                    catch_panic(read_next_block(
                        &mut reader,
                        &mut block_buf,
                        blksize,
                        &mut encoder,
                    ))
                    .await,
                )
                .await?;
                let is_last = payload.len() < blksize && !has_encoder_overflow(&encoder);
                window.push((block_num, payload));
                if is_last {
                    last_block = true;
                    break;
                }
                block_num = block_num.wrapping_add(1);
            }

            let window_end = window.last().map(|(bn, _)| *bn).unwrap_or(block_num);

            let mut retries = 0u32;
            // Resends asked for by the client rather than by a timeout. Kept
            // apart from `retries` so that a lossy link still gets the full
            // budget for both, but bounded all the same.
            let mut recoveries = 0u32;
            // Copies of this window sent after the first. A client answers
            // every copy it receives, so each may draw one more ACK after the
            // window has moved on.
            let mut extra_copies = 0u32;

            send_window(&sock, &window).await?;
            // Only a timeout or a request from the client resends, and only
            // progress moves the deadline, so a stream of stray packets can
            // neither multiply the traffic nor hold the transfer open.
            let mut deadline = tokio::time::Instant::now() + timeout_dur;
            loop {
                match timeout_at(deadline, sock.recv(&mut recv_buf)).await {
                    Ok(Ok(n)) => match Packet::from_bytes(&recv_buf[..n]) {
                        Ok(Packet::ACK { block_num: bn }) if bn == window_end => {
                            // Full window acknowledged.
                            let total_payload: u64 =
                                window.iter().map(|(_, p)| p.len() as u64).sum();
                            transferred += total_payload;
                            stale_acks = extra_copies;
                            break;
                        }
                        Ok(Packet::ACK { block_num: bn }) if is_in_window(bn, &window) => {
                            // Partial ACK — remove acknowledged blocks and resend rest.
                            let mut acked_bytes: u64 = 0;
                            while !window.is_empty() && window[0].0 != bn.wrapping_add(1) {
                                let (_, p) = window.remove(0);
                                acked_bytes += p.len() as u64;
                            }
                            transferred += acked_bytes;
                            // The window shrank, so the client did move
                            // forward and both budgets start over.
                            retries = 0;
                            recoveries = 0;
                            stale_acks = extra_copies;
                            extra_copies = 0;
                            send_window(&sock, &window).await?;
                            deadline = tokio::time::Instant::now() + timeout_dur;
                        }
                        // Re-acknowledging the block before this window is how
                        // an RFC 7440 client reports that the window's first
                        // block went missing. It is also what a late ACK looks
                        // like: once a window has been sent twice, the client
                        // answers both copies, and the second answer arrives
                        // after the window has moved on. Taking that one as a
                        // request too would send every window after it twice,
                        // the Sorcerer's Apprentice bug again. So the ACKs the
                        // previous window's extra copies account for are
                        // ignored, and only the rest resend.
                        //
                        // A real request still has to be bounded: nothing in
                        // the window has been acknowledged, so a client
                        // repeating that one number would otherwise have every
                        // block sent back to it for ever, a whole window of
                        // traffic for each four-byte packet.
                        Ok(Packet::ACK { block_num: bn })
                            if Some(bn) == window.first().map(|(b, _)| b.wrapping_sub(1)) =>
                        {
                            if stale_acks > 0 {
                                stale_acks -= 1;
                                continue;
                            }
                            recoveries += 1;
                            if recoveries > max_retries {
                                return Err(anyhow!(
                                    "window ending at block {window_end} was re-requested {max_retries} times without progress"
                                ));
                            }
                            send_window(&sock, &window).await?;
                            extra_copies += 1;
                            deadline = tokio::time::Instant::now() + timeout_dur;
                        }
                        Ok(Packet::ERROR { code, msg }) => {
                            return Err(anyhow!("client error {code}: {msg}"));
                        }
                        // Any other block is outside the conversation
                        // entirely, and is ignored without moving the deadline.
                        _ => {}
                    },
                    Ok(Err(e)) => return Err(e.into()),
                    Err(_) => {
                        retries += 1;
                        if retries > max_retries {
                            return Err(anyhow!("timeout after {max_retries} retries"));
                        }
                        // Resend the entire window.
                        send_window(&sock, &window).await?;
                        extra_copies += 1;
                        deadline = tokio::time::Instant::now() + timeout_dur;
                    }
                }
            }

            let _ = tx.send(ServerEvent::TransferProgress {
                id,
                transferred,
                total_bytes: report_total(transferred),
            });

            if last_block {
                break;
            }
            // No increment here. The fill loop above already advanced
            // block_num past every block it queued, so incrementing again
            // would leave a gap between one window and the next.
        }
    } else {
        // --- Classic single-block transfer ---
        loop {
            let payload = loaded(
                &sock,
                filename,
                catch_panic(read_next_block(
                    &mut reader,
                    &mut block_buf,
                    blksize,
                    &mut encoder,
                ))
                .await,
            )
            .await?;
            let is_last = payload.len() < blksize && !has_encoder_overflow(&encoder);

            let pkt_bytes = encode_data(block_num, &payload);

            let mut retries = 0u32;
            send_resilient(&sock, &pkt_bytes).await?;
            let mut deadline = tokio::time::Instant::now() + timeout_dur;
            loop {
                match timeout_at(deadline, sock.recv(&mut recv_buf)).await {
                    Ok(Ok(n)) => match Packet::from_bytes(&recv_buf[..n]) {
                        Ok(Packet::ACK { block_num: bn }) if bn == block_num => break,
                        Ok(Packet::ERROR { code, msg }) => {
                            return Err(anyhow!("client error {code}: {msg}"));
                        }
                        // Only a timeout resends (RFC 1123 4.2.3.1). A
                        // duplicate ACK for the previous block is what a late
                        // ACK looks like once the block has been resent, and
                        // answering it too would send every block after it
                        // twice for the rest of the transfer. Anything else is
                        // ignored the same way. The deadline is not moved, so
                        // a stream of such packets cannot hold a transfer open.
                        _ => {}
                    },
                    Ok(Err(e)) => return Err(e.into()),
                    Err(_) => {
                        retries += 1;
                        if retries > max_retries {
                            return Err(anyhow!(
                                "no acknowledgment for block {block_num} after {max_retries} retries"
                            ));
                        }
                        send_resilient(&sock, &pkt_bytes).await?;
                        deadline = tokio::time::Instant::now() + timeout_dur;
                    }
                }
            }

            transferred += payload.len() as u64;
            let _ = tx.send(ServerEvent::TransferProgress {
                id,
                transferred,
                total_bytes: report_total(transferred),
            });

            if is_last {
                break;
            }
            block_num = block_num.wrapping_add(1);
        }
    }

    let _ = tx.send(ServerEvent::TransferComplete(id));
    let _ = tx.send(log_event(format!(
        "{peer}: RRQ \"{filename}\" complete ({transferred} bytes transferred)"
    )));
    Ok(())
}

/// Read the next block from a download's source, applying netascii encoding
/// if needed.
async fn read_next_block<R: AsyncRead + Unpin>(
    file: &mut R,
    buf: &mut [u8],
    blksize: usize,
    encoder: &mut Option<NetasciiEncoder>,
) -> std::io::Result<Vec<u8>> {
    if let Some(enc) = encoder {
        // If there's overflow from a previous encode, drain it first.
        if enc.has_overflow() {
            let data = enc.drain_overflow(blksize);
            if data.len() >= blksize {
                return Ok(data);
            }
            // Not enough overflow to fill a block — read more from file.
            let bytes_read = fill_buffer(file, buf).await?;
            if bytes_read == 0 {
                return Ok(data);
            }
            let raw = &buf[..bytes_read];
            let mut encoded = enc.encode(raw, blksize - data.len());
            let mut combined = data;
            combined.append(&mut encoded);
            return Ok(combined);
        }

        let bytes_read = fill_buffer(file, buf).await?;
        if bytes_read == 0 {
            return Ok(Vec::new());
        }
        let raw = &buf[..bytes_read];
        Ok(enc.encode(raw, blksize))
    } else {
        let bytes_read = fill_buffer(file, buf).await?;
        Ok(buf[..bytes_read].to_vec())
    }
}

/// Read until `buf` is full or the source is exhausted.
///
/// A short block is how TFTP signals the end of a transfer, so a single
/// `read` is not enough: a pipe, a character device, or a file being written
/// concurrently can return fewer bytes than asked for with more still to
/// come, and the transfer would be truncated and reported complete.
async fn fill_buffer<R: AsyncRead + Unpin>(file: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let read = file.read(&mut buf[filled..]).await?;
        if read == 0 {
            break;
        }
        filled += read;
    }
    Ok(filled)
}

/// Check if an encoder has pending overflow data.
fn has_encoder_overflow(encoder: &Option<NetasciiEncoder>) -> bool {
    encoder.as_ref().is_some_and(|e| e.has_overflow())
}

/// Send every block still in a download window.
async fn send_window(sock: &TransferSocket, window: &[(u16, Vec<u8>)]) -> Result<()> {
    for (bn, payload) in window {
        send_resilient(sock, &encode_data(*bn, payload)).await?;
    }
    Ok(())
}

/// Whether an upload block lies past the expected one, within one window: a
/// block from beyond one that went missing.
///
/// Block numbers wrap, so being ahead only means anything within half the
/// number space. Further than that, a block is as likely an old one, behind
/// by the rest of the way round, and a window of more than 32767 blocks would
/// otherwise have most already-stored blocks taken for news of a gap.
fn is_beyond_gap(block_num: u16, expected_block: u16, windowsize: u16) -> bool {
    let ahead = block_num.wrapping_sub(expected_block);
    (1..=windowsize.min(i16::MAX as u16)).contains(&ahead)
}

/// Check if a block number is within the current window.
fn is_in_window(bn: u16, window: &[(u16, Vec<u8>)]) -> bool {
    window.iter().any(|(b, _)| *b == bn)
}

// ---------------------------------------------------------------------------
// WRQ handler  (client uploads a file to us)
// ---------------------------------------------------------------------------

async fn handle_wrq<H: Handler>(
    ctx: TransferContext<H>,
    filename: &str,
    mode: &str,
    options: &HashMap<String, String>,
) -> Result<()> {
    let TransferContext {
        id,
        peer,
        endpoint,
        inbox,
        handler,
        tx,
        config,
    } = ctx;
    let config = config.as_ref();

    let is_netascii = mode == "netascii";

    // Negotiate options (blksize, timeout, windowsize).
    let negotiated = negotiate_options(options, config);
    let blksize = negotiated.blksize;
    let timeout_dur = Duration::from_millis(negotiated.timeout_ms);
    let windowsize = negotiated.windowsize;
    let mut oack_options = negotiated.oack;

    // RFC 2349: for a WRQ, echo back the client's tsize value. One that is
    // not a size at all, or does not fit in 64 bits, is left unacknowledged
    // rather than repeated back as if the server had accepted it.
    match options.get("tsize").map(|value| value.parse::<u64>()) {
        Some(Ok(size)) => {
            oack_options.insert("tsize".to_string(), size.to_string());
        }
        Some(Err(_)) => {
            oack_options.remove("tsize");
        }
        None => {}
    }

    let detail_str = describe_options(
        blksize,
        windowsize,
        negotiated.timeout_ms,
        config.timeout_ms,
        is_netascii,
    );

    let _ = tx.send(log_event(format!("{peer}: WRQ \"{filename}\"{detail_str}")));

    // Try to determine expected size from tsize option.
    let expected_size = options
        .get("tsize")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    // What progress is measured against: the declared size when there is
    // one, otherwise everything so far.
    let report_total = |transferred: u64| {
        if expected_size > 0 {
            expected_size
        } else {
            transferred
        }
    };

    // A client that declares its size up front can be turned away before it
    // sends anything. One that does not is stopped mid-transfer instead, by
    // the check on each block below.
    if config.max_upload_bytes > 0 && expected_size > config.max_upload_bytes {
        let failure = RequestFailure::new(
            3,
            "Disk full or allocation exceeded",
            anyhow!(
                "declared size {expected_size} exceeds the {} byte limit",
                config.max_upload_bytes
            ),
        );
        return Err(report_failure(&endpoint, peer, failure).await);
    }

    // Everything that can refuse the upload has to happen before the first
    // acknowledgment. After it the client sends its data to the transfer
    // socket, and an error from anywhere else is one it discards. That
    // includes the handler, which checks the name and prepares somewhere to
    // write to.
    let request = WriteRequest {
        id,
        peer,
        filename,
        mode,
        size: (expected_size > 0).then_some(expected_size),
        allow_overwrite: config.allow_overwrite,
    };
    let mut writer =
        match request_outcome(catch_panic(async { handler.write(request).await }).await) {
            Ok(writer) => writer,
            Err(failure) => {
                return Err(report_failure(&endpoint, peer, failure).await);
            }
        };

    let _ = tx.send(ServerEvent::TransferStarted(TransferInfo {
        id,
        peer,
        filename: filename.to_string(),
        kind: TransferKind::Upload,
        total_bytes: expected_size,
        transferred: 0,
        started: Instant::now(),
        size_known: expected_size > 0,
    }));

    let mut sock = endpoint.transfer_socket(peer, inbox, blksize).await?;
    let mut recv_buf = vec![0u8; MAX_PACKET];
    let max_retries = config.max_retries;

    // Send OACK if we have negotiated options, then wait for first DATA.
    let oack = if !oack_options.is_empty() {
        let oack_pkt = Packet::OACK {
            options: oack_options,
        };
        Some(oack_pkt.to_bytes())
    } else {
        None
    };

    if let Some(ref oack_bytes) = oack {
        send_resilient(&sock, oack_bytes).await?;
    } else {
        // Send ACK 0 to acknowledge the WRQ.
        let ack0 = Packet::ACK { block_num: 0 };
        send_resilient(&sock, &ack0.to_bytes()).await?;
    }

    // What to retransmit while waiting for the client. Until the first block
    // arrives, an OACK must be repeated as an OACK: replying ACK 0 instead
    // would tell the client its options were refused, leaving it on 512-byte
    // blocks while the server still expects the negotiated blksize. The server
    // would then treat block 1 as the final short block and rename a truncated
    // upload as a complete one.
    //
    // The test is whether anything has arrived, not whether the awaited block
    // is number 1. Block numbers are u16 and wrap, so block 1 comes round
    // again every 65536 blocks -- 32 MiB at the default block size -- and
    // repeating the OACK there would restart a client that is halfway through
    // a file, corrupting it.
    let mut received_any = false;
    let reacknowledge = |expected_block: u16, received_any: bool| -> Vec<u8> {
        match &oack {
            Some(oack_bytes) if !received_any => oack_bytes.clone(),
            _ => Packet::ACK {
                block_num: expected_block.wrapping_sub(1),
            }
            .to_bytes(),
        }
    };

    let mut transferred: u64 = 0;
    let mut expected_block: u16 = 1;
    // The block the final ACK covered, which is what a dallying reply repeats.
    let last_block_num: u16;
    let mut decoder = if is_netascii {
        Some(NetasciiDecoder::new())
    } else {
        None
    };

    if windowsize > 1 {
        // --- Windowed WRQ ---
        // Blocks from beyond a gap since the last block that arrived in order.
        let mut beyond_gap = 0u32;
        loop {
            let mut window_data: Vec<(u16, Vec<u8>)> = Vec::new();
            let mut last_block = false;
            let mut retries = 0u32;
            // Only data that moves the transfer on postpones the timeout, so
            // a stream of stray or duplicate packets cannot hold it open.
            let mut deadline = tokio::time::Instant::now() + timeout_dur;

            // Receive up to `windowsize` DATA blocks.
            loop {
                match timeout_at(deadline, sock.recv(&mut recv_buf)).await {
                    Ok(Ok(n)) => {
                        let Ok(pkt) = Packet::from_bytes(&recv_buf[..n]) else {
                            retries += 1;
                            if retries > max_retries {
                                return Err(anyhow!(
                                    "no usable data after {max_retries} unreadable packets"
                                ));
                            }
                            continue;
                        };
                        match pkt {
                            Packet::DATA { block_num, data } if block_num == expected_block => {
                                refuse_oversized_block(&sock, block_num, data.len(), blksize)
                                    .await?;
                                let is_last = data.len() < blksize;
                                window_data.push((block_num, data));
                                received_any = true;
                                // Forward progress: the peer earns a fresh
                                // budget for the rest of this window.
                                retries = 0;
                                beyond_gap = 0;
                                deadline = tokio::time::Instant::now() + timeout_dur;
                                expected_block = expected_block.wrapping_add(1);
                                if is_last {
                                    last_block = true;
                                    break;
                                }
                                if window_data.len() >= windowsize as usize {
                                    break;
                                }
                            }
                            // A block from beyond one that went missing. The
                            // answer is an ACK for the last block stored in
                            // order, which tells the client where to start
                            // again without waiting for the timeout.
                            //
                            // They arrive a burst at a time, so one ACK
                            // answers a window's worth. Answering each would
                            // have the client restart its window once per
                            // packet.
                            Packet::DATA { block_num, .. }
                                if is_beyond_gap(block_num, expected_block, windowsize) =>
                            {
                                if !window_data.is_empty() {
                                    // Store what arrived in order. Its ACK is
                                    // the answer, so the rest of this burst
                                    // starts from one already sent.
                                    beyond_gap = 1;
                                    break;
                                }
                                beyond_gap += 1;
                                if beyond_gap % u32::from(windowsize) == 1 {
                                    send_resilient(
                                        &sock,
                                        &reacknowledge(expected_block, received_any),
                                    )
                                    .await?;
                                }
                            }
                            // Anything else is a block already stored: a
                            // duplicate made by the network, or the client
                            // resending a window whose ACK it never saw. It is
                            // ignored. Answering duplicates sends the client
                            // back to blocks it has already sent again, and
                            // the copies that produces are duplicates in
                            // turn, so one stray packet would double the
                            // traffic for the rest of the upload. A client
                            // that really missed the ACK gets it again when
                            // the deadline passes, which nothing here moves.
                            Packet::DATA { .. } => {}
                            Packet::ERROR { code, msg } => {
                                return Err(anyhow!("client error {code}: {msg}"));
                            }
                            _ => {
                                retries += 1;
                                if retries > max_retries {
                                    return Err(anyhow!(
                                        "no usable data after {max_retries} unexpected packets"
                                    ));
                                }
                            }
                        }
                    }
                    Ok(Err(e)) => return Err(e.into()),
                    Err(_) => {
                        if !window_data.is_empty() {
                            // Got partial window, process what we have.
                            break;
                        }
                        retries += 1;
                        if retries > max_retries {
                            return Err(anyhow!(
                                "timeout waiting for DATA block {}",
                                expected_block
                            ));
                        }
                        send_resilient(&sock, &reacknowledge(expected_block, received_any)).await?;
                        deadline = tokio::time::Instant::now() + timeout_dur;
                    }
                }
            }

            // Write all received data to disk.
            for (_, data) in &window_data {
                let to_write = if let Some(ref mut dec) = decoder {
                    dec.decode(data)
                } else {
                    data.clone()
                };
                stored(
                    &sock,
                    filename,
                    catch_panic(writer.write_all(&to_write)).await,
                )
                .await?;
                transferred += to_write.len() as u64;
                refuse_oversized_upload(&sock, transferred, config.max_upload_bytes).await?;
            }

            // The final ACK waits until the file is in place.
            if last_block {
                last_block_num = expected_block.wrapping_sub(1);
                break;
            }

            // ACK the last block we received.
            if let Some((last_bn, _)) = window_data.last() {
                let ack = Packet::ACK {
                    block_num: *last_bn,
                };
                send_resilient(&sock, &ack.to_bytes()).await?;
            }

            let _ = tx.send(ServerEvent::TransferProgress {
                id,
                transferred,
                total_bytes: report_total(transferred),
            });
        }
    } else {
        // --- Classic single-block WRQ ---
        loop {
            let mut retries = 0u32;
            let data_payload;

            loop {
                match timeout(timeout_dur, sock.recv(&mut recv_buf)).await {
                    Ok(Ok(n)) => {
                        let Ok(pkt) = Packet::from_bytes(&recv_buf[..n]) else {
                            retries += 1;
                            if retries > max_retries {
                                return Err(anyhow!(
                                    "no usable data after {max_retries} unreadable packets"
                                ));
                            }
                            continue;
                        };
                        match pkt {
                            Packet::DATA { block_num, data } if block_num == expected_block => {
                                refuse_oversized_block(&sock, block_num, data.len(), blksize)
                                    .await?;
                                data_payload = data;
                                received_any = true;
                                break;
                            }
                            // Duplicate of previous block – re-ACK it, and
                            // count it against the retry budget.
                            Packet::DATA { block_num, .. }
                                if block_num == expected_block.wrapping_sub(1) =>
                            {
                                retries += 1;
                                if retries > max_retries {
                                    return Err(anyhow!(
                                        "no new data after {max_retries} duplicate blocks"
                                    ));
                                }
                                let ack = Packet::ACK { block_num };
                                send_resilient(&sock, &ack.to_bytes()).await?;
                            }
                            Packet::ERROR { code, msg } => {
                                return Err(anyhow!("client error {code}: {msg}"));
                            }
                            _ => {
                                retries += 1;
                                if retries > max_retries {
                                    return Err(anyhow!(
                                        "no usable data after {max_retries} unexpected packets"
                                    ));
                                }
                            }
                        }
                    }
                    Ok(Err(e)) => return Err(e.into()),
                    Err(_) => {
                        retries += 1;
                        if retries > max_retries {
                            return Err(anyhow!("timeout waiting for DATA block {expected_block}"));
                        }
                        send_resilient(&sock, &reacknowledge(expected_block, received_any)).await?;
                    }
                }
            }

            let is_last = data_payload.len() < blksize;

            // Apply netascii decoding if needed.
            let to_write = if let Some(ref mut dec) = decoder {
                dec.decode(&data_payload)
            } else {
                data_payload
            };

            // Write directly to disk.
            stored(
                &sock,
                filename,
                catch_panic(writer.write_all(&to_write)).await,
            )
            .await?;
            transferred += to_write.len() as u64;
            refuse_oversized_upload(&sock, transferred, config.max_upload_bytes).await?;

            // The final ACK waits until the file is in place.
            if is_last {
                last_block_num = expected_block;
                break;
            }

            // ACK this block.
            let ack = Packet::ACK {
                block_num: expected_block,
            };
            send_resilient(&sock, &ack.to_bytes()).await?;

            let _ = tx.send(ServerEvent::TransferProgress {
                id,
                transferred,
                total_bytes: report_total(transferred),
            });

            expected_block = expected_block.wrapping_add(1);
        }
    }

    // A netascii transfer can end on a CR the decoder is still holding back.
    if let Some(ref mut dec) = decoder {
        let tail = dec.finish();
        if !tail.is_empty() {
            stored(&sock, filename, catch_panic(writer.write_all(&tail)).await).await?;
            transferred += tail.len() as u64;
            refuse_oversized_upload(&sock, transferred, config.max_upload_bytes).await?;
        }
    }

    // Everything up to here can still fail, and the client has to hear about
    // it, so the last block is acknowledged only once the file is in place.
    // An ACK sent earlier tells the client the upload is complete, and after
    // that it stops listening. tokio's write_all hands the data to a
    // background write and returns, so a write that fails, on a full disk
    // for instance, only reports it here.
    //
    // Shutdown rather than flush: it flushes too, and a writer that finishes
    // its output only when told the stream has ended, such as a compressor
    // or a multipart upload, gets to write the rest before the commit.
    stored(&sock, filename, catch_panic(writer.shutdown()).await).await?;
    let committed = match catch_panic(async move { writer.commit().await }).await {
        Ok(result) => result.map_err(|error| (error.kind().reply(), error.into_error())),
        Err(panic) => Err((PANIC_REPLY, panic)),
    };
    if let Err(((code, message), error)) = committed {
        send_transfer_error(&sock, code, message).await;
        return Err(error);
    }

    let final_ack = Packet::ACK {
        block_num: last_block_num,
    }
    .to_bytes();
    // The file is stored whether or not this one gets through. A client that
    // misses it retransmits, and the dally below answers that.
    let _ = send_resilient(&sock, &final_ack).await;
    let _ = tx.send(ServerEvent::TransferProgress {
        id,
        transferred,
        total_bytes: report_total(transferred),
    });

    let _ = tx.send(ServerEvent::TransferComplete(id));
    let _ = tx.send(log_event(format!(
        "{peer}: WRQ \"{filename}\" complete ({transferred} bytes)"
    )));

    // RFC 1350 dallying, after the file is already in place: if the final ACK
    // was lost the client resends and would otherwise report a failure for an
    // upload that arrived intact.
    //
    // The wait is capped rather than using the negotiated timeout, which the
    // client chooses and may set as high as 255 seconds. Until this returns
    // the task, its socket, and this peer's entry in the in-progress set are
    // all still held, so a client could otherwise pin resources for minutes
    // per upload, and its own next request would be turned away as a
    // duplicate.
    let dally_for = timeout_dur.min(MAX_DALLY);
    if let Ok(Ok(n)) = timeout(dally_for, sock.recv(&mut recv_buf)).await
        && matches!(
            Packet::from_bytes(&recv_buf[..n]),
            // A windowed client retransmits from its first unacknowledged
            // block, so anything in the closing window means the same thing:
            // it never saw the last ACK.
            Ok(Packet::DATA { block_num, .. })
                if is_in_closing_window(block_num, last_block_num, windowsize)
        )
    {
        let _ = send_resilient(&sock, &final_ack).await;
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Tell the client on a transfer's own socket that the transfer has failed.
///
/// Once the client has exchanged packets with the transfer socket, RFC 1350
/// has it discard anything arriving from anywhere else, so an error from a
/// fresh socket would be ignored. Delivery is best effort.
async fn send_transfer_error(sock: &TransferSocket, code: u16, message: &str) {
    let error = Packet::ERROR {
        code,
        msg: message.into(),
    };
    let _ = send_resilient(sock, &error.to_bytes()).await;
}

/// Pass a write to an upload's destination through, telling the client when
/// it failed or panicked.
///
/// The error goes out on the transfer's own socket, for the same reason as in
/// [`refuse_oversized_upload`].
async fn stored<T>(
    sock: &TransferSocket,
    filename: &str,
    caught: Result<std::io::Result<T>>,
) -> Result<T> {
    reported(sock, "store", filename, caught).await
}

/// Pass a read from a download's source through, telling the client when it
/// failed or panicked.
///
/// Without this a source that fails mid-transfer, such as a network-backed
/// handler losing its connection, would end the transfer silently and leave
/// the client retransmitting its ACK until its own timeout. The error goes out
/// on the transfer's own socket, as in [`stored`].
async fn loaded<T>(
    sock: &TransferSocket,
    filename: &str,
    caught: Result<std::io::Result<T>>,
) -> Result<T> {
    reported(sock, "read", filename, caught).await
}

/// What [`stored`] and [`loaded`] share.
async fn reported<T>(
    sock: &TransferSocket,
    action: &str,
    filename: &str,
    caught: Result<std::io::Result<T>>,
) -> Result<T> {
    let ((code, reply), error) = match caught {
        Ok(Ok(value)) => return Ok(value),
        Ok(Err(e)) => {
            let error = anyhow!("cannot {action} \"{filename}\": {e}");
            (HandlerError::from(e).kind().reply(), error)
        }
        // Folded into one message rather than added as context: the event
        // and the log line show only the outermost message, and the panic's
        // own is the one worth seeing.
        Err(panic) => (
            PANIC_REPLY,
            anyhow!("cannot {action} \"{filename}\": {panic:#}"),
        ),
    };
    send_transfer_error(sock, code, reply).await;
    Err(error)
}

/// Refuse a DATA block longer than the negotiated block size.
///
/// A full block is exactly `blksize` bytes, and only a shorter one ends the
/// transfer, so a longer one is not a block of this transfer at all.
/// Accepted, it would be stored whole and taken for a full block. The error
/// goes out on the transfer's own socket, as in [`refuse_oversized_upload`].
async fn refuse_oversized_block(
    sock: &TransferSocket,
    block_num: u16,
    len: usize,
    blksize: usize,
) -> Result<()> {
    if len <= blksize {
        return Ok(());
    }
    send_transfer_error(sock, 4, "Illegal TFTP operation").await;
    Err(anyhow!(
        "block {block_num} carries {len} bytes, more than the negotiated {blksize}"
    ))
}

/// Stop an upload that has grown past the configured ceiling.
///
/// The error goes out on the transfer's own socket, because the client is
/// already talking to it and RFC 1350 has it discard anything arriving from
/// anywhere else. Returning an error leaves the caller to clean up the staging
/// file, so nothing oversized is left behind.
async fn refuse_oversized_upload(
    sock: &TransferSocket,
    transferred: u64,
    limit: u64,
) -> Result<()> {
    if limit == 0 || transferred <= limit {
        return Ok(());
    }
    send_transfer_error(sock, 3, "Disk full or allocation exceeded").await;
    Err(anyhow!("upload exceeded the {limit} byte limit"))
}

/// Ensure the requested filename stays inside the served directory.
/// Supports subdirectory paths (e.g. `ios/config/router.cfg`) while
/// rejecting any traversal attempt (`..`) or absolute paths.
///
/// Backslashes count as separators, so Windows-style names work and cannot
/// sneak past the checks. Symlinks are followed: an existing file is returned
/// as its canonical path and must resolve inside `dir`. A file that does not
/// exist yet (an upload) is returned as `dir` joined with the cleaned name,
/// once its deepest existing ancestor is confirmed to be inside `dir`.
///
/// This is the check the TFTP server applies to every request. Use it for
/// anything else that serves the same directory, such as an HTTP server.
///
/// ```
/// use tftp_rs::server::sanitize_path;
///
/// # fn main() -> anyhow::Result<()> {
/// let dir = std::env::temp_dir();
///
/// assert!(sanitize_path(&dir, "../etc/passwd").is_err());
/// assert!(sanitize_path(&dir, "/etc/passwd").is_err());
/// assert!(sanitize_path(&dir, "configs\\..\\..\\secret").is_err());
///
/// let upload = sanitize_path(&dir, "tftp-rs-doc/configs/sw1.cfg")?;
/// assert!(upload.starts_with(&dir));
/// # Ok(())
/// # }
/// ```
pub fn sanitize_path(dir: &Path, filename: &str) -> Result<PathBuf> {
    let normalized = filename.replace('\\', "/");

    // Reject absolute paths.
    if normalized.starts_with('/') {
        return Err(anyhow!("absolute paths are not allowed"));
    }

    // Reject any component that is `..`.
    for component in normalized.split('/') {
        if component == ".." {
            return Err(anyhow!("path traversal is not allowed"));
        }
    }

    // Filter out empty segments and `.` components.
    let clean: PathBuf = normalized
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect();

    if clean.as_os_str().is_empty() {
        return Err(anyhow!("invalid filename"));
    }

    // Only plain names, on every platform. On Windows `C:fw.bin` carries a
    // drive prefix, and joining it would replace `dir` rather than extend
    // it. The containment check below would still catch where it led, but a
    // name like that has no business getting that far.
    if !clean
        .components()
        .all(|component| matches!(component, std::path::Component::Normal(_)))
    {
        return Err(anyhow!("paths must be relative to the served directory"));
    }

    // A colon past the drive letter names an NTFS alternate data stream
    // (`fw.bin:hidden`), which a Windows filename cannot otherwise contain.
    #[cfg(windows)]
    if normalized.contains(':') {
        return Err(anyhow!("alternate data streams are not allowed"));
    }

    let candidate = dir.join(&clean);

    // For existing files, canonicalize and verify containment.
    // For new files (WRQ), verify the deepest existing ancestor is within dir.
    let canonical_dir = dir
        .canonicalize()
        .map_err(|e| anyhow!("cannot canonicalize served directory: {e}"))?;

    if candidate.exists() {
        let canonical = candidate
            .canonicalize()
            .map_err(|e| anyhow!("cannot canonicalize path: {e}"))?;
        if !canonical.starts_with(&canonical_dir) {
            return Err(anyhow!("path escapes served directory"));
        }
        Ok(canonical)
    } else {
        // Walk up until we find an existing ancestor.
        let mut ancestor = candidate.parent();
        while let Some(a) = ancestor {
            if a.exists() {
                let canonical_ancestor = a
                    .canonicalize()
                    .map_err(|e| anyhow!("cannot canonicalize ancestor: {e}"))?;
                if !canonical_ancestor.starts_with(&canonical_dir) {
                    return Err(anyhow!("path escapes served directory"));
                }
                return Ok(candidate);
            }
            ancestor = a.parent();
        }
        Err(anyhow!("path escapes served directory"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_panicking_handler_comes_back_as_an_error() {
        let error = run_catching_panics(async { panic!("handler blew up") })
            .await
            .expect_err("a panic must become an error");
        let message = error.to_string();
        assert!(message.starts_with("internal error:"), "{message}");
        assert!(message.contains("handler blew up"), "{message}");
    }

    #[tokio::test]
    async fn a_handler_result_passes_through_unchanged() {
        run_catching_panics(async { Ok(()) })
            .await
            .expect("success passes through");
        let error = run_catching_panics(async { Err(anyhow!("file not found")) })
            .await
            .expect_err("errors pass through");
        assert_eq!(error.to_string(), "file not found");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn interface_binding_rejects_embedded_nul() {
        let error = InterfaceBinding::from_name("en0\0other")
            .expect_err("network interface names must not contain NUL bytes");
        assert!(error.to_string().contains("NUL byte"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn interface_binding_resolves_macos_loopback() {
        let binding = InterfaceBinding::from_name("lo0").expect("macOS loopback interface");
        assert_eq!(binding.name(), "lo0");
        assert!(binding.index.get() > 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn interface_binding_resolves_linux_loopback() {
        let binding = InterfaceBinding::from_name("lo").expect("Linux loopback interface");
        assert_eq!(binding.name(), "lo");
    }

    #[tokio::test]
    async fn an_inbox_drops_what_does_not_fit_until_it_is_read() {
        let (sender, mut inbox) = Inbox::new();
        let packet = vec![1u8; 1024 - PACKET_OVERHEAD];
        let fits = MIN_TRANSFER_BUFFER / 1024;
        for _ in 0..fits + 10 {
            sender.deliver(&packet);
        }
        assert_eq!(inbox.packets.len(), fits);

        let mut buf = vec![0u8; MAX_PACKET];
        assert_eq!(inbox.recv(&mut buf).await.unwrap(), packet.len());
        sender.deliver(&packet);
        sender.deliver(&packet);
        assert_eq!(inbox.packets.len(), fits, "room for one more, not two");

        inbox.grow(MIN_TRANSFER_BUFFER + 1024);
        sender.deliver(&packet);
        assert_eq!(inbox.packets.len(), fits + 1);
    }

    #[test]
    fn sanitize_simple_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("hello.txt"), b"test").unwrap();
        let result = sanitize_path(dir.path(), "hello.txt").unwrap();
        assert!(result.ends_with("hello.txt"));
    }

    #[test]
    fn sanitize_subdirectory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("sub/deep")).unwrap();
        std::fs::write(dir.path().join("sub/deep/file.cfg"), b"data").unwrap();
        let result = sanitize_path(dir.path(), "sub/deep/file.cfg").unwrap();
        assert!(result.ends_with("sub/deep/file.cfg"));
    }

    #[test]
    fn sanitize_rejects_dotdot() {
        let dir = tempfile::tempdir().unwrap();
        assert!(sanitize_path(dir.path(), "../etc/passwd").is_err());
        assert!(sanitize_path(dir.path(), "sub/../../etc/passwd").is_err());
    }

    #[test]
    fn sanitize_rejects_absolute() {
        let dir = tempfile::tempdir().unwrap();
        assert!(sanitize_path(dir.path(), "/etc/passwd").is_err());
    }

    #[test]
    fn sanitize_normalizes_backslashes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("ios")).unwrap();
        std::fs::write(dir.path().join("ios/config.cfg"), b"data").unwrap();
        let result = sanitize_path(dir.path(), "ios\\config.cfg").unwrap();
        assert!(result.ends_with("ios/config.cfg"));
    }

    #[test]
    fn sanitize_nonexistent_path_within_dir() {
        let dir = tempfile::tempdir().unwrap();
        // New file in a non-existent subdirectory (for WRQ).
        let result = sanitize_path(dir.path(), "new_dir/file.bin").unwrap();
        assert!(result.ends_with("new_dir/file.bin"));
    }

    #[test]
    fn single_line_escapes_what_would_forge_an_entry() {
        assert_eq!(single_line("plain message"), "plain message");
        assert_eq!(single_line("a\n[00:00:00] forged"), "a\\n[00:00:00] forged");
        assert_eq!(single_line("carriage\rreturn"), "carriage\\rreturn");
        assert_eq!(single_line("tab\there"), "tab\\there");
        // An escape sequence a terminal would act on rather than print.
        assert_eq!(single_line("clear\u{1b}[2J"), "clear\\u{001b}[2J");
        // Text outside ASCII is not a control character and is left alone.
        assert_eq!(single_line("firmware-é.bin"), "firmware-é.bin");
    }

    #[test]
    fn staging_names_are_recognised() {
        assert!(is_upload_staging_name("fw.bin.17.part"));
        assert!(is_upload_staging_name("x.1.part"));
        assert!(!is_upload_staging_name("notes.part"));
        assert!(!is_upload_staging_name(".1.part"));
        assert!(!is_upload_staging_name("fw.v2.part"));
        assert!(!is_upload_staging_name("fw.1.part.bin"));
        // What a case-insensitive filesystem, or Windows, takes for the same
        // name.
        assert!(is_upload_staging_name("fw.bin.2.PART"));
        assert!(is_upload_staging_name("fw.bin.2.Part"));
        assert!(is_upload_staging_name("fw.bin.2.part."));
        assert!(is_upload_staging_name("fw.bin.2.part . "));
        assert!(!is_upload_staging_name("part"));
        assert!(!is_upload_staging_name("é.part"));
    }

    #[test]
    fn a_gap_is_only_ever_less_than_half_way_round() {
        // Within the window, across the wrap too.
        assert!(is_beyond_gap(12, 10, 8));
        assert!(is_beyond_gap(2, 65534, 8));
        assert!(!is_beyond_gap(10, 10, 8));
        assert!(!is_beyond_gap(19, 10, 8));
        // A block already stored is behind, never beyond a gap.
        assert!(!is_beyond_gap(9, 10, 8));
        // With a huge window, a block 1000 behind is still behind.
        assert!(!is_beyond_gap(9_000, 10_000, u16::MAX));
        assert!(is_beyond_gap(11_000, 10_000, u16::MAX));
    }

    fn timeout_option(requested: &str, config: &ServerConfig) -> Option<String> {
        let options = HashMap::from([("timeout".to_string(), requested.to_string())]);
        negotiate_options(&options, config).oack.remove("timeout")
    }

    #[test]
    fn a_timeout_above_the_cap_is_not_acknowledged() {
        let config = ServerConfig::default();
        assert_eq!(timeout_option("10", &config).as_deref(), Some("10"));
        assert_eq!(timeout_option("11", &config), None);
        assert_eq!(timeout_option("255", &config), None);

        let options = HashMap::from([("timeout".to_string(), "255".to_string())]);
        assert_eq!(
            negotiate_options(&options, &config).timeout_ms,
            config.timeout_ms
        );

        let generous = ServerConfig {
            max_timeout_secs: 255,
            ..ServerConfig::default()
        };
        assert_eq!(timeout_option("255", &generous).as_deref(), Some("255"));

        let refused = ServerConfig {
            max_timeout_secs: 0,
            ..ServerConfig::default()
        };
        assert_eq!(timeout_option("1", &refused), None);

        // A server timeout above the cap: anything up to it only shortens a
        // transfer's hold, so it is accepted.
        let slow = ServerConfig {
            timeout_ms: 30_000,
            ..ServerConfig::default()
        };
        assert_eq!(timeout_option("15", &slow).as_deref(), Some("15"));
        assert_eq!(timeout_option("30", &slow).as_deref(), Some("30"));
        assert_eq!(timeout_option("31", &slow), None);
        let slow_refused = ServerConfig {
            max_timeout_secs: 0,
            ..slow
        };
        assert_eq!(timeout_option("15", &slow_refused), None);
    }

    #[test]
    fn a_datagram_too_large_is_recognised() {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let (too_large, refused) = (libc::EMSGSIZE, libc::ECONNREFUSED);
        #[cfg(windows)]
        let (too_large, refused) = (10040, 10061);
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        {
            assert!(is_too_large_to_send(&std::io::Error::from_raw_os_error(
                too_large
            )));
            assert!(!is_too_large_to_send(&std::io::Error::from_raw_os_error(
                refused
            )));
        }
        // A full queue is a size limit only on macOS.
        #[cfg(target_os = "macos")]
        assert!(is_too_large_to_send(&std::io::Error::from_raw_os_error(
            libc::ENOBUFS
        )));
        #[cfg(target_os = "linux")]
        assert!(!is_too_large_to_send(&std::io::Error::from_raw_os_error(
            libc::ENOBUFS
        )));
    }

    #[cfg(windows)]
    #[test]
    fn sanitize_rejects_drive_prefixes() {
        let dir = tempfile::tempdir().unwrap();
        assert!(sanitize_path(dir.path(), "C:fw.bin").is_err());
        assert!(sanitize_path(dir.path(), "D:/fw.bin").is_err());
        assert!(sanitize_path(dir.path(), "sub/C:fw.bin").is_err());
        assert!(sanitize_path(dir.path(), "fw.bin:hidden").is_err());
        assert!(sanitize_path(dir.path(), "fw.bin::$DATA").is_err());
    }

    // OpenBSD has no dual-stack sockets: there `[::]` stays IPv6 only.
    #[cfg(not(target_os = "openbsd"))]
    #[test]
    fn an_ipv6_wildcard_takes_ipv4_traffic_too() {
        let wildcard = SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, 0));
        let Ok(udp) = bind_raw_udp_socket(wildcard, None, None) else {
            return; // No IPv6 on this host.
        };
        assert!(!udp.only_v6().expect("IPV6_V6ONLY"));
        let tcp: socket2::Socket = bind_tcp_listener(wildcard, None).expect("listener").into();
        assert!(!tcp.only_v6().expect("IPV6_V6ONLY"));
    }

    #[test]
    fn sanitize_rejects_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert!(sanitize_path(dir.path(), "").is_err());
        assert!(sanitize_path(dir.path(), ".").is_err());
        assert!(sanitize_path(dir.path(), "..").is_err());
    }
}
