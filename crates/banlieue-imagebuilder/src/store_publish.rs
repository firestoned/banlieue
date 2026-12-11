// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `banlieue imagebuilder publish`: gzip one build artifact into the artifact
//! store and exit (ADR-0190 Decisions 3 and 9).
//!
//! Runs inside the Job [`crate::reconciler::publish::build_publish_job`]
//! creates, with the artifacts PVC mounted read-only and the store mounted
//! read-write. In one pass it reads the raw disk, hashes it, gzips it and
//! hashes the gzip, into a temporary name inside the store; it checks the raw
//! hash against the one the build measured, then renames the file to
//! `<vmimage>-<raw sha256>.raw.gz`. The result is a JSON object in the
//! termination-message file, which is the Job's only output: the controller
//! reads and validates it before recording it as
//! `VMImage.status.buildArtifact.served`. It never talks to the Kubernetes
//! API, so the controller never touches the bytes.
//!
//! **Store garbage collection** (ADR-0190 Decision 9) happens here, after a
//! successful publish: the Job is told, with `--keep`, every file some
//! `VMImage` currently names, and removes the store files that are not in
//! that list and are older than the grace period, plus abandoned partial
//! files older than it. The grace period keeps a publish that is still
//! running (or finished after the list was made) from being removed. The
//! consequence is that a deleted `VMImage`'s file is removed by the next
//! publish, not at once.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result, bail};
use banlieue_oci::manifest::hex;
use clap::Args;
use flate2::Compression;
use flate2::write::GzEncoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tracing::{info, warn};

use crate::file_digest::{READ_BUFFER_BYTES, SHA256_PREFIX};

/// Kubernetes' default `terminationMessagePath`.
const TERMINATION_LOG: &str = "/dev/termination-log";
/// Suffix of a file in the store.
pub const STORE_FILE_SUFFIX: &str = ".raw.gz";
/// Marks the temporary name a publish writes under (after a leading dot and
/// the target name), so an abandoned one can be told from a stored file.
const PARTIAL_MARKER: &str = ".partial-";
/// A hex SHA-256 is this long.
const SHA256_HEX_LEN: usize = 64;
/// How long an unreferenced file, or an abandoned partial one, is left alone.
pub const DEFAULT_GC_GRACE_SECS: u64 = 3600;

/// Arguments for `banlieue imagebuilder publish`.
#[derive(Debug, Args)]
pub struct PublishArgs {
    /// The raw disk to publish, on the artifacts PVC.
    #[arg(long)]
    pub source: PathBuf,

    /// The artifact store's mount.
    #[arg(long)]
    pub store_dir: PathBuf,

    /// The `VMImage`'s name: the first part of the file's name.
    #[arg(long)]
    pub vmimage: String,

    /// The raw disk's SHA-256 as the build measured it (`sha256:<hex>` or
    /// bare hex). The publish fails if what it reads hashes differently.
    #[arg(long)]
    pub expect_sha256: String,

    /// A store file some `VMImage` currently names; repeatable. Everything
    /// else older than the grace period is removed after the publish.
    #[arg(long)]
    pub keep: Vec<String>,

    /// Seconds an unreferenced store file is left alone.
    #[arg(long, default_value_t = DEFAULT_GC_GRACE_SECS)]
    pub gc_grace_secs: u64,

    /// Where to write the result.
    #[arg(long, default_value = TERMINATION_LOG)]
    pub termination_log: PathBuf,
}

/// What a publish produced; the Job's termination message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Published {
    /// File name in the store.
    pub file: String,
    /// SHA-256 of the raw disk, hex.
    pub raw_sha256: String,
    /// Size of the raw disk in bytes.
    pub raw_size: u64,
    /// SHA-256 of the stored gzip, hex.
    pub compressed_sha256: String,
    /// Size of the stored gzip in bytes.
    pub compressed_size: u64,
}

/// The store file for a `VMImage` and a raw disk hash.
#[must_use]
pub fn store_file_name(vmimage: &str, raw_sha256: &str) -> String {
    format!("{vmimage}-{raw_sha256}{STORE_FILE_SUFFIX}")
}

/// Whether `name` is a plain store file name: a Kubernetes-style name part
/// (letters, digits, `.`, `_`, `-`), no leading dot, ending in
/// [`STORE_FILE_SUFFIX`]. Never a path.
#[must_use]
pub fn is_store_file_name(name: &str) -> bool {
    let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    !name.starts_with('.') && name.ends_with(STORE_FILE_SUFFIX) && name.chars().all(plain)
}

/// Whether `name` is an abandoned-publish temporary: a dot file carrying
/// [`PARTIAL_MARKER`].
#[must_use]
pub fn is_partial_name(name: &str) -> bool {
    name.starts_with('.') && name.contains(PARTIAL_MARKER)
}

/// One directory entry of the store, for [`gc_candidates`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreEntry {
    /// File name.
    pub name: String,
    /// Time since it was last modified.
    pub age: Duration,
}

/// The files to remove: store files nobody `keep`s and abandoned partial
/// files, each older than `grace`. Anything else in the directory (a
/// `lost+found`, a stray file) is not ours and is never listed.
#[must_use]
pub fn gc_candidates(
    entries: &[StoreEntry],
    keep: &BTreeSet<String>,
    grace: Duration,
) -> Vec<String> {
    entries
        .iter()
        .filter(|e| e.age > grace)
        .filter(|e| {
            (is_store_file_name(&e.name) && !keep.contains(&e.name)) || is_partial_name(&e.name)
        })
        .map(|e| e.name.clone())
        .collect()
}

/// Remove [`gc_candidates`] from `dir`; returns the names removed.
///
/// # Errors
/// The directory cannot be listed. A file that cannot be removed is logged
/// and skipped: a failed sweep must not fail a publish that succeeded.
pub fn sweep_store(
    dir: &Path,
    keep: &BTreeSet<String>,
    grace: Duration,
) -> std::io::Result<Vec<String>> {
    let now = SystemTime::now();
    let entries: Vec<StoreEntry> = fs::read_dir(dir)?
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let meta = e.metadata().ok()?;
            meta.is_file().then_some(())?;
            let age = now
                .duration_since(meta.modified().ok()?)
                .unwrap_or_default();
            Some(StoreEntry { name, age })
        })
        .collect();
    let mut removed = Vec::new();
    for name in gc_candidates(&entries, keep, grace) {
        match fs::remove_file(dir.join(&name)) {
            Ok(()) => removed.push(name),
            Err(e) => warn!(file = %name, error = %e, "could not remove a stale store file"),
        }
    }
    Ok(removed)
}

/// Counts and hashes what passes through it.
struct Hashing<W> {
    inner: W,
    hasher: Sha256,
    len: u64,
}

impl<W: Write> Write for Hashing<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.len += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// The bare hex of `value`, which may carry the `sha256:` prefix.
fn bare_hex(value: &str) -> &str {
    value.strip_prefix(SHA256_PREFIX).unwrap_or(value)
}

/// Publish `args.source` into `args.store_dir`.
///
/// # Errors
/// The source cannot be read, its hash is not `args.expect_sha256`, the
/// expected hash is not a SHA-256, or the store cannot be written. Nothing
/// is left in the store on failure (the temporary file is removed).
pub fn publish_blocking(args: &PublishArgs) -> Result<Published> {
    let expected = bare_hex(&args.expect_sha256).to_ascii_lowercase();
    if expected.len() != SHA256_HEX_LEN || !expected.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("{:?} is not a SHA-256", args.expect_sha256);
    }
    let tmp = args.store_dir.join(format!(
        ".{}{PARTIAL_MARKER}{}",
        args.vmimage,
        std::process::id()
    ));
    let result = write_gzip(
        &args.source,
        &tmp,
        &expected,
        &args.vmimage,
        &args.store_dir,
    );
    if result.is_err() {
        // Best effort: the sweep removes it later if this fails too.
        let _ = fs::remove_file(&tmp);
    }
    let published = result?;

    let log = serde_json::to_string(&published).context("encoding the result")?;
    fs::write(&args.termination_log, log)
        .with_context(|| format!("writing {}", args.termination_log.display()))?;

    let keep: BTreeSet<String> = args
        .keep
        .iter()
        .cloned()
        .chain(std::iter::once(published.file.clone()))
        .collect();
    match sweep_store(
        &args.store_dir,
        &keep,
        Duration::from_secs(args.gc_grace_secs),
    ) {
        Ok(removed) if !removed.is_empty() => info!(?removed, "removed stale store files"),
        Ok(_) => {}
        Err(e) => warn!(error = %e, "could not sweep the artifact store"),
    }
    Ok(published)
}

/// Gzip `source` into `tmp`, verify its raw hash is `expected`, and rename
/// it to its final name in `store_dir`.
fn write_gzip(
    source: &Path,
    tmp: &Path,
    expected: &str,
    vmimage: &str,
    store_dir: &Path,
) -> Result<Published> {
    let out = File::create(tmp).with_context(|| format!("creating {}", tmp.display()))?;
    let hashing = Hashing {
        inner: BufWriter::with_capacity(READ_BUFFER_BYTES, out),
        hasher: Sha256::new(),
        len: 0,
    };
    let mut encoder = GzEncoder::new(hashing, Compression::default());
    let mut reader = BufReader::with_capacity(
        READ_BUFFER_BYTES,
        File::open(source).with_context(|| format!("opening {}", source.display()))?,
    );
    let mut raw_hasher = Sha256::new();
    let mut raw_size = 0u64;
    let mut buf = vec![0u8; READ_BUFFER_BYTES];
    loop {
        let n = reader
            .read(&mut buf)
            .with_context(|| format!("reading {}", source.display()))?;
        if n == 0 {
            break;
        }
        raw_hasher.update(&buf[..n]);
        raw_size += n as u64;
        encoder.write_all(&buf[..n]).context("compressing")?;
    }
    let mut hashing = encoder.finish().context("finishing the gzip")?;
    hashing.flush().context("flushing the store file")?;
    hashing
        .inner
        .get_ref()
        .sync_all()
        .context("syncing the store file")?;

    let raw_sha256 = hex(&raw_hasher.finalize());
    if raw_sha256 != expected {
        bail!("the raw disk hashes to {raw_sha256}, which does not match the build's {expected}");
    }
    let file = store_file_name(vmimage, &raw_sha256);
    fs::rename(tmp, store_dir.join(&file)).with_context(|| format!("publishing {file}"))?;
    Ok(Published {
        file,
        raw_sha256,
        raw_size,
        compressed_sha256: hex(&hashing.hasher.finalize()),
        compressed_size: hashing.len,
    })
}

/// Run `banlieue imagebuilder publish` on a blocking thread, then log and
/// print the result.
///
/// # Errors
/// As [`publish_blocking`].
pub async fn run(args: PublishArgs) -> Result<()> {
    info!(source = %args.source.display(), vmimage = %args.vmimage, "publishing build artifact");
    let published = tokio::task::spawn_blocking(move || publish_blocking(&args))
        .await
        .context("publish task")??;
    info!(file = %published.file, compressed = published.compressed_size, "published");
    println!("{}", serde_json::to_string(&published)?);
    Ok(())
}

#[cfg(test)]
#[path = "store_publish_tests.rs"]
mod store_publish_tests;
