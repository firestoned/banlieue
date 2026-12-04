// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `publish.rs`: the request bodies EC2 is sent, the
//! responses (shaped as the EC2 API reference documents them) read back, and
//! the client path through a local stand-in for EC2.

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use super::super::*;
    use crate::auth::StaticSource;
    use crate::client::Ec2Client;
    use crate::sigv4::Credentials;
    use crate::test_server::{install_provider, ok, respond, serve};

    const BUCKET: &str = "banlieue-staging-example";
    const KEY: &str = "images/sha256-0123abcd.vmdk";
    const ROLE: &str = "vmimport";
    const SNAPSHOT: &str = "snap-0ef0d79e040e26395";
    const IMAGE: &str = "ami-0123456789abcdef0";
    const TASK: &str = "import-snap-0a1b2c3d4e5f60718";
    const TOKEN: &str = "sha256-0123abcd";

    fn tags() -> BTreeMap<String, String> {
        BTreeMap::from([
            ("banlieue-owner-uid".to_string(), "uid-1".to_string()),
            ("banlieue-provider".to_string(), "ns.name".to_string()),
        ])
    }

    fn import_request() -> ImportSnapshotRequest {
        ImportSnapshotRequest {
            bucket: BUCKET.into(),
            key: KEY.into(),
            role_name: ROLE.into(),
            kms_key_id: None,
            description: "banlieue image".into(),
            client_token: TOKEN.into(),
            tags: tags(),
        }
    }

    fn register_request() -> RegisterImageRequest {
        RegisterImageRequest {
            name: "banlieue-kairos-debian13-ec2-v2026.11.17".into(),
            description: "Kairos".into(),
            snapshot_id: SNAPSHOT.into(),
            architecture: ImageArchitecture::X86_64,
            root_device_name: "/dev/xvda".into(),
            root_volume_gib: Some(10),
            tpm_v2: true,
            tags: tags(),
        }
    }

    fn has(request: &Ec2Request, key: &str, value: &str) -> bool {
        request.params.iter().any(|(k, v)| k == key && v == value)
    }

    fn lacks(request: &Ec2Request, key: &str) -> bool {
        !request.params.iter().any(|(k, _)| k == key)
    }

    // ----- ImportSnapshot ---------------------------------------------------

    #[test]
    fn an_import_names_the_staged_object_the_role_encryption_and_tags() {
        let r = import_snapshot(&import_request()).expect("request");
        assert_eq!(r.action, "ImportSnapshot");
        assert!(has(&r, "DiskContainer.Format", "VMDK"));
        assert!(has(&r, "DiskContainer.UserBucket.S3Bucket", BUCKET));
        assert!(has(&r, "DiskContainer.UserBucket.S3Key", KEY));
        assert!(has(&r, "RoleName", ROLE));
        assert!(has(&r, "Encrypted", "true"));
        assert!(has(&r, "ClientToken", TOKEN));
        assert!(has(
            &r,
            "TagSpecification.1.ResourceType",
            "import-snapshot-task"
        ));
        assert!(has(
            &r,
            "TagSpecification.1.Tag.1.Key",
            "banlieue-owner-uid"
        ));
        assert!(
            lacks(&r, "KmsKeyId"),
            "the account's default key unless named"
        );
    }

    #[test]
    fn a_kms_key_is_sent_only_when_named() {
        let mut request = import_request();
        request.kms_key_id = Some("1234abcd-12ab-34cd-56ef-1234567890ab".into());
        let r = import_snapshot(&request).expect("request");
        assert!(has(&r, "KmsKeyId", "1234abcd-12ab-34cd-56ef-1234567890ab"));
    }

    #[test]
    fn an_import_refuses_what_ec2_would() {
        for (what, mutate) in [
            (
                "bucket",
                (|r: &mut ImportSnapshotRequest| r.bucket = "UP".into()) as fn(&mut _),
            ),
            ("empty key", |r| r.key = String::new()),
            ("empty role", |r| r.role_name = String::new()),
            ("long token", |r| r.client_token = "x".repeat(65)),
            ("no tags", |r| r.tags.clear()),
        ] {
            let mut request = import_request();
            mutate(&mut request);
            assert!(import_snapshot(&request).is_err(), "{what}");
        }
    }

    // ----- RegisterImage ----------------------------------------------------

    #[test]
    fn a_registration_declares_uefi_ena_imds_tpm_and_the_root_mapping() {
        let r = register_image(&register_request()).expect("request");
        assert_eq!(r.action, "RegisterImage");
        assert!(has(&r, "Name", "banlieue-kairos-debian13-ec2-v2026.11.17"));
        assert!(has(&r, "Architecture", "x86_64"));
        assert!(has(&r, "VirtualizationType", "hvm"));
        assert!(has(&r, "BootMode", "uefi"));
        assert!(has(&r, "EnaSupport", "true"));
        assert!(has(&r, "ImdsSupport", "v2.0"));
        assert!(has(&r, "TpmSupport", "v2.0"));
        assert!(has(&r, "RootDeviceName", "/dev/xvda"));
        assert!(has(&r, "BlockDeviceMapping.1.DeviceName", "/dev/xvda"));
        assert!(has(&r, "BlockDeviceMapping.1.Ebs.SnapshotId", SNAPSHOT));
        assert!(has(&r, "BlockDeviceMapping.1.Ebs.VolumeType", "gp3"));
        assert!(has(&r, "BlockDeviceMapping.1.Ebs.VolumeSize", "10"));
        assert!(has(
            &r,
            "BlockDeviceMapping.1.Ebs.DeleteOnTermination",
            "true"
        ));
        assert!(has(&r, "TagSpecification.1.ResourceType", "image"));
    }

    #[test]
    fn tpm_is_declared_only_when_asked_and_arm_is_named() {
        let mut request = register_request();
        request.tpm_v2 = false;
        request.architecture = ImageArchitecture::Arm64;
        request.root_volume_gib = None;
        let r = register_image(&request).expect("request");
        assert!(lacks(&r, "TpmSupport"));
        assert!(has(&r, "Architecture", "arm64"));
        assert!(
            lacks(&r, "BlockDeviceMapping.1.Ebs.VolumeSize"),
            "the snapshot's size"
        );
    }

    #[test]
    fn a_registration_refuses_what_ec2_would() {
        for (what, mutate) in [
            (
                "empty name",
                (|r: &mut RegisterImageRequest| r.name = String::new()) as fn(&mut _),
            ),
            ("short name", |r| r.name = "ab".into()),
            ("name with a space", |r| r.name = "a b c".into()),
            ("not a snapshot id", |r| {
                r.snapshot_id = "vol-0123456789abcdef0".into()
            }),
            ("relative root device", |r| {
                r.root_device_name = "xvda".into()
            }),
            ("zero-size volume", |r| r.root_volume_gib = Some(0)),
        ] {
            let mut request = register_request();
            mutate(&mut request);
            assert!(register_image(&request).is_err(), "{what}");
        }
    }

    // ----- the small calls --------------------------------------------------

    #[test]
    fn tags_are_added_to_each_resource_in_key_order() {
        let r = create_tags(&[SNAPSHOT.to_string(), IMAGE.to_string()], &tags()).expect("request");
        assert_eq!(r.action, "CreateTags");
        assert!(has(&r, "ResourceId.1", SNAPSHOT));
        assert!(has(&r, "ResourceId.2", IMAGE));
        assert!(has(&r, "Tag.1.Key", "banlieue-owner-uid"));
        assert!(has(&r, "Tag.2.Value", "ns.name"));
        assert!(create_tags(&[], &tags()).is_err(), "no resource");
        assert!(
            create_tags(&[SNAPSHOT.to_string()], &BTreeMap::new()).is_err(),
            "no tag"
        );
        assert!(
            create_tags(&["nope".to_string()], &tags()).is_err(),
            "not an id"
        );
    }

    #[test]
    fn snapshots_are_found_among_our_own_by_tag() {
        let r = describe_snapshots_by_tag("banlieue-owner-uid", "uid-1").expect("request");
        assert_eq!(r.action, "DescribeSnapshots");
        assert!(has(&r, "Owner.1", "self"));
        assert!(has(&r, "Filter.1.Name", "tag:banlieue-owner-uid"));
        assert!(has(&r, "Filter.1.Value.1", "uid-1"));
        assert!(describe_snapshots_by_tag("", "x").is_err());
    }

    #[test]
    fn deregistering_and_deleting_name_one_validated_id() {
        let r = deregister_image(IMAGE).expect("request");
        assert_eq!(
            (r.action, has(&r, "ImageId", IMAGE)),
            ("DeregisterImage", true)
        );
        let r = delete_snapshot(SNAPSHOT).expect("request");
        assert_eq!(
            (r.action, has(&r, "SnapshotId", SNAPSHOT)),
            ("DeleteSnapshot", true)
        );
        assert!(deregister_image("snap-0ef0d79e040e26395").is_err());
        assert!(delete_snapshot(IMAGE).is_err());
    }

    #[test]
    fn a_snapshot_of_a_volume_is_tagged_at_creation() {
        let r = create_snapshot("vol-0123456789abcdef0", "banlieue e2e copy", &tags())
            .expect("request");
        assert_eq!(r.action, "CreateSnapshot");
        assert!(has(&r, "VolumeId", "vol-0123456789abcdef0"));
        assert!(has(&r, "Description", "banlieue e2e copy"));
        assert!(has(&r, "TagSpecification.1.ResourceType", "snapshot"));
        assert!(has(
            &r,
            "TagSpecification.1.Tag.1.Key",
            "banlieue-owner-uid"
        ));
        assert!(has(&r, "TagSpecification.1.Tag.2.Value", "ns.name"));
    }

    #[test]
    fn a_snapshot_needs_a_volume_id_and_tags() {
        assert!(create_snapshot(SNAPSHOT, "d", &tags()).is_err());
        assert!(create_snapshot("vol-0123456789abcdef0", "d", &BTreeMap::new()).is_err());
        assert!(create_snapshot("vol-0123456789abcdef0", &"x".repeat(256), &tags()).is_err());
    }

    #[test]
    fn the_snapshot_id_is_read_from_a_create_snapshot() {
        let body = r#"<CreateSnapshotResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/"><requestId>r</requestId><snapshotId>snap-0ef0d79e040e26395</snapshotId><volumeId>vol-0123456789abcdef0</volumeId><status>pending</status></CreateSnapshotResponse>"#;
        assert_eq!(parse_create_snapshot(body).expect("parse"), SNAPSHOT);
        assert!(parse_create_snapshot("<CreateSnapshotResponse/>").is_err());
    }

    #[test]
    fn import_tasks_are_listed_by_id_or_all() {
        let all = describe_import_snapshot_tasks(&[]).expect("request");
        assert_eq!(all.action, "DescribeImportSnapshotTasks");
        assert!(lacks(&all, "ImportTaskId.1"));
        let one = describe_import_snapshot_tasks(&[TASK.to_string()]).expect("request");
        assert!(has(&one, "ImportTaskId.1", TASK));
        assert!(describe_import_snapshot_tasks(&["x".to_string()]).is_err());
    }

    // ----- responses ----------------------------------------------------------

    const IMPORT_RESPONSE: &str = r#"<ImportSnapshotResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/">
  <requestId>59dbff89-35bd-4eac-99ed-be587EXAMPLE</requestId>
  <importTaskId>import-snap-0a1b2c3d4e5f60718</importTaskId>
  <description>banlieue image</description>
  <snapshotTaskDetail>
    <diskImageSize>0.0</diskImageSize>
    <format>VMDK</format>
    <progress>0</progress>
    <status>active</status>
    <statusMessage>pending</statusMessage>
    <userBucket><s3Bucket>banlieue-staging-example</s3Bucket><s3Key>k</s3Key></userBucket>
  </snapshotTaskDetail>
</ImportSnapshotResponse>"#;

    const TASKS_RESPONSE: &str = r#"<DescribeImportSnapshotTasksResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/">
  <requestId>r1</requestId>
  <importSnapshotTaskSet>
    <item>
      <importTaskId>import-snap-0a1b2c3d4e5f60718</importTaskId>
      <snapshotTaskDetail>
        <diskImageSize>8589934592.0</diskImageSize>
        <format>VMDK</format>
        <progress>28</progress>
        <status>active</status>
        <statusMessage>converting</statusMessage>
      </snapshotTaskDetail>
      <tagSet><item><key>banlieue-owner-uid</key><value>uid-1</value></item></tagSet>
    </item>
    <item>
      <importTaskId>import-snap-1111111111111111</importTaskId>
      <snapshotTaskDetail>
        <format>VMDK</format>
        <snapshotId>snap-0ef0d79e040e26395</snapshotId>
        <status>completed</status>
      </snapshotTaskDetail>
    </item>
    <item>
      <importTaskId>import-snap-2222222222222222</importTaskId>
      <snapshotTaskDetail>
        <status>deleted</status>
        <statusMessage>ClientError: Disk validation failed</statusMessage>
      </snapshotTaskDetail>
    </item>
  </importSnapshotTaskSet>
</DescribeImportSnapshotTasksResponse>"#;

    #[test]
    fn the_task_id_is_read_from_an_import_response() {
        assert_eq!(parse_import_snapshot(IMPORT_RESPONSE).expect("parse"), TASK);
        assert!(parse_import_snapshot("<ImportSnapshotResponse/>").is_err());
        assert!(parse_import_snapshot("not xml <").is_err());
    }

    #[test]
    fn tasks_are_read_with_state_progress_snapshot_and_tags() {
        let tasks = parse_import_snapshot_tasks(TASKS_RESPONSE).expect("parse");
        assert_eq!(tasks.len(), 3);
        assert_eq!(tasks[0].task_id, TASK);
        assert_eq!(tasks[0].state, ImportTaskState::Active);
        assert_eq!(tasks[0].status_message, "converting");
        assert_eq!(tasks[0].progress, Some(28));
        assert_eq!(tasks[0].snapshot_id, None);
        assert_eq!(tasks[0].tags["banlieue-owner-uid"], "uid-1");
        assert_eq!(tasks[1].state, ImportTaskState::Completed);
        assert_eq!(tasks[1].snapshot_id.as_deref(), Some(SNAPSHOT));
        assert_eq!(tasks[2].state, ImportTaskState::Deleted);
        assert!(tasks[2].status_message.contains("validation"));
        assert!(!tasks[0].state.is_finished() && tasks[1].state.is_finished());
    }

    #[test]
    fn an_unknown_task_state_is_kept_not_guessed() {
        let body = TASKS_RESPONSE.replace("completed", "frobnicating");
        let tasks = parse_import_snapshot_tasks(&body).expect("parse");
        assert_eq!(
            tasks[1].state,
            ImportTaskState::Other("frobnicating".into())
        );
        assert!(
            tasks[1].state.is_finished(),
            "an unknown state is never waited on"
        );
    }

    #[test]
    fn the_image_id_is_read_from_a_registration() {
        let body = r#"<RegisterImageResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/"><requestId>r</requestId><imageId>ami-0123456789abcdef0</imageId></RegisterImageResponse>"#;
        assert_eq!(parse_register_image(body).expect("parse"), IMAGE);
        assert!(parse_register_image("<RegisterImageResponse/>").is_err());
    }

    #[test]
    fn snapshots_are_read_with_state_encryption_size_and_tags() {
        let body = r#"<DescribeSnapshotsResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/">
  <snapshotSet>
    <item>
      <snapshotId>snap-0ef0d79e040e26395</snapshotId>
      <status>completed</status>
      <progress>100%</progress>
      <volumeSize>8</volumeSize>
      <encrypted>true</encrypted>
      <description>Created by AWS-VMImport service</description>
      <tagSet><item><key>Name</key><value>img</value></item></tagSet>
    </item>
    <item><snapshotId>snap-0123456789abcdef0</snapshotId><status>pending</status><progress>40%</progress></item>
  </snapshotSet>
</DescribeSnapshotsResponse>"#;
        let snaps = parse_describe_snapshots(body).expect("parse");
        assert_eq!(snaps.len(), 2);
        assert_eq!(snaps[0].snapshot_id, SNAPSHOT);
        assert_eq!(snaps[0].state, SnapshotState::Completed);
        assert!(snaps[0].encrypted);
        assert_eq!(snaps[0].volume_size_gib, Some(8));
        assert_eq!(snaps[0].tags["Name"], "img");
        assert_eq!(snaps[1].state, SnapshotState::Pending);
        assert!(!snaps[1].encrypted);
    }

    #[test]
    fn a_return_of_false_is_not_success() {
        assert!(
            parse_return(
                "CreateTags",
                "<CreateTagsResponse><return>true</return></CreateTagsResponse>"
            )
            .is_ok()
        );
        assert!(
            parse_return(
                "CreateTags",
                "<CreateTagsResponse><return>false</return></CreateTagsResponse>"
            )
            .is_err()
        );
        assert!(parse_return("CreateTags", "<CreateTagsResponse/>").is_err());
    }

    // ----- the client ---------------------------------------------------------

    fn client(endpoint: &str) -> Ec2Client {
        install_provider();
        Ec2Client::new(
            "us-east-1",
            Arc::new(StaticSource::new(Credentials::new(
                "AKIDEXAMPLE",
                "secret",
                None,
            ))),
        )
        .expect("client")
        .with_endpoint(endpoint)
        .expect("endpoint")
    }

    #[tokio::test]
    async fn the_client_sends_an_import_and_returns_the_task_id() {
        let (endpoint, server) = serve(vec![ok(IMPORT_RESPONSE)]).await;
        let id = client(&endpoint)
            .import_snapshot(&import_request())
            .await
            .expect("import");
        assert_eq!(id, TASK);
        let seen = server.await.unwrap();
        assert!(seen[0].body_str().contains("Action=ImportSnapshot"));
        assert!(seen[0].header("authorization").is_some(), "signed");
    }

    #[tokio::test]
    async fn the_client_lists_every_task_across_pages() {
        let page1 = TASKS_RESPONSE.replace(
            "</importSnapshotTaskSet>",
            "</importSnapshotTaskSet><nextToken>t2</nextToken>",
        );
        let page2 = r#"<DescribeImportSnapshotTasksResponse><importSnapshotTaskSet><item><importTaskId>import-snap-3333333333333333</importTaskId><snapshotTaskDetail><status>active</status></snapshotTaskDetail></item></importSnapshotTaskSet></DescribeImportSnapshotTasksResponse>"#;
        let (endpoint, server) = serve(vec![ok(&page1), ok(page2)]).await;
        let tasks = client(&endpoint)
            .import_snapshot_tasks()
            .await
            .expect("tasks");
        assert_eq!(tasks.len(), 4);
        let seen = server.await.unwrap();
        assert!(seen[1].body_str().contains("NextToken=t2"));
    }

    #[tokio::test]
    async fn an_unknown_task_is_none_and_a_vanished_resource_deletes_as_success() {
        let gone = |code: &str| {
            respond(
                400,
                &[],
                &format!(
                    "<Response><Errors><Error><Code>{code}</Code><Message>m</Message></Error></Errors><RequestID>r</RequestID></Response>"
                ),
            )
        };
        let (endpoint, _s) = serve(vec![gone("InvalidConversionTaskId")]).await;
        assert_eq!(
            client(&endpoint)
                .import_snapshot_task(TASK)
                .await
                .expect("ok"),
            None
        );
        let (endpoint, _s) = serve(vec![gone("InvalidAMIID.NotFound")]).await;
        client(&endpoint)
            .deregister_image(IMAGE)
            .await
            .expect("already gone");
        let (endpoint, _s) = serve(vec![gone("InvalidSnapshot.NotFound")]).await;
        client(&endpoint)
            .delete_snapshot(SNAPSHOT)
            .await
            .expect("already gone");
    }

    #[tokio::test]
    async fn a_snapshot_still_used_by_an_image_is_not_deleted() {
        let in_use = respond(
            400,
            &[],
            "<Response><Errors><Error><Code>InvalidSnapshot.InUse</Code><Message>in use</Message></Error></Errors><RequestID>r</RequestID></Response>",
        );
        let (endpoint, _s) = serve(vec![in_use]).await;
        assert!(client(&endpoint).delete_snapshot(SNAPSHOT).await.is_err());
    }
    // ----- images found by tag ---------------------------------------------------

    #[test]
    fn our_images_are_found_among_the_accounts_own_by_tag() {
        let r = describe_images_by_tag("banlieue-source-sha256", "abc").expect("request");
        assert_eq!(r.action, "DescribeImages");
        assert!(has(&r, "Owner.1", "self"));
        assert!(has(&r, "Filter.1.Name", "tag:banlieue-source-sha256"));
        assert!(has(&r, "Filter.1.Value.1", "abc"));
        assert!(describe_images_by_tag("", "x").is_err());
    }

    #[test]
    fn image_summaries_carry_name_state_snapshot_and_tags() {
        let body = r#"<DescribeImagesResponse xmlns="http://ec2.amazonaws.com/doc/2016-11-15/">
  <imagesSet>
    <item>
      <imageId>ami-0123456789abcdef0</imageId>
      <name>banlieue-kairos-debian13-ec2-v2026.11.17</name>
      <imageState>available</imageState>
      <rootDeviceName>/dev/xvda</rootDeviceName>
      <blockDeviceMapping>
        <item><deviceName>/dev/xvda</deviceName><ebs><snapshotId>snap-0ef0d79e040e26395</snapshotId><volumeSize>10</volumeSize></ebs></item>
      </blockDeviceMapping>
      <tagSet><item><key>banlieue-source-sha256</key><value>abc</value></item></tagSet>
    </item>
    <item><imageId>ami-0fedcba9876543210</imageId><name>other</name><imageState>pending</imageState></item>
  </imagesSet>
</DescribeImagesResponse>"#;
        let images = parse_image_summaries(body).expect("parse");
        assert_eq!(images.len(), 2);
        assert_eq!(images[0].image_id, IMAGE);
        assert_eq!(images[0].name, "banlieue-kairos-debian13-ec2-v2026.11.17");
        assert_eq!(images[0].state, "available");
        assert!(images[0].is_available());
        assert_eq!(images[0].snapshot_id.as_deref(), Some(SNAPSHOT));
        assert_eq!(images[0].tags["banlieue-source-sha256"], "abc");
        assert!(!images[1].is_available());
        assert_eq!(images[1].snapshot_id, None);
    }
    #[test]
    fn our_images_are_found_by_their_exact_name() {
        let r =
            describe_images_by_name("banlieue-kairos-debian13-ec2-v2026.11.17").expect("request");
        assert_eq!(r.action, "DescribeImages");
        assert!(has(&r, "Owner.1", "self"));
        assert!(has(&r, "Filter.1.Name", "name"));
        assert!(has(
            &r,
            "Filter.1.Value.1",
            "banlieue-kairos-debian13-ec2-v2026.11.17"
        ));
        assert!(describe_images_by_name("").is_err());
        assert!(
            describe_images_by_name("has*wildcard").is_err(),
            "a wildcard would match other names"
        );
        assert!(describe_images_by_name("has?wildcard").is_err());
    }
    #[tokio::test]
    async fn the_runtime_client_finds_one_image_by_exact_name() {
        use crate::api::Ec2Api;
        let body = r#"<DescribeImagesResponse><imagesSet><item><imageId>ami-0123456789abcdef0</imageId><name>banlieue-img</name><imageState>available</imageState><tagSet><item><key>banlieue-owner-uid</key><value>uid-1</value></item></tagSet></item></imagesSet></DescribeImagesResponse>"#;
        let (endpoint, server) = serve(vec![
            ok(body),
            ok("<DescribeImagesResponse><imagesSet/></DescribeImagesResponse>"),
        ])
        .await;
        let c = client(&endpoint);
        let found = c
            .find_image_by_name("banlieue-img")
            .await
            .expect("read")
            .expect("an image");
        assert_eq!(found.image_id, IMAGE);
        assert_eq!(found.tags["banlieue-owner-uid"], "uid-1");
        assert!(
            c.find_image_by_name("banlieue-img")
                .await
                .expect("read")
                .is_none(),
            "none when absent"
        );
        let seen = server.await.unwrap();
        assert!(
            seen[0].body_str().contains("Filter.1.Name=name"),
            "{}",
            seen[0].body_str()
        );
    }

    /// AWS's real import task IDs are not hex: `import-snap-fgqzncx8`.
    #[test]
    fn an_import_task_id_may_be_lowercase_alphanumeric() {
        for id in ["import-snap-fgqzncx8", "import-snap-0a1b2c3d4e5f60718"] {
            assert!(
                describe_import_snapshot_tasks(&[id.to_string()]).is_ok(),
                "{id}"
            );
        }
        for id in [
            "import-snap-",
            "import-snap-ABC",
            "import-snap-a b",
            "snap-0a1b",
            "import-snap-a;b",
        ] {
            assert!(
                describe_import_snapshot_tasks(&[id.to_string()]).is_err(),
                "{id}"
            );
        }
    }
}
