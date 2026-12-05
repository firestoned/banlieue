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

    // ------------------------------------------------------------------ abort

    fn source_marked_by(move_id: Option<&str>) -> CloudHypervisorMachine {
        let mut m: CloudHypervisorMachine = serde_json::from_value(serde_json::json!({
            "apiVersion": "infrastructure.banlieue.io/v1alpha1",
            "kind": "CloudHypervisorMachine",
            "metadata": {"name": "web-0", "namespace": "apps"},
            "spec": {
                "providerRef": { "name": "src" },
                "cpus": { "boot": 2 },
                "memory": { "sizeMiB": 2048 },
                "storageClass": "default",
                "bootSource": { "kind": "image", "image": "debian-13.raw" },
                "osDiskSizeGiB": 10,
                "nics": []
            },
        }))
        .unwrap();
        m.spec.move_out = move_id.map(|id| banlieue_api::infrastructure::ChMoveOut {
            move_id: id.into(),
            peer: None,
            cutover: false,
            abort: false,
        });
        m
    }

    /// The abort marks the source only when the source's `moveOut` is this move's.
    #[test]
    fn an_abort_marks_a_source_this_move_marked() {
        let patch = source_abort_patch(&source_marked_by(Some("this-move")), "this-move");
        assert_eq!(
            patch,
            Some(serde_json::json!({ "moveOut": { "moveId": "this-move", "abort": true } }))
        );
    }

    /// Found live: a move deleted while the source still carried an earlier move's `moveOut`
    /// wrote its own id there, which the immutable `moveId` refused, so the move never finished
    /// deleting. That `moveOut` is not this move's to abort; nothing is written.
    #[test]
    fn an_abort_leaves_another_moves_move_out_and_an_unmarked_source_alone() {
        assert_eq!(
            source_abort_patch(&source_marked_by(Some("an-earlier-move")), "this-move"),
            None
        );
        assert_eq!(
            source_abort_patch(&source_marked_by(None), "this-move"),
            None
        );
    }
}
