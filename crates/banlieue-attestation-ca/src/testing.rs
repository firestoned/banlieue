// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Test support, behind the `testing` feature: play the upstream PKI that
//! signs a host's CSR (ADR-0146 Decision 7), so a crate that installs a host
//! CA can be tested without OpenBao, and the PKI that signs a guest's node
//! certificate (ADR-0193). Never part of a production build.

use std::time::{Duration, SystemTime};

use crate::testutil::{
    LeafOpts, UpstreamOpts, pki_sign_leaf, upstream_intermediate, upstream_root, upstream_sign,
};

const ROOT_CN: &str = "test-attestation-root";
const SECONDS_PER_DAY: u64 = 86_400;
const VALID_FOR_DAYS: u64 = 365;

/// Sign `csr_pem` as a well-behaved upstream PKI would at `now`: an
/// intermediate named by the request, `CA:TRUE`, path length 0, `keyCertSign`,
/// valid for a year. Returns the host certificate followed by a fresh
/// self-signed root, as `sign-intermediate` plus the issuing chain would.
///
/// # Panics
/// On a request that does not parse: this is for tests.
#[must_use]
pub fn upstream_sign_csr(csr_pem: &str, now: SystemTime) -> String {
    let (root_key, root_pem) = upstream_root(ROOT_CN);
    let opts = UpstreamOpts {
        not_before: now - Duration::from_secs(SECONDS_PER_DAY),
        not_after: now + Duration::from_secs(VALID_FOR_DAYS * SECONDS_PER_DAY),
        ..UpstreamOpts::good()
    };
    let host = upstream_sign(csr_pem, &root_key, ROOT_CN, &opts);
    format!("{host}{root_pem}")
}

/// A node certificate the way OpenBao's PKI `sign/<role>` would answer it
/// (ADR-0193): returns `(certificate, issuing_ca, root)`, PEM, where the leaf
/// carries `common_name` and the one URI SAN `uri_san`, is issued by a fresh
/// intermediate, which a fresh self-signed root signed.
///
/// # Panics
/// On a request that does not parse: this is for tests.
#[must_use]
pub fn pki_sign_node_certificate(
    csr_pem: &str,
    common_name: &str,
    uri_san: &str,
    now: SystemTime,
) -> (String, String, String) {
    const ISSUER_CN: &str = "test-node-attestation-intermediate";
    let (root_key, root_pem) = upstream_root(ROOT_CN);
    let (issuer_key, issuer_pem) = upstream_intermediate(ISSUER_CN, &root_key, ROOT_CN);
    let leaf = pki_sign_leaf(
        csr_pem,
        &issuer_key,
        ISSUER_CN,
        &LeafOpts::good(common_name, uri_san),
        now,
    );
    (leaf, issuer_pem, root_pem)
}

/// A guest's request the way `mediatore node-cert fetch` makes it: a fresh EC
/// P-256 key and a CSR for it, PEM. Returns the CSR and the key's SEC1 point.
#[must_use]
pub fn guest_csr() -> (String, Vec<u8>) {
    let key = crate::testutil::new_key();
    let csr = crate::testutil::csr_for(&key, "CN=guest");
    (
        csr,
        key.verifying_key().to_sec1_point(false).as_bytes().to_vec(),
    )
}
