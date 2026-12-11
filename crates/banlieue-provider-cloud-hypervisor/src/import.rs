// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `banlieue provider cloud-hypervisor import`: put one image into every
//! storage class's cache, and exit (ADR-0064 Decision 3, ADR-0190 Decision 6).
//!
//! Two sources, chosen by what the import unit's environment carries. A
//! **served** target (`SERVED_FILE` and the hashes) is fetched from the
//! cluster's artifact store by port-forward, verified and unpacked
//! ([`crate::artifact_fetch`]); a **registry** reference is pulled by digest as
//! before. Either way a pulled file is the provider's alone to evict.
//!
//! Runs in the template unit instance [`crate::vmimage::import_unit`] names, as
//! the provider's user, able to write the image caches and nothing else.
//! It re-checks its arguments against the host config rather than trusting
//! them: the reference must be a digest in the host's own repository, and
//! the file must be that digest's cache name.
//!
//! The image is pulled once, into the first class that lacks it only when
//! no class holds it yet; every other class gets a reflink (or a copy)
//! through a temporary name and a rename. A digest mismatch fails the pull
//! and nothing is renamed into place. Nothing here writes status: the
//! reconciler reads the cache and the unit's result.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, anyhow, bail};
use banlieue_oci::{Client, Credentials, Reference};
use clap::Args;
use k8s_openapi::api::core::v1::Pod;
use kube::Api;
use tracing::info;

use crate::artifact_fetch::{Expected, KubeForwarder, RetryPolicy, Unpacker, fetch};
use crate::host_config::{ArtifactsSection, HostConfig};
use crate::sys;
use crate::vmimage::{
    PulledMarker, ServedTarget, check_reference, image_dirs, same_content_file,
    served_target_from_parts, write_marker,
};

/// A cached image: the provider's user and group, nobody else, as for an
/// admin-placed one.
pub const CACHE_FILE_MODE: u32 = 0o640;

/// Suffix of a copy not yet renamed into place.
const PARTIAL_SUFFIX: &str = ".partial";

/// Arguments for `banlieue provider cloud-hypervisor import`. Each also reads
/// an environment variable (`--raw-sha256` reads `RAW_DIGEST`, the rest the
/// flag's name in capitals), so the unit's environment file carries either
/// form without a different `ExecStart`. The names are letters and
/// underscores only, which is all [`crate::systemd::EnvFile`] accepts.
#[derive(Debug, Args)]
pub struct ImportArgs {
    /// `registry/repository@sha256:<hex>`: the registry route (ADR-0064).
    #[arg(long, env = "REFERENCE")]
    pub reference: Option<String>,

    /// Cache file name: `sha256-<hex>.raw` for the registry route,
    /// `<vmimage-name>-<raw sha256>.raw` for a served one.
    #[arg(long, env = "FILE")]
    pub file: String,

    /// The file in the artifact store, `<name>.raw.gz`: the served route.
    #[arg(long, env = "SERVED_FILE")]
    pub served_file: Option<String>,

    /// The `VMImage` name the cache file is labelled with.
    #[arg(long, env = "VMIMAGE_NAME")]
    pub vmimage_name: Option<String>,

    /// The `VMImage` UID, recorded in the file's `.pulled` marker.
    #[arg(long, env = "VMIMAGE_UID")]
    pub vmimage_uid: Option<String>,

    /// SHA-256 of the raw disk, hex.
    #[arg(long, env = "RAW_DIGEST")]
    pub raw_sha256: Option<String>,

    /// SHA-256 of the gzipped file, hex.
    #[arg(long, env = "COMPRESSED_DIGEST")]
    pub compressed_sha256: Option<String>,

    /// Raw disk size, bytes.
    #[arg(long, env = "RAW_SIZE")]
    pub raw_size: Option<u64>,

    /// Gzipped file size, bytes.
    #[arg(long, env = "COMPRESSED_SIZE")]
    pub compressed_size: Option<u64>,
}

/// The served target in `args`, re-validated: the unit trusts nothing in its
/// environment that the checks in [`crate::vmimage`] would refuse, and the
/// file name must be the one those checks derive.
///
/// # Errors
/// A missing or unsafe field, or a cache name that does not match.
pub fn served_target_from_args(args: &ImportArgs) -> Result<ServedTarget> {
    let need = |v: &Option<String>, what: &str| {
        v.clone()
            .ok_or_else(|| anyhow!("--{what} is required for a served image"))
    };
    let target = served_target_from_parts(
        &need(&args.vmimage_name, "vmimage-name")?,
        &need(&args.served_file, "served-file")?,
        &need(&args.raw_sha256, "raw-sha256")?,
        &need(&args.compressed_sha256, "compressed-sha256")?,
        args.raw_size
            .ok_or_else(|| anyhow!("--raw-size is required for a served image"))?,
        args.compressed_size
            .ok_or_else(|| anyhow!("--compressed-size is required for a served image"))?,
    )
    .map_err(|(_, why)| anyhow!(why))?;
    if target.file != args.file {
        bail!(
            "--file {} is not the cache name of {} ({})",
            args.file,
            target.served_file,
            target.file
        );
    }
    Ok(target)
}

/// Where a served image's bytes come from.
#[derive(Debug, PartialEq, Eq)]
pub enum Source {
    /// A storage class already holds the file.
    Held(PathBuf),
    /// A pulled file of the same raw hash, under another image name.
    SameContent(PathBuf),
    /// Nothing here has it: fetch from the artifact store.
    Fetch,
}

/// Decide where `target` comes from and which caches still lack it.
#[must_use]
pub fn choose_source(dirs: &[PathBuf], target: &ServedTarget) -> (Source, Vec<PathBuf>) {
    let plan = copy_plan(dirs, &target.file);
    if let Some(held) = plan.source {
        return (Source::Held(held), plan.missing);
    }
    match same_content_file(dirs, &target.raw_sha256) {
        Some(same) => (Source::SameContent(same), plan.missing),
        None => (Source::Fetch, plan.missing),
    }
}

/// [`place_copy`], then the `.pulled` marker beside the copy.
///
/// # Errors
/// The I/O error.
pub fn place_marked(src: &Path, dest: &Path, marker: &PulledMarker) -> std::io::Result<()> {
    place_copy(src, dest)?;
    write_marker(dest, marker)
}

/// Where the image comes from, and where it must go.
#[derive(Debug, PartialEq, Eq)]
pub struct CopyPlan {
    /// A class that already holds the file, if any: copied from, not pulled.
    pub source: Option<PathBuf>,
    /// Cache paths still missing it, in class order.
    pub missing: Vec<PathBuf>,
}

/// Decide from the caches as they are now.
#[must_use]
pub fn copy_plan(dirs: &[PathBuf], file: &str) -> CopyPlan {
    let paths: Vec<PathBuf> = dirs.iter().map(|d| d.join(file)).collect();
    CopyPlan {
        source: paths.iter().find(|p| p.is_file()).cloned(),
        missing: paths.into_iter().filter(|p| !p.is_file()).collect(),
    }
}

/// Reflink (or copy) `src` to `dest` through a temporary name.
///
/// # Errors
/// The I/O error; the temporary file is removed.
pub fn place_copy(src: &Path, dest: &Path) -> std::io::Result<()> {
    let mut tmp = dest.as_os_str().to_owned();
    tmp.push(PARTIAL_SUFFIX);
    let tmp = PathBuf::from(tmp);
    let _ = std::fs::remove_file(&tmp);
    let placed = sys::clone_file(src, &tmp).and_then(|(file, _)| {
        file.set_permissions(std::fs::Permissions::from_mode(CACHE_FILE_MODE))?;
        file.sync_all()?;
        std::fs::rename(&tmp, dest)
    });
    if placed.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    placed
}

/// Import and exit.
///
/// # Errors
/// A refused target, a fetch, registry or hash failure, or a copy failure.
/// The unit then fails, and the reconciler reports why.
pub async fn run(config_path: &Path, args: ImportArgs) -> Result<()> {
    let config = HostConfig::load(config_path)
        .with_context(|| format!("loading {}", config_path.display()))?;
    if args.served_file.is_some() {
        return run_served(&config, &args).await;
    }
    run_registry(&config, config_path, &args).await
}

/// The served route (ADR-0190 Decision 6).
async fn run_served(config: &HostConfig, args: &ImportArgs) -> Result<()> {
    let target = served_target_from_args(args)?;
    let Some(section) = config.artifacts.as_ref() else {
        bail!("no [artifacts] section in this host's config");
    };
    let uid = args
        .vmimage_uid
        .clone()
        .ok_or_else(|| anyhow!("--vmimage-uid is required for a served image"))?;
    crate::plan::require_uuid(&uid).map_err(|e| anyhow!(e.to_string()))?;
    let marker = PulledMarker {
        vmimage_uid: uid,
        raw_sha256: target.raw_sha256.clone(),
        compressed_sha256: target.compressed_sha256.clone(),
    };

    let (source, missing) = choose_source(&image_dirs(config), &target);
    let (src, rest) = match source {
        Source::Held(path) => {
            // A run that died between the rename and the marker leaves an
            // unmarked file that nothing would ever evict: mark it now.
            write_marker(&path, &marker)?;
            (path, missing)
        }
        Source::SameContent(path) => (path, missing),
        Source::Fetch => {
            let Some((first, rest)) = missing.split_first() else {
                return Ok(());
            };
            fetch_into(config, section, &target, first, &marker).await?;
            (first.clone(), rest.to_vec())
        }
    };
    for dest in rest {
        place_marked(&src, &dest, &marker)
            .with_context(|| format!("copying to {}", dest.display()))?;
        info!(dest = %dest.display(), "copied");
    }
    Ok(())
}

/// Fetch `target` from the artifact store into `dest`, through a temporary
/// name, renaming it into place only once every hash and size has matched.
async fn fetch_into(
    config: &HostConfig,
    section: &ArtifactsSection,
    target: &ServedTarget,
    dest: &Path,
    marker: &PulledMarker,
) -> Result<()> {
    let partial = with_partial_suffix(dest);
    let _ = std::fs::remove_file(&partial);
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&partial)
        .with_context(|| format!("creating {}", partial.display()))?;

    banlieue_oci::install_crypto_provider();
    let client = crate::app::build_client(config).await?;
    let pods = Api::<Pod>::namespaced(client, &section.namespace);
    let forwarder = KubeForwarder::new(pods, section.pod.clone(), section.port);
    let mut unpacker = Unpacker::new(
        file,
        Expected {
            raw_sha256: target.raw_sha256.clone(),
            raw_size: target.raw_size,
            compressed_sha256: target.compressed_sha256.clone(),
            compressed_size: target.compressed_size,
        },
    );
    info!(
        file = %target.served_file,
        bytes = target.compressed_size,
        namespace = %section.namespace,
        pod = %section.pod,
        "fetching from the artifact store"
    );
    let outcome = async {
        let stats = fetch(
            &forwarder,
            &target.served_file,
            &mut unpacker,
            &RetryPolicy::default(),
        )
        .await?;
        unpacker.finish()?;
        Ok::<_, crate::artifact_fetch::FetchError>(stats)
    }
    .await;
    let stats = match outcome {
        Ok(stats) => stats,
        Err(e) => {
            let _ = std::fs::remove_file(&partial);
            return Err(anyhow!(e).context(format!("fetching {}", target.served_file)));
        }
    };
    // The image directory is the provider's alone (0750), so a path here
    // cannot have been swapped by a guest.
    std::fs::set_permissions(&partial, std::fs::Permissions::from_mode(CACHE_FILE_MODE))
        .with_context(|| format!("setting the mode of {}", partial.display()))?;
    std::fs::rename(&partial, dest).with_context(|| format!("placing {}", dest.display()))?;
    write_marker(dest, marker)?;
    info!(
        bytes = stats.bytes,
        raw_bytes = target.raw_size,
        seconds = format_args!("{:.1}", stats.seconds),
        mib_per_second = stats.mib_per_second(),
        attempts = stats.attempts,
        "fetched and verified"
    );
    Ok(())
}

/// `dest` with the temporary suffix.
fn with_partial_suffix(dest: &Path) -> PathBuf {
    let mut tmp = dest.as_os_str().to_owned();
    tmp.push(PARTIAL_SUFFIX);
    PathBuf::from(tmp)
}

/// The registry route (ADR-0064 Decision 3).
async fn run_registry(config: &HostConfig, config_path: &Path, args: &ImportArgs) -> Result<()> {
    let reference = args
        .reference
        .as_deref()
        .ok_or_else(|| anyhow!("--reference is required without --served-file"))?;
    let target = check_reference(config, reference).map_err(|(_, m)| anyhow!(m))?;
    if target.file != args.file {
        bail!(
            "--file {} is not the cache name of {} ({})",
            args.file,
            target.reference,
            target.file
        );
    }
    let Some(registry) = config.registry.as_ref() else {
        bail!("no [registry] in {}", config_path.display());
    };

    let plan = copy_plan(&image_dirs(config), &target.file);
    let (source, rest) = match plan.source {
        Some(src) => (src, plan.missing),
        None => {
            let Some((first, rest)) = plan.missing.split_first() else {
                return Ok(());
            };
            banlieue_oci::install_crypto_provider();
            let credentials = match &registry.credentials_dir {
                Some(dir) => Credentials::from_dir(dir)
                    .with_context(|| format!("registry credentials in {}", dir.display()))?,
                None => Credentials::anonymous(),
            };
            let client = Client::new(reqwest::Client::new(), credentials, registry.plain_http);
            let reference = Reference::parse(&target.reference)?;
            info!(reference = %target.reference, dest = %first.display(), "pulling");
            let started = std::time::Instant::now();
            let pulled = client
                .pull_file(&reference, first)
                .await
                .with_context(|| format!("pulling {}", target.reference))?;
            // The image directory is the provider's alone (0750), so a path
            // here cannot have been swapped by a guest.
            std::fs::set_permissions(first, std::fs::Permissions::from_mode(CACHE_FILE_MODE))
                .with_context(|| format!("setting the mode of {}", first.display()))?;
            info!(
                bytes = pulled.len,
                seconds = format_args!("{:.1}", started.elapsed().as_secs_f64()),
                "pulled and verified"
            );
            (first.clone(), rest.to_vec())
        }
    };
    for dest in rest {
        place_copy(&source, &dest).with_context(|| format!("copying to {}", dest.display()))?;
        info!(dest = %dest.display(), "copied");
    }
    Ok(())
}

#[cfg(test)]
#[path = "import_tests.rs"]
mod import_tests;
