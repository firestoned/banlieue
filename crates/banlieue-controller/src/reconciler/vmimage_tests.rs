// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for the `VMImage` aggregate-readiness reconciler.

#[cfg(test)]
mod tests {
    use super::super::*;
    use banlieue_provider_sdk::status::condition_status;

    fn row(name: &str, ready: bool, reason: Option<&str>) -> ImagePerProviderStatus {
        ImagePerProviderStatus {
            provider_name: name.to_string(),
            provider_namespace: "banlieue-system".to_string(),
            ready,
            resolved_ref: None,
            reason: reason.map(str::to_string),
            message: None,
            zones: vec![],
            source_digest: None,
            min_os_disk_size_gib: None,
            superseded_refs: Vec::new(),
            ec2: None,
            lambda_microvms: None,
        }
    }

    #[test]
    fn no_rows_means_unknown_not_false() {
        // Nothing has reported yet. False would claim knowledge the controller
        // does not have, and would show a red READY column for an image whose
        // providers simply have not reconciled.
        let agg = aggregate_ready(&[]);
        assert_eq!(agg.status, condition_status::UNKNOWN);
        assert_eq!(agg.reason, reasons::NO_PROVIDERS);
    }

    #[test]
    fn ready_only_when_every_provider_is_ready() {
        let agg = aggregate_ready(&[row("vc-1", true, None), row("kvm-1", true, None)]);
        assert_eq!(agg.status, condition_status::TRUE);
        assert_eq!(agg.reason, reasons::RECONCILED);
        assert!(agg.message.contains('2'), "{}", agg.message);
    }

    #[test]
    fn one_unready_provider_makes_the_whole_image_unready() {
        // This is the case the old per-provider aggregation got wrong: vSphere
        // saw only its own ready row and published Ready=True while libvirt
        // was still importing.
        let agg = aggregate_ready(&[
            row("vc-1", true, None),
            row("kvm-1", false, Some("Importing")),
        ]);
        assert_eq!(agg.status, condition_status::FALSE);
    }

    #[test]
    fn the_aggregate_reason_is_inherited_from_a_blocking_provider() {
        // An operator reading `Ready=False` needs somewhere to look next, so
        // the aggregate borrows a blocking provider's own reason.
        //
        // *Which* one is chosen by provider identity, not list position:
        // perProvider is merge-keyed (ADR-0015), so the apiserver returns it
        // in no guaranteed order and "the first" is not a stable concept.
        // Ordering by (namespace, name) makes the condition stop flapping
        // between two equally-blocking providers.
        let agg = aggregate_ready(&[
            row("vc-1", false, Some("TemplateNotFound")),
            row("kvm-1", false, Some("Importing")),
        ]);
        assert_eq!(agg.reason, "Importing", "kvm-1 sorts before vc-1");
        assert!(agg.message.contains("2 of 2"), "{}", agg.message);
    }

    #[test]
    fn the_aggregate_reason_does_not_depend_on_list_order() {
        let forward = aggregate_ready(&[
            row("vc-1", false, Some("TemplateNotFound")),
            row("kvm-1", false, Some("Importing")),
        ]);
        let reversed = aggregate_ready(&[
            row("kvm-1", false, Some("Importing")),
            row("vc-1", false, Some("TemplateNotFound")),
        ]);
        assert_eq!(forward.reason, reversed.reason);
    }

    #[test]
    fn an_unready_row_without_a_reason_still_yields_a_usable_one() {
        let agg = aggregate_ready(&[row("vc-1", false, None)]);
        assert_eq!(agg.status, condition_status::FALSE);
        assert_eq!(agg.reason, reasons::NOT_READY);
    }

    #[test]
    fn aggregation_ignores_provider_ordering() {
        // perProvider is a merge-keyed map now (ADR-0015), so the apiserver
        // gives no ordering guarantee across managers.
        let a = aggregate_ready(&[row("a", true, None), row("b", false, Some("Importing"))]);
        let b = aggregate_ready(&[row("b", false, Some("Importing")), row("a", true, None)]);
        assert_eq!(a.status, b.status);
        assert_eq!(a.reason, b.reason);
    }

    // ---------- what the controller actually writes -----------------------

    #[test]
    fn the_patch_carries_conditions_and_nothing_else() {
        // The whole point of ADR-0015: this manager owns `conditions` alone.
        // Touching perProvider or buildArtifact here would re-create the
        // contention the ADR removed.
        let patch = build_status_patch("img", &aggregate_ready(&[row("a", true, None)]), 7, None);
        let status = patch["status"].as_object().expect("status object");
        assert!(status.contains_key("conditions"));
        assert!(
            !status.contains_key("perProvider"),
            "perProvider belongs to the providers"
        );
        assert!(
            !status.contains_key("buildArtifact"),
            "buildArtifact belongs to banlieue-imagebuilder"
        );
        assert!(
            !status.contains_key("firstBootSealing"),
            "nothing declared, nothing claimed; omitting it releases the field"
        );
    }

    #[test]
    fn the_patch_carries_first_boot_sealing_provenance_when_known() {
        let patch = build_status_patch(
            "img",
            &aggregate_ready(&[row("a", true, None)]),
            7,
            Some(FirstBootSealingProvenance::Built),
        );
        assert_eq!(patch["status"]["firstBootSealing"], "Built");
    }

    // ---------- first-boot sealing provenance (ADR-0088 Decision 2) ------

    fn sealing_spec(kinds: &[banlieue_api::banlieue::ImageSourceKind]) -> VMImageSpec {
        let sources = kinds
            .iter()
            .enumerate()
            .map(|(i, k)| source(&format!("class-{i}"), k.clone()))
            .collect();
        VMImageSpec {
            os_family: banlieue_api::banlieue::OsFamily::Linux,
            os_distribution: "debian".to_string(),
            os_version: "13".to_string(),
            architecture: banlieue_api::banlieue::Architecture::Amd64,
            guest_agent: banlieue_api::banlieue::GuestAgent::default(),
            sources,
            cloud_configs: vec![],
            template: None,
            iso_overlay: None,
            trusted_boot: None,
            first_boot_sealing: Some(banlieue_api::common::FirstBootSealing::default()),
            prelay: None,
            enclave_image: None,
        }
    }

    fn status_with_layer(layer: bool) -> VMImageStatus {
        VMImageStatus {
            build_artifact: Some(banlieue_api::banlieue::BuildArtifactStatus {
                kind: banlieue_api::banlieue::BuildArtifactKind::Iso,
                phase: banlieue_api::banlieue::BuildArtifactPhase::Ready,
                os_artifact_ref: "img-build".to_string(),
                os_artifact_uid: None,
                pvc_ref: None,
                file: None,
                reason: None,
                message: None,
                checksum: None,
                oci_artifact: None,
                served: None,
                first_boot_sealing_layer: layer,
                prelaid_disk_size_gi_b: None,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn no_declaration_means_no_provenance() {
        use banlieue_api::banlieue::ImageSourceKind;
        let mut spec = sealing_spec(&[ImageSourceKind::Url]);
        spec.first_boot_sealing = None;
        assert_eq!(
            first_boot_sealing_provenance(&spec, Some(&status_with_layer(true))),
            None
        );
    }

    #[test]
    fn a_url_build_is_built_once_the_builder_wrote_the_layer() {
        use banlieue_api::banlieue::ImageSourceKind;
        let spec = sealing_spec(&[ImageSourceKind::Url]);
        assert_eq!(
            first_boot_sealing_provenance(&spec, Some(&status_with_layer(true))),
            Some(FirstBootSealingProvenance::Built)
        );
    }

    /// Until the builder says so, nothing is claimed: "Built" must mean the
    /// policy is actually in the artifact, not that a build was asked for.
    #[test]
    fn a_url_build_claims_nothing_before_the_layer_is_written() {
        use banlieue_api::banlieue::ImageSourceKind;
        let spec = sealing_spec(&[ImageSourceKind::Url]);
        assert_eq!(
            first_boot_sealing_provenance(&spec, Some(&status_with_layer(false))),
            None
        );
        assert_eq!(first_boot_sealing_provenance(&spec, None), None);
    }

    #[test]
    fn an_image_banlieue_did_not_build_is_asserted() {
        use banlieue_api::banlieue::ImageSourceKind;
        for kinds in [
            vec![ImageSourceKind::Template],
            vec![ImageSourceKind::BackingFile],
            vec![ImageSourceKind::Template, ImageSourceKind::BackingFile],
        ] {
            assert_eq!(
                first_boot_sealing_provenance(&sealing_spec(&kinds), None),
                Some(FirstBootSealingProvenance::Asserted),
                "{kinds:?}"
            );
        }
    }

    #[test]
    fn the_patch_records_the_generation_it_observed() {
        let patch = build_status_patch("img", &aggregate_ready(&[row("a", true, None)]), 7, None);
        assert_eq!(
            patch["status"]["conditions"][0]["observedGeneration"], 7,
            "a stale condition must be detectable"
        );
        assert_eq!(patch["status"]["conditions"][0]["type"], "Ready");
    }

    fn source(class: &str, kind: banlieue_api::banlieue::ImageSourceKind) -> ImageSource {
        ImageSource {
            provider_class: class.to_string(),
            kind,
            reference: "k".to_string(),
            import_from: None,
            checksum: None,
            microvm: None,
        }
    }

    /// Only a cloud-hypervisor `Url` source puts files in host caches.
    #[test]
    fn only_cloud_hypervisor_url_images_need_host_release() {
        use banlieue_api::banlieue::ImageSourceKind::{BackingFile, Url};
        assert!(needs_host_release(&[
            source("libvirt", Url),
            source("cloud-hypervisor", Url)
        ]));
        assert!(!needs_host_release(&[source(
            "cloud-hypervisor",
            BackingFile
        )]));
        assert!(!needs_host_release(&[source("libvirt", Url)]));
    }

    /// The finalizer waits for every existing cloud-hypervisor host that
    /// reported a row to say `Released`. A host whose Provider is gone, or
    /// another backend's row, is not waited on.
    #[test]
    fn deletion_waits_only_for_existing_hosts_that_have_not_released() {
        let hosts = std::collections::BTreeSet::from([
            ("banlieue-system".to_string(), "ch-a".to_string()),
            ("banlieue-system".to_string(), "ch-b".to_string()),
        ]);
        let rows = [
            row("ch-a", false, Some(HOST_RELEASED)),
            row("ch-b", true, Some("Reconciled")),
            row("ch-gone", true, Some("Reconciled")),
            row("vc-1", true, None),
        ];
        assert_eq!(
            hosts_pending_release(&rows, &hosts),
            vec!["banlieue-system/ch-b"]
        );
        let released = [
            row("ch-a", false, Some(HOST_RELEASED)),
            row("ch-b", false, Some(HOST_RELEASED)),
        ];
        assert!(hosts_pending_release(&released, &hosts).is_empty());
    }
}
