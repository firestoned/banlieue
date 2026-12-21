// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `ec2_machine.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use kube::CustomResourceExt;

    const AMI: &str = "ami-0123456789abcdef0";
    const SUBNET: &str = "subnet-0123456789abcdef0";
    const SG: &str = "sg-0123456789abcdef0";
    const INSTANCE: &str = "i-0123456789abcdef0";

    fn minimal_spec() -> EC2MachineSpec {
        EC2MachineSpec {
            provider_id: None,
            failure_domain: None,
            provider_ref: ProviderReference {
                name: "ec2-cc".to_string(),
                namespace: None,
            },
            zone: "ca-central-1a".to_string(),
            instance_type: "m7i.large".to_string(),
            image_id: AMI.to_string(),
            root_device_name: DEFAULT_ROOT_DEVICE_NAME.to_string(),
            root_volume_gi_b: 10,
            volume_type: Ec2VolumeType::Gp3,
            iops: None,
            throughput: None,
            kms_key_id: None,
            subnet_id: SUBNET.to_string(),
            security_group_ids: vec![SG.to_string()],
            tpm_enabled: false,
            enclave_enabled: false,
            nitro_enclave: None,
            user_data: None,
            desired_power_state: PowerState::PoweredOn,
        }
    }

    fn refused(spec: &EC2MachineSpec, why: &str) {
        let err = spec.validate().expect_err("refused");
        assert!(err.contains(why), "expected {why:?} in {err:?}");
    }

    // ---- providerID ----------------------------------------------------

    #[test]
    fn provider_id_is_the_aws_cloud_provider_form() {
        assert_eq!(
            ec2_provider_id("ca-central-1a", INSTANCE),
            "aws:///ca-central-1a/i-0123456789abcdef0"
        );
    }

    #[test]
    fn provider_id_round_trips_through_the_parser() {
        let id = ec2_provider_id("us-west-2-lax-1a", INSTANCE);
        assert_eq!(
            parse_ec2_provider_id(&id),
            Some(("us-west-2-lax-1a", INSTANCE))
        );
    }

    #[test]
    fn provider_id_parser_refuses_other_shapes() {
        for bad in [
            "",
            "aws:///",
            "aws:///ca-central-1a",
            "aws:///ca-central-1a/",
            "aws:////i-0123456789abcdef0",
            "aws://ca-central-1a/i-0123456789abcdef0",
            "azure:///ca-central-1a/i-0123456789abcdef0",
            "aws:///ca-central-1a/ami-0123456789abcdef0",
            "aws:///ca-central-1a/i-0123456789abcdef0/extra",
            "aws:///ca/central/i-0123456789abcdef0",
        ] {
            assert_eq!(parse_ec2_provider_id(bad), None, "{bad}");
        }
    }

    // ---- validate ------------------------------------------------------

    #[test]
    fn minimal_spec_is_valid() {
        assert_eq!(minimal_spec().validate(), Ok(()));
    }

    #[test]
    fn user_data_at_the_limit_is_valid_and_one_byte_over_is_refused() {
        let mut spec = minimal_spec();
        spec.user_data = Some("x".repeat(MAX_USER_DATA_BYTES));
        assert_eq!(spec.validate(), Ok(()));
        spec.user_data = Some("x".repeat(MAX_USER_DATA_BYTES + 1));
        refused(&spec, "16384");
    }

    /// The limit is in bytes before encoding: a multi-byte character counts
    /// for each of its bytes.
    #[test]
    fn user_data_is_measured_in_bytes() {
        let mut spec = minimal_spec();
        spec.user_data = Some("\u{e9}".repeat(MAX_USER_DATA_BYTES / 2 + 1));
        refused(&spec, "userData");
    }

    #[test]
    fn suspended_is_refused_and_powered_off_is_valid() {
        let mut spec = minimal_spec();
        spec.desired_power_state = PowerState::Suspended;
        refused(&spec, "Suspended");
        spec.desired_power_state = PowerState::PoweredOff;
        assert_eq!(spec.validate(), Ok(()));
    }

    #[test]
    fn identifiers_of_the_wrong_shape_are_refused() {
        let mut spec = minimal_spec();
        spec.image_id = "ami-xyz".to_string();
        refused(&spec, "imageId");

        let mut spec = minimal_spec();
        spec.subnet_id = "subnet-xyz".to_string();
        refused(&spec, "subnetId");

        let mut spec = minimal_spec();
        spec.security_group_ids = vec![SG.to_string(), "default".to_string()];
        refused(&spec, "securityGroupIds");

        let mut spec = minimal_spec();
        spec.kms_key_id = Some("not a key".to_string());
        refused(&spec, "kmsKeyId");
    }

    #[test]
    fn at_least_one_security_group_is_required() {
        let mut spec = minimal_spec();
        spec.security_group_ids.clear();
        refused(&spec, "securityGroupIds");
    }

    #[test]
    fn instance_type_and_zone_must_be_set() {
        let mut spec = minimal_spec();
        spec.instance_type = String::new();
        refused(&spec, "instanceType");
        let mut spec = minimal_spec();
        spec.instance_type = "m7i".to_string();
        refused(&spec, "instanceType");
        let mut spec = minimal_spec();
        spec.zone = String::new();
        refused(&spec, "zone");
        let mut spec = minimal_spec();
        spec.zone = "ca-central-1a/x".to_string();
        refused(&spec, "zone");
    }

    #[test]
    fn root_volume_must_be_at_least_one_gib_and_within_ebs() {
        let mut spec = minimal_spec();
        spec.root_volume_gi_b = 0;
        refused(&spec, "rootVolumeGiB");
        spec.root_volume_gi_b = MAX_ROOT_VOLUME_GIB;
        assert_eq!(spec.validate(), Ok(()));
        spec.root_volume_gi_b = MAX_ROOT_VOLUME_GIB + 1;
        refused(&spec, "rootVolumeGiB");
    }

    #[test]
    fn root_device_name_must_be_a_device_path() {
        let mut spec = minimal_spec();
        spec.root_device_name = "/dev/sda1".to_string();
        assert_eq!(spec.validate(), Ok(()));
        for bad in ["xvda", "/dev/", "/dev/../xvda", "/dev/xvda "] {
            spec.root_device_name = bad.to_string();
            refused(&spec, "rootDeviceName");
        }
    }

    #[test]
    fn throughput_only_with_gp3() {
        let mut spec = minimal_spec();
        spec.throughput = Some(250);
        assert_eq!(spec.validate(), Ok(()));
        for other in [Ec2VolumeType::Gp2, Ec2VolumeType::Io1, Ec2VolumeType::Io2] {
            spec.volume_type = other;
            spec.iops = Some(3000);
            refused(&spec, "throughput");
        }
    }

    #[test]
    fn iops_is_required_for_provisioned_iops_volumes() {
        for io in [Ec2VolumeType::Io1, Ec2VolumeType::Io2] {
            let mut spec = minimal_spec();
            spec.volume_type = io;
            refused(&spec, "iops");
            spec.iops = Some(3000);
            assert_eq!(spec.validate(), Ok(()));
        }
    }

    #[test]
    fn iops_is_optional_on_gp3_and_refused_on_gp2() {
        let mut spec = minimal_spec();
        spec.iops = Some(6000);
        assert_eq!(spec.validate(), Ok(()));
        spec.volume_type = Ec2VolumeType::Gp2;
        refused(&spec, "iops");
    }

    #[test]
    fn zero_iops_or_throughput_is_refused() {
        let mut spec = minimal_spec();
        spec.iops = Some(0);
        refused(&spec, "iops");
        let mut spec = minimal_spec();
        spec.throughput = Some(0);
        refused(&spec, "throughput");
    }

    // ---- serde ---------------------------------------------------------

    #[test]
    fn spec_serializes_in_camel_case_and_omits_unset_fields() {
        let value = serde_json::to_value(minimal_spec()).unwrap();
        assert_eq!(value["rootVolumeGiB"], 10);
        assert_eq!(value["imageId"], AMI);
        assert_eq!(value["instanceType"], "m7i.large");
        assert_eq!(value["volumeType"], "gp3");
        assert_eq!(value["securityGroupIds"][0], SG);
        assert_eq!(value["rootDeviceName"], "/dev/xvda");
        for absent in [
            "providerID",
            "failureDomain",
            "iops",
            "throughput",
            "kmsKeyId",
            "tpmEnabled",
            "enclaveEnabled",
            "nitroEnclave",
            "userData",
        ] {
            assert!(value.get(absent).is_none(), "{absent} in {value}");
        }
    }

    #[test]
    fn defaults_fill_in_the_root_device_and_volume_type() {
        let spec: EC2MachineSpec = serde_json::from_value(serde_json::json!({
            "providerRef": { "name": "ec2-cc" },
            "zone": "ca-central-1a",
            "instanceType": "m7i.large",
            "imageId": AMI,
            "rootVolumeGiB": 10,
            "subnetId": SUBNET,
            "securityGroupIds": [SG],
        }))
        .unwrap();
        assert_eq!(spec.root_device_name, DEFAULT_ROOT_DEVICE_NAME);
        assert_eq!(spec.volume_type, Ec2VolumeType::Gp3);
        assert_eq!(spec.desired_power_state, PowerState::PoweredOn);
        assert!(!spec.tpm_enabled);
        assert!(!spec.enclave_enabled);
        assert_eq!(spec.validate(), Ok(()));
    }

    #[test]
    fn volume_types_use_the_ec2_spelling() {
        for (t, s) in [
            (Ec2VolumeType::Gp3, "gp3"),
            (Ec2VolumeType::Gp2, "gp2"),
            (Ec2VolumeType::Io1, "io1"),
            (Ec2VolumeType::Io2, "io2"),
        ] {
            assert_eq!(serde_json::to_value(t).unwrap(), s);
            assert_eq!(t.as_str(), s);
        }
    }

    #[test]
    fn status_round_trips_and_omits_unset_fields() {
        let empty = serde_json::to_value(EC2MachineStatus::default()).unwrap();
        for absent in [
            "instanceId",
            "zoneId",
            "instanceState",
            "guestInstalled",
            "imdsDisabled",
            "tpmEndorsementPublicKeys",
            "enclaveEnabled",
            "createFailures",
            "observedPowerState",
            "addresses",
            "conditions",
        ] {
            assert!(empty.get(absent).is_none(), "{absent} in {empty}");
        }

        let status = EC2MachineStatus {
            instance_id: Some(INSTANCE.to_string()),
            zone_id: Some("cac1-az1".to_string()),
            instance_state: Some("running".to_string()),
            guest_installed: true,
            imds_disabled: true,
            tpm_endorsement_public_keys: vec![
                "-----BEGIN PUBLIC KEY-----\nMIIB\n-----END PUBLIC KEY-----\n".to_string(),
            ],
            create_failures: 2,
            addresses: vec![
                MachineAddress {
                    address_type: MachineAddressType::InternalIP,
                    address: "10.0.1.15".to_string(),
                },
                MachineAddress {
                    address_type: MachineAddressType::InternalDNS,
                    address: "ip-10-0-1-15.ca-central-1.compute.internal".to_string(),
                },
            ],
            observed_power_state: Some(PowerState::PoweredOn),
            ..Default::default()
        };
        let value = serde_json::to_value(&status).unwrap();
        assert_eq!(value["zoneId"], "cac1-az1");
        assert_eq!(value["imdsDisabled"], true);
        assert_eq!(value["addresses"][1]["type"], "InternalDNS");
        assert!(
            value["tpmEndorsementPublicKeys"][0]
                .as_str()
                .unwrap()
                .starts_with("-----BEGIN PUBLIC KEY-----")
        );
        let back: EC2MachineStatus = serde_json::from_value(value).unwrap();
        assert_eq!(back, status);
    }

    // ---- CRD -----------------------------------------------------------

    #[test]
    fn crd_names_do_not_collide_with_capa() {
        let crd = EC2Machine::crd();
        assert_eq!(crd.spec.names.kind, "EC2Machine");
        assert_eq!(crd.spec.names.plural, "ec2machines");
        assert_eq!(crd.spec.group, "infrastructure.banlieue.io");
        assert_eq!(crd.spec.scope, "Namespaced");
        assert_eq!(crd.spec.names.short_names, Some(vec!["ec2m".to_string()]));
        let template = EC2MachineTemplate::crd();
        assert_eq!(template.spec.names.plural, "ec2machinetemplates");
        assert_eq!(
            template.spec.names.short_names,
            Some(vec!["ec2mt".to_string()])
        );
    }

    #[test]
    fn crd_prints_the_azure_columns() {
        let crd = EC2Machine::crd();
        let columns: Vec<String> = crd.spec.versions[0]
            .additional_printer_columns
            .as_ref()
            .unwrap()
            .iter()
            .map(|c| c.name.clone())
            .collect();
        assert_eq!(
            columns,
            [
                "Provider",
                "Zone",
                "InstanceType",
                "Provisioned",
                "State",
                "Power",
                "ProviderID",
                "Host",
                "Age"
            ]
        );
    }

    fn spec_schema() -> serde_json::Value {
        let crd = EC2Machine::crd();
        let schema = crd.spec.versions[0].schema.clone().unwrap();
        let root = serde_json::to_value(schema.open_api_v3_schema.unwrap()).unwrap();
        root["properties"]["spec"].clone()
    }

    /// The shapes the provider checks are also enforced when the object is
    /// stored, from the same patterns.
    #[test]
    fn the_schema_carries_the_identifier_patterns_and_limits() {
        let spec = spec_schema();
        let p = &spec["properties"];
        assert_eq!(p["imageId"]["pattern"], crate::aws::AMI_ID_PATTERN);
        assert_eq!(p["subnetId"]["pattern"], crate::aws::SUBNET_ID_PATTERN);
        assert_eq!(
            p["securityGroupIds"]["items"]["pattern"],
            crate::aws::SECURITY_GROUP_ID_PATTERN
        );
        assert_eq!(p["securityGroupIds"]["minItems"], 1);
        assert_eq!(p["kmsKeyId"]["pattern"], crate::aws::KMS_KEY_PATTERN);
        assert_eq!(p["userData"]["maxLength"], MAX_USER_DATA_BYTES);
        assert_eq!(p["rootVolumeGiB"]["minimum"].as_f64(), Some(1.0));
        assert_eq!(
            p["rootVolumeGiB"]["maximum"].as_f64(),
            Some(f64::from(MAX_ROOT_VOLUME_GIB))
        );
        assert_eq!(
            p["volumeType"]["enum"],
            serde_json::json!(["gp3", "gp2", "io1", "io2"])
        );
        let required: Vec<&str> = spec["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        for field in [
            "providerRef",
            "zone",
            "instanceType",
            "imageId",
            "rootVolumeGiB",
            "subnetId",
            "securityGroupIds",
        ] {
            assert!(required.contains(&field), "{field} not required");
        }
    }

    /// The cross-field rules are CEL on the spec, so the API server refuses
    /// them too.
    #[test]
    fn the_schema_carries_the_volume_rules() {
        let spec = spec_schema();
        let rules: Vec<String> = spec["x-kubernetes-validations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["rule"].as_str().unwrap().to_string())
            .collect();
        assert!(rules.iter().any(|r| r.contains("throughput")), "{rules:?}");
        assert!(rules.iter().any(|r| r.contains("'io1'")), "{rules:?}");
        assert!(rules.iter().any(|r| r.contains("'gp2'")), "{rules:?}");
    }

    /// Where the instance runs is decided once: EC2 cannot move an instance
    /// to another zone, and the provider never re-reads the zone of one it
    /// launched, so an edit would make the machine name a zone its instance
    /// is not in. The apiserver refuses the edit.
    #[test]
    fn the_placement_is_immutable_in_the_crd() {
        let spec = spec_schema();
        for field in ["zone", "failureDomain"] {
            let rules = &spec["properties"][field]["x-kubernetes-validations"];
            assert_eq!(rules[0]["rule"], "self == oldSelf", "{field}: got {spec}");
        }
    }

    // ---- Mac hosts (ADR-0196) ------------------------------------------

    #[test]
    fn the_host_fields_round_trip_and_are_omitted_when_unset() {
        let empty = serde_json::to_value(EC2MachineStatus::default()).unwrap();
        for absent in ["hostID", "hostAllocationAttempt"] {
            assert!(empty.get(absent).is_none(), "{absent} in {empty}");
        }
        let status = EC2MachineStatus {
            host_id: Some("h-012a3456b7890cdef".to_string()),
            host_allocation_attempt: 2,
            ..Default::default()
        };
        let value = serde_json::to_value(&status).unwrap();
        assert_eq!(value["hostID"], "h-012a3456b7890cdef");
        assert_eq!(value["hostAllocationAttempt"], 2);
        let back: EC2MachineStatus = serde_json::from_value(value).unwrap();
        assert_eq!(back, status);
    }

    // ---- Nitro Enclaves (ADR-0187 Decision 1) ---------------------------

    #[test]
    fn enclave_enabled_serializes_in_camel_case_when_set() {
        let spec = enclave_spec();
        let value = serde_json::to_value(&spec).unwrap();
        assert_eq!(value["enclaveEnabled"], true);
        let back: EC2MachineSpec = serde_json::from_value(value).unwrap();
        assert_eq!(back, spec);
        assert_eq!(back.validate(), Ok(()));
    }

    #[test]
    fn status_enclave_enabled_round_trips() {
        let status = EC2MachineStatus {
            enclave_enabled: true,
            ..Default::default()
        };
        let value = serde_json::to_value(&status).unwrap();
        assert_eq!(value["enclaveEnabled"], true);
        let back: EC2MachineStatus = serde_json::from_value(value).unwrap();
        assert_eq!(back, status);
    }

    /// Dropped by the API server if the schema lacks them, and then every
    /// pass would allocate another host.
    #[test]
    fn the_host_fields_are_in_the_crd_status_schema() {
        let crd = EC2Machine::crd();
        let schema = crd.spec.versions[0].schema.clone().unwrap();
        let root = serde_json::to_value(schema.open_api_v3_schema.unwrap()).unwrap();
        let status = &root["properties"]["status"]["properties"];
        assert_eq!(status["hostID"]["type"], "string");
        assert_eq!(status["hostAllocationAttempt"]["type"], "integer");
    }

    #[test]
    fn host_condition_strings_are_stable() {
        use host_conditions::*;
        assert_eq!(HOST_ASSIGNED, "HostAssigned");
        assert_eq!(REASON_ASSIGNED, "HostAssigned");
        assert_eq!(REASON_ALLOCATING, "AllocatingHost");
        assert_eq!(REASON_SCRUBBING, "HostScrubbing");
        assert_eq!(REASON_AWAITING, "AwaitingHost");
    }

    /// The rule is on the spec, not on the field: a field-level transition
    /// rule is skipped when the old object omits the field, and a `false`
    /// bool is omitted, so a field rule would admit `false` to `true`. The
    /// spec rule reads an absent field as `false` on both sides.
    #[test]
    fn enclave_enabled_is_immutable_at_spec_level() {
        let spec = spec_schema();
        assert!(
            spec["properties"]["enclaveEnabled"]
                .get("x-kubernetes-validations")
                .is_none(),
            "a field-level rule is skipped for an omitted false: {spec}"
        );
        let rules = spec["x-kubernetes-validations"].as_array().unwrap();
        let rule = rules
            .iter()
            .find(|r| r["message"] == "enclaveEnabled is immutable")
            .expect("a spec-level enclaveEnabled rule");
        assert_eq!(rule["rule"], ENCLAVE_ENABLED_IMMUTABLE_RULE);
        assert!(ENCLAVE_ENABLED_IMMUTABLE_RULE.contains("oldSelf"));
        for side in ["self", "oldSelf"] {
            assert!(
                ENCLAVE_ENABLED_IMMUTABLE_RULE.contains(&format!(
                    "(has({side}.enclaveEnabled) && {side}.enclaveEnabled)"
                )),
                "{side}: an absent field must read as false"
            );
        }
    }

    /// The template stamps the same spec, so it carries the field and the
    /// rule too.
    #[test]
    fn the_template_carries_enclave_enabled() {
        let crd = EC2MachineTemplate::crd();
        let schema = crd.spec.versions[0].schema.clone().unwrap();
        let root = serde_json::to_value(schema.open_api_v3_schema.unwrap()).unwrap();
        let spec = &root["properties"]["spec"]["properties"]["template"]["properties"]["spec"];
        assert_eq!(spec["properties"]["enclaveEnabled"]["type"], "boolean");
        assert!(
            spec["x-kubernetes-validations"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["rule"] == ENCLAVE_ENABLED_IMMUTABLE_RULE)
        );
    }

    /// Debug mode zeroes the PCRs and opens the console to the parent, so
    /// banlieue offers no way to ask for it (ADR-0187 Decision 5).
    #[test]
    fn the_crds_have_no_debug_mode() {
        for crd in [
            serde_json::to_value(EC2Machine::crd()).unwrap(),
            serde_json::to_value(EC2MachineTemplate::crd()).unwrap(),
        ] {
            assert!(!crd.to_string().to_lowercase().contains("debugmode"));
        }
    }

    // ---- The enclave request (ADR-0197 Decision 1) ----------------------

    const EIF_SHA256: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn enclave() -> Ec2NitroEnclave {
        Ec2NitroEnclave {
            cpus: 2,
            memory_mi_b: 2048,
            image_sha256: Some(EIF_SHA256.to_string()),
        }
    }

    fn enclave_spec() -> EC2MachineSpec {
        EC2MachineSpec {
            enclave_enabled: true,
            nitro_enclave: Some(enclave()),
            ..minimal_spec()
        }
    }

    #[test]
    fn nitro_enclave_round_trips_in_camel_case() {
        let spec = enclave_spec();
        let value = serde_json::to_value(&spec).unwrap();
        let e = &value["nitroEnclave"];
        assert_eq!(e["cpus"], 2);
        assert_eq!(e["memoryMiB"], 2048);
        assert_eq!(e["imageSha256"], EIF_SHA256);
        let back: EC2MachineSpec = serde_json::from_value(value).unwrap();
        assert_eq!(back, spec);
        assert_eq!(back.validate(), Ok(()));
    }

    /// A class without an EIF carves only: the request has no `imageSha256`.
    #[test]
    fn nitro_enclave_omits_image_sha256_when_no_eif_is_declared() {
        let spec = EC2MachineSpec {
            nitro_enclave: Some(Ec2NitroEnclave {
                image_sha256: None,
                ..enclave()
            }),
            ..enclave_spec()
        };
        let value = serde_json::to_value(&spec).unwrap();
        assert!(
            value["nitroEnclave"].get("imageSha256").is_none(),
            "{value}"
        );
        assert_eq!(spec.validate(), Ok(()));
        assert!(
            serde_json::to_value(minimal_spec())
                .unwrap()
                .get("nitroEnclave")
                .is_none()
        );
    }

    /// `build_ec2_machine` copies the class's frozen sizes and adds the EIF's
    /// digest when the image declares one.
    #[test]
    fn nitro_enclave_is_built_from_the_class() {
        let class = crate::banlieue::vmclass::NitroEnclaveSpec {
            cpus: 4,
            memory_mi_b: 4096,
        };
        assert_eq!(
            Ec2NitroEnclave::from_class(&class, Some(EIF_SHA256.to_string())),
            Ec2NitroEnclave {
                cpus: 4,
                memory_mi_b: 4096,
                image_sha256: Some(EIF_SHA256.to_string()),
            }
        );
        assert_eq!(Ec2NitroEnclave::from_class(&class, None).image_sha256, None);
    }

    #[test]
    fn nitro_enclave_is_present_exactly_when_enclave_enabled() {
        let missing = EC2MachineSpec {
            nitro_enclave: None,
            ..enclave_spec()
        };
        refused(&missing, "nitroEnclave");
        let stray = EC2MachineSpec {
            enclave_enabled: false,
            ..enclave_spec()
        };
        refused(&stray, "enclaveEnabled");
    }

    #[test]
    fn nitro_enclave_holds_the_class_floors() {
        let at_floor = EC2MachineSpec {
            nitro_enclave: Some(Ec2NitroEnclave {
                cpus: 1,
                memory_mi_b: crate::banlieue::vmclass::MIN_NITRO_ENCLAVE_MEMORY_MIB,
                image_sha256: None,
            }),
            ..enclave_spec()
        };
        assert_eq!(at_floor.validate(), Ok(()));
        for (cpus, memory, why) in [
            (0, 2048, "cpus"),
            (2, 62, "memoryMiB"),
            (2, 2049, "memoryMiB"),
        ] {
            let spec = EC2MachineSpec {
                nitro_enclave: Some(Ec2NitroEnclave {
                    cpus,
                    memory_mi_b: memory,
                    image_sha256: None,
                }),
                ..enclave_spec()
            };
            refused(&spec, why);
        }
    }

    #[test]
    fn nitro_enclave_image_sha256_is_64_lowercase_hex() {
        let upper = EIF_SHA256.to_uppercase();
        let short = &EIF_SHA256[1..];
        let prefixed = format!("sha256:{EIF_SHA256}");
        let not_hex = EIF_SHA256.replace('a', "g");
        for bad in [
            upper.as_str(),
            short,
            prefixed.as_str(),
            not_hex.as_str(),
            "",
        ] {
            let spec = EC2MachineSpec {
                nitro_enclave: Some(Ec2NitroEnclave {
                    image_sha256: Some(bad.to_string()),
                    ..enclave()
                }),
                ..enclave_spec()
            };
            refused(&spec, "imageSha256");
        }
    }

    /// The worst-case envelope ADR-0197 Decision 1 describes, rendered by
    /// hand: the longest boundary RFC 2046 allows, the longest label
    /// cloud-init gives a document by its first line, the largest `u32`
    /// sizes and an EIF digest, CRLF line breaks, and no user bytes.
    fn worst_case_envelope() -> String {
        let b = "b".repeat(MAX_MIME_BOUNDARY_LEN);
        let max = u32::MAX;
        format!(
            "Content-Type: multipart/mixed; boundary=\"{b}\"\r\n\
             MIME-Version: 1.0\r\n\
             \r\n\
             --{b}\r\n\
             Content-Type: {ENCLAVE_REQUEST_MEDIA_TYPE}\r\n\
             \r\n\
             {ENCLAVE_REQUEST_KEY_CPUS}={max}\r\n\
             {ENCLAVE_REQUEST_KEY_MEMORY_MIB}={max}\r\n\
             {ENCLAVE_REQUEST_KEY_IMAGE_SHA256}={EIF_SHA256}\r\n\
             \r\n--{b}\r\n\
             Content-Type: {MAX_USER_PART_CONTENT_TYPE}\r\n\
             \r\n\
             \r\n--{b}--\r\n"
        )
    }

    #[test]
    fn the_envelope_overhead_is_the_worst_case_envelope() {
        assert_eq!(
            ENCLAVE_ENVELOPE_OVERHEAD_BYTES,
            worst_case_envelope().len(),
            "{}",
            worst_case_envelope()
        );
        assert_eq!(MAX_MIME_BOUNDARY_LEN, 70, "RFC 2046 section 5.1.1");
        assert_eq!(MAX_USER_PART_CONTENT_TYPE, "text/cloud-config-archive");
        assert_eq!(
            ENCLAVE_REQUEST_MEDIA_TYPE,
            "application/vnd.banlieue.enclave-request.v1"
        );
        assert_eq!(ENCLAVE_REQUEST_KEY_CPUS, "cpus");
        assert_eq!(ENCLAVE_REQUEST_KEY_MEMORY_MIB, "memoryMiB");
        assert_eq!(ENCLAVE_REQUEST_KEY_IMAGE_SHA256, "imageSha256");
        // "A few hundred bytes" (ADR-0197 Consequences).
        const { assert!(ENCLAVE_ENVELOPE_OVERHEAD_BYTES < 1024) };
        assert_eq!(
            MAX_ENCLAVE_USER_DATA_BYTES,
            MAX_USER_DATA_BYTES - ENCLAVE_ENVELOPE_OVERHEAD_BYTES
        );
    }

    #[test]
    fn an_enclave_machine_leaves_room_for_the_envelope() {
        let mut spec = enclave_spec();
        spec.user_data = Some("x".repeat(MAX_ENCLAVE_USER_DATA_BYTES));
        assert_eq!(spec.validate(), Ok(()));
        spec.user_data = Some("x".repeat(MAX_ENCLAVE_USER_DATA_BYTES + 1));
        refused(&spec, "enclave");
        refused(&spec, &MAX_ENCLAVE_USER_DATA_BYTES.to_string());

        // A machine without an enclave keeps EC2's whole limit.
        let mut plain = minimal_spec();
        plain.user_data = Some("x".repeat(MAX_ENCLAVE_USER_DATA_BYTES + 1));
        assert_eq!(plain.validate(), Ok(()));
    }

    #[test]
    fn the_schema_carries_the_nitro_enclave_floors() {
        let spec = spec_schema();
        let e = &spec["properties"]["nitroEnclave"];
        let p = &e["properties"];
        assert_eq!(p["cpus"]["minimum"].as_f64(), Some(1.0), "{e}");
        assert_eq!(
            p["memoryMiB"]["minimum"].as_f64(),
            Some(f64::from(
                crate::banlieue::vmclass::MIN_NITRO_ENCLAVE_MEMORY_MIB
            ))
        );
        assert_eq!(
            p["memoryMiB"]["multipleOf"].as_f64(),
            Some(f64::from(
                crate::banlieue::vmclass::NITRO_ENCLAVE_MEMORY_MULTIPLE_MIB
            ))
        );
        assert_eq!(
            p["imageSha256"]["pattern"],
            crate::banlieue::vmimage::SHA256_HEX_PATTERN
        );
        let required: Vec<&str> = e["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(required.contains(&"cpus") && required.contains(&"memoryMiB"));
        assert!(!required.contains(&"imageSha256"));
        assert!(
            e.get("x-kubernetes-validations").is_none(),
            "a field-level transition rule is skipped for an absent field: {e}"
        );
    }

    /// Both rules sit on the spec: one ties the request to `enclaveEnabled`
    /// (an absent bool read as `false`), the other keeps the request as it
    /// was created.
    #[test]
    fn nitro_enclave_is_tied_and_immutable_at_spec_level() {
        for root in [spec_schema(), {
            let crd = EC2MachineTemplate::crd();
            let schema = crd.spec.versions[0].schema.clone().unwrap();
            let root = serde_json::to_value(schema.open_api_v3_schema.unwrap()).unwrap();
            root["properties"]["spec"]["properties"]["template"]["properties"]["spec"].clone()
        }] {
            let rules = root["x-kubernetes-validations"].as_array().unwrap();
            let has = |rule: &str| rules.iter().any(|r| r["rule"] == rule);
            assert!(has(NITRO_ENCLAVE_MATCHES_ENCLAVE_ENABLED_RULE), "{root}");
            assert!(has(NITRO_ENCLAVE_IMMUTABLE_RULE), "{root}");
            assert_eq!(root["properties"]["nitroEnclave"]["type"], "object");
        }
        assert!(
            NITRO_ENCLAVE_MATCHES_ENCLAVE_ENABLED_RULE
                .contains("(has(self.enclaveEnabled) && self.enclaveEnabled)")
        );
        assert!(!NITRO_ENCLAVE_MATCHES_ENCLAVE_ENABLED_RULE.contains("oldSelf"));
        assert!(NITRO_ENCLAVE_IMMUTABLE_RULE.contains("has(oldSelf.nitroEnclave)"));
        assert!(NITRO_ENCLAVE_IMMUTABLE_RULE.contains("self.nitroEnclave == oldSelf.nitroEnclave"));
    }
}
