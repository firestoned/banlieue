// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Fetching a built disk from the cluster's artifact store by port-forward
//! (ADR-0190 Decisions 4 to 6).
//!
//! The host opens a port-forward to one named pod through the Kubernetes API
//! (no `kubectl`, no registry), asks it for `/<file>.raw.gz` over HTTP/1.1,
//! and unpacks the stream straight into a sparse file while hashing both the
//! compressed bytes it received and the raw bytes it wrote. A dropped
//! connection resumes with a `Range` request at the byte already received, so
//! a multi-gigabyte transfer is not restarted from zero. Nothing here trusts
//! the channel: the file is renamed into place by the caller only after
//! [`Unpacker::finish`] has matched both hashes and both sizes.
//!
//! The framing, the checks and the retry loop are pure or sit behind the
//! [`Forwarder`] trait, so they are tested against an in-memory pod; only
//! [`KubeForwarder`] touches a cluster.

use std::fmt::Write as _;
use std::fs::File;
use std::io::Write;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use banlieue_oci::sparse::SparseWriter;
use flate2::write::GzDecoder;
use k8s_openapi::api::core::v1::Pod;
use kube::Api;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// Kibibyte, for the sizes below.
const KIB: usize = 1024;
/// Mebibyte, for reporting a rate.
const BYTES_PER_MIB: u64 = 1024 * 1024;
/// Largest response head accepted, KiB: a file server's head is a few lines.
const HEAD_LIMIT_KIB: usize = 16;
/// Largest response head accepted, bytes.
pub const MAX_HEAD_BYTES: usize = HEAD_LIMIT_KIB * KIB;
/// Bytes read from the forwarded stream at a time, KiB.
const READ_CHUNK_KIB: usize = 64;
/// Bytes read from the forwarded stream at a time.
const READ_CHUNK_BYTES: usize = READ_CHUNK_KIB * KIB;
/// Consecutive attempts that deliver no byte before the fetch gives up.
pub const DEFAULT_MAX_STALLED_ATTEMPTS: u32 = 5;
/// Base wait before retrying an attempt that made no progress, ms; it grows
/// with each consecutive stall.
const BACKOFF_BASE_MILLIS: u64 = 500;
/// `Host` the request names; the pod serves one directory and ignores it.
const REQUEST_HOST: &str = "artifacts";
/// HTTP status: the whole body.
const STATUS_OK: u16 = 200;
/// HTTP status: the requested range.
const STATUS_PARTIAL: u16 = 206;
/// The blank line that ends a head.
const HEAD_END: &[u8] = b"\r\n\r\n";

/// Why a fetch failed. Everything but [`FetchError::Stalled`] is final: the
/// fetch never splices a doubtful answer onto bytes already received.
#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    /// The response head is not HTTP the pod could have sent.
    #[error("malformed response head: {0}")]
    BadHead(String),
    /// A head longer than any real one.
    #[error("response head longer than {MAX_HEAD_BYTES} bytes")]
    HeadTooLong,
    /// The pod answered with chunked encoding; the store pod never does.
    #[error("chunked responses are not supported")]
    Chunked,
    /// A status other than 200 or 206.
    #[error("the pod answered HTTP {0}")]
    Status(u16),
    /// A length or range that does not match what was asked.
    #[error("unexpected response: {0}")]
    BadLength(String),
    /// A resume was answered with the whole file instead of the range.
    #[error("the pod ignored the Range header; refusing to splice")]
    RangeIgnored,
    /// More compressed bytes than the status declared.
    #[error("more than the declared {declared} compressed bytes")]
    Overrun {
        /// The declared compressed size.
        declared: u64,
    },
    /// The stream ended short of the declared size.
    #[error("received {received} of {declared} compressed bytes")]
    Incomplete {
        /// Bytes received.
        received: u64,
        /// The declared compressed size.
        declared: u64,
    },
    /// The gzipped bytes received do not hash to what status declared.
    #[error("compressed SHA-256 is {actual}, status declared {expected}")]
    CompressedHashMismatch {
        /// Declared.
        expected: String,
        /// Measured.
        actual: String,
    },
    /// The unpacked disk does not hash to what status declared.
    #[error("raw SHA-256 is {actual}, status declared {expected}")]
    RawHashMismatch {
        /// Declared.
        expected: String,
        /// Measured.
        actual: String,
    },
    /// The unpacked disk is not the declared size.
    #[error("unpacked {actual} bytes, status declared {expected}")]
    RawSizeMismatch {
        /// Declared.
        expected: u64,
        /// Measured.
        actual: u64,
    },
    /// Writing or decompressing failed.
    #[error("unpacking: {0}")]
    Unpack(std::io::Error),
    /// Too many attempts in a row delivered nothing.
    #[error("no progress after {attempts} attempts; last error: {last}")]
    Stalled {
        /// Attempts made in total.
        attempts: u32,
        /// The last attempt's error.
        last: String,
    },
}

/// What the cluster's status says the file must be. Hashes are bare
/// lowercase hex, already validated by [`crate::vmimage::served_target`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Expected {
    /// SHA-256 of the raw disk.
    pub raw_sha256: String,
    /// Raw disk size, bytes.
    pub raw_size: u64,
    /// SHA-256 of the gzipped file.
    pub compressed_sha256: String,
    /// Gzipped file size, bytes.
    pub compressed_size: u64,
}

/// Lowercase hex of `bytes`.
#[must_use]
pub fn hex_of(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

/// A writer that hashes and counts what it passes on.
struct HashingWriter<W> {
    inner: W,
    hasher: Sha256,
    written: u64,
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Gunzips into a sparse file while hashing both sides.
pub struct Unpacker {
    decoder: GzDecoder<HashingWriter<SparseWriter>>,
    compressed: Sha256,
    received: u64,
    expected: Expected,
}

impl Unpacker {
    /// Unpack into `file`, which should be new and empty, and check against
    /// `expected` at [`Self::finish`].
    #[must_use]
    pub fn new(file: File, expected: Expected) -> Self {
        let sparse = SparseWriter::with_limit(file, expected.raw_size);
        Self {
            decoder: GzDecoder::new(HashingWriter {
                inner: sparse,
                hasher: Sha256::new(),
                written: 0,
            }),
            compressed: Sha256::new(),
            received: 0,
            expected,
        }
    }

    /// Compressed bytes taken so far.
    #[must_use]
    pub fn received(&self) -> u64 {
        self.received
    }

    /// The compressed size status declared.
    #[must_use]
    pub fn declared_size(&self) -> u64 {
        self.expected.compressed_size
    }

    /// Take the next compressed bytes.
    ///
    /// # Errors
    /// [`FetchError::Overrun`] past the declared size, or
    /// [`FetchError::Unpack`] when the gzip stream or the file refuses them.
    pub fn write_compressed(&mut self, chunk: &[u8]) -> Result<(), FetchError> {
        let declared = self.expected.compressed_size;
        if self.received + chunk.len() as u64 > declared {
            return Err(FetchError::Overrun { declared });
        }
        self.received += chunk.len() as u64;
        self.compressed.update(chunk);
        self.decoder.write_all(chunk).map_err(FetchError::Unpack)
    }

    /// End the stream and check everything: size, compressed hash, raw hash,
    /// raw size. The file is returned only if all four match.
    ///
    /// # Errors
    /// The first check that fails.
    pub fn finish(self) -> Result<File, FetchError> {
        let declared = self.expected.compressed_size;
        if self.received != declared {
            return Err(FetchError::Incomplete {
                received: self.received,
                declared,
            });
        }
        let compressed = hex_of(&self.compressed.finalize());
        if compressed != self.expected.compressed_sha256 {
            return Err(FetchError::CompressedHashMismatch {
                expected: self.expected.compressed_sha256,
                actual: compressed,
            });
        }
        let writer = self.decoder.finish().map_err(FetchError::Unpack)?;
        let raw = hex_of(&writer.hasher.finalize());
        if raw != self.expected.raw_sha256 {
            return Err(FetchError::RawHashMismatch {
                expected: self.expected.raw_sha256,
                actual: raw,
            });
        }
        let (file, len) = writer.inner.finish().map_err(FetchError::Unpack)?;
        if len != self.expected.raw_size {
            return Err(FetchError::RawSizeMismatch {
                expected: self.expected.raw_size,
                actual: len,
            });
        }
        file.sync_all().map_err(FetchError::Unpack)?;
        Ok(file)
    }
}

/// The request for `file`, resuming at `offset` when it is not zero.
#[must_use]
pub fn request_bytes(file: &str, offset: u64) -> Vec<u8> {
    let mut req = format!("GET /{file} HTTP/1.1\r\nHost: {REQUEST_HOST}\r\n");
    if offset > 0 {
        let _ = write!(req, "Range: bytes={offset}-\r\n");
    }
    req.push_str("Accept-Encoding: identity\r\nConnection: close\r\n\r\n");
    req.into_bytes()
}

/// The parts of a response head the fetch needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResponseHead {
    /// Status code.
    pub status: u16,
    /// `Content-Length`.
    pub content_length: Option<u64>,
    /// `Content-Range: bytes first-last/total`, as `(first, last, total)`.
    pub content_range: Option<(u64, u64, u64)>,
    /// `Transfer-Encoding: chunked`.
    pub chunked: bool,
}

/// Parse `bytes: first-last/total`.
fn parse_content_range(value: &str) -> Option<(u64, u64, u64)> {
    let spec = value.trim().strip_prefix("bytes ")?;
    let (span, total) = spec.split_once('/')?;
    let (first, last) = span.split_once('-')?;
    Some((
        first.trim().parse().ok()?,
        last.trim().parse().ok()?,
        total.trim().parse().ok()?,
    ))
}

/// Parse a response head from the start of `buf`: `None` until the blank
/// line has arrived, else the head and how many bytes it took.
///
/// # Errors
/// [`FetchError::BadHead`] or [`FetchError::HeadTooLong`].
pub fn parse_head(buf: &[u8]) -> Result<Option<(ResponseHead, usize)>, FetchError> {
    let Some(end) = buf.windows(HEAD_END.len()).position(|w| w == HEAD_END) else {
        return if buf.len() > MAX_HEAD_BYTES {
            Err(FetchError::HeadTooLong)
        } else {
            Ok(None)
        };
    };
    let text =
        std::str::from_utf8(&buf[..end]).map_err(|_| FetchError::BadHead("not UTF-8".into()))?;
    let mut lines = text.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/1.") {
        return Err(FetchError::BadHead(format!("status line {status_line:?}")));
    }
    let status: u16 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| FetchError::BadHead(format!("status line {status_line:?}")))?;
    let mut head = ResponseHead {
        status,
        content_length: None,
        content_range: None,
        chunked: false,
    };
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            return Err(FetchError::BadHead(format!("header {line:?}")));
        };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "content-length" => {
                head.content_length = Some(
                    value
                        .parse()
                        .map_err(|_| FetchError::BadHead(format!("Content-Length {value:?}")))?,
                );
            }
            "content-range" => {
                head.content_range = Some(
                    parse_content_range(value)
                        .ok_or_else(|| FetchError::BadHead(format!("Content-Range {value:?}")))?,
                );
            }
            "transfer-encoding" => head.chunked = value.to_ascii_lowercase().contains("chunked"),
            _ => {}
        }
    }
    Ok(Some((head, end + HEAD_END.len())))
}

/// Check `head` answers a request at `offset` for a file of `total` bytes,
/// and return how many body bytes follow.
///
/// # Errors
/// Anything other than exactly the bytes asked for.
pub fn check_head(head: &ResponseHead, offset: u64, total: u64) -> Result<u64, FetchError> {
    if head.chunked {
        return Err(FetchError::Chunked);
    }
    if head.status != STATUS_OK && head.status != STATUS_PARTIAL {
        return Err(FetchError::Status(head.status));
    }
    if offset > 0 && head.status == STATUS_OK {
        return Err(FetchError::RangeIgnored);
    }
    let want = total.saturating_sub(offset);
    if head.content_length != Some(want) {
        return Err(FetchError::BadLength(format!(
            "Content-Length {:?}, expected {want}",
            head.content_length
        )));
    }
    if head.status == STATUS_PARTIAL
        && head.content_range != Some((offset, total.saturating_sub(1), total))
    {
        return Err(FetchError::BadLength(format!(
            "Content-Range {:?}, expected bytes {offset}-{}/{total}",
            head.content_range,
            total.saturating_sub(1)
        )));
    }
    Ok(want)
}

/// A byte stream the fetch can read and write.
pub trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

/// One open connection to the pod.
pub struct Connection {
    /// The stream.
    pub io: Box<dyn Io>,
    /// Whatever must outlive the stream (the port-forward's own task).
    _guard: Option<Box<dyn std::any::Any + Send>>,
}

impl Connection {
    /// A connection over `io` with nothing else to keep alive.
    #[must_use]
    pub fn new(io: Box<dyn Io>) -> Self {
        Self { io, _guard: None }
    }

    /// A connection that keeps `guard` alive as long as it is open.
    #[must_use]
    pub fn with_guard(io: Box<dyn Io>, guard: Box<dyn std::any::Any + Send>) -> Self {
        Self {
            io,
            _guard: Some(guard),
        }
    }
}

/// Opens connections to the pod. The real one is [`KubeForwarder`].
#[async_trait]
pub trait Forwarder: Send + Sync {
    /// Open one connection.
    ///
    /// # Errors
    /// The I/O error, which the fetch retries.
    async fn connect(&self) -> std::io::Result<Connection>;
}

/// A port-forward to one pod through the Kubernetes API.
pub struct KubeForwarder {
    pods: Api<Pod>,
    pod: String,
    port: u16,
}

impl KubeForwarder {
    /// Forward to `port` of `pod`, in the namespace `pods` is scoped to.
    #[must_use]
    pub fn new(pods: Api<Pod>, pod: String, port: u16) -> Self {
        Self { pods, pod, port }
    }
}

#[async_trait]
impl Forwarder for KubeForwarder {
    async fn connect(&self) -> std::io::Result<Connection> {
        let mut forwarder = self
            .pods
            .portforward(&self.pod, &[self.port])
            .await
            .map_err(std::io::Error::other)?;
        let stream = forwarder
            .take_stream(self.port)
            .ok_or_else(|| std::io::Error::other(format!("no stream for port {}", self.port)))?;
        Ok(Connection::with_guard(
            Box::new(stream),
            Box::new(forwarder),
        ))
    }
}

/// How hard to try before giving up.
#[derive(Clone, Debug)]
pub struct RetryPolicy {
    /// Consecutive attempts that deliver no byte before giving up.
    pub max_stalled_attempts: u32,
    /// Base wait after such an attempt, multiplied by how many in a row.
    pub backoff: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_stalled_attempts: DEFAULT_MAX_STALLED_ATTEMPTS,
            backoff: Duration::from_millis(BACKOFF_BASE_MILLIS),
        }
    }
}

/// What a fetch cost, for the unit's log.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FetchStats {
    /// Compressed bytes received.
    pub bytes: u64,
    /// Wall-clock seconds, attempts and waits included.
    pub seconds: f64,
    /// Connections opened.
    pub attempts: u32,
}

impl FetchStats {
    /// The average rate in whole MiB per second; 0 for a zero duration.
    #[must_use]
    pub fn mib_per_second(&self) -> u64 {
        if self.seconds <= 0.0 {
            return 0;
        }
        // Whole MiB/s is all the log needs; the float is a measured duration.
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let rate = (self.bytes as f64 / BYTES_PER_MIB as f64 / self.seconds) as u64;
        rate
    }
}

/// How one attempt ended, short of finishing.
enum Attempt {
    /// Try again from the byte received.
    Retry(String),
    /// Stop: the answer is not one to build on.
    Fatal(FetchError),
}

/// One connection: request from the byte received, feed the body in.
async fn attempt<F: Forwarder + ?Sized>(
    forwarder: &F,
    file: &str,
    unpacker: &mut Unpacker,
) -> Result<(), Attempt> {
    let total = unpacker.declared_size();
    let offset = unpacker.received();
    let retry = |what: &str, e: &dyn std::fmt::Display| Attempt::Retry(format!("{what}: {e}"));
    let mut io = forwarder
        .connect()
        .await
        .map_err(|e| retry("connecting", &e))?;
    io.io
        .write_all(&request_bytes(file, offset))
        .await
        .map_err(|e| retry("sending the request", &e))?;

    let mut buf = Vec::new();
    let mut chunk = vec![0_u8; READ_CHUNK_BYTES];
    let (head, used) = loop {
        if let Some(found) = parse_head(&buf).map_err(Attempt::Fatal)? {
            break found;
        }
        let n = io
            .io
            .read(&mut chunk)
            .await
            .map_err(|e| retry("reading the response head", &e))?;
        if n == 0 {
            return Err(Attempt::Retry("closed before the response head".into()));
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let mut remaining = check_head(&head, offset, total).map_err(Attempt::Fatal)?;

    let first = &buf[used..];
    let take = usize::try_from(remaining).map_or(first.len(), |r| r.min(first.len()));
    unpacker
        .write_compressed(&first[..take])
        .map_err(Attempt::Fatal)?;
    remaining -= take as u64;
    while remaining > 0 {
        let n = io
            .io
            .read(&mut chunk)
            .await
            .map_err(|e| retry("reading the body", &e))?;
        if n == 0 {
            return Err(Attempt::Retry(format!(
                "connection closed with {remaining} bytes to go"
            )));
        }
        let take = usize::try_from(remaining).map_or(n, |r| r.min(n));
        unpacker
            .write_compressed(&chunk[..take])
            .map_err(Attempt::Fatal)?;
        remaining -= take as u64;
    }
    Ok(())
}

/// Fetch `file` into `unpacker`, resuming after interruptions, until every
/// declared byte has arrived. The caller calls [`Unpacker::finish`] next.
///
/// # Errors
/// A final [`FetchError`], or [`FetchError::Stalled`] after
/// `policy.max_stalled_attempts` attempts in a row that delivered nothing.
pub async fn fetch<F: Forwarder + ?Sized>(
    forwarder: &F,
    file: &str,
    unpacker: &mut Unpacker,
    policy: &RetryPolicy,
) -> Result<FetchStats, FetchError> {
    let started = Instant::now();
    let total = unpacker.declared_size();
    let mut attempts = 0_u32;
    let mut stalled = 0_u32;
    let mut last = String::new();
    while unpacker.received() < total {
        attempts += 1;
        let before = unpacker.received();
        match attempt(forwarder, file, unpacker).await {
            Ok(()) => {}
            Err(Attempt::Fatal(e)) => return Err(e),
            Err(Attempt::Retry(why)) => last = why,
        }
        if unpacker.received() > before {
            stalled = 0;
        } else if unpacker.received() < total {
            stalled += 1;
            if stalled >= policy.max_stalled_attempts {
                return Err(FetchError::Stalled { attempts, last });
            }
            tokio::time::sleep(policy.backoff * stalled).await;
        }
    }
    Ok(FetchStats {
        bytes: total,
        seconds: started.elapsed().as_secs_f64(),
        attempts,
    })
}

#[cfg(test)]
#[path = "artifact_fetch_tests.rs"]
mod artifact_fetch_tests;
