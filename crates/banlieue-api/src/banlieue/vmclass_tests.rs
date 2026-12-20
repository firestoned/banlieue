// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `vmclass.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;

    fn sample_disk(name: &str, size: u32) -> DiskSpec {
        DiskSpec {
            name: name.to_string(),
            size_gi_b: size,
            storage_class: "gold".to_string(),
            provisioning: DiskProvisioning::Thin,
        }
    }

    fn sample_nic(name: &str) -> NetworkInterfaceSpec {
        NetworkInterfaceSpec {
            name: name.to_string(),
            network_class: "prod".to_string(),
            ipam: IpamShape::default(),
            mtu: None,
        }
    }

    fn minimal_vmclass_spec() -> VMClassSpec {
        VMClassSpec {
            hardware: HardwareSpec {
                cpus: 4,
                memory_mi_b: 8192,
                disks: vec![sample_disk("os", 40)],
                devices: Vec::new(),
            },
            network: NetworkSpec {
                interfaces: vec![sample_nic("eth0")],
            },
            firmware: Firmware::default(),
            features: Vec::new(),
            tpm_enabled: false,
            nitro_enclave: None,
        }
    }

    // ----------------------------------------------------------------------
    // HardwareSpec / DiskSpec — camelCase field naming
    // ----------------------------------------------------------------------

    #[test]
    fn hardware_spec_uses_camel_case_memory_field() {
        let h = HardwareSpec {
            cpus: 2,
            memory_mi_b: 4096,
            disks: Vec::new(),
            devices: Vec::new(),
        };
        let json = serde_json::to_value(&h).unwrap();
        // memoryMiB is the camelCase serialization of memory_mi_b
        assert_eq!(json["memoryMiB"], 4096);
        assert_eq!(json["cpus"], 2);
        let back: HardwareSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, h);
    }

    #[test]
    fn hardware_spec_missing_required_fails() {
        let err = serde_json::from_str::<HardwareSpec>(r#"{"cpus":2}"#);
        assert!(err.is_err(), "memoryMiB and disks are required");
    }

    #[test]
    fn disk_spec_uses_camel_case_size_and_storage_class() {
        let d = DiskSpec {
            name: "os".to_string(),
            size_gi_b: 40,
            storage_class: "gold".to_string(),
            provisioning: DiskProvisioning::Thick,
        };
        let json = serde_json::to_value(&d).unwrap();
        assert_eq!(json["sizeGiB"], 40);
        assert_eq!(json["storageClass"], "gold");
        assert_eq!(json["provisioning"], "thick");
        let back: DiskSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, d);
    }

    #[test]
    fn disk_spec_provisioning_defaults_to_thin_when_omitted() {
        let json = serde_json::json!({
            "name": "os",
            "sizeGiB": 40,
            "storageClass": "gold"
        });
        let d: DiskSpec = serde_json::from_value(json).unwrap();
        assert_eq!(d.provisioning, DiskProvisioning::Thin);
    }

    #[test]
    fn disk_spec_missing_storage_class_fails() {
        let err = serde_json::from_str::<DiskSpec>(r#"{"name":"os","sizeGiB":40}"#);
        assert!(err.is_err());
    }

    // ----------------------------------------------------------------------
    // NetworkInterfaceSpec
    // ----------------------------------------------------------------------

    #[test]
    fn network_interface_spec_minimal_omits_mtu() {
        let n = sample_nic("eth0");
        let json = serde_json::to_value(&n).unwrap();
        let obj = json.as_object().unwrap();
        assert!(!obj.contains_key("mtu"));
        assert_eq!(obj["networkClass"], "prod");
        assert_eq!(obj["ipam"], serde_json::json!({}));
        let back: NetworkInterfaceSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, n);
    }

    #[test]
    fn network_interface_spec_with_mtu_round_trip() {
        let n = NetworkInterfaceSpec {
            name: "eth0".to_string(),
            network_class: "prod".to_string(),
            ipam: IpamShape::default(),
            mtu: Some(9000),
        };
        let json = serde_json::to_value(&n).unwrap();
        assert_eq!(json["mtu"], 9000);
        let back: NetworkInterfaceSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, n);
    }

    #[test]
    fn network_interface_spec_with_static_ipam_round_trip() {
        let n = NetworkInterfaceSpec {
            name: "eth0".to_string(),
            network_class: "prod".to_string(),
            ipam: IpamShape {
                static_: Some(StaticNetworkShape {
                    prefix: Some(24),
                    gateway: Some("10.0.0.1".to_string()),
                    nameservers: Vec::new(),
                    domain: None,
                }),
                ..Default::default()
            },
            mtu: None,
        };
        let json = serde_json::to_value(&n).unwrap();
        // No `source` field — inferred from presence of `static`
        assert!(!json["ipam"].as_object().unwrap().contains_key("source"));
        // No address at the class level — per-VM only
        assert!(
            !json["ipam"]["static"]
                .as_object()
                .unwrap()
                .contains_key("address")
        );
        assert_eq!(json["ipam"]["static"]["prefix"], 24);
        let back: NetworkInterfaceSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, n);
    }

    #[test]
    fn network_interface_spec_missing_ipam_fails() {
        let err = serde_json::from_str::<NetworkInterfaceSpec>(
            r#"{"name":"eth0","networkClass":"prod"}"#,
        );
        assert!(err.is_err());
    }

    // ----------------------------------------------------------------------
    // VMClassSpec — top-level
    // ----------------------------------------------------------------------

    #[test]
    fn vmclass_spec_firmware_default_is_efi_when_omitted() {
        let json = serde_json::json!({
            "hardware": {
                "cpus": 2,
                "memoryMiB": 2048,
                "disks": [{
                    "name": "os",
                    "sizeGiB": 20,
                    "storageClass": "gold"
                }]
            },
            "network": {
                "interfaces": [{
                    "name": "eth0",
                    "networkClass": "prod",
                    "ipam": { "source": "dhcp" }
                }]
            }
        });
        let s: VMClassSpec = serde_json::from_value(json).unwrap();
        assert_eq!(s.firmware, Firmware::Efi);
        assert!(s.features.is_empty());
    }

    #[test]
    fn vmclass_spec_features_round_trip() {
        let s = VMClassSpec {
            features: vec!["hotAddCPU".to_string(), "gpuPassthrough".to_string()],
            ..minimal_vmclass_spec()
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(
            json["features"],
            serde_json::json!(["hotAddCPU", "gpuPassthrough"])
        );
        let back: VMClassSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn vmclass_spec_full_round_trip() {
        let s = VMClassSpec {
            hardware: HardwareSpec {
                cpus: 8,
                memory_mi_b: 16384,
                disks: vec![
                    sample_disk("os", 40),
                    DiskSpec {
                        name: "data".to_string(),
                        size_gi_b: 500,
                        storage_class: "bulk".to_string(),
                        provisioning: DiskProvisioning::EagerZeroed,
                    },
                ],
                devices: Vec::new(),
            },
            network: NetworkSpec {
                interfaces: vec![sample_nic("eth0"), sample_nic("eth1")],
            },
            firmware: Firmware::EfiSecure,
            features: vec!["efiSecureBoot".to_string()],
            tpm_enabled: true,
            nitro_enclave: None,
        };
        let json = serde_json::to_value(&s).unwrap();
        let back: VMClassSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    // ----------------------------------------------------------------------
    // tpmEnabled (ADR-0039)
    // ----------------------------------------------------------------------

    #[test]
    fn vmclass_spec_tpm_enabled_defaults_to_false_and_is_omitted() {
        let s = minimal_vmclass_spec();
        assert!(!s.tpm_enabled);
        let json = serde_json::to_value(&s).unwrap();
        assert!(!json.as_object().unwrap().contains_key("tpmEnabled"));
    }

    #[test]
    fn vmclass_spec_missing_tpm_enabled_deserializes_to_false() {
        let json = serde_json::json!({
            "hardware": {"cpus": 1, "memoryMiB": 512, "disks": [{
                "name": "os", "sizeGiB": 10, "storageClass": "gold"
            }]},
            "network": {"interfaces": []}
        });
        let s: VMClassSpec = serde_json::from_value(json).unwrap();
        assert!(!s.tpm_enabled);
    }

    #[test]
    fn vmclass_spec_tpm_enabled_round_trip() {
        let s = VMClassSpec {
            tpm_enabled: true,
            ..minimal_vmclass_spec()
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["tpmEnabled"], true);
        let back: VMClassSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn vmclass_spec_missing_hardware_fails() {
        let err = serde_json::from_str::<VMClassSpec>(r#"{"network":{"interfaces":[]}}"#);
        assert!(err.is_err());
    }

    #[test]
    fn vmclass_spec_missing_network_fails() {
        let err = serde_json::from_str::<VMClassSpec>(
            r#"{"hardware":{"cpus":1,"memoryMiB":512,"disks":[]}}"#,
        );
        assert!(err.is_err());
    }

    // ----------------------------------------------------------------------
    // HardwareSpec.devices — PCI passthrough (ADR-0136 Decision 4)
    // ----------------------------------------------------------------------

    /// A class without devices serializes exactly as before ADR-0136, and
    /// a class written before it still parses.
    #[test]
    fn hardware_devices_are_omitted_when_empty_and_default_when_absent() {
        let h = minimal_vmclass_spec().hardware;
        let json = serde_json::to_value(&h).unwrap();
        assert!(json.get("devices").is_none(), "got {json}");
        let back: HardwareSpec =
            serde_json::from_value(serde_json::json!({"cpus": 2, "memoryMiB": 4096, "disks": []}))
                .unwrap();
        assert!(back.devices.is_empty());
    }

    #[test]
    fn hardware_devices_round_trip_in_camel_case() {
        let mut h = minimal_vmclass_spec().hardware;
        h.devices = vec![DeviceSpec {
            name: "gpu0".into(),
            device_class: "gpu".into(),
        }];
        let json = serde_json::to_value(&h).unwrap();
        assert_eq!(json["devices"][0]["name"], "gpu0");
        assert_eq!(json["devices"][0]["deviceClass"], "gpu");
        let back: HardwareSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, h);
    }

    /// One device per VM for now; the list shape survives several later.
    #[test]
    fn hardware_devices_are_capped_at_one_in_the_crd() {
        use kube::CustomResourceExt;
        let crd = VMClass::crd();
        let schema = crd.spec.versions[0].schema.clone().unwrap();
        let root = serde_json::to_value(schema.open_api_v3_schema.unwrap()).unwrap();
        let devices =
            &root["properties"]["spec"]["properties"]["hardware"]["properties"]["devices"];
        assert_eq!(devices["maxItems"], 1, "got {devices}");
    }

    // ----------------------------------------------------------------------
    // nitroEnclave (ADR-0187 Decision 1)
    // ----------------------------------------------------------------------

    fn nitro_enclave_schema() -> serde_json::Value {
        use kube::CustomResourceExt;
        let crd = VMClass::crd();
        let schema = crd.spec.versions[0].schema.clone().unwrap();
        let root = serde_json::to_value(schema.open_api_v3_schema.unwrap()).unwrap();
        root["properties"]["spec"]["properties"]["nitroEnclave"].clone()
    }

    /// A class without an enclave serializes as before ADR-0187, and a
    /// class written before it still parses.
    #[test]
    fn vmclass_spec_nitro_enclave_is_omitted_when_absent() {
        let s = minimal_vmclass_spec();
        let json = serde_json::to_value(&s).unwrap();
        assert!(json.get("nitroEnclave").is_none(), "{json}");
        let back: VMClassSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back.nitro_enclave, None);
    }

    #[test]
    fn vmclass_spec_nitro_enclave_round_trips_with_memory_mib() {
        let s = VMClassSpec {
            nitro_enclave: Some(NitroEnclaveSpec {
                cpus: 2,
                memory_mi_b: 2048,
            }),
            ..minimal_vmclass_spec()
        };
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["nitroEnclave"]["cpus"], 2);
        assert_eq!(json["nitroEnclave"]["memoryMiB"], 2048);
        let back: VMClassSpec = serde_json::from_value(json).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn nitro_enclave_spec_needs_both_sizes() {
        for missing in [r#"{"cpus":2}"#, r#"{"memoryMiB":2048}"#] {
            assert!(
                serde_json::from_str::<NitroEnclaveSpec>(missing).is_err(),
                "{missing}"
            );
        }
    }

    /// The API server refuses an enclave with no vCPU, under the driver's
    /// 64 MiB floor, or of an odd number of MiB.
    #[test]
    fn vmclass_crd_schema_declares_the_nitro_enclave_floors() {
        let enclave = nitro_enclave_schema();
        let p = &enclave["properties"];
        assert_eq!(p["cpus"]["minimum"].as_f64(), Some(1.0), "{enclave}");
        assert_eq!(
            p["memoryMiB"]["minimum"].as_f64(),
            Some(f64::from(MIN_NITRO_ENCLAVE_MEMORY_MIB)),
            "{enclave}"
        );
        assert_eq!(
            p["memoryMiB"]["multipleOf"].as_f64(),
            Some(f64::from(NITRO_ENCLAVE_MEMORY_MULTIPLE_MIB)),
            "{enclave}"
        );
        let required: Vec<&str> = enclave["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(required, ["cpus", "memoryMiB"]);
    }

    #[test]
    fn nitro_enclave_floors_are_the_drivers() {
        assert_eq!(MIN_NITRO_ENCLAVE_MEMORY_MIB, 64);
        assert_eq!(NITRO_ENCLAVE_MEMORY_MULTIPLE_MIB, 2);
    }

    /// Debug mode zeroes the PCRs and opens the console to the parent, so
    /// banlieue offers no way to ask for it (ADR-0187 Decision 5).
    #[test]
    fn vmclass_crd_has_no_debug_mode() {
        use kube::CustomResourceExt;
        let text = serde_json::to_value(VMClass::crd()).unwrap().to_string();
        assert!(!text.to_lowercase().contains("debugmode"));
    }

    // ----------------------------------------------------------------------
    // CRD generation
    // ----------------------------------------------------------------------

    #[test]
    fn vmclass_crd_metadata_matches_kube_attributes() {
        use kube::CustomResourceExt;
        let crd = VMClass::crd();
        assert_eq!(crd.spec.group, "banlieue.io");
        assert_eq!(crd.spec.names.kind, "VMClass");
        assert_eq!(crd.spec.names.plural, "vmclasses");
        // VMClass is cluster-scoped (no `namespaced` attribute on the macro).
        assert_eq!(crd.spec.scope, "Cluster");
        assert!(
            crd.spec
                .versions
                .iter()
                .any(|v| v.name == "v1alpha1" && v.served && v.storage)
        );
    }
}
