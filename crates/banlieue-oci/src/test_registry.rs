// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! An in-memory OCI registry served on loopback, for this crate's tests: just
//! the calls the client makes (no network, no real registry). Shared by the
//! microvm and image-file tests.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::client::Client;
use crate::manifest::{Manifest, sha256_digest};
use crate::reference::Reference;

const KIB: usize = 1024;
const HEADER_END: &[u8] = b"\r\n\r\n";
const READ_CHUNK: usize = 16 * KIB;

/// A stored manifest: its bytes and the `Content-Type` it is served with.
struct StoredManifest {
    body: Vec<u8>,
    content_type: Option<String>,
}

#[derive(Default)]
struct State {
    blobs: HashMap<String, Vec<u8>>,
    manifests: HashMap<String, StoredManifest>,
}

/// An in-memory registry: just the calls the client makes.
pub(crate) struct Fake {
    state: Arc<Mutex<State>>,
    addr: String,
}

impl Fake {
    pub(crate) async fn start() -> Self {
        crate::install_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let state = Arc::new(Mutex::new(State::default()));
        let shared = state.clone();
        tokio::spawn(async move {
            loop {
                let Ok((conn, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(serve(conn, shared.clone()));
            }
        });
        Self { state, addr }
    }

    pub(crate) fn client(&self) -> Client {
        Client::new(
            reqwest::Client::new(),
            crate::Credentials {
                username: None,
                password: None,
            },
            true,
        )
    }

    pub(crate) fn reference(&self) -> Reference {
        Reference::parse(&format!("{}/sandbox/image", self.addr)).unwrap()
    }

    /// The registry's `host:port`.
    pub(crate) fn addr(&self) -> &str {
        &self.addr
    }

    /// Whether a blob is stored under `digest`.
    pub(crate) fn has_blob(&self, digest: &str) -> bool {
        self.state.lock().unwrap().blobs.contains_key(digest)
    }

    /// Forget the blob under `digest` (a registry that lost it).
    pub(crate) fn remove_blob(&self, digest: &str) {
        self.state.lock().unwrap().blobs.remove(digest);
    }

    pub(crate) fn blob_count(&self) -> usize {
        self.state.lock().unwrap().blobs.len()
    }

    /// Store `bytes` as a blob under their own digest.
    pub(crate) fn put_blob(&self, bytes: &[u8]) -> String {
        let digest = sha256_digest(bytes);
        self.state
            .lock()
            .unwrap()
            .blobs
            .insert(digest.clone(), bytes.to_vec());
        digest
    }

    /// Store a blob under `digest` with different content (a lying registry).
    pub(crate) fn put_blob_as(&self, digest: &str, bytes: &[u8]) {
        self.state
            .lock()
            .unwrap()
            .blobs
            .insert(digest.to_string(), bytes.to_vec());
    }

    /// Store a manifest and return its reference by digest.
    pub(crate) fn put_manifest(&self, manifest: &Manifest) -> Reference {
        let body = serde_json::to_vec(manifest).unwrap();
        self.put_manifest_bytes(&body, None)
    }

    /// Store `body` under `digest`, which it does not hash to (a lying
    /// registry), and return that reference.
    pub(crate) fn put_manifest_as(&self, digest: &str, body: &[u8]) -> Reference {
        self.state.lock().unwrap().manifests.insert(
            digest.to_string(),
            StoredManifest {
                body: body.to_vec(),
                content_type: None,
            },
        );
        self.reference().with_digest(digest)
    }

    /// Store raw manifest bytes, served with `content_type` when given, and
    /// return their reference by digest.
    pub(crate) fn put_manifest_bytes(&self, body: &[u8], content_type: Option<&str>) -> Reference {
        let digest = sha256_digest(body);
        self.state.lock().unwrap().manifests.insert(
            digest.clone(),
            StoredManifest {
                body: body.to_vec(),
                content_type: content_type.map(str::to_string),
            },
        );
        self.reference().with_digest(&digest)
    }
}

fn split_head(buf: &[u8]) -> Option<usize> {
    buf.windows(HEADER_END.len())
        .position(|w| w == HEADER_END)
        .map(|i| i + HEADER_END.len())
}

async fn respond(conn: &mut tokio::net::TcpStream, status: &str, headers: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = conn.write_all(head.as_bytes()).await;
    let _ = conn.write_all(body).await;
    let _ = conn.shutdown().await;
}

async fn serve(mut conn: tokio::net::TcpStream, state: Arc<Mutex<State>>) {
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; READ_CHUNK];
    let head_len = loop {
        if let Some(n) = split_head(&buf) {
            break n;
        }
        match conn.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_len]).into_owned();
    let mut lines = head.lines();
    let request = lines.next().unwrap_or_default().to_string();
    let content_length: usize = lines
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse().ok())
        .unwrap_or(0);
    while buf.len() < head_len + content_length {
        match conn.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let body = buf[head_len..head_len + content_length].to_vec();
    let mut parts = request.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    let (path, query) = target.split_once('?').unwrap_or((target, ""));

    let (status, headers, payload) = route(&state, method, path, query, &body);
    respond(&mut conn, status, &headers, &payload).await;
}

fn route(
    state: &Mutex<State>,
    method: &str,
    path: &str,
    query: &str,
    body: &[u8],
) -> (&'static str, String, Vec<u8>) {
    const NOT_FOUND: &str = "404 Not Found";
    let mut st = state.lock().unwrap();
    if let Some((_, digest)) = path.split_once("/blobs/sha256:") {
        let digest = format!("sha256:{digest}");
        return match (method, st.blobs.get(&digest)) {
            ("HEAD", Some(_)) => ("200 OK", String::new(), Vec::new()),
            ("GET", Some(b)) => ("200 OK", String::new(), b.clone()),
            _ => (NOT_FOUND, String::new(), Vec::new()),
        };
    }
    if method == "POST" && path.ends_with("/blobs/uploads/") {
        let loc = format!("Location: {path}session\r\n");
        return ("202 Accepted", loc, Vec::new());
    }
    if method == "PUT" && path.ends_with("/blobs/uploads/session") {
        let digest = query
            .strip_prefix("digest=")
            .unwrap_or_default()
            .to_string();
        if sha256_digest(body) != digest {
            return ("400 Bad Request", String::new(), Vec::new());
        }
        st.blobs.insert(digest, body.to_vec());
        return ("201 Created", String::new(), Vec::new());
    }
    if let Some((_, reference)) = path.split_once("/manifests/") {
        if method == "PUT" {
            let digest = sha256_digest(body);
            let stored = |b: &[u8]| StoredManifest {
                body: b.to_vec(),
                content_type: None,
            };
            st.manifests.insert(digest, stored(body));
            st.manifests.insert(reference.to_string(), stored(body));
            return ("201 Created", String::new(), Vec::new());
        }
        if let (true, Some(m)) = (method == "GET", st.manifests.get(reference)) {
            let headers = m
                .content_type
                .as_ref()
                .map(|t| format!("Content-Type: {t}\r\n"))
                .unwrap_or_default();
            return ("200 OK", headers, m.body.clone());
        }
    }
    (NOT_FOUND, String::new(), Vec::new())
}
