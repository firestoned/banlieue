// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! `banlieue provider lambda-microvms publish-image`: the publish Job's
//! command (ADR-0169 Decisions 5 and 7, roadmap 25 phase E).
//!
//! One run publishes one build context as one MicroVM image per size
//! (`--mode publish`), deletes an image's superseded versions
//! (`--mode prune`), or deletes images and all their versions
//! (`--mode delete`), then exits. The workflow is [`crate::publish`]; this
//! module reads the flags, builds the clients and reports.
//!
//! The result, or the failure as `{"error":"<Code>","message":"..."}`, is
//! one line of JSON written to the termination log (`--termination-log`,
//! `/dev/termination-log`) and printed last on stdout, so a pod with
//! `terminationMessagePolicy: FallbackToLogsOnError` reports it either way.
//!
//! The Job's credential is its own projected ServiceAccount token
//! (`AWS_WEB_IDENTITY_TOKEN_FILE`), exchanged at STS for the publisher role
//! `--role-arn` names (ADR-0169 Decision 7). Run by hand without
//! `--role-arn`, it uses the operator session in the environment
//! (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`) as it
//! is, as the EC2 publish Job does. A key never appears in a flag.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use async_trait::async_trait;
use banlieue_aws::auth::{CredentialSource, WebIdentityConfig, WebIdentitySource};
use banlieue_aws::lambda_microvms::Architecture;
use banlieue_aws::s3::{S3Api, S3Client};
use banlieue_aws::sts::role_session_name;
use banlieue_aws::{LambdaMicrovmsApi, LambdaMicrovmsClient, StaticSource};
use banlieue_provider_sdk::bootstrap::init_tracing;
use clap::{Args, Subcommand, ValueEnum};
use serde_json::json;
use tracing::{info, warn};

use crate::app::{Cli, LOG_DIRECTIVES, ROLE};
use crate::client::install_default_crypto_provider;
use crate::publish::{
    ContextFetcher, ContextSource, Deleted, ImageOwner, MAX_CONTEXT_BYTES, PublishError,
    PublishPlan, RuntimeHooks, Timings, delete, normalize_checksum, provider_tag, prune, publish,
};

/// Where the kubelet reads a container's termination message.
pub const DEFAULT_TERMINATION_LOG: &str = "/dev/termination-log";
/// Characters of an error kept on the termination log (it holds 4096 bytes).
pub const MAX_ERROR_MESSAGE_CHARS: usize = 1000;
const ENV_TOKEN_FILE: &str = "AWS_WEB_IDENTITY_TOKEN_FILE";
const HTTPS_SCHEME: &str = "https";
const HTTPS_PREFIX: &str = "https://";
const OCI_DIGEST_SEPARATOR: &str = "@sha256:";
const VMIMAGE_SEPARATOR: char = '/';
const TAG_SEPARATOR: char = '=';
/// Redirects a context URL may follow (a release asset's usually takes one
/// or two to its object store), each to `https://` only.
const MAX_REDIRECTS: usize = 5;
/// Connecting to the context's host.
const FETCH_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// The whole context download.
const FETCH_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// Where in a URL the user information ends.
const USERINFO_SEPARATOR: char = '@';
/// Where a URL's authority ends.
const URL_PATH_SEPARATOR: char = '/';

/// `banlieue provider lambda-microvms`: the provider, or one of its
/// one-shot commands.
#[derive(Debug, Args)]
pub struct ProviderCli {
    /// A one-shot command instead of the provider.
    #[command(subcommand)]
    pub command: Option<LambdaMicrovmsCommand>,
    /// The provider's flags (also where `publish-image` takes its log
    /// format and level).
    #[command(flatten)]
    pub provider: Cli,
}

/// Subcommands of `banlieue provider lambda-microvms`.
#[derive(Debug, Subcommand)]
pub enum LambdaMicrovmsCommand {
    /// Publish a build context as MicroVM images, prune superseded versions,
    /// or delete images, then exit.
    PublishImage(PublishImageArgs),
}

/// Runs the provider, or the one-shot command `cli` names.
///
/// # Errors
/// Whatever the provider or the command returns.
pub async fn run_cli(cli: ProviderCli) -> anyhow::Result<()> {
    match cli.command {
        Some(LambdaMicrovmsCommand::PublishImage(args)) => {
            run(
                args,
                &cli.provider.log_format,
                cli.provider.log_level.as_deref(),
            )
            .await
        }
        None => crate::app::run(cli.provider).await,
    }
}

/// What the Job does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Mode {
    /// Build one image per `--size` from the context.
    Publish,
    /// Delete an image's superseded versions.
    Prune,
    /// Delete images and every version.
    Delete,
}

/// The architecture built.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Arch {
    /// Graviton.
    Arm64,
    /// Intel or AMD (`X86_64`).
    Amd64,
}

/// A runtime hook the guest serves.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum Hook {
    /// `/run`.
    Run,
    /// `/suspend`.
    Suspend,
    /// `/resume`.
    Resume,
    /// `/terminate`.
    Terminate,
}

/// Flags of `publish-image`. Set by the `VMImage` reconciler's Job; stable,
/// so a failed run can be reproduced by hand.
#[derive(Debug, Args)]
pub struct PublishImageArgs {
    /// `publish`, `prune` or `delete`.
    #[arg(long, value_enum)]
    pub mode: Mode,
    /// The region.
    #[arg(long)]
    pub region: String,
    /// The publisher role, assumed by web identity with the projected token
    /// `AWS_WEB_IDENTITY_TOKEN_FILE` names. Unset, the session in the
    /// environment is used as it is.
    #[arg(long)]
    pub role_arn: Option<String>,
    /// An STS endpoint other than the region's (a VPC endpoint).
    #[arg(long)]
    pub sts_endpoint: Option<String>,
    /// The `Provider`'s name.
    #[arg(long)]
    pub provider: String,
    /// The `Provider`'s namespace.
    #[arg(long)]
    pub provider_namespace: String,
    /// Where the result is written for the kubelet.
    #[arg(long, default_value = DEFAULT_TERMINATION_LOG)]
    pub termination_log: PathBuf,

    /// The `VMImage`, `<namespace>/<name>` (publish).
    #[arg(long)]
    pub vmimage: Option<String>,
    /// The `VMImage`'s `metadata.uid`: the owner a publish tags, and the
    /// only owner a prune or delete touches (every mode).
    #[arg(long)]
    pub vmimage_uid: Option<String>,
    /// The context at an `https://` URL (publish).
    #[arg(long, conflicts_with = "source_oci")]
    pub source_url: Option<String>,
    /// The context as an OCI artifact, `<ref>@sha256:<hex>` (publish).
    #[arg(long)]
    pub source_oci: Option<String>,
    /// The context's digest, `sha256:<hex>`, verified before upload
    /// (publish).
    #[arg(long)]
    pub checksum: Option<String>,
    /// The admin's staging bucket (publish).
    #[arg(long)]
    pub staging_bucket: Option<String>,
    /// The role the build assumes (publish).
    #[arg(long)]
    pub build_role_arn: Option<String>,
    /// A customer-managed KMS key for the image (publish).
    #[arg(long)]
    pub kms_key_arn: Option<String>,
    /// The architecture built (publish).
    #[arg(long, value_enum, default_value = "arm64")]
    pub architecture: Arch,
    /// The managed base image name, such as `al2023-1` (publish).
    #[arg(long)]
    pub base_image: Option<String>,
    /// The base image version, pinned (publish).
    #[arg(long)]
    pub base_image_version: Option<String>,
    /// The port the guest's hooks listen on (publish).
    #[arg(long)]
    pub port: Option<u16>,
    /// A runtime hook the guest serves; repeatable (publish).
    #[arg(long = "hook", value_enum)]
    pub hooks: Vec<Hook>,
    /// Seconds the build waits for `/ready` (publish).
    #[arg(long)]
    pub ready_timeout_seconds: Option<u32>,
    /// One image per size, baseline memory in MiB; repeatable (publish).
    #[arg(long = "size")]
    pub sizes: Vec<u32>,
    /// An extra tag, `key=value`; repeatable (publish).
    #[arg(long = "extra-tag")]
    pub extra_tags: Vec<String>,

    /// The image to prune or delete; repeatable for delete.
    #[arg(long = "image-arn")]
    pub image_arns: Vec<String>,
    /// A version prune keeps; repeatable (prune).
    #[arg(long = "keep-version")]
    pub keep_versions: Vec<String>,
}

fn required<'a>(value: Option<&'a String>, flag: &str) -> Result<&'a str, PublishError> {
    value
        .map(String::as_str)
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| PublishError::InvalidArgument(format!("{flag} is required to publish")))
}

/// The `VMImage`'s name. `VMImage` is cluster-scoped, so the value is a
/// bare name: one with a `/` is refused.
///
/// # Errors
/// [`PublishError::InvalidArgument`] for an empty name or one with a `/`.
pub fn parse_vmimage(value: &str) -> Result<String, PublishError> {
    if value.is_empty() || value.contains(VMIMAGE_SEPARATOR) {
        return Err(PublishError::InvalidArgument(format!(
            "--vmimage {value:?} must be the cluster-scoped VMImage's name"
        )));
    }
    Ok(value.to_string())
}

/// `key=value` pairs as a map.
///
/// # Errors
/// [`PublishError::InvalidArgument`] for a pair without `=`, an empty key,
/// or a key given twice.
pub fn parse_extra_tags(pairs: &[String]) -> Result<BTreeMap<String, String>, PublishError> {
    let mut tags = BTreeMap::new();
    for pair in pairs {
        let Some((key, value)) = pair.split_once(TAG_SEPARATOR) else {
            return Err(PublishError::InvalidArgument(format!(
                "--extra-tag {pair:?} must be key=value"
            )));
        };
        if key.is_empty() || tags.insert(key.to_string(), value.to_string()).is_some() {
            return Err(PublishError::InvalidArgument(format!(
                "--extra-tag {pair:?}: the key is empty or repeated"
            )));
        }
    }
    Ok(tags)
}

/// The context source the flags name: exactly one of `--source-url` (an
/// `https://` URL) and `--source-oci` (pinned by digest).
///
/// # Errors
/// [`PublishError::InvalidArgument`] otherwise.
pub fn source_from_args(args: &PublishImageArgs) -> Result<ContextSource, PublishError> {
    match (&args.source_url, &args.source_oci) {
        (Some(url), None) => {
            if !url.starts_with(HTTPS_PREFIX) {
                return Err(PublishError::InvalidArgument(
                    "--source-url must be an https:// URL".to_string(),
                ));
            }
            Ok(ContextSource::Https(url.clone()))
        }
        (None, Some(reference)) => {
            if !reference.contains(OCI_DIGEST_SEPARATOR) {
                return Err(PublishError::InvalidArgument(
                    "--source-oci must be pinned: <ref>@sha256:<hex>".to_string(),
                ));
            }
            Ok(ContextSource::Oci(reference.clone()))
        }
        _ => Err(PublishError::InvalidArgument(
            "exactly one of --source-url and --source-oci is required to publish".to_string(),
        )),
    }
}

/// The publish plan the flags describe.
///
/// # Errors
/// [`PublishError::InvalidArgument`] for a missing or malformed flag, or
/// per [`PublishPlan::validate`].
pub fn plan_from_args(args: &PublishImageArgs) -> Result<PublishPlan, PublishError> {
    let vmimage_name = parse_vmimage(required(args.vmimage.as_ref(), "--vmimage")?)?;
    let source = source_from_args(args)?;
    let checksum_hex = normalize_checksum(required(args.checksum.as_ref(), "--checksum")?)?;
    let port = args
        .port
        .filter(|p| *p > 0)
        .ok_or_else(|| PublishError::InvalidArgument("--port is required to publish".into()))?;
    let plan = PublishPlan {
        region: args.region.clone(),
        provider_namespace: args.provider_namespace.clone(),
        provider: args.provider.clone(),
        vmimage_name,
        vmimage_uid: required(args.vmimage_uid.as_ref(), "--vmimage-uid")?.to_string(),
        source,
        checksum_hex,
        staging_bucket: required(args.staging_bucket.as_ref(), "--staging-bucket")?.to_string(),
        build_role_arn: required(args.build_role_arn.as_ref(), "--build-role-arn")?.to_string(),
        kms_key_arn: args.kms_key_arn.clone().filter(|k| !k.trim().is_empty()),
        architecture: match args.architecture {
            Arch::Arm64 => Architecture::Arm64,
            Arch::Amd64 => Architecture::X86_64,
        },
        base_image: required(args.base_image.as_ref(), "--base-image")?.to_string(),
        base_image_version: required(args.base_image_version.as_ref(), "--base-image-version")?
            .to_string(),
        port,
        hooks: RuntimeHooks {
            run: args.hooks.contains(&Hook::Run),
            suspend: args.hooks.contains(&Hook::Suspend),
            resume: args.hooks.contains(&Hook::Resume),
            terminate: args.hooks.contains(&Hook::Terminate),
        },
        ready_timeout_seconds: args.ready_timeout_seconds,
        sizes: args.sizes.clone(),
        extra_tags: parse_extra_tags(&args.extra_tags)?,
    };
    plan.validate()?;
    // Refuses a bad extra tag before anything is fetched.
    plan.tags(plan.sizes[0])?;
    Ok(plan)
}

/// How this run gets its AWS credentials.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CredentialMode {
    /// The session in the environment, used as it is.
    Session,
    /// `sts:AssumeRoleWithWebIdentity` of `role_arn` with the projected
    /// token.
    WebIdentity {
        /// The role to assume.
        role_arn: String,
        /// The projected ServiceAccount token.
        token_file: String,
    },
}

/// Chooses the mode: no role is the environment's session; a role is a web
/// identity exchange with the token `AWS_WEB_IDENTITY_TOKEN_FILE` names.
///
/// # Errors
/// [`PublishError::InvalidArgument`] for a role with no projected token:
/// no long-lived key ever assumes a role. The message names only the
/// missing variable.
pub fn credential_mode(
    role_arn: Option<&str>,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<CredentialMode, PublishError> {
    let Some(role_arn) = role_arn.filter(|r| !r.trim().is_empty()) else {
        return Ok(CredentialMode::Session);
    };
    let Some(token_file) = lookup(ENV_TOKEN_FILE).filter(|t| !t.trim().is_empty()) else {
        return Err(PublishError::InvalidArgument(format!(
            "--role-arn is assumed by web identity: set {ENV_TOKEN_FILE}, or omit --role-arn \
             to use the session in the environment as it is"
        )));
    };
    Ok(CredentialMode::WebIdentity {
        role_arn: role_arn.to_string(),
        token_file,
    })
}

/// The credential source for `mode`, the session named after the
/// `Provider` (`<namespace>.<name>`) so CloudTrail names who acted. Makes no
/// request.
///
/// # Errors
/// [`PublishError::InvalidArgument`] naming a missing variable, or a
/// region, session name or STS endpoint that is refused. Never a secret.
pub fn credential_source(
    args: &PublishImageArgs,
    mode: &CredentialMode,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Arc<dyn CredentialSource>, PublishError> {
    let invalid = |e: banlieue_aws::Error| PublishError::InvalidArgument(e.to_string());
    let session = role_session_name(&args.provider_namespace, &args.provider).map_err(invalid)?;
    Ok(match mode {
        CredentialMode::Session => Arc::new(StaticSource::from_lookup(lookup).map_err(invalid)?),
        CredentialMode::WebIdentity {
            role_arn,
            token_file,
        } => {
            let mut config = WebIdentityConfig::new(&args.region, role_arn, &session, token_file);
            config.sts_endpoint = args.sts_endpoint.clone().filter(|e| !e.trim().is_empty());
            Arc::new(WebIdentitySource::new(config).map_err(invalid)?)
        }
    })
}

/// The success line of a prune or delete.
#[must_use]
pub fn deleted_line(deleted: Deleted) -> String {
    json!({ "deletedVersions": deleted.versions, "deletedImages": deleted.images }).to_string()
}

/// The failure as one line of JSON, its message on one line and cut to
/// fit the termination log.
#[must_use]
pub fn error_line(error: &PublishError) -> String {
    let message: String = error
        .to_string()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_ERROR_MESSAGE_CHARS)
        .collect();
    json!({ "error": error.code().as_str(), "message": message }).to_string()
}

/// Writes `line` to the termination log; a failure to write is logged, not
/// fatal (the exit code still says what happened).
pub fn write_termination_log(path: &Path, line: &str) {
    if let Err(e) = std::fs::write(path, format!("{line}\n")) {
        warn!(path = %path.display(), error = %e, "cannot write the termination log");
    }
}

/// The owner a prune or delete is limited to: this `Provider` and the
/// `VMImage` of `--vmimage-uid`.
fn image_owner<'a>(
    args: &'a PublishImageArgs,
    mode: &str,
    provider_tag: &'a str,
) -> Result<ImageOwner<'a>, PublishError> {
    let vmimage_uid = args
        .vmimage_uid
        .as_deref()
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| {
            PublishError::InvalidArgument(format!("--vmimage-uid is required to {mode}"))
        })?;
    Ok(ImageOwner {
        provider_tag,
        vmimage_uid,
    })
}

/// Runs the mode `args` asks for against `api` (and, to publish, `s3` and
/// `fetcher`); returns the success line.
///
/// # Errors
/// Any [`PublishError`].
pub async fn execute(
    args: &PublishImageArgs,
    api: &dyn LambdaMicrovmsApi,
    s3: Option<&dyn S3Api>,
    fetcher: &dyn ContextFetcher,
    timings: Timings,
) -> Result<String, PublishError> {
    let provider_tag = provider_tag(&args.provider_namespace, &args.provider);
    match args.mode {
        Mode::Prune => {
            let [arn] = args.image_arns.as_slice() else {
                return Err(PublishError::InvalidArgument(
                    "prune takes exactly one --image-arn".to_string(),
                ));
            };
            let owner = image_owner(args, "prune", &provider_tag)?;
            Ok(deleted_line(
                prune(api, &owner, arn, &args.keep_versions, timings).await?,
            ))
        }
        Mode::Delete => {
            let owner = image_owner(args, "delete", &provider_tag)?;
            Ok(deleted_line(
                delete(api, &owner, &args.image_arns, timings).await?,
            ))
        }
        Mode::Publish => {
            let plan = plan_from_args(args)?;
            let s3 = s3.ok_or_else(|| {
                PublishError::InvalidArgument("--staging-bucket is required to publish".into())
            })?;
            let images = publish(api, s3, fetcher, &plan, timings).await?;
            serde_json::to_string(&images).map_err(|e| PublishError::Api(e.to_string()))
        }
    }
}

/// Fetches a context over HTTPS: `https://` only, redirects only to
/// `https://`, at most [`MAX_CONTEXT_BYTES`]. TLS is reqwest's rustls with
/// the process provider (aws-lc-rs, `X25519MLKEM768` offered first).
pub struct HttpsFetcher {
    http: reqwest::Client,
}

impl HttpsFetcher {
    /// A fetcher. Makes no request.
    ///
    /// # Errors
    /// [`PublishError::SourceFetchFailed`] if the HTTP client cannot be
    /// built.
    pub fn new() -> Result<Self, PublishError> {
        let policy = reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= MAX_REDIRECTS {
                return attempt.error("too many redirects");
            }
            if attempt.url().scheme() != HTTPS_SCHEME {
                return attempt.error("a redirect left https");
            }
            attempt.follow()
        });
        let http = reqwest::Client::builder()
            .redirect(policy)
            .connect_timeout(FETCH_CONNECT_TIMEOUT)
            .timeout(FETCH_TIMEOUT)
            .build()
            .map_err(|e| PublishError::SourceFetchFailed(e.without_url().to_string()))?;
        Ok(Self { http })
    }
}

/// `url` without any user information, for messages.
fn redact_url(url: &str) -> String {
    let Some(rest) = url.strip_prefix(HTTPS_PREFIX) else {
        return url.to_string();
    };
    let authority_end = rest.find(URL_PATH_SEPARATOR).unwrap_or(rest.len());
    match rest[..authority_end].rfind(USERINFO_SEPARATOR) {
        Some(at) => format!("{HTTPS_PREFIX}{}", &rest[at + 1..]),
        None => url.to_string(),
    }
}

#[async_trait]
impl ContextFetcher for HttpsFetcher {
    async fn fetch(&self, source: &ContextSource) -> Result<Vec<u8>, PublishError> {
        let ContextSource::Https(url) = source else {
            return Err(PublishError::InvalidArgument(
                "this fetcher takes https:// URLs only".to_string(),
            ));
        };
        if !url.starts_with(HTTPS_PREFIX) {
            return Err(PublishError::InvalidArgument(
                "the build context URL must be https://".to_string(),
            ));
        }
        let shown = redact_url(url);
        let failed = |why: String| PublishError::SourceFetchFailed(format!("{shown}: {why}"));
        let mut response = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| failed(e.without_url().to_string()))?;
        if !response.status().is_success() {
            return Err(failed(format!("HTTP {}", response.status())));
        }
        if response
            .content_length()
            .is_some_and(|n| n > MAX_CONTEXT_BYTES)
        {
            return Err(failed(format!("larger than {MAX_CONTEXT_BYTES} bytes")));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| failed(e.without_url().to_string()))?
        {
            if (body.len() + chunk.len()) as u64 > MAX_CONTEXT_BYTES {
                return Err(failed(format!("larger than {MAX_CONTEXT_BYTES} bytes")));
            }
            body.extend_from_slice(&chunk);
        }
        info!(bytes = body.len(), "build context fetched");
        Ok(body)
    }
}

async fn run_real(args: &PublishImageArgs) -> Result<String, PublishError> {
    let lookup = |name: &str| std::env::var(name).ok();
    let mode = credential_mode(args.role_arn.as_deref(), lookup)?;
    info!(mode = ?mode, mode_run = ?args.mode, "credentials");
    let credentials = credential_source(args, &mode, &lookup)?;
    let api = LambdaMicrovmsClient::new(&args.region, credentials.clone())
        .map_err(|e| PublishError::from_aws(&e))?;
    let s3 = match (&args.mode, &args.staging_bucket) {
        (Mode::Publish, Some(bucket)) => Some(
            S3Client::new(&args.region, bucket, credentials)
                .map_err(|e| PublishError::InvalidArgument(e.to_string()))?,
        ),
        _ => None,
    };
    let fetcher = HttpsFetcher::new()?;
    execute(
        args,
        &api,
        s3.as_ref().map(|s| s as &dyn S3Api),
        &fetcher,
        Timings::default(),
    )
    .await
}

/// Runs one publish, prune or delete, writes the termination log and
/// returns.
///
/// # Errors
/// An error when tracing cannot start, or carrying the [`PublishError`]'s
/// code, so the Job's container exits non-zero.
pub async fn run(
    args: PublishImageArgs,
    log_format: &str,
    log_level: Option<&str>,
) -> anyhow::Result<()> {
    let telemetry = init_tracing(ROLE, log_format, log_level, LOG_DIRECTIVES)
        .context("initialising tracing")?;
    let _ = install_default_crypto_provider();
    let outcome = run_real(&args).await;
    let line = match &outcome {
        Ok(line) => line.clone(),
        Err(e) => error_line(e),
    };
    write_termination_log(&args.termination_log, &line);
    // The last line on stdout, for FallbackToLogsOnError.
    println!("{line}");
    telemetry.shutdown();
    outcome
        .map(|_| ())
        .map_err(|e| anyhow::anyhow!("publish-image failed ({}): {e}", e.code().as_str()))
}

#[cfg(test)]
#[path = "image_publish_tests.rs"]
mod image_publish_tests;
