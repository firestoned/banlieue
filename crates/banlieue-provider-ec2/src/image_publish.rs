// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `banlieue provider ec2 image-publish`: the publish Job's command (ADR-0162
//! Decision 9, roadmap 24 phase D).
//!
//! One run publishes one raw disk as one AMI (`--mode publish`), or removes
//! what an owner published (`--mode delete`), then exits. It is the same
//! workflow as [`crate::publish`], with the progress it reports (every 10% of
//! the upload and of the import) going to the log, so it shows in the Job's
//! log and in a terminal alike. The result is one line of JSON on stdout.
//!
//! The Job's credential is its own projected ServiceAccount token, exchanged
//! at STS for the publisher role `--role-arn` names (ADR-0159 Decision 3).
//! Without `--role-arn` it uses the session in the environment
//! (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`) as it
//! is: an operator's, when run by hand, or, for a `Provider` that
//! authenticates with a static access key, the short-lived session the
//! provider minted for this Job (ADR-0192). The Job never assumes a role with
//! a long-lived key, and a key never appears in a flag.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context as _, Result, bail};
use banlieue_aws::auth::{CredentialSource, WebIdentityConfig, WebIdentitySource};
use banlieue_aws::publish::{ImageArchitecture, check_ami_name};
use banlieue_aws::s3::S3Client;
use banlieue_aws::sts::role_session_name;
use banlieue_aws::tags::{OwnershipTags, ResourceTags, TAG_SOURCE_SHA256, validate_tags};
use banlieue_aws::{Ec2Client, StaticSource};
use banlieue_provider_sdk::bootstrap::init_tracing;
use clap::{Args, Subcommand, ValueEnum};
use serde_json::json;
use tracing::info;

use crate::app::{LOG_DIRECTIVES, ROLE};
use crate::client::install_default_crypto_provider;
use crate::publish::{
    FileDisk, PublishError, PublishOptions, PublishPlan, Published, RawDisk, delete, delete_owned,
    hash_disk, publish, staging_key_for,
};

/// The kind recorded in the ownership tags of everything a publish creates.
pub const OWNER_KIND_VMIMAGE: &str = "VMImage";
/// Default multipart part size, in MiB (ADR-0162 Decision 9).
pub const DEFAULT_PART_MIB: usize = 64;
/// S3's smallest part but the last, in MiB.
pub const MIN_PART_MIB: usize = 5;
/// S3's largest part, in MiB (5 GiB).
pub const MAX_PART_MIB: usize = 5120;
const BYTES_PER_MIB: usize = 1024 * 1024;
const SHA256_PREFIX: &str = "sha256:";
const SHA256_HEX_LEN: usize = 64;
const ENV_REGION: &str = "AWS_REGION";
const ENV_TOKEN_FILE: &str = "AWS_WEB_IDENTITY_TOKEN_FILE";
/// Characters of an error kept on the termination log (it holds 4096 bytes).
const MAX_ERROR_MESSAGE_CHARS: usize = 1000;

/// Subcommands of `banlieue provider ec2`.
#[derive(Debug, Subcommand)]
pub enum Ec2Command {
    /// Publish a raw disk as an AMI, or delete what an owner published, then
    /// exit.
    ImagePublish(PublishArgs),
}

/// What the Job does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Mode {
    /// Publish `--disk` as `--name`.
    Publish,
    /// Remove what `--owner-uid` published (one digest when `--checksum` is
    /// given, every digest otherwise).
    Delete,
}

/// The AMI's architecture.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Arch {
    /// `x86_64`
    #[value(name = "x86-64")]
    X86_64,
    /// `arm64`
    Arm64,
}

/// Flags of `banlieue provider ec2 image-publish`. Set by the `VMImage`
/// reconciler's Job; stable, so a failed publish can be reproduced by hand.
#[derive(Debug, Args)]
pub struct PublishArgs {
    /// `publish` or `delete`.
    #[arg(long, value_enum, default_value = "publish")]
    pub mode: Mode,
    /// The raw disk the image builder produced (publish only).
    #[arg(long)]
    pub disk: Option<PathBuf>,
    /// The disk's SHA-256 (64 hex characters, `sha256:` accepted); computed
    /// from the disk when unset.
    #[arg(long)]
    pub checksum: Option<String>,
    /// The AMI's name: the `VMImage`'s name, exactly.
    #[arg(long)]
    pub name: String,
    /// The `VMImage`'s `metadata.uid`, the owner tag every resource carries.
    #[arg(long)]
    pub owner_uid: String,
    /// Namespace of the `Provider`, for the `banlieue-provider` tag.
    #[arg(long, default_value = "banlieue-system")]
    pub provider_namespace: String,
    /// Name of the `Provider`, for the `banlieue-provider` tag.
    #[arg(long)]
    pub provider_name: String,
    /// The admin's S3 staging bucket.
    #[arg(long)]
    pub bucket: String,
    /// The admin's VM Import service role name.
    #[arg(long)]
    pub role_name: String,
    /// A KMS key for the snapshot; the account's default EBS key when unset.
    #[arg(long)]
    pub kms_key_id: Option<String>,
    /// The role this run acts as, assumed by web identity with the projected
    /// token `AWS_WEB_IDENTITY_TOKEN_FILE` names, which it requires. Unset,
    /// the session in the environment is used as it is.
    #[arg(long, env = "BANLIEUE_ROLE_ARN")]
    pub role_arn: Option<String>,
    /// The AMI's architecture.
    #[arg(long, value_enum, default_value = "x86-64")]
    pub arch: Arch,
    /// The root device name.
    #[arg(long, default_value = "/dev/xvda")]
    pub root_device: String,
    /// The root volume size in GiB; the snapshot's when unset.
    #[arg(long)]
    pub root_gib: Option<u32>,
    /// Declare NitroTPM support (a `tpmEnabled` or `firstBootSealing` image).
    #[arg(long)]
    pub tpm: bool,
    /// Extra tags for everything created, a JSON object (the `Provider`'s
    /// `spec.connection.ec2.tags`). banlieue's own tags always win.
    #[arg(long)]
    pub tags: Option<String>,
    /// Also tag the import task, snapshot and AMI `banlieue-source-sha256`
    /// with the disk's digest (the `Provider`'s `tagSourceDigest`). The
    /// description carries the digest either way.
    #[arg(long)]
    pub tag_source_digest: bool,
    /// Multipart part size in MiB.
    #[arg(long, default_value_t = DEFAULT_PART_MIB)]
    pub part_mib: usize,
}

/// `checksum` as 64 lowercase hex characters: a `sha256:` prefix and any case
/// are accepted.
///
/// # Errors
/// An error when what remains is not 64 hex characters.
pub fn normalize_checksum(checksum: &str) -> Result<String> {
    let hex = checksum
        .trim()
        .strip_prefix(SHA256_PREFIX)
        .unwrap_or(checksum.trim())
        .to_ascii_lowercase();
    if hex.len() != SHA256_HEX_LEN || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("the checksum must be 64 hex characters of a SHA-256");
    }
    Ok(hex)
}

/// The publish plan `args` describe, for the disk with `checksum_hex`: the
/// resources carry the ownership tags, `Name`, and, with
/// `--tag-source-digest`, the digest tag (ADR-0186 Decision 2).
///
/// # Errors
/// An error for a name EC2 would refuse or tags it would refuse.
pub fn plan_from_args(args: &PublishArgs, checksum_hex: &str) -> Result<PublishPlan> {
    check_ami_name(&args.name)?;
    let extra: BTreeMap<String, String> = match &args.tags {
        Some(json) => {
            serde_json::from_str(json).context("--tags must be a JSON object of strings")?
        }
        None => BTreeMap::new(),
    };
    let tags = OwnershipTags::new(
        &args.owner_uid,
        OWNER_KIND_VMIMAGE,
        &args.provider_namespace,
        &args.provider_name,
    )
    .resource_tags(Some(&args.name), &extra)?;
    let mut tags = tags;
    if args.tag_source_digest {
        tags.insert(TAG_SOURCE_SHA256.to_string(), checksum_hex.to_string());
        validate_tags(&tags)?;
    }
    Ok(PublishPlan {
        ami_name: args.name.clone(),
        description: format!("banlieue image {}", args.name),
        checksum_hex: checksum_hex.to_string(),
        bucket: args.bucket.clone(),
        role_name: args.role_name.clone(),
        kms_key_id: args.kms_key_id.clone(),
        architecture: match args.arch {
            Arch::X86_64 => ImageArchitecture::X86_64,
            Arch::Arm64 => ImageArchitecture::Arm64,
        },
        root_device_name: args.root_device.clone(),
        root_volume_gib: args.root_gib,
        tpm_v2: args.tpm,
        tags,
    })
}

/// The pacing `args` ask for; progress goes to the log.
///
/// # Errors
/// An error when the part size is outside S3's limits.
pub fn options_from_args(args: &PublishArgs) -> Result<PublishOptions> {
    if !(MIN_PART_MIB..=MAX_PART_MIB).contains(&args.part_mib) {
        bail!("--part-mib must be {MIN_PART_MIB} to {MAX_PART_MIB}");
    }
    Ok(PublishOptions {
        part_bytes: args.part_mib * BYTES_PER_MIB,
        ..PublishOptions::default()
    })
}

/// The result as one line of JSON.
#[must_use]
pub fn result_line(published: &Published) -> String {
    json!({
        "imageId": published.image_id,
        "snapshotId": published.snapshot_id,
        "resumed": format!("{:?}", published.resumed),
    })
    .to_string()
}

/// How this run gets its AWS credentials.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CredentialMode {
    /// The session in the environment, used as it is.
    Session,
    /// `sts:AssumeRoleWithWebIdentity` of `role_arn` with the projected token
    /// (ADR-0159).
    WebIdentity {
        /// The role to assume.
        role_arn: String,
        /// The projected ServiceAccount token.
        token_file: String,
    },
}

/// Chooses the mode: no role is the environment's session; a role with a
/// projected token is a web identity exchange. `lookup` reads the
/// environment.
///
/// # Errors
/// An error for a role with no projected token: there is no access key mode
/// that assumes a role with a long-lived key (ADR-0174 as amended
/// 2026-12-01), whatever key the environment holds. The message names only
/// the variable that is missing.
pub fn credential_mode(
    role_arn: Option<&str>,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<CredentialMode> {
    let Some(role_arn) = role_arn.filter(|r| !r.trim().is_empty()) else {
        return Ok(CredentialMode::Session);
    };
    let Some(token_file) = lookup(ENV_TOKEN_FILE).filter(|t| !t.trim().is_empty()) else {
        bail!(
            "--role-arn is assumed by web identity: set {ENV_TOKEN_FILE}, or omit \
             --role-arn to use the session in the environment as it is"
        );
    };
    Ok(CredentialMode::WebIdentity {
        role_arn: role_arn.to_string(),
        token_file,
    })
}

/// The credential source for `mode`. Makes no request.
///
/// # Errors
/// An error naming the missing environment variable, or the reason a role,
/// region or session name is refused. Never a secret.
pub fn credential_source(
    args: &PublishArgs,
    mode: &CredentialMode,
    region: &str,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Arc<dyn CredentialSource>> {
    let session = role_session_name(&args.provider_namespace, &args.provider_name)?;
    Ok(match mode {
        CredentialMode::Session => Arc::new(StaticSource::from_lookup(lookup)?),
        CredentialMode::WebIdentity {
            role_arn,
            token_file,
        } => Arc::new(WebIdentitySource::new(WebIdentityConfig::new(
            region, role_arn, &session, token_file,
        ))?),
    })
}

/// The failure as one line of JSON for the termination log, the message cut
/// to fit and on one line.
#[must_use]
pub fn error_line(error: &anyhow::Error) -> String {
    let message: String = format!("{error:#}")
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_ERROR_MESSAGE_CHARS)
        .collect();
    json!({ "error": "PublishFailed", "message": message }).to_string()
}

/// Run one publish or delete and return.
///
/// # Errors
/// An error for a bad flag, missing credentials, or any [`PublishError`].
pub async fn run(args: PublishArgs, log_format: &str, log_level: Option<&str>) -> Result<()> {
    let telemetry = init_tracing(ROLE, log_format, log_level, LOG_DIRECTIVES)
        .context("initialising tracing")?;
    install_default_crypto_provider();
    let outcome = run_inner(&args).await;
    if let Err(error) = &outcome {
        // The last line on stdout is the Job's termination message.
        println!("{}", error_line(error));
    }
    telemetry.shutdown();
    outcome
}

async fn run_inner(args: &PublishArgs) -> Result<()> {
    let region = std::env::var(ENV_REGION).with_context(|| format!("set {ENV_REGION}"))?;
    let lookup = |name: &str| std::env::var(name).ok();
    let mode = credential_mode(args.role_arn.as_deref(), lookup)?;
    info!(mode = ?mode, "credentials");
    let credentials = credential_source(args, &mode, &region, &lookup).context(
        "credentials: a projected token with --role-arn, or a session in the environment \
         (AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY, AWS_SESSION_TOKEN)",
    )?;
    let ec2 = Ec2Client::new(&region, credentials.clone())?;
    let s3 = S3Client::new(&region, &args.bucket, credentials)?;

    if args.mode == Mode::Delete {
        let gone = match &args.checksum {
            Some(checksum) => {
                let digest = normalize_checksum(checksum)?;
                delete(
                    &ec2,
                    &s3,
                    &digest,
                    &args.owner_uid,
                    &staging_key_for(&digest),
                )
                .await
            }
            None => delete_owned(&ec2, &args.owner_uid).await,
        }
        .map_err(describe)?;
        info!(
            images = gone.images,
            snapshots = gone.snapshots,
            "deleted what this owner published"
        );
        println!(
            "{}",
            json!({ "deletedImages": gone.images, "deletedSnapshots": gone.snapshots })
        );
        return Ok(());
    }

    let path = args
        .disk
        .as_ref()
        .context("--disk is required to publish")?;
    let disk = FileDisk::new(path).context("the disk")?;
    let digest = match &args.checksum {
        Some(checksum) => normalize_checksum(checksum)?,
        None => {
            info!(bytes = disk.len(), "hashing the disk");
            hash_disk(&disk).await.map_err(describe)?
        }
    };
    let plan = plan_from_args(args, &digest)?;
    let options = options_from_args(args)?;
    info!(name = %plan.ami_name, key = %staging_key_for(&digest), "publishing");
    let published = publish(&ec2, &s3, &disk, &plan, &options)
        .await
        .map_err(describe)?;
    info!(image = %published.image_id, snapshot = %published.snapshot_id, resumed = ?published.resumed, "published");
    println!("{}", result_line(&published));
    Ok(())
}

fn describe(error: PublishError) -> anyhow::Error {
    anyhow::anyhow!("{error}")
}

#[cfg(test)]
#[path = "image_publish_tests.rs"]
mod image_publish_tests;
