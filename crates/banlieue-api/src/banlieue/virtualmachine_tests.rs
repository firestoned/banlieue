// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `virtualmachine.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
    use kube::CustomResourceExt;
    use std::collections::BTreeMap;

    #[test]
    fn annotation_created_by_is_the_expected_literal() {
        // API: changing this strands every MutatingAdmissionPolicy binding
        // already deployed against the old key (ADR-0089).
        assert_eq!(ANNOTATION_CREATED_BY, "banlieue.io/created-by");
    }

    fn fixed_time() -> Time {
        let s = "\"2026-05-24T12:00:00Z\"";
        Time(serde_json::from_str(s).unwrap())
    }

    fn minimal_vm_spec() -> VirtualMachineSpec {
        VirtualMachineSpec {
            class_ref: LocalObjectReference {
                name: "db-prod-large".to_string(),
            },
            image_ref: LocalObjectReference {
                name: "ubuntu-22.04".to_string(),
            },
            placement: PlacementSpec::default(),
            desired_power_state: PowerState::PoweredOn,
            user_data: None,
            migration_policy: MigrationPolicy::default(),
            paused: false,
            network_overrides: Vec::new(),
            hardware_override: None,
            folder: None,
        }
    }

    // ----------------------------------------------------------------------
    // Defaults
    // ----------------------------------------------------------------------

    #[test]
    fn affinity_mode_default_is_required() {
        assert_eq!(AffinityMode::default(), AffinityMode::Required);
    }

    #[test]
    fn migration_policy_default_is_automatic() {
        assert_eq!(MigrationPolicy::default(), MigrationPolicy::Automatic);
    }

    #[test]
    fn vm_spec_default_power_state_is_powered_on() {
        // The function `default_power_on` is private, but we can assert the
        // observable default behavior by deserializing a spec that omits it.
        let json = serde_json::json!({
            "classRef": { "name": "c" },
            "imageRef": { "name": "i" }
        });
        let s: VirtualMachineSpec = serde_json::from_value(json).unwrap();
        assert_eq!(s.desired_power_state, PowerState::PoweredOn);
    }

    #[test]
    fn vm_user_data_default_key_constant() {
        assert_eq!(DEFAULT_USER_DATA_KEY, "user-data");
    }

    #[test]
    fn vm_user_data_secret_ref_round_trip() {
        let json = serde_json::json!({ "secretRef": { "name": "ud", "key": "boot" } });
        let ud: UserDataSpec = serde_json::from_value(json).unwrap();
        let sel = ud.secret_ref.as_ref().unwrap();
        assert_eq!(sel.name, "ud");
        assert_eq!(sel.key_or(DEFAULT_USER_DATA_KEY), "boot");
        assert!(ud.config_map_ref.is_none());
    }

    #[test]
    fn vm_user_data_configmap_ref_round_trip() {
        let json = serde_json::json!({ "configMapRef": { "name": "cc" } });
        let ud: UserDataSpec = serde_json::from_value(json).unwrap();
        assert!(ud.secret_ref.is_none());
        let sel = ud.config_map_ref.as_ref().unwrap();
        assert_eq!(sel.name, "cc");
        // key defaults via key_or
        assert_eq!(sel.key_or(DEFAULT_USER_DATA_KEY), "user-data");
    }

    #[test]
    fn vm_user_data_validate_secret_ref_ok() {
        let ud = UserDataSpec {
            secret_ref: Some(KeySelector {
                name: "s".to_string(),
                key: None,
            }),
            config_map_ref: None,
        };
        assert!(ud.validate().is_ok());
    }

    #[test]
    fn vm_user_data_validate_configmap_ref_ok() {
        let ud = UserDataSpec {
            secret_ref: None,
            config_map_ref: Some(KeySelector {
                name: "cm".to_string(),
                key: None,
            }),
        };
        assert!(ud.validate().is_ok());
    }

    #[test]
    fn vm_user_data_validate_both_set_fails() {
        let ud = UserDataSpec {
            secret_ref: Some(KeySelector {
                name: "s".to_string(),
                key: None,
            }),
            config_map_ref: Some(KeySelector {
                name: "cm".to_string(),
                key: None,
            }),
        };
        assert!(ud.validate().is_err());
    }

    #[test]
    fn vm_user_data_validate_neither_set_fails() {
        let ud = UserDataSpec {
            secret_ref: None,
            config_map_ref: None,
        };
        assert!(ud.validate().is_err());
    }

    #[test]
    fn placement_spec_default_omits_all_optional_fields() {
        let p = PlacementSpec::default();
        let json = serde_json::to_value(&p).unwrap();
        assert_eq!(json, serde_json::json!({}));
    }

    // ----------------------------------------------------------------------
    // Enum round-trips
    // ----------------------------------------------------------------------

    #[test]
    fn affinity_mode_all_variants_round_trip() {
        for (variant, expected) in [
            (AffinityMode::Required, "required"),
            (AffinityMode::Preferred, "preferred"),
        ] {
            let json = serde_json::to_value(&variant).unwrap();
            assert_eq!(json, serde_json::json!(expected));
            let back: AffinityMode = serde_json::from_value(json).unwrap();
            assert_eq!(back, variant);
        }
    }

    #[test]
    fn affinity_mode_rejects_unknown_variant() {
        let err = serde_json::from_str::<AffinityMode>(r#""forbidden""#);
        assert!(err.is_err());
    }

    #[test]
    fn migration_policy_all_variants_round_trip() {
        for (variant, expected) in [
            (MigrationPolicy::Automatic, "automatic"),
            (MigrationPolicy::Manual, "manual"),
            (MigrationPolicy::Never, "never"),
        ] {
            let json = serde_json::to_value(&variant).unwrap();
            assert_eq!(json, serde_json::json!(expected));
            let back: MigrationPolicy = serde_json::from_value(json).unwrap();
            assert_eq!(back, variant);
        }
    }

    #[test]
    fn migration_policy_rejects_unknown_variant() {
        let err = serde_json::from_str::<MigrationPolicy>(r#""always""#);
        assert!(err.is_err());
    }

    // ----------------------------------------------------------------------
    // Spec serialization shape
    // ----------------------------------------------------------------------

    #[test]
    fn vm_spec_minimal_skips_paused_and_user_data() {
        let s = minimal_vm_spec();
        let json = serde_json::to_value(&s).unwrap();
        let obj = json.as_object().unwrap();
        assert!(!obj.contains_key("paused"));
        assert!(!obj.contains_key("userData"));
        assert!(obj.contains_key("classRef"));
        assert!(obj.contains_key("imageRef"));
    }

    #[test]
    fn vm_spec_paused_true_round_trip() {
        let s = VirtualMachineSpec {
            paused: true,
            ..minimal_vm_spec()
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["paused"], true);
        let back: VirtualMachineSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn vm_spec_with_user_data_secret_round_trip() {
        let s = VirtualMachineSpec {
            user_data: Some(UserDataSpec {
                secret_ref: Some(KeySelector {
                    name: "cloud-init".to_string(),
                    key: Some("user-data".to_string()),
                }),
                config_map_ref: None,
            }),
            ..minimal_vm_spec()
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["userData"]["secretRef"]["name"], "cloud-init");
        assert_eq!(json["userData"]["secretRef"]["key"], "user-data");
        assert!(
            !json["userData"]
                .as_object()
                .unwrap()
                .contains_key("configMapRef")
        );
        let back: VirtualMachineSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn vm_spec_with_user_data_configmap_round_trip() {
        let s = VirtualMachineSpec {
            user_data: Some(UserDataSpec {
                secret_ref: None,
                config_map_ref: Some(KeySelector {
                    name: "cc-base".to_string(),
                    key: Some("cloud-config.yaml".to_string()),
                }),
            }),
            ..minimal_vm_spec()
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["userData"]["configMapRef"]["name"], "cc-base");
        assert_eq!(json["userData"]["configMapRef"]["key"], "cloud-config.yaml");
        assert!(
            !json["userData"]
                .as_object()
                .unwrap()
                .contains_key("secretRef")
        );
        let back: VirtualMachineSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn vm_spec_with_custom_userdata_key_round_trip() {
        let s = VirtualMachineSpec {
            user_data: Some(UserDataSpec {
                secret_ref: Some(KeySelector {
                    name: "ignition".to_string(),
                    key: Some("ignition.json".to_string()),
                }),
                config_map_ref: None,
            }),
            ..minimal_vm_spec()
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["userData"]["secretRef"]["key"], "ignition.json");
        let back: VirtualMachineSpec = serde_json::from_value(json).unwrap();
        assert_eq!(
            back.user_data.unwrap().secret_ref.unwrap().key.unwrap(),
            "ignition.json"
        );
    }

    // ----------------------------------------------------------------------
    // hardware_override
    // ----------------------------------------------------------------------

    #[test]
    fn hardware_override_absent_omits_from_serialization() {
        let s = minimal_vm_spec();
        let json = serde_json::to_value(&s).unwrap();
        assert!(!json.as_object().unwrap().contains_key("hardwareOverride"));
    }

    #[test]
    fn hardware_override_cpus_only_round_trip() {
        let s = VirtualMachineSpec {
            hardware_override: Some(HardwareOverride {
                cpus: Some(16),
                memory_mi_b: None,
                disk_overrides: Vec::new(),
            }),
            ..minimal_vm_spec()
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["hardwareOverride"]["cpus"], 16);
        assert!(
            !json["hardwareOverride"]
                .as_object()
                .unwrap()
                .contains_key("memoryMiB")
        );
        let back: VirtualMachineSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn hardware_override_memory_only_round_trip() {
        let s = VirtualMachineSpec {
            hardware_override: Some(HardwareOverride {
                cpus: None,
                memory_mi_b: Some(65_536),
                disk_overrides: Vec::new(),
            }),
            ..minimal_vm_spec()
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["hardwareOverride"]["memoryMiB"], 65_536);
        assert!(
            !json["hardwareOverride"]
                .as_object()
                .unwrap()
                .contains_key("cpus")
        );
        let back: VirtualMachineSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn hardware_override_full_round_trip() {
        let s = VirtualMachineSpec {
            hardware_override: Some(HardwareOverride {
                cpus: Some(8),
                memory_mi_b: Some(16_384),
                disk_overrides: Vec::new(),
            }),
            ..minimal_vm_spec()
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["hardwareOverride"]["cpus"], 8);
        assert_eq!(json["hardwareOverride"]["memoryMiB"], 16_384);
        let back: VirtualMachineSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn hardware_override_empty_struct_serializes_to_empty_object() {
        // An explicit Some(HardwareOverride::default()) with no fields set
        // serializes to `{}` — presence alone signals intent even with no
        // overridden values. The field still shows up in the JSON because the
        // Option is Some; the struct body is empty because all inner fields
        // are None and marked skip_serializing_if.
        let h = HardwareOverride::default();
        let json = serde_json::to_value(&h).unwrap();
        assert_eq!(json, serde_json::json!({}));
    }

    #[test]
    fn hardware_override_disk_only_round_trip() {
        let s = VirtualMachineSpec {
            hardware_override: Some(HardwareOverride {
                cpus: None,
                memory_mi_b: None,
                disk_overrides: vec![DiskOverride {
                    name: "data".to_string(),
                    size_gi_b: 1000,
                }],
            }),
            ..minimal_vm_spec()
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["hardwareOverride"]["diskOverrides"][0]["name"], "data");
        assert_eq!(
            json["hardwareOverride"]["diskOverrides"][0]["sizeGiB"],
            1000
        );
        let back: VirtualMachineSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn hardware_override_cpus_memory_and_disks_round_trip() {
        let s = VirtualMachineSpec {
            hardware_override: Some(HardwareOverride {
                cpus: Some(8),
                memory_mi_b: Some(16_384),
                disk_overrides: vec![
                    DiskOverride {
                        name: "os".to_string(),
                        size_gi_b: 100,
                    },
                    DiskOverride {
                        name: "data".to_string(),
                        size_gi_b: 2000,
                    },
                ],
            }),
            ..minimal_vm_spec()
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["hardwareOverride"]["cpus"], 8);
        assert_eq!(json["hardwareOverride"]["memoryMiB"], 16_384);
        assert_eq!(json["hardwareOverride"]["diskOverrides"][0]["name"], "os");
        assert_eq!(
            json["hardwareOverride"]["diskOverrides"][1]["sizeGiB"],
            2000
        );
        let back: VirtualMachineSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn hardware_override_disk_overrides_uses_map_list_type() {
        let crd = VirtualMachine::crd();
        let json = serde_json::to_value(&crd).unwrap();
        let props = &json["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]
            ["properties"]["hardwareOverride"]["properties"]["diskOverrides"];
        assert_eq!(props["x-kubernetes-list-type"], "map");
        assert_eq!(
            props["x-kubernetes-list-map-keys"],
            serde_json::json!(["name"])
        );
    }

    // ----------------------------------------------------------------------
    // network_overrides (ADR-0024)
    // ----------------------------------------------------------------------

    #[test]
    fn vm_spec_minimal_omits_network_overrides() {
        let s = minimal_vm_spec();
        let json = serde_json::to_value(&s).unwrap();
        assert!(!json.as_object().unwrap().contains_key("networkOverrides"));
    }

    #[test]
    fn vm_spec_with_network_override_round_trip() {
        let s = VirtualMachineSpec {
            network_overrides: vec![NetworkInterfaceOverride {
                name: "eth0".to_string(),
                static_: StaticIpamConfig {
                    address: "10.0.0.90".to_string(),
                    prefix: 24,
                    gateway: Some("10.0.0.1".to_string()),
                    nameservers: vec!["10.0.1.53".to_string(), "10.0.1.54".to_string()],
                    domain: Some("k8s.example.internal".to_string()),
                },
            }],
            ..minimal_vm_spec()
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["networkOverrides"][0]["name"], "eth0");
        assert_eq!(
            json["networkOverrides"][0]["static"]["address"],
            "10.0.0.90"
        );
        assert_eq!(
            json["networkOverrides"][0]["static"]["domain"],
            "k8s.example.internal"
        );
        let back: VirtualMachineSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn vm_spec_rejects_duplicate_network_override_names_at_admission() {
        let crd = VirtualMachine::crd();
        let json = serde_json::to_value(&crd).unwrap();
        let props = &json["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]
            ["properties"]["networkOverrides"];
        assert_eq!(props["x-kubernetes-list-type"], "map");
        assert_eq!(
            props["x-kubernetes-list-map-keys"],
            serde_json::json!(["name"])
        );
    }

    // ----------------------------------------------------------------------
    // folder (destination placement override)
    // ----------------------------------------------------------------------

    #[test]
    fn vm_spec_minimal_omits_folder() {
        let s = minimal_vm_spec();
        let json = serde_json::to_value(&s).unwrap();
        assert!(!json.as_object().unwrap().contains_key("folder"));
    }

    #[test]
    fn vm_spec_with_folder_round_trip() {
        let s = VirtualMachineSpec {
            folder: Some("apps/prod".to_string()),
            ..minimal_vm_spec()
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["folder"], "apps/prod");
        let back: VirtualMachineSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn vm_spec_missing_class_ref_fails() {
        let err = serde_json::from_str::<VirtualMachineSpec>(r#"{"imageRef":{"name":"i"}}"#);
        assert!(err.is_err());
    }

    #[test]
    fn vm_spec_missing_image_ref_fails() {
        let err = serde_json::from_str::<VirtualMachineSpec>(r#"{"classRef":{"name":"c"}}"#);
        assert!(err.is_err());
    }

    // ----------------------------------------------------------------------
    // PlacementSpec / AntiAffinityRule
    // ----------------------------------------------------------------------

    #[test]
    fn placement_spec_with_selectors_and_anti_affinity_round_trip() {
        let mut labels = BTreeMap::new();
        labels.insert("env".to_string(), "prod".to_string());
        let p = PlacementSpec {
            provider_selector: Some(LabelSelector {
                match_labels: labels.clone(),
                match_expressions: Vec::new(),
            }),
            failure_domain_selector: Some(LabelSelector {
                match_labels: labels,
                match_expressions: Vec::new(),
            }),
            anti_affinity: vec![AntiAffinityRule {
                topology_key: "rack".to_string(),
                label_selector: LabelSelector::default(),
                mode: AffinityMode::Preferred,
            }],
        };
        let json = serde_json::to_value(&p).unwrap();
        let back: PlacementSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, p);
    }

    #[test]
    fn anti_affinity_rule_missing_topology_key_fails() {
        let err = serde_json::from_str::<AntiAffinityRule>(r#"{"labelSelector":{}}"#);
        assert!(err.is_err());
    }

    // ----------------------------------------------------------------------
    // Status: ScheduledPlacement / ResolvedResource
    // ----------------------------------------------------------------------

    #[test]
    fn resolved_resource_round_trip() {
        let r = ResolvedResource {
            class_name: "gold".to_string(),
            backend_id: "ds-fast-01".to_string(),
        };
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(
            json,
            serde_json::json!({ "className": "gold", "backendId": "ds-fast-01" })
        );
        let back: ResolvedResource = serde_json::from_value(json).unwrap();
        assert_eq!(back, r);
    }

    #[test]
    fn scheduled_placement_minimal_round_trip() {
        let s = ScheduledPlacement {
            provider_name: "vsphere-dc1".to_string(),
            provider_class: "vsphere".to_string(),
            failure_domain: "dc1".to_string(),
            resolved_storage: Vec::new(),
            resolved_networks: Vec::new(),
            scheduled_at: None,
        };
        let json = serde_json::to_value(&s).unwrap();
        let obj = json.as_object().unwrap();
        assert!(!obj.contains_key("resolvedStorage"));
        assert!(!obj.contains_key("resolvedNetworks"));
        assert!(!obj.contains_key("scheduledAt"));
        let back: ScheduledPlacement = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn scheduled_placement_with_resolved_resources_and_time_round_trip() {
        let s = ScheduledPlacement {
            provider_name: "vsphere-dc1".to_string(),
            provider_class: "vsphere".to_string(),
            failure_domain: "dc1".to_string(),
            resolved_storage: vec![ResolvedResource {
                class_name: "gold".to_string(),
                backend_id: "ds-fast-01".to_string(),
            }],
            resolved_networks: vec![ResolvedResource {
                class_name: "prod".to_string(),
                backend_id: "vmnet-prod".to_string(),
            }],
            scheduled_at: Some(fixed_time()),
        };
        let json = serde_json::to_value(&s).unwrap();
        let back: ScheduledPlacement = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn virtual_machine_status_default_round_trip() {
        let s = VirtualMachineStatus::default();
        let json = serde_json::to_value(&s).unwrap();
        // Only `initialization` (empty default) survives serialization.
        assert!(json.as_object().unwrap().contains_key("initialization"));
        let back: VirtualMachineStatus = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn virtual_machine_status_with_addresses_and_power_state_round_trip() {
        let s = VirtualMachineStatus {
            scheduled: Some(ScheduledPlacement {
                provider_name: "p".to_string(),
                provider_class: "vsphere".to_string(),
                failure_domain: "fd1".to_string(),
                resolved_storage: Vec::new(),
                resolved_networks: Vec::new(),
                scheduled_at: None,
            }),
            infrastructure_ref: Some(TypedObjectReference {
                api_group: "infrastructure.banlieue.io".to_string(),
                kind: "VSphereMachine".to_string(),
                name: "vm-1".to_string(),
                namespace: Some("default".to_string()),
            }),
            initialization: InitializationStatus {
                provisioned: Some(true),
            },
            addresses: vec![MachineAddress {
                address_type: MachineAddressType::InternalIP,
                address: "10.0.0.10".to_string(),
            }],
            observed_power_state: Some(PowerState::PoweredOn),
            held_addresses: Vec::new(),
            placement_failures: Vec::new(),
            // ADR-0045: mirrored from the infra CR and on to a bound claim.
            tpm_endorsement_certificates: vec![
                "-----BEGIN CERTIFICATE-----\nstub\n-----END CERTIFICATE-----".to_string(),
            ],
            // ADR-0167 Decision 1: an EC2 member's EK as public keys.
            tpm_endorsement_public_keys: vec![
                "-----BEGIN PUBLIC KEY-----\nstub\n-----END PUBLIC KEY-----".to_string(),
            ],
            attestation_subject: None,
            // ADR-0187 Decision 1: the instance has Nitro Enclaves enabled.
            enclave_enabled: true,
            conditions: Vec::new(),
            observed_generation: Some(5),
            expires_at: None,
        };
        let json = serde_json::to_value(&s).unwrap();
        let back: VirtualMachineStatus = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn tpm_endorsement_public_keys_serialize_camel_case_and_are_omitted_when_empty() {
        let json = serde_json::to_value(VirtualMachineStatus::default()).unwrap();
        assert!(json.get("tpmEndorsementPublicKeys").is_none(), "{json}");
        let s = VirtualMachineStatus {
            tpm_endorsement_public_keys: vec!["k".to_string()],
            ..Default::default()
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["tpmEndorsementPublicKeys"], serde_json::json!(["k"]));
    }

    /// ADR-0187 Decision 1: mirrored from the infra CR, omitted when false
    /// so a status written before it reads back unchanged.
    #[test]
    fn enclave_enabled_serializes_camel_case_and_is_omitted_when_false() {
        let json = serde_json::to_value(VirtualMachineStatus::default()).unwrap();
        assert!(json.get("enclaveEnabled").is_none(), "{json}");
        let s = VirtualMachineStatus {
            enclave_enabled: true,
            ..Default::default()
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["enclaveEnabled"], true);
        let back: VirtualMachineStatus = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    // ----------------------------------------------------------------------
    // status.attestationSubject (ADR-0143 Decision 3)
    // ----------------------------------------------------------------------

    #[test]
    fn attestation_subject_omitted_when_absent() {
        let json = serde_json::to_value(VirtualMachineStatus::default()).unwrap();
        assert!(json.get("attestationSubject").is_none(), "{json}");
    }

    #[test]
    fn attestation_subject_round_trips_camel_case() {
        let s = VirtualMachineStatus {
            attestation_subject: Some("0f3c9a1e-0000-4000-8000-000000000001".to_string()),
            ..Default::default()
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(
            json["attestationSubject"],
            "0f3c9a1e-0000-4000-8000-000000000001"
        );
        let back: VirtualMachineStatus = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    // ----------------------------------------------------------------------
    // status.heldAddresses (ADR-0083)
    // ----------------------------------------------------------------------

    #[test]
    fn held_addresses_omitted_when_empty() {
        let json = serde_json::to_value(VirtualMachineStatus::default()).unwrap();
        assert!(json.get("heldAddresses").is_none(), "{json}");
    }

    #[test]
    fn held_addresses_round_trip_in_camel_case() {
        let s = VirtualMachineStatus {
            held_addresses: vec![HeldAddress {
                interface: "eth0".into(),
                network_class: "lan".into(),
                address: "192.0.2.10".into(),
            }],
            ..Default::default()
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(
            json["heldAddresses"][0],
            serde_json::json!({
                "interface": "eth0", "networkClass": "lan", "address": "192.0.2.10",
            })
        );
        let back: VirtualMachineStatus = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn held_addresses_are_in_the_crd_status_schema() {
        let crd = serde_json::to_value(VirtualMachine::crd()).unwrap();
        let status = &crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["status"]
            ["properties"];
        assert!(
            status.get("heldAddresses").is_some(),
            "a status apply naming a field the CRD schema lacks is rejected by the apiserver"
        );
    }

    // ----------------------------------------------------------------------
    // status.placementFailures (ADR-0173)
    // ----------------------------------------------------------------------

    #[test]
    fn placement_failures_omitted_when_empty() {
        let json = serde_json::to_value(VirtualMachineStatus::default()).unwrap();
        assert!(json.get("placementFailures").is_none(), "{json}");
    }

    #[test]
    fn placement_failures_round_trip_in_camel_case() {
        let s = VirtualMachineStatus {
            placement_failures: vec![PlacementFailure {
                provider_name: "azure-eastus2".into(),
                failure_domain: "zone-1".into(),
                reason: crate::common::allocation::ZONE_UNAVAILABLE.into(),
                failures: 2,
                last_failure_time: Time("2026-11-26T10:00:00Z".parse().unwrap()),
            }],
            ..Default::default()
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(
            json["placementFailures"][0],
            serde_json::json!({
                "providerName": "azure-eastus2", "failureDomain": "zone-1",
                "reason": "ZoneUnavailable", "failures": 2,
                "lastFailureTime": "2026-11-26T10:00:00Z",
            })
        );
        let back: VirtualMachineStatus = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn placement_failures_are_bounded_in_the_crd_status_schema() {
        let crd = serde_json::to_value(VirtualMachine::crd()).unwrap();
        let status = &crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["status"]
            ["properties"];
        assert_eq!(
            status["placementFailures"]["maxItems"],
            serde_json::json!(MAX_PLACEMENT_FAILURES),
            "the schema bound and the controller's cap must agree"
        );
    }

    // ----------------------------------------------------------------------
    // CRD generation
    // ----------------------------------------------------------------------

    #[test]
    fn virtual_machine_crd_metadata_matches_kube_attributes() {
        let crd = VirtualMachine::crd();
        assert_eq!(crd.spec.group, "banlieue.io");
        assert_eq!(crd.spec.names.kind, "VirtualMachine");
        assert_eq!(crd.spec.names.plural, "virtualmachines");
        assert_eq!(crd.spec.scope, "Namespaced");
        assert!(
            crd.spec
                .versions
                .iter()
                .any(|v| v.name == "v1alpha1" && v.served && v.storage)
        );
    }

    /// A member with a lifetime (ADR-0169 Decision 8): the infrastructure's
    /// `expiresAt` mirrored, absent on classes without one.
    #[test]
    fn status_expires_at_round_trips_and_is_omitted_when_unset() {
        let status = VirtualMachineStatus {
            expires_at: Some(Time("2026-12-05T18:00:00Z".parse().unwrap())),
            ..Default::default()
        };
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(json["expiresAt"], "2026-12-05T18:00:00Z");
        let back: VirtualMachineStatus = serde_json::from_value(json).unwrap();
        assert_eq!(back, status);
        let bare = serde_json::to_value(VirtualMachineStatus::default()).unwrap();
        assert!(bare.get("expiresAt").is_none(), "{bare}");
    }
}
