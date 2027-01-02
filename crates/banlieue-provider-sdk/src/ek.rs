// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! vTPM endorsement key certificate checks shared by the KVM providers
//! (ADR-0045 Decision 3, ADR-0065 Decision 1).
//!
//! Both libvirt and the Cloud Hypervisor provider have swtpm mint the EK
//! certificate with `swtpm_setup --vmid <name>:<uuid>`, and
//! `swtpm_localca` puts that string in the subject CN.

/// The subject CN a machine's EK certificate must carry (ADR-0045 Decision 3).
///
/// libvirt invokes `swtpm_setup --vmid <domain-name>:<domain-uuid>`, and
/// `swtpm_localca` puts that string in the certificate's subject CN. Both
/// halves are values banlieue itself assigned when it defined the domain,
/// which is what makes the check meaningful: a guest reporting another
/// member's certificate is caught without any cryptography.
#[must_use]
pub fn expected_ek_cn(domain_name: &str, domain_uuid: &str) -> String {
    format!("{domain_name}:{domain_uuid}")
}

/// Whether `pem` is a certificate issued to exactly this domain.
///
/// False for anything that is not a parseable certificate, so a caller can
/// use this as the single gate before publishing (ADR-0045 Decision 3).
#[must_use]
pub fn ek_cn_matches(pem: &str, domain_name: &str, domain_uuid: &str) -> bool {
    let Ok((_, parsed)) = x509_parser::pem::parse_x509_pem(pem.as_bytes()) else {
        return false;
    };
    let Ok(cert) = parsed.parse_x509() else {
        return false;
    };
    let expected = expected_ek_cn(domain_name, domain_uuid);
    cert.subject()
        .iter_common_name()
        .filter_map(|cn| cn.as_str().ok())
        .any(|cn| cn == expected)
}

/// Most EK certificates one vTPM reports (ADR-0045 Decision 1, amended).
///
/// swtpm issues one RSA-2048 certificate (NV `0x01c00002`) and one ECC
/// P-384 certificate (NV `0x01c00016`). A report with more is not describing
/// a vTPM, and publishes nothing rather than an arbitrary subset.
pub const EK_CERTS_MAX: usize = 2;

/// Most PEM blocks examined in one report, valid or not. Bounds the work a
/// guest can cause whatever its file holds.
const EK_PEM_BLOCKS_SCANNED: usize = 8;

/// One PEM block as a published certificate, or `None`.
///
/// Re-encoded from the DER that actually parsed, rather than returned as any
/// slice of the guest's buffer. Slicing is what an earlier version did and it
/// was wrong in a way that is easy to miss: `x509_parser` SKIPS leading lines
/// that do not begin a PEM block and counts them in its position, so
/// "junk\n<valid cert>" sliced back to a string that still carried the junk,
/// still matched on CN, and was published. Re-encoding makes each published
/// value exactly one certificate by construction: there is no input layout
/// that can smuggle bytes past it.
fn certificate_from_block(pem: &x509_parser::pem::Pem) -> Option<String> {
    // A `PRIVATE KEY` block is valid PEM and is not a certificate.
    if pem.label != "CERTIFICATE" {
        return None;
    }
    // Parses as X.509, or it is not a certificate whatever its label says.
    pem.parse_x509().ok()?;
    Some(crate::pem::der_to_pem(&pem.contents))
}

/// Normalise and validate a PEM certificate, or `None`.
///
/// The first PEM block only, for a file that holds one certificate (the
/// Cloud Hypervisor host's EK CA). A guest's EK report goes through
/// [`parse_ek_pems_str`], which keeps every certificate in it.
#[must_use]
pub fn parse_ek_pem_str(text: &str) -> Option<String> {
    let (_, pem) = x509_parser::pem::parse_x509_pem(text.as_bytes()).ok()?;
    certificate_from_block(&pem)
}

/// Every certificate in a guest's EK report, normalised, or `None`
/// (ADR-0045 Decision 1, amended).
///
/// A vTPM from swtpm has two EK certificates, RSA and ECC, and the guest
/// writes both into one file. Each `CERTIFICATE` block that parses as X.509
/// is kept, in order, once; anything else (other PEM labels, bad base64,
/// lines outside blocks) is skipped. At most [`EK_PEM_BLOCKS_SCANNED`]
/// blocks are looked at. `None` when nothing qualifies, or when more than
/// [`EK_CERTS_MAX`] do.
///
/// This does not check the subject: a caller publishes the list only when
/// every certificate passes [`ek_cn_matches`].
#[must_use]
pub fn parse_ek_pems_str(text: &str) -> Option<Vec<String>> {
    let mut certs: Vec<String> = Vec::new();
    let blocks =
        x509_parser::pem::Pem::iter_from_buffer(text.as_bytes()).take(EK_PEM_BLOCKS_SCANNED);
    for pem in blocks.flatten() {
        let Some(cert) = certificate_from_block(&pem) else {
            continue;
        };
        if !certs.contains(&cert) {
            certs.push(cert);
        }
    }
    if certs.is_empty() || certs.len() > EK_CERTS_MAX {
        return None;
    }
    Some(certs)
}

#[cfg(test)]
#[path = "ek_tests.rs"]
mod ek_tests;
