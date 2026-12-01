// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `azure_virtual_machine.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;

    const IMAGE: &str = "/subscriptions/00000000-0000-0000-0000-000000000000/resourceGroups/images/providers/Microsoft.Compute/galleries/g/images/kairos/versions/1.0.0";
    const SUBNET: &str = "/subscriptions/00000000-0000-0000-0000-000000000000/resourceGroups/net/providers/Microsoft.Network/virtualNetworks/v/subnets/s";

    fn minimal_spec() -> AzureVirtualMachineSpec {
        AzureVirtualMachineSpec {
            provider_id: None,
            failure_domain: None,
            provider_ref: ProviderReference {
                name: "azure-east".to_string(),
                namespace: None,
            },
            zone: "1".to_string(),
            size: "Standard_D2s_v5".to_string(),
            image_version_id: IMAGE.to_string(),
            os_disk_size_gi_b: 30,
            os_disk_sku: "Premium_LRS".to_string(),
            subnet_id: SUBNET.to_string(),
            accelerated_networking: false,
            trusted_launch: false,
            user_data: None,
            desired_power_state: PowerState::PoweredOn,
        }
    }

    #[test]
    fn provider_id_matches_the_capz_form() {
        assert_eq!(
            azure_provider_id("sub", "rg", "banlieue-abc"),
            "azure:///subscriptions/sub/resourceGroups/rg/providers/Microsoft.Compute/virtualMachines/banlieue-abc"
        );
    }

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
        assert!(spec.validate().unwrap_err().contains("customData"));
    }

    /// ARM's rule (ADR-0164 Decision 5): at most 65,535 bytes before
    /// base64, which is 87,380 base64 characters.
    #[test]
    fn the_user_data_limit_is_azures_65535_bytes() {
        const BASE64_CHARS_PER_GROUP: usize = 4;
        const BYTES_PER_GROUP: usize = 3;
        const ARM_MAX_BASE64_CHARS: usize = 87_380;
        assert_eq!(MAX_USER_DATA_BYTES, 65_535);
        assert_eq!(
            MAX_USER_DATA_BYTES.div_ceil(BYTES_PER_GROUP) * BASE64_CHARS_PER_GROUP,
            ARM_MAX_BASE64_CHARS
        );
    }

    /// The limit counts bytes, as ARM does, not characters.
    #[test]
    fn multi_byte_user_data_is_counted_in_bytes() {
        let mut spec = minimal_spec();
        // 'é' is two bytes in UTF-8.
        let chars = MAX_USER_DATA_BYTES / 2 + 1;
        spec.user_data = Some("é".repeat(chars));
        assert!(spec.validate().is_err());
    }

    #[test]
    fn suspended_is_refused() {
        let mut spec = minimal_spec();
        spec.desired_power_state = PowerState::Suspended;
        assert!(spec.validate().unwrap_err().contains("Suspended"));
    }

    #[test]
    fn powered_off_is_valid() {
        let mut spec = minimal_spec();
        spec.desired_power_state = PowerState::PoweredOff;
        assert_eq!(spec.validate(), Ok(()));
    }

    #[test]
    fn zero_disk_is_refused() {
        let mut spec = minimal_spec();
        spec.os_disk_size_gi_b = 0;
        assert!(spec.validate().unwrap_err().contains("osDiskSizeGiB"));
    }

    #[test]
    fn image_that_is_not_a_resource_id_is_refused() {
        let mut spec = minimal_spec();
        spec.image_version_id = "kairos:1.0.0".to_string();
        assert!(spec.validate().unwrap_err().contains("imageVersionId"));
    }

    #[test]
    fn subnet_that_is_not_a_resource_id_is_refused() {
        let mut spec = minimal_spec();
        spec.subnet_id = "default".to_string();
        assert!(spec.validate().unwrap_err().contains("subnetId"));
    }

    #[test]
    fn spec_serializes_with_camel_case_and_omits_false_flags() {
        let value = serde_json::to_value(minimal_spec()).unwrap();
        assert_eq!(value["osDiskSizeGiB"], 30);
        assert_eq!(value["imageVersionId"], IMAGE);
        assert!(value.get("trustedLaunch").is_none());
        assert!(value.get("acceleratedNetworking").is_none());
        assert!(value.get("providerID").is_none());
    }

    #[test]
    fn pending_operation_round_trips() {
        let status = AzureVirtualMachineStatus {
            pending_operation: Some(AzureOperation {
                action: AzureOperationAction::CreateVm,
                url: "https://management.azure.com/op".to_string(),
                kind: "AsyncOperation".to_string(),
            }),
            ..Default::default()
        };
        let value = serde_json::to_value(&status).unwrap();
        assert_eq!(value["pendingOperation"]["action"], "CreateVm");
        let back: AzureVirtualMachineStatus = serde_json::from_value(value).unwrap();
        assert_eq!(back, status);
    }

    #[test]
    fn create_failures_and_os_disk_tagged_are_omitted_until_set() {
        let value = serde_json::to_value(AzureVirtualMachineStatus::default()).unwrap();
        assert!(value.get("createFailures").is_none(), "{value}");
        assert!(value.get("osDiskTagged").is_none(), "{value}");

        let status = AzureVirtualMachineStatus {
            create_failures: 3,
            os_disk_tagged: true,
            ..Default::default()
        };
        let value = serde_json::to_value(&status).unwrap();
        assert_eq!(value["createFailures"], 3);
        assert_eq!(value["osDiskTagged"], true);
        let back: AzureVirtualMachineStatus = serde_json::from_value(value).unwrap();
        assert_eq!(back, status);
    }

    #[test]
    fn crd_names_do_not_collide_with_capz() {
        use kube::CustomResourceExt;
        let crd = AzureVirtualMachine::crd();
        assert_eq!(crd.spec.names.kind, "AzureVirtualMachine");
        assert_eq!(crd.spec.group, "infrastructure.banlieue.io");
        assert_eq!(crd.spec.names.short_names, Some(vec!["azvm".to_string()]));
    }

    fn spec_schema() -> serde_json::Value {
        use kube::CustomResourceExt;
        let crd = AzureVirtualMachine::crd();
        let schema = crd.spec.versions[0].schema.clone().unwrap();
        let root = serde_json::to_value(schema.open_api_v3_schema.unwrap()).unwrap();
        root["properties"]["spec"].clone()
    }

    /// Where the VM runs is decided once: Azure cannot move a zonal VM to
    /// another zone, and the provider never re-reads the zone of one it
    /// created, so an edit would make the machine name a zone its VM is not
    /// in. The apiserver refuses the edit.
    #[test]
    fn the_placement_is_immutable_in_the_crd() {
        let spec = spec_schema();
        for field in ["zone", "failureDomain"] {
            let rules = &spec["properties"][field]["x-kubernetes-validations"];
            assert_eq!(rules[0]["rule"], "self == oldSelf", "{field}: got {spec}");
        }
    }
}
