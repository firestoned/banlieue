// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `fake_images.rs`: the fake must refuse what EC2 refuses
//! (rules/testing.md, rule 1), so a reconciler tested against it meets the
//! typed errors a real account produces.

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::super::*;
    use crate::error::Error;
    use crate::publish::{
        ImageArchitecture, ImportSnapshotRequest, ImportTaskState, RegisterImageRequest,
        SnapshotState,
    };

    fn tags() -> BTreeMap<String, String> {
        BTreeMap::from([("banlieue-owner-uid".to_string(), "uid-1".to_string())])
    }

    fn import(token: &str) -> ImportSnapshotRequest {
        ImportSnapshotRequest {
            bucket: "banlieue-staging-example".into(),
            key: "images/sha256-0123abcd.vmdk".into(),
            role_name: "vmimport".into(),
            kms_key_id: None,
            description: "image".into(),
            client_token: token.into(),
            tags: tags(),
        }
    }

    fn register(name: &str, snapshot_id: &str) -> RegisterImageRequest {
        RegisterImageRequest {
            name: name.into(),
            description: "d".into(),
            snapshot_id: snapshot_id.into(),
            architecture: ImageArchitecture::X86_64,
            root_device_name: "/dev/xvda".into(),
            root_volume_gib: Some(10),
            tpm_v2: true,
            tags: tags(),
        }
    }

    /// A completed import: the task ID and the snapshot it produced.
    async fn completed(fake: &FakeEc2Images) -> (String, String) {
        let task = fake
            .import_snapshot(&import("tok-1"))
            .await
            .expect("import");
        let snapshot = fake.complete_task(&task);
        (task, snapshot)
    }

    #[tokio::test]
    async fn an_import_starts_active_and_its_snapshot_appears_when_it_completes() {
        let fake = FakeEc2Images::new();
        let task = fake
            .import_snapshot(&import("tok-1"))
            .await
            .expect("import");
        let seen = fake
            .import_snapshot_task(&task)
            .await
            .expect("ok")
            .expect("known");
        assert_eq!(seen.state, ImportTaskState::Active);
        assert_eq!(seen.snapshot_id, None);
        assert_eq!(seen.tags["banlieue-owner-uid"], "uid-1");

        let snapshot = fake.complete_task(&task);
        let seen = fake.import_snapshot_task(&task).await.unwrap().unwrap();
        assert_eq!(seen.state, ImportTaskState::Completed);
        assert_eq!(seen.snapshot_id.as_deref(), Some(snapshot.as_str()));
    }

    /// The trial found the task's tags do not reach the snapshot.
    #[tokio::test]
    async fn the_snapshot_does_not_inherit_the_tasks_tags() {
        let fake = FakeEc2Images::new();
        let (_, snapshot) = completed(&fake).await;
        assert!(
            fake.find_snapshots_by_tag("banlieue-owner-uid", "uid-1")
                .await
                .unwrap()
                .is_empty()
        );
        fake.create_tags(std::slice::from_ref(&snapshot), &tags())
            .await
            .expect("tag");
        let found = fake
            .find_snapshots_by_tag("banlieue-owner-uid", "uid-1")
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].snapshot_id, snapshot);
        assert_eq!(found[0].state, SnapshotState::Completed);
        assert!(found[0].encrypted, "VM Import encrypts (Encrypted=true)");
    }

    #[tokio::test]
    async fn a_retried_import_with_the_same_token_is_the_same_task() {
        let fake = FakeEc2Images::new();
        let a = fake.import_snapshot(&import("tok-1")).await.unwrap();
        let b = fake.import_snapshot(&import("tok-1")).await.unwrap();
        assert_eq!(a, b);
        assert_eq!(fake.import_snapshot_tasks().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_reused_token_with_other_parameters_is_a_mismatch() {
        let fake = FakeEc2Images::new();
        fake.import_snapshot(&import("tok-1")).await.unwrap();
        let mut other = import("tok-1");
        other.key = "images/another.vmdk".into();
        let err = fake.import_snapshot(&other).await.expect_err("mismatch");
        assert!(
            matches!(err, Error::IdempotentParameterMismatch(_)),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn a_failed_import_says_why_and_never_produces_a_snapshot() {
        let fake = FakeEc2Images::new();
        let task = fake.import_snapshot(&import("tok-1")).await.unwrap();
        fake.fail_task(&task, "ClientError: Disk validation failed");
        let seen = fake.import_snapshot_task(&task).await.unwrap().unwrap();
        assert_eq!(seen.state, ImportTaskState::Deleted);
        assert!(seen.status_message.contains("validation"));
        assert_eq!(fake.snapshot_count(), 0);
    }

    #[tokio::test]
    async fn an_unknown_task_is_none() {
        let fake = FakeEc2Images::new();
        assert_eq!(
            fake.import_snapshot_task("import-snap-0123456789abcdef0")
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn an_image_is_registered_from_a_completed_snapshot_only() {
        let fake = FakeEc2Images::new();
        let (task, snapshot) = completed(&fake).await;
        let image = fake
            .register_image(&register("banlieue-img-1", &snapshot))
            .await
            .expect("register");
        assert!(crate::instance::is_ami_id(&image), "{image}");

        let unknown = fake
            .register_image(&register("banlieue-img-2", "snap-0123456789abcdef0"))
            .await;
        assert!(unknown.expect_err("unknown snapshot").is_not_found());
        let _ = task;
    }

    #[tokio::test]
    async fn a_name_already_in_use_is_refused_so_the_caller_can_adopt() {
        let fake = FakeEc2Images::new();
        let (_, snapshot) = completed(&fake).await;
        fake.register_image(&register("banlieue-img-1", &snapshot))
            .await
            .unwrap();
        let err = fake
            .register_image(&register("banlieue-img-1", &snapshot))
            .await
            .expect_err("dup");
        let fault = err.fault().expect("an AWS answer");
        assert_eq!(fault.code, "InvalidAMIName.Duplicated");
    }

    #[tokio::test]
    async fn a_snapshot_an_image_uses_cannot_be_deleted_until_it_is_deregistered() {
        let fake = FakeEc2Images::new();
        let (_, snapshot) = completed(&fake).await;
        let image = fake
            .register_image(&register("banlieue-img-1", &snapshot))
            .await
            .unwrap();

        let err = fake.delete_snapshot(&snapshot).await.expect_err("in use");
        assert_eq!(err.fault().expect("fault").code, "InvalidSnapshot.InUse");

        fake.deregister_image(&image).await.expect("deregister");
        fake.delete_snapshot(&snapshot).await.expect("now unused");
        assert_eq!(fake.snapshot_count(), 0);
    }

    #[tokio::test]
    async fn deregistering_or_deleting_what_is_gone_is_success() {
        let fake = FakeEc2Images::new();
        fake.deregister_image("ami-0123456789abcdef0")
            .await
            .expect("gone");
        fake.delete_snapshot("snap-0123456789abcdef0")
            .await
            .expect("gone");
    }

    #[tokio::test]
    async fn tagging_what_does_not_exist_is_not_found() {
        let fake = FakeEc2Images::new();
        let err = fake
            .create_tags(&["snap-0123456789abcdef0".to_string()], &tags())
            .await
            .expect_err("nf");
        assert!(err.is_not_found(), "{err:?}");
    }

    #[tokio::test]
    async fn tags_are_overwritten_by_key_and_kept_otherwise() {
        let fake = FakeEc2Images::new();
        let (_, snapshot) = completed(&fake).await;
        fake.create_tags(std::slice::from_ref(&snapshot), &tags())
            .await
            .unwrap();
        let more = BTreeMap::from([
            ("Name".to_string(), "img".to_string()),
            ("banlieue-owner-uid".to_string(), "uid-2".to_string()),
        ]);
        fake.create_tags(std::slice::from_ref(&snapshot), &more)
            .await
            .unwrap();
        let found = fake
            .find_snapshots_by_tag("banlieue-owner-uid", "uid-2")
            .await
            .unwrap();
        assert_eq!(found[0].tags["Name"], "img");
    }

    #[tokio::test]
    async fn throttling_applies_to_any_call_then_stops() {
        let fake = FakeEc2Images::new();
        fake.throttle_next(1);
        let err = fake.import_snapshot_tasks().await.expect_err("throttled");
        assert!(err.is_throttled());
        fake.import_snapshot_tasks().await.expect("recovered");
    }
    #[tokio::test]
    async fn an_image_is_found_by_its_tag_with_its_snapshot_and_name() {
        let fake = FakeEc2Images::new();
        let (_, snapshot) = completed(&fake).await;
        let image = fake
            .register_image(&register("banlieue-img-1", &snapshot))
            .await
            .unwrap();
        let found = fake
            .find_images_by_tag("banlieue-owner-uid", "uid-1")
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].image_id, image);
        assert_eq!(found[0].name, "banlieue-img-1");
        assert_eq!(found[0].snapshot_id.as_deref(), Some(snapshot.as_str()));
        assert!(found[0].is_available());
        assert!(
            fake.find_images_by_tag("banlieue-owner-uid", "uid-2")
                .await
                .unwrap()
                .is_empty()
        );
    }

    /// EC2 registers an AMI as `pending` and it becomes `available` shortly
    /// after, so a publisher must wait.
    #[tokio::test]
    async fn an_image_can_be_pending_for_a_few_reads_first() {
        let fake = FakeEc2Images::new();
        fake.set_pending_reads(2);
        let (_, snapshot) = completed(&fake).await;
        fake.register_image(&register("banlieue-img-1", &snapshot))
            .await
            .unwrap();
        for state in ["pending", "pending", "available"] {
            let found = fake
                .find_images_by_tag("banlieue-owner-uid", "uid-1")
                .await
                .unwrap();
            assert_eq!(found[0].state, state);
        }
    }
    /// A real import takes minutes: a Job polls. The knob lets a test make an
    /// import finish after some polls instead of by hand.
    #[tokio::test]
    async fn an_import_can_finish_by_itself_after_some_polls() {
        let fake = FakeEc2Images::new();
        fake.complete_imports_after(2);
        let task = fake.import_snapshot(&import("tok-1")).await.unwrap();
        for _ in 0..2 {
            let seen = fake.import_snapshot_task(&task).await.unwrap().unwrap();
            assert_eq!(seen.state, ImportTaskState::Active);
        }
        let seen = fake.import_snapshot_task(&task).await.unwrap().unwrap();
        assert_eq!(seen.state, ImportTaskState::Completed);
        assert!(seen.snapshot_id.is_some());
        assert_eq!(fake.snapshot_count(), 1);
    }

    #[tokio::test]
    async fn an_import_can_fail_by_itself_with_a_reason() {
        let fake = FakeEc2Images::new();
        fake.fail_imports_after(1, "ClientError: Unsupported kernel");
        let task = fake.import_snapshot(&import("tok-1")).await.unwrap();
        let _ = fake.import_snapshot_task(&task).await.unwrap().unwrap();
        let seen = fake.import_snapshot_task(&task).await.unwrap().unwrap();
        assert_eq!(seen.state, ImportTaskState::Deleted);
        assert!(seen.status_message.contains("kernel"));
        assert_eq!(fake.snapshot_count(), 0);
    }
    #[tokio::test]
    async fn an_image_is_found_by_its_exact_name_only() {
        let fake = FakeEc2Images::new();
        let (_, snapshot) = completed(&fake).await;
        let image = fake
            .register_image(&register("banlieue-img-1", &snapshot))
            .await
            .unwrap();
        let found = fake.find_images_by_name("banlieue-img-1").await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].image_id, image);
        assert!(
            fake.find_images_by_name("banlieue-img")
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            fake.find_images_by_name("banlieue-img-2")
                .await
                .unwrap()
                .is_empty()
        );
    }
    /// Real imports report a percentage while they run, and EC2 gives no
    /// percentage once completed: the knob scripts both.
    #[tokio::test]
    async fn an_import_can_report_scripted_percentages_then_complete() {
        let fake = FakeEc2Images::new();
        fake.set_import_progress_steps(&[5, 40, 100]);
        let task = fake.import_snapshot(&import("tok-1")).await.unwrap();
        let mut seen = Vec::new();
        for _ in 0..3 {
            let t = fake.import_snapshot_task(&task).await.unwrap().unwrap();
            seen.push((t.state == ImportTaskState::Completed, t.progress));
        }
        assert_eq!(
            seen,
            vec![(false, Some(5)), (false, Some(40)), (true, Some(100))]
        );
        assert_eq!(fake.snapshot_count(), 1);
    }
}
