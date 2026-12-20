// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `zone_skip.rs` (ADR-0178 Decision 2 on EC2): a refused
//! create of the machine's type in its zone is the evidence, nothing else.

#[cfg(test)]
mod tests {
    use banlieue_api::common::allocation::{VM_CREATED, ZONE_UNAVAILABLE};
    use banlieue_api::common::{PowerState, ProviderReference};
    use banlieue_api::infrastructure::{EC2MachineSpec, EC2MachineStatus, Ec2VolumeType};
    use banlieue_provider_sdk::status::{condition_status, set_condition};
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;

    use super::super::*;
    use crate::test_support::{PROVIDER, TYPE_SMALL, ZONE_A};

    const ROOT_GIB: u32 = 8;

    fn at() -> jiff::Timestamp {
        "2026-12-05T12:00:00Z".parse().expect("time")
    }

    fn spec() -> EC2MachineSpec {
        EC2MachineSpec {
            provider_id: None,
            failure_domain: Some(format!("{PROVIDER}-{ZONE_A}")),
            provider_ref: ProviderReference {
                name: PROVIDER.into(),
                namespace: None,
            },
            zone: ZONE_A.into(),
            instance_type: TYPE_SMALL.into(),
            image_id: "ami-0123456789abcdef0".into(),
            root_device_name: "/dev/xvda".into(),
            root_volume_gi_b: ROOT_GIB,
            volume_type: Ec2VolumeType::Gp3,
            iops: None,
            throughput: None,
            kms_key_id: None,
            subnet_id: "subnet-0123456789abcdef0".into(),
            security_group_ids: vec!["sg-0123456789abcdef0".into()],
            tpm_enabled: false,
            user_data: None,
            desired_power_state: PowerState::PoweredOn,
            enclave_enabled: false,
            nitro_enclave: None,
        }
    }

    fn status(created: &str, reason: &str) -> EC2MachineStatus {
        let mut status = EC2MachineStatus::default();
        set_condition(
            &mut status.conditions,
            VM_CREATED,
            created,
            reason,
            "refused",
            1,
        );
        if let Some(c) = status.conditions.iter_mut().find(|c| c.type_ == VM_CREATED) {
            c.last_transition_time = Time(at());
        }
        status
    }

    #[test]
    fn a_zone_unavailable_create_is_a_refusal_of_the_type_in_the_zone() {
        let spec = spec();
        let refusal = zone_refusal(&spec, &status(condition_status::FALSE, ZONE_UNAVAILABLE))
            .expect("a refusal");
        assert_eq!(refusal.zone, ZONE_A);
        assert_eq!(refusal.size, TYPE_SMALL);
        assert_eq!(refusal.reason, ZONE_UNAVAILABLE);
        assert_eq!(refusal.at, at());
    }

    #[test]
    fn quota_and_other_failures_and_a_provisioned_machine_are_not_evidence() {
        let spec = spec();
        for reason in ["QuotaExceeded", "CreateRefused", "ForeignResource"] {
            assert!(zone_refusal(&spec, &status(condition_status::FALSE, reason)).is_none());
        }
        let mut provisioned = status(condition_status::FALSE, ZONE_UNAVAILABLE);
        provisioned.initialization.provisioned = Some(true);
        assert!(zone_refusal(&spec, &provisioned).is_none());
        assert!(zone_refusal(&spec, &EC2MachineStatus::default()).is_none());
    }

    #[test]
    fn the_field_manager_is_not_the_provider_reconcilers() {
        assert_eq!(
            FIELD_MANAGER_ZONE_SKIPS,
            "banlieue.io/provider-ec2-zone-skips"
        );
        assert_ne!(
            FIELD_MANAGER_ZONE_SKIPS,
            banlieue_provider_sdk::ssa::FIELD_MANAGER_PROVIDER_EC2
        );
    }
}
