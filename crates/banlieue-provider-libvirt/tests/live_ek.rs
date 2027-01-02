// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The vTPM endorsement-certificate read path, against a **real guest with a
//! real swtpm** (ADR-0045).
//!
//! Everything offline proves something weaker. `guest_tests.rs` parses a real
//! `swtpm_localca` certificate, but one this repository pasted in, against
//! replies it wrote itself — so it proves the interpretation is
//! self-consistent, not that a live vTPM produces something matching it.
//! `libvirtmachine_tests.rs` drives the gating through `FakeMachineClient`,
//! which proves the ordering and nothing about swtpm.
//!
//! What only this can show is the claim ADR-0045 actually rests on: that
//! libvirt, given the domain XML banlieue emits, starts an swtpm whose
//! certificate carries subject CN `<domain-name>:<domain-uuid>` — both
//! values banlieue itself assigned. If libvirt ever changes what it passes
//! as `--vmid`, every offline test here still passes and this one fails,
//! which is the entire point of it existing.
//!
//! ```sh
//! LIBVIRT_HOST=bar.foo.io \
//! LIBVIRT_TLS_DIR="$HOME/.config/banlieue/<host>/libvirt" \
//! LIBVIRT_POOL=k0s-bootstrap \
//! LIBVIRT_SOURCE_VOLUME=debian-13-genericcloud-amd64.qcow2 \
//!   cargo test -p banlieue-provider-libvirt --test live_ek -- --ignored --nocapture
//! ```
//!
//! **The host must have swtpm configured** (`swtpm`, `swtpm-tools`; see
//! `scripts/bootstrap-libvirt-host.sh`). Without it the domain will not
//! start at all, and the failure says so rather than blaming the read path.
//!
//! **The image does not have to ship anything** — the NoCloud seed installs
//! `tpm2-tools` and exports the certificate, which is exactly the guest-side
//! contract ADR-0045 Decision 2 defines. A production image carries the same
//! two lines in its cloud-config layer rather than in a test seed.

use std::time::{Duration, Instant};

use banlieue_api::common::ProviderReference;
use banlieue_api::infrastructure::LibvirtMachineSpec;
use banlieue_libvirt::{AGENT_TIMEOUT_DEFAULT, Session, domain_qemu_agent_command};
use banlieue_provider_libvirt::guest::{EK_PATH, EkProbe, expected_ek_cn, read_ek_certificate};
use banlieue_provider_libvirt::machine_client::SessionMachineClient;
use banlieue_provider_libvirt::reconciler::libvirtmachine::{converge, finalize_backend};
use tokio::io::{AsyncRead, AsyncWrite};

mod common;
use common::{base_spec, load_identity, open_session, os_disk, settings};

/// The agent starts late in boot; the package install and the NV read land
/// later still.
const READY_TIMEOUT: Duration = Duration::from_secs(420);
const POLL_INTERVAL: Duration = Duration::from_secs(5);
/// Overlay size. Must be at least the backing image's virtual size.
const DISK_GIB: u32 = 40;
/// NV index holding the RSA-2048 EK certificate, per the TCG EK Credential
/// Profile.
const EK_NV_INDEX_RSA: &str = "0x01c00002";
/// NV index holding swtpm's ECC P-384 EK certificate. Not `0x01c0000a`,
/// which is the P-256 index ADR-0045 first named: swtpm creates a P-384 key.
const EK_NV_INDEX_ECC: &str = "0x01c00016";
/// swtpm's `--create-ek-cert` issues one RSA and one ECC certificate, and
/// the guest exports both.
const EK_CERTS_EXPECTED: usize = 2;

/// The guest-side half of ADR-0045 Decision 2.
///
/// Exports both certificates from the vTPM's NVRAM to [`EK_PATH`], RSA
/// first, so banlieue can read them with the ADR-0043 read-only path. The
/// file is renamed into place in one step: banlieue stops reading once a
/// certificate is recorded, so a read between the two writes would record
/// the RSA certificate alone for good. A production image carries these same
/// steps in its cloud-config layer (`examples/21-…`). The ECC read is not
/// optional here, as it is in the example: this test proves swtpm has it.
fn seed() -> String {
    format!(
        "#cloud-config\n\
package_update: true\n\
packages:\n\
  - qemu-guest-agent\n\
  - tpm2-tools\n\
runcmd:\n\
  - [ systemctl, enable, --now, qemu-guest-agent ]\n\
  - [ mkdir, -p, /run/banlieue ]\n\
  - [ sh, -c, \"tpm2_nvread {EK_NV_INDEX_RSA} -o /run/banlieue/ek-rsa.der\" ]\n\
  - [ sh, -c, \"openssl x509 -inform DER -in /run/banlieue/ek-rsa.der -out {EK_PATH}.tmp\" ]\n\
  - [ sh, -c, \"tpm2_nvread {EK_NV_INDEX_ECC} -o /run/banlieue/ek-ecc.der\" ]\n\
  - [ sh, -c, \"openssl x509 -inform DER -in /run/banlieue/ek-ecc.der >> {EK_PATH}.tmp\" ]\n\
  - [ mv, -f, {EK_PATH}.tmp, {EK_PATH} ]\n"
    )
}

fn spec(domain_name: &str, pool: &str, source_volume: &str) -> LibvirtMachineSpec {
    LibvirtMachineSpec {
        provider_ref: ProviderReference {
            name: "live-ek-test".to_string(),
            namespace: None,
        },
        // The point of this test.
        tpm_enabled: true,
        disks: vec![os_disk(DISK_GIB)],
        user_data: Some(seed()),
        ..base_spec(domain_name, pool, source_volume)
    }
}

#[tokio::test]
#[ignore = "boots a real guest with a vTPM; needs LIBVIRT_HOST, LIBVIRT_TLS_DIR, LIBVIRT_SOURCE_VOLUME and swtpm on the host"]
async fn a_real_swtpm_certificate_is_read_and_bound_to_its_domain() {
    let Some((host, dir, pool, source_volume)) = settings() else {
        panic!("set LIBVIRT_HOST, LIBVIRT_TLS_DIR and LIBVIRT_SOURCE_VOLUME");
    };
    let identity = load_identity(&dir);

    // Two sessions: a session carries one in-flight call, so sharing would
    // interleave the agent poll with whatever converge is doing.
    let mut client = SessionMachineClient::new(open_session(&host, &identity).await);

    let mut agent_session = open_session(&host, &identity).await;

    let domain_name = format!(
        "ekcheck-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs()
    );
    let spec = spec(&domain_name, &pool, &source_volume);
    eprintln!("booting {domain_name} (vTPM enabled) from {source_volume}");

    let outcome = converge(&mut client, &spec, false, false).await;
    let result = match &outcome {
        Ok(observed) => exercise(&mut agent_session, &observed.domain, &spec.domain_name).await,
        // A host without swtpm fails here, at domain start — say so, rather
        // than letting it read as a broken read path.
        Err(e) => Err(format!(
            "converge failed: {e}\n\
             If this is a domain-start failure, check that the host has swtpm \
             and swtpm-tools installed (scripts/bootstrap-libvirt-host.sh) — a \
             vTPM-enabled domain cannot start without them."
        )),
    };

    eprintln!("tearing down {domain_name}");
    let torn = finalize_backend(&mut client, &spec).await;

    if let Err(why) = result {
        panic!("{why}");
    }
    torn.expect("teardown");
    eprintln!("  ✓ both EK certificates read from a real vTPM and bound to its domain");
}

/// Wait for the guest to export its certificate, then read it the way the
/// reconciler does.
async fn exercise<S>(
    session: &mut Session<S>,
    domain: &banlieue_libvirt::Domain,
    domain_name: &str,
) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let uuid = format_uuid(&domain.uuid);
    let expected = expected_ek_cn(domain_name, &uuid);
    eprintln!("  expecting subject CN {expected}");

    let deadline = Instant::now() + READY_TIMEOUT;
    let mut last = EkProbe::NotPublished;
    while Instant::now() < deadline {
        last = read_ek_certificate(session, domain, domain_name, &uuid).await;
        match &last {
            EkProbe::Published(certs) => {
                // The assertion that matters: certificates a real swtpm
                // issued, whose CN is what banlieue named the domain.
                for pem in certs {
                    assert!(
                        pem.contains("BEGIN CERTIFICATE"),
                        "published value must be PEM (missing header, len={})",
                        pem.len()
                    );
                }
                // Both of swtpm's certificates, not just the first block of
                // the file: the ECC one was silently dropped before.
                if certs.len() != EK_CERTS_EXPECTED || certs[0] == certs[1] {
                    return Err(format!(
                        "expected {EK_CERTS_EXPECTED} distinct certificates (RSA at \
                         {EK_NV_INDEX_RSA}, ECC P-384 at {EK_NV_INDEX_ECC}), got {}",
                        certs.len()
                    ));
                }
                eprintln!(
                    "  ✓ {} certificate(s) published, CN matches {expected}",
                    certs.len()
                );
                return Ok(());
            }
            // Fail fast: a mismatch will not fix itself by waiting, and it
            // is the one outcome that means libvirt's --vmid changed shape.
            EkProbe::Mismatch => {
                return Err(format!(
                    "the guest exported a certificate whose subject CN is NOT {expected}.\n\
                     libvirt passes `--vmid <domain-name>:<domain-uuid>` to swtpm_setup and \
                     swtpm_localca puts it in the CN (ADR-0045 Decision 3). If libvirt changed \
                     what it passes, ADR-0045's binding check needs updating — this test is \
                     what exists to catch that."
                ));
            }
            EkProbe::NotPublished => {
                eprintln!("  … waiting for the guest to export {EK_PATH}");
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        }
    }

    // Distinguish "no agent" from "agent up, no certificate": they send
    // whoever reads this to completely different places.
    let agent_up = domain_qemu_agent_command(
        session,
        domain,
        r#"{"execute":"guest-ping"}"#,
        AGENT_TIMEOUT_DEFAULT,
    )
    .await
    .is_ok_and(|r| r.is_some());

    Err(if agent_up {
        format!(
            "qemu-guest-agent is answering but {EK_PATH} never appeared within {}s \
             (last probe: {last:?}).\n\
             This is a GUEST gap, not a bug in the read path: the image must export \
             its EK certificates from NV {EK_NV_INDEX_RSA} and {EK_NV_INDEX_ECC} (ADR-0045 Decision 2). Check \
             that tpm2-tools installed and that the domain really has a vTPM.",
            READY_TIMEOUT.as_secs()
        )
    } else {
        format!(
            "qemu-guest-agent never answered within {}s, so this says NOTHING about \
             the EK read path.\n\
             Check firmware against the image (LIBVIRT_FIRMWARE=bios|efi), that the \
             overlay is at least the backing image's virtual size, and that the guest \
             can reach a package mirror.",
            READY_TIMEOUT.as_secs()
        )
    })
}

/// libvirt's canonical hyphenated UUID form — the same rendering
/// `LibvirtMachineStatus.domainUuid` carries, and the half of the expected
/// subject CN that comes from libvirt rather than from the spec.
fn format_uuid(raw: &[u8; 16]) -> String {
    let h = |r: &[u8]| r.iter().map(|b| format!("{b:02x}")).collect::<String>();
    format!(
        "{}-{}-{}-{}-{}",
        h(&raw[0..4]),
        h(&raw[4..6]),
        h(&raw[6..8]),
        h(&raw[8..10]),
        h(&raw[10..16])
    )
}
