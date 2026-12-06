// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `image.rs`: the held row, the base image conditions, and a
//! `Template` row read through the strict fake.

#[cfg(test)]
mod tests {
    use banlieue_api::banlieue::{
        Architecture, ImagePerProviderStatus, ImageSource, ImageSourceKind, LambdaMicrovmImage,
        LambdaMicrovmImages, vmimage_condition_types,
    };
    use banlieue_aws::FakeLambdaMicrovms;
    use banlieue_aws::fake_lambda_microvms::{FAKE_BASE_VERSION, FIRST_IMAGE_VERSION};
    use banlieue_aws::lambda_microvms::{
        Architecture as AwsArchitecture, ManagedImageVersionStatus,
    };
    use banlieue_provider_sdk::status::image_row;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::{Condition, Time};

    use super::super::*;
    use crate::reconciler::image_plan::{BaseCheck, managed_base_image_arn, reasons};
    use crate::test_support;

    const IMAGE_NAME: &str = "lmvm-agent-2048";

    fn template(reference: &str) -> ImageSource {
        ImageSource {
            provider_class: "lambda-microvms".into(),
            kind: ImageSourceKind::Template,
            reference: reference.into(),
            import_from: None,
            checksum: None,
            microvm: None,
        }
    }

    fn recorded_row() -> ImagePerProviderStatus {
        let provider = test_support::provider(test_support::capabilities());
        ImagePerProviderStatus {
            lambda_microvms: Some(LambdaMicrovmImages {
                images: vec![LambdaMicrovmImage {
                    size: test_support::SIZE_SMALL,
                    image_arn: format!(
                        "arn:aws:lambda:ca-central-1:111122223333:microvm-image:{IMAGE_NAME}"
                    ),
                    version: "1.0".into(),
                    source_digest: Some("sha256:00".into()),
                    base_version: Some("4.2".into()),
                }],
            }),
            superseded_refs: vec!["x:0.9".into()],
            ..image_row(&provider, true, reasons::RECONCILED, None)
        }
    }

    #[test]
    fn find_lambda_source_picks_the_lambda_microvms_class() {
        let mut other = template("x");
        other.provider_class = "ec2".into();
        let ours = template("y");
        assert_eq!(
            find_lambda_source(&[other.clone(), ours.clone()]),
            Some(&ours)
        );
        assert_eq!(find_lambda_source(&[other]), None);
    }

    #[test]
    fn a_held_row_keeps_what_was_recorded() {
        let provider = test_support::provider(test_support::capabilities());
        let old = recorded_row();
        let kept = held_row(&provider, Some(&old), true, reasons::LOOKUP_FAILED, "slow");
        assert!(kept.ready);
        assert_eq!(kept.reason.as_deref(), Some(reasons::LOOKUP_FAILED));
        assert_eq!(kept.lambda_microvms, old.lambda_microvms);
        assert_eq!(kept.superseded_refs, old.superseded_refs);
        let refused = held_row(
            &provider,
            Some(&old),
            false,
            reasons::ARCHITECTURE_MISMATCH,
            "no",
        );
        assert!(!refused.ready);
        assert_eq!(refused.lambda_microvms, old.lambda_microvms);
        let fresh = held_row(&provider, None, true, reasons::PUBLISH_NOT_ENABLED, "off");
        assert!(!fresh.ready);
        assert_eq!(fresh.lambda_microvms, None);
    }

    fn condition(type_: &str) -> Condition {
        Condition {
            type_: type_.into(),
            status: "True".into(),
            reason: "r".into(),
            message: "m".into(),
            observed_generation: Some(1),
            last_transition_time: Time(
                k8s_openapi::jiff::Timestamp::from_second(1_000).expect("ts"),
            ),
        }
    }

    #[test]
    fn base_conditions_set_clear_and_keep() {
        let deprecated = vec![(
            "ns/p".to_string(),
            BaseCheck::Deprecated {
                message: "old".into(),
            },
        )];
        let set = base_conditions(&[condition("Ready")], &deprecated, 2);
        assert_eq!(set.len(), 1, "never the controller's Ready: {set:?}");
        assert_eq!(set[0].type_, vmimage_condition_types::BASE_IMAGE_DEPRECATED);
        assert_eq!(set[0].status, "True");
        assert!(set[0].message.contains("ns/p: old"));

        // Still deprecated: the transition time is kept.
        let existing = vec![condition(vmimage_condition_types::BASE_IMAGE_DEPRECATED)];
        let again = base_conditions(&existing, &deprecated, 2);
        assert_eq!(
            again[0].last_transition_time,
            existing[0].last_transition_time
        );

        // Available everywhere: cleared.
        let fine = vec![("ns/p".to_string(), BaseCheck::Available)];
        assert!(base_conditions(&existing, &fine, 2).is_empty());

        // Not read this pass: kept.
        let unknown = vec![("ns/p".to_string(), BaseCheck::Unknown)];
        assert_eq!(base_conditions(&existing, &unknown, 2).len(), 1);

        let gone = vec![(
            "ns/p".to_string(),
            BaseCheck::Unavailable {
                message: "recalled".into(),
            },
        )];
        let unavailable = base_conditions(&[], &gone, 2);
        assert_eq!(
            unavailable[0].type_,
            vmimage_condition_types::BASE_IMAGE_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn a_template_image_is_recorded_under_its_size() {
        let fake = FakeLambdaMicrovms::ca_central_1();
        let arn = fake.add_image(IMAGE_NAME, test_support::SIZE_SMALL, AwsArchitecture::Arm64);
        let provider = test_support::provider(test_support::capabilities());
        let connection = test_support::lmvm();
        let out = template_row(&fake, &provider, &connection, &template(&arn), None).await;
        assert!(out.row.ready, "{:?}", out.row);
        assert_eq!(out.row.resolved_ref.as_deref(), Some(arn.as_str()));
        let entry = out
            .row
            .lambda_microvms
            .as_ref()
            .and_then(|i| i.image_for(test_support::SIZE_SMALL))
            .expect("an entry for the mapped size");
        assert_eq!(entry.version, FIRST_IMAGE_VERSION);
        assert_eq!(entry.source_digest, None);
        assert_eq!(out.base, BaseCheck::Available);
    }

    #[tokio::test]
    async fn a_template_on_a_deprecated_base_stays_ready_and_on_a_recalled_one_does_not() {
        let fake = FakeLambdaMicrovms::ca_central_1();
        let arn = fake.add_image(IMAGE_NAME, test_support::SIZE_SMALL, AwsArchitecture::Arm64);
        let provider = test_support::provider(test_support::capabilities());
        let connection = test_support::lmvm();
        let both = [AwsArchitecture::Arm64, AwsArchitecture::X86_64];
        fake.add_managed_version(
            FAKE_BASE_VERSION,
            ManagedImageVersionStatus::Deprecated,
            &both,
        );
        let out = template_row(&fake, &provider, &connection, &template(&arn), None).await;
        assert!(out.row.ready);
        assert!(matches!(out.base, BaseCheck::Deprecated { .. }));

        fake.add_managed_version(
            FAKE_BASE_VERSION,
            ManagedImageVersionStatus::Recalled,
            &both,
        );
        let out = template_row(&fake, &provider, &connection, &template(&arn), None).await;
        assert!(!out.row.ready);
        assert_eq!(
            out.row.reason.as_deref(),
            Some(reasons::BASE_IMAGE_UNAVAILABLE)
        );
    }

    #[tokio::test]
    async fn a_template_the_service_does_not_know_or_of_another_size_is_refused() {
        let fake = FakeLambdaMicrovms::ca_central_1();
        let provider = test_support::provider(test_support::capabilities());
        let connection = test_support::lmvm();
        let missing =
            format!("arn:aws:lambda:ca-central-1:111122223333:microvm-image:{IMAGE_NAME}");
        let out = template_row(&fake, &provider, &connection, &template(&missing), None).await;
        assert_eq!(out.row.reason.as_deref(), Some(reasons::IMAGE_NOT_FOUND));
        assert!(!out.row.ready);

        let big = fake.add_image("lmvm-agent-8192", 8192, AwsArchitecture::Arm64);
        let out = template_row(&fake, &provider, &connection, &template(&big), None).await;
        assert_eq!(out.row.reason.as_deref(), Some(reasons::SIZE_NOT_MAPPED));

        let intel = fake.add_image(
            "lmvm-agent-x86",
            test_support::SIZE_SMALL,
            AwsArchitecture::X86_64,
        );
        let out = template_row(&fake, &provider, &connection, &template(&intel), None).await;
        assert_eq!(
            out.row.reason.as_deref(),
            Some(reasons::ARCHITECTURE_MISMATCH)
        );

        let out = template_row(&fake, &provider, &connection, &template("not-an-arn"), None).await;
        assert_eq!(out.row.reason.as_deref(), Some(reasons::INVALID_SOURCE));

        let unmapped = test_support::provider(Default::default());
        let out = template_row(&fake, &unmapped, &connection, &template(&big), None).await;
        assert_eq!(out.row.reason.as_deref(), Some(reasons::NO_SIZES_MAPPED));
    }

    #[tokio::test]
    async fn a_throttled_template_read_keeps_the_ready_row() {
        let fake = FakeLambdaMicrovms::ca_central_1();
        let arn = fake.add_image(IMAGE_NAME, test_support::SIZE_SMALL, AwsArchitecture::Arm64);
        let provider = test_support::provider(test_support::capabilities());
        let connection = test_support::lmvm();
        let old = recorded_row();
        fake.throttle_next(u32::MAX, None);
        let out = template_row(&fake, &provider, &connection, &template(&arn), Some(&old)).await;
        assert!(out.transient);
        assert!(out.row.ready);
        assert_eq!(out.row.lambda_microvms, old.lambda_microvms);
    }

    #[tokio::test]
    async fn read_base_reports_a_gone_base_image_as_unavailable() {
        let fake = FakeLambdaMicrovms::ca_central_1();
        let present = managed_base_image_arn(test_support::REGION, "al2023-1");
        assert_eq!(
            read_base(&fake, &present, FAKE_BASE_VERSION, &Architecture::Arm64).await,
            BaseCheck::Available
        );
        let gone = managed_base_image_arn(test_support::REGION, "al2023-9");
        assert!(matches!(
            read_base(&fake, &gone, FAKE_BASE_VERSION, &Architecture::Arm64).await,
            BaseCheck::Unavailable { .. }
        ));
    }
}
