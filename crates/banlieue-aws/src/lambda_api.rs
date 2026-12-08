// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The Lambda MicroVMs interface the provider and the publisher depend on
//! (ADR-0169 Decisions 3, 5, 6 and 7; roadmap 25 phase B).
//!
//! Reconcilers take `Arc<dyn LambdaMicrovmsApi>` so unit tests substitute
//! [`FakeLambdaMicrovms`](crate::fake_lambda_microvms::FakeLambdaMicrovms),
//! which refuses what the service refuses. Nothing blocks on a state
//! change: a run, suspend, resume or terminate returns at once and the
//! provider observes the state on its next reconcile (the service has no
//! watch).
//!
//! What "gone" means is decided here, once: a `GetMicrovm`, image or
//! version read that answers `ResourceNotFoundException` is `Ok(None)`; a
//! terminate or delete of something the service no longer knows is
//! success, as the service documents those calls idempotent.
//!
//! There is no method for `CreateMicrovmAuthToken` or
//! `CreateMicrovmShellAuthToken`: banlieue never mints a token into a
//! MicroVM (ADR-0168 Decision 3, ADR-0169 Decision 7).

use std::collections::BTreeMap;

use async_trait::async_trait;

use crate::error::Result;
use crate::lambda_microvms::{
    CreateMicrovmImageRequest, ManagedMicrovmImageVersion, Microvm, MicrovmFilter, MicrovmImage,
    MicrovmImageVersion, MicrovmItem, RunMicrovmRequest, UpdateMicrovmImageRequest,
};
use crate::quotas::ServiceQuota;

/// Everything banlieue's Lambda MicroVMs provider and its publish Job ask
/// of the service.
#[async_trait]
pub trait LambdaMicrovmsApi: Send + Sync {
    /// `RunMicrovm`: launches one MicroVM and returns it (`PENDING`). A
    /// retry with the same client token and parameters returns the same
    /// MicroVM; the same token with other parameters is refused.
    ///
    /// # Errors
    /// [`crate::Error::Invalid`] per [`RunMicrovmRequest::validate`] before
    /// anything is sent; the service's typed errors: quota
    /// ([`crate::Error::QuotaExceeded`]), no capacity
    /// ([`crate::Error::InsufficientCapacity`]), a reused token with other
    /// parameters or a refused field ([`crate::Error::InvalidRequest`]), an
    /// unknown image ([`crate::Error::NotFound`]), policy, throttling.
    async fn run_microvm(&self, request: &RunMicrovmRequest) -> Result<Microvm>;

    /// `GetMicrovm` by the recorded ID; `Ok(None)` when the service no
    /// longer knows it (terminated and gone, ADR-0169 Decision 3).
    ///
    /// # Errors
    /// Anything but not-found.
    async fn get_microvm(&self, microvm_id: &str) -> Result<Option<Microvm>>;

    /// `ListMicrovms`, every page: the sweep (by each of the `Provider`'s
    /// images) and the capacity count (unfiltered), ADR-0169 Decision 6.
    /// Terminated MicroVMs are listed too while the service keeps them.
    ///
    /// # Errors
    /// [`crate::Error::Invalid`] for a bad filter; any service error.
    async fn list_microvms(&self, filter: &MicrovmFilter) -> Result<Vec<MicrovmItem>>;

    /// `SuspendMicrovm`. The MicroVM must be `RUNNING`.
    ///
    /// # Errors
    /// [`crate::Error::Conflict`] when it is not running; not-found; any
    /// service error.
    async fn suspend_microvm(&self, microvm_id: &str) -> Result<()>;

    /// `ResumeMicrovm`. The MicroVM must be `SUSPENDED`.
    ///
    /// # Errors
    /// [`crate::Error::Conflict`] when it is not suspended; not-found; any
    /// service error.
    async fn resume_microvm(&self, microvm_id: &str) -> Result<()>;

    /// `TerminateMicrovm`. Idempotent: terminating one that is ending,
    /// ended or gone is success.
    ///
    /// # Errors
    /// Any service error but not-found.
    async fn terminate_microvm(&self, microvm_id: &str) -> Result<()>;

    /// `ListMicrovmImages`, every page, optionally by a name substring.
    ///
    /// # Errors
    /// Any service error.
    async fn list_microvm_images(&self, name_filter: Option<&str>) -> Result<Vec<MicrovmImage>>;

    /// `ListManagedMicrovmImageVersions` of an AWS-managed base image, every
    /// page: the `BaseImageDeprecated` / `BaseImageUnavailable` check
    /// (ADR-0169 Decision 5).
    ///
    /// # Errors
    /// [`crate::Error::Invalid`] for an identifier that is not an image ARN;
    /// any service error, not-found included.
    async fn list_managed_microvm_image_versions(
        &self,
        base_image_arn: &str,
    ) -> Result<Vec<ManagedMicrovmImageVersion>>;

    /// `CreateMicrovmImage`: a new image, tagged, and its first version's
    /// build started.
    ///
    /// # Errors
    /// [`crate::Error::Invalid`] before sending; the service's typed errors
    /// (a name in use, the image quota, policy).
    async fn create_microvm_image(
        &self,
        request: &CreateMicrovmImageRequest,
    ) -> Result<MicrovmImage>;

    /// `UpdateMicrovmImage`: a new version of an existing image (a rebuilt
    /// context is a new version, never an overwrite).
    ///
    /// # Errors
    /// [`crate::Error::Invalid`] before sending; the service's typed errors.
    async fn update_microvm_image(
        &self,
        request: &UpdateMicrovmImageRequest,
    ) -> Result<MicrovmImage>;

    /// `GetMicrovmImage`; `Ok(None)` when the service does not know it.
    ///
    /// # Errors
    /// Anything but not-found.
    async fn get_microvm_image(&self, image_arn: &str) -> Result<Option<MicrovmImage>>;

    /// `GetMicrovmImageVersion`: its build state; `Ok(None)` when the
    /// service does not know it.
    ///
    /// # Errors
    /// Anything but not-found.
    async fn get_microvm_image_version(
        &self,
        image_arn: &str,
        image_version: &str,
    ) -> Result<Option<MicrovmImageVersion>>;

    /// `ListMicrovmImageVersions`, every page.
    ///
    /// # Errors
    /// Any service error, not-found included.
    async fn list_microvm_image_versions(
        &self,
        image_arn: &str,
    ) -> Result<Vec<MicrovmImageVersion>>;

    /// `DeleteMicrovmImageVersion`. Idempotent: one already gone is success.
    /// The image is `UPDATING` for a while after, and the service refuses
    /// the image's last version (delete the image instead).
    ///
    /// # Errors
    /// Any service error but not-found: a conflict while the image is
    /// building or updating, a validation error for the last version.
    async fn delete_microvm_image_version(
        &self,
        image_arn: &str,
        image_version: &str,
    ) -> Result<()>;

    /// `DeleteMicrovmImage`. Idempotent: one already gone is success. Takes
    /// the image's last version with it.
    ///
    /// # Errors
    /// Any service error but not-found.
    async fn delete_microvm_image(&self, image_arn: &str) -> Result<()>;

    /// `TagResource` on an image ARN (a MicroVM cannot be tagged).
    ///
    /// # Errors
    /// [`crate::Error::Invalid`] before sending; any service error.
    async fn tag_resource(&self, image_arn: &str, tags: &BTreeMap<String, String>) -> Result<()>;

    /// `UntagResource` on an image ARN.
    ///
    /// # Errors
    /// [`crate::Error::Invalid`] before sending; any service error.
    async fn untag_resource(&self, image_arn: &str, keys: &[String]) -> Result<()>;

    /// `ListTags` of an image ARN.
    ///
    /// # Errors
    /// [`crate::Error::Invalid`] before sending; any service error.
    async fn list_tags(&self, image_arn: &str) -> Result<BTreeMap<String, String>>;

    /// Service Quotas `GetServiceQuota`: the baseline-memory quota for an
    /// architecture, the limit side of capacity (ADR-0169 Decision 6).
    /// `Ok(None)` when Service Quotas has no such quota.
    ///
    /// # Errors
    /// [`crate::Error::Invalid`] for a bad service or quota code, before
    /// anything is sent; any Service Quotas error but not-found.
    async fn service_quota(
        &self,
        service_code: &str,
        quota_code: &str,
    ) -> Result<Option<ServiceQuota>>;

    /// Whether the service has throttled this client persistently, for the
    /// `Provider`'s condition. Reads no network.
    fn throttling_sustained(&self) -> bool;
}
