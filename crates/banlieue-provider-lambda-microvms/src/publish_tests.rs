// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `publish.rs`, against `FakeLambdaMicrovms` and `FakeS3`,
//! which refuse what the services refuse.

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use banlieue_aws::fake_lambda_microvms::{FAKE_BASE_VERSION, FIRST_IMAGE_VERSION};
    use banlieue_aws::fake_s3::FakeS3;
    use banlieue_aws::lambda_microvms::{
        Architecture, CreateMicrovmImageRequest, ManagedImageVersionStatus, MicrovmImageConfig,
        MicrovmImageVersionState, is_image_name,
    };
    use banlieue_aws::s3::S3Api;
    use banlieue_aws::tags::{TAG_OWNER_UID, TAG_PROVIDER, TAG_SOURCE_SHA256};
    use banlieue_aws::{FakeLambdaMicrovms, LambdaMicrovmsApi};

    use super::super::*;

    const REGION: &str = "ca-central-1";
    const PROVIDER_NS: &str = "banlieue-system";
    const PROVIDER: &str = "lmvm-cc";
    const OWNER_TAG: &str = "banlieue-system.lmvm-cc";
    const UID: &str = "0f3c5a2e-1111-4222-8333-444455556666";
    const BUCKET: &str = "banlieue-staging-example";
    const URL: &str = "https://bar.foo.io/context.zip";
    const SMALL: u32 = 512;
    const LARGE: u32 = 2048;
    const CONTEXT: &[u8] = b"PK fake zip: Dockerfile";
    const OTHER_CONTEXT: &[u8] = b"PK fake zip: Dockerfile v2";

    /// A fetcher serving fixed bytes, counting fetches.
    struct StaticFetcher {
        bytes: Mutex<Vec<u8>>,
        fetches: AtomicUsize,
    }

    impl StaticFetcher {
        fn new(bytes: &[u8]) -> Self {
            Self {
                bytes: Mutex::new(bytes.to_vec()),
                fetches: AtomicUsize::new(0),
            }
        }

        fn fetches(&self) -> usize {
            self.fetches.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl ContextFetcher for StaticFetcher {
        async fn fetch(&self, _source: &ContextSource) -> Result<Vec<u8>, PublishError> {
            self.fetches.fetch_add(1, Ordering::SeqCst);
            Ok(self.bytes.lock().unwrap().clone())
        }
    }

    fn plan(context: &[u8], sizes: &[u32]) -> PublishPlan {
        PublishPlan {
            region: REGION.into(),
            provider_namespace: PROVIDER_NS.into(),
            provider: PROVIDER.into(),
            vmimage_name: "sandbox".into(),
            vmimage_uid: UID.into(),
            source: ContextSource::Https(URL.into()),
            checksum_hex: sha256_hex(context),
            staging_bucket: BUCKET.into(),
            build_role_arn: "arn:aws:iam::111122223333:role/banlieue-build".into(),
            kms_key_arn: None,
            architecture: Architecture::Arm64,
            base_image: "al2023-1".into(),
            base_image_version: FAKE_BASE_VERSION.into(),
            port: 8080,
            hooks: RuntimeHooks {
                run: true,
                ..RuntimeHooks::default()
            },
            ready_timeout_seconds: Some(120),
            sizes: sizes.to_vec(),
            extra_tags: BTreeMap::new(),
        }
    }

    fn timings() -> Timings {
        Timings {
            poll_interval: Duration::from_secs(1),
            build_deadline: Duration::from_secs(60),
        }
    }

    fn fakes() -> (FakeLambdaMicrovms, FakeS3) {
        let s3 = FakeS3::new();
        (FakeLambdaMicrovms::ca_central_1(), s3)
    }

    #[derive(Clone, Copy)]
    enum Builds {
        Complete,
        Fail,
        Never,
    }

    /// Finishes every build in flight as `builds` says, every half second,
    /// forever: run beside the publish under `tokio::select!`.
    async fn builder(fake: &FakeLambdaMicrovms, builds: Builds) {
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let images = fake.list_microvm_images(None).await.unwrap();
            for image in images {
                for v in fake
                    .list_microvm_image_versions(&image.image_arn)
                    .await
                    .unwrap()
                {
                    if v.state != MicrovmImageVersionState::Pending {
                        continue;
                    }
                    match builds {
                        Builds::Complete => fake.complete_build(&image.image_arn, &v.image_version),
                        Builds::Fail => fake.fail_build(
                            &image.image_arn,
                            &v.image_version,
                            "CONTAINER_BUILD_FAILED",
                        ),
                        Builds::Never => {}
                    }
                }
            }
        }
    }

    async fn run_publish(
        fake: &FakeLambdaMicrovms,
        s3: &FakeS3,
        fetcher: &StaticFetcher,
        plan: &PublishPlan,
        builds: Builds,
    ) -> Result<LambdaMicrovmImages, PublishError> {
        tokio::select! {
            result = publish(fake, s3, fetcher, plan, timings()) => result,
            () = builder(fake, builds) => unreachable!("the builder never ends"),
        }
    }

    // ----- names --------------------------------------------------------------

    #[test]
    fn image_names_are_deterministic_valid_and_carry_the_size() {
        let a = image_name(PROVIDER_NS, PROVIDER, "sandbox", SMALL);
        assert_eq!(a, image_name(PROVIDER_NS, PROVIDER, "sandbox", SMALL));
        assert!(is_image_name(&a), "{a}");
        assert!(a.starts_with("banlieue-sandbox-512-"), "{a}");
        assert_ne!(a, image_name(PROVIDER_NS, PROVIDER, "sandbox-b", SMALL));
        assert_ne!(a, image_name(PROVIDER_NS, "other", "sandbox", SMALL));
        assert_ne!(a, image_name(PROVIDER_NS, PROVIDER, "sandbox", LARGE));
    }

    #[test]
    fn a_long_or_dotted_name_is_cut_to_the_service_limit() {
        let long = "a.b".repeat(40);
        let name = image_name(PROVIDER_NS, PROVIDER, &long, 10_240);
        assert!(is_image_name(&name), "{name}");
        assert!(name.len() <= 64);
        assert!(name.contains("-10240-"));
        let dots = image_name(PROVIDER_NS, PROVIDER, "...", SMALL);
        assert!(is_image_name(&dots), "{dots}");
    }

    #[test]
    fn the_staging_key_is_under_the_provider_and_the_digest() {
        let hex = sha256_hex(CONTEXT);
        assert_eq!(
            staging_key(PROVIDER, &hex),
            format!("{PROVIDER}/sha256-{hex}.zip")
        );
    }

    #[test]
    fn the_managed_base_image_arn_is_in_the_regions_partition() {
        let arn = managed_base_image_arn(REGION, "al2023-1");
        assert_eq!(
            arn,
            "arn:aws:lambda:ca-central-1:aws:microvm-image:al2023-1"
        );
        banlieue_aws::lambda_microvms::check_image_arn(&arn).unwrap();
    }

    #[test]
    fn checksums_are_normalized_or_refused() {
        let hex = sha256_hex(CONTEXT);
        assert_eq!(normalize_checksum(&format!("sha256:{hex}")).unwrap(), hex);
        assert_eq!(normalize_checksum(&hex.to_uppercase()).unwrap(), hex);
        assert_eq!(
            normalize_checksum("sha256:abc").unwrap_err().code(),
            ErrorCode::InvalidArgument
        );
    }

    #[test]
    fn plans_refuse_no_size_a_repeated_size_and_an_oci_source() {
        let mut p = plan(CONTEXT, &[]);
        assert_eq!(p.validate().unwrap_err().code(), ErrorCode::InvalidArgument);
        p.sizes = vec![SMALL, SMALL];
        assert_eq!(p.validate().unwrap_err().code(), ErrorCode::InvalidArgument);
        p.sizes = vec![0];
        assert_eq!(p.validate().unwrap_err().code(), ErrorCode::InvalidArgument);
        p.sizes = vec![SMALL];
        p.source = ContextSource::Oci(format!("ghcr.io/bar/ctx@sha256:{}", sha256_hex(CONTEXT)));
        let err = p.validate().unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidArgument);
        assert!(err.to_string().contains("--source-url"), "{err}");
    }

    #[test]
    fn tags_carry_ownership_digest_and_size_and_refuse_a_banlieue_extra() {
        let mut p = plan(CONTEXT, &[SMALL]);
        p.extra_tags.insert("cost-centre".into(), "1234".into());
        let tags = p.tags(SMALL).unwrap();
        assert_eq!(tags[TAG_PROVIDER], OWNER_TAG);
        assert_eq!(tags[TAG_OWNER_UID], UID);
        assert_eq!(tags[TAG_SOURCE_SHA256], sha256_hex(CONTEXT));
        assert_eq!(tags[TAG_SIZE], "512");
        assert_eq!(tags["banlieue-owner-kind"], "VMImage");
        assert!(!tags.contains_key("banlieue-owner-namespace"));
        assert_eq!(tags["cost-centre"], "1234");
        p.extra_tags
            .insert("banlieue-provider".into(), "x.y".into());
        assert_eq!(
            p.tags(SMALL).unwrap_err().code(),
            ErrorCode::InvalidArgument
        );
    }

    #[test]
    fn the_client_token_changes_with_the_inputs_and_the_salt() {
        let p = plan(CONTEXT, &[SMALL]);
        let token = |p: &PublishPlan, size, salt| p.config(size, salt).client_token.unwrap();
        assert_eq!(token(&p, SMALL, ""), token(&p, SMALL, ""));
        assert_ne!(token(&p, SMALL, ""), token(&p, SMALL, "1.0"));
        assert_ne!(token(&p, SMALL, ""), token(&p, LARGE, ""));
        assert_ne!(
            token(&p, SMALL, ""),
            token(&plan(OTHER_CONTEXT, &[SMALL]), SMALL, "")
        );
        let config = p.config(SMALL, "");
        config.validate().unwrap();
        assert_eq!(
            config.code_artifact_uri,
            format!("s3://{BUCKET}/{}", p.staging_key())
        );
        assert_eq!(config.minimum_memory_mib, Some(SMALL));
    }

    // ----- publish ------------------------------------------------------------

    #[tokio::test(start_paused = true)]
    async fn a_first_publish_builds_one_image_per_size() {
        let (fake, s3) = fakes();
        let fetcher = StaticFetcher::new(CONTEXT);
        let p = plan(CONTEXT, &[SMALL, LARGE]);
        let out = run_publish(&fake, &s3, &fetcher, &p, Builds::Complete)
            .await
            .unwrap();
        assert_eq!(out.images.len(), 2);
        let small = out.image_for(SMALL).unwrap();
        assert_eq!(small.version, FIRST_IMAGE_VERSION);
        assert_eq!(
            small.source_digest.as_deref(),
            Some(format!("sha256:{}", sha256_hex(CONTEXT)).as_str())
        );
        assert_eq!(small.base_version.as_deref(), Some(FAKE_BASE_VERSION));
        assert!(small.image_arn.ends_with(&p.image_name(SMALL)));
        assert_ne!(small.image_arn, out.image_for(LARGE).unwrap().image_arn);
        let tags = fake.list_tags(&small.image_arn).await.unwrap();
        assert_eq!(tags[TAG_PROVIDER], OWNER_TAG);
        assert_eq!(tags[TAG_SIZE], "512");
        // Fetched once for both sizes; the staging object is gone once built.
        assert_eq!(fetcher.fetches(), 1);
        assert!(s3.object(&p.staging_key()).is_none());
        assert_eq!(s3.upload_count(), 0);
        // The termination message is exactly the row's shape.
        let line = serde_json::to_string(&out).unwrap();
        assert!(line.contains("\"imageArn\""), "{line}");
        assert!(line.contains("\"baseVersion\":\"4.2\""), "{line}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_context_that_does_not_match_its_digest_is_never_sent() {
        let (fake, s3) = fakes();
        let fetcher = StaticFetcher::new(OTHER_CONTEXT);
        let p = plan(CONTEXT, &[SMALL]);
        let err = run_publish(&fake, &s3, &fetcher, &p, Builds::Complete)
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::ChecksumMismatch);
        assert!(s3.object(&p.staging_key()).is_none());
        assert_eq!(s3.parts_uploaded(), 0);
        assert!(fake.list_microvm_images(None).await.unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn the_same_digest_again_reuses_the_build_without_fetching() {
        let (fake, s3) = fakes();
        let p = plan(CONTEXT, &[SMALL]);
        let first = run_publish(
            &fake,
            &s3,
            &StaticFetcher::new(CONTEXT),
            &p,
            Builds::Complete,
        )
        .await
        .unwrap();
        let fetcher = StaticFetcher::new(CONTEXT);
        let again = run_publish(&fake, &s3, &fetcher, &p, Builds::Never)
            .await
            .unwrap();
        assert_eq!(first, again);
        assert_eq!(fetcher.fetches(), 0);
        let arn = &again.images[0].image_arn;
        assert_eq!(
            fake.list_microvm_image_versions(arn).await.unwrap().len(),
            1
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_digest_is_a_new_version_of_the_same_image() {
        let (fake, s3) = fakes();
        let first = run_publish(
            &fake,
            &s3,
            &StaticFetcher::new(CONTEXT),
            &plan(CONTEXT, &[SMALL]),
            Builds::Complete,
        )
        .await
        .unwrap();
        let p2 = plan(OTHER_CONTEXT, &[SMALL]);
        let second = run_publish(
            &fake,
            &s3,
            &StaticFetcher::new(OTHER_CONTEXT),
            &p2,
            Builds::Complete,
        )
        .await
        .unwrap();
        let (a, b) = (&first.images[0], &second.images[0]);
        assert_eq!(a.image_arn, b.image_arn);
        assert_eq!(b.version, "2.0");
        assert_eq!(
            b.source_digest.as_deref(),
            Some(format!("sha256:{}", sha256_hex(OTHER_CONTEXT)).as_str())
        );
        let tags = fake.list_tags(&b.image_arn).await.unwrap();
        assert_eq!(tags[TAG_SOURCE_SHA256], sha256_hex(OTHER_CONTEXT));
        assert_eq!(tags[TAG_OWNER_UID], UID);
        // The old version is still there until a prune.
        assert_eq!(
            fake.list_microvm_image_versions(&b.image_arn)
                .await
                .unwrap()
                .len(),
            2
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_update_interrupted_before_its_tag_is_adopted_not_repeated() {
        let (fake, s3) = fakes();
        let first = run_publish(
            &fake,
            &s3,
            &StaticFetcher::new(CONTEXT),
            &plan(CONTEXT, &[SMALL]),
            Builds::Complete,
        )
        .await
        .unwrap();
        let arn = first.images[0].image_arn.clone();
        // An earlier Job started the update for the new digest and died
        // before retagging the image.
        let p2 = plan(OTHER_CONTEXT, &[SMALL]);
        let started = fake
            .update_microvm_image(&UpdateMicrovmImageRequest {
                image_arn: arn.clone(),
                config: p2.config(SMALL, ""),
            })
            .await
            .unwrap();
        let fetcher = StaticFetcher::new(OTHER_CONTEXT);
        let out = run_publish(&fake, &s3, &fetcher, &p2, Builds::Complete)
            .await
            .unwrap();
        assert_eq!(Some(out.images[0].version.clone()), started.image_version);
        assert_eq!(
            fake.list_microvm_image_versions(&arn).await.unwrap().len(),
            2
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_build_is_reported_then_rebuilt_by_the_next_run() {
        let (fake, s3) = fakes();
        let p = plan(CONTEXT, &[SMALL]);
        let err = run_publish(&fake, &s3, &StaticFetcher::new(CONTEXT), &p, Builds::Fail)
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::BuildFailed);
        assert!(err.to_string().contains("CONTAINER_BUILD_FAILED"), "{err}");
        // The context is kept for the retry.
        assert!(s3.object(&p.staging_key()).is_some());

        let fetcher = StaticFetcher::new(CONTEXT);
        let out = run_publish(&fake, &s3, &fetcher, &p, Builds::Complete)
            .await
            .unwrap();
        assert_eq!(out.images[0].version, "2.0");
        assert_eq!(fetcher.fetches(), 0, "the staged context is reused");
    }

    #[tokio::test(start_paused = true)]
    async fn a_build_that_never_finishes_times_out() {
        let (fake, s3) = fakes();
        let p = plan(CONTEXT, &[SMALL]);
        let err = run_publish(&fake, &s3, &StaticFetcher::new(CONTEXT), &p, Builds::Never)
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::BuildTimedOut);
    }

    #[tokio::test(start_paused = true)]
    async fn a_build_in_flight_for_this_digest_is_waited_for() {
        let (fake, s3) = fakes();
        let p = plan(CONTEXT, &[SMALL]);
        // An earlier Job created the image and died while it built.
        let created = fake
            .create_microvm_image(&CreateMicrovmImageRequest {
                name: p.image_name(SMALL),
                tags: p.tags(SMALL).unwrap(),
                config: p.config(SMALL, ""),
            })
            .await
            .unwrap();
        let fetcher = StaticFetcher::new(CONTEXT);
        let out = run_publish(&fake, &s3, &fetcher, &p, Builds::Complete)
            .await
            .unwrap();
        assert_eq!(out.images[0].image_arn, created.image_arn);
        assert_eq!(out.images[0].version, FIRST_IMAGE_VERSION);
        assert_eq!(fetcher.fetches(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn an_image_of_that_name_owned_by_someone_else_is_left_alone() {
        let (fake, s3) = fakes();
        let p = plan(CONTEXT, &[SMALL]);
        let mut tags = p.tags(SMALL).unwrap();
        tags.insert(TAG_OWNER_UID.into(), "another-uid".into());
        fake.create_microvm_image(&CreateMicrovmImageRequest {
            name: p.image_name(SMALL),
            tags,
            config: MicrovmImageConfig {
                client_token: None,
                ..p.config(SMALL, "")
            },
        })
        .await
        .unwrap();
        let err = run_publish(
            &fake,
            &s3,
            &StaticFetcher::new(CONTEXT),
            &p,
            Builds::Complete,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), ErrorCode::NotOwned);
        let arn = &fake.list_microvm_images(None).await.unwrap()[0].image_arn;
        assert_eq!(
            fake.list_microvm_image_versions(arn).await.unwrap().len(),
            1
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_unknown_or_recalled_base_version_is_unavailable_before_any_build() {
        let (fake, s3) = fakes();
        let mut p = plan(CONTEXT, &[SMALL]);
        p.base_image_version = "9.9".into();
        let fetcher = StaticFetcher::new(CONTEXT);
        let err = run_publish(&fake, &s3, &fetcher, &p, Builds::Complete)
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::BaseImageUnavailable);

        fake.add_managed_version(
            "4.3",
            ManagedImageVersionStatus::Recalled,
            &[Architecture::Arm64],
        );
        p.base_image_version = "4.3".into();
        let err = run_publish(&fake, &s3, &fetcher, &p, Builds::Complete)
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::BaseImageUnavailable);

        p.base_image = "no-such-base".into();
        let err = run_publish(&fake, &s3, &fetcher, &p, Builds::Complete)
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::BaseImageUnavailable);
        assert_eq!(fetcher.fetches(), 0);
        assert!(fake.list_microvm_images(None).await.unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn the_image_quota_is_reported_as_such() {
        let (fake, s3) = fakes();
        for n in 0..banlieue_aws::fake_lambda_microvms::MAX_IMAGES {
            fake.add_image(&format!("filler-{n}"), SMALL, Architecture::Arm64);
        }
        let err = run_publish(
            &fake,
            &s3,
            &StaticFetcher::new(CONTEXT),
            &plan(CONTEXT, &[SMALL]),
            Builds::Complete,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), ErrorCode::QuotaExceeded);
    }

    #[tokio::test(start_paused = true)]
    async fn a_staged_context_is_not_fetched_again() {
        let (fake, s3) = fakes();
        let p = plan(CONTEXT, &[SMALL]);
        let id = s3.create_multipart_upload(&p.staging_key()).await.unwrap();
        let etag = s3
            .upload_part(&p.staging_key(), &id, 1, CONTEXT.to_vec())
            .await
            .unwrap();
        s3.complete_multipart_upload(&p.staging_key(), &id, &[(1, etag)])
            .await
            .unwrap();
        let fetcher = StaticFetcher::new(CONTEXT);
        run_publish(&fake, &s3, &fetcher, &p, Builds::Complete)
            .await
            .unwrap();
        assert_eq!(fetcher.fetches(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stale_upload_is_aborted_and_a_large_context_goes_in_parts() {
        let (fake, s3) = fakes();
        let big = vec![7u8; STAGING_PART_BYTES + 1];
        let p = plan(&big, &[SMALL]);
        s3.create_multipart_upload(&p.staging_key()).await.unwrap();
        // Build never finishes, so the staged object stays to be inspected.
        let err = run_publish(&fake, &s3, &StaticFetcher::new(&big), &p, Builds::Never)
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::BuildTimedOut);
        assert_eq!(s3.object(&p.staging_key()).unwrap(), big);
        assert_eq!(s3.parts_uploaded(), 2);
        assert_eq!(s3.upload_count(), 0);
    }

    // ----- prune and delete ---------------------------------------------------

    async fn published_twice(fake: &FakeLambdaMicrovms, s3: &FakeS3) -> String {
        run_publish(
            fake,
            s3,
            &StaticFetcher::new(CONTEXT),
            &plan(CONTEXT, &[SMALL]),
            Builds::Complete,
        )
        .await
        .unwrap();
        run_publish(
            fake,
            s3,
            &StaticFetcher::new(OTHER_CONTEXT),
            &plan(OTHER_CONTEXT, &[SMALL]),
            Builds::Complete,
        )
        .await
        .unwrap()
        .images[0]
            .image_arn
            .clone()
    }

    #[tokio::test(start_paused = true)]
    async fn prune_deletes_all_but_the_kept_versions() {
        let (fake, s3) = fakes();
        let arn = published_twice(&fake, &s3).await;
        let gone = prune(&fake, OWNER_TAG, &arn, &["2.0".to_string()])
            .await
            .unwrap();
        assert_eq!(
            gone,
            Deleted {
                versions: 1,
                images: 0
            }
        );
        let left = fake.list_microvm_image_versions(&arn).await.unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].image_version, "2.0");
        // Again: nothing more to do.
        let again = prune(&fake, OWNER_TAG, &arn, &["2.0".to_string()])
            .await
            .unwrap();
        assert_eq!(again, Deleted::default());
        assert_eq!(
            prune(&fake, OWNER_TAG, &arn, &[]).await.unwrap_err().code(),
            ErrorCode::InvalidArgument
        );
    }

    #[tokio::test(start_paused = true)]
    async fn prune_and_delete_refuse_another_providers_image() {
        let (fake, s3) = fakes();
        let arn = published_twice(&fake, &s3).await;
        let other = "banlieue-system.someone-else";
        let err = prune(&fake, other, &arn, &["2.0".to_string()])
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::NotOwned);
        let err = delete(&fake, other, std::slice::from_ref(&arn))
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::NotOwned);
        assert_eq!(
            fake.list_microvm_image_versions(&arn).await.unwrap().len(),
            2
        );
    }

    #[tokio::test(start_paused = true)]
    async fn delete_removes_every_version_then_the_image_and_is_idempotent() {
        let (fake, s3) = fakes();
        let arn = published_twice(&fake, &s3).await;
        let foreign = fake.add_image("not-ours", SMALL, Architecture::Arm64);
        let err = delete(&fake, OWNER_TAG, &[foreign.clone(), arn.clone()])
            .await
            .unwrap_err();
        // Ours is deleted; the foreign one is refused and left alone.
        assert_eq!(err.code(), ErrorCode::NotOwned);
        assert!(fake.get_microvm_image(&arn).await.unwrap().is_none());
        assert!(fake.get_microvm_image(&foreign).await.unwrap().is_some());

        let again = delete(&fake, OWNER_TAG, std::slice::from_ref(&arn))
            .await
            .unwrap();
        assert_eq!(again, Deleted::default());
        assert_eq!(
            delete(&fake, OWNER_TAG, &["microvm-image-name".to_string()])
                .await
                .unwrap_err()
                .code(),
            ErrorCode::InvalidArgument
        );
    }

    #[tokio::test(start_paused = true)]
    async fn delete_counts_what_it_removed() {
        let (fake, s3) = fakes();
        let arn = published_twice(&fake, &s3).await;
        let gone = delete(&fake, OWNER_TAG, &[arn]).await.unwrap();
        assert_eq!(
            gone,
            Deleted {
                versions: 2,
                images: 1
            }
        );
    }

    // ----- error codes --------------------------------------------------------

    #[test]
    fn aws_errors_map_to_the_contracts_codes() {
        use banlieue_aws::{AwsFault, classify};
        let fault = |status, code: &str| classify(AwsFault::new(status, code, "m", "r"));
        let code = |e: &banlieue_aws::Error| PublishError::from_aws(e).code();
        assert_eq!(
            code(&fault(403, "AccessDeniedException")),
            ErrorCode::AccessDenied
        );
        assert_eq!(
            code(&fault(402, "ServiceQuotaExceededException")),
            ErrorCode::QuotaExceeded
        );
        assert_eq!(
            code(&banlieue_aws::Error::Invalid("x".into())),
            ErrorCode::InvalidArgument
        );
        assert_eq!(code(&fault(500, "ServiceException")), ErrorCode::ApiError);
        assert_eq!(
            PublishError::from_s3(&fault(500, "InternalError")).code(),
            ErrorCode::StagingFailed
        );
        assert_eq!(
            PublishError::from_s3(&fault(403, "AccessDenied")).code(),
            ErrorCode::AccessDenied
        );
        assert_eq!(
            ErrorCode::BaseImageUnavailable.as_str(),
            "BaseImageUnavailable"
        );
    }
}
