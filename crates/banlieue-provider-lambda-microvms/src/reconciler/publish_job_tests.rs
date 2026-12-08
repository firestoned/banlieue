// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `publish_job.rs`: the manifest, name, state and output of
//! the Lambda MicroVM image Job, all pure, against the phase E contract.

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use banlieue_api::banlieue::{
        Architecture, LambdaMicrovmImage, LambdaMicrovmsPublisher, MicrovmBuildSpec, MicrovmHooks,
        VMImage,
    };
    use k8s_openapi::api::batch::v1::{Job, JobCondition, JobStatus};
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
    use serde_json::{Value, json};

    use super::super::*;
    use crate::test_support;

    const NS: &str = "banlieue-imagebuild";
    const IMAGE: &str = "registry.example.com/banlieue:dev";
    const IMAGE_UID: &str = "f82c24e2-1171-4b5e-ac9a-366979a48974";
    const NAME: &str = "sandbox-agent";
    const DIGEST: &str = "sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
    const URL: &str = "https://bar.foo.io/contexts/agent.zip";
    const ARN: &str = "arn:aws:lambda:ca-central-1:111122223333:microvm-image:lmvm-agent-2048";
    const PUBLISHER_ROLE: &str = "arn:aws:iam::111122223333:role/banlieue-publisher";
    const BUILD_ROLE: &str = "arn:aws:iam::111122223333:role/banlieue-build";
    const BUCKET: &str = "staging-bucket";

    fn vmimage() -> VMImage {
        serde_json::from_value(json!({
            "apiVersion": "banlieue.io/v1alpha1",
            "kind": "VMImage",
            "metadata": { "name": NAME, "uid": IMAGE_UID },
            "spec": {
                "osFamily": "linux", "osDistribution": "amazonlinux", "osVersion": "2023",
                "architecture": "arm64", "guestAgent": "none",
                "sources": [{ "providerClass": "lambda-microvms", "kind": "BuildContext",
                              "ref": URL, "checksum": DIGEST,
                              "microvm": { "baseImage": "al2023-1", "baseImageVersion": "4.2",
                                           "port": 8080 } }],
            },
        }))
        .expect("a VMImage")
    }

    fn publisher() -> LambdaMicrovmsPublisher {
        LambdaMicrovmsPublisher {
            role_arn: PUBLISHER_ROLE.into(),
            staging_bucket: BUCKET.into(),
            build_role_arn: BUILD_ROLE.into(),
        }
    }

    fn microvm() -> MicrovmBuildSpec {
        MicrovmBuildSpec {
            base_image: "al2023-1".into(),
            base_image_version: "4.2".into(),
            port: 8080,
            hooks: MicrovmHooks {
                run: true,
                suspend: false,
                resume: true,
                terminate: false,
            },
            ready_timeout_seconds: Some(120),
        }
    }

    fn request() -> PublishRequest {
        PublishRequest {
            source: ContextSource::Url(URL.into()),
            checksum: DIGEST.into(),
            microvm: microvm(),
            architecture: Architecture::Arm64,
            sizes: vec![2048, 4096],
        }
    }

    fn manifest(work: &Work) -> (Value, Vec<String>) {
        let image = vmimage();
        let provider = test_support::provider(test_support::capabilities());
        let mut connection = test_support::lmvm();
        connection.extra_tags = BTreeMap::from([("cost-centre".to_string(), "42".to_string())]);
        let publisher = publisher();
        let inputs = JobInputs {
            job_name: "j",
            namespace: NS,
            image: IMAGE,
            service_account: DEFAULT_PUBLISHER_SERVICE_ACCOUNT,
            vmimage: &image,
            provider: &provider,
            connection: &connection,
            publisher: &publisher,
            work,
            tolerations: &[],
        };
        (build_job(&inputs), job_args(&inputs))
    }

    /// The value after each `--name`, in order.
    fn values(args: &[String], name: &str) -> Vec<String> {
        let flag = format!("--{name}");
        args.windows(2)
            .filter(|w| w[0] == flag)
            .map(|w| w[1].clone())
            .collect()
    }

    fn one(args: &[String], name: &str) -> String {
        let v = values(args, name);
        assert_eq!(v.len(), 1, "--{name} in {args:?}");
        v[0].clone()
    }

    #[test]
    fn a_publish_job_passes_every_contract_flag() {
        let (_, args) = manifest(&Work::Publish(request()));
        assert_eq!(&args[..3], ["provider", "lambda-microvms", "publish-image"]);
        assert_eq!(one(&args, "mode"), "publish");
        assert_eq!(one(&args, "region"), test_support::REGION);
        assert_eq!(one(&args, "role-arn"), PUBLISHER_ROLE);
        assert_eq!(one(&args, "provider"), test_support::PROVIDER);
        assert_eq!(one(&args, "provider-namespace"), test_support::HOME);
        assert_eq!(one(&args, "vmimage"), NAME);
        assert_eq!(one(&args, "vmimage-uid"), IMAGE_UID);
        assert_eq!(one(&args, "source-url"), URL);
        assert!(values(&args, "source-oci").is_empty());
        assert_eq!(one(&args, "checksum"), DIGEST);
        assert_eq!(one(&args, "staging-bucket"), BUCKET);
        assert_eq!(one(&args, "build-role-arn"), BUILD_ROLE);
        assert!(values(&args, "kms-key-arn").is_empty());
        assert!(values(&args, "sts-endpoint").is_empty());
        assert_eq!(one(&args, "architecture"), "arm64");
        assert_eq!(one(&args, "base-image"), "al2023-1");
        assert_eq!(one(&args, "base-image-version"), "4.2");
        assert_eq!(one(&args, "port"), "8080");
        assert_eq!(values(&args, "hook"), ["run", "resume"]);
        assert_eq!(one(&args, "ready-timeout-seconds"), "120");
        assert_eq!(values(&args, "size"), ["2048", "4096"]);
        assert_eq!(values(&args, "extra-tag"), ["cost-centre=42"]);
        assert!(values(&args, "image-arn").is_empty());
    }

    #[test]
    fn an_oci_context_is_passed_by_digest() {
        let reference = format!("ghcr.io/firestoned/agent@{DIGEST}");
        let mut r = request();
        r.source = ContextSource::Oci(reference.clone());
        let (_, args) = manifest(&Work::Publish(r));
        assert_eq!(one(&args, "source-oci"), reference);
        assert!(values(&args, "source-url").is_empty());
    }

    #[test]
    fn a_prune_job_keeps_the_named_versions_only() {
        let (_, args) = manifest(&Work::Prune {
            image_arn: ARN.into(),
            keep: vec!["2.0".into(), "3.0".into()],
        });
        assert_eq!(one(&args, "mode"), "prune");
        assert_eq!(one(&args, "image-arn"), ARN);
        assert_eq!(values(&args, "keep-version"), ["2.0", "3.0"]);
        assert_eq!(one(&args, "vmimage-uid"), IMAGE_UID);
        assert!(values(&args, "size").is_empty());
        assert!(values(&args, "vmimage").is_empty());
    }

    #[test]
    fn a_delete_job_names_every_image() {
        let other = ARN.replace("2048", "4096");
        let (_, args) = manifest(&Work::Delete {
            image_arns: vec![ARN.into(), other.clone()],
        });
        assert_eq!(one(&args, "mode"), "delete");
        assert_eq!(values(&args, "image-arn"), [ARN.to_string(), other]);
        assert_eq!(one(&args, "vmimage-uid"), IMAGE_UID);
        assert!(values(&args, "checksum").is_empty());
    }

    #[test]
    fn the_pod_is_locked_down_and_mounts_only_scratch_and_the_token() {
        let (job, _) = manifest(&Work::Publish(request()));
        let pod = &job["spec"]["template"]["spec"];
        assert_eq!(pod["serviceAccountName"], DEFAULT_PUBLISHER_SERVICE_ACCOUNT);
        assert_eq!(pod["automountServiceAccountToken"], false);
        assert_eq!(pod["securityContext"]["runAsNonRoot"], true);
        let c = &pod["containers"][0];
        assert_eq!(c["terminationMessagePolicy"], "FallbackToLogsOnError");
        assert_eq!(c["securityContext"]["allowPrivilegeEscalation"], false);
        assert_eq!(c["securityContext"]["readOnlyRootFilesystem"], true);
        let volumes = pod["volumes"].as_array().expect("volumes");
        assert_eq!(volumes.len(), 2);
        assert!(volumes.iter().all(|v| {
            v.get("emptyDir").is_some()
                || v["projected"]["sources"][0]
                    .get("serviceAccountToken")
                    .is_some()
        }));
        let token = &volumes[1]["projected"]["sources"][0]["serviceAccountToken"];
        assert_eq!(token["audience"], TOKEN_AUDIENCE);
        let env = c["env"].as_array().expect("env");
        assert!(env.iter().all(|e| e.get("valueFrom").is_none()));
        assert!(
            env.iter()
                .any(|e| e["name"] == "AWS_WEB_IDENTITY_TOKEN_FILE"
                    && e["value"] == format!("{TOKEN_MOUNT_PATH}/{TOKEN_FILE}"))
        );
        assert_eq!(job["metadata"]["namespace"], NS);
    }

    #[test]
    fn every_job_is_owned_by_its_vmimage_and_labelled_for_the_watch() {
        for work in [
            Work::Publish(request()),
            Work::Delete {
                image_arns: vec![ARN.into()],
            },
        ] {
            let (job, _) = manifest(&work);
            let owner = &job["metadata"]["ownerReferences"][0];
            assert_eq!(owner["kind"], "VMImage");
            assert_eq!(owner["uid"], IMAGE_UID);
            let labels = &job["metadata"]["labels"];
            assert_eq!(labels[LABEL_VMIMAGE], NAME);
            assert_eq!(labels[LABEL_COMPONENT], COMPONENT);
            assert_eq!(labels[LABEL_MODE], work.mode().as_str());
        }
        assert_eq!(
            job_watch_selector(),
            "app.kubernetes.io/component=lambda-microvms-publish"
        );
    }

    #[test]
    fn a_different_request_is_a_different_job() {
        let provider = test_support::provider(test_support::capabilities());
        let base = request();
        let name =
            |r: &PublishRequest| job_name(Mode::Publish, &provider, NAME, &r.discriminator());
        assert_eq!(name(&base), name(&request()));
        let mut digest = request();
        digest.checksum = DIGEST.replace("9f", "00");
        let mut sizes = request();
        sizes.sizes = vec![2048];
        let mut base_version = request();
        base_version.microvm.base_image_version = "4.3".into();
        for other in [digest, sizes, base_version] {
            assert_ne!(name(&base), name(&other));
        }
        assert_ne!(
            job_name(Mode::Publish, &provider, NAME, "x"),
            job_name(Mode::Delete, &provider, NAME, "x")
        );
        assert!(name(&base).len() <= 63);
    }

    #[test]
    fn the_discriminator_separates_its_parts() {
        assert_ne!(discriminator(&["ab", "c"]), discriminator(&["a", "bc"]));
        assert_eq!(discriminator(&["a"]).len(), 16);
    }

    fn job(status: Option<JobStatus>) -> Job {
        Job {
            status,
            ..Job::default()
        }
    }

    #[test]
    fn job_state_reads_absent_running_succeeded_and_failed() {
        let now = k8s_openapi::jiff::Timestamp::from_second(10_000).expect("ts");
        assert_eq!(job_state(None, now), JobState::Absent);
        assert_eq!(job_state(Some(&job(None)), now), JobState::Running);
        let done = job(Some(JobStatus {
            succeeded: Some(1),
            ..JobStatus::default()
        }));
        assert_eq!(job_state(Some(&done), now), JobState::Succeeded);
        let failed_at = |secs: i64| {
            job(Some(JobStatus {
                conditions: Some(vec![JobCondition {
                    type_: "Failed".into(),
                    status: "True".into(),
                    last_transition_time: Some(Time(
                        k8s_openapi::jiff::Timestamp::from_second(secs).expect("ts"),
                    )),
                    ..JobCondition::default()
                }]),
                ..JobStatus::default()
            }))
        };
        assert_eq!(
            job_state(Some(&failed_at(10_000 - 60)), now),
            JobState::Failed { retry_due: false }
        );
        assert_eq!(
            job_state(Some(&failed_at(10_000 - PUBLISH_RETRY_AFTER_SECS)), now),
            JobState::Failed { retry_due: true }
        );
        assert!(JobState::Succeeded.is_finished());
        assert!(!JobState::Running.is_finished());
    }

    #[test]
    fn parse_output_reads_the_three_contract_shapes() {
        let published = format!(
            "building...\n{{\"images\":[{{\"size\":2048,\"imageArn\":\"{ARN}\",\"version\":\"1.0\",\"sourceDigest\":\"{DIGEST}\",\"baseVersion\":\"4.2\"}}]}}\n"
        );
        assert_eq!(
            parse_output(&published),
            Some(JobOutput::Published(LambdaMicrovmImages {
                images: vec![LambdaMicrovmImage {
                    size: 2048,
                    image_arn: ARN.into(),
                    version: "1.0".into(),
                    source_digest: Some(DIGEST.into()),
                    base_version: Some("4.2".into()),
                }],
            }))
        );
        assert_eq!(
            parse_output(r#"{"deletedVersions":3,"deletedImages":1}"#),
            Some(JobOutput::Removed {
                versions: 3,
                images: 1
            })
        );
        assert_eq!(
            parse_output(r#"{"error":"BuildFailed","message":"the /ready hook timed out"}"#),
            Some(JobOutput::Error {
                code: "BuildFailed".into(),
                message: "the /ready hook timed out".into()
            })
        );
    }

    #[test]
    fn parse_output_refuses_a_log_tail_and_empty_objects() {
        assert_eq!(parse_output("panic: something"), None);
        assert_eq!(parse_output(""), None);
        assert_eq!(parse_output("{}"), None);
        assert_eq!(parse_output(r#"{"images":"x"}"#), None);
    }

    #[test]
    fn every_contract_error_code_is_known() {
        assert_eq!(error_codes::ALL.len(), 11);
        assert!(error_codes::ALL.contains(&"NotOwned"));
    }

    #[test]
    fn hook_names_follow_the_build_spec() {
        let mut spec = microvm();
        assert_eq!(hook_names(&spec), ["run", "resume"]);
        spec.hooks = MicrovmHooks::default();
        assert!(hook_names(&spec).is_empty());
        assert_eq!(architecture_flag(&Architecture::Amd64), "amd64");
    }
}
