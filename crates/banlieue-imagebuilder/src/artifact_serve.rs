// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `banlieue imagebuilder artifact-serve`: the read-only file server in the
//! serving pod (ADR-0190 Decision 4).
//!
//! It serves the gzipped disks in the artifact store to a host-resident
//! provider, which reaches it through `pods/portforward`. Everything about it
//! is deliberately small:
//!
//! - **Two methods.** `GET` and `HEAD`; anything else is `405` with
//!   `Allow: GET, HEAD`.
//! - **One kind of path.** `/<name>` where `<name>` is a plain file name
//!   ending in `.raw.gz` ([`is_valid_file_name`]). A directory, a symlink, a
//!   file of another name, a path with a separator, an encoded dot, a query:
//!   all `404` with an empty body, so a probe learns nothing about the store.
//!   There is no directory listing.
//! - **One range.** A single `Range: bytes=a-b`, `a-` or `-n` is answered
//!   `206` with `Content-Range`; a range that lies past the end is `416` with
//!   `Content-Range: bytes */<size>`. A header that is not one valid byte
//!   range (several ranges, a reversed range, a number too large, another
//!   unit) is **ignored** and the whole file is sent, which RFC 9110 allows
//!   and which the client copes with because it verifies a hash anyway.
//! - **No state.** One request per connection (`Connection: close`), no
//!   keep-alive, no `If-Range`, no compression, no TLS: the caller is the
//!   kubelet's port-forward, and integrity comes from the hashes in
//!   `VMImage.status`, not from the channel.
//! - **Streamed.** The file is copied in [`READ_CHUNK_BYTES`] pieces, never
//!   read whole into memory.
//! - **No symlink escapes.** A name is opened only if `lstat` says it is a
//!   regular file, and the opened handle must be the same file (device and
//!   inode), so a link swapped in between the two is refused.
//!
//! The HTTP is hand-written on tokio, like the health server in
//! `banlieue-provider-sdk`, so the pod's image gains no HTTP framework.

use std::net::SocketAddr;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tracing::{debug, info, warn};

/// Where the artifact store is mounted in the serving pod.
pub const DEFAULT_DIR: &str = "/store";

/// Where the server listens. The kubelet's port-forward reaches the pod's
/// loopback, but `0.0.0.0` keeps the probe and any in-pod test simple; the
/// NetworkPolicy denies every ingress.
pub const DEFAULT_LISTEN: &str = "0.0.0.0:8080";

/// The only extension a served file may have.
const SERVED_SUFFIX: &str = ".raw.gz";

/// Longest file name Linux allows (`NAME_MAX`).
const MAX_NAME_BYTES: usize = 255;

/// Largest request head read before the connection is refused.
const MAX_HEAD_BYTES: usize = 8192;

/// Size of each read while collecting a request head.
const HEAD_READ_BYTES: usize = 1024;

/// How much of a file is read and written at once.
const READ_CHUNK_BYTES: usize = 64 * 1024;

/// Connections served at once. A host pulls one disk at a time; the rest
/// wait in the accept queue rather than each holding a file handle.
const MAX_CONNECTIONS: usize = 16;

/// How long a client has to send its request head.
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);

/// How long one write to a client may stall before the connection is dropped.
const WRITE_TIMEOUT: Duration = Duration::from_secs(120);

/// Pause after a failed `accept` (for example no free file descriptor), so
/// a persistent error does not spin.
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(100);

const CONTENT_TYPE: &str = "application/gzip";
const HEAD_END: &[u8] = b"\r\n\r\n";
const ALLOWED_METHODS: &str = "GET, HEAD";

/// Arguments of `banlieue imagebuilder artifact-serve`.
#[derive(clap::Args, Debug, Clone)]
pub struct Args {
    /// Directory holding the gzipped disks, mounted read-only.
    #[arg(long, env = "BANLIEUE_ARTIFACT_DIR", default_value = DEFAULT_DIR)]
    pub dir: PathBuf,

    /// Address to listen on.
    #[arg(long, env = "BANLIEUE_ARTIFACT_LISTEN", default_value = DEFAULT_LISTEN)]
    pub listen: SocketAddr,
}

/// A request method this server distinguishes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Method {
    Get,
    Head,
    Other,
}

/// The parts of a request head the server uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RequestHead {
    pub method: Method,
    pub target: String,
    /// The `Range` header's value, when exactly one was sent.
    pub range: Option<String>,
}

/// What a `Range` header asks for, against a file of a known size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RangeOutcome {
    /// No usable range: send the whole file with `200`.
    Full,
    /// Send bytes `start..=end` with `206`.
    Partial { start: u64, end: u64 },
    /// Nothing of the file is in the range: `416`.
    Unsatisfiable,
}

/// A status this server sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Ok,
    PartialContent,
    BadRequest,
    NotFound,
    MethodNotAllowed,
    RangeNotSatisfiable,
}

impl Status {
    /// The status line's code and reason.
    const fn line(self) -> &'static str {
        match self {
            Self::Ok => "200 OK",
            Self::PartialContent => "206 Partial Content",
            Self::BadRequest => "400 Bad Request",
            Self::NotFound => "404 Not Found",
            Self::MethodNotAllowed => "405 Method Not Allowed",
            Self::RangeNotSatisfiable => "416 Range Not Satisfiable",
        }
    }
}

/// True when `name` may be served: ASCII letters, digits, `.`, `_` and `-`
/// only, ending in `.raw.gz` with something before it, not starting with a
/// dot, and no longer than the file system allows.
///
/// Stricter than `^[A-Za-z0-9._-]+\.raw\.gz$` only in refusing a leading dot,
/// so `..raw.gz` and dotfiles never match.
#[must_use]
pub fn is_valid_file_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(SERVED_SUFFIX) else {
        return false;
    };
    if stem.is_empty() || name.len() > MAX_NAME_BYTES || name.starts_with('.') {
        return false;
    }
    name.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Parse one byte-range header value against a file of `len` bytes.
///
/// `bytes=a-b` and `bytes=a-` are clamped to the file; `bytes=-n` is the last
/// `n` bytes (all of them when `n` exceeds the size). A range starting at or
/// past the end, or `-0`, is [`RangeOutcome::Unsatisfiable`]. Anything that is
/// not one well-formed byte range is [`RangeOutcome::Full`].
#[must_use]
pub(crate) fn parse_range(header: &str, len: u64) -> RangeOutcome {
    let Some(spec) = header.trim().strip_prefix("bytes=") else {
        return RangeOutcome::Full;
    };
    let spec = spec.trim();
    if spec.contains(',') {
        return RangeOutcome::Full;
    }
    let Some((first, last)) = spec.split_once('-') else {
        return RangeOutcome::Full;
    };
    let (first, last) = (first.trim(), last.trim());
    match (first.is_empty(), last.is_empty()) {
        (true, true) => RangeOutcome::Full,
        (true, false) => suffix_range(last, len),
        (false, _) => bounded_range(first, last, len),
    }
}

/// `-n`: the last `n` bytes.
fn suffix_range(count: &str, len: u64) -> RangeOutcome {
    let Ok(count) = count.parse::<u64>() else {
        return RangeOutcome::Full;
    };
    if count == 0 || len == 0 {
        return RangeOutcome::Unsatisfiable;
    }
    RangeOutcome::Partial {
        start: len.saturating_sub(count),
        end: len - 1,
    }
}

/// `a-b` or `a-`: from `a`, to `b` or the end, clamped to the file.
fn bounded_range(first: &str, last: &str, len: u64) -> RangeOutcome {
    let Ok(start) = first.parse::<u64>() else {
        return RangeOutcome::Full;
    };
    let end = if last.is_empty() {
        None
    } else {
        match last.parse::<u64>() {
            Ok(end) => Some(end),
            Err(_) => return RangeOutcome::Full,
        }
    };
    if end.is_some_and(|end| end < start) {
        return RangeOutcome::Full;
    }
    if start >= len {
        return RangeOutcome::Unsatisfiable;
    }
    let last_byte = len - 1;
    RangeOutcome::Partial {
        start,
        end: end.map_or(last_byte, |end| end.min(last_byte)),
    }
}

/// Parse a request head (without its terminating blank line is fine, with it
/// is fine). `None` when it is not a well-formed HTTP/1.x request line.
#[must_use]
pub(crate) fn parse_request_head(head: &[u8]) -> Option<RequestHead> {
    let text = std::str::from_utf8(head).ok()?;
    let mut lines = text.split("\r\n");
    let mut parts = lines.next()?.split(' ');
    let (method, target, version) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || target.is_empty() || !version.starts_with("HTTP/1.") {
        return None;
    }
    let method = match method {
        "GET" => Method::Get,
        "HEAD" => Method::Head,
        _ => Method::Other,
    };
    let mut ranges = lines
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.split_once(':'))
        .filter(|(name, _)| name.trim().eq_ignore_ascii_case("range"))
        .map(|(_, value)| value.trim().to_string());
    // One Range header is honoured; two are ambiguous, so neither is.
    let range = ranges.next().filter(|_| ranges.next().is_none());
    Some(RequestHead {
        method,
        target: target.to_string(),
        range,
    })
}

/// The file name a request target names, if it names one at all.
fn requested_name(target: &str) -> Option<&str> {
    let name = target.strip_prefix('/')?;
    is_valid_file_name(name).then_some(name)
}

/// Open `dir/name` if it is a regular file and not a symlink, and the handle
/// is the very file `lstat` saw.
async fn open_regular_file(dir: &Path, name: &str) -> Option<(tokio::fs::File, std::fs::Metadata)> {
    let path = dir.join(name);
    let before = tokio::fs::symlink_metadata(&path).await.ok()?;
    if !before.is_file() {
        return None;
    }
    let file = tokio::fs::File::open(&path).await.ok()?;
    let after = file.metadata().await.ok()?;
    let same = after.is_file() && after.dev() == before.dev() && after.ino() == before.ino();
    same.then_some((file, after))
}

/// A strong validator from the file's size and modification time.
fn etag(meta: &std::fs::Metadata) -> String {
    format!(
        "\"{:x}-{:x}-{:x}\"",
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec()
    )
}

/// Write `bytes` to `out` within [`WRITE_TIMEOUT`].
async fn write_all<W: AsyncWrite + Unpin>(out: &mut W, bytes: &[u8]) -> Result<()> {
    tokio::time::timeout(WRITE_TIMEOUT, out.write_all(bytes))
        .await
        .context("client stopped reading")?
        .context("writing to client")
}

/// Send a response with no body.
async fn send_empty<W: AsyncWrite + Unpin>(
    out: &mut W,
    status: Status,
    extra_headers: &[(&str, String)],
) -> Result<()> {
    let mut head = format!(
        "HTTP/1.1 {}\r\nContent-Length: 0\r\nConnection: close\r\n",
        status.line()
    );
    for (name, value) in extra_headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    write_all(out, head.as_bytes()).await
}

/// Read a request head, up to the blank line. `None` for a head that is too
/// large, times out, or ends early.
async fn read_head(stream: &mut TcpStream) -> Option<Vec<u8>> {
    let read = async {
        let mut buf = Vec::with_capacity(MAX_HEAD_BYTES);
        let mut chunk = [0_u8; HEAD_READ_BYTES];
        loop {
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(end) = buf.windows(HEAD_END.len()).position(|w| w == HEAD_END) {
                buf.truncate(end);
                return Some(buf);
            }
            if buf.len() > MAX_HEAD_BYTES {
                return None;
            }
        }
    };
    tokio::time::timeout(HEAD_TIMEOUT, read)
        .await
        .ok()
        .flatten()
}

/// Serve one connection: read the head, answer, close.
async fn handle(mut stream: TcpStream, dir: Arc<PathBuf>) -> Result<()> {
    let Some(head) = read_head(&mut stream).await else {
        return send_empty(&mut stream, Status::BadRequest, &[]).await;
    };
    let Some(request) = parse_request_head(&head) else {
        return send_empty(&mut stream, Status::BadRequest, &[]).await;
    };
    if request.method == Method::Other {
        let allow = [("Allow", ALLOWED_METHODS.to_string())];
        return send_empty(&mut stream, Status::MethodNotAllowed, &allow).await;
    }
    let Some(name) = requested_name(&request.target) else {
        return send_empty(&mut stream, Status::NotFound, &[]).await;
    };
    let Some((mut file, meta)) = open_regular_file(&dir, name).await else {
        return send_empty(&mut stream, Status::NotFound, &[]).await;
    };

    let size = meta.len();
    let outcome = request
        .range
        .as_deref()
        .map_or(RangeOutcome::Full, |h| parse_range(h, size));
    let (status, start, length, content_range) = match outcome {
        RangeOutcome::Full => (Status::Ok, 0, size, None),
        RangeOutcome::Partial { start, end } => (
            Status::PartialContent,
            start,
            end - start + 1,
            Some(format!("bytes {start}-{end}/{size}")),
        ),
        RangeOutcome::Unsatisfiable => {
            let range = [("Content-Range", format!("bytes */{size}"))];
            return send_empty(&mut stream, Status::RangeNotSatisfiable, &range).await;
        }
    };

    let mut head = format!(
        "HTTP/1.1 {}\r\nContent-Type: {CONTENT_TYPE}\r\nContent-Length: {length}\r\n\
         Accept-Ranges: bytes\r\nETag: {}\r\nX-Content-Type-Options: nosniff\r\n\
         Connection: close\r\n",
        status.line(),
        etag(&meta),
    );
    if let Some(range) = content_range {
        head.push_str(&format!("Content-Range: {range}\r\n"));
    }
    head.push_str("\r\n");
    write_all(&mut stream, head.as_bytes()).await?;
    if request.method == Method::Head {
        return Ok(());
    }
    copy_range(&mut file, &mut stream, start, length).await
}

/// Copy `length` bytes of `file` from `start` to `out`, a chunk at a time.
async fn copy_range<W: AsyncWrite + Unpin>(
    file: &mut tokio::fs::File,
    out: &mut W,
    start: u64,
    length: u64,
) -> Result<()> {
    file.seek(std::io::SeekFrom::Start(start))
        .await
        .context("seeking in the file")?;
    let mut remaining = length;
    let mut buf = vec![0_u8; READ_CHUNK_BYTES];
    while remaining > 0 {
        let want = usize::try_from(remaining).map_or(READ_CHUNK_BYTES, |r| r.min(READ_CHUNK_BYTES));
        let n = file
            .read(&mut buf[..want])
            .await
            .context("reading the file")?;
        if n == 0 {
            // The file shrank under us: the client sees fewer bytes than
            // `Content-Length` and fails its hash check, which is the point
            // of having one.
            warn!(remaining, "file ended before the promised length");
            return Ok(());
        }
        write_all(out, &buf[..n]).await?;
        remaining -= n as u64;
    }
    out.flush().await.context("flushing to client")
}

/// Accept connections on `listener` forever, serving files from `dir`.
///
/// # Errors
/// Never returns `Ok`; an error from accepting is logged and retried.
pub async fn serve(listener: TcpListener, dir: PathBuf) -> Result<()> {
    let dir = Arc::new(dir);
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let permit = Arc::clone(&slots)
            .acquire_owned()
            .await
            .context("connection limiter closed")?;
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                warn!(error = %e, "accept failed");
                tokio::time::sleep(ACCEPT_ERROR_BACKOFF).await;
                continue;
            }
        };
        let dir = Arc::clone(&dir);
        tokio::spawn(async move {
            if let Err(e) = handle(stream, dir).await {
                debug!(%peer, error = %e, "connection ended early");
            }
            drop(permit);
        });
    }
}

/// Resolve when the pod is asked to stop.
async fn shutdown() {
    let term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate());
    match term {
        Ok(mut term) => {
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
        }
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

/// Run the file server until the pod is stopped.
///
/// # Errors
/// The listen address cannot be bound.
pub async fn run(args: Args) -> Result<()> {
    let listener = TcpListener::bind(args.listen)
        .await
        .with_context(|| format!("binding {}", args.listen))?;
    info!(dir = %args.dir.display(), listen = %args.listen, "serving the artifact store (read-only)");
    tokio::select! {
        served = serve(listener, args.dir) => served,
        () = shutdown() => {
            info!("stopping");
            Ok(())
        }
    }
}

#[cfg(test)]
#[path = "artifact_serve_tests.rs"]
mod artifact_serve_tests;
