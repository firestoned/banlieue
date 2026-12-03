// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The EC2 calls that publish a `VMImage` as an AMI (ADR-0162 Decision 9):
//! `ImportSnapshot`, `DescribeImportSnapshotTasks`, `CreateTags`,
//! `DescribeSnapshots`, `RegisterImage`, `DeregisterImage` and
//! `DeleteSnapshot`.
//!
//! These are the **publisher's**, not the runtime provider's, so they sit in
//! their own trait, [`Ec2ImageApi`]: the provider's [`crate::Ec2Api`] stays the
//! small surface its IAM policy grants, and the publish Job holds the other
//! one under its own role (ADR-0159 Decision 3). [`Ec2Client`] implements
//! both.
//!
//! Every request is validated before it is sent, in the shapes EC2 refuses,
//! so a mistake is a local error and not a round trip. Every response is read
//! by a pure parser.

use std::collections::BTreeMap;

use async_trait::async_trait;
use serde::Deserialize;

use crate::client::Ec2Client;
use crate::error::{Error, Result};
use crate::instance::{Ec2Request, VolumeType, is_ami_id, push, require};
use crate::tags::{TagResourceType, tag_specification_params};
use crate::types::{Items, decode, non_empty};

/// `ImportSnapshot`.
pub const ACTION_IMPORT_SNAPSHOT: &str = "ImportSnapshot";
/// `DescribeImportSnapshotTasks`.
pub const ACTION_DESCRIBE_IMPORT_SNAPSHOT_TASKS: &str = "DescribeImportSnapshotTasks";
/// `RegisterImage`.
pub const ACTION_REGISTER_IMAGE: &str = "RegisterImage";
/// `CreateTags`.
pub const ACTION_CREATE_TAGS: &str = "CreateTags";
/// `DescribeSnapshots`.
pub const ACTION_DESCRIBE_SNAPSHOTS: &str = "DescribeSnapshots";
/// `DeregisterImage`.
pub const ACTION_DEREGISTER_IMAGE: &str = "DeregisterImage";
/// `DeleteSnapshot`.
pub const ACTION_DELETE_SNAPSHOT: &str = "DeleteSnapshot";
/// `CreateSnapshot`.
pub const ACTION_CREATE_SNAPSHOT: &str = "CreateSnapshot";

/// The disk format banlieue uploads (ADR-0162 Decision 9).
const DISK_FORMAT: &str = "VMDK";
const SNAPSHOT_ID_PREFIX: &str = "snap-";
const IMPORT_TASK_PREFIX: &str = "import-snap-";
/// Hex digits in an EC2 resource ID: 8 (old) or 17 (current).
const RESOURCE_ID_HEX_LENS: [usize; 2] = [8, 17];
/// What EC2 allows of an S3 bucket name: 3 to 63 of `[a-z0-9.-]`.
const MIN_BUCKET_LEN: usize = 3;
const MAX_BUCKET_LEN: usize = 63;
/// S3's longest object key.
const MAX_KEY_BYTES: usize = 1024;
/// IAM's longest role name.
const MAX_ROLE_NAME_LEN: usize = 64;
/// `ClientToken` is at most 64 characters.
const MAX_CLIENT_TOKEN_LEN: usize = 64;
/// An AMI name is 3 to 128 characters of `[a-zA-Z0-9()./_ -]` (EC2 allows
/// spaces; banlieue does not use them, so they are refused).
const MIN_AMI_NAME_LEN: usize = 3;
const MAX_AMI_NAME_LEN: usize = 128;
const AMI_NAME_SYMBOLS: [char; 6] = ['(', ')', '.', '/', '_', '-'];
/// EC2's description limit.
const MAX_DESCRIPTION_LEN: usize = 255;
/// The EBS root volume is at least one GiB.
const MIN_ROOT_GIB: u32 = 1;
const TRUE: &str = "true";
const VIRTUALIZATION_HVM: &str = "hvm";
const BOOT_MODE_UEFI: &str = "uefi";
const IMDS_V2: &str = "v2.0";
const TPM_V2: &str = "v2.0";
const OWNER_SELF: &str = "self";
const IMAGE_AVAILABLE: &str = "available";
/// Fault codes that mean "no such import task".
const UNKNOWN_TASK_CODE: &str = "InvalidConversionTaskId";

/// The CPU architecture an AMI declares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageArchitecture {
    /// `x86_64`
    X86_64,
    /// `arm64`
    Arm64,
}

impl ImageArchitecture {
    /// EC2's name for it.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Arm64 => "arm64",
        }
    }
}

/// What `ImportSnapshot` is asked to import.
#[derive(Clone, Debug)]
pub struct ImportSnapshotRequest {
    /// The staging bucket the VMDK was uploaded to.
    pub bucket: String,
    /// The object's key.
    pub key: String,
    /// The VM Import service role (`vmimport`), assumed by the service.
    pub role_name: String,
    /// A KMS key for the snapshot; the account's default EBS key when unset.
    pub kms_key_id: Option<String>,
    /// The task's description.
    pub description: String,
    /// Makes a retried import the same task: derived from the source digest.
    pub client_token: String,
    /// Tags set on the import task at creation (the snapshot is tagged
    /// separately once it exists: the task's tags do not reach it).
    pub tags: BTreeMap<String, String>,
}

/// What `RegisterImage` is asked to register.
#[derive(Clone, Debug)]
pub struct RegisterImageRequest {
    /// The AMI's name, unique among the account's AMIs in the region.
    pub name: String,
    /// The AMI's description.
    pub description: String,
    /// The root volume's snapshot.
    pub snapshot_id: String,
    /// The architecture.
    pub architecture: ImageArchitecture,
    /// The root device, for example `/dev/xvda`.
    pub root_device_name: String,
    /// The root volume size; the snapshot's size when unset.
    pub root_volume_gib: Option<u32>,
    /// Declare `TpmSupport=v2.0` (NitroTPM, ADR-0167).
    pub tpm_v2: bool,
    /// Tags set on the image at creation.
    pub tags: BTreeMap<String, String>,
}

/// An import task's state (`snapshotTaskDetail/status`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImportTaskState {
    /// Still running.
    Active,
    /// Finished; the snapshot exists.
    Completed,
    /// Being cancelled.
    Deleting,
    /// Cancelled or failed; the status message says why.
    Deleted,
    /// A state this crate does not know, kept as EC2 spelled it.
    Other(String),
}

impl ImportTaskState {
    fn parse(name: &str) -> Self {
        match name.trim() {
            "active" => Self::Active,
            "completed" => Self::Completed,
            "deleting" => Self::Deleting,
            "deleted" => Self::Deleted,
            other => Self::Other(other.to_string()),
        }
    }

    /// Whether to stop waiting: anything but [`Self::Active`] and
    /// [`Self::Deleting`], so an unknown state is never waited on forever.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        !matches!(self, Self::Active | Self::Deleting)
    }
}

/// An import task as `DescribeImportSnapshotTasks` reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportSnapshotTask {
    /// `import-snap-` and lowercase alphanumerics.
    pub task_id: String,
    /// Its state.
    pub state: ImportTaskState,
    /// EC2's status message (the failure reason for a deleted task).
    pub status_message: String,
    /// Percent done, when EC2 says.
    pub progress: Option<u8>,
    /// The snapshot, once completed.
    pub snapshot_id: Option<String>,
    /// The tags set at creation.
    pub tags: BTreeMap<String, String>,
    /// The description set at creation: where the source digest travels
    /// (see [`crate::tags::description_with_digest`]).
    pub description: String,
}

/// A snapshot's state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SnapshotState {
    /// Still being created.
    Pending,
    /// Ready.
    Completed,
    /// Failed.
    Error,
    /// A state this crate does not know, kept as EC2 spelled it.
    Other(String),
}

/// A snapshot as `DescribeSnapshots` reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotInfo {
    /// `snap-<hex>`.
    pub snapshot_id: String,
    /// Its state.
    pub state: SnapshotState,
    /// EC2's progress text (`100%`).
    pub progress: String,
    /// Whether it is encrypted.
    pub encrypted: bool,
    /// The volume size it would restore.
    pub volume_size_gib: Option<u32>,
    /// Its tags.
    pub tags: BTreeMap<String, String>,
}

/// An AMI as `DescribeImages` reports it for the publisher: enough to adopt
/// one, wait for it and clean it up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageSummary {
    /// `ami-<hex>`.
    pub image_id: String,
    /// The AMI's name.
    pub name: String,
    /// `pending`, `available`, `failed`, ...
    pub state: String,
    /// The root volume's snapshot.
    pub snapshot_id: Option<String>,
    /// Its tags.
    pub tags: BTreeMap<String, String>,
    /// Its description: where the source digest travels (see
    /// [`crate::tags::description_with_digest`]).
    pub description: String,
}

impl ImageSummary {
    /// Whether the AMI can launch instances.
    #[must_use]
    pub fn is_available(&self) -> bool {
        self.state == IMAGE_AVAILABLE
    }
}

// ----- validation ------------------------------------------------------------

fn is_hex_id(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix).is_some_and(|hex| {
        RESOURCE_ID_HEX_LENS.contains(&hex.len())
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn is_snapshot_id(id: &str) -> bool {
    is_hex_id(id, SNAPSHOT_ID_PREFIX)
}

/// `import-snap-` and lowercase letters and digits: AWS's real IDs are not
/// hex (`import-snap-fgqzncx8`), unlike the `snap-` and `ami-` IDs.
fn is_import_task_id(id: &str) -> bool {
    id.strip_prefix(IMPORT_TASK_PREFIX).is_some_and(|rest| {
        !rest.is_empty()
            && rest
                .bytes()
                .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
    })
}

fn invalid(what: &str, why: &str) -> Error {
    Error::Invalid(format!("{what} {why}"))
}

pub(crate) fn check_bucket(bucket: &str) -> Result<()> {
    let ok_len = (MIN_BUCKET_LEN..=MAX_BUCKET_LEN).contains(&bucket.len());
    let ok_chars = bucket
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-');
    if !ok_len || !ok_chars {
        return Err(invalid(
            "S3 bucket name",
            "must be 3 to 63 characters of lowercase letters, digits, dots and hyphens",
        ));
    }
    Ok(())
}

fn check_tags(tags: &BTreeMap<String, String>) -> Result<()> {
    if tags.is_empty() {
        return Err(invalid(
            "tags",
            "are required: every banlieue resource is tagged (ADR-0158)",
        ));
    }
    Ok(())
}

fn check_description(description: &str) -> Result<()> {
    if description.chars().count() > MAX_DESCRIPTION_LEN {
        return Err(invalid("description", "is over 255 characters"));
    }
    Ok(())
}

/// Refuses an AMI name EC2 would: 3 to 128 characters of letters, digits and
/// `( ) . / _ -`.
///
/// # Errors
/// [`Error::Invalid`] naming the rule.
pub fn check_ami_name(name: &str) -> Result<()> {
    let len = name.chars().count();
    let ok_chars = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || AMI_NAME_SYMBOLS.contains(&c));
    if !(MIN_AMI_NAME_LEN..=MAX_AMI_NAME_LEN).contains(&len) || !ok_chars {
        return Err(invalid(
            "AMI name",
            "must be 3 to 128 characters of letters, digits and ( ) . / _ -",
        ));
    }
    Ok(())
}

// ----- requests ----------------------------------------------------------------

/// `ImportSnapshot` for a staged stream-optimized VMDK, encrypted, with the VM
/// Import role and the task tagged.
///
/// # Errors
/// [`Error::Invalid`] for a bucket, key, role, token, description or tag set
/// EC2 would refuse.
pub fn import_snapshot(request: &ImportSnapshotRequest) -> Result<Ec2Request> {
    check_bucket(&request.bucket)?;
    require("S3 key", &request.key)?;
    if request.key.len() > MAX_KEY_BYTES {
        return Err(invalid("S3 key", "is over 1024 bytes"));
    }
    require("VM Import role name", &request.role_name)?;
    if request.role_name.len() > MAX_ROLE_NAME_LEN {
        return Err(invalid("VM Import role name", "is over 64 characters"));
    }
    require("client token", &request.client_token)?;
    if request.client_token.len() > MAX_CLIENT_TOKEN_LEN {
        return Err(invalid("client token", "is over 64 characters"));
    }
    check_description(&request.description)?;
    check_tags(&request.tags)?;
    let mut r = Ec2Request::new(ACTION_IMPORT_SNAPSHOT)
        .with("ClientToken", &request.client_token)
        .with("Description", &request.description)
        .with("DiskContainer.Description", &request.description)
        .with("DiskContainer.Format", DISK_FORMAT)
        .with("DiskContainer.UserBucket.S3Bucket", &request.bucket)
        .with("DiskContainer.UserBucket.S3Key", &request.key)
        .with("Encrypted", TRUE)
        .with("RoleName", &request.role_name);
    if let Some(key) = request.kms_key_id.as_deref().filter(|k| !k.is_empty()) {
        push(&mut r.params, "KmsKeyId", key);
    }
    // The account policy allows ImportSnapshot only with tags on the task
    // (aws:RequestTag conditions), so the task is tagged at creation.
    r.params.extend(tag_specification_params(
        1,
        TagResourceType::ImportSnapshotTask,
        &request.tags,
    ));
    Ok(r)
}

/// `DescribeImportSnapshotTasks` for `task_ids`, or every task when empty.
///
/// # Errors
/// [`Error::Invalid`] for an ID that is not `import-snap-` and lowercase alphanumerics.
pub fn describe_import_snapshot_tasks(task_ids: &[String]) -> Result<Ec2Request> {
    let mut r = Ec2Request::new(ACTION_DESCRIBE_IMPORT_SNAPSHOT_TASKS);
    for (n, id) in (1..).zip(task_ids) {
        if !is_import_task_id(id) {
            return Err(invalid(
                "import task ID",
                "is not import-snap- and lowercase alphanumerics",
            ));
        }
        push(&mut r.params, format!("ImportTaskId.{n}"), id);
    }
    Ok(r)
}

/// `RegisterImage` from a snapshot: UEFI, ENA, IMDSv2 only, one gp3 root
/// volume deleted with the instance, `TpmSupport=v2.0` when asked.
///
/// # Errors
/// [`Error::Invalid`] for a name, snapshot ID, root device, size,
/// description or tag set EC2 would refuse.
pub fn register_image(request: &RegisterImageRequest) -> Result<Ec2Request> {
    check_ami_name(&request.name)?;
    check_description(&request.description)?;
    if !is_snapshot_id(&request.snapshot_id) {
        return Err(invalid("snapshot ID", "is not snap-<hex>"));
    }
    if !request.root_device_name.starts_with('/') {
        return Err(invalid(
            "root device name",
            "must be an absolute device path",
        ));
    }
    if request.root_volume_gib.is_some_and(|g| g < MIN_ROOT_GIB) {
        return Err(invalid("root volume size", "must be at least 1 GiB"));
    }
    check_tags(&request.tags)?;
    let mapping = "BlockDeviceMapping.1";
    let mut r = Ec2Request::new(ACTION_REGISTER_IMAGE)
        .with("Name", &request.name)
        .with("Description", &request.description)
        .with("Architecture", request.architecture.as_str())
        .with("VirtualizationType", VIRTUALIZATION_HVM)
        .with("BootMode", BOOT_MODE_UEFI)
        .with("EnaSupport", TRUE)
        .with("ImdsSupport", IMDS_V2)
        .with("RootDeviceName", &request.root_device_name)
        .with(format!("{mapping}.DeviceName"), &request.root_device_name)
        .with(format!("{mapping}.Ebs.SnapshotId"), &request.snapshot_id)
        .with(
            format!("{mapping}.Ebs.VolumeType"),
            VolumeType::Gp3.as_str(),
        )
        .with(format!("{mapping}.Ebs.DeleteOnTermination"), TRUE);
    if let Some(gib) = request.root_volume_gib {
        push(
            &mut r.params,
            format!("{mapping}.Ebs.VolumeSize"),
            gib.to_string(),
        );
    }
    if request.tpm_v2 {
        push(&mut r.params, "TpmSupport", TPM_V2);
    }
    r.params.extend(tag_specification_params(
        1,
        TagResourceType::Image,
        &request.tags,
    ));
    Ok(r)
}

/// `CreateTags` on `resource_ids` (snapshot IDs and AMI IDs), tags in key
/// order.
///
/// # Errors
/// [`Error::Invalid`] for no resource, no tag, or an ID that is not a
/// snapshot, AMI or import task.
pub fn create_tags(resource_ids: &[String], tags: &BTreeMap<String, String>) -> Result<Ec2Request> {
    if resource_ids.is_empty() {
        return Err(invalid("resource IDs", "are required"));
    }
    check_tags(tags)?;
    let mut r = Ec2Request::new(ACTION_CREATE_TAGS);
    for (n, id) in (1..).zip(resource_ids) {
        if !is_snapshot_id(id) && !is_ami_id(id) && !is_import_task_id(id) {
            return Err(invalid(
                "resource ID",
                "is not a snapshot, AMI or import task",
            ));
        }
        push(&mut r.params, format!("ResourceId.{n}"), id);
    }
    for (n, (key, value)) in (1..).zip(tags) {
        push(&mut r.params, format!("Tag.{n}.Key"), key);
        push(&mut r.params, format!("Tag.{n}.Value"), value);
    }
    Ok(r)
}

/// `DescribeSnapshots` among the account's own, carrying tag `key=value`.
///
/// # Errors
/// [`Error::Invalid`] when `key` is empty.
pub fn describe_snapshots_by_tag(key: &str, value: &str) -> Result<Ec2Request> {
    require("tag key", key)?;
    Ok(Ec2Request::new(ACTION_DESCRIBE_SNAPSHOTS)
        .with("Owner.1", OWNER_SELF)
        .with("Filter.1.Name", format!("tag:{key}"))
        .with("Filter.1.Value.1", value))
}

/// `DescribeImages` among the account's own, carrying tag `key=value`.
///
/// # Errors
/// [`Error::Invalid`] when `key` is empty.
pub fn describe_images_by_tag(key: &str, value: &str) -> Result<Ec2Request> {
    require("tag key", key)?;
    Ok(Ec2Request::new(crate::instance::ACTION_DESCRIBE_IMAGES)
        .with("Owner.1", OWNER_SELF)
        .with("Filter.1.Name", format!("tag:{key}"))
        .with("Filter.1.Value.1", value))
}

/// `DescribeImages` among the account's own with exactly this name. AMI
/// names are unique per account and region, so it names at most one. EC2's
/// `name` filter takes wildcards, which would match other names, so a name
/// holding `*` or `?` is refused.
///
/// # Errors
/// [`Error::Invalid`] for an empty name or one with a wildcard.
pub fn describe_images_by_name(name: &str) -> Result<Ec2Request> {
    require("AMI name", name)?;
    if name.contains(['*', '?']) {
        return Err(invalid("AMI name", "must not hold a wildcard"));
    }
    Ok(Ec2Request::new(crate::instance::ACTION_DESCRIBE_IMAGES)
        .with("Owner.1", OWNER_SELF)
        .with("Filter.1.Name", "name")
        .with("Filter.1.Value.1", name))
}

/// `DeregisterImage`.
///
/// # Errors
/// [`Error::Invalid`] when `image_id` is not an AMI ID.
pub fn deregister_image(image_id: &str) -> Result<Ec2Request> {
    if !is_ami_id(image_id) {
        return Err(invalid("AMI ID", "is not ami-<hex>"));
    }
    Ok(Ec2Request::new(ACTION_DEREGISTER_IMAGE).with("ImageId", image_id))
}

/// `DeleteSnapshot`.
///
/// # Errors
/// [`Error::Invalid`] when `snapshot_id` is not a snapshot ID.
pub fn delete_snapshot(snapshot_id: &str) -> Result<Ec2Request> {
    if !is_snapshot_id(snapshot_id) {
        return Err(invalid("snapshot ID", "is not snap-<hex>"));
    }
    Ok(Ec2Request::new(ACTION_DELETE_SNAPSHOT).with("SnapshotId", snapshot_id))
}

/// `CreateSnapshot` of one EBS volume, tagged at creation.
///
/// Not a publisher call: no banlieue role holds `ec2:CreateSnapshot`. The
/// EC2 sealing isolation e2e copies a sealed member's root volume with it,
/// under its own test-only identity
/// (`deploy/provider-ec2/iam/e2e/sealing-isolation-actor.json`).
///
/// # Errors
/// [`Error::Invalid`] for an ID that is not a volume ID, a description EC2
/// would refuse, or no tags.
pub fn create_snapshot(
    volume_id: &str,
    description: &str,
    tags: &BTreeMap<String, String>,
) -> Result<Ec2Request> {
    if !crate::volume::is_volume_id(volume_id) {
        return Err(invalid("volume ID", "is not vol-<hex>"));
    }
    check_description(description)?;
    check_tags(tags)?;
    let mut r = Ec2Request::new(ACTION_CREATE_SNAPSHOT)
        .with("VolumeId", volume_id)
        .with("Description", description);
    r.params
        .extend(tag_specification_params(1, TagResourceType::Snapshot, tags));
    Ok(r)
}

// ----- responses -----------------------------------------------------------------

#[derive(Deserialize)]
struct RawKeyValue {
    #[serde(default)]
    key: String,
    #[serde(default)]
    value: String,
}

fn tag_map(set: Items<RawKeyValue>) -> BTreeMap<String, String> {
    set.item
        .into_iter()
        .map(|t| (t.key.trim().to_string(), t.value.trim().to_string()))
        .collect()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawImportResponse {
    #[serde(default)]
    import_task_id: String,
}

/// The task ID of an `ImportSnapshot` response.
///
/// # Errors
/// [`Error::Decode`] for malformed XML or no `importTaskId`.
pub fn parse_import_snapshot(body: &str) -> Result<String> {
    let raw: RawImportResponse = decode("ImportSnapshot", body)?;
    let id = raw.import_task_id.trim();
    if id.is_empty() {
        return Err(Error::Decode("ImportSnapshot: no importTaskId".to_string()));
    }
    Ok(id.to_string())
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct RawTaskDetail {
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    progress: Option<String>,
    #[serde(default)]
    snapshot_id: Option<String>,
    #[serde(default)]
    status: String,
    #[serde(default)]
    status_message: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTask {
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    import_task_id: String,
    #[serde(default)]
    snapshot_task_detail: RawTaskDetail,
    #[serde(default)]
    tag_set: Items<RawKeyValue>,
}

#[derive(Deserialize)]
struct RawTasks {
    #[serde(rename = "importSnapshotTaskSet", default)]
    set: Items<RawTask>,
}

/// The tasks of a `DescribeImportSnapshotTasks` response.
///
/// # Errors
/// [`Error::Decode`] for malformed XML.
pub fn parse_import_snapshot_tasks(body: &str) -> Result<Vec<ImportSnapshotTask>> {
    let raw: RawTasks = decode("DescribeImportSnapshotTasks", body)?;
    Ok(raw
        .set
        .item
        .into_iter()
        .map(|t| ImportSnapshotTask {
            task_id: t.import_task_id.trim().to_string(),
            state: ImportTaskState::parse(&t.snapshot_task_detail.status),
            status_message: t
                .snapshot_task_detail
                .status_message
                .unwrap_or_default()
                .trim()
                .to_string(),
            progress: t
                .snapshot_task_detail
                .progress
                .and_then(|p| p.trim().trim_end_matches('%').parse::<u8>().ok()),
            snapshot_id: non_empty(t.snapshot_task_detail.snapshot_id),
            tags: tag_map(t.tag_set),
            description: t
                .description
                .or(t.snapshot_task_detail.description)
                .unwrap_or_default()
                .trim()
                .to_string(),
        })
        .collect())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCreateSnapshotResponse {
    #[serde(default)]
    snapshot_id: String,
}

/// The snapshot ID of a `CreateSnapshot` response.
///
/// # Errors
/// [`Error::Decode`] for malformed XML or no `snapshotId`.
pub fn parse_create_snapshot(body: &str) -> Result<String> {
    let raw: RawCreateSnapshotResponse = decode("CreateSnapshot", body)?;
    let id = raw.snapshot_id.trim();
    if id.is_empty() {
        return Err(Error::Decode("CreateSnapshot: no snapshotId".to_string()));
    }
    Ok(id.to_string())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRegisterResponse {
    #[serde(default)]
    image_id: String,
}

/// The AMI ID of a `RegisterImage` response.
///
/// # Errors
/// [`Error::Decode`] for malformed XML or no `imageId`.
pub fn parse_register_image(body: &str) -> Result<String> {
    let raw: RawRegisterResponse = decode("RegisterImage", body)?;
    let id = raw.image_id.trim();
    if id.is_empty() {
        return Err(Error::Decode("RegisterImage: no imageId".to_string()));
    }
    Ok(id.to_string())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawSnapshot {
    #[serde(default)]
    snapshot_id: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    progress: String,
    #[serde(default)]
    encrypted: Option<bool>,
    #[serde(default)]
    volume_size: Option<u32>,
    #[serde(default)]
    tag_set: Items<RawKeyValue>,
}

#[derive(Deserialize)]
struct RawSnapshots {
    #[serde(rename = "snapshotSet", default)]
    set: Items<RawSnapshot>,
}

/// The snapshots of a `DescribeSnapshots` response.
///
/// # Errors
/// [`Error::Decode`] for malformed XML.
pub fn parse_describe_snapshots(body: &str) -> Result<Vec<SnapshotInfo>> {
    let raw: RawSnapshots = decode("DescribeSnapshots", body)?;
    Ok(raw
        .set
        .item
        .into_iter()
        .map(|s| SnapshotInfo {
            snapshot_id: s.snapshot_id.trim().to_string(),
            state: match s.status.trim() {
                "pending" => SnapshotState::Pending,
                "completed" => SnapshotState::Completed,
                "error" => SnapshotState::Error,
                other => SnapshotState::Other(other.to_string()),
            },
            progress: s.progress.trim().to_string(),
            encrypted: s.encrypted.unwrap_or(false),
            volume_size_gib: s.volume_size,
            tags: tag_map(s.tag_set),
        })
        .collect())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawSummaryEbs {
    #[serde(default)]
    snapshot_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawSummaryMapping {
    #[serde(default)]
    device_name: String,
    #[serde(default)]
    ebs: Option<RawSummaryEbs>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawSummaryImage {
    #[serde(default)]
    image_id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    image_state: String,
    #[serde(default)]
    root_device_name: String,
    #[serde(default)]
    block_device_mapping: Items<RawSummaryMapping>,
    #[serde(default)]
    tag_set: Items<RawKeyValue>,
}

#[derive(Deserialize)]
struct RawSummaryImages {
    #[serde(rename = "imagesSet", default)]
    set: Items<RawSummaryImage>,
}

/// The images of a `DescribeImages` response, as summaries: name, state, the
/// root volume's snapshot and tags.
///
/// # Errors
/// [`Error::Decode`] for malformed XML.
pub fn parse_image_summaries(body: &str) -> Result<Vec<ImageSummary>> {
    let raw: RawSummaryImages = decode("DescribeImages", body)?;
    Ok(raw
        .set
        .item
        .into_iter()
        .map(|i| {
            let snapshot_id = i
                .block_device_mapping
                .item
                .iter()
                .find(|m| m.device_name == i.root_device_name)
                .or_else(|| i.block_device_mapping.item.first())
                .and_then(|m| m.ebs.as_ref())
                .and_then(|e| non_empty(e.snapshot_id.clone()));
            ImageSummary {
                image_id: i.image_id.trim().to_string(),
                name: i.name.trim().to_string(),
                state: i.image_state.trim().to_string(),
                snapshot_id,
                tags: tag_map(i.tag_set),
                description: i.description.unwrap_or_default().trim().to_string(),
            }
        })
        .collect())
}

#[derive(Deserialize)]
struct RawReturn {
    #[serde(rename = "return", default)]
    value: Option<String>,
}

/// Reads `<return>true</return>`, the answer to `CreateTags`,
/// `DeregisterImage` and `DeleteSnapshot`.
///
/// # Errors
/// [`Error::Decode`] for malformed XML, no `return`, or a `return` of false.
pub fn parse_return(action: &str, body: &str) -> Result<()> {
    let raw: RawReturn = decode(action, body)?;
    if raw.value.as_deref().map(str::trim) == Some(TRUE) {
        return Ok(());
    }
    Err(Error::Decode(format!(
        "{action}: EC2 did not answer return=true"
    )))
}

// ----- the API -----------------------------------------------------------------

/// What publishing a `VMImage` as an AMI asks of EC2 (ADR-0162 Decision 9).
/// Held by the publish Job, under the publisher's own role.
#[async_trait]
pub trait Ec2ImageApi: Send + Sync {
    /// `ImportSnapshot`; returns the task ID. A retry with the same client
    /// token returns the same task.
    ///
    /// # Errors
    /// Typed per [`crate::error::classify`], or [`Error::Invalid`].
    async fn import_snapshot(&self, request: &ImportSnapshotRequest) -> Result<String>;

    /// Every import task, across pages. Used to adopt a task in flight by its
    /// tags after a restart.
    ///
    /// # Errors
    /// Any EC2 error.
    async fn import_snapshot_tasks(&self) -> Result<Vec<ImportSnapshotTask>>;

    /// One import task; `Ok(None)` when EC2 does not know it.
    ///
    /// # Errors
    /// Anything but not-found.
    async fn import_snapshot_task(&self, task_id: &str) -> Result<Option<ImportSnapshotTask>>;

    /// `CreateTags`.
    ///
    /// # Errors
    /// Any EC2 error, or [`Error::Invalid`].
    async fn create_tags(
        &self,
        resource_ids: &[String],
        tags: &BTreeMap<String, String>,
    ) -> Result<()>;

    /// `DescribeSnapshots` among our own by tag, across pages.
    ///
    /// # Errors
    /// Any EC2 error.
    async fn find_snapshots_by_tag(&self, key: &str, value: &str) -> Result<Vec<SnapshotInfo>>;

    /// `DescribeImages` among our own by tag, across pages: adoption of an
    /// AMI already published, and the wait for one to become `available`.
    ///
    /// # Errors
    /// Any EC2 error.
    async fn find_images_by_tag(&self, key: &str, value: &str) -> Result<Vec<ImageSummary>>;

    /// `DescribeImages` among our own with exactly this name: at most one,
    /// since AMI names are unique per account and region.
    ///
    /// # Errors
    /// Any EC2 error, or [`Error::Invalid`] for a name with a wildcard.
    async fn find_images_by_name(&self, name: &str) -> Result<Vec<ImageSummary>>;

    /// `RegisterImage`; returns the AMI ID. A name already in use is
    /// `InvalidAMIName.Duplicated`: the caller adopts the existing AMI.
    ///
    /// # Errors
    /// Typed per [`crate::error::classify`], or [`Error::Invalid`].
    async fn register_image(&self, request: &RegisterImageRequest) -> Result<String>;

    /// `DeregisterImage`; an AMI already gone is success.
    ///
    /// # Errors
    /// Anything but not-found.
    async fn deregister_image(&self, image_id: &str) -> Result<()>;

    /// `DeleteSnapshot`; a snapshot already gone is success. One an AMI still
    /// uses is refused by EC2 (`InvalidSnapshot.InUse`).
    ///
    /// # Errors
    /// Anything but not-found.
    async fn delete_snapshot(&self, snapshot_id: &str) -> Result<()>;
}

#[async_trait]
impl Ec2ImageApi for Ec2Client {
    async fn import_snapshot(&self, request: &ImportSnapshotRequest) -> Result<String> {
        let body = self.send(&import_snapshot(request)?).await?;
        parse_import_snapshot(&body)
    }

    async fn import_snapshot_tasks(&self) -> Result<Vec<ImportSnapshotTask>> {
        self.send_all_pages(
            &describe_import_snapshot_tasks(&[])?,
            parse_import_snapshot_tasks,
        )
        .await
    }

    async fn import_snapshot_task(&self, task_id: &str) -> Result<Option<ImportSnapshotTask>> {
        let request = describe_import_snapshot_tasks(&[task_id.to_string()])?;
        let body = match self.send(&request).await {
            Ok(body) => body,
            Err(e) if e.is_not_found() => return Ok(None),
            Err(e) if e.fault().is_some_and(|f| f.code == UNKNOWN_TASK_CODE) => return Ok(None),
            Err(e) => return Err(e),
        };
        Ok(parse_import_snapshot_tasks(&body)?
            .into_iter()
            .find(|t| t.task_id == task_id))
    }

    async fn create_tags(
        &self,
        resource_ids: &[String],
        tags: &BTreeMap<String, String>,
    ) -> Result<()> {
        let body = self.send(&create_tags(resource_ids, tags)?).await?;
        parse_return(ACTION_CREATE_TAGS, &body)
    }

    async fn find_snapshots_by_tag(&self, key: &str, value: &str) -> Result<Vec<SnapshotInfo>> {
        self.send_all_pages(
            &describe_snapshots_by_tag(key, value)?,
            parse_describe_snapshots,
        )
        .await
    }

    async fn find_images_by_tag(&self, key: &str, value: &str) -> Result<Vec<ImageSummary>> {
        self.send_all_pages(&describe_images_by_tag(key, value)?, parse_image_summaries)
            .await
    }

    async fn find_images_by_name(&self, name: &str) -> Result<Vec<ImageSummary>> {
        self.send_all_pages(&describe_images_by_name(name)?, parse_image_summaries)
            .await
    }

    async fn register_image(&self, request: &RegisterImageRequest) -> Result<String> {
        let body = self.send(&register_image(request)?).await?;
        parse_register_image(&body)
    }

    async fn deregister_image(&self, image_id: &str) -> Result<()> {
        match self.send(&deregister_image(image_id)?).await {
            Ok(body) => parse_return(ACTION_DEREGISTER_IMAGE, &body),
            Err(e) if e.is_not_found() => Ok(()),
            Err(e) => Err(e),
        }
    }

    async fn delete_snapshot(&self, snapshot_id: &str) -> Result<()> {
        match self.send(&delete_snapshot(snapshot_id)?).await {
            Ok(body) => parse_return(ACTION_DELETE_SNAPSHOT, &body),
            Err(e) if e.is_not_found() => Ok(()),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
#[path = "publish_tests.rs"]
mod publish_tests;
