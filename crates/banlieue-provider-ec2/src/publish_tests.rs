// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `publish.rs`, against `FakeEc2Images` and `FakeS3`, which
//! refuse what EC2 and S3 refuse. Parts are tiny so a test carries no 64 MiB.

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use banlieue_aws::fake_images::FakeEc2Images;
    use banlieue_aws::fake_s3::FakeS3;
    use banlieue_aws::publish::{Ec2ImageApi, ImageArchitecture, RegisterImageRequest};
    use banlieue_aws::s3::S3Api;
    use banlieue_aws::tags::{
        OwnershipTags, ResourceTags, TAG_OWNER_UID, TAG_SOURCE_SHA256, description_with_digest,
        digest_from_description,
    };
    use sha2::{Digest, Sha256};

    use super::super::*;

    const UID: &str = "uid-1";
    const GRAIN: usize = banlieue_diskformat::vmdk::GRAIN_BYTES;
    const NAME: &str = "banlieue-kairos-debian13-ec2-v2026.11.17";

    /// A raw disk of three grains, two with data.
    fn disk() -> Vec<u8> {
        let mut raw = vec![0u8; 3 * GRAIN];
        for (i, byte) in raw[..GRAIN].iter_mut().enumerate() {
            *byte = u8::try_from(i % 251).unwrap();
        }
        for (i, byte) in raw[2 * GRAIN..].iter_mut().enumerate() {
            *byte = u8::try_from((i * 7) % 251).unwrap();
        }
        raw
    }

    fn digest_of(raw: &[u8]) -> String {
        banlieue_provider_sdk::artifact::hex_encode(&Sha256::digest(raw))
    }

    fn plan(raw: &[u8]) -> PublishPlan {
        let digest = digest_of(raw);
        let tags = OwnershipTags::new(UID, "VMImage", "banlieue-system", "aws")
            .resource_tags(Some(NAME), &BTreeMap::new())
            .expect("tags");
        PublishPlan {
            ami_name: NAME.into(),
            description: "Kairos".into(),
            checksum_hex: digest,
            bucket: "banlieue-staging-example".into(),
            role_name: "vmimport".into(),
            kms_key_id: None,
            architecture: ImageArchitecture::X86_64,
            root_device_name: "/dev/xvda".into(),
            root_volume_gib: Some(10),
            tpm_v2: true,
            tags,
        }
    }

    fn options(part_bytes: usize) -> PublishOptions {
        PublishOptions {
            part_bytes,
            poll_interval: Duration::from_millis(1),
            import_deadline: Duration::from_secs(5),
            image_deadline: Duration::from_secs(5),
            ..PublishOptions::default()
        }
    }

    fn fakes() -> (FakeEc2Images, FakeS3) {
        let ec2 = FakeEc2Images::new();
        ec2.complete_imports_after(2);
        let s3 = FakeS3::new();
        s3.set_min_part_bytes(1);
        (ec2, s3)
    }

    /// A disk that counts how often it is opened.
    struct CountingDisk {
        raw: Vec<u8>,
        opens: AtomicUsize,
    }

    impl RawDisk for CountingDisk {
        fn len(&self) -> u64 {
            self.raw.len() as u64
        }

        fn open(&self) -> std::io::Result<Box<dyn std::io::Read + Send>> {
            self.opens.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(std::io::Cursor::new(self.raw.clone())))
        }
    }

    fn counting(raw: Vec<u8>) -> CountingDisk {
        CountingDisk {
            raw,
            opens: AtomicUsize::new(0),
        }
    }

    fn staging_key(plan: &PublishPlan) -> String {
        staging_key_for(&plan.checksum_hex)
    }

    // ----- a first publish ------------------------------------------------------

    #[tokio::test]
    async fn a_disk_is_staged_imported_tagged_registered_and_the_staging_object_removed() {
        let raw = disk();
        let (ec2, s3) = fakes();
        ec2.set_pending_reads(2);
        let out = publish(&ec2, &s3, &raw, &plan(&raw), &options(4096))
            .await
            .expect("publish");

        assert_eq!(out.resumed, Resumed::Nothing);
        assert!(banlieue_aws::instance::is_ami_id(&out.image_id));
        assert_eq!(ec2.image_count(), 1);
        assert_eq!(
            ec2.image_snapshot(&out.image_id).as_deref(),
            Some(out.snapshot_id.as_str())
        );
        let tags = ec2.image_tags(&out.image_id).expect("image tags");
        assert_eq!(tags[TAG_OWNER_UID], UID);
        assert!(!tags.contains_key(TAG_SOURCE_SHA256), "no digest tag");
        assert_eq!(
            digest_from_description(&ec2.image_description(&out.image_id).unwrap()).as_deref(),
            Some(digest_of(&raw).as_str()),
            "the digest travels in the description"
        );
        assert_eq!(tags["Name"], NAME);

        let snapshots = ec2.find_snapshots_by_tag(TAG_OWNER_UID, UID).await.unwrap();
        assert_eq!(
            snapshots.len(),
            1,
            "the snapshot is tagged, the task's tags do not reach it"
        );
        assert_eq!(snapshots[0].snapshot_id, out.snapshot_id);

        assert_eq!(
            s3.object(&staging_key(&plan(&raw))),
            None,
            "staging is cleaned up"
        );
        assert_eq!(s3.upload_count(), 0);
        assert!(s3.parts_uploaded() > 1, "several parts were uploaded");
    }

    #[tokio::test]
    async fn what_is_uploaded_is_a_vmdk_that_inflates_to_the_disk() {
        let raw = disk();
        let (ec2, s3) = fakes();
        // Keep the staged object: stop the workflow before cleanup by failing
        // the import, then read what was staged.
        ec2.fail_imports_after(0, "stop here");
        let _ = publish(&ec2, &s3, &raw, &plan(&raw), &options(4096)).await;
        let staged = s3
            .object(&staging_key(&plan(&raw)))
            .expect("the staged object is kept on failure");
        assert_eq!(&staged[0..4], b"KDMV");
        let mut stream = banlieue_diskformat::VmdkStream::new(
            std::io::Cursor::new(raw.clone()),
            raw.len() as u64,
            "disk.vmdk",
        )
        .unwrap();
        let mut expected = Vec::new();
        std::io::Read::read_to_end(&mut stream, &mut expected).unwrap();
        assert!(staged == expected, "the object is exactly the stream");
    }

    // ----- adoption -------------------------------------------------------------

    #[tokio::test]
    async fn a_finished_image_is_adopted_without_reading_the_disk_or_importing_again() {
        let raw = disk();
        let (ec2, s3) = fakes();
        let first = publish(&ec2, &s3, &raw, &plan(&raw), &options(4096))
            .await
            .expect("first");
        let sent = s3.parts_uploaded();

        let disk = counting(raw.clone());
        let again = publish(&ec2, &s3, &disk, &plan(&raw), &options(4096))
            .await
            .expect("again");
        assert_eq!(again.image_id, first.image_id);
        assert_eq!(again.resumed, Resumed::Image);
        assert_eq!(disk.opens.load(Ordering::SeqCst), 0, "no disk read");
        assert_eq!(s3.parts_uploaded(), sent, "nothing uploaded");
        assert_eq!(
            ec2.import_snapshot_tasks().await.unwrap().len(),
            1,
            "one import ever"
        );
    }

    #[tokio::test]
    async fn an_image_that_never_becomes_available_times_out_and_names_the_step() {
        let raw = disk();
        let (ec2, s3) = fakes();
        ec2.set_pending_reads(u32::MAX);
        let mut quick = options(4096);
        quick.image_deadline = Duration::from_millis(30);
        let err = publish(&ec2, &s3, &raw, &plan(&raw), &quick)
            .await
            .expect_err("timeout");
        assert!(
            matches!(err, PublishError::Timeout("the image to become available")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn a_completed_snapshot_skips_the_upload_and_the_import() {
        let raw = disk();
        let (ec2, s3) = fakes();
        // A previous Job imported and tagged the snapshot, then died before
        // registering.
        let first = publish(&ec2, &s3, &raw, &plan(&raw), &options(4096))
            .await
            .expect("first");
        ec2.deregister_image(&first.image_id).await.unwrap();
        let sent = s3.parts_uploaded();

        let again = publish(&ec2, &s3, &raw, &plan(&raw), &options(4096))
            .await
            .expect("again");
        assert_eq!(again.resumed, Resumed::Snapshot);
        assert_eq!(again.snapshot_id, first.snapshot_id);
        assert_eq!(s3.parts_uploaded(), sent);
        assert_eq!(ec2.import_snapshot_tasks().await.unwrap().len(), 1);
        assert_eq!(ec2.image_count(), 1);
    }

    #[tokio::test]
    async fn an_import_in_flight_is_adopted_not_restarted() {
        let raw = disk();
        let (ec2, s3) = fakes();
        // Start the import by hand, as a Job that died after it would have.
        let plan = plan(&raw);
        ec2.import_snapshot(&import_request(&plan, 0))
            .await
            .unwrap();
        let again = publish(&ec2, &s3, &raw, &plan, &options(4096))
            .await
            .expect("publish");
        assert_eq!(again.resumed, Resumed::Import);
        assert_eq!(ec2.import_snapshot_tasks().await.unwrap().len(), 1);
        assert_eq!(s3.parts_uploaded(), 0, "its object was already imported");
    }

    #[tokio::test]
    async fn a_staged_object_skips_the_upload() {
        let raw = disk();
        let (ec2, s3) = fakes();
        let plan = plan(&raw);
        let id = s3
            .create_multipart_upload(&staging_key(&plan))
            .await
            .unwrap();
        let etag = s3
            .upload_part(&staging_key(&plan), &id, 1, b"x".to_vec())
            .await
            .unwrap();
        s3.complete_multipart_upload(&staging_key(&plan), &id, &[(1, etag)])
            .await
            .unwrap();
        let sent = s3.parts_uploaded();

        let out = publish(&ec2, &s3, &raw, &plan, &options(4096))
            .await
            .expect("publish");
        assert_eq!(out.resumed, Resumed::Nothing);
        assert_eq!(
            s3.parts_uploaded(),
            sent,
            "the finished object is not sent again"
        );
    }

    #[tokio::test]
    async fn an_interrupted_upload_resumes_without_resending_what_arrived() {
        let raw = disk();
        let (ec2, s3) = fakes();
        let plan = plan(&raw);
        let key = staging_key(&plan);

        // What the stream would have produced, split as the Job splits it.
        let mut stream = banlieue_diskformat::VmdkStream::new(
            std::io::Cursor::new(raw.clone()),
            raw.len() as u64,
            "disk.vmdk",
        )
        .unwrap();
        let mut all = Vec::new();
        std::io::Read::read_to_end(&mut stream, &mut all).unwrap();
        let part_bytes = 4096;
        let first = all[..part_bytes].to_vec();

        // A previous Job got part 1 across, then died.
        let id = s3.create_multipart_upload(&key).await.unwrap();
        s3.upload_part(&key, &id, 1, first).await.unwrap();
        let before = s3.parts_uploaded();

        publish(&ec2, &s3, &raw, &plan, &options(part_bytes))
            .await
            .expect("publish");
        let total = all.len().div_ceil(part_bytes) as u64;
        assert_eq!(
            s3.parts_uploaded() - before,
            total - 1,
            "part 1 was not sent again"
        );
    }

    // ----- refusals -------------------------------------------------------------

    #[tokio::test]
    async fn a_disk_that_is_not_the_one_declared_stops_before_any_network_call() {
        let raw = disk();
        let (ec2, s3) = fakes();
        let mut other = raw.clone();
        other[10] ^= 0xff;
        let err = publish(&ec2, &s3, &other, &plan(&raw), &options(4096))
            .await
            .expect_err("mismatch");
        assert!(
            matches!(err, PublishError::ChecksumMismatch { .. }),
            "{err:?}"
        );
        assert_eq!(s3.parts_uploaded(), 0);
        assert_eq!(s3.upload_count(), 0);
        assert!(ec2.import_snapshot_tasks().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_malformed_checksum_is_refused() {
        let raw = disk();
        let (ec2, s3) = fakes();
        let mut bad = plan(&raw);
        bad.checksum_hex = "sha256:abc".into();
        let err = publish(&ec2, &s3, &raw, &bad, &options(4096))
            .await
            .expect_err("refused");
        assert!(matches!(err, PublishError::Invalid(_)), "{err:?}");
    }

    #[tokio::test]
    async fn a_failed_import_is_reported_with_its_reason_and_keeps_the_staged_object() {
        let raw = disk();
        let (ec2, s3) = fakes();
        ec2.fail_imports_after(1, "ClientError: Unsupported kernel");
        let err = publish(&ec2, &s3, &raw, &plan(&raw), &options(4096))
            .await
            .expect_err("failed");
        match err {
            PublishError::ImportFailed(message) => assert!(message.contains("kernel"), "{message}"),
            other => panic!("{other:?}"),
        }
        assert!(
            s3.object(&staging_key(&plan(&raw))).is_some(),
            "kept for the retry"
        );
        assert_eq!(ec2.image_count(), 0);
    }

    #[tokio::test]
    async fn an_import_that_never_ends_times_out_and_names_the_step() {
        let raw = disk();
        let (ec2, s3) = fakes();
        ec2.complete_imports_after(u32::MAX);
        let mut quick = options(4096);
        quick.import_deadline = Duration::from_millis(30);
        let err = publish(&ec2, &s3, &raw, &plan(&raw), &quick)
            .await
            .expect_err("timeout");
        assert!(
            matches!(err, PublishError::Timeout("the snapshot import")),
            "{err:?}"
        );
    }

    // ----- delete ---------------------------------------------------------------

    #[tokio::test]
    async fn deleting_removes_the_image_then_its_snapshot_and_the_staging_leftovers() {
        let raw = disk();
        let (ec2, s3) = fakes();
        let plan = plan(&raw);
        publish(&ec2, &s3, &raw, &plan, &options(4096))
            .await
            .expect("publish");
        // A leftover upload from an interrupted attempt.
        let key = staging_key(&plan);
        s3.create_multipart_upload(&key).await.unwrap();

        let gone = delete(&ec2, &s3, &plan.checksum_hex, UID, &key)
            .await
            .expect("delete");
        assert_eq!(gone.images, 1);
        assert_eq!(gone.snapshots, 1);
        assert_eq!(ec2.image_count(), 0);
        assert_eq!(ec2.snapshot_count(), 0);
        assert_eq!(s3.upload_count(), 0, "the in-flight upload is aborted");
    }

    #[tokio::test]
    async fn deleting_what_is_already_gone_is_success() {
        let raw = disk();
        let (ec2, s3) = fakes();
        let plan = plan(&raw);
        let gone = delete(&ec2, &s3, &plan.checksum_hex, UID, &staging_key(&plan))
            .await
            .expect("delete");
        assert_eq!((gone.images, gone.snapshots), (0, 0));
    }

    #[tokio::test]
    async fn another_owners_image_with_the_same_digest_is_never_deleted() {
        let raw = disk();
        let (ec2, s3) = fakes();
        let plan = plan(&raw);
        publish(&ec2, &s3, &raw, &plan, &options(4096))
            .await
            .expect("publish");
        let gone = delete(
            &ec2,
            &s3,
            &plan.checksum_hex,
            "someone-else",
            &staging_key(&plan),
        )
        .await
        .expect("delete");
        assert_eq!(gone.images, 0);
        assert_eq!(ec2.image_count(), 1);
    }
    // ----- the name is the VMImage's name ------------------------------------------

    /// What a person did by hand: import a snapshot and register an AMI.
    async fn hand_registered(
        ec2: &FakeEc2Images,
        name: &str,
        description: &str,
        tags: BTreeMap<String, String>,
    ) -> String {
        let plan = plan(&disk());
        let task = ec2
            .import_snapshot(&import_request(&plan, 0))
            .await
            .expect("import");
        let snapshot = ec2.complete_task(&task);
        ec2.register_image(&RegisterImageRequest {
            name: name.into(),
            description: description.into(),
            snapshot_id: snapshot,
            architecture: ImageArchitecture::X86_64,
            root_device_name: "/dev/xvda".into(),
            root_volume_gib: None,
            tpm_v2: true,
            tags,
        })
        .await
        .expect("register")
    }

    #[tokio::test]
    async fn an_image_of_the_exact_name_with_the_same_digest_is_adopted() {
        let raw = disk();
        let (ec2, s3) = fakes();
        // Someone else's tags, but the same bytes.
        let described = description_with_digest("by hand", &digest_of(&raw));
        let existing = hand_registered(
            &ec2,
            NAME,
            &described,
            BTreeMap::from([("team".to_string(), "x".to_string())]),
        )
        .await;
        let disk = counting(raw.clone());
        let out = publish(&ec2, &s3, &disk, &plan(&raw), &options(4096))
            .await
            .expect("publish");
        assert_eq!(out.image_id, existing);
        assert_eq!(out.resumed, Resumed::Image);
        assert_eq!(disk.opens.load(Ordering::SeqCst), 0);
        assert_eq!(s3.parts_uploaded(), 0);
    }

    /// The hand-registered AMI that already carries the VMImage's name is used,
    /// not refused, and banlieue does not claim it: it is not tagged as
    /// banlieue's, so a delete never touches it.
    #[tokio::test]
    async fn an_image_of_the_exact_name_that_banlieue_did_not_publish_is_adopted_and_left_alone() {
        let raw = disk();
        let (ec2, s3) = fakes();
        let existing = hand_registered(
            &ec2,
            NAME,
            "by hand",
            BTreeMap::from([("team".to_string(), "x".to_string())]),
        )
        .await;
        let before = ec2.image_tags(&existing).unwrap();

        let out = publish(&ec2, &s3, &raw, &plan(&raw), &options(4096))
            .await
            .expect("publish");
        assert_eq!(out.image_id, existing);
        assert_eq!(out.resumed, Resumed::ExistingName);
        assert_eq!(ec2.image_tags(&existing).unwrap(), before, "not claimed");
        assert_eq!(ec2.image_count(), 1, "nothing registered");
        assert_eq!(s3.parts_uploaded(), 0, "nothing uploaded");

        let gone = delete_owned(&ec2, UID).await.expect("delete");
        assert_eq!(
            gone.images, 0,
            "an image banlieue did not publish is never deleted"
        );
        assert_eq!(ec2.image_count(), 1);
    }

    #[tokio::test]
    async fn a_new_digest_replaces_our_older_image_of_the_same_name() {
        let old_raw = disk();
        let mut new_raw = disk();
        new_raw[5] ^= 0xff;
        let (ec2, s3) = fakes();
        let first = publish(&ec2, &s3, &old_raw, &plan(&old_raw), &options(4096))
            .await
            .expect("first");

        let second = publish(&ec2, &s3, &new_raw, &plan(&new_raw), &options(4096))
            .await
            .expect("second");
        assert_ne!(second.image_id, first.image_id);
        assert_eq!(second.resumed, Resumed::Nothing);
        assert_eq!(ec2.image_count(), 1, "the old image is gone");
        assert!(ec2.image_tags(&first.image_id).is_none());
        let tags = ec2.image_tags(&second.image_id).unwrap();
        assert!(!tags.contains_key(TAG_SOURCE_SHA256), "no digest tag");
        assert_eq!(
            digest_from_description(&ec2.image_description(&second.image_id).unwrap()).as_deref(),
            Some(digest_of(&new_raw).as_str())
        );
        assert_eq!(tags["Name"], NAME);
        assert_eq!(ec2.snapshot_count(), 1, "the old snapshot went with it");
        assert_eq!(
            ec2.image_snapshot(&second.image_id).as_deref(),
            Some(second.snapshot_id.as_str())
        );
    }

    /// The swap is the last step: while the new disk uploads and imports, the
    /// old image still launches, and a failed import leaves it in place.
    #[tokio::test]
    async fn a_failed_import_leaves_the_old_image_in_place() {
        let old_raw = disk();
        let mut new_raw = disk();
        new_raw[5] ^= 0xff;
        let (ec2, s3) = fakes();
        let first = publish(&ec2, &s3, &old_raw, &plan(&old_raw), &options(4096))
            .await
            .expect("first");

        ec2.fail_imports_after(0, "ClientError: bad disk");
        let err = publish(&ec2, &s3, &new_raw, &plan(&new_raw), &options(4096))
            .await
            .expect_err("failed");
        assert!(matches!(err, PublishError::ImportFailed(_)), "{err:?}");
        assert!(
            ec2.image_tags(&first.image_id).is_some(),
            "the old image survives"
        );
        assert_eq!(ec2.image_count(), 1);
    }

    #[tokio::test]
    async fn deleting_by_owner_removes_every_digest_it_published() {
        let old_raw = disk();
        let mut other_raw = disk();
        other_raw[7] ^= 0xff;
        let (ec2, s3) = fakes();
        publish(&ec2, &s3, &old_raw, &plan(&old_raw), &options(4096))
            .await
            .expect("one");
        // A second image of a different name from the same owner.
        let mut second = plan(&other_raw);
        second.ami_name = "banlieue-other-v1".into();
        second
            .tags
            .insert("Name".into(), "banlieue-other-v1".into());
        publish(&ec2, &s3, &other_raw, &second, &options(4096))
            .await
            .expect("two");
        assert_eq!(ec2.image_count(), 2);

        let gone = delete_owned(&ec2, UID).await.expect("delete");
        assert_eq!((gone.images, gone.snapshots), (2, 2));
        assert_eq!(ec2.image_count(), 0);
        assert_eq!(ec2.snapshot_count(), 0);
    }
    // ----- progress, in 10% steps -----------------------------------------------------

    #[test]
    fn progress_is_reported_once_per_ten_percent() {
        let mut ticker = ProgressTicker::new();
        assert_eq!(ticker.advance(50, 1000), None, "5% is below the first step");
        assert_eq!(ticker.advance(100, 1000), Some(10));
        assert_eq!(ticker.advance(150, 1000), None, "15% is still the 10% step");
        assert_eq!(
            ticker.advance(300, 1000),
            Some(30),
            "a jump reports its newest step once"
        );
        assert_eq!(ticker.advance(300, 1000), None, "never twice");
        assert_eq!(ticker.advance(999, 1000), Some(90));
        assert_eq!(ticker.advance(1000, 1000), Some(100));
        assert_eq!(ticker.advance(1000, 1000), None);
    }

    #[test]
    fn progress_with_nothing_to_do_reports_nothing_and_never_passes_a_hundred() {
        assert_eq!(ProgressTicker::new().advance(0, 0), None);
        let mut ticker = ProgressTicker::new();
        assert_eq!(
            ticker.advance(5000, 1000),
            Some(100),
            "over-counting is capped"
        );
        assert_eq!(ticker.advance(6000, 1000), None);
    }

    fn capture() -> (Arc<std::sync::Mutex<Vec<Progress>>>, ProgressFn) {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = seen.clone();
        let f: ProgressFn = Arc::new(move |p: &Progress| sink.lock().unwrap().push(p.clone()));
        (seen, f)
    }

    #[tokio::test]
    async fn an_upload_reports_every_ten_percent_up_to_a_hundred() {
        let raw = disk();
        let (ec2, s3) = fakes();
        let (seen, progress) = capture();
        let mut opts = options(4096);
        opts.progress = progress;
        publish(&ec2, &s3, &raw, &plan(&raw), &opts)
            .await
            .expect("publish");

        let uploads: Vec<u64> = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.stage == STAGE_UPLOAD)
            .map(|p| p.percent)
            .collect();
        assert!(!uploads.is_empty());
        assert!(uploads.iter().all(|p| p % 10 == 0), "{uploads:?}");
        assert!(
            uploads.windows(2).all(|w| w[0] < w[1]),
            "strictly increasing: {uploads:?}"
        );
        assert_eq!(uploads.last(), Some(&100));
        let last = seen
            .lock()
            .unwrap()
            .iter()
            .rfind(|p| p.stage == STAGE_UPLOAD)
            .cloned()
            .unwrap();
        assert_eq!(
            last.total_bytes,
            raw.len() as u64,
            "measured against the raw disk"
        );
        assert_eq!(last.done_bytes, raw.len() as u64);
    }

    #[tokio::test]
    async fn parts_already_on_s3_still_count_toward_progress() {
        let raw = disk();
        let (ec2, s3) = fakes();
        let plan = plan(&raw);
        let key = staging_key(&plan);
        let mut stream = banlieue_diskformat::VmdkStream::new(
            std::io::Cursor::new(raw.clone()),
            raw.len() as u64,
            "disk.vmdk",
        )
        .unwrap();
        let mut all = Vec::new();
        std::io::Read::read_to_end(&mut stream, &mut all).unwrap();
        let id = s3.create_multipart_upload(&key).await.unwrap();
        s3.upload_part(&key, &id, 1, all[..4096].to_vec())
            .await
            .unwrap();

        let (seen, progress) = capture();
        let mut opts = options(4096);
        opts.progress = progress;
        publish(&ec2, &s3, &raw, &plan, &opts)
            .await
            .expect("publish");
        let last = seen
            .lock()
            .unwrap()
            .iter()
            .rfind(|p| p.stage == STAGE_UPLOAD)
            .cloned()
            .unwrap();
        assert_eq!(last.percent, 100, "a resumed upload still reaches 100%");
    }

    #[tokio::test]
    async fn the_import_reports_its_own_percentage_in_ten_percent_steps() {
        let raw = disk();
        let (ec2, s3) = fakes();
        ec2.set_import_progress_steps(&[5, 20, 20, 55, 100]);
        let (seen, progress) = capture();
        let mut opts = options(4096);
        opts.progress = progress;
        publish(&ec2, &s3, &raw, &plan(&raw), &opts)
            .await
            .expect("publish");
        let imports: Vec<u64> = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.stage == STAGE_IMPORT)
            .map(|p| p.percent)
            .collect();
        assert_eq!(
            imports,
            vec![20, 50, 100],
            "5% is silent, 20 and 20 report once, 55 reports 50"
        );
    }

    // ----- a policy with no S3 read ------------------------------------------------

    /// The CCoE policy grants the write actions only. The probes for a staged
    /// object and an upload in flight are refused with a 403; the publish goes
    /// ahead as a fresh upload instead of failing.
    #[tokio::test]
    async fn a_policy_without_s3_read_publishes_as_a_fresh_upload() {
        let raw = disk();
        let (ec2, s3) = fakes();
        s3.deny_probes();
        let out = publish(&ec2, &s3, &raw, &plan(&raw), &options(4096))
            .await
            .expect("publish despite denied probes");
        assert_eq!(out.resumed, Resumed::Nothing);
        assert_eq!(ec2.image_count(), 1);
        assert!(s3.parts_uploaded() > 1);
    }

    /// Deleting is just as able to run without the read probes.
    #[tokio::test]
    async fn a_delete_runs_without_s3_read() {
        let raw = disk();
        let (ec2, s3) = fakes();
        publish(&ec2, &s3, &raw, &plan(&raw), &options(4096))
            .await
            .expect("publish");
        s3.deny_probes();
        delete(&ec2, &s3, &digest_of(&raw), UID, &staging_key(&plan(&raw)))
            .await
            .expect("delete despite denied probes");
        assert_eq!(ec2.image_count(), 0);
    }

    /// The key carries no disk-image extension: a corporate proxy may refuse
    /// `.vmdk` object names outright, and VM Import reads the format from the
    /// request, not the key.
    #[test]
    fn the_staging_key_is_derived_from_the_digest_and_has_no_disk_image_extension() {
        let key = staging_key_for("abc123");
        assert_eq!(key, "banlieue/abc123.bin");
        for ext in [".vmdk", ".raw", ".img", ".iso", ".qcow2", ".vhd", ".ova"] {
            assert!(!key.ends_with(ext), "{key}");
        }
    }
}
