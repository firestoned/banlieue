// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! One file out of a single-layer container image (ADR-0197 Decision 2):
//! the shape an enclave image file (EIF) is published in,
//! `FROM scratch` plus one `COPY`.
//!
//! The pull is by digest only and fails closed:
//!
//! - the manifest is fetched by its digest, bounded in size and checked to
//!   hash to it, and must be a **single-architecture image manifest** (OCI
//!   or Docker schema 2). An image index or manifest list is refused: which
//!   platform a build unpacks must not rest on a guess;
//! - it must have **exactly one layer**, `tar` or `tar+gzip`, with an OCI or
//!   Docker media type, of at most the caller's bound plus
//!   [`TAR_OVERHEAD_MAX_BYTES`];
//! - the layer is streamed once: its bytes are hashed as they arrive and
//!   walked by [`crate::layer_tar::single_file`] at the same time (every
//!   gzip member, as Go's multistream reader in kairos-operator unpacks
//!   them, so the walk sees the tar stream the build unpacks), which
//!   hands the one file to the caller. The caller's result is returned only
//!   when the layer's digest and size match its descriptor **and** the walk
//!   accepted the whole archive; otherwise it is discarded.
//!
//! Nothing is written to disk.

use std::io::{self, Read};

use futures::StreamExt;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use tokio::sync::mpsc;
use tracing::info;

use crate::client::Client;
use crate::error::{Error, Result};
use crate::layer_tar::{WalkedFile, single_file};
use crate::manifest::{Descriptor, MANIFEST_MEDIA_TYPE, hex};
use crate::reference::{Reference, SHA256_PREFIX, require_digest};

/// Docker image manifest, schema 2.
pub const DOCKER_MANIFEST_MEDIA_TYPE: &str = "application/vnd.docker.distribution.manifest.v2+json";
/// OCI image index: refused.
pub const OCI_INDEX_MEDIA_TYPE: &str = "application/vnd.oci.image.index.v1+json";
/// Docker manifest list: refused.
pub const DOCKER_MANIFEST_LIST_MEDIA_TYPE: &str =
    "application/vnd.docker.distribution.manifest.list.v2+json";
/// OCI layer, uncompressed tar.
pub const OCI_LAYER_TAR: &str = "application/vnd.oci.image.layer.v1.tar";
/// OCI layer, gzip-compressed tar.
pub const OCI_LAYER_TAR_GZIP: &str = "application/vnd.oci.image.layer.v1.tar+gzip";
/// Docker layer, uncompressed tar.
pub const DOCKER_LAYER_TAR: &str = "application/vnd.docker.image.rootfs.diff.tar";
/// Docker layer, gzip-compressed tar.
pub const DOCKER_LAYER_TAR_GZIP: &str = "application/vnd.docker.image.rootfs.diff.tar.gzip";

/// Room for the tar headers, padding and end-of-archive marker around the
/// one file: the layer (compressed or not) and its decompressed stream may
/// exceed the file's bound by at most this much. A handful of headers needs
/// a few KiB; gzip of incompressible data adds well under 1%.
pub const TAR_OVERHEAD_MAX_BYTES: u64 = 1024 * 1024;

/// Chunks in flight between the download and the tar walk.
const CHANNEL_DEPTH: usize = 16;
/// The schema version of every image manifest accepted.
const MANIFEST_SCHEMA_VERSION: u32 = 2;

/// How a layer's tar stream is stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayerCompression {
    /// Uncompressed tar.
    None,
    /// Gzip-compressed tar.
    Gzip,
}

/// The one file read out of an image.
#[derive(Debug)]
pub struct ImageFile<T> {
    /// The image's manifest digest, `sha256:<hex>`.
    pub manifest_digest: String,
    /// The layer's digest, `sha256:<hex>`.
    pub layer_digest: String,
    /// The file's length in bytes.
    pub len: u64,
    /// What the caller's `consume` returned for the file.
    pub value: T,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ManifestView {
    schema_version: Option<u32>,
    #[serde(default)]
    media_type: Option<String>,
    #[serde(default)]
    config: Option<Descriptor>,
    #[serde(default)]
    layers: Option<Vec<Descriptor>>,
    #[serde(default)]
    manifests: Option<serde_json::Value>,
}

/// The `Accept` header of a manifest fetch: the two image manifest types,
/// and the two index types too, so a registry answers an index with the
/// index (refused by name) rather than with a confusing 404.
#[must_use]
pub fn manifest_accept() -> String {
    [
        MANIFEST_MEDIA_TYPE,
        DOCKER_MANIFEST_MEDIA_TYPE,
        OCI_INDEX_MEDIA_TYPE,
        DOCKER_MANIFEST_LIST_MEDIA_TYPE,
    ]
    .join(", ")
}

/// The compression a layer media type names, or `None` for any type this
/// module does not accept (zstd, foreign or non-distributable layers, an
/// artifact's own types).
#[must_use]
pub fn layer_compression(media_type: &str) -> Option<LayerCompression> {
    match media_type {
        OCI_LAYER_TAR | DOCKER_LAYER_TAR => Some(LayerCompression::None),
        OCI_LAYER_TAR_GZIP | DOCKER_LAYER_TAR_GZIP => Some(LayerCompression::Gzip),
        _ => None,
    }
}

/// Check a manifest's verified bytes are a single-architecture image
/// manifest with exactly one accepted layer, and return that layer and its
/// compression. `content_type` is the type it was served with, used when the
/// body has no `mediaType` (optional in OCI).
///
/// # Errors
/// [`Error::Manifest`] naming what is wrong: an index or manifest list,
/// another media type, a schema version other than 2, no config, not
/// exactly one layer, a layer media type not accepted, a malformed layer
/// digest.
pub fn parse_image_manifest(
    bytes: &[u8],
    content_type: Option<&str>,
) -> Result<(Descriptor, LayerCompression)> {
    let view: ManifestView = serde_json::from_slice(bytes)
        .map_err(|e| Error::Manifest(format!("not an image manifest: {e}")))?;
    let served = content_type.map(|t| t.split(';').next().unwrap_or(t).trim());
    let media_type = view.media_type.as_deref().or(served).unwrap_or_default();
    let is_index = view.manifests.is_some()
        || media_type == OCI_INDEX_MEDIA_TYPE
        || media_type == DOCKER_MANIFEST_LIST_MEDIA_TYPE;
    if is_index {
        return Err(Error::Manifest(
            "an image index is not accepted: name a single-architecture image manifest by its digest"
                .into(),
        ));
    }
    if media_type != MANIFEST_MEDIA_TYPE && media_type != DOCKER_MANIFEST_MEDIA_TYPE {
        return Err(Error::Manifest(format!(
            "media type {media_type:?} is not an image manifest"
        )));
    }
    if view.schema_version != Some(MANIFEST_SCHEMA_VERSION) {
        return Err(Error::Manifest(format!(
            "schema version {:?} is not {MANIFEST_SCHEMA_VERSION}",
            view.schema_version
        )));
    }
    if view.config.is_none() {
        return Err(Error::Manifest("the manifest has no config".into()));
    }
    let layers = view.layers.unwrap_or_default();
    let [layer] = layers.as_slice() else {
        return Err(Error::Manifest(format!(
            "expected exactly one layer, found {}",
            layers.len()
        )));
    };
    let compression = layer_compression(&layer.media_type).ok_or_else(|| {
        Error::Manifest(format!(
            "layer media type {} is not a tar or tar+gzip layer",
            layer.media_type
        ))
    })?;
    require_digest(&layer.digest)?;
    Ok((layer.clone(), compression))
}

/// A blocking reader over the chunks the download sends.
struct ChannelReader {
    rx: mpsc::Receiver<Vec<u8>>,
    chunk: Vec<u8>,
    at: usize,
}

impl Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.at == self.chunk.len() {
            match self.rx.blocking_recv() {
                Some(next) => {
                    self.chunk = next;
                    self.at = 0;
                }
                None => return Ok(0),
            }
        }
        let n = buf.len().min(self.chunk.len() - self.at);
        buf[..n].copy_from_slice(&self.chunk[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

/// A reader that fails once more than `cap` bytes have come through it, so
/// a gzip layer cannot decompress without bound.
struct Capped<R> {
    inner: R,
    cap: u64,
    seen: u64,
}

impl<R: Read> Read for Capped<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.seen += n as u64;
        if self.seen > self.cap {
            return Err(io::Error::other(format!(
                "the layer decompresses to more than {} bytes",
                self.cap
            )));
        }
        Ok(n)
    }
}

/// Walk the layer read from `raw` (stored with `compression`), then drain
/// whatever of `raw` is left so the download never stalls on a full channel.
fn walk_layer<T, F>(
    raw: ChannelReader,
    compression: LayerCompression,
    wanted: &str,
    max_file_bytes: u64,
    cap: u64,
    consume: F,
) -> Result<WalkedFile<T>>
where
    F: FnOnce(&mut dyn Read) -> T,
{
    let (walked, mut rest) = match compression {
        LayerCompression::None => {
            let mut capped = Capped {
                inner: raw,
                cap,
                seen: 0,
            };
            let walked = single_file(&mut capped, wanted, max_file_bytes, consume);
            (walked, capped.inner)
        }
        LayerCompression::Gzip => {
            let mut capped = Capped {
                // Every member, as Go's multistream reader unpacks them: a
                // later member is part of the same tar stream.
                inner: flate2::read::MultiGzDecoder::new(raw),
                cap,
                seen: 0,
            };
            let walked = single_file(&mut capped, wanted, max_file_bytes, consume);
            (walked, capped.inner.into_inner())
        }
    };
    let _ = io::copy(&mut rest, &mut io::sink());
    walked
}

impl Client {
    /// Read the one file `wanted` (a relative path, such as
    /// `usr/share/banlieue/enclave/enclave.eif`) out of the single-layer
    /// image `r`, which must be addressed by digest. `consume` is called on a
    /// blocking thread with a reader over the file's bytes, at most
    /// `max_file_bytes` of them; its result is returned only when everything
    /// the module documentation lists has been checked.
    ///
    /// # Errors
    /// [`Error::Reference`] without a digest; [`Error::Manifest`] for a
    /// manifest of the wrong shape or a layer over the bound;
    /// [`Error::DigestMismatch`] for a manifest or layer that does not hash
    /// to its digest; [`Error::Layer`] for a layer holding anything but the
    /// file and its parent directories; transport, auth or registry errors.
    pub async fn pull_image_file<T, F>(
        &self,
        r: &Reference,
        wanted: &str,
        max_file_bytes: u64,
        consume: F,
    ) -> Result<ImageFile<T>>
    where
        F: FnOnce(&mut dyn Read) -> T + Send + 'static,
        T: Send + 'static,
    {
        let (content_type, bytes) = self.manifest_bytes(r, &manifest_accept()).await?;
        let manifest_digest = r.digest.clone().unwrap_or_default();
        let (layer, compression) = parse_image_manifest(&bytes, content_type.as_deref())?;
        let cap = max_file_bytes.saturating_add(TAR_OVERHEAD_MAX_BYTES);
        if layer.size > cap {
            return Err(Error::Manifest(format!(
                "the layer is {} bytes, over the {cap}-byte bound",
                layer.size
            )));
        }
        let resp = self.get_blob(r, &layer.digest).await?;

        let (tx, rx) = mpsc::channel(CHANNEL_DEPTH);
        let wanted_owned = wanted.to_string();
        let walk = tokio::task::spawn_blocking(move || {
            let raw = ChannelReader {
                rx,
                chunk: Vec::new(),
                at: 0,
            };
            walk_layer(
                raw,
                compression,
                &wanted_owned,
                max_file_bytes,
                cap,
                consume,
            )
        });

        let mut hasher = Sha256::new();
        let mut received: u64 = 0;
        let mut sender = Some(tx);
        let mut stream = resp.bytes_stream();
        let downloaded: Result<()> = async {
            while let Some(chunk) = stream.next().await {
                let chunk = chunk?;
                received += chunk.len() as u64;
                if received > layer.size {
                    return Err(Error::Manifest(format!(
                        "the layer is larger than its declared {} bytes",
                        layer.size
                    )));
                }
                hasher.update(&chunk);
                // A walk that has already refused the layer stops listening;
                // the bytes are still hashed, so a digest mismatch is
                // reported as what it is.
                let delivered = match &sender {
                    Some(tx) => tx.send(chunk.to_vec()).await.is_ok(),
                    None => false,
                };
                if !delivered {
                    sender = None;
                }
            }
            Ok(())
        }
        .await;
        drop(sender);
        let walked = walk
            .await
            .map_err(|e| Error::Io(io::Error::other(e.to_string())))?;
        downloaded?;
        let actual = format!("{SHA256_PREFIX}{}", hex(&hasher.finalize()));
        if actual != layer.digest {
            return Err(Error::DigestMismatch {
                expected: layer.digest.clone(),
                actual,
            });
        }
        if received != layer.size {
            return Err(Error::Manifest(format!(
                "the layer is {received} bytes, declared {}",
                layer.size
            )));
        }
        let walked = walked?;
        info!(%manifest_digest, layer_digest = %layer.digest, len = walked.len, "read one file out of an image");
        Ok(ImageFile {
            manifest_digest,
            layer_digest: layer.digest,
            len: walked.len,
            value: walked.value,
        })
    }
}

#[cfg(test)]
#[path = "image_file_tests.rs"]
mod image_file_tests;
