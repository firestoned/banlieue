// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! An in-memory Lambda MicroVMs for unit tests (roadmap 25 phase B; the
//! counterpart of [`crate::fake::FakeEc2`]).
//!
//! It refuses what the service refuses (rules/testing.md, rule 1). Every
//! refusal is the fault the service answers, run through [`classify`], so
//! a reconciler sees the typed [`Error`] a real call produces. Each trait
//! method first builds the same request the real client builds, so a
//! request the client refuses before sending ([`Error::Invalid`]) is
//! refused here the same way; [`FakeLambdaMicrovms::run_microvm_unchecked`]
//! skips that, to show what the service itself answers.
//!
//! Measured in roadmap 25 phase 0, and reproduced:
//!
//! - **A reused client token with other parameters**:
//!   `ValidationException` (400), not EC2's `IdempotentParameterMismatch`.
//!   The same token and parameters return the same MicroVM, even once the
//!   quota is full.
//! - **A run hook payload over 4,096 characters** and a
//!   `maximumDurationInSeconds` outside 1 to 28,800: `ValidationException`.
//! - **An image named by its bare name**: `ValidationException` with
//!   "Invalid ARN format".
//! - **IDs** are `microvm-<uuid>`; the **endpoint** is a host without a
//!   scheme; the first image version is `1.0`.
//! - **An update while a build runs**, or while a version delete settles:
//!   `ValidationException` ("Cannot update MicroVM Image in its current
//!   state").
//! - **A version delete** leaves the image `UPDATING` for a while: another
//!   version delete or an image delete meanwhile is `ConflictException`
//!   ("already in state: UPDATING"). The fake settles it at the first
//!   [`LambdaMicrovmsApi::get_microvm_image`] after the delete, which still
//!   reports `UPDATING`; the next read reports `UPDATED`.
//! - **The last version** cannot be deleted: `ValidationException` ("This
//!   is the last version. Please delete the entire image"). Deleting the
//!   image takes its last version with it.
//! - **A MicroVM cannot be tagged** (only an image ARN can).
//!
//! From the API reference and the service model:
//!
//! - **Lifecycle**: a run is `PENDING`; [`FakeLambdaMicrovms::settle`]
//!   moves a MicroVM one step on (`PENDING` to `RUNNING`, `SUSPENDING` to
//!   `SUSPENDED`, a resumed `SUSPENDED` to `RUNNING`, `TERMINATING` to
//!   `TERMINATED`). A resume leaves it `SUSPENDED` until it settles (the
//!   service stays `SUSPENDED` while `/resume` runs).
//! - **Suspend** of a MicroVM that is neither `RUNNING` nor `SUSPENDED`, and
//!   **resume** of one that is neither `SUSPENDED` nor `RUNNING`:
//!   `ConflictException` (409). A suspend of a `SUSPENDED` one and a resume
//!   of a `RUNNING` one succeed and change nothing (measured 2026-12-09).
//! - **Terminate** is idempotent: an ending or ended MicroVM answers
//!   success; one the service no longer knows is `ResourceNotFoundException`
//!   (404), which [`LambdaMicrovmsApi::terminate_microvm`] reads as success.
//! - **The maximum duration**, suspended time included: once the clock
//!   ([`FakeLambdaMicrovms::advance`]) passes `startedAt` plus the
//!   duration, the MicroVM is `TERMINATING`, then `TERMINATED` at that time.
//!   A suspension longer than the idle policy's `suspendedDurationSeconds`
//!   ends it the same way. One of 0 ends an idle MicroVM instead of
//!   suspending it, with [`FAKE_IDLE_ENDED_REASON`] (measured).
//! - **A `/run` hook that fails** ([`FakeLambdaMicrovms::fail_run`]) takes
//!   a `PENDING` MicroVM to `TERMINATING` without reaching `RUNNING`.
//! - **The baseline-memory quota**, per architecture, over MicroVMs not
//!   ending: `ServiceQuotaExceededException` (402)
//!   ([`FakeLambdaMicrovms::set_memory_quota_mib`]). **No capacity**:
//!   `InsufficientCapacityException` (500).
//! - **Unknown IDs and images**: `ResourceNotFoundException` (404).
//! - **Throttling**: `ThrottlingException` (429) with an optional
//!   `retryAfterSeconds` ([`FakeLambdaMicrovms::throttle_next`]), counted
//!   toward [`LambdaMicrovmsApi::throttling_sustained`].
//! - **Image builds** run until a test calls
//!   [`FakeLambdaMicrovms::complete_build`] or
//!   [`FakeLambdaMicrovms::fail_build`]. 100 images and 50 versions per
//!   image: `ServiceQuotaExceededException`.
//!
//! Where nothing published says what the service does, the fake chooses,
//! and says so:
//!
//! - **A version that is not `SUCCESSFUL` and `ACTIVE`** refuses a run with
//!   `ValidationException`.
//! - **A name in use** on create: `ConflictException`.
//! - **A client token on an update** is honoured as on a create: the same
//!   token and body return the version it started (even while it builds),
//!   the same token with another body is `ValidationException`.
//! - **Deleting an image with more than one version**, or one that is
//!   building or settling: `ConflictException`. The publisher deletes all
//!   but the last version first, waiting for the image between deletes, so
//!   the stricter answer is the safe one to test against.
//! - **Versions after the first** are `2.0`, `3.0`, ...
//! - **The expiry's `stateReason`** is [`FAKE_EXPIRED_REASON`]; the
//!   service documents no reason code, so banlieue decides `Expired` from
//!   the times ([`crate::lambda_microvms::Microvm::reached_maximum_duration`]),
//!   never from this text.
//! - **The quota** counts `PENDING`, `RUNNING`, `SUSPENDING` and
//!   `SUSPENDED` MicroVMs (the guide names only running and suspended).
//! - **An unknown or recalled base image version** on create:
//!   `ResourceNotFoundException` and `ValidationException`.
//! - **A deleted version or image is gone at once** (no `DELETING`), and a
//!   MicroVM running a deleted version keeps running.
//! - **A terminated MicroVM** stays listed and readable until
//!   [`FakeLambdaMicrovms::forget`].
//! - **`ListMicrovms` by an unknown image**: `ResourceNotFoundException`.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use jiff::{SignedDuration, Timestamp};

use crate::error::{AwsFault, Error, Result, classify};
use crate::lambda_api::LambdaMicrovmsApi;
use crate::lambda_microvms::{
    self, Architecture, CreateMicrovmImageRequest, MAX_MAXIMUM_DURATION_SECONDS,
    MAX_RUN_HOOK_PAYLOAD_CHARS, MIN_MAXIMUM_DURATION_SECONDS, ManagedImageVersionStatus,
    ManagedMicrovmImageVersion, Microvm, MicrovmFilter, MicrovmImage, MicrovmImageConfig,
    MicrovmImageState, MicrovmImageVersion, MicrovmImageVersionState, MicrovmImageVersionStatus,
    MicrovmItem, MicrovmState, RunMicrovmRequest, UpdateMicrovmImageRequest, check_image_arn,
};
use crate::quotas::{ServiceQuota, get_service_quota};
use crate::retry::Throttling;

/// The first version of every image (measured).
pub const FIRST_IMAGE_VERSION: &str = "1.0";
/// The managed base image version the fake publishes from the start, as a
/// built version records it (the resolved `major.minor`).
pub const FAKE_BASE_VERSION: &str = "4.2";
/// The same base as the service lists it and takes it: the major alone. A
/// version built from it records [`FAKE_BASE_VERSION`].
pub const FAKE_BASE_MAJOR: &str = "4";
/// The fake's account, the documentation account.
pub const FAKE_ACCOUNT: &str = "111122223333";
/// The fake's `stateReason` for a MicroVM ended by its maximum duration.
/// Not the service's: it documents none.
pub const FAKE_EXPIRED_REASON: &str = "Maximum duration reached";
/// The service's own `stateReason` for a MicroVM that went idle with a
/// `suspendedDurationSeconds` of 0 (measured), long before its maximum
/// duration.
pub const FAKE_IDLE_ENDED_REASON: &str = "MicroVM exceeded maximum lifetime.";
/// The fake's `stateReason` for a suspension ended by the idle policy.
pub const FAKE_SUSPENDED_TOO_LONG_REASON: &str = "Suspended duration reached";
/// Images per region before `ServiceQuotaExceededException`.
pub const MAX_IMAGES: usize = 100;
/// Versions per image before `ServiceQuotaExceededException`.
pub const MAX_VERSIONS_PER_IMAGE: usize = 50;

const STATUS_BAD_REQUEST: u16 = 400;
const STATUS_PAYMENT_REQUIRED: u16 = 402;
const STATUS_NOT_FOUND: u16 = 404;
const STATUS_CONFLICT: u16 = 409;
const STATUS_TOO_MANY_REQUESTS: u16 = 429;
const STATUS_SERVER_ERROR: u16 = 500;
const VALIDATION: &str = "ValidationException";
const NOT_FOUND: &str = "ResourceNotFoundException";
const CONFLICT: &str = "ConflictException";
const QUOTA: &str = "ServiceQuotaExceededException";
const CAPACITY: &str = "InsufficientCapacityException";
const THROTTLED: &str = "ThrottlingException";
const FAKE_REQUEST_ID: &str = "fake-request";
const BASE_IMAGE_NAME: &str = "al2023-1";
const AWS_OWNED_ACCOUNT: &str = "aws";
const TOKEN_REUSED: &str = "The client token was already used with different parameters";
/// Measured text of an update refused while the image is busy.
const UPDATE_BUSY: &str = "Cannot update MicroVM Image in its current state";
/// Measured text of a delete refused while the image is updating.
const DELETE_BUSY: &str = "MicroVM Image is already in state: UPDATING";
/// Measured text of a refused delete of an image's last version.
const LAST_VERSION: &str = "This is the last version. Please delete the entire image";
/// `microvm-` and a UUID-shaped counter: `8-4-4-4-12` hex.
const ID_HEAD_HEX: usize = 8;
const ID_TAIL_HEX: usize = 12;

fn fault(status: u16, code: &str, message: &str) -> Error {
    classify(AwsFault::new(status, code, message, FAKE_REQUEST_ID))
}

fn validation(message: &str) -> Error {
    fault(STATUS_BAD_REQUEST, VALIDATION, message)
}

fn not_found(what: &str) -> Error {
    fault(STATUS_NOT_FOUND, NOT_FOUND, &format!("{what} not found"))
}

fn conflict(message: &str) -> Error {
    fault(STATUS_CONFLICT, CONFLICT, message)
}

fn add_seconds(at: Timestamp, seconds: u32) -> Timestamp {
    at.checked_add(SignedDuration::from_secs(i64::from(seconds)))
        .unwrap_or(Timestamp::MAX)
}

struct Vm {
    view: Microvm,
    architecture: Architecture,
    memory_mib: u64,
    /// Set by a resume: `SUSPENDED` until it settles, then `RUNNING`.
    resuming: bool,
    suspended_since: Option<Timestamp>,
    /// When it ended (terminate, expiry, a failed run): `terminatedAt` once
    /// `TERMINATED`.
    ended_at: Option<Timestamp>,
}

struct Image {
    view: MicrovmImage,
    versions: BTreeMap<String, MicrovmImageVersion>,
    /// Versions ever created, for the next version's number.
    created_versions: usize,
    /// A version delete is settling: `UPDATING` until the next read.
    settling: bool,
}

impl Image {
    /// A build is running or a version delete is settling.
    fn busy(&self) -> bool {
        matches!(
            self.view.state,
            MicrovmImageState::Creating | MicrovmImageState::Updating
        )
    }
}

struct State {
    region: String,
    now: Timestamp,
    next_id: u64,
    microvms: BTreeMap<String, Vm>,
    tokens: BTreeMap<String, (String, String)>,
    image_tokens: BTreeMap<String, (String, String)>,
    /// An update's client token: its fingerprint, the image and the version
    /// it started.
    update_tokens: BTreeMap<String, (String, String, String)>,
    images: BTreeMap<String, Image>,
    managed: Vec<ManagedMicrovmImageVersion>,
    memory_quota_mib: BTreeMap<String, u64>,
    short_of_capacity: bool,
    throttle: u32,
    throttle_retry_after: Option<Duration>,
    throttling: Throttling,
    service_quotas: BTreeMap<(String, String), f64>,
}

/// Moves `vm` to `TERMINATING`, ended at `at` for `reason`.
fn end(vm: &mut Vm, at: Timestamp, reason: &str) {
    vm.view.state = MicrovmState::Terminating;
    vm.view.state_reason = Some(reason.to_string());
    vm.ended_at = Some(at);
    vm.resuming = false;
}

impl State {
    fn base_image_arn(&self) -> String {
        format!(
            "arn:aws:lambda:{}:{AWS_OWNED_ACCOUNT}:microvm-image:{BASE_IMAGE_NAME}",
            self.region
        )
    }

    fn image_arn(&self, name: &str) -> String {
        format!(
            "arn:aws:lambda:{}:{FAKE_ACCOUNT}:microvm-image:{name}",
            self.region
        )
    }

    fn new_microvm_id(&mut self) -> String {
        self.next_id += 1;
        format!(
            "microvm-{:0head$x}-0000-4000-8000-{:0tail$x}",
            self.next_id,
            self.next_id,
            head = ID_HEAD_HEX,
            tail = ID_TAIL_HEX
        )
    }

    fn throttled(&mut self) -> Result<()> {
        if self.throttle == 0 {
            return Ok(());
        }
        self.throttle -= 1;
        self.throttling.record_throttled(Instant::now());
        Err(classify(
            AwsFault::new(
                STATUS_TOO_MANY_REQUESTS,
                THROTTLED,
                "Rate exceeded",
                FAKE_REQUEST_ID,
            )
            .with_retry_after(self.throttle_retry_after),
        ))
    }

    /// Ends every MicroVM the clock has passed: its maximum duration, or a
    /// suspension longer than its idle policy allows.
    fn tick(&mut self) {
        let now = self.now;
        for vm in self.microvms.values_mut() {
            if vm.view.state.is_ending() {
                continue;
            }
            if let Some(expires) = vm.view.expires_at()
                && now >= expires
            {
                end(vm, expires, FAKE_EXPIRED_REASON);
                continue;
            }
            if vm.view.state != MicrovmState::Suspended || vm.resuming {
                continue;
            }
            let limit = vm
                .view
                .idle_policy
                .as_ref()
                .map(|p| p.suspended_duration_seconds);
            if let (Some(since), Some(limit)) = (vm.suspended_since, limit) {
                let deadline = add_seconds(since, limit);
                if now >= deadline {
                    end(vm, deadline, FAKE_SUSPENDED_TOO_LONG_REASON);
                }
            }
        }
    }

    fn vm(&mut self, id: &str) -> Result<&mut Vm> {
        self.microvms
            .get_mut(id)
            .ok_or_else(|| not_found(&format!("MicroVM {id}")))
    }

    fn image(&self, arn: &str) -> Result<&Image> {
        self.images
            .get(arn)
            .ok_or_else(|| not_found(&format!("image {arn}")))
    }

    fn image_mut(&mut self, arn: &str) -> Result<&mut Image> {
        self.images
            .get_mut(arn)
            .ok_or_else(|| not_found(&format!("image {arn}")))
    }

    fn live_memory_mib(&self, architecture: &Architecture) -> u64 {
        self.microvms
            .values()
            .filter(|vm| !vm.view.state.is_ending() && &vm.architecture == architecture)
            .map(|vm| vm.memory_mib)
            .sum()
    }

    /// The service's own checks on a run, then the launch.
    fn run(&mut self, request: &RunMicrovmRequest) -> Result<Microvm> {
        self.throttled()?;
        self.tick();
        if check_image_arn(&request.image_arn).is_err() {
            return Err(validation("Invalid ARN format"));
        }
        let chars = request
            .run_hook_payload
            .as_ref()
            .map_or(0, |p| p.chars().count());
        if chars > MAX_RUN_HOOK_PAYLOAD_CHARS {
            return Err(validation(&format!(
                "runHookPayload must have length less than or equal to {MAX_RUN_HOOK_PAYLOAD_CHARS}"
            )));
        }
        if !(MIN_MAXIMUM_DURATION_SECONDS..=MAX_MAXIMUM_DURATION_SECONDS)
            .contains(&request.maximum_duration_seconds)
        {
            return Err(validation("maximumDurationInSeconds is out of range"));
        }
        let fingerprint = request.body()?;
        if let Some((seen, id)) = self.tokens.get(&request.client_token) {
            if *seen != fingerprint {
                return Err(validation(TOKEN_REUSED));
            }
            let id = id.clone();
            return Ok(self.vm(&id)?.view.clone());
        }
        let image = self.image(&request.image_arn)?;
        let version_name = match &request.image_version {
            Some(v) => v.clone(),
            None => image
                .view
                .latest_active_image_version
                .clone()
                .ok_or_else(|| validation("The image has no active version"))?,
        };
        let version = image
            .versions
            .get(&version_name)
            .ok_or_else(|| not_found(&format!("image version {version_name}")))?;
        if !version.is_runnable() {
            return Err(validation(&format!(
                "image version {version_name} is not SUCCESSFUL and ACTIVE"
            )));
        }
        let architecture = version
            .architectures
            .first()
            .cloned()
            .unwrap_or(Architecture::Arm64);
        let memory_mib = u64::from(version.minimum_memory_mib.unwrap_or_default());
        let image_arn = image.view.image_arn.clone();
        if self.short_of_capacity {
            return Err(fault(
                STATUS_SERVER_ERROR,
                CAPACITY,
                "Insufficient capacity",
            ));
        }
        if let Some(quota) = self.memory_quota_mib.get(architecture.as_str())
            && self.live_memory_mib(&architecture) + memory_mib > *quota
        {
            return Err(fault(
                STATUS_PAYMENT_REQUIRED,
                QUOTA,
                "Baseline memory quota exceeded",
            ));
        }
        let id = self.new_microvm_id();
        let view = Microvm {
            microvm_id: id.clone(),
            state: MicrovmState::Pending,
            state_reason: None,
            endpoint: format!("{id}.lambda-microvm.{}.on.aws", self.region),
            image_arn,
            image_version: version_name,
            execution_role_arn: request.execution_role_arn.clone(),
            idle_policy: request.idle_policy.clone(),
            maximum_duration_seconds: request.maximum_duration_seconds,
            started_at: Some(self.now),
            terminated_at: None,
            kms_key_identifier: request.kms_key_identifier.clone(),
            ingress_network_connectors: request.ingress_network_connectors.clone(),
            egress_network_connectors: request.egress_network_connectors.clone(),
        };
        self.microvms.insert(
            id.clone(),
            Vm {
                view: view.clone(),
                architecture,
                memory_mib,
                resuming: false,
                suspended_since: None,
                ended_at: None,
            },
        );
        self.tokens
            .insert(request.client_token.clone(), (fingerprint, id));
        Ok(view)
    }

    fn check_base(&self, config: &MicrovmImageConfig) -> Result<()> {
        if config.base_image_arn != self.base_image_arn() {
            return Err(not_found(&format!("base image {}", config.base_image_arn)));
        }
        let Some(version) = &config.base_image_version else {
            return Ok(());
        };
        let known = self
            .managed
            .iter()
            .find(|v| &v.image_version == version)
            .ok_or_else(|| not_found(&format!("base image version {version}")))?;
        if known.status == Some(ManagedImageVersionStatus::Recalled) {
            return Err(validation(&format!(
                "base image version {version} is recalled"
            )));
        }
        Ok(())
    }

    fn new_version(
        &self,
        arn: &str,
        name: &str,
        config: &MicrovmImageConfig,
    ) -> MicrovmImageVersion {
        MicrovmImageVersion {
            image_arn: arn.to_string(),
            image_version: name.to_string(),
            state: MicrovmImageVersionState::Pending,
            status: Some(MicrovmImageVersionStatus::Active),
            state_reason: None,
            base_image_arn: config.base_image_arn.clone(),
            base_image_version: config
                .base_image_version
                .as_deref()
                .map(|v| {
                    if v == FAKE_BASE_MAJOR {
                        FAKE_BASE_VERSION
                    } else {
                        v
                    }
                })
                .map(str::to_string),
            build_role_arn: config.build_role_arn.clone(),
            minimum_memory_mib: config.minimum_memory_mib,
            architectures: config.architecture.iter().cloned().collect(),
            created_at: Some(self.now),
            updated_at: None,
            tags: BTreeMap::new(),
        }
    }
}

/// An in-memory Lambda MicroVMs for one region.
pub struct FakeLambdaMicrovms {
    state: Mutex<State>,
}

impl FakeLambdaMicrovms {
    /// An empty account in `region`, whose managed base image
    /// (`al2023-1`) has the version [`FAKE_BASE_VERSION`], `AVAILABLE`, on
    /// both architectures. No quota is set; the clock starts at the Unix
    /// epoch.
    #[must_use]
    pub fn new(region: &str) -> Self {
        let mut state = State {
            region: region.to_string(),
            now: Timestamp::UNIX_EPOCH,
            next_id: 0,
            microvms: BTreeMap::new(),
            tokens: BTreeMap::new(),
            image_tokens: BTreeMap::new(),
            update_tokens: BTreeMap::new(),
            images: BTreeMap::new(),
            managed: Vec::new(),
            memory_quota_mib: BTreeMap::new(),
            short_of_capacity: false,
            throttle: 0,
            throttle_retry_after: None,
            throttling: Throttling::default(),
            service_quotas: BTreeMap::new(),
        };
        state.managed.push(ManagedMicrovmImageVersion {
            image_arn: state.base_image_arn(),
            image_version: FAKE_BASE_MAJOR.to_string(),
            status: Some(ManagedImageVersionStatus::Available),
            architectures: vec![Architecture::Arm64, Architecture::X86_64],
            created_at: Some(Timestamp::UNIX_EPOCH),
            updated_at: None,
        });
        state.managed.push(ManagedMicrovmImageVersion {
            image_arn: state.base_image_arn(),
            image_version: FAKE_BASE_VERSION.to_string(),
            status: Some(ManagedImageVersionStatus::Available),
            architectures: vec![Architecture::Arm64, Architecture::X86_64],
            created_at: Some(Timestamp::UNIX_EPOCH),
            updated_at: None,
        });
        Self {
            state: Mutex::new(state),
        }
    }

    /// [`Self::new`] in `ca-central-1`, the region phase 0 measured.
    #[must_use]
    pub fn ca_central_1() -> Self {
        Self::new("ca-central-1")
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The managed base image's ARN in this region.
    #[must_use]
    pub fn base_image_arn(&self) -> String {
        self.lock().base_image_arn()
    }

    /// The fake's clock.
    #[must_use]
    pub fn now(&self) -> Timestamp {
        self.lock().now
    }

    /// Moves the clock on by `by`, ending every MicroVM whose maximum
    /// duration (or suspended duration) has passed.
    pub fn advance(&self, by: Duration) {
        let mut s = self.lock();
        let by = SignedDuration::try_from(by).unwrap_or(SignedDuration::MAX);
        s.now = s.now.checked_add(by).unwrap_or(Timestamp::MAX);
        s.tick();
    }

    /// Registers a built image `name` with version [`FIRST_IMAGE_VERSION`],
    /// `SUCCESSFUL` and `ACTIVE`, of `minimum_memory_mib` on
    /// `architecture`; returns its ARN.
    pub fn add_image(
        &self,
        name: &str,
        minimum_memory_mib: u32,
        architecture: Architecture,
    ) -> String {
        let mut s = self.lock();
        let arn = s.image_arn(name);
        let config = MicrovmImageConfig {
            base_image_arn: s.base_image_arn(),
            base_image_version: Some(FAKE_BASE_VERSION.to_string()),
            architecture: Some(architecture),
            minimum_memory_mib: Some(minimum_memory_mib),
            ..MicrovmImageConfig::default()
        };
        let mut version = s.new_version(&arn, FIRST_IMAGE_VERSION, &config);
        version.state = MicrovmImageVersionState::Successful;
        let image = Image {
            view: MicrovmImage {
                name: name.to_string(),
                image_arn: arn.clone(),
                state: MicrovmImageState::Created,
                latest_active_image_version: Some(FIRST_IMAGE_VERSION.to_string()),
                latest_failed_image_version: None,
                image_version: None,
                created_at: Some(s.now),
                updated_at: None,
                tags: BTreeMap::new(),
            },
            versions: BTreeMap::from([(FIRST_IMAGE_VERSION.to_string(), version)]),
            created_versions: 1,
            settling: false,
        };
        s.images.insert(arn.clone(), image);
        arn
    }

    /// Publishes (or replaces) a managed base image version.
    pub fn add_managed_version(
        &self,
        version: &str,
        status: ManagedImageVersionStatus,
        architectures: &[Architecture],
    ) {
        let mut s = self.lock();
        let image_arn = s.base_image_arn();
        let now = s.now;
        s.managed.retain(|v| v.image_version != version);
        s.managed.push(ManagedMicrovmImageVersion {
            image_arn,
            image_version: version.to_string(),
            status: Some(status),
            architectures: architectures.to_vec(),
            created_at: Some(now),
            updated_at: None,
        });
    }

    fn finish_build(&self, image_arn: &str, version: &str, failure: Option<&str>) {
        let mut s = self.lock();
        let now = s.now;
        let Some(image) = s.images.get_mut(image_arn) else {
            return;
        };
        let Some(v) = image.versions.get_mut(version) else {
            return;
        };
        v.updated_at = Some(now);
        let first = image.view.state == MicrovmImageState::Creating;
        image.view.updated_at = Some(now);
        let Some(reason) = failure else {
            v.state = MicrovmImageVersionState::Successful;
            image.view.latest_active_image_version = Some(version.to_string());
            image.view.state = if first {
                MicrovmImageState::Created
            } else {
                MicrovmImageState::Updated
            };
            return;
        };
        v.state = MicrovmImageVersionState::Failed;
        v.state_reason = Some(reason.to_string());
        image.view.latest_failed_image_version = Some(version.to_string());
        image.view.state = if first {
            MicrovmImageState::CreateFailed
        } else {
            MicrovmImageState::UpdateFailed
        };
    }

    /// The build of `image_arn`'s `version` succeeds.
    pub fn complete_build(&self, image_arn: &str, version: &str) {
        self.finish_build(image_arn, version, None);
    }

    /// The build of `image_arn`'s `version` fails for `reason` (a
    /// `stateReason` such as `CONTAINER_BUILD_FAILED`).
    pub fn fail_build(&self, image_arn: &str, version: &str, reason: &str) {
        self.finish_build(image_arn, version, Some(reason));
    }

    /// Moves `microvm_id` one step on: `PENDING` to `RUNNING`,
    /// `SUSPENDING` to `SUSPENDED`, a resumed `SUSPENDED` to `RUNNING`,
    /// `TERMINATING` to `TERMINATED`. Anything else stays.
    pub fn settle(&self, microvm_id: &str) {
        let mut s = self.lock();
        let now = s.now;
        let Some(vm) = s.microvms.get_mut(microvm_id) else {
            return;
        };
        match vm.view.state {
            MicrovmState::Pending => vm.view.state = MicrovmState::Running,
            MicrovmState::Suspending => {
                vm.view.state = MicrovmState::Suspended;
                vm.suspended_since = Some(now);
            }
            MicrovmState::Suspended if vm.resuming => {
                vm.view.state = MicrovmState::Running;
                vm.resuming = false;
                vm.suspended_since = None;
            }
            MicrovmState::Terminating => {
                vm.view.state = MicrovmState::Terminated;
                vm.view.terminated_at = Some(vm.ended_at.unwrap_or(now));
            }
            _ => {}
        }
        s.tick();
    }

    /// The `/run` hook of a `PENDING` MicroVM fails: it goes to
    /// `TERMINATING` with `reason`, never having been `RUNNING`.
    pub fn fail_run(&self, microvm_id: &str, reason: &str) {
        let mut s = self.lock();
        let now = s.now;
        if let Some(vm) = s.microvms.get_mut(microvm_id)
            && vm.view.state == MicrovmState::Pending
        {
            end(vm, now, reason);
        }
    }

    /// The idle policy suspends a `RUNNING` MicroVM (no traffic for
    /// `maxIdleDurationSeconds`), or ends it when its
    /// `suspendedDurationSeconds` is 0.
    ///
    /// # Errors
    /// [`Error::Invalid`] when it is unknown, not running, or has no idle
    /// policy: the service would never do it.
    pub fn idle_suspend(&self, microvm_id: &str) -> Result<()> {
        let mut s = self.lock();
        let now = s.now;
        let vm = s
            .microvms
            .get_mut(microvm_id)
            .ok_or_else(|| Error::Invalid(format!("no MicroVM {microvm_id}")))?;
        let not_idle =
            || Error::Invalid(format!("{microvm_id} has no idle policy or is not running"));
        let suspended_for = vm
            .view
            .idle_policy
            .as_ref()
            .map(|p| p.suspended_duration_seconds)
            .ok_or_else(not_idle)?;
        if vm.view.state != MicrovmState::Running {
            return Err(not_idle());
        }
        if suspended_for == 0 {
            end(vm, now, FAKE_IDLE_ENDED_REASON);
            return Ok(());
        }
        vm.view.state = MicrovmState::Suspending;
        Ok(())
    }

    /// Traffic resumes a `SUSPENDED` MicroVM whose idle policy has
    /// `autoResumeEnabled`.
    ///
    /// # Errors
    /// [`Error::Invalid`] when it is unknown, not suspended, or auto-resume
    /// is off.
    pub fn traffic_resume(&self, microvm_id: &str) -> Result<()> {
        let mut s = self.lock();
        let vm = s
            .microvms
            .get_mut(microvm_id)
            .ok_or_else(|| Error::Invalid(format!("no MicroVM {microvm_id}")))?;
        let auto = vm
            .view
            .idle_policy
            .as_ref()
            .is_some_and(|p| p.auto_resume_enabled);
        if !auto || vm.view.state != MicrovmState::Suspended {
            return Err(Error::Invalid(format!(
                "{microvm_id} does not auto-resume or is not suspended"
            )));
        }
        vm.resuming = true;
        Ok(())
    }

    /// The service drops `microvm_id`: reads answer not-found from now on.
    pub fn forget(&self, microvm_id: &str) {
        self.lock().microvms.remove(microvm_id);
    }

    /// The baseline-memory quota for `architecture`, in MiB.
    pub fn set_memory_quota_mib(&self, architecture: Architecture, mib: u64) {
        self.lock()
            .memory_quota_mib
            .insert(architecture.as_str().to_string(), mib);
    }

    /// Whether runs fail for lack of capacity.
    pub fn set_insufficient_capacity(&self, short: bool) {
        self.lock().short_of_capacity = short;
    }

    /// The next `calls` calls of any method answer `ThrottlingException`,
    /// with `retry_after` as `retryAfterSeconds`.
    pub fn throttle_next(&self, calls: u32, retry_after: Option<Duration>) {
        let mut s = self.lock();
        s.throttle = calls;
        s.throttle_retry_after = retry_after;
    }

    /// Forgets counted throttles, as the window passing would.
    pub fn reset_throttling(&self) {
        self.lock().throttling.clear();
    }

    /// Sets a Service Quotas value.
    pub fn set_service_quota(&self, service_code: &str, quota_code: &str, value: f64) {
        self.lock()
            .service_quotas
            .insert((service_code.to_string(), quota_code.to_string()), value);
    }

    /// The state of `microvm_id`, without a read; `None` when unknown.
    #[must_use]
    pub fn peek_state(&self, microvm_id: &str) -> Option<MicrovmState> {
        self.lock()
            .microvms
            .get(microvm_id)
            .map(|vm| vm.view.state.clone())
    }

    /// MicroVMs the fake knows, ended ones included.
    #[must_use]
    pub fn microvm_count(&self) -> usize {
        self.lock().microvms.len()
    }

    /// `RunMicrovm` as the service sees it, without the client's own
    /// checks: what the service refuses, it refuses with its fault.
    ///
    /// # Errors
    /// The service's typed errors.
    pub fn run_microvm_unchecked(&self, request: &RunMicrovmRequest) -> Result<Microvm> {
        self.lock().run(request)
    }

    /// The lock, after throttling and the clock have had their say.
    fn gate(&self) -> Result<MutexGuard<'_, State>> {
        let mut s = self.lock();
        s.throttled()?;
        s.tick();
        Ok(s)
    }

    fn microvm_call(
        &self,
        microvm_id: &str,
        call: impl FnOnce(&mut Vm) -> Result<()>,
    ) -> Result<()> {
        let mut s = self.gate()?;
        call(s.vm(microvm_id)?)
    }
}

#[async_trait]
impl LambdaMicrovmsApi for FakeLambdaMicrovms {
    async fn run_microvm(&self, request: &RunMicrovmRequest) -> Result<Microvm> {
        lambda_microvms::run_microvm(request)?;
        self.run_microvm_unchecked(request)
    }

    async fn get_microvm(&self, microvm_id: &str) -> Result<Option<Microvm>> {
        lambda_microvms::get_microvm(microvm_id)?;
        let s = self.gate()?;
        Ok(s.microvms.get(microvm_id).map(|vm| vm.view.clone()))
    }

    async fn list_microvms(&self, filter: &MicrovmFilter) -> Result<Vec<MicrovmItem>> {
        lambda_microvms::list_microvms(filter, None)?;
        let s = self.gate()?;
        if let Some(arn) = &filter.image_arn {
            s.image(arn)?;
        }
        Ok(s.microvms
            .values()
            .filter(|vm| {
                filter
                    .image_arn
                    .as_ref()
                    .is_none_or(|a| *a == vm.view.image_arn)
                    && filter
                        .image_version
                        .as_ref()
                        .is_none_or(|v| *v == vm.view.image_version)
            })
            .map(|vm| MicrovmItem {
                microvm_id: vm.view.microvm_id.clone(),
                state: vm.view.state.clone(),
                image_arn: vm.view.image_arn.clone(),
                image_version: vm.view.image_version.clone(),
                started_at: vm.view.started_at,
            })
            .collect())
    }

    async fn suspend_microvm(&self, microvm_id: &str) -> Result<()> {
        lambda_microvms::suspend_microvm(microvm_id)?;
        self.microvm_call(microvm_id, |vm| {
            if vm.view.state == MicrovmState::Suspended {
                return Ok(());
            }
            if vm.view.state != MicrovmState::Running {
                return Err(conflict(&format!(
                    "MicroVM is {}, not RUNNING",
                    vm.view.state
                )));
            }
            vm.view.state = MicrovmState::Suspending;
            Ok(())
        })
    }

    async fn resume_microvm(&self, microvm_id: &str) -> Result<()> {
        lambda_microvms::resume_microvm(microvm_id)?;
        self.microvm_call(microvm_id, |vm| {
            if vm.view.state == MicrovmState::Running {
                return Ok(());
            }
            if vm.view.state != MicrovmState::Suspended {
                return Err(conflict(&format!(
                    "MicroVM is {}, not SUSPENDED",
                    vm.view.state
                )));
            }
            vm.resuming = true;
            Ok(())
        })
    }

    async fn terminate_microvm(&self, microvm_id: &str) -> Result<()> {
        lambda_microvms::terminate_microvm(microvm_id)?;
        let mut s = self.gate()?;
        let now = s.now;
        // ResourceNotFoundException for one already gone: gone is done.
        let Some(vm) = s.microvms.get_mut(microvm_id) else {
            return Ok(());
        };
        if !vm.view.state.is_ending() {
            vm.view.state = MicrovmState::Terminating;
            vm.ended_at = Some(now);
            vm.resuming = false;
        }
        Ok(())
    }

    async fn list_microvm_images(&self, name_filter: Option<&str>) -> Result<Vec<MicrovmImage>> {
        lambda_microvms::list_microvm_images(name_filter, None)?;
        let s = self.gate()?;
        Ok(s.images
            .values()
            .filter(|i| name_filter.is_none_or(|f| i.view.name.contains(f)))
            .map(|i| i.view.clone())
            .collect())
    }

    async fn list_managed_microvm_image_versions(
        &self,
        base_image_arn: &str,
    ) -> Result<Vec<ManagedMicrovmImageVersion>> {
        lambda_microvms::list_managed_microvm_image_versions(base_image_arn, None)?;
        let s = self.gate()?;
        if base_image_arn != s.base_image_arn() {
            return Err(not_found(&format!("base image {base_image_arn}")));
        }
        Ok(s.managed.clone())
    }

    async fn create_microvm_image(
        &self,
        request: &CreateMicrovmImageRequest,
    ) -> Result<MicrovmImage> {
        let fingerprint = lambda_microvms::create_microvm_image(request)?
            .body
            .unwrap_or_default();
        let mut s = self.gate()?;
        if let Some(token) = &request.config.client_token
            && let Some((seen, arn)) = s.image_tokens.get(token)
        {
            if *seen != fingerprint {
                return Err(validation(TOKEN_REUSED));
            }
            let arn = arn.clone();
            return Ok(s.image(&arn)?.view.clone());
        }
        let arn = s.image_arn(&request.name);
        if s.images.contains_key(&arn) {
            return Err(conflict(&format!("image {} already exists", request.name)));
        }
        if s.images.len() >= MAX_IMAGES {
            return Err(fault(STATUS_PAYMENT_REQUIRED, QUOTA, "Too many images"));
        }
        s.check_base(&request.config)?;
        let version = s.new_version(&arn, FIRST_IMAGE_VERSION, &request.config);
        let view = MicrovmImage {
            name: request.name.clone(),
            image_arn: arn.clone(),
            state: MicrovmImageState::Creating,
            latest_active_image_version: None,
            latest_failed_image_version: None,
            image_version: None,
            created_at: Some(s.now),
            updated_at: None,
            tags: request.tags.clone(),
        };
        s.images.insert(
            arn.clone(),
            Image {
                view: view.clone(),
                versions: BTreeMap::from([(FIRST_IMAGE_VERSION.to_string(), version)]),
                created_versions: 1,
                settling: false,
            },
        );
        if let Some(token) = &request.config.client_token {
            s.image_tokens.insert(token.clone(), (fingerprint, arn));
        }
        Ok(MicrovmImage {
            image_version: Some(FIRST_IMAGE_VERSION.to_string()),
            ..view
        })
    }

    async fn update_microvm_image(
        &self,
        request: &UpdateMicrovmImageRequest,
    ) -> Result<MicrovmImage> {
        let body = lambda_microvms::update_microvm_image(request)?
            .body
            .unwrap_or_default();
        let fingerprint = format!("{} {body}", request.image_arn);
        let mut s = self.gate()?;
        if let Some(token) = &request.config.client_token
            && let Some((seen, arn, version)) = s.update_tokens.get(token)
        {
            if *seen != fingerprint {
                return Err(validation(TOKEN_REUSED));
            }
            let version = version.clone();
            let arn = arn.clone();
            return Ok(MicrovmImage {
                image_version: Some(version),
                ..s.image(&arn)?.view.clone()
            });
        }
        let image = s.image(&request.image_arn)?;
        if image.busy() {
            return Err(validation(UPDATE_BUSY));
        }
        if image.versions.len() >= MAX_VERSIONS_PER_IMAGE {
            return Err(fault(STATUS_PAYMENT_REQUIRED, QUOTA, "Too many versions"));
        }
        let number = image.created_versions + 1;
        s.check_base(&request.config)?;
        let name = format!("{number}.0");
        let version = s.new_version(&request.image_arn, &name, &request.config);
        let now = s.now;
        let image = s.image_mut(&request.image_arn)?;
        image.created_versions = number;
        image.versions.insert(name.clone(), version);
        image.view.state = MicrovmImageState::Updating;
        image.view.updated_at = Some(now);
        let view = MicrovmImage {
            image_version: Some(name.clone()),
            ..image.view.clone()
        };
        if let Some(token) = &request.config.client_token {
            s.update_tokens.insert(
                token.clone(),
                (fingerprint, request.image_arn.clone(), name),
            );
        }
        Ok(view)
    }

    async fn get_microvm_image(&self, image_arn: &str) -> Result<Option<MicrovmImage>> {
        lambda_microvms::get_microvm_image(image_arn)?;
        let mut s = self.gate()?;
        let Some(image) = s.images.get_mut(image_arn) else {
            return Ok(None);
        };
        let view = image.view.clone();
        if image.settling {
            image.settling = false;
            image.view.state = MicrovmImageState::Updated;
        }
        Ok(Some(view))
    }

    async fn get_microvm_image_version(
        &self,
        image_arn: &str,
        image_version: &str,
    ) -> Result<Option<MicrovmImageVersion>> {
        lambda_microvms::get_microvm_image_version(image_arn, image_version)?;
        let s = self.gate()?;
        Ok(s.images
            .get(image_arn)
            .and_then(|i| i.versions.get(image_version))
            .cloned())
    }

    async fn list_microvm_image_versions(
        &self,
        image_arn: &str,
    ) -> Result<Vec<MicrovmImageVersion>> {
        lambda_microvms::list_microvm_image_versions(image_arn, None)?;
        let s = self.gate()?;
        Ok(s.image(image_arn)?.versions.values().cloned().collect())
    }

    async fn delete_microvm_image_version(
        &self,
        image_arn: &str,
        image_version: &str,
    ) -> Result<()> {
        lambda_microvms::delete_microvm_image_version(image_arn, image_version)?;
        let mut s = self.gate()?;
        // ResourceNotFoundException for one already gone: gone is done.
        let now = s.now;
        let Some(image) = s.images.get_mut(image_arn) else {
            return Ok(());
        };
        if !image.versions.contains_key(image_version) {
            return Ok(());
        }
        if image.busy() {
            return Err(conflict(DELETE_BUSY));
        }
        if image.versions.len() == 1 {
            return Err(validation(LAST_VERSION));
        }
        image.versions.remove(image_version);
        image.view.state = MicrovmImageState::Updating;
        image.view.updated_at = Some(now);
        image.settling = true;
        image.view.latest_active_image_version = image
            .versions
            .values()
            .filter(|v| v.is_runnable())
            .map(|v| v.image_version.clone())
            .next_back();
        Ok(())
    }

    async fn delete_microvm_image(&self, image_arn: &str) -> Result<()> {
        lambda_microvms::delete_microvm_image(image_arn)?;
        let mut s = self.gate()?;
        let Some(image) = s.images.get(image_arn) else {
            return Ok(());
        };
        if image.busy() {
            return Err(conflict(DELETE_BUSY));
        }
        if image.versions.len() > 1 {
            return Err(conflict(
                "The image has more than one version: delete all but the last first",
            ));
        }
        s.images.remove(image_arn);
        Ok(())
    }

    async fn tag_resource(&self, image_arn: &str, tags: &BTreeMap<String, String>) -> Result<()> {
        lambda_microvms::tag_resource(image_arn, tags)?;
        let mut s = self.gate()?;
        let image = s.image_mut(image_arn)?;
        image
            .view
            .tags
            .extend(tags.iter().map(|(k, v)| (k.clone(), v.clone())));
        Ok(())
    }

    async fn untag_resource(&self, image_arn: &str, keys: &[String]) -> Result<()> {
        lambda_microvms::untag_resource(image_arn, keys)?;
        let mut s = self.gate()?;
        let image = s.image_mut(image_arn)?;
        for key in keys {
            image.view.tags.remove(key);
        }
        Ok(())
    }

    async fn list_tags(&self, image_arn: &str) -> Result<BTreeMap<String, String>> {
        lambda_microvms::list_tags(image_arn)?;
        let s = self.gate()?;
        Ok(s.image(image_arn)?.view.tags.clone())
    }

    async fn service_quota(
        &self,
        service_code: &str,
        quota_code: &str,
    ) -> Result<Option<ServiceQuota>> {
        get_service_quota(service_code, quota_code)?;
        let s = self.gate()?;
        Ok(s.service_quotas
            .get(&(service_code.to_string(), quota_code.to_string()))
            .map(|value| ServiceQuota {
                service_code: service_code.to_string(),
                quota_code: quota_code.to_string(),
                quota_name: format!("{service_code} {quota_code}"),
                value: *value,
            }))
    }

    fn throttling_sustained(&self) -> bool {
        self.lock().throttling.is_sustained(Instant::now())
    }
}

#[cfg(test)]
#[path = "fake_lambda_microvms_tests.rs"]
mod fake_lambda_microvms_tests;
