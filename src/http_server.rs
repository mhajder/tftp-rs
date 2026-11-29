use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{Method, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::{mpsc, watch};
use tokio_util::io::ReaderStream;

use tftp_rs::server::{ServerEvent, is_upload_staging_name, sanitize_path, single_line};

use crate::ui::{human_bytes, sort_dirs_first};

struct HttpState {
    dir: PathBuf,
    tx: mpsc::UnboundedSender<ServerEvent>,
}

/// Serve `dir` over HTTP on an already-bound listener.
///
/// The caller binds, so a port conflict is reported before the dashboard
/// takes the terminal rather than as a log line behind it. `interface` is
/// only used for the log message; scoping already happened at bind time.
pub async fn run(
    listener: std::net::TcpListener,
    interface: Option<String>,
    dir: PathBuf,
    tx: mpsc::UnboundedSender<ServerEvent>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let state = Arc::new(HttpState {
        dir,
        tx: tx.clone(),
    });

    let app = Router::new()
        .fallback(serve_path)
        .with_state(state)
        .into_make_service_with_connect_info::<SocketAddr>();

    let addr = listener.local_addr()?;
    let listener = tokio::net::TcpListener::from_std(listener)?;
    tx.send(ServerEvent::Log(match interface.as_deref() {
        Some(interface) => format!("HTTP server listening on {addr} via interface {interface}"),
        None => format!("HTTP server listening on {addr}"),
    }))?;

    axum::serve(listener, app)
        // Only `true` stops the server, as in `server::run`. `changed` would
        // also fire on a `false`, and would wait for ever on a `true` this
        // receiver had already seen. A dropped sender ends the wait too. The
        // guard `wait_for` returns is not `Send`, so it is dropped in here.
        .with_graceful_shutdown(async move {
            let _ = shutdown.wait_for(|&stop| stop).await.map(drop);
        })
        .await?;

    Ok(())
}

async fn serve_path(
    State(state): State<Arc<HttpState>>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    request: Request,
) -> Response {
    let uri_path = percent_decode(request.uri().path());
    let stripped = uri_path.trim_start_matches('/');

    // The request path is decoded above, so %0A is a real newline by now and
    // would split this entry in two in the log file.
    let method = request.method().clone();
    let range = request
        .headers()
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let if_range = request
        .headers()
        .get(header::IF_RANGE)
        .map(|value| value.to_str().map(str::to_owned));
    let _ = state.tx.send(ServerEvent::Log(single_line(&format!(
        "{addr}: HTTP {method} /{stripped}"
    ))));

    // Read-only: anything other than fetching is refused rather than answered
    // as a GET. hyper drops the body of a HEAD response by itself.
    if method != Method::GET && method != Method::HEAD {
        return (
            StatusCode::METHOD_NOT_ALLOWED,
            [(header::ALLOW, "GET, HEAD")],
            "Method not allowed",
        )
            .into_response();
    }

    // Root directory listing.
    if stripped.is_empty() {
        return listing_response(state.dir.clone(), "/".to_string()).await;
    }

    // Try to resolve the path using the same sanitization as TFTP. Path
    // resolution touches the filesystem, so it goes to the blocking pool
    // rather than stalling a worker shared with the TFTP server.
    let dir = state.dir.clone();
    let name = stripped.to_string();
    let Ok(Ok(resolved)) = tokio::task::spawn_blocking(move || sanitize_path(&dir, &name)).await
    else {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    };

    let Ok(metadata) = tokio::fs::metadata(&resolved).await else {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    };

    // A TFTP upload still in progress: what is there now is not the file. A
    // directory by such a name is only a directory, and the listing shows it.
    if metadata.is_file()
        && resolved
            .file_name()
            .is_some_and(|name| is_upload_staging_name(&name.to_string_lossy()))
    {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    }

    if metadata.is_dir() {
        listing_response(resolved, uri_path.clone()).await
    } else if metadata.is_file() {
        let ct = content_type_for(&resolved);
        let filename = resolved
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        // The served directory is writable over TFTP, so an uploaded .html or
        // .svg rendered inline would run as script on this origin. Anything
        // active is handed over as a download instead.
        let disposition = if is_active_content(ct) {
            "attachment".to_string()
        } else {
            format!("inline; filename=\"{}\"", sanitize_filename(&filename))
        };

        // Stream the file instead of loading it all into memory.
        let mut file = match tokio::fs::File::open(&resolved).await {
            Ok(f) => f,
            Err(_) => {
                return (StatusCode::INTERNAL_SERVER_ERROR, "Failed to read file").into_response();
            }
        };
        // The length is taken from the open file and the body is held to it.
        // The file can be replaced or grow at any moment, and a body longer
        // than the content-length already sent makes hyper abort the response.
        let Ok(file_metadata) = file.metadata().await else {
            return (StatusCode::INTERNAL_SERVER_ERROR, "Failed to read file").into_response();
        };
        let file_size = file_metadata.len();
        // Without a validator a client resuming a download cannot tell that
        // the file was replaced over TFTP in between, and would splice the
        // tail of the new file onto the head of the old one.
        let etag = entity_tag(&file_metadata);
        // A conditional range is honoured only when the validator it names
        // is this file's, compared strongly; otherwise the whole file goes
        // out, as RFC 9110 section 13.1.5 has it.
        let range = match if_range {
            None => range,
            Some(Ok(value)) if etag.as_deref() == Some(value.trim()) => range,
            Some(_) => None,
        };

        // A byte range lets an interrupted download of a large image resume
        // where it stopped instead of starting over.
        let (status, start, length) = match range
            .as_deref()
            .map_or(ByteRange::Whole, |r| parse_range(r, file_size))
        {
            ByteRange::Whole => (StatusCode::OK, 0, file_size),
            ByteRange::Part { start, end } => (StatusCode::PARTIAL_CONTENT, start, end - start + 1),
            ByteRange::Unsatisfiable => {
                return (
                    StatusCode::RANGE_NOT_SATISFIABLE,
                    [
                        (header::CONTENT_RANGE, format!("bytes */{file_size}")),
                        (header::ACCEPT_RANGES, "bytes".to_string()),
                    ],
                    "Range not satisfiable",
                )
                    .into_response();
            }
        };
        if start > 0 && file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
            return (StatusCode::INTERNAL_SERVER_ERROR, "Failed to read file").into_response();
        }
        let stream = ReaderStream::new(file.take(length));
        let body = Body::from_stream(stream);

        let mut response = (
            status,
            [
                (header::CONTENT_TYPE, ct.to_string()),
                (header::CONTENT_LENGTH, length.to_string()),
                (header::CONTENT_DISPOSITION, disposition),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
                (header::ACCEPT_RANGES, "bytes".to_string()),
            ],
            body,
        )
            .into_response();
        if let Some(value) = etag.and_then(|etag| etag.parse().ok()) {
            response.headers_mut().insert(header::ETAG, value);
        }
        if status == StatusCode::PARTIAL_CONTENT {
            let content_range = format!("bytes {start}-{}/{file_size}", start + length - 1);
            if let Ok(value) = content_range.parse() {
                response.headers_mut().insert(header::CONTENT_RANGE, value);
            }
        }
        response
    } else {
        (StatusCode::NOT_FOUND, "Not found").into_response()
    }
}

/// A strong entity tag for a file as it is now, from its size and
/// modification time, or `None` where the platform gives no time.
fn entity_tag(metadata: &std::fs::Metadata) -> Option<String> {
    let modified = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    Some(format!(
        "\"{:x}-{:x}\"",
        metadata.len(),
        modified.as_nanos()
    ))
}

/// What a `Range` header asks of a file of a given size.
#[derive(Debug, PartialEq, Eq)]
enum ByteRange {
    /// No usable range: send the whole file. Covers a header that is not
    /// understood and one asking for several ranges, which a server may
    /// answer in full (RFC 9110 section 14.2).
    Whole,
    /// Bytes `start` to `end`, both included.
    Part { start: u64, end: u64 },
    /// A range that starts past the end of the file.
    Unsatisfiable,
}

/// Read a `Range` header: `bytes=a-b`, `bytes=a-` or `bytes=-n`.
fn parse_range(header: &str, size: u64) -> ByteRange {
    let Some((unit, spec)) = header.trim().split_once('=') else {
        return ByteRange::Whole;
    };
    if !unit.trim().eq_ignore_ascii_case("bytes") || spec.contains(',') {
        return ByteRange::Whole;
    }
    let Some((first, last)) = spec.split_once('-') else {
        return ByteRange::Whole;
    };
    let (first, last) = (first.trim(), last.trim());
    // Digits only: u64::from_str would also take a leading '+'. A number
    // too big for u64 is still a valid one, and past the end of any file.
    let number = |s: &str| {
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            None
        } else {
            Some(s.parse::<u64>().unwrap_or(u64::MAX))
        }
    };

    if first.is_empty() {
        // bytes=-n: the last n bytes.
        let Some(suffix) = number(last) else {
            return ByteRange::Whole;
        };
        if suffix == 0 || size == 0 {
            return ByteRange::Unsatisfiable;
        }
        return ByteRange::Part {
            start: size.saturating_sub(suffix),
            end: size - 1,
        };
    }

    // bytes=a- or bytes=a-b.
    let Some(start) = number(first) else {
        return ByteRange::Whole;
    };
    let end = if last.is_empty() {
        None
    } else {
        match number(last) {
            Some(end) if end >= start => Some(end),
            _ => return ByteRange::Whole,
        }
    };
    if start >= size {
        return ByteRange::Unsatisfiable;
    }
    ByteRange::Part {
        start,
        end: end.map_or(size - 1, |end| end.min(size - 1)),
    }
}

/// Build a directory listing without holding an async worker.
///
/// `render_directory` walks the directory and stats every entry, which is
/// blocking work on a runtime shared with the TFTP server.
async fn listing_response(dir: PathBuf, display_path: String) -> Response {
    match tokio::task::spawn_blocking(move || render_directory(&dir, &display_path)).await {
        Ok(Ok(html)) => Html(html).into_response(),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read directory",
        )
            .into_response(),
    }
}

fn render_directory(dir: &Path, display_path: &str) -> std::io::Result<String> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.filter_map(|e| e.ok()).collect();

    sort_dirs_first(&mut entries);

    let mut html = String::new();
    html.push_str("<!DOCTYPE html><html><head><meta charset=\"utf-8\">");
    html.push_str("<title>Index of ");
    html.push_str(&html_escape(display_path));
    html.push_str("</title>");
    html.push_str("<style>");
    html.push_str(
        "body { font-family: monospace; max-width: 900px; margin: 40px auto; padding: 0 20px; }",
    );
    html.push_str("h1 { border-bottom: 1px solid #ccc; padding-bottom: 10px; }");
    html.push_str("table { border-collapse: collapse; width: 100%; }");
    html.push_str("td, th { text-align: left; padding: 4px 12px; }");
    html.push_str("a { text-decoration: none; color: #0366d6; }");
    html.push_str("a:hover { text-decoration: underline; }");
    html.push_str(".size { color: #666; }");
    html.push_str("</style>");
    html.push_str("</head><body>");
    html.push_str("<h1>Index of ");
    html.push_str(&html_escape(display_path));
    html.push_str("</h1>");

    html.push_str("<table><tr><th>Name</th><th>Size</th></tr>");

    // Parent directory link.
    if display_path != "/" {
        let parent = display_path
            .trim_end_matches('/')
            .rsplit_once('/')
            .map(|(p, _)| if p.is_empty() { "/" } else { p })
            .unwrap_or("/");
        html.push_str("<tr><td><a href=\"");
        // Escaped like every other interpolation here. A directory name is
        // attacker-controlled -- TFTP uploads create directories -- so a name
        // carrying a quote would otherwise close this attribute and let the
        // rest of it become markup.
        html.push_str(&html_escape(&url_encode(parent)));
        html.push_str("\">..</a></td><td></td></tr>");
    }

    for entry in &entries {
        let name = entry.file_name().to_string_lossy().to_string();
        let is_dir = entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false);
        if !is_dir && is_upload_staging_name(&name) {
            continue;
        }

        let base = display_path.trim_end_matches('/');
        let href = if is_dir {
            format!("{base}/{name}/")
        } else {
            format!("{base}/{name}")
        };

        let display_name = if is_dir {
            format!("{name}/")
        } else {
            name.clone()
        };

        let size_str = if is_dir {
            "-".to_string()
        } else {
            entry
                .metadata()
                .ok()
                .map(|m| human_bytes(m.len()))
                .unwrap_or_default()
        };

        html.push_str("<tr><td><a href=\"");
        html.push_str(&html_escape(&url_encode(&href)));
        html.push_str("\">");
        html.push_str(&html_escape(&display_name));
        html.push_str("</a></td><td class=\"size\">");
        html.push_str(&size_str);
        html.push_str("</td></tr>");
    }

    html.push_str("</table></body></html>");
    Ok(html)
}

/// Whether a browser would execute this type on the serving origin.
fn is_active_content(content_type: &str) -> bool {
    matches!(
        content_type,
        "text/html" | "image/svg+xml" | "application/javascript" | "application/xml"
    )
}

/// Strip what a header value cannot carry.
///
/// A quote would let an uploader end the filename parameter and add its own,
/// and a control character makes the whole response unbuildable.
fn sanitize_filename(name: &str) -> String {
    name.chars()
        .filter(|c| !c.is_control() && *c != '"' && *c != '\\')
        .collect()
}

fn content_type_for(path: &Path) -> &'static str {
    // Matched without regard to case: FAT media and many network devices
    // name files in upper case, as in CONFIG.TXT.
    let extension = path
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase());
    match extension.as_deref() {
        Some("html" | "htm") => "text/html",
        Some("css") => "text/css",
        Some("js") => "application/javascript",
        Some("json") => "application/json",
        Some("xml") => "application/xml",
        Some("txt" | "cfg" | "log" | "conf" | "ini" | "yaml" | "yml" | "toml") => "text/plain",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("svg") => "image/svg+xml",
        Some("ico") => "image/x-icon",
        Some("pdf") => "application/pdf",
        Some("zip") => "application/zip",
        Some("gz" | "tgz") => "application/gzip",
        Some("tar") => "application/x-tar",
        Some("bin" | "img" | "iso") => "application/octet-stream",
        _ => "application/octet-stream",
    }
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Percent-encode a path for use in an href.
///
/// Without this a file called `a#b` or `a?b` links to a fragment or a query
/// rather than to itself, and `%` in a name is read back as an escape.
fn url_encode(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for byte in path.as_bytes() {
        match byte {
            b'/' | b'-' | b'_' | b'.' | b'~' => out.push(*byte as char),
            b if b.is_ascii_alphanumeric() => out.push(*b as char),
            b => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let mut result = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            // from_str_radix accepts a leading sign, so "%+5" would decode to
            // byte 5 instead of staying the three literal characters it is.
            && bytes[i + 1].is_ascii_hexdigit()
            && bytes[i + 2].is_ascii_hexdigit()
            && let Ok(val) = u8::from_str_radix(&String::from_utf8_lossy(&bytes[i + 1..i + 3]), 16)
        {
            result.push(val);
            i += 3;
            continue;
        }
        result.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&result).to_string()
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    fn state(dir: &Path) -> Arc<HttpState> {
        let (tx, _) = mpsc::unbounded_channel();
        Arc::new(HttpState {
            dir: dir.to_path_buf(),
            tx,
        })
    }

    async fn get(dir: &Path, path: &str) -> Response {
        send(dir, Method::GET, path).await
    }

    async fn send(dir: &Path, method: Method, path: &str) -> Response {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .expect("request");
        serve_path(
            State(state(dir)),
            ConnectInfo("127.0.0.1:1".parse().expect("address")),
            request,
        )
        .await
    }

    /// Start `run` on a free loopback port. Keep the receiver it returns:
    /// `run` fails if it cannot log.
    fn start_run(
        dir: &Path,
        shutdown: watch::Receiver<bool>,
    ) -> (
        tokio::task::JoinHandle<Result<()>>,
        mpsc::UnboundedReceiver<ServerEvent>,
    ) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("listener");
        listener.set_nonblocking(true).expect("nonblocking");
        let (tx, rx) = mpsc::unbounded_channel();
        let server = tokio::spawn(run(listener, None, dir.to_path_buf(), tx, shutdown));
        (server, rx)
    }

    #[tokio::test]
    async fn sending_false_does_not_stop_the_http_server() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (server, _events) = start_run(dir.path(), shutdown_rx);

        shutdown_tx.send(false).expect("send false");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!server.is_finished(), "a false must not stop the server");

        shutdown_tx.send(true).expect("send true");
        tokio::time::timeout(std::time::Duration::from_secs(2), server)
            .await
            .expect("true stops the server")
            .expect("server task")
            .expect("server result");
    }

    #[tokio::test]
    async fn a_receiver_that_already_reads_true_stops_the_http_server() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        shutdown_tx.send(true).expect("send true");
        // A receiver that has already looked at the `true`, so it is not a
        // change any more.
        let mut shutdown_rx = shutdown_rx;
        assert!(*shutdown_rx.borrow_and_update());
        let (server, _events) = start_run(dir.path(), shutdown_rx);

        tokio::time::timeout(std::time::Duration::from_secs(2), server)
            .await
            .expect("the server must not wait for another change")
            .expect("server task")
            .expect("server result");
    }

    #[tokio::test]
    async fn only_get_and_head_are_answered() {
        let dir = tempfile::tempdir().expect("temporary directory");
        std::fs::write(dir.path().join("fw.bin"), b"firmware").expect("test file");

        for method in [Method::POST, Method::PUT, Method::DELETE, Method::PATCH] {
            for path in ["/", "/fw.bin"] {
                let response = send(dir.path(), method.clone(), path).await;
                assert_eq!(
                    response.status(),
                    StatusCode::METHOD_NOT_ALLOWED,
                    "{method} {path}"
                );
                assert_eq!(response.headers()[header::ALLOW], "GET, HEAD");
            }
        }

        for method in [Method::GET, Method::HEAD] {
            let response = send(dir.path(), method.clone(), "/fw.bin").await;
            assert_eq!(response.status(), StatusCode::OK, "{method}");
        }
    }

    #[test]
    fn ranges_are_read_as_rfc_9110_has_them() {
        let part = |start, end| ByteRange::Part { start, end };
        assert_eq!(parse_range("bytes=0-99", 1000), part(0, 99));
        assert_eq!(parse_range("bytes=500-", 1000), part(500, 999));
        assert_eq!(parse_range("bytes=-100", 1000), part(900, 999));
        assert_eq!(parse_range("bytes=900-5000", 1000), part(900, 999));
        assert_eq!(parse_range("bytes=-5000", 1000), part(0, 999));
        assert_eq!(parse_range("Bytes = 1-2", 1000), part(1, 2));

        assert_eq!(parse_range("bytes=1000-", 1000), ByteRange::Unsatisfiable);
        assert_eq!(parse_range("bytes=-0", 1000), ByteRange::Unsatisfiable);
        assert_eq!(parse_range("bytes=0-", 0), ByteRange::Unsatisfiable);
        assert_eq!(
            parse_range("bytes=99999999999999999999-", 1000),
            ByteRange::Unsatisfiable
        );
        assert_eq!(
            parse_range("bytes=0-99999999999999999999", 1000),
            part(0, 999)
        );
        assert_eq!(
            parse_range("bytes=-99999999999999999999", 1000),
            part(0, 999)
        );

        // Not understood, or more than one range: the whole file.
        for header in [
            "bytes=0-1,5-6",
            "items=0-1",
            "bytes=5-1",
            "bytes=a-b",
            "bytes=+1-2",
            "bytes=-",
            "bytes",
        ] {
            assert_eq!(parse_range(header, 1000), ByteRange::Whole, "{header}");
        }
    }

    async fn ranged(dir: &Path, range: &str, if_range: Option<&str>) -> Response {
        let mut request = Request::builder()
            .uri("/fw.bin")
            .header(header::RANGE, range);
        if let Some(value) = if_range {
            request = request.header(header::IF_RANGE, value);
        }
        serve_path(
            State(state(dir)),
            ConnectInfo("127.0.0.1:1".parse().expect("address")),
            request.body(Body::empty()).expect("request"),
        )
        .await
    }

    #[tokio::test]
    async fn a_range_request_gets_just_those_bytes() {
        let dir = tempfile::tempdir().expect("temporary directory");
        std::fs::write(dir.path().join("fw.bin"), b"0123456789").expect("test file");

        let response = ranged(dir.path(), "bytes=2-4", None).await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 2-4/10");
        assert_eq!(response.headers()[header::CONTENT_LENGTH], "3");
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        assert_eq!(&body[..], b"234");

        let tail = ranged(dir.path(), "bytes=-3", None).await;
        let body = axum::body::to_bytes(tail.into_body(), usize::MAX)
            .await
            .expect("body");
        assert_eq!(&body[..], b"789");

        let past = ranged(dir.path(), "bytes=10-", None).await;
        assert_eq!(past.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(past.headers()[header::CONTENT_RANGE], "bytes */10");

        // Conditional on a validator that is not this file's: the whole file.
        let conditional = ranged(dir.path(), "bytes=2-4", Some("\"abc\"")).await;
        assert_eq!(conditional.status(), StatusCode::OK);
        let body = axum::body::to_bytes(conditional.into_body(), usize::MAX)
            .await
            .expect("body");
        assert_eq!(&body[..], b"0123456789");

        let whole = get(dir.path(), "/fw.bin").await;
        assert_eq!(whole.status(), StatusCode::OK);
        assert_eq!(whole.headers()[header::ACCEPT_RANGES], "bytes");
        let etag = whole.headers()[header::ETAG]
            .to_str()
            .expect("ETag")
            .to_owned();

        // Conditional on the file's own validator: just the range.
        let resumed = ranged(dir.path(), "bytes=2-4", Some(&etag)).await;
        assert_eq!(resumed.status(), StatusCode::PARTIAL_CONTENT);

        // Once the file is replaced, the old validator no longer matches.
        std::fs::write(dir.path().join("fw.bin"), b"replaced file").expect("test file");
        let stale = ranged(dir.path(), "bytes=2-4", Some(&etag)).await;
        assert_eq!(stale.status(), StatusCode::OK);
    }

    #[test]
    fn content_types_ignore_the_case_of_the_extension() {
        assert_eq!(content_type_for(Path::new("CONFIG.TXT")), "text/plain");
        assert_eq!(content_type_for(Path::new("Logo.Png")), "image/png");
        assert_eq!(
            content_type_for(Path::new("fw.bin")),
            "application/octet-stream"
        );
        assert_eq!(
            content_type_for(Path::new("README")),
            "application/octet-stream"
        );
    }

    #[tokio::test]
    async fn active_content_is_a_download_whatever_the_case_of_its_name() {
        let dir = tempfile::tempdir().expect("temporary directory");
        std::fs::write(dir.path().join("PAGE.HTML"), b"<script></script>").expect("test file");

        let response = get(dir.path(), "/PAGE.HTML").await;
        assert_eq!(response.headers()["content-type"], "text/html");
        assert_eq!(response.headers()["content-disposition"], "attachment");
    }

    #[tokio::test]
    async fn the_body_matches_the_declared_length_when_the_file_grows() {
        let dir = tempfile::tempdir().expect("temporary directory");
        let path = dir.path().join("growing.bin");
        std::fs::write(&path, vec![1_u8; 1000]).expect("test file");

        let response = get(dir.path(), "/growing.bin").await;
        let declared: usize = response.headers()["content-length"]
            .to_str()
            .expect("header")
            .parse()
            .expect("length");

        // More data arrives after the headers are built, before the body is
        // read.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("append")
            .write_all(&[2_u8; 500])
            .expect("write");

        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        assert_eq!(body.len(), declared);
    }

    #[tokio::test]
    async fn an_upload_in_progress_is_neither_listed_nor_served() {
        let dir = tempfile::tempdir().expect("temporary directory");
        std::fs::write(dir.path().join("fw.bin"), b"done").expect("test file");
        std::fs::write(dir.path().join("fw.bin.7.part"), b"half").expect("staging file");

        let listing = get(dir.path(), "/").await;
        let html = axum::body::to_bytes(listing.into_body(), usize::MAX)
            .await
            .expect("body");
        let html = String::from_utf8_lossy(&html);
        assert!(html.contains("fw.bin"));
        assert!(!html.contains(".part"), "{html}");

        let response = get(dir.path(), "/fw.bin.7.part").await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_directory_named_like_a_staging_file_can_be_opened() {
        let dir = tempfile::tempdir().expect("temporary directory");
        std::fs::create_dir(dir.path().join("logs.1.part")).expect("directory");

        let listing = get(dir.path(), "/").await;
        let html = axum::body::to_bytes(listing.into_body(), usize::MAX)
            .await
            .expect("body");
        assert!(String::from_utf8_lossy(&html).contains("logs.1.part/"));

        let response = get(dir.path(), "/logs.1.part/").await;
        assert_eq!(response.status(), StatusCode::OK);
    }
}
