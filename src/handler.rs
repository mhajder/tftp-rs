//! Where the server reads downloads from and writes uploads to.
//!
//! The server speaks the protocol; a [`Handler`] supplies the bytes. Every
//! request is handed to it by name, and it answers with something to read
//! from ([`Handler::read`]) or write to ([`Handler::write`]). That source can
//! be anything: a database, an object store, or content generated for the
//! request on the fly.
//!
//! [`FsHandler`] serves one directory and its subdirectories. It is what
//! [`run`](crate::server::run) and
//! [`run_on_interface`](crate::server::run_on_interface) use; pass any other
//! handler to [`run_with_handler`](crate::server::run_with_handler) or
//! [`run_on_interface_with_handler`](crate::server::run_on_interface_with_handler).
//!
//! # Example
//!
//! Serve files from memory, and keep uploads there too:
//!
//! ```
//! use std::collections::HashMap;
//! use std::io::Cursor;
//! use std::pin::Pin;
//! use std::sync::{Arc, Mutex};
//! use std::task::{Context, Poll};
//!
//! use tftp_rs::handler::{Handler, HandlerError, ReadRequest, Upload, WriteRequest};
//! use tokio::io::AsyncWrite;
//!
//! #[derive(Clone, Default)]
//! struct Memory(Arc<Mutex<HashMap<String, Vec<u8>>>>);
//!
//! struct MemoryUpload {
//!     store: Memory,
//!     name: String,
//!     data: Vec<u8>,
//!     allow_overwrite: bool,
//! }
//!
//! impl AsyncWrite for MemoryUpload {
//!     fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
//!         self.get_mut().data.extend_from_slice(buf);
//!         Poll::Ready(Ok(buf.len()))
//!     }
//!     fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
//!         Poll::Ready(Ok(()))
//!     }
//!     fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
//!         Poll::Ready(Ok(()))
//!     }
//! }
//!
//! impl Upload for MemoryUpload {
//!     async fn commit(self) -> Result<(), HandlerError> {
//!         let mut files = self.store.0.lock().unwrap();
//!         // Checked again here: the name may have been taken meanwhile.
//!         if !self.allow_overwrite && files.contains_key(&self.name) {
//!             return Err(HandlerError::already_exists(anyhow::anyhow!("{} exists", self.name)));
//!         }
//!         files.insert(self.name, self.data);
//!         Ok(())
//!     }
//! }
//!
//! impl Handler for Memory {
//!     type Reader = Cursor<Vec<u8>>;
//!     type Writer = MemoryUpload;
//!
//!     async fn read(&self, request: ReadRequest<'_>) -> Result<(Self::Reader, Option<u64>), HandlerError> {
//!         let files = self.0.lock().unwrap();
//!         let data = files
//!             .get(request.filename)
//!             .cloned()
//!             .ok_or_else(|| HandlerError::not_found(anyhow::anyhow!("no such file")))?;
//!         let size = data.len() as u64;
//!         Ok((Cursor::new(data), Some(size)))
//!     }
//!
//!     async fn write(&self, request: WriteRequest<'_>) -> Result<Self::Writer, HandlerError> {
//!         // ServerConfig::allow_overwrite is the handler's to apply.
//!         if !request.allow_overwrite && self.0.lock().unwrap().contains_key(request.filename) {
//!             return Err(HandlerError::already_exists(anyhow::anyhow!("{} exists", request.filename)));
//!         }
//!         Ok(MemoryUpload {
//!             store: self.clone(),
//!             name: request.filename.to_owned(),
//!             data: Vec::new(),
//!             allow_overwrite: request.allow_overwrite,
//!         })
//!     }
//! }
//! ```
//!
//! # Security
//!
//! The filename reaches a handler exactly as the client sent it, and anyone
//! who can reach the server can send any name. [`FsHandler`] keeps every
//! request inside its directory with
//! [`sanitize_path`]; a handler of your own
//! decides for itself what a name may refer to.

use std::fmt;
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use anyhow::anyhow;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::server::{is_upload_staging_name, sanitize_path};

// ---------------------------------------------------------------------------
// The trait
// ---------------------------------------------------------------------------

/// A download request, as given to [`Handler::read`].
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct ReadRequest<'a> {
    /// The transfer, as in [`TransferInfo::id`](crate::server::TransferInfo::id).
    pub id: u64,
    /// The client's address and port.
    pub peer: SocketAddr,
    /// The file name exactly as the client sent it. Nothing has checked it.
    pub filename: &'a str,
    /// The transfer mode, in lower case: `octet` or `netascii`. Mail mode
    /// arrives as `mail`. The server does the netascii conversion, so the
    /// reader always supplies the stored bytes.
    pub mode: &'a str,
}

impl<'a> ReadRequest<'a> {
    /// A request from `peer` for `filename`, in octet mode, as transfer 0.
    ///
    /// The server builds these itself; this is for calling a handler
    /// directly, in its tests for instance. The struct is marked
    /// `#[non_exhaustive]` so that fields can be added later, which rules out
    /// building it with a struct expression outside this crate. Set the
    /// other fields afterwards:
    ///
    /// ```
    /// use tftp_rs::handler::ReadRequest;
    ///
    /// let mut request = ReadRequest::new("192.0.2.7:4000".parse().unwrap(), "boot.cfg");
    /// request.mode = "netascii";
    /// assert_eq!(request.id, 0);
    /// ```
    pub fn new(peer: SocketAddr, filename: &'a str) -> Self {
        Self {
            id: 0,
            peer,
            filename,
            mode: "octet",
        }
    }
}

/// An upload request, as given to [`Handler::write`].
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct WriteRequest<'a> {
    /// The transfer, as in [`TransferInfo::id`](crate::server::TransferInfo::id).
    pub id: u64,
    /// The client's address and port.
    pub peer: SocketAddr,
    /// The file name exactly as the client sent it. Nothing has checked it.
    pub filename: &'a str,
    /// The transfer mode, in lower case: `octet` or `netascii`. Mail mode
    /// arrives as `mail`. The server does the netascii conversion, so the
    /// writer always receives the bytes to store.
    pub mode: &'a str,
    /// The size the client declared with the `tsize` option, if it declared
    /// a nonzero one. Advisory: the upload can turn out larger or smaller.
    /// The server has already refused a declared size above
    /// [`max_upload_bytes`](crate::server::ServerConfig::max_upload_bytes),
    /// and cuts off any upload that grows past it.
    pub size: Option<u64>,
    /// [`ServerConfig::allow_overwrite`](crate::server::ServerConfig::allow_overwrite):
    /// whether an existing file may be replaced. Refuse with
    /// [`ErrorKind::AlreadyExists`] when it is false and the name is taken.
    pub allow_overwrite: bool,
}

impl<'a> WriteRequest<'a> {
    /// A request from `peer` to upload `filename`, in octet mode, as
    /// transfer 0, with no declared size and overwriting allowed (as in
    /// [`ServerConfig::default`](crate::server::ServerConfig::default)).
    ///
    /// As with [`ReadRequest::new`], this is for calling a handler directly;
    /// set the other fields afterwards:
    ///
    /// ```
    /// use tftp_rs::handler::WriteRequest;
    ///
    /// let mut request = WriteRequest::new("192.0.2.7:4000".parse().unwrap(), "fw.bin");
    /// request.size = Some(4096);
    /// request.allow_overwrite = false;
    /// ```
    pub fn new(peer: SocketAddr, filename: &'a str) -> Self {
        Self {
            id: 0,
            peer,
            filename,
            mode: "octet",
            size: None,
            allow_overwrite: true,
        }
    }
}

/// What kind of failure a [`HandlerError`] is. Each one is reported to the
/// client as a TFTP error code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ErrorKind {
    /// No such file. TFTP error 1.
    NotFound,
    /// The request is not allowed, or failed for a reason no other kind
    /// describes. TFTP error 2.
    AccessViolation,
    /// Out of space, or over a quota. TFTP error 3.
    DiskFull,
    /// The upload would replace a file it may not. TFTP error 6.
    AlreadyExists,
    /// The request makes no sense to serve, such as a name that leaves the
    /// served tree. TFTP error 4.
    IllegalOperation,
}

impl ErrorKind {
    /// The TFTP error code and message the client is sent.
    pub(crate) fn reply(self) -> (u16, &'static str) {
        match self {
            Self::NotFound => (1, "File not found"),
            Self::AccessViolation => (2, "Access violation"),
            Self::DiskFull => (3, "Disk full or allocation exceeded"),
            Self::IllegalOperation => (4, "Illegal TFTP operation"),
            Self::AlreadyExists => (6, "File already exists"),
        }
    }
}

/// Why a [`Handler`] turned a request down or could not finish it.
///
/// The [`kind`](Self::kind) decides what the client is told; the error
/// itself is only logged, and reported in
/// [`ServerEvent::TransferFailed`](crate::server::ServerEvent::TransferFailed).
/// The client never sees it, so it can name internal details.
pub struct HandlerError {
    kind: ErrorKind,
    error: anyhow::Error,
}

impl HandlerError {
    /// An error of the given kind.
    pub fn new(kind: ErrorKind, error: impl Into<anyhow::Error>) -> Self {
        Self {
            kind,
            error: error.into(),
        }
    }

    /// [`ErrorKind::NotFound`].
    pub fn not_found(error: impl Into<anyhow::Error>) -> Self {
        Self::new(ErrorKind::NotFound, error)
    }

    /// [`ErrorKind::AccessViolation`].
    pub fn access_violation(error: impl Into<anyhow::Error>) -> Self {
        Self::new(ErrorKind::AccessViolation, error)
    }

    /// [`ErrorKind::DiskFull`].
    pub fn disk_full(error: impl Into<anyhow::Error>) -> Self {
        Self::new(ErrorKind::DiskFull, error)
    }

    /// [`ErrorKind::AlreadyExists`].
    pub fn already_exists(error: impl Into<anyhow::Error>) -> Self {
        Self::new(ErrorKind::AlreadyExists, error)
    }

    /// [`ErrorKind::IllegalOperation`].
    pub fn illegal_operation(error: impl Into<anyhow::Error>) -> Self {
        Self::new(ErrorKind::IllegalOperation, error)
    }

    /// What the client is told.
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// The underlying error.
    pub fn into_error(self) -> anyhow::Error {
        self.error
    }
}

impl fmt::Debug for HandlerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HandlerError")
            .field("kind", &self.kind)
            .field("error", &self.error)
            .finish()
    }
}

impl fmt::Display for HandlerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.error, f)
    }
}

impl std::error::Error for HandlerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.error.source()
    }
}

/// Out of space, over a quota or too large becomes [`ErrorKind::DiskFull`];
/// anything else [`ErrorKind::AccessViolation`].
impl From<std::io::Error> for HandlerError {
    fn from(error: std::io::Error) -> Self {
        let out_of_space = matches!(
            error.kind(),
            std::io::ErrorKind::StorageFull
                | std::io::ErrorKind::QuotaExceeded
                | std::io::ErrorKind::FileTooLarge
        );
        let kind = if out_of_space {
            ErrorKind::DiskFull
        } else {
            ErrorKind::AccessViolation
        };
        Self::new(kind, error)
    }
}

/// An upload in progress, as returned by [`Handler::write`].
///
/// The server writes the received data to it, shuts it down (see
/// [`AsyncWrite::poll_shutdown`], which also flushes), and then calls
/// [`commit`](Self::commit). An upload that fails or is abandoned is dropped
/// without a commit, and should leave nothing behind.
///
/// A write error, or one from the shutdown, ends the transfer and is
/// reported to the client as in `From<std::io::Error> for HandlerError`.
pub trait Upload: AsyncWrite + Unpin + Send + 'static {
    /// Make the finished upload visible under its name.
    ///
    /// The client's last block is acknowledged only once this succeeds; until
    /// then it is still listening and is told about an error. Return
    /// [`ErrorKind::AlreadyExists`] if the name was taken in the meantime and
    /// may not be replaced.
    fn commit(self) -> impl Future<Output = Result<(), HandlerError>> + Send;
}

/// Where the server reads downloads from and writes uploads to.
///
/// One handler serves every transfer, several at once, so it is shared
/// behind an `Arc` and its methods take `&self`. The server calls them before
/// it accepts a request: an error refuses the request, and the client is told
/// why.
///
/// The server puts no time limit on the handler: not on [`read`](Self::read)
/// or [`write`](Self::write), not on reads from the reader or writes to the
/// writer, and not on [`Upload::commit`]. A transfer waiting on one keeps its
/// slot in
/// [`max_concurrent_transfers`](crate::server::ServerConfig::max_concurrent_transfers)
/// for as long as it waits, so a handler backed by a network service should
/// time out its own calls and return an error instead of waiting forever.
pub trait Handler: Send + Sync + 'static {
    /// The data of one download.
    type Reader: AsyncRead + Unpin + Send + 'static;
    /// One upload in progress.
    type Writer: Upload;

    /// Open `request.filename` for a download.
    ///
    /// Return its size if known. It answers the `tsize` option and measures
    /// progress; with `None` the option goes unacknowledged and progress is
    /// reported without a total. A download ends when the reader does, so the
    /// size has to be exact when given. A read error ends the transfer and is
    /// reported to the client as in `From<std::io::Error> for HandlerError`.
    fn read(
        &self,
        request: ReadRequest<'_>,
    ) -> impl Future<Output = Result<(Self::Reader, Option<u64>), HandlerError>> + Send;

    /// Start an upload to `request.filename`.
    fn write(
        &self,
        request: WriteRequest<'_>,
    ) -> impl Future<Output = Result<Self::Writer, HandlerError>> + Send;
}

// ---------------------------------------------------------------------------
// Serving a directory
// ---------------------------------------------------------------------------

/// Serves one directory and its subdirectories.
///
/// Every name goes through [`sanitize_path`], so a request cannot leave the
/// directory. An upload is written under a staging name (see
/// [`is_upload_staging_name`]), and appears under its own name only once it
/// is complete. Missing subdirectories are created for it. A staging file is
/// neither served nor written to by its own name.
#[derive(Debug, Clone)]
pub struct FsHandler {
    dir: Arc<PathBuf>,
}

impl FsHandler {
    /// Serve `dir`.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: Arc::new(dir.into()),
        }
    }

    /// The directory being served.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// [`sanitize_path`] on the blocking pool.
    ///
    /// Resolving a path canonicalizes it and probes the filesystem, which can
    /// stall on a slow or network-mounted directory. Run on the async worker,
    /// that stall would hold up every transfer and the listener sharing it.
    async fn resolve(&self, filename: &str) -> Result<PathBuf, HandlerError> {
        let dir = Arc::clone(&self.dir);
        let filename = filename.to_owned();
        tokio::task::spawn_blocking(move || sanitize_path(&dir, &filename))
            .await
            .map_err(|e| anyhow!("path resolution did not complete: {e}"))
            .and_then(|resolved| resolved)
            .map_err(HandlerError::illegal_operation)
    }
}

impl Handler for FsHandler {
    type Reader = tokio::fs::File;
    type Writer = FsUpload;

    async fn read(
        &self,
        request: ReadRequest<'_>,
    ) -> Result<(Self::Reader, Option<u64>), HandlerError> {
        let path = self.resolve(request.filename).await?;
        // Half of an upload still being written, or one about to be thrown
        // away. Not a file, whatever it holds right now.
        if is_staging_path(&path) {
            return Err(HandlerError::not_found(anyhow!(
                "upload in progress: {}",
                path.display()
            )));
        }
        let metadata = tokio::fs::metadata(&path)
            .await
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => {
                    HandlerError::not_found(anyhow!("file not found: {}", path.display()))
                }
                std::io::ErrorKind::PermissionDenied => {
                    HandlerError::access_violation(anyhow!("permission denied: {}", path.display()))
                }
                _ => HandlerError::access_violation(anyhow!("cannot read {}: {e}", path.display())),
            })?;
        // A directory has metadata like any other entry, and opening one
        // succeeds. The first read is what fails, by which point the request
        // has been accepted and there is no longer anywhere to report it: the
        // client is left retransmitting into silence until its own timeout.
        // The same goes for a device node or a socket. Only a regular file can
        // be streamed as blocks.
        if !metadata.is_file() {
            return Err(HandlerError::not_found(anyhow!(
                "not a regular file: {}",
                path.display()
            )));
        }
        let file = tokio::fs::File::open(&path).await.map_err(|e| {
            HandlerError::access_violation(anyhow!("cannot open {}: {e}", path.display()))
        })?;
        // The check above has to come before the open, which blocks on a
        // FIFO. The size and type that count are those of what was opened:
        // the entry can be replaced between the two, and a size taken from
        // the path would then answer tsize for a different file.
        let opened = file.metadata().await.map_err(|e| {
            HandlerError::access_violation(anyhow!("cannot read {}: {e}", path.display()))
        })?;
        if !opened.is_file() {
            return Err(HandlerError::not_found(anyhow!(
                "not a regular file: {}",
                path.display()
            )));
        }
        Ok((file, Some(opened.len())))
    }

    async fn write(&self, request: WriteRequest<'_>) -> Result<Self::Writer, HandlerError> {
        let path = self.resolve(request.filename).await?;

        // A staging name belongs to the upload that created it. Transfer ids
        // are handed out in sequence, so the name of another client's upload
        // in progress is easy to guess. Written to, it would have that upload
        // promote whatever this one sent and tell its client it succeeded, and
        // an upload that later failed would delete what this one stored there.
        if is_staging_path(&path) {
            return Err(HandlerError::access_violation(anyhow!(
                "refusing to write over a staging name: {}",
                path.display()
            )));
        }

        // A directory, a device node or a socket cannot be replaced by the
        // rename that promotes a finished upload. Left to be discovered at that
        // point, the client has already sent the whole file and had every block
        // acknowledged, so it is told the upload arrived and only the server
        // ever learns it did not. The target has to be ruled out before the
        // first acknowledgment.
        if let Ok(metadata) = tokio::fs::metadata(&path).await
            && !metadata.is_file()
        {
            return Err(HandlerError::access_violation(anyhow!(
                "not a regular file: {}",
                path.display()
            )));
        }

        // Overwrite protection. Checked again, atomically, at commit.
        if !request.allow_overwrite && tokio::fs::try_exists(&path).await.unwrap_or(false) {
            return Err(HandlerError::already_exists(anyhow!(
                "file already exists: {}",
                path.display()
            )));
        }

        // Write to a temporary ".part" file so that incomplete uploads are
        // never mistaken for valid files. On commit it is renamed to the real
        // path; otherwise it is removed when `staging` drops.
        let staged_at = part_path(&path, request.id);
        // Ensure parent directories exist for subdirectory uploads.
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|e| {
                let message = anyhow!("cannot create {}: {e}", parent.display());
                HandlerError::new(HandlerError::from(e).kind(), message)
            })?;
        }
        let file = tokio::fs::File::create(&staged_at).await.map_err(|e| {
            let message = anyhow!("cannot create {}: {e}", staged_at.display());
            HandlerError::new(HandlerError::from(e).kind(), message)
        })?;

        Ok(FsUpload {
            file,
            staging: StagingFile::new(staged_at),
            path,
            allow_overwrite: request.allow_overwrite,
        })
    }
}

/// An upload [`FsHandler`] is writing: a staging file, renamed into place on
/// [`commit`](Upload::commit) and removed if dropped before then.
#[derive(Debug)]
pub struct FsUpload {
    file: tokio::fs::File,
    staging: StagingFile,
    path: PathBuf,
    allow_overwrite: bool,
}

impl AsyncWrite for FsUpload {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.get_mut().file).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().file).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().file).poll_shutdown(cx)
    }
}

impl Upload for FsUpload {
    async fn commit(self) -> Result<(), HandlerError> {
        let FsUpload {
            file,
            mut staging,
            path,
            allow_overwrite,
        } = self;
        drop(file);
        let stored = |e: std::io::Error| {
            let message = anyhow!("cannot store {}: {e}", path.display());
            HandlerError::new(HandlerError::from(e).kind(), message)
        };
        let exists =
            || HandlerError::already_exists(anyhow!("file already exists: {}", path.display()));

        // Atomically promote the completed .part file to its final name.
        if allow_overwrite {
            tokio::fs::rename(&staging.path, &path)
                .await
                .map_err(stored)?;
            staging.promoted();
            return Ok(());
        }

        // rename() replaces the destination, which would silently overwrite a
        // file that appeared while this upload was running. Linking fails if
        // the destination exists, so the check and the create are one step.
        // Both paths sit in the same directory, so the link cannot cross a
        // filesystem boundary.
        match tokio::fs::hard_link(&staging.path, &path).await {
            Ok(()) => {
                // The upload is in place under its own name, and dropping the
                // staging file now removes the other link to it.
                drop(staging);
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(exists()),
            Err(_) => {
                // FAT, exFAT, many SMB mounts and some container volume
                // drivers have no hard links. Refusing to promote there would
                // make every upload fail on them, so fall back to a rename and
                // accept that the existence check is no longer atomic.
                if tokio::fs::try_exists(&path).await.unwrap_or(false) {
                    return Err(exists());
                }
                tokio::fs::rename(&staging.path, &path)
                    .await
                    .map_err(stored)?;
                staging.promoted();
                Ok(())
            }
        }
    }
}

/// The staging name an upload to `path` is written under: the target name,
/// the transfer id, and `.part`.
///
/// The transfer id is part of the name so that two clients uploading the same
/// filename at once cannot interleave their writes into one file, and so that
/// a `.part` left behind by a killed server never blocks that filename again.
fn part_path(path: &Path, id: u64) -> PathBuf {
    let mut staged = path.as_os_str().to_owned();
    staged.push(format!(".{id}.part"));
    PathBuf::from(staged)
}

/// An upload's staging file, removed when this is dropped.
///
/// The upload holds it, because only the upload knows the path it actually
/// created. Working the path out again afterwards from the filename can give
/// a different answer, for instance once a symlink has appeared at the
/// target, and would leave the staging file behind. Dropping covers every way
/// out of the transfer, an early return as much as a panic.
///
/// Once the upload has been renamed into place the guard is disarmed with
/// [`StagingFile::promoted`]. The staging name is free again from then on,
/// and whatever appears under it is no longer this transfer's to remove.
#[derive(Debug)]
struct StagingFile {
    path: PathBuf,
    promoted: bool,
}

impl StagingFile {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            promoted: false,
        }
    }

    fn promoted(&mut self) {
        self.promoted = true;
    }
}

impl Drop for StagingFile {
    fn drop(&mut self) {
        if !self.promoted {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Whether `path` names an upload's staging file. See [`is_upload_staging_name`].
fn is_staging_path(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| is_upload_staging_name(&name.to_string_lossy()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staging_names_are_recognised() {
        let staged = part_path(Path::new("fw.bin"), 17);
        assert!(is_staging_path(&staged));
    }

    #[test]
    fn every_error_kind_has_its_tftp_code() {
        let cases = [
            (HandlerError::not_found(anyhow!("a")), 1),
            (HandlerError::access_violation(anyhow!("b")), 2),
            (HandlerError::disk_full(anyhow!("c")), 3),
            (HandlerError::illegal_operation(anyhow!("d")), 4),
            (HandlerError::already_exists(anyhow!("e")), 6),
        ];
        for (error, code) in cases {
            assert_eq!(error.kind().reply().0, code, "{error:?}");
        }
    }

    #[test]
    fn a_handler_error_shows_its_cause() {
        let io = std::io::Error::other("disk on fire");
        let error = HandlerError::new(
            ErrorKind::AccessViolation,
            anyhow::Error::new(io).context("cannot store fw.bin"),
        );
        assert_eq!(error.to_string(), "cannot store fw.bin");
        assert!(format!("{error:?}").contains("AccessViolation"));
        let source = std::error::Error::source(&error).expect("source");
        assert_eq!(source.to_string(), "disk on fire");
        assert_eq!(error.into_error().root_cause().to_string(), "disk on fire");
    }

    fn peer() -> SocketAddr {
        "192.0.2.7:4000".parse().unwrap()
    }

    async fn upload(
        handler: &FsHandler,
        name: &str,
        id: u64,
        overwrite: bool,
    ) -> Result<FsUpload, HandlerError> {
        let mut request = WriteRequest::new(peer(), name);
        request.id = id;
        request.allow_overwrite = overwrite;
        handler.write(request).await
    }

    #[tokio::test]
    async fn fs_reads_refuse_what_is_not_a_servable_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("fw.bin.3.part"), b"half").unwrap();
        let handler = FsHandler::new(dir.path());
        assert_eq!(handler.dir(), dir.path());

        for (name, kind) in [
            ("missing.bin", ErrorKind::NotFound),
            ("sub", ErrorKind::NotFound),
            ("fw.bin.3.part", ErrorKind::NotFound),
            ("../outside", ErrorKind::IllegalOperation),
        ] {
            let error = handler
                .read(ReadRequest::new(peer(), name))
                .await
                .expect_err(name);
            assert_eq!(error.kind(), kind, "{name}: {error}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fs_reads_report_an_unreadable_file_as_an_access_violation() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.bin");
        std::fs::write(&path, b"x").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads it anyway, and then there is nothing to test.
        if std::fs::File::open(&path).is_ok() {
            return;
        }
        let error = FsHandler::new(dir.path())
            .read(ReadRequest::new(peer(), "secret.bin"))
            .await
            .expect_err("unreadable");
        assert_eq!(error.kind(), ErrorKind::AccessViolation, "{error}");
    }

    #[tokio::test]
    async fn fs_writes_refuse_targets_they_could_not_promote() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("taken.bin"), b"old").unwrap();
        let handler = FsHandler::new(dir.path());

        for (name, overwrite, kind) in [
            ("fw.bin.9.part", true, ErrorKind::AccessViolation),
            ("sub", true, ErrorKind::AccessViolation),
            ("taken.bin", false, ErrorKind::AlreadyExists),
            ("../outside", true, ErrorKind::IllegalOperation),
        ] {
            let error = upload(&handler, name, 1, overwrite).await.expect_err(name);
            assert_eq!(error.kind(), kind, "{name}: {error}");
        }
        assert_eq!(std::fs::read(dir.path().join("taken.bin")).unwrap(), b"old");
    }

    #[tokio::test]
    async fn a_file_that_appears_during_an_upload_is_not_overwritten() {
        use tokio::io::AsyncWriteExt;
        let dir = tempfile::tempdir().unwrap();
        let handler = FsHandler::new(dir.path());

        let mut writer = upload(&handler, "race.bin", 4, false)
            .await
            .expect("upload starts");
        writer.write_all(b"mine").await.unwrap();
        writer.shutdown().await.unwrap();
        // Someone else gets there first.
        std::fs::write(dir.path().join("race.bin"), b"theirs").unwrap();

        let error = writer.commit().await.expect_err("name taken meanwhile");
        assert_eq!(error.kind(), ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read(dir.path().join("race.bin")).unwrap(),
            b"theirs"
        );
        assert!(
            !dir.path().join("race.bin.4.part").exists(),
            "staging file left behind"
        );
    }

    #[tokio::test]
    async fn an_abandoned_upload_leaves_nothing_behind() {
        use tokio::io::AsyncWriteExt;
        let dir = tempfile::tempdir().unwrap();
        let handler = FsHandler::new(dir.path());
        let mut writer = upload(&handler, "deep/new/fw.bin", 5, true)
            .await
            .expect("upload starts");
        writer.write_all(b"partial").await.unwrap();
        writer.flush().await.unwrap();
        assert!(dir.path().join("deep/new/fw.bin.5.part").exists());
        drop(writer);
        assert!(!dir.path().join("deep/new/fw.bin.5.part").exists());
        assert!(!dir.path().join("deep/new/fw.bin").exists());
    }

    #[tokio::test]
    async fn an_upload_replaces_a_file_when_allowed() {
        use tokio::io::AsyncWriteExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("cfg.txt"), b"old").unwrap();
        let handler = FsHandler::new(dir.path());
        let mut writer = upload(&handler, "cfg.txt", 6, true)
            .await
            .expect("upload starts");
        writer.write_all(b"new").await.unwrap();
        writer.shutdown().await.unwrap();
        writer.commit().await.expect("commit");
        assert_eq!(std::fs::read(dir.path().join("cfg.txt")).unwrap(), b"new");
        assert!(!dir.path().join("cfg.txt.6.part").exists());
    }

    #[test]
    fn io_errors_map_to_tftp_codes() {
        let full = std::io::Error::from(std::io::ErrorKind::StorageFull);
        assert_eq!(HandlerError::from(full).kind(), ErrorKind::DiskFull);
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert_eq!(
            HandlerError::from(denied).kind(),
            ErrorKind::AccessViolation
        );
    }
}
