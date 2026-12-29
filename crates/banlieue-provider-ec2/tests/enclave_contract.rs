// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0

//! The provider and the guest helper agree on what crosses EC2 between them
//! (ADR-0197): the user data envelope the provider renders is the one the
//! guest parses, and the console lines the guest writes are the ones the
//! provider reads. The two crates share no code, so this is the only place
//! a drift between them fails a test.

use banlieue_api::infrastructure::ec2_machine::{
    ENCLAVE_REQUEST_KEY_CPUS, ENCLAVE_REQUEST_KEY_IMAGE_SHA256, ENCLAVE_REQUEST_KEY_MEMORY_MIB,
    ENCLAVE_REQUEST_MEDIA_TYPE, Ec2NitroEnclave, MAX_ENCLAVE_USER_DATA_BYTES,
};
use banlieue_guest_ec2::envelope::{self, parse_envelope};
use banlieue_guest_ec2::kmsg::{Level, format_record};
use banlieue_guest_ec2::launch::{running_message, stopped_message};
use banlieue_guest_ec2::request;
use banlieue_provider_ec2::enclave_console::{EnclaveReport, latest_enclave_report};
use banlieue_provider_ec2::enclave_envelope::render_envelope;

const EIF_SHA256: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const INSTANCE: &str = "i-0123456789abcdef0";
const BOOT: &str = "6f1d2c3b-4a59-4e68-9d7c-0b1a2c3d4e5f";

fn enclave(image_sha256: Option<&str>) -> Ec2NitroEnclave {
    Ec2NitroEnclave {
        cpus: 2,
        memory_mi_b: 2048,
        image_sha256: image_sha256.map(ToString::to_string),
    }
}

#[test]
fn the_contract_strings_are_the_same_on_both_sides() {
    assert_eq!(
        envelope::ENCLAVE_REQUEST_MEDIA_TYPE,
        ENCLAVE_REQUEST_MEDIA_TYPE
    );
    assert_eq!(request::KEY_CPUS, ENCLAVE_REQUEST_KEY_CPUS);
    assert_eq!(request::KEY_MEMORY_MIB, ENCLAVE_REQUEST_KEY_MEMORY_MIB);
    assert_eq!(request::KEY_IMAGE_SHA256, ENCLAVE_REQUEST_KEY_IMAGE_SHA256);
}

#[test]
fn the_guest_parses_every_envelope_the_provider_renders() {
    let big = format!(
        "#cloud-config\n{}",
        "x".repeat(MAX_ENCLAVE_USER_DATA_BYTES - 14)
    );
    let cases: [(Option<&str>, Option<&str>); 7] = [
        (None, None),
        (Some(EIF_SHA256), None),
        (Some(EIF_SHA256), Some("#cloud-config\nhostname: bar\n")),
        (None, Some("#!/bin/sh\necho hello\n")),
        (Some(EIF_SHA256), Some("  #Cloud-Config\r\nusers: []\r\n")),
        (None, Some("no label at all\n")),
        (Some(EIF_SHA256), Some(big.as_str())),
    ];
    for (sha, user) in cases {
        let e = enclave(sha);
        let bytes = render_envelope(&e, user);
        let parsed = parse_envelope(&bytes)
            .unwrap_or_else(|err| panic!("{sha:?} {user:?}: {err}"))
            .unwrap_or_else(|| panic!("{sha:?} {user:?}: not recognised as the envelope"));
        assert_eq!(parsed.request.cpus, e.cpus);
        assert_eq!(parsed.request.memory_mib, e.memory_mi_b);
        assert_eq!(parsed.request.image_sha256.as_deref(), sha);
        assert_eq!(parsed.user_part, user.map(str::as_bytes), "{user:?}");
    }
}

/// The guest's kmsg record, as the serial console shows it: the priority
/// is consumed by the kernel and a timestamp is put in front.
fn on_console(message: &str) -> String {
    let record = format_record(Level::Error, message);
    let text = record.split_once('>').map_or(record.as_str(), |(_, t)| t);
    format!("[   12.345678] {text}")
}

#[test]
fn the_provider_reads_the_lines_the_guest_writes() {
    let running = on_console(&running_message(INSTANCE, BOOT));
    assert_eq!(
        latest_enclave_report(&running, INSTANCE),
        Some(EnclaveReport::Running {
            boot: Some(BOOT.to_string())
        })
    );

    let stopped = format!(
        "{running}{}",
        on_console(&stopped_message(INSTANCE, BOOT, "EnclaveExited"))
    );
    assert_eq!(
        latest_enclave_report(&stopped, INSTANCE),
        Some(EnclaveReport::Stopped {
            boot: Some(BOOT.to_string()),
            reason: "EnclaveExited".to_string(),
        })
    );
    assert_eq!(latest_enclave_report(&stopped, "i-0fedcba9876543210"), None);
}
