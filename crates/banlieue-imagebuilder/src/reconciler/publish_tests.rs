// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `publish.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use banlieue_api::banlieue::{
        BuildArtifactKind, BuildArtifactPhase, ImageSource, ImageSourceKind,
    };
    use banlieue_api::common::LocalObjectReference;
    use k8s_openapi::api::batch::v1::JobStatus;

    const UID: &str = "0b7c5f0e-2f4a-4c1e-9d59-5f3f2a1c8e11";
    const VMIMAGE: &str = "egress-gateway";
    const IMAGE: &str = "ghcr.io/firestoned/banlieue:v0.1.0";
    const CLAIM: &str = "banlieue-artifact-store";
    const RAW_HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const GZ_HEX: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

    fn source(class: &str, kind: ImageSourceKind) -> ImageSource {
        ImageSource {
            provider_class: class.to_string(),
            kind,
            reference: "kairos".to_string(),
            import_from: Some("quay.io/kairos/ubuntu:24.04".to_string()),
            checksum: None,
            microvm: None,
        }
    }

    fn artifact() -> BuildArtifactStatus {
        BuildArtifactStatus {
            kind: BuildArtifactKind::CloudImage,
            phase: BuildArtifactPhase::Ready,
            os_artifact_ref: "kairos-build".to_string(),
            os_artifact_uid: Some(UID.to_string()),
            pvc_ref: Some(LocalObjectReference {
                name: "kairos-build-artifacts".to_string(),
            }),
            file: Some("kairos-build.raw".to_string()),
            reason: None,
            message: None,
            checksum: Some(format!("sha256:{RAW_HEX}")),
            oci_artifact: None,
            served: None,
            first_boot_sealing_layer: false,
            prelaid_disk_size_gi_b: None,
        }
    }

    fn published_file() -> String {
        format!("{VMIMAGE}-{RAW_HEX}.raw.gz")
    }

    fn message() -> String {
        serde_json::json!({
            "file": published_file(),
            "rawSha256": RAW_HEX,
            "rawSize": 2_086_666_240_u64,
            "compressedSha256": GZ_HEX,
            "compressedSize": 383_390_932_u64,
        })
        .to_string()
    }

    fn job(succeeded: i32, failed: i32) -> Job {
        Job {
            status: Some(JobStatus {
                succeeded: Some(succeeded),
                failed: Some(failed),
                ..JobStatus::default()
            }),
            ..Job::default()
        }
    }

    fn inputs<'a>(artifact: &'a BuildArtifactStatus, keep: &'a [String]) -> PublishJobInputs<'a> {
        PublishJobInputs {
            job_name: "kairos-build-publish",
            namespace: "banlieue-imagebuild",
            vmimage: VMIMAGE,
            store_claim: CLAIM,
            artifact,
            os_artifact_uid: UID,
            image: IMAGE,
            keep,
            tolerations: &[],
        }
    }

    // ---- when to publish ----

    /// Only with a claim configured, and only for a host-resident source:
    /// every other install is unchanged.
    #[test]
    fn publish_needs_a_claim_and_a_cloud_hypervisor_url_source() {
        let ch = [source("cloud-hypervisor", ImageSourceKind::Url)];
        assert!(needs_publish(&ch, Some(CLAIM)));
        assert!(!needs_publish(&ch, None));
        assert!(!needs_publish(&ch, Some("")));
        let other = [
            source("vsphere", ImageSourceKind::Url),
            source("cloud-hypervisor", ImageSourceKind::BackingFile),
        ];
        assert!(!needs_publish(&other, Some(CLAIM)));
    }

    #[test]
    fn the_job_name_is_deterministic_and_bounded() {
        assert_eq!(publish_job_name("kairos-build"), "kairos-build-publish");
        let long = "x".repeat(300);
        assert!(publish_job_name(&long).len() <= 63);
        assert_eq!(publish_job_name(&long), publish_job_name(&long));
    }

    // ---- the Job ----

    #[test]
    fn the_job_mounts_the_artifacts_read_only_and_the_store_read_write() {
        let a = artifact();
        let job = build_publish_job(&inputs(&a, &[]));
        let spec = &job["spec"]["template"]["spec"];
        let volumes = spec["volumes"].as_array().expect("volumes");
        let claim = |name: &str| {
            volumes.iter().find(|v| v["name"] == name).expect(name)["persistentVolumeClaim"].clone()
        };
        assert_eq!(
            claim("artifacts"),
            serde_json::json!({ "claimName": "kairos-build-artifacts", "readOnly": true })
        );
        assert_eq!(claim("store"), serde_json::json!({ "claimName": CLAIM }));
        let mounts = spec["containers"][0]["volumeMounts"].as_array().expect("m");
        let ro = |name: &str| {
            mounts.iter().find(|m| m["name"] == name).expect(name)["readOnly"]
                .as_bool()
                .unwrap_or(false)
        };
        assert!(ro("artifacts"));
        assert!(!ro("store"));
    }

    #[test]
    fn the_job_is_hardened_and_owned_by_the_os_artifact() {
        let a = artifact();
        let job = build_publish_job(&inputs(&a, &[]));
        let spec = &job["spec"]["template"]["spec"];
        assert_eq!(spec["automountServiceAccountToken"], false);
        assert_eq!(spec["securityContext"]["runAsNonRoot"], true);
        assert_eq!(
            spec["securityContext"]["seccompProfile"]["type"],
            "RuntimeDefault"
        );
        let sc = &spec["containers"][0]["securityContext"];
        assert_eq!(sc["allowPrivilegeEscalation"], false);
        assert_eq!(sc["readOnlyRootFilesystem"], true);
        assert_eq!(sc["capabilities"]["drop"], serde_json::json!(["ALL"]));
        assert_eq!(spec["containers"][0]["image"], IMAGE);
        assert_eq!(job["metadata"]["ownerReferences"][0]["uid"], UID);
        assert_eq!(job["metadata"]["labels"]["banlieue.io/vmimage"], VMIMAGE);
        assert!(job["spec"].get("ttlSecondsAfterFinished").is_none());
    }

    /// The Job gets the store group so a non-root user can write to a
    /// shared volume.
    #[test]
    fn the_job_sets_an_fs_group_for_the_store() {
        let a = artifact();
        let job = build_publish_job(&inputs(&a, &[]));
        assert!(job["spec"]["template"]["spec"]["securityContext"]["fsGroup"].is_number());
    }

    #[test]
    fn the_job_args_carry_the_file_the_hash_and_what_to_keep() {
        let a = artifact();
        let keep = vec!["a-1.raw.gz".to_string(), "b-2.raw.gz".to_string()];
        let job = build_publish_job(&inputs(&a, &keep));
        let args: Vec<&str> = job["spec"]["template"]["spec"]["containers"][0]["args"]
            .as_array()
            .expect("args")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(&args[..2], ["imagebuilder", "publish"]);
        let after = |flag: &str| {
            args.iter()
                .position(|a| *a == flag)
                .and_then(|i| args.get(i + 1))
                .copied()
        };
        assert_eq!(after("--source"), Some("/artifacts/kairos-build.raw"));
        assert_eq!(after("--store-dir"), Some("/store"));
        assert_eq!(after("--vmimage"), Some(VMIMAGE));
        assert_eq!(
            after("--expect-sha256"),
            Some(format!("sha256:{RAW_HEX}").as_str())
        );
        let kept: Vec<&&str> = args
            .iter()
            .enumerate()
            .filter(|(i, _)| *i > 0 && args[i - 1] == "--keep")
            .map(|(_, a)| a)
            .collect();
        assert_eq!(kept, [&"a-1.raw.gz", &"b-2.raw.gz"]);
    }

    // ---- reading the result ----

    #[test]
    fn a_good_result_is_accepted() {
        let p = parse_published(&message(), VMIMAGE, &artifact()).expect("ok");
        assert_eq!(p.file, published_file());
        assert_eq!(p.raw_sha256, RAW_HEX);
    }

    /// The controller trusts nothing the pod says that it can check: the
    /// name must be exactly what the build's hash implies, a plain name.
    #[test]
    fn a_result_that_disagrees_with_the_build_is_refused() {
        let a = artifact();
        let good: serde_json::Value = serde_json::from_str(&message()).unwrap();
        let bad = |key: &str, value: serde_json::Value| {
            let mut v = good.clone();
            v[key] = value;
            parse_published(&v.to_string(), VMIMAGE, &a)
        };
        assert!(bad("file", "../escape.raw.gz".into()).is_err());
        assert!(bad("file", "other-name.raw.gz".into()).is_err());
        assert!(bad("rawSha256", "0".repeat(64).into()).is_err());
        assert!(bad("compressedSha256", "xyz".into()).is_err());
        assert!(bad("compressedSize", 0.into()).is_err());
        assert!(bad("rawSize", 0.into()).is_err());
        assert!(parse_published("not json", VMIMAGE, &a).is_err());
        assert!(parse_published(&message(), "another-image", &a).is_err());
    }

    #[test]
    fn a_build_without_a_checksum_cannot_be_published() {
        let mut a = artifact();
        a.checksum = None;
        assert!(parse_published(&message(), VMIMAGE, &a).is_err());
    }

    // ---- status ----

    #[test]
    fn a_running_job_is_publishing() {
        let s = served_status(VMIMAGE, &artifact(), &job(0, 0), None);
        assert_eq!(s.phase, ServedArtifactPhase::Publishing);
        assert!(s.file.is_none());
    }

    #[test]
    fn a_failed_job_is_failed() {
        let s = served_status(VMIMAGE, &artifact(), &job(0, 1), None);
        assert_eq!(s.phase, ServedArtifactPhase::Failed);
        assert!(s.message.is_some());
    }

    #[test]
    fn a_succeeded_job_with_a_good_result_is_ready_with_every_field() {
        let m = message();
        let s = served_status(VMIMAGE, &artifact(), &job(1, 0), Some(&m));
        assert_eq!(s.phase, ServedArtifactPhase::Ready);
        assert_eq!(s.file.as_deref(), Some(published_file().as_str()));
        assert_eq!(s.raw_sha256.as_deref(), Some(RAW_HEX));
        assert_eq!(s.raw_size, Some(2_086_666_240));
        assert_eq!(s.compressed_sha256.as_deref(), Some(GZ_HEX));
        assert_eq!(s.compressed_size, Some(383_390_932));
        assert!(s.message.is_none());
    }

    #[test]
    fn a_succeeded_job_with_a_bad_result_is_failed_not_ready() {
        let s = served_status(VMIMAGE, &artifact(), &job(1, 0), Some("{\"file\":\"x\"}"));
        assert_eq!(s.phase, ServedArtifactPhase::Failed);
        assert!(s.file.is_none());
    }

    /// Succeeded with no readable result yet: still publishing (the
    /// reconciler deletes the Job to rerun it when the pod is gone).
    #[test]
    fn a_succeeded_job_without_a_result_is_still_publishing() {
        let s = served_status(VMIMAGE, &artifact(), &job(1, 0), None);
        assert_eq!(s.phase, ServedArtifactPhase::Publishing);
    }

    // ---- what the store keeps ----

    #[test]
    fn kept_files_lists_every_named_file_once_sorted() {
        let served = |file: Option<&str>| ServedArtifactStatus {
            phase: ServedArtifactPhase::Ready,
            file: file.map(str::to_string),
            raw_sha256: None,
            raw_size: None,
            compressed_sha256: None,
            compressed_size: None,
            message: None,
        };
        let all = [
            served(Some("b.raw.gz")),
            served(None),
            served(Some("a.raw.gz")),
            served(Some("b.raw.gz")),
        ];
        assert_eq!(
            kept_files(all.iter()),
            vec!["a.raw.gz".to_string(), "b.raw.gz".to_string()]
        );
    }
}
