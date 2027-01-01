// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Offline tests of what the live EC2 suites decide on their own
//! (`tests/common/mod.rs`): a helper that reads the account or the cluster
//! wrongly makes a live run pass, or fail, for the wrong reason.

mod common;

use std::collections::BTreeMap;

use banlieue_api::banlieue::{Architecture, OsFamily};
use banlieue_provider_ec2::enclave_console::EnclaveReport;
use common::enclave::{Carve, carve_report, carve_user_data, enclave_refusals};
use common::{architecture_miss, enclave_reports, enclave_restarted};

const INSTANCE: &str = "i-0123456789abcdef0";
const OTHER_INSTANCE: &str = "i-0fedcba9876543210";
const BOOT_1: &str = "6f1d2c3b-4a59-4e68-9d7c-0b1a2c3d4e5f";
const BOOT_2: &str = "7a2e3d4c-5b6a-4f79-8e8d-1c2b3d4e5f60";
const CLASS: &str = "ec2-enclave-graviton";

fn running(instance: &str, boot: &str) -> String {
    format!("[   20.1] banlieue-ec2-guest: EnclaveRunning instance={instance} boot={boot}\r\n")
}

fn stopped(instance: &str, boot: &str) -> String {
    format!(
        "[  320.1] banlieue-ec2-guest: EnclaveStopped instance={instance} boot={boot} reason=EnclaveExited\r\n"
    )
}

#[test]
fn enclave_reports_lists_this_instances_lines_oldest_first() {
    let console = [
        "[    0.0] Linux version\r\n".to_string(),
        running(INSTANCE, BOOT_1),
        stopped(OTHER_INSTANCE, BOOT_1),
        stopped(INSTANCE, BOOT_1),
        stopped(INSTANCE, BOOT_1),
    ]
    .concat();
    let reports = enclave_reports(&console, INSTANCE);
    assert_eq!(reports.len(), 3, "{reports:?}");
    assert!(matches!(reports[0], EnclaveReport::Running { .. }));
    assert!(matches!(
        &reports[2],
        EnclaveReport::Stopped { boot: Some(b), reason } if b == BOOT_1 && reason == "EnclaveExited"
    ));
}

#[test]
fn a_line_the_snapshot_cut_off_is_not_a_report() {
    let console = format!(
        "{}{}",
        running(INSTANCE, BOOT_1),
        stopped(INSTANCE, BOOT_1).trim_end()
    );
    assert_eq!(enclave_reports(&console, INSTANCE).len(), 1);
}

#[test]
fn a_running_line_after_a_stopped_one_is_a_restart() {
    let restarted = [
        running(INSTANCE, BOOT_1),
        stopped(INSTANCE, BOOT_1),
        running(INSTANCE, BOOT_2),
        stopped(INSTANCE, BOOT_2),
    ]
    .concat();
    assert!(enclave_restarted(&enclave_reports(&restarted, INSTANCE)));
}

#[test]
fn an_enclave_that_stays_stopped_is_not_a_restart() {
    let once = [
        running(INSTANCE, BOOT_1),
        stopped(INSTANCE, BOOT_1),
        stopped(INSTANCE, BOOT_1),
    ]
    .concat();
    assert!(!enclave_restarted(&enclave_reports(&once, INSTANCE)));
    // The running line may have scrolled out of the console's tail.
    let tail = stopped(INSTANCE, BOOT_1);
    assert!(!enclave_restarted(&enclave_reports(&tail, INSTANCE)));
    assert!(!enclave_restarted(&[]));
}

fn zone(amd64: Option<&str>, arm64: Option<&str>) -> BTreeMap<String, String> {
    [("amd64VmClasses", amd64), ("arm64VmClasses", arm64)]
        .into_iter()
        .filter_map(|(k, v)| Some((k.to_string(), v?.to_string())))
        .collect()
}

#[test]
fn a_class_of_the_images_architecture_is_no_miss() {
    let raw = zone(
        Some("ec2-small"),
        Some("ec2-graviton-small,ec2-enclave-graviton"),
    );
    assert_eq!(
        architecture_miss(&raw, CLASS, &Architecture::Arm64, &OsFamily::Linux),
        None
    );
    assert_eq!(
        architecture_miss(&raw, "ec2-small", &Architecture::Amd64, &OsFamily::Linux),
        None
    );
}

#[test]
fn a_class_of_the_other_architecture_names_the_list_it_is_missing_from() {
    let raw = zone(Some("ec2-small,ec2-enclave-small"), Some(CLASS));
    let miss = architecture_miss(
        &raw,
        "ec2-enclave-small",
        &Architecture::Arm64,
        &OsFamily::Linux,
    )
    .expect("an amd64 class cannot run an arm64 image");
    assert!(miss.contains("arm64VmClasses"), "{miss}");
    assert!(architecture_miss(&raw, CLASS, &Architecture::Amd64, &OsFamily::Linux).is_some());
}

/// The scheduler does not judge architecture where the provider published
/// neither list, nor a macOS image against the Linux lists.
#[test]
fn what_the_scheduler_does_not_judge_is_no_miss() {
    assert_eq!(
        architecture_miss(
            &zone(None, None),
            CLASS,
            &Architecture::Arm64,
            &OsFamily::Linux
        ),
        None
    );
    assert_eq!(
        architecture_miss(
            &zone(Some(""), Some("")),
            "ec2-mac-m2",
            &Architecture::Arm64,
            &OsFamily::Macos
        ),
        None
    );
}

// ---------------------------------------------------------------------------
// The carve-only case
// ---------------------------------------------------------------------------

/// Kairos refuses nothing loudly, so the user data is checked here: it
/// starts as cloud-config, indents its script as a YAML block, and keeps the
/// shell's own `$`.
#[test]
fn the_carve_user_data_is_cloud_config_with_its_script_intact() {
    let data = carve_user_data("e2e-vm");
    assert!(data.starts_with("#cloud-config\nhostname: e2e-vm\nstages:\n  boot:\n"));
    assert!(data.contains(r#"[ "$key" = Hugetlb: ] && kb=$value"#));
    assert!(data.contains(
        r#"echo "<3>banlieue-e2e-carve e2e-vm ne_cpus=$cpus hugetlb_kb=$kb" > /dev/kmsg"#
    ));
    assert!(!data.contains('\t'));
}

#[test]
fn a_carve_report_counts_the_cpus_of_a_kernel_list() {
    for (list, cpus) in [("1", 1), ("1,3", 2), ("2-3", 2), ("2-3,6,8-11", 7)] {
        let console =
            format!("[   19.4] banlieue-e2e-carve e2e-vm ne_cpus={list} hugetlb_kb=2097152\r\n");
        assert_eq!(
            carve_report(&console, "e2e-vm"),
            Some(Carve {
                cpus,
                hugetlb_kib: 2_097_152
            }),
            "{list}"
        );
        assert_eq!(carve_report(&console, "e2e-other"), None);
    }
}

#[test]
fn an_empty_pool_or_a_cut_off_line_is_no_carve_report() {
    let empty = "banlieue-e2e-carve e2e-vm ne_cpus= hugetlb_kb=0\n";
    assert_eq!(carve_report(empty, "e2e-vm"), None);
    let none = "banlieue-e2e-carve e2e-vm ne_cpus=(null) hugetlb_kb=0\n";
    assert_eq!(carve_report(none, "e2e-vm"), None);
    let cut = "banlieue-e2e-carve e2e-vm ne_cpus=1,3 hugetlb_kb=20";
    assert_eq!(carve_report(cut, "e2e-vm"), None);
}

/// The markers are the guest helper's: its logger's prefix and the words
/// `carve.rs` and `launch.rs` write.
#[test]
fn a_guests_enclave_refusal_is_found_with_its_reason() {
    let line = |text: &str| {
        let record =
            banlieue_guest_ec2::kmsg::format_record(banlieue_guest_ec2::kmsg::Level::Error, text);
        format!(
            "[   18.0] {}",
            record.split_once('>').map_or(record.as_str(), |(_, t)| t)
        )
    };
    let console = [
        line("enclave: refused, reason=DeviceMissing: no device"),
        line("ready: waiting up to 300s for the enclave's heartbeat"),
        line("enclave-run: refused, reason=CarveRefused: nothing started"),
    ]
    .concat();
    let found = enclave_refusals(&console);
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found[0].contains("reason=DeviceMissing"));
    assert!(found[1].contains("reason=CarveRefused"));
    assert!(enclave_refusals(&running(INSTANCE, BOOT_1)).is_empty());
}
