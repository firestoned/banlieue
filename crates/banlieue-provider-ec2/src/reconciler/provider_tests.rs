// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for the `Provider` reconciler, against `FakeEc2`'s
//! `ca-central-1` (three zones, `t3.small` and `m7i.large` offered in all).

#[cfg(test)]
mod tests {
    use banlieue_api::banlieue::{InstanceSizeMapping, ProviderCapabilities, ZonedInstanceSize};
    use banlieue_aws::FakeEc2;
    use banlieue_aws::quotas::{QUOTA_G_AND_VT, QUOTA_STANDARD};
    use banlieue_aws::types::{InstanceState, InstanceTypeInfo};
    use banlieue_provider_sdk::status::find_condition;

    use super::super::*;
    use crate::test_support::{
        self, ENDPOINT, PROVIDER, REGION, TYPE_LARGE, TYPE_SMALL, ZONE_A, ZONE_A_ID, ZONE_B,
        ZONE_D, launch_owned, network, size, storage,
    };

    const NO_TPM_TYPE: &str = "t2.micro";
    /// `FakeEc2::ca_central_1`'s standard vCPU quota.
    const PRESET_QUOTA: u32 = 16;
    /// A type in the G and VT bucket, and one in a bucket with no mapped
    /// quota code.
    const GPU_TYPE: &str = "g5.xlarge";
    const UNMAPPED_TYPE: &str = "dl1.24xlarge";
    const GPU_VCPUS: u32 = 4;
    const UNKNOWN_TYPE: &str = "x9.huge";

    fn caps(sizes: Vec<InstanceSizeMapping>) -> ProviderCapabilities {
        ProviderCapabilities {
            instance_sizes: sizes,
            storage_classes: vec![storage("ssd", "gp3")],
            network_classes: vec![network("lan", &[ZONE_A, ZONE_B, ZONE_D])],
            features: Vec::new(),
            device_classes: Vec::new(),
        }
    }

    async fn status_for(capabilities: ProviderCapabilities, fake: &FakeEc2) -> ProviderStatus {
        probe(fake, &test_support::provider(capabilities), 1, None)
            .await
            .expect("probe")
    }

    fn zones(status: &ProviderStatus) -> Vec<String> {
        status
            .failure_domains
            .iter()
            .map(|fd| fd.attributes.raw[KEY_ZONE].clone())
            .collect()
    }

    fn ready(status: &ProviderStatus) -> (String, String, String) {
        let c = find_condition(&status.conditions, condition_types::READY).expect("Ready");
        (c.status.clone(), c.reason.clone(), c.message.clone())
    }

    fn no_tpm_type() -> InstanceTypeInfo {
        InstanceTypeInfo {
            instance_type: NO_TPM_TYPE.into(),
            default_vcpus: 1,
            default_cores: 1,
            default_threads_per_core: 1,
            memory_mib: 1024,
            architectures: vec!["x86_64".into()],
            nitro_tpm_supported: false,
            nitro_tpm_versions: Vec::new(),
            boot_modes: vec!["legacy-bios".into()],
            nitro_enclaves_supported: false,
        }
    }

    /// ADR-0158 Decision 3: the zones are the ones that offer a mapped type,
    /// never a fixed list of three.
    #[tokio::test]
    async fn one_failure_domain_per_zone_that_offers_a_mapped_type() {
        let fake = FakeEc2::ca_central_1();
        fake.set_offered(ZONE_D, TYPE_SMALL, false);
        let status = status_for(caps(vec![size("small", TYPE_SMALL)]), &fake).await;
        assert_eq!(zones(&status), [ZONE_A, ZONE_B]);
        assert_eq!(ready(&status).0, condition_status::TRUE);
    }

    #[tokio::test]
    async fn a_failure_domain_names_its_zone_and_zone_id() {
        let fake = FakeEc2::ca_central_1();
        let status = status_for(caps(vec![size("small", TYPE_SMALL)]), &fake).await;
        let fd = &status.failure_domains[0];
        assert_eq!(fd.name, format!("{PROVIDER}-{ZONE_A}"));
        assert_eq!(fd.labels[LABEL_NAME], fd.name);
        assert_eq!(fd.labels[KEY_ZONE], ZONE_A);
        assert_eq!(fd.attributes.raw[KEY_ZONE], ZONE_A);
        assert_eq!(fd.attributes.raw[RAW_KEY_ZONE_ID], ZONE_A_ID);
        assert_eq!(fd.attributes.raw[RAW_KEY_REGION], REGION);
        assert_eq!(fd.attributes.raw[RAW_KEY_ENDPOINT], ENDPOINT);
        assert_eq!(fd.attributes.raw[RAW_KEY_VM_CLASSES], "small");
        assert_eq!(fd.attributes.raw[RAW_KEY_TPM_VM_CLASSES], "small");
        assert_eq!(fd.attributes.available_storage_classes, ["ssd"]);
        assert_eq!(fd.attributes.available_network_classes, ["lan"]);
        // The fake's raised standard quota (16 vCPUs), with nothing running.
        assert_eq!(
            fd.attributes.capacity.as_ref().and_then(|c| c.cpus),
            Some(PRESET_QUOTA)
        );
    }

    #[test]
    fn a_long_failure_domain_name_is_hashed_to_a_label_value() {
        let long = "p".repeat(80);
        let name = failure_domain_name(&long, ZONE_A);
        assert!(name.len() <= banlieue_provider_sdk::naming::MAX_NAME_LEN);
    }

    /// ADR-0167 Decision 5: a class whose type has no NitroTPM is offered,
    /// but not as a TPM class.
    #[tokio::test]
    async fn a_type_without_nitro_tpm_is_not_a_tpm_class() {
        let fake = FakeEc2::ca_central_1();
        fake.add_instance_type(no_tpm_type());
        fake.set_offered(ZONE_A, NO_TPM_TYPE, true);
        let status = status_for(
            caps(vec![size("tiny", NO_TPM_TYPE), size("large", TYPE_LARGE)]),
            &fake,
        )
        .await;
        let fd = &status.failure_domains[0];
        assert_eq!(fd.attributes.raw[RAW_KEY_VM_CLASSES], "tiny,large");
        assert_eq!(fd.attributes.raw[RAW_KEY_TPM_VM_CLASSES], "large");
    }

    const ARM_TYPE: &str = "m8g.large";

    fn arm_type() -> InstanceTypeInfo {
        InstanceTypeInfo {
            instance_type: ARM_TYPE.into(),
            default_vcpus: 2,
            default_cores: 2,
            default_threads_per_core: 1,
            memory_mib: 8192,
            architectures: vec!["arm64".into()],
            nitro_tpm_supported: true,
            nitro_tpm_versions: vec!["2.0".into()],
            boot_modes: vec!["uefi".into()],
            nitro_enclaves_supported: false,
        }
    }

    /// The scheduler matches a `VMImage`'s architecture against these
    /// (roadmap 24 phase E): each class under the architecture of its type.
    #[tokio::test]
    async fn classes_are_published_by_architecture() {
        let fake = FakeEc2::ca_central_1();
        fake.add_instance_type(arm_type());
        fake.set_offered(ZONE_A, ARM_TYPE, true);
        let status = status_for(
            caps(vec![size("arm", ARM_TYPE), size("large", TYPE_LARGE)]),
            &fake,
        )
        .await;
        let fd = &status.failure_domains[0];
        assert_eq!(fd.attributes.raw[KEY_ZONE], ZONE_A);
        assert_eq!(fd.attributes.raw[RAW_KEY_AMD64_VM_CLASSES], "large");
        assert_eq!(fd.attributes.raw[RAW_KEY_ARM64_VM_CLASSES], "arm");
    }

    /// Both keys are published even when one architecture has no class, so
    /// an empty list means "none", not "unknown".
    #[tokio::test]
    async fn an_architecture_with_no_class_is_published_empty() {
        let fake = FakeEc2::ca_central_1();
        let status = status_for(caps(vec![size("small", TYPE_SMALL)]), &fake).await;
        let raw = &status.failure_domains[0].attributes.raw;
        assert_eq!(raw[RAW_KEY_AMD64_VM_CLASSES], "small");
        assert_eq!(raw[RAW_KEY_ARM64_VM_CLASSES], "");
    }

    #[test]
    fn architecture_lists_need_every_type_described() {
        let region = RegionView::default();
        assert_eq!(architecture_lists(&region, &[("small", TYPE_SMALL)]), None);
    }

    #[test]
    fn architecture_lists_split_by_ec2_architecture_name() {
        let mut amd = no_tpm_type();
        amd.instance_type = TYPE_SMALL.into();
        let region = RegionView {
            types: vec![amd, arm_type()],
            ..RegionView::default()
        };
        let lists = architecture_lists(&region, &[("small", TYPE_SMALL), ("arm", ARM_TYPE)]);
        assert_eq!(lists, Some(("small".to_string(), "arm".to_string())));
    }

    const ENCLAVE_TYPE: &str = "m7i.xlarge";
    const ENCLAVE_VCPUS: u32 = 4;
    const ENCLAVE_THREADS: u32 = 2;
    const ENCLAVE_MIB: u64 = 16384;

    /// `m7i.xlarge`: 4 vCPUs, 2 threads per core, 16 GiB, enclaves
    /// supported.
    fn enclave_type() -> InstanceTypeInfo {
        InstanceTypeInfo {
            instance_type: ENCLAVE_TYPE.into(),
            default_vcpus: ENCLAVE_VCPUS,
            default_cores: 2,
            default_threads_per_core: ENCLAVE_THREADS,
            memory_mib: ENCLAVE_MIB,
            architectures: vec!["x86_64".into()],
            nitro_tpm_supported: true,
            nitro_tpm_versions: vec!["2.0".into()],
            boot_modes: vec!["uefi".into()],
            nitro_enclaves_supported: true,
        }
    }

    /// ADR-0187 Decision 2: a class is an enclave class where its type
    /// reports Nitro Enclaves support, with its type's sizing facts, in the
    /// format the scheduler parses.
    #[tokio::test]
    async fn enclave_classes_are_published_with_their_types_sizes() {
        let fake = FakeEc2::ca_central_1();
        fake.add_instance_type(enclave_type());
        fake.set_offered(ZONE_A, ENCLAVE_TYPE, true);
        let status = status_for(
            caps(vec![size("enc", ENCLAVE_TYPE), size("small", TYPE_SMALL)]),
            &fake,
        )
        .await;
        let raw = &status.failure_domains[0].attributes.raw;
        assert_eq!(raw[KEY_ZONE], ZONE_A);
        assert_eq!(raw[RAW_EC2_ENCLAVE_VM_CLASSES], "enc");
        assert_eq!(
            raw[RAW_EC2_ENCLAVE_VM_CLASS_SIZES],
            format!("enc={ENCLAVE_VCPUS}/{ENCLAVE_THREADS}/{ENCLAVE_MIB}")
        );
        let parsed =
            banlieue_api::banlieue::parse_enclave_class_sizes(&raw[RAW_EC2_ENCLAVE_VM_CLASS_SIZES])
                .expect("the scheduler parses it");
        assert_eq!(
            parsed["enc"],
            EnclaveTypeSizing {
                default_vcpus: ENCLAVE_VCPUS,
                default_threads_per_core: ENCLAVE_THREADS,
                memory_mi_b: ENCLAVE_MIB,
            }
        );

        // Zone B does not offer the type: neither key names the class there.
        let b = &status.failure_domains[1].attributes.raw;
        assert_eq!(b[KEY_ZONE], ZONE_B);
        assert_eq!(b[RAW_EC2_ENCLAVE_VM_CLASSES], "");
        assert_eq!(b[RAW_EC2_ENCLAVE_VM_CLASS_SIZES], "");
    }

    /// Both keys are published, empty, when no type supports enclaves: an
    /// empty list means "none", which the scheduler refuses as it refuses an
    /// unpublished one.
    #[tokio::test]
    async fn no_enclave_capable_type_publishes_both_keys_empty() {
        let fake = FakeEc2::ca_central_1();
        let status = status_for(caps(vec![size("small", TYPE_SMALL)]), &fake).await;
        let raw = &status.failure_domains[0].attributes.raw;
        assert_eq!(raw[RAW_EC2_ENCLAVE_VM_CLASSES], "");
        assert_eq!(raw[RAW_EC2_ENCLAVE_VM_CLASS_SIZES], "");
    }

    #[test]
    fn enclave_lists_never_assume_an_undescribed_type() {
        let region = RegionView {
            types: vec![enclave_type()],
            ..RegionView::default()
        };
        let lists = enclave_lists(&region, &[("enc", ENCLAVE_TYPE), ("other", UNKNOWN_TYPE)]);
        assert_eq!(
            lists,
            (
                "enc".to_string(),
                format!("enc={ENCLAVE_VCPUS}/{ENCLAVE_THREADS}/{ENCLAVE_MIB}")
            )
        );
        assert_eq!(
            enclave_lists(&RegionView::default(), &[("enc", ENCLAVE_TYPE)]),
            (String::new(), String::new())
        );
    }

    /// A zero figure would make the whole value malformed to the scheduler,
    /// so such a class is listed without sizes (the scheduler then refuses
    /// it for want of sizing) and the other classes keep theirs.
    #[test]
    fn a_class_with_an_unknown_figure_gets_no_sizes() {
        let mut odd = enclave_type();
        odd.instance_type = "c7i.xlarge".into();
        odd.default_threads_per_core = 0;
        let region = RegionView {
            types: vec![enclave_type(), odd],
            ..RegionView::default()
        };
        let (classes, sizes) =
            enclave_lists(&region, &[("enc", ENCLAVE_TYPE), ("odd", "c7i.xlarge")]);
        assert_eq!(classes, "enc,odd");
        assert_eq!(
            sizes,
            format!("enc={ENCLAVE_VCPUS}/{ENCLAVE_THREADS}/{ENCLAVE_MIB}")
        );
        assert!(banlieue_api::banlieue::parse_enclave_class_sizes(&sizes).is_ok());
    }

    /// Without any described type (a pure view), neither key is published.
    #[test]
    fn no_described_type_publishes_no_enclave_keys() {
        let provider = test_support::provider(caps(vec![size("small", TYPE_SMALL)]));
        let region = RegionView {
            zones: vec![AvailabilityZone {
                name: ZONE_A.into(),
                id: ZONE_A_ID.into(),
                state: "available".into(),
            }],
            offerings: vec![banlieue_aws::types::InstanceTypeOffering {
                instance_type: TYPE_SMALL.into(),
                location: ZONE_A_ID.into(),
            }],
            ..RegionView::default()
        };
        let status = compute_status(&provider, &region, 1);
        let raw = &status.failure_domains[0].attributes.raw;
        assert!(!raw.contains_key(RAW_EC2_ENCLAVE_VM_CLASSES), "{raw:?}");
        assert!(!raw.contains_key(RAW_EC2_ENCLAVE_VM_CLASS_SIZES));
    }

    /// A mistyped mapping is a condition, never a probe failure that hides
    /// every zone (EC2 refuses to describe a type it does not know).
    #[tokio::test]
    async fn a_type_offered_nowhere_is_a_condition_not_a_failure() {
        let fake = FakeEc2::ca_central_1();
        let status = status_for(
            caps(vec![size("small", TYPE_SMALL), size("huge", UNKNOWN_TYPE)]),
            &fake,
        )
        .await;
        assert_eq!(status.failure_domains.len(), 3);
        let (state, reason, message) = ready(&status);
        assert_eq!(state, condition_status::FALSE);
        assert_eq!(reason, reasons::CAPABILITIES_INCOMPLETE);
        assert!(message.contains(UNKNOWN_TYPE), "{message}");
    }

    #[tokio::test]
    async fn no_mapped_type_is_a_condition_and_no_zone() {
        let fake = FakeEc2::ca_central_1();
        let status = status_for(caps(Vec::new()), &fake).await;
        assert!(status.failure_domains.is_empty());
        assert_eq!(ready(&status).1, reasons::CAPABILITIES_INCOMPLETE);
    }

    #[tokio::test]
    async fn a_per_zone_override_is_checked_in_its_zone() {
        let fake = FakeEc2::ca_central_1();
        fake.set_offered(ZONE_B, TYPE_SMALL, false);
        let mut mapping = size("small", TYPE_SMALL);
        mapping.per_zone = vec![ZonedInstanceSize {
            zone: ZONE_B.into(),
            size: TYPE_LARGE.into(),
        }];
        let status = status_for(caps(vec![mapping]), &fake).await;
        assert_eq!(zones(&status), [ZONE_A, ZONE_B, ZONE_D]);
    }

    #[tokio::test]
    async fn a_network_class_is_listed_only_where_it_has_a_subnet_and_groups() {
        let fake = FakeEc2::ca_central_1();
        let mut capabilities = caps(vec![size("small", TYPE_SMALL)]);
        capabilities.network_classes = vec![network("lan", &[ZONE_A])];
        let status = status_for(capabilities, &fake).await;
        let listed: Vec<bool> = status
            .failure_domains
            .iter()
            .map(|fd| !fd.attributes.available_network_classes.is_empty())
            .collect();
        assert_eq!(listed, [true, false, false]);
        assert_eq!(ready(&status).0, condition_status::TRUE);
    }

    #[tokio::test]
    async fn a_storage_class_without_a_volume_type_is_a_condition() {
        let fake = FakeEc2::ca_central_1();
        let mut capabilities = caps(vec![size("small", TYPE_SMALL)]);
        capabilities.storage_classes[0].target = None;
        let status = status_for(capabilities, &fake).await;
        assert_eq!(ready(&status).1, reasons::CAPABILITIES_INCOMPLETE);
    }

    #[test]
    fn an_unavailable_zone_publishes_no_failure_domain() {
        let provider = test_support::provider(caps(vec![size("small", TYPE_SMALL)]));
        let region = RegionView {
            zones: vec![
                AvailabilityZone {
                    name: ZONE_A.into(),
                    id: ZONE_A_ID.into(),
                    state: "available".into(),
                },
                AvailabilityZone {
                    name: ZONE_B.into(),
                    id: "cac1-az2".into(),
                    state: "impaired".into(),
                },
            ],
            offerings: vec![
                InstanceTypeOffering {
                    instance_type: TYPE_SMALL.into(),
                    location: ZONE_A_ID.into(),
                },
                InstanceTypeOffering {
                    instance_type: TYPE_SMALL.into(),
                    location: "cac1-az2".into(),
                },
            ],
            ..RegionView::default()
        };
        assert_eq!(zones(&compute_status(&provider, &region, 1)), [ZONE_A]);
    }

    #[test]
    fn mapped_types_are_deduplicated_with_overrides() {
        let mut mapping = size("small", TYPE_SMALL);
        mapping.per_zone = vec![ZonedInstanceSize {
            zone: ZONE_B.into(),
            size: TYPE_LARGE.into(),
        }];
        let types = mapped_types(&[mapping, size("other", TYPE_SMALL)]);
        assert_eq!(types, [TYPE_LARGE, TYPE_SMALL]);
    }

    #[tokio::test]
    async fn a_provider_without_an_ec2_block_cannot_be_probed() {
        let fake = FakeEc2::ca_central_1();
        let mut provider = test_support::provider(caps(vec![size("small", TYPE_SMALL)]));
        provider.spec.connection.ec2 = None;
        let err = probe(&fake, &provider, 1, None)
            .await
            .expect_err("no ec2 block");
        assert_eq!(failure_reason(&err), reasons::CONNECTION_INVALID);
    }

    #[test]
    fn identity_failures_read_as_unauthorized() {
        let fault = banlieue_aws::AwsFault::new(403, "UnauthorizedOperation", "no", "");
        assert_eq!(
            failure_reason(&Error::Aws(banlieue_aws::Error::Forbidden(fault.clone()))),
            reasons::UNAUTHORIZED
        );
        assert_eq!(
            failure_reason(&Error::Aws(banlieue_aws::Error::Unauthenticated(fault))),
            reasons::UNAUTHORIZED
        );
        assert_eq!(
            failure_reason(&Error::Aws(banlieue_aws::Error::Transport("reset".into()))),
            reasons::CONNECT_FAILED
        );
    }

    #[tokio::test]
    async fn throttling_keeps_the_last_failure_domains() {
        let fake = FakeEc2::ca_central_1();
        let fresh = status_for(caps(vec![size("small", TYPE_SMALL)]), &fake).await;
        fake.throttle_next(1);
        let err = probe(&fake, &test_support::provider(Default::default()), 2, None)
            .await
            .expect_err("throttled");
        assert!(matches!(err, Error::Aws(ref e) if e.is_throttled()));
        let kept = throttled_status(Some(&fresh), 2);
        assert_eq!(kept.failure_domains, fresh.failure_domains);
        assert_eq!(ready(&kept).1, reasons::THROTTLED);
        assert_eq!(kept.observed_generation, Some(2));
    }

    #[test]
    fn throttling_with_no_prior_status_publishes_nothing_stale() {
        assert!(throttled_status(None, 1).failure_domains.is_empty());
    }

    /// The `Provider` reconciler never applies `zoneSkips` (ADR-0178
    /// Decision 2, wired for EC2 by ADR-0158 Decision 7): neither a fresh
    /// status nor a republished one may take ownership of the machine
    /// reconciler's field.
    #[tokio::test]
    async fn the_provider_reconciler_never_applies_zone_skips() {
        use banlieue_api::banlieue::ZoneSkip;
        use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
        let fake = FakeEc2::ca_central_1();
        let mut prior = status_for(caps(vec![size("small", TYPE_SMALL)]), &fake).await;
        assert!(prior.zone_skips.is_empty(), "compute_status writes none");
        prior.zone_skips = vec![ZoneSkip {
            zone: ZONE_A.into(),
            size: TYPE_SMALL.into(),
            reason: "ZoneUnavailable".into(),
            failures: 1,
            last_failure_time: Time(jiff::Timestamp::UNIX_EPOCH),
        }];
        let status = throttled_status(Some(&prior), 1);
        assert!(status.zone_skips.is_empty());
        let applied = serde_json::to_value(&status).expect("serializes");
        assert!(applied.get("zoneSkips").is_none(), "{applied}");
    }

    /// The sweep may judge every namespace only when machines were listed
    /// cluster-wide (selector mode); otherwise it is pinned to home.
    #[test]
    fn sweep_namespace_is_none_only_for_a_selector_scope() {
        let home = "banlieue-system";
        assert_eq!(sweep_namespace(None, home), Some(home));
        let home_only = ProviderScope::resolve(Some(home), home, None).expect("scope");
        assert_eq!(sweep_namespace(Some(&home_only), home), Some(home));
        let shared = ProviderScope::resolve(Some(home), home, Some("banlieue.io/tenant=true"))
            .expect("scope");
        assert_eq!(sweep_namespace(Some(&shared), home), None);
    }

    // ---- capacity: vCPU quota headroom (ADR-0161, ADR-0128) -------------

    fn cpus(status: &ProviderStatus, zone: &str) -> Option<u32> {
        status
            .failure_domains
            .iter()
            .find(|fd| fd.attributes.raw[KEY_ZONE] == zone)
            .and_then(|fd| fd.attributes.capacity.as_ref())
            .and_then(|c| c.cpus)
    }

    fn typed(instance_type: &str, vcpus: u32) -> InstanceTypeInfo {
        InstanceTypeInfo {
            instance_type: instance_type.into(),
            default_vcpus: vcpus,
            ..no_tpm_type()
        }
    }

    fn active(instance_type: &str, lifecycle: Option<&str>) -> Instance {
        Instance {
            instance_id: "i-0123456789abcdef0".into(),
            state: InstanceState::Running,
            private_ip: None,
            private_dns_name: None,
            zone_name: ZONE_A.into(),
            launch_time: None,
            tags: Default::default(),
            instance_type: instance_type.into(),
            lifecycle: lifecycle.map(Into::into),
            host_id: None,
            enclave_enabled: false,
        }
    }

    /// Every running instance in the region counts, banlieue's or not, and
    /// every zone repeats the regional figure.
    #[tokio::test]
    async fn capacity_is_the_quota_less_the_vcpus_running() {
        let fake = FakeEc2::ca_central_1();
        launch_owned(&fake, "0f3c9a1e-0000-4000-8000-0000000000a1", "team-a").await;
        launch_owned(&fake, "0f3c9a1e-0000-4000-8000-0000000000a2", "team-b").await;
        let status = status_for(caps(vec![size("small", TYPE_SMALL)]), &fake).await;
        let two_small = 2 * 2;
        for zone in [ZONE_A, ZONE_B, ZONE_D] {
            assert_eq!(
                cpus(&status, zone),
                Some(PRESET_QUOTA - two_small),
                "{zone}"
            );
        }
        assert!(status.failure_domains.iter().all(|fd| {
            let c = fd.attributes.capacity.as_ref().expect("capacity");
            c.memory_mi_b.is_none() && c.storage.is_empty()
        }));
    }

    /// A zone offering types of two buckets publishes the smaller headroom.
    #[tokio::test]
    async fn a_zone_publishes_the_smallest_headroom_of_its_types() {
        let fake = FakeEc2::ca_central_1();
        fake.add_instance_type(typed(GPU_TYPE, GPU_VCPUS));
        fake.set_offered(ZONE_A, GPU_TYPE, true);
        fake.set_service_quota(QUOTA_G_AND_VT, f64::from(GPU_VCPUS * 2));
        let status = status_for(
            caps(vec![size("small", TYPE_SMALL), size("gpu", GPU_TYPE)]),
            &fake,
        )
        .await;
        assert_eq!(cpus(&status, ZONE_A), Some(GPU_VCPUS * 2));
        assert_eq!(cpus(&status, ZONE_B), Some(PRESET_QUOTA));
    }

    /// No quota known for a zone's only type: no capacity (unbounded), never
    /// a guessed one.
    #[tokio::test]
    async fn a_zone_with_no_known_quota_publishes_no_capacity() {
        let fake = FakeEc2::ca_central_1();
        for t in [GPU_TYPE, UNMAPPED_TYPE] {
            fake.add_instance_type(typed(t, GPU_VCPUS));
            fake.set_offered(ZONE_D, t, true);
        }
        // G and VT has no quota set in the fake: NoSuchResourceException.
        let status = status_for(
            caps(vec![size("gpu", GPU_TYPE), size("dl", UNMAPPED_TYPE)]),
            &fake,
        )
        .await;
        assert_eq!(zones(&status), [ZONE_D]);
        assert_eq!(cpus(&status, ZONE_D), None);
    }

    #[test]
    fn headroom_counts_on_demand_instances_of_each_bucket() {
        let limits = std::collections::BTreeMap::from([
            (QUOTA_STANDARD.to_string(), PRESET_QUOTA),
            (QUOTA_G_AND_VT.to_string(), GPU_VCPUS),
        ]);
        let vcpus = std::collections::BTreeMap::from([
            (TYPE_SMALL.to_string(), 2),
            (TYPE_LARGE.to_string(), 2),
            (GPU_TYPE.to_string(), GPU_VCPUS),
        ]);
        let running = [
            active(TYPE_SMALL, None),
            active(TYPE_LARGE, None),
            // Spot has its own quota.
            active(TYPE_LARGE, Some("spot")),
            // Over the G limit: saturates at 0.
            active(GPU_TYPE, None),
            active(GPU_TYPE, None),
            // A bucket with no quota read: ignored.
            active(UNMAPPED_TYPE, None),
        ];
        let headroom = quota_headroom(&limits, &running, &vcpus);
        assert_eq!(headroom[QUOTA_STANDARD], PRESET_QUOTA - 2 - 2);
        assert_eq!(headroom[QUOTA_G_AND_VT], 0);
        assert_eq!(headroom.len(), 2);
    }

    /// A running type whose size is unknown never inflates the headroom.
    #[test]
    fn an_instance_of_unknown_size_uses_up_its_bucket() {
        let limits = std::collections::BTreeMap::from([(QUOTA_STANDARD.to_string(), PRESET_QUOTA)]);
        let headroom = quota_headroom(
            &limits,
            &[active("m5.large", None)],
            &std::collections::BTreeMap::new(),
        );
        assert_eq!(headroom[QUOTA_STANDARD], 0);
    }

    #[test]
    fn a_quota_that_could_not_be_read_is_named_and_publishes_no_capacity() {
        let provider = test_support::provider(caps(vec![size("small", TYPE_SMALL)]));
        let region = RegionView {
            zones: vec![AvailabilityZone {
                name: ZONE_A.into(),
                id: ZONE_A_ID.into(),
                state: "available".into(),
            }],
            offerings: vec![InstanceTypeOffering {
                instance_type: TYPE_SMALL.into(),
                location: ZONE_A_ID.into(),
            }],
            quota_error: Some("forbidden: GetServiceQuota".into()),
            ..RegionView::default()
        };
        let status = compute_status(&provider, &region, 1);
        assert_eq!(cpus(&status, ZONE_A), None);
        let reachable = find_condition(&status.conditions, condition_types::PROVIDER_REACHABLE)
            .expect("ProviderReachable");
        assert!(
            reachable.message.contains("vCPU quota not read"),
            "{}",
            reachable.message
        );
        assert_eq!(
            ready(&status).0,
            condition_status::TRUE,
            "not a Ready problem"
        );
    }

    // ---- sustained throttling (ADR-0174 Decision 2) ----------------------

    fn throttled(status: &[Condition]) -> (String, String) {
        let c = find_condition(status, THROTTLED_CONDITION).expect("Throttled");
        (c.status.clone(), c.reason.clone())
    }

    #[tokio::test]
    async fn sustained_throttling_sets_the_condition_and_recovery_clears_it() {
        let fake = FakeEc2::ca_central_1();
        let provider = test_support::provider(caps(vec![size("small", TYPE_SMALL)]));
        let count = u32::try_from(SUSTAINED_THROTTLE_COUNT).expect("small");
        fake.throttle_next(count);
        for _ in 0..count {
            assert!(probe(&fake, &provider, 1, None).await.is_err());
        }
        let mut conditions = Vec::new();
        set_throttling_condition(&mut conditions, fake.throttling_sustained(), 1);
        assert_eq!(
            throttled(&conditions),
            (
                condition_status::TRUE.to_string(),
                reasons::SUSTAINED_THROTTLING.to_string()
            )
        );
        assert_eq!(provider_requeue(true), THROTTLED_REQUEUE);

        // The window passes with no further throttling.
        fake.reset_throttling();
        assert!(probe(&fake, &provider, 1, None).await.is_ok());
        set_throttling_condition(&mut conditions, fake.throttling_sustained(), 1);
        assert_eq!(
            throttled(&conditions),
            (
                condition_status::FALSE.to_string(),
                reasons::NOT_THROTTLED.to_string()
            )
        );
        assert_eq!(provider_requeue(false), PROVIDER_REQUEUE);
    }

    /// Occasional throttling is retried, not reported.
    #[tokio::test]
    async fn a_few_throttled_calls_are_not_sustained() {
        let fake = FakeEc2::ca_central_1();
        fake.throttle_next(1);
        assert!(
            probe(&fake, &test_support::provider(Default::default()), 1, None)
                .await
                .is_err()
        );
        let mut conditions = Vec::new();
        set_throttling_condition(&mut conditions, fake.throttling_sustained(), 1);
        assert_eq!(throttled(&conditions).0, condition_status::FALSE);
    }

    // ---- Mac Dedicated Hosts (ADR-0196) ----------------------------------

    use banlieue_aws::host::{Host, HostState, MAC2_M2_METAL};

    fn mac_domain<'a>(status: &'a ProviderStatus, zone: &str) -> &'a FailureDomain {
        status
            .failure_domains
            .iter()
            .find(|fd| fd.attributes.raw.get(KEY_ZONE).is_some_and(|z| z == zone))
            .expect("failure domain")
    }

    fn mac_host(id: &str, zone: &str, state: HostState) -> Host {
        Host {
            host_id: id.into(),
            state,
            zone_name: zone.into(),
            instance_type: MAC2_M2_METAL.into(),
            instance_ids: Vec::new(),
            allocation_time: Some(jiff::Timestamp::now()),
            tags: Default::default(),
        }
    }

    fn mac_hosts(hosts: Vec<Host>, max_hosts: u32) -> MacHosts {
        MacHosts {
            view: HostView {
                hosts,
                ..HostView::default()
            },
            max_hosts,
            ..MacHosts::default()
        }
    }

    #[tokio::test]
    async fn mac_classes_are_published_where_a_mac_type_is_offered() {
        let fake = FakeEc2::ca_central_1_with_macs();
        let status = status_for(
            caps(vec![
                size("small", TYPE_SMALL),
                size("mac-m2", MAC2_M2_METAL),
            ]),
            &fake,
        )
        .await;
        for zone in [ZONE_A, ZONE_B] {
            let fd = mac_domain(&status, zone);
            assert_eq!(
                fd.attributes.raw[RAW_KEY_MAC_VM_CLASSES], "mac-m2",
                "{zone}"
            );
            assert!(
                !fd.attributes.raw[RAW_KEY_TPM_VM_CLASSES].contains("mac-m2"),
                "no NitroTPM on a Mac"
            );
            assert!(!fd.attributes.raw[RAW_KEY_ARM64_VM_CLASSES].contains("mac-m2"));
        }
        let elsewhere = mac_domain(&status, ZONE_D);
        assert_eq!(elsewhere.attributes.raw[RAW_KEY_MAC_VM_CLASSES], "");
        assert!(
            elsewhere
                .attributes
                .capacity
                .as_ref()
                .is_none_or(|c| c.mac_hosts.is_none())
        );
    }

    /// With no hosts read (`maxHosts` 0 and no finalizer), a Mac zone is
    /// full, never unbounded; and a Mac takes nothing from the vCPU figure.
    #[tokio::test]
    async fn a_mac_zone_without_hosts_read_publishes_zero_and_keeps_vcpus() {
        let fake = FakeEc2::ca_central_1_with_macs();
        let with_mac = status_for(
            caps(vec![
                size("small", TYPE_SMALL),
                size("mac-m2", MAC2_M2_METAL),
            ]),
            &fake,
        )
        .await;
        let without = status_for(caps(vec![size("small", TYPE_SMALL)]), &fake).await;
        let a = mac_domain(&with_mac, ZONE_A)
            .attributes
            .capacity
            .clone()
            .expect("capacity");
        assert_eq!(
            a.mac_hosts,
            Some(MacHostCapacity {
                free: 0,
                allocatable: 0
            })
        );
        let plain = mac_domain(&without, ZONE_A)
            .attributes
            .capacity
            .clone()
            .expect("capacity");
        assert_eq!(a.cpus, plain.cpus);
        assert_eq!(a.cpus, Some(PRESET_QUOTA));
    }

    #[test]
    fn a_mac_type_has_no_vcpu_quota_bucket() {
        assert_eq!(vcpu_quota_code(MAC2_M2_METAL), None);
    }

    /// A running Mac takes nothing from the On-Demand vCPU headroom, even
    /// of unknown size (ADR-0196 Decision 5): it runs on a host, not under
    /// the vCPU quota.
    #[test]
    fn a_running_mac_takes_no_vcpu_headroom() {
        let limits = std::collections::BTreeMap::from([(QUOTA_STANDARD.to_string(), PRESET_QUOTA)]);
        let headroom = quota_headroom(
            &limits,
            &[active(MAC2_M2_METAL, None), active(MAC2_M2_METAL, None)],
            &std::collections::BTreeMap::new(),
        );
        assert_eq!(headroom[QUOTA_STANDARD], PRESET_QUOTA);
    }

    #[tokio::test]
    async fn a_mac_only_zone_publishes_mac_hosts_from_the_view() {
        let fake = FakeEc2::ca_central_1_with_macs();
        let provider = test_support::provider(caps(vec![size("mac-m2", MAC2_M2_METAL)]));
        let mac = mac_hosts(
            vec![
                mac_host("h-0000000000000001", ZONE_A, HostState::Available),
                mac_host("h-0000000000000002", ZONE_B, HostState::Pending),
            ],
            3,
        );
        let status = probe(&fake, &provider, 1, Some(mac)).await.expect("probes");
        let a = mac_domain(&status, ZONE_A)
            .attributes
            .capacity
            .clone()
            .expect("a");
        let b = mac_domain(&status, ZONE_B)
            .attributes
            .capacity
            .clone()
            .expect("b");
        assert_eq!(a.cpus, None);
        assert_eq!(
            a.mac_hosts,
            Some(MacHostCapacity {
                free: 1,
                allocatable: 1
            })
        );
        assert_eq!(
            b.mac_hosts,
            Some(MacHostCapacity {
                free: 0,
                allocatable: 1
            })
        );
    }

    #[tokio::test]
    async fn unreadable_hosts_publish_zero_and_say_why() {
        let fake = FakeEc2::ca_central_1_with_macs();
        let provider = test_support::provider(caps(vec![size("mac-m2", MAC2_M2_METAL)]));
        let mut mac = mac_hosts(
            vec![mac_host("h-0000000000000001", ZONE_A, HostState::Available)],
            3,
        );
        mac.error = Some("forbidden".into());
        let status = probe(&fake, &provider, 1, Some(mac)).await.expect("probes");
        let a = mac_domain(&status, ZONE_A)
            .attributes
            .capacity
            .clone()
            .expect("a");
        assert_eq!(
            a.mac_hosts,
            Some(MacHostCapacity {
                free: 0,
                allocatable: 0
            })
        );
        let c = find_condition(&status.conditions, HOSTS_CONDITION).expect("condition");
        assert_eq!(c.status, condition_status::UNKNOWN);
        assert_eq!(c.reason, reasons::HOSTS_UNREADABLE);
        assert!(c.message.contains("forbidden"));
    }

    #[tokio::test]
    async fn no_hosts_condition_when_the_provider_manages_none() {
        let fake = FakeEc2::ca_central_1_with_macs();
        let status = status_for(caps(vec![size("mac-m2", MAC2_M2_METAL)]), &fake).await;
        assert!(find_condition(&status.conditions, HOSTS_CONDITION).is_none());
    }

    #[test]
    fn the_hosts_condition_counts_states_and_names_the_next_release() {
        let mut busy = mac_host("h-0000000000000001", ZONE_A, HostState::Available);
        busy.instance_ids = vec!["i-0123456789abcdef0".into()];
        let mut undated = mac_host("h-0000000000000003", ZONE_A, HostState::Available);
        undated.allocation_time = None;
        let mut mac = mac_hosts(
            vec![
                busy,
                mac_host("h-0000000000000002", ZONE_B, HostState::Pending),
                undated,
            ],
            3,
        );
        let next = jiff::Timestamp::from_second(1_800_000_000).expect("in range");
        mac.release.next = Some(next);
        mac.release.failed = vec![("h-0000000000000009".into(), "too young".into())];
        let mut conditions = Vec::new();
        set_hosts_condition(&mut conditions, &mac, 4);
        let c = find_condition(&conditions, HOSTS_CONDITION).expect("condition");
        assert_eq!(c.status, condition_status::TRUE);
        assert_eq!(c.reason, reasons::HOSTS_HELD);
        assert!(
            c.message
                .starts_with("3 of maxHosts 3 held: 1 in use, 1 empty, 1 scrubbing")
        );
        assert!(c.message.contains(&format!("next release at {next}")));
        assert!(
            c.message
                .contains("no allocation time for h-0000000000000003")
        );
        assert!(c.message.contains("h-0000000000000009 (too young)"));
    }

    #[test]
    fn a_deleting_provider_names_the_hosts_its_deletion_waits_for() {
        let mut mac = mac_hosts(
            vec![mac_host("h-0000000000000001", ZONE_A, HostState::Available)],
            1,
        );
        mac.deleting = true;
        let mut conditions = Vec::new();
        set_hosts_condition(&mut conditions, &mac, 2);
        let c = find_condition(&conditions, HOSTS_CONDITION).expect("condition");
        assert_eq!(c.reason, reasons::AWAITING_RELEASE);
        assert!(
            c.message
                .starts_with("deletion waits for h-0000000000000001")
        );
    }

    #[test]
    fn no_host_held_is_false() {
        let mut conditions = Vec::new();
        set_hosts_condition(&mut conditions, &mac_hosts(Vec::new(), 2), 1);
        let c = find_condition(&conditions, HOSTS_CONDITION).expect("condition");
        assert_eq!(c.status, condition_status::FALSE);
        assert_eq!(c.reason, reasons::NO_HOSTS_HELD);
    }

    #[test]
    fn hosts_are_managed_with_max_hosts_or_while_the_finalizer_remains() {
        let mut provider = test_support::provider(caps(Vec::new()));
        assert!(!manages_hosts(&provider));
        provider
            .spec
            .connection
            .ec2
            .as_mut()
            .expect("ec2")
            .max_hosts = Some(0);
        assert!(!manages_hosts(&provider));
        provider.metadata.finalizers = Some(vec![EC2_HOSTS_FINALIZER.into()]);
        assert!(
            manages_hosts(&provider),
            "hosts may remain after maxHosts went to 0"
        );
        provider.metadata.finalizers = None;
        provider
            .spec
            .connection
            .ec2
            .as_mut()
            .expect("ec2")
            .max_hosts = Some(1);
        assert!(manages_hosts(&provider));
    }

    #[test]
    fn until_is_zero_once_the_moment_has_passed() {
        let now = jiff::Timestamp::from_second(1_800_000_000).expect("in range");
        let later = now.checked_add(Duration::from_secs(90)).expect("in range");
        assert_eq!(until(later, now), Duration::from_secs(90));
        assert_eq!(until(now, later), Duration::ZERO);
    }
}
