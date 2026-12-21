// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `ec2_guest.rs` (ADR-0175).

#[cfg(test)]
mod tests {
    use super::super::*;
    use banlieue_api::banlieue::ImageSourceKind;

    /// The whole layer, as it lands in the merged Secret. A change here is a
    /// change to every EC2 image: review the diff, then update the file.
    const SNAPSHOT: &str = include_str!("ec2_guest_layer.snapshot.yaml");

    fn layer() -> Value {
        serde_saphyr::from_str(&ec2_guest_layer()).expect("valid YAML")
    }

    fn steps(stage: &str) -> Vec<Value> {
        layer()["stages"][stage]
            .as_array()
            .expect("stage present")
            .clone()
    }

    fn step(stage: &str, name: &str) -> Value {
        steps(stage)
            .into_iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("step {name} in {stage}"))
    }

    fn names(stage: &str) -> Vec<String> {
        steps(stage)
            .iter()
            .map(|s| s["name"].as_str().expect("name").to_string())
            .collect()
    }

    fn source(class: &str, kind: ImageSourceKind) -> ImageSource {
        ImageSource {
            provider_class: class.to_string(),
            kind,
            reference: "ignored".to_string(),
            import_from: None,
            checksum: None,
            microvm: None,
        }
    }

    // ---- the snapshot ----

    fn snapshot_body() -> String {
        SNAPSHOT
            .lines()
            .skip_while(|l| l.starts_with('#'))
            .map(|l| format!("{l}\n"))
            .collect()
    }

    #[test]
    fn the_layer_matches_its_snapshot() {
        assert_eq!(ec2_guest_layer(), snapshot_body());
    }

    // ---- every step is EC2-only (Decision 1) ----

    #[test]
    fn the_guard_checks_both_dmi_vendor_fields_whole() {
        assert!(EC2_GUARD.contains("/sys/class/dmi/id/sys_vendor"));
        assert!(EC2_GUARD.contains("/sys/class/dmi/id/board_vendor"));
        assert_eq!(
            EC2_GUARD
                .matches(&format!("-qxF '{EC2_DMI_VENDOR}'"))
                .count(),
            2
        );
        assert!(EC2_GUARD.contains(" && "), "both, not either");
    }

    #[test]
    fn every_step_is_gated_on_ec2() {
        let doc = layer();
        let stages = doc["stages"].as_object().expect("stages");
        assert_eq!(
            stages.keys().map(String::as_str).collect::<Vec<_>>(),
            ["boot", "initramfs"]
        );
        let enclave_steps = [STEP_ENCLAVE_UNIT, STEP_ENCLAVE_RUN_UNIT];
        for (stage, list) in stages {
            for s in list.as_array().expect("list") {
                let name = s["name"].as_str().expect("name");
                let want = if enclave_steps.contains(&name) {
                    enclave_guard()
                } else {
                    EC2_GUARD.to_string()
                };
                assert_eq!(s["if"], want.as_str(), "{stage}/{name}");
            }
        }
    }

    #[test]
    fn the_layer_sets_no_top_level_key_but_stages() {
        let doc = layer();
        assert_eq!(
            doc.as_object()
                .expect("map")
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["stages"],
            "never install, users or kcrypt: those belong to the site"
        );
    }

    // ---- the table of Decision 4 ----

    #[test]
    fn initramfs_masks_wait_online_then_reads_user_data_then_installs_ready() {
        assert_eq!(
            names("initramfs"),
            [
                STEP_NO_WAIT_ONLINE,
                STEP_USER_DATA,
                STEP_ENCLAVE_UNIT,
                STEP_ENCLAVE_RUN_UNIT,
                STEP_READY_UNIT
            ]
        );
        let mask = step("initramfs", STEP_NO_WAIT_ONLINE);
        assert!(
            mask["commands"][0]
                .as_str()
                .expect("command")
                .contains("systemctl mask --runtime systemd-networkd-wait-online.service")
        );
        assert_eq!(
            step("initramfs", STEP_USER_DATA)["commands"][0],
            "/usr/bin/banlieue-ec2-guest userdata"
        );
    }

    #[test]
    fn grow_runs_in_boot() {
        assert_eq!(names("boot"), [STEP_GROW]);
        assert_eq!(
            step("boot", STEP_GROW)["commands"][0],
            "/usr/bin/banlieue-ec2-guest grow"
        );
    }

    #[test]
    fn user_data_is_read_in_initramfs_never_later() {
        for st in steps("boot") {
            assert!(!st["commands"].to_string().contains("userdata"));
        }
    }

    // ---- ready (Decision 6) ----

    #[test]
    fn ready_is_a_unit_after_kairos_network_stage_never_a_stage_step() {
        let s = step("initramfs", STEP_READY_UNIT);
        assert_eq!(s["files"][0]["path"], READY_UNIT_FILE);
        assert_eq!(s["files"][0]["permissions"], 0o644);
        assert_eq!(s["files"][0]["content"], READY_UNIT_CONTENT);
        let link = s["commands"][0].as_str().expect("command");
        assert!(link.ends_with(&format!("multi-user.target.wants/{READY_UNIT_NAME}")));
        assert!(READY_UNIT_CONTENT.contains("After=cos-setup-network.service\n"));
        assert!(READY_UNIT_CONTENT.contains("ExecStart=/usr/bin/banlieue-ec2-guest ready\n"));
        for stage in ["initramfs", "boot"] {
            for st in steps(stage) {
                let cmds = st["commands"].to_string();
                assert!(!cmds.contains("guest ready"), "{stage} must not report");
            }
        }
    }

    #[test]
    fn the_ready_unit_never_runs_in_recovery() {
        assert!(READY_UNIT_CONTENT.contains("ConditionPathExists=|/run/cos/active_mode\n"));
        assert!(READY_UNIT_CONTENT.contains("ConditionPathExists=|/run/cos/passive_mode\n"));
        assert!(READY_UNIT_CONTENT.contains("ConditionPathExists=!/run/cos/recovery_mode\n"));
    }

    // ---- the enclave units (ADR-0187 Decisions 3 and 5, ADR-0197) ----

    #[test]
    fn the_enclave_units_are_installed_only_with_the_request() {
        let guard = enclave_guard();
        assert!(guard.starts_with(EC2_GUARD), "{guard}");
        assert!(
            guard.ends_with(" && test -f /oem/.banlieue-enclave-request"),
            "{guard}"
        );
        assert_eq!(ENCLAVE_REQUEST_PATH, "/oem/.banlieue-enclave-request");
        for content in [ENCLAVE_UNIT_CONTENT, ENCLAVE_RUN_UNIT_CONTENT] {
            assert!(content.contains("ConditionPathExists=/oem/.banlieue-enclave-request\n"));
            assert!(content.contains("ConditionPathExists=|/run/cos/active_mode\n"));
            assert!(content.contains("ConditionPathExists=|/run/cos/passive_mode\n"));
            assert!(content.contains("ConditionPathExists=!/run/cos/recovery_mode\n"));
            assert!(content.contains("WantedBy=multi-user.target\n"));
        }
    }

    #[test]
    fn the_carving_unit_is_a_oneshot_on_the_device_before_run_and_ready() {
        let s = step("initramfs", STEP_ENCLAVE_UNIT);
        assert_eq!(s["files"][0]["path"], NE_UDEV_RULE_FILE);
        assert_eq!(s["files"][0]["content"], NE_UDEV_RULE_CONTENT);
        assert_eq!(s["files"][1]["path"], ENCLAVE_UNIT_FILE);
        assert_eq!(s["files"][1]["content"], ENCLAVE_UNIT_CONTENT);
        let link = s["commands"][0].as_str().expect("command");
        assert!(link.ends_with(&format!("multi-user.target.wants/{ENCLAVE_UNIT_NAME}")));
        assert!(ENCLAVE_UNIT_CONTENT.contains("ExecStart=/usr/bin/banlieue-ec2-guest enclave\n"));
        assert!(ENCLAVE_UNIT_CONTENT.contains("Type=oneshot\nRemainAfterExit=yes\n"));
        assert!(ENCLAVE_UNIT_CONTENT.contains("Wants=dev-nitro_enclaves.device\n"));
        assert!(ENCLAVE_UNIT_CONTENT.contains("After=dev-nitro_enclaves.device\n"));
        assert!(ENCLAVE_UNIT_CONTENT.contains(&format!(
            "Before={ENCLAVE_RUN_UNIT_NAME} {READY_UNIT_NAME}\n"
        )));
        assert!(!ENCLAVE_UNIT_CONTENT.contains("systemd-modules-load"));
        assert!(NE_UDEV_RULE_CONTENT.contains("KERNEL==\"nitro_enclaves\""));
        assert!(NE_UDEV_RULE_CONTENT.contains("TAG+=\"systemd\""));
    }

    #[test]
    fn the_enclave_runs_after_the_carving_before_ready_and_a_death_is_reported() {
        let s = step("initramfs", STEP_ENCLAVE_RUN_UNIT);
        assert_eq!(s["files"][0]["path"], ENCLAVE_RUN_UNIT_FILE);
        assert_eq!(s["files"][0]["content"], ENCLAVE_RUN_UNIT_CONTENT);
        let link = s["commands"][0].as_str().expect("command");
        assert!(link.ends_with(&format!("multi-user.target.wants/{ENCLAVE_RUN_UNIT_NAME}")));
        let c = ENCLAVE_RUN_UNIT_CONTENT;
        assert!(c.contains("ExecStart=/usr/bin/banlieue-ec2-guest enclave-run\n"));
        assert!(c.contains("Type=simple\n"));
        // An abnormal death restarts the unit, whose new enclave-run finds
        // the stop recorded and repeats the stopped line without starting
        // anything; a clean exit or a stop is never restarted.
        assert!(c.contains("Restart=on-abnormal\n"));
        assert!(!c.contains("Restart=always") && !c.contains("Restart=on-failure"));
        assert!(c.contains("ExecStopPost=/usr/bin/banlieue-ec2-guest enclave-stopped\n"));
        assert!(c.contains("OOMScoreAdjust=-1000\n"));
        assert!(c.contains(&format!("Requires={ENCLAVE_UNIT_NAME}\n")));
        assert!(c.contains(&format!("After={ENCLAVE_UNIT_NAME}\n")));
        assert!(c.contains(&format!("Before={READY_UNIT_NAME}\n")));
    }

    #[test]
    fn the_ready_unit_is_unchanged_by_the_enclave_units() {
        // The ordering lives on the enclave units' side (Before=), so the
        // ready unit every EC2 image carries keeps its exact content.
        assert!(!READY_UNIT_CONTENT.contains("enclave"));
    }

    #[test]
    fn the_helper_path_is_outside_persistent_usr_local() {
        assert!(HELPER_PATH.starts_with("/usr/bin/"));
        assert!(READY_UNIT_CONTENT.contains(HELPER_PATH));
    }

    // ---- when the layer applies ----

    #[test]
    fn any_ec2_source_of_any_kind_triggers_the_layer() {
        assert!(has_ec2_source(&[source("ec2", ImageSourceKind::Url)]));
        assert!(has_ec2_source(&[
            source("azure", ImageSourceKind::Url),
            source("ec2", ImageSourceKind::Template),
        ]));
    }

    #[test]
    fn no_ec2_source_no_layer() {
        assert!(!has_ec2_source(&[]));
        assert!(!has_ec2_source(&[
            source("libvirt", ImageSourceKind::Url),
            source("azure", ImageSourceKind::Url),
            source("EC2", ImageSourceKind::Url),
        ]));
    }

    // ---- the helper image is pinned by digest ----

    #[test]
    fn the_helper_image_must_be_digest_pinned() {
        let hex = "0123456789abcdef".repeat(4);
        assert_eq!(
            validate_helper_image(&format!("ghcr.io/x/banlieue-ec2-guest@sha256:{hex}")),
            Ok(())
        );
        assert!(validate_helper_image("ghcr.io/x/banlieue-ec2-guest:v0.6.1").is_err());
    }

    // ---- one bundle per architecture (ADR-0175, amendment 2026-12-03) ----

    const AMD64_HELPER: &str = "registry.internal:5000/banlieue-ec2-guest@sha256:1111111111111111111111111111111111111111111111111111111111111111";
    const ARM64_HELPER: &str = "registry.internal:5000/banlieue-ec2-guest@sha256:2222222222222222222222222222222222222222222222222222222222222222";

    fn both() -> Ec2GuestImages {
        Ec2GuestImages {
            amd64: Some(AMD64_HELPER.to_string()),
            arm64: Some(ARM64_HELPER.to_string()),
        }
    }

    #[test]
    fn each_architecture_takes_its_own_bundle() {
        let images = both();
        assert_eq!(
            images.for_architecture(&Architecture::Amd64),
            Some(AMD64_HELPER)
        );
        assert_eq!(
            images.for_architecture(&Architecture::Arm64),
            Some(ARM64_HELPER)
        );
    }

    /// Never the other architecture's bundle as a fallback: an x86_64 helper
    /// in an arm64 image never reports GuestReady.
    #[test]
    fn an_unset_architecture_has_no_bundle_even_when_the_other_is_set() {
        let only_amd64 = Ec2GuestImages {
            amd64: Some(AMD64_HELPER.to_string()),
            arm64: None,
        };
        assert_eq!(only_amd64.for_architecture(&Architecture::Arm64), None);
        let only_arm64 = Ec2GuestImages {
            amd64: None,
            arm64: Some(ARM64_HELPER.to_string()),
        };
        assert_eq!(only_arm64.for_architecture(&Architecture::Amd64), None);
        assert_eq!(
            Ec2GuestImages::default().for_architecture(&Architecture::Amd64),
            None
        );
    }

    #[test]
    fn each_architecture_names_its_own_flag() {
        assert_eq!(guest_image_flag(&Architecture::Amd64), "--ec2-guest-image");
        assert_eq!(
            guest_image_flag(&Architecture::Arm64),
            "--ec2-guest-image-arm64"
        );
    }
}
