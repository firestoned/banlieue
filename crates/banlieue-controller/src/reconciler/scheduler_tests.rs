// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for [`super::super::scheduler`].
//!
//! Table-driven where it pays; explicit per-filter where readability matters.
//! Every test constructs synthetic inputs via helpers so each filter step
//! can be exercised in isolation.

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use banlieue_api::banlieue::{
        AffinityMode, AntiAffinityRule, Architecture, DiskOverride, DiskSpec, Ec2ImageArchitecture,
        FailureDomain, FailureDomainAttributes, FailureDomainCapacity, GuestAgent,
        HardwareOverride, HardwareSpec, ImagePerProviderStatus, ImageSource, ImageSourceKind,
        MigrationPolicy, NetworkClassMapping, NetworkInterfaceSpec, NetworkSpec, OsFamily,
        PlacementSpec, Provider, ProviderCapabilities, ProviderConnection, ProviderScheduling,
        ProviderSpec, ProviderStatus, ScheduledPlacement, StorageCapacity, StorageClassMapping,
        VMClass, VMClassSpec, VMImage, VMImageSpec, VMImageStatus, VirtualMachine,
        VirtualMachineSpec, VirtualMachineStatus,
    };
    use banlieue_api::common::{
        DiskProvisioning, Firmware, InitializationStatus, IpamShape, LabelSelector,
        LocalObjectReference, PowerState,
    };
    use kube::core::ObjectMeta;

    use super::super::*;

    // --- Builders ------------------------------------------------------------

    fn vm(name: &str, ns: &str, labels: BTreeMap<String, String>) -> VirtualMachine {
        VirtualMachine {
            metadata: ObjectMeta {
                name: Some(name.into()),
                namespace: Some(ns.into()),
                labels: Some(labels),
                generation: Some(1),
                ..Default::default()
            },
            spec: VirtualMachineSpec {
                class_ref: LocalObjectReference { name: "c".into() },
                image_ref: LocalObjectReference { name: "i".into() },
                placement: PlacementSpec::default(),
                desired_power_state: PowerState::PoweredOn,
                user_data: None,
                migration_policy: MigrationPolicy::Automatic,
                paused: false,
                network_overrides: Vec::new(),
                hardware_override: None,
                folder: None,
            },
            status: None,
        }
    }

    fn vm_with_placement(
        name: &str,
        ns: &str,
        labels: BTreeMap<String, String>,
        placement: PlacementSpec,
    ) -> VirtualMachine {
        let mut v = vm(name, ns, labels);
        v.spec.placement = placement;
        v
    }

    fn scheduled_vm(
        name: &str,
        ns: &str,
        labels: BTreeMap<String, String>,
        provider: &str,
        failure_domain: &str,
    ) -> VirtualMachine {
        let mut v = vm(name, ns, labels);
        v.status = Some(VirtualMachineStatus {
            scheduled: Some(ScheduledPlacement {
                provider_name: provider.into(),
                provider_class: "vsphere".into(),
                failure_domain: failure_domain.into(),
                resolved_storage: vec![],
                resolved_networks: vec![],
                scheduled_at: None,
            }),
            ..Default::default()
        });
        v
    }

    fn class(
        disks: Vec<(&str, &str)>,
        nics: Vec<(&str, &str)>,
        features: Vec<&str>,
        firmware: Firmware,
    ) -> VMClass {
        VMClass {
            metadata: ObjectMeta {
                name: Some("c".into()),
                ..Default::default()
            },
            spec: VMClassSpec {
                hardware: HardwareSpec {
                    cpus: 2,
                    memory_mi_b: 1024,
                    disks: disks
                        .into_iter()
                        .map(|(n, sc)| DiskSpec {
                            name: n.into(),
                            size_gi_b: 10,
                            storage_class: sc.into(),
                            provisioning: DiskProvisioning::Thin,
                        })
                        .collect(),
                    devices: Vec::new(),
                },
                network: NetworkSpec {
                    interfaces: nics
                        .into_iter()
                        .map(|(n, nc)| NetworkInterfaceSpec {
                            name: n.into(),
                            network_class: nc.into(),
                            ipam: IpamShape::default(),
                            mtu: None,
                        })
                        .collect(),
                },
                firmware,
                features: features.into_iter().map(String::from).collect(),
                tpm_enabled: false,
                nitro_enclave: None,
            },
        }
    }

    /// Wraps [`class`] with `spec.tpmEnabled` overridden (ADR-0039) —
    /// mirrors [`vm_with_placement`]'s pattern of layering one field on top
    /// of the base builder rather than threading a new positional
    /// parameter through every one of `class`'s existing call sites.
    fn class_with_tpm_enabled(mut cls: VMClass, enabled: bool) -> VMClass {
        cls.spec.tpm_enabled = enabled;
        cls
    }

    fn image_ready_on(providers: &[&str]) -> VMImage {
        VMImage {
            metadata: ObjectMeta {
                name: Some("i".into()),
                ..Default::default()
            },
            spec: VMImageSpec {
                os_family: OsFamily::Linux,
                os_distribution: "ubuntu".into(),
                os_version: "22.04".into(),
                architecture: Architecture::Amd64,
                guest_agent: GuestAgent::CloudInit,
                sources: vec![ImageSource {
                    provider_class: "vsphere".into(),
                    kind: ImageSourceKind::Template,
                    reference: "ubuntu-22.04-cloudinit".into(),
                    import_from: None,
                    checksum: None,
                    microvm: None,
                }],
                cloud_configs: vec![],
                template: None,
                iso_overlay: None,
                trusted_boot: None,
                first_boot_sealing: None,
                prelay: None,
                enclave_image: None,
            },
            status: Some(VMImageStatus {
                per_provider: providers
                    .iter()
                    .map(|p| ImagePerProviderStatus {
                        provider_name: (*p).into(),
                        provider_namespace: "banlieue-system".into(),
                        ready: true,
                        resolved_ref: Some(format!("/tpl/{p}")),
                        reason: None,
                        message: None,
                        zones: vec![],
                        source_digest: None,
                        min_os_disk_size_gib: None,
                        superseded_refs: Vec::new(),
                        ec2: None,
                        lambda_microvms: None,
                    })
                    .collect(),
                build_artifact: None,
                conditions: vec![],
                observed_generation: None,
                first_boot_sealing: None,
                enclave_measurements: None,
            }),
        }
    }

    fn provider(
        name: &str,
        labels: BTreeMap<String, String>,
        fds: Vec<FailureDomain>,
        caps: ProviderCapabilities,
    ) -> Provider {
        Provider {
            metadata: ObjectMeta {
                name: Some(name.into()),
                namespace: Some("banlieue-system".into()),
                labels: Some(labels),
                ..Default::default()
            },
            spec: ProviderSpec {
                provider_class_ref: LocalObjectReference {
                    name: "vsphere".into(),
                },
                connection: ProviderConnection {
                    endpoint: "https://vcenter/sdk".into(),
                    credentials_ref: Some(LocalObjectReference {
                        name: "creds".into(),
                    }),
                    insecure_skip_tls_verify: false,
                    ca_bundle: None,
                    azure: None,
                    ec2: None,
                    lambda_microvms: None,
                },
                capabilities: caps,
                paused: false,
                use_content_library: false,
                failure_domain_name_overrides: Vec::new(),
                attestation: None,
                scheduling: None,
                namespace_selector: None,
            },
            status: Some(ProviderStatus {
                failure_domains: fds,
                conditions: vec![],
                workload: None,
                observed_generation: None,
                ek_ca_certificates: vec![],
                zone_skips: Vec::new(),
            }),
        }
    }

    fn fd(
        name: &str,
        labels: BTreeMap<String, String>,
        storage: &[&str],
        network: &[&str],
        features: &[&str],
    ) -> FailureDomain {
        FailureDomain {
            name: name.into(),
            labels,
            attributes: FailureDomainAttributes {
                available_storage_classes: storage.iter().map(|s| s.to_string()).collect(),
                available_network_classes: network.iter().map(|s| s.to_string()).collect(),
                features: features.iter().map(|s| s.to_string()).collect(),
                raw: BTreeMap::new(),
                capacity: None,
            },
        }
    }

    fn lbls<const N: usize>(kv: [(&str, &str); N]) -> BTreeMap<String, String> {
        kv.into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn label_selector(kv: &[(&str, &str)]) -> LabelSelector {
        LabelSelector {
            match_labels: kv
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            match_expressions: vec![],
        }
    }

    fn caps_with(
        storage: &[(&str, &str, &str)],
        network: &[(&str, &str, &str)],
    ) -> ProviderCapabilities {
        // each tuple: (class_name, target_key, target_value)
        ProviderCapabilities {
            instance_sizes: Vec::new(),
            storage_classes: storage
                .iter()
                .map(|(name, k, v)| StorageClassMapping {
                    name: name.to_string(),
                    target: Some(BTreeMap::from([(k.to_string(), v.to_string())])),
                    ..Default::default()
                })
                .collect(),
            network_classes: network
                .iter()
                .map(|(name, k, v)| NetworkClassMapping {
                    name: name.to_string(),
                    target: Some(BTreeMap::from([(k.to_string(), v.to_string())])),
                    ..Default::default()
                })
                .collect(),
            features: vec![],
            device_classes: Vec::new(),
        }
    }

    /// The standard class: one `gold` disk, one `prod` NIC, EFI.
    fn gold_prod_class() -> VMClass {
        class(
            vec![("os", "gold")],
            vec![("eth0", "prod")],
            vec![],
            Firmware::Efi,
        )
    }

    /// The standard provider: one failure domain `fd-a` offering `gold`
    /// storage and the `prod` network.
    fn gold_prod_provider(name: &str) -> Provider {
        provider(
            name,
            BTreeMap::new(),
            vec![fd("fd-a", BTreeMap::new(), &["gold"], &["prod"], &[])],
            caps_with(
                &[("gold", "datastore", "ds-1")],
                &[("prod", "portGroup", "pg-1")],
            ),
        )
    }

    // --- Happy path ----------------------------------------------------------

    #[test]
    fn happy_path_picks_single_candidate() {
        let v = vm("db-01", "banlieue-system", BTreeMap::new());
        let cls = gold_prod_class();
        let img = image_ready_on(&["vc1"]);
        let p = provider(
            "vc1",
            lbls([("datacenter", "dc1")]),
            vec![fd(
                "vc1-cluster-a",
                lbls([("cluster", "a")]),
                &["gold"],
                &["prod"],
                &[],
            )],
            caps_with(
                &[("gold", "datastore", "ds-fast-01")],
                &[("prod", "portGroup", "vmnet-prod")],
            ),
        );

        let d = schedule(&v, &cls, &img, &[p], &[], &[]).expect("schedule");
        assert_eq!(d.provider_name, "vc1");
        assert_eq!(d.failure_domain_name, "vc1-cluster-a");
        assert_eq!(d.resolved_storage[0].class_name, "gold");
        assert_eq!(d.resolved_storage[0].backend_id, "ds-fast-01");
        assert_eq!(d.resolved_networks[0].class_name, "prod");
        assert_eq!(d.resolved_networks[0].backend_id, "vmnet-prod");
    }

    // --- Exclusions after an allocation failure (ADR-0173) -----------------

    fn az_two_zone_provider() -> Provider {
        provider(
            "az1",
            BTreeMap::new(),
            vec![
                fd("az1-zone-1", BTreeMap::new(), &["gold"], &["prod"], &[]),
                fd("az1-zone-2", BTreeMap::new(), &["gold"], &["prod"], &[]),
            ],
            caps_with(
                &[("gold", "datastore", "ds-1")],
                &[("prod", "portGroup", "pg-1")],
            ),
        )
    }

    fn excluded(fd: &str) -> Vec<(String, String)> {
        vec![("az1".to_string(), fd.to_string())]
    }

    #[test]
    fn a_vm_refused_in_its_zone_is_placed_in_another() {
        let v = scheduled_vm(
            "db-01",
            "banlieue-system",
            BTreeMap::new(),
            "az1",
            "az1-zone-1",
        );
        let (cls, img, providers) = (
            gold_prod_class(),
            image_ready_on(&["az1"]),
            [az_two_zone_provider()],
        );

        let kept = schedule(&v, &cls, &img, &providers, &[], &[]).expect("schedule");
        assert_eq!(
            kept.failure_domain_name, "az1-zone-1",
            "ADR-0125: kept while it fits"
        );

        let moved = schedule_avoiding(
            &v,
            &cls,
            &img,
            &providers,
            &[],
            &[],
            &excluded("az1-zone-1"),
        )
        .expect("another zone");
        assert_eq!(moved.failure_domain_name, "az1-zone-2");
        let same = schedule_excluding(
            &v,
            &cls,
            &img,
            &providers,
            &[],
            &[],
            &excluded("az1-zone-1"),
        )
        .expect("another zone");
        assert_eq!(same, moved);
    }

    #[test]
    fn an_exclusion_never_makes_a_vm_unschedulable() {
        let v = scheduled_vm(
            "db-01",
            "banlieue-system",
            BTreeMap::new(),
            "az1",
            "az1-zone-1",
        );
        let (cls, img) = (gold_prod_class(), image_ready_on(&["az1"]));
        let both = vec![
            ("az1".to_string(), "az1-zone-1".to_string()),
            ("az1".to_string(), "az1-zone-2".to_string()),
        ];
        let providers = [az_two_zone_provider()];
        assert!(
            schedule_avoiding(&v, &cls, &img, &providers, &[], &[], &both).is_err(),
            "strict: nothing else fits"
        );
        let kept = schedule_excluding(&v, &cls, &img, &providers, &[], &[], &both)
            .expect("falls back to the unexcluded answer");
        assert_eq!(kept.failure_domain_name, "az1-zone-1");
    }

    #[test]
    fn an_exclusion_names_a_provider_and_a_failure_domain() {
        let (cls, img) = (gold_prod_class(), image_ready_on(&["az1"]));
        let other_provider = vec![("az2".to_string(), "az1-zone-1".to_string())];
        let mut seen = std::collections::BTreeSet::new();
        for name in ["a", "b", "c", "d", "e", "f"] {
            let v = vm(name, "banlieue-system", BTreeMap::new());
            let d = schedule_avoiding(
                &v,
                &cls,
                &img,
                &[az_two_zone_provider()],
                &[],
                &[],
                &other_provider,
            )
            .expect("schedule");
            seen.insert(d.failure_domain_name);
        }
        assert!(
            seen.contains("az1-zone-1"),
            "another provider's exclusion leaves this one's zone alone"
        );
    }

    #[test]
    fn no_exclusion_is_plain_schedule() {
        let v = vm("db-01", "banlieue-system", BTreeMap::new());
        let (cls, img, providers) = (
            gold_prod_class(),
            image_ready_on(&["az1"]),
            [az_two_zone_provider()],
        );
        assert_eq!(
            schedule_excluding(&v, &cls, &img, &providers, &[], &[], &[]),
            schedule(&v, &cls, &img, &providers, &[], &[])
        );
    }

    // --- Filter: providerSelector ------------------------------------------

    #[test]
    fn provider_selector_rejects_non_matching_providers() {
        let v = vm_with_placement(
            "db-01",
            "ns",
            BTreeMap::new(),
            PlacementSpec {
                provider_selector: Some(label_selector(&[("datacenter", "dc2")])),
                ..Default::default()
            },
        );
        let cls = gold_prod_class();
        let img = image_ready_on(&["vc1"]);
        let p = provider(
            "vc1",
            lbls([("datacenter", "dc1")]),
            vec![],
            ProviderCapabilities::default(),
        );

        let err = schedule(&v, &cls, &img, &[p], &[], &[]).unwrap_err();
        assert_eq!(err, ScheduleError::NoProviderMatched);
        assert_eq!(err.reason(), reasons::NO_PROVIDER);
    }

    #[test]
    fn provider_selector_none_matches_every_provider() {
        let v = vm("db-01", "ns", BTreeMap::new()); // no selector
        let cls = gold_prod_class();
        let img = image_ready_on(&["vc1"]);
        let p = gold_prod_provider("vc1");

        assert!(schedule(&v, &cls, &img, &[p], &[], &[]).is_ok());
    }

    // --- Filter: failureDomainSelector --------------------------------------

    #[test]
    fn failure_domain_selector_drops_non_matching_fds() {
        let v = vm_with_placement(
            "db-01",
            "ns",
            BTreeMap::new(),
            PlacementSpec {
                failure_domain_selector: Some(label_selector(&[("cluster", "b")])),
                ..Default::default()
            },
        );
        let cls = gold_prod_class();
        let img = image_ready_on(&["vc1"]);
        let p = provider(
            "vc1",
            BTreeMap::new(),
            vec![
                fd("fd-a", lbls([("cluster", "a")]), &["gold"], &["prod"], &[]),
                fd("fd-b", lbls([("cluster", "b")]), &["gold"], &["prod"], &[]),
            ],
            caps_with(
                &[("gold", "datastore", "ds-1")],
                &[("prod", "portGroup", "pg-1")],
            ),
        );

        let d = schedule(&v, &cls, &img, &[p], &[], &[]).unwrap();
        assert_eq!(d.failure_domain_name, "fd-b");
    }

    // --- Filter: image readiness --------------------------------------------

    #[test]
    fn image_not_ready_on_provider_yields_image_not_ready() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let cls = gold_prod_class();
        let img = image_ready_on(&[]); // not ready anywhere
        let p = gold_prod_provider("vc1");

        let err = schedule(&v, &cls, &img, &[p], &[], &[]).unwrap_err();
        assert_eq!(err, ScheduleError::ImageNotReady);
    }

    // --- Filter: storage classes --------------------------------------------

    #[test]
    fn unsupported_storage_class_yields_no_failure_domain() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let cls = class(
            vec![("os", "platinum")],
            vec![("eth0", "prod")],
            vec![],
            Firmware::Efi,
        );
        let img = image_ready_on(&["vc1"]);
        let p = provider(
            "vc1",
            BTreeMap::new(),
            vec![fd(
                "fd-a",
                BTreeMap::new(),
                &["gold", "silver"],
                &["prod"],
                &[],
            )],
            caps_with(
                &[("gold", "datastore", "ds-1")],
                &[("prod", "portGroup", "pg-1")],
            ),
        );

        let err = schedule(&v, &cls, &img, &[p], &[], &[]).unwrap_err();
        match err {
            ScheduleError::NoFailureDomainMatched(msg) => {
                assert!(
                    msg.contains("platinum"),
                    "reject reasons mention class: {msg}"
                );
            }
            other => panic!("expected NoFailureDomainMatched, got {other:?}"),
        }
    }

    // --- Filter: network classes --------------------------------------------

    #[test]
    fn unsupported_network_class_yields_no_failure_domain() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let cls = class(
            vec![("os", "gold")],
            vec![("eth0", "mgmt")],
            vec![],
            Firmware::Efi,
        );
        let img = image_ready_on(&["vc1"]);
        let p = gold_prod_provider("vc1");

        let err = schedule(&v, &cls, &img, &[p], &[], &[]).unwrap_err();
        assert!(matches!(err, ScheduleError::NoFailureDomainMatched(_)));
    }

    // --- Filter: features ---------------------------------------------------

    #[test]
    fn unsupported_feature_yields_no_failure_domain() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let cls = class(
            vec![("os", "gold")],
            vec![("eth0", "prod")],
            vec!["gpuPassthrough"],
            Firmware::Efi,
        );
        let img = image_ready_on(&["vc1"]);
        let p = gold_prod_provider("vc1");

        let err = schedule(&v, &cls, &img, &[p], &[], &[]).unwrap_err();
        assert!(matches!(err, ScheduleError::NoFailureDomainMatched(_)));
    }

    // --- Filter: firmware (efi-secure) --------------------------------------

    #[test]
    fn efi_secure_without_feature_yields_firmware_unsupported() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let cls = class(
            vec![("os", "gold")],
            vec![("eth0", "prod")],
            vec![],
            Firmware::EfiSecure,
        );
        let img = image_ready_on(&["vc1"]);
        let p = gold_prod_provider("vc1");

        let err = schedule(&v, &cls, &img, &[p], &[], &[]).unwrap_err();
        assert_eq!(err, ScheduleError::FirmwareUnsupported);
    }

    // --- Filter: vTPM (ADR-0039) --------------------------------------------

    #[test]
    fn tpm_enabled_without_feature_yields_tpm_unsupported() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let cls = class_with_tpm_enabled(gold_prod_class(), true);
        let img = image_ready_on(&["vc1"]);
        let p = gold_prod_provider("vc1");

        let err = schedule(&v, &cls, &img, &[p], &[], &[]).unwrap_err();
        assert_eq!(err, ScheduleError::TpmUnsupported);
    }

    #[test]
    fn tpm_enabled_with_feature_is_accepted() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let cls = class_with_tpm_enabled(gold_prod_class(), true);
        let img = image_ready_on(&["vc1"]);
        let p = provider(
            "vc1",
            BTreeMap::new(),
            vec![fd("fd-a", BTreeMap::new(), &["gold"], &["prod"], &["vtpm"])],
            caps_with(
                &[("gold", "datastore", "ds-1")],
                &[("prod", "portGroup", "pg-1")],
            ),
        );

        let decision = schedule(&v, &cls, &img, &[p], &[], &[]).unwrap();
        assert_eq!(decision.failure_domain_name, "fd-a");
    }

    // ---- first-boot sealing on Cloud Hypervisor (ADR-0088, ADR-0112) ----
    //
    // Once excluded pending ADR-0088 Open question 2; ADR-0112 answers it, so
    // a sealing vTPM VM is placed on Cloud Hypervisor like any backend.

    fn sealing_fixture() -> (VirtualMachine, VMClass, VMImage) {
        let v = vm("db-01", "ns", BTreeMap::new());
        let cls = class_with_tpm_enabled(gold_prod_class(), true);
        let mut img = image_ready_on(&["ch1", "vc1"]);
        img.spec.first_boot_sealing = Some(banlieue_api::common::FirstBootSealing::default());
        (v, cls, img)
    }

    fn tpm_provider(name: &str, provider_class: &str) -> Provider {
        let mut p = provider(
            name,
            BTreeMap::new(),
            vec![fd("fd-a", BTreeMap::new(), &["gold"], &["prod"], &["vtpm"])],
            caps_with(
                &[("gold", "datastore", "ds-1")],
                &[("prod", "portGroup", "pg-1")],
            ),
        );
        p.spec.provider_class_ref.name = provider_class.into();
        p
    }

    #[test]
    fn first_boot_sealing_is_placed_on_cloud_hypervisor() {
        let (v, cls, img) = sealing_fixture();
        let decision = schedule(
            &v,
            &cls,
            &img,
            &[tpm_provider("ch1", "cloud-hypervisor")],
            &[],
            &[],
        )
        .expect("a sealing vTPM VM fits a Cloud Hypervisor provider with vtpm");
        assert_eq!(decision.provider_name, "ch1");
    }

    #[test]
    fn cloud_hypervisor_still_takes_vtpm_vms_that_do_not_declare_sealing() {
        let (v, cls, mut img) = sealing_fixture();
        img.spec.first_boot_sealing = None;
        let decision = schedule(
            &v,
            &cls,
            &img,
            &[tpm_provider("ch1", "cloud-hypervisor")],
            &[],
            &[],
        )
        .unwrap();
        assert_eq!(decision.provider_name, "ch1");
    }

    #[test]
    fn tpm_disabled_does_not_require_feature() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let cls = gold_prod_class();
        let img = image_ready_on(&["vc1"]);
        let p = gold_prod_provider("vc1");

        let decision = schedule(&v, &cls, &img, &[p], &[], &[]).unwrap();
        assert_eq!(decision.failure_domain_name, "fd-a");
    }

    #[test]
    fn efi_secure_with_feature_is_accepted() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let cls = class(
            vec![("os", "gold")],
            vec![("eth0", "prod")],
            vec![],
            Firmware::EfiSecure,
        );
        let img = image_ready_on(&["vc1"]);
        let p = provider(
            "vc1",
            BTreeMap::new(),
            vec![fd(
                "fd-a",
                BTreeMap::new(),
                &["gold"],
                &["prod"],
                &["efiSecureBoot"],
            )],
            caps_with(
                &[("gold", "datastore", "ds-1")],
                &[("prod", "portGroup", "pg-1")],
            ),
        );

        assert!(schedule(&v, &cls, &img, &[p], &[], &[]).is_ok());
    }

    // --- Anti-affinity ------------------------------------------------------

    #[test]
    fn required_anti_affinity_drops_colliding_fd() {
        // Two FDs; one already hosts a sibling matching the rule's selector.
        let labels_db_prod = lbls([("app", "db-prod")]);
        let placement = PlacementSpec {
            anti_affinity: vec![AntiAffinityRule {
                topology_key: "failure_domain".into(),
                label_selector: label_selector(&[("app", "db-prod")]),
                mode: AffinityMode::Required,
            }],
            ..Default::default()
        };
        let v = vm_with_placement("db-02", "ns", labels_db_prod.clone(), placement);
        let sibling = scheduled_vm("db-01", "ns", labels_db_prod.clone(), "vc1", "fd-a");

        let cls = gold_prod_class();
        let img = image_ready_on(&["vc1"]);
        let p = provider(
            "vc1",
            BTreeMap::new(),
            vec![
                fd(
                    "fd-a",
                    lbls([("failure_domain", "fd-a")]),
                    &["gold"],
                    &["prod"],
                    &[],
                ),
                fd(
                    "fd-b",
                    lbls([("failure_domain", "fd-b")]),
                    &["gold"],
                    &["prod"],
                    &[],
                ),
            ],
            caps_with(
                &[("gold", "datastore", "ds-1")],
                &[("prod", "portGroup", "pg-1")],
            ),
        );

        let d = schedule(&v, &cls, &img, &[p], &[sibling], &[]).unwrap();
        assert_eq!(d.failure_domain_name, "fd-b", "must avoid fd-a");
    }

    #[test]
    fn required_anti_affinity_can_block_all_candidates() {
        let labels_db_prod = lbls([("app", "db-prod")]);
        let placement = PlacementSpec {
            anti_affinity: vec![AntiAffinityRule {
                topology_key: "failure_domain".into(),
                label_selector: label_selector(&[("app", "db-prod")]),
                mode: AffinityMode::Required,
            }],
            ..Default::default()
        };
        let v = vm_with_placement("db-02", "ns", labels_db_prod.clone(), placement);
        let sibling = scheduled_vm("db-01", "ns", labels_db_prod, "vc1", "fd-a");

        let cls = gold_prod_class();
        let img = image_ready_on(&["vc1"]);
        let p = provider(
            "vc1",
            BTreeMap::new(),
            vec![fd(
                "fd-a",
                lbls([("failure_domain", "fd-a")]),
                &["gold"],
                &["prod"],
                &[],
            )],
            caps_with(
                &[("gold", "datastore", "ds-1")],
                &[("prod", "portGroup", "pg-1")],
            ),
        );

        let err = schedule(&v, &cls, &img, &[p], &[sibling], &[]).unwrap_err();
        match err {
            ScheduleError::AntiAffinityUnsatisfied(key) => {
                assert_eq!(key, "failure_domain");
            }
            other => panic!("expected AntiAffinityUnsatisfied, got {other:?}"),
        }
    }

    // --- Reject-reason capping (SEC-015) -------------------------------------

    #[test]
    fn reject_reasons_under_cap_render_in_full() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let cls = class(
            vec![("os", "platinum")],
            vec![("eth0", "prod")],
            vec![],
            Firmware::Efi,
        );
        let img = image_ready_on(&["vc1"]);
        let p = provider(
            "vc1",
            BTreeMap::new(),
            vec![
                fd("fd-a", BTreeMap::new(), &["gold"], &["prod"], &[]),
                fd("fd-b", BTreeMap::new(), &["gold"], &["prod"], &[]),
            ],
            caps_with(
                &[("gold", "datastore", "ds-1")],
                &[("prod", "portGroup", "pg-1")],
            ),
        );

        let err = schedule(&v, &cls, &img, &[p], &[], &[]).unwrap_err();
        match err {
            ScheduleError::NoFailureDomainMatched(msg) => {
                assert!(msg.contains("vc1/fd-a:"), "first reason kept: {msg}");
                assert!(msg.contains("vc1/fd-b:"), "second reason kept: {msg}");
                assert!(!msg.contains("more"), "no summary under the cap: {msg}");
            }
            other => panic!("expected NoFailureDomainMatched, got {other:?}"),
        }
    }

    #[test]
    fn reject_reasons_over_cap_are_summarized() {
        let extra = 5;
        let fds: Vec<FailureDomain> = (0..MAX_REJECT_REASONS + extra)
            .map(|i| {
                fd(
                    &format!("fd-{i:02}"),
                    BTreeMap::new(),
                    &["gold"],
                    &["prod"],
                    &[],
                )
            })
            .collect();
        let v = vm("db-01", "ns", BTreeMap::new());
        let cls = class(
            vec![("os", "platinum")],
            vec![("eth0", "prod")],
            vec![],
            Firmware::Efi,
        );
        let img = image_ready_on(&["vc1"]);
        let p = provider(
            "vc1",
            BTreeMap::new(),
            fds,
            caps_with(
                &[("gold", "datastore", "ds-1")],
                &[("prod", "portGroup", "pg-1")],
            ),
        );

        let err = schedule(&v, &cls, &img, &[p], &[], &[]).unwrap_err();
        match err {
            ScheduleError::NoFailureDomainMatched(msg) => {
                let first_omitted = format!("vc1/fd-{MAX_REJECT_REASONS:02}:");
                assert!(msg.contains("vc1/fd-00:"), "first reason kept: {msg}");
                assert!(
                    !msg.contains(&first_omitted),
                    "reason past the cap is omitted: {msg}"
                );
                assert!(
                    msg.ends_with(&format!("; … and {extra} more")),
                    "summary appended: {msg}"
                );
            }
            other => panic!("expected NoFailureDomainMatched, got {other:?}"),
        }
    }

    #[test]
    fn reject_reasons_collector_keeps_exactly_max() {
        let mut reasons = RejectReasons::default();
        for i in 0..MAX_REJECT_REASONS * 2 {
            reasons.push(format!("reason-{i}"));
        }
        let msg = reasons.render();
        assert_eq!(
            msg.matches("reason-").count(),
            MAX_REJECT_REASONS,
            "exactly MAX_REJECT_REASONS kept: {msg}"
        );
        assert!(msg.ends_with(&format!("; … and {MAX_REJECT_REASONS} more")));
    }

    // --- Spread (ADR-0098) --------------------------------------------------

    const POOL_LABEL: &str = "banlieue.io/pool";
    const HOSTS: [&str; 3] = ["h1", "h2", "h3"];

    /// Three single-domain providers, all able to run the test class.
    fn three_hosts() -> (Vec<Provider>, VMImage, VMClass) {
        let providers = HOSTS
            .iter()
            .map(|h| {
                provider(
                    h,
                    BTreeMap::new(),
                    vec![fd(h, BTreeMap::new(), &["gold"], &["prod"], &[])],
                    caps_with(
                        &[("gold", "datastore", "ds")],
                        &[("prod", "portGroup", "pg")],
                    ),
                )
            })
            .collect();
        let cls = gold_prod_class();
        (providers, image_ready_on(&HOSTS), cls)
    }

    fn member(name: &str, pool: &str) -> VirtualMachine {
        vm(name, "ns", lbls([(POOL_LABEL, pool)]))
    }

    fn placed_member(name: &str, pool: &str, host: &str) -> VirtualMachine {
        scheduled_vm(name, "ns", lbls([(POOL_LABEL, pool)]), host, host)
    }

    fn host_of(v: &VirtualMachine, existing: &[VirtualMachine]) -> String {
        let (providers, img, cls) = three_hosts();
        schedule(v, &cls, &img, &providers, existing, &[])
            .unwrap()
            .failure_domain_name
    }

    #[test]
    fn a_pool_spreads_evenly_as_members_are_placed() {
        let mut existing = Vec::new();
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for i in 0..6 {
            let name = format!("pool-a-{i}");
            let host = host_of(&member(&name, "a"), &existing);
            *counts.entry(host.clone()).or_default() += 1;
            existing.push(placed_member(&name, "a", &host));
        }
        assert_eq!(counts.len(), HOSTS.len(), "every host used: {counts:?}");
        assert!(counts.values().all(|&n| n == 2), "two per host: {counts:?}");
    }

    #[test]
    fn the_least_loaded_host_wins_whatever_the_name() {
        let existing = vec![
            placed_member("m1", "a", "h1"),
            placed_member("m2", "a", "h2"),
        ];
        for i in 0..20 {
            let v = member(&format!("new-{i}"), "a");
            assert_eq!(host_of(&v, &existing), "h3");
        }
    }

    /// A pool member spreads against its own pool; other VMs only break ties.
    #[test]
    fn the_spread_group_of_a_member_is_its_pool() {
        let existing = vec![
            placed_member("a1", "a", "h1"),
            placed_member("a2", "a", "h2"),
            placed_member("b1", "b", "h3"),
            placed_member("b2", "b", "h3"),
            placed_member("b3", "b", "h3"),
        ];
        assert_eq!(host_of(&member("a3", "a"), &existing), "h3");
    }

    /// Among equally loaded hosts (for its pool), the one with fewer VMs
    /// overall wins.
    #[test]
    fn total_load_breaks_a_tie_in_pool_load() {
        let existing = vec![
            placed_member("b1", "b", "h1"),
            placed_member("b2", "b", "h2"),
        ];
        assert_eq!(host_of(&member("a1", "a"), &existing), "h3");
    }

    #[test]
    fn a_vm_outside_any_pool_spreads_against_every_vm() {
        let existing = vec![
            scheduled_vm("x1", "ns", BTreeMap::new(), "h1", "h1"),
            scheduled_vm("x2", "ns", BTreeMap::new(), "h1", "h1"),
            placed_member("a1", "a", "h2"),
            placed_member("a2", "a", "h3"),
        ];
        for i in 0..20 {
            let v = vm(&format!("solo-{i}"), "ns", BTreeMap::new());
            assert_ne!(host_of(&v, &existing), "h1");
        }
    }

    /// With nothing placed, the choice depends on the VM (rendezvous
    /// hashing), so concurrent members that cannot see each other spread;
    /// and it is deterministic.
    #[test]
    fn ties_are_broken_per_vm_not_by_a_fixed_order() {
        let mut chosen = std::collections::BTreeSet::new();
        for i in 0..30 {
            let v = member(&format!("race-{i}"), "a");
            let first = host_of(&v, &[]);
            assert_eq!(first, host_of(&v, &[]), "same inputs, same answer");
            chosen.insert(first);
        }
        assert_eq!(
            chosen.len(),
            HOSTS.len(),
            "ties reach every host: {chosen:?}"
        );
    }

    // --- Concurrent members of one pool spread deterministically -------------
    //
    // A pool creates its members together and the controller reconciles them
    // concurrently: each is scheduled from a listing in which no sibling has
    // recorded a placement yet. Counting recorded placements alone saw every
    // domain empty for every member, and the rendezvous hash sent two members
    // to the same domain about as often as chance (found live: both warm
    // members of a two-zone EC2 pool in one zone). An unplaced sibling that
    // comes before the VM (creation time, then name) counts where it will be
    // placed, so every member computes the same assignment.

    /// Where each member of `names` goes when every one of them is scheduled
    /// from a listing in which all of them exist and none is placed yet.
    fn concurrent_hosts(names: &[String]) -> Vec<String> {
        let listing: Vec<VirtualMachine> = names.iter().map(|n| member(n, "a")).collect();
        listing.iter().map(|v| host_of(v, &listing)).collect()
    }

    #[test]
    fn members_scheduled_together_never_share_a_domain_while_one_is_free() {
        for round in 0..30 {
            let names: Vec<String> = (0..HOSTS.len())
                .map(|i| format!("pool-{round}-{i}"))
                .collect();
            let hosts = concurrent_hosts(&names);
            let distinct: std::collections::BTreeSet<&String> = hosts.iter().collect();
            assert_eq!(distinct.len(), HOSTS.len(), "round {round}: {hosts:?}");
        }
    }

    #[test]
    fn members_scheduled_together_spread_evenly_past_one_per_domain() {
        let names: Vec<String> = (0..HOSTS.len() * 2).map(|i| format!("m-{i}")).collect();
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for host in concurrent_hosts(&names) {
            *counts.entry(host).or_default() += 1;
        }
        assert!(counts.values().all(|&n| n == 2), "two per host: {counts:?}");
    }

    /// A member that does see an earlier sibling's recorded placement makes
    /// the choice it would have made without seeing it: the assignment does
    /// not depend on which status write the listing caught.
    #[test]
    fn a_recorded_sibling_and_a_pending_one_give_the_same_answer() {
        for round in 0..30 {
            let first = format!("pool-{round}-0");
            let second = format!("pool-{round}-1");
            let pending = vec![member(&first, "a"), member(&second, "a")];
            let first_host = host_of(&pending[0], &pending);
            let recorded = vec![
                placed_member(&first, "a", &first_host),
                member(&second, "a"),
            ];
            assert_eq!(
                host_of(&pending[1], &pending),
                host_of(&recorded[1], &recorded),
                "round {round}"
            );
        }
    }

    /// Only an earlier member is counted: the first one is placed as if alone.
    #[test]
    fn the_first_member_is_placed_as_if_alone() {
        let listing = vec![member("m-0", "a"), member("m-1", "a")];
        assert_eq!(
            host_of(&listing[0], &listing),
            host_of(&listing[0], &listing[..1])
        );
    }

    /// A sibling being deleted will never be placed, and another pool's
    /// pending members are not this pool's spread group.
    #[test]
    fn a_deleting_sibling_or_another_pools_member_is_not_pending() {
        let alone = host_of(&member("m-1", "a"), &[]);
        let mut deleting = member("m-0", "a");
        deleting.metadata.deletion_timestamp =
            Some(k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                k8s_openapi::jiff::Timestamp::UNIX_EPOCH,
            ));
        assert_eq!(host_of(&member("m-1", "a"), &[deleting]), alone);
        assert_eq!(host_of(&member("m-1", "a"), &[member("m-0", "b")]), alone);
    }

    #[test]
    fn a_vm_does_not_count_against_itself() {
        let existing = vec![
            placed_member("self", "a", "h1"),
            placed_member("m2", "a", "h2"),
            placed_member("m3", "a", "h3"),
        ];
        assert_eq!(host_of(&member("self", "a"), &existing), "h1");
    }

    /// Spread orders what the filters allow; it never overrides them.
    #[test]
    fn a_selector_beats_spread() {
        let existing = vec![
            placed_member("m1", "a", "h1"),
            placed_member("m2", "a", "h1"),
        ];
        let v = vm_with_placement(
            "pinned",
            "ns",
            lbls([(POOL_LABEL, "a")]),
            PlacementSpec {
                provider_selector: Some(label_selector(&[("host", "h1")])),
                ..PlacementSpec::default()
            },
        );
        let (mut providers, img, cls) = three_hosts();
        for p in &mut providers {
            let name = p.metadata.name.clone().unwrap_or_default();
            p.metadata.labels = Some(lbls([("host", name.as_str())]));
        }
        let d = schedule(&v, &cls, &img, &providers, &existing, &[]).unwrap();
        assert_eq!(d.failure_domain_name, "h1");
    }

    // --- Backend ID resolution ---------------------------------------------

    #[test]
    fn backend_id_uses_first_value_by_btreemap_key_order() {
        // Target { datastoreCluster: "dsc-gold" } — single value, picked directly.
        let v = vm("db-01", "ns", BTreeMap::new());
        let cls = class(vec![("os", "gold")], vec![], vec![], Firmware::Efi);
        let img = image_ready_on(&["vc1"]);
        let p = provider(
            "vc1",
            BTreeMap::new(),
            vec![fd("fd-a", BTreeMap::new(), &["gold"], &[], &[])],
            caps_with(&[("gold", "datastoreCluster", "dsc-gold")], &[]),
        );
        let d = schedule(&v, &cls, &img, &[p], &[], &[]).unwrap();
        assert_eq!(d.resolved_storage[0].backend_id, "dsc-gold");
    }

    #[test]
    fn backend_id_falls_back_to_class_name_when_no_mapping_present() {
        // The class IS available on the failure domain (so it passes the filter)
        // but the Provider's capabilities table has no entry — the backend_id
        // is set to the class name itself.
        let v = vm("db-01", "ns", BTreeMap::new());
        let cls = class(vec![("os", "gold")], vec![], vec![], Firmware::Efi);
        let img = image_ready_on(&["vc1"]);
        let mut p = provider(
            "vc1",
            BTreeMap::new(),
            vec![fd("fd-a", BTreeMap::new(), &["gold"], &[], &[])],
            ProviderCapabilities::default(),
        );
        // Make the class "available" on the failure domain without an explicit mapping.
        if let Some(status) = p.status.as_mut() {
            status.failure_domains[0]
                .attributes
                .available_storage_classes = vec!["gold".into()];
        }

        let d = schedule(&v, &cls, &img, &[p], &[], &[]).unwrap();
        assert_eq!(d.resolved_storage[0].backend_id, "gold");
    }

    // --- to_scheduled_placement --------------------------------------------

    #[test]
    fn to_scheduled_placement_round_trips_resolution() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let cls = gold_prod_class();
        let img = image_ready_on(&["vc1"]);
        let p = gold_prod_provider("vc1");
        let d = schedule(&v, &cls, &img, &[p], &[], &[]).unwrap();

        let now = k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
            k8s_openapi::jiff::Timestamp::now(),
        );
        let sp = d.to_scheduled_placement(now);
        assert_eq!(sp.provider_name, "vc1");
        assert_eq!(sp.failure_domain, "fd-a");
        assert_eq!(sp.resolved_storage[0].backend_id, "ds-1");
        assert_eq!(sp.resolved_networks[0].backend_id, "pg-1");
        assert!(sp.scheduled_at.is_some());
    }

    // --- to_scheduled_placement_keeping: scheduledAt is when a decision was
    // made, so an unchanged decision must not be re-stamped. The reconciler
    // calls this on every pass; a fresh timestamp each time made every VM a
    // write per reconcile, and each write woke the next reconcile. ---------

    fn time(s: &str) -> k8s_openapi::apimachinery::pkg::apis::meta::v1::Time {
        k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(s.parse().expect("an RFC 3339 time"))
    }

    fn a_decision() -> Decision {
        let v = vm("db-01", "ns", BTreeMap::new());
        let cls = gold_prod_class();
        let img = image_ready_on(&["vc1"]);
        let p = gold_prod_provider("vc1");
        schedule(&v, &cls, &img, &[p], &[], &[]).unwrap()
    }

    #[test]
    fn an_unchanged_placement_keeps_the_time_it_was_decided() {
        let d = a_decision();
        let decided = time("2026-11-19T10:00:00Z");
        let previous = d.to_scheduled_placement(decided.clone());

        let kept = d.to_scheduled_placement_keeping(Some(&previous), time("2026-11-19T18:00:00Z"));

        assert_eq!(kept.scheduled_at, Some(decided));
        assert_eq!(
            kept, previous,
            "the whole placement must be byte for byte the same"
        );
    }

    #[test]
    fn a_first_placement_is_stamped_now() {
        let d = a_decision();
        let now = time("2026-11-19T18:00:00Z");

        let placed = d.to_scheduled_placement_keeping(None, now.clone());

        assert_eq!(placed.scheduled_at, Some(now));
    }

    #[test]
    fn a_previous_placement_with_no_recorded_time_is_stamped_once() {
        // A status written before the field existed has no time: fill it in once, then keep it.
        let d = a_decision();
        let mut previous = d.to_scheduled_placement(time("2026-11-19T10:00:00Z"));
        previous.scheduled_at = None;
        let now = time("2026-11-19T18:00:00Z");

        let placed = d.to_scheduled_placement_keeping(Some(&previous), now.clone());

        assert_eq!(placed.scheduled_at, Some(now));
    }

    #[test]
    fn a_different_provider_is_a_new_decision_stamped_now() {
        let d = a_decision();
        let previous = d.to_scheduled_placement(time("2026-11-19T10:00:00Z"));
        let mut moved = d.clone();
        moved.provider_name = "vc2".into();
        let now = time("2026-11-19T18:00:00Z");

        let placed = moved.to_scheduled_placement_keeping(Some(&previous), now.clone());

        assert_eq!(placed.provider_name, "vc2");
        assert_eq!(placed.scheduled_at, Some(now));
    }

    #[test]
    fn a_different_failure_domain_is_a_new_decision_stamped_now() {
        let d = a_decision();
        let previous = d.to_scheduled_placement(time("2026-11-19T10:00:00Z"));
        let mut moved = d.clone();
        moved.failure_domain_name = "fd-b".into();
        let now = time("2026-11-19T18:00:00Z");

        let placed = moved.to_scheduled_placement_keeping(Some(&previous), now.clone());

        assert_eq!(placed.scheduled_at, Some(now));
    }

    #[test]
    fn a_different_resolved_storage_or_network_is_a_new_decision_stamped_now() {
        let d = a_decision();
        let previous = d.to_scheduled_placement(time("2026-11-19T10:00:00Z"));
        let now = time("2026-11-19T18:00:00Z");

        let mut other_storage = d.clone();
        other_storage.resolved_storage[0].backend_id = "ds-2".into();
        assert_eq!(
            other_storage
                .to_scheduled_placement_keeping(Some(&previous), now.clone())
                .scheduled_at,
            Some(now.clone())
        );

        let mut other_network = d.clone();
        other_network.resolved_networks[0].backend_id = "pg-2".into();
        assert_eq!(
            other_network
                .to_scheduled_placement_keeping(Some(&previous), now.clone())
                .scheduled_at,
            Some(now)
        );
    }

    #[test]
    fn repeating_the_same_decision_is_a_fixed_point_so_a_reconcile_writes_nothing_new() {
        // The property that stops the write loop: feed each result back in as the next
        // pass's previous placement, with a later clock each time, and nothing changes.
        let d = a_decision();
        let first = d.to_scheduled_placement_keeping(None, time("2026-11-19T10:00:00Z"));

        let mut current = first.clone();
        for later in [
            "2026-11-19T10:00:04Z",
            "2026-11-19T10:00:08Z",
            "2026-11-19T11:30:00Z",
            "2026-11-20T00:00:00Z",
        ] {
            current = d.to_scheduled_placement_keeping(Some(&current), time(later));
            assert_eq!(
                current, first,
                "pass at {later} re-stamped an unchanged decision"
            );
        }
    }

    // --- Provider liveness (ADR-0102) --------------------------------------

    fn with_heartbeat(mut p: Provider, heartbeat: banlieue_api::banlieue::Heartbeat) -> Provider {
        let status = p.status.get_or_insert_with(Default::default);
        status.workload = Some(banlieue_api::banlieue::ProviderWorkloadStatus {
            heartbeat: Some(heartbeat),
            ..Default::default()
        });
        p
    }

    /// The 2026-10-13 outage: two of three hosts' providers had stopped.
    /// Nothing new may land on them, whatever the spread would prefer.
    #[test]
    fn a_stale_provider_receives_no_new_vm() {
        use banlieue_api::banlieue::Heartbeat::{Alive, Stale};
        let (providers, img, cls) = three_hosts();
        let providers: Vec<Provider> = providers
            .into_iter()
            .map(|p| {
                let hb = if p.name_any() == "h2" { Alive } else { Stale };
                with_heartbeat(p, hb)
            })
            .collect();
        for name in ["a", "b", "c", "d", "e", "f"] {
            let v = vm(name, "banlieue-system", BTreeMap::new());
            let d = schedule(&v, &cls, &img, &providers, &[], &[]).expect("schedule");
            assert_eq!(d.provider_name, "h2", "{name}");
        }
    }

    #[test]
    fn every_candidate_stale_is_provider_not_alive() {
        let (providers, img, cls) = three_hosts();
        let providers: Vec<Provider> = providers
            .into_iter()
            .map(|p| with_heartbeat(p, banlieue_api::banlieue::Heartbeat::Stale))
            .collect();
        let v = vm("a", "banlieue-system", BTreeMap::new());
        let err = schedule(&v, &cls, &img, &providers, &[], &[]).unwrap_err();
        assert_eq!(err, ScheduleError::ProviderNotAlive);
        assert_eq!(err.reason(), "ProviderNotAlive");
    }

    /// `Absent` (no Lease: `--no-leader-elect`, the e2e tiers) and an
    /// unevaluated heartbeat (a Provider from before ADR-0102) schedule as
    /// they always did.
    #[test]
    fn an_absent_or_unevaluated_heartbeat_still_schedules() {
        let (providers, img, cls) = three_hosts();
        let mut providers = providers.into_iter();
        let absent = with_heartbeat(
            providers.next().unwrap(),
            banlieue_api::banlieue::Heartbeat::Absent,
        );
        let unevaluated = providers.next().unwrap();
        for only in [absent, unevaluated] {
            let expected = only.name_any();
            let v = vm("a", "banlieue-system", BTreeMap::new());
            let d = schedule(&v, &cls, &img, &[only], &[], &[]).expect("schedule");
            assert_eq!(d.provider_name, expected);
        }
    }

    // --- Unschedulable Providers (ADR-0124) --------------------------------

    fn labelled(mut p: Provider, key: &str, value: &str) -> Provider {
        p.metadata
            .labels
            .get_or_insert_with(BTreeMap::new)
            .insert(key.into(), value.into());
        p
    }

    /// A cordoned host takes no new VM, whatever the spread would prefer.
    #[test]
    fn an_unschedulable_provider_takes_no_new_vm() {
        let (providers, img, cls) = three_hosts();
        let providers: Vec<Provider> = providers
            .into_iter()
            .map(|p| {
                if p.name_any() == "h2" {
                    p
                } else {
                    labelled(p, LABEL_UNSCHEDULABLE, "true")
                }
            })
            .collect();
        for name in ["a", "b", "c", "d", "e", "f"] {
            let v = vm(name, "banlieue-system", BTreeMap::new());
            let d = schedule(&v, &cls, &img, &providers, &[], &[]).expect("schedule");
            assert_eq!(d.provider_name, "h2", "{name}");
        }
    }

    #[test]
    fn every_candidate_unschedulable_is_provider_unschedulable() {
        let (providers, img, cls) = three_hosts();
        let providers: Vec<Provider> = providers
            .into_iter()
            .map(|p| labelled(p, LABEL_UNSCHEDULABLE, "true"))
            .collect();
        let v = vm("a", "banlieue-system", BTreeMap::new());
        let err = schedule(&v, &cls, &img, &providers, &[], &[]).unwrap_err();
        assert!(
            matches!(err, ScheduleError::ProviderUnschedulable(_)),
            "{err:?}"
        );
        assert_eq!(err.reason(), "ProviderUnschedulable");
    }

    /// Three hosts whose failure domains are labelled with their own name, the
    /// way a VM pins one host with `failureDomainSelector: {name: ...}`.
    fn three_named_hosts() -> (Vec<Provider>, VMImage, VMClass) {
        let (_, img, cls) = three_hosts();
        let providers = HOSTS
            .iter()
            .map(|h| {
                provider(
                    h,
                    BTreeMap::new(),
                    vec![fd(h, lbls([("name", *h)]), &["gold"], &["prod"], &[])],
                    caps_with(
                        &[("gold", "datastore", "ds")],
                        &[("prod", "portGroup", "pg")],
                    ),
                )
            })
            .collect();
        (providers, img, cls)
    }

    fn pinned_to(fd_name: &str) -> VirtualMachine {
        vm_with_placement(
            "a",
            "banlieue-system",
            BTreeMap::new(),
            PlacementSpec {
                failure_domain_selector: Some(label_selector(&[("name", fd_name)])),
                ..Default::default()
            },
        )
    }

    /// The rough edge found rolling ADR-0124 out: a VM pinned to a cordoned
    /// host by its failure-domain selector failed at the failure-domain step
    /// (`NoFailureDomainMatched`, a message naming every host but the
    /// cordoned one), because other, uncordoned Providers passed the cordon
    /// filter. The cordon is what stopped it, so the reason says so.
    #[test]
    fn a_vm_only_a_cordoned_provider_could_take_is_provider_unschedulable() {
        let (providers, img, cls) = three_named_hosts();
        let providers: Vec<Provider> = providers
            .into_iter()
            .map(|p| {
                if p.name_any() == "h1" {
                    labelled(p, LABEL_UNSCHEDULABLE, "true")
                } else {
                    p
                }
            })
            .collect();
        let err = schedule(&pinned_to("h1"), &cls, &img, &providers, &[], &[]).unwrap_err();
        assert_eq!(err.reason(), "ProviderUnschedulable");
        let ScheduleError::ProviderUnschedulable(names) = &err else {
            panic!("expected ProviderUnschedulable, got {err:?}");
        };
        assert_eq!(names, "h1");
        assert!(err.to_string().contains("h1"), "{err}");
    }

    /// A failure the cordon did not cause keeps its own reason: without the
    /// cordon the VM still could not be placed.
    #[test]
    fn a_failure_the_cordon_did_not_cause_keeps_its_reason() {
        let (providers, img, cls) = three_named_hosts();
        let providers: Vec<Provider> = providers
            .into_iter()
            .map(|p| {
                if p.name_any() == "h1" {
                    labelled(p, LABEL_UNSCHEDULABLE, "true")
                } else {
                    p
                }
            })
            .collect();
        let err = schedule(&pinned_to("nowhere"), &cls, &img, &providers, &[], &[]).unwrap_err();
        assert!(
            matches!(err, ScheduleError::NoFailureDomainMatched(_)),
            "{err:?}"
        );
    }

    /// Every candidate cordoned also names them.
    #[test]
    fn every_candidate_unschedulable_names_them() {
        let (providers, img, cls) = three_hosts();
        let providers: Vec<Provider> = providers
            .into_iter()
            .map(|p| labelled(p, LABEL_UNSCHEDULABLE, "true"))
            .collect();
        let v = vm("a", "banlieue-system", BTreeMap::new());
        let err = schedule(&v, &cls, &img, &providers, &[], &[]).unwrap_err();
        assert_eq!(
            err,
            ScheduleError::ProviderUnschedulable("h1, h2, h3".into())
        );
    }

    /// Only `"true"` cordons: any other value, or none, is schedulable.
    #[test]
    fn only_true_makes_a_provider_unschedulable() {
        let (providers, img, cls) = three_hosts();
        for value in ["false", "", "yes", "True"] {
            let p = labelled(providers[0].clone(), LABEL_UNSCHEDULABLE, value);
            let expected = p.name_any();
            let v = vm("a", "banlieue-system", BTreeMap::new());
            let d = schedule(&v, &cls, &img, &[p], &[], &[]).expect("schedule");
            assert_eq!(d.provider_name, expected, "{value:?}");
        }
    }

    /// The cordon is checked before liveness: a cordoned, stale host reports
    /// the cordon, and an uncordoned but stale one is still not alive.
    #[test]
    fn unschedulable_is_reported_before_liveness() {
        let (providers, img, cls) = three_hosts();
        let mut providers = providers.into_iter();
        let cordoned_and_stale = with_heartbeat(
            labelled(providers.next().unwrap(), LABEL_UNSCHEDULABLE, "true"),
            banlieue_api::banlieue::Heartbeat::Stale,
        );
        let only_stale = with_heartbeat(
            providers.next().unwrap(),
            banlieue_api::banlieue::Heartbeat::Stale,
        );
        let v = vm("a", "banlieue-system", BTreeMap::new());
        assert_eq!(
            schedule(
                &v,
                &cls,
                &img,
                std::slice::from_ref(&cordoned_and_stale),
                &[],
                &[]
            )
            .unwrap_err()
            .reason(),
            "ProviderUnschedulable"
        );
        assert_eq!(
            schedule(&v, &cls, &img, &[cordoned_and_stale, only_stale], &[], &[]).unwrap_err(),
            ScheduleError::ProviderNotAlive
        );
    }

    /// `v`, as placed by `d`: what the reconciler records before it re-runs the scheduler on
    /// every later pass.
    fn placed_by(mut v: VirtualMachine, d: &Decision) -> VirtualMachine {
        let now = k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
            k8s_openapi::jiff::Timestamp::now(),
        );
        v.status = Some(VirtualMachineStatus {
            scheduled: Some(d.to_scheduled_placement(now)),
            ..Default::default()
        });
        v
    }

    /// Cordoning a host, or its provider going stale, must not move the VMs already on it: the
    /// reconciler re-runs the scheduler every pass, and drift under the default
    /// `migrationPolicy` recreates the VM elsewhere, losing a local disk (ADR-0124 decision 3,
    /// ADR-0102). The VM's own Provider stays a candidate, so its decision does not change.
    #[test]
    fn a_placed_vm_keeps_its_provider_when_it_is_cordoned_or_stale() {
        let (providers, img, cls) = three_hosts();
        let v = vm("a", "banlieue-system", BTreeMap::new());
        let first = schedule(&v, &cls, &img, &providers, &[], &[]).expect("schedule");
        let v = placed_by(v, &first);
        for (what, mark) in [
            (
                "cordoned",
                (|p: Provider| labelled(p, LABEL_UNSCHEDULABLE, "true"))
                    as fn(Provider) -> Provider,
            ),
            ("stale", |p: Provider| {
                with_heartbeat(p, banlieue_api::banlieue::Heartbeat::Stale)
            }),
        ] {
            let marked: Vec<Provider> = providers
                .iter()
                .cloned()
                .map(|p| {
                    if p.name_any() == first.provider_name {
                        mark(p)
                    } else {
                        p
                    }
                })
                .collect();
            let again = schedule(&v, &cls, &img, &marked, &[], &[]).expect("schedule");
            assert_eq!(again.provider_name, first.provider_name, "{what}: no drift");
            assert_eq!(
                again.failure_domain_name, first.failure_domain_name,
                "{what}"
            );
            // A new VM still avoids it.
            let fresh = vm("b", "banlieue-system", BTreeMap::new());
            let d = schedule(&fresh, &cls, &img, &marked, &[], &[]).expect("schedule");
            assert_ne!(d.provider_name, first.provider_name, "{what}: no new VM");
        }
    }

    /// Only the VM's own Provider is exempt: another cordoned one is still excluded for it.
    #[test]
    fn the_exemption_is_only_for_the_vms_own_provider() {
        let (providers, img, cls) = three_hosts();
        let v = vm("a", "banlieue-system", BTreeMap::new());
        let first = schedule(&v, &cls, &img, &providers, &[], &[]).expect("schedule");
        let v = placed_by(v, &first);
        let others_cordoned: Vec<Provider> = providers
            .iter()
            .cloned()
            .map(|p| {
                if p.name_any() == first.provider_name {
                    p
                } else {
                    labelled(p, LABEL_UNSCHEDULABLE, "true")
                }
            })
            .collect();
        let only_others: Vec<Provider> = others_cordoned
            .iter()
            .filter(|p| p.name_any() != first.provider_name)
            .cloned()
            .collect();
        assert_eq!(
            schedule(&v, &cls, &img, &only_others, &[], &[])
                .unwrap_err()
                .reason(),
            "ProviderUnschedulable",
            "its own Provider gone, the cordoned ones are no refuge"
        );
    }

    /// A selector that matches nothing is still `NoProviderMatched`: being
    /// dead is only reported for providers the VM could otherwise use.
    #[test]
    fn a_selector_miss_is_reported_before_liveness() {
        let (providers, img, cls) = three_hosts();
        let providers: Vec<Provider> = providers
            .into_iter()
            .map(|p| with_heartbeat(p, banlieue_api::banlieue::Heartbeat::Stale))
            .collect();
        let v = vm_with_placement(
            "a",
            "banlieue-system",
            BTreeMap::new(),
            PlacementSpec {
                provider_selector: Some(label_selector(&[("tier", "none")])),
                ..Default::default()
            },
        );
        let err = schedule(&v, &cls, &img, &providers, &[], &[]).unwrap_err();
        assert_eq!(err, ScheduleError::NoProviderMatched);
    }

    // --- Filter: per-zone image readiness (Template source, ADR-0104) ------

    /// `image_ready_on(&[provider])` with its single row rewritten to the
    /// per-zone shape a `Template`-kind source publishes: no top-level
    /// `resolvedRef`, one `zones[]` entry per `(name, ready)`, aggregate
    /// `ready` = any zone ready.
    fn template_image_with_zones(
        provider: &str,
        kind: ImageSourceKind,
        zones: &[(&str, bool)],
        aggregate_ready: bool,
    ) -> VMImage {
        let mut img = image_ready_on(&[provider]);
        img.spec.sources[0].kind = kind;
        let row = &mut img.status.as_mut().unwrap().per_provider[0];
        row.ready = aggregate_ready;
        row.resolved_ref = None;
        row.zones = zones
            .iter()
            .map(|(name, ready)| banlieue_api::banlieue::ZoneImageStatus {
                name: (*name).into(),
                ready: *ready,
                resolved_ref: ready.then(|| "ubuntu-22.04-cloudinit".to_string()),
                template_folder: ready.then(|| format!("templates/{name}")),
                reason: None,
                message: None,
            })
            .collect();
        img
    }

    fn two_zone_provider() -> Provider {
        provider(
            "vc1",
            BTreeMap::new(),
            vec![
                fd("zone-a", BTreeMap::new(), &["gold"], &["prod"], &[]),
                fd("zone-b", BTreeMap::new(), &["gold"], &["prod"], &[]),
            ],
            caps_with(
                &[("gold", "datastore", "ds-1")],
                &[("prod", "portGroup", "pg-1")],
            ),
        )
    }

    #[test]
    fn template_source_never_places_into_a_zone_that_is_not_ready() {
        let v = vm("db-01", "ns", BTreeMap::new());
        // zone-a lacks the template; zone-b has it. Run repeatedly: the
        // decision must be zone-b every time, never an arbitrary pick.
        let img = template_image_with_zones(
            "vc1",
            ImageSourceKind::Template,
            &[("zone-a", false), ("zone-b", true)],
            true,
        );
        for _ in 0..8 {
            let d = schedule(
                &v,
                &gold_prod_class(),
                &img,
                &[two_zone_provider()],
                &[],
                &[],
            )
            .expect("schedule");
            assert_eq!(d.failure_domain_name, "zone-b");
        }
    }

    #[test]
    fn template_source_skips_a_failure_domain_with_no_zone_entry() {
        let v = vm("db-01", "ns", BTreeMap::new());
        // zone-b is a failure domain of the Provider but the image's row
        // does not mention it at all: not placeable.
        let img =
            template_image_with_zones("vc1", ImageSourceKind::Template, &[("zone-a", true)], true);
        let d = schedule(
            &v,
            &gold_prod_class(),
            &img,
            &[two_zone_provider()],
            &[],
            &[],
        )
        .expect("schedule");
        assert_eq!(d.failure_domain_name, "zone-a");
    }

    #[test]
    fn template_source_with_no_ready_zone_is_not_schedulable() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let img = template_image_with_zones(
            "vc1",
            ImageSourceKind::Template,
            &[("zone-a", false), ("zone-b", false)],
            false,
        );
        let err = schedule(
            &v,
            &gold_prod_class(),
            &img,
            &[two_zone_provider()],
            &[],
            &[],
        )
        .unwrap_err();
        assert_eq!(err, ScheduleError::ImageNotReady);
    }

    #[test]
    fn template_source_row_without_zones_keeps_the_provider_level_check() {
        // libvirt / Proxmox style rows (and legacy vsphere rows) publish no
        // zones[]: provider-level readiness alone decides, as before.
        let v = vm("db-01", "ns", BTreeMap::new());
        let img = template_image_with_zones("vc1", ImageSourceKind::Template, &[], true);
        assert!(
            schedule(
                &v,
                &gold_prod_class(),
                &img,
                &[two_zone_provider()],
                &[],
                &[]
            )
            .is_ok()
        );
    }

    #[test]
    fn url_source_scheduling_is_unchanged_by_zone_gating() {
        // Url rows keep the provider-level check only: ready=true places
        // regardless of an individual zone entry. (Url aggregates as
        // "all zones ready", so this row shape is artificial — the point is
        // that the Template-only gate does not apply to Url.)
        let v = vm("db-01", "ns", BTreeMap::new());
        let img = template_image_with_zones(
            "vc1",
            ImageSourceKind::Url,
            &[("zone-a", false), ("zone-b", false)],
            true,
        );
        assert!(
            schedule(
                &v,
                &gold_prod_class(),
                &img,
                &[two_zone_provider()],
                &[],
                &[]
            )
            .is_ok()
        );
    }

    // --- Filter: capacity (ADR-0107) ---------------------------------------

    /// One provider `p` with failure domains carrying these capacities, and a
    /// 2-vCPU, 1024 MiB class named `c` that fits its storage and network.
    fn capacity_fixture(
        fds: Vec<(&str, Option<FailureDomainCapacity>)>,
        ratio: Option<u32>,
    ) -> (VirtualMachine, VMClass, VMImage, Provider) {
        let v = vm("new", "banlieue-system", BTreeMap::new());
        let cls = gold_prod_class();
        let img = image_ready_on(&["p"]);
        let mut prov = provider(
            "p",
            BTreeMap::new(),
            fds.into_iter()
                .map(|(name, cap)| {
                    let mut f = fd(name, BTreeMap::new(), &["gold"], &["prod"], &[]);
                    f.attributes.capacity = cap;
                    f
                })
                .collect(),
            caps_with(
                &[("gold", "datastore", "ds-fast-01")],
                &[("prod", "portGroup", "vmnet-prod")],
            ),
        );
        prov.spec.scheduling = ratio.map(|r| ProviderScheduling {
            cpu_overcommit_ratio: Some(r),
            ..ProviderScheduling::default()
        });
        (v, cls, img, prov)
    }

    fn cap(cpus: Option<u32>, memory: Option<u64>, overhead: Option<u64>) -> FailureDomainCapacity {
        FailureDomainCapacity {
            cpus,
            memory_mi_b: memory,
            memory_overhead_mi_b_per_vm: overhead,
            ..FailureDomainCapacity::default()
        }
    }

    /// `n` VMs of class `c` already scheduled on `p`/`fd`.
    fn placed(n: usize, fd: &str) -> Vec<VirtualMachine> {
        (0..n)
            .map(|i| {
                scheduled_vm(
                    &format!("old-{fd}-{i}"),
                    "banlieue-system",
                    BTreeMap::new(),
                    "p",
                    fd,
                )
            })
            .collect()
    }

    /// Memory is strict, and every VM, the new one included, pays the
    /// per-VM overhead: 3 placed + 1 new = 4 x (1024 + 512) = 6144 MiB.
    #[test]
    fn memory_fits_exactly_and_not_one_mib_more() {
        let existing = placed(3, "fd");
        for (memory, fits) in [(6144, true), (6143, false)] {
            let (v, cls, img, p) =
                capacity_fixture(vec![("fd", Some(cap(None, Some(memory), Some(512))))], None);
            let result = schedule(&v, &cls, &img, &[p], &existing, std::slice::from_ref(&cls));
            assert_eq!(result.is_ok(), fits, "capacity {memory} MiB: {result:?}");
        }
    }

    #[test]
    fn a_memory_shortfall_is_named_in_the_reject_reason() {
        let existing = placed(1, "fd");
        let (v, cls, img, p) =
            capacity_fixture(vec![("fd", Some(cap(None, Some(1024), None)))], None);
        let err =
            schedule(&v, &cls, &img, &[p], &existing, std::slice::from_ref(&cls)).unwrap_err();
        let ScheduleError::NoFailureDomainMatched(msg) = err else {
            panic!("expected NoFailureDomainMatched, got {err:?}");
        };
        assert!(msg.contains("memory"), "{msg}");
        assert!(
            msg.contains("2048") && msg.contains("1024"),
            "needed and available: {msg}"
        );
    }

    /// CPU fits the ratio: 2 CPUs x default 4 = 8 vCPUs.
    #[test]
    fn cpu_fits_the_default_overcommit_ratio() {
        for (already, fits) in [(3, true), (4, false)] {
            let existing = placed(already, "fd");
            let (v, cls, img, p) =
                capacity_fixture(vec![("fd", Some(cap(Some(2), None, None)))], None);
            let result = schedule(&v, &cls, &img, &[p], &existing, std::slice::from_ref(&cls));
            assert_eq!(
                result.is_ok(),
                fits,
                "{already} x 2 vCPUs placed: {result:?}"
            );
        }
    }

    #[test]
    fn the_provider_sets_the_overcommit_ratio() {
        let existing = placed(1, "fd");
        let (v, cls, img, p) =
            capacity_fixture(vec![("fd", Some(cap(Some(3), None, None)))], Some(1));
        let err =
            schedule(&v, &cls, &img, &[p], &existing, std::slice::from_ref(&cls)).unwrap_err();
        let ScheduleError::NoFailureDomainMatched(msg) = err else {
            panic!("expected NoFailureDomainMatched, got {err:?}");
        };
        assert!(msg.contains("vCPU"), "{msg}");
    }

    /// No capacity, or no figure for a resource: that resource is not
    /// checked, so backends that publish nothing keep today's behaviour.
    #[test]
    fn a_missing_capacity_or_figure_is_not_filtered() {
        let existing = placed(50, "fd");
        for capacity in [
            None,
            Some(cap(None, None, None)),
            Some(cap(None, Some(1 << 20), None)),
        ] {
            let (v, cls, img, p) = capacity_fixture(vec![("fd", capacity.clone())], Some(1));
            assert!(
                schedule(&v, &cls, &img, &[p], &existing, std::slice::from_ref(&cls)).is_ok(),
                "{capacity:?}"
            );
        }
    }

    /// Only VMs scheduled on this provider and failure domain count.
    #[test]
    fn vms_elsewhere_do_not_count() {
        let mut existing = placed(4, "other");
        existing.push(scheduled_vm(
            "far",
            "banlieue-system",
            BTreeMap::new(),
            "q",
            "fd",
        ));
        let (v, cls, img, p) =
            capacity_fixture(vec![("fd", Some(cap(Some(1), Some(1024), None)))], Some(2));
        assert!(schedule(&v, &cls, &img, &[p], &existing, std::slice::from_ref(&cls)).is_ok());
    }

    /// A placed VM whose class is gone counts at zero rather than blocking
    /// every placement on the host.
    #[test]
    fn a_vm_with_an_unknown_class_counts_at_zero() {
        let mut existing = placed(1, "fd");
        existing[0].spec.class_ref.name = "deleted".into();
        let (v, cls, img, p) =
            capacity_fixture(vec![("fd", Some(cap(None, Some(1024), None)))], None);
        assert!(schedule(&v, &cls, &img, &[p], &existing, std::slice::from_ref(&cls)).is_ok());
    }

    /// The VM being placed never counts against itself, even when it
    /// already carries a placement (a re-schedule).
    #[test]
    fn the_vm_being_placed_does_not_count_against_itself() {
        let (_, cls, img, p) =
            capacity_fixture(vec![("fd", Some(cap(None, Some(1024), None)))], None);
        let me = scheduled_vm("new", "banlieue-system", BTreeMap::new(), "p", "fd");
        assert!(
            schedule(
                &me,
                &cls,
                &img,
                &[p],
                std::slice::from_ref(&me),
                std::slice::from_ref(&cls)
            )
            .is_ok()
        );
    }

    /// A full failure domain is skipped and the VM lands on one that fits.
    #[test]
    fn a_full_failure_domain_is_skipped_for_one_that_fits() {
        let existing = placed(1, "full");
        let (v, cls, img, p) = capacity_fixture(
            vec![
                ("full", Some(cap(None, Some(1024), None))),
                ("roomy", Some(cap(None, Some(8192), None))),
            ],
            None,
        );
        let d = schedule(&v, &cls, &img, &[p], &existing, std::slice::from_ref(&cls))
            .expect("fits roomy");
        assert_eq!(d.failure_domain_name, "roomy");
    }

    /// The pure check: what is short, by how much.
    #[test]
    fn capacity_shortfall_reports_each_resource() {
        let c = cap(Some(1), Some(2048), Some(0));
        let used = Usage {
            cpus: 4,
            memory_mi_b: 1024,
        };
        assert_eq!(
            capacity_shortfall(2, 512, used, &c, 4),
            Some("vCPUs 6 > 1 CPUs x 4".to_string())
        );
        assert!(
            capacity_shortfall(2, 2048, used, &c, 8)
                .unwrap()
                .starts_with("memory")
        );
        assert_eq!(capacity_shortfall(2, 512, Usage::default(), &c, 4), None);
    }

    // --- Filter: measured capacity (ADR-0128) -------------------------------
    //
    // The fixture class is 2 vCPUs, 1024 MiB and one 10 GiB disk "os" on
    // storage class "gold".

    /// A capacity with only measured figures: free memory, and the "gold"
    /// store's size and free space.
    fn measured(
        available: Option<u64>,
        total_gi_b: Option<u64>,
        free_gi_b: Option<u64>,
        shared: bool,
    ) -> FailureDomainCapacity {
        FailureDomainCapacity {
            memory_overhead_mi_b_per_vm: Some(512),
            memory_available_mi_b: available,
            storage: vec![StorageCapacity {
                storage_class: "gold".into(),
                total_gi_b,
                free_gi_b,
                shared,
            }],
            ..FailureDomainCapacity::default()
        }
    }

    /// `vm` as its infrastructure reports it: provisioned.
    fn provisioned(mut vm: VirtualMachine) -> VirtualMachine {
        if let Some(s) = vm.status.as_mut() {
            s.initialization = InitializationStatus {
                provisioned: Some(true),
            };
        }
        vm
    }

    fn with_reserve(mut p: Provider, percent: u32) -> Provider {
        p.spec.scheduling = Some(ProviderScheduling {
            storage_reserve_percent: Some(percent),
            ..ProviderScheduling::default()
        });
        p
    }

    fn reject_message(result: Result<Decision, ScheduleError>) -> String {
        match result {
            Err(ScheduleError::NoFailureDomainMatched(msg)) => msg,
            other => panic!("expected NoFailureDomainMatched, got {other:?}"),
        }
    }

    /// Measured free memory must hold the VM plus its overhead: 1024 + 512.
    #[test]
    fn measured_memory_fits_exactly_and_not_one_mib_more() {
        for (available, fits) in [(1536, true), (1535, false)] {
            let (v, cls, img, p) = capacity_fixture(
                vec![("fd", Some(measured(Some(available), None, None, false)))],
                None,
            );
            let result = schedule(&v, &cls, &img, &[p], &[], std::slice::from_ref(&cls));
            assert_eq!(
                result.is_ok(),
                fits,
                "{available} MiB available: {result:?}"
            );
        }
    }

    #[test]
    fn a_measured_memory_shortfall_is_named() {
        let (v, cls, img, p) = capacity_fixture(
            vec![("fd", Some(measured(Some(1024), None, None, false)))],
            None,
        );
        let msg = reject_message(schedule(
            &v,
            &cls,
            &img,
            &[p],
            &[],
            std::slice::from_ref(&cls),
        ));
        assert!(msg.contains("memory available"), "{msg}");
        assert!(msg.contains("1536") && msg.contains("1024"), "{msg}");
    }

    /// An in-flight VM (scheduled, infrastructure not provisioned) is not in
    /// the measurement yet, so it is subtracted; a provisioned one already
    /// is, so it is not subtracted twice.
    #[test]
    fn in_flight_vms_are_subtracted_and_provisioned_ones_are_not() {
        let capacity = measured(Some(3072), None, None, false);
        let in_flight = placed(1, "fd");
        let (v, cls, img, p) = capacity_fixture(vec![("fd", Some(capacity.clone()))], None);
        assert!(
            schedule(
                &v,
                &cls,
                &img,
                std::slice::from_ref(&p),
                &in_flight,
                std::slice::from_ref(&cls)
            )
            .is_ok(),
            "3072 - 1536 in flight = 1536 fits"
        );
        let two_in_flight = placed(2, "fd");
        assert!(
            schedule(
                &v,
                &cls,
                &img,
                std::slice::from_ref(&p),
                &two_in_flight,
                std::slice::from_ref(&cls)
            )
            .is_err(),
            "3072 - 2 x 1536 = 0"
        );
        let done: Vec<_> = placed(2, "fd").into_iter().map(provisioned).collect();
        assert!(
            schedule(&v, &cls, &img, &[p], &done, std::slice::from_ref(&cls)).is_ok(),
            "provisioned VMs are already in the measurement"
        );
    }

    /// Free disk, less the reserve (10% of total by default), must hold the
    /// VM's disks: total 100, reserve 10, so 20 free leaves 10, exactly one
    /// 10 GiB disk.
    #[test]
    fn measured_storage_fits_after_the_default_reserve() {
        for (free, fits) in [(20, true), (19, false)] {
            let (v, cls, img, p) = capacity_fixture(
                vec![("fd", Some(measured(None, Some(100), Some(free), false)))],
                None,
            );
            let result = schedule(&v, &cls, &img, &[p], &[], std::slice::from_ref(&cls));
            assert_eq!(result.is_ok(), fits, "{free} GiB free: {result:?}");
        }
    }

    #[test]
    fn a_storage_shortfall_names_the_class() {
        let (v, cls, img, p) = capacity_fixture(
            vec![("fd", Some(measured(None, Some(100), Some(15), false)))],
            None,
        );
        let msg = reject_message(schedule(
            &v,
            &cls,
            &img,
            &[p],
            &[],
            std::slice::from_ref(&cls),
        ));
        assert!(msg.contains("storage class 'gold'"), "{msg}");
    }

    #[test]
    fn the_provider_sets_the_storage_reserve() {
        let (v, cls, img, p) = capacity_fixture(
            vec![("fd", Some(measured(None, Some(100), Some(10), false)))],
            None,
        );
        assert!(
            schedule(
                &v,
                &cls,
                &img,
                &[with_reserve(p.clone(), 0)],
                &[],
                std::slice::from_ref(&cls)
            )
            .is_ok(),
            "no reserve: 10 free holds 10"
        );
        assert!(
            schedule(&v, &cls, &img, &[p], &[], std::slice::from_ref(&cls)).is_err(),
            "default reserve: 10 - 10 = 0"
        );
    }

    /// Without a total the reserve cannot be computed and is not applied.
    #[test]
    fn no_total_means_no_reserve() {
        let (v, cls, img, p) = capacity_fixture(
            vec![("fd", Some(measured(None, None, Some(10), false)))],
            None,
        );
        assert!(schedule(&v, &cls, &img, &[p], &[], std::slice::from_ref(&cls)).is_ok());
    }

    /// A per-VM disk override counts at its overridden size.
    #[test]
    fn a_disk_override_counts_at_its_size() {
        let (mut v, cls, img, p) = capacity_fixture(
            vec![("fd", Some(measured(None, None, Some(15), false)))],
            None,
        );
        v.spec.hardware_override = Some(HardwareOverride {
            disk_overrides: vec![DiskOverride {
                name: "os".into(),
                size_gi_b: 20,
            }],
            ..HardwareOverride::default()
        });
        let msg = reject_message(schedule(
            &v,
            &cls,
            &img,
            &[p],
            &[],
            std::slice::from_ref(&cls),
        ));
        assert!(msg.contains("20"), "{msg}");
    }

    /// `vm` with `hardwareOverride` CPUs and memory set.
    fn sized(
        mut vm: VirtualMachine,
        cpus: Option<u32>,
        memory_mi_b: Option<u32>,
    ) -> VirtualMachine {
        vm.spec.hardware_override = Some(HardwareOverride {
            cpus,
            memory_mi_b,
            ..HardwareOverride::default()
        });
        vm
    }

    /// The new VM is sized by its overrides, not its class (2 vCPUs,
    /// 1024 MiB), in the reservation check: larger refuses, smaller fits.
    #[test]
    fn a_new_vms_cpu_and_memory_overrides_count_at_their_size() {
        let (v, cls, img, p) =
            capacity_fixture(vec![("fd", Some(cap(None, Some(3000), None)))], None);
        let msg = reject_message(schedule(
            &sized(v.clone(), None, Some(4096)),
            &cls,
            &img,
            std::slice::from_ref(&p),
            &[],
            std::slice::from_ref(&cls),
        ));
        assert!(msg.contains("4096") && msg.contains("3000"), "{msg}");

        let (v, cls, img, p) =
            capacity_fixture(vec![("fd", Some(cap(None, Some(600), None)))], None);
        assert!(
            schedule(
                &sized(v, None, Some(512)),
                &cls,
                &img,
                &[p],
                &[],
                std::slice::from_ref(&cls)
            )
            .is_ok(),
            "a 512 MiB override fits 600 MiB although the class's 1024 does not"
        );

        let (v, cls, img, p) =
            capacity_fixture(vec![("fd", Some(cap(Some(2), None, None)))], Some(1));
        let msg = reject_message(schedule(
            &sized(v, Some(3), None),
            &cls,
            &img,
            &[p],
            &[],
            std::slice::from_ref(&cls),
        ));
        assert!(msg.contains("vCPUs 3 > 2 CPUs x 1"), "{msg}");
    }

    /// A placed VM counts at its overridden size against the reservation:
    /// 1024 (new) + 4096 (placed, overridden) > 5000, where the class size
    /// (1024 + 1024) would fit.
    #[test]
    fn a_placed_vms_overrides_count_against_the_reservation() {
        let (v, cls, img, p) =
            capacity_fixture(vec![("fd", Some(cap(Some(2), Some(5000), None)))], None);
        let big: Vec<_> = placed(1, "fd")
            .into_iter()
            .map(|vm| sized(vm, Some(8), Some(4096)))
            .collect();
        let msg = reject_message(schedule(
            &v,
            &cls,
            &img,
            std::slice::from_ref(&p),
            &big,
            std::slice::from_ref(&cls),
        ));
        assert!(msg.contains("memory 5120 MiB > 5000 MiB"), "{msg}");
        assert!(
            schedule(
                &v,
                &cls,
                &img,
                &[p],
                &placed(1, "fd"),
                std::slice::from_ref(&cls)
            )
            .is_ok(),
            "at class size the same placement fits"
        );
    }

    /// An in-flight VM holds its overridden memory against the measured
    /// figure: 4000 - (3500 + 512) leaves nothing for 1024 + 512.
    #[test]
    fn an_in_flight_vms_memory_override_counts_against_the_measurement() {
        let (v, cls, img, p) = capacity_fixture(
            vec![("fd", Some(measured(Some(4000), None, None, false)))],
            None,
        );
        let big: Vec<_> = placed(1, "fd")
            .into_iter()
            .map(|vm| sized(vm, None, Some(3500)))
            .collect();
        let msg = reject_message(schedule(
            &v,
            &cls,
            &img,
            std::slice::from_ref(&p),
            &big,
            std::slice::from_ref(&cls),
        ));
        assert!(msg.contains("memory available 0 MiB < 1536 MiB"), "{msg}");
        assert!(
            schedule(
                &v,
                &cls,
                &img,
                &[p],
                &placed(1, "fd"),
                std::slice::from_ref(&cls)
            )
            .is_ok(),
            "at class size 4000 - 1536 leaves room"
        );
    }

    /// The new VM's memory override is what the measured check needs too.
    #[test]
    fn a_new_vms_memory_override_counts_against_the_measurement() {
        let (v, cls, img, p) = capacity_fixture(
            vec![("fd", Some(measured(Some(2048), None, None, false)))],
            None,
        );
        let msg = reject_message(schedule(
            &sized(v, None, Some(2048)),
            &cls,
            &img,
            &[p],
            &[],
            std::slice::from_ref(&cls),
        ));
        assert!(
            msg.contains("memory available 2048 MiB < 2560 MiB"),
            "{msg}"
        );
    }

    /// An in-flight disk on another failure domain draws on a shared store,
    /// and only on a shared one.
    #[test]
    fn in_flight_disks_elsewhere_count_only_on_shared_storage() {
        let elsewhere = placed(1, "other");
        for (shared, fits) in [(false, true), (true, false)] {
            let capacity = measured(None, None, Some(15), shared);
            let (v, cls, img, p) = capacity_fixture(
                vec![("fd", Some(capacity.clone())), ("other", Some(capacity))],
                None,
            );
            let mut sel = BTreeMap::new();
            sel.insert("name".to_string(), "fd".to_string());
            let mut v = v;
            v.spec.placement.failure_domain_selector = Some(LabelSelector {
                match_labels: sel,
                ..LabelSelector::default()
            });
            let mut p = p;
            for f in &mut p.status.as_mut().unwrap().failure_domains {
                f.labels.insert("name".into(), f.name.clone());
            }
            let result = schedule(&v, &cls, &img, &[p], &elsewhere, std::slice::from_ref(&cls));
            assert_eq!(result.is_ok(), fits, "shared={shared}: {result:?}");
        }
    }

    /// A placed VM is already inside the measurement: a full host never
    /// moves or flags it (ADR-0128 decision 3).
    #[test]
    fn measured_figures_never_move_a_placed_vm() {
        let (_, cls, img, p) = capacity_fixture(
            vec![("fd", Some(measured(Some(0), Some(100), Some(0), false)))],
            None,
        );
        let me = provisioned(scheduled_vm(
            "new",
            "banlieue-system",
            BTreeMap::new(),
            "p",
            "fd",
        ));
        let d = schedule(
            &me,
            &cls,
            &img,
            &[p],
            std::slice::from_ref(&me),
            std::slice::from_ref(&cls),
        )
        .expect("a placed VM keeps its placement");
        assert_eq!(d.failure_domain_name, "fd");
    }

    /// The pure check, in isolation.
    #[test]
    fn measured_shortfall_reports_memory_then_storage() {
        let c = measured(Some(1000), Some(100), Some(50), false);
        let none = InFlight::default();
        let disks = BTreeMap::from([("gold".to_string(), 20_u64)]);
        assert_eq!(measured_shortfall(512, &disks, &none, &none, &c, 0), None);
        assert!(
            measured_shortfall(2048, &disks, &none, &none, &c, 0)
                .unwrap()
                .starts_with("memory available")
        );
        let big = BTreeMap::from([("gold".to_string(), 51_u64)]);
        assert!(
            measured_shortfall(512, &big, &none, &none, &c, 0)
                .unwrap()
                .contains("storage class 'gold'")
        );
        let unknown = BTreeMap::from([("silver".to_string(), 1_000_u64)]);
        assert_eq!(
            measured_shortfall(512, &unknown, &none, &none, &c, 0),
            None,
            "a class with no measured store is not checked"
        );
    }

    // --- A placed VM keeps a placement that still fits (ADR-0125) -----------

    /// `name`, a member of pool `a`, recorded as placed on `host`.
    fn placed_self(name: &str, host: &str) -> VirtualMachine {
        placed_member(name, "a", host)
    }

    /// A new, empty host must not pull a VM off a busier one: under the default
    /// `migrationPolicy` that move is a recreate, and a local disk is lost.
    #[test]
    fn a_new_empty_host_does_not_move_a_placed_vm() {
        let me = placed_self("self", "h1");
        let existing = vec![
            me.clone(),
            placed_member("m1", "a", "h1"),
            placed_member("m2", "a", "h2"),
        ];
        assert_eq!(
            host_of(&me, &existing),
            "h1",
            "h3 is emptier, and no reason to move"
        );
        // A new member still fills the new host.
        assert_eq!(host_of(&member("new", "a"), &existing), "h3");
    }

    /// A neighbour deleted from another host leaves a gap; no placed VM moves into it.
    #[test]
    fn a_deleted_neighbour_does_not_move_a_placed_vm() {
        let me = placed_self("self", "h1");
        let existing = vec![
            me.clone(),
            placed_member("m1", "a", "h1"),
            placed_member("m2", "a", "h1"),
            placed_member("m3", "a", "h2"),
            placed_member("m4", "a", "h2"),
            placed_member("m5", "a", "h3"),
        ];
        assert_eq!(host_of(&me, &existing), "h1");
    }

    /// Image readiness decides where a new disk can be made; a placed VM already has its disk.
    #[test]
    fn an_image_not_ready_on_its_host_does_not_move_a_placed_vm() {
        let (providers, _, cls) = three_hosts();
        let img = image_ready_on(&["h2", "h3"]);
        let me = placed_self("self", "h1");
        let d = schedule(&me, &cls, &img, &providers, std::slice::from_ref(&me), &[])
            .expect("schedule");
        assert_eq!(d.provider_name, "h1");
        let fresh =
            schedule(&member("new", "a"), &cls, &img, &providers, &[], &[]).expect("schedule");
        assert_ne!(fresh.provider_name, "h1", "a new VM still needs the image");
    }

    /// The same for a `Template` source's per-zone readiness (ADR-0104).
    #[test]
    fn a_zone_whose_template_is_not_ready_keeps_its_placed_vm() {
        let img = template_image_with_zones(
            "vc1",
            ImageSourceKind::Template,
            &[("zone-a", false), ("zone-b", true)],
            true,
        );
        let me = scheduled_vm("db-01", "ns", BTreeMap::new(), "vc1", "zone-a");
        let d = schedule(
            &me,
            &gold_prod_class(),
            &img,
            &[two_zone_provider()],
            std::slice::from_ref(&me),
            &[],
        )
        .expect("schedule");
        assert_eq!(d.failure_domain_name, "zone-a");
    }

    /// One provider, two failure domains, each labelled with its own name.
    fn two_domain_provider() -> Provider {
        provider(
            "vc1",
            BTreeMap::new(),
            ["fd-a", "fd-b"]
                .into_iter()
                .map(|n| fd(n, lbls([("failure_domain", n)]), &["gold"], &["prod"], &[]))
                .collect(),
            caps_with(
                &[("gold", "datastore", "ds-1")],
                &[("prod", "portGroup", "pg-1")],
            ),
        )
    }

    /// A required anti-affinity rule that matches the VM's own labels is about its siblings:
    /// the VM never blocks its own domain.
    #[test]
    fn required_anti_affinity_never_counts_the_vm_against_itself() {
        let labels = lbls([("app", "db-prod")]);
        let placement = PlacementSpec {
            anti_affinity: vec![AntiAffinityRule {
                topology_key: "failure_domain".into(),
                label_selector: label_selector(&[("app", "db-prod")]),
                mode: AffinityMode::Required,
            }],
            ..Default::default()
        };
        let mut me = scheduled_vm("db-01", "ns", labels.clone(), "vc1", "fd-a");
        me.spec.placement = placement;
        let img = image_ready_on(&["vc1"]);
        let p = two_domain_provider();
        let alone = std::slice::from_ref(&me);
        let d = schedule(
            &me,
            &gold_prod_class(),
            &img,
            std::slice::from_ref(&p),
            alone,
            &[],
        )
        .expect("schedule");
        assert_eq!(d.failure_domain_name, "fd-a", "it does not repel itself");

        // A sibling on the same domain breaks the rule: the placement no longer fits.
        let sibling = scheduled_vm("db-02", "ns", labels, "vc1", "fd-a");
        let d = schedule(
            &me,
            &gold_prod_class(),
            &img,
            &[p],
            &[me.clone(), sibling],
            &[],
        )
        .expect("schedule");
        assert_eq!(d.failure_domain_name, "fd-b");
    }

    /// A selector the placement no longer meets is real drift: the VM is placed again.
    #[test]
    fn a_selector_change_moves_a_placed_vm() {
        let (providers, img, cls) = three_hosts();
        let providers: Vec<Provider> = providers
            .into_iter()
            .map(|p| {
                let n = p.name_any();
                labelled(p, "host", &n)
            })
            .collect();
        let mut me = placed_self("self", "h1");
        me.spec.placement.provider_selector = Some(label_selector(&[("host", "h2")]));
        let d = schedule(&me, &cls, &img, &providers, std::slice::from_ref(&me), &[])
            .expect("schedule");
        assert_eq!(d.provider_name, "h2");
    }

    /// A class the placement no longer offers is real drift too.
    #[test]
    fn a_class_its_domain_does_not_offer_moves_a_placed_vm() {
        let (mut providers, img, cls) = three_hosts();
        providers[0].status.as_mut().unwrap().failure_domains[0]
            .attributes
            .available_storage_classes = vec!["silver".into()];
        let me = placed_self("self", "h1");
        let d = schedule(&me, &cls, &img, &providers, std::slice::from_ref(&me), &[])
            .expect("schedule");
        assert_ne!(d.provider_name, "h1");
    }

    /// A placement on a Provider that is gone is placed afresh, by the spread.
    #[test]
    fn a_placement_on_a_vanished_provider_is_placed_again() {
        let me = placed_self("self", "gone");
        let existing = vec![
            me.clone(),
            placed_member("m1", "a", "h1"),
            placed_member("m2", "a", "h2"),
        ];
        assert_eq!(host_of(&me, &existing), "h3");
    }

    // --- Filter: instance sizes (ADR-0160 Decision 1) -------------------------

    /// An `azure` Provider with one failure domain per zone it is given, each
    /// offering `gold` and `prod`, and `sizes` as its `instanceSizes`.
    fn azure_provider(
        name: &str,
        zones: &[&str],
        sizes: Vec<banlieue_api::banlieue::InstanceSizeMapping>,
    ) -> Provider {
        let fds = zones
            .iter()
            .map(|z| {
                let mut f = fd(
                    &format!("{name}-zone-{z}"),
                    lbls([("zone", z)]),
                    &["gold"],
                    &["prod"],
                    &[],
                );
                f.attributes.raw = lbls([("zone", z)]);
                f
            })
            .collect();
        let mut caps = caps_with(
            &[("gold", "sku", "Premium_LRS")],
            &[("prod", "subnetId", "/subscriptions/s/subnets/a")],
        );
        caps.instance_sizes = sizes;
        let mut p = provider(name, BTreeMap::new(), fds, caps);
        p.spec.provider_class_ref.name = "azure".into();
        p
    }

    // --- Filter: cloud quota (ADR-0161 Decision 1) ---------------------------

    /// `azure_provider` with `headroom` vCPUs of quota published in every
    /// zone, as the provider does (the regional figure, repeated).
    fn azure_with_headroom(zones: &[&str], headroom: u32) -> Provider {
        let mut p = azure_provider("az1", zones, vec![size_of("c", "Standard_D2s_v5")]);
        let fds = &mut p.status.as_mut().expect("status").failure_domains;
        for f in fds.iter_mut() {
            f.attributes.capacity = Some(cap(Some(headroom), None, None));
        }
        p
    }

    fn on_azure(name: &str, zone: &str, provisioned: bool) -> VirtualMachine {
        let mut v = scheduled_vm(
            name,
            "ns",
            BTreeMap::new(),
            "az1",
            &format!("az1-zone-{zone}"),
        );
        if let Some(status) = v.status.as_mut() {
            status.initialization.provisioned = Some(provisioned);
        }
        v
    }

    /// Quota is never overcommitted: 1 vCPU of headroom refuses a 2-vCPU
    /// class, where a host's 1 CPU at the default ratio of 4 would take it.
    #[test]
    fn quota_headroom_is_not_overcommitted() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let cls = gold_prod_class();
        let img = image_ready_on(&["az1"]);
        let err = schedule(
            &v,
            &cls,
            &img,
            &[azure_with_headroom(&["1"], 1)],
            &[],
            std::slice::from_ref(&cls),
        )
        .unwrap_err();
        assert!(err.to_string().contains("quota headroom 1"), "{err}");

        let ok = schedule(
            &v,
            &cls,
            &img,
            &[azure_with_headroom(&["1"], 2)],
            &[],
            std::slice::from_ref(&cls),
        );
        assert!(ok.is_ok(), "{ok:?}");
    }

    /// Running VMs are already inside the headroom the cloud reported, so
    /// they are not subtracted a second time.
    #[test]
    fn provisioned_vms_are_not_subtracted_from_quota_headroom() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let cls = gold_prod_class();
        let img = image_ready_on(&["az1"]);
        let existing: Vec<_> = (0..3)
            .map(|i| on_azure(&format!("old-{i}"), "1", true))
            .collect();
        let d = schedule(
            &v,
            &cls,
            &img,
            &[azure_with_headroom(&["1"], 2)],
            &existing,
            std::slice::from_ref(&cls),
        );
        assert!(d.is_ok(), "{d:?}");
    }

    /// Quota is regional: VMs placed but not yet provisioned count against
    /// it whichever zone they went to, so two zones repeating the same
    /// figure cannot together take twice the quota.
    #[test]
    fn in_flight_vms_in_every_zone_count_against_regional_quota() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let cls = gold_prod_class();
        let img = image_ready_on(&["az1"]);
        let existing = vec![on_azure("old-a", "1", false), on_azure("old-b", "2", false)];

        let err = schedule(
            &v,
            &cls,
            &img,
            &[azure_with_headroom(&["1", "2"], 4)],
            &existing,
            std::slice::from_ref(&cls),
        )
        .unwrap_err();
        assert!(err.to_string().contains("in flight 4"), "{err}");

        let d = schedule(
            &v,
            &cls,
            &img,
            &[azure_with_headroom(&["1", "2"], 6)],
            &existing,
            std::slice::from_ref(&cls),
        );
        assert!(d.is_ok(), "{d:?}");
    }

    #[test]
    fn quota_shortfall_is_none_without_published_headroom() {
        assert_eq!(
            quota_shortfall(8, &InFlight::default(), &cap(None, None, None)),
            None
        );
    }

    fn size_of(vm_class: &str, size: &str) -> banlieue_api::banlieue::InstanceSizeMapping {
        banlieue_api::banlieue::InstanceSizeMapping {
            vm_class: vm_class.into(),
            size: size.into(),
            per_zone: vec![],
        }
    }

    #[test]
    fn azure_provider_without_a_size_for_the_class_is_not_a_candidate() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let cls = gold_prod_class();
        let img = image_ready_on(&["az1"]);
        let p = azure_provider(
            "az1",
            &["1", "2"],
            vec![size_of("other", "Standard_D2s_v5")],
        );

        let err = schedule(&v, &cls, &img, &[p], &[], &[]).unwrap_err();
        assert_eq!(err, ScheduleError::InstanceSizeUnmapped("c".into()));
        assert_eq!(err.reason(), reasons::INSTANCE_SIZE_UNMAPPED);
        assert!(err.to_string().contains("instanceSizes"), "{err}");
    }

    #[test]
    fn azure_provider_with_no_instance_sizes_at_all_takes_nothing() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let img = image_ready_on(&["az1"]);
        let p = azure_provider("az1", &["1"], vec![]);

        let err = schedule(&v, &gold_prod_class(), &img, &[p], &[], &[]).unwrap_err();
        assert_eq!(err, ScheduleError::InstanceSizeUnmapped("c".into()));
    }

    #[test]
    fn azure_provider_with_a_size_for_the_class_is_accepted() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let img = image_ready_on(&["az1"]);
        let p = azure_provider("az1", &["1"], vec![size_of("c", "Standard_D2s_v5")]);

        let d = schedule(&v, &gold_prod_class(), &img, &[p], &[], &[]).expect("scheduled");
        assert_eq!(d.provider_name, "az1");
        assert_eq!(d.provider_class, "azure");
        assert_eq!(d.failure_domain_name, "az1-zone-1");
    }

    /// The rule is generic: any Provider that declares `instanceSizes` maps
    /// classes explicitly, so EC2 (or anything else) reuses it.
    #[test]
    fn any_provider_declaring_instance_sizes_rejects_an_unmapped_class() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let img = image_ready_on(&["vc1"]);
        let mut p = gold_prod_provider("vc1");
        p.spec.capabilities.instance_sizes = vec![size_of("other", "m7i.large")];

        let err = schedule(&v, &gold_prod_class(), &img, &[p], &[], &[]).unwrap_err();
        assert_eq!(err, ScheduleError::InstanceSizeUnmapped("c".into()));
    }

    #[test]
    fn an_unmapped_azure_provider_does_not_block_another_candidate() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let img = image_ready_on(&["az1", "vc1"]);
        let az = azure_provider("az1", &["1"], vec![]);
        let vc = gold_prod_provider("vc1");

        let d = schedule(&v, &gold_prod_class(), &img, &[az, vc], &[], &[]).expect("scheduled");
        assert_eq!(d.provider_name, "vc1");
    }

    /// When other candidates failed for other reasons, the compound message
    /// still names the unmapped class among them.
    #[test]
    fn mixed_rejections_report_the_unmapped_class_in_the_compound_message() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let img = image_ready_on(&["az1", "vc1"]);
        let az = azure_provider("az1", &["1"], vec![]);
        let mut vc = gold_prod_provider("vc1");
        vc.status.as_mut().unwrap().failure_domains[0]
            .attributes
            .available_storage_classes
            .clear();

        let err = schedule(&v, &gold_prod_class(), &img, &[az, vc], &[], &[]).unwrap_err();
        let ScheduleError::NoFailureDomainMatched(msg) = &err else {
            panic!("expected NoFailureDomainMatched, got {err:?}");
        };
        assert!(msg.contains("az1/az1-zone-1"), "{msg}");
        assert!(msg.contains("instanceSizes"), "{msg}");
        assert!(msg.contains("storage class 'gold'"), "{msg}");
    }

    /// A placed VM keeps running at the size it was created with: removing
    /// the mapping stops new placements, it does not move the VM (ADR-0125).
    #[test]
    fn a_placed_vm_keeps_its_azure_placement_when_its_size_mapping_goes() {
        let mut v = vm("db-01", "ns", BTreeMap::new());
        v.status = Some(VirtualMachineStatus {
            scheduled: Some(ScheduledPlacement {
                provider_name: "az1".into(),
                provider_class: "azure".into(),
                failure_domain: "az1-zone-1".into(),
                resolved_storage: vec![],
                resolved_networks: vec![],
                scheduled_at: None,
            }),
            ..Default::default()
        });
        let img = image_ready_on(&["az1"]);
        let p = azure_provider("az1", &["1"], vec![]);

        let d = schedule(&v, &gold_prod_class(), &img, &[p], &[], &[]).expect("kept");
        assert_eq!(d.failure_domain_name, "az1-zone-1");
    }

    /// The row the Azure provider writes for a hand-published `Template`
    /// source: ready, with no `zones[]` (a gallery image version is regional),
    /// is enough for every zone.
    #[test]
    fn an_azure_template_row_without_zones_is_ready_in_every_zone() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let mut img = image_ready_on(&["az1"]);
        img.spec.sources = vec![ImageSource {
            provider_class: "azure".into(),
            kind: ImageSourceKind::Template,
            reference: "/subscriptions/s/resourceGroups/rg/providers/Microsoft.Compute/galleries/g/images/i/versions/1.0.0".into(),
            import_from: None,
            checksum: None,
            microvm: None,
        }];
        let p = azure_provider("az1", &["1", "2"], vec![size_of("c", "Standard_D2s_v5")]);

        let d = schedule(&v, &gold_prod_class(), &img, &[p], &[], &[]).expect("scheduled");
        assert_eq!(d.provider_name, "az1");
    }

    // --- Filter: azure usable sizes per zone (ADR-0178 Decision 3) -----------

    /// `azure_provider` with `vmClasses` published per zone as given.
    fn azure_with_vm_classes(published: &[(&str, &str)]) -> Provider {
        let zones: Vec<&str> = published.iter().map(|(z, _)| *z).collect();
        let mut p = azure_provider("az1", &zones, vec![size_of("c", "Standard_D2s_v5")]);
        let fds = &mut p.status.as_mut().expect("status").failure_domains;
        for (f, (_, classes)) in fds.iter_mut().zip(published) {
            f.attributes
                .raw
                .insert("vmClasses".into(), (*classes).into());
        }
        p
    }

    #[test]
    fn azure_zone_whose_vm_classes_omit_the_class_is_skipped() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let img = image_ready_on(&["az1"]);
        let p = azure_with_vm_classes(&[("1", "other"), ("2", "other, c")]);
        let d = schedule(&v, &gold_prod_class(), &img, &[p], &[], &[]).expect("scheduled");
        assert_eq!(d.failure_domain_name, "az1-zone-2");
    }

    #[test]
    fn azure_with_the_class_usable_in_no_zone_says_so() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let img = image_ready_on(&["az1"]);
        let p = azure_with_vm_classes(&[("1", "other"), ("2", "")]);
        let err = schedule(&v, &gold_prod_class(), &img, &[p], &[], &[]).unwrap_err();
        assert_eq!(err, ScheduleError::InstanceSizeNotUsable("c".into()));
        assert_eq!(err.reason(), reasons::INSTANCE_SIZE_NOT_USABLE);
        assert!(err.to_string().contains("vmClasses"), "{err}");
    }

    /// An unpublished list is unknown and filters nothing, as on ec2.
    #[test]
    fn azure_without_published_vm_classes_filters_nothing() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let img = image_ready_on(&["az1"]);
        let p = azure_provider("az1", &["1"], vec![size_of("c", "Standard_D2s_v5")]);
        assert!(schedule(&v, &gold_prod_class(), &img, &[p], &[], &[]).is_ok());
    }

    /// A placed VM keeps its zone when its size stops being usable there
    /// (ADR-0125), as with an unmapped size.
    #[test]
    fn a_placed_vm_keeps_its_azure_zone_when_the_size_stops_being_usable() {
        let mut v = vm("db-01", "ns", BTreeMap::new());
        v.status = Some(VirtualMachineStatus {
            scheduled: Some(ScheduledPlacement {
                provider_name: "az1".into(),
                provider_class: "azure".into(),
                failure_domain: "az1-zone-1".into(),
                resolved_storage: vec![],
                resolved_networks: vec![],
                scheduled_at: None,
            }),
            ..Default::default()
        });
        let img = image_ready_on(&["az1"]);
        let p = azure_with_vm_classes(&[("1", "other"), ("2", "c")]);
        let d = schedule(&v, &gold_prod_class(), &img, &[p], &[], &[]).expect("kept");
        assert_eq!(d.failure_domain_name, "az1-zone-1");
    }

    /// A mix of reasons keeps the compound message, which names this one.
    #[test]
    fn mixed_unusable_and_other_rejections_keep_the_compound_message() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let img = image_ready_on(&["az1"]);
        let mut p = azure_with_vm_classes(&[("1", "other"), ("2", "c")]);
        p.status.as_mut().unwrap().failure_domains[1]
            .attributes
            .available_storage_classes
            .clear();
        let err = schedule(&v, &gold_prod_class(), &img, &[p], &[], &[]).unwrap_err();
        let ScheduleError::NoFailureDomainMatched(msg) = &err else {
            panic!("expected NoFailureDomainMatched, got {err:?}");
        };
        assert!(msg.contains("not usable"), "{msg}");
        assert!(msg.contains("storage class 'gold'"), "{msg}");
    }

    // --- Filter: ec2 (roadmap 24 phase E; ADR-0167, ADR-0174) ----------------

    /// An `ec2` Provider with one failure domain per zone, published the way
    /// the EC2 provider does: `raw.zone`, and `vmClasses`, `tpmVmClasses`,
    /// `amd64VmClasses` and `arm64VmClasses` as given (each `Some` sets the
    /// key, `None` leaves it out).
    fn ec2_provider(
        name: &str,
        zones: &[&str],
        sizes: Vec<banlieue_api::banlieue::InstanceSizeMapping>,
        raw: &[(&str, Option<&str>)],
    ) -> Provider {
        let fds = zones
            .iter()
            .map(|z| {
                let mut f = fd(
                    &format!("{name}-{z}"),
                    lbls([("zone", z)]),
                    &["gold"],
                    &["prod"],
                    &[],
                );
                f.attributes.raw = lbls([("zone", z)]);
                for (key, value) in raw {
                    if let Some(value) = value {
                        f.attributes.raw.insert((*key).into(), (*value).into());
                    }
                }
                f
            })
            .collect();
        let mut caps = caps_with(
            &[("gold", "volumeType", "gp3")],
            &[("prod", "subnetId", "subnet-0123456789abcdef0")],
        );
        caps.instance_sizes = sizes;
        let mut p = provider(name, BTreeMap::new(), fds, caps);
        p.spec.provider_class_ref.name = "ec2".into();
        p
    }

    /// What the EC2 provider publishes for class `c` on an amd64 type that is
    /// offered and NitroTPM-capable.
    const EC2_RAW_ALL: [(&str, Option<&str>); 4] = [
        ("vmClasses", Some("c")),
        ("tpmVmClasses", Some("c")),
        ("amd64VmClasses", Some("c")),
        ("arm64VmClasses", Some("")),
    ];

    fn ec2_default(zones: &[&str]) -> Provider {
        ec2_provider("aws1", zones, vec![size_of("c", "m7i.large")], &EC2_RAW_ALL)
    }

    fn tpm_class() -> VMClass {
        let mut cls = gold_prod_class();
        cls.spec.tpm_enabled = true;
        cls
    }

    #[test]
    fn ec2_provider_with_a_published_class_is_accepted() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let img = image_ready_on(&["aws1"]);
        let d = schedule(
            &v,
            &gold_prod_class(),
            &img,
            &[ec2_default(&["ca-central-1a"])],
            &[],
            &[],
        )
        .expect("scheduled");
        assert_eq!(d.provider_class, "ec2");
        assert_eq!(d.failure_domain_name, "aws1-ca-central-1a");
        assert_eq!(
            d.failure_domain_raw.get("zone").map(String::as_str),
            Some("ca-central-1a")
        );
    }

    #[test]
    fn ec2_is_a_cloud_class_so_no_instance_sizes_means_nothing_runs() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let img = image_ready_on(&["aws1"]);
        let p = ec2_provider("aws1", &["ca-central-1a"], vec![], &EC2_RAW_ALL);
        let err = schedule(&v, &gold_prod_class(), &img, &[p], &[], &[]).unwrap_err();
        assert_eq!(err, ScheduleError::InstanceSizeUnmapped("c".into()));
    }

    #[test]
    fn ec2_zone_whose_type_is_not_offered_is_skipped() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let img = image_ready_on(&["aws1"]);
        let mut p = ec2_default(&["ca-central-1a", "ca-central-1b"]);
        p.status.as_mut().unwrap().failure_domains[0]
            .attributes
            .raw
            .insert("vmClasses".into(), "other".into());
        let d = schedule(&v, &gold_prod_class(), &img, &[p], &[], &[]).expect("scheduled");
        assert_eq!(d.failure_domain_name, "aws1-ca-central-1b");
    }

    #[test]
    fn ec2_class_offered_in_no_zone_is_instance_type_not_offered() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let img = image_ready_on(&["aws1"]);
        let p = ec2_provider(
            "aws1",
            &["ca-central-1a", "ca-central-1b"],
            vec![size_of("c", "m7i.large")],
            &[("vmClasses", Some("other,more"))],
        );
        let err = schedule(&v, &gold_prod_class(), &img, &[p], &[], &[]).unwrap_err();
        assert_eq!(err, ScheduleError::InstanceTypeNotOffered("c".into()));
        assert_eq!(err.reason(), reasons::INSTANCE_TYPE_NOT_OFFERED);
        assert!(
            err.to_string().contains("m7i") || err.to_string().contains("offered"),
            "{err}"
        );
    }

    /// The list is comma-separated: a class whose name is a prefix of
    /// another's is not matched by it.
    #[test]
    fn ec2_published_class_lists_match_whole_names() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let img = image_ready_on(&["aws1"]);
        let p = ec2_provider(
            "aws1",
            &["ca-central-1a"],
            vec![size_of("c", "m7i.large")],
            &[("vmClasses", Some("cc, c2"))],
        );
        let err = schedule(&v, &gold_prod_class(), &img, &[p], &[], &[]).unwrap_err();
        assert_eq!(err, ScheduleError::InstanceTypeNotOffered("c".into()));

        let p = ec2_provider(
            "aws1",
            &["ca-central-1a"],
            vec![size_of("c", "m7i.large")],
            &[("vmClasses", Some("cc, c"))],
        );
        schedule(&v, &gold_prod_class(), &img, &[p], &[], &[]).expect("whitespace trimmed");
    }

    /// A key the provider did not publish is unknown, not empty: nothing is
    /// filtered on it.
    #[test]
    fn ec2_without_published_class_lists_is_not_filtered_on_them() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let img = image_ready_on(&["aws1"]);
        let p = ec2_provider(
            "aws1",
            &["ca-central-1a"],
            vec![size_of("c", "m7i.large")],
            &[],
        );
        schedule(&v, &gold_prod_class(), &img, &[p], &[], &[]).expect("scheduled");
    }

    /// NitroTPM is judged from what the provider read from
    /// `DescribeInstanceTypes`, not from a hand-set `vtpm` feature.
    #[test]
    fn ec2_tpm_class_on_a_nitro_tpm_type_needs_no_vtpm_feature() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let img = image_ready_on(&["aws1"]);
        let d = schedule(
            &v,
            &tpm_class(),
            &img,
            &[ec2_default(&["ca-central-1a"])],
            &[],
            &[],
        )
        .expect("scheduled");
        assert_eq!(d.provider_name, "aws1");
    }

    #[test]
    fn ec2_tpm_class_on_a_type_without_nitro_tpm_is_refused() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let img = image_ready_on(&["aws1"]);
        for tpm_classes in [Some(""), Some("other"), None] {
            let p = ec2_provider(
                "aws1",
                &["ca-central-1a"],
                vec![size_of("c", "m7i.large")],
                &[("vmClasses", Some("c")), ("tpmVmClasses", tpm_classes)],
            );
            let err = schedule(&v, &tpm_class(), &img, &[p], &[], &[]).unwrap_err();
            assert_eq!(
                err,
                ScheduleError::NitroTpmUnsupported("c".into()),
                "tpmVmClasses {tpm_classes:?}"
            );
            assert_eq!(err.reason(), reasons::NITRO_TPM_UNSUPPORTED);
        }
    }

    /// The zone whose type supports NitroTPM is chosen over one whose does
    /// not.
    #[test]
    fn ec2_tpm_class_lands_in_the_zone_whose_type_supports_it() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let img = image_ready_on(&["aws1"]);
        let mut p = ec2_default(&["ca-central-1a", "ca-central-1b"]);
        p.status.as_mut().unwrap().failure_domains[0]
            .attributes
            .raw
            .insert("tpmVmClasses".into(), String::new());
        let d = schedule(&v, &tpm_class(), &img, &[p], &[], &[]).expect("scheduled");
        assert_eq!(d.failure_domain_name, "aws1-ca-central-1b");
    }

    #[test]
    fn ec2_refuses_a_trusted_boot_image() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let mut img = image_ready_on(&["aws1"]);
        img.spec.trusted_boot = Some(banlieue_api::banlieue::TrustedBootSource {
            secret_ref: LocalObjectReference { name: "uki".into() },
        });
        let err = schedule(
            &v,
            &gold_prod_class(),
            &img,
            &[ec2_default(&["ca-central-1a"])],
            &[],
            &[],
        )
        .unwrap_err();
        assert_eq!(err, ScheduleError::TrustedBootUnsupported);
        assert_eq!(err.reason(), reasons::TRUSTED_BOOT_UNSUPPORTED);
        assert!(err.to_string().contains("ADR-0167"), "{err}");
    }

    /// Another backend still takes the trusted-boot image.
    #[test]
    fn a_trusted_boot_image_goes_to_a_backend_that_takes_it() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let mut img = image_ready_on(&["aws1", "vc1"]);
        img.spec.trusted_boot = Some(banlieue_api::banlieue::TrustedBootSource {
            secret_ref: LocalObjectReference { name: "uki".into() },
        });
        let d = schedule(
            &v,
            &gold_prod_class(),
            &img,
            &[ec2_default(&["ca-central-1a"]), gold_prod_provider("vc1")],
            &[],
            &[],
        )
        .expect("scheduled");
        assert_eq!(d.provider_name, "vc1");
    }

    #[test]
    fn ec2_refuses_a_class_whose_type_does_not_run_the_images_architecture() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let mut img = image_ready_on(&["aws1"]);
        img.spec.architecture = Architecture::Arm64;
        let err = schedule(
            &v,
            &gold_prod_class(),
            &img,
            &[ec2_default(&["ca-central-1a"])],
            &[],
            &[],
        )
        .unwrap_err();
        assert_eq!(
            err,
            ScheduleError::ArchitectureMismatch {
                vm_class: "c".into(),
                architecture: "arm64".into(),
            }
        );
        assert_eq!(err.reason(), reasons::ARCHITECTURE_MISMATCH);

        let p = ec2_provider(
            "aws1",
            &["ca-central-1a"],
            vec![size_of("c", "m8g.large")],
            &[
                ("vmClasses", Some("c")),
                ("arm64VmClasses", Some("c")),
                ("amd64VmClasses", Some("")),
            ],
        );
        schedule(&v, &gold_prod_class(), &img, &[p], &[], &[]).expect("an arm64 type runs it");
    }

    #[test]
    fn ec2_without_architecture_lists_is_not_filtered_on_architecture() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let mut img = image_ready_on(&["aws1"]);
        img.spec.architecture = Architecture::Arm64;
        let p = ec2_provider(
            "aws1",
            &["ca-central-1a"],
            vec![size_of("c", "m7i.large")],
            &[("vmClasses", Some("c"))],
        );
        schedule(&v, &gold_prod_class(), &img, &[p], &[], &[]).expect("unknown is not filtered");
    }

    /// The ec2 checks apply to ec2 Providers only: a vSphere failure domain
    /// that happens to carry the same raw keys is not judged by them.
    #[test]
    fn the_ec2_checks_do_not_apply_to_another_class() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let img = image_ready_on(&["vc1"]);
        let mut p = gold_prod_provider("vc1");
        p.status.as_mut().unwrap().failure_domains[0].attributes.raw =
            lbls([("vmClasses", "other")]);
        schedule(&v, &gold_prod_class(), &img, &[p], &[], &[]).expect("scheduled");
    }

    /// A placed VM keeps its ec2 placement when its type stops being
    /// published there (ADR-0125): the instance already runs.
    #[test]
    fn a_placed_vm_keeps_its_ec2_placement_when_its_class_is_no_longer_published() {
        let mut v = vm("db-01", "ns", BTreeMap::new());
        v.status = Some(VirtualMachineStatus {
            scheduled: Some(ScheduledPlacement {
                provider_name: "aws1".into(),
                provider_class: "ec2".into(),
                failure_domain: "aws1-ca-central-1a".into(),
                resolved_storage: vec![],
                resolved_networks: vec![],
                scheduled_at: None,
            }),
            ..Default::default()
        });
        let img = image_ready_on(&["aws1"]);
        let p = ec2_provider(
            "aws1",
            &["ca-central-1a"],
            vec![size_of("c", "m7i.large")],
            &[("vmClasses", Some("")), ("tpmVmClasses", Some(""))],
        );
        let d = schedule(&v, &tpm_class(), &img, &[p], &[], &[]).expect("kept");
        assert_eq!(d.failure_domain_name, "aws1-ca-central-1a");
    }

    /// When an ec2 reason is one of several, the compound message names it.
    #[test]
    fn mixed_rejections_name_the_ec2_reason_in_the_compound_message() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let img = image_ready_on(&["aws1", "vc1"]);
        let p = ec2_provider(
            "aws1",
            &["ca-central-1a"],
            vec![size_of("c", "m7i.large")],
            &[("vmClasses", Some("other"))],
        );
        let mut vc = gold_prod_provider("vc1");
        vc.status.as_mut().unwrap().failure_domains[0]
            .attributes
            .available_storage_classes
            .clear();
        let err = schedule(&v, &gold_prod_class(), &img, &[p, vc], &[], &[]).unwrap_err();
        let ScheduleError::NoFailureDomainMatched(msg) = &err else {
            panic!("expected NoFailureDomainMatched, got {err:?}");
        };
        assert!(msg.contains("aws1/aws1-ca-central-1a"), "{msg}");
        assert!(msg.contains("not offered"), "{msg}");
    }

    // --- Filter: Nitro Enclaves (ADR-0187 Decisions 1 and 2) -----------------

    /// A digest-pinned enclave image reference, as `spec.enclaveImage` takes.
    const ENCLAVE_IMAGE: &str = "registry.internal:5000/enclave@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    /// What the EC2 provider publishes for class `c` on an amd64 type with
    /// NitroTPM and Nitro Enclaves: 4 vCPUs, two threads per core, 8 GiB
    /// (a `c6a.xlarge`).
    const EC2_RAW_ENCLAVE: [(&str, Option<&str>); 6] = [
        ("vmClasses", Some("c")),
        ("tpmVmClasses", Some("c")),
        ("amd64VmClasses", Some("c")),
        ("arm64VmClasses", Some("")),
        ("enclaveVmClasses", Some("c")),
        ("enclaveVmClassSizes", Some("c=4/2/8192")),
    ];

    /// An ec2 Provider publishing [`EC2_RAW_ENCLAVE`], with `overrides`
    /// replacing (`Some`) or removing (`None`) keys in every zone.
    fn ec2_enclave_provider(zones: &[&str], overrides: &[(&str, Option<&str>)]) -> Provider {
        let mut raw: Vec<(&str, Option<&str>)> = EC2_RAW_ENCLAVE.to_vec();
        for (key, value) in overrides {
            raw.retain(|(k, _)| k != key);
            raw.push((*key, *value));
        }
        ec2_provider("aws1", zones, vec![size_of("c", "c6a.xlarge")], &raw)
    }

    /// The standard class with an enclave of `cpus` vCPUs and `memory` MiB.
    fn enclave_class(cpus: u32, memory: u32) -> VMClass {
        let mut cls = gold_prod_class();
        cls.spec.nitro_enclave = Some(banlieue_api::banlieue::NitroEnclaveSpec {
            cpus,
            memory_mi_b: memory,
        });
        cls
    }

    /// The image `image_ready_on(providers)` declaring an EIF.
    fn enclave_image(providers: &[&str]) -> VMImage {
        let mut img = image_ready_on(providers);
        img.spec.enclave_image = Some(ENCLAVE_IMAGE.into());
        img
    }

    fn schedule_enclave(cls: &VMClass, p: Provider) -> Result<Decision, ScheduleError> {
        let v = vm("enc-01", "ns", BTreeMap::new());
        schedule(&v, cls, &image_ready_on(&["aws1"]), &[p], &[], &[])
    }

    /// Step 3d's verdict on the first failure domain of `p`.
    fn enclave_reject(cls: &VMClass, p: &Provider) -> Option<Ec2Reject> {
        let fd = &p.status.as_ref().unwrap().failure_domains[0];
        ec2_reject(cls, &image_ready_on(&["aws1"]), p, fd)
    }

    #[test]
    fn ec2_enclave_class_on_an_enclave_type_is_placed() {
        let d = schedule_enclave(
            &enclave_class(2, 2048),
            ec2_enclave_provider(&["ca-central-1a"], &[]),
        )
        .expect("scheduled");
        assert_eq!(d.provider_class, "ec2");
    }

    /// A class missing from `enclaveVmClasses`, or a list the provider did
    /// not publish, refuses: an enclave is never assumed.
    #[test]
    fn ec2_enclave_class_missing_from_enclave_vm_classes_is_nitro_enclaves_unsupported() {
        for list in [Some(""), Some("other"), Some("cc"), None] {
            let err = schedule_enclave(
                &enclave_class(2, 2048),
                ec2_enclave_provider(&["ca-central-1a"], &[("enclaveVmClasses", list)]),
            )
            .unwrap_err();
            assert_eq!(
                err,
                ScheduleError::NitroEnclavesUnsupported("c".into()),
                "enclaveVmClasses {list:?}"
            );
            assert_eq!(err.reason(), reasons::NITRO_ENCLAVES_UNSUPPORTED);
        }
    }

    /// The sizing facts are what the fit is judged on: none published, a
    /// malformed value (never read in part) or no entry for the class all
    /// refuse, like an unpublished list.
    #[test]
    fn ec2_enclave_class_without_its_sizing_facts_is_refused() {
        for sizes in [
            None,
            Some(""),
            Some("other=4/2/8192"),
            Some("c=4/2"),
            Some("c=4/2/8192,c=8/2/16384"),
            Some("c=4/0/8192"),
        ] {
            let err = schedule_enclave(
                &enclave_class(2, 2048),
                ec2_enclave_provider(&["ca-central-1a"], &[("enclaveVmClassSizes", sizes)]),
            )
            .unwrap_err();
            assert_eq!(
                err,
                ScheduleError::NitroEnclavesUnsupported("c".into()),
                "enclaveVmClassSizes {sizes:?}"
            );
        }
    }

    /// On a type with two threads per core an enclave takes whole cores.
    #[test]
    fn an_odd_enclave_cpu_count_on_a_two_thread_type_is_refused() {
        let p = ec2_enclave_provider(&["ca-central-1a"], &[]);
        assert_eq!(
            enclave_reject(&enclave_class(1, 2048), &p),
            Some(Ec2Reject::NitroEnclaves(EnclaveMiss::CpusNotWholeCores {
                cpus: 1,
                threads_per_core: 2,
            }))
        );
        let err = schedule_enclave(&enclave_class(1, 2048), p).unwrap_err();
        assert_eq!(err, ScheduleError::NitroEnclavesUnsupported("c".into()));
    }

    /// The parent keeps at least one full core: on 4 vCPUs at two threads
    /// per core the enclave takes at most 2; on a one-thread type (`r8a`)
    /// at most all but one vCPU, in any count.
    #[test]
    fn an_enclave_that_leaves_the_parent_no_full_core_is_refused() {
        let p = ec2_enclave_provider(&["ca-central-1a"], &[]);
        assert_eq!(
            enclave_reject(&enclave_class(4, 2048), &p),
            Some(Ec2Reject::NitroEnclaves(EnclaveMiss::CpusOverParent {
                cpus: 4,
                max: 2,
            }))
        );
        assert_eq!(enclave_reject(&enclave_class(2, 2048), &p), None);

        let one_thread = ec2_enclave_provider(
            &["ca-central-1a"],
            &[("enclaveVmClassSizes", Some("c=2/1/16384"))],
        );
        assert_eq!(enclave_reject(&enclave_class(1, 2048), &one_thread), None);
        assert_eq!(
            enclave_reject(&enclave_class(2, 2048), &one_thread),
            Some(Ec2Reject::NitroEnclaves(EnclaveMiss::CpusOverParent {
                cpus: 2,
                max: 1,
            }))
        );

        // A type with a single core has nothing to give.
        let single_core = ec2_enclave_provider(
            &["ca-central-1a"],
            &[("enclaveVmClassSizes", Some("c=2/2/4096"))],
        );
        assert_eq!(
            enclave_reject(&enclave_class(2, 1024), &single_core),
            Some(Ec2Reject::NitroEnclaves(EnclaveMiss::CpusOverParent {
                cpus: 2,
                max: 0,
            }))
        );
    }

    /// The parent keeps 1 GiB of the type's nominal memory: an upper bound,
    /// since the guest's kernel sees less (ADR-0187 Decision 3).
    #[test]
    fn an_enclave_over_the_parent_memory_floor_is_refused() {
        let p = ec2_enclave_provider(&["ca-central-1a"], &[]);
        let room = 8192 - ENCLAVE_PARENT_FLOOR_MIB;
        let fits = u32::try_from(room).unwrap();
        assert_eq!(enclave_reject(&enclave_class(2, fits), &p), None);
        assert_eq!(
            enclave_reject(&enclave_class(2, fits + 2), &p),
            Some(Ec2Reject::NitroEnclaves(EnclaveMiss::MemoryOverParent {
                memory_mi_b: u64::from(fits + 2),
                max: room,
            }))
        );
        assert_eq!(ENCLAVE_PARENT_FLOOR_MIB, 1024);
    }

    /// A type with no more nominal memory than the parent floor holds no
    /// enclave at all: the subtraction saturates at 0 rather than wrapping,
    /// and even the 64 MiB minimum is refused.
    #[test]
    fn a_type_at_or_below_the_parent_floor_holds_no_enclave() {
        for size in ["c=4/2/1024", "c=4/2/512"] {
            let p =
                ec2_enclave_provider(&["ca-central-1a"], &[("enclaveVmClassSizes", Some(size))]);
            assert_eq!(
                enclave_reject(&enclave_class(2, 64), &p),
                Some(Ec2Reject::NitroEnclaves(EnclaveMiss::MemoryOverParent {
                    memory_mi_b: 64,
                    max: 0,
                })),
                "{size}"
            );
        }
    }

    /// A provider that publishes neither enclave key (any provider before
    /// roadmap 27 phase C) places no enclave class anywhere: the scheduler
    /// never assumes one, so a `nitroEnclave` class is never placed as a
    /// plain VM.
    #[test]
    fn an_enclave_class_is_never_placed_where_nothing_is_published() {
        let p = ec2_enclave_provider(
            &["ca-central-1a", "ca-central-1b"],
            &[("enclaveVmClasses", None), ("enclaveVmClassSizes", None)],
        );
        assert_eq!(
            enclave_reject(&enclave_class(2, 2048), &p),
            Some(Ec2Reject::NitroEnclaves(EnclaveMiss::Unpublished))
        );
        let err = schedule_enclave(&enclave_class(2, 2048), p).unwrap_err();
        assert_eq!(err, ScheduleError::NitroEnclavesUnsupported("c".into()));
    }

    /// Every miss says what it was on the per-candidate line.
    #[test]
    fn an_enclave_miss_names_its_cause() {
        let img = image_ready_on(&["aws1"]);
        let p = ec2_enclave_provider(&["ca-central-1a"], &[]);
        for (miss, needle) in [
            (EnclaveMiss::NotListed, "enclaveVmClasses"),
            (EnclaveMiss::Unpublished, "not published"),
            (EnclaveMiss::NoSizing, "enclaveVmClassSizes"),
            (
                EnclaveMiss::CpusNotWholeCores {
                    cpus: 1,
                    threads_per_core: 2,
                },
                "whole cores",
            ),
            (EnclaveMiss::CpusOverParent { cpus: 4, max: 2 }, "full core"),
            (
                EnclaveMiss::MemoryOverParent {
                    memory_mi_b: 8000,
                    max: 7168,
                },
                "1024 MiB",
            ),
        ] {
            let line = Ec2Reject::NitroEnclaves(miss).describe("c", &img, &p);
            assert!(line.contains(needle), "{miss:?}: {line}");
            assert!(line.contains("nitroEnclave"), "{miss:?}: {line}");
        }
    }

    /// The zone whose type fits is chosen over one whose does not.
    #[test]
    fn ec2_enclave_class_lands_in_the_zone_whose_type_fits() {
        let mut p = ec2_enclave_provider(&["ca-central-1a", "ca-central-1b"], &[]);
        p.status.as_mut().unwrap().failure_domains[0]
            .attributes
            .raw
            .insert("enclaveVmClassSizes".into(), "c=2/2/4096".into());
        let d = schedule_enclave(&enclave_class(2, 2048), p).expect("scheduled");
        assert_eq!(d.failure_domain_name, "aws1-ca-central-1b");
    }

    /// A class without an enclave is not judged by the enclave lists.
    #[test]
    fn a_class_without_an_enclave_ignores_enclave_vm_classes() {
        let p = ec2_enclave_provider(
            &["ca-central-1a"],
            &[
                ("enclaveVmClasses", Some("")),
                ("enclaveVmClassSizes", None),
            ],
        );
        schedule_enclave(&gold_prod_class(), p).expect("scheduled");
    }

    /// `tpmEnabled` and `nitroEnclave` together need the class in both
    /// lists (ADR-0187 Decision 2: `i4g` has enclaves and no NitroTPM).
    #[test]
    fn a_tpm_enclave_class_needs_both_lists() {
        let mut cls = enclave_class(2, 2048);
        cls.spec.tpm_enabled = true;
        schedule_enclave(&cls, ec2_enclave_provider(&["ca-central-1a"], &[])).expect("both");

        let err = schedule_enclave(
            &cls,
            ec2_enclave_provider(&["ca-central-1a"], &[("tpmVmClasses", Some(""))]),
        )
        .unwrap_err();
        assert_eq!(err, ScheduleError::NitroTpmUnsupported("c".into()));

        let err = schedule_enclave(
            &cls,
            ec2_enclave_provider(&["ca-central-1a"], &[("enclaveVmClasses", Some(""))]),
        )
        .unwrap_err();
        assert_eq!(err, ScheduleError::NitroEnclavesUnsupported("c".into()));
    }

    /// A zone that lacks NitroTPM and a zone that lacks enclaves: each
    /// reason is one of two, so the compound message names both.
    #[test]
    fn a_tpm_and_an_enclave_miss_keep_the_compound_message() {
        let mut cls = enclave_class(2, 2048);
        cls.spec.tpm_enabled = true;
        let mut p = ec2_enclave_provider(&["ca-central-1a", "ca-central-1b"], &[]);
        let fds = &mut p.status.as_mut().unwrap().failure_domains;
        fds[0]
            .attributes
            .raw
            .insert("tpmVmClasses".into(), String::new());
        fds[1]
            .attributes
            .raw
            .insert("enclaveVmClasses".into(), String::new());
        let err = schedule_enclave(&cls, p).unwrap_err();
        let ScheduleError::NoFailureDomainMatched(msg) = &err else {
            panic!("expected NoFailureDomainMatched, got {err:?}");
        };
        assert!(msg.contains("NitroTPM"), "{msg}");
        assert!(msg.contains("enclaveVmClasses"), "{msg}");
    }

    /// An image that declares an EIF on a class without an enclave is
    /// refused on ec2: the EIF would never start.
    #[test]
    fn an_enclave_image_on_a_class_without_an_enclave_is_refused() {
        let v = vm("enc-01", "ns", BTreeMap::new());
        let err = schedule(
            &v,
            &gold_prod_class(),
            &enclave_image(&["aws1"]),
            &[ec2_enclave_provider(&["ca-central-1a"], &[])],
            &[],
            &[],
        )
        .unwrap_err();
        assert_eq!(err, ScheduleError::EnclaveImageWithoutEnclave("i".into()));
        assert_eq!(err.reason(), reasons::ENCLAVE_IMAGE_WITHOUT_ENCLAVE);
        assert!(err.to_string().contains("nitroEnclave"), "{err}");
    }

    #[test]
    fn an_enclave_image_on_an_enclave_class_is_placed() {
        let v = vm("enc-01", "ns", BTreeMap::new());
        schedule(
            &v,
            &enclave_class(2, 2048),
            &enclave_image(&["aws1"]),
            &[ec2_enclave_provider(&["ca-central-1a"], &[])],
            &[],
            &[],
        )
        .expect("scheduled");
    }

    /// The EIF is inert on another backend's build of the same image
    /// (ADR-0197 Decision 2): only ec2 refuses it.
    #[test]
    fn an_enclave_image_is_not_refused_on_another_backend() {
        let v = vm("enc-01", "ns", BTreeMap::new());
        schedule(
            &v,
            &gold_prod_class(),
            &enclave_image(&["vc1"]),
            &[gold_prod_provider("vc1")],
            &[],
            &[],
        )
        .expect("scheduled");
    }

    /// Every provider class but ec2 refuses a class with an enclave: a VM
    /// that asked for one must never get a plain VM.
    #[test]
    fn an_enclave_class_on_every_other_backend_is_enclave_unsupported() {
        let v = vm("enc-01", "ns", BTreeMap::new());
        for backend in [
            "vsphere",
            "libvirt",
            "cloud-hypervisor",
            "proxmox",
            "azure",
            "lambda-microvms",
        ] {
            let mut p = gold_prod_provider("p1");
            p.spec.provider_class_ref.name = backend.into();
            let err = schedule(
                &v,
                &enclave_class(2, 2048),
                &image_ready_on(&["p1"]),
                &[p],
                &[],
                &[],
            )
            .unwrap_err();
            assert_eq!(
                err,
                ScheduleError::EnclaveUnsupported("c".into()),
                "{backend}"
            );
            assert_eq!(err.reason(), reasons::ENCLAVE_UNSUPPORTED);
        }
    }

    /// With an ec2 Provider beside another backend, the enclave VM goes to
    /// ec2.
    #[test]
    fn an_enclave_class_goes_to_ec2_over_another_backend() {
        let v = vm("enc-01", "ns", BTreeMap::new());
        let d = schedule(
            &v,
            &enclave_class(2, 2048),
            &image_ready_on(&["vc1", "aws1"]),
            &[
                gold_prod_provider("vc1"),
                ec2_enclave_provider(&["ca-central-1a"], &[]),
            ],
            &[],
            &[],
        )
        .expect("scheduled");
        assert_eq!(d.provider_name, "aws1");
    }

    /// Both an ec2 miss and another backend's refusal: the compound message
    /// names each.
    #[test]
    fn an_enclave_miss_beside_another_backend_keeps_the_compound_message() {
        let v = vm("enc-01", "ns", BTreeMap::new());
        let err = schedule(
            &v,
            &enclave_class(2, 2048),
            &image_ready_on(&["vc1", "aws1"]),
            &[
                gold_prod_provider("vc1"),
                ec2_enclave_provider(&["ca-central-1a"], &[("enclaveVmClasses", Some(""))]),
            ],
            &[],
            &[],
        )
        .unwrap_err();
        let ScheduleError::NoFailureDomainMatched(msg) = &err else {
            panic!("expected NoFailureDomainMatched, got {err:?}");
        };
        assert!(msg.contains("vc1/fd-a"), "{msg}");
        assert!(msg.contains("aws1/aws1-ca-central-1a"), "{msg}");
        assert!(msg.contains("vsphere"), "{msg}");
    }

    /// A placed enclave VM keeps its placement when its class stops being
    /// published as an enclave class (ADR-0125): the instance already runs
    /// with its enclave.
    #[test]
    fn a_placed_enclave_vm_keeps_its_placement() {
        let mut v = vm("enc-01", "ns", BTreeMap::new());
        v.status = Some(VirtualMachineStatus {
            scheduled: Some(ScheduledPlacement {
                provider_name: "aws1".into(),
                provider_class: "ec2".into(),
                failure_domain: "aws1-ca-central-1a".into(),
                resolved_storage: vec![],
                resolved_networks: vec![],
                scheduled_at: None,
            }),
            ..Default::default()
        });
        let p = ec2_enclave_provider(
            &["ca-central-1a"],
            &[
                ("enclaveVmClasses", Some("")),
                ("enclaveVmClassSizes", None),
            ],
        );
        let d = schedule(
            &v,
            &enclave_class(2, 2048),
            &image_ready_on(&["aws1"]),
            &[p],
            &[],
            &[],
        )
        .expect("kept");
        assert_eq!(d.failure_domain_name, "aws1-ca-central-1a");
    }

    // --- Filter: what DescribeImages recorded of the AMI --------------------

    /// `image_ready_on(&["aws1"])` with the AMI's attributes recorded on the
    /// `aws1` row, as the EC2 provider writes them.
    fn image_with_ami(
        architecture: Ec2ImageArchitecture,
        tpm_support: Option<&str>,
        boot_mode: Option<&str>,
    ) -> VMImage {
        let mut img = image_ready_on(&["aws1"]);
        img.status.as_mut().unwrap().per_provider[0].ec2 =
            Some(banlieue_api::banlieue::Ec2ImageAttributes {
                architecture,
                root_device_name: "/dev/xvda".into(),
                boot_mode: boot_mode.map(Into::into),
                tpm_support: tpm_support.map(Into::into),
                ena_support: true,
            });
        img
    }

    /// The architecture EC2 recorded for the AMI decides, not the one the
    /// `VMImage` declares.
    #[test]
    fn ec2_judges_the_amis_recorded_architecture() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let arm_zone = ec2_provider(
            "aws1",
            &["ca-central-1a"],
            vec![size_of("c", "m8g.large")],
            &[
                ("vmClasses", Some("c")),
                ("arm64VmClasses", Some("c")),
                ("amd64VmClasses", Some("")),
            ],
        );
        // Declared amd64, but the AMI is arm64: it runs on the arm64 type.
        let img = image_with_ami(Ec2ImageArchitecture::Arm64, None, None);
        assert_eq!(img.spec.architecture, Architecture::Amd64);
        schedule(
            &v,
            &gold_prod_class(),
            &img,
            std::slice::from_ref(&arm_zone),
            &[],
            &[],
        )
        .expect("the AMI's arm64 runs on the arm64 type");

        // Declared arm64, but the AMI is amd64: refused, naming amd64.
        let mut img = image_with_ami(Ec2ImageArchitecture::Amd64, None, None);
        img.spec.architecture = Architecture::Arm64;
        let err = schedule(&v, &gold_prod_class(), &img, &[arm_zone], &[], &[]).unwrap_err();
        assert_eq!(
            err,
            ScheduleError::ArchitectureMismatch {
                vm_class: "c".into(),
                architecture: "amd64".into(),
            }
        );
    }

    #[test]
    fn ec2_refuses_a_tpm_class_on_an_ami_without_nitro_tpm() {
        let v = vm("db-01", "ns", BTreeMap::new());
        for (tpm, boot) in [
            (None, Some("uefi")),
            (Some("v2.0"), Some("legacy-bios")),
            (Some("v2.0"), None),
        ] {
            let img = image_with_ami(Ec2ImageArchitecture::Amd64, tpm, boot);
            let err = schedule(
                &v,
                &tpm_class(),
                &img,
                &[ec2_default(&["ca-central-1a"])],
                &[],
                &[],
            )
            .unwrap_err();
            assert_eq!(
                err,
                ScheduleError::AmiTpmUnsupported("i".into()),
                "{tpm:?} {boot:?}"
            );
            assert_eq!(err.reason(), reasons::AMI_TPM_UNSUPPORTED);
        }
    }

    #[test]
    fn ec2_takes_a_tpm_class_on_an_ami_with_nitro_tpm() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let img = image_with_ami(Ec2ImageArchitecture::Amd64, Some("v2.0"), Some("uefi"));
        schedule(
            &v,
            &tpm_class(),
            &img,
            &[ec2_default(&["ca-central-1a"])],
            &[],
            &[],
        )
        .expect("scheduled");
    }

    /// An AMI without TPM support still takes a class that asks for none.
    #[test]
    fn an_ami_without_nitro_tpm_takes_a_class_without_tpm() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let img = image_with_ami(Ec2ImageArchitecture::Amd64, None, None);
        schedule(
            &v,
            &gold_prod_class(),
            &img,
            &[ec2_default(&["ca-central-1a"])],
            &[],
            &[],
        )
        .expect("scheduled");
    }

    /// The attributes are per Provider: another Provider's row is not read.
    #[test]
    fn another_providers_ami_record_is_not_read() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let mut img = image_with_ami(Ec2ImageArchitecture::Amd64, None, None);
        img.status.as_mut().unwrap().per_provider[0].provider_name = "aws2".into();
        img.status.as_mut().unwrap().per_provider.push(
            image_ready_on(&["aws1"])
                .status
                .unwrap()
                .per_provider
                .remove(0),
        );
        schedule(
            &v,
            &tpm_class(),
            &img,
            &[ec2_default(&["ca-central-1a"])],
            &[],
            &[],
        )
        .expect("aws1's row records nothing, so TPM support is not judged");
    }
    // --- Filter: PCI devices (ADR-0136 Decision 9) ---------------------------

    fn gpu_cap(free: Option<u32>) -> FailureDomainCapacity {
        FailureDomainCapacity {
            devices: free
                .map(|free| {
                    vec![banlieue_api::banlieue::DeviceCapacity {
                        device_class: "gpu".into(),
                        total: 1,
                        free,
                        vendor_device: None,
                    }]
                })
                .unwrap_or_default(),
            ..FailureDomainCapacity::default()
        }
    }

    /// `capacity_fixture` with the class asking for one `accel` device and
    /// the Provider mapping `accel` to host class `gpu`, with `selector`.
    fn device_fixture(
        free: Option<u32>,
        selector: Option<LabelSelector>,
    ) -> (VirtualMachine, VMClass, VMImage, Provider) {
        let (v, mut cls, img, mut p) = capacity_fixture(vec![("fd", Some(gpu_cap(free)))], None);
        cls.spec.hardware.devices = vec![banlieue_api::banlieue::DeviceSpec {
            name: "gpu0".into(),
            device_class: "accel".into(),
        }];
        p.spec.capabilities.device_classes = vec![banlieue_api::banlieue::DeviceClassMapping {
            name: "accel".into(),
            target: banlieue_api::banlieue::DeviceClassTarget {
                host_class: "gpu".into(),
            },
            namespace_selector: selector,
            max_per_namespace: None,
        }];
        (v, cls, img, p)
    }

    #[test]
    fn a_device_vm_is_placed_where_a_device_is_free() {
        let (v, cls, img, p) = device_fixture(Some(1), None);
        let d = schedule(&v, &cls, &img, &[p], &[], std::slice::from_ref(&cls)).expect("placed");
        assert_eq!(d.failure_domain_name, "fd");
    }

    /// A device is never assumed: no published capacity, no placement.
    #[test]
    fn a_domain_without_device_capacity_cannot_host_a_device() {
        let (v, cls, img, p) = device_fixture(None, None);
        let e = schedule(&v, &cls, &img, &[p], &[], std::slice::from_ref(&cls)).unwrap_err();
        assert!(
            format!("{e}").contains("no device capacity for class 'gpu'"),
            "{e}"
        );
    }

    #[test]
    fn a_full_domain_cannot_host_a_new_device_vm() {
        let (v, cls, img, p) = device_fixture(Some(0), None);
        let e = schedule(&v, &cls, &img, &[p], &[], std::slice::from_ref(&cls)).unwrap_err();
        assert!(
            format!("{e}").contains("no free device of class 'gpu'"),
            "{e}"
        );
    }

    /// The in-flight rule (ADR-0128) for devices: a VM placed but not yet
    /// provisioned holds a device the published `free` has not seen.
    #[test]
    fn an_in_flight_device_vm_takes_the_free_device() {
        let (v, cls, img, p) = device_fixture(Some(1), None);
        let pending = scheduled_vm("pending", "banlieue-system", BTreeMap::new(), "p", "fd");
        let e = schedule(&v, &cls, &img, &[p], &[pending], std::slice::from_ref(&cls)).unwrap_err();
        assert!(format!("{e}").contains("1 in flight"), "{e}");
    }

    /// A placed VM is not re-checked against `free`: its own device is out
    /// of it, and checking would recreate it in a loop (ADR-0125).
    #[test]
    fn a_placed_device_vm_keeps_its_full_host() {
        let (_, cls, img, p) = device_fixture(Some(0), None);
        let me = provisioned(scheduled_vm(
            "new",
            "banlieue-system",
            BTreeMap::new(),
            "p",
            "fd",
        ));
        let d = schedule(
            &me,
            &cls,
            &img,
            &[p],
            std::slice::from_ref(&me),
            std::slice::from_ref(&cls),
        )
        .expect("a placed VM keeps its placement");
        assert_eq!(d.failure_domain_name, "fd");
    }

    #[test]
    fn an_unmapped_device_class_is_not_available() {
        let (v, cls, img, mut p) = device_fixture(Some(1), None);
        p.spec.capabilities.device_classes.clear();
        let e = schedule(&v, &cls, &img, &[p], &[], std::slice::from_ref(&cls)).unwrap_err();
        assert!(
            format!("{e}").contains("device class 'accel' not available"),
            "{e}"
        );
    }

    /// Absent a selector, only the Provider's home namespace may use the
    /// class; a non-empty selector lets the host decide by label.
    #[test]
    fn a_tenant_needs_a_namespace_selector() {
        let (mut v, cls, img, p) = device_fixture(Some(1), None);
        v.metadata.namespace = Some("team-a".into());
        let e = schedule(&v, &cls, &img, &[p], &[], std::slice::from_ref(&cls)).unwrap_err();
        assert!(
            format!("{e}").contains("may not use device class 'accel'"),
            "{e}"
        );

        let (mut v, cls, img, p) = device_fixture(Some(1), Some(label_selector(&[("gpu", "yes")])));
        v.metadata.namespace = Some("team-a".into());
        schedule(&v, &cls, &img, &[p], &[], std::slice::from_ref(&cls)).expect("placed");
    }
    /// A pending VM of the same name in another namespace is still in flight:
    /// two `gpu-01`s served by one shared Provider are not both placed on
    /// one free device (review #6).
    #[test]
    fn a_same_named_vm_in_another_namespace_is_in_flight() {
        let (v, cls, img, p) = device_fixture(Some(1), Some(label_selector(&[("gpu", "yes")])));
        let mut v = v;
        v.metadata.name = Some("gpu-01".into());
        let other = scheduled_vm("gpu-01", "team-b", BTreeMap::new(), "p", "fd");
        let e = schedule(&v, &cls, &img, &[p], &[other], std::slice::from_ref(&cls)).unwrap_err();
        assert!(format!("{e}").contains("1 in flight"), "{e}");
    }

    // --- Filter: lambda-microvms (ADR-0169) -----------------------------------

    const LAMBDA_REGION: &str = "ca-central-1";
    const LAMBDA_CONNECTOR: &str =
        "arn:aws:lambda:ca-central-1:111122223333:network-connector:isolated-egress";

    /// A `lambda-microvms` Provider: one failure domain named for its
    /// region, the `prod` network and no storage class (a MicroVM has no
    /// disk of its own), class `c` mapped to the 2048 MiB size, arm64.
    fn lambda_provider(name: &str) -> Provider {
        use banlieue_api::banlieue::{
            LAMBDA_MICROVM_NETWORK_CONNECTOR_ARN_KEY, LambdaMicrovmsConnection,
        };
        let caps = ProviderCapabilities {
            instance_sizes: vec![size_of("c", "2048")],
            network_classes: vec![NetworkClassMapping {
                name: "prod".into(),
                target: Some(BTreeMap::from([(
                    LAMBDA_MICROVM_NETWORK_CONNECTOR_ARN_KEY.to_string(),
                    LAMBDA_CONNECTOR.to_string(),
                )])),
                ..Default::default()
            }],
            ..Default::default()
        };
        let fds = vec![fd(LAMBDA_REGION, BTreeMap::new(), &[], &["prod"], &[])];
        let mut p = provider(name, BTreeMap::new(), fds, caps);
        p.spec.provider_class_ref.name = "lambda-microvms".into();
        p.spec.connection.endpoint = "https://lambda.ca-central-1.amazonaws.com".into();
        p.spec.connection.credentials_ref = None;
        p.spec.connection.lambda_microvms = Some(LambdaMicrovmsConnection {
            region: LAMBDA_REGION.into(),
            role_arn: "arn:aws:iam::111122223333:role/banlieue-lmvm".into(),
            architecture: Architecture::Arm64,
            sts_endpoint: None,
            service_quotas_endpoint: None,
            execution_role_arn: None,
            kms_key_arn: None,
            idle_policy: None,
            extra_tags: BTreeMap::new(),
            publisher: None,
        });
        p
    }

    /// An arm64 build-context image, ready on `providers`.
    fn lambda_image(providers: &[&str]) -> VMImage {
        let mut img = image_ready_on(providers);
        img.spec.architecture = Architecture::Arm64;
        img.spec.sources.push(ImageSource {
            provider_class: "lambda-microvms".into(),
            kind: ImageSourceKind::BuildContext,
            reference: "registry.internal:5000/ctx@sha256:0123".into(),
            import_from: None,
            checksum: None,
            microvm: None,
        });
        img
    }

    #[test]
    fn lambda_takes_a_vm_in_its_region_without_storage_classes() {
        let v = vm("sb-01", "ns", BTreeMap::new());
        let d = schedule(
            &v,
            &gold_prod_class(),
            &lambda_image(&["lm1"]),
            &[lambda_provider("lm1")],
            &[],
            &[],
        )
        .expect("scheduled");
        assert_eq!(d.provider_class, "lambda-microvms");
        assert_eq!(d.failure_domain_name, LAMBDA_REGION);
    }

    #[test]
    fn lambda_is_a_cloud_class_so_no_instance_sizes_means_nothing_runs() {
        let v = vm("sb-01", "ns", BTreeMap::new());
        let mut p = lambda_provider("lm1");
        p.spec.capabilities.instance_sizes.clear();
        let err = schedule(
            &v,
            &gold_prod_class(),
            &lambda_image(&["lm1"]),
            &[p],
            &[],
            &[],
        )
        .unwrap_err();
        assert_eq!(err, ScheduleError::InstanceSizeUnmapped("c".into()));
    }

    /// The sole cause, named with the field and the class.
    fn lambda_refusal(cls: &VMClass, img: &VMImage) -> String {
        let v = vm("sb-01", "ns", BTreeMap::new());
        let err = schedule(&v, cls, img, &[lambda_provider("lm1")], &[], &[]).unwrap_err();
        assert_eq!(err.reason(), reasons::LAMBDA_MICROVMS_REFUSED, "{err}");
        let message = err.to_string();
        assert!(message.contains("lambda-microvms"), "{message}");
        message
    }

    #[test]
    fn lambda_refuses_a_tpm_class_by_name() {
        let message = lambda_refusal(&tpm_class(), &lambda_image(&["lm1"]));
        assert!(message.contains("tpmEnabled"), "{message}");
    }

    #[test]
    fn lambda_refuses_an_image_of_another_architecture() {
        let mut img = lambda_image(&["lm1"]);
        img.spec.architecture = Architecture::Amd64;
        let message = lambda_refusal(&gold_prod_class(), &img);
        assert!(message.contains("architecture"), "{message}");
    }

    #[test]
    fn lambda_refuses_a_class_over_its_sizes_peak() {
        let mut cls = gold_prod_class();
        cls.spec.hardware.cpus = 5;
        let message = lambda_refusal(&cls, &lambda_image(&["lm1"]));
        assert!(message.contains("cpus"), "{message}");
    }

    #[test]
    fn a_tpm_class_skips_lambda_for_a_provider_that_has_a_vtpm() {
        let v = vm("sb-01", "ns", BTreeMap::new());
        let mut vsphere = gold_prod_provider("vc1");
        vsphere.status.as_mut().unwrap().failure_domains[0]
            .attributes
            .features
            .push("vtpm".into());
        let d = schedule(
            &v,
            &tpm_class(),
            &lambda_image(&["lm1", "vc1"]),
            &[lambda_provider("lm1"), vsphere],
            &[],
            &[],
        )
        .expect("scheduled");
        assert_eq!(d.provider_name, "vc1");
    }

    /// The region's baseline-memory headroom, net of every MicroVM running:
    /// only placed and unprovisioned VMs on the Provider are subtracted, each
    /// at its mapped size, never at its class's memory.
    #[test]
    fn lambda_judges_baseline_memory_headroom_at_the_mapped_size() {
        let cls = gold_prod_class();
        let v = vm("sb-03", "ns", BTreeMap::new());
        let mut p = lambda_provider("lm1");
        p.status.as_mut().unwrap().failure_domains[0]
            .attributes
            .capacity = Some(FailureDomainCapacity {
            memory_available_mi_b: Some(4096),
            ..Default::default()
        });
        let in_flight = scheduled_vm("sb-01", "ns", BTreeMap::new(), "lm1", LAMBDA_REGION);
        schedule(
            &v,
            &cls,
            &lambda_image(&["lm1"]),
            std::slice::from_ref(&p),
            std::slice::from_ref(&in_flight),
            std::slice::from_ref(&cls),
        )
        .expect("2048 in flight and 2048 new fit 4096");

        let second = scheduled_vm("sb-02", "ns", BTreeMap::new(), "lm1", LAMBDA_REGION);
        let err = schedule(
            &v,
            &cls,
            &lambda_image(&["lm1"]),
            &[p],
            &[in_flight, second],
            std::slice::from_ref(&cls),
        )
        .unwrap_err();
        assert!(err.to_string().contains("baseline memory"), "{err}");
    }

    // --- domain_verdicts: what a pool reports per domain (ADR-0182) --------

    /// Three single-domain hosts `a`, `b`, `c`, each labelled `host=<name>`,
    /// with the fixture class's `gold`/`prod` and the image ready on all.
    fn three_single_domain_hosts() -> (VMClass, VMImage, Vec<Provider>) {
        let cls = gold_prod_class();
        let img = image_ready_on(&["a", "b", "c"]);
        let providers = ["a", "b", "c"]
            .iter()
            .map(|h| {
                provider(
                    h,
                    lbls([("host", h)]),
                    vec![fd(h, lbls([("host", h)]), &["gold"], &["prod"], &[])],
                    caps_with(
                        &[("gold", "datastore", "ds")],
                        &[("prod", "portGroup", "pg")],
                    ),
                )
            })
            .collect();
        (cls, img, providers)
    }

    /// A probe member of pool `p`: what the pool would create next.
    fn probe(placement: PlacementSpec) -> VirtualMachine {
        let mut v = vm_with_placement("p-", "team", lbls([(LABEL_POOL, "p")]), placement);
        v.metadata.name = None;
        v.metadata.generate_name = Some("p-".into());
        v
    }

    fn member_on(name: &str, pool: &str, host: &str) -> VirtualMachine {
        scheduled_vm(name, "team", lbls([(LABEL_POOL, pool)]), host, host)
    }

    /// The live case: three hosts selected, one with 45 GiB free of 432
    /// behind a 10 % reserve, a 10 GiB disk. The pool's members went to the
    /// other two and nothing said why.
    #[test]
    fn a_domain_out_of_measured_disk_is_reported_excluded_with_the_reason() {
        let (cls, img, mut providers) = three_single_domain_hosts();
        providers[1].status.as_mut().unwrap().failure_domains[0]
            .attributes
            .capacity = Some(measured(Some(1 << 20), Some(432), Some(45), false));
        let members = vec![
            member_on("p-1", "p", "a"),
            member_on("p-2", "p", "a"),
            member_on("p-3", "p", "c"),
        ];
        let got = domain_verdicts(
            &probe(PlacementSpec::default()),
            &cls,
            &img,
            &providers,
            &members,
            std::slice::from_ref(&cls),
        );
        let summary: Vec<(&str, u32, bool)> = got
            .iter()
            .map(|d| (d.name.as_str(), d.members, d.schedulable))
            .collect();
        assert_eq!(
            summary,
            vec![("a", 2, true), ("b", 0, false), ("c", 1, true)]
        );
        let msg = got[1].message.as_deref().expect("a reason");
        assert!(
            msg.starts_with("insufficient capacity: storage class 'gold'"),
            "the provider/domain prefix is dropped: {msg}"
        );
        assert!(got[0].message.is_none() && got[2].message.is_none());
    }

    #[test]
    fn only_domains_the_placement_selects_are_listed() {
        let (cls, img, providers) = three_single_domain_hosts();
        let placement = PlacementSpec {
            failure_domain_selector: Some(LabelSelector {
                match_labels: BTreeMap::new(),
                match_expressions: vec![banlieue_api::common::LabelSelectorRequirement {
                    key: "host".into(),
                    operator: banlieue_api::common::LabelSelectorOperator::In,
                    values: vec!["a".into(), "b".into()],
                }],
            }),
            ..PlacementSpec::default()
        };
        let got = domain_verdicts(
            &probe(placement),
            &cls,
            &img,
            &providers,
            &[],
            std::slice::from_ref(&cls),
        );
        let names: Vec<&str> = got.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b"]);
    }

    #[test]
    fn only_this_pools_live_members_are_counted() {
        let (cls, img, providers) = three_single_domain_hosts();
        let mut leaving = member_on("p-gone", "p", "a");
        leaving.metadata.deletion_timestamp =
            Some(k8s_openapi::apimachinery::pkg::apis::meta::v1::Time(
                k8s_openapi::jiff::Timestamp::now(),
            ));
        let others = vec![
            member_on("p-1", "p", "a"),
            member_on("q-1", "q", "a"),
            scheduled_vm("loose", "team", BTreeMap::new(), "a", "a"),
            leaving,
        ];
        let got = domain_verdicts(
            &probe(PlacementSpec::default()),
            &cls,
            &img,
            &providers,
            &others,
            std::slice::from_ref(&cls),
        );
        assert_eq!(got[0].name, "a");
        assert_eq!(got[0].members, 1);
    }

    #[test]
    fn a_cordoned_host_is_reported_excluded() {
        let (cls, img, mut providers) = three_single_domain_hosts();
        providers[2]
            .metadata
            .labels
            .get_or_insert_with(BTreeMap::new)
            .insert(LABEL_UNSCHEDULABLE.into(), "true".into());
        let got = domain_verdicts(
            &probe(PlacementSpec::default()),
            &cls,
            &img,
            &providers,
            &[],
            std::slice::from_ref(&cls),
        );
        assert!(!got[2].schedulable);
        assert!(
            got[2]
                .message
                .as_deref()
                .is_some_and(|m| m.contains("cordoned")),
            "{:?}",
            got[2].message
        );
        assert!(got[0].schedulable && got[1].schedulable);
    }

    #[test]
    fn a_domain_whose_image_is_not_ready_is_reported_excluded() {
        let (cls, _, providers) = three_single_domain_hosts();
        let img = image_ready_on(&["a", "c"]);
        let got = domain_verdicts(
            &probe(PlacementSpec::default()),
            &cls,
            &img,
            &providers,
            &[],
            std::slice::from_ref(&cls),
        );
        assert!(!got[1].schedulable);
        assert!(got[1].message.is_some());
    }

    #[test]
    fn verdicts_are_sorted_by_provider_then_domain() {
        let (cls, img, mut providers) = three_single_domain_hosts();
        providers.reverse();
        let got = domain_verdicts(
            &probe(PlacementSpec::default()),
            &cls,
            &img,
            &providers,
            &[],
            std::slice::from_ref(&cls),
        );
        let names: Vec<&str> = got.iter().map(|d| d.provider.as_str()).collect();
        assert_eq!(names, vec!["a", "b", "c"]);
    }

    // --- Filter: Mac Dedicated Hosts (ADR-0196 Decisions 1 and 5) -----------

    /// The zone a Mac fixture's first failure domain stands for.
    const MAC_ZONE_A: &str = "ca-central-1a";
    /// The zone a Mac fixture's second failure domain stands for.
    const MAC_ZONE_B: &str = "ca-central-1b";

    /// A macOS image ready on `aws1`.
    fn macos_image() -> VMImage {
        let mut img = image_ready_on(&["aws1"]);
        img.spec.os_family = OsFamily::Macos;
        img.spec.architecture = Architecture::Arm64;
        img
    }

    /// What the EC2 provider publishes for class `c` mapped to a Mac type:
    /// offered, no NitroTPM, in neither Linux architecture list (`arm64_mac`
    /// is neither), and listed in `macVmClasses`.
    const EC2_RAW_MAC: [(&str, Option<&str>); 5] = [
        ("vmClasses", Some("c")),
        ("tpmVmClasses", Some("")),
        ("amd64VmClasses", Some("")),
        ("arm64VmClasses", Some("")),
        ("macVmClasses", Some("c")),
    ];

    /// An `ec2` Provider `aws1` whose class `c` is a Mac in every zone. Each
    /// zone publishes `macHosts` with its own `free` and the shared
    /// `allocatable`, and zero vCPUs of quota headroom, so any charge of a
    /// Mac to `capacity.cpus` would refuse it.
    fn ec2_mac(zones: &[(&str, u32)], allocatable: u32) -> Provider {
        let names: Vec<&str> = zones.iter().map(|(z, _)| *z).collect();
        let mut p = ec2_provider(
            "aws1",
            &names,
            vec![size_of("c", "mac2.metal")],
            &EC2_RAW_MAC,
        );
        let fds = &mut p.status.as_mut().expect("status").failure_domains;
        for (f, (_, free)) in fds.iter_mut().zip(zones) {
            f.attributes.capacity = Some(FailureDomainCapacity {
                cpus: Some(0),
                mac_hosts: Some(banlieue_api::banlieue::MacHostCapacity {
                    free: *free,
                    allocatable,
                }),
                ..FailureDomainCapacity::default()
            });
        }
        p
    }

    /// A VM of class `c` scheduled on `aws1` in `zone`, provisioned or not.
    fn on_aws(name: &str, zone: &str, provisioned: bool) -> VirtualMachine {
        let mut v = scheduled_vm(name, "ns", BTreeMap::new(), "aws1", &format!("aws1-{zone}"));
        if let Some(status) = v.status.as_mut() {
            status.initialization.provisioned = Some(provisioned);
        }
        v
    }

    #[test]
    fn a_macos_image_lands_on_a_mac_class_with_a_free_host() {
        let v = vm("mac-01", "ns", BTreeMap::new());
        let cls = gold_prod_class();
        let d = schedule(
            &v,
            &cls,
            &macos_image(),
            &[ec2_mac(&[(MAC_ZONE_A, 1)], 0)],
            &[],
            std::slice::from_ref(&cls),
        )
        .expect("scheduled");
        assert_eq!(d.failure_domain_name, "aws1-ca-central-1a");
    }

    /// A macOS image goes only to a class the zone lists in `macVmClasses`:
    /// the Mac list stands in for the Linux architecture lists, which never
    /// name a Mac type.
    #[test]
    fn a_macos_image_is_refused_on_a_class_that_is_not_a_mac() {
        let v = vm("mac-01", "ns", BTreeMap::new());
        for mac_classes in ["", "other", "cc, c2"] {
            let p = ec2_provider(
                "aws1",
                &[MAC_ZONE_A],
                vec![size_of("c", "m7i.large")],
                &[
                    ("vmClasses", Some("c")),
                    ("amd64VmClasses", Some("c")),
                    ("arm64VmClasses", Some("")),
                    ("macVmClasses", Some(mac_classes)),
                ],
            );
            let err = schedule(&v, &gold_prod_class(), &macos_image(), &[p], &[], &[]).unwrap_err();
            assert_eq!(
                err,
                ScheduleError::MacTypeRequired("c".into()),
                "macVmClasses {mac_classes:?}"
            );
            assert_eq!(err.reason(), reasons::MAC_TYPE_REQUIRED);
            assert_eq!(err.reason(), "MacTypeRequired");
        }
    }

    /// A Mac is never assumed: an unpublished or malformed `macVmClasses`
    /// refuses a macOS image, as an unpublished `tpmVmClasses` refuses a TPM.
    #[test]
    fn a_macos_image_is_refused_where_mac_vm_classes_is_unpublished_or_malformed() {
        let v = vm("mac-01", "ns", BTreeMap::new());
        for mac_classes in [None, Some("c,,d"), Some("c, Mac!"), Some(",c")] {
            let p = ec2_provider(
                "aws1",
                &[MAC_ZONE_A],
                vec![size_of("c", "mac2.metal")],
                &[("vmClasses", Some("c")), ("macVmClasses", mac_classes)],
            );
            let err = schedule(
                &v,
                &gold_prod_class(),
                &macos_image(),
                std::slice::from_ref(&p),
                &[],
                &[],
            )
            .unwrap_err();
            assert_eq!(
                err,
                ScheduleError::MacTypeRequired("c".into()),
                "macVmClasses {mac_classes:?}"
            );
            assert!(err.to_string().contains("macVmClasses"), "{err}");
        }
    }

    /// Any image but macOS never lands on a Mac class, and is refused with
    /// its own reason before the architecture lists are read.
    #[test]
    fn a_non_macos_image_is_never_placed_on_a_mac_class() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let cls = gold_prod_class();
        for family in [OsFamily::Linux, OsFamily::Windows, OsFamily::Other] {
            let mut img = image_ready_on(&["aws1"]);
            img.spec.os_family = family.clone();
            let err = schedule(
                &v,
                &cls,
                &img,
                &[ec2_mac(&[(MAC_ZONE_A, 1)], 1)],
                &[],
                std::slice::from_ref(&cls),
            )
            .unwrap_err();
            assert_eq!(
                err,
                ScheduleError::MacImageRequired("c".into()),
                "{family:?}"
            );
            assert_eq!(err.reason(), reasons::MAC_IMAGE_REQUIRED);
            assert_eq!(err.reason(), "MacImageRequired");
        }
    }

    /// A Linux image is not filtered by a `macVmClasses` that omits its
    /// class, nor by one the provider did not publish.
    #[test]
    fn a_linux_image_is_untouched_where_its_class_is_not_a_mac() {
        let v = vm("db-01", "ns", BTreeMap::new());
        let img = image_ready_on(&["aws1"]);
        let mut p = ec2_default(&[MAC_ZONE_A]);
        p.status.as_mut().unwrap().failure_domains[0]
            .attributes
            .raw
            .insert("macVmClasses".into(), "other".into());
        schedule(&v, &gold_prod_class(), &img, &[p], &[], &[]).expect("not a Mac class");
        schedule(
            &v,
            &gold_prod_class(),
            &img,
            &[ec2_default(&[MAC_ZONE_A])],
            &[],
            &[],
        )
        .expect("unpublished list filters a Linux image on nothing");
    }

    /// A `tpmEnabled` class on a Mac type is refused: the type is absent
    /// from `tpmVmClasses` (ADR-0196 Decision 1).
    #[test]
    fn a_tpm_class_on_a_mac_type_is_nitro_tpm_unsupported() {
        let v = vm("mac-01", "ns", BTreeMap::new());
        let cls = tpm_class();
        let err = schedule(
            &v,
            &cls,
            &macos_image(),
            &[ec2_mac(&[(MAC_ZONE_A, 1)], 1)],
            &[],
            std::slice::from_ref(&cls),
        )
        .unwrap_err();
        assert_eq!(err, ScheduleError::NitroTpmUnsupported("c".into()));
        assert_eq!(err.reason(), reasons::NITRO_TPM_UNSUPPORTED);
    }

    /// A Mac's vCPUs are never charged to `capacity.cpus`: the fixture
    /// publishes zero vCPUs of headroom and the Mac still fits on a host.
    #[test]
    fn a_mac_vm_is_not_charged_against_vcpu_quota() {
        let v = vm("mac-01", "ns", BTreeMap::new());
        let cls = gold_prod_class();
        schedule(
            &v,
            &cls,
            &macos_image(),
            &[ec2_mac(&[(MAC_ZONE_A, 0)], 1)],
            &[],
            std::slice::from_ref(&cls),
        )
        .expect("a host to allocate, whatever the vCPU headroom");
    }

    /// Nor do in-flight Macs take vCPU quota from a Linux VM of another
    /// class on the same Provider.
    #[test]
    fn in_flight_macs_do_not_take_vcpu_quota_from_linux_vms() {
        let mac_cls = gold_prod_class();
        let mut linux_cls = gold_prod_class();
        linux_cls.metadata.name = Some("l".into());
        let mut p = ec2_provider(
            "aws1",
            &[MAC_ZONE_A],
            vec![size_of("c", "mac2.metal"), size_of("l", "m7i.large")],
            &[
                ("vmClasses", Some("c,l")),
                ("tpmVmClasses", Some("")),
                ("amd64VmClasses", Some("l")),
                ("arm64VmClasses", Some("")),
                ("macVmClasses", Some("c")),
            ],
        );
        p.status.as_mut().unwrap().failure_domains[0]
            .attributes
            .capacity = Some(FailureDomainCapacity {
            cpus: Some(2),
            mac_hosts: Some(banlieue_api::banlieue::MacHostCapacity {
                free: 1,
                allocatable: 1,
            }),
            ..FailureDomainCapacity::default()
        });
        let mut v = vm("db-01", "ns", BTreeMap::new());
        v.spec.class_ref.name = "l".into();
        let in_flight_macs = vec![on_aws("mac-a", MAC_ZONE_A, false)];
        schedule(
            &v,
            &linux_cls,
            &image_ready_on(&["aws1"]),
            std::slice::from_ref(&p),
            &in_flight_macs,
            &[mac_cls.clone(), linux_cls.clone()],
        )
        .expect("the in-flight Mac's 2 vCPUs are not charged to the quota");

        let mut in_flight_linux = on_aws("db-00", MAC_ZONE_A, false);
        in_flight_linux.spec.class_ref.name = "l".into();
        let err = schedule(
            &v,
            &linux_cls,
            &image_ready_on(&["aws1"]),
            std::slice::from_ref(&p),
            std::slice::from_ref(&in_flight_linux),
            &[mac_cls, linux_cls.clone()],
        )
        .unwrap_err();
        assert!(err.to_string().contains("quota headroom 2"), "{err}");
    }

    /// With no free host anywhere, a host that may still be allocated is
    /// enough.
    #[test]
    fn an_allocatable_host_is_enough_without_a_free_one() {
        let v = vm("mac-01", "ns", BTreeMap::new());
        let cls = gold_prod_class();
        schedule(
            &v,
            &cls,
            &macos_image(),
            &[ec2_mac(&[(MAC_ZONE_A, 0), (MAC_ZONE_B, 0)], 1)],
            &[],
            std::slice::from_ref(&cls),
        )
        .expect("one host may be allocated");
    }

    /// Neither free nor allocatable anywhere: the VM stays unscheduled with
    /// `MacHostLimitReached`, and the message counts the hosts from the
    /// Provider's `DedicatedHosts` condition.
    #[test]
    fn no_free_or_allocatable_host_is_mac_host_limit_reached() {
        let v = vm("mac-01", "ns", BTreeMap::new());
        let cls = gold_prod_class();
        let mut p = ec2_mac(&[(MAC_ZONE_A, 0), (MAC_ZONE_B, 0)], 0);
        p.status.as_mut().unwrap().conditions.push(
            k8s_openapi::apimachinery::pkg::apis::meta::v1::Condition {
                type_: "DedicatedHosts".into(),
                status: "True".into(),
                reason: "HostsHeld".into(),
                message: "2 of maxHosts 2 held: 1 in use, 0 empty, 1 scrubbing".into(),
                last_transition_time: time("2026-12-01T00:00:00Z"),
                observed_generation: Some(1),
            },
        );
        let existing = vec![on_aws("mac-a", MAC_ZONE_A, true)];
        let err = schedule(
            &v,
            &cls,
            &macos_image(),
            std::slice::from_ref(&p),
            &existing,
            std::slice::from_ref(&cls),
        )
        .unwrap_err();
        assert_eq!(err.reason(), reasons::MAC_HOST_LIMIT_REACHED);
        assert_eq!(err.reason(), "MacHostLimitReached");
        let msg = err.to_string();
        assert!(msg.contains("aws1"), "{msg}");
        assert!(msg.contains("1 in use"), "{msg}");
        assert!(msg.contains("1 scrubbing"), "{msg}");
        assert!(msg.contains("1 Mac VM placed"), "{msg}");
        assert!(msg.contains("allocatable 0"), "{msg}");
    }

    /// Without the condition, the message still says what the scheduler
    /// counts itself.
    #[test]
    fn mac_host_limit_reached_without_the_hosts_condition_counts_placed_macs() {
        let v = vm("mac-01", "ns", BTreeMap::new());
        let cls = gold_prod_class();
        let existing = vec![
            on_aws("mac-a", MAC_ZONE_A, true),
            on_aws("mac-b", MAC_ZONE_A, false),
        ];
        let err = schedule(
            &v,
            &cls,
            &macos_image(),
            &[ec2_mac(&[(MAC_ZONE_A, 0)], 0)],
            &existing,
            std::slice::from_ref(&cls),
        )
        .unwrap_err();
        let ScheduleError::MacHostLimitReached(msg) = &err else {
            panic!("expected MacHostLimitReached, got {err:?}");
        };
        assert!(msg.contains("2 Mac VMs placed"), "{msg}");
        assert!(msg.contains("1 not yet provisioned"), "{msg}");
    }

    /// `allocatable` is the Provider's, repeated in every zone: an in-flight
    /// Mac that found no free host in its zone has taken it, in whichever
    /// zone it went, so two zones cannot together allocate twice.
    #[test]
    fn allocatable_is_shared_across_zones_and_counted_once() {
        let v = vm("mac-02", "ns", BTreeMap::new());
        let cls = gold_prod_class();
        let p = ec2_mac(&[(MAC_ZONE_A, 0), (MAC_ZONE_B, 0)], 1);
        let in_flight = vec![on_aws("mac-01", MAC_ZONE_A, false)];
        let err = schedule(
            &v,
            &cls,
            &macos_image(),
            std::slice::from_ref(&p),
            &in_flight,
            std::slice::from_ref(&cls),
        )
        .unwrap_err();
        assert_eq!(err.reason(), reasons::MAC_HOST_LIMIT_REACHED, "{err}");

        // A provisioned Mac already holds its host: the published figures
        // count it, so it is not subtracted again.
        let done = vec![on_aws("mac-01", MAC_ZONE_A, true)];
        schedule(
            &v,
            &cls,
            &macos_image(),
            std::slice::from_ref(&p),
            &done,
            std::slice::from_ref(&cls),
        )
        .expect("the allocatable host is still there");
    }

    /// An in-flight Mac takes a free host in its own zone first, and only
    /// when there is none does it take from the shared `allocatable`.
    #[test]
    fn an_in_flight_mac_takes_its_zones_free_host_before_allocatable() {
        let v = vm("mac-02", "ns", BTreeMap::new());
        let cls = gold_prod_class();
        let p = ec2_mac(&[(MAC_ZONE_A, 1), (MAC_ZONE_B, 0)], 1);
        let in_flight = vec![on_aws("mac-01", MAC_ZONE_A, false)];
        let d = schedule(
            &v,
            &cls,
            &macos_image(),
            std::slice::from_ref(&p),
            &in_flight,
            std::slice::from_ref(&cls),
        )
        .expect("zone a's free host is promised, the allocatable one is not");
        assert!(d.failure_domain_name.starts_with("aws1-"), "{d:?}");

        let p = ec2_mac(&[(MAC_ZONE_A, 1)], 0);
        let err = schedule(
            &v,
            &cls,
            &macos_image(),
            std::slice::from_ref(&p),
            &in_flight,
            std::slice::from_ref(&cls),
        )
        .unwrap_err();
        assert_eq!(err.reason(), reasons::MAC_HOST_LIMIT_REACHED, "{err}");
    }

    /// A zone with a free host wins over spreading: spreading would allocate
    /// a second host while a paid one sits empty.
    #[test]
    fn a_zone_with_a_free_host_is_preferred_over_spreading() {
        let v = vm("mac-09", "ns", BTreeMap::new());
        let cls = gold_prod_class();
        let p = ec2_mac(&[(MAC_ZONE_A, 0), (MAC_ZONE_B, 1)], 1);
        // Zone b is the busier one, so spreading alone would pick zone a.
        let existing: Vec<_> = (0..3)
            .map(|i| on_aws(&format!("mac-0{i}"), MAC_ZONE_B, true))
            .collect();
        let d = schedule(
            &v,
            &cls,
            &macos_image(),
            std::slice::from_ref(&p),
            &existing,
            std::slice::from_ref(&cls),
        )
        .expect("scheduled");
        assert_eq!(d.failure_domain_name, "aws1-ca-central-1b");

        // The free host in zone b is promised to an in-flight Mac: no zone
        // has a free host left, so the spread decides again.
        let mut busy = existing.clone();
        busy.push(on_aws("mac-08", MAC_ZONE_B, false));
        let p = ec2_mac(&[(MAC_ZONE_A, 0), (MAC_ZONE_B, 1)], 2);
        let d = schedule(
            &v,
            &cls,
            &macos_image(),
            std::slice::from_ref(&p),
            &busy,
            std::slice::from_ref(&cls),
        )
        .expect("scheduled");
        assert_eq!(d.failure_domain_name, "aws1-ca-central-1a");
    }

    /// A placed Mac keeps its placement when the hosts run out: the host
    /// limit is about new placements (ADR-0125).
    #[test]
    fn a_placed_mac_keeps_its_zone_at_the_host_limit() {
        let v = on_aws("mac-01", MAC_ZONE_A, true);
        let cls = gold_prod_class();
        let d = schedule(
            &v,
            &cls,
            &macos_image(),
            &[ec2_mac(&[(MAC_ZONE_A, 0)], 0)],
            &[],
            std::slice::from_ref(&cls),
        )
        .expect("kept");
        assert_eq!(d.failure_domain_name, "aws1-ca-central-1a");
    }

    /// A Mac zone that publishes no `macHosts` can host no Mac: an absent
    /// figure is never read as unbounded.
    #[test]
    fn a_mac_zone_without_mac_hosts_takes_no_mac() {
        let v = vm("mac-01", "ns", BTreeMap::new());
        let cls = gold_prod_class();
        let mut p = ec2_mac(&[(MAC_ZONE_A, 1)], 1);
        p.status.as_mut().unwrap().failure_domains[0]
            .attributes
            .capacity = None;
        let err = schedule(
            &v,
            &cls,
            &macos_image(),
            std::slice::from_ref(&p),
            &[],
            std::slice::from_ref(&cls),
        )
        .unwrap_err();
        assert_eq!(err.reason(), reasons::MAC_HOST_LIMIT_REACHED, "{err}");
        assert!(err.to_string().contains("macHosts"), "{err}");
    }

    /// A failure domain the VM's own selector left out was never a
    /// candidate, so it does not hide why the selected one refused.
    #[test]
    fn a_domain_outside_the_selector_does_not_hide_a_nitro_enclaves_refusal() {
        let mut v = vm("enc-01", "ns", BTreeMap::new());
        v.spec.placement.failure_domain_selector = select_domain("picked");
        let mut p = ec2_enclave_provider(
            &["ca-central-1a", "ca-central-1b"],
            &[("enclaveVmClasses", Some(""))],
        );
        mark_domain(&mut p, 0, "picked");
        let err = schedule(
            &v,
            &enclave_class(2, 2048),
            &image_ready_on(&["vc1", "aws1"]),
            &[gold_prod_provider("vc1"), p],
            &[],
            &[],
        )
        .unwrap_err();
        assert_eq!(err, ScheduleError::NitroEnclavesUnsupported("c".into()));
    }

    #[test]
    fn a_domain_outside_the_selector_does_not_hide_an_enclave_image_refusal() {
        let mut v = vm("enc-01", "ns", BTreeMap::new());
        v.spec.placement.failure_domain_selector = select_domain("picked");
        let mut p = ec2_enclave_provider(&["ca-central-1a", "ca-central-1b"], &[]);
        mark_domain(&mut p, 0, "picked");
        let err = schedule(
            &v,
            &gold_prod_class(),
            &enclave_image(&["aws1"]),
            &[p],
            &[],
            &[],
        )
        .unwrap_err();
        assert_eq!(err, ScheduleError::EnclaveImageWithoutEnclave("i".into()));
    }

    /// The same for a reason another backend gives.
    #[test]
    fn a_domain_outside_the_selector_does_not_hide_enclave_unsupported() {
        let mut v = vm("enc-01", "ns", BTreeMap::new());
        v.spec.placement.failure_domain_selector = select_domain("picked");
        let mut picked = gold_prod_provider("vc1");
        mark_domain(&mut picked, 0, "picked");
        let err = schedule(
            &v,
            &enclave_class(2, 2048),
            &image_ready_on(&["vc1", "vc2"]),
            &[picked, gold_prod_provider("vc2")],
            &[],
            &[],
        )
        .unwrap_err();
        assert_eq!(err, ScheduleError::EnclaveUnsupported("c".into()));
    }

    #[test]
    fn a_domain_outside_the_selector_does_not_hide_the_mac_host_limit() {
        let mut v = vm("mac-01", "ns", BTreeMap::new());
        v.spec.placement.failure_domain_selector = select_domain("picked");
        let cls = gold_prod_class();
        let mut p = ec2_mac(&[(MAC_ZONE_A, 0), (MAC_ZONE_B, 1)], 0);
        mark_domain(&mut p, 0, "picked");
        let err = schedule(
            &v,
            &cls,
            &macos_image(),
            std::slice::from_ref(&p),
            &[],
            std::slice::from_ref(&cls),
        )
        .unwrap_err();
        assert_eq!(err.reason(), reasons::MAC_HOST_LIMIT_REACHED, "{err}");
    }

    /// Two selected domains with different reasons stay a mix, whatever the
    /// selector left out.
    #[test]
    fn selected_domains_with_different_reasons_keep_the_compound_message() {
        let mut v = vm("enc-01", "ns", BTreeMap::new());
        v.spec.placement.failure_domain_selector = select_domain("picked");
        let mut aws = ec2_enclave_provider(
            &["ca-central-1a", "ca-central-1b"],
            &[("enclaveVmClasses", Some(""))],
        );
        mark_domain(&mut aws, 0, "picked");
        let mut vc = gold_prod_provider("vc1");
        mark_domain(&mut vc, 0, "picked");
        let err = schedule(
            &v,
            &enclave_class(2, 2048),
            &image_ready_on(&["vc1", "aws1"]),
            &[vc, aws],
            &[],
            &[],
        )
        .unwrap_err();
        assert_eq!(err.reason(), reasons::NO_FAILURE_DOMAIN, "{err}");
    }

    /// A selector that matches no failure domain has no named cause.
    #[test]
    fn a_selector_matching_no_domain_is_no_failure_domain_matched() {
        let mut v = vm("enc-01", "ns", BTreeMap::new());
        v.spec.placement.failure_domain_selector = select_domain("nowhere");
        let err = schedule(
            &v,
            &enclave_class(2, 2048),
            &image_ready_on(&["aws1"]),
            &[ec2_enclave_provider(&["ca-central-1a"], &[])],
            &[],
            &[],
        )
        .unwrap_err();
        assert_eq!(err.reason(), reasons::NO_FAILURE_DOMAIN, "{err}");
        assert!(err.to_string().contains("failureDomainSelector"), "{err}");
    }

    /// A selector for the label [`mark_domain`] sets.
    fn select_domain(value: &str) -> Option<LabelSelector> {
        Some(label_selector(&[("test/domain", value)]))
    }

    /// Labels failure domain `index` of `p`, for [`select_domain`].
    fn mark_domain(p: &mut Provider, index: usize, value: &str) {
        p.status.as_mut().unwrap().failure_domains[index]
            .labels
            .insert("test/domain".into(), value.into());
    }

    /// The host limit in one zone and another reason in the other keep the
    /// compound message, which names both.
    #[test]
    fn a_host_limit_mixed_with_another_reason_keeps_the_compound_message() {
        let v = vm("mac-01", "ns", BTreeMap::new());
        let cls = gold_prod_class();
        let mut p = ec2_mac(&[(MAC_ZONE_A, 0), (MAC_ZONE_B, 1)], 0);
        p.status.as_mut().unwrap().failure_domains[1]
            .attributes
            .available_storage_classes
            .clear();
        let err = schedule(
            &v,
            &cls,
            &macos_image(),
            std::slice::from_ref(&p),
            &[],
            std::slice::from_ref(&cls),
        )
        .unwrap_err();
        let ScheduleError::NoFailureDomainMatched(msg) = &err else {
            panic!("expected NoFailureDomainMatched, got {err:?}");
        };
        assert!(msg.contains("no Dedicated Host"), "{msg}");
        assert!(msg.contains("storage class 'gold'"), "{msg}");
    }

    #[test]
    fn mac_vm_class_lists_parse_strictly() {
        assert_eq!(parse_class_list(""), Some(vec![]));
        assert_eq!(parse_class_list("c"), Some(vec!["c"]));
        assert_eq!(
            parse_class_list("a, b.c,d-e"),
            Some(vec!["a", "b.c", "d-e"])
        );
        assert_eq!(parse_class_list("a,,b"), None);
        assert_eq!(parse_class_list(",a"), None);
        assert_eq!(parse_class_list("A"), None);
        assert_eq!(parse_class_list("a b"), None);
    }
}
