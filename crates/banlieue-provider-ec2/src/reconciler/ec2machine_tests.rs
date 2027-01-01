// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for the `EC2Machine` reconciler.
//!
//! `converge` and `finalize` take `&dyn Ec2Api`, so these drive the real
//! lifecycle against `FakeEc2`, which refuses what EC2 refused in the trial
//! and hides a fresh instance from its first describe, as EC2 does.
//! [`ScriptedEc2`] wraps it to put another instance's ready line on the
//! console, which the fake (honest by design) never does.

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use banlieue_api::common::{PowerState, ProviderReference};
    use banlieue_aws::FakeEc2;
    use banlieue_aws::fake::DEFAULT_VISIBILITY_DELAY;
    use banlieue_aws::tags::{
        TAG_NAME, TAG_OWNER_KIND, TAG_OWNER_NAMESPACE, TAG_OWNER_UID, TAG_PROVIDER, TagResourceType,
    };
    use banlieue_aws::types::{AvailabilityZone, InstanceTypeInfo, InstanceTypeOffering, TpmEkPub};
    use banlieue_provider_sdk::status::find_condition;
    use kube::api::ObjectMeta;

    use super::super::*;
    use crate::test_support::{
        self, EXTRA_TAG, HOME, IMAGE_ID, PROVIDER, SECURITY_GROUP_ID, SUBNET_ID, TYPE_SMALL,
        ZONE_A, ZONE_A_ID, ZONE_B, launch_owned,
    };

    const NAME: &str = "web-1";
    const MACHINE_NAMESPACE: &str = "team-a";
    const UID: &str = "0f3c9a1e-0000-4000-8000-000000000001";
    const OTHER_UID: &str = "0f3c9a1e-0000-4000-8000-000000000002";
    const ROOT_GIB: u32 = 10;
    const PROVIDER_KMS: &str = "alias/banlieue-ebs";
    const SPEC_KMS: &str = "alias/other";
    const PEM_BEGIN: &str = "-----BEGIN PUBLIC KEY-----";

    fn machine() -> MachineRef<'static> {
        MachineRef {
            name: NAME,
            uid: UID,
            namespace: MACHINE_NAMESPACE,
        }
    }

    fn target() -> Target {
        Target::from_provider(&test_support::provider(Default::default())).expect("target")
    }

    fn spec() -> EC2MachineSpec {
        EC2MachineSpec {
            provider_id: None,
            failure_domain: Some(format!("{PROVIDER}-{ZONE_A}")),
            provider_ref: ProviderReference {
                name: PROVIDER.into(),
                namespace: None,
            },
            zone: ZONE_A.into(),
            instance_type: TYPE_SMALL.into(),
            image_id: IMAGE_ID.into(),
            root_device_name: "/dev/xvda".into(),
            root_volume_gi_b: ROOT_GIB,
            volume_type: Ec2VolumeType::Gp3,
            iops: None,
            throughput: None,
            kms_key_id: None,
            subnet_id: SUBNET_ID.into(),
            security_group_ids: vec![SECURITY_GROUP_ID.into()],
            tpm_enabled: false,
            user_data: Some("#cloud-config\n".into()),
            desired_power_state: PowerState::PoweredOn,
            enclave_enabled: false,
            nitro_enclave: None,
        }
    }

    /// `m7i.xlarge` as `DescribeInstanceTypes` reported it in
    /// `ca-central-1`: 4 vCPUs, 2 threads per core, 16 GiB, enclaves
    /// supported.
    const ENCLAVE_TYPE: &str = "m7i.xlarge";

    fn enclave_type() -> InstanceTypeInfo {
        InstanceTypeInfo {
            instance_type: ENCLAVE_TYPE.into(),
            default_vcpus: 4,
            default_cores: 2,
            default_threads_per_core: 2,
            memory_mib: 16384,
            architectures: vec!["x86_64".into()],
            nitro_tpm_supported: true,
            nitro_tpm_versions: vec!["2.0".into()],
            boot_modes: vec!["uefi".into()],
            nitro_enclaves_supported: true,
        }
    }

    /// The preset with [`ENCLAVE_TYPE`] offered in zone A.
    fn enclave_fake() -> FakeEc2 {
        let fake = FakeEc2::ca_central_1();
        fake.add_instance_type(enclave_type());
        fake.set_offered(ZONE_A, ENCLAVE_TYPE, true);
        fake
    }

    /// [`spec`] as an enclave machine on [`ENCLAVE_TYPE`].
    fn enclave_spec() -> EC2MachineSpec {
        EC2MachineSpec {
            instance_type: ENCLAVE_TYPE.into(),
            enclave_enabled: true,
            nitro_enclave: Some(banlieue_api::infrastructure::Ec2NitroEnclave {
                cpus: 2,
                memory_mi_b: 2048,
                image_sha256: None,
            }),
            ..spec()
        }
    }

    fn now() -> jiff::Timestamp {
        jiff::Timestamp::now()
    }

    fn later(by: Duration) -> jiff::Timestamp {
        now() + by
    }

    async fn pass(
        api: &dyn Ec2Api,
        spec: &EC2MachineSpec,
        prior: Option<&EC2MachineStatus>,
    ) -> Pass {
        converge(api, &target(), &machine(), spec, prior, 1, now()).await
    }

    /// Runs passes from `prior` until the instance is visible and observed.
    async fn until_observed(api: &dyn Ec2Api, spec: &EC2MachineSpec) -> Pass {
        let mut p = pass(api, spec, None).await;
        for _ in 0..=DEFAULT_VISIBILITY_DELAY {
            p = pass(api, spec, Some(&p.status)).await;
        }
        assert!(p.status.instance_state.is_some(), "observed: {p:?}");
        p
    }

    fn reason(status: &EC2MachineStatus, type_: &str) -> (String, String) {
        let c = find_condition(&status.conditions, type_)
            .unwrap_or_else(|| panic!("{type_} condition"));
        (c.status.clone(), c.reason.clone())
    }

    fn id(p: &Pass) -> String {
        p.status.instance_id.clone().expect("an instance ID")
    }

    // ---- create ----------------------------------------------------------

    #[tokio::test]
    async fn the_first_pass_launches_and_does_not_wait() {
        let fake = FakeEc2::ca_central_1();
        let p = pass(&fake, &spec(), None).await;
        let id = id(&p);
        assert!(is_instance_id(&id));
        assert_eq!(fake.instance_count(), 1);
        assert_eq!(p.provider_id, Some(format!("aws:///{ZONE_A}/{id}")));
        assert_eq!(p.requeue, FAST_POLL);
        assert_eq!(reason(&p.status, VM_CREATED).0, condition_status::TRUE);
        assert_eq!(
            reason(&p.status, condition_types::READY).1,
            reasons::CREATING
        );
        assert_eq!(p.status.create_failures, 0);
        assert_eq!(fake.imds_enabled(&id), Some(true), "IMDS on until ready");
    }

    /// ADR-0174 Decision 2: a fresh ID that describes as not found is not
    /// visible yet, never gone.
    #[tokio::test]
    async fn a_fresh_instance_not_visible_yet_is_creating() {
        let fake = FakeEc2::ca_central_1();
        let first = pass(&fake, &spec(), None).await;
        let p = pass(&fake, &spec(), Some(&first.status)).await;
        assert_eq!(id(&p), id(&first));
        assert!(p.status.instance_state.is_none());
        assert_eq!(
            reason(&p.status, condition_types::READY).1,
            reasons::CREATING
        );
        assert_eq!(p.requeue, FAST_POLL);
        assert_eq!(fake.instance_count(), 1);
    }

    /// A lost status (or a lost response) makes no second instance: the tag
    /// adopts it, or the client token returns it.
    #[tokio::test]
    async fn a_pass_without_the_stored_id_creates_nothing_new() {
        let fake = FakeEc2::ca_central_1();
        let first = pass(&fake, &spec(), None).await;
        let again = pass(&fake, &spec(), None).await;
        assert_eq!(id(&again), id(&first));
        assert_eq!(fake.instance_count(), 1);
    }

    #[tokio::test]
    async fn an_existing_tagged_instance_is_adopted() {
        let fake = FakeEc2::ca_central_1();
        let existing = launch_owned(&fake, UID, MACHINE_NAMESPACE).await;
        let p = pass(&fake, &spec(), None).await;
        assert_eq!(id(&p), existing);
        assert_eq!(fake.instance_count(), 1);
        assert_eq!(p.status.instance_state.as_deref(), Some("running"));
    }

    /// What `tests/e2e_orphan.rs` leaves for a restarted provider: a machine
    /// already observed whose status lost only the record of its instance.
    /// Adoption, not the client token, brings it back: with a launch refused
    /// for capacity, the token could not.
    #[tokio::test]
    async fn a_status_that_lost_only_the_record_adopts_the_same_instance() {
        for (fake, spec) in [
            (FakeEc2::ca_central_1(), spec()),
            (enclave_fake(), enclave_spec()),
        ] {
            let first = until_observed(&fake, &spec).await;
            let lost = EC2MachineStatus {
                instance_id: None,
                instance_state: None,
                ..first.status.clone()
            };
            fake.set_insufficient_capacity(ZONE_A, &spec.instance_type, true);
            let p = pass(&fake, &spec, Some(&lost)).await;
            assert_eq!(id(&p), id(&first));
            assert_eq!(p.provider_id, first.provider_id);
            assert_eq!(p.status.enclave_enabled, spec.enclave_enabled);
            assert_eq!(p.status.create_failures, 0);
            assert_eq!(fake.instance_count(), 1, "nothing new launched");
        }
    }

    #[tokio::test]
    async fn a_malformed_stored_id_is_dropped_and_never_sent() {
        let fake = FakeEc2::ca_central_1();
        let prior = EC2MachineStatus {
            instance_id: Some("not-an-instance".into()),
            ..Default::default()
        };
        let p = pass(&fake, &spec(), Some(&prior)).await;
        assert!(is_instance_id(&id(&p)));
        assert_eq!(fake.instance_count(), 1);
    }

    #[tokio::test]
    async fn the_launch_is_tagged_and_hardened() {
        let fake = FakeEc2::ca_central_1();
        let p = until_observed(&fake, &spec()).await;
        let instance = fake
            .describe_instance(&id(&p))
            .await
            .expect("describes")
            .expect("visible");
        let tags = &instance.tags;
        assert_eq!(tags[TAG_OWNER_UID], UID);
        assert_eq!(tags[TAG_OWNER_KIND], OWNER_KIND);
        assert_eq!(tags[TAG_PROVIDER], format!("{HOME}.{PROVIDER}"));
        assert_eq!(tags[TAG_OWNER_NAMESPACE], MACHINE_NAMESPACE);
        assert_eq!(tags[TAG_NAME], NAME);
    }

    #[test]
    fn the_request_carries_the_token_tags_and_the_providers_key() {
        let mut provider = test_support::provider(Default::default());
        let mut ec2 = test_support::governed_ec2();
        ec2.kms_key_id = Some(PROVIDER_KMS.into());
        provider.spec.connection.ec2 = Some(ec2);
        let target = Target::from_provider(&provider).expect("target");
        let mut s = spec();
        s.kms_key_id = Some(SPEC_KMS.into());
        let request = run_request(&target, &machine(), &s).expect("request");
        assert_eq!(request.client_token, client_token_for(UID, ZONE_A));
        assert_eq!(request.kms_key_id.as_deref(), Some(PROVIDER_KMS));
        assert_eq!(request.instance_tags[EXTRA_TAG.0], EXTRA_TAG.1);
        assert_eq!(request.instance_tags[TAG_OWNER_UID], UID);
        assert_eq!(request.volume_tags, request.instance_tags);
        assert_eq!(request.network_interface_tags, request.instance_tags);
        assert_eq!(request.user_data, b"#cloud-config\n");

        // No key on the Provider: the machine's own applies.
        let plain = run_request(&self::target(), &machine(), &s).expect("request");
        assert_eq!(plain.kms_key_id.as_deref(), Some(SPEC_KMS));
        let params = plain.to_params().expect("params");
        assert!(
            params
                .iter()
                .any(|(_, v)| v == TagResourceType::Volume.as_str())
        );
    }

    /// ADR-0187 Decision 1, ADR-0197 Decision 1: an enclave machine is
    /// launched with `EnclaveOptions.Enabled` and its user data in the
    /// enclave request envelope.
    #[test]
    fn an_enclave_machine_sends_enclave_options_and_the_envelope() {
        let s = enclave_spec();
        let request = run_request(&target(), &machine(), &s).expect("request");
        assert!(request.enclave_enabled);
        assert_eq!(
            request.user_data,
            crate::enclave_envelope::render_envelope(
                s.nitro_enclave.as_ref().expect("request"),
                s.user_data.as_deref()
            )
        );
        let params = request.to_params().expect("params");
        assert!(
            params
                .iter()
                .any(|(k, v)| k == banlieue_aws::instance::P_ENCLAVE_ENABLED && v == "true"),
            "{params:?}"
        );
    }

    /// A machine without an enclave sends no `EnclaveOptions` at all and the
    /// user's bytes unchanged.
    #[test]
    fn a_plain_machine_sends_no_enclave_options() {
        let request = run_request(&target(), &machine(), &spec()).expect("request");
        assert!(!request.enclave_enabled);
        assert_eq!(request.user_data, b"#cloud-config\n");
        let params = request.to_params().expect("params");
        assert!(
            !params
                .iter()
                .any(|(k, _)| k == banlieue_aws::instance::P_ENCLAVE_ENABLED)
        );
    }

    /// An enclave flag without its request is never launched as a plain
    /// instance, nor as an enclave parent the guest cannot size.
    #[test]
    fn an_enclave_flag_without_its_request_is_refused() {
        let mut s = enclave_spec();
        s.nitro_enclave = None;
        let err = run_request(&target(), &machine(), &s).expect_err("refused");
        assert!(
            err.status_message().contains("nitroEnclave"),
            "{}",
            err.status_message()
        );
    }

    /// ADR-0173: a re-placement in another zone is a new request, so it gets
    /// its own token.
    #[test]
    fn the_token_follows_the_zone() {
        let mut b = spec();
        b.zone = ZONE_B.into();
        let a = run_request(&target(), &machine(), &spec()).expect("a");
        let b = run_request(&target(), &machine(), &b).expect("b");
        assert_ne!(a.client_token, b.client_token);
    }

    #[tokio::test]
    async fn an_invalid_spec_makes_no_aws_call() {
        let fake = FakeEc2::ca_central_1();
        let mut s = spec();
        s.desired_power_state = PowerState::Suspended;
        let p = pass(&fake, &s, None).await;
        assert_eq!(
            reason(&p.status, condition_types::READY).1,
            reasons::INVALID_SPEC
        );
        assert_eq!(p.requeue, STEADY_REQUEUE);
        assert_eq!(fake.instance_count(), 0);
    }

    // ---- refused creates and the back-off --------------------------------

    #[tokio::test]
    async fn a_type_not_offered_in_the_zone_is_zone_unavailable_and_backs_off() {
        let fake = FakeEc2::ca_central_1();
        fake.set_offered(ZONE_A, TYPE_SMALL, false);
        let p = pass(&fake, &spec(), None).await;
        assert_eq!(
            reason(&p.status, VM_CREATED),
            (
                condition_status::FALSE.to_string(),
                reasons::ZONE_UNAVAILABLE.to_string()
            )
        );
        assert_eq!(p.status.create_failures, 1);
        assert_eq!(p.requeue, CREATE_RETRY_BACKOFF);
        assert_eq!(p.status.failure_domain, spec().failure_domain);
        assert!(p.status.instance_id.is_none());
        // ADR-0178 Decision 2: the same status is the Provider-wide evidence.
        let refused = spec();
        let refusal = crate::reconciler::zone_skip::zone_refusal(&refused, &p.status)
            .expect("a zone refusal");
        assert_eq!((refusal.zone, refusal.size), (ZONE_A, TYPE_SMALL));

        // Inside the back-off: nothing is sent.
        fake.set_offered(ZONE_A, TYPE_SMALL, true);
        let waiting = pass(&fake, &spec(), Some(&p.status)).await;
        assert_eq!(fake.instance_count(), 0);
        assert!(waiting.requeue <= CREATE_RETRY_BACKOFF);
    }

    #[tokio::test]
    async fn no_capacity_is_zone_unavailable_and_the_wait_doubles() {
        let fake = FakeEc2::ca_central_1();
        fake.set_insufficient_capacity(ZONE_A, TYPE_SMALL, true);
        let first = pass(&fake, &spec(), None).await;
        assert_eq!(
            reason(&first.status, VM_CREATED).1,
            reasons::ZONE_UNAVAILABLE
        );
        let after = later(CREATE_RETRY_BACKOFF + Duration::from_secs(1));
        let second = converge(
            &fake,
            &target(),
            &machine(),
            &spec(),
            Some(&first.status),
            1,
            after,
        )
        .await;
        assert_eq!(second.status.create_failures, 2);
        assert_eq!(second.requeue, create_backoff(2));
    }

    #[tokio::test]
    async fn an_exhausted_quota_is_quota_exceeded() {
        let fake = FakeEc2::ca_central_1();
        fake.set_vcpu_quota(0);
        let p = pass(&fake, &spec(), None).await;
        assert_eq!(reason(&p.status, VM_CREATED).1, reasons::QUOTA_EXCEEDED);
    }

    /// ADR-0173 Decision 5: a new generation retries at once.
    #[tokio::test]
    async fn a_new_generation_is_not_held_by_the_old_back_off() {
        let fake = FakeEc2::ca_central_1();
        fake.set_offered(ZONE_A, TYPE_SMALL, false);
        let p = pass(&fake, &spec(), None).await;
        assert!(create_backoff_remaining(&p.status, 1, now()).is_some());
        assert!(create_backoff_remaining(&p.status, 2, now()).is_none());
    }

    #[tokio::test]
    async fn a_throttled_create_waits_and_is_not_a_failure() {
        let fake = FakeEc2::ca_central_1();
        // The tag search before the launch.
        fake.throttle_next(1);
        let p = pass(&fake, &spec(), None).await;
        assert_eq!(
            reason(&p.status, condition_types::READY).1,
            reasons::THROTTLED
        );
        assert_eq!(p.requeue, THROTTLED_REQUEUE);
        assert_eq!(p.status.create_failures, 0);
        assert!(find_condition(&p.status.conditions, VM_CREATED).is_none());
    }

    #[test]
    fn only_lasting_refusals_count_as_failed_creates() {
        let fault = banlieue_aws::AwsFault::new(400, "x", "y", "");
        assert_eq!(
            create_failure_reason(&AwsError::NotOffered(fault.clone())),
            Some(reasons::ZONE_UNAVAILABLE)
        );
        assert_eq!(
            create_failure_reason(&AwsError::IdempotentParameterMismatch(fault.clone())),
            Some(reasons::CREATE_REFUSED)
        );
        assert_eq!(
            create_failure_reason(&AwsError::Forbidden(fault.clone())),
            Some(reasons::CREATE_REFUSED)
        );
        assert_eq!(
            create_failure_reason(&AwsError::Server(fault.clone())),
            None
        );
        assert_eq!(
            create_failure_reason(&AwsError::Unauthenticated(fault)),
            None
        );
        assert_eq!(
            create_failure_reason(&AwsError::Transport("reset".into())),
            None
        );
    }

    // ---- observe -----------------------------------------------------------

    #[tokio::test]
    async fn a_running_instance_is_provisioned_with_its_addresses_and_zone_id() {
        let fake = FakeEc2::ca_central_1();
        let p = until_observed(&fake, &spec()).await;
        assert_eq!(p.status.instance_state.as_deref(), Some("running"));
        assert_eq!(p.status.initialization.provisioned, Some(true));
        assert_eq!(p.status.zone_id.as_deref(), Some(ZONE_A_ID));
        assert_eq!(p.status.observed_power_state, Some(PowerState::PoweredOn));
        let types: Vec<MachineAddressType> = p
            .status
            .addresses
            .iter()
            .map(|a| a.address_type.clone())
            .collect();
        assert_eq!(
            types,
            [
                MachineAddressType::InternalIP,
                MachineAddressType::InternalDNS
            ]
        );
        assert_eq!(
            reason(&p.status, condition_types::READY).0,
            condition_status::TRUE
        );
        assert_eq!(
            reason(&p.status, condition_types::GUEST_READY).1,
            reasons::AWAITING_GUEST
        );
        assert_eq!(p.status.observed_generation, Some(1));
        assert_eq!(p.requeue, FAST_POLL, "waiting for the guest");
    }

    /// ADR-0175 and ADR-0174 Decision 3: the ready line sets `GuestReady`,
    /// then IMDS goes off, once.
    #[tokio::test]
    async fn the_ready_line_is_guest_ready_and_turns_imds_off() {
        let fake = FakeEc2::ca_central_1();
        let p = until_observed(&fake, &spec()).await;
        let id = id(&p);
        fake.guest_reports_ready(&id);
        let ready = pass(&fake, &spec(), Some(&p.status)).await;
        assert!(ready.status.guest_installed);
        assert_eq!(
            reason(&ready.status, condition_types::GUEST_READY),
            (
                condition_status::TRUE.to_string(),
                reasons::GUEST_REPORTED_READY.to_string()
            )
        );
        assert!(ready.status.imds_disabled);
        assert_eq!(fake.imds_enabled(&id), Some(false));
        assert_eq!(ready.requeue, STEADY_REQUEUE);
    }

    /// `FakeEc2`, with the console replaced by fixed text.
    struct ScriptedEc2 {
        inner: FakeEc2,
        console: Mutex<Option<String>>,
        /// When set, what `DescribeVolumes` lists instead of the fake's.
        volumes: Mutex<Option<Vec<banlieue_aws::volume::Volume>>>,
    }

    #[async_trait]
    impl Ec2Api for ScriptedEc2 {
        async fn run_instance(&self, r: &RunInstancesRequest) -> banlieue_aws::Result<String> {
            self.inner.run_instance(r).await
        }
        async fn describe_instance(&self, i: &str) -> banlieue_aws::Result<Option<Instance>> {
            self.inner.describe_instance(i).await
        }
        async fn find_instances_by_tag(
            &self,
            k: &str,
            v: &str,
        ) -> banlieue_aws::Result<Vec<Instance>> {
            self.inner.find_instances_by_tag(k, v).await
        }
        async fn terminate_instance(&self, i: &str) -> banlieue_aws::Result<Option<InstanceState>> {
            self.inner.terminate_instance(i).await
        }
        async fn stop_instance(&self, i: &str) -> banlieue_aws::Result<InstanceState> {
            self.inner.stop_instance(i).await
        }
        async fn start_instance(&self, i: &str) -> banlieue_aws::Result<InstanceState> {
            self.inner.start_instance(i).await
        }
        async fn console_output(&self, i: &str) -> banlieue_aws::Result<String> {
            let scripted = self
                .console
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            match scripted {
                Some(text) => Ok(text),
                None => self.inner.console_output(i).await,
            }
        }
        async fn instance_reachable(&self, i: &str) -> banlieue_aws::Result<bool> {
            self.inner.instance_reachable(i).await
        }
        async fn tpm_ek_pub(&self, i: &str, k: EkKeyType) -> banlieue_aws::Result<TpmEkPub> {
            self.inner.tpm_ek_pub(i, k).await
        }
        async fn disable_instance_metadata(&self, i: &str) -> banlieue_aws::Result<()> {
            self.inner.disable_instance_metadata(i).await
        }
        async fn availability_zones(&self) -> banlieue_aws::Result<Vec<AvailabilityZone>> {
            self.inner.availability_zones().await
        }
        async fn instance_type_offerings(
            &self,
            t: &[String],
        ) -> banlieue_aws::Result<Vec<InstanceTypeOffering>> {
            self.inner.instance_type_offerings(t).await
        }
        async fn instance_types(
            &self,
            t: &[String],
        ) -> banlieue_aws::Result<Vec<InstanceTypeInfo>> {
            self.inner.instance_types(t).await
        }
        async fn describe_image(
            &self,
            i: &str,
        ) -> banlieue_aws::Result<Option<banlieue_aws::types::ImageInfo>> {
            self.inner.describe_image(i).await
        }
        async fn find_image_by_name(
            &self,
            n: &str,
        ) -> banlieue_aws::Result<Option<banlieue_aws::publish::ImageSummary>> {
            self.inner.find_image_by_name(n).await
        }
        async fn find_volumes_by_tag(
            &self,
            k: &str,
            v: &str,
        ) -> banlieue_aws::Result<Vec<banlieue_aws::volume::Volume>> {
            let scripted = self
                .volumes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            match scripted {
                Some(listed) => Ok(listed),
                None => self.inner.find_volumes_by_tag(k, v).await,
            }
        }
        async fn delete_volume(&self, v: &str) -> banlieue_aws::Result<()> {
            self.inner.delete_volume(v).await
        }
        async fn find_active_instances(&self) -> banlieue_aws::Result<Vec<Instance>> {
            self.inner.find_active_instances().await
        }
        async fn ec2_service_quota(
            &self,
            q: &str,
        ) -> banlieue_aws::Result<Option<banlieue_aws::quotas::ServiceQuota>> {
            self.inner.ec2_service_quota(q).await
        }
        async fn allocate_host(
            &self,
            r: &banlieue_aws::host::AllocateHostRequest,
        ) -> banlieue_aws::Result<String> {
            self.inner.allocate_host(r).await
        }
        async fn find_hosts_by_tag(
            &self,
            k: &str,
            v: &str,
        ) -> banlieue_aws::Result<Vec<banlieue_aws::host::Host>> {
            self.inner.find_hosts_by_tag(k, v).await
        }
        async fn release_host(&self, h: &str) -> banlieue_aws::Result<()> {
            self.inner.release_host(h).await
        }
        async fn set_instance_host(&self, i: &str, h: &str) -> banlieue_aws::Result<()> {
            self.inner.set_instance_host(i, h).await
        }
        fn throttling_sustained(&self) -> bool {
            self.inner.throttling_sustained()
        }
    }

    #[tokio::test]
    async fn a_ready_line_for_another_instance_is_never_taken() {
        let api = ScriptedEc2 {
            inner: FakeEc2::ca_central_1(),
            console: Mutex::new(Some(
                "[   12.3] banlieue-ec2-guest: GuestReady instance=i-0aaaaaaaaaaaaaaaa\r\n".into(),
            )),
            volumes: Mutex::new(None),
        };
        let p = until_observed(&api, &spec()).await;
        assert!(!p.status.guest_installed);
        assert!(!p.status.imds_disabled);
        assert_eq!(
            reason(&p.status, condition_types::GUEST_READY).1,
            reasons::READY_LINE_MISMATCH
        );
        assert_eq!(api.inner.imds_enabled(&id(&p)), Some(true));
    }

    /// ADR-0167: both EK public keys, as PEM, read again soon while EC2
    /// answers not found right after `running`.
    #[tokio::test]
    async fn a_tpm_machine_publishes_both_ek_public_keys_after_a_not_found() {
        let fake = FakeEc2::ca_central_1();
        fake.set_ek_not_found_reads(1);
        let mut s = spec();
        s.tpm_enabled = true;
        let p = until_observed(&fake, &s).await;
        assert!(p.status.tpm_endorsement_public_keys.is_empty());
        assert_eq!(p.requeue, FAST_POLL);
        let again = pass(&fake, &s, Some(&p.status)).await;
        let keys = &again.status.tpm_endorsement_public_keys;
        assert_eq!(keys.len(), 2);
        assert!(keys.iter().all(|k| k.starts_with(PEM_BEGIN)));
        assert_ne!(keys[0], keys[1]);
    }

    #[tokio::test]
    async fn a_machine_without_tpm_reads_no_ek() {
        let fake = FakeEc2::ca_central_1();
        let p = until_observed(&fake, &spec()).await;
        assert!(p.status.tpm_endorsement_public_keys.is_empty());
    }

    #[tokio::test]
    async fn powered_off_stops_then_powered_on_starts_and_guest_ready_is_sticky() {
        let fake = FakeEc2::ca_central_1();
        let p = until_observed(&fake, &spec()).await;
        fake.guest_reports_ready(&id(&p));
        let ready = pass(&fake, &spec(), Some(&p.status)).await;

        let mut off = spec();
        off.desired_power_state = PowerState::PoweredOff;
        let stopping = pass(&fake, &off, Some(&ready.status)).await;
        assert_eq!(stopping.status.instance_state.as_deref(), Some("stopping"));
        assert_eq!(
            reason(&stopping.status, condition_types::READY).1,
            reasons::AWAITING_POWER_STATE
        );
        let stopped = pass(&fake, &off, Some(&stopping.status)).await;
        assert_eq!(stopped.status.instance_state.as_deref(), Some("stopped"));
        assert_eq!(
            stopped.status.observed_power_state,
            Some(PowerState::PoweredOff)
        );
        assert_eq!(
            reason(&stopped.status, condition_types::READY).0,
            condition_status::TRUE
        );
        assert_eq!(stopped.status.initialization.provisioned, Some(true));

        let starting = pass(&fake, &spec(), Some(&stopped.status)).await;
        assert_eq!(starting.status.instance_state.as_deref(), Some("pending"));
        let running = pass(&fake, &spec(), Some(&starting.status)).await;
        assert_eq!(running.status.instance_state.as_deref(), Some("running"));
        assert!(running.status.guest_installed, "GuestReady is sticky");
        assert_eq!(
            reason(&running.status, condition_types::GUEST_READY).0,
            condition_status::TRUE
        );
    }

    #[tokio::test]
    async fn a_stored_instance_of_another_owner_is_dropped_and_left_alone() {
        let fake = FakeEc2::ca_central_1();
        let foreign = launch_owned(&fake, OTHER_UID, MACHINE_NAMESPACE).await;
        let prior = EC2MachineStatus {
            instance_id: Some(foreign.clone()),
            ..Default::default()
        };
        let p = pass(&fake, &spec(), Some(&prior)).await;
        assert!(p.status.instance_id.is_none());
        assert_eq!(reason(&p.status, VM_CREATED).1, reasons::FOREIGN_RESOURCE);
        assert_eq!(fake.peek_state(&foreign), Some(InstanceState::Running));
        assert_eq!(fake.instance_count(), 1);
    }

    #[tokio::test]
    async fn an_instance_terminated_elsewhere_is_reported_not_replaced() {
        let fake = FakeEc2::ca_central_1();
        let p = until_observed(&fake, &spec()).await;
        fake.terminate_instance(&id(&p)).await.expect("terminates");
        let gone = pass(&fake, &spec(), Some(&p.status)).await;
        assert_eq!(
            reason(&gone.status, condition_types::READY).1,
            reasons::INSTANCE_TERMINATED
        );
        assert!(gone.status.addresses.is_empty());
        // Once EC2 drops it, it stays reported and nothing is launched.
        let mut last = gone;
        for _ in 0..=banlieue_aws::fake::DEFAULT_TERMINATED_DESCRIBES {
            last = pass(&fake, &spec(), Some(&last.status)).await;
        }
        assert_eq!(
            reason(&last.status, condition_types::READY).1,
            reasons::INSTANCE_TERMINATED
        );
        assert_eq!(fake.instance_count(), 0);
    }

    #[tokio::test]
    async fn a_throttled_describe_keeps_what_is_known() {
        let fake = FakeEc2::ca_central_1();
        let p = until_observed(&fake, &spec()).await;
        fake.throttle_next(1);
        let t = pass(&fake, &spec(), Some(&p.status)).await;
        assert_eq!(t.requeue, THROTTLED_REQUEUE);
        assert_eq!(t.status.addresses, p.status.addresses);
        assert_eq!(t.provider_id, p.provider_id);
    }

    // ---- pure helpers ----------------------------------------------------

    #[test]
    fn power_maps_both_ways() {
        assert_eq!(
            observed_power(&InstanceState::Pending),
            Some(PowerState::PoweredOn)
        );
        assert_eq!(
            observed_power(&InstanceState::Stopping),
            Some(PowerState::PoweredOff)
        );
        assert_eq!(observed_power(&InstanceState::Terminated), None);
        assert_eq!(
            power_change(&PowerState::PoweredOff, &InstanceState::Running),
            Some(PowerChange::Stop)
        );
        assert_eq!(
            power_change(&PowerState::PoweredOn, &InstanceState::Stopped),
            Some(PowerChange::Start)
        );
        assert_eq!(
            power_change(&PowerState::PoweredOn, &InstanceState::Stopping),
            None
        );
        assert!(at_desired_power(
            &PowerState::PoweredOff,
            &InstanceState::Stopped
        ));
        assert!(!at_desired_power(
            &PowerState::PoweredOff,
            &InstanceState::Stopping
        ));
    }

    #[test]
    fn the_guest_cadence_is_fast_then_slow() {
        let t = now();
        assert_eq!(guest_poll_interval(None, t), FAST_POLL);
        assert_eq!(guest_poll_interval(Some(t), t), FAST_POLL);
        let old = t - FAST_POLL_WINDOW;
        assert_eq!(guest_poll_interval(Some(old), t), SLOW_POLL);
    }

    // ---- delete --------------------------------------------------------------

    /// Terminating or terminated (the fake settles a terminate on the next
    /// describe, which the same pass's tag search may be).
    fn terminating(fake: &FakeEc2, id: &str) -> bool {
        fake.peek_state(id).is_some_and(|s| s.is_gone())
    }

    async fn finalize_now(api: &dyn Ec2Api, prior: Option<&EC2MachineStatus>) -> Finalized {
        finalize(api, &target(), &machine(), prior, now())
            .await
            .expect("finalize")
    }

    /// Finalizer passes from `prior` until done; panics past `max` passes.
    async fn finalize_until_done(
        api: &dyn Ec2Api,
        prior: Option<&EC2MachineStatus>,
        max: usize,
    ) -> usize {
        let mut status = prior.cloned();
        for n in 1..=max {
            match finalize_now(api, status.as_ref()).await {
                Finalized::Done => return n,
                Finalized::Waiting(next, after) => {
                    assert_eq!(after, DELETE_POLL);
                    status = Some(*next);
                }
            }
        }
        panic!("not done after {max} passes");
    }

    /// The ownership tags `target()` puts on this machine's resources.
    fn our_tags() -> std::collections::BTreeMap<String, String> {
        target().ownership(UID, MACHINE_NAMESPACE).to_map()
    }

    #[tokio::test]
    async fn deletion_terminates_the_instance_then_waits_for_its_volume() {
        let fake = FakeEc2::ca_central_1();
        let p = until_observed(&fake, &spec()).await;
        let id = id(&p);
        let Finalized::Waiting(status, after) = finalize_now(&fake, Some(&p.status)).await else {
            panic!("waits for the terminate");
        };
        assert_eq!(after, DELETE_POLL);
        assert!(terminating(&fake, &id));
        // Terminated now; the root volume is still deleting with it.
        let Finalized::Waiting(status, _) = finalize_now(&fake, Some(&status)).await else {
            panic!("waits for the root volume");
        };
        assert_eq!(finalize_now(&fake, Some(&status)).await, Finalized::Done);
        assert!(fake.volume_ids().is_empty());
    }

    /// A volume kept after the terminate (`DeleteOnTermination` off) turns
    /// `available` and is deleted; the finalizer stays until it is gone.
    #[tokio::test]
    async fn deletion_deletes_a_leftover_available_volume() {
        let fake = FakeEc2::ca_central_1();
        let p = until_observed(&fake, &spec()).await;
        let data = fake
            .attach_volume(&id(&p), our_tags(), false)
            .expect("attached");
        let passes = finalize_until_done(&fake, Some(&p.status), 6).await;
        assert!(passes >= 3, "terminate, then delete, then gone: {passes}");
        assert_eq!(fake.peek_volume_state(&data), None);
    }

    /// While a volume is still attached the finalizer requeues; it never
    /// deletes an in-use volume (EC2 would refuse it) and never finishes.
    #[tokio::test]
    async fn deletion_waits_while_a_volume_is_in_use() {
        let fake = FakeEc2::ca_central_1();
        let elsewhere = launch_owned(&fake, OTHER_UID, MACHINE_NAMESPACE).await;
        let attached = fake
            .attach_volume(&elsewhere, our_tags(), false)
            .expect("attached");
        for _ in 0..3 {
            assert!(matches!(
                finalize_now(&fake, None).await,
                Finalized::Waiting(_, DELETE_POLL)
            ));
        }
        assert_eq!(
            fake.peek_volume_state(&attached),
            Some(banlieue_aws::volume::VolumeState::InUse)
        );
        assert_eq!(fake.peek_state(&elsewhere), Some(InstanceState::Running));
    }

    /// A volume carrying this machine's UID but another Provider's or
    /// kind's tag is not ours: never deleted, and it does not hold the
    /// finalizer.
    #[tokio::test]
    async fn deletion_never_touches_a_volume_not_fully_tagged_as_ours() {
        let fake = FakeEc2::ca_central_1();
        let mut other_provider = our_tags();
        other_provider.insert(TAG_PROVIDER.into(), "banlieue-system.ec2-other".into());
        let mut other_kind = our_tags();
        other_kind.insert(TAG_OWNER_KIND.into(), "VMImage".into());
        let a = fake.add_volume(ZONE_A, other_provider);
        let b = fake.add_volume(ZONE_A, other_kind);
        assert_eq!(finalize_now(&fake, None).await, Finalized::Done);
        for v in [a, b] {
            assert_eq!(
                fake.peek_volume_state(&v),
                Some(banlieue_aws::volume::VolumeState::Available)
            );
        }
    }

    /// A describe that still lists a volume EC2 has already deleted (a
    /// stale read): the delete answers not found, which is success.
    #[tokio::test]
    async fn a_volume_already_gone_when_deleted_is_success() {
        let fake = FakeEc2::ca_central_1();
        fake.add_volume(ZONE_A, our_tags());
        let stale = fake
            .find_volumes_by_tag(TAG_OWNER_UID, UID)
            .await
            .expect("lists");
        let api = ScriptedEc2 {
            inner: fake,
            console: Mutex::new(None),
            volumes: Mutex::new(Some(stale.clone())),
        };
        api.inner
            .delete_volume(&stale[0].volume_id)
            .await
            .expect("deletes");
        // Shown deleting once, then gone from the fake.
        api.inner
            .find_volumes_by_tag(TAG_OWNER_UID, UID)
            .await
            .expect("lists");
        api.inner
            .find_volumes_by_tag(TAG_OWNER_UID, UID)
            .await
            .expect("lists");
        assert!(api.inner.volume_ids().is_empty());
        // The stale list still names it as available: the delete answers
        // not found, which is gone, so the pass is done.
        assert_eq!(finalize_now(&api, None).await, Finalized::Done);
    }

    #[test]
    fn a_volume_is_ours_only_with_every_ownership_tag() {
        let volume = |tags| banlieue_aws::volume::Volume {
            volume_id: "vol-0123456789abcdef0".into(),
            state: banlieue_aws::volume::VolumeState::Available,
            zone_name: ZONE_A.into(),
            attachments: Vec::new(),
            tags,
        };
        assert!(volume_is_ours(&volume(our_tags()), &target(), &machine()));
        for key in [TAG_OWNER_UID, TAG_OWNER_KIND, TAG_PROVIDER] {
            let mut tags = our_tags();
            tags.remove(key);
            assert!(
                !volume_is_ours(&volume(tags), &target(), &machine()),
                "without {key}"
            );
        }
    }

    /// A machine deleted right after its create: the instance that is not
    /// visible yet is waited for, then terminated, never leaked.
    #[tokio::test]
    async fn deletion_right_after_the_create_waits_for_the_instance() {
        let fake = FakeEc2::ca_central_1();
        fake.set_visibility_delay(2);
        let p = pass(&fake, &spec(), None).await;
        let id = id(&p);
        // Neither the describe nor the tag search shows it yet.
        let Finalized::Waiting(status, _) = finalize_now(&fake, Some(&p.status)).await else {
            panic!("waits for visibility");
        };
        assert_eq!(fake.peek_state(&id), Some(InstanceState::Pending));
        let Finalized::Waiting(status, _) = finalize_now(&fake, Some(&status)).await else {
            panic!("terminating");
        };
        assert!(terminating(&fake, &id));
        finalize_until_done(&fake, Some(&status), 3).await;
    }

    /// Past the visibility grace, an instance never seen is gone.
    #[tokio::test]
    async fn an_unseen_instance_past_the_grace_is_gone() {
        let fake = FakeEc2::ca_central_1();
        let prior = EC2MachineStatus {
            instance_id: Some("i-0123456789abcdef0".into()),
            ..Default::default()
        };
        assert_eq!(finalize_now(&fake, Some(&prior)).await, Finalized::Done);
    }

    #[tokio::test]
    async fn deletion_terminates_an_instance_only_the_tag_names() {
        let fake = FakeEc2::ca_central_1();
        let orphan = launch_owned(&fake, UID, MACHINE_NAMESPACE).await;
        assert!(matches!(
            finalize_now(&fake, None).await,
            Finalized::Waiting(..)
        ));
        assert!(terminating(&fake, &orphan));
    }

    #[tokio::test]
    async fn deletion_never_terminates_a_foreign_stored_instance() {
        let fake = FakeEc2::ca_central_1();
        let foreign = launch_owned(&fake, OTHER_UID, MACHINE_NAMESPACE).await;
        let prior = EC2MachineStatus {
            instance_id: Some(foreign.clone()),
            instance_state: Some("running".into()),
            ..Default::default()
        };
        assert_eq!(finalize_now(&fake, Some(&prior)).await, Finalized::Done);
        assert_eq!(fake.peek_state(&foreign), Some(InstanceState::Running));
    }

    #[tokio::test]
    async fn deleting_a_machine_that_never_launched_is_done() {
        let fake = FakeEc2::ca_central_1();
        assert_eq!(finalize_now(&fake, None).await, Finalized::Done);
    }

    #[tokio::test]
    async fn a_throttled_deletion_waits() {
        let fake = FakeEc2::ca_central_1();
        let p = until_observed(&fake, &spec()).await;
        fake.throttle_next(1);
        let Finalized::Waiting(_, after) = finalize_now(&fake, Some(&p.status)).await else {
            panic!("waits");
        };
        assert_eq!(after, THROTTLED_REQUEUE);
        assert_eq!(fake.peek_state(&id(&p)), Some(InstanceState::Running));
    }

    // ---- wiring ----------------------------------------------------------

    /// Another Provider's machine is skipped before any API call (bug-178):
    /// the offline client would fail any request.
    #[tokio::test]
    async fn a_machine_of_another_provider_is_not_served() {
        let url = "http://127.0.0.1:1".parse().expect("url");
        let client = kube::Client::try_from(kube::Config::new(url)).expect("client");
        let ctx = Context::new(
            client,
            Some(HOME.into()),
            Arc::new(crate::client::StaticClientFactory::new(Arc::new(
                FakeEc2::ca_central_1(),
            ))),
            Some(PROVIDER.into()),
        );
        let mut s = spec();
        s.provider_ref.name = "ec2-other".into();
        let machine = EC2Machine {
            metadata: ObjectMeta {
                name: Some(NAME.into()),
                namespace: Some(HOME.into()),
                uid: Some(UID.into()),
                ..Default::default()
            },
            spec: s,
            status: None,
        };
        let action = reconcile(Arc::new(machine), Arc::new(ctx))
            .await
            .expect("skipped");
        assert_eq!(
            format!("{action:?}"),
            format!("{:?}", Action::await_change())
        );
    }

    /// The same AWS refusal on two passes publishes the same `Ready`
    /// message: AWS gives each response a new request ID, and a status
    /// that carried it would change on every pass, wake the machine's own
    /// watch at once and turn the error requeue into a hot loop.
    #[test]
    fn a_repeated_aws_refusal_publishes_the_same_message() {
        let refused = |request_id: &str| {
            banlieue_aws::classify(banlieue_aws::AwsFault::new(
                403,
                "AccessDeniedException",
                "not authorized",
                request_id,
            ))
        };

        let first = aws_error(EC2MachineStatus::default(), &refused("req-1"), None, 1);
        let second = aws_error(first.status.clone(), &refused("req-2"), None, 1);

        let message = |pass: &Pass| {
            find_condition(&pass.status.conditions, condition_types::READY)
                .expect("Ready")
                .message
                .clone()
        };
        assert!(!message(&first).contains("req-1"));
        assert_eq!(message(&first), message(&second));
        assert_eq!(first.status, second.status);
    }

    // ---- Nitro Enclaves (ADR-0187, ADR-0197) ------------------------------

    #[tokio::test]
    async fn an_enclave_machine_launches_as_an_enclave_parent() {
        let fake = enclave_fake();
        let p = until_observed(&fake, &enclave_spec()).await;
        assert_eq!(fake.peek_enclave_enabled(&id(&p)), Some(true));
        assert!(p.status.enclave_enabled, "read back from DescribeInstances");
    }

    #[tokio::test]
    async fn a_plain_machine_reports_enclaves_off() {
        let fake = FakeEc2::ca_central_1();
        let p = until_observed(&fake, &spec()).await;
        assert_eq!(fake.peek_enclave_enabled(&id(&p)), Some(false));
        assert!(!p.status.enclave_enabled);
    }

    /// `status.enclaveEnabled` is EC2's word, never the spec's: a stored
    /// instance EC2 describes with enclaves off reads off.
    #[tokio::test]
    async fn status_enclave_enabled_follows_ec2_not_the_spec() {
        let fake = FakeEc2::ca_central_1();
        let p = until_observed(&fake, &spec()).await;
        let prior = EC2MachineStatus {
            enclave_enabled: true,
            ..p.status
        };
        let again = pass(&fake, &spec(), Some(&prior)).await;
        assert!(!again.status.enclave_enabled);
    }

    /// FakeEc2 refuses an enclave on a type without support, as EC2 did:
    /// the refusal is a failed create with EC2's words, and nothing runs.
    #[tokio::test]
    async fn an_enclave_on_an_unsupported_type_is_a_refused_create() {
        let fake = FakeEc2::ca_central_1();
        let s = EC2MachineSpec {
            instance_type: TYPE_SMALL.into(),
            ..enclave_spec()
        };
        let p = pass(&fake, &s, None).await;
        assert_eq!(fake.instance_count(), 0);
        assert!(p.status.instance_id.is_none());
        let created = find_condition(&p.status.conditions, VM_CREATED).expect("VMCreated");
        assert_eq!(created.status, condition_status::FALSE);
        assert_eq!(created.reason, reasons::CREATE_REFUSED);
        assert!(
            created.message.contains("Nitro Enclaves") && created.message.contains(TYPE_SMALL),
            "{}",
            created.message
        );
        assert_eq!(p.status.create_failures, 1);
        assert_eq!(p.requeue, create_backoff(1));
    }

    /// An instance tagged as this machine's but launched without enclaves is
    /// not adopted by an enclave machine, and the refusal waits out the
    /// back-off instead of being counted again on every pass.
    #[tokio::test]
    async fn a_tagged_instance_without_enclaves_is_not_adopted_by_an_enclave_machine() {
        let fake = enclave_fake();
        let existing = launch_owned(&fake, UID, MACHINE_NAMESPACE).await;
        let p = pass(&fake, &enclave_spec(), None).await;
        assert!(p.status.instance_id.is_none());
        assert_eq!(fake.instance_count(), 1, "nothing new launched");
        let created = find_condition(&p.status.conditions, VM_CREATED).expect("VMCreated");
        assert_eq!(created.status, condition_status::FALSE);
        assert_eq!(created.reason, reasons::ENCLAVE_MISMATCH);
        assert!(created.message.contains(&existing), "{}", created.message);
        assert_eq!(p.status.create_failures, 1);
        assert_eq!(p.requeue, create_backoff(1));

        let again = pass(&fake, &enclave_spec(), Some(&p.status)).await;
        assert_eq!(again.status.create_failures, 1, "not counted twice");
        assert!(again.status.instance_id.is_none());
        assert!(again.requeue <= create_backoff(1));
    }

    #[tokio::test]
    async fn a_tagged_enclave_instance_is_not_adopted_by_a_plain_machine() {
        let fake = enclave_fake();
        let enclave = until_observed(&fake, &enclave_spec()).await;
        let p = pass(&fake, &spec(), None).await;
        assert!(p.status.instance_id.is_none());
        assert_eq!(fake.instance_count(), 1);
        assert_eq!(reason(&p.status, VM_CREATED).1, reasons::ENCLAVE_MISMATCH);
        assert!(
            find_condition(&p.status.conditions, VM_CREATED)
                .expect("VMCreated")
                .message
                .contains(&id(&enclave))
        );
    }

    /// A tagged instance whose option matches is adopted as before.
    #[tokio::test]
    async fn a_tagged_enclave_instance_is_adopted_by_an_enclave_machine() {
        let fake = enclave_fake();
        let first = until_observed(&fake, &enclave_spec()).await;
        let p = pass(&fake, &enclave_spec(), None).await;
        assert_eq!(id(&p), id(&first));
        assert!(p.status.enclave_enabled);
    }

    fn scripted(fake: FakeEc2) -> ScriptedEc2 {
        ScriptedEc2 {
            inner: fake,
            console: Mutex::new(None),
            volumes: Mutex::new(None),
        }
    }

    fn set_console(api: &ScriptedEc2, text: String) {
        *api.console
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(text);
    }

    fn ready_line(id: &str) -> String {
        format!("[   15.0] banlieue-ec2-guest: GuestReady instance={id}\r\n")
    }

    fn running_line(id: &str, boot: &str) -> String {
        format!("[   14.0] banlieue-ec2-guest: EnclaveRunning instance={id} boot={boot}\r\n")
    }

    fn stopped_line(id: &str, boot: &str, word: &str) -> String {
        format!(
            "[  400.0] banlieue-ec2-guest: EnclaveStopped instance={id} boot={boot} reason={word}\r\n"
        )
    }

    fn enclave_condition(status: &EC2MachineStatus) -> Option<(String, String, String)> {
        find_condition(&status.conditions, condition_types::ENCLAVE_RUNNING)
            .map(|c| (c.status.clone(), c.reason.clone(), c.message.clone()))
    }

    /// ADR-0197 Decision 3: running, then stopped after `GuestReady` (which
    /// stays sticky), then running again on a later boot; every pass at
    /// `STEADY_REQUEUE`, never sooner for the enclave.
    #[tokio::test]
    async fn enclave_running_follows_the_latest_line_after_guest_ready() {
        let api = scripted(enclave_fake());
        let s = enclave_spec();
        let p = until_observed(&api, &s).await;
        let id = id(&p);
        assert_eq!(enclave_condition(&p.status), None, "no line, no condition");

        set_console(
            &api,
            format!("{}{}", running_line(&id, "b1"), ready_line(&id)),
        );
        let ready = pass(&api, &s, Some(&p.status)).await;
        assert!(ready.status.guest_installed);
        let (state, why, message) = enclave_condition(&ready.status).expect("EnclaveRunning");
        assert_eq!(state, condition_status::TRUE);
        assert_eq!(why, reasons::ENCLAVE_RUNNING);
        assert!(message.contains("b1"), "{message}");
        assert_eq!(ready.requeue, STEADY_REQUEUE);

        set_console(
            &api,
            format!(
                "{}{}{}",
                running_line(&id, "b1"),
                ready_line(&id),
                stopped_line(&id, "b1", "exited")
            ),
        );
        let stopped = pass(&api, &s, Some(&ready.status)).await;
        let (state, why, message) = enclave_condition(&stopped.status).expect("EnclaveRunning");
        assert_eq!(state, condition_status::FALSE);
        assert_eq!(why, reasons::ENCLAVE_STOPPED);
        assert!(message.contains("exited"), "{message}");
        assert_eq!(
            reason(&stopped.status, condition_types::GUEST_READY).0,
            condition_status::TRUE,
            "GuestReady stays sticky"
        );
        assert_eq!(
            reason(&stopped.status, condition_types::READY).0,
            condition_status::TRUE,
            "Ready does not depend on the enclave"
        );
        assert_eq!(stopped.requeue, STEADY_REQUEUE, "no shorter requeue");

        set_console(&api, running_line(&id, "b2"));
        let back = pass(&api, &s, Some(&stopped.status)).await;
        let (state, _, message) = enclave_condition(&back.status).expect("EnclaveRunning");
        assert_eq!(state, condition_status::TRUE);
        assert!(message.contains("b2"), "{message}");
        assert!(back.status.guest_installed);
    }

    /// A stopped parent runs no enclave: the last report is cleared rather
    /// than left saying `True` (status mirrors infra). Absent, not `False`,
    /// so a pool never reaps a member for being powered off.
    #[tokio::test]
    async fn enclave_running_is_cleared_while_the_instance_is_not_running() {
        let api = scripted(enclave_fake());
        let s = enclave_spec();
        let p = until_observed(&api, &s).await;
        let id = id(&p);
        set_console(
            &api,
            format!("{}{}", running_line(&id, "b1"), ready_line(&id)),
        );
        let ready = pass(&api, &s, Some(&p.status)).await;
        assert!(enclave_condition(&ready.status).is_some());

        let mut off = s.clone();
        off.desired_power_state = PowerState::PoweredOff;
        let stopping = pass(&api, &off, Some(&ready.status)).await;
        assert_eq!(stopping.status.instance_state.as_deref(), Some("stopping"));
        assert_eq!(enclave_condition(&stopping.status), None);
        let stopped = pass(&api, &off, Some(&stopping.status)).await;
        assert_eq!(stopped.status.instance_state.as_deref(), Some("stopped"));
        assert_eq!(enclave_condition(&stopped.status), None);
    }

    /// A line naming another instance never moves this machine's condition,
    /// and a console with no enclave line leaves the last report standing.
    #[tokio::test]
    async fn another_instances_enclave_line_is_ignored() {
        let api = scripted(enclave_fake());
        let s = enclave_spec();
        let p = until_observed(&api, &s).await;
        let id = id(&p);
        set_console(
            &api,
            format!("{}{}", running_line(&id, "b1"), ready_line(&id)),
        );
        let ready = pass(&api, &s, Some(&p.status)).await;

        set_console(&api, stopped_line("i-0aaaaaaaaaaaaaaaa", "b9", "exited"));
        let after = pass(&api, &s, Some(&ready.status)).await;
        assert_eq!(
            enclave_condition(&after.status).expect("kept").0,
            condition_status::TRUE
        );

        set_console(&api, String::new());
        let quiet = pass(&api, &s, Some(&after.status)).await;
        assert_eq!(
            enclave_condition(&quiet.status).expect("kept").0,
            condition_status::TRUE
        );
    }

    /// A machine without an enclave never reports `EnclaveRunning`, whatever
    /// the console says.
    #[tokio::test]
    async fn a_plain_machine_never_reports_enclave_running() {
        let api = scripted(FakeEc2::ca_central_1());
        let p = until_observed(&api, &spec()).await;
        let id = id(&p);
        set_console(
            &api,
            format!("{}{}", ready_line(&id), stopped_line(&id, "b1", "exited")),
        );
        let ready = pass(&api, &spec(), Some(&p.status)).await;
        assert!(ready.status.guest_installed);
        assert_eq!(enclave_condition(&ready.status), None);
        let again = pass(&api, &spec(), Some(&ready.status)).await;
        assert_eq!(enclave_condition(&again.status), None);
    }

    /// A console that cannot be read leaves `EnclaveRunning` as it was.
    #[test]
    fn an_unreadable_console_leaves_enclave_running_unchanged() {
        let id = "i-0123456789abcdef0";
        let mut status = EC2MachineStatus::default();
        read_enclave(&Ok(stopped_line(id, "b1", "exited")), id, &mut status, 1);
        let before = enclave_condition(&status).expect("set");
        read_enclave(
            &Err(banlieue_aws::Error::Invalid("unreadable".into())),
            id,
            &mut status,
            1,
        );
        assert_eq!(enclave_condition(&status), Some(before));
    }
}
