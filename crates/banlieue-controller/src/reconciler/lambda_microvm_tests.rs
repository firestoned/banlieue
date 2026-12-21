// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for [`super::super::lambda_microvm`].

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use banlieue_api::banlieue::{
        Architecture, DeviceSpec, DiskSpec, GuestAgent, HardwareOverride, HardwareSpec,
        ImagePerProviderStatus, ImageSource, ImageSourceKind, InstanceSizeMapping,
        LAMBDA_MICROVM_NETWORK_CONNECTOR_ARN_KEY, LambdaMicrovmImage, LambdaMicrovmImages,
        LambdaMicrovmsConnection, MigrationPolicy, NetworkClassMapping, NetworkInterfaceOverride,
        NetworkInterfaceSpec, NetworkSpec, OsFamily, PlacementSpec, Provider, ProviderCapabilities,
        ProviderConnection, ProviderSpec, TrustedBootSource, VMClass, VMClassSpec, VMImage,
        VMImageSpec, VMImageStatus, VirtualMachine, VirtualMachineSpec,
    };
    use banlieue_api::common::{
        DiskProvisioning, Firmware, FirstBootSealing, IpamShape, LocalObjectReference, PowerState,
        StaticIpamConfig, StaticNetworkShape,
    };
    use banlieue_api::infrastructure::{
        LAMBDA_MICROVM_MAX_RUN_HOOK_PAYLOAD_CHARS, LambdaMicrovmEgressConnector,
        LambdaMicrovmMachine,
    };
    use kube::Resource;
    use kube::core::ObjectMeta;

    use super::super::*;
    use crate::reconciler::infra::{
        CLOUD_PROVIDER_CLASSES, InfraBuildError, InfraKind, PROVIDER_CLASS_LAMBDA_MICROVMS,
    };
    use crate::reconciler::scheduler::Decision;

    const NS: &str = "banlieue-system";
    const PROVIDER: &str = "lmvm1";
    const REGION: &str = "ca-central-1";
    const CLASS: &str = "sandbox-small";
    const IMAGE: &str = "sandbox";
    const SIZE: u32 = 2048;
    const OTHER_SIZE: u32 = 1024;
    const ARN_2048: &str = "arn:aws:lambda:ca-central-1:111122223333:microvm-image:sandbox-2048";
    const ARN_1024: &str = "arn:aws:lambda:ca-central-1:111122223333:microvm-image:sandbox-1024";
    const VERSION_2048: &str = "3";
    const CONNECTOR: &str =
        "arn:aws:lambda:ca-central-1:111122223333:network-connector:isolated-egress";
    const CONNECTOR_B: &str =
        "arn:aws:lambda:ca-central-1:111122223333:network-connector:second-egress";

    fn provider() -> Provider {
        Provider {
            metadata: ObjectMeta {
                name: Some(PROVIDER.into()),
                namespace: Some(NS.into()),
                ..Default::default()
            },
            spec: ProviderSpec {
                provider_class_ref: LocalObjectReference {
                    name: PROVIDER_CLASS_LAMBDA_MICROVMS.into(),
                },
                connection: ProviderConnection {
                    endpoint: "https://lambda.ca-central-1.amazonaws.com".into(),
                    credentials_ref: None,
                    ca_bundle: None,
                    insecure_skip_tls_verify: false,
                    azure: None,
                    ec2: None,
                    lambda_microvms: Some(LambdaMicrovmsConnection {
                        region: REGION.into(),
                        role_arn: "arn:aws:iam::111122223333:role/banlieue-lmvm".into(),
                        architecture: Architecture::Arm64,
                        sts_endpoint: None,
                        service_quotas_endpoint: None,
                        execution_role_arn: None,
                        kms_key_arn: None,
                        idle_policy: None,
                        extra_tags: BTreeMap::new(),
                        publisher: None,
                    }),
                },
                capabilities: ProviderCapabilities {
                    instance_sizes: vec![InstanceSizeMapping {
                        vm_class: CLASS.into(),
                        size: SIZE.to_string(),
                        per_zone: Vec::new(),
                    }],
                    network_classes: vec![
                        connector_class("prod", CONNECTOR),
                        connector_class("second", CONNECTOR_B),
                    ],
                    ..Default::default()
                },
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

    fn connector_class(name: &str, arn: &str) -> NetworkClassMapping {
        NetworkClassMapping {
            name: name.into(),
            target: Some(BTreeMap::from([(
                LAMBDA_MICROVM_NETWORK_CONNECTOR_ARN_KEY.to_string(),
                arn.to_string(),
            )])),
            ..Default::default()
        }
    }

    fn nic(name: &str, network_class: &str) -> NetworkInterfaceSpec {
        NetworkInterfaceSpec {
            name: name.into(),
            network_class: network_class.into(),
            ipam: IpamShape::default(),
            mtu: None,
        }
    }

    fn disk(name: &str) -> DiskSpec {
        DiskSpec {
            name: name.into(),
            size_gi_b: 10,
            storage_class: "gold".into(),
            provisioning: DiskProvisioning::Thin,
        }
    }

    /// Two vCPUs and 4 GiB: inside the 2048 size's peak of four vCPUs and
    /// 8 GiB.
    fn class() -> VMClass {
        VMClass {
            metadata: ObjectMeta {
                name: Some(CLASS.into()),
                ..Default::default()
            },
            spec: VMClassSpec {
                hardware: HardwareSpec {
                    cpus: 2,
                    memory_mi_b: 4096,
                    disks: vec![disk("os")],
                    devices: Vec::new(),
                },
                network: NetworkSpec {
                    interfaces: vec![nic("eth0", "prod")],
                },
                firmware: Firmware::Efi,
                features: vec![],
                tpm_enabled: false,
                nitro_enclave: None,
            },
        }
    }

    fn row(images: Option<LambdaMicrovmImages>, ready: bool) -> ImagePerProviderStatus {
        ImagePerProviderStatus {
            provider_name: PROVIDER.into(),
            provider_namespace: NS.into(),
            ready,
            resolved_ref: None,
            reason: None,
            message: None,
            zones: vec![],
            source_digest: None,
            min_os_disk_size_gib: None,
            superseded_refs: Vec::new(),
            ec2: None,
            lambda_microvms: images,
        }
    }

    fn entries() -> LambdaMicrovmImages {
        LambdaMicrovmImages {
            images: vec![
                LambdaMicrovmImage {
                    size: OTHER_SIZE,
                    image_arn: ARN_1024.into(),
                    version: "1".into(),
                    source_digest: None,
                    base_version: None,
                },
                LambdaMicrovmImage {
                    size: SIZE,
                    image_arn: ARN_2048.into(),
                    version: VERSION_2048.into(),
                    source_digest: None,
                    base_version: None,
                },
            ],
        }
    }

    /// An arm64 image built from a MicroVM build context, with the row the
    /// publisher wrote for both mapped sizes.
    fn image() -> VMImage {
        VMImage {
            metadata: ObjectMeta {
                name: Some(IMAGE.into()),
                ..Default::default()
            },
            spec: VMImageSpec {
                os_family: OsFamily::Linux,
                os_distribution: "al2023".into(),
                os_version: "2023".into(),
                architecture: Architecture::Arm64,
                guest_agent: GuestAgent::CloudInit,
                sources: vec![ImageSource {
                    provider_class: PROVIDER_CLASS_LAMBDA_MICROVMS.into(),
                    kind: ImageSourceKind::BuildContext,
                    reference: "registry.internal:5000/sandbox-ctx@sha256:0123".into(),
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
                per_provider: vec![row(Some(entries()), true)],
                build_artifact: None,
                conditions: vec![],
                observed_generation: None,
                first_boot_sealing: None,
                enclave_measurements: None,
            }),
        }
    }

    fn vm() -> VirtualMachine {
        VirtualMachine {
            metadata: ObjectMeta {
                name: Some("sb-01".into()),
                namespace: Some(NS.into()),
                uid: Some("uid-sb".into()),
                generation: Some(1),
                ..Default::default()
            },
            spec: VirtualMachineSpec {
                class_ref: LocalObjectReference { name: CLASS.into() },
                image_ref: LocalObjectReference { name: IMAGE.into() },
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

    fn decision() -> Decision {
        Decision {
            provider_name: PROVIDER.into(),
            provider_namespace: NS.into(),
            provider_class: PROVIDER_CLASS_LAMBDA_MICROVMS.into(),
            failure_domain_name: REGION.into(),
            resolved_storage: vec![],
            resolved_networks: vec![],
            failure_domain_raw: BTreeMap::new(),
            failure_domain_labels: BTreeMap::new(),
        }
    }

    fn build(
        vm: &VirtualMachine,
        class: &VMClass,
        image: &VMImage,
        provider: &Provider,
        user_data: Option<&str>,
    ) -> Result<LambdaMicrovmMachine, InfraBuildError> {
        build_lambda_microvm_machine(vm, class, image, &decision(), provider, user_data)
    }

    fn build_default() -> Result<LambdaMicrovmMachine, InfraBuildError> {
        build(&vm(), &class(), &image(), &provider(), None)
    }

    /// The refusal of `result`, asserting it names `field` and the class.
    fn assert_refused<T: std::fmt::Debug>(result: Result<T, InfraBuildError>, field: &str) {
        let err = result.expect_err("refused");
        assert!(
            matches!(err, InfraBuildError::Refused { .. }),
            "expected a refusal, got {err:?}"
        );
        let message = err.to_string();
        assert!(message.contains(field), "{message:?} names {field}");
        assert!(
            message.contains(PROVIDER_CLASS_LAMBDA_MICROVMS),
            "{message:?} names the class"
        );
    }

    // ---- dispatch ------------------------------------------------------

    #[test]
    fn the_class_maps_to_the_lambda_microvm_kind() {
        assert_eq!(PROVIDER_CLASS_LAMBDA_MICROVMS, "lambda-microvms");
        assert_eq!(
            InfraKind::from_provider_class(PROVIDER_CLASS_LAMBDA_MICROVMS),
            Some(InfraKind::LambdaMicrovm)
        );
        assert_eq!(
            InfraKind::LambdaMicrovm.kind_name(),
            LambdaMicrovmMachine::kind(&()).as_ref()
        );
    }

    #[test]
    fn the_class_is_a_cloud_class() {
        assert!(CLOUD_PROVIDER_CLASSES.contains(&PROVIDER_CLASS_LAMBDA_MICROVMS));
    }

    // ---- rendering -----------------------------------------------------

    #[test]
    fn happy_path_resolves_every_field() {
        let mut vm = vm();
        vm.spec.desired_power_state = PowerState::Suspended;
        let m = build(&vm, &class(), &image(), &provider(), Some("{\"task\":1}")).expect("ok");

        assert_eq!(m.metadata.name.as_deref(), Some("sb-01"));
        assert_eq!(m.metadata.namespace.as_deref(), Some(NS));
        let owner = &m.metadata.owner_references.as_ref().expect("owner")[0];
        assert_eq!(owner.kind, "VirtualMachine");
        assert_eq!(owner.controller, Some(true));
        assert_eq!(m.spec.provider_ref.name, PROVIDER);
        assert_eq!(m.spec.provider_ref.namespace, None);
        assert_eq!(m.spec.provider_id, None);
        assert_eq!(m.spec.failure_domain.as_deref(), Some(REGION));
        assert_eq!(m.spec.size, SIZE);
        assert_eq!(m.spec.image_arn, ARN_2048);
        assert_eq!(m.spec.image_version, VERSION_2048);
        assert_eq!(m.spec.run_hook_payload.as_deref(), Some("{\"task\":1}"));
        assert_eq!(
            m.spec.maximum_duration_seconds,
            DEFAULT_MAXIMUM_DURATION_SECONDS
        );
        assert_eq!(DEFAULT_MAXIMUM_DURATION_SECONDS, 28_800);
        assert_eq!(
            m.spec.egress_network_connectors,
            vec![LambdaMicrovmEgressConnector {
                arn: CONNECTOR.into(),
                default_route: true,
            }]
        );
        assert_eq!(m.spec.desired_power_state, PowerState::Suspended);
        m.spec.validate().expect("validates");
    }

    #[test]
    fn powered_on_passes_through_and_no_user_data_is_no_payload() {
        let m = build_default().expect("ok");
        assert_eq!(m.spec.desired_power_state, PowerState::PoweredOn);
        assert_eq!(m.spec.run_hook_payload, None);
    }

    #[test]
    fn the_size_picks_its_own_entry_of_the_row() {
        let mut p = provider();
        p.spec.capabilities.instance_sizes[0].size = OTHER_SIZE.to_string();
        let mut c = class();
        c.spec.hardware.cpus = 1;
        let m = build(&vm(), &c, &image(), &p, None).expect("ok");
        assert_eq!(m.spec.size, OTHER_SIZE);
        assert_eq!(m.spec.image_arn, ARN_1024);
        assert_eq!(m.spec.image_version, "1");
    }

    #[test]
    fn a_class_with_no_interface_gets_the_default_egress() {
        let mut c = class();
        c.spec.network.interfaces.clear();
        let m = build(&vm(), &c, &image(), &provider(), None).expect("ok");
        assert!(m.spec.egress_network_connectors.is_empty());
    }

    #[test]
    fn only_the_first_interface_carries_the_default_route() {
        let mut c = class();
        c.spec
            .network
            .interfaces
            .extend([nic("eth1", "second"), nic("eth2", "prod")]);
        let m = build(&vm(), &c, &image(), &provider(), None).expect("ok");
        assert_eq!(
            m.spec.egress_network_connectors,
            vec![
                LambdaMicrovmEgressConnector {
                    arn: CONNECTOR.into(),
                    default_route: true,
                },
                LambdaMicrovmEgressConnector {
                    arn: CONNECTOR_B.into(),
                    default_route: false,
                },
            ],
            "one connector per distinct ARN, the first the default route"
        );
    }

    #[test]
    fn an_unmapped_network_class_is_a_missing_target() {
        let mut c = class();
        c.spec.network.interfaces = vec![nic("eth0", "nowhere")];
        let err = build(&vm(), &c, &image(), &provider(), None).expect_err("missing");
        assert!(
            matches!(&err, InfraBuildError::MissingTarget { class, key, .. }
                if class == "nowhere" && *key == LAMBDA_MICROVM_NETWORK_CONNECTOR_ARN_KEY),
            "{err:?}"
        );
    }

    #[test]
    fn an_unmapped_class_is_an_error_naming_it() {
        let mut p = provider();
        p.spec.capabilities.instance_sizes.clear();
        let err = build(&vm(), &class(), &image(), &p, None).expect_err("unmapped");
        assert!(
            matches!(&err, InfraBuildError::UnmappedInstanceSize { vm_class, .. } if vm_class == CLASS),
            "{err:?}"
        );
    }

    #[test]
    fn a_provider_without_its_connection_is_an_error() {
        let mut p = provider();
        p.spec.connection.lambda_microvms = None;
        let err = build(&vm(), &class(), &image(), &p, None).expect_err("no connection");
        assert!(
            matches!(err, InfraBuildError::MissingConnection { .. }),
            "{err:?}"
        );
        assert!(err.to_string().contains("lambdaMicrovms"));
    }

    // ---- the image row: no entry means not ready yet --------------------

    fn assert_waits(image: &VMImage) {
        let err = build(&vm(), &class(), image, &provider(), None).expect_err("waits");
        assert!(
            matches!(&err, InfraBuildError::MissingMicrovmImage { size, provider, .. }
                if *size == SIZE && provider == PROVIDER),
            "{err:?}"
        );
        let message = err.to_string();
        assert!(message.contains(IMAGE), "{message:?}");
        assert!(message.contains("2048"), "{message:?}");
    }

    #[test]
    fn a_row_without_the_size_waits() {
        let mut img = image();
        let status = img.status.as_mut().expect("status");
        status.per_provider[0]
            .lambda_microvms
            .as_mut()
            .expect("entries")
            .images
            .retain(|i| i.size != SIZE);
        assert_waits(&img);
    }

    #[test]
    fn a_row_with_no_microvm_entries_waits() {
        let mut img = image();
        img.status.as_mut().expect("status").per_provider = vec![row(None, true)];
        assert_waits(&img);
    }

    #[test]
    fn a_row_that_is_not_ready_waits() {
        let mut img = image();
        img.status.as_mut().expect("status").per_provider = vec![row(Some(entries()), false)];
        assert_waits(&img);
    }

    #[test]
    fn no_row_for_the_provider_waits() {
        let mut img = image();
        img.status = None;
        assert_waits(&img);
    }

    #[test]
    fn a_template_source_reads_the_same_row() {
        let mut img = image();
        img.spec.sources[0].kind = ImageSourceKind::Template;
        img.spec.sources[0].reference = ARN_2048.into();
        let m = build(&vm(), &class(), &img, &provider(), None).expect("ok");
        assert_eq!(m.spec.image_arn, ARN_2048);
        assert_eq!(m.spec.image_version, VERSION_2048);
    }

    // ---- refusals (ADR-0169 Decision 4) ---------------------------------

    #[test]
    fn refuses_a_class_with_tpm_enabled() {
        let mut c = class();
        c.spec.tpm_enabled = true;
        assert_refused(build(&vm(), &c, &image(), &provider(), None), "tpmEnabled");
    }

    /// Only ec2 realises a Nitro Enclave (ADR-0187 Decision 1): the builder
    /// refuses again behind the scheduler.
    #[test]
    fn refuses_a_class_with_a_nitro_enclave() {
        let mut c = class();
        c.spec.nitro_enclave = Some(banlieue_api::banlieue::NitroEnclaveSpec {
            cpus: 2,
            memory_mi_b: 2048,
        });
        assert_refused(
            build(&vm(), &c, &image(), &provider(), None),
            "nitroEnclave",
        );
    }

    #[test]
    fn refuses_an_image_with_trusted_boot() {
        let mut img = image();
        img.spec.trusted_boot = Some(TrustedBootSource {
            secret_ref: LocalObjectReference {
                name: "keys".into(),
            },
        });
        assert_refused(
            build(&vm(), &class(), &img, &provider(), None),
            "trustedBoot",
        );
    }

    #[test]
    fn refuses_an_image_with_first_boot_sealing() {
        let mut img = image();
        img.spec.first_boot_sealing = Some(FirstBootSealing::default());
        assert_refused(
            build(&vm(), &class(), &img, &provider(), None),
            "firstBootSealing",
        );
    }

    #[test]
    fn refuses_a_source_that_is_not_a_build_context_or_template() {
        let mut img = image();
        img.spec.sources[0].kind = ImageSourceKind::Url;
        assert_refused(build(&vm(), &class(), &img, &provider(), None), "Url");
    }

    #[test]
    fn an_image_with_no_lambda_microvms_source_is_an_error() {
        let mut img = image();
        img.spec.sources[0].provider_class = "ec2".into();
        let err = build(&vm(), &class(), &img, &provider(), None).expect_err("no source");
        assert!(
            matches!(err, InfraBuildError::MissingImageSource { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn refuses_user_data_over_the_run_hook_limit() {
        let at_limit = "a".repeat(LAMBDA_MICROVM_MAX_RUN_HOOK_PAYLOAD_CHARS);
        build(&vm(), &class(), &image(), &provider(), Some(&at_limit)).expect("4096 fits");
        let over = "a".repeat(LAMBDA_MICROVM_MAX_RUN_HOOK_PAYLOAD_CHARS + 1);
        assert_refused(
            build(&vm(), &class(), &image(), &provider(), Some(&over)),
            "userData",
        );
    }

    #[test]
    fn user_data_is_counted_in_characters_not_bytes() {
        let wide = "\u{e9}".repeat(LAMBDA_MICROVM_MAX_RUN_HOOK_PAYLOAD_CHARS);
        build(&vm(), &class(), &image(), &provider(), Some(&wide)).expect("4096 characters fit");
    }

    #[test]
    fn refuses_disks_beyond_the_os_disk() {
        let mut c = class();
        c.spec.hardware.disks.push(disk("data"));
        assert_refused(build(&vm(), &c, &image(), &provider(), None), "disks");
    }

    #[test]
    fn a_class_with_no_disk_is_accepted() {
        let mut c = class();
        c.spec.hardware.disks.clear();
        build(&vm(), &c, &image(), &provider(), None).expect("a MicroVM needs no disk");
    }

    #[test]
    fn refuses_pci_devices() {
        let mut c = class();
        c.spec.hardware.devices.push(DeviceSpec {
            name: "gpu0".into(),
            device_class: "gpu".into(),
        });
        assert_refused(build(&vm(), &c, &image(), &provider(), None), "devices");
    }

    #[test]
    fn refuses_static_address_overrides() {
        let mut v = vm();
        v.spec.network_overrides.push(NetworkInterfaceOverride {
            name: "eth0".into(),
            static_: StaticIpamConfig {
                address: "192.0.2.10".into(),
                prefix: 24,
                gateway: None,
                nameservers: Vec::new(),
                domain: None,
            },
        });
        assert_refused(
            build(&v, &class(), &image(), &provider(), None),
            "networkOverrides",
        );
    }

    #[test]
    fn refuses_a_class_interface_with_static_or_pool_addressing() {
        let mut c = class();
        c.spec.network.interfaces[0].ipam.static_ = Some(StaticNetworkShape::default());
        assert_refused(build(&vm(), &c, &image(), &provider(), None), "ipam");
    }

    #[test]
    fn refuses_a_vcpu_or_memory_override() {
        let mut v = vm();
        v.spec.hardware_override = Some(HardwareOverride {
            cpus: Some(1),
            ..Default::default()
        });
        assert_refused(
            build(&v, &class(), &image(), &provider(), None),
            "hardwareOverride",
        );
    }

    #[test]
    fn refuses_a_class_over_the_sizes_peak() {
        // The 2048 size bursts to four vCPUs and 8192 MiB.
        let mut c = class();
        c.spec.hardware.cpus = 5;
        assert_refused(build(&vm(), &c, &image(), &provider(), None), "cpus");
        let mut c = class();
        c.spec.hardware.memory_mi_b = 8193;
        assert_refused(build(&vm(), &c, &image(), &provider(), None), "memoryMiB");
        let mut c = class();
        c.spec.hardware.cpus = 4;
        c.spec.hardware.memory_mi_b = 8192;
        build(&vm(), &c, &image(), &provider(), None).expect("the peak itself fits");
    }

    #[test]
    fn refuses_an_image_of_another_architecture() {
        let mut img = image();
        img.spec.architecture = Architecture::Amd64;
        assert_refused(
            build(&vm(), &class(), &img, &provider(), None),
            "architecture",
        );
    }

    #[test]
    fn refuses_powered_off() {
        let mut v = vm();
        v.spec.desired_power_state = PowerState::PoweredOff;
        assert_refused(
            build(&v, &class(), &image(), &provider(), None),
            "desiredPowerState",
        );
    }

    #[test]
    fn the_shared_check_returns_the_region_and_size() {
        let fit = lambda_microvm_fit(&vm(), &class(), &image(), &provider()).expect("fits");
        assert_eq!(fit.region, REGION);
        assert_eq!(fit.size, SIZE);
    }
}
