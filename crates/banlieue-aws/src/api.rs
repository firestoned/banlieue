// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The client interface reconcilers depend on (ADR-0174 Decision 2).
//!
//! Reconcilers take `Arc<dyn Ec2Api>` so unit tests substitute
//! [`FakeEc2`](crate::fake::FakeEc2), which refuses what EC2 refuses. EC2
//! has no long-running operation handles: a create, stop, start or
//! terminate returns at once and the provider observes the instance's state
//! on its next reconcile. No method blocks on a state change.
//!
//! Terminating an instance that is already gone is success, as it is in
//! EC2 (the call answers with the `terminated` state, and a vanished ID is
//! `InvalidInstanceID.NotFound`, which [`Ec2Api::terminate_instance`]
//! returns as `Ok(None)`).

use async_trait::async_trait;

use crate::error::Result;
use crate::host::{AllocateHostRequest, Host};
use crate::instance::{EkKeyType, RunInstancesRequest};
use crate::publish::ImageSummary;
use crate::quotas::ServiceQuota;
use crate::types::{
    AvailabilityZone, ImageInfo, Instance, InstanceState, InstanceTypeInfo, InstanceTypeOffering,
    TpmEkPub,
};
use crate::volume::Volume;

/// Everything banlieue's EC2 provider asks of EC2 (ADR-0174 Decision 3).
#[async_trait]
pub trait Ec2Api: Send + Sync {
    /// `RunInstances` for one hardened instance; returns its instance ID. A
    /// retry with the same client token and parameters returns the same ID.
    ///
    /// # Errors
    /// Typed per [`crate::error::classify`]: no capacity or not offered in
    /// the zone, quota, a reused token with new parameters, policy refusal.
    async fn run_instance(&self, request: &RunInstancesRequest) -> Result<String>;

    /// `DescribeInstances` for one ID; `Ok(None)` when EC2 does not know
    /// it (gone, or not visible yet just after the create).
    ///
    /// # Errors
    /// Anything but not-found.
    async fn describe_instance(&self, instance_id: &str) -> Result<Option<Instance>>;

    /// `DescribeInstances` filtered by `tag:<key>=<value>`: adoption before
    /// a create, the deletion check and the orphan sweep (ADR-0158).
    ///
    /// # Errors
    /// Any EC2 error.
    async fn find_instances_by_tag(&self, key: &str, value: &str) -> Result<Vec<Instance>>;

    /// `TerminateInstances`; returns the new state, or `Ok(None)` when the
    /// instance is already gone.
    ///
    /// # Errors
    /// Anything but not-found.
    async fn terminate_instance(&self, instance_id: &str) -> Result<Option<InstanceState>>;

    /// `StopInstances` (`desiredPowerState: PoweredOff`); returns the new
    /// state.
    ///
    /// # Errors
    /// Any EC2 error.
    async fn stop_instance(&self, instance_id: &str) -> Result<InstanceState>;

    /// `StartInstances`; returns the new state.
    ///
    /// # Errors
    /// Any EC2 error.
    async fn start_instance(&self, instance_id: &str) -> Result<InstanceState>;

    /// `GetConsoleOutput` with `Latest`: the serial console text, empty
    /// before the first snapshot (ADR-0174 Decision 3, ADR-0175).
    ///
    /// # Errors
    /// Any EC2 error.
    async fn console_output(&self, instance_id: &str) -> Result<String>;

    /// `DescribeInstanceStatus`: whether EC2's instance status check is `ok`.
    /// `false` while it initializes, fails, or the instance is not running
    /// (ADR-0196 Decision 7).
    ///
    /// # Errors
    /// Any EC2 error.
    async fn instance_reachable(&self, instance_id: &str) -> Result<bool>;

    /// `GetInstanceTpmEkPub` in DER (ADR-0167).
    ///
    /// # Errors
    /// Any EC2 error; an instance without NitroTPM is refused by EC2.
    async fn tpm_ek_pub(&self, instance_id: &str, key_type: EkKeyType) -> Result<TpmEkPub>;

    /// `ModifyInstanceMetadataOptions` with `HttpEndpoint=disabled`: IMDS
    /// off once the guest is ready (ADR-0174 Decision 3).
    ///
    /// # Errors
    /// Any EC2 error.
    async fn disable_instance_metadata(&self, instance_id: &str) -> Result<()>;

    /// `DescribeAvailabilityZones`: names and IDs (ADR-0158 Decision 3).
    ///
    /// # Errors
    /// Any EC2 error.
    async fn availability_zones(&self) -> Result<Vec<AvailabilityZone>>;

    /// `DescribeInstanceTypeOfferings` by zone ID for these types
    /// (ADR-0160).
    ///
    /// # Errors
    /// Any EC2 error.
    async fn instance_type_offerings(
        &self,
        instance_types: &[String],
    ) -> Result<Vec<InstanceTypeOffering>>;

    /// `DescribeInstanceTypes`: vCPUs, architectures, NitroTPM and boot
    /// modes (ADR-0160, ADR-0167 Decision 5).
    ///
    /// # Errors
    /// Any EC2 error.
    async fn instance_types(&self, instance_types: &[String]) -> Result<Vec<InstanceTypeInfo>>;

    /// `DescribeImages` for one AMI: its state, architecture, root device,
    /// boot mode and TPM support (roadmap 24 phase E). `Ok(None)` when EC2
    /// does not know it or the caller may not see it
    /// (`InvalidAMIID.NotFound`, or an empty set).
    ///
    /// # Errors
    /// [`crate::Error::Invalid`] for an ID that is not `ami-<hex>`, before
    /// anything is sent; any EC2 error but not-found
    /// (`InvalidAMIID.Malformed` is an invalid request).
    async fn describe_image(&self, image_id: &str) -> Result<Option<ImageInfo>>;

    /// `DescribeImages` among the account's own for the AMI named exactly
    /// `name` (names are unique per account and region): how the provider
    /// finds the AMI a `VMImage` was published as, with its tags. `Ok(None)`
    /// when there is none.
    ///
    /// # Errors
    /// [`crate::Error::Invalid`] for an empty name or one with a wildcard,
    /// before anything is sent; any EC2 error.
    async fn find_image_by_name(&self, name: &str) -> Result<Option<ImageSummary>>;

    /// `DescribeVolumes` filtered by `tag:<key>=<value>`: the leftover check
    /// after a terminate (ADR-0174 Decision 3, ADR-0158 Decision 6).
    ///
    /// # Errors
    /// [`crate::Error::Invalid`] for an empty key or value, before anything
    /// is sent; any EC2 error.
    async fn find_volumes_by_tag(&self, key: &str, value: &str) -> Result<Vec<Volume>>;

    /// `DeleteVolume`. EC2 refuses an attached volume (`VolumeInUse`) and
    /// answers `InvalidVolume.NotFound` for one already gone, which is
    /// returned as [`crate::Error::NotFound`]: the caller decides that gone
    /// is success.
    ///
    /// # Errors
    /// [`crate::Error::Invalid`] for an ID that is not `vol-<hex>`, before
    /// anything is sent; any EC2 error, not-found included.
    async fn delete_volume(&self, volume_id: &str) -> Result<()>;

    /// `DescribeInstances` for every instance in the region that holds
    /// vCPUs (`pending`, `running`, `stopping`), banlieue's or not: the usage
    /// side of the vCPU quota (ADR-0161 Decision 1).
    ///
    /// # Errors
    /// Any EC2 error.
    async fn find_active_instances(&self) -> Result<Vec<Instance>>;

    /// Service Quotas `GetServiceQuota` for EC2's quota `quota_code` (such
    /// as [`crate::quotas::QUOTA_STANDARD`]): the applied limit. `Ok(None)`
    /// when Service Quotas has no such quota (`NoSuchResourceException`).
    ///
    /// # Errors
    /// [`crate::Error::Invalid`] for a code that is not `L-<8 hex>`, before
    /// anything is sent; any Service Quotas error but not-found.
    async fn ec2_service_quota(&self, quota_code: &str) -> Result<Option<ServiceQuota>>;

    /// `AllocateHosts` for one Dedicated Host; returns its ID. **Billing
    /// starts here**, for at least 24 hours. A retry with the same client
    /// token and parameters returns the same host (ADR-0196 Decision 3).
    ///
    /// # Errors
    /// [`crate::Error::Invalid`] before anything is sent for a request with
    /// a missing field or no `banlieue-provider` tag; zone unavailable when
    /// the zone has no host to give; [`crate::Error::QuotaExceeded`] at the
    /// account's host limit, which a host just released may still count
    /// against for a few minutes; any other EC2 error.
    async fn allocate_host(&self, request: &AllocateHostRequest) -> Result<String>;

    /// `DescribeHosts` for the hosts tagged `<key>=<value>`. Recently
    /// released hosts are included: check
    /// [`crate::host::HostState::is_released`].
    ///
    /// # Errors
    /// [`crate::Error::Invalid`] for an empty key or value, before anything
    /// is sent; any EC2 error.
    async fn find_hosts_by_tag(&self, key: &str, value: &str) -> Result<Vec<Host>>;

    /// `ReleaseHosts` for one host, which ends its billing. `Ok` only when
    /// EC2 says the host was released.
    ///
    /// # Errors
    /// [`crate::Error::Invalid`] for an ID that is not `h-<hex>`, before
    /// anything is sent; [`crate::Error::Conflict`] for an occupied host;
    /// [`crate::Error::InvalidRequest`] for one under 24 hours old (the code
    /// is undocumented); [`crate::Error::NotFound`] for an unknown one; any
    /// other EC2 error.
    async fn release_host(&self, host_id: &str) -> Result<()>;

    /// `ModifyInstancePlacement` pinning a **stopped** instance to a host in
    /// its zone, where its next start goes (ADR-0196 Decision 6).
    ///
    /// # Errors
    /// [`crate::Error::Invalid`] for an ID that is not `h-<hex>`, before
    /// anything is sent; any EC2 error, an instance that is not `stopped`
    /// included.
    async fn set_instance_host(&self, instance_id: &str, host_id: &str) -> Result<()>;

    /// Whether AWS has throttled this client persistently: at least
    /// [`crate::retry::SUSTAINED_THROTTLE_COUNT`] throttled answers within
    /// [`crate::retry::SUSTAINED_THROTTLE_WINDOW`], for the `Provider`'s
    /// condition (ADR-0174 Decision 2). Reads no network.
    fn throttling_sustained(&self) -> bool;
}
