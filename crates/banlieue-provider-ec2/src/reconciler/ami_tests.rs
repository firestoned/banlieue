// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `ami.rs`: what a `Url` source's row and Job do, as pure
//! functions over what was read.

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use banlieue_api::banlieue::BuildArtifactStatus;
    use banlieue_aws::publish::ImageSummary;
    use banlieue_aws::tags::{TAG_OWNER_UID, description_with_digest};
    use serde_json::json;

    use super::super::*;
    use crate::reconciler::publish_job::JobState;

    const UID: &str = "uid-1";
    const HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const OTHER_HEX: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

    fn artifact(phase: &str, kind: &str, extra: serde_json::Value) -> BuildArtifactStatus {
        let mut v = json!({
            "kind": kind, "phase": phase, "osArtifactRef": "img-build",
            "pvcRef": { "name": "img-build-artifacts" }, "file": "img-build.raw",
        });
        for (k, val) in extra.as_object().cloned().unwrap_or_default() {
            v[k] = val;
        }
        serde_json::from_value(v).expect("an artifact status")
    }

    fn image(state: &str, owner: Option<&str>, digest: Option<&str>) -> ImageSummary {
        let mut tags = BTreeMap::new();
        if let Some(o) = owner {
            tags.insert(TAG_OWNER_UID.to_string(), o.to_string());
        }
        let description = match digest {
            Some(d) => description_with_digest("banlieue image", d),
            None => "banlieue image".to_string(),
        };
        ImageSummary {
            image_id: "ami-0123456789abcdef0".into(),
            name: "img".into(),
            state: state.into(),
            snapshot_id: None,
            tags,
            description,
        }
    }

    // ----- the build gate --------------------------------------------------------

    #[test]
    fn a_build_that_is_not_ready_holds_the_row_with_its_reason() {
        for phase in ["Pending", "Building"] {
            let a = artifact(phase, "cloudImage", json!({}));
            let (reason, _) = gate_build(Some(&a)).expect_err("held");
            assert_eq!(reason, reasons::BUILD_PENDING, "{phase}");
        }
        let (reason, _) = gate_build(None).expect_err("held");
        assert_eq!(reason, reasons::BUILD_PENDING);
        let failed = artifact(
            "Failed",
            "cloudImage",
            json!({ "message": "kairos failed" }),
        );
        let (reason, message) = gate_build(Some(&failed)).expect_err("held");
        assert_eq!(reason, reasons::BUILD_FAILED);
        assert!(message.contains("kairos failed"), "{message}");
    }

    #[test]
    fn an_iso_cannot_be_published_to_a_cloud() {
        let a = artifact("Ready", "iso", json!({}));
        assert_eq!(
            gate_build(Some(&a)).expect_err("held").0,
            reasons::BUILD_KIND_UNSUPPORTED
        );
    }

    #[test]
    fn a_ready_build_with_no_file_is_still_pending() {
        let mut a = artifact("Ready", "cloudImage", json!({}));
        a.file = None;
        assert_eq!(
            gate_build(Some(&a)).expect_err("held").0,
            reasons::BUILD_PENDING
        );
    }

    #[test]
    fn a_ready_build_yields_its_file_digest_and_whether_it_needs_a_tpm() {
        let a = artifact(
            "Ready",
            "cloudImage",
            json!({ "checksum": format!("sha256:{HEX}"), "firstBootSealingLayer": true }),
        );
        let build = gate_build(Some(&a)).expect("ready");
        assert_eq!(build.hex.as_deref(), Some(HEX));
        assert_eq!(
            build.digest().as_deref(),
            Some(format!("sha256:{HEX}").as_str())
        );
        assert!(build.tpm, "a sealed image needs NitroTPM");

        let bare = artifact("Ready", "cloudImage", json!({}));
        let build = gate_build(Some(&bare)).expect("ready");
        assert_eq!(
            build.hex, None,
            "an older builder measured nothing: the Job hashes the disk"
        );
        assert!(!build.tpm);
    }

    #[test]
    fn a_checksum_that_is_not_a_sha256_is_ignored_not_trusted() {
        let a = artifact("Ready", "cloudImage", json!({ "checksum": "md5:abc" }));
        assert_eq!(gate_build(Some(&a)).expect("ready").hex, None);
    }

    // ----- classifying what exists ----------------------------------------------------

    #[test]
    fn what_exists_is_ours_foreign_or_missing() {
        assert_eq!(classify_ami(None, UID, Some(HEX)), AmiState::Missing);
        let ours = image("available", Some(UID), Some(HEX));
        assert!(matches!(
            classify_ami(Some(&ours), UID, Some(HEX)),
            AmiState::Ours {
                digest_matches: Some(true),
                ..
            }
        ));
        let rebuilt = image("available", Some(UID), Some(OTHER_HEX));
        assert!(matches!(
            classify_ami(Some(&rebuilt), UID, Some(HEX)),
            AmiState::Ours {
                digest_matches: Some(false),
                ..
            }
        ));
        assert!(
            matches!(
                classify_ami(Some(&ours), UID, None),
                AmiState::Ours {
                    digest_matches: None,
                    ..
                }
            ),
            "no digest to compare"
        );
        let by_hand = image("available", None, None);
        assert!(matches!(
            classify_ami(Some(&by_hand), UID, Some(HEX)),
            AmiState::Foreign { .. }
        ));
        let someone_elses = image("available", Some("another-owner"), Some(HEX));
        assert!(matches!(
            classify_ami(Some(&someone_elses), UID, Some(HEX)),
            AmiState::Foreign { .. }
        ));
    }

    // ----- the decisions -----------------------------------------------------------------

    fn ours(state: &str, matches: Option<bool>) -> AmiState {
        AmiState::Ours {
            image: image(state, Some(UID), Some(HEX)),
            digest_matches: matches,
        }
    }

    #[test]
    fn our_available_image_with_this_digest_is_ready_and_needs_no_job() {
        for matches in [Some(true), None] {
            let d = decide_publish(&ours("available", matches), &JobState::Absent);
            assert!(d.ready);
            assert_eq!(d.reason, reasons::RECONCILED);
            assert_eq!(d.action, JobAction::None);
            assert_eq!(d.image_id.as_deref(), Some("ami-0123456789abcdef0"));
        }
    }

    #[test]
    fn a_pending_image_is_waited_for_not_republished() {
        let d = decide_publish(&ours("pending", Some(true)), &JobState::Absent);
        assert!(!d.ready);
        assert_eq!(d.reason, reasons::IMAGE_PENDING);
        assert_eq!(d.action, JobAction::None);
    }

    #[test]
    fn a_rebuilt_image_keeps_the_old_ami_ready_while_the_new_one_is_published() {
        let d = decide_publish(&ours("available", Some(false)), &JobState::Absent);
        assert!(d.ready, "the old AMI still launches until the swap");
        assert_eq!(d.reason, reasons::PUBLISHING);
        assert_eq!(d.action, JobAction::Create);
        assert_eq!(d.image_id.as_deref(), Some("ami-0123456789abcdef0"));
        let running = decide_publish(&ours("available", Some(false)), &JobState::Running);
        assert_eq!(running.action, JobAction::None);
    }

    #[test]
    fn a_foreign_image_of_the_name_is_used_as_it_is() {
        let state = AmiState::Foreign {
            image: image("available", None, None),
        };
        let d = decide_publish(&state, &JobState::Absent);
        assert!(d.ready);
        assert_eq!(d.reason, reasons::EXISTING_NAME);
        assert_eq!(d.action, JobAction::None, "never published over");
        let pending = decide_publish(
            &AmiState::Foreign {
                image: image("pending", None, None),
            },
            &JobState::Absent,
        );
        assert!(!pending.ready);
        assert_eq!(pending.reason, reasons::IMAGE_PENDING);
    }

    #[test]
    fn with_no_image_the_job_drives_the_row() {
        let missing = AmiState::Missing;
        let absent = decide_publish(&missing, &JobState::Absent);
        assert_eq!(
            (absent.ready, absent.reason, absent.action),
            (false, reasons::PUBLISHING, JobAction::Create)
        );
        let running = decide_publish(&missing, &JobState::Running);
        assert_eq!(
            (running.ready, running.reason, running.action),
            (false, reasons::PUBLISHING, JobAction::None)
        );
        let done = decide_publish(&missing, &JobState::Succeeded);
        assert_eq!(
            done.action,
            JobAction::Delete,
            "finished but no AMI: deleted by hand? publish again"
        );
        let due = decide_publish(&missing, &JobState::Failed { retry_due: true });
        assert_eq!(
            (due.reason, due.action),
            (reasons::PUBLISHING, JobAction::Delete)
        );
        let waiting = decide_publish(&missing, &JobState::Failed { retry_due: false });
        assert_eq!(
            (waiting.ready, waiting.reason, waiting.action),
            (false, reasons::PUBLISH_FAILED, JobAction::None)
        );
    }
    // ----- deleting what an image published -----------------------------------------------

    #[test]
    fn a_deleted_image_waits_on_its_delete_job_and_releases_when_it_succeeds() {
        let absent = decide_delete(&JobState::Absent);
        assert_eq!((absent.action, absent.done), (JobAction::Create, false));
        let running = decide_delete(&JobState::Running);
        assert_eq!((running.action, running.done), (JobAction::None, false));
        let done = decide_delete(&JobState::Succeeded);
        assert_eq!((done.action, done.done), (JobAction::None, true));
        let due = decide_delete(&JobState::Failed { retry_due: true });
        assert_eq!((due.action, due.done), (JobAction::Delete, false));
        let waiting = decide_delete(&JobState::Failed { retry_due: false });
        assert_eq!((waiting.action, waiting.done), (JobAction::None, false));
        assert!(waiting.message.contains("failed"), "{}", waiting.message);
    }

    // ----- the digest the row claims ----------------------------------------------

    #[test]
    fn the_row_claims_the_digest_of_the_ami_it_resolves_to_not_the_build() {
        // A rebuild: the AMI of this name is still the previous build's. The row
        // must say so, or the controller boots the old build as the current one.
        let state = classify_ami(
            Some(&image("available", Some(UID), Some(OTHER_HEX))),
            UID,
            Some(HEX),
        );
        assert_eq!(
            ami_source_digest(&state),
            Some(format!("{SHA256_PREFIX}{OTHER_HEX}"))
        );
        let current = classify_ami(
            Some(&image("available", Some(UID), Some(HEX))),
            UID,
            Some(HEX),
        );
        assert_eq!(
            ami_source_digest(&current),
            Some(format!("{SHA256_PREFIX}{HEX}"))
        );
    }

    #[test]
    fn an_ami_banlieue_did_not_publish_claims_no_digest() {
        // Same name, another owner: even a digest in its description is not
        // banlieue's word for what it holds.
        let state = classify_ami(
            Some(&image("available", Some("someone-else"), Some(HEX))),
            UID,
            Some(HEX),
        );
        assert!(matches!(state, AmiState::Foreign { .. }));
        assert_eq!(ami_source_digest(&state), None);
    }

    #[test]
    fn an_ami_of_ours_without_a_digest_or_no_ami_claims_none() {
        let undigested = classify_ami(Some(&image("available", Some(UID), None)), UID, Some(HEX));
        assert_eq!(ami_source_digest(&undigested), None);
        assert_eq!(ami_source_digest(&AmiState::Missing), None);
    }
}
