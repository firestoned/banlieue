// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `publish_job.rs`: the manifest, name, state and output of
//! the EC2 publish Job, all pure.

#[cfg(test)]
mod tests {
    use banlieue_api::banlieue::{BuildArtifactStatus, Ec2Publisher, VMImage};
    use k8s_openapi::api::batch::v1::{Job, JobCondition, JobStatus};
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
    use serde_json::{Value, json};

    use super::super::*;
    use crate::test_support;

    const NS: &str = "banlieue-imagebuild";
    const IMAGE: &str = "registry.example.com/banlieue:dev";
    const IMAGE_UID: &str = "f82c24e2-1171-4b5e-ac9a-366979a48974";
    const ARTIFACT_UID: &str = "0a1b2c3d-1111-2222-3333-444455556666";
    const NAME: &str = "sandbox-dev-v0.4.0-rc.5-ec2";

    fn vmimage() -> VMImage {
        serde_json::from_value(json!({
            "apiVersion": "banlieue.io/v1alpha1",
            "kind": "VMImage",
            "metadata": { "name": NAME, "uid": IMAGE_UID },
            "spec": {
                "osFamily": "linux", "osDistribution": "debian", "osVersion": "13",
                "architecture": "amd64", "guestAgent": "cloud-init",
                "sources": [{ "providerClass": "ec2", "kind": "Url",
                              "ref": "unused-for-url-sources", "importFrom": "reg/img@sha256:00" }],
            },
        }))
        .expect("a VMImage")
    }

    fn artifact() -> BuildArtifactStatus {
        serde_json::from_value(json!({
            "kind": "cloudImage", "phase": "Ready",
            "osArtifactRef": format!("{NAME}-build"),
            "osArtifactUid": ARTIFACT_UID,
            "pvcRef": { "name": format!("{NAME}-build-artifacts") },
            "file": format!("{NAME}-build.raw"),
        }))
        .expect("an artifact status")
    }

    fn publisher() -> Ec2Publisher {
        serde_json::from_value(json!({
            "roleArn": "arn:aws:iam::111122223333:role/banlieue-publisher",
            "stagingBucket": "staging-bucket",
            "vmImportRoleName": "vmimport",
        }))
        .expect("a publisher")
    }

    fn inputs<'a>(
        mode: Mode,
        image: &'a VMImage,
        provider: &'a banlieue_api::banlieue::Provider,
        ec2: &'a banlieue_api::banlieue::Ec2Connection,
        publisher: &'a Ec2Publisher,
        artifact: Option<&'a BuildArtifactStatus>,
    ) -> JobInputs<'a> {
        JobInputs {
            job_name: "ec2-publish-x",
            namespace: NS,
            image: IMAGE,
            service_account: DEFAULT_PUBLISHER_SERVICE_ACCOUNT,
            mode,
            vmimage: image,
            provider,
            ec2,
            publisher,
            artifact,
            checksum: None,
            tpm: true,
            tolerations: &[],
            session: None,
        }
    }

    fn session() -> banlieue_aws::sts::SessionCredentials {
        banlieue_aws::sts::SessionCredentials {
            credentials: banlieue_aws::sigv4::Credentials::new(
                "ASIAEXAMPLEKEYID",
                "example-secret-access-key",
                Some("example-session-token".to_string()),
            ),
            expiration: jiff::Timestamp::now(),
        }
    }

    fn with_session<'a>(
        mode: Mode,
        f: &'a Fixture,
        session: &'a banlieue_aws::sts::SessionCredentials,
    ) -> JobInputs<'a> {
        let artifact = (mode == Mode::Publish).then_some(&f.artifact);
        JobInputs {
            session: Some(session),
            ..inputs(mode, &f.image, &f.provider, &f.ec2, &f.publisher, artifact)
        }
    }

    /// Value following `flag` in `args`.
    fn arg<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        let i = args.iter().position(|a| a == flag)?;
        args.get(i + 1).map(String::as_str)
    }

    struct Fixture {
        image: VMImage,
        provider: banlieue_api::banlieue::Provider,
        ec2: banlieue_api::banlieue::Ec2Connection,
        publisher: Ec2Publisher,
        artifact: BuildArtifactStatus,
    }

    fn fixture() -> Fixture {
        let provider = test_support::provider(Default::default());
        let ec2 = test_support::ec2();
        Fixture {
            image: vmimage(),
            provider,
            ec2,
            publisher: publisher(),
            artifact: artifact(),
        }
    }

    // ----- name ---------------------------------------------------------------

    #[test]
    fn the_name_is_stable_distinct_and_a_valid_kubernetes_name() {
        let f = fixture();
        let a = job_name(Mode::Publish, &f.provider, NAME, ARTIFACT_UID);
        assert_eq!(a, job_name(Mode::Publish, &f.provider, NAME, ARTIFACT_UID));
        assert_ne!(a, job_name(Mode::Delete, &f.provider, NAME, ARTIFACT_UID));
        assert_ne!(
            a,
            job_name(Mode::Publish, &f.provider, "another-image", ARTIFACT_UID)
        );
        assert_ne!(
            a,
            job_name(Mode::Publish, &f.provider, NAME, "another-build-uid"),
            "a rebuild is a new Job"
        );
        assert!(a.len() <= 63, "{a}");
        assert!(
            a.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
            "{a}"
        );
        assert!(a.starts_with("ec2-publish-"), "{a}");
    }

    // ----- the command line -------------------------------------------------------

    #[test]
    fn a_publish_names_the_image_owner_provider_bucket_role_disk_and_architecture() {
        let f = fixture();
        let args = job_args(&inputs(
            Mode::Publish,
            &f.image,
            &f.provider,
            &f.ec2,
            &f.publisher,
            Some(&f.artifact),
        ));
        assert_eq!(&args[..3], ["provider", "ec2", "image-publish"]);
        assert_eq!(arg(&args, "--mode"), Some("publish"));
        assert_eq!(
            arg(&args, "--name"),
            Some(NAME),
            "the AMI is named exactly the VMImage"
        );
        assert_eq!(arg(&args, "--owner-uid"), Some(IMAGE_UID));
        assert_eq!(arg(&args, "--provider-namespace"), Some(test_support::HOME));
        assert_eq!(arg(&args, "--provider-name"), Some(test_support::PROVIDER));
        assert_eq!(arg(&args, "--bucket"), Some("staging-bucket"));
        assert_eq!(arg(&args, "--role-name"), Some("vmimport"));
        assert_eq!(
            arg(&args, "--role-arn"),
            Some("arn:aws:iam::111122223333:role/banlieue-publisher")
        );
        assert_eq!(
            arg(&args, "--disk"),
            Some("/artifacts/sandbox-dev-v0.4.0-rc.5-ec2-build.raw")
        );
        assert_eq!(arg(&args, "--arch"), Some("x86-64"));
        assert!(args.contains(&"--tpm".to_string()));
        assert!(
            arg(&args, "--checksum").is_none(),
            "none known: the Job hashes the disk"
        );
    }

    #[test]
    fn a_known_checksum_is_passed_and_tpm_only_when_asked() {
        let f = fixture();
        let mut i = inputs(
            Mode::Publish,
            &f.image,
            &f.provider,
            &f.ec2,
            &f.publisher,
            Some(&f.artifact),
        );
        i.checksum = Some("sha256:abc");
        i.tpm = false;
        let args = job_args(&i);
        assert_eq!(arg(&args, "--checksum"), Some("sha256:abc"));
        assert!(!args.contains(&"--tpm".to_string()));
    }

    #[test]
    fn the_publishers_kms_key_wins_over_the_providers_and_extra_tags_are_json() {
        let mut f = fixture();
        f.ec2.kms_key_id = Some("provider-key".into());
        f.ec2.tags.insert("cost-centre".into(), "1234".into());
        let args = job_args(&inputs(
            Mode::Publish,
            &f.image,
            &f.provider,
            &f.ec2,
            &f.publisher,
            Some(&f.artifact),
        ));
        assert_eq!(arg(&args, "--kms-key-id"), Some("provider-key"));
        f.publisher.kms_key_id = Some("publisher-key".into());
        let args = job_args(&inputs(
            Mode::Publish,
            &f.image,
            &f.provider,
            &f.ec2,
            &f.publisher,
            Some(&f.artifact),
        ));
        assert_eq!(arg(&args, "--kms-key-id"), Some("publisher-key"));
        let tags: Value = serde_json::from_str(arg(&args, "--tags").expect("tags")).unwrap();
        assert_eq!(tags["cost-centre"], "1234");
    }

    #[test]
    fn a_delete_names_no_disk() {
        let f = fixture();
        let args = job_args(&inputs(
            Mode::Delete,
            &f.image,
            &f.provider,
            &f.ec2,
            &f.publisher,
            None,
        ));
        assert_eq!(arg(&args, "--mode"), Some("delete"));
        assert!(arg(&args, "--disk").is_none());
        assert_eq!(arg(&args, "--owner-uid"), Some(IMAGE_UID));
    }

    /// ADR-0186 Decision 2: the digest tag is the Provider's choice, off by
    /// default, and only a publish tags anything.
    #[test]
    fn the_digest_tag_flag_follows_the_providers_setting_and_only_on_a_publish() {
        let mut f = fixture();
        let publish = |f: &Fixture| {
            job_args(&inputs(
                Mode::Publish,
                &f.image,
                &f.provider,
                &f.ec2,
                &f.publisher,
                Some(&f.artifact),
            ))
        };
        assert!(
            !publish(&f).contains(&"--tag-source-digest".to_string()),
            "off unless the Provider turns it on"
        );
        f.ec2.tag_source_digest = true;
        assert!(publish(&f).contains(&"--tag-source-digest".to_string()));
        let delete = job_args(&inputs(
            Mode::Delete,
            &f.image,
            &f.provider,
            &f.ec2,
            &f.publisher,
            None,
        ));
        assert!(
            !delete.contains(&"--tag-source-digest".to_string()),
            "a delete tags nothing"
        );
    }

    // ----- the manifest -------------------------------------------------------------

    fn container(job: &Value) -> &Value {
        &job["spec"]["template"]["spec"]["containers"][0]
    }

    fn env_of(job: &Value, name: &str) -> Option<Value> {
        container(job)["env"]
            .as_array()?
            .iter()
            .find(|e| e["name"] == name)
            .cloned()
    }

    #[test]
    fn the_pod_is_locked_down_and_mounts_the_build_read_only() {
        let f = fixture();
        let job = build_job(&inputs(
            Mode::Publish,
            &f.image,
            &f.provider,
            &f.ec2,
            &f.publisher,
            Some(&f.artifact),
        ));
        assert_eq!(job["kind"], "Job");
        assert_eq!(job["metadata"]["namespace"], NS);
        let pod = &job["spec"]["template"]["spec"];
        assert_eq!(pod["restartPolicy"], "Never");
        assert_eq!(pod["automountServiceAccountToken"], false);
        assert_eq!(pod["securityContext"]["runAsNonRoot"], true);
        assert_eq!(pod["serviceAccountName"], DEFAULT_PUBLISHER_SERVICE_ACCOUNT);
        let c = container(&job);
        assert_eq!(c["image"], IMAGE);
        assert_eq!(
            c["resources"],
            serde_json::json!({ "requests": { "memory": PUBLISH_MEMORY_REQUEST } }),
            "a request and no limit"
        );
        assert_eq!(c["securityContext"]["readOnlyRootFilesystem"], true);
        assert_eq!(c["securityContext"]["allowPrivilegeEscalation"], false);
        assert_eq!(c["securityContext"]["capabilities"]["drop"], json!(["ALL"]));
        let pvc = pod["volumes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["name"] == "artifacts")
            .expect("the build volume");
        assert_eq!(
            pvc["persistentVolumeClaim"]["claimName"],
            format!("{NAME}-build-artifacts")
        );
        assert_eq!(pvc["persistentVolumeClaim"]["readOnly"], true);
        assert_eq!(job["spec"]["activeDeadlineSeconds"], ACTIVE_DEADLINE_SECS);
        assert_eq!(job["spec"]["backoffLimit"], BACKOFF_LIMIT);
        assert_eq!(
            job["spec"]["ttlSecondsAfterFinished"],
            TTL_SECONDS_AFTER_FINISHED
        );
    }

    /// ADR-0174 as amended 2026-12-01: every Job, publish and delete, runs on
    /// a projected token. There is no access key mode, so no env var is ever
    /// read from a Secret.
    #[test]
    fn a_job_has_only_a_projected_token_and_never_reads_a_secret() {
        let f = fixture();
        for (mode, artifact) in [(Mode::Publish, Some(&f.artifact)), (Mode::Delete, None)] {
            let job = build_job(&inputs(
                mode,
                &f.image,
                &f.provider,
                &f.ec2,
                &f.publisher,
                artifact,
            ));
            let env = job["spec"]["template"]["spec"]["containers"][0]["env"]
                .as_array()
                .expect("an env");
            assert!(
                env.iter().all(|e| e.get("valueFrom").is_none()),
                "{mode:?}: no env var comes from a Secret"
            );
            assert!(
                env_of(&job, "AWS_WEB_IDENTITY_TOKEN_FILE").is_some(),
                "{mode:?}"
            );
        }
    }

    #[test]
    fn a_web_identity_job_has_only_a_projected_token_and_no_key() {
        let f = fixture();
        let job = build_job(&inputs(
            Mode::Publish,
            &f.image,
            &f.provider,
            &f.ec2,
            &f.publisher,
            Some(&f.artifact),
        ));
        let token = job["spec"]["template"]["spec"]["volumes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["name"] == TOKEN_FILE)
            .expect("a token volume");
        let source = &token["projected"]["sources"][0]["serviceAccountToken"];
        assert_eq!(source["audience"], TOKEN_AUDIENCE);
        assert_eq!(TOKEN_AUDIENCE, "sts.amazonaws.com");
        assert_eq!(
            env_of(&job, "AWS_REGION").unwrap()["value"],
            test_support::REGION
        );
        assert_eq!(
            env_of(&job, "AWS_WEB_IDENTITY_TOKEN_FILE").unwrap()["value"],
            format!("{TOKEN_MOUNT_PATH}/{TOKEN_FILE}")
        );
        assert!(env_of(&job, "AWS_ACCESS_KEY_ID").is_none());
        assert!(env_of(&job, "AWS_SECRET_ACCESS_KEY").is_none());
    }

    // ----- a static key Provider's Job (ADR-0192) -------------------------------

    /// The Job gets the session the provider minted, as literal env values,
    /// and no token: there is nothing for it to exchange.
    #[test]
    fn a_session_job_carries_the_session_in_its_env_and_no_token() {
        let f = fixture();
        let s = session();
        for mode in [Mode::Publish, Mode::Delete] {
            let job = build_job(&with_session(mode, &f, &s));
            assert_eq!(
                env_of(&job, "AWS_ACCESS_KEY_ID").unwrap()["value"],
                "ASIAEXAMPLEKEYID",
                "{mode:?}"
            );
            assert_eq!(
                env_of(&job, "AWS_SECRET_ACCESS_KEY").unwrap()["value"],
                "example-secret-access-key"
            );
            assert_eq!(
                env_of(&job, "AWS_SESSION_TOKEN").unwrap()["value"],
                "example-session-token"
            );
            assert_eq!(
                env_of(&job, "AWS_REGION").unwrap()["value"],
                test_support::REGION
            );
            assert!(env_of(&job, "AWS_WEB_IDENTITY_TOKEN_FILE").is_none());
            let volumes = job["spec"]["template"]["spec"]["volumes"]
                .as_array()
                .unwrap();
            assert!(volumes.iter().all(|v| v["name"] != TOKEN_FILE), "{mode:?}");
            let mounts = container(&job)["volumeMounts"].as_array().unwrap();
            assert!(mounts.iter().all(|m| m["name"] != TOKEN_FILE), "{mode:?}");
        }
    }

    /// Admission refuses `secretKeyRef` and Secret volumes for a provider's
    /// Job, so the session is a plain `value`, and nothing else changes.
    #[test]
    fn a_session_job_reads_no_secret_and_stays_locked_down() {
        let f = fixture();
        let s = session();
        let job = build_job(&with_session(Mode::Publish, &f, &s));
        let env = container(&job)["env"].as_array().unwrap();
        assert!(env.iter().all(|e| e.get("valueFrom").is_none()));
        assert!(job["spec"]["template"]["spec"].get("envFrom").is_none());
        assert_eq!(
            job["spec"]["template"]["spec"]["serviceAccountName"],
            DEFAULT_PUBLISHER_SERVICE_ACCOUNT
        );
        assert_eq!(
            job["spec"]["template"]["spec"]["automountServiceAccountToken"],
            false
        );
        assert_eq!(
            container(&job)["securityContext"]["readOnlyRootFilesystem"],
            true
        );
    }

    /// With a session in the environment the command does not assume a role
    /// by web identity: no `--role-arn`.
    #[test]
    fn a_session_job_passes_no_role_arn_and_a_web_identity_job_does() {
        let f = fixture();
        let s = session();
        let args = job_args(&with_session(Mode::Publish, &f, &s));
        assert!(!args.iter().any(|a| a == "--role-arn"), "{args:?}");
        assert_eq!(arg(&args, "--bucket"), Some("staging-bucket"));
        assert_eq!(arg(&args, "--role-name"), Some("vmimport"));
        let web = job_args(&inputs(
            Mode::Publish,
            &f.image,
            &f.provider,
            &f.ec2,
            &f.publisher,
            Some(&f.artifact),
        ));
        assert!(arg(&web, "--role-arn").is_some());
    }

    #[test]
    fn the_session_is_not_in_the_args_or_the_labels() {
        let f = fixture();
        let s = session();
        let job = build_job(&with_session(Mode::Publish, &f, &s));
        let args = serde_json::to_string(&container(&job)["args"]).unwrap();
        let meta = serde_json::to_string(&job["metadata"]).unwrap();
        for secret in ["example-secret-access-key", "example-session-token"] {
            assert!(!args.contains(secret) && !meta.contains(secret));
        }
    }

    #[test]
    fn a_publish_is_owned_by_the_build_and_a_delete_by_the_image_and_mounts_nothing() {
        let f = fixture();
        let publish = build_job(&inputs(
            Mode::Publish,
            &f.image,
            &f.provider,
            &f.ec2,
            &f.publisher,
            Some(&f.artifact),
        ));
        assert_eq!(
            publish["metadata"]["ownerReferences"][0]["kind"],
            "OSArtifact"
        );
        assert_eq!(
            publish["metadata"]["ownerReferences"][0]["uid"],
            ARTIFACT_UID
        );

        let delete = build_job(&inputs(
            Mode::Delete,
            &f.image,
            &f.provider,
            &f.ec2,
            &f.publisher,
            None,
        ));
        assert_eq!(delete["metadata"]["ownerReferences"][0]["kind"], "VMImage");
        assert_eq!(delete["metadata"]["ownerReferences"][0]["uid"], IMAGE_UID);
        let volumes = delete["spec"]["template"]["spec"]["volumes"]
            .as_array()
            .unwrap();
        assert!(
            volumes.iter().all(|v| v["name"] != "artifacts"),
            "a delete reads no disk"
        );
    }

    #[test]
    fn the_job_and_its_pod_are_labelled_for_the_watch() {
        let f = fixture();
        let job = build_job(&inputs(
            Mode::Publish,
            &f.image,
            &f.provider,
            &f.ec2,
            &f.publisher,
            Some(&f.artifact),
        ));
        assert_eq!(job["metadata"]["labels"][LABEL_VMIMAGE], NAME);
        assert_eq!(job["metadata"]["labels"][LABEL_COMPONENT], COMPONENT);
        assert_eq!(job["metadata"]["labels"][LABEL_MODE], "publish");
        assert_eq!(
            job["spec"]["template"]["metadata"]["labels"][LABEL_VMIMAGE],
            NAME
        );
        assert_eq!(
            job_watch_selector(),
            format!("{LABEL_COMPONENT}={COMPONENT}")
        );
    }

    // ----- state ---------------------------------------------------------------------

    fn job_with(status: Option<JobStatus>) -> Job {
        Job {
            status,
            ..Job::default()
        }
    }

    fn at(secs: i64) -> k8s_openapi::jiff::Timestamp {
        k8s_openapi::jiff::Timestamp::from_second(secs).unwrap()
    }

    fn failed(since: i64) -> JobStatus {
        JobStatus {
            conditions: Some(vec![JobCondition {
                type_: "Failed".into(),
                status: "True".into(),
                last_transition_time: Some(Time(at(since))),
                ..JobCondition::default()
            }]),
            ..JobStatus::default()
        }
    }

    #[test]
    fn a_job_is_absent_running_succeeded_or_failed_with_a_retry_clock() {
        assert_eq!(job_state(None, at(1000)), JobState::Absent);
        assert_eq!(
            job_state(Some(&job_with(None)), at(1000)),
            JobState::Running
        );
        let ok = JobStatus {
            succeeded: Some(1),
            ..JobStatus::default()
        };
        assert_eq!(
            job_state(Some(&job_with(Some(ok))), at(1000)),
            JobState::Succeeded
        );
        let just = job_with(Some(failed(1000)));
        assert_eq!(
            job_state(Some(&just), at(1000 + 10)),
            JobState::Failed { retry_due: false }
        );
        assert_eq!(
            job_state(Some(&just), at(1000 + PUBLISH_RETRY_AFTER_SECS)),
            JobState::Failed { retry_due: true }
        );
        let not_failed = JobStatus {
            conditions: Some(vec![JobCondition {
                type_: "Failed".into(),
                status: "False".into(),
                ..JobCondition::default()
            }]),
            ..JobStatus::default()
        };
        assert_eq!(
            job_state(Some(&job_with(Some(not_failed))), at(1000)),
            JobState::Running
        );
    }

    // ----- output ----------------------------------------------------------------------

    #[test]
    fn the_last_line_is_read_as_published_deleted_or_an_error() {
        assert_eq!(
            parse_output(
                r#"{"imageId":"ami-0123456789abcdef0","snapshotId":"snap-0123456789abcdef0","resumed":"Nothing"}"#
            ),
            Some(JobOutput::Published {
                image_id: "ami-0123456789abcdef0".into(),
                snapshot_id: "snap-0123456789abcdef0".into(),
                resumed: "Nothing".into(),
            })
        );
        assert_eq!(
            parse_output(r#"{"deletedImages":2,"deletedSnapshots":2}"#),
            Some(JobOutput::Deleted {
                images: 2,
                snapshots: 2
            })
        );
        assert_eq!(
            parse_output(r#"{"error":"PublishFailed","message":"the import failed"}"#),
            Some(JobOutput::Error {
                code: "PublishFailed".into(),
                message: "the import failed".into()
            })
        );
    }

    #[test]
    fn a_log_tail_or_junk_is_not_an_output() {
        assert_eq!(
            parse_output("2026-11-27T20:00:00Z INFO uploading: 10%"),
            None
        );
        assert_eq!(parse_output(""), None);
        assert_eq!(
            parse_output(r#"{"imageId":"ami-0"}"#),
            None,
            "a published line needs both IDs"
        );
    }
}
