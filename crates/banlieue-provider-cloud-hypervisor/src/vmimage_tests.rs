// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `vmimage.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use banlieue_api::banlieue::{
        BuildArtifactKind, BuildArtifactPhase, BuildArtifactStatus, OciArtifactPhase,
        OciArtifactStatus, ServedArtifactPhase, ServedArtifactStatus,
    };
    use std::path::Path;

    const REPO: &str = "registry.internal:5000/banlieue/disks";
    const HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const UID: &str = "6f1c2d3e-4a5b-4c6d-8e7f-0a1b2c3d4e5f";

    fn with_registry(c: HostConfig) -> HostConfig {
        HostConfig {
            registry: Some(crate::host_config::RegistrySection {
                repository: REPO.to_string(),
                credentials_dir: Some("/etc/banlieue/registry".into()),
                plain_http: false,
                keep_unreferenced: crate::host_config::DEFAULT_KEEP_UNREFERENCED,
            }),
            ..c
        }
    }

    fn artifact(oci: Option<OciArtifactStatus>) -> BuildArtifactStatus {
        BuildArtifactStatus {
            kind: BuildArtifactKind::CloudImage,
            phase: BuildArtifactPhase::Ready,
            os_artifact_ref: "k-build".into(),
            os_artifact_uid: None,
            pvc_ref: None,
            file: None,
            reason: None,
            message: None,
            checksum: None,
            oci_artifact: oci,
            served: None,
            first_boot_sealing_layer: false,
            prelaid_disk_size_gi_b: None,
        }
    }

    fn pushed(reference: &str) -> Option<OciArtifactStatus> {
        Some(OciArtifactStatus {
            phase: OciArtifactPhase::Ready,
            reference: Some(reference.to_string()),
            message: None,
        })
    }

    /// The shared host, with its storage classes pointed at test directories.
    fn config(fast: &Path, slow: &Path) -> HostConfig {
        let mut c = crate::test_fixtures::config();
        c.storage_classes = BTreeMap::from([
            ("fast".to_string(), fast.to_path_buf()),
            ("slow".to_string(), slow.to_path_buf()),
        ]);
        c
    }

    fn source(class: &str, kind: ImageSourceKind, reference: &str) -> ImageSource {
        ImageSource {
            provider_class: class.into(),
            kind,
            reference: reference.into(),
            import_from: None,
            checksum: None,
            microvm: None,
        }
    }

    #[test]
    fn only_our_provider_class_is_picked() {
        let sources = vec![
            source("libvirt", ImageSourceKind::BackingFile, "a.raw"),
            source(PROVIDER_CLASS, ImageSourceKind::BackingFile, "b.raw"),
        ];
        assert_eq!(find_source(&sources).unwrap().reference, "b.raw");
        assert!(find_source(&sources[..1]).is_none());
    }

    #[test]
    fn a_reference_path_means_its_file_name() {
        assert_eq!(image_file_name("/srv/x/images/kairos.raw"), "kairos.raw");
        assert_eq!(image_file_name("kairos.raw"), "kairos.raw");
    }

    /// Grounded in a real directory tree: only classes whose cache holds
    /// the file count.
    #[test]
    fn classes_holding_reads_each_class_cache() {
        let fast = tempfile::tempdir().unwrap();
        let slow = tempfile::tempdir().unwrap();
        std::fs::create_dir(fast.path().join(IMAGES_DIR)).unwrap();
        std::fs::write(fast.path().join(IMAGES_DIR).join("k.raw"), b"x").unwrap();
        let c = config(fast.path(), slow.path());
        assert_eq!(classes_holding(&c, "k.raw"), vec!["fast".to_string()]);
        assert!(classes_holding(&c, "other.raw").is_empty());
    }

    #[test]
    fn a_held_backing_file_is_ready_with_its_name_as_ref_and_no_path() {
        let c = config(Path::new("/srv/fast"), Path::new("/srv/slow"));
        let s = source(PROVIDER_CLASS, ImageSourceKind::BackingFile, "/any/k.raw");
        let row = compute_row(&c, &s, &["fast".into()]);
        assert!(row.ready);
        assert_eq!(row.resolved_ref.as_deref(), Some("k.raw"));
        assert_eq!(row.provider_name, "ch-a");
        assert_eq!(row.provider_namespace, "banlieue-system");
        assert!(
            !row.message.unwrap().contains('/'),
            "no host path in status"
        );
    }

    #[test]
    fn a_missing_file_is_not_ready_and_says_so() {
        let c = config(Path::new("/srv/fast"), Path::new("/srv/slow"));
        let s = source(PROVIDER_CLASS, ImageSourceKind::BackingFile, "k.raw");
        let row = compute_row(&c, &s, &[]);
        assert!(!row.ready);
        assert!(row.resolved_ref.is_none());
        assert_eq!(row.reason.as_deref(), Some(reasons::IMAGE_NOT_FOUND));
        assert!(!row.message.unwrap().contains('/'));
    }

    #[test]
    fn a_hidden_or_odd_file_name_is_refused() {
        let c = config(Path::new("/srv/fast"), Path::new("/srv/slow"));
        for bad in [".hidden", "a b.raw", "dir/"] {
            let s = source(PROVIDER_CLASS, ImageSourceKind::BackingFile, bad);
            let row = compute_row(&c, &s, &["fast".into()]);
            assert!(!row.ready, "{bad:?}");
            assert_eq!(row.reason.as_deref(), Some(reasons::INVALID_REFERENCE));
        }
    }

    /// Content-addressed: two `VMImage`s of the same bytes share one file.
    #[test]
    fn the_cache_file_is_named_by_digest() {
        assert_eq!(
            registry_cache_name(&format!("sha256:{HEX}")).unwrap(),
            format!("sha256-{HEX}.raw")
        );
        assert!(registry_cache_name("sha256:short").is_err());
    }

    #[test]
    fn a_url_source_without_a_host_registry_says_so() {
        let c = config(Path::new("/srv/fast"), Path::new("/srv/slow"));
        let a = artifact(pushed(&format!("{REPO}@sha256:{HEX}")));
        let err = pull_target(&c, Some(&a)).unwrap_err();
        assert_eq!(err.0, reasons::REGISTRY_NOT_CONFIGURED);
    }

    #[test]
    fn a_url_source_waits_for_the_pushed_artifact() {
        let c = with_registry(config(Path::new("/srv/fast"), Path::new("/srv/slow")));
        assert_eq!(
            pull_target(&c, None).unwrap_err().0,
            reasons::AWAITING_ARTIFACT
        );
        let pushing = artifact(Some(OciArtifactStatus {
            phase: OciArtifactPhase::Pushing,
            reference: None,
            message: None,
        }));
        assert_eq!(
            pull_target(&c, Some(&pushing)).unwrap_err().0,
            reasons::AWAITING_ARTIFACT
        );
    }

    /// Whoever can write `VMImage` status must not be able to choose what
    /// this host boots: only the host's own repository, only by digest.
    #[test]
    fn a_reference_outside_the_host_repository_is_refused() {
        let c = with_registry(config(Path::new("/srv/fast"), Path::new("/srv/slow")));
        for bad in [
            format!("evil.example.com/banlieue/disks@sha256:{HEX}"),
            format!("registry.internal:5000/other@sha256:{HEX}"),
            format!("{REPO}:latest"),
        ] {
            let a = artifact(pushed(&bad));
            assert_eq!(
                pull_target(&c, Some(&a)).unwrap_err().0,
                reasons::FOREIGN_REFERENCE,
                "{bad}"
            );
        }
    }

    #[test]
    fn a_pushed_artifact_in_the_host_repository_is_pulled_by_digest() {
        let c = with_registry(config(Path::new("/srv/fast"), Path::new("/srv/slow")));
        let a = artifact(pushed(&format!("{REPO}@sha256:{HEX}")));
        let t = pull_target(&c, Some(&a)).unwrap();
        assert_eq!(t.reference, format!("{REPO}@sha256:{HEX}"));
        assert_eq!(t.file, format!("sha256-{HEX}.raw"));
    }

    fn target() -> PullTarget {
        PullTarget {
            reference: format!("{REPO}@sha256:{HEX}"),
            file: format!("sha256-{HEX}.raw"),
        }
    }

    /// Ready only once every storage class holds it: a machine may pick
    /// any of them.
    #[test]
    fn import_rows_follow_the_cache_and_the_unit() {
        let c = with_registry(config(Path::new("/srv/fast"), Path::new("/srv/slow")));
        let t = target();

        let done = import_row(&c, &t, &["fast".into(), "slow".into()], &ImportUnit::Absent);
        assert!(done.ready);
        assert_eq!(done.resolved_ref.as_deref(), Some(t.file.as_str()));

        let partial = import_row(&c, &t, &["fast".into()], &ImportUnit::Absent);
        assert!(!partial.ready);
        assert_eq!(partial.reason.as_deref(), Some(reasons::IMPORTING));

        let running = import_row(&c, &t, &[], &ImportUnit::Running);
        assert_eq!(running.reason.as_deref(), Some(reasons::IMPORTING));

        let failed = import_row(&c, &t, &[], &ImportUnit::Failed("exit 1".into()));
        assert!(!failed.ready);
        assert_eq!(failed.reason.as_deref(), Some(reasons::IMPORT_FAILED));
        assert!(failed.message.unwrap().contains("exit 1"));
        for row in [done, running] {
            assert!(
                !row.message.unwrap_or_default().contains("/srv"),
                "no host path"
            );
        }
    }

    /// An instance of the import template, named by the VMImage's UID; the
    /// reference and cache file go in its environment file, the rest is
    /// the template's.
    #[test]
    fn the_import_unit_is_a_template_instance_with_its_target_in_the_environment() {
        let c = with_registry(config(Path::new("/srv/fast"), Path::new("/srv/slow")));
        assert_eq!(
            import_unit_name(UID).unwrap(),
            format!("banlieue-ch-import@{UID}.service")
        );
        assert!(import_unit_name("not-a-uid").is_err());

        let u = import_unit(&c, UID, &target()).unwrap();
        assert_eq!(u.name, format!("banlieue-ch-import@{UID}.service"));
        assert!(u.memory_max.is_none());
        let env = u.environment.expect("an environment file");
        assert_eq!(
            env.path,
            Path::new("/var/lib/banlieue/units").join(format!("import-{UID}.env"))
        );
        assert_eq!(
            env.path,
            import_env_file(&c, UID),
            "the file cleanup removes"
        );
        assert_eq!(
            env.render().unwrap(),
            format!("REFERENCE={REPO}@sha256:{HEX}\nFILE=sha256-{HEX}.raw\n")
        );
    }

    fn pulled(hex_digit: char) -> String {
        format!("sha256-{}.raw", hex_digit.to_string().repeat(64))
    }

    /// A VMImage as the API would return it, with this host's row.
    fn image(name: &str, resolved: Option<&str>, deleting: bool) -> VMImage {
        let mut v = serde_json::json!({
            "apiVersion": "banlieue.io/v1alpha1",
            "kind": "VMImage",
            "metadata": { "name": name },
            "spec": { "osFamily": "linux", "osDistribution": "ubuntu", "osVersion": "24.04", "architecture": "amd64", "sources": [] },
            "status": { "perProvider": [{
                "providerName": "ch-a",
                "providerNamespace": "banlieue-system",
                "ready": resolved.is_some(),
                "resolvedRef": resolved,
            }, {
                "providerName": "other-host",
                "providerNamespace": "banlieue-system",
                "ready": true,
                "resolvedRef": pulled('e'),
            }]}
        });
        if deleting {
            v["metadata"]["deletionTimestamp"] = "2026-09-27T00:00:00Z".into();
        }
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn only_digest_named_files_are_pulled_cache_entries() {
        assert!(is_pulled_cache_name(&pulled('a')));
        assert!(
            !is_pulled_cache_name("kairos.raw"),
            "admin-placed BackingFile"
        );
        assert!(!is_pulled_cache_name(&format!("{}.partial", pulled('a'))));
        assert!(!is_pulled_cache_name("sha256-abc.raw"));
    }

    /// Referenced: this host's row of every image not being deleted, and
    /// every machine's boot image. Other hosts' rows do not count.
    #[test]
    fn referenced_files_come_from_live_images_and_machines() {
        let c = config(Path::new("/srv/fast"), Path::new("/srv/slow"));
        let images = [
            image("live", Some(&pulled('a')), false),
            image("going", Some(&pulled('b')), true),
            image("pending", None, false),
        ];
        let machine = pulled('c');
        let r = referenced_files(&c, &images, [machine.as_str()]);
        assert!(r.contains(&pulled('a')));
        assert!(!r.contains(&pulled('b')), "being deleted");
        assert!(r.contains(&pulled('c')), "a machine boots from it");
        assert!(!r.contains(&pulled('e')), "another host's row");
    }

    /// Keep the newest `keep` unreferenced pulls; never touch a referenced
    /// file or an admin's file.
    #[test]
    fn eviction_keeps_the_newest_unreferenced_and_everything_referenced() {
        use std::time::{Duration, UNIX_EPOCH};
        let at = |s: u64| UNIX_EPOCH + Duration::from_secs(s);
        let entry = |name: String, t| CacheEntry {
            name,
            modified: t,
            marked: false,
        };
        let entries = vec![
            entry(pulled('1'), at(1)),
            entry(pulled('2'), at(2)),
            entry(pulled('3'), at(3)),
            entry(pulled('4'), at(4)),
            entry("kairos.raw".to_string(), at(0)),
        ];
        let referenced = std::collections::BTreeSet::from([pulled('1')]);
        let evict = eviction_candidates(&entries, &referenced, 1);
        assert_eq!(evict, vec![pulled('3'), pulled('2')]);
        assert!(eviction_candidates(&entries, &referenced, 5).is_empty());
    }

    #[test]
    fn a_release_row_is_not_ready_and_says_released() {
        let c = config(Path::new("/srv/fast"), Path::new("/srv/slow"));
        let row = release_row(&c, "removed".into());
        assert!(!row.ready);
        assert!(row.resolved_ref.is_none());
        assert_eq!(row.reason.as_deref(), Some(reasons::RELEASED));
    }

    // ========================================================================
    // ADR-0190: served artifacts, <vmimage-name>-<sha>.raw, the .pulled marker
    // ========================================================================

    const HEX_B: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

    fn with_artifacts(c: HostConfig) -> HostConfig {
        HostConfig {
            artifacts: Some(crate::host_config::ArtifactsSection {
                namespace: "banlieue-imagebuild".into(),
                pod: "banlieue-artifact-serve-0".into(),
                port: crate::host_config::DEFAULT_ARTIFACTS_PORT,
                keep_unreferenced: crate::host_config::DEFAULT_KEEP_UNREFERENCED,
            }),
            ..c
        }
    }

    fn served(phase: ServedArtifactPhase) -> ServedArtifactStatus {
        ServedArtifactStatus {
            phase,
            file: Some(format!("gw-{HEX}.raw.gz")),
            raw_sha256: Some(HEX.to_string()),
            raw_size: Some(2_086_666_240),
            compressed_sha256: Some(HEX_B.to_string()),
            compressed_size: Some(383_390_932),
            message: None,
        }
    }

    fn served_artifact(s: Option<ServedArtifactStatus>) -> BuildArtifactStatus {
        BuildArtifactStatus {
            served: s,
            ..artifact(None)
        }
    }

    /// The name is a label for people: `<vmimage-name>-<raw sha256>.raw`.
    #[test]
    fn the_cache_file_is_named_by_image_and_raw_hash() {
        assert_eq!(
            cached_image_name("egress-gateway", HEX).unwrap(),
            format!("egress-gateway-{HEX}.raw")
        );
        for bad in [
            ("a/b", HEX),
            (".hidden", HEX),
            ("has space", HEX),
            ("", HEX),
            ("gw", "short"),
            ("gw", &HEX.to_uppercase()),
        ] {
            assert!(cached_image_name(bad.0, bad.1).is_err(), "{bad:?}");
        }
    }

    /// The longest VMImage name that fits still names a cache file the plan
    /// accepts as a boot image, with room for the `.partial` suffix inside
    /// the filesystem's 255-byte file name limit; one more character is
    /// refused up front rather than failing at the first write.
    #[test]
    fn the_longest_image_name_still_makes_a_valid_cache_name() {
        let longest = "a".repeat(crate::plan::MAX_CACHED_VMIMAGE_NAME);
        let file = cached_image_name(&longest, HEX).unwrap();
        assert!(file.len() + ".partial".len() <= crate::plan::MAX_IMAGE_NAME);
        assert!(crate::plan::require_image_name(&file).is_ok());
        assert!(cached_image_name(&format!("{longest}a"), HEX).is_err());
    }

    /// Keep-per-name groups by the name before `-<64 hex>.raw`; a legacy or
    /// admin file is its own group.
    #[test]
    fn a_cache_file_belongs_to_its_image_name() {
        assert_eq!(cache_group(&format!("gw-v2-{HEX}.raw")), "gw-v2");
        assert_eq!(cache_group(&format!("sha256-{HEX}.raw")), "sha256");
        assert_eq!(cache_group("kairos.raw"), "kairos.raw");
    }

    #[test]
    fn a_served_artifact_wins_over_a_pushed_one() {
        let c = with_artifacts(with_registry(config(
            Path::new("/srv/fast"),
            Path::new("/srv/slow"),
        )));
        let a = BuildArtifactStatus {
            served: Some(served(ServedArtifactPhase::Ready)),
            ..artifact(pushed(&format!("{REPO}@sha256:{HEX}")))
        };
        let PullPlan::Served(t) = pull_plan(&c, "gw", Some(&a)).unwrap() else {
            panic!("expected the served route");
        };
        assert_eq!(t.file, format!("gw-{HEX}.raw"));
        assert_eq!(t.served_file, format!("gw-{HEX}.raw.gz"));
        assert_eq!(
            (t.raw_sha256.as_str(), t.compressed_sha256.as_str()),
            (HEX, HEX_B)
        );
        assert_eq!(
            (t.raw_size, t.compressed_size),
            (2_086_666_240, 383_390_932)
        );
    }

    /// Without `served`, the registry route is unchanged.
    #[test]
    fn without_served_the_registry_route_is_used() {
        let c = with_registry(config(Path::new("/srv/fast"), Path::new("/srv/slow")));
        let a = artifact(pushed(&format!("{REPO}@sha256:{HEX}")));
        assert!(matches!(
            pull_plan(&c, "gw", Some(&a)).unwrap(),
            PullPlan::Registry(t) if t.file == format!("sha256-{HEX}.raw")
        ));
        assert_eq!(
            pull_plan(&c, "gw", None).unwrap_err().0,
            reasons::AWAITING_ARTIFACT
        );
    }

    #[test]
    fn a_served_artifact_that_is_not_ready_waits_or_fails_visibly() {
        let c = with_artifacts(config(Path::new("/srv/fast"), Path::new("/srv/slow")));
        let publishing = served_artifact(Some(ServedArtifactStatus {
            phase: ServedArtifactPhase::Publishing,
            file: None,
            raw_sha256: None,
            raw_size: None,
            compressed_sha256: None,
            compressed_size: None,
            message: None,
        }));
        assert_eq!(
            pull_plan(&c, "gw", Some(&publishing)).unwrap_err().0,
            reasons::AWAITING_ARTIFACT
        );
        let failed = served_artifact(Some(ServedArtifactStatus {
            phase: ServedArtifactPhase::Failed,
            message: Some("store full".into()),
            ..served(ServedArtifactPhase::Failed)
        }));
        let (reason, message) = pull_plan(&c, "gw", Some(&failed)).unwrap_err();
        assert_eq!(reason, reasons::ARTIFACT_PUBLISH_FAILED);
        assert!(message.contains("store full"), "{message}");
    }

    #[test]
    fn a_served_artifact_needs_the_artifacts_section() {
        let c = config(Path::new("/srv/fast"), Path::new("/srv/slow"));
        let a = served_artifact(Some(served(ServedArtifactPhase::Ready)));
        assert_eq!(
            pull_plan(&c, "gw", Some(&a)).unwrap_err().0,
            reasons::ARTIFACTS_NOT_CONFIGURED
        );
    }

    /// Status is written in the cluster: nothing in it may choose a path,
    /// another file type or a malformed hash on this host.
    #[test]
    fn a_malformed_served_artifact_is_refused() {
        let c = with_artifacts(config(Path::new("/srv/fast"), Path::new("/srv/slow")));
        let bad = |edit: &dyn Fn(&mut ServedArtifactStatus)| {
            let mut s = served(ServedArtifactPhase::Ready);
            edit(&mut s);
            pull_plan(&c, "gw", Some(&served_artifact(Some(s))))
                .unwrap_err()
                .0
        };
        for reason in [
            bad(&|s| s.file = Some("../etc/passwd.raw.gz".into())),
            bad(&|s| s.file = Some("dir/x.raw.gz".into())),
            bad(&|s| s.file = Some("x.raw".into())),
            bad(&|s| s.raw_sha256 = Some("short".into())),
            bad(&|s| s.compressed_sha256 = Some(HEX.to_uppercase())),
            bad(&|s| s.raw_sha256 = None),
            bad(&|s| s.raw_size = Some(0)),
            bad(&|s| s.compressed_size = None),
        ] {
            assert_eq!(reason, reasons::INVALID_ARTIFACT);
        }
    }

    #[test]
    fn the_served_import_unit_carries_its_target_in_the_environment() {
        let c = with_artifacts(config(Path::new("/srv/fast"), Path::new("/srv/slow")));
        let a = served_artifact(Some(served(ServedArtifactPhase::Ready)));
        let PullPlan::Served(t) = pull_plan(&c, "gw", Some(&a)).unwrap() else {
            panic!("served");
        };
        let u = import_unit_served(&c, UID, &t).unwrap();
        assert_eq!(u.name, format!("banlieue-ch-import@{UID}.service"));
        let env = u
            .environment
            .expect("an environment file")
            .render()
            .unwrap();
        for line in [
            format!("FILE=gw-{HEX}.raw"),
            format!("SERVED_FILE=gw-{HEX}.raw.gz"),
            "VMIMAGE_NAME=gw".to_string(),
            format!("VMIMAGE_UID={UID}"),
            format!("RAW_DIGEST={HEX}"),
            format!("COMPRESSED_DIGEST={HEX_B}"),
            "RAW_SIZE=2086666240".to_string(),
            "COMPRESSED_SIZE=383390932".to_string(),
        ] {
            assert!(env.lines().any(|l| l == line), "missing {line} in {env}");
        }
        assert!(!env.contains("REFERENCE"), "no registry reference: {env}");
    }

    /// A served row is ready only once every class holds it, like the
    /// registry route, and never shows a host path.
    #[test]
    fn a_served_import_row_follows_the_cache_and_the_unit() {
        let c = with_artifacts(config(Path::new("/srv/fast"), Path::new("/srv/slow")));
        let a = served_artifact(Some(served(ServedArtifactPhase::Ready)));
        let PullPlan::Served(t) = pull_plan(&c, "gw", Some(&a)).unwrap() else {
            panic!("served");
        };
        let done = served_import_row(&c, &t, &["fast".into(), "slow".into()], &ImportUnit::Absent);
        assert!(done.ready);
        assert_eq!(done.resolved_ref.as_deref(), Some(t.file.as_str()));
        let running = served_import_row(&c, &t, &[], &ImportUnit::Running);
        assert_eq!(running.reason.as_deref(), Some(reasons::IMPORTING));
        let failed = served_import_row(&c, &t, &[], &ImportUnit::Failed("exit 1".into()));
        assert_eq!(failed.reason.as_deref(), Some(reasons::IMPORT_FAILED));
        assert!(!failed.message.unwrap().contains("/srv"));
    }

    fn marker() -> PulledMarker {
        PulledMarker {
            vmimage_uid: UID.to_string(),
            raw_sha256: HEX.to_string(),
            compressed_sha256: HEX_B.to_string(),
        }
    }

    #[test]
    fn the_marker_sits_beside_its_file_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(format!("gw-{HEX}.raw"));
        assert_eq!(
            marker_path(&file),
            dir.path().join(format!("gw-{HEX}.raw.pulled"))
        );
        write_marker(&file, &marker()).unwrap();
        assert_eq!(read_marker(&file).unwrap(), marker());
        assert!(read_marker(&dir.path().join("none.raw")).is_none());
    }

    /// The core safety rule: a file is evictable only if banlieue marked it
    /// (or it is a legacy digest-named pull); a lookalike an admin placed is
    /// never touched.
    #[test]
    fn only_marked_or_legacy_files_are_pulled() {
        let dir = tempfile::tempdir().unwrap();
        let marked = format!("gw-{HEX}.raw");
        let lookalike = format!("admin-{HEX_B}.raw");
        for f in [&marked, &lookalike, &pulled('a')] {
            std::fs::write(dir.path().join(f), b"x").unwrap();
        }
        write_marker(&dir.path().join(&marked), &marker()).unwrap();
        assert!(is_pulled(dir.path(), &marked));
        assert!(is_pulled(dir.path(), &pulled('a')), "legacy name");
        assert!(!is_pulled(dir.path(), &lookalike), "admin lookalike");
        assert!(!is_pulled(dir.path(), "kairos.raw"));
        assert!(!is_pulled(dir.path(), &format!("{marked}.pulled")));
    }

    #[test]
    fn cache_entries_list_only_pulled_files_with_their_marker_flag() {
        let fast = tempfile::tempdir().unwrap();
        let slow = tempfile::tempdir().unwrap();
        let images = fast.path().join(IMAGES_DIR);
        std::fs::create_dir(&images).unwrap();
        let marked = format!("gw-{HEX}.raw");
        for f in [marked.as_str(), "kairos.raw", &format!("admin-{HEX_B}.raw")] {
            std::fs::write(images.join(f), b"x").unwrap();
        }
        std::fs::write(images.join(pulled('a')), b"x").unwrap();
        write_marker(&images.join(&marked), &marker()).unwrap();
        let c = config(fast.path(), slow.path());
        let names: Vec<String> = cache_entries(&c).into_iter().map(|e| e.name).collect();
        assert_eq!(names, vec![marked, pulled('a')]);
    }

    /// `keep_unreferenced` counts per image name, so a rollback target
    /// survives for each image rather than for the fleet.
    #[test]
    fn eviction_keeps_the_newest_unreferenced_per_image_name() {
        use std::time::{Duration, UNIX_EPOCH};
        let at = |s: u64| UNIX_EPOCH + Duration::from_secs(s);
        let named = |image: &str, digit: char, t| CacheEntry {
            name: format!("{image}-{}.raw", digit.to_string().repeat(64)),
            modified: at(t),
            marked: true,
        };
        let entries = vec![
            named("gw", '1', 1),
            named("gw", '2', 2),
            named("gw", '3', 3),
            named("sb", '4', 4),
            named("sb", '5', 5),
        ];
        let evict = eviction_candidates(&entries, &std::collections::BTreeSet::new(), 1);
        let want =
            |image: &str, digit: char| format!("{image}-{}.raw", digit.to_string().repeat(64));
        assert_eq!(
            evict,
            vec![want("gw", '2'), want("gw", '1'), want("sb", '4')]
        );
    }

    /// Releasing removes the file and its marker from every class, and
    /// nothing else.
    #[test]
    fn removing_a_pulled_file_removes_its_marker_too() {
        let fast = tempfile::tempdir().unwrap();
        let slow = tempfile::tempdir().unwrap();
        let c = config(fast.path(), slow.path());
        let name = format!("gw-{HEX}.raw");
        for dir in [fast.path(), slow.path()] {
            let images = dir.join(IMAGES_DIR);
            std::fs::create_dir(&images).unwrap();
            std::fs::write(images.join(&name), b"x").unwrap();
            std::fs::write(images.join("kairos.raw"), b"x").unwrap();
            write_marker(&images.join(&name), &marker()).unwrap();
        }
        remove_from_caches(&c, &name).unwrap();
        for dir in [fast.path(), slow.path()] {
            let images = dir.join(IMAGES_DIR);
            assert!(!images.join(&name).exists());
            assert!(!marker_path(&images.join(&name)).exists());
            assert!(images.join("kairos.raw").exists(), "admin file untouched");
        }
    }

    /// Two VMImages with the same raw hash share bytes: the second name is
    /// satisfied from the first's file.
    #[test]
    fn a_pulled_file_with_the_same_raw_hash_is_found_under_another_name() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join(format!("gw-{HEX}.raw"));
        let lookalike = dir.path().join(format!("admin-{HEX_B}.raw"));
        std::fs::write(&first, b"x").unwrap();
        std::fs::write(&lookalike, b"x").unwrap();
        write_marker(&first, &marker()).unwrap();
        let dirs = vec![dir.path().to_path_buf()];
        assert_eq!(same_content_file(&dirs, HEX), Some(first));
        assert_eq!(same_content_file(&dirs, HEX_B), None, "unmarked lookalike");
    }
}
