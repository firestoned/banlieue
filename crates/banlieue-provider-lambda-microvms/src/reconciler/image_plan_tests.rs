// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `image_plan.rs`: sizes, staleness, the publish, prune and
//! delete decisions, the base image check and a `Template`'s entry.

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use banlieue_api::banlieue::{
        Architecture, ImageSource, ImageSourceKind, LambdaMicrovmImage, LambdaMicrovmImages,
        MicrovmBuildSpec, MicrovmHooks,
    };
    use banlieue_aws::lambda_microvms::{
        Architecture as AwsArchitecture, ManagedImageVersionStatus, ManagedMicrovmImageVersion,
        MicrovmImageVersion, MicrovmImageVersionState, MicrovmImageVersionStatus,
    };

    use super::super::*;
    use crate::reconciler::publish_job::{ContextSource, JobOutput, JobState};
    use crate::test_support;

    const DIGEST: &str = "sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
    const NEW_DIGEST: &str =
        "sha256:00000000000000000000000000000000000000000000000000000000000000aa";
    const ARN_2G: &str = "arn:aws:lambda:ca-central-1:111122223333:microvm-image:lmvm-agent-2048";
    const ARN_4G: &str = "arn:aws:lambda:ca-central-1:111122223333:microvm-image:lmvm-agent-4096";
    const BASE: &str = "4.2";

    fn entry(size: u32, arn: &str, version: &str, digest: Option<&str>) -> LambdaMicrovmImage {
        LambdaMicrovmImage {
            size,
            image_arn: arn.into(),
            version: version.into(),
            source_digest: digest.map(str::to_string),
            base_version: Some(BASE.into()),
        }
    }

    fn images(entries: Vec<LambdaMicrovmImage>) -> LambdaMicrovmImages {
        LambdaMicrovmImages { images: entries }
    }

    #[test]
    fn mapped_sizes_are_the_distinct_microvm_sizes_ascending() {
        let mut caps = test_support::capabilities();
        caps.instance_sizes.push(test_support::size("big", 4096));
        caps.instance_sizes
            .push(test_support::size("also-small", 2048));
        caps.instance_sizes.push(test_support::size("odd", 3000));
        let provider = test_support::provider(caps);
        assert_eq!(mapped_sizes(&provider), [2048, 4096]);
        let none = test_support::provider(Default::default());
        assert!(mapped_sizes(&none).is_empty());
    }

    #[test]
    fn the_managed_base_image_arn_is_in_the_aws_account_and_the_region() {
        assert_eq!(
            managed_base_image_arn("ca-central-1", "al2023-1"),
            "arn:aws:lambda:ca-central-1:aws:microvm-image:al2023-1"
        );
        assert_eq!(image_name_of_arn(ARN_2G), Some("lmvm-agent-2048"));
        assert_eq!(image_name_of_arn("arn:aws:iam::1:role/x"), None);
    }

    fn build_source(reference: &str, checksum: Option<&str>) -> ImageSource {
        ImageSource {
            provider_class: "lambda-microvms".into(),
            kind: ImageSourceKind::BuildContext,
            reference: reference.into(),
            import_from: None,
            checksum: checksum.map(str::to_string),
            microvm: Some(MicrovmBuildSpec {
                base_image: "al2023-1".into(),
                base_image_version: BASE.into(),
                port: 8080,
                hooks: MicrovmHooks::default(),
                ready_timeout_seconds: None,
            }),
        }
    }

    #[test]
    fn context_of_reads_a_url_with_its_checksum_and_an_oci_ref_by_digest() {
        let url = "https://bar.foo.io/agent.zip";
        assert_eq!(
            context_of(&build_source(url, Some(DIGEST))),
            Ok((ContextSource::Url(url.into()), DIGEST.into()))
        );
        let oci = format!("registry.internal:5000/agent@{DIGEST}");
        assert_eq!(
            context_of(&build_source(&oci, None)),
            Ok((ContextSource::Oci(oci.clone()), DIGEST.into()))
        );
        assert!(context_of(&build_source(url, None)).is_err());
        assert!(context_of(&build_source("registry.internal:5000/agent:latest", None)).is_err());
    }

    fn managed(version: &str, status: ManagedImageVersionStatus) -> ManagedMicrovmImageVersion {
        ManagedMicrovmImageVersion {
            image_arn: managed_base_image_arn("ca-central-1", "al2023-1"),
            image_version: version.into(),
            status: Some(status),
            architectures: vec![AwsArchitecture::Arm64],
            created_at: None,
            updated_at: None,
        }
    }

    #[test]
    fn base_check_reads_available_deprecated_recalled_and_gone() {
        let arm = AwsArchitecture::Arm64;
        let listed = vec![
            managed("4.1", ManagedImageVersionStatus::Recalled),
            managed(BASE, ManagedImageVersionStatus::Available),
            managed("4.0", ManagedImageVersionStatus::Deprecated),
        ];
        assert_eq!(base_check(&listed, BASE, &arm), BaseCheck::Available);
        assert!(matches!(
            base_check(&listed, "4.0", &arm),
            BaseCheck::Deprecated { .. }
        ));
        assert!(matches!(
            base_check(&listed, "4.1", &arm),
            BaseCheck::Unavailable { .. }
        ));
        assert!(matches!(
            base_check(&listed, "9.9", &arm),
            BaseCheck::Unavailable { .. }
        ));
        assert!(matches!(
            base_check(&listed, BASE, &AwsArchitecture::X86_64),
            BaseCheck::Unavailable { .. }
        ));
    }

    #[test]
    fn base_check_matches_a_resolved_minor_against_the_listed_major() {
        // The service lists managed versions by major ("4") and records the
        // resolved one ("4.2") on a built image.
        let arm = AwsArchitecture::Arm64;
        let listed = vec![
            managed("3", ManagedImageVersionStatus::Deprecated),
            managed("4", ManagedImageVersionStatus::Available),
        ];
        assert_eq!(base_check(&listed, "4.2", &arm), BaseCheck::Available);
        assert_eq!(base_check(&listed, "4", &arm), BaseCheck::Available);
        assert!(matches!(
            base_check(&listed, "3.7", &arm),
            BaseCheck::Deprecated { .. }
        ));
        assert!(matches!(
            base_check(&listed, "41.0", &arm),
            BaseCheck::Unavailable { .. }
        ));
        assert!(matches!(
            base_check(&listed, "5.0", &arm),
            BaseCheck::Unavailable { .. }
        ));
    }

    #[test]
    fn a_size_is_stale_without_an_entry_or_with_another_digest_or_base() {
        let recorded = images(vec![entry(2048, ARN_2G, "1.0", Some(DIGEST))]);
        assert!(stale_sizes(Some(&recorded), &[2048], DIGEST, BASE).is_empty());
        assert_eq!(
            stale_sizes(Some(&recorded), &[2048, 4096], DIGEST, BASE),
            [4096]
        );
        assert_eq!(
            stale_sizes(Some(&recorded), &[2048], NEW_DIGEST, BASE),
            [2048]
        );
        assert_eq!(stale_sizes(Some(&recorded), &[2048], DIGEST, "4.3"), [2048]);
        assert_eq!(stale_sizes(None, &[2048], DIGEST, BASE), [2048]);
        assert!(covers(Some(&recorded), &[2048]));
        assert!(!covers(Some(&recorded), &[2048, 4096]));
        assert!(!covers(Some(&recorded), &[]));
    }

    #[test]
    fn a_size_built_from_a_major_pin_is_not_stale() {
        // Measured 2026-12-09 on core: a source pinned to base "4" records
        // the resolved "4.2". Compared exactly, the row never settled, so
        // the superseded version was never pruned.
        let recorded = images(vec![entry(2048, ARN_2G, "2.0", Some(DIGEST))]);
        assert!(stale_sizes(Some(&recorded), &[2048], DIGEST, "4").is_empty());
        assert_eq!(stale_sizes(Some(&recorded), &[2048], DIGEST, "5"), [2048]);
        assert_eq!(stale_sizes(Some(&recorded), &[2048], DIGEST, "4.1"), [2048]);
    }

    #[test]
    fn merging_a_new_version_supersedes_the_old_one() {
        let recorded = images(vec![
            entry(2048, ARN_2G, "1.0", Some(DIGEST)),
            entry(4096, ARN_4G, "1.0", Some(DIGEST)),
        ]);
        let published = images(vec![entry(2048, ARN_2G, "2.0", Some(NEW_DIGEST))]);
        let (merged, superseded) = merge_published(Some(&recorded), &[], &published);
        assert_eq!(
            merged.image_for(2048).map(|e| e.version.as_str()),
            Some("2.0")
        );
        assert_eq!(
            merged.image_for(4096).map(|e| e.version.as_str()),
            Some("1.0")
        );
        assert_eq!(superseded, [format!("{ARN_2G}:1.0")]);
        // The same version again supersedes nothing.
        let (_, again) = merge_published(Some(&merged), &superseded, &published);
        assert_eq!(again, superseded);
    }

    #[test]
    fn superseded_refs_round_trip() {
        let r = superseded_ref(ARN_2G, "1.0");
        assert_eq!(parse_superseded_ref(&r), Some((ARN_2G, "1.0")));
        assert_eq!(parse_superseded_ref("nonsense"), None);
        assert_eq!(parse_superseded_ref(&format!("{ARN_2G}:")), None);
    }

    #[test]
    fn decide_publish_follows_the_table() {
        let stale = [2048];
        let none = decide_publish(&[], &JobState::Absent, None);
        assert_eq!(
            (none.action, none.reason.as_str()),
            (JobAction::None, reasons::RECONCILED)
        );
        let create = decide_publish(&stale, &JobState::Absent, None);
        assert_eq!(create.action, JobAction::Create);
        assert_eq!(create.reason, reasons::PUBLISHING);
        let running = decide_publish(&stale, &JobState::Running, None);
        assert_eq!(running.action, JobAction::None);
        assert_eq!(running.reason, reasons::PUBLISHING);
        let built = images(vec![entry(2048, ARN_2G, "1.0", Some(DIGEST))]);
        let done = decide_publish(
            &stale,
            &JobState::Succeeded,
            Some(&JobOutput::Published(built.clone())),
        );
        assert_eq!(done.published, Some(built));
        assert_eq!(done.action, JobAction::None);
        let silent = decide_publish(&stale, &JobState::Succeeded, None);
        assert_eq!(silent.action, JobAction::Delete);
        let retry = decide_publish(&stale, &JobState::Failed { retry_due: true }, None);
        assert_eq!(retry.action, JobAction::Delete);
        assert!(!retry.failed);
    }

    #[test]
    fn a_failed_publish_reports_its_error_code() {
        let output = JobOutput::Error {
            code: "BuildFailed".into(),
            message: "the /ready hook never answered".into(),
        };
        let failed = decide_publish(
            &[2048],
            &JobState::Failed { retry_due: false },
            Some(&output),
        );
        assert!(failed.failed);
        assert_eq!(failed.reason, "BuildFailed");
        assert!(
            failed
                .message
                .as_deref()
                .is_some_and(|m| m.contains("/ready"))
        );
        let unknown = JobOutput::Error {
            code: "Mystery".into(),
            message: String::new(),
        };
        let failed = decide_publish(
            &[2048],
            &JobState::Failed { retry_due: false },
            Some(&unknown),
        );
        assert_eq!(failed.reason, reasons::PUBLISH_FAILED);
        assert_eq!(reason_for_code("AccessDenied"), "AccessDenied");
    }

    #[test]
    fn prune_keeps_the_recorded_and_running_versions() {
        let recorded = images(vec![entry(2048, ARN_2G, "3.0", Some(DIGEST))]);
        let superseded = vec![format!("{ARN_2G}:1.0"), format!("{ARN_2G}:2.0")];
        let running = BTreeMap::from([(ARN_2G.to_string(), BTreeSet::from(["2.0".to_string()]))]);
        let plans = prune_plans(Some(&recorded), &superseded, &running);
        assert_eq!(
            plans,
            [PrunePlan {
                image_arn: ARN_2G.into(),
                keep: vec!["2.0".into(), "3.0".into()],
                remove: vec!["1.0".into()],
            }]
        );
        assert_eq!(
            without_pruned(&superseded, &plans[0]),
            [format!("{ARN_2G}:2.0")]
        );
    }

    #[test]
    fn nothing_is_pruned_while_every_superseded_version_runs() {
        let recorded = images(vec![entry(2048, ARN_2G, "2.0", Some(DIGEST))]);
        let superseded = vec![format!("{ARN_2G}:1.0")];
        let running = BTreeMap::from([(ARN_2G.to_string(), BTreeSet::from(["1.0".to_string()]))]);
        assert!(prune_plans(Some(&recorded), &superseded, &running).is_empty());
        // An image no longer recorded is left to the VMImage's deletion.
        assert!(prune_plans(None, &superseded, &BTreeMap::new()).is_empty());
    }

    #[test]
    fn deletion_covers_built_and_superseded_images_never_a_template() {
        let recorded = images(vec![
            entry(2048, ARN_2G, "2.0", Some(DIGEST)),
            entry(4096, ARN_4G, "1.0", None),
        ]);
        let superseded = vec![format!("{ARN_2G}:1.0")];
        assert_eq!(deletable_images(Some(&recorded), &superseded), [ARN_2G]);
        assert!(deletable_images(None, &[]).is_empty());
    }

    #[test]
    fn decide_cleanup_waits_retries_and_finishes() {
        assert_eq!(decide_cleanup(&JobState::Absent).action, JobAction::Create);
        assert!(!decide_cleanup(&JobState::Running).done);
        assert!(decide_cleanup(&JobState::Succeeded).done);
        assert_eq!(
            decide_cleanup(&JobState::Failed { retry_due: true }).action,
            JobAction::Delete
        );
        assert_eq!(
            decide_cleanup(&JobState::Failed { retry_due: false }).action,
            JobAction::None
        );
    }

    fn version(state: MicrovmImageVersionState, size: Option<u32>) -> MicrovmImageVersion {
        MicrovmImageVersion {
            image_arn: ARN_2G.into(),
            image_version: "1.0".into(),
            state,
            status: Some(MicrovmImageVersionStatus::Active),
            state_reason: None,
            base_image_arn: managed_base_image_arn("ca-central-1", "al2023-1"),
            base_image_version: Some(BASE.into()),
            build_role_arn: "arn:aws:iam::111122223333:role/banlieue-build".into(),
            minimum_memory_mib: size,
            architectures: vec![AwsArchitecture::Arm64],
            created_at: None,
            updated_at: None,
            tags: BTreeMap::new(),
        }
    }

    #[test]
    fn a_template_is_recorded_under_its_own_size() {
        let arm = AwsArchitecture::Arm64;
        let ok = template_entry(
            ARN_2G,
            &version(MicrovmImageVersionState::Successful, Some(2048)),
            &arm,
            &[2048],
        )
        .expect("an entry");
        assert_eq!(
            (ok.size, ok.version.as_str(), ok.source_digest),
            (2048, "1.0", None)
        );

        let refused = |v: MicrovmImageVersion, arch: &AwsArchitecture| {
            template_entry(ARN_2G, &v, arch, &[2048])
                .expect_err("refused")
                .0
        };
        assert_eq!(
            refused(version(MicrovmImageVersionState::Failed, Some(2048)), &arm),
            reasons::IMAGE_NOT_RUNNABLE
        );
        assert_eq!(
            refused(
                version(MicrovmImageVersionState::Successful, Some(2048)),
                &AwsArchitecture::X86_64
            ),
            reasons::ARCHITECTURE_MISMATCH
        );
        assert_eq!(
            refused(version(MicrovmImageVersionState::Successful, None), &arm),
            reasons::IMAGE_SIZE_UNKNOWN
        );
        assert_eq!(
            refused(
                version(MicrovmImageVersionState::Successful, Some(4096)),
                &arm
            ),
            reasons::SIZE_NOT_MAPPED
        );
    }

    #[test]
    fn architectures_map_to_the_service_names() {
        assert_eq!(
            aws_architecture(&Architecture::Arm64),
            AwsArchitecture::Arm64
        );
        assert_eq!(
            aws_architecture(&Architecture::Amd64),
            AwsArchitecture::X86_64
        );
    }
}
