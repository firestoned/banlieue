// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Publishing a raw disk as an AMI (ADR-0162 Decision 9): the workflow the
//! publish Job runs, as a library over [`Ec2ImageApi`] and [`S3Api`] so it is
//! tested against the fakes.
//!
//! One [`publish`] takes one raw disk to one AMI, in order, **adopting** each
//! step a restarted Job finds already done or in flight (every name, key and
//! tag is derived from the source digest, ADR-0158 Decision 4):
//!
//! 1. an AMI already tagged with this owner and carrying this digest in its
//!    description (also a tag when `tagSourceDigest` is on) is adopted (waited
//!    for if still `pending`) without reading the disk. So is an AMI that has
//!    **exactly the plan's name** and the same digest, whoever published it,
//!    and one with that name that banlieue did not publish (a hand-registered
//!    AMI): used as it is, never tagged or claimed, so a delete never touches
//!    it. An AMI of that name that **this owner** published for another digest
//!    is replaced, below;
//! 2. otherwise a snapshot of this owner and digest is adopted, or an import
//!    task in flight (waited for), or a failed one noted so the retry uses a
//!    fresh client token;
//! 3. otherwise the disk is staged: its SHA-256 is checked against the
//!    declared digest **before any upload**, then streamed as a
//!    stream-optimized VMDK ([`banlieue_diskformat::VmdkStream`]) into a
//!    multipart upload that resumes from the parts already there; a finished
//!    object is not sent again;
//! 4. the import is started and waited for to a deadline;
//! 5. the snapshot is tagged (the task's tags do not reach it);
//! 6. the AMI is registered and waited for until `available`. If it replaces
//!    this owner's older AMI of the same name, the swap happens **here**, the
//!    last step before registering (EC2 names are unique, so the old AMI is
//!    deregistered and its snapshot deleted just before): until then the old
//!    image still launches, and a failure earlier leaves it in place;
//! 7. the staging object is deleted. After a failure it is kept, so the retry
//!    does not upload again.
//!
//! The AMI's name is the plan's `ami_name`, which the reconciler sets to the
//! `VMImage`'s name exactly.
//!
//! [`delete`] is the same ownership rules in reverse: deregister, then delete
//! the snapshot, then abort and remove the staging leftovers, each only for a
//! resource tagged as this owner's, and success when it is already gone.

use std::collections::BTreeMap;
use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use banlieue_aws::publish::{
    Ec2ImageApi, ImageArchitecture, ImageSummary, ImportSnapshotRequest, ImportTaskState,
    RegisterImageRequest, SnapshotState,
};
use banlieue_aws::s3::S3Api;
use banlieue_aws::tags::{TAG_OWNER_UID, description_with_digest, digest_from_description};
use banlieue_diskformat::VmdkStream;
use banlieue_provider_sdk::artifact::hex_encode;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tokio::time::Instant;
use tracing::{info, warn};

/// S3 multipart part size: 64 MiB (ADR-0162 Decision 9).
pub const DEFAULT_PART_BYTES: usize = 64 * 1024 * 1024;
/// Between reads of something in flight.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(15);
/// How long an import may take: the trial's took about 680 s for 8 GiB.
pub const DEFAULT_IMPORT_DEADLINE: Duration = Duration::from_secs(90 * 60);
/// How long an AMI may take to become `available` after it is registered.
pub const DEFAULT_IMAGE_DEADLINE: Duration = Duration::from_secs(30 * 60);
/// Hex characters of a SHA-256.
pub const SHA256_HEX_LEN: usize = 64;
/// Parts in flight between the stream and the upload: one being sent, one
/// being built.
const PARTS_IN_FLIGHT: usize = 1;
/// Bytes read from the disk per hashing step.
const HASH_CHUNK_BYTES: usize = 1024 * 1024;
/// The staging key's extension.
const STAGING_KEY_EXTENSION: &str = ".bin";
/// The extent name written into the VMDK's descriptor.
const EXTENT_NAME: &str = "disk.vmdk";
/// What EC2 says of an AMI that registered but cannot launch.
const IMAGE_FAILED: &str = "failed";
const DUPLICATE_NAME_CODE: &str = "InvalidAMIName.Duplicated";

/// A raw disk the Job reads, twice at most: once to check its digest and once
/// to stream it.
pub trait RawDisk: Send + Sync {
    /// The disk's length in bytes.
    fn len(&self) -> u64;
    /// Whether it is empty.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// A reader positioned at the start.
    ///
    /// # Errors
    /// Whatever stops it opening.
    fn open(&self) -> io::Result<Box<dyn Read + Send>>;
}

impl RawDisk for Vec<u8> {
    fn len(&self) -> u64 {
        self.as_slice().len() as u64
    }

    fn open(&self) -> io::Result<Box<dyn Read + Send>> {
        Ok(Box::new(io::Cursor::new(self.clone())))
    }
}

/// A raw disk in a file (the shared build on the artifacts volume).
#[derive(Clone, Debug)]
pub struct FileDisk {
    path: PathBuf,
    len: u64,
}

impl FileDisk {
    /// The disk at `path`.
    ///
    /// # Errors
    /// Whatever stops the file's metadata being read.
    pub fn new(path: impl Into<PathBuf>) -> io::Result<Self> {
        let path = path.into();
        let len = std::fs::metadata(&path)?.len();
        Ok(Self { path, len })
    }
}

impl RawDisk for FileDisk {
    fn len(&self) -> u64 {
        self.len
    }

    fn open(&self) -> io::Result<Box<dyn Read + Send>> {
        Ok(Box::new(std::fs::File::open(&self.path)?))
    }
}

/// What to publish and what to call it.
#[derive(Clone, Debug)]
pub struct PublishPlan {
    /// The AMI's name (the `VMImage`'s name).
    pub ami_name: String,
    /// The AMI's description.
    pub description: String,
    /// The raw disk's SHA-256, 64 lowercase hex characters.
    pub checksum_hex: String,
    /// The staging bucket.
    pub bucket: String,
    /// The VM Import service role's name.
    pub role_name: String,
    /// A KMS key for the snapshot; the account's default when unset.
    pub kms_key_id: Option<String>,
    /// The AMI's architecture.
    pub architecture: ImageArchitecture,
    /// The root device name.
    pub root_device_name: String,
    /// The root volume size; the snapshot's when unset.
    pub root_volume_gib: Option<u32>,
    /// Declare NitroTPM support.
    pub tpm_v2: bool,
    /// Every tag the resources carry: the ownership tags (with the owner UID),
    /// `Name`, the digest tag when the `Provider` sets `tagSourceDigest`, and its
    /// extra tags.
    pub tags: BTreeMap<String, String>,
}

/// The step of progress reporting: every 10%.
pub const PROGRESS_STEP_PERCENT: u64 = 10;
const PERCENT_FULL: u64 = 100;
/// The `stage` of a [`Progress`] for the upload to S3.
pub const STAGE_UPLOAD: &str = "uploading the image to S3";
/// The `stage` of a [`Progress`] for the VM Import task.
pub const STAGE_IMPORT: &str = "importing the snapshot";

/// One progress report: a stage and how far along it is, in steps of
/// [`PROGRESS_STEP_PERCENT`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Progress {
    /// What is progressing ([`STAGE_UPLOAD`] or [`STAGE_IMPORT`]).
    pub stage: &'static str,
    /// The step reached: 10, 20, ... 100.
    pub percent: u64,
    /// Work done so far: raw disk bytes for the upload, the import's own
    /// percentage for the import.
    pub done_bytes: u64,
    /// The total in the same unit.
    pub total_bytes: u64,
}

/// Where progress goes. The default logs it.
pub type ProgressFn = Arc<dyn Fn(&Progress) + Send + Sync>;

fn log_progress(progress: &Progress) {
    info!(
        stage = progress.stage,
        percent = progress.percent,
        done = progress.done_bytes,
        total = progress.total_bytes,
        "{}: {}%",
        progress.stage,
        progress.percent
    );
}

/// Decides when a stage has crossed another step, so each step is reported
/// once however large the jumps between readings are.
#[derive(Debug)]
pub struct ProgressTicker {
    next_percent: u64,
}

impl Default for ProgressTicker {
    fn default() -> Self {
        Self::new()
    }
}

impl ProgressTicker {
    /// A ticker that reports 10% first.
    #[must_use]
    pub fn new() -> Self {
        Self {
            next_percent: PROGRESS_STEP_PERCENT,
        }
    }

    /// The step `done` of `total` has newly reached, if any: the highest
    /// step crossed since the last report, capped at 100. `None` for a total
    /// of zero or when no new step was crossed.
    pub fn advance(&mut self, done: u64, total: u64) -> Option<u64> {
        if total == 0 {
            return None;
        }
        let percent = done.min(total).saturating_mul(PERCENT_FULL) / total;
        let reached = percent / PROGRESS_STEP_PERCENT * PROGRESS_STEP_PERCENT;
        if reached < self.next_percent {
            return None;
        }
        self.next_percent = reached + PROGRESS_STEP_PERCENT;
        Some(reached)
    }
}

/// Counts the bytes read through it, readable from another thread.
struct CountingReader<R> {
    inner: R,
    count: Arc<AtomicU64>,
}

impl<R: Read> Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.count.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

/// How the workflow paces itself.
#[derive(Clone)]
pub struct PublishOptions {
    /// Bytes per multipart part.
    pub part_bytes: usize,
    /// Between reads of something in flight.
    pub poll_interval: Duration,
    /// Deadline for the snapshot import.
    pub import_deadline: Duration,
    /// Deadline for the AMI to become `available`.
    pub image_deadline: Duration,
    /// Receives a [`Progress`] at each 10% of the upload and of the import.
    pub progress: ProgressFn,
}

impl std::fmt::Debug for PublishOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PublishOptions")
            .field("part_bytes", &self.part_bytes)
            .field("poll_interval", &self.poll_interval)
            .field("import_deadline", &self.import_deadline)
            .field("image_deadline", &self.image_deadline)
            .finish_non_exhaustive()
    }
}

impl Default for PublishOptions {
    fn default() -> Self {
        Self {
            part_bytes: DEFAULT_PART_BYTES,
            poll_interval: DEFAULT_POLL_INTERVAL,
            import_deadline: DEFAULT_IMPORT_DEADLINE,
            image_deadline: DEFAULT_IMAGE_DEADLINE,
            progress: Arc::new(log_progress),
        }
    }
}

/// How much of the work a run found already done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resumed {
    /// The AMI existed, with this digest.
    Image,
    /// An AMI of exactly this name existed that banlieue did not publish for
    /// this digest, and is used as it is.
    ExistingName,
    /// The snapshot existed.
    Snapshot,
    /// An import task was in flight or finished.
    Import,
    /// Nothing: a first publish.
    Nothing,
}

/// A published AMI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Published {
    /// The AMI.
    pub image_id: String,
    /// Its root snapshot.
    pub snapshot_id: String,
    /// How much was already done.
    pub resumed: Resumed,
}

/// What a delete removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Deleted {
    /// AMIs deregistered.
    pub images: usize,
    /// Snapshots deleted.
    pub snapshots: usize,
}

/// What can stop a publish or a delete.
#[derive(Debug, thiserror::Error)]
pub enum PublishError {
    /// The plan breaks a rule (a malformed digest, no owner tag).
    #[error("invalid publish plan: {0}")]
    Invalid(String),
    /// The disk is not the one the digest declares: nothing was sent.
    #[error("the raw disk's SHA-256 is {actual}, not the declared {expected}")]
    ChecksumMismatch {
        /// The declared digest.
        expected: String,
        /// What the disk hashes to.
        actual: String,
    },
    /// EC2 or S3 refused or failed.
    #[error("aws: {0}")]
    Aws(#[from] banlieue_aws::Error),
    /// Reading the disk failed.
    #[error("reading the disk: {0}")]
    Io(String),
    /// VM Import ended the task without a snapshot; the message is EC2's.
    #[error("the snapshot import failed: {0}")]
    ImportFailed(String),
    /// The AMI registered but cannot launch.
    #[error("the image failed: {0}")]
    ImageFailed(String),
    /// EC2 refused the name as taken, though no AMI of that name was found to
    /// adopt or replace a moment before: a race with another publisher.
    #[error("an AMI named {0:?} was taken while publishing")]
    NameConflict(String),
    /// A step outlived its deadline.
    #[error("timed out waiting for {0}")]
    Timeout(&'static str),
}

/// The staging key for the disk with `digest`: derived, so a restarted Job
/// finds the same object and upload. The extension is deliberately not a
/// disk-image one (`.vmdk`): a corporate proxy may refuse such names, and VM
/// Import takes the format from the request, not from the key.
#[must_use]
pub fn staging_key_for(digest: &str) -> String {
    format!("banlieue/{digest}{STAGING_KEY_EXTENSION}")
}

/// The import request for `plan`. `attempt` is the number of imports of this
/// digest that already failed, so a retry is a new task, not the failed one
/// returned again by the client token.
#[must_use]
pub fn import_request(plan: &PublishPlan, attempt: usize) -> ImportSnapshotRequest {
    ImportSnapshotRequest {
        bucket: plan.bucket.clone(),
        key: staging_key_for(&plan.checksum_hex),
        role_name: plan.role_name.clone(),
        kms_key_id: plan.kms_key_id.clone(),
        description: description_with_digest(&plan.description, &plan.checksum_hex),
        client_token: if attempt == 0 {
            plan.checksum_hex.clone()
        } else {
            format!("{}-{attempt}", plan.checksum_hex)
        },
        tags: plan.tags.clone(),
    }
}

fn register_request(plan: &PublishPlan, snapshot_id: &str) -> RegisterImageRequest {
    RegisterImageRequest {
        name: plan.ami_name.clone(),
        description: description_with_digest(&plan.description, &plan.checksum_hex),
        snapshot_id: snapshot_id.to_string(),
        architecture: plan.architecture,
        root_device_name: plan.root_device_name.clone(),
        root_volume_gib: plan.root_volume_gib,
        tpm_v2: plan.tpm_v2,
        tags: plan.tags.clone(),
    }
}

fn check_plan(plan: &PublishPlan) -> Result<(String, String), PublishError> {
    let digest = plan.checksum_hex.to_ascii_lowercase();
    if digest.len() != SHA256_HEX_LEN || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(PublishError::Invalid(
            "the checksum must be 64 hex characters of a SHA-256".to_string(),
        ));
    }
    let owner = plan
        .tags
        .get(TAG_OWNER_UID)
        .filter(|u| !u.is_empty())
        .ok_or_else(|| PublishError::Invalid("the tags carry no owner UID".to_string()))?;
    Ok((digest, owner.clone()))
}

/// Whether a resource is this owner's for this digest: the owner tag is the
/// owner's UID and the description carries the digest. The description is
/// always written, whether or not the `Provider` also sets the digest tag
/// (`tagSourceDigest`, ADR-0186), so adoption never depends on that setting.
fn ours(tags: &BTreeMap<String, String>, description: &str, owner: &str, digest: &str) -> bool {
    tags.get(TAG_OWNER_UID).map(String::as_str) == Some(owner)
        && digest_from_description(description).as_deref() == Some(digest)
}

/// Polls `read` every `interval` until it yields `Some`, or `deadline`
/// passes.
async fn wait_for<T, F, Fut>(
    what: &'static str,
    deadline: Duration,
    interval: Duration,
    mut read: F,
) -> Result<T, PublishError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Option<T>, PublishError>>,
{
    let until = Instant::now() + deadline;
    loop {
        if let Some(value) = read().await? {
            return Ok(value);
        }
        if Instant::now() >= until {
            return Err(PublishError::Timeout(what));
        }
        tokio::time::sleep(interval).await;
    }
}

/// Waits for AMI `image_id`, named `name`, to be `available`. Names are
/// unique, so it is read by name.
async fn await_image(
    ec2: &dyn Ec2ImageApi,
    image_id: &str,
    name: &str,
    opts: &PublishOptions,
) -> Result<ImageSummary, PublishError> {
    wait_for(
        "the image to become available",
        opts.image_deadline,
        opts.poll_interval,
        || async {
            let images = ec2.find_images_by_name(name).await?;
            let Some(image) = images.into_iter().find(|i| i.image_id == image_id) else {
                return Ok(None);
            };
            if image.state == IMAGE_FAILED {
                return Err(PublishError::ImageFailed(format!("{image_id} is failed")));
            }
            Ok(image.is_available().then_some(image))
        },
    )
    .await
}

/// Hashes the disk, on a blocking thread.
pub async fn hash_disk(disk: &dyn RawDisk) -> Result<String, PublishError> {
    let mut reader = disk.open().map_err(|e| PublishError::Io(e.to_string()))?;
    tokio::task::spawn_blocking(move || {
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; HASH_CHUNK_BYTES];
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| PublishError::Io(e.to_string()))?;
            if n == 0 {
                return Ok(hex_encode(&hasher.finalize()));
            }
            hasher.update(&buf[..n]);
        }
    })
    .await
    .map_err(|e| PublishError::Io(e.to_string()))?
}

/// Reads up to `part_bytes` from `reader`; empty at the end of the stream.
fn fill_part(reader: &mut impl Read, part_bytes: usize) -> io::Result<Vec<u8>> {
    let mut part = vec![0u8; part_bytes];
    let mut filled = 0;
    while filled < part_bytes {
        let n = reader.read(&mut part[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    part.truncate(filled);
    Ok(part)
}

/// HTTP status S3 answers a probe with when the policy grants no read.
const STATUS_FORBIDDEN: u16 = 403;

/// A read probe's answer, or `None` when the policy refuses the probe: a
/// policy granting only the write actions (`PutObject`, the multipart
/// actions) cannot `HEAD` an object or list uploads, so the answer is
/// unknown, and the publish goes ahead as a fresh upload (no resume, no
/// adopt). Any other error is the caller's.
fn probe_or_unknown<T>(
    what: &str,
    result: Result<Option<T>, banlieue_aws::Error>,
) -> Result<Option<T>, PublishError> {
    match result {
        Err(e) if e.fault().is_some_and(|f| f.status == STATUS_FORBIDDEN) => {
            warn!(
                probe = what,
                "the policy refuses this read; treating it as nothing found"
            );
            Ok(None)
        }
        other => Ok(other?),
    }
}

/// Stages the disk: nothing if the object is there; otherwise the digest is
/// checked, the VMDK streamed into a multipart upload (resumed if one is in
/// flight) and completed.
async fn stage(
    s3: &dyn S3Api,
    disk: &dyn RawDisk,
    key: &str,
    digest: &str,
    opts: &PublishOptions,
) -> Result<(), PublishError> {
    let part_bytes = opts.part_bytes;
    if probe_or_unknown("object_size", s3.object_size(key).await)?.is_some() {
        info!("staging object already complete; not uploading");
        return Ok(());
    }
    let actual = hash_disk(disk).await?;
    if actual != digest {
        return Err(PublishError::ChecksumMismatch {
            expected: digest.to_string(),
            actual,
        });
    }
    let upload_id =
        match probe_or_unknown("find_multipart_upload", s3.find_multipart_upload(key).await)? {
            Some(id) => id,
            None => s3.create_multipart_upload(key).await?,
        };
    let already: BTreeMap<u32, (String, u64)> = s3
        .list_parts(key, &upload_id)
        .await?
        .into_iter()
        .map(|p| (p.number, (p.etag, p.size)))
        .collect();

    let total = disk.len();
    let consumed = Arc::new(AtomicU64::new(0));
    let reader = CountingReader {
        inner: disk.open().map_err(|e| PublishError::Io(e.to_string()))?,
        count: consumed.clone(),
    };
    let stream =
        VmdkStream::new(reader, total, EXTENT_NAME).map_err(|e| PublishError::Io(e.to_string()))?;
    let (sender, mut receiver) = mpsc::channel::<(u32, Vec<u8>, u64)>(PARTS_IN_FLIGHT);
    let producer = tokio::task::spawn_blocking(move || -> io::Result<()> {
        let mut stream = stream;
        for number in 1u32.. {
            let part = fill_part(&mut stream, part_bytes)?;
            if part.is_empty() {
                return Ok(());
            }
            // How much of the raw disk this part covers, read as it was built.
            let done = consumed.load(Ordering::Relaxed);
            if sender.blocking_send((number, part, done)).is_err() {
                return Ok(());
            }
        }
        Ok(())
    });
    info!(total_bytes = total, "{STAGE_UPLOAD}: starting");
    let mut ticker = ProgressTicker::new();

    let mut parts: Vec<(u32, String)> = Vec::new();
    while let Some((number, body, done)) = receiver.recv().await {
        match already.get(&number) {
            Some((etag, size)) if *size == body.len() as u64 => {
                parts.push((number, etag.clone()));
            }
            _ => {
                let etag = s3.upload_part(key, &upload_id, number, body).await?;
                parts.push((number, etag));
            }
        }
        // Reported after the part is on S3 (or was already there), so a step
        // means that much of the disk has arrived.
        if let Some(percent) = ticker.advance(done, total) {
            (opts.progress)(&Progress {
                stage: STAGE_UPLOAD,
                percent,
                done_bytes: done,
                total_bytes: total,
            });
        }
    }
    producer
        .await
        .map_err(|e| PublishError::Io(e.to_string()))?
        .map_err(|e| PublishError::Io(e.to_string()))?;
    s3.complete_multipart_upload(key, &upload_id, &parts)
        .await?;
    Ok(())
}

/// What an import task or snapshot already holds for this run.
struct Imported {
    snapshot_id: String,
    resumed: Resumed,
}

/// Finds or makes the snapshot for the disk.
async fn ensure_snapshot(
    ec2: &dyn Ec2ImageApi,
    s3: &dyn S3Api,
    disk: &dyn RawDisk,
    plan: &PublishPlan,
    owner: &str,
    digest: &str,
    opts: &PublishOptions,
) -> Result<Imported, PublishError> {
    // A snapshot carries no digest of its own (a snapshot's description is
    // not ours to set), so the import task that made it is the record: a
    // completed task of this owner and digest whose snapshot still exists.
    let tasks = ec2.import_snapshot_tasks().await?;
    let mine: Vec<_> = tasks
        .into_iter()
        .filter(|t| ours(&t.tags, &t.description, owner, digest))
        .collect();
    let snapshots = ec2.find_snapshots_by_tag(TAG_OWNER_UID, owner).await?;
    if let Some(done) = mine.iter().find_map(|t| {
        let id = t.snapshot_id.as_deref()?;
        snapshots
            .iter()
            .find(|s| s.snapshot_id == id && s.state == SnapshotState::Completed)
    }) {
        return Ok(Imported {
            snapshot_id: done.snapshot_id.clone(),
            resumed: Resumed::Snapshot,
        });
    }
    let failed = mine
        .iter()
        .filter(|t| t.state == ImportTaskState::Deleted)
        .count();
    let adopted = mine.iter().find(|t| {
        matches!(
            t.state,
            ImportTaskState::Active | ImportTaskState::Completed
        )
    });

    let (task_id, resumed) = if let Some(task) = adopted {
        (task.task_id.clone(), Resumed::Import)
    } else {
        let key = staging_key_for(digest);
        stage(s3, disk, &key, digest, opts).await?;
        let id = ec2.import_snapshot(&import_request(plan, failed)).await?;
        (id, Resumed::Nothing)
    };

    let import_ticker = Mutex::new(ProgressTicker::new());
    let report_import = |done: u64| {
        let step = import_ticker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .advance(done, PERCENT_FULL);
        if let Some(percent) = step {
            (opts.progress)(&Progress {
                stage: STAGE_IMPORT,
                percent,
                done_bytes: done,
                total_bytes: PERCENT_FULL,
            });
        }
    };
    let snapshot_id = wait_for(
        "the snapshot import",
        opts.import_deadline,
        opts.poll_interval,
        || async {
            let Some(task) = ec2.import_snapshot_task(&task_id).await? else {
                return Err(PublishError::ImportFailed(format!(
                    "import task {task_id} disappeared"
                )));
            };
            // EC2 reports a percentage while running and none once done.
            match (&task.state, task.progress) {
                (ImportTaskState::Completed, _) => report_import(PERCENT_FULL),
                (_, Some(done)) => report_import(u64::from(done)),
                _ => {}
            }
            match task.state {
                ImportTaskState::Completed => task
                    .snapshot_id
                    .map(Some)
                    .ok_or_else(|| PublishError::ImportFailed("completed with no snapshot".into())),
                ImportTaskState::Active | ImportTaskState::Deleting => Ok(None),
                ImportTaskState::Deleted | ImportTaskState::Other(_) => {
                    Err(PublishError::ImportFailed(task.status_message))
                }
            }
        },
    )
    .await?;
    Ok(Imported {
        snapshot_id,
        resumed,
    })
}

fn adopted(image: ImageSummary, resumed: Resumed) -> Published {
    Published {
        snapshot_id: image.snapshot_id.unwrap_or_default(),
        image_id: image.image_id,
        resumed,
    }
}

/// Deregisters this owner's older image of the plan's name and deletes its
/// snapshot, if that snapshot is this owner's too, so the name is free.
async fn replace_old(
    ec2: &dyn Ec2ImageApi,
    old: &ImageSummary,
    owner: &str,
) -> Result<(), PublishError> {
    ec2.deregister_image(&old.image_id).await?;
    let Some(snapshot_id) = &old.snapshot_id else {
        return Ok(());
    };
    let owned = ec2.find_snapshots_by_tag(TAG_OWNER_UID, owner).await?;
    if owned.iter().any(|s| &s.snapshot_id == snapshot_id) {
        ec2.delete_snapshot(snapshot_id).await?;
    }
    Ok(())
}

/// Registers the AMI. Right after a replacement EC2 may still hold the old
/// name for a moment, so a duplicate-name answer is retried to the image
/// deadline; otherwise it is a [`PublishError::NameConflict`] at once.
async fn register(
    ec2: &dyn Ec2ImageApi,
    plan: &PublishPlan,
    snapshot_id: &str,
    replaced: bool,
    opts: &PublishOptions,
) -> Result<String, PublishError> {
    let request = register_request(plan, snapshot_id);
    wait_for(
        "the name to be free",
        opts.image_deadline,
        opts.poll_interval,
        || async {
            match ec2.register_image(&request).await {
                Ok(id) => Ok(Some(id)),
                Err(e) if e.fault().is_some_and(|f| f.code == DUPLICATE_NAME_CODE) => {
                    if replaced {
                        Ok(None)
                    } else {
                        Err(PublishError::NameConflict(plan.ami_name.clone()))
                    }
                }
                Err(e) => Err(e.into()),
            }
        },
    )
    .await
}

/// Publishes `disk` as an AMI (see the module documentation for the order and
/// what is adopted).
///
/// # Errors
/// [`PublishError`]: a bad plan, a disk that is not the declared one, an AWS
/// refusal, a failed import or image, a name conflict, a deadline.
pub async fn publish(
    ec2: &dyn Ec2ImageApi,
    s3: &dyn S3Api,
    disk: &dyn RawDisk,
    plan: &PublishPlan,
    opts: &PublishOptions,
) -> Result<Published, PublishError> {
    let (digest, owner) = check_plan(plan)?;

    let existing = ec2.find_images_by_tag(TAG_OWNER_UID, &owner).await?;
    if let Some(image) = existing
        .into_iter()
        .find(|i| ours(&i.tags, &i.description, &owner, &digest))
    {
        let image = await_image(ec2, &image.image_id, &image.name, opts).await?;
        return Ok(adopted(image, Resumed::Image));
    }

    // An AMI of exactly this name: names are unique, so there is at most one.
    let mut replace: Option<ImageSummary> = None;
    if let Some(named) = ec2
        .find_images_by_name(&plan.ami_name)
        .await?
        .into_iter()
        .next()
    {
        let same_digest =
            digest_from_description(&named.description).as_deref() == Some(digest.as_str());
        let ours_for_another =
            named.tags.get(TAG_OWNER_UID).map(String::as_str) == Some(owner.as_str());
        if same_digest || !ours_for_another {
            let resumed = if same_digest {
                Resumed::Image
            } else {
                Resumed::ExistingName
            };
            let image = await_image(ec2, &named.image_id, &named.name, opts).await?;
            return Ok(adopted(image, resumed));
        }
        replace = Some(named);
    }

    let imported = ensure_snapshot(ec2, s3, disk, plan, &owner, &digest, opts).await?;
    ec2.create_tags(std::slice::from_ref(&imported.snapshot_id), &plan.tags)
        .await?;

    if let Some(old) = &replace {
        replace_old(ec2, old, &owner).await?;
    }
    let image_id = register(ec2, plan, &imported.snapshot_id, replace.is_some(), opts).await?;
    await_image(ec2, &image_id, &plan.ami_name, opts).await?;
    s3.delete_object(&staging_key_for(&digest)).await?;
    Ok(Published {
        image_id,
        snapshot_id: imported.snapshot_id,
        resumed: imported.resumed,
    })
}

/// Removes what a publish of the disk with `digest` made for `owner`: its
/// AMIs, then their snapshots, then the staging upload and object. Only
/// resources tagged as this owner's are touched; what is gone is success.
///
/// # Errors
/// [`PublishError::Aws`] for a refusal or failure.
pub async fn delete(
    ec2: &dyn Ec2ImageApi,
    s3: &dyn S3Api,
    digest: &str,
    owner: &str,
    staging_key: &str,
) -> Result<Deleted, PublishError> {
    let mut gone = Deleted {
        images: 0,
        snapshots: 0,
    };
    let mut root_snapshots: Vec<String> = Vec::new();
    for image in ec2.find_images_by_tag(TAG_OWNER_UID, owner).await? {
        if !ours(&image.tags, &image.description, owner, digest) {
            continue;
        }
        root_snapshots.extend(image.snapshot_id.clone());
        ec2.deregister_image(&image.image_id).await?;
        gone.images += 1;
    }
    // A snapshot has no digest to match, so those of the images just removed
    // go, and only when they carry this owner's tag. The digest tag is optional
    // (`tagSourceDigest`), so it is not relied on to find one whose image is
    // already gone.
    for snapshot in ec2.find_snapshots_by_tag(TAG_OWNER_UID, owner).await? {
        if !root_snapshots.contains(&snapshot.snapshot_id) {
            continue;
        }
        ec2.delete_snapshot(&snapshot.snapshot_id).await?;
        gone.snapshots += 1;
    }
    if let Some(upload_id) = probe_or_unknown(
        "find_multipart_upload",
        s3.find_multipart_upload(staging_key).await,
    )? {
        s3.abort_multipart_upload(staging_key, &upload_id).await?;
    }
    s3.delete_object(staging_key).await?;
    Ok(gone)
}

/// Removes every AMI and snapshot `owner` published, whatever the digest: the
/// `VMImage` is being deleted. Only resources tagged with this owner's UID
/// are touched; an AMI banlieue adopted but did not publish is not.
///
/// # Errors
/// [`PublishError::Aws`] for a refusal or failure.
pub async fn delete_owned(ec2: &dyn Ec2ImageApi, owner: &str) -> Result<Deleted, PublishError> {
    let mut gone = Deleted {
        images: 0,
        snapshots: 0,
    };
    for image in ec2.find_images_by_tag(TAG_OWNER_UID, owner).await? {
        ec2.deregister_image(&image.image_id).await?;
        gone.images += 1;
    }
    for snapshot in ec2.find_snapshots_by_tag(TAG_OWNER_UID, owner).await? {
        ec2.delete_snapshot(&snapshot.snapshot_id).await?;
        gone.snapshots += 1;
    }
    Ok(gone)
}

#[cfg(test)]
#[path = "publish_tests.rs"]
mod publish_tests;
