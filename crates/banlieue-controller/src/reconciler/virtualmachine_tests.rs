// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for [`super::super::virtualmachine`].
//!
//! The async `reconcile` function isn't unit-testable without a fake kube
//! client; those flows are covered by the scheduler / status_mirror /
//! infra suites (each exercising the pure function it owns). The smoke
//! tests below guard the public constants and error-policy decisions.

#[cfg(test)]
mod tests {
    use super::super::*;

    #[test]
    fn finalizer_constant_uses_project_domain() {
        assert!(VM_FINALIZER.starts_with("banlieue.io/"));
    }

    #[test]
    fn finalizer_constant_is_stable_string() {
        // Stable wire value — changing this WILL strand finalizers on
        // existing VMs in production and is therefore a breaking change.
        // Any modification here must come with a documented migration plan.
        assert_eq!(VM_FINALIZER, "banlieue.io/virtualmachine");
    }

    // ---- image_class_mismatch (ADR-0048) --------------------------------
    //
    // The one combination that must be rejected is `tpmEnabled: true` paired
    // with an `Immediate` image: it clones fine, attaches a vTPM, and seals
    // nothing, because an Immediate template's disk was installed before any
    // per-VM vTPM existed (ADR-0040). Every other pairing is legitimate.

    #[test]
    fn tpm_enabled_with_immediate_image_is_rejected() {
        let mismatch = image_class_mismatch(true, InstallMode::Immediate, false, false);
        assert!(
            mismatch.is_some(),
            "tpmEnabled + Immediate attaches a vTPM that nothing ever seals to"
        );
    }

    #[test]
    fn rejection_message_names_both_objects_and_the_remedy() {
        // The condition message is the whole diagnosis: an operator reading
        // `kubectl describe` must be able to fix this without reading code,
        // so it has to name the field that is wrong AND what to set instead.
        let refusal = image_class_mismatch(true, InstallMode::Immediate, false, false)
            .expect("Immediate + tpmEnabled must be rejected");
        assert_eq!(refusal.reason, REASON_IMAGE_CLASS_MISMATCH);
        let message = refusal.message;
        assert!(message.contains("tpmEnabled"), "names the VMClass field");
        assert!(message.contains("installMode"), "names the VMImage field");
        assert!(message.contains("Deferred"), "names the remedy");
        assert!(
            message.contains("firstBootSealing"),
            "names the other remedy (ADR-0088)"
        );
    }

    #[test]
    fn tpm_enabled_with_deferred_image_is_accepted() {
        // The sanctioned pairing: each clone installs itself, at its own
        // first boot, with its own already-attached vTPM present.
        assert!(image_class_mismatch(true, InstallMode::Deferred, false, false).is_none());
    }

    #[test]
    fn tpm_enabled_with_manual_image_is_accepted() {
        // `Manual` is ADR-0040's documented escape hatch — identical
        // mechanics to Deferred for a build that is not Kairos-driven.
        // banlieue cannot verify what such an image does and must not
        // reject it, or non-Kairos encrypted images have no path at all.
        assert!(image_class_mismatch(true, InstallMode::Manual, false, false).is_none());
    }

    #[test]
    fn absent_template_defaults_to_the_rejected_mode() {
        // A VMImage with no `template` is a Template/BackingFile source — a
        // pre-BUILT disk, hence a pre-LAID one, which ADR-0040 says can never
        // be sealed per VM. The reconcile path resolves the absent case with
        // `InstallMode::default()`, so that default must stay `Immediate` or
        // the fail-closed behaviour silently inverts (ADR-0048 Decision 6).
        assert_eq!(InstallMode::default(), InstallMode::Immediate);
        assert!(image_class_mismatch(true, InstallMode::default(), false, false).is_some());
    }

    // ---- image_class_mismatch, first-boot sealing (ADR-0088) -------------
    //
    // ADR-0088 Decision 3's table, plus the Decision 7 flag: the field is
    // inert unless the controller was started with it on, and then the only
    // newly allowed pairing needs the new field.

    #[test]
    fn tpm_enabled_immediate_image_with_first_boot_sealing_is_accepted_when_enabled() {
        // Each clone seals COS_PERSISTENT to its own vTPM on first boot.
        assert!(image_class_mismatch(true, InstallMode::Immediate, true, true).is_none());
    }

    #[test]
    fn first_boot_sealing_without_tpm_enabled_is_rejected() {
        // Every boot of every clone would halt fail closed: no TPM to seal to.
        for mode in [
            InstallMode::Immediate,
            InstallMode::Deferred,
            InstallMode::Manual,
        ] {
            let refusal = image_class_mismatch(false, mode, true, true)
                .unwrap_or_else(|| panic!("sealing without a vTPM must be refused for {mode:?}"));
            assert_eq!(refusal.reason, REASON_IMAGE_CLASS_MISMATCH);
            assert!(refusal.message.contains("tpmEnabled"));
            assert!(refusal.message.contains("firstBootSealing"));
        }
    }

    #[test]
    fn deferred_and_manual_with_first_boot_sealing_are_accepted_when_enabled() {
        // ADR-0088 row three: Deferred/Manual are unchanged by the field;
        // a Deferred install seals at install time and the policy is a no-op.
        for mode in [InstallMode::Deferred, InstallMode::Manual] {
            assert!(image_class_mismatch(true, mode, true, true).is_none());
        }
    }

    #[test]
    fn first_boot_sealing_declared_while_disabled_is_refused_with_its_own_reason() {
        // Decision 7, as amended: with the flag off a declared field is
        // neither honoured nor ignored. The VM is refused, so nothing boots
        // expecting a policy banlieue never agreed to, and the reason says
        // which switch is off.
        for tpm in [true, false] {
            for mode in [
                InstallMode::Immediate,
                InstallMode::Deferred,
                InstallMode::Manual,
            ] {
                let refusal = image_class_mismatch(tpm, mode, true, false)
                    .unwrap_or_else(|| panic!("flag off must refuse tpm={tpm} {mode:?}"));
                assert_eq!(refusal.reason, REASON_FIRST_BOOT_SEALING_DISABLED);
                assert!(refusal.message.contains("--enable-first-boot-sealing"));
            }
        }
    }

    #[test]
    fn the_flag_alone_changes_nothing_for_images_that_do_not_declare_sealing() {
        // "Behaviour changes on upgrade are confined to opted-in VMs":
        // turning the flag on must not change any undeclared pairing.
        for tpm in [true, false] {
            for mode in [
                InstallMode::Immediate,
                InstallMode::Deferred,
                InstallMode::Manual,
            ] {
                assert_eq!(
                    image_class_mismatch(tpm, mode, false, true),
                    image_class_mismatch(tpm, mode, false, false),
                    "tpm={tpm} {mode:?}"
                );
            }
        }
    }

    // ---- spec.paused (in-band pause) ------------------------------------
    //
    // Same convention as `VSphereCluster.spec.paused` (ADR-0002) and
    // `ProviderClass.spec.paused` (ADR-0012): while paused the reconciler
    // does nothing but report `Paused=True` / `Ready=False`; on resume the
    // `Paused` condition disappears rather than flipping to False, exactly
    // like the fresh-built condition list in vsphere_cluster's
    // `build_status`.

    #[test]
    fn paused_status_reports_paused_and_not_ready() {
        let status = paused_status(None, 7);

        let paused = status
            .conditions
            .iter()
            .find(|c| c.type_ == CONDITION_PAUSED)
            .expect("paused status must carry a Paused condition");
        assert_eq!(paused.status, condition_status::TRUE);
        assert_eq!(paused.reason, REASON_PAUSED);

        let ready = status
            .conditions
            .iter()
            .find(|c| c.type_ == condition_types::READY)
            .expect("paused status must carry a Ready condition");
        assert_eq!(ready.status, condition_status::FALSE);
        assert_eq!(ready.reason, REASON_PAUSED);

        assert_eq!(status.observed_generation, Some(7));
    }

    #[test]
    fn paused_status_preserves_previously_mirrored_fields() {
        // The whole-status SSA rule (`patch_status`'s doc comment): a paused
        // patch that dropped `observedPowerState` / `scheduled` / other
        // mirrored fields would make the apiserver retract this manager's
        // ownership of them, wiping them for as long as the VM stays paused.
        use banlieue_api::common::PowerState;

        let mut current = VirtualMachineStatus {
            observed_power_state: Some(PowerState::PoweredOn),
            ..Default::default()
        };
        set_condition(
            &mut current.conditions,
            condition_types::SCHEDULED,
            condition_status::TRUE,
            "Scheduled",
            "VirtualMachine scheduled successfully",
            3,
        );

        let status = paused_status(Some(&current), 4);

        assert_eq!(status.observed_power_state, Some(PowerState::PoweredOn));
        let scheduled = status
            .conditions
            .iter()
            .find(|c| c.type_ == condition_types::SCHEDULED)
            .expect("pre-existing conditions must survive the paused patch");
        assert_eq!(scheduled.status, condition_status::TRUE);
    }

    #[test]
    fn clear_paused_removes_the_condition_on_resume() {
        let mut status = paused_status(None, 2);
        clear_paused(&mut status.conditions);
        assert!(
            !status
                .conditions
                .iter()
                .any(|c| c.type_ == CONDITION_PAUSED),
            "resume must drop the Paused condition entirely"
        );
    }

    #[test]
    fn clear_paused_leaves_other_conditions_alone() {
        let mut status = paused_status(None, 2);
        let before: Vec<String> = status
            .conditions
            .iter()
            .filter(|c| c.type_ != CONDITION_PAUSED)
            .map(|c| c.type_.clone())
            .collect();

        clear_paused(&mut status.conditions);

        // Only Paused is removed; Ready (stale, from the paused patch) is
        // left for the resumed reconcile pass to overwrite with a real value.
        let after: Vec<String> = status.conditions.iter().map(|c| c.type_.clone()).collect();
        assert_eq!(after, before);

        // And on a list that was never paused it is a no-op.
        let mut untouched = VirtualMachineStatus::default();
        clear_paused(&mut untouched.conditions);
        assert!(untouched.conditions.is_empty());
    }

    #[test]
    fn paused_wire_strings_are_stable() {
        // Stable wire values — operators and tests match on these.
        assert_eq!(CONDITION_PAUSED, "Paused");
        assert_eq!(REASON_PAUSED, "Paused");
    }

    #[test]
    fn tpm_disabled_accepts_every_install_mode() {
        // Without a vTPM there is nothing to seal to, so no pairing is a
        // mismatch — including Immediate, which is the common case and must
        // not regress.
        for mode in [
            InstallMode::Immediate,
            InstallMode::Deferred,
            InstallMode::Manual,
        ] {
            assert!(
                image_class_mismatch(false, mode, false, false).is_none(),
                "tpmEnabled: false must accept {mode:?}"
            );
        }
    }

    // ---- plan_finalize (ADR-0090) ---------------------------------------
    //
    // Pure decision step of the deletion cascade: given each backend kind's
    // resolved InfraState, decide what to delete and whether every kind is
    // confirmed gone. `Unknown` (a lookup error other than 404) must behave
    // like neither Absent nor Present — this is the whole fix.

    fn states(
        vsphere: InfraState,
        libvirt: InfraState,
        cloud_hypervisor: InfraState,
        proxmox: InfraState,
    ) -> [(InfraKind, InfraState); INFRA_KIND_COUNT] {
        states5(
            vsphere,
            libvirt,
            cloud_hypervisor,
            proxmox,
            InfraState::Absent,
        )
    }

    fn states5(
        vsphere: InfraState,
        libvirt: InfraState,
        cloud_hypervisor: InfraState,
        proxmox: InfraState,
        azure: InfraState,
    ) -> [(InfraKind, InfraState); INFRA_KIND_COUNT] {
        let mut states = only_ec2(InfraState::Absent);
        states[0].1 = vsphere;
        states[1].1 = libvirt;
        states[2].1 = cloud_hypervisor;
        states[3].1 = proxmox;
        states[4].1 = azure;
        states
    }

    /// Every kind absent but `EC2Machine`, which is `ec2`.
    fn only_ec2(ec2: InfraState) -> [(InfraKind, InfraState); INFRA_KIND_COUNT] {
        [
            (InfraKind::VSphere, InfraState::Absent),
            (InfraKind::Libvirt, InfraState::Absent),
            (InfraKind::CloudHypervisor, InfraState::Absent),
            (InfraKind::Proxmox, InfraState::Absent),
            (InfraKind::Azure, InfraState::Absent),
            (InfraKind::Ec2, ec2),
            (InfraKind::LambdaMicrovm, InfraState::Absent),
        ]
    }

    /// Every kind absent but `LambdaMicrovmMachine`, which is `lambda`.
    fn only_lambda(lambda: InfraState) -> [(InfraKind, InfraState); INFRA_KIND_COUNT] {
        let mut states = only_ec2(InfraState::Absent);
        states[INFRA_KIND_COUNT - 1].1 = lambda;
        states
    }

    #[test]
    fn infra_kinds_cover_every_kind_including_azure() {
        assert_eq!(INFRA_KINDS.len(), INFRA_KIND_COUNT);
        assert!(INFRA_KINDS.contains(&InfraKind::Azure));
        assert!(INFRA_KINDS.contains(&InfraKind::Proxmox));
        assert!(INFRA_KINDS.contains(&InfraKind::Ec2));
        assert!(INFRA_KINDS.contains(&InfraKind::LambdaMicrovm));
    }

    #[test]
    fn a_present_lambda_microvm_machine_is_deleted_and_blocks_the_finalizer() {
        let plan = plan_finalize(&only_lambda(InfraState::Present));
        assert_eq!(plan.delete, vec![InfraKind::LambdaMicrovm]);
        assert!(!plan.remove_finalizer);
        for state in [InfraState::Unknown, InfraState::Terminating] {
            let plan = plan_finalize(&only_lambda(state));
            assert!(plan.delete.is_empty(), "{state:?}");
            assert!(!plan.remove_finalizer, "{state:?}");
        }
    }

    #[test]
    fn a_present_ec2_machine_is_deleted_and_blocks_the_finalizer() {
        let plan = plan_finalize(&only_ec2(InfraState::Present));
        assert_eq!(plan.delete, vec![InfraKind::Ec2]);
        assert!(!plan.remove_finalizer);
    }

    #[test]
    fn an_unknown_or_terminating_ec2_machine_blocks_the_finalizer() {
        for state in [InfraState::Unknown, InfraState::Terminating] {
            let plan = plan_finalize(&only_ec2(state));
            assert!(plan.delete.is_empty(), "{state:?}");
            assert!(!plan.remove_finalizer, "{state:?}");
        }
        assert!(plan_finalize(&only_ec2(InfraState::Absent)).remove_finalizer);
    }

    #[test]
    fn a_present_azure_machine_is_deleted_and_blocks_the_finalizer() {
        let plan = plan_finalize(&states5(
            InfraState::Absent,
            InfraState::Absent,
            InfraState::Absent,
            InfraState::Absent,
            InfraState::Present,
        ));
        assert_eq!(plan.delete, vec![InfraKind::Azure]);
        assert!(!plan.remove_finalizer);
    }

    #[test]
    fn an_unknown_azure_lookup_blocks_the_finalizer() {
        let plan = plan_finalize(&states5(
            InfraState::Absent,
            InfraState::Absent,
            InfraState::Absent,
            InfraState::Absent,
            InfraState::Unknown,
        ));
        assert!(plan.delete.is_empty());
        assert!(!plan.remove_finalizer);
    }

    #[test]
    fn all_absent_removes_the_finalizer() {
        let plan = plan_finalize(&states(
            InfraState::Absent,
            InfraState::Absent,
            InfraState::Absent,
            InfraState::Absent,
        ));
        assert!(plan.remove_finalizer);
        assert!(plan.delete.is_empty());
    }

    #[test]
    fn a_present_kind_is_deleted_and_finalizer_stays() {
        let plan = plan_finalize(&states(
            InfraState::Present,
            InfraState::Absent,
            InfraState::Absent,
            InfraState::Absent,
        ));
        assert_eq!(plan.delete, vec![InfraKind::VSphere]);
        assert!(!plan.remove_finalizer);
    }

    #[test]
    fn a_terminating_kind_is_not_deleted_again_and_finalizer_stays() {
        // Already has a deletionTimestamp — its own finalizer is doing the
        // work; issuing another delete is a redundant no-op at best.
        let plan = plan_finalize(&states(
            InfraState::Terminating,
            InfraState::Absent,
            InfraState::Absent,
            InfraState::Absent,
        ));
        assert!(plan.delete.is_empty());
        assert!(!plan.remove_finalizer);
    }

    #[test]
    fn an_unknown_kind_blocks_finalizer_removal_but_is_never_queued_for_delete() {
        // There is nothing safe to act on for a kind whose lookup failed —
        // it is not asked to delete anything, and it is not treated as gone.
        let plan = plan_finalize(&states(
            InfraState::Absent,
            InfraState::Absent,
            InfraState::Absent,
            InfraState::Unknown,
        ));
        assert!(plan.delete.is_empty());
        assert!(!plan.remove_finalizer);
    }

    #[test]
    fn an_unknown_kind_does_not_block_a_present_kinds_delete() {
        // This is the actual bug: a lookup failure on one kind (e.g. an RBAC
        // gap on a backend this VM never used) must not prevent a *different*
        // kind's backend VM from being torn down.
        let plan = plan_finalize(&states(
            InfraState::Present,
            InfraState::Absent,
            InfraState::Absent,
            InfraState::Unknown,
        ));
        assert_eq!(plan.delete, vec![InfraKind::VSphere]);
        assert!(!plan.remove_finalizer);
    }

    #[test]
    fn every_present_kind_is_queued_for_delete_in_one_pass() {
        let plan = plan_finalize(&states(
            InfraState::Present,
            InfraState::Present,
            InfraState::Absent,
            InfraState::Absent,
        ));
        assert_eq!(plan.delete, vec![InfraKind::VSphere, InfraKind::Libvirt]);
        assert!(!plan.remove_finalizer);
    }

    // ---- placement_candidates: a placed VM keeps its machine's Provider ----
    //
    // The first pass applies the infra CR, then writes `status.scheduled`. A
    // pass that reads the VM before that status write lands sees no recorded
    // placement and would schedule again; with anti-affinity across several
    // Providers the answer can differ, and re-applying the infra CR rewrote
    // its `providerRef` under a guest another host had already started (found
    // live: two tenant pools on three Cloud Hypervisor hosts). An existing
    // machine's Provider is the placement until `status.scheduled` says so.

    fn named_provider(name: &str) -> Provider {
        serde_json::from_value(serde_json::json!({
            "apiVersion": "banlieue.io/v1alpha1",
            "kind": "Provider",
            "metadata": { "name": name, "namespace": "banlieue-system" },
            "spec": {
                "providerClassRef": { "name": "cloud-hypervisor" },
                "connection": { "endpoint": "ch://host.example" }
            }
        }))
        .expect("a minimal Provider")
    }

    fn names(providers: &[Provider]) -> Vec<String> {
        providers.iter().map(ResourceExt::name_any).collect()
    }

    fn recorded(provider: &str) -> ScheduledPlacement {
        ScheduledPlacement {
            provider_name: provider.into(),
            provider_class: "cloud-hypervisor".into(),
            failure_domain: provider.into(),
            resolved_storage: vec![],
            resolved_networks: vec![],
            scheduled_at: None,
        }
    }

    fn three() -> Vec<Provider> {
        vec![
            named_provider("bar"),
            named_provider("baz"),
            named_provider("foo"),
        ]
    }

    /// The placement an existing infra CR names: its Provider and, when it
    /// records one, its failure domain.
    fn machine_on(provider: &str, failure_domain: Option<&str>) -> MachinePlacement {
        MachinePlacement {
            provider: provider.into(),
            failure_domain: failure_domain.map(str::to_string),
        }
    }

    #[test]
    fn a_vm_with_no_machine_is_scheduled_over_every_candidate() {
        assert_eq!(
            names(&placement_candidates(three(), None, None)),
            ["bar", "baz", "foo"]
        );
    }

    #[test]
    fn a_vm_whose_machine_exists_but_whose_placement_is_unread_keeps_that_provider() {
        let machine = machine_on("bar", None);
        assert_eq!(
            names(&placement_candidates(three(), None, Some(&machine))),
            ["bar"]
        );
    }

    #[test]
    fn a_recorded_placement_leaves_the_candidates_to_the_migration_policy() {
        let placed = recorded("foo");
        let machine = machine_on("bar", None);
        assert_eq!(
            names(&placement_candidates(
                three(),
                Some(&placed),
                Some(&machine)
            )),
            ["bar", "baz", "foo"]
        );
    }

    #[test]
    fn a_machine_on_a_provider_no_longer_a_candidate_does_not_pin_the_vm() {
        let machine = machine_on("gone", None);
        assert_eq!(
            names(&placement_candidates(three(), None, Some(&machine))),
            ["bar", "baz", "foo"]
        );
    }

    // ---- ... and its failure domain, on a Provider with several -------------
    //
    // One cloud Provider is one region with a failure domain per availability
    // zone, so pinning the Provider alone left the zone open: a stale pass
    // re-spread the VM against siblings placed since, chose the other zone,
    // and re-applied the EC2Machine with that zone's `zone` and `subnetId`
    // after the provider had already launched the instance in the first zone
    // (found live: an EC2 pool member whose machine said one zone while its
    // instance ran in the other). The machine's failure domain is the
    // placement too.

    const ZONE_A: &str = "ec2-zone-a";
    const ZONE_B: &str = "ec2-zone-b";

    fn two_zone_provider(name: &str) -> Provider {
        let mut provider = named_provider(name);
        provider.status = Some(
            serde_json::from_value(serde_json::json!({
                "failureDomains": [{ "name": ZONE_A }, { "name": ZONE_B }]
            }))
            .expect("a Provider status with two failure domains"),
        );
        provider
    }

    fn domains(providers: &[Provider]) -> Vec<(String, String)> {
        providers
            .iter()
            .flat_map(|p| {
                p.status
                    .iter()
                    .flat_map(|s| s.failure_domains.iter())
                    .map(|fd| (p.name_any(), fd.name.clone()))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    fn pair(provider: &str, fd: &str) -> (String, String) {
        (provider.to_string(), fd.to_string())
    }

    #[test]
    fn a_vm_whose_machine_exists_but_whose_placement_is_unread_keeps_its_failure_domain() {
        let providers = vec![two_zone_provider("cloud"), two_zone_provider("other")];
        let machine = machine_on("cloud", Some(ZONE_A));
        assert_eq!(
            domains(&placement_candidates(providers, None, Some(&machine))),
            [pair("cloud", ZONE_A)],
            "only the machine's own (provider, failure domain) may be chosen"
        );
    }

    #[test]
    fn a_machine_recording_no_failure_domain_pins_only_its_provider() {
        let providers = vec![two_zone_provider("cloud"), two_zone_provider("other")];
        let machine = machine_on("cloud", None);
        assert_eq!(
            domains(&placement_candidates(providers, None, Some(&machine))),
            [pair("cloud", ZONE_A), pair("cloud", ZONE_B)]
        );
    }

    #[test]
    fn a_machine_in_a_failure_domain_its_provider_no_longer_publishes_pins_only_its_provider() {
        let providers = vec![two_zone_provider("cloud")];
        let machine = machine_on("cloud", Some("ec2-zone-gone"));
        assert_eq!(
            domains(&placement_candidates(providers, None, Some(&machine))),
            [pair("cloud", ZONE_A), pair("cloud", ZONE_B)],
            "a vanished domain is left to the scheduler, as a vanished Provider is"
        );
    }

    #[test]
    fn a_recorded_placement_leaves_every_failure_domain_to_the_migration_policy() {
        let providers = vec![two_zone_provider("cloud")];
        let placed = recorded("cloud");
        let machine = machine_on("cloud", Some(ZONE_A));
        assert_eq!(
            domains(&placement_candidates(
                providers,
                Some(&placed),
                Some(&machine)
            )),
            [pair("cloud", ZONE_A), pair("cloud", ZONE_B)]
        );
    }

    // ---- the apply step waits for a terminating infra CR ----------------------

    /// After a recreate (or an allocation-failure re-placement, ADR-0173)
    /// deletes the infra CR, the next pass must not apply the new one onto
    /// the object that is still being finalized under the same name: the
    /// patch would land on an object that is about to vanish.
    #[test]
    fn the_apply_waits_only_for_a_terminating_infra_cr() {
        assert!(waits_for_infra(InfraState::Terminating));
        for state in [InfraState::Absent, InfraState::Present, InfraState::Unknown] {
            assert!(!waits_for_infra(state), "{state:?}");
        }
    }

    // ---- an image republish does not touch a running machine ------------------

    fn missing_image_ref() -> InfraBuildError {
        InfraBuildError::MissingResolvedImageRef {
            image: "img".into(),
            provider: "foo".into(),
            zone: "bar".into(),
        }
    }

    fn initialization(provisioned: Option<bool>) -> InitializationStatus {
        InitializationStatus { provisioned }
    }

    /// While a `VMImage` republishes, its row for the provider is not ready
    /// and the builder has no image ref. The image is used only to create a
    /// machine, so a provisioned infra CR is left as it is and mirrored,
    /// instead of the VM reporting `InfraBuildFailed` (found live: a running
    /// Azure VM went `Ready=False` for the 14 minutes a gallery version took).
    #[test]
    fn a_missing_image_ref_keeps_a_provisioned_infra_cr() {
        assert!(keeps_provisioned_infra(
            &missing_image_ref(),
            Some(&initialization(Some(true)))
        ));
    }

    /// A machine that has not provisioned still needs the image: it waits.
    #[test]
    fn a_missing_image_ref_still_fails_a_machine_not_yet_provisioned() {
        assert!(!keeps_provisioned_infra(&missing_image_ref(), None));
        for provisioned in [None, Some(false)] {
            assert!(
                !keeps_provisioned_infra(&missing_image_ref(), Some(&initialization(provisioned))),
                "{provisioned:?}"
            );
        }
    }

    /// Any other build failure is a real error, even on a running machine.
    #[test]
    fn another_build_failure_is_reported_on_a_provisioned_machine() {
        assert!(!keeps_provisioned_infra(
            &InfraBuildError::UnresolvedClass("small".into()),
            Some(&initialization(Some(true)))
        ));
    }

    /// The Lambda MicroVM counterpart (ADR-0169): a row with no entry for the
    /// size leaves a running machine alone, and makes a new one wait.
    #[test]
    fn a_missing_microvm_image_keeps_a_provisioned_infra_cr_and_waits_otherwise() {
        let missing = InfraBuildError::MissingMicrovmImage {
            image: "sandbox".into(),
            provider: "lmvm1".into(),
            size: 2048,
        };
        assert!(keeps_provisioned_infra(
            &missing,
            Some(&initialization(Some(true)))
        ));
        assert!(!keeps_provisioned_infra(&missing, None));
        assert!(!keeps_provisioned_infra(
            &missing,
            Some(&initialization(Some(false)))
        ));
    }

    /// ADR-0197 Decision 2: an EIF not measured yet makes a new enclave
    /// machine wait, and leaves a running one alone.
    #[test]
    fn missing_enclave_measurements_keep_a_provisioned_infra_cr_and_wait_otherwise() {
        let missing = InfraBuildError::MissingEnclaveMeasurements {
            image: "enclave-image".into(),
            enclave_image: "registry.internal:5000/enclave@sha256:0123".into(),
        };
        assert!(keeps_provisioned_infra(
            &missing,
            Some(&initialization(Some(true)))
        ));
        assert!(!keeps_provisioned_infra(&missing, None));
    }

    /// ADR-0187 Decision 1: an EC2 machine's enclave is frozen by copying it
    /// from the live object, so the build freezes only when that object was
    /// read. A machine gone between the existence check and the read is
    /// built afresh from the class: built from the frozen class instead, an
    /// enclave class would be applied as a plain machine.
    #[test]
    fn an_ec2_build_freezes_only_from_a_machine_it_read() {
        assert!(builds_frozen(InfraKind::Ec2, true, true));
        assert!(!builds_frozen(InfraKind::Ec2, true, false));
        assert!(!builds_frozen(InfraKind::Ec2, false, false));
        // Other kinds keep the existence check alone.
        assert!(builds_frozen(InfraKind::Libvirt, true, false));
        assert!(!builds_frozen(InfraKind::Libvirt, false, false));
    }

    /// A refusal by the class is reported even on a running machine.
    #[test]
    fn a_class_refusal_is_reported_on_a_provisioned_machine() {
        let refused = InfraBuildError::Refused {
            provider_class: "lambda-microvms",
            field: "VMClass small sets tpmEnabled".into(),
            why: "a Lambda MicroVM has no vTPM".into(),
        };
        assert!(!keeps_provisioned_infra(
            &refused,
            Some(&initialization(Some(true)))
        ));
    }
}
