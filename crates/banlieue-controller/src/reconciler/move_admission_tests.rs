// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for [`super::super::move_admission`] (ADR-0127 Decisions 2 and 3).
//!
//! One healthy zone of Cloud Hypervisor hosts, then one property changed per test.

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use banlieue_api::banlieue::{
        Architecture, DiskSpec, FEATURE_MOVE, FailureDomain, FailureDomainAttributes,
        FailureDomainCapacity, GuestAgent, HardwareSpec, Heartbeat, ImagePerProviderStatus,
        ImageSource, ImageSourceKind, LABEL_UNSCHEDULABLE, LABEL_ZONE, MigrationPolicy, MovePhase,
        MoveTarget, NetworkClassMapping, NetworkInterfaceSpec, NetworkSpec, OsFamily,
        PlacementSpec, Provider, ProviderCapabilities, ProviderConnection, ProviderSpec,
        ProviderStatus, ProviderWorkloadStatus, RAW_CPU_MODEL, RAW_MOVE_ENDPOINT,
        RAW_STORAGE_WITHOUT_REFLINK, RAW_VMM, ScheduledPlacement, StorageClassMapping, VMClass,
        VMClassSpec, VMImage, VMImageSpec, VMImageStatus, VirtualMachine, VirtualMachineMove,
        VirtualMachineMoveSpec, VirtualMachineMoveStatus, VirtualMachineSpec, VirtualMachineStatus,
        move_reasons,
    };
    use banlieue_api::common::{
        DiskProvisioning, Firmware, IpamShape, LabelSelector, LocalObjectReference, PowerState,
    };
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::{Condition, Time};
    use kube::core::ObjectMeta;

    use super::super::*;

    const NS: &str = "apps";
    const VMM: &str = "cloud-hypervisor v53.0";
    const CPU: &str = "Intel(R) Xeon(R) CPU E5-2630 v3 @ 2.40GHz";

    // --- Builders ------------------------------------------------------------

    fn lbls(kv: &[(&str, &str)]) -> BTreeMap<String, String> {
        kv.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn ready() -> Condition {
        Condition {
            type_: "Ready".into(),
            status: "True".into(),
            reason: "Reconciled".into(),
            message: String::new(),
            observed_generation: None,
            last_transition_time: Time(k8s_openapi::jiff::Timestamp::UNIX_EPOCH),
        }
    }

    /// A healthy Cloud Hypervisor host in zone `z1`: one failure domain with
    /// the `move` feature, `ssd` storage that reflinks, the `zone` network,
    /// 16 CPUs and `free_mi_b` MiB of memory a guest could take now.
    fn host(name: &str, free_mi_b: u64) -> Provider {
        let mut raw = BTreeMap::new();
        raw.insert(RAW_VMM.to_string(), VMM.to_string());
        raw.insert(RAW_CPU_MODEL.to_string(), CPU.to_string());
        raw.insert(RAW_MOVE_ENDPOINT.to_string(), "192.0.2.12:7443".to_string());
        Provider {
            metadata: ObjectMeta {
                name: Some(name.into()),
                namespace: Some("banlieue-system".into()),
                labels: Some(lbls(&[(LABEL_ZONE, "z1")])),
                ..Default::default()
            },
            spec: ProviderSpec {
                provider_class_ref: LocalObjectReference {
                    name: "cloud-hypervisor".into(),
                },
                connection: ProviderConnection {
                    endpoint: format!("ch://{name}.home.example"),
                    credentials_ref: None,
                    insecure_skip_tls_verify: false,
                    ca_bundle: None,
                    azure: None,
                    ec2: None,
                    lambda_microvms: None,
                },
                capabilities: ProviderCapabilities {
                    instance_sizes: Vec::new(),
                    device_classes: Vec::new(),
                    storage_classes: vec![StorageClassMapping {
                        name: "ssd".into(),
                        target: Some(BTreeMap::from([("path".into(), "/srv/banlieue/ch".into())])),
                        ..Default::default()
                    }],
                    network_classes: vec![NetworkClassMapping {
                        name: "zone".into(),
                        target: Some(BTreeMap::from([("bridge".into(), "br-zone".into())])),
                        ..Default::default()
                    }],
                    features: vec![],
                },
                paused: false,
                use_content_library: false,
                failure_domain_name_overrides: Vec::new(),
                attestation: None,
                scheduling: None,
                namespace_selector: None,
            },
            status: Some(ProviderStatus {
                failure_domains: vec![FailureDomain {
                    name: name.into(),
                    labels: BTreeMap::new(),
                    attributes: FailureDomainAttributes {
                        available_storage_classes: vec!["ssd".into()],
                        available_network_classes: vec!["zone".into()],
                        features: vec![FEATURE_MOVE.into()],
                        raw,
                        capacity: Some(FailureDomainCapacity {
                            cpus: Some(16),
                            memory_mi_b: Some(32_768),
                            memory_overhead_mi_b_per_vm: Some(64),
                            memory_available_mi_b: Some(free_mi_b),
                            storage: Vec::new(),
                            devices: Vec::new(),
                            mac_hosts: None,
                        }),
                    },
                }],
                conditions: vec![ready()],
                workload: Some(ProviderWorkloadStatus {
                    heartbeat: Some(Heartbeat::Alive),
                    ..Default::default()
                }),
                observed_generation: None,
                ek_ca_certificates: vec![],
                zone_skips: Vec::new(),
            }),
        }
    }

    fn attrs(p: &mut Provider) -> &mut FailureDomainAttributes {
        &mut p.status.as_mut().unwrap().failure_domains[0].attributes
    }

    fn class() -> VMClass {
        VMClass {
            metadata: ObjectMeta {
                name: Some("c".into()),
                ..Default::default()
            },
            spec: VMClassSpec {
                hardware: HardwareSpec {
                    cpus: 2,
                    memory_mi_b: 2048,
                    disks: vec![DiskSpec {
                        name: "os".into(),
                        size_gi_b: 10,
                        storage_class: "ssd".into(),
                        provisioning: DiskProvisioning::Thin,
                    }],
                    devices: Vec::new(),
                },
                network: NetworkSpec {
                    interfaces: vec![NetworkInterfaceSpec {
                        name: "eth0".into(),
                        network_class: "zone".into(),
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

    /// Ready on the source only: the disk moves with the VM, so the image's
    /// readiness on a destination must not matter.
    fn image() -> VMImage {
        VMImage {
            metadata: ObjectMeta {
                name: Some("i".into()),
                ..Default::default()
            },
            spec: VMImageSpec {
                os_family: OsFamily::Linux,
                os_distribution: "debian".into(),
                os_version: "13".into(),
                architecture: Architecture::Amd64,
                guest_agent: GuestAgent::CloudInit,
                sources: vec![ImageSource {
                    provider_class: "cloud-hypervisor".into(),
                    kind: ImageSourceKind::Url,
                    reference: "https://images.example.com/debian-13.raw".into(),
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
                    provider_name: "src".into(),
                    provider_namespace: "banlieue-system".into(),
                    ready: true,
                    resolved_ref: Some("/srv/banlieue/images/debian-13.raw".into()),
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

    /// `web-0`, running on `src`.
    fn vm() -> VirtualMachine {
        VirtualMachine {
            metadata: ObjectMeta {
                name: Some("web-0".into()),
                namespace: Some(NS.into()),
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
            status: Some(VirtualMachineStatus {
                scheduled: Some(ScheduledPlacement {
                    provider_name: "src".into(),
                    provider_class: "cloud-hypervisor".into(),
                    failure_domain: "src".into(),
                    resolved_storage: vec![],
                    resolved_networks: vec![],
                    scheduled_at: None,
                }),
                observed_power_state: Some(PowerState::PoweredOn),
                ..Default::default()
            }),
        }
    }

    fn a_move(name: &str, vm: &str, created_s: i64) -> VirtualMachineMove {
        let mut m = VirtualMachineMove::new(
            name,
            VirtualMachineMoveSpec {
                vm_ref: LocalObjectReference { name: vm.into() },
                target: None,
            },
        );
        m.metadata.namespace = Some(NS.into());
        m.metadata.creation_timestamp = Some(Time(
            k8s_openapi::jiff::Timestamp::from_second(created_s).unwrap(),
        ));
        m
    }

    struct World {
        mv: VirtualMachineMove,
        vm: VirtualMachine,
        class: VMClass,
        image: VMImage,
        providers: Vec<Provider>,
        moves: Vec<VirtualMachineMove>,
        guarded: bool,
        /// What the guest's running VMM reports (`status.vmmVersion` of its machine).
        guest_vmm: Option<String>,
    }

    /// `web-0` on `src`, with `roomy` and `tight` as possible destinations.
    fn world() -> World {
        let mv = a_move("drain-web-0", "web-0", 100);
        World {
            moves: vec![mv.clone()],
            mv,
            vm: vm(),
            class: class(),
            image: image(),
            providers: vec![
                host("src", 20_000),
                host("roomy", 24_000),
                host("tight", 8_000),
            ],
            guarded: true,
            guest_vmm: Some("53.0.0".into()),
        }
    }

    impl World {
        fn admit(&self) -> Result<Admitted, Rejection> {
            let classes = [self.class.clone()];
            admit(&MoveInputs {
                mv: &self.mv,
                vm: &self.vm,
                class: &self.class,
                image: &self.image,
                providers: &self.providers,
                existing_vms: std::slice::from_ref(&self.vm),
                classes: &classes,
                moves: &self.moves,
                move_fields_guarded: self.guarded,
                source_vmm_version: self.guest_vmm.as_deref(),
            })
        }

        fn rejected(&self) -> &'static str {
            match self.admit() {
                Ok(a) => panic!("admitted to {}", a.destination.provider_name),
                Err(r) => r.reason,
            }
        }

        fn provider(&mut self, name: &str) -> &mut Provider {
            self.providers
                .iter_mut()
                .find(|p| p.metadata.name.as_deref() == Some(name))
                .unwrap()
        }
    }

    // --- Admitted ------------------------------------------------------------

    #[test]
    fn a_move_goes_where_the_most_memory_is_left() {
        let a = world().admit().unwrap();
        assert_eq!(a.source, "src");
        assert_eq!(a.source_failure_domain, "src");
        assert_eq!(a.destination.provider_name, "roomy");
        assert_eq!(a.destination.failure_domain_name, "roomy");
    }

    #[test]
    fn the_image_need_not_be_ready_on_the_destination() {
        // The fixture's image is ready on `src` only; the disk travels with the VM.
        assert!(world().admit().is_ok());
    }

    #[test]
    fn a_named_target_is_used_even_with_less_memory_left() {
        let mut w = world();
        w.mv.spec.target = Some(MoveTarget {
            provider_name: Some("tight".into()),
            provider_selector: None,
        });
        assert_eq!(w.admit().unwrap().destination.provider_name, "tight");
    }

    #[test]
    fn a_target_selector_narrows_the_destinations() {
        let mut w = world();
        w.provider("tight")
            .metadata
            .labels
            .as_mut()
            .unwrap()
            .insert("rack".into(), "b".into());
        w.mv.spec.target = Some(MoveTarget {
            provider_name: None,
            provider_selector: Some(LabelSelector {
                match_labels: lbls(&[("rack", "b")]),
                match_expressions: vec![],
            }),
        });
        assert_eq!(w.admit().unwrap().destination.provider_name, "tight");
    }

    #[test]
    fn ties_on_memory_are_broken_by_name() {
        let mut w = world();
        attrs(w.provider("tight"))
            .capacity
            .as_mut()
            .unwrap()
            .memory_available_mi_b = Some(24_000);
        assert_eq!(w.admit().unwrap().destination.provider_name, "roomy");
    }

    // --- Rejected: the request and the VM -----------------------------------

    #[test]
    fn without_the_move_fields_policy_nothing_moves() {
        let mut w = world();
        w.guarded = false;
        assert_eq!(w.rejected(), move_reasons::MOVE_FIELDS_UNGUARDED);
    }

    #[test]
    fn an_earlier_unfinished_move_of_the_vm_blocks_a_second() {
        let mut w = world();
        let earlier = a_move("first", "web-0", 50);
        w.moves.push(earlier);
        assert_eq!(w.rejected(), move_reasons::MOVE_IN_PROGRESS);
    }

    #[test]
    fn a_finished_or_later_move_or_another_vms_does_not_block() {
        let mut w = world();
        let mut done = a_move("done", "web-0", 10);
        done.status = Some(VirtualMachineMoveStatus {
            phase: MovePhase::Succeeded,
            ..Default::default()
        });
        w.moves.push(done);
        w.moves.push(a_move("later", "web-0", 200));
        w.moves.push(a_move("other", "web-1", 10));
        assert!(w.admit().is_ok());
    }

    #[test]
    fn migration_policy_never_covers_a_move() {
        let mut w = world();
        w.vm.spec.migration_policy = MigrationPolicy::Never;
        assert_eq!(w.rejected(), move_reasons::MIGRATION_POLICY_NEVER);
    }

    #[test]
    fn only_cloud_hypervisor_vms_move() {
        let mut w = world();
        w.vm.status
            .as_mut()
            .unwrap()
            .scheduled
            .as_mut()
            .unwrap()
            .provider_class = "libvirt".into();
        assert_eq!(w.rejected(), move_reasons::MOVE_UNSUPPORTED);
        let mut w = world();
        w.vm.status.as_mut().unwrap().scheduled = None;
        assert_eq!(w.rejected(), move_reasons::MOVE_UNSUPPORTED);
    }

    /// ADR-0169 Decision 4: a Lambda MicroVM is never moved, and the
    /// rejection names the class and the object.
    #[test]
    fn a_lambda_microvm_is_refused_naming_the_class() {
        let mut w = world();
        w.vm.status
            .as_mut()
            .unwrap()
            .scheduled
            .as_mut()
            .unwrap()
            .provider_class = "lambda-microvms".into();
        let r = w.admit().expect_err("refused");
        assert_eq!(r.reason, move_reasons::MOVE_UNSUPPORTED);
        assert!(r.message.contains("lambda-microvms"), "{}", r.message);
        assert!(r.message.contains("VirtualMachineMove"), "{}", r.message);
    }

    #[test]
    fn a_vtpm_vm_does_not_move_until_stage_2() {
        let mut w = world();
        w.class.spec.tpm_enabled = true;
        assert_eq!(w.rejected(), move_reasons::VTPM_NOT_MOVABLE);
    }

    /// ADR-0136 Decision 10: a VM whose class passes a PCI device through is
    /// refused until a later decision says how its device is granted on the
    /// destination.
    #[test]
    fn a_vm_with_a_pci_device_does_not_move() {
        let mut w = world();
        w.class.spec.hardware.devices = vec![banlieue_api::banlieue::DeviceSpec {
            name: "gpu0".into(),
            device_class: "accel".into(),
        }];
        assert_eq!(w.rejected(), move_reasons::DEVICES_NOT_MOVABLE);
    }

    #[test]
    fn a_vm_that_is_not_running_does_not_move() {
        let mut w = world();
        w.vm.status.as_mut().unwrap().observed_power_state = Some(PowerState::PoweredOff);
        assert_eq!(w.rejected(), move_reasons::NOT_RUNNING);
        let mut w = world();
        w.vm.status.as_mut().unwrap().observed_power_state = None;
        assert_eq!(w.rejected(), move_reasons::NOT_RUNNING);
    }

    #[test]
    fn a_deferred_install_moves_only_once_the_guest_is_ready() {
        let mut w = world();
        w.image.spec.template = Some(banlieue_api::banlieue::VMImageTemplate {
            install_mode: banlieue_api::banlieue::InstallMode::Deferred,
            ..Default::default()
        });
        assert_eq!(w.rejected(), move_reasons::NOT_RUNNING);
        w.vm.status.as_mut().unwrap().conditions.push(Condition {
            type_: "GuestReady".into(),
            ..ready()
        });
        assert!(w.admit().is_ok());
    }

    // --- Rejected: the source ------------------------------------------------

    #[test]
    fn a_source_in_no_zone_cannot_move_anything() {
        let mut w = world();
        w.provider("src").metadata.labels = Some(BTreeMap::new());
        assert_eq!(w.rejected(), move_reasons::NOT_IN_A_ZONE);
        let mut w = world();
        w.provider("src").metadata.labels = Some(lbls(&[(LABEL_ZONE, "")]));
        assert_eq!(w.rejected(), move_reasons::NOT_IN_A_ZONE);
    }

    #[test]
    fn a_source_without_the_move_feature_cannot_move_anything() {
        let mut w = world();
        attrs(w.provider("src")).features.clear();
        assert_eq!(w.rejected(), move_reasons::MOVE_UNSUPPORTED);
    }

    #[test]
    fn storage_that_does_not_reflink_cannot_be_moved() {
        let mut w = world();
        attrs(w.provider("src"))
            .raw
            .insert(RAW_STORAGE_WITHOUT_REFLINK.into(), "scratch,ssd".into());
        assert_eq!(w.rejected(), move_reasons::STORAGE_WITHOUT_REFLINK);
        let mut w = world();
        attrs(w.provider("src"))
            .raw
            .insert(RAW_STORAGE_WITHOUT_REFLINK.into(), "scratch".into());
        assert!(w.admit().is_ok(), "only the VM's own storage classes count");
    }

    // --- Rejected or skipped: destinations -----------------------------------

    /// Applies `change` to every destination and returns the reason.
    fn every_destination(change: impl Fn(&mut Provider)) -> &'static str {
        let mut w = world();
        change(w.provider("roomy"));
        change(w.provider("tight"));
        w.rejected()
    }

    #[test]
    fn a_destination_in_another_zone_or_none_is_never_used() {
        assert_eq!(
            every_destination(|p| {
                p.metadata.labels = Some(lbls(&[(LABEL_ZONE, "z2")]));
            }),
            move_reasons::NO_DESTINATION
        );
        assert_eq!(
            every_destination(|p| p.metadata.labels = Some(BTreeMap::new())),
            move_reasons::NO_DESTINATION
        );
    }

    #[test]
    fn a_cordoned_stale_or_unready_destination_is_never_used() {
        assert_eq!(
            every_destination(|p| {
                p.metadata
                    .labels
                    .as_mut()
                    .unwrap()
                    .insert(LABEL_UNSCHEDULABLE.into(), "true".into());
            }),
            move_reasons::NO_DESTINATION
        );
        assert_eq!(
            every_destination(|p| {
                p.status
                    .as_mut()
                    .unwrap()
                    .workload
                    .as_mut()
                    .unwrap()
                    .heartbeat = Some(Heartbeat::Stale);
            }),
            move_reasons::NO_DESTINATION
        );
        assert_eq!(
            every_destination(|p| {
                p.status
                    .as_mut()
                    .unwrap()
                    .workload
                    .as_mut()
                    .unwrap()
                    .heartbeat = Some(Heartbeat::Absent);
            }),
            move_reasons::NO_DESTINATION
        );
        assert_eq!(
            every_destination(|p| p.status.as_mut().unwrap().conditions.clear()),
            move_reasons::NO_DESTINATION
        );
    }

    #[test]
    fn a_destination_without_the_move_feature_storage_or_room_is_never_used() {
        assert_eq!(
            every_destination(|p| attrs(p).features.clear()),
            move_reasons::NO_DESTINATION
        );
        assert_eq!(
            every_destination(|p| attrs(p).available_storage_classes.clear()),
            move_reasons::NO_DESTINATION
        );
        assert_eq!(
            every_destination(|p| {
                attrs(p).capacity.as_mut().unwrap().memory_available_mi_b = Some(1024);
            }),
            move_reasons::NO_DESTINATION
        );
    }

    /// ADR-0180 Decision 3: the source connects only where the destination's host publishes, so
    /// a host that publishes no endpoint is not a destination, as if it did not advertise `move`.
    #[test]
    fn a_host_that_publishes_no_move_endpoint_is_no_destination() {
        assert_eq!(
            every_destination(|p| {
                attrs(p).raw.remove(RAW_MOVE_ENDPOINT);
            }),
            move_reasons::NO_DESTINATION
        );
    }

    /// A host upgraded to a new VMM keeps running its guests on the old one until each
    /// restarts. Such a guest is not moved: the destination's VMM is the new one, and a
    /// migration between two VMM versions is what Decision 3 rules out.
    #[test]
    fn a_guest_still_on_an_older_vmm_than_its_host_does_not_move() {
        let mut w = world();
        w.guest_vmm = Some("52.0.0".into());
        assert_eq!(w.rejected(), move_reasons::GUEST_VMM_DIFFERS);
        let Err(r) = w.admit() else { unreachable!() };
        assert!(
            r.message.contains("52.0") && r.message.contains("53.0"),
            "{}",
            r.message
        );
    }

    /// Fail closed: a guest whose machine reports no VMM version (an older provider, or a
    /// VMM it could not reach) is not moved.
    #[test]
    fn a_guest_whose_vmm_version_is_unknown_does_not_move() {
        let mut w = world();
        w.guest_vmm = None;
        assert_eq!(w.rejected(), move_reasons::GUEST_VMM_DIFFERS);
    }

    /// The versions compare by major and minor: `55.0.0` from the VMM, `v55.0` in the host's
    /// `raw.vmm`.
    #[test]
    fn a_guest_on_its_hosts_vmm_moves() {
        let mut w = world();
        w.guest_vmm = Some("v53.0".into());
        assert!(w.admit().is_ok());
        w.guest_vmm = Some("53.0.0".into());
        assert!(w.admit().is_ok());
    }

    #[test]
    fn hosts_with_another_vmm_or_cpu_model_differ() {
        assert_eq!(
            every_destination(|p| {
                attrs(p)
                    .raw
                    .insert(RAW_VMM.into(), "cloud-hypervisor v54.0".into());
            }),
            move_reasons::HOSTS_DIFFER
        );
        assert_eq!(
            every_destination(|p| {
                attrs(p)
                    .raw
                    .insert(RAW_CPU_MODEL.into(), "AMD EPYC 7302".into());
            }),
            move_reasons::HOSTS_DIFFER
        );
    }

    #[test]
    fn a_named_target_in_another_zone_says_so() {
        let mut w = world();
        w.provider("tight").metadata.labels = Some(lbls(&[(LABEL_ZONE, "z2")]));
        w.mv.spec.target = Some(MoveTarget {
            provider_name: Some("tight".into()),
            provider_selector: None,
        });
        assert_eq!(w.rejected(), move_reasons::NOT_IN_A_ZONE);
    }

    #[test]
    fn the_source_is_never_its_own_destination() {
        let mut w = world();
        w.providers
            .retain(|p| p.metadata.name.as_deref() == Some("src"));
        assert_eq!(w.rejected(), move_reasons::NO_DESTINATION);
    }

    #[test]
    fn a_destination_the_vm_placement_forbids_is_never_used() {
        let mut w = world();
        w.vm.spec.placement.provider_selector = Some(LabelSelector {
            match_labels: lbls(&[("tier", "gold")]),
            match_expressions: vec![],
        });
        w.provider("src")
            .metadata
            .labels
            .as_mut()
            .unwrap()
            .insert("tier".into(), "gold".into());
        assert_eq!(w.rejected(), move_reasons::NO_DESTINATION);
    }

    #[test]
    fn a_rejection_names_the_destinations_and_why() {
        let mut w = world();
        attrs(w.provider("roomy")).features.clear();
        w.provider("tight").metadata.labels = Some(lbls(&[(LABEL_ZONE, "z2")]));
        let r = w.admit().unwrap_err();
        assert_eq!(r.reason, move_reasons::NO_DESTINATION);
        assert!(r.message.contains("roomy"), "{}", r.message);
        assert!(r.message.contains("tight"), "{}", r.message);
    }

    #[test]
    fn admit_to_rebuilds_the_decision_for_the_recorded_destination() {
        // CreateDestination re-checks the destination admission chose, not the best one now.
        let w = world();
        let classes = [w.class.clone()];
        let i = MoveInputs {
            mv: &w.mv,
            vm: &w.vm,
            class: &w.class,
            image: &w.image,
            providers: &w.providers,
            existing_vms: std::slice::from_ref(&w.vm),
            classes: &classes,
            moves: &w.moves,
            move_fields_guarded: w.guarded,
            source_vmm_version: w.guest_vmm.as_deref(),
        };
        assert_eq!(
            admit_to(&i, "tight").unwrap().destination.provider_name,
            "tight"
        );
        assert_eq!(
            admit_to(&i, "gone").unwrap_err().reason,
            move_reasons::NO_DESTINATION
        );
    }

    #[test]
    fn the_destination_image_carries_the_source_boot_reference() {
        // The destination machine is built like any other, and the builder needs a resolved
        // reference on the destination; the disk itself is copied, so it is the source's.
        let w = world();
        let roomy = w
            .providers
            .iter()
            .find(|p| p.metadata.name.as_deref() == Some("roomy"))
            .unwrap();
        let img =
            image_for_destination(&w.image, roomy, Some("/srv/banlieue/images/debian-13.raw"));
        let e = img
            .status
            .as_ref()
            .unwrap()
            .per_provider
            .iter()
            .find(|e| e.provider_name == "roomy")
            .unwrap();
        assert!(e.ready);
        assert_eq!(
            e.resolved_ref.as_deref(),
            Some("/srv/banlieue/images/debian-13.raw")
        );
        // A provider the image is already ready on keeps its own reference.
        let src = w
            .providers
            .iter()
            .find(|p| p.metadata.name.as_deref() == Some("src"))
            .unwrap();
        let img = image_for_destination(&w.image, src, Some("/elsewhere.raw"));
        let e = img
            .status
            .as_ref()
            .unwrap()
            .per_provider
            .iter()
            .find(|e| e.provider_name == "src")
            .unwrap();
        assert_eq!(
            e.resolved_ref.as_deref(),
            Some("/srv/banlieue/images/debian-13.raw")
        );
    }
}
