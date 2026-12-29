// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The guest's enclave lines on the serial console (ADR-0197 Decision 3).
//!
//! `banlieue-ec2-guest enclave-run` writes, where `ready` writes its ready
//! line:
//!
//! ```text
//! banlieue-ec2-guest: EnclaveRunning instance=<id> boot=<boot-id>
//! banlieue-ec2-guest: EnclaveStopped instance=<id> boot=<boot-id> reason=<word>
//! ```
//!
//! The provider reads them from `GetConsoleOutput` like the ready line
//! (`banlieue_aws::console`): complete lines only, usually behind a kernel
//! timestamp and with CRLF endings, and only lines naming **this**
//! instance. The latest such line wins, so a later boot's running line
//! turns a stopped enclave back to running. The guest's word, like
//! `GuestReady`: a liveness signal for pool hygiene, never proof.

/// What precedes the fields of the running line.
pub const ENCLAVE_RUNNING_MARKER: &str = "banlieue-ec2-guest: EnclaveRunning ";
/// What precedes the fields of the stopped line.
pub const ENCLAVE_STOPPED_MARKER: &str = "banlieue-ec2-guest: EnclaveStopped ";
/// Field naming the instance.
const FIELD_INSTANCE: &str = "instance";
/// Field naming the boot.
const FIELD_BOOT: &str = "boot";
/// Field carrying the guest's word for why the enclave stopped.
const FIELD_REASON: &str = "reason";
/// Between a field's name and its value.
const FIELD_SEPARATOR: char = '=';
/// The longest reason word or boot ID carried into a condition message;
/// anything longer is guest text banlieue does not repeat.
pub const MAX_REPORTED_WORD_LEN: usize = 64;
/// What a stopped line without a usable reason word reports.
pub const UNSPECIFIED_REASON: &str = "unspecified";

/// The enclave's state as the guest last wrote it for this instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnclaveReport {
    /// The heartbeat was echoed on boot `boot`.
    Running {
        /// The guest's boot ID, when it gave a usable one.
        boot: Option<String>,
    },
    /// The enclave stopped on boot `boot`, for `reason`.
    Stopped {
        /// The guest's boot ID, when it gave a usable one.
        boot: Option<String>,
        /// The guest's word, or [`UNSPECIFIED_REASON`].
        reason: String,
    },
}

/// A word the provider repeats in a condition: 1 to
/// [`MAX_REPORTED_WORD_LEN`] ASCII letters, digits, `-`, `_` or `.`.
fn reportable(word: &str) -> bool {
    !word.is_empty()
        && word.len() <= MAX_REPORTED_WORD_LEN
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// The value of field `name` among the space-separated `fields`.
fn field<'a>(fields: &'a str, name: &str) -> Option<&'a str> {
    fields.split_whitespace().find_map(|f| {
        let (key, value) = f.split_once(FIELD_SEPARATOR)?;
        (key == name).then_some(value)
    })
}

/// The report on one console line, with the instance it names.
fn line_report(line: &str) -> Option<(&str, EnclaveReport)> {
    let (running, fields) = match line.split_once(ENCLAVE_RUNNING_MARKER) {
        Some((_, fields)) => (true, fields),
        None => (false, line.split_once(ENCLAVE_STOPPED_MARKER)?.1),
    };
    let instance = field(fields, FIELD_INSTANCE)?;
    let boot = field(fields, FIELD_BOOT)
        .filter(|b| reportable(b))
        .map(str::to_string);
    if running {
        return Some((instance, EnclaveReport::Running { boot }));
    }
    let reason = field(fields, FIELD_REASON)
        .filter(|r| reportable(r))
        .unwrap_or(UNSPECIFIED_REASON)
        .to_string();
    Some((instance, EnclaveReport::Stopped { boot, reason }))
}

/// The latest enclave line in `console_text` naming `expected_instance_id`
/// exactly, or `None` when there is none. Lines naming another instance
/// are ignored, and so is text after the last `\n`, which the console
/// snapshot may have cut off.
#[must_use]
pub fn latest_enclave_report(
    console_text: &str,
    expected_instance_id: &str,
) -> Option<EnclaveReport> {
    if expected_instance_id.is_empty() {
        return None;
    }
    let end = console_text.rfind('\n')?;
    console_text[..end]
        .rsplit('\n')
        .filter_map(line_report)
        .find(|(instance, _)| *instance == expected_instance_id)
        .map(|(_, report)| report)
}

#[cfg(test)]
#[path = "enclave_console_tests.rs"]
mod enclave_console_tests;
