// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `zone_skip.rs` (ADR-0178 Decision 2).

#[cfg(test)]
mod tests {
    use banlieue_api::banlieue::{ZoneRefusal, ZoneSkip};
    use banlieue_api::common::allocation::{VM_CREATED, ZONE_UNAVAILABLE};
    use banlieue_api::infrastructure::{AzureVirtualMachineSpec, AzureVirtualMachineStatus};
    use banlieue_provider_sdk::status::{condition_status, set_condition};
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;

    use super::super::*;
    use banlieue_api::common::{PowerState, ProviderReference};

    use crate::test_support::{IMAGE_ID, PROVIDER, SUBNET_ID, USABLE_SIZE};

    const ZONE: &str = "2";

    fn at() -> jiff::Timestamp {
        "2026-11-30T12:00:00Z".parse().unwrap()
    }

    fn spec() -> AzureVirtualMachineSpec {
        AzureVirtualMachineSpec {
            provider_id: None,
            failure_domain: Some(format!("{PROVIDER}-{ZONE}")),
            provider_ref: ProviderReference {
                name: PROVIDER.into(),
                namespace: None,
            },
            zone: ZONE.into(),
            size: USABLE_SIZE.into(),
            image_version_id: IMAGE_ID.into(),
            os_disk_size_gi_b: 30,
            os_disk_sku: "StandardSSD_LRS".into(),
            subnet_id: SUBNET_ID.into(),
            accelerated_networking: false,
            trusted_launch: true,
            user_data: None,
            desired_power_state: PowerState::PoweredOn,
        }
    }

    fn status(created: &str, reason: &str) -> AzureVirtualMachineStatus {
        let mut status = AzureVirtualMachineStatus::default();
        set_condition(
            &mut status.conditions,
            VM_CREATED,
            created,
            reason,
            "refused".to_string(),
            1,
        );
        if let Some(c) = status.conditions.iter_mut().find(|c| c.type_ == VM_CREATED) {
            c.last_transition_time = Time(at());
        }
        status
    }

    #[test]
    fn a_zone_unavailable_create_is_a_refusal_of_the_size_in_the_zone() {
        let spec = spec();
        let status = status(condition_status::FALSE, ZONE_UNAVAILABLE);
        assert_eq!(
            zone_refusal(&spec, &status),
            Some(ZoneRefusal {
                zone: ZONE,
                size: USABLE_SIZE,
                reason: ZONE_UNAVAILABLE,
                at: at(),
            })
        );
    }

    #[test]
    fn other_create_failures_are_not_evidence() {
        // Quota is regional and published as capacity (ADR-0161 Decision 3).
        let spec = spec();
        for reason in ["QuotaExceeded", "CreateRefused", "OperationFailed"] {
            assert_eq!(
                zone_refusal(&spec, &status(condition_status::FALSE, reason)),
                None
            );
        }
        assert_eq!(
            zone_refusal(&spec, &status(condition_status::TRUE, "Created")),
            None
        );
        assert_eq!(
            zone_refusal(&spec, &AzureVirtualMachineStatus::default()),
            None
        );
    }

    #[test]
    fn a_machine_that_provisioned_is_not_evidence() {
        let spec = spec();
        let mut status = status(condition_status::FALSE, ZONE_UNAVAILABLE);
        status.initialization.provisioned = Some(true);
        assert_eq!(zone_refusal(&spec, &status), None);
    }

    #[test]
    fn a_machine_without_zone_or_size_is_not_evidence() {
        let status = status(condition_status::FALSE, ZONE_UNAVAILABLE);
        let mut no_zone = spec();
        no_zone.zone.clear();
        assert_eq!(zone_refusal(&no_zone, &status), None);
        let mut no_size = spec();
        no_size.size.clear();
        assert_eq!(zone_refusal(&no_size, &status), None);
    }

    #[test]
    fn the_patch_names_only_zone_skips_and_the_resource_version() {
        let skips = vec![ZoneSkip {
            zone: ZONE.into(),
            size: USABLE_SIZE.into(),
            reason: ZONE_UNAVAILABLE.into(),
            failures: 1,
            last_failure_time: Time(at()),
        }];
        let patch = zone_skips_patch(&skips, "42");
        assert_eq!(patch["metadata"]["resourceVersion"], "42");
        let status = patch["status"].as_object().expect("status");
        assert_eq!(status.keys().collect::<Vec<_>>(), ["zoneSkips"]);
        assert_eq!(patch["status"]["zoneSkips"][0]["zone"], ZONE);
        assert_eq!(patch["status"]["zoneSkips"][0]["size"], USABLE_SIZE);
    }

    #[test]
    fn an_emptied_list_is_written_as_an_empty_array() {
        // A merge patch drops a key set to null; an empty list must clear.
        let patch = zone_skips_patch(&[], "7");
        assert_eq!(patch["status"]["zoneSkips"], serde_json::json!([]));
    }

    #[test]
    fn the_field_manager_is_not_the_provider_reconcilers() {
        assert_ne!(
            FIELD_MANAGER_ZONE_SKIPS,
            banlieue_provider_sdk::ssa::FIELD_MANAGER_PROVIDER_AZURE
        );
    }
}
