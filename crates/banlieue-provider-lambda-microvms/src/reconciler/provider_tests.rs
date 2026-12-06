// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for the `Provider` reconciler's decisions: the one failure
//! domain, the class checks, and the baseline-memory headroom.

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use banlieue_api::banlieue::{InstanceSizeMapping, ProviderCapabilities, ZonedInstanceSize};
    use banlieue_api::infrastructure::{
        LambdaMicrovmMachineSpec, LambdaMicrovmMachineStatus, lambda_microvm_provider_id,
    };
    use banlieue_aws::FakeLambdaMicrovms;
    use banlieue_aws::lambda_microvms::Architecture as AwsArchitecture;
    use banlieue_provider_sdk::status::find_condition;
    use kube::api::ObjectMeta;

    use super::super::*;
    use crate::test_support::{
        self, CLASS_SMALL, ENDPOINT, NETWORK_VPC, REGION, SIZE_SMALL, image, launch, network, size,
    };

    const QUOTA_CODE: &str = "L-0000ABCD";
    /// 800 GB, the default quota.
    const QUOTA_UNITS: f64 = 800.0;
    const MIB_PER_GB: u64 = 1024;
    const CLASS_LARGE: &str = "sandbox-large";
    const CLASS_MISSING: &str = "sandbox-missing";

    fn shapes(entries: &[(&str, Option<(u32, u32)>)]) -> ClassShapes {
        entries
            .iter()
            .map(|(name, shape)| ((*name).to_string(), *shape))
            .collect()
    }

    fn view(classes: ClassShapes) -> RegionView {
        RegionView {
            quota_mib: Some(QUOTA_UNITS as u64 * MIB_PER_GB),
            used_mib: 0,
            quota_note: None,
            classes,
        }
    }

    fn ready(status: &ProviderStatus) -> (String, String, String) {
        let c = find_condition(&status.conditions, condition_types::READY).expect("Ready");
        (c.status.clone(), c.reason.clone(), c.message.clone())
    }

    fn quota() -> QuotaConfig {
        QuotaConfig {
            arm64_code: Some(QUOTA_CODE.into()),
            ..QuotaConfig::default()
        }
    }

    #[test]
    fn the_region_is_the_one_failure_domain() {
        let provider = test_support::provider(test_support::capabilities());
        let status = compute_status(
            &provider,
            &view(shapes(&[(CLASS_SMALL, Some((1, 2048)))])),
            1,
        );
        assert_eq!(status.failure_domains.len(), 1);
        let fd = &status.failure_domains[0];
        assert_eq!(
            fd.name, REGION,
            "named the region, as the controller writes it"
        );
        assert_eq!(fd.labels.get(KEY_REGION).map(String::as_str), Some(REGION));
        let raw = &fd.attributes.raw;
        assert_eq!(raw.get(KEY_REGION).map(String::as_str), Some(REGION));
        assert_eq!(
            raw.get(RAW_KEY_ENDPOINT).map(String::as_str),
            Some(ENDPOINT)
        );
        assert_eq!(
            raw.get(RAW_KEY_ARCHITECTURE).map(String::as_str),
            Some("arm64")
        );
        assert_eq!(
            raw.get(RAW_KEY_VM_CLASSES).map(String::as_str),
            Some(CLASS_SMALL)
        );
        assert_eq!(
            raw.get(RAW_KEY_ARM64_VM_CLASSES).map(String::as_str),
            Some(CLASS_SMALL)
        );
        assert_eq!(
            raw.get(RAW_KEY_AMD64_VM_CLASSES).map(String::as_str),
            Some("")
        );
        assert!(fd.attributes.available_storage_classes.is_empty());
        assert_eq!(ready(&status).0, "True");
    }

    /// The controller's contract: `memoryAvailableMiB` only, never `cpus`.
    #[test]
    fn capacity_is_the_quota_less_the_baseline_memory_in_use() {
        let provider = test_support::provider(test_support::capabilities());
        let used = 3 * u64::from(SIZE_SMALL);
        let v = RegionView {
            used_mib: used,
            ..view(shapes(&[(CLASS_SMALL, Some((1, 2048)))]))
        };
        let status = compute_status(&provider, &v, 1);
        let capacity = status.failure_domains[0]
            .attributes
            .capacity
            .clone()
            .expect("capacity");
        assert_eq!(
            capacity.memory_available_mi_b,
            Some(QUOTA_UNITS as u64 * MIB_PER_GB - used)
        );
        assert_eq!(capacity.cpus, None);
        assert_eq!(capacity.memory_mi_b, None);
    }

    #[test]
    fn headroom_never_goes_below_zero_and_no_quota_publishes_none() {
        let full = RegionView {
            quota_mib: Some(u64::from(SIZE_SMALL)),
            used_mib: u64::from(SIZE_SMALL) * 2,
            ..RegionView::default()
        };
        assert_eq!(full.headroom_mib(), Some(0));
        let provider = test_support::provider(test_support::capabilities());
        let v = RegionView {
            quota_mib: None,
            quota_note: Some("no code".into()),
            ..view(shapes(&[(CLASS_SMALL, Some((1, 2048)))]))
        };
        let status = compute_status(&provider, &v, 1);
        assert!(status.failure_domains[0].attributes.capacity.is_none());
        let reachable = find_condition(&status.conditions, condition_types::PROVIDER_REACHABLE)
            .expect("ProviderReachable");
        assert!(
            reachable.message.contains("no code"),
            "{}",
            reachable.message
        );
    }

    /// ADR-0169 Decision 1: a mapping whose class does not fit the size's
    /// peak is refused on the Provider, and the class is not offered.
    #[test]
    fn a_class_over_its_sizes_peak_is_refused() {
        let caps = ProviderCapabilities {
            instance_sizes: vec![size(CLASS_SMALL, SIZE_SMALL), size(CLASS_LARGE, 512)],
            ..Default::default()
        };
        let provider = test_support::provider(caps);
        // 512 MiB bursts to 1 vCPU and 2048 MiB.
        let status = compute_status(
            &provider,
            &view(shapes(&[
                (CLASS_SMALL, Some((4, 8192))),
                (CLASS_LARGE, Some((2, 2048))),
            ])),
            1,
        );
        let fd = &status.failure_domains[0];
        assert_eq!(
            fd.attributes
                .raw
                .get(RAW_KEY_VM_CLASSES)
                .map(String::as_str),
            Some(CLASS_SMALL)
        );
        let (state, reason, message) = ready(&status);
        assert_eq!(state, "False");
        assert_eq!(reason, reasons::CAPABILITIES_INCOMPLETE);
        assert!(message.contains(CLASS_LARGE), "{message}");
    }

    #[test]
    fn a_missing_class_a_bad_size_and_a_zone_override_are_refused() {
        let mut zoned = size(CLASS_LARGE, SIZE_SMALL);
        zoned.per_zone = vec![ZonedInstanceSize {
            zone: "ca-central-1a".into(),
            size: "1024".into(),
        }];
        let caps = ProviderCapabilities {
            instance_sizes: vec![
                size(CLASS_MISSING, SIZE_SMALL),
                InstanceSizeMapping {
                    vm_class: CLASS_SMALL.into(),
                    size: "3000".into(),
                    per_zone: Vec::new(),
                },
                zoned,
            ],
            ..Default::default()
        };
        let provider = test_support::provider(caps);
        let check = check_classes(
            &provider,
            &shapes(&[
                (CLASS_MISSING, None),
                (CLASS_SMALL, Some((1, 2048))),
                (CLASS_LARGE, Some((1, 2048))),
            ]),
        );
        assert!(check.usable.is_empty());
        assert_eq!(check.problems.len(), 3, "{:?}", check.problems);
        let status = compute_status(&provider, &view(ClassShapes::new()), 1);
        assert!(
            status.failure_domains.is_empty(),
            "no usable class, no domain"
        );
    }

    #[test]
    fn no_mapping_is_a_condition() {
        let provider = test_support::provider(ProviderCapabilities::default());
        let status = compute_status(&provider, &view(ClassShapes::new()), 1);
        assert!(status.failure_domains.is_empty());
        assert!(ready(&status).2.contains("no instanceSizes"));
    }

    #[test]
    fn a_network_class_is_offered_only_with_a_connector_arn() {
        let mut bad = network("broken");
        bad.target = None;
        let caps = ProviderCapabilities {
            network_classes: vec![network(NETWORK_VPC), bad],
            ..test_support::capabilities()
        };
        let provider = test_support::provider(caps);
        let status = compute_status(
            &provider,
            &view(shapes(&[(CLASS_SMALL, Some((1, 2048)))])),
            1,
        );
        assert_eq!(
            status.failure_domains[0]
                .attributes
                .available_network_classes,
            vec![NETWORK_VPC.to_string()]
        );
        assert!(ready(&status).2.contains("broken"));
    }

    #[test]
    fn an_amd64_provider_lists_its_classes_as_amd64() {
        let mut provider = test_support::provider(test_support::capabilities());
        let mut block = test_support::lmvm();
        block.architecture = Architecture::Amd64;
        provider.spec.connection.lambda_microvms = Some(block);
        let status = compute_status(
            &provider,
            &view(shapes(&[(CLASS_SMALL, Some((1, 2048)))])),
            1,
        );
        let raw = &status.failure_domains[0].attributes.raw;
        assert_eq!(
            raw.get(RAW_KEY_AMD64_VM_CLASSES).map(String::as_str),
            Some(CLASS_SMALL)
        );
        assert_eq!(
            raw.get(RAW_KEY_ARM64_VM_CLASSES).map(String::as_str),
            Some("")
        );
        assert_eq!(
            raw.get(RAW_KEY_ARCHITECTURE).map(String::as_str),
            Some("amd64")
        );
    }

    #[tokio::test]
    async fn the_quota_is_read_in_gb_and_less_what_runs() {
        let fake = FakeLambdaMicrovms::ca_central_1();
        fake.set_service_quota(DEFAULT_QUOTA_SERVICE_CODE_FOR_TEST, QUOTA_CODE, QUOTA_UNITS);
        let arn = image(&fake, "small", SIZE_SMALL, None).await;
        launch(&fake, &arn, "a").await;
        let (quota_mib, used, note) = read_quota(&fake, &Architecture::Arm64, &quota())
            .await
            .expect("reads");
        assert_eq!(quota_mib, Some(QUOTA_UNITS as u64 * MIB_PER_GB));
        assert_eq!(used, u64::from(SIZE_SMALL));
        assert_eq!(note, None);
    }

    const DEFAULT_QUOTA_SERVICE_CODE_FOR_TEST: &str = crate::context::DEFAULT_QUOTA_SERVICE_CODE;

    #[tokio::test]
    async fn no_quota_code_publishes_no_capacity_and_says_why() {
        let fake = FakeLambdaMicrovms::ca_central_1();
        let (quota_mib, _, note) = read_quota(&fake, &Architecture::Amd64, &quota())
            .await
            .expect("reads");
        assert_eq!(quota_mib, None);
        assert!(note.expect("why").contains("amd64"));
        // A code Service Quotas does not know is the same.
        let (quota_mib, _, note) = read_quota(&fake, &Architecture::Arm64, &quota())
            .await
            .expect("reads");
        assert_eq!(quota_mib, None);
        assert!(note.expect("why").contains(QUOTA_CODE));
    }

    #[tokio::test]
    async fn a_throttled_quota_read_is_an_error_the_reconcile_keeps_the_last_domain_for() {
        let fake = FakeLambdaMicrovms::ca_central_1();
        fake.throttle_next(1, Some(Duration::from_secs(1)));
        let err = read_quota(&fake, &Architecture::Arm64, &quota())
            .await
            .expect_err("throttled");
        assert!(err.is_throttled());
        let provider = test_support::provider(test_support::capabilities());
        let prior = compute_status(
            &provider,
            &view(shapes(&[(CLASS_SMALL, Some((1, 2048)))])),
            1,
        );
        let kept = throttled_status(Some(&prior), 2);
        assert_eq!(kept.failure_domains, prior.failure_domains);
        assert_eq!(ready(&kept).1, reasons::THROTTLED);
    }

    #[test]
    fn identity_failures_read_as_unauthorized() {
        let fault = banlieue_aws::AwsFault::new(403, "AccessDeniedException", "no", "r");
        assert_eq!(
            failure_reason(&Error::Aws(banlieue_aws::Error::Forbidden(fault))),
            reasons::UNAUTHORIZED
        );
        assert_eq!(
            failure_reason(&Error::Invalid {
                what: "x",
                detail: "y".into()
            }),
            reasons::CONNECTION_INVALID
        );
    }

    #[test]
    fn the_architecture_maps_to_the_services_names() {
        assert_eq!(
            aws_architecture(&Architecture::Arm64),
            AwsArchitecture::Arm64
        );
        assert_eq!(
            aws_architecture(&Architecture::Amd64),
            AwsArchitecture::X86_64
        );
    }

    #[test]
    fn recorded_ids_come_from_status_and_provider_id() {
        let machine = |id_in_status: Option<&str>, id_in_spec: Option<&str>| LambdaMicrovmMachine {
            metadata: ObjectMeta::default(),
            spec: LambdaMicrovmMachineSpec {
                provider_id: id_in_spec.map(|id| lambda_microvm_provider_id(REGION, id)),
                failure_domain: None,
                provider_ref: banlieue_api::common::ProviderReference {
                    name: "p".into(),
                    namespace: None,
                },
                image_arn: String::new(),
                image_version: String::new(),
                size: SIZE_SMALL,
                run_hook_payload: None,
                maximum_duration_seconds: 1,
                egress_network_connectors: Vec::new(),
                desired_power_state: Default::default(),
            },
            status: Some(LambdaMicrovmMachineStatus {
                microvm_id: id_in_status.map(str::to_string),
                ..Default::default()
            }),
        };
        let ids = recorded_ids(&[
            machine(Some("microvm-a"), None),
            machine(None, Some("microvm-b")),
            machine(None, None),
        ]);
        assert_eq!(
            ids.into_iter().collect::<Vec<_>>(),
            vec!["microvm-a".to_string(), "microvm-b".to_string()]
        );
    }

    #[test]
    fn requeue_is_fast_only_while_throttling_is_sustained() {
        assert_eq!(provider_requeue(true), THROTTLED_REQUEUE);
        assert_eq!(provider_requeue(false), PROVIDER_REQUEUE);
    }
}
