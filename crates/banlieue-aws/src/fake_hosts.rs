// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The fake's Dedicated Hosts (ADR-0196; see the parent module's docs for
//! what it refuses and which refusals are assumed).

use std::time::Duration;

use super::{
    BTreeMap, CODE_IDEMPOTENT_MISMATCH, CODE_INVALID_PARAMETER_VALUE, CODE_UNAUTHORIZED, Error,
    FakeEc2, HTTP_FORBIDDEN, HTTP_INTERNAL_SERVER_ERROR, INSTANCE_ID_HEX_DIGITS, InstanceState,
    InstanceTypeInfo, P_CLIENT_TOKEN, P_INSTANCE_TYPE, Result, State, param, spec_tags,
};
use crate::host::{Host, HostState, MAC2_M2_METAL, QUOTA_MAC2_M2_HOSTS, host_quota_code};
use crate::tags::{TAG_PROVIDER, TagResourceType};

const CODE_HOST_LIMIT: &str = "HostLimitExceeded";
const CODE_HOST_CAPACITY: &str = "InsufficientHostCapacity";
const CODE_HOST_UNSUPPORTED: &str = "UnsupportedHostConfiguration";
const CODE_HOST_NOT_FOUND: &str = "InvalidHostID.NotFound";
const CODE_HOST_STATE: &str = "InvalidHostState";
const CODE_HOST_FULL: &str = "InsufficientCapacityOnHost";
/// "The instance type is not supported on the Dedicated Host."
const CODE_HOST_WRONG_TYPE: &str = "UnsupportedInstanceTypeOnHost";
/// "The Availability Zone for the instance does not match that of the
/// Dedicated Host."
const CODE_HOST_WRONG_ZONE: &str = "ZonesMismatched";
const CODE_HOST_OCCUPIED: &str = "Client.InvalidHost.Occupied";
/// **Assumed.** AWS documents the 24-hour refusal but not its code.
const CODE_HOST_TOO_YOUNG: &str = "Client.AssumedHostMinimumAllocationPeriod";

const HOST_ID_PREFIX: &str = "h-";
const FIRST_HOST_NUMBER: u64 = 0x0fa_4e00_0000_0001;
/// Host describes that show a scrub before it ends.
pub(super) const DEFAULT_SCRUB_DESCRIBES: u32 = 1;

const OFF: &str = "off";
const ONE: &str = "1";
const MAC_ZONES: [&str; 2] = ["ca-central-1a", "ca-central-1b"];
const MAC_VCPUS: u32 = 8;
/// One thread per core: the M2's eight cores are its eight vCPUs.
const MAC_CORES: u32 = 8;
const MAC_THREADS_PER_CORE: u32 = 1;
/// 24 GiB, as `DescribeInstanceTypes` reports for `mac2-m2.metal`.
const MAC_MEMORY_MIB: u64 = 24_576;
/// What the preset's account may allocate, as requested for roadmap 28.
const MAC_HOST_QUOTA: f64 = 2.0;

pub(super) struct FakeHost {
    instance_type: String,
    zone_name: String,
    state: HostState,
    allocation_time: jiff::Timestamp,
    tags: BTreeMap<String, String>,
    occupant: Option<String>,
    /// Describes left that still show a scrub.
    scrub_left: u32,
    /// Describes left that do not show the host yet.
    hidden_describes: u32,
    /// The code every launch, move and start naming the host answers
    /// ([`FakeEc2::set_host_refusal`]).
    refusal: Option<String>,
}

impl FakeHost {
    fn snapshot(&self, host_id: &str) -> Host {
        Host {
            host_id: host_id.to_string(),
            state: self.state.clone(),
            zone_name: self.zone_name.clone(),
            instance_type: self.instance_type.clone(),
            instance_ids: self.occupant.iter().cloned().collect(),
            allocation_time: Some(self.allocation_time),
            tags: self.tags.clone(),
        }
    }
}

/// What an allocation token was first used for.
pub(super) struct HostTokenUse {
    host_id: String,
    params: BTreeMap<String, String>,
}

/// The first condition of ADR-0196 Decision 8's policy that an allocation
/// fails, if any. Unexpected tag keys are not checked.
fn allocation_denial(params: &BTreeMap<String, String>) -> Option<&'static str> {
    if param(params, P_INSTANCE_TYPE) != MAC2_M2_METAL {
        return Some("ec2:InstanceType must be mac2-m2.metal");
    }
    if param(params, "Quantity") != ONE {
        return Some("ec2:Quantity must be 1");
    }
    if param(params, "AutoPlacement") != OFF {
        return Some("ec2:AutoPlacement must be off");
    }
    if param(params, "HostRecovery") != OFF {
        return Some("ec2:HostRecovery must be off");
    }
    if !spec_tags(params, TagResourceType::DedicatedHost).contains_key(TAG_PROVIDER) {
        return Some("aws:RequestTag/banlieue-provider is required on the host");
    }
    None
}

impl State {
    fn denied(&mut self, reason: &str) -> Error {
        let message = format!(
            "You are not authorized to perform this operation. Encoded authorization failure message: (fake) {reason}"
        );
        self.fault(HTTP_FORBIDDEN, CODE_UNAUTHORIZED, &message)
    }

    fn host_not_found(&mut self, host_id: &str) -> Error {
        self.bad_request(
            CODE_HOST_NOT_FOUND,
            &format!("The host ID '{host_id}' does not exist"),
        )
    }

    /// Starts the scrub of every host whose instance has stopped, terminated
    /// or vanished.
    fn refresh_hosts(&mut self) {
        let Self {
            hosts,
            instances,
            scrub_describes,
            ..
        } = self;
        for host in hosts.values_mut() {
            let Some(instance_id) = &host.occupant else {
                continue;
            };
            let left = instances.get(instance_id).is_none_or(|i| {
                matches!(i.state, InstanceState::Stopped | InstanceState::Terminated)
            });
            if left {
                host.occupant = None;
                host.state = HostState::Pending;
                host.scrub_left = *scrub_describes;
            }
        }
    }

    /// One describe of `host_id`: hidden while fresh; a scrub ends once its
    /// describes are spent.
    fn observe_host(&mut self, host_id: &str) -> Option<Host> {
        let host = self.hosts.get_mut(host_id)?;
        if host.hidden_describes > 0 {
            host.hidden_describes -= 1;
            return None;
        }
        if host.state == HostState::Pending {
            if host.scrub_left == 0 {
                host.state = HostState::Available;
            }
            host.scrub_left = host.scrub_left.saturating_sub(1);
        }
        Some(host.snapshot(host_id))
    }

    /// Refuses `host_id` for an instance of `instance_type` in `zone` unless
    /// it exists, matches, is `available` and is empty.
    pub(super) fn check_host(
        &mut self,
        host_id: &str,
        instance_type: &str,
        zone: &str,
    ) -> Result<()> {
        self.refresh_hosts();
        self.check_host_fits(host_id, instance_type, zone)?;
        let (state, occupied) = match self.hosts.get(host_id) {
            Some(h) => (h.state.clone(), h.occupant.is_some()),
            None => return Err(self.host_not_found(host_id)),
        };
        if state != HostState::Available {
            return Err(self.bad_request(
                CODE_HOST_STATE,
                &format!(
                    "The host '{host_id}' is '{}', not available",
                    state.as_str()
                ),
            ));
        }
        if occupied {
            return Err(self.bad_request(
                CODE_HOST_FULL,
                &format!("There is not enough capacity on the Dedicated Host '{host_id}'"),
            ));
        }
        Ok(())
    }

    /// Existence, type and zone only, after any refusal a test asked for.
    /// AWS does not say which of type and zone it checks first.
    fn check_host_fits(&mut self, host_id: &str, instance_type: &str, zone: &str) -> Result<()> {
        let (right_type, right_zone, refusal) = match self.hosts.get(host_id) {
            Some(h) if !h.state.is_released() => (
                h.instance_type == instance_type,
                h.zone_name == zone,
                h.refusal.clone(),
            ),
            _ => return Err(self.host_not_found(host_id)),
        };
        if let Some(code) = refusal {
            return Err(self.bad_request(&code, &format!("(fake) '{host_id}' was told to refuse")));
        }
        if !right_type {
            return Err(self.bad_request(
                CODE_HOST_WRONG_TYPE,
                &format!("The host '{host_id}' does not support {instance_type}"),
            ));
        }
        if !right_zone {
            return Err(self.bad_request(
                CODE_HOST_WRONG_ZONE,
                &format!("The host '{host_id}' is not in {zone}"),
            ));
        }
        Ok(())
    }

    /// Puts `instance_id` on a host [`Self::check_host`] accepted.
    pub(super) fn occupy_host(&mut self, host_id: &str, instance_id: &str) {
        if let Some(host) = self.hosts.get_mut(host_id) {
            host.occupant = Some(instance_id.to_string());
        }
    }

    fn check_allocation(&mut self, instance_type: &str, zone: &str) -> Result<()> {
        if !self.zones.iter().any(|z| z.name == zone) {
            return Err(self.bad_request(
                CODE_INVALID_PARAMETER_VALUE,
                &format!("Invalid availability zone: [{zone}]"),
            ));
        }
        let offered = self
            .offerings
            .get(zone)
            .is_some_and(|t| t.contains(instance_type));
        if !offered {
            return Err(self.bad_request(
                CODE_HOST_UNSUPPORTED,
                &format!("{instance_type} hosts are not supported in {zone}"),
            ));
        }
        if self
            .no_capacity
            .contains(&(zone.to_string(), instance_type.to_string()))
        {
            return Err(self.fault(
                HTTP_INTERNAL_SERVER_ERROR,
                CODE_HOST_CAPACITY,
                "There is not enough capacity to fulfill your Dedicated Host request.",
            ));
        }
        let held = self
            .hosts
            .values()
            .filter(|h| h.instance_type == instance_type && !h.state.is_released())
            .count();
        let limit = host_quota_code(instance_type)
            .and_then(|code| self.quotas.get(code).copied())
            .unwrap_or_default();
        let wanted = u32::try_from(held).unwrap_or(u32::MAX).saturating_add(1);
        if f64::from(wanted) > limit {
            return Err(self.bad_request(
                CODE_HOST_LIMIT,
                "You've reached the limit on the number of Dedicated Hosts that you can allocate.",
            ));
        }
        Ok(())
    }

    pub(super) fn find_hosts(&mut self, key: &str, value: &str) -> Vec<Host> {
        self.refresh_hosts();
        let ids: Vec<String> = self
            .hosts
            .iter()
            .filter(|(_, h)| h.tags.get(key).is_some_and(|v| v == value))
            .map(|(id, _)| id.clone())
            .collect();
        ids.iter().filter_map(|id| self.observe_host(id)).collect()
    }

    pub(super) fn release(&mut self, host_id: &str) -> Result<()> {
        self.refresh_hosts();
        let host = match self.hosts.get(host_id) {
            Some(h) if !h.state.is_released() => h.snapshot(host_id),
            _ => return Err(self.host_not_found(host_id)),
        };
        if !host.tags.contains_key(TAG_PROVIDER) {
            return Err(self.denied("aws:ResourceTag/banlieue-provider must match"));
        }
        if !host.instance_ids.is_empty() {
            return Err(self.bad_request(
                CODE_HOST_OCCUPIED,
                &format!("Dedicated host '{host_id}' cannot be released as it is occupied"),
            ));
        }
        if host.state != HostState::Available {
            return Err(self.bad_request(
                CODE_HOST_STATE,
                &format!("The host '{host_id}' is '{}'", host.state.as_str()),
            ));
        }
        if host
            .releasable_at()
            .is_none_or(|at| jiff::Timestamp::now() < at)
        {
            return Err(self.bad_request(
                CODE_HOST_TOO_YOUNG,
                &format!("(fake) '{host_id}' was allocated less than 24 hours ago"),
            ));
        }
        if let Some(host) = self.hosts.get_mut(host_id) {
            host.state = HostState::Released;
        }
        Ok(())
    }

    pub(super) fn place(&mut self, instance_id: &str, host_id: &str) -> Result<()> {
        self.refresh_hosts();
        let instance = self.instance(instance_id)?;
        let stopped = instance.state == InstanceState::Stopped;
        let provider = instance.tags.get(TAG_PROVIDER).cloned();
        let instance_type = instance.instance_type.clone();
        let zone = instance.zone_name.clone();
        let Some(host_provider) = self.hosts.get(host_id).map(|h| h.tags.get(TAG_PROVIDER)) else {
            return Err(self.host_not_found(host_id));
        };
        if provider.is_none() || provider.as_ref() != host_provider {
            return Err(self.denied(
                "aws:ResourceTag/banlieue-provider must match on the instance and the host",
            ));
        }
        if !stopped {
            return Err(self.incorrect_state(instance_id, "moved"));
        }
        self.check_host_fits(host_id, &instance_type, &zone)?;
        self.instance(instance_id)?.host_id = Some(host_id.to_string());
        Ok(())
    }
}

impl FakeEc2 {
    /// [`Self::ca_central_1`] with Macs: `mac2-m2.metal` offered in
    /// `ca-central-1a` and `-1b`, as `DescribeInstanceTypeOfferings` listed
    /// on 2026-12-19, and a quota of two hosts.
    #[must_use]
    pub fn ca_central_1_with_macs() -> Self {
        let fake = Self::ca_central_1();
        fake.add_instance_type(InstanceTypeInfo {
            instance_type: MAC2_M2_METAL.to_string(),
            default_vcpus: MAC_VCPUS,
            default_cores: MAC_CORES,
            default_threads_per_core: MAC_THREADS_PER_CORE,
            memory_mib: MAC_MEMORY_MIB,
            architectures: vec![crate::types::ARCH_ARM64_MAC.to_string()],
            nitro_tpm_supported: false,
            nitro_tpm_versions: Vec::new(),
            boot_modes: Vec::new(),
            // Mac instances do not support Nitro Enclaves.
            nitro_enclaves_supported: false,
        });
        for zone in MAC_ZONES {
            fake.set_offered(zone, MAC2_M2_METAL, true);
        }
        fake.set_service_quota(QUOTA_MAC2_M2_HOSTS, MAC_HOST_QUOTA);
        fake
    }

    /// Hosts allocated and not released.
    #[must_use]
    pub fn host_count(&self) -> usize {
        self.lock()
            .hosts
            .values()
            .filter(|h| !h.state.is_released())
            .count()
    }

    /// Makes `host_id` older by `age`: its 24-hour minimum is measured from
    /// its allocation.
    pub fn age_host(&self, host_id: &str, age: Duration) {
        if let Some(host) = self.lock().hosts.get_mut(host_id)
            && let Ok(earlier) = host.allocation_time.checked_sub(age)
        {
            host.allocation_time = earlier;
        }
    }

    /// Makes every launch, move and start naming `host_id` answer `code`,
    /// whatever its state, until `None`. For the codes whose cause AWS does
    /// not document (`IncompatibleHostRequirements`,
    /// `UnavailableHostRequirements`), and for a refusal that contradicts
    /// what `DescribeHosts` shows.
    pub fn set_host_refusal(&self, host_id: &str, code: Option<&str>) {
        if let Some(host) = self.lock().hosts.get_mut(host_id) {
            host.refusal = code.map(ToString::to_string);
        }
    }

    /// Shows the host `pending` again for the next `describes` describes,
    /// whatever put it there.
    pub fn set_host_pending(&self, host_id: &str, describes: u32) {
        if let Some(host) = self.lock().hosts.get_mut(host_id) {
            host.state = HostState::Pending;
            host.scrub_left = describes;
        }
    }

    /// Host describes that show `pending` before a scrub ends, for scrubs
    /// from now on (1 by default); `u32::MAX` never ends.
    pub fn set_host_scrub_describes(&self, describes: u32) {
        self.lock().scrub_describes = describes;
    }

    /// Describes that show a host allocated from now on `pending` before it
    /// is `available` (0 by default; `u32::MAX` never ends). A launch onto it
    /// is refused meanwhile. Whether EC2 does this to a new Mac host is one
    /// of ADR-0196's phase 0 questions.
    pub fn set_new_host_pending_describes(&self, describes: u32) {
        self.lock().new_host_describes = describes;
    }

    /// `AllocateHosts` with these Query parameters, as EC2 receives them;
    /// tests use it to send what [`crate::host::AllocateHostRequest`] never
    /// would.
    ///
    /// # Errors
    /// In order: throttling, the policy, the client token, then the zone,
    /// offering, capacity and quota.
    pub fn allocate_host_params(&self, params: &[(String, String)]) -> Result<String> {
        let params: BTreeMap<String, String> = params.iter().cloned().collect();
        let mut s = self.call()?;
        if let Some(reason) = allocation_denial(&params) {
            return Err(s.denied(reason));
        }
        let token = param(&params, P_CLIENT_TOKEN).to_string();
        if let Some(used) = s.host_tokens.get(&token) {
            if used.params == params {
                return Ok(used.host_id.clone());
            }
            return Err(s.bad_request(
                CODE_IDEMPOTENT_MISMATCH,
                "Arguments on this idempotent request are inconsistent with arguments used in previous request(s).",
            ));
        }
        let instance_type = param(&params, P_INSTANCE_TYPE).to_string();
        let zone_name = param(&params, P_ZONE_OF_HOST).to_string();
        s.check_allocation(&instance_type, &zone_name)?;
        let host_id = format!(
            "{HOST_ID_PREFIX}{:0width$x}",
            FIRST_HOST_NUMBER + s.next_dedicated_host,
            width = INSTANCE_ID_HEX_DIGITS
        );
        s.next_dedicated_host += 1;
        let hidden_describes = s.visibility_delay;
        let pending = s.new_host_describes;
        s.hosts.insert(
            host_id.clone(),
            FakeHost {
                instance_type,
                zone_name,
                state: if pending > 0 {
                    HostState::Pending
                } else {
                    HostState::Available
                },
                allocation_time: jiff::Timestamp::now(),
                tags: spec_tags(&params, TagResourceType::DedicatedHost),
                occupant: None,
                scrub_left: pending,
                hidden_describes,
                refusal: None,
            },
        );
        s.host_tokens.insert(
            token,
            HostTokenUse {
                host_id: host_id.clone(),
                params,
            },
        );
        Ok(host_id)
    }
}

/// `AllocateHosts` names the zone at the top level, not under `Placement`.
const P_ZONE_OF_HOST: &str = "AvailabilityZone";

#[cfg(test)]
#[path = "fake_hosts_tests.rs"]
mod fake_hosts_tests;
