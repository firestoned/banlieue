// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for [`super::super::virtualmachinemove`]: the move-fields guard (ADR-0127
//! Decision 4).

#[cfg(test)]
mod tests {
    use k8s_openapi::api::admissionregistration::v1::{
        ValidatingAdmissionPolicyBinding, ValidatingAdmissionPolicyBindingSpec,
    };
    use kube::core::ObjectMeta;

    use super::super::*;

    fn binding(policy: &str, actions: &[&str]) -> ValidatingAdmissionPolicyBinding {
        ValidatingAdmissionPolicyBinding {
            metadata: ObjectMeta {
                name: Some(MOVE_FIELDS_POLICY.into()),
                ..Default::default()
            },
            spec: ValidatingAdmissionPolicyBindingSpec {
                policy_name: policy.into(),
                validation_actions: actions.iter().map(|a| a.to_string()).collect(),
                ..Default::default()
            },
        }
    }

    #[test]
    fn the_move_fields_are_guarded_only_by_a_deny_binding_of_the_policy() {
        assert!(binding_guards(
            Some(&binding(MOVE_FIELDS_POLICY, &["Deny"])),
            true
        ));
        assert!(binding_guards(
            Some(&binding(MOVE_FIELDS_POLICY, &["Deny", "Audit"])),
            true
        ));
    }

    #[test]
    fn a_missing_warning_or_misdirected_binding_guards_nothing() {
        assert!(!binding_guards(None, true));
        assert!(!binding_guards(
            Some(&binding(MOVE_FIELDS_POLICY, &["Warn", "Audit"])),
            true
        ));
        assert!(!binding_guards(
            Some(&binding("some-other-policy", &["Deny"])),
            true
        ));
        let mut empty = binding(MOVE_FIELDS_POLICY, &["Deny"]);
        empty.spec = ValidatingAdmissionPolicyBindingSpec::default();
        assert!(!binding_guards(Some(&empty), true));
    }

    #[test]
    fn a_binding_without_its_policy_guards_nothing() {
        // A binding to a policy that does not exist admits everything.
        assert!(!binding_guards(
            Some(&binding(MOVE_FIELDS_POLICY, &["Deny"])),
            false
        ));
    }
}
