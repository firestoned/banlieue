// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for [`super::super::infra`].

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use banlieue_api::banlieue::{
        ANNOTATION_CREATED_BY, Architecture, BuildArtifactKind, BuildArtifactPhase,
        BuildArtifactStatus, DiskOverride, DiskSpec, GuestAgent, HardwareOverride, HardwareSpec,
        ImagePerProviderStatus, ImageSource, ImageSourceKind, MigrationPolicy,
        NetworkInterfaceOverride, NetworkInterfaceSpec, NetworkSpec, OsFamily, PlacementSpec,
        Provider, ProviderCapabilities, ProviderConnection, ProviderSpec, ResolvedResource,
        SubnetShape, VMClass, VMClassSpec, VMImage, VMImageSpec, VMImageStatus, VirtualMachine,
        VirtualMachineSpec, ZoneImageStatus,
    };
    use banlieue_api::common::{
        DiskProvisioning, Firmware, IpamShape, IpamSource, LocalObjectReference, PowerState,
        StaticIpamConfig,
    };
    use kube::core::ObjectMeta;

    use super::super::*;
    use crate::reconciler::scheduler::Decision;

    fn parent_provider() -> Provider {
        Provider {
            metadata: ObjectMeta {
                name: Some("vc1".into()),
                namespace: Some("banlieue-system".into()),
                ..Default::default()
            },
            spec: ProviderSpec {
                provider_class_ref: LocalObjectReference {
                    name: "vsphere".into(),
                },
                connection: ProviderConnection {
                    endpoint: "https://vcenter.example.com".into(),
                    credentials_ref: Some(LocalObjectReference {
                        name: "vc1-creds".into(),
                    }),
                    ca_bundle: None,
                    insecure_skip_tls_verify: false,
                    azure: None,
                    ec2: None,
                    lambda_microvms: None,
                },
                capabilities: ProviderCapabilities::default(),
                paused: false,
                use_content_library: false,
                failure_domain_name_overrides: Vec::new(),
                attestation: None,
                scheduling: None,
                namespace_selector: None,
            },
            status: None,
        }
    }

    fn parent_vm() -> VirtualMachine {
        VirtualMachine {
            metadata: ObjectMeta {
                name: Some("db-01".into()),
                namespace: Some("banlieue-system".into()),
                uid: Some("uid-abc".into()),
                labels: Some(BTreeMap::from([("app".to_string(), "db-prod".to_string())])),
                generation: Some(2),
                ..Default::default()
            },
            spec: VirtualMachineSpec {
                class_ref: LocalObjectReference {
                    name: "db-prod-large".into(),
                },
                image_ref: LocalObjectReference {
                    name: "ubuntu-22.04-cloudinit".into(),
                },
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

    fn parent_class() -> VMClass {
        VMClass {
            metadata: ObjectMeta {
                name: Some("db-prod-large".into()),
                ..Default::default()
            },
            spec: VMClassSpec {
                hardware: HardwareSpec {
                    cpus: 8,
                    memory_mi_b: 32_768,
                    disks: vec![DiskSpec {
                        name: "os".into(),
                        size_gi_b: 100,
                        storage_class: "gold".into(),
                        provisioning: DiskProvisioning::Thin,
                    }],
                    devices: Vec::new(),
                },
                network: NetworkSpec {
                    interfaces: vec![NetworkInterfaceSpec {
                        name: "eth0".into(),
                        network_class: "prod".into(),
                        ipam: IpamShape::default(),
                        mtu: None,
                    }],
                },
                firmware: Firmware::Efi,
                features: vec![],
                tpm_enabled: false,
                nitro_enclave: None,
            },
        }
    }

    fn parent_image() -> VMImage {
        VMImage {
            metadata: ObjectMeta {
                name: Some("ubuntu-22.04-cloudinit".into()),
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
                per_provider: vec![ImagePerProviderStatus {
                    provider_name: "vc1".into(),
                    provider_namespace: "banlieue-system".into(),
                    ready: true,
                    resolved_ref: Some("[dc1] templates/ubuntu-22.04-cloudinit".into()),
                    reason: None,
                    message: None,
                    zones: vec![],
                    source_digest: None,
                    min_os_disk_size_gib: None,
                    superseded_refs: Vec::new(),
                    ec2: None,
                    lambda_microvms: None,
                }],
                build_artifact: None,
                conditions: vec![],
                observed_generation: None,
                first_boot_sealing: None,
                enclave_measurements: None,
            }),
        }
    }

    fn decision_with_raw(raw: BTreeMap<String, String>) -> Decision {
        Decision {
            provider_name: "vc1".into(),
            provider_namespace: "banlieue-system".into(),
            provider_class: "vsphere".into(),
            failure_domain_name: "vc1-dc1-cluster-a".into(),
            resolved_storage: vec![ResolvedResource {
                class_name: "gold".into(),
                backend_id: "ds-fast-01".into(),
            }],
            resolved_networks: vec![ResolvedResource {
                class_name: "prod".into(),
                backend_id: "vmnet-prod".into(),
            }],
            failure_domain_raw: raw,
            failure_domain_labels: BTreeMap::new(),
        }
    }

    // ----------------------------------------------------------------------

    #[test]
    fn happy_path_populates_every_required_vsphere_field() {
        let m = build(&parent_vm()).expect("ok");

        assert_eq!(m.metadata.name.as_deref(), Some("db-01"));
        assert_eq!(m.metadata.namespace.as_deref(), Some("banlieue-system"));
        assert_eq!(m.spec.datacenter, "dc1");
        assert_eq!(m.spec.cluster, "cluster-a");
        assert_eq!(m.spec.datastore, "ds-fast-01");
        assert_eq!(
            m.spec.template, "templates/ubuntu-22.04-cloudinit",
            "the [dc] display prefix is never handed to the provider"
        );
        assert_eq!(m.spec.num_cpus, 8);
        assert_eq!(m.spec.memory_mi_b, 32_768);
        assert_eq!(m.spec.network.len(), 1);
        assert_eq!(m.spec.network[0].port_group, "vmnet-prod");
        assert_eq!(m.spec.disks.len(), 1);
        assert_eq!(m.spec.disks[0].name, "os");
        assert_eq!(m.spec.disks[0].size_gi_b, 100);
        assert!(!m.spec.tpm_enabled);
    }

    // ---- providerRef.namespace (ADR-0133 Decision 3) ----------------------

    fn raw_dc() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("datacenter".to_string(), "dc1".to_string()),
            ("cluster".to_string(), "cluster-a".to_string()),
        ])
    }

    /// [`build_vsphere_machine`] for `vm` with the default class, image,
    /// provider and `raw_dc()` failure domain, and no user data.
    fn build(vm: &VirtualMachine) -> Result<VSphereMachine, InfraBuildError> {
        build_vsphere_machine(
            vm,
            &parent_class(),
            &parent_image(),
            &decision_with_raw(raw_dc()),
            &parent_provider(),
            None,
        )
    }

    /// A VM and its Provider in one namespace: the reference stays a bare name,
    /// exactly as before ADR-0133, so nothing already placed is rewritten.
    #[test]
    fn a_provider_beside_the_vm_is_referenced_by_name_only() {
        let m = build(&parent_vm()).expect("ok");
        assert_eq!(m.spec.provider_ref.name, "vc1");
        assert_eq!(m.spec.provider_ref.namespace, None);
    }

    /// A shared Provider in the provider namespace: the machine stays beside
    /// its VM and names where the Provider is.
    #[test]
    fn a_provider_in_another_namespace_is_named_with_its_namespace() {
        let mut vm = parent_vm();
        vm.metadata.namespace = Some("team-a".into());
        let m = build(&vm).expect("ok");
        assert_eq!(m.metadata.namespace.as_deref(), Some("team-a"));
        assert_eq!(m.spec.provider_ref.name, "vc1");
        assert_eq!(
            m.spec.provider_ref.namespace.as_deref(),
            Some("banlieue-system")
        );
    }

    /// Everything but the reference stays same-namespace: the owner is the VM.
    #[test]
    fn a_machine_for_a_shared_provider_is_still_owned_by_its_vm() {
        let mut vm = parent_vm();
        vm.metadata.namespace = Some("team-a".into());
        let m = build(&vm).expect("ok");
        let owners = m.metadata.owner_references.expect("owner");
        assert_eq!(owners.len(), 1);
        assert_eq!(owners[0].kind, "VirtualMachine");
        assert_eq!(owners[0].name, "db-01");
    }

    #[test]
    fn tpm_enabled_is_resolved_from_the_vm_class() {
        let mut class = parent_class();
        class.spec.tpm_enabled = true;
        let m = build_vsphere_machine(
            &parent_vm(),
            &class,
            &parent_image(),
            &decision_with_raw(raw_dc()),
            &parent_provider(),
            None,
        )
        .expect("ok");

        assert!(m.spec.tpm_enabled);
    }

    // ---- first-boot sealing (ADR-0088 Decision 5) ------------------------
    //
    // The provider decides what GuestReady waits for from its own spec, so
    // the image's declaration has to travel with the machine; only a vTPM
    // machine can seal (the pairing check refuses the rest before this runs).

    fn sealing_raw() -> BTreeMap<String, String> {
        raw_dc()
    }

    #[test]
    fn vsphere_machine_carries_first_boot_sealing_from_the_image() {
        let mut class = parent_class();
        class.spec.tpm_enabled = true;
        let mut image = parent_image();
        let sealing = banlieue_api::common::FirstBootSealing {
            partitions: vec!["COS_PERSISTENT".to_string()],
            timeout_seconds: 900,
        };
        image.spec.first_boot_sealing = Some(sealing.clone());
        let m = build_vsphere_machine(
            &parent_vm(),
            &class,
            &image,
            &decision_with_raw(sealing_raw()),
            &parent_provider(),
            None,
        )
        .expect("ok");
        assert_eq!(m.spec.first_boot_sealing, Some(sealing));
    }

    #[test]
    fn vsphere_machine_has_no_first_boot_sealing_without_a_declaration_or_a_vtpm() {
        let mut tpm = parent_class();
        tpm.spec.tpm_enabled = true;
        let m = build_vsphere_machine(
            &parent_vm(),
            &tpm,
            &parent_image(),
            &decision_with_raw(sealing_raw()),
            &parent_provider(),
            None,
        )
        .expect("ok");
        assert!(m.spec.first_boot_sealing.is_none(), "nothing declared");

        let mut image = parent_image();
        image.spec.first_boot_sealing = Some(banlieue_api::common::FirstBootSealing::default());
        let m = build_vsphere_machine(
            &parent_vm(),
            &parent_class(),
            &image,
            &decision_with_raw(sealing_raw()),
            &parent_provider(),
            None,
        )
        .expect("ok");
        assert!(
            m.spec.first_boot_sealing.is_none(),
            "no vTPM, nothing to seal to"
        );
    }

    #[test]
    fn owner_reference_is_controller_and_blocks_owner_deletion() {
        let m = build(&parent_vm()).unwrap();
        let owners = m.metadata.owner_references.expect("set");
        assert_eq!(owners.len(), 1);
        assert_eq!(owners[0].kind, "VirtualMachine");
        assert_eq!(owners[0].name, "db-01");
        assert_eq!(owners[0].uid, "uid-abc");
        assert_eq!(owners[0].controller, Some(true));
        assert_eq!(owners[0].block_owner_deletion, Some(true));
    }

    #[test]
    fn missing_datacenter_raw_attribute_errors() {
        let raw = BTreeMap::from([("cluster".to_string(), "cluster-a".to_string())]);
        let err = build_vsphere_machine(
            &parent_vm(),
            &parent_class(),
            &parent_image(),
            &decision_with_raw(raw),
            &parent_provider(),
            None,
        )
        .unwrap_err();
        match err {
            InfraBuildError::MissingFdRaw(fd, attr) => {
                assert_eq!(fd, "vc1-dc1-cluster-a");
                assert_eq!(attr, "datacenter");
            }
            other => panic!("expected MissingFdRaw, got {other:?}"),
        }
    }

    #[test]
    fn missing_cluster_raw_attribute_errors() {
        let raw = BTreeMap::from([("datacenter".to_string(), "dc1".to_string())]);
        let err = build_vsphere_machine(
            &parent_vm(),
            &parent_class(),
            &parent_image(),
            &decision_with_raw(raw),
            &parent_provider(),
            None,
        )
        .unwrap_err();
        assert!(matches!(err, InfraBuildError::MissingFdRaw(_, "cluster")));
    }

    #[test]
    fn missing_image_resolved_ref_errors() {
        let mut img = parent_image();
        if let Some(s) = img.status.as_mut() {
            s.per_provider[0].resolved_ref = None;
        }
        let err = build_vsphere_machine(
            &parent_vm(),
            &parent_class(),
            &img,
            &decision_with_raw(raw_dc()),
            &parent_provider(),
            None,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            InfraBuildError::MissingResolvedImageRef { .. }
        ));
    }

    #[test]
    fn propagates_app_label_and_adds_owned_by_label() {
        let m = build(&parent_vm()).unwrap();
        let labels = m.metadata.labels.expect("labels");
        assert_eq!(labels.get("app").map(String::as_str), Some("db-prod"));
        assert_eq!(
            labels.get("banlieue.io/owned-by").map(String::as_str),
            Some("db-01")
        );
    }

    // ----------------------------------------------------------------------
    // network_overrides -> VSphereNicSpec.ipam (ADR-0024)
    // ----------------------------------------------------------------------

    fn static_override(name: &str, address: &str) -> NetworkInterfaceOverride {
        NetworkInterfaceOverride {
            name: name.to_string(),
            static_: StaticIpamConfig {
                address: address.to_string(),
                prefix: 24,
                gateway: Some("10.0.0.1".to_string()),
                nameservers: vec!["10.0.1.53".to_string()],
                domain: Some("k8s.example.internal".to_string()),
            },
        }
    }

    #[test]
    fn merge_ipam_override_none_returns_class_ipam_unchanged() {
        let class_ipam = IpamShape::default();
        let merged = merge_ipam_override(&class_ipam, None, None);
        assert_eq!(merged.source(), IpamSource::Dhcp);
        assert!(merged.static_.is_none());
        assert!(merged.pool.is_none());
    }

    #[test]
    fn merge_ipam_override_some_replaces_class_ipam_with_static() {
        let class_ipam = IpamShape::default();
        let over = static_override("eth0", "10.0.0.90");
        let merged = merge_ipam_override(&class_ipam, Some(&over.static_), None);
        assert_eq!(merged.source(), IpamSource::Static);
        assert_eq!(merged.static_.as_ref().unwrap().address, "10.0.0.90");
        assert!(merged.pool.is_none());
    }

    // ----------------------------------------------------------------------
    // merge_ipam_override + zone_subnet (ADR-0032)
    // ----------------------------------------------------------------------

    fn override_missing_subnet_fields(address: &str) -> StaticIpamConfig {
        // Only address/prefix set — the exact shape a static-addressing VM
        // needs to supply once gateway/nameservers/domain are zone-derived.
        StaticIpamConfig {
            address: address.to_string(),
            prefix: 24,
            gateway: None,
            nameservers: Vec::new(),
            domain: None,
        }
    }

    fn override_missing_subnet_fields_named(name: &str, address: &str) -> NetworkInterfaceOverride {
        NetworkInterfaceOverride {
            name: name.to_string(),
            static_: override_missing_subnet_fields(address),
        }
    }

    #[test]
    fn merge_ipam_override_fills_gateway_nameservers_domain_from_the_zone_subnet() {
        let class_ipam = IpamShape::default();
        let over = override_missing_subnet_fields("10.0.0.104");
        let zone_subnet = SubnetShape {
            gateway: Some("10.0.0.1".to_string()),
            nameservers: vec!["10.0.0.53".to_string(), "10.0.0.54".to_string()],
            domain: Some("k8s.example.internal".to_string()),
        };
        let merged = merge_ipam_override(&class_ipam, Some(&over), Some(&zone_subnet));
        let static_ = merged.static_.expect("static IPAM present");
        assert_eq!(static_.address, "10.0.0.104");
        assert_eq!(static_.prefix, 24, "prefix always comes from the override");
        assert_eq!(static_.gateway.as_deref(), Some("10.0.0.1"));
        assert_eq!(
            static_.nameservers,
            vec!["10.0.0.53".to_string(), "10.0.0.54".to_string()]
        );
        assert_eq!(static_.domain.as_deref(), Some("k8s.example.internal"));
    }

    #[test]
    fn merge_ipam_override_never_overwrites_an_explicit_per_vm_value() {
        // The VM's own gateway/nameservers/domain win outright, field by
        // field, even when a zone subnet is also available — explicit over
        // implicit.
        let class_ipam = IpamShape::default();
        let over = static_override("eth0", "10.0.0.90"); // full StaticIpamConfig, all fields set
        let zone_subnet = SubnetShape {
            gateway: Some("10.9.9.1".to_string()),
            nameservers: vec!["10.9.9.53".to_string()],
            domain: Some("zone.internal".to_string()),
        };
        let merged = merge_ipam_override(&class_ipam, Some(&over.static_), Some(&zone_subnet));
        let static_ = merged.static_.expect("static IPAM present");
        assert_eq!(static_.gateway.as_deref(), Some("10.0.0.1"));
        assert_eq!(static_.nameservers, vec!["10.0.1.53".to_string()]);
        assert_eq!(static_.domain.as_deref(), Some("k8s.example.internal"));
    }

    #[test]
    fn merge_ipam_override_with_no_zone_subnet_leaves_gaps_empty() {
        // No Provider-side subnet declared for this class/zone at all —
        // falls back to today's behavior (gaps stay empty), not an error.
        let class_ipam = IpamShape::default();
        let over = override_missing_subnet_fields("10.0.0.90");
        let merged = merge_ipam_override(&class_ipam, Some(&over), None);
        let static_ = merged.static_.expect("static IPAM present");
        assert_eq!(static_.gateway, None);
        assert!(static_.nameservers.is_empty());
        assert_eq!(static_.domain, None);
    }

    #[test]
    fn build_vsphere_machine_leaves_ipam_untouched_when_no_override_matches() {
        let m = build(&parent_vm()).unwrap();
        assert_eq!(m.spec.network[0].ipam.source(), IpamSource::Dhcp);
    }

    #[test]
    fn build_vsphere_machine_applies_matching_network_override() {
        let mut vm = parent_vm();
        vm.spec.network_overrides = vec![static_override("eth0", "10.0.0.90")];
        let m = build(&vm).unwrap();
        assert_eq!(m.spec.network[0].ipam.source(), IpamSource::Static);
        assert_eq!(
            m.spec.network[0].ipam.static_.as_ref().unwrap().address,
            "10.0.0.90"
        );
    }

    #[test]
    fn build_vsphere_machine_fills_gateway_from_the_providers_per_zone_subnet() {
        // End-to-end version of merge_ipam_override_fills_gateway_..._from_the_zone_subnet:
        // a Provider declaring a per-zone subnet for the "prod" networkClass
        // (ADR-0032) fills in what the VM's own override left unset, with
        // no VMClass change and no extra VirtualMachine field.
        let mut provider = parent_provider();
        provider.spec.capabilities.network_classes =
            vec![banlieue_api::banlieue::NetworkClassMapping {
                name: "prod".to_string(),
                subnet: Some(SubnetShape {
                    gateway: Some("10.0.0.1".to_string()),
                    nameservers: vec!["10.0.0.53".to_string()],
                    domain: Some("dc1.internal".to_string()),
                }),
                ..Default::default()
            }];
        let mut vm = parent_vm();
        vm.spec.network_overrides = vec![override_missing_subnet_fields_named("eth0", "10.0.0.90")];
        let m = build_vsphere_machine(
            &vm,
            &parent_class(),
            &parent_image(),
            &decision_with_raw(raw_dc()),
            &provider,
            None,
        )
        .unwrap();
        let static_ = m.spec.network[0].ipam.static_.as_ref().unwrap();
        assert_eq!(static_.address, "10.0.0.90");
        assert_eq!(static_.gateway.as_deref(), Some("10.0.0.1"));
        assert_eq!(static_.nameservers, vec!["10.0.0.53".to_string()]);
        assert_eq!(static_.domain.as_deref(), Some("dc1.internal"));
    }

    #[test]
    fn build_vsphere_machine_ignores_override_for_a_different_interface_name() {
        let mut vm = parent_vm();
        vm.spec.network_overrides = vec![static_override("eth9-does-not-exist", "10.0.0.90")];
        let m = build(&vm).unwrap();
        assert_eq!(m.spec.network[0].ipam.source(), IpamSource::Dhcp);
    }

    // ----------------------------------------------------------------------
    // hardware_override (cpus / memoryMiB / disk sizes)
    // ----------------------------------------------------------------------

    /// The class's size with no override, each overridden field alone,
    /// and both: the sizes the scheduler places by and the builders use.
    #[test]
    fn effective_cpus_and_memory_apply_each_override_alone() {
        let class = parent_class();
        assert_eq!(effective_cpus(&class, None), 8);
        assert_eq!(effective_memory_mi_b(&class, None), 32_768);

        let cpus_only = HardwareOverride {
            cpus: Some(2),
            ..HardwareOverride::default()
        };
        assert_eq!(effective_cpus(&class, Some(&cpus_only)), 2);
        assert_eq!(effective_memory_mi_b(&class, Some(&cpus_only)), 32_768);

        let both = HardwareOverride {
            cpus: Some(16),
            memory_mi_b: Some(4096),
            ..HardwareOverride::default()
        };
        assert_eq!(effective_cpus(&class, Some(&both)), 16);
        assert_eq!(effective_memory_mi_b(&class, Some(&both)), 4096);
    }

    #[test]
    fn build_vsphere_machine_uses_class_hardware_when_no_override() {
        let m = build(&parent_vm()).unwrap();
        assert_eq!(m.spec.num_cpus, 8);
        assert_eq!(m.spec.memory_mi_b, 32_768);
        assert_eq!(m.spec.disks[0].size_gi_b, 100);
    }

    #[test]
    fn build_vsphere_machine_applies_cpus_and_memory_override() {
        let mut vm = parent_vm();
        vm.spec.hardware_override = Some(HardwareOverride {
            cpus: Some(16),
            memory_mi_b: Some(65_536),
            disk_overrides: Vec::new(),
        });
        let m = build(&vm).unwrap();
        assert_eq!(m.spec.num_cpus, 16);
        assert_eq!(m.spec.memory_mi_b, 65_536);
        // Disk untouched — no disk_overrides entry.
        assert_eq!(m.spec.disks[0].size_gi_b, 100);
    }

    #[test]
    fn build_vsphere_machine_applies_partial_hardware_override() {
        // Only cpus set — memoryMiB and disks still inherit the class.
        let mut vm = parent_vm();
        vm.spec.hardware_override = Some(HardwareOverride {
            cpus: Some(16),
            memory_mi_b: None,
            disk_overrides: Vec::new(),
        });
        let m = build(&vm).unwrap();
        assert_eq!(m.spec.num_cpus, 16);
        assert_eq!(m.spec.memory_mi_b, 32_768);
    }

    #[test]
    fn build_vsphere_machine_applies_disk_size_override_by_name() {
        let mut vm = parent_vm();
        vm.spec.hardware_override = Some(HardwareOverride {
            cpus: None,
            memory_mi_b: None,
            disk_overrides: vec![DiskOverride {
                name: "os".to_string(),
                size_gi_b: 500,
            }],
        });
        let m = build(&vm).unwrap();
        assert_eq!(m.spec.disks[0].size_gi_b, 500);
    }

    #[test]
    fn build_vsphere_machine_ignores_disk_override_for_a_different_disk_name() {
        let mut vm = parent_vm();
        vm.spec.hardware_override = Some(HardwareOverride {
            cpus: None,
            memory_mi_b: None,
            disk_overrides: vec![DiskOverride {
                name: "data-does-not-exist".to_string(),
                size_gi_b: 500,
            }],
        });
        let m = build(&vm).unwrap();
        assert_eq!(m.spec.disks[0].size_gi_b, 100);
    }

    #[test]
    fn build_vsphere_machine_threads_rendered_user_data() {
        // ADR-0025: the caller (virtualmachine.rs's reconcile()) resolves
        // and renders VirtualMachine.spec.userData's Secret *before*
        // calling build_vsphere_machine, which just inlines whatever
        // content it's given — it never reads a Secret itself.
        let m = build_vsphere_machine(
            &parent_vm(),
            &parent_class(),
            &parent_image(),
            &decision_with_raw(raw_dc()),
            &parent_provider(),
            Some("#cloud-config\nhostname: db-01\n"),
        )
        .unwrap();
        assert_eq!(
            m.spec.user_data.as_deref(),
            Some("#cloud-config\nhostname: db-01\n")
        );
    }

    #[test]
    fn build_vsphere_machine_omits_user_data_when_none_rendered() {
        let m = build(&parent_vm()).unwrap();
        assert!(m.spec.user_data.is_none());
    }

    #[test]
    fn build_vsphere_machine_omits_created_by_when_vm_has_no_annotation() {
        let m = build(&parent_vm()).unwrap();
        assert!(m.spec.created_by.is_none());
    }

    #[test]
    fn build_vsphere_machine_copies_created_by_from_the_vm_annotation() {
        // ADR-0089: the MutatingAdmissionPolicy stamps this annotation at
        // VirtualMachine CREATE; the controller just copies it through.
        let mut vm = parent_vm();
        vm.metadata.annotations = Some(BTreeMap::from([(
            ANNOTATION_CREATED_BY.to_string(),
            "alice".to_string(),
        )]));
        let m = build(&vm).unwrap();
        assert_eq!(m.spec.created_by.as_deref(), Some("alice"));
    }

    #[test]
    fn build_vsphere_machine_defaults_to_powered_on() {
        let m = build(&parent_vm()).unwrap();
        assert_eq!(m.spec.desired_power_state, PowerState::PoweredOn);
    }

    #[test]
    fn build_vsphere_machine_resolves_template_from_per_zone_ref() {
        // Url-kind images have per-zone resolved_ref (no top-level one).
        // resolved_ref is the bare template name; template_folder is the
        // per-zone folder it lives in — never a Job name (found live:
        // using the Job name here made every clone fail template lookup).
        let mut image = parent_image();
        image.status.as_mut().unwrap().per_provider = vec![ImagePerProviderStatus {
            provider_name: "vc1".into(),
            provider_namespace: "banlieue-system".into(),
            ready: true,
            resolved_ref: None,
            reason: None,
            message: None,
            zones: vec![ZoneImageStatus {
                name: "vc1-dc1-cluster-a".into(),
                ready: true,
                resolved_ref: Some("kairos-hadron".into()),
                template_folder: Some("templates/vc1-dc1-cluster-a".into()),
                reason: None,
                message: None,
            }],
            source_digest: None,
            min_os_disk_size_gib: None,
            superseded_refs: Vec::new(),
            ec2: None,
            lambda_microvms: None,
        }];
        let m = build_vsphere_machine(
            &parent_vm(),
            &parent_class(),
            &image,
            &decision_with_raw(raw_dc()),
            &parent_provider(),
            None,
        )
        .unwrap();
        assert_eq!(m.spec.template, "kairos-hadron");
        assert_eq!(
            m.spec.template_folder.as_deref(),
            Some("templates/vc1-dc1-cluster-a")
        );
    }

    fn template_kind_zone_image(top_level: Option<&str>) -> VMImage {
        let mut image = parent_image();
        image.status.as_mut().unwrap().per_provider = vec![ImagePerProviderStatus {
            provider_name: "vc1".into(),
            provider_namespace: "banlieue-system".into(),
            ready: true,
            resolved_ref: top_level.map(str::to_string),
            reason: None,
            message: None,
            zones: vec![ZoneImageStatus {
                name: "vc1-dc1-cluster-a".into(),
                ready: true,
                resolved_ref: Some("my-template".into()),
                template_folder: Some("templates/vc1-dc1-cluster-a".into()),
                reason: None,
                message: None,
            }],
            source_digest: None,
            min_os_disk_size_gib: None,
            superseded_refs: Vec::new(),
            ec2: None,
            lambda_microvms: None,
        }];
        image
    }

    fn build_for(image: &VMImage) -> VSphereMachine {
        build_vsphere_machine(
            &parent_vm(),
            &parent_class(),
            image,
            &decision_with_raw(raw_dc()),
            &parent_provider(),
            None,
        )
        .unwrap()
    }

    #[test]
    fn template_kind_zone_status_yields_bare_name_and_zone_folder() {
        // ADR-0104: a Template-kind image publishes per-zone status like Url.
        let m = build_for(&template_kind_zone_image(None));
        assert_eq!(m.spec.template, "my-template");
        assert_eq!(
            m.spec.template_folder.as_deref(),
            Some("templates/vc1-dc1-cluster-a")
        );
    }

    #[test]
    fn zone_entry_wins_over_a_legacy_decorated_top_level_ref() {
        // A row written by an older provider may still carry the display
        // string at the top level during a rolling upgrade.
        let m = build_for(&template_kind_zone_image(Some("[dc1] my-template")));
        assert_eq!(m.spec.template, "my-template");
        assert_eq!(
            m.spec.template_folder.as_deref(),
            Some("templates/vc1-dc1-cluster-a")
        );
    }

    #[test]
    fn legacy_decorated_ref_with_no_zones_is_stripped_to_the_bare_name() {
        let mut image = parent_image();
        image.status.as_mut().unwrap().per_provider[0].resolved_ref =
            Some("[dc1,dc2] my-template".into());
        let m = build_for(&image);
        assert_eq!(m.spec.template, "my-template");
        assert_eq!(m.spec.template_folder, None);
    }

    #[test]
    fn bare_top_level_ref_is_left_untouched() {
        let mut image = parent_image();
        image.status.as_mut().unwrap().per_provider[0].resolved_ref = Some("my-template".into());
        assert_eq!(build_for(&image).spec.template, "my-template");
    }

    #[test]
    fn build_vsphere_machine_threads_desired_power_state_from_virtual_machine_spec() {
        let mut vm = parent_vm();
        vm.spec.desired_power_state = PowerState::PoweredOff;
        let m = build(&vm).unwrap();
        assert_eq!(m.spec.desired_power_state, PowerState::PoweredOff);
    }

    // ======================================================================
    // build_libvirt_machine (ADR-0050)
    // ======================================================================

    fn libvirt_provider(network_target: (&str, &str)) -> Provider {
        let mut p = parent_provider();
        p.metadata.name = Some("kvm-a".into());
        p.spec.provider_class_ref = LocalObjectReference {
            name: "libvirt".into(),
        };
        p.spec.capabilities = ProviderCapabilities {
            network_classes: vec![banlieue_api::banlieue::NetworkClassMapping {
                name: "prod".into(),
                target: Some(BTreeMap::from([(
                    network_target.0.to_string(),
                    network_target.1.to_string(),
                )])),
                ..Default::default()
            }],
            ..Default::default()
        };
        p
    }

    fn libvirt_decision() -> Decision {
        Decision {
            provider_name: "kvm-a".into(),
            provider_namespace: "banlieue-system".into(),
            provider_class: "libvirt".into(),
            failure_domain_name: "kvm-a-default".into(),
            resolved_storage: vec![ResolvedResource {
                class_name: "gold".into(),
                backend_id: "nvme-pool".into(),
            }],
            resolved_networks: vec![ResolvedResource {
                class_name: "prod".into(),
                backend_id: "default".into(),
            }],
            // libvirt has no datacenter/cluster hierarchy, so `raw` is empty
            // — which is exactly what must NOT be treated as an error here.
            failure_domain_raw: BTreeMap::new(),
            failure_domain_labels: BTreeMap::new(),
        }
    }

    /// The VMImage fixture resolves per-provider; point it at the libvirt
    /// provider and give it a volume name rather than a vCenter template.
    fn libvirt_image(install_mode: banlieue_api::banlieue::InstallMode) -> VMImage {
        let mut img = parent_image();
        img.spec.template = Some(banlieue_api::banlieue::VMImageTemplate {
            install_mode,
            ..Default::default()
        });
        if let Some(status) = img.status.as_mut() {
            status.per_provider = vec![ImagePerProviderStatus {
                provider_name: "kvm-a".into(),
                provider_namespace: "banlieue-system".into(),
                ready: true,
                resolved_ref: Some("kairos-sandbox.img".into()),
                reason: None,
                message: None,
                zones: vec![],
                source_digest: None,
                min_os_disk_size_gib: None,
                superseded_refs: Vec::new(),
                ec2: None,
                lambda_microvms: None,
            }];
        }
        img
    }

    fn build_libvirt(
        vm: &VirtualMachine,
        class: &VMClass,
        image: &VMImage,
        provider: &Provider,
    ) -> Result<banlieue_api::infrastructure::LibvirtMachine, InfraBuildError> {
        build_libvirt_machine(vm, class, image, &libvirt_decision(), provider, None)
    }

    #[test]
    fn libvirt_happy_path_populates_every_required_field() {
        use banlieue_api::banlieue::InstallMode;
        let provider = libvirt_provider(("network", "default"));
        let m = build_libvirt(
            &parent_vm(),
            &parent_class(),
            &libvirt_image(InstallMode::Immediate),
            &provider,
        )
        .expect("ok");

        assert_eq!(m.metadata.name.as_deref(), Some("db-01"));
        assert_eq!(m.metadata.namespace.as_deref(), Some("banlieue-system"));
        assert_eq!(m.spec.provider_ref.name, "kvm-a");
        assert_eq!(m.spec.pool, "nvme-pool");
        assert_eq!(m.spec.failure_domain.as_deref(), Some("kvm-a-default"));
        assert_eq!(m.spec.boot_source.volume, "kairos-sandbox.img");
        assert!(m.spec.provider_id.is_none(), "the provider sets providerID");
        assert!(!m.spec.disks.is_empty());
    }

    /// libvirt failure domains carry no `datacenter`/`cluster` in
    /// `attributes.raw`. The vSphere builder treats their absence as a hard
    /// error; the libvirt builder must not, or nothing ever schedules.
    #[test]
    fn libvirt_does_not_require_datacenter_or_cluster_raw_attributes() {
        use banlieue_api::banlieue::InstallMode;
        let provider = libvirt_provider(("network", "default"));
        assert!(
            build_libvirt(
                &parent_vm(),
                &parent_class(),
                &libvirt_image(InstallMode::Immediate),
                &provider,
            )
            .is_ok(),
            "empty failure_domain_raw must be fine on libvirt"
        );
    }

    /// One libvirt host has one flat domain namespace, but two Kubernetes
    /// namespaces can each hold a `VirtualMachine` called `db-01`. Qualifying
    /// the domain name is what stops the second one silently redefining the
    /// first's domain.
    #[test]
    fn libvirt_domain_name_is_namespace_qualified() {
        use banlieue_api::banlieue::InstallMode;
        let provider = libvirt_provider(("network", "default"));
        let m = build_libvirt(
            &parent_vm(),
            &parent_class(),
            &libvirt_image(InstallMode::Immediate),
            &provider,
        )
        .expect("ok");
        assert_eq!(m.spec.domain_name, "banlieue-system-db-01");
    }

    // ------------------------------------------------------------------
    // Boot source — install mode drives the provisioning shape
    // ------------------------------------------------------------------

    #[test]
    fn libvirt_immediate_image_becomes_a_backing_volume() {
        use banlieue_api::banlieue::InstallMode;
        use banlieue_api::infrastructure::LibvirtBootSourceKind;
        let provider = libvirt_provider(("network", "default"));
        let m = build_libvirt(
            &parent_vm(),
            &parent_class(),
            &libvirt_image(InstallMode::Immediate),
            &provider,
        )
        .expect("ok");
        assert_eq!(
            m.spec.boot_source.kind,
            LibvirtBootSourceKind::BackingVolume
        );
        assert!(!m.spec.boot_source.needs_empty_os_disk());
    }

    /// A Deferred image installs itself per VM — the shape ADR-0040 forces
    /// for TPM sealing, and the one roadmap 17's pool members use.
    #[test]
    fn libvirt_deferred_image_becomes_install_media() {
        use banlieue_api::banlieue::InstallMode;
        use banlieue_api::infrastructure::LibvirtBootSourceKind;
        let provider = libvirt_provider(("network", "default"));
        let m = build_libvirt(
            &parent_vm(),
            &parent_class(),
            &libvirt_image(InstallMode::Deferred),
            &provider,
        )
        .expect("ok");
        assert_eq!(m.spec.boot_source.kind, LibvirtBootSourceKind::InstallMedia);
        assert!(m.spec.boot_source.needs_empty_os_disk());
    }

    /// `Manual` is the documented escape hatch for a build that is not
    /// Kairos-driven, and its mechanics match Deferred (ADR-0040).
    #[test]
    fn libvirt_manual_image_behaves_like_deferred() {
        use banlieue_api::banlieue::InstallMode;
        use banlieue_api::infrastructure::LibvirtBootSourceKind;
        let provider = libvirt_provider(("network", "default"));
        let m = build_libvirt(
            &parent_vm(),
            &parent_class(),
            &libvirt_image(InstallMode::Manual),
            &provider,
        )
        .expect("ok");
        assert_eq!(m.spec.boot_source.kind, LibvirtBootSourceKind::InstallMedia);
    }

    #[test]
    fn libvirt_missing_resolved_image_ref_is_an_error() {
        use banlieue_api::banlieue::InstallMode;
        let provider = libvirt_provider(("network", "default"));
        let mut image = libvirt_image(InstallMode::Immediate);
        if let Some(st) = image.status.as_mut() {
            st.per_provider.clear();
        }
        assert!(matches!(
            build_libvirt(&parent_vm(), &parent_class(), &image, &provider),
            Err(InfraBuildError::MissingResolvedImageRef { .. })
        ));
    }

    // ------------------------------------------------------------------
    // NIC source — the target map's KEY is what distinguishes the two
    // ------------------------------------------------------------------

    /// `Decision.resolved_networks[].backend_id` is the flattened *value* of
    /// the target map, so it cannot say whether `br-prod` is a bridge or a
    /// libvirt network. The builder reads the key back off the Provider's
    /// capabilities, which is the only place it survives.
    #[test]
    fn libvirt_bridge_target_key_yields_a_bridge_nic() {
        use banlieue_api::banlieue::InstallMode;
        use banlieue_api::infrastructure::LibvirtNicSourceKind;
        let provider = libvirt_provider(("bridge", "br0"));
        let m = build_libvirt(
            &parent_vm(),
            &parent_class(),
            &libvirt_image(InstallMode::Immediate),
            &provider,
        )
        .expect("ok");
        assert_eq!(m.spec.network[0].source.kind, LibvirtNicSourceKind::Bridge);
    }

    #[test]
    fn libvirt_network_target_key_yields_a_network_nic() {
        use banlieue_api::banlieue::InstallMode;
        use banlieue_api::infrastructure::LibvirtNicSourceKind;
        let provider = libvirt_provider(("network", "default"));
        let m = build_libvirt(
            &parent_vm(),
            &parent_class(),
            &libvirt_image(InstallMode::Immediate),
            &provider,
        )
        .expect("ok");
        assert_eq!(m.spec.network[0].source.kind, LibvirtNicSourceKind::Network);
        assert_eq!(m.spec.network[0].source.name, "default");
    }

    /// An admin who declared no target at all gets a managed network rather
    /// than a failure: that is what the scheduler's own fallback already
    /// assumes, and a bridge is the more privileged of the two to guess at.
    #[test]
    fn libvirt_unknown_target_key_defaults_to_a_managed_network() {
        use banlieue_api::banlieue::InstallMode;
        use banlieue_api::infrastructure::LibvirtNicSourceKind;
        let mut provider = libvirt_provider(("network", "default"));
        provider.spec.capabilities.network_classes.clear();
        let m = build_libvirt(
            &parent_vm(),
            &parent_class(),
            &libvirt_image(InstallMode::Immediate),
            &provider,
        )
        .expect("ok");
        assert_eq!(m.spec.network[0].source.kind, LibvirtNicSourceKind::Network);
    }

    // ------------------------------------------------------------------
    // Shared resolution behaviour, same as the vSphere builder
    // ------------------------------------------------------------------

    #[test]
    fn libvirt_honours_hardware_overrides() {
        use banlieue_api::banlieue::InstallMode;
        let provider = libvirt_provider(("network", "default"));
        let mut vm = parent_vm();
        vm.spec.hardware_override = Some(HardwareOverride {
            cpus: Some(2),
            memory_mi_b: Some(2048),
            disk_overrides: vec![],
        });
        let m = build_libvirt(
            &vm,
            &parent_class(),
            &libvirt_image(InstallMode::Immediate),
            &provider,
        )
        .expect("ok");
        assert_eq!(m.spec.vcpus, 2);
        assert_eq!(m.spec.memory_mi_b, 2048);
    }

    #[test]
    fn libvirt_carries_firmware_and_tpm_from_the_class() {
        use banlieue_api::banlieue::InstallMode;
        let provider = libvirt_provider(("network", "default"));
        let mut class = parent_class();
        class.spec.firmware = Firmware::Efi;
        class.spec.tpm_enabled = true;
        let m = build_libvirt(
            &parent_vm(),
            &class,
            &libvirt_image(InstallMode::Deferred),
            &provider,
        )
        .expect("ok");
        assert_eq!(m.spec.firmware, Firmware::Efi);
        assert!(m.spec.tpm_enabled);
    }

    #[test]
    fn libvirt_machine_carries_first_boot_sealing_only_with_a_vtpm() {
        use banlieue_api::banlieue::InstallMode;
        let provider = libvirt_provider(("network", "default"));
        let mut image = libvirt_image(InstallMode::Immediate);
        image.spec.first_boot_sealing = Some(banlieue_api::common::FirstBootSealing::default());

        let mut class = parent_class();
        class.spec.tpm_enabled = true;
        let m = build_libvirt(&parent_vm(), &class, &image, &provider).expect("ok");
        assert_eq!(
            m.spec.first_boot_sealing,
            Some(banlieue_api::common::FirstBootSealing::default())
        );

        let m = build_libvirt(&parent_vm(), &parent_class(), &image, &provider).expect("ok");
        assert!(m.spec.first_boot_sealing.is_none());
    }

    #[test]
    fn libvirt_sets_an_owner_reference_back_to_the_vm() {
        use banlieue_api::banlieue::InstallMode;
        let provider = libvirt_provider(("network", "default"));
        let m = build_libvirt(
            &parent_vm(),
            &parent_class(),
            &libvirt_image(InstallMode::Immediate),
            &provider,
        )
        .expect("ok");
        let owners = m.metadata.owner_references.expect("owner refs");
        assert_eq!(owners.len(), 1);
        assert_eq!(owners[0].kind, "VirtualMachine");
        assert_eq!(owners[0].name, "db-01");
        assert_eq!(owners[0].controller, Some(true));
    }

    #[test]
    fn libvirt_carries_rendered_user_data_verbatim() {
        use banlieue_api::banlieue::InstallMode;
        let provider = libvirt_provider(("network", "default"));
        let m = build_libvirt_machine(
            &parent_vm(),
            &parent_class(),
            &libvirt_image(InstallMode::Immediate),
            &libvirt_decision(),
            &provider,
            Some("#cloud-config\nhostname: db-01\n"),
        )
        .expect("ok");
        assert_eq!(
            m.spec.user_data.as_deref(),
            Some("#cloud-config\nhostname: db-01\n")
        );
    }

    // ======================================================================
    // InfraKind dispatch
    // ======================================================================

    #[test]
    fn infra_kind_maps_known_provider_classes() {
        assert_eq!(
            InfraKind::from_provider_class("vsphere"),
            Some(InfraKind::VSphere)
        );
        assert_eq!(
            InfraKind::from_provider_class("libvirt"),
            Some(InfraKind::Libvirt)
        );
    }

    /// A ProviderClass can exist for a backend whose controller-side builder
    /// does not — any future backend. That must be a reportable condition, not
    /// a panic and not a silent no-op that leaves the VM stuck with no infra
    /// CR and no explanation.
    #[test]
    fn infra_kind_is_none_for_an_unbuilt_provider_class() {
        assert_eq!(InfraKind::from_provider_class("hyperv"), None);
        assert_eq!(InfraKind::from_provider_class(""), None);
        assert_eq!(InfraKind::from_provider_class("VSphere"), None);
    }

    /// These strings land in `status.infrastructureRef.kind`, which users and
    /// CAPI both read. They must match the CRD kinds exactly.
    #[test]
    fn infra_kind_names_match_the_crd_kinds() {
        use kube::CustomResourceExt;
        assert_eq!(
            InfraKind::VSphere.kind_name(),
            banlieue_api::infrastructure::VSphereMachine::crd()
                .spec
                .names
                .kind
        );
        assert_eq!(
            InfraKind::Libvirt.kind_name(),
            banlieue_api::infrastructure::LibvirtMachine::crd()
                .spec
                .names
                .kind
        );
    }

    // ======================================================================
    // build_cloud_hypervisor_machine (ADR-0062)
    // ======================================================================

    fn ch_provider() -> Provider {
        let mut p = parent_provider();
        p.metadata.name = Some("ch-a".into());
        p.spec.provider_class_ref = LocalObjectReference {
            name: "cloud-hypervisor".into(),
        };
        p.spec.capabilities = ProviderCapabilities::default();
        p
    }

    /// The scheduler resolves the VMClass's storage and network classes to
    /// backend ids through `Provider.spec.capabilities`. On this backend
    /// those ids are the host's own class names, never paths or bridges.
    fn ch_decision() -> Decision {
        Decision {
            provider_name: "ch-a".into(),
            provider_namespace: "banlieue-system".into(),
            provider_class: "cloud-hypervisor".into(),
            failure_domain_name: "ch-a".into(),
            resolved_storage: vec![ResolvedResource {
                class_name: "gold".into(),
                backend_id: "fast".into(),
            }],
            resolved_networks: vec![ResolvedResource {
                class_name: "prod".into(),
                backend_id: "lan".into(),
            }],
            failure_domain_raw: BTreeMap::new(),
            failure_domain_labels: BTreeMap::new(),
        }
    }

    fn ch_image(install_mode: banlieue_api::banlieue::InstallMode) -> VMImage {
        let mut img = parent_image();
        img.spec.template = Some(banlieue_api::banlieue::VMImageTemplate {
            install_mode,
            ..Default::default()
        });
        if let Some(status) = img.status.as_mut() {
            status.per_provider = vec![ImagePerProviderStatus {
                provider_name: "ch-a".into(),
                provider_namespace: "banlieue-system".into(),
                ready: true,
                resolved_ref: Some("kairos-ubuntu-2404".into()),
                reason: None,
                message: None,
                zones: vec![],
                source_digest: None,
                min_os_disk_size_gib: None,
                superseded_refs: Vec::new(),
                ec2: None,
                lambda_microvms: None,
            }];
        }
        img
    }

    fn build_ch(
        vm: &VirtualMachine,
        class: &VMClass,
        image: &VMImage,
    ) -> Result<banlieue_api::infrastructure::CloudHypervisorMachine, InfraBuildError> {
        build_cloud_hypervisor_machine(vm, class, image, &ch_decision(), &ch_provider(), None)
    }

    /// ADR-0112: the CH machine carries the image's sealing declaration
    /// exactly as the vSphere and libvirt ones do: only with a vTPM.
    #[test]
    fn ch_machine_carries_first_boot_sealing_only_with_a_vtpm() {
        use banlieue_api::banlieue::InstallMode;
        let mut image = ch_image(InstallMode::Immediate);
        image.spec.first_boot_sealing = Some(banlieue_api::common::FirstBootSealing::default());

        let mut class = parent_class();
        class.spec.tpm_enabled = true;
        let m = build_ch(&parent_vm(), &class, &image).expect("ok");
        assert_eq!(
            m.spec.first_boot_sealing,
            Some(banlieue_api::common::FirstBootSealing::default())
        );
        assert!(m.spec.tpm_enabled);

        let m = build_ch(&parent_vm(), &parent_class(), &image).expect("ok");
        assert!(
            m.spec.first_boot_sealing.is_none(),
            "no vTPM, nothing to seal to"
        );
    }

    #[test]
    fn ch_happy_path_populates_every_required_field() {
        use banlieue_api::banlieue::InstallMode;
        let m = build_ch(
            &parent_vm(),
            &parent_class(),
            &ch_image(InstallMode::Immediate),
        )
        .expect("ok");
        assert_eq!(m.metadata.name.as_deref(), Some("db-01"));
        assert_eq!(m.metadata.namespace.as_deref(), Some("banlieue-system"));
        assert_eq!(m.spec.provider_ref.name, "ch-a");
        assert_eq!(m.spec.failure_domain.as_deref(), Some("ch-a"));
        assert_eq!(m.spec.boot_source.image, "kairos-ubuntu-2404");
        assert!(m.spec.provider_id.is_none(), "the provider sets providerID");
        assert_eq!(m.spec.cpus.boot, parent_class().spec.hardware.cpus);
        assert_eq!(m.spec.cpus.max, None);
        assert_eq!(
            m.spec.memory.size_mi_b,
            parent_class().spec.hardware.memory_mi_b
        );
        assert_eq!(m.spec.os_disk_size_gi_b, 100);
    }

    /// Classes resolve to the host's class *names*. A path or a bridge name
    /// never crosses into the cluster (ADR-0062 Decision 4).
    #[test]
    fn ch_storage_and_network_are_host_class_names() {
        use banlieue_api::banlieue::InstallMode;
        let m = build_ch(
            &parent_vm(),
            &parent_class(),
            &ch_image(InstallMode::Immediate),
        )
        .expect("ok");
        assert_eq!(m.spec.storage_class, "fast");
        assert_eq!(m.spec.nics.len(), 1);
        assert_eq!(m.spec.nics[0].name, "eth0");
        assert_eq!(m.spec.nics[0].network_class, "lan");
        assert!(
            m.spec.nics[0].mac_address.is_none(),
            "the provider derives it"
        );
    }

    #[test]
    fn ch_install_mode_picks_the_boot_source_kind() {
        use banlieue_api::banlieue::InstallMode;
        use banlieue_api::infrastructure::ChBootSourceKind;
        for (mode, want) in [
            (InstallMode::Immediate, ChBootSourceKind::Image),
            (InstallMode::Deferred, ChBootSourceKind::InstallMedia),
            (InstallMode::Manual, ChBootSourceKind::InstallMedia),
        ] {
            let m = build_ch(&parent_vm(), &parent_class(), &ch_image(mode)).expect("ok");
            assert_eq!(m.spec.boot_source.kind, want, "{mode:?}");
        }
    }

    #[test]
    fn ch_honours_hardware_and_os_disk_overrides() {
        use banlieue_api::banlieue::InstallMode;
        let mut vm = parent_vm();
        vm.spec.hardware_override = Some(HardwareOverride {
            cpus: Some(2),
            memory_mi_b: Some(2048),
            disk_overrides: vec![DiskOverride {
                name: "os".into(),
                size_gi_b: 150,
            }],
        });
        let m = build_ch(&vm, &parent_class(), &ch_image(InstallMode::Immediate)).expect("ok");
        assert_eq!(m.spec.cpus.boot, 2);
        assert_eq!(m.spec.memory.size_mi_b, 2048);
        assert_eq!(m.spec.os_disk_size_gi_b, 150);
    }

    /// Data disks are not in the first slice of this backend. A class that
    /// asks for one must be told so, not have its disk silently dropped.
    #[test]
    fn ch_rejects_a_class_with_data_disks() {
        use banlieue_api::banlieue::InstallMode;
        let mut class = parent_class();
        let mut extra = class.spec.hardware.disks[0].clone();
        extra.name = "data".into();
        class.spec.hardware.disks.push(extra);
        let err = build_ch(&parent_vm(), &class, &ch_image(InstallMode::Immediate))
            .expect_err("data disks are not supported yet");
        assert!(
            matches!(err, InfraBuildError::Unsupported { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn ch_missing_resolved_image_ref_is_an_error() {
        use banlieue_api::banlieue::InstallMode;
        let mut img = ch_image(InstallMode::Immediate);
        if let Some(s) = img.status.as_mut() {
            s.per_provider.clear();
        }
        assert!(matches!(
            build_ch(&parent_vm(), &parent_class(), &img),
            Err(InfraBuildError::MissingResolvedImageRef { .. })
        ));
    }

    #[test]
    fn ch_carries_tpm_user_data_and_owner_reference() {
        use banlieue_api::banlieue::InstallMode;
        let mut class = parent_class();
        class.spec.tpm_enabled = true;
        let m = build_cloud_hypervisor_machine(
            &parent_vm(),
            &class,
            &ch_image(InstallMode::Deferred),
            &ch_decision(),
            &ch_provider(),
            Some("#cloud-config\nhostname: db-01\n"),
        )
        .expect("ok");
        assert!(m.spec.tpm_enabled);
        assert_eq!(
            m.spec.user_data.as_deref(),
            Some("#cloud-config\nhostname: db-01\n")
        );
        let owners = m.metadata.owner_references.expect("owner refs");
        assert_eq!(owners[0].kind, "VirtualMachine");
        assert_eq!(owners[0].controller, Some(true));
    }

    #[test]
    fn infra_kind_maps_the_cloud_hypervisor_class() {
        assert_eq!(
            InfraKind::from_provider_class("cloud-hypervisor"),
            Some(InfraKind::CloudHypervisor)
        );
        assert_eq!(PROVIDER_CLASS_CLOUD_HYPERVISOR, "cloud-hypervisor");
    }

    #[test]
    fn cloud_hypervisor_kind_name_matches_the_crd() {
        use kube::CustomResourceExt;
        assert_eq!(
            InfraKind::CloudHypervisor.kind_name(),
            banlieue_api::infrastructure::CloudHypervisorMachine::crd()
                .spec
                .names
                .kind
        );
    }

    // ======================================================================
    // build_proxmox_machine (ADR-0075)
    // ======================================================================

    fn pve_provider() -> Provider {
        use banlieue_api::banlieue::{NetworkClassMapping, StorageClassMapping};
        let mut p = parent_provider();
        p.metadata.name = Some("pve-a".into());
        p.spec.provider_class_ref = LocalObjectReference {
            name: "proxmox".into(),
        };
        p.spec.capabilities = ProviderCapabilities {
            storage_classes: vec![
                StorageClassMapping {
                    name: "gold".into(),
                    target: Some(BTreeMap::from([("storage".into(), "ceph-a".into())])),
                    per_zone: vec![],
                },
                StorageClassMapping {
                    name: PROXMOX_SEED_STORAGE_CLASS.into(),
                    target: Some(BTreeMap::from([("storage".into(), "local".into())])),
                    per_zone: vec![],
                },
            ],
            network_classes: vec![NetworkClassMapping {
                name: "prod".into(),
                target: Some(BTreeMap::from([
                    ("bridge".into(), "vmbr1".into()),
                    ("vlan".into(), "30".into()),
                ])),
                ..Default::default()
            }],
            ..Default::default()
        };
        p
    }

    fn pve_decision() -> Decision {
        Decision {
            provider_name: "pve-a".into(),
            provider_namespace: "banlieue-system".into(),
            provider_class: "proxmox".into(),
            failure_domain_name: "pve-a-pve1".into(),
            resolved_storage: vec![ResolvedResource {
                class_name: "gold".into(),
                backend_id: "ceph-a".into(),
            }],
            resolved_networks: vec![ResolvedResource {
                class_name: "prod".into(),
                backend_id: "vmbr1".into(),
            }],
            failure_domain_raw: BTreeMap::from([("node".to_string(), "pve1".to_string())]),
            failure_domain_labels: BTreeMap::new(),
        }
    }

    fn pve_image(resolved_ref: Option<&str>) -> VMImage {
        let mut img = parent_image();
        if let Some(status) = img.status.as_mut() {
            status.per_provider = vec![ImagePerProviderStatus {
                provider_name: "pve-a".into(),
                provider_namespace: "banlieue-system".into(),
                ready: true,
                resolved_ref: resolved_ref.map(str::to_string),
                reason: None,
                message: None,
                zones: vec![],
                source_digest: None,
                min_os_disk_size_gib: None,
                superseded_refs: Vec::new(),
                ec2: None,
                lambda_microvms: None,
            }];
        }
        img
    }

    fn build_pve(
        vm: &VirtualMachine,
        class: &VMClass,
        user_data: Option<&str>,
    ) -> Result<banlieue_api::infrastructure::ProxmoxMachine, InfraBuildError> {
        build_proxmox_machine(
            vm,
            class,
            &pve_image(Some("9000")),
            &pve_decision(),
            &pve_provider(),
            user_data,
        )
    }

    #[test]
    fn pve_happy_path_populates_every_required_field() {
        let m = build_pve(&parent_vm(), &parent_class(), None).expect("ok");
        assert_eq!(m.metadata.name.as_deref(), Some("db-01"));
        assert_eq!(m.metadata.namespace.as_deref(), Some("banlieue-system"));
        assert_eq!(m.spec.provider_ref.name, "pve-a");
        assert_eq!(m.spec.failure_domain.as_deref(), Some("pve-a-pve1"));
        assert_eq!(m.spec.node, "pve1");
        assert_eq!(m.spec.template_vmid, 9000);
        assert_eq!(m.spec.storage, "ceph-a");
        assert_eq!(m.spec.cores, 8);
        assert_eq!(m.spec.sockets, 1);
        assert_eq!(m.spec.memory_mi_b, 32_768);
        assert_eq!(m.spec.os_disk_size_gi_b, 100);
        assert!(m.spec.data_disks.is_empty());
        assert!(m.spec.provider_id.is_none(), "the provider sets providerID");
        m.spec.validate().expect("the built spec must validate");
    }

    #[test]
    fn pve_node_comes_from_the_failure_domain_raw_attribute() {
        let mut d = pve_decision();
        d.failure_domain_raw.clear();
        let e = build_proxmox_machine(
            &parent_vm(),
            &parent_class(),
            &pve_image(Some("9000")),
            &d,
            &pve_provider(),
            None,
        )
        .unwrap_err();
        assert!(matches!(e, InfraBuildError::MissingFdRaw(_, "node")), "{e}");
    }

    /// The template VMID is the VMImage's per-provider `resolvedRef`, as
    /// vSphere's template name is (ADR-0075 Decision 5a).
    #[test]
    fn pve_missing_resolved_ref_is_an_error() {
        let e = build_proxmox_machine(
            &parent_vm(),
            &parent_class(),
            &pve_image(None),
            &pve_decision(),
            &pve_provider(),
            None,
        )
        .unwrap_err();
        assert!(
            matches!(e, InfraBuildError::MissingResolvedImageRef { .. }),
            "{e}"
        );
    }

    #[test]
    fn pve_non_numeric_resolved_ref_is_an_error_naming_it() {
        let e = build_proxmox_machine(
            &parent_vm(),
            &parent_class(),
            &pve_image(Some("ubuntu-template")),
            &pve_decision(),
            &pve_provider(),
            None,
        )
        .unwrap_err();
        assert!(
            matches!(e, InfraBuildError::InvalidTemplateVmid { .. }),
            "{e}"
        );
        assert!(e.to_string().contains("ubuntu-template"), "{e}");
    }

    #[test]
    fn pve_nic_reads_bridge_and_vlan_from_the_network_class_target() {
        let m = build_pve(&parent_vm(), &parent_class(), None).expect("ok");
        assert_eq!(m.spec.nics.len(), 1);
        assert_eq!(m.spec.nics[0].name, "eth0");
        assert_eq!(m.spec.nics[0].bridge, "vmbr1");
        assert_eq!(m.spec.nics[0].vlan, Some(30));
    }

    #[test]
    fn pve_nic_without_a_vlan_key_has_no_tag() {
        let mut p = pve_provider();
        p.spec.capabilities.network_classes[0].target =
            Some(BTreeMap::from([("bridge".into(), "vmbr0".into())]));
        let mut d = pve_decision();
        d.resolved_networks[0].backend_id = "vmbr0".into();
        let m = build_proxmox_machine(
            &parent_vm(),
            &parent_class(),
            &pve_image(Some("9000")),
            &d,
            &p,
            None,
        )
        .expect("ok");
        assert_eq!(m.spec.nics[0].bridge, "vmbr0");
        assert_eq!(m.spec.nics[0].vlan, None);
    }

    #[test]
    fn pve_non_numeric_vlan_is_an_error() {
        let mut p = pve_provider();
        p.spec.capabilities.network_classes[0].target = Some(BTreeMap::from([
            ("bridge".into(), "vmbr0".into()),
            ("vlan".into(), "prod".into()),
        ]));
        let e = build_proxmox_machine(
            &parent_vm(),
            &parent_class(),
            &pve_image(Some("9000")),
            &pve_decision(),
            &p,
            None,
        )
        .unwrap_err();
        assert!(matches!(e, InfraBuildError::InvalidVlan { .. }), "{e}");
    }

    #[test]
    fn pve_extra_class_disks_become_data_disks_on_their_own_storage() {
        let mut class = parent_class();
        class.spec.hardware.disks.push(DiskSpec {
            name: "data".into(),
            size_gi_b: 500,
            storage_class: "gold".into(),
            provisioning: DiskProvisioning::Thin,
        });
        let mut d = pve_decision();
        d.resolved_storage.push(ResolvedResource {
            class_name: "gold".into(),
            backend_id: "ceph-b".into(),
        });
        let m = build_proxmox_machine(
            &parent_vm(),
            &class,
            &pve_image(Some("9000")),
            &d,
            &pve_provider(),
            None,
        )
        .expect("ok");
        assert_eq!(m.spec.data_disks.len(), 1);
        assert_eq!(m.spec.data_disks[0].name, "data");
        assert_eq!(m.spec.data_disks[0].size_gi_b, 500);
        assert_eq!(m.spec.data_disks[0].storage.as_deref(), Some("ceph-b"));
    }

    #[test]
    fn pve_data_disk_on_the_os_storage_leaves_storage_unset() {
        let mut class = parent_class();
        class.spec.hardware.disks.push(DiskSpec {
            name: "data".into(),
            size_gi_b: 50,
            storage_class: "gold".into(),
            provisioning: DiskProvisioning::Thin,
        });
        let mut d = pve_decision();
        d.resolved_storage.push(d.resolved_storage[0].clone());
        let m = build_proxmox_machine(
            &parent_vm(),
            &class,
            &pve_image(Some("9000")),
            &d,
            &pve_provider(),
            None,
        )
        .expect("ok");
        assert_eq!(m.spec.data_disks[0].storage, None);
    }

    #[test]
    fn pve_no_user_data_means_no_seed_storage_is_needed() {
        let mut p = pve_provider();
        p.spec
            .capabilities
            .storage_classes
            .retain(|c| c.name != PROXMOX_SEED_STORAGE_CLASS);
        let m = build_proxmox_machine(
            &parent_vm(),
            &parent_class(),
            &pve_image(Some("9000")),
            &pve_decision(),
            &p,
            None,
        )
        .expect("ok");
        assert_eq!(m.spec.iso_storage, None);
        assert_eq!(m.spec.user_data, None);
    }

    /// ADR-0075 Decision 3: `isoStorage` is set whenever `userData` is, and
    /// comes from the Provider's `seed-iso` storage class.
    #[test]
    fn pve_user_data_carries_the_seed_storage_from_the_provider() {
        let m = build_pve(&parent_vm(), &parent_class(), Some("#cloud-config\n")).expect("ok");
        assert_eq!(m.spec.user_data.as_deref(), Some("#cloud-config\n"));
        assert_eq!(m.spec.iso_storage.as_deref(), Some("local"));
        m.spec.validate().expect("validates");
    }

    #[test]
    fn pve_user_data_without_a_seed_iso_class_is_an_error_naming_the_class() {
        let mut p = pve_provider();
        p.spec
            .capabilities
            .storage_classes
            .retain(|c| c.name != PROXMOX_SEED_STORAGE_CLASS);
        let e = build_proxmox_machine(
            &parent_vm(),
            &parent_class(),
            &pve_image(Some("9000")),
            &pve_decision(),
            &p,
            Some("#cloud-config\n"),
        )
        .unwrap_err();
        assert!(matches!(e, InfraBuildError::UnresolvedClass(_)), "{e}");
        assert!(e.to_string().contains(PROXMOX_SEED_STORAGE_CLASS), "{e}");
    }

    #[test]
    fn pve_honours_hardware_and_os_disk_overrides() {
        let mut vm = parent_vm();
        vm.spec.hardware_override = Some(HardwareOverride {
            cpus: Some(4),
            memory_mi_b: Some(8192),
            disk_overrides: vec![DiskOverride {
                name: "os".into(),
                size_gi_b: 200,
            }],
        });
        let m = build_pve(&vm, &parent_class(), None).expect("ok");
        assert_eq!(m.spec.cores, 4);
        assert_eq!(m.spec.memory_mi_b, 8192);
        assert_eq!(m.spec.os_disk_size_gi_b, 200);
    }

    #[test]
    fn pve_carries_firmware_tpm_power_state_and_the_owner_reference() {
        let mut class = parent_class();
        class.spec.firmware = Firmware::EfiSecure;
        class.spec.tpm_enabled = true;
        let mut vm = parent_vm();
        vm.spec.desired_power_state = PowerState::PoweredOff;
        let m = build_pve(&vm, &class, None).expect("ok");
        assert_eq!(m.spec.firmware, Firmware::EfiSecure);
        assert!(m.spec.tpm_enabled);
        assert_eq!(m.spec.desired_power_state, PowerState::PoweredOff);
        let o = &m.metadata.owner_references.as_ref().unwrap()[0];
        assert_eq!(o.kind, "VirtualMachine");
        assert_eq!(o.controller, Some(true));
    }

    #[test]
    fn pve_static_override_fills_the_zone_subnet_like_the_other_backends() {
        let mut vm = parent_vm();
        vm.spec.network_overrides = vec![static_override("eth0", "192.0.2.10")];
        let m = build_pve(&vm, &parent_class(), None).expect("ok");
        let s = m.spec.nics[0].ipam.static_.as_ref().expect("static ipam");
        assert_eq!(s.address, "192.0.2.10");
    }

    #[test]
    fn pve_a_class_with_no_disks_is_an_error() {
        let mut class = parent_class();
        class.spec.hardware.disks.clear();
        let e = build_pve(&parent_vm(), &class, None).unwrap_err();
        assert!(matches!(e, InfraBuildError::UnresolvedClass(_)), "{e}");
    }

    #[test]
    fn pve_a_spec_that_fails_validation_is_reported_not_applied() {
        let mut class = parent_class();
        class
            .spec
            .network
            .interfaces
            .push(class.spec.network.interfaces[0].clone());
        let mut d = pve_decision();
        d.resolved_networks.push(d.resolved_networks[0].clone());
        let e = build_proxmox_machine(
            &parent_vm(),
            &class,
            &pve_image(Some("9000")),
            &d,
            &pve_provider(),
            None,
        )
        .unwrap_err();
        assert!(matches!(e, InfraBuildError::InvalidSpec(_)), "{e}");
    }

    #[test]
    fn infra_kind_maps_the_proxmox_class() {
        assert_eq!(
            InfraKind::from_provider_class("proxmox"),
            Some(InfraKind::Proxmox)
        );
        assert_eq!(PROVIDER_CLASS_PROXMOX, "proxmox");
    }

    #[test]
    fn proxmox_kind_name_matches_the_crd() {
        use kube::CustomResourceExt;
        assert_eq!(
            InfraKind::Proxmox.kind_name(),
            banlieue_api::infrastructure::ProxmoxMachine::crd()
                .spec
                .names
                .kind
        );
    }

    // ------------------------------------------------------------------
    // Which machine a VM owns (ADR-0127 Decision 4)
    // ------------------------------------------------------------------

    fn vm_owning(machine: &str) -> VirtualMachine {
        let mut vm = parent_vm();
        vm.status = Some(banlieue_api::banlieue::VirtualMachineStatus {
            infrastructure_ref: Some(banlieue_api::common::TypedObjectReference {
                api_group: "infrastructure.banlieue.io".into(),
                kind: "CloudHypervisorMachine".into(),
                name: machine.into(),
                namespace: Some("banlieue-system".into()),
            }),
            ..Default::default()
        });
        vm
    }

    /// A VM's machine is the one its status names. Only a VM whose status names none (one
    /// placed before ADR-0127, or not placed yet) falls back to its own name; a moved VM's
    /// machine is `<vm>-<move id>`, so its own name would find nothing and create a duplicate.
    #[test]
    fn a_vms_machine_is_the_one_its_status_names() {
        assert_eq!(machine_name(&parent_vm()), "db-01");
        assert_eq!(machine_name(&vm_owning("db-01-k3x9q")), "db-01-k3x9q");
        assert_eq!(
            machine_name(&vm_owning("")),
            "db-01",
            "an empty name names nothing"
        );
    }

    /// Every builder names the machine the VM owns, so applying it updates that machine
    /// instead of creating a second one under the VM's name.
    #[test]
    fn every_builder_names_the_machine_the_vm_owns() {
        use banlieue_api::banlieue::InstallMode;
        let moved = vm_owning("db-01-k3x9q");
        let ch = build_ch(&moved, &parent_class(), &ch_image(InstallMode::Immediate)).expect("ok");
        assert_eq!(ch.metadata.name.as_deref(), Some("db-01-k3x9q"));
        let vs = build(&moved).expect("ok");
        assert_eq!(vs.metadata.name.as_deref(), Some("db-01-k3x9q"));
    }

    // ======================================================================
    // providerRef.namespace on every kind (ADR-0133 Decision 3)
    // ======================================================================

    fn in_tenant_namespace() -> VirtualMachine {
        let mut vm = parent_vm();
        vm.metadata.namespace = Some("team-a".into());
        vm
    }

    #[test]
    fn libvirt_machine_for_a_shared_provider_names_its_namespace() {
        use banlieue_api::banlieue::InstallMode;
        let m = build_libvirt(
            &in_tenant_namespace(),
            &parent_class(),
            &libvirt_image(InstallMode::Immediate),
            &libvirt_provider(("network", "default")),
        )
        .expect("ok");
        assert_eq!(m.metadata.namespace.as_deref(), Some("team-a"));
        assert_eq!(m.spec.provider_ref.name, "kvm-a");
        assert_eq!(
            m.spec.provider_ref.namespace.as_deref(),
            Some("banlieue-system")
        );
    }

    #[test]
    fn libvirt_machine_beside_its_provider_names_no_namespace() {
        use banlieue_api::banlieue::InstallMode;
        let m = build_libvirt(
            &parent_vm(),
            &parent_class(),
            &libvirt_image(InstallMode::Immediate),
            &libvirt_provider(("network", "default")),
        )
        .expect("ok");
        assert_eq!(m.spec.provider_ref.namespace, None);
    }

    #[test]
    fn ch_machine_for_a_shared_provider_names_its_namespace() {
        use banlieue_api::banlieue::InstallMode;
        let m = build_cloud_hypervisor_machine(
            &in_tenant_namespace(),
            &parent_class(),
            &ch_image(InstallMode::Immediate),
            &ch_decision(),
            &ch_provider(),
            None,
        )
        .expect("ok");
        assert_eq!(m.metadata.namespace.as_deref(), Some("team-a"));
        assert_eq!(
            m.spec.provider_ref.namespace.as_deref(),
            Some("banlieue-system")
        );
    }

    #[test]
    fn ch_machine_beside_its_provider_names_no_namespace() {
        use banlieue_api::banlieue::InstallMode;
        let m = build_ch(
            &parent_vm(),
            &parent_class(),
            &ch_image(InstallMode::Immediate),
        )
        .expect("ok");
        assert_eq!(m.spec.provider_ref.namespace, None);
    }

    #[test]
    fn pve_machine_for_a_shared_provider_names_its_namespace() {
        let m = build_pve(&in_tenant_namespace(), &parent_class(), None).expect("ok");
        assert_eq!(m.metadata.namespace.as_deref(), Some("team-a"));
        assert_eq!(m.spec.provider_ref.name, "pve-a");
        assert_eq!(
            m.spec.provider_ref.namespace.as_deref(),
            Some("banlieue-system")
        );
    }

    #[test]
    fn pve_machine_beside_its_provider_names_no_namespace() {
        let m = build_pve(&parent_vm(), &parent_class(), None).expect("ok");
        assert_eq!(m.spec.provider_ref.namespace, None);
    }

    // ======================================================================
    // build_azure_virtual_machine (ADR-0164)
    // ======================================================================

    const AZ_IMAGE_VERSION: &str = "/subscriptions/00000000-0000-0000-0000-000000000000/resourceGroups/rg-images/providers/Microsoft.Compute/galleries/g/images/kairos/versions/1.0.0";
    const AZ_SUBNET_DEFAULT: &str = "/subscriptions/00000000-0000-0000-0000-000000000000/resourceGroups/rg-net/providers/Microsoft.Network/virtualNetworks/v/subnets/default";
    const AZ_SUBNET_ZONE_2: &str = "/subscriptions/00000000-0000-0000-0000-000000000000/resourceGroups/rg-net/providers/Microsoft.Network/virtualNetworks/v/subnets/zone-2";

    fn az_scoped(zone: &str, key: &str, value: &str) -> banlieue_api::banlieue::ScopedTarget {
        banlieue_api::banlieue::ScopedTarget {
            zone: Some(zone.into()),
            target: BTreeMap::from([(key.to_string(), value.to_string())]),
            ..Default::default()
        }
    }

    /// An `azure` Provider mapping `db-prod-large` to a size with a zone-2
    /// override, `gold` to a disk SKU with a zone-2 override, and `prod` to a
    /// subnet (zone 2 has its own) with accelerated networking.
    fn az_provider() -> Provider {
        use banlieue_api::banlieue::{
            InstanceSizeMapping, NetworkClassMapping, StorageClassMapping, ZonedInstanceSize,
        };
        let mut p = parent_provider();
        p.metadata.name = Some("az1".into());
        p.spec.provider_class_ref = LocalObjectReference {
            name: "azure".into(),
        };
        p.spec.connection.credentials_ref = None;
        p.spec.capabilities = ProviderCapabilities {
            instance_sizes: vec![InstanceSizeMapping {
                vm_class: "db-prod-large".into(),
                size: "Standard_D8s_v5".into(),
                per_zone: vec![ZonedInstanceSize {
                    zone: "2".into(),
                    size: "Standard_D8as_v5".into(),
                }],
            }],
            storage_classes: vec![StorageClassMapping {
                name: "gold".into(),
                target: Some(BTreeMap::from([("sku".into(), "Premium_LRS".into())])),
                per_zone: vec![az_scoped("3", "sku", "StandardSSD_LRS")],
            }],
            network_classes: vec![NetworkClassMapping {
                name: "prod".into(),
                target: Some(BTreeMap::from([
                    ("subnetId".into(), AZ_SUBNET_DEFAULT.into()),
                    ("acceleratedNetworking".into(), "true".into()),
                ])),
                per_zone: vec![banlieue_api::banlieue::ScopedTarget {
                    zone: Some("2".into()),
                    target: BTreeMap::from([
                        ("subnetId".to_string(), AZ_SUBNET_ZONE_2.to_string()),
                        ("acceleratedNetworking".to_string(), "true".to_string()),
                    ]),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        p
    }

    /// A decision for zone `zone`, carrying it the way the Azure provider
    /// publishes it: `attributes.raw.zone` and `labels.zone`.
    fn az_decision(zone: &str) -> Decision {
        Decision {
            provider_name: "az1".into(),
            provider_namespace: "banlieue-system".into(),
            provider_class: "azure".into(),
            failure_domain_name: format!("az1-zone-{zone}"),
            resolved_storage: vec![ResolvedResource {
                class_name: "gold".into(),
                backend_id: "Premium_LRS".into(),
            }],
            resolved_networks: vec![ResolvedResource {
                class_name: "prod".into(),
                backend_id: AZ_SUBNET_DEFAULT.into(),
            }],
            failure_domain_raw: BTreeMap::from([("zone".to_string(), zone.to_string())]),
            failure_domain_labels: BTreeMap::from([("zone".to_string(), zone.to_string())]),
        }
    }

    fn az_image(reference: &str) -> VMImage {
        let mut img = parent_image();
        img.spec.sources = vec![ImageSource {
            provider_class: "azure".into(),
            kind: ImageSourceKind::Template,
            reference: reference.into(),
            import_from: None,
            checksum: None,
            microvm: None,
        }];
        if let Some(status) = img.status.as_mut() {
            status.per_provider = vec![ImagePerProviderStatus {
                provider_name: "az1".into(),
                provider_namespace: "banlieue-system".into(),
                ready: true,
                resolved_ref: Some(reference.into()),
                reason: None,
                message: None,
                zones: vec![],
                source_digest: None,
                min_os_disk_size_gib: None,
                superseded_refs: Vec::new(),
                ec2: None,
                lambda_microvms: None,
            }];
        }
        img
    }

    fn build_az(
        vm: &VirtualMachine,
        class: &VMClass,
        image: &VMImage,
        decision: &Decision,
        provider: &Provider,
        user_data: Option<&str>,
    ) -> Result<banlieue_api::infrastructure::AzureVirtualMachine, InfraBuildError> {
        build_azure_virtual_machine(vm, class, image, decision, provider, user_data)
    }

    fn build_az_default(
        decision: &Decision,
    ) -> Result<banlieue_api::infrastructure::AzureVirtualMachine, InfraBuildError> {
        build_az(
            &parent_vm(),
            &parent_class(),
            &az_image(AZ_IMAGE_VERSION),
            decision,
            &az_provider(),
            None,
        )
    }

    #[test]
    fn az_happy_path_resolves_every_field_for_the_zone() {
        let mut class = parent_class();
        class.spec.tpm_enabled = true;
        let mut vm = parent_vm();
        vm.spec.desired_power_state = PowerState::PoweredOff;
        let m = build_az(
            &vm,
            &class,
            &az_image(AZ_IMAGE_VERSION),
            &az_decision("2"),
            &az_provider(),
            Some("#cloud-config\n"),
        )
        .expect("ok");

        assert_eq!(m.metadata.name.as_deref(), Some("db-01"));
        assert_eq!(m.metadata.namespace.as_deref(), Some("banlieue-system"));
        let o = &m.metadata.owner_references.as_ref().expect("owner")[0];
        assert_eq!(o.kind, "VirtualMachine");
        assert_eq!(o.controller, Some(true));
        assert_eq!(
            m.metadata
                .labels
                .as_ref()
                .and_then(|l| l.get("banlieue.io/owned-by"))
                .map(String::as_str),
            Some("db-01")
        );
        assert_eq!(m.spec.provider_ref.name, "az1");
        assert_eq!(m.spec.provider_ref.namespace, None);
        assert_eq!(m.spec.failure_domain.as_deref(), Some("az1-zone-2"));
        assert_eq!(m.spec.zone, "2");
        assert_eq!(m.spec.size, "Standard_D8as_v5", "the zone-2 override wins");
        assert_eq!(m.spec.image_version_id, AZ_IMAGE_VERSION);
        assert_eq!(m.spec.os_disk_size_gi_b, 100);
        assert_eq!(m.spec.os_disk_sku, "Premium_LRS");
        assert_eq!(m.spec.subnet_id, AZ_SUBNET_ZONE_2);
        assert!(m.spec.accelerated_networking);
        assert!(m.spec.trusted_launch);
        assert_eq!(m.spec.user_data.as_deref(), Some("#cloud-config\n"));
        assert_eq!(m.spec.desired_power_state, PowerState::PoweredOff);
        assert_eq!(m.spec.provider_id, None);
        m.spec.validate().expect("validates");
    }

    #[test]
    fn az_default_targets_apply_in_a_zone_with_no_override() {
        let m = build_az_default(&az_decision("1")).expect("ok");
        assert_eq!(m.spec.size, "Standard_D8s_v5");
        assert_eq!(m.spec.subnet_id, AZ_SUBNET_DEFAULT);
        assert_eq!(m.spec.os_disk_sku, "Premium_LRS");
        assert!(!m.spec.trusted_launch);
        assert_eq!(m.spec.user_data, None);

        let m = build_az_default(&az_decision("3")).expect("ok");
        assert_eq!(m.spec.os_disk_sku, "StandardSSD_LRS", "zone-3 SKU override");
    }

    #[test]
    fn az_zone_falls_back_to_the_failure_domain_label() {
        let mut d = az_decision("2");
        d.failure_domain_raw.clear();
        let m = build_az_default(&d).expect("ok");
        assert_eq!(m.spec.zone, "2");
    }

    #[test]
    fn az_failure_domain_without_a_zone_is_an_error() {
        let mut d = az_decision("2");
        d.failure_domain_raw.clear();
        d.failure_domain_labels.clear();
        let e = build_az_default(&d).unwrap_err();
        assert!(matches!(e, InfraBuildError::MissingZone(_)), "{e}");
        assert!(e.to_string().contains("az1-zone-2"), "{e}");
    }

    #[test]
    fn az_unmapped_class_is_an_error_naming_the_class() {
        let mut class = parent_class();
        class.metadata.name = Some("tiny".into());
        let e = build_az(
            &parent_vm(),
            &class,
            &az_image(AZ_IMAGE_VERSION),
            &az_decision("1"),
            &az_provider(),
            None,
        )
        .unwrap_err();
        assert!(
            matches!(e, InfraBuildError::UnmappedInstanceSize { .. }),
            "{e}"
        );
        assert!(e.to_string().contains("tiny"), "{e}");
        assert!(e.to_string().contains("instanceSizes"), "{e}");
    }

    /// A `Url` image published by banlieue (ADR-0162 Decision 4): the
    /// chosen Provider's ready row for the current build.
    fn az_url_image(digest: &str) -> VMImage {
        let mut img = az_image(AZ_IMAGE_VERSION);
        img.spec.sources[0].kind = ImageSourceKind::Url;
        img.spec.sources[0].reference = "https://example.com/kairos.raw".into();
        let status = img.status.as_mut().expect("status");
        status.per_provider[0].source_digest = Some(digest.into());
        status.build_artifact = Some(BuildArtifactStatus {
            kind: BuildArtifactKind::CloudImage,
            phase: BuildArtifactPhase::Ready,
            os_artifact_ref: "kairos".into(),
            os_artifact_uid: None,
            pvc_ref: None,
            file: Some("kairos.raw".into()),
            reason: None,
            message: None,
            checksum: Some(digest.into()),
            oci_artifact: None,
            served: None,
            first_boot_sealing_layer: false,
            prelaid_disk_size_gi_b: None,
        });
        img
    }

    const AZ_DIGEST: &str =
        "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn az_url_image_boots_the_version_published_into_the_chosen_provider() {
        let m = build_az(
            &parent_vm(),
            &parent_class(),
            &az_url_image(AZ_DIGEST),
            &az_decision("1"),
            &az_provider(),
            None,
        )
        .expect("ok");
        assert_eq!(m.spec.image_version_id, AZ_IMAGE_VERSION);
    }

    #[test]
    fn az_url_image_not_yet_published_is_an_error() {
        type Mutate = fn(&mut VMImage);
        let cases: [(&str, Mutate); 4] = [
            ("row not ready", |img| {
                img.status.as_mut().unwrap().per_provider[0].ready = false;
            }),
            ("row of another provider", |img| {
                img.status.as_mut().unwrap().per_provider[0].provider_namespace = "other".into();
            }),
            ("no resolvedRef", |img| {
                img.status.as_mut().unwrap().per_provider[0].resolved_ref = None;
            }),
            ("published from an earlier build", |img| {
                img.status.as_mut().unwrap().per_provider[0].source_digest =
                    Some("sha256:00".into());
            }),
        ];
        for (case, mutate) in cases {
            let mut img = az_url_image(AZ_DIGEST);
            mutate(&mut img);
            let e = build_az(
                &parent_vm(),
                &parent_class(),
                &img,
                &az_decision("1"),
                &az_provider(),
                None,
            )
            .unwrap_err();
            assert!(
                matches!(e, InfraBuildError::MissingResolvedImageRef { .. }),
                "{case}: {e}"
            );
        }
    }

    #[test]
    fn az_image_without_an_azure_template_or_url_source_is_an_error() {
        let mut img = az_image(AZ_IMAGE_VERSION);
        img.spec.sources[0].kind = ImageSourceKind::BackingFile;
        let e = build_az(
            &parent_vm(),
            &parent_class(),
            &img,
            &az_decision("1"),
            &az_provider(),
            None,
        )
        .unwrap_err();
        assert!(
            matches!(e, InfraBuildError::MissingImageSource { .. }),
            "{e}"
        );

        let mut img = az_image(AZ_IMAGE_VERSION);
        img.spec.sources[0].provider_class = "vsphere".into();
        let e = build_az(
            &parent_vm(),
            &parent_class(),
            &img,
            &az_decision("1"),
            &az_provider(),
            None,
        )
        .unwrap_err();
        assert!(
            matches!(e, InfraBuildError::MissingImageSource { .. }),
            "{e}"
        );
    }

    #[test]
    fn az_image_reference_that_is_not_a_resource_id_is_an_error() {
        let e = build_az(
            &parent_vm(),
            &parent_class(),
            &az_image("kairos-1.0.0"),
            &az_decision("1"),
            &az_provider(),
            None,
        )
        .unwrap_err();
        assert!(
            matches!(e, InfraBuildError::InvalidImageReference { .. }),
            "{e}"
        );
        assert!(e.to_string().contains("kairos-1.0.0"), "{e}");
    }

    #[test]
    fn az_storage_class_without_a_sku_is_an_error() {
        let mut p = az_provider();
        p.spec.capabilities.storage_classes[0].target =
            Some(BTreeMap::from([("storage".into(), "x".into())]));
        let e = build_az(
            &parent_vm(),
            &parent_class(),
            &az_image(AZ_IMAGE_VERSION),
            &az_decision("1"),
            &p,
            None,
        )
        .unwrap_err();
        assert!(matches!(e, InfraBuildError::MissingTarget { .. }), "{e}");
        assert!(e.to_string().contains("sku"), "{e}");
        assert!(e.to_string().contains("gold"), "{e}");
    }

    #[test]
    fn az_storage_class_not_mapped_at_all_is_an_error() {
        let mut p = az_provider();
        p.spec.capabilities.storage_classes.clear();
        let e = build_az(
            &parent_vm(),
            &parent_class(),
            &az_image(AZ_IMAGE_VERSION),
            &az_decision("1"),
            &p,
            None,
        )
        .unwrap_err();
        assert!(matches!(e, InfraBuildError::MissingTarget { .. }), "{e}");
    }

    #[test]
    fn az_network_class_without_a_subnet_id_is_an_error() {
        let mut p = az_provider();
        p.spec.capabilities.network_classes[0].target =
            Some(BTreeMap::from([("bridge".into(), "br0".into())]));
        p.spec.capabilities.network_classes[0].per_zone.clear();
        let e = build_az(
            &parent_vm(),
            &parent_class(),
            &az_image(AZ_IMAGE_VERSION),
            &az_decision("1"),
            &p,
            None,
        )
        .unwrap_err();
        assert!(matches!(e, InfraBuildError::MissingTarget { .. }), "{e}");
        assert!(e.to_string().contains("subnetId"), "{e}");
    }

    #[test]
    fn az_accelerated_networking_is_off_unless_the_target_says_true() {
        let mut p = az_provider();
        p.spec.capabilities.network_classes[0].target = Some(BTreeMap::from([(
            "subnetId".into(),
            AZ_SUBNET_DEFAULT.into(),
        )]));
        let m = build_az(
            &parent_vm(),
            &parent_class(),
            &az_image(AZ_IMAGE_VERSION),
            &az_decision("1"),
            &p,
            None,
        )
        .expect("ok");
        assert!(!m.spec.accelerated_networking);
    }

    #[test]
    fn az_two_nics_are_refused() {
        let mut class = parent_class();
        let mut second = class.spec.network.interfaces[0].clone();
        second.name = "eth1".into();
        class.spec.network.interfaces.push(second);
        let e = build_az(
            &parent_vm(),
            &class,
            &az_image(AZ_IMAGE_VERSION),
            &az_decision("1"),
            &az_provider(),
            None,
        )
        .unwrap_err();
        assert!(matches!(e, InfraBuildError::Unsupported { .. }), "{e}");
        assert!(e.to_string().contains("network interface"), "{e}");
    }

    #[test]
    fn az_no_nic_is_an_error() {
        let mut class = parent_class();
        class.spec.network.interfaces.clear();
        let e = build_az(
            &parent_vm(),
            &class,
            &az_image(AZ_IMAGE_VERSION),
            &az_decision("1"),
            &az_provider(),
            None,
        )
        .unwrap_err();
        assert!(matches!(e, InfraBuildError::UnresolvedClass(_)), "{e}");
    }

    #[test]
    fn az_data_disks_are_refused() {
        let mut class = parent_class();
        class.spec.hardware.disks.push(DiskSpec {
            name: "data".into(),
            size_gi_b: 50,
            storage_class: "gold".into(),
            provisioning: DiskProvisioning::Thin,
        });
        let e = build_az(
            &parent_vm(),
            &class,
            &az_image(AZ_IMAGE_VERSION),
            &az_decision("1"),
            &az_provider(),
            None,
        )
        .unwrap_err();
        assert!(matches!(e, InfraBuildError::Unsupported { .. }), "{e}");
    }

    #[test]
    fn az_os_disk_size_honours_the_per_vm_override() {
        let mut vm = parent_vm();
        vm.spec.hardware_override = Some(HardwareOverride {
            cpus: None,
            memory_mi_b: None,
            disk_overrides: vec![DiskOverride {
                name: "os".into(),
                size_gi_b: 200,
            }],
        });
        let m = build_az(
            &vm,
            &parent_class(),
            &az_image(AZ_IMAGE_VERSION),
            &az_decision("1"),
            &az_provider(),
            None,
        )
        .expect("ok");
        assert_eq!(m.spec.os_disk_size_gi_b, 200);
    }

    /// The instance size fixes vCPUs and memory, so a per-VM override of
    /// either is refused rather than silently ignored.
    #[test]
    fn az_cpu_or_memory_override_is_refused() {
        let mut vm = parent_vm();
        vm.spec.hardware_override = Some(HardwareOverride {
            cpus: Some(4),
            memory_mi_b: None,
            disk_overrides: vec![],
        });
        let e = build_az(
            &vm,
            &parent_class(),
            &az_image(AZ_IMAGE_VERSION),
            &az_decision("1"),
            &az_provider(),
            None,
        )
        .unwrap_err();
        assert!(matches!(e, InfraBuildError::Unsupported { .. }), "{e}");
    }

    #[test]
    fn az_static_address_override_is_refused() {
        let mut vm = parent_vm();
        vm.spec.network_overrides = vec![static_override("eth0", "192.0.2.10")];
        let e = build_az(
            &vm,
            &parent_class(),
            &az_image(AZ_IMAGE_VERSION),
            &az_decision("1"),
            &az_provider(),
            None,
        )
        .unwrap_err();
        assert!(matches!(e, InfraBuildError::Unsupported { .. }), "{e}");
    }

    /// ADR-0162 Decision 7: a cloud has no install-media path.
    #[test]
    fn az_deferred_install_mode_is_refused() {
        use banlieue_api::banlieue::InstallMode;
        for mode in [InstallMode::Deferred, InstallMode::Manual] {
            let mut img = az_image(AZ_IMAGE_VERSION);
            img.spec.template = Some(banlieue_api::banlieue::VMImageTemplate {
                install_mode: mode,
                ..Default::default()
            });
            let e = build_az(
                &parent_vm(),
                &parent_class(),
                &img,
                &az_decision("1"),
                &az_provider(),
                None,
            )
            .unwrap_err();
            assert!(matches!(e, InfraBuildError::Unsupported { .. }), "{e}");
            assert!(e.to_string().contains("installMode"), "{e}");
        }
    }

    #[test]
    fn az_spec_validation_failure_is_reported() {
        let mut vm = parent_vm();
        vm.spec.desired_power_state = PowerState::Suspended;
        let e = build_az(
            &vm,
            &parent_class(),
            &az_image(AZ_IMAGE_VERSION),
            &az_decision("1"),
            &az_provider(),
            None,
        )
        .unwrap_err();
        assert!(matches!(e, InfraBuildError::InvalidSpec(_)), "{e}");
    }

    #[test]
    fn az_machine_for_a_shared_provider_names_its_namespace() {
        let m = build_az(
            &in_tenant_namespace(),
            &parent_class(),
            &az_image(AZ_IMAGE_VERSION),
            &az_decision("1"),
            &az_provider(),
            None,
        )
        .expect("ok");
        assert_eq!(m.metadata.namespace.as_deref(), Some("team-a"));
        assert_eq!(
            m.spec.provider_ref.namespace.as_deref(),
            Some("banlieue-system")
        );
    }

    #[test]
    fn infra_kind_maps_the_azure_class() {
        assert_eq!(
            InfraKind::from_provider_class("azure"),
            Some(InfraKind::Azure)
        );
        assert_eq!(PROVIDER_CLASS_AZURE, "azure");
        assert!(CLOUD_PROVIDER_CLASSES.contains(&PROVIDER_CLASS_AZURE));
    }

    #[test]
    fn azure_kind_name_matches_the_crd() {
        use kube::CustomResourceExt;
        assert_eq!(
            InfraKind::Azure.kind_name(),
            banlieue_api::infrastructure::AzureVirtualMachine::crd()
                .spec
                .names
                .kind
        );
    }

    // ======================================================================
    // build_ec2_machine (ADR-0174, roadmap 24 phase E)
    // ======================================================================

    const EC2_AMI: &str = "ami-0123456789abcdef0";
    const EC2_AMI_PUBLISHED: &str = "ami-89abcdef";
    const EC2_SUBNET_DEFAULT: &str = "subnet-0123456789abcdef0";
    const EC2_SUBNET_ZONE_B: &str = "subnet-89abcdef";
    const EC2_SG_A: &str = "sg-0123456789abcdef0";
    const EC2_SG_B: &str = "sg-89abcdef";
    const EC2_ZONE_A: &str = "ca-central-1a";
    const EC2_ZONE_B: &str = "ca-central-1b";
    const EC2_ZONE_D: &str = "ca-central-1d";
    const EC2_KMS_ALIAS: &str = "alias/banlieue-ebs";

    fn ec2_scoped(zone: &str, pairs: &[(&str, &str)]) -> banlieue_api::banlieue::ScopedTarget {
        banlieue_api::banlieue::ScopedTarget {
            zone: Some(zone.into()),
            target: pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
            ..Default::default()
        }
    }

    /// An `ec2` Provider mapping `db-prod-large` to an instance type with a
    /// zone-b override, `gold` to gp3 with IOPS and throughput (zone d: io2),
    /// and `prod` to a subnet and two security groups (zone b: its own
    /// subnet), with a KMS key.
    fn ec2_provider() -> Provider {
        use banlieue_api::banlieue::{
            Ec2Connection, InstanceSizeMapping, NetworkClassMapping, StorageClassMapping,
            ZonedInstanceSize,
        };
        let mut p = parent_provider();
        p.metadata.name = Some("aws1".into());
        p.spec.provider_class_ref = LocalObjectReference { name: "ec2".into() };
        p.spec.connection.credentials_ref = None;
        p.spec.connection.endpoint = "https://ec2.ca-central-1.amazonaws.com".into();
        p.spec.connection.ec2 = Some(Ec2Connection {
            region: "ca-central-1".into(),
            role_arn: Some("arn:aws:iam::111122223333:role/banlieue-provider".into()),
            kms_key_id: Some(EC2_KMS_ALIAS.into()),
            ..Ec2Connection::default()
        });
        p.spec.capabilities = ProviderCapabilities {
            instance_sizes: vec![InstanceSizeMapping {
                vm_class: "db-prod-large".into(),
                size: "m7i.2xlarge".into(),
                per_zone: vec![ZonedInstanceSize {
                    zone: EC2_ZONE_B.into(),
                    size: "m6i.2xlarge".into(),
                }],
            }],
            storage_classes: vec![StorageClassMapping {
                name: "gold".into(),
                target: Some(BTreeMap::from([
                    ("volumeType".into(), "gp3".into()),
                    ("iops".into(), "4000".into()),
                    ("throughput".into(), "250".into()),
                ])),
                per_zone: vec![ec2_scoped(
                    EC2_ZONE_D,
                    &[("volumeType", "io2"), ("iops", "8000")],
                )],
            }],
            network_classes: vec![NetworkClassMapping {
                name: "prod".into(),
                target: Some(BTreeMap::from([
                    ("subnetId".into(), EC2_SUBNET_DEFAULT.into()),
                    ("securityGroupIds".into(), format!("{EC2_SG_A}, {EC2_SG_B}")),
                ])),
                per_zone: vec![ec2_scoped(
                    EC2_ZONE_B,
                    &[
                        ("subnetId", EC2_SUBNET_ZONE_B),
                        ("securityGroupIds", EC2_SG_A),
                    ],
                )],
                ..Default::default()
            }],
            ..Default::default()
        };
        p
    }

    /// A decision for zone `zone`, carrying it the way the EC2 provider
    /// publishes it: `attributes.raw.zone` and `labels.zone`.
    fn ec2_decision(zone: &str) -> Decision {
        Decision {
            provider_name: "aws1".into(),
            provider_namespace: "banlieue-system".into(),
            provider_class: "ec2".into(),
            failure_domain_name: format!("aws1-{zone}"),
            resolved_storage: vec![ResolvedResource {
                class_name: "gold".into(),
                backend_id: "gp3".into(),
            }],
            resolved_networks: vec![ResolvedResource {
                class_name: "prod".into(),
                backend_id: EC2_SUBNET_DEFAULT.into(),
            }],
            failure_domain_raw: BTreeMap::from([("zone".to_string(), zone.to_string())]),
            failure_domain_labels: BTreeMap::from([("zone".to_string(), zone.to_string())]),
        }
    }

    /// An image whose `ec2` source is a hand-published AMI (`Template`), with
    /// the row the EC2 provider writes for it.
    fn ec2_image(reference: &str) -> VMImage {
        let mut img = parent_image();
        img.spec.sources = vec![ImageSource {
            provider_class: "ec2".into(),
            kind: ImageSourceKind::Template,
            reference: reference.into(),
            import_from: None,
            checksum: None,
            microvm: None,
        }];
        if let Some(status) = img.status.as_mut() {
            status.per_provider = vec![ImagePerProviderStatus {
                provider_name: "aws1".into(),
                provider_namespace: "banlieue-system".into(),
                ready: true,
                resolved_ref: Some(reference.into()),
                reason: None,
                message: None,
                zones: vec![],
                source_digest: None,
                min_os_disk_size_gib: None,
                superseded_refs: Vec::new(),
                ec2: None,
                lambda_microvms: None,
            }];
        }
        img
    }

    fn build_ec2(
        vm: &VirtualMachine,
        class: &VMClass,
        image: &VMImage,
        decision: &Decision,
        provider: &Provider,
        user_data: Option<&str>,
    ) -> Result<banlieue_api::infrastructure::EC2Machine, InfraBuildError> {
        build_ec2_machine(vm, class, image, decision, provider, user_data)
    }

    fn build_ec2_default(
        decision: &Decision,
    ) -> Result<banlieue_api::infrastructure::EC2Machine, InfraBuildError> {
        build_ec2(
            &parent_vm(),
            &parent_class(),
            &ec2_image(EC2_AMI),
            decision,
            &ec2_provider(),
            None,
        )
    }

    /// A macOS `Template` on a class mapped to a Mac type builds like any
    /// other machine (ADR-0196 Decision 1): the host is the provider's to
    /// choose, so the spec names none.
    #[test]
    fn ec2_macos_template_builds_a_machine_of_the_mac_type() {
        const MAC_TYPE: &str = "mac2-m2.metal";
        const MAC_ROOT_DEVICE: &str = "/dev/sda1";
        let mut img = ec2_image(EC2_AMI);
        img.spec.os_family = OsFamily::Macos;
        img.spec.architecture = Architecture::Arm64;
        img.status.as_mut().expect("status").per_provider[0].ec2 =
            Some(banlieue_api::banlieue::Ec2ImageAttributes {
                architecture: banlieue_api::banlieue::Ec2ImageArchitecture::Arm64Mac,
                root_device_name: MAC_ROOT_DEVICE.into(),
                boot_mode: None,
                tpm_support: None,
                ena_support: true,
            });
        let mut provider = ec2_provider();
        provider.spec.capabilities.instance_sizes[0].size = MAC_TYPE.into();
        let m = build_ec2(
            &parent_vm(),
            &parent_class(),
            &img,
            &ec2_decision(EC2_ZONE_A),
            &provider,
            None,
        )
        .expect("a macOS machine builds");
        assert_eq!(m.spec.instance_type, MAC_TYPE);
        assert_eq!(m.spec.image_id, EC2_AMI);
        assert_eq!(m.spec.root_device_name, MAC_ROOT_DEVICE);
        assert_eq!(m.spec.zone, EC2_ZONE_A);
        m.spec.validate().expect("validates");
    }

    #[test]
    fn ec2_happy_path_resolves_every_field_for_the_zone() {
        use banlieue_api::infrastructure::Ec2VolumeType;
        let mut class = parent_class();
        class.spec.tpm_enabled = true;
        let mut vm = parent_vm();
        vm.spec.desired_power_state = PowerState::PoweredOff;
        let m = build_ec2(
            &vm,
            &class,
            &ec2_image(EC2_AMI),
            &ec2_decision(EC2_ZONE_B),
            &ec2_provider(),
            Some("#cloud-config\n"),
        )
        .expect("ok");

        assert_eq!(m.metadata.name.as_deref(), Some("db-01"));
        assert_eq!(m.metadata.namespace.as_deref(), Some("banlieue-system"));
        let o = &m.metadata.owner_references.as_ref().expect("owner")[0];
        assert_eq!(o.kind, "VirtualMachine");
        assert_eq!(o.controller, Some(true));
        assert_eq!(m.spec.provider_ref.name, "aws1");
        assert_eq!(m.spec.provider_ref.namespace, None);
        assert_eq!(m.spec.failure_domain.as_deref(), Some("aws1-ca-central-1b"));
        assert_eq!(m.spec.zone, EC2_ZONE_B);
        assert_eq!(
            m.spec.instance_type, "m6i.2xlarge",
            "the zone-b override wins"
        );
        assert_eq!(m.spec.image_id, EC2_AMI);
        assert_eq!(
            m.spec.root_device_name,
            banlieue_api::infrastructure::DEFAULT_ROOT_DEVICE_NAME
        );
        assert_eq!(m.spec.root_volume_gi_b, 100);
        assert_eq!(m.spec.volume_type, Ec2VolumeType::Gp3);
        assert_eq!(m.spec.iops, Some(4000));
        assert_eq!(m.spec.throughput, Some(250));
        assert_eq!(m.spec.kms_key_id.as_deref(), Some(EC2_KMS_ALIAS));
        assert_eq!(m.spec.subnet_id, EC2_SUBNET_ZONE_B);
        assert_eq!(m.spec.security_group_ids, vec![EC2_SG_A.to_string()]);
        assert!(m.spec.tpm_enabled);
        assert_eq!(m.spec.user_data.as_deref(), Some("#cloud-config\n"));
        assert_eq!(m.spec.desired_power_state, PowerState::PoweredOff);
        assert_eq!(m.spec.provider_id, None);
        m.spec.validate().expect("validates");
    }

    #[test]
    fn ec2_default_targets_apply_in_a_zone_with_no_override() {
        use banlieue_api::infrastructure::Ec2VolumeType;
        let m = build_ec2_default(&ec2_decision(EC2_ZONE_A)).expect("ok");
        assert_eq!(m.spec.instance_type, "m7i.2xlarge");
        assert_eq!(m.spec.subnet_id, EC2_SUBNET_DEFAULT);
        assert_eq!(
            m.spec.security_group_ids,
            vec![EC2_SG_A.to_string(), EC2_SG_B.to_string()],
            "comma-separated, whitespace trimmed, order kept"
        );
        assert!(!m.spec.tpm_enabled);
        assert_eq!(m.spec.user_data, None);

        let m = build_ec2_default(&ec2_decision(EC2_ZONE_D)).expect("ok");
        assert_eq!(m.spec.volume_type, Ec2VolumeType::Io2, "zone-d override");
        assert_eq!(m.spec.iops, Some(8000));
        assert_eq!(
            m.spec.throughput, None,
            "the zone target replaces the default"
        );
    }

    #[test]
    fn ec2_storage_target_with_only_a_volume_type_sets_no_iops_or_throughput() {
        let mut p = ec2_provider();
        p.spec.capabilities.storage_classes[0].target =
            Some(BTreeMap::from([("volumeType".into(), "gp2".into())]));
        let m = build_ec2(
            &parent_vm(),
            &parent_class(),
            &ec2_image(EC2_AMI),
            &ec2_decision(EC2_ZONE_A),
            &p,
            None,
        )
        .expect("ok");
        assert_eq!(m.spec.iops, None);
        assert_eq!(m.spec.throughput, None);
    }

    #[test]
    fn ec2_provider_without_a_kms_key_leaves_it_unset() {
        let mut p = ec2_provider();
        if let Some(ec2) = p.spec.connection.ec2.as_mut() {
            ec2.kms_key_id = None;
        }
        let m = build_ec2(
            &parent_vm(),
            &parent_class(),
            &ec2_image(EC2_AMI),
            &ec2_decision(EC2_ZONE_A),
            &p,
            None,
        )
        .expect("ok");
        assert_eq!(m.spec.kms_key_id, None);
    }

    #[test]
    fn ec2_zone_falls_back_to_the_failure_domain_label() {
        let mut d = ec2_decision(EC2_ZONE_A);
        d.failure_domain_raw.clear();
        let m = build_ec2_default(&d).expect("ok");
        assert_eq!(m.spec.zone, EC2_ZONE_A);
    }

    #[test]
    fn ec2_failure_domain_without_a_zone_is_an_error() {
        let mut d = ec2_decision(EC2_ZONE_A);
        d.failure_domain_raw.clear();
        d.failure_domain_labels.clear();
        let e = build_ec2_default(&d).unwrap_err();
        assert!(matches!(e, InfraBuildError::MissingZone(_)), "{e}");
    }

    #[test]
    fn ec2_unmapped_class_is_an_error_naming_the_class() {
        let mut class = parent_class();
        class.metadata.name = Some("tiny".into());
        let e = build_ec2(
            &parent_vm(),
            &class,
            &ec2_image(EC2_AMI),
            &ec2_decision(EC2_ZONE_A),
            &ec2_provider(),
            None,
        )
        .unwrap_err();
        assert!(
            matches!(e, InfraBuildError::UnmappedInstanceSize { .. }),
            "{e}"
        );
        assert!(e.to_string().contains("tiny"), "{e}");
    }

    /// A `Url` image published into this Provider (phase D writes the row):
    /// the ready row's `resolvedRef` for the current build.
    fn ec2_url_image(digest: &str) -> VMImage {
        let mut img = ec2_image(EC2_AMI_PUBLISHED);
        img.spec.sources[0].kind = ImageSourceKind::Url;
        img.spec.sources[0].reference = "https://example.com/kairos.raw".into();
        let status = img.status.as_mut().expect("status");
        status.per_provider[0].source_digest = Some(digest.into());
        status.build_artifact = Some(BuildArtifactStatus {
            kind: BuildArtifactKind::CloudImage,
            phase: BuildArtifactPhase::Ready,
            os_artifact_ref: "kairos".into(),
            os_artifact_uid: None,
            pvc_ref: None,
            file: Some("kairos.raw".into()),
            reason: None,
            message: None,
            checksum: Some(digest.into()),
            oci_artifact: None,
            served: None,
            first_boot_sealing_layer: false,
            prelaid_disk_size_gi_b: None,
        });
        img
    }

    #[test]
    fn ec2_url_image_boots_the_ami_published_into_the_chosen_provider() {
        let m = build_ec2(
            &parent_vm(),
            &parent_class(),
            &ec2_url_image(AZ_DIGEST),
            &ec2_decision(EC2_ZONE_A),
            &ec2_provider(),
            None,
        )
        .expect("ok");
        assert_eq!(m.spec.image_id, EC2_AMI_PUBLISHED);

        let mut stale = ec2_url_image(AZ_DIGEST);
        stale.status.as_mut().expect("status").per_provider[0].source_digest =
            Some("sha256:00".into());
        let e = build_ec2(
            &parent_vm(),
            &parent_class(),
            &stale,
            &ec2_decision(EC2_ZONE_A),
            &ec2_provider(),
            None,
        )
        .unwrap_err();
        assert!(
            matches!(e, InfraBuildError::MissingResolvedImageRef { .. }),
            "an AMI of an earlier build is not booted: {e}"
        );
    }

    #[test]
    fn ec2_image_without_an_ec2_template_or_url_source_is_an_error() {
        let mut img = ec2_image(EC2_AMI);
        img.spec.sources[0].provider_class = "azure".into();
        let e = build_ec2(
            &parent_vm(),
            &parent_class(),
            &img,
            &ec2_decision(EC2_ZONE_A),
            &ec2_provider(),
            None,
        )
        .unwrap_err();
        assert!(
            matches!(e, InfraBuildError::MissingImageSource { .. }),
            "{e}"
        );
        assert!(e.to_string().contains("ec2"), "{e}");
    }

    #[test]
    fn ec2_image_reference_that_is_not_an_ami_id_is_an_error() {
        let e = build_ec2(
            &parent_vm(),
            &parent_class(),
            &ec2_image("kairos-1.0.0"),
            &ec2_decision(EC2_ZONE_A),
            &ec2_provider(),
            None,
        )
        .unwrap_err();
        assert!(
            matches!(e, InfraBuildError::InvalidImageReference { .. }),
            "{e}"
        );
        assert!(e.to_string().contains("kairos-1.0.0"), "{e}");
    }

    #[test]
    fn ec2_template_reference_is_trimmed() {
        let m = build_ec2(
            &parent_vm(),
            &parent_class(),
            &ec2_image(&format!(" {EC2_AMI} ")),
            &ec2_decision(EC2_ZONE_A),
            &ec2_provider(),
            None,
        )
        .expect("ok");
        assert_eq!(m.spec.image_id, EC2_AMI);
    }

    #[test]
    fn ec2_storage_class_without_a_volume_type_is_an_error() {
        let mut p = ec2_provider();
        p.spec.capabilities.storage_classes[0].target =
            Some(BTreeMap::from([("sku".into(), "x".into())]));
        let e = build_ec2(
            &parent_vm(),
            &parent_class(),
            &ec2_image(EC2_AMI),
            &ec2_decision(EC2_ZONE_A),
            &p,
            None,
        )
        .unwrap_err();
        assert!(matches!(e, InfraBuildError::MissingTarget { .. }), "{e}");
        assert!(e.to_string().contains("volumeType"), "{e}");
    }

    #[test]
    fn ec2_storage_target_values_that_do_not_parse_are_errors() {
        let cases: [(&str, &str, &str); 3] = [
            ("volumeType", "st1", "volumeType"),
            ("iops", "lots", "iops"),
            ("throughput", "-1", "throughput"),
        ];
        for (key, value, named) in cases {
            let mut p = ec2_provider();
            if let Some(t) = p.spec.capabilities.storage_classes[0].target.as_mut() {
                t.insert(key.into(), value.into());
            }
            let e = build_ec2(
                &parent_vm(),
                &parent_class(),
                &ec2_image(EC2_AMI),
                &ec2_decision(EC2_ZONE_A),
                &p,
                None,
            )
            .unwrap_err();
            assert!(
                matches!(e, InfraBuildError::InvalidTarget { .. }),
                "{key}: {e}"
            );
            assert!(e.to_string().contains(named), "{key}: {e}");
            assert!(e.to_string().contains(value), "{key}: {e}");
        }
    }

    #[test]
    fn ec2_network_class_without_a_subnet_or_security_groups_is_an_error() {
        for key in ["subnetId", "securityGroupIds"] {
            let mut p = ec2_provider();
            p.spec.capabilities.network_classes[0].per_zone.clear();
            if let Some(t) = p.spec.capabilities.network_classes[0].target.as_mut() {
                t.remove(key);
            }
            let e = build_ec2(
                &parent_vm(),
                &parent_class(),
                &ec2_image(EC2_AMI),
                &ec2_decision(EC2_ZONE_A),
                &p,
                None,
            )
            .unwrap_err();
            assert!(
                matches!(e, InfraBuildError::MissingTarget { .. }),
                "{key}: {e}"
            );
            assert!(e.to_string().contains(key), "{key}: {e}");
        }

        let mut p = ec2_provider();
        if let Some(t) = p.spec.capabilities.network_classes[0].target.as_mut() {
            t.insert("securityGroupIds".into(), " , ".into());
        }
        let e = build_ec2(
            &parent_vm(),
            &parent_class(),
            &ec2_image(EC2_AMI),
            &ec2_decision(EC2_ZONE_A),
            &p,
            None,
        )
        .unwrap_err();
        assert!(
            matches!(e, InfraBuildError::MissingTarget { .. }),
            "an empty list names no security group: {e}"
        );
    }

    #[test]
    fn ec2_invalid_identifiers_fail_the_specs_own_validation() {
        let mut p = ec2_provider();
        if let Some(t) = p.spec.capabilities.network_classes[0].target.as_mut() {
            t.insert("subnetId".into(), "not-a-subnet".into());
        }
        let e = build_ec2(
            &parent_vm(),
            &parent_class(),
            &ec2_image(EC2_AMI),
            &ec2_decision(EC2_ZONE_A),
            &p,
            None,
        )
        .unwrap_err();
        assert!(matches!(e, InfraBuildError::InvalidSpec(_)), "{e}");
    }

    #[test]
    fn ec2_user_data_over_the_ec2_limit_is_an_error() {
        let limit = banlieue_api::infrastructure::EC2_MAX_USER_DATA_BYTES;
        let at_limit = "a".repeat(limit);
        build_ec2(
            &parent_vm(),
            &parent_class(),
            &ec2_image(EC2_AMI),
            &ec2_decision(EC2_ZONE_A),
            &ec2_provider(),
            Some(&at_limit),
        )
        .expect("exactly the limit is accepted");

        let over = "a".repeat(limit + 1);
        let e = build_ec2(
            &parent_vm(),
            &parent_class(),
            &ec2_image(EC2_AMI),
            &ec2_decision(EC2_ZONE_A),
            &ec2_provider(),
            Some(&over),
        )
        .unwrap_err();
        assert!(matches!(e, InfraBuildError::InvalidSpec(_)), "{e}");
        assert!(e.to_string().contains("16384"), "{e}");
    }

    #[test]
    fn ec2_refuses_what_the_backend_cannot_do() {
        type Mutate = fn(&mut VirtualMachine, &mut VMClass, &mut VMImage);
        let cases: [(&str, Mutate); 8] = [
            ("deferred install", |_, _, img| {
                img.spec.template = Some(banlieue_api::banlieue::VMImageTemplate {
                    install_mode: banlieue_api::banlieue::InstallMode::Deferred,
                    ..Default::default()
                });
            }),
            ("trustedBoot", |_, _, img| {
                img.spec.trusted_boot = Some(banlieue_api::banlieue::TrustedBootSource {
                    secret_ref: LocalObjectReference { name: "uki".into() },
                });
            }),
            ("efi-secure firmware", |_, class, _| {
                class.spec.firmware = Firmware::EfiSecure;
            }),
            ("a cpus override", |vm, _, _| {
                vm.spec.hardware_override = Some(HardwareOverride {
                    cpus: Some(2),
                    ..Default::default()
                });
            }),
            ("a memory override", |vm, _, _| {
                vm.spec.hardware_override = Some(HardwareOverride {
                    memory_mi_b: Some(4096),
                    ..Default::default()
                });
            }),
            ("a static address", |vm, _, _| {
                vm.spec.network_overrides = vec![static_override("eth0", "10.0.0.5")];
            }),
            ("a data disk", |_, class, _| {
                let mut extra = class.spec.hardware.disks[0].clone();
                extra.name = "data".into();
                class.spec.hardware.disks.push(extra);
            }),
            ("a second NIC", |_, class, _| {
                let mut extra = class.spec.network.interfaces[0].clone();
                extra.name = "eth1".into();
                class.spec.network.interfaces.push(extra);
            }),
        ];
        for (case, mutate) in cases {
            let mut vm = parent_vm();
            let mut class = parent_class();
            let mut img = ec2_image(EC2_AMI);
            mutate(&mut vm, &mut class, &mut img);
            let e = build_ec2(
                &vm,
                &class,
                &img,
                &ec2_decision(EC2_ZONE_A),
                &ec2_provider(),
                None,
            )
            .unwrap_err();
            assert!(
                matches!(e, InfraBuildError::Unsupported { backend: "ec2", .. }),
                "{case}: {e}"
            );
        }
    }

    #[test]
    fn ec2_disk_size_override_sets_the_root_volume() {
        let mut vm = parent_vm();
        vm.spec.hardware_override = Some(HardwareOverride {
            disk_overrides: vec![DiskOverride {
                name: "os".into(),
                size_gi_b: 250,
            }],
            ..Default::default()
        });
        let m = build_ec2(
            &vm,
            &parent_class(),
            &ec2_image(EC2_AMI),
            &ec2_decision(EC2_ZONE_A),
            &ec2_provider(),
            None,
        )
        .expect("ok");
        assert_eq!(m.spec.root_volume_gi_b, 250);
    }

    #[test]
    fn ec2_machine_for_a_shared_provider_names_its_namespace() {
        let m = build_ec2(
            &in_tenant_namespace(),
            &parent_class(),
            &ec2_image(EC2_AMI),
            &ec2_decision(EC2_ZONE_A),
            &ec2_provider(),
            None,
        )
        .expect("ok");
        assert_eq!(m.metadata.namespace.as_deref(), Some("team-a"));
        assert_eq!(
            m.spec.provider_ref.namespace.as_deref(),
            Some("banlieue-system")
        );
    }

    #[test]
    fn infra_kind_maps_the_ec2_class() {
        assert_eq!(InfraKind::from_provider_class("ec2"), Some(InfraKind::Ec2));
        assert_eq!(PROVIDER_CLASS_EC2, "ec2");
        assert!(CLOUD_PROVIDER_CLASSES.contains(&PROVIDER_CLASS_EC2));
    }

    #[test]
    fn ec2_kind_name_matches_the_crd() {
        use kube::CustomResourceExt;
        assert_eq!(
            InfraKind::Ec2.kind_name(),
            banlieue_api::infrastructure::EC2Machine::crd()
                .spec
                .names
                .kind
        );
    }

    /// The AMI's own root device, as `DescribeImages` recorded it, is the
    /// one the root volume mapping names.
    #[test]
    fn ec2_root_device_comes_from_the_recorded_ami() {
        let mut img = ec2_image(EC2_AMI);
        img.status.as_mut().expect("status").per_provider[0].ec2 =
            Some(banlieue_api::banlieue::Ec2ImageAttributes {
                architecture: banlieue_api::banlieue::Ec2ImageArchitecture::Amd64,
                root_device_name: "/dev/sda1".into(),
                boot_mode: None,
                tpm_support: None,
                ena_support: true,
            });
        let m = build_ec2(
            &parent_vm(),
            &parent_class(),
            &img,
            &ec2_decision(EC2_ZONE_A),
            &ec2_provider(),
            None,
        )
        .expect("ok");
        assert_eq!(m.spec.root_device_name, "/dev/sda1");

        // Another Provider's record is not this one's.
        img.status.as_mut().expect("status").per_provider[0].provider_name = "aws2".into();
        let mut ok_row = ec2_image(EC2_AMI)
            .status
            .expect("status")
            .per_provider
            .remove(0);
        ok_row.ec2 = None;
        img.status
            .as_mut()
            .expect("status")
            .per_provider
            .push(ok_row);
        let m = build_ec2(
            &parent_vm(),
            &parent_class(),
            &img,
            &ec2_decision(EC2_ZONE_A),
            &ec2_provider(),
            None,
        )
        .expect("ok");
        assert_eq!(
            m.spec.root_device_name,
            banlieue_api::infrastructure::DEFAULT_ROOT_DEVICE_NAME,
            "no record for aws1: the default"
        );
    }

    // ------------------------------------------------------------------
    // PCI passthrough (ADR-0136)
    // ------------------------------------------------------------------

    /// Only Cloud Hypervisor passes a device through: every other backend
    /// refuses a class that asks for one, so a VM never comes up without the
    /// GPU its class promised.
    #[test]
    fn a_class_with_a_device_is_refused_on_every_backend_but_cloud_hypervisor() {
        use banlieue_api::banlieue::{DeviceSpec, InstallMode};
        let mut class = parent_class();
        class.spec.hardware.devices = vec![DeviceSpec {
            name: "gpu0".into(),
            device_class: "gpu".into(),
        }];
        let is_unsupported_device = |e: InfraBuildError| match e {
            InfraBuildError::Unsupported { what, .. } => what.contains("PCI device"),
            _ => false,
        };
        let vm = parent_vm();
        let vsphere_raw = BTreeMap::from([
            ("datacenter".to_string(), "dc1".to_string()),
            ("cluster".to_string(), "cluster-a".to_string()),
        ]);
        assert!(is_unsupported_device(
            build_vsphere_machine(
                &vm,
                &class,
                &parent_image(),
                &decision_with_raw(vsphere_raw),
                &parent_provider(),
                None,
            )
            .unwrap_err()
        ));
        assert!(is_unsupported_device(
            build_libvirt(
                &vm,
                &class,
                &libvirt_image(InstallMode::Immediate),
                &libvirt_provider(("network", "default")),
            )
            .unwrap_err()
        ));
        assert!(is_unsupported_device(
            build_pve(&vm, &class, None).unwrap_err()
        ));
        assert!(is_unsupported_device(
            build_az(
                &vm,
                &class,
                &az_image(AZ_IMAGE_VERSION),
                &az_decision("1"),
                &az_provider(),
                None,
            )
            .unwrap_err()
        ));
        assert!(is_unsupported_device(
            build_ec2(
                &vm,
                &class,
                &ec2_image(EC2_AMI),
                &ec2_decision(EC2_ZONE_B),
                &ec2_provider(),
                None,
            )
            .unwrap_err()
        ));
    }
    fn gpu_class() -> VMClass {
        let mut class = parent_class();
        class.spec.hardware.devices = vec![banlieue_api::banlieue::DeviceSpec {
            name: "gpu0".into(),
            device_class: "accel".into(),
        }];
        class
    }

    /// The abstract class resolves through the Provider's deviceClasses to
    /// the host's class, as storage and network classes do (ADR-0136
    /// Decision 3).
    #[test]
    fn a_device_class_resolves_to_the_hosts_class() {
        use banlieue_api::banlieue::{DeviceClassMapping, DeviceClassTarget, InstallMode};
        let mut provider = ch_provider();
        provider.spec.capabilities.device_classes = vec![DeviceClassMapping {
            name: "accel".into(),
            target: DeviceClassTarget {
                host_class: "gpu".into(),
            },
            namespace_selector: None,
            max_per_namespace: None,
        }];
        let m = build_cloud_hypervisor_machine(
            &parent_vm(),
            &gpu_class(),
            &ch_image(InstallMode::Immediate),
            &ch_decision(),
            &provider,
            None,
        )
        .unwrap();
        assert_eq!(
            m.spec.devices,
            vec![banlieue_api::infrastructure::ChDeviceSpec {
                name: "gpu0".into(),
                device_class: "gpu".into(),
            }]
        );
    }

    #[test]
    fn an_unmapped_device_class_is_unresolved() {
        use banlieue_api::banlieue::InstallMode;
        let e = build_ch(
            &parent_vm(),
            &gpu_class(),
            &ch_image(InstallMode::Immediate),
        )
        .unwrap_err();
        assert!(
            matches!(e, InfraBuildError::UnresolvedClass(ref c) if c == "accel"),
            "{e:?}"
        );
    }
    // ------------------------------------------------------------------
    // Nitro Enclaves (ADR-0187 Decision 1, ADR-0197 Decision 1)
    // ------------------------------------------------------------------

    const ENCLAVE_IMAGE_REF: &str = "registry.internal:5000/enclave@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const ENCLAVE_IMAGE_REF_OLD: &str = "registry.internal:5000/enclave@sha256:fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
    const EIF_SHA256: &str = "89abcdef0123456789abcdef0123456789abcdef0123456789abcdef01234567";
    const PCR_HEX: &str = "000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000";

    /// `parent_class()` with an enclave of 2 vCPUs and 2 GiB.
    fn enclave_class() -> VMClass {
        let mut class = parent_class();
        class.spec.nitro_enclave = Some(banlieue_api::banlieue::NitroEnclaveSpec {
            cpus: 2,
            memory_mi_b: 2048,
        });
        class
    }

    /// `ec2_image(EC2_AMI)` declaring an EIF, with the measurements the
    /// image builder recorded for `measured` (none when `None`).
    fn ec2_enclave_image(measured: Option<&str>) -> VMImage {
        let mut img = ec2_image(EC2_AMI);
        img.spec.enclave_image = Some(ENCLAVE_IMAGE_REF.into());
        if let Some(status) = img.status.as_mut() {
            status.enclave_measurements =
                measured.map(|image| banlieue_api::banlieue::EnclaveMeasurements {
                    image: image.into(),
                    pcr0: PCR_HEX.into(),
                    pcr1: PCR_HEX.into(),
                    pcr2: PCR_HEX.into(),
                    pcr8: None,
                    eif_sha256: EIF_SHA256.into(),
                });
        }
        img
    }

    fn build_enclave(
        class: &VMClass,
        image: &VMImage,
        user_data: Option<&str>,
    ) -> Result<banlieue_api::infrastructure::EC2Machine, InfraBuildError> {
        build_ec2(
            &parent_vm(),
            class,
            image,
            &ec2_decision(EC2_ZONE_A),
            &ec2_provider(),
            user_data,
        )
    }

    /// A class with `nitroEnclave` asks EC2 for enclaves and carries the
    /// frozen request; an image without an EIF leaves the digest out, so the
    /// guest carves only.
    #[test]
    fn ec2_enclave_class_builds_an_enclave_machine() {
        let m = build_enclave(&enclave_class(), &ec2_image(EC2_AMI), None).expect("built");
        assert!(m.spec.enclave_enabled);
        assert_eq!(
            m.spec.nitro_enclave,
            Some(banlieue_api::infrastructure::Ec2NitroEnclave {
                cpus: 2,
                memory_mi_b: 2048,
                image_sha256: None,
            })
        );
    }

    #[test]
    fn ec2_class_without_an_enclave_builds_a_plain_machine() {
        let m = build_ec2_default(&ec2_decision(EC2_ZONE_A)).expect("built");
        assert!(!m.spec.enclave_enabled);
        assert_eq!(m.spec.nitro_enclave, None);
    }

    /// An image that declares an EIF hands the guest the measured file's
    /// SHA-256, so the guest starts only what was measured (ADR-0197
    /// Decision 2, point 5).
    #[test]
    fn ec2_enclave_image_carries_the_measured_eif_digest() {
        let m = build_enclave(
            &enclave_class(),
            &ec2_enclave_image(Some(ENCLAVE_IMAGE_REF)),
            None,
        )
        .expect("built");
        assert_eq!(
            m.spec.nitro_enclave.and_then(|e| e.image_sha256).as_deref(),
            Some(EIF_SHA256)
        );
    }

    /// An EIF not measured yet, or measured for another `enclaveImage` (a
    /// rebuild in progress), is waited for, never built without its digest.
    #[test]
    fn ec2_enclave_image_without_its_measurements_waits() {
        for measured in [None, Some(ENCLAVE_IMAGE_REF_OLD)] {
            let err =
                build_enclave(&enclave_class(), &ec2_enclave_image(measured), None).unwrap_err();
            assert!(
                matches!(err, InfraBuildError::MissingEnclaveMeasurements { .. }),
                "{measured:?}: {err:?}"
            );
            let message = err.to_string();
            assert!(message.contains("enclaveMeasurements"), "{message}");
            assert!(message.contains("waits"), "{message}");
        }
    }

    /// The enclave envelope takes part of EC2's 16,384 bytes, so user data
    /// that fits a plain machine can be refused for an enclave one.
    #[test]
    fn ec2_enclave_machine_user_data_has_a_smaller_budget() {
        let user_data = format!(
            "#cloud-config\n#{}\n",
            "x".repeat(banlieue_api::infrastructure::EC2_MAX_ENCLAVE_USER_DATA_BYTES)
        );
        build_enclave(&parent_class(), &ec2_image(EC2_AMI), Some(&user_data))
            .expect("fits a plain machine");
        let err =
            build_enclave(&enclave_class(), &ec2_image(EC2_AMI), Some(&user_data)).unwrap_err();
        assert!(matches!(err, InfraBuildError::InvalidSpec(_)), "{err:?}");
    }

    /// Once the machine exists it is built from the class without its
    /// enclave, as without devices: the live machine's own setting is kept
    /// ([`keep_enclave`]), so a class edit never touches it.
    #[test]
    fn an_existing_machine_is_built_from_the_class_without_its_enclave() {
        let class = enclave_class();
        assert!(class_for_build(&class, false).spec.nitro_enclave.is_some());
        let built = class_for_build(&class, true);
        assert!(built.spec.nitro_enclave.is_none());
        assert_eq!(built.spec.hardware.cpus, class.spec.hardware.cpus);
        assert!(matches!(
            class_for_build(&parent_class(), true),
            std::borrow::Cow::Borrowed(_)
        ));
    }

    /// The rebuilt machine keeps the enclave it was launched with, whatever
    /// the class says now: added, removed or resized.
    #[test]
    fn an_existing_ec2_machine_keeps_its_enclave() {
        let live = build_enclave(&enclave_class(), &ec2_image(EC2_AMI), None).expect("built");

        // The class lost its enclave (or the image re-measures): rebuilt
        // from the frozen class, the live request stays.
        let mut rebuilt = build_enclave(
            &class_for_build(&enclave_class(), true),
            &ec2_image(EC2_AMI),
            None,
        )
        .expect("built");
        assert!(!rebuilt.spec.enclave_enabled);
        keep_enclave(&mut rebuilt, Some(&live)).expect("kept");
        assert!(rebuilt.spec.enclave_enabled);
        assert_eq!(rebuilt.spec.nitro_enclave, live.spec.nitro_enclave);

        // A plain machine stays plain when the class gains an enclave.
        let plain = build_enclave(&parent_class(), &ec2_image(EC2_AMI), None).expect("built");
        let mut rebuilt = build_enclave(
            &class_for_build(&enclave_class(), true),
            &ec2_image(EC2_AMI),
            None,
        )
        .expect("built");
        keep_enclave(&mut rebuilt, Some(&plain)).expect("kept");
        assert!(!rebuilt.spec.enclave_enabled);
        assert_eq!(rebuilt.spec.nitro_enclave, None);

        // A new machine keeps what it was built with.
        let mut fresh = build_enclave(&enclave_class(), &ec2_image(EC2_AMI), None).expect("built");
        keep_enclave(&mut fresh, None).expect("new");
        assert!(fresh.spec.enclave_enabled);
    }

    /// Keeping a live enclave re-checks the spec, so user data over the
    /// enclave budget is reported, not applied.
    #[test]
    fn keeping_an_enclave_rechecks_the_user_data_budget() {
        let live = build_enclave(&enclave_class(), &ec2_image(EC2_AMI), None).expect("built");
        let user_data = format!(
            "#cloud-config\n#{}\n",
            "x".repeat(banlieue_api::infrastructure::EC2_MAX_ENCLAVE_USER_DATA_BYTES)
        );
        let mut rebuilt = build_enclave(
            &class_for_build(&enclave_class(), true),
            &ec2_image(EC2_AMI),
            Some(&user_data),
        )
        .expect("fits without the enclave");
        let err = keep_enclave(&mut rebuilt, Some(&live)).unwrap_err();
        assert!(matches!(err, InfraBuildError::InvalidSpec(_)), "{err:?}");
    }

    /// Every builder but ec2 refuses a class with an enclave, behind the
    /// scheduler: a VM that asked for one never gets a plain VM.
    #[test]
    fn every_other_builder_refuses_an_enclave_class() {
        let class = enclave_class();
        let vm = parent_vm();
        let image = parent_image();
        let decision = decision_with_raw(BTreeMap::new());
        let provider = parent_provider();
        let results: [(&str, Result<(), InfraBuildError>); 5] = [
            (
                PROVIDER_CLASS_VSPHERE,
                build_vsphere_machine(&vm, &class, &image, &decision, &provider, None).map(|_| ()),
            ),
            (
                PROVIDER_CLASS_LIBVIRT,
                build_libvirt_machine(&vm, &class, &image, &decision, &provider, None).map(|_| ()),
            ),
            (
                PROVIDER_CLASS_CLOUD_HYPERVISOR,
                build_cloud_hypervisor_machine(&vm, &class, &image, &decision, &provider, None)
                    .map(|_| ()),
            ),
            (
                PROVIDER_CLASS_PROXMOX,
                build_proxmox_machine(&vm, &class, &image, &decision, &provider, None).map(|_| ()),
            ),
            (
                PROVIDER_CLASS_AZURE,
                build_azure_virtual_machine(&vm, &class, &image, &decision, &provider, None)
                    .map(|_| ()),
            ),
        ];
        for (backend, result) in results {
            let err = result.expect_err(backend);
            assert!(
                matches!(err, InfraBuildError::Refused { provider_class, .. } if provider_class == backend),
                "{backend}: {err:?}"
            );
            let message = err.to_string();
            assert!(message.contains("nitroEnclave"), "{backend}: {message}");
        }
    }

    /// A machine whose image re-measures while it runs keeps running: like a
    /// republishing image, the missing measurements only gate a new machine.
    #[test]
    fn a_provisioned_machine_survives_missing_enclave_measurements() {
        let err = InfraBuildError::MissingEnclaveMeasurements {
            image: "i".into(),
            enclave_image: ENCLAVE_IMAGE_REF.into(),
        };
        assert!(err.waits_for_image());
        assert!(!InfraBuildError::InvalidSpec("x".into()).waits_for_image());
    }

    // ------------------------------------------------------------------
    // Devices are fixed when the machine is created (ADR-0136; review #1)
    // ------------------------------------------------------------------

    /// A VM whose infra CR exists is rebuilt from its class without devices:
    /// an edit to the class (devices added, a mapping removed) can neither
    /// fail the immutable field's apply nor refuse a running VM on a backend
    /// that cannot pass a device through.
    #[test]
    fn an_existing_machine_is_built_from_the_class_without_devices() {
        let class = gpu_class();
        assert_eq!(
            class_for_build(&class, false).spec.hardware.devices.len(),
            1
        );
        let built = class_for_build(&class, true);
        assert!(built.spec.hardware.devices.is_empty());
        // The rest of the class is untouched.
        assert_eq!(built.spec.hardware.cpus, class.spec.hardware.cpus);
        // And so a vSphere VM created before its class gained a device keeps
        // being rebuilt, where a new one is refused.
        let vsphere_raw = BTreeMap::from([
            ("datacenter".to_string(), "dc1".to_string()),
            ("cluster".to_string(), "cluster-a".to_string()),
        ]);
        let build = |c: &VMClass| {
            build_vsphere_machine(
                &parent_vm(),
                c,
                &parent_image(),
                &decision_with_raw(vsphere_raw.clone()),
                &parent_provider(),
                None,
            )
        };
        assert!(build(&class_for_build(&class, false)).is_err());
        assert!(build(&class_for_build(&class, true)).is_ok());
    }

    /// The rebuilt Cloud Hypervisor machine carries exactly the devices it
    /// was created with, whatever the class or the Provider says now.
    #[test]
    fn an_existing_cloud_hypervisor_machine_keeps_its_devices() {
        use banlieue_api::banlieue::InstallMode;
        use banlieue_api::infrastructure::ChDeviceSpec;
        let created = vec![ChDeviceSpec {
            name: "gpu0".into(),
            device_class: "gpu".into(),
        }];
        let mut m = build_ch(
            &parent_vm(),
            &parent_class(),
            &ch_image(InstallMode::Immediate),
        )
        .unwrap();
        keep_devices(&mut m, Some(created.clone()));
        assert_eq!(m.spec.devices, created);
        // One created without devices stays without.
        let mut m = build_ch(
            &parent_vm(),
            &parent_class(),
            &ch_image(InstallMode::Immediate),
        )
        .unwrap();
        keep_devices(&mut m, Some(Vec::new()));
        assert!(m.spec.devices.is_empty());
        // A new machine (nothing to keep) is left as built.
        let mut m = build_ch(
            &parent_vm(),
            &parent_class(),
            &ch_image(InstallMode::Immediate),
        )
        .unwrap();
        m.spec.devices = created.clone();
        keep_devices(&mut m, None);
        assert_eq!(m.spec.devices, created);
    }
}
