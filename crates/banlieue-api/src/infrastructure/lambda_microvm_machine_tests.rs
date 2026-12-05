// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `lambda_microvm_machine.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use kube::CustomResourceExt;

    const IMAGE: &str = "arn:aws:lambda:ca-central-1:111122223333:microvm-image:sandbox-1024";
    const CONNECTOR: &str =
        "arn:aws:lambda:ca-central-1:111122223333:network-connector:isolated-egress";
    const MICROVM: &str = "mvm-0123456789abcdef0";

    fn minimal_spec() -> LambdaMicrovmMachineSpec {
        LambdaMicrovmMachineSpec {
            provider_id: None,
            failure_domain: None,
            provider_ref: ProviderReference {
                name: "lambda-cc".to_string(),
                namespace: None,
            },
            image_arn: IMAGE.to_string(),
            image_version: "1".to_string(),
            size: 1024,
            run_hook_payload: None,
            maximum_duration_seconds: MAX_MAXIMUM_DURATION_SECONDS,
            egress_network_connectors: Vec::new(),
            desired_power_state: PowerState::PoweredOn,
        }
    }

    fn refused(spec: &LambdaMicrovmMachineSpec, why: &str) {
        let err = spec.validate().expect_err("refused");
        assert!(err.contains(why), "expected {why:?} in {err:?}");
    }

    // ---- sizes ---------------------------------------------------------

    #[test]
    fn the_sizes_are_the_five_baselines() {
        assert_eq!(SIZES_MIB, [512, 1024, 2048, 4096, 8192]);
        for size in SIZES_MIB {
            assert!(is_size(size), "{size}");
        }
        for size in [0, 256, 768, 1000, 16_384] {
            assert!(!is_size(size), "{size}");
        }
    }

    /// Half a vCPU per GiB of baseline, bursting to four times both.
    #[test]
    fn a_size_peaks_at_four_times_its_baseline() {
        assert_eq!(size_peak(512), Some((1, 2048)));
        assert_eq!(size_peak(1024), Some((2, 4096)));
        assert_eq!(size_peak(8192), Some((16, 32_768)));
        assert_eq!(size_peak(768), None);
    }

    #[test]
    fn a_class_fits_a_size_up_to_its_peak() {
        assert!(size_fits(1024, 2, 4096));
        assert!(size_fits(1024, 1, 1024));
        assert!(!size_fits(1024, 3, 4096), "one vCPU over the peak");
        assert!(!size_fits(1024, 2, 4097), "one MiB over the peak");
        assert!(!size_fits(1000, 1, 512), "not a size");
    }

    // ---- providerID ----------------------------------------------------

    #[test]
    fn provider_id_is_the_lambda_microvms_form() {
        assert_eq!(
            lambda_microvm_provider_id("ca-central-1", MICROVM),
            "lambda-microvms:///ca-central-1/mvm-0123456789abcdef0"
        );
    }

    #[test]
    fn provider_id_round_trips_through_the_parser() {
        let id = lambda_microvm_provider_id("us-gov-west-1", MICROVM);
        assert_eq!(
            parse_lambda_microvm_provider_id(&id),
            Some(("us-gov-west-1", MICROVM))
        );
    }

    #[test]
    fn provider_id_parser_refuses_other_shapes() {
        for bad in [
            "",
            "lambda-microvms:///",
            "lambda-microvms:///ca-central-1",
            "lambda-microvms:///ca-central-1/",
            "lambda-microvms:////mvm-1",
            "lambda-microvms://ca-central-1/mvm-1",
            "aws:///ca-central-1/mvm-1",
            "lambda-microvms:///ca-central-1a/mvm-1",
            "lambda-microvms:///ca-central-1/mvm-1/extra",
            "lambda-microvms:///ca-central-1/mvm 1",
        ] {
            assert_eq!(parse_lambda_microvm_provider_id(bad), None, "{bad}");
        }
    }

    // ---- validate ------------------------------------------------------

    #[test]
    fn minimal_spec_is_valid() {
        assert_eq!(minimal_spec().validate(), Ok(()));
    }

    /// Measured: 4096 characters are delivered intact, 5000 refused.
    #[test]
    fn run_hook_payload_at_the_limit_is_valid_and_one_over_is_refused() {
        let mut spec = minimal_spec();
        spec.run_hook_payload = Some("x".repeat(MAX_RUN_HOOK_PAYLOAD_CHARS));
        assert_eq!(spec.validate(), Ok(()));
        spec.run_hook_payload = Some("x".repeat(MAX_RUN_HOOK_PAYLOAD_CHARS + 1));
        refused(&spec, "runHookPayload");
    }

    /// The limit is in characters, as the service counts it: a multi-byte
    /// character counts once.
    #[test]
    fn run_hook_payload_is_measured_in_characters() {
        let mut spec = minimal_spec();
        spec.run_hook_payload = Some("\u{e9}".repeat(MAX_RUN_HOOK_PAYLOAD_CHARS));
        assert_eq!(spec.validate(), Ok(()));
    }

    #[test]
    fn maximum_duration_is_one_second_to_eight_hours() {
        let mut spec = minimal_spec();
        spec.maximum_duration_seconds = MIN_MAXIMUM_DURATION_SECONDS;
        assert_eq!(spec.validate(), Ok(()));
        spec.maximum_duration_seconds = 0;
        refused(&spec, "maximumDurationSeconds");
        spec.maximum_duration_seconds = MAX_MAXIMUM_DURATION_SECONDS + 1;
        refused(&spec, "maximumDurationSeconds");
    }

    #[test]
    fn a_size_that_is_not_a_baseline_is_refused() {
        let mut spec = minimal_spec();
        spec.size = 768;
        refused(&spec, "size");
    }

    #[test]
    fn powered_off_is_refused_and_suspended_is_valid() {
        let mut spec = minimal_spec();
        spec.desired_power_state = PowerState::Suspended;
        assert_eq!(spec.validate(), Ok(()));
        spec.desired_power_state = PowerState::PoweredOff;
        refused(&spec, "PoweredOff");
    }

    #[test]
    fn identifiers_of_the_wrong_shape_are_refused() {
        let mut spec = minimal_spec();
        spec.image_arn = "ami-0123456789abcdef0".to_string();
        refused(&spec, "imageArn");

        let mut spec = minimal_spec();
        spec.image_version = String::new();
        refused(&spec, "imageVersion");

        let mut spec = minimal_spec();
        spec.egress_network_connectors = vec![LambdaMicrovmEgressConnector {
            arn: "connector-1".to_string(),
            default_route: true,
        }];
        refused(&spec, "egressNetworkConnectors");
    }

    #[test]
    fn at_most_one_connector_is_the_default_route() {
        let connector = |default_route| LambdaMicrovmEgressConnector {
            arn: CONNECTOR.to_string(),
            default_route,
        };
        let mut spec = minimal_spec();
        spec.egress_network_connectors = vec![connector(true), connector(false)];
        assert_eq!(spec.validate(), Ok(()));
        spec.egress_network_connectors = vec![connector(true), connector(true)];
        refused(&spec, "default route");
    }

    // ---- serde ---------------------------------------------------------

    #[test]
    fn spec_round_trips_with_its_wire_names() {
        let mut spec = minimal_spec();
        spec.provider_id = Some(lambda_microvm_provider_id("ca-central-1", MICROVM));
        spec.run_hook_payload = Some("{\"task\":\"x\"}".to_string());
        spec.egress_network_connectors = vec![LambdaMicrovmEgressConnector {
            arn: CONNECTOR.to_string(),
            default_route: true,
        }];
        spec.desired_power_state = PowerState::Suspended;
        let value = serde_json::to_value(&spec).unwrap();
        assert_eq!(value["providerID"], spec.provider_id.clone().unwrap());
        assert_eq!(value["imageArn"], IMAGE);
        assert_eq!(value["imageVersion"], "1");
        assert_eq!(value["size"], 1024);
        assert_eq!(value["runHookPayload"], "{\"task\":\"x\"}");
        assert_eq!(value["maximumDurationSeconds"], 28_800);
        assert_eq!(value["egressNetworkConnectors"][0]["arn"], CONNECTOR);
        assert_eq!(value["egressNetworkConnectors"][0]["defaultRoute"], true);
        assert_eq!(value["desiredPowerState"], "Suspended");
        let back: LambdaMicrovmMachineSpec = serde_json::from_value(value).unwrap();
        assert_eq!(back, spec);
    }

    /// The controller may omit the duration: the service's ceiling applies.
    #[test]
    fn maximum_duration_defaults_to_eight_hours() {
        let spec: LambdaMicrovmMachineSpec = serde_json::from_value(serde_json::json!({
            "providerRef": {"name": "lambda-cc"},
            "imageArn": IMAGE,
            "imageVersion": "1",
            "size": 512,
        }))
        .unwrap();
        assert_eq!(spec.maximum_duration_seconds, MAX_MAXIMUM_DURATION_SECONDS);
        assert_eq!(spec.desired_power_state, PowerState::PoweredOn);
        assert!(spec.egress_network_connectors.is_empty());
    }

    #[test]
    fn status_round_trips_with_its_wire_names() {
        let status = LambdaMicrovmMachineStatus {
            microvm_id: Some(MICROVM.to_string()),
            state: Some("TERMINATED".to_string()),
            state_reason: Some("maximum duration reached".to_string()),
            termination_reason: Some(LambdaMicrovmTerminationReason::Expired),
            observed_power_state: Some(PowerState::Suspended),
            create_failures: 1,
            addresses: vec![MachineAddress {
                address_type: MachineAddressType::ExternalDNS,
                address: "mvm-0123456789abcdef0.microvm.example.com".to_string(),
            }],
            ..Default::default()
        };
        let value = serde_json::to_value(&status).unwrap();
        assert_eq!(value["microvmId"], MICROVM);
        assert_eq!(value["stateReason"], "maximum duration reached");
        assert_eq!(value["terminationReason"], "Expired");
        assert_eq!(value["observedPowerState"], "Suspended");
        assert_eq!(value["addresses"][0]["type"], "ExternalDNS");
        assert!(value.get("startedAt").is_none());
        let back: LambdaMicrovmMachineStatus = serde_json::from_value(value).unwrap();
        assert_eq!(back, status);
    }

    #[test]
    fn termination_reasons_are_the_four_of_the_contract() {
        for (reason, wire) in [
            (LambdaMicrovmTerminationReason::Expired, "Expired"),
            (LambdaMicrovmTerminationReason::Deleted, "Deleted"),
            (
                LambdaMicrovmTerminationReason::RunHookFailed,
                "RunHookFailed",
            ),
            (LambdaMicrovmTerminationReason::Failed, "Failed"),
        ] {
            assert_eq!(serde_json::to_value(reason).unwrap(), wire);
            assert_eq!(reason.as_str(), wire);
        }
    }

    // ---- CRD -----------------------------------------------------------

    #[test]
    fn crd_names() {
        let crd = LambdaMicrovmMachine::crd();
        assert_eq!(crd.spec.names.kind, "LambdaMicrovmMachine");
        assert_eq!(crd.spec.names.plural, "lambdamicrovmmachines");
        assert_eq!(crd.spec.group, "infrastructure.banlieue.io");
        assert_eq!(crd.spec.scope, "Namespaced");
        assert_eq!(crd.spec.names.short_names, Some(vec!["lmvm".to_string()]));
        let template = LambdaMicrovmMachineTemplate::crd();
        assert_eq!(template.spec.names.plural, "lambdamicrovmmachinetemplates");
        assert_eq!(
            template.spec.names.short_names,
            Some(vec!["lmvmt".to_string()])
        );
    }

    #[test]
    fn crd_prints_the_lambda_columns() {
        let crd = LambdaMicrovmMachine::crd();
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
                "Size",
                "Provisioned",
                "State",
                "Power",
                "Expires",
                "ProviderID",
                "Age"
            ]
        );
    }

    fn spec_schema() -> serde_json::Value {
        let crd = LambdaMicrovmMachine::crd();
        let schema = crd.spec.versions[0].schema.clone().unwrap();
        let root = serde_json::to_value(schema.open_api_v3_schema.unwrap()).unwrap();
        root["properties"]["spec"].clone()
    }

    /// What the provider checks is also enforced when the object is stored.
    #[test]
    fn the_schema_carries_the_shapes_and_limits() {
        let spec = spec_schema();
        let p = &spec["properties"];
        assert_eq!(
            p["imageArn"]["pattern"],
            crate::aws::MICROVM_IMAGE_ARN_PATTERN
        );
        assert_eq!(p["size"]["enum"], serde_json::json!(SIZES_MIB));
        assert_eq!(p["runHookPayload"]["maxLength"], MAX_RUN_HOOK_PAYLOAD_CHARS);
        assert_eq!(
            p["maximumDurationSeconds"]["minimum"].as_f64(),
            Some(f64::from(MIN_MAXIMUM_DURATION_SECONDS))
        );
        assert_eq!(
            p["maximumDurationSeconds"]["maximum"].as_f64(),
            Some(f64::from(MAX_MAXIMUM_DURATION_SECONDS))
        );
        let connector = &p["egressNetworkConnectors"]["items"]["properties"]["arn"];
        assert_eq!(connector["pattern"], crate::aws::REGIONAL_ARN_PATTERN);
        let required: Vec<&str> = spec["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        for field in ["providerRef", "imageArn", "imageVersion", "size"] {
            assert!(required.contains(&field), "{field} not required");
        }
    }

    #[test]
    fn the_schema_refuses_powered_off_and_two_default_routes() {
        let spec = spec_schema();
        let power = &spec["properties"]["desiredPowerState"]["x-kubernetes-validations"];
        assert!(
            power[0]["rule"].as_str().unwrap().contains("PoweredOff"),
            "{power}"
        );
        let routes = &spec["properties"]["egressNetworkConnectors"]["x-kubernetes-validations"];
        assert!(
            routes[0]["rule"].as_str().unwrap().contains("defaultRoute"),
            "{routes}"
        );
    }

    #[test]
    fn the_placement_is_immutable_in_the_crd() {
        let spec = spec_schema();
        let rules = &spec["properties"]["failureDomain"]["x-kubernetes-validations"];
        assert_eq!(rules[0]["rule"], "self == oldSelf", "got {spec}");
    }
}
