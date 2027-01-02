// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Reading the installed-guest marker through `qemu-guest-agent` (ADR-0043).
//!
//! libvirt has no guestinfo channel, so the signal that a guest booted from
//! its *installed* disk — rather than from the live installer that is still
//! overwriting it — arrives as a file the installed system writes and the
//! host reads back out of band.
//!
//! Everything here treats the guest as untrusted input. The payload crosses
//! a boundary from inside a VM that, by the time this matters, may already
//! have been handed to somebody: it is size-capped, parsed defensively, and
//! every unparseable answer means "not installed" rather than an error. A
//! guest must not be able to make a reconcile loop panic, allocate without
//! bound, or retry forever.

use banlieue_libvirt::{AGENT_TIMEOUT_DEFAULT, Domain, Io, Session, domain_qemu_agent_command};
use base64::Engine as _;

/// Path the installed system writes its phase to.
///
/// Under `/run` on purpose: it is tmpfs, so the marker cannot survive a
/// power cycle and be mistaken for a fresh assertion (ADR-0043 Decision 3).
pub const MARKER_PATH: &str = "/run/banlieue/phase";

/// The only value that means "booted from the installed disk".
pub const PHASE_INSTALLED: &str = "installed";

/// Largest marker we will decode, in bytes.
///
/// The marker is one short word. Anything larger is a wrong path or a guest
/// trying to make the host allocate, so it is refused rather than trusted.
pub const MARKER_READ_MAX: usize = 256;

/// Path the installed system writes its vTPM EK certificate to (ADR-0045).
///
/// Beside the phase marker and on the same tmpfs, for the same reason: a
/// certificate left behind by a previous boot must not be mistaken for this
/// boot's assertion.
///
/// The guest writes it because on libvirt there is nowhere else to read it
/// from. `swtpm_localca` issues the certificate into the vTPM's NVRAM and
/// persists no copy (not on the host filesystem, not through any libvirt
/// RPC), so the only readable location is inside the guest, at TPM NV indices
/// `0x01c00002` (RSA-2048) and `0x01c00016` (ECC P-384). The guest writes
/// both into this one file, RSA first, renamed into place in one step.
/// banlieue reads the file the guest exports and never runs
/// `guest-exec`, which would be host-to-guest arbitrary code execution
/// acquired to fetch a public key (ADR-0045 Decision 2).
pub const EK_PATH: &str = "/run/banlieue/ek.pem";

/// Largest EK report we will decode, in bytes.
///
/// A real `swtpm_localca` RSA-2048 EK certificate is about 1.4 KiB as PEM
/// and its ECC P-384 sibling about 1.2 KiB. This holds both with room for a
/// larger key, without leaving room for a guest to make the provider
/// allocate.
pub const EK_READ_MAX: usize = 8192;

/// `guest-file-open`, read-only.
///
/// `mode` is explicit rather than defaulted: a reconcile loop inspecting a
/// guest must not be able to modify it.
#[must_use]
pub fn guest_file_open_cmd(path: &str) -> String {
    serde_json::json!({
        "execute": "guest-file-open",
        "arguments": { "path": path, "mode": "r" }
    })
    .to_string()
}

/// `guest-file-read` for an open handle, capped at `count` bytes.
///
/// The cap is a parameter rather than a constant because the two things read
/// out of a guest differ by an order of magnitude — a one-word phase marker
/// ([`MARKER_READ_MAX`]) and an X.509 certificate ([`EK_READ_MAX`]) — and
/// sizing one for the other either truncates certificates or lets a marker
/// read allocate far more than a marker can justify.
#[must_use]
pub fn guest_file_read_cmd(handle: i64, count: usize) -> String {
    serde_json::json!({
        "execute": "guest-file-read",
        "arguments": { "handle": handle, "count": count }
    })
    .to_string()
}

/// `guest-ping` — "is anybody there".
///
/// Carries no information beyond liveness, which is exactly why it is the
/// right question to ask when an open has already failed.
#[must_use]
pub fn guest_ping_cmd() -> String {
    serde_json::json!({ "execute": "guest-ping" }).to_string()
}

/// `guest-file-close` for an open handle.
#[must_use]
pub fn guest_file_close_cmd(handle: i64) -> String {
    serde_json::json!({
        "execute": "guest-file-close",
        "arguments": { "handle": handle }
    })
    .to_string()
}

/// The handle from a `guest-file-open` reply, or `None`.
///
/// `None` covers the ordinary case as well as the broken one: the marker is
/// absent for the whole install, which is the expected state for most of a
/// Deferred member's life.
#[must_use]
pub fn parse_file_handle(reply: &str) -> Option<i64> {
    serde_json::from_str::<serde_json::Value>(reply)
        .ok()?
        .get("return")?
        .as_i64()
}

/// The decoded payload of a `guest-file-read` reply, capped at `max` bytes.
///
/// Every byte here came from inside a guest, so the cap is applied to the
/// *encoded* length first: 4 base64 characters carry 3 bytes, so checking
/// before decoding bounds the allocation rather than discovering afterwards
/// that it was unbounded.
fn guest_text_from_read(reply: &str, max: usize) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(reply).ok()?;
    let b64 = value.get("return")?.get("buf-b64")?.as_str()?;
    if b64.len() > max * 2 {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    if bytes.len() > max {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// The trimmed marker contents from a `guest-file-read` reply, or `None`.
#[must_use]
pub fn guest_phase_from_read(reply: &str) -> Option<String> {
    guest_text_from_read(reply, MARKER_READ_MAX).map(|t| t.trim().to_string())
}

// Shared with the Cloud Hypervisor provider (ADR-0065), which mints the
// same `<name>:<uuid>` CN with `swtpm_setup --vmid`.
pub use banlieue_provider_sdk::ek::{
    EK_CERTS_MAX, ek_cn_matches, expected_ek_cn, parse_ek_pem_str, parse_ek_pems_str,
};

/// The EK certificates from a `guest-file-read` reply, or `None`.
///
/// See [`parse_ek_pems_str`] for what counts: every `CERTIFICATE` block that
/// parses as X.509, re-encoded, at most [`EK_CERTS_MAX`]. A guest gets to
/// decide *whether* to report, never to decide what ends up in a status
/// field that consumers will feed to a certificate library.
#[must_use]
pub fn parse_ek_pems(reply: &str) -> Option<Vec<String>> {
    let text = guest_text_from_read(reply, EK_READ_MAX)?;
    parse_ek_pems_str(&text)
}

/// The probe outcome for the certificates a guest reported (ADR-0045
/// Decision 3).
///
/// Published only when **every** certificate names this domain. One foreign
/// certificate makes the whole report a [`EkProbe::Mismatch`]: publishing
/// the matching half would reward a guest for mixing another member's
/// certificate into its report.
#[must_use]
pub fn ek_probe_from_certificates(
    certs: Vec<String>,
    domain_name: &str,
    domain_uuid: &str,
) -> EkProbe {
    if certs
        .iter()
        .all(|c| ek_cn_matches(c, domain_name, domain_uuid))
    {
        return EkProbe::Published(certs);
    }
    EkProbe::Mismatch
}

/// Whether a `guest-file-read` reply says the installed system is running.
///
/// Exact match after trimming — a substring test would let `not-installed`
/// read as installed.
#[must_use]
pub fn guest_is_installed(reply: &str) -> bool {
    guest_phase_from_read(reply).is_some_and(|p| p == PHASE_INSTALLED)
}

/// What a guest probe found.
///
/// Three outcomes, not two, because "the agent never answered" and "the
/// agent answered and there is no marker" call for different behaviour: the
/// first means nothing will *ever* announce (an image with no guest agent),
/// the second means something may be installing right now. Collapsing them
/// into a bool is what makes a poll loop either too slow or infinite
/// (ADR-0043 Decision 8).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuestProbe {
    /// The agent did not answer at all — no `qemu-guest-agent` in the
    /// image, or the guest is not up far enough to run it.
    AgentUnreachable,
    /// The agent answered, but the marker is absent or does not say
    /// `installed`.
    NotAnnounced,
    /// The marker says the installed system is running.
    Installed,
}

impl GuestProbe {
    /// Whether the installed guest has announced itself.
    #[must_use]
    pub fn is_installed(self) -> bool {
        self == Self::Installed
    }
}

/// Ask a running domain whether its installed system has announced itself.
///
/// Returns `false` for every negative answer — no agent, no marker, an
/// unreadable one — because they are all indistinguishable from "not yet",
/// and a Deferred member spends most of its life legitimately in that state.
///
/// # Errors
/// Never fails on a guest-side condition. Propagates only transport errors
/// that mean the *host* connection is unusable.
pub async fn probe_guest<S: Io>(session: &mut Session<S>, dom: &Domain) -> GuestProbe {
    let open = guest_file_open_cmd(MARKER_PATH);
    // An agent error is NOT delivered as an Ok payload carrying JSON:
    // libvirtd turns it into an RPC fault, so `guest-file-open` on a marker
    // that does not exist yet arrives here as `Err` — indistinguishable, at
    // this point, from no agent at all. Verified against a real host: the
    // earlier reading of this (an Ok reply carrying a JSON error) made every
    // healthy member report `AgentUnreachable` for the whole install window.
    let reply = match domain_qemu_agent_command(session, dom, &open, AGENT_TIMEOUT_DEFAULT).await {
        Ok(Some(reply)) => reply,
        Ok(None) | Err(_) => return classify_open_failure(session, dom).await,
    };
    let Some(handle) = parse_file_handle(&reply) else {
        // The agent answered; the marker is simply not there yet.
        return GuestProbe::NotAnnounced;
    };

    let read = guest_file_read_cmd(handle, MARKER_READ_MAX);
    let read_reply = domain_qemu_agent_command(session, dom, &read, AGENT_TIMEOUT_DEFAULT).await;

    // Close whatever happened to the read: leaking guest file handles across
    // every reconcile would eventually exhaust the agent's table.
    let close = guest_file_close_cmd(handle);
    let _ = domain_qemu_agent_command(session, dom, &close, AGENT_TIMEOUT_DEFAULT).await;

    match read_reply {
        Ok(Some(r)) if guest_is_installed(&r) => GuestProbe::Installed,
        _ => GuestProbe::NotAnnounced,
    }
}

/// Where a first-boot sealing guest writes its sealing report (ADR-0088
/// Decision 5): the listed partitions that are LUKS containers, comma
/// separated. Beside the phase marker, on tmpfs, rewritten every boot.
pub const SEALED_PATH: &str = "/run/banlieue/sealed";

/// Largest sealing report read back. A handful of partition labels fits in
/// far less; anything bigger is not a report.
pub const SEALED_READ_MAX: usize = 256;

/// The partitions a `guest-file-read` reply of [`SEALED_PATH`] reports
/// sealed. Empty for anything unreadable: guest-supplied, so it can only
/// withhold `GuestReady`.
#[must_use]
pub fn sealed_from_read(reply: &str) -> Vec<String> {
    guest_text_from_read(reply, SEALED_READ_MAX)
        .map(|t| banlieue_provider_sdk::sealing::parse_sealed_report(&t))
        .unwrap_or_default()
}

/// Read a running domain's sealing report, if it has written one.
///
/// Read-only throughout, exactly like [`read_ek_certificate`]:
/// `guest-file-open` with `mode: "r"`, read, close. An absent file, no agent
/// and an unreadable reply all mean "nothing reported yet".
pub async fn read_sealed_report<S: Io>(session: &mut Session<S>, dom: &Domain) -> Vec<String> {
    let open = guest_file_open_cmd(SEALED_PATH);
    let Ok(Some(reply)) =
        domain_qemu_agent_command(session, dom, &open, AGENT_TIMEOUT_DEFAULT).await
    else {
        return Vec::new();
    };
    let Some(handle) = parse_file_handle(&reply) else {
        return Vec::new();
    };
    let read = guest_file_read_cmd(handle, SEALED_READ_MAX);
    let read_reply = domain_qemu_agent_command(session, dom, &read, AGENT_TIMEOUT_DEFAULT).await;
    // Always close: leaking guest file handles exhausts the agent's table.
    let close = guest_file_close_cmd(handle);
    let _ = domain_qemu_agent_command(session, dom, &close, AGENT_TIMEOUT_DEFAULT).await;
    match read_reply {
        Ok(Some(r)) => sealed_from_read(&r),
        _ => Vec::new(),
    }
}

/// What an EK certificate probe found (ADR-0045).
///
/// Four outcomes, because they drive different behaviour: a guest that has
/// not exported its certificate yet is still installing and should be asked
/// again, while one whose certificate names a different domain is reporting
/// something it must not be allowed to publish, and saying so is the point.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EkProbe {
    /// The agent did not answer, or the file is not there yet.
    NotPublished,
    /// Certificates were read, but at least one subject CN is not this
    /// domain's. Discarded rather than published (ADR-0045 Decision 3).
    Mismatch,
    /// The certificates issued to this domain, as PEM, in the order the
    /// guest reported them: RSA and, when present, ECC.
    Published(Vec<String>),
}

/// Read a running domain's vTPM EK certificate, if it has exported one.
///
/// Read-only throughout: `guest-file-open` with `mode: "r"`, then read and
/// close. Never `guest-exec` (ADR-0045 Decision 2).
///
/// # Errors
/// Never fails on a guest-side condition — an absent file, an unreadable
/// one, and a guest that reports nonsense all resolve to [`EkProbe`]
/// variants. Only a `Session` that is itself unusable propagates, and it
/// does so as [`EkProbe::NotPublished`] for the same reason `probe_guest`
/// collapses its transport failures: a member spends most of its install
/// legitimately in this state.
pub async fn read_ek_certificate<S: Io>(
    session: &mut Session<S>,
    dom: &Domain,
    domain_name: &str,
    domain_uuid: &str,
) -> EkProbe {
    let open = guest_file_open_cmd(EK_PATH);
    let reply = match domain_qemu_agent_command(session, dom, &open, AGENT_TIMEOUT_DEFAULT).await {
        Ok(Some(reply)) => reply,
        // No agent, or no file yet. Indistinguishable here and treated the
        // same: ask again later.
        Ok(None) | Err(_) => return EkProbe::NotPublished,
    };
    let Some(handle) = parse_file_handle(&reply) else {
        return EkProbe::NotPublished;
    };

    let read = guest_file_read_cmd(handle, EK_READ_MAX);
    let read_reply = domain_qemu_agent_command(session, dom, &read, AGENT_TIMEOUT_DEFAULT).await;

    // Close whatever happened to the read: leaking guest file handles across
    // every reconcile would eventually exhaust the agent's table.
    let close = guest_file_close_cmd(handle);
    let _ = domain_qemu_agent_command(session, dom, &close, AGENT_TIMEOUT_DEFAULT).await;

    let Ok(Some(r)) = read_reply else {
        return EkProbe::NotPublished;
    };
    let Some(certs) = parse_ek_pems(&r) else {
        return EkProbe::NotPublished;
    };
    ek_probe_from_certificates(certs, domain_name, domain_uuid)
}

/// Decide which of the two negative answers a failed open meant.
///
/// The only way to separate "no marker" from "no agent" is to ask the agent
/// something that succeeds when it is alive. A ping costs one extra round
/// trip and is paid only on the negative path — which is the common one
/// while a Deferred member installs, and the reason this distinction exists
/// at all: `AgentUnreachable` and `NotAnnounced` drive different requeue
/// cadences (ADR-0043 Decision 8).
async fn classify_open_failure<S: Io>(session: &mut Session<S>, dom: &Domain) -> GuestProbe {
    match domain_qemu_agent_command(session, dom, &guest_ping_cmd(), AGENT_TIMEOUT_DEFAULT).await {
        Ok(Some(_)) => GuestProbe::NotAnnounced,
        Ok(None) | Err(_) => GuestProbe::AgentUnreachable,
    }
}

#[cfg(test)]
#[path = "guest_tests.rs"]
mod guest_tests;
