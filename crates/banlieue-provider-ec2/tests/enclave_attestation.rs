// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Offline tests of what the Nitro Enclaves e2e suites rely on
//! (`tests/common/nitro.rs`): the attestation verifier, against a synthetic
//! P-384 chain signed with aws-lc-rs exactly as the AWS one is shaped
//! (COSE_Sign1, ES384, root first in `cabundle`); the console contract; the
//! CBOR reader's refusals; and the key policy rendering of the template
//! banlieue ships. No account, no cluster.

mod common;

use aws_lc_rs::rand::SystemRandom;
use aws_lc_rs::signature::{ECDSA_P384_SHA384_FIXED_SIGNING, EcdsaKeyPair};
use common::nitro::{
    AWS_NITRO_ROOT_SHA256_HEX, AttestationError, Cbor, ENCLAVE_KEY_POLICY_TEMPLATE,
    account_of_role, attestation_documents, attestation_lines, cbor_array_head, cbor_bytes,
    cbor_decode, cbor_map_head, cbor_nint, cbor_null, cbor_text, cbor_uint, enclave_errors,
    kms_answer, other_pcr, render_enclave_key_policy, sha256_hex, sig_structure,
    verify_attestation, with_actor_statement,
};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
    PKCS_ECDSA_P384_SHA384,
};

const PCR0: [u8; 48] = [0x11; 48];
const PCR1: [u8; 48] = [0x22; 48];
const PCR2: [u8; 48] = [0x33; 48];
const PUBLIC_KEY: &[u8] = b"an RSA SubjectPublicKeyInfo would be here";
const TIMESTAMP_MS: u64 = 1_766_700_000_000;
/// COSE `ES256`, which a Nitro document never uses.
const COSE_ALG_ES256_NINT: u64 = 6;
/// COSE `ES384` (-35) as a CBOR negative integer argument.
const COSE_ALG_ES384_NINT: u64 = 34;
const CONSUMER: &str = "arn:aws:iam::123456789012:role/banlieue-e2e-consumer";

/// A synthetic Nitro-shaped PKI: root, one intermediate, the signing leaf.
struct Pki {
    root: Vec<u8>,
    intermediate: Vec<u8>,
    leaf: Vec<u8>,
    leaf_signer: EcdsaKeyPair,
}

fn ca_params(cn: &str) -> CertificateParams {
    let mut p = CertificateParams::new(Vec::<String>::new()).expect("params");
    p.distinguished_name = DistinguishedName::new();
    p.distinguished_name.push(DnType::CommonName, cn);
    p.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    p
}

fn pki(root_cn: &str) -> Pki {
    let root_key = KeyPair::generate_for(&PKCS_ECDSA_P384_SHA384).expect("root key");
    let root_params = ca_params(root_cn);
    let root = root_params.self_signed(&root_key).expect("root");
    let root_issuer = Issuer::new(root_params, root_key);

    let int_key = KeyPair::generate_for(&PKCS_ECDSA_P384_SHA384).expect("intermediate key");
    let int_params = ca_params("synthetic zonal");
    let intermediate = int_params
        .signed_by(&int_key, &root_issuer)
        .expect("intermediate");
    let int_issuer = Issuer::new(int_params, int_key);

    let leaf_key = KeyPair::generate_for(&PKCS_ECDSA_P384_SHA384).expect("leaf key");
    let mut leaf_params = CertificateParams::new(Vec::<String>::new()).expect("params");
    leaf_params
        .distinguished_name
        .push(DnType::CommonName, "synthetic enclave");
    let leaf = leaf_params.signed_by(&leaf_key, &int_issuer).expect("leaf");
    let leaf_signer =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P384_SHA384_FIXED_SIGNING, &leaf_key.serialize_der())
            .expect("leaf signer");
    Pki {
        root: root.der().to_vec(),
        intermediate: intermediate.der().to_vec(),
        leaf: leaf.der().to_vec(),
        leaf_signer,
    }
}

fn payload(pki: &Pki, cabundle: &[&[u8]], pcr0: &[u8]) -> Vec<u8> {
    let mut out = cbor_map_head(9);
    out.extend(cbor_text("module_id"));
    out.extend(cbor_text("i-0123456789abcdef0-enc0123456789abcdef"));
    out.extend(cbor_text("digest"));
    out.extend(cbor_text("SHA384"));
    out.extend(cbor_text("timestamp"));
    out.extend(cbor_uint(TIMESTAMP_MS));
    out.extend(cbor_text("pcrs"));
    out.extend(cbor_map_head(3));
    for (i, v) in [(0, pcr0), (1, &PCR1[..]), (2, &PCR2[..])] {
        out.extend(cbor_uint(i));
        out.extend(cbor_bytes(v));
    }
    out.extend(cbor_text("certificate"));
    out.extend(cbor_bytes(&pki.leaf));
    out.extend(cbor_text("cabundle"));
    out.extend(cbor_array_head(cabundle.len()));
    for c in cabundle {
        out.extend(cbor_bytes(c));
    }
    out.extend(cbor_text("public_key"));
    out.extend(cbor_bytes(PUBLIC_KEY));
    out.extend(cbor_text("user_data"));
    out.extend(cbor_null());
    out.extend(cbor_text("nonce"));
    out.extend(cbor_null());
    out
}

/// Opens a CBOR map of indefinite length (RFC 8949 section 3.2.2).
const CBOR_INDEFINITE_MAP: u8 = 0xbf;
/// Ends an array or map of indefinite length.
const CBOR_BREAK: u8 = 0xff;

fn protected(alg_nint: u64) -> Vec<u8> {
    let mut out = cbor_map_head(1);
    out.extend(cbor_uint(1));
    out.extend(cbor_nint(alg_nint));
    out
}

fn cose(protected: &[u8], payload: &[u8], signature: &[u8]) -> Vec<u8> {
    let mut out = cbor_array_head(4);
    out.extend(cbor_bytes(protected));
    out.extend(cbor_map_head(0));
    out.extend(cbor_bytes(payload));
    out.extend(cbor_bytes(signature));
    out
}

fn sign(pki: &Pki, protected: &[u8], payload: &[u8]) -> Vec<u8> {
    pki.leaf_signer
        .sign(&SystemRandom::new(), &sig_structure(protected, payload))
        .expect("sign")
        .as_ref()
        .to_vec()
}

fn document(pki: &Pki) -> Vec<u8> {
    let p = protected(COSE_ALG_ES384_NINT);
    let body = payload(pki, &[&pki.root, &pki.intermediate], &PCR0);
    let sig = sign(pki, &p, &body);
    cose(&p, &body, &sig)
}

#[test]
fn a_document_signed_through_the_pinned_root_verifies_and_yields_its_pcrs() {
    let pki = pki("synthetic root");
    let doc = verify_attestation(&document(&pki), &sha256_hex(&pki.root)).expect("verifies");
    assert_eq!(doc.digest, "SHA384");
    assert_eq!(doc.timestamp_ms, TIMESTAMP_MS);
    assert_eq!(doc.pcr_hex(0), Some("11".repeat(48)));
    assert_eq!(doc.pcr_hex(2), Some("33".repeat(48)));
    assert_eq!(doc.public_key.as_deref(), Some(PUBLIC_KEY));
    assert_eq!(doc.user_data, None);
    assert_eq!(doc.cabundle.len(), 2);
}

#[test]
fn a_tagged_cose_sign1_verifies_too() {
    let pki = pki("synthetic root");
    let mut tagged = vec![0xd2]; // tag 18
    tagged.extend(document(&pki));
    assert!(verify_attestation(&tagged, &sha256_hex(&pki.root)).is_ok());
}

/// The Nitro hypervisor writes the payload as a map of indefinite length
/// (`bf` ... `ff`), measured 2026-12-28 in `ca-central-1`; older documents
/// carry a map of nine.
#[test]
fn a_document_whose_payload_is_an_indefinite_map_verifies() {
    let pki = pki("synthetic root");
    let p = protected(COSE_ALG_ES384_NINT);
    let definite = payload(&pki, &[&pki.root, &pki.intermediate], &PCR0);
    let mut body = vec![CBOR_INDEFINITE_MAP];
    body.extend(&definite[cbor_map_head(9).len()..]);
    body.push(CBOR_BREAK);
    let sig = sign(&pki, &p, &body);
    let doc = verify_attestation(&cose(&p, &body, &sig), &sha256_hex(&pki.root)).expect("verifies");
    assert_eq!(doc.pcr_hex(0), Some("11".repeat(48)));
    assert_eq!(doc.cabundle.len(), 2);
}

#[test]
fn a_document_under_another_root_is_untrusted() {
    let pki = pki("synthetic root");
    let err = verify_attestation(&document(&pki), AWS_NITRO_ROOT_SHA256_HEX).unwrap_err();
    assert!(
        matches!(&err, AttestationError::Untrusted(m) if m.contains("pinned")),
        "{err}"
    );
}

#[test]
fn a_changed_pcr_breaks_the_signature() {
    let pki = pki("synthetic root");
    let p = protected(COSE_ALG_ES384_NINT);
    let body = payload(&pki, &[&pki.root, &pki.intermediate], &PCR0);
    let sig = sign(&pki, &p, &body);
    let forged = payload(&pki, &[&pki.root, &pki.intermediate], &[0x44; 48]);
    let err = verify_attestation(&cose(&p, &forged, &sig), &sha256_hex(&pki.root)).unwrap_err();
    assert!(
        matches!(&err, AttestationError::Untrusted(m) if m.contains("COSE_Sign1")),
        "{err}"
    );
}

#[test]
fn an_algorithm_other_than_es384_is_untrusted() {
    let pki = pki("synthetic root");
    let p = protected(COSE_ALG_ES256_NINT);
    let body = payload(&pki, &[&pki.root, &pki.intermediate], &PCR0);
    let sig = sign(&pki, &p, &body);
    let err = verify_attestation(&cose(&p, &body, &sig), &sha256_hex(&pki.root)).unwrap_err();
    assert!(
        matches!(&err, AttestationError::Untrusted(m) if m.contains("ES384")),
        "{err}"
    );
}

#[test]
fn an_intermediate_from_another_pki_breaks_the_chain() {
    let pki = pki("synthetic root");
    let stranger = self::pki("synthetic root");
    let p = protected(COSE_ALG_ES384_NINT);
    let body = payload(&pki, &[&pki.root, &stranger.intermediate], &PCR0);
    let sig = sign(&pki, &p, &body);
    let err = verify_attestation(&cose(&p, &body, &sig), &sha256_hex(&pki.root)).unwrap_err();
    assert!(matches!(err, AttestationError::Untrusted(_)), "{err}");
}

#[test]
fn bytes_that_are_not_a_document_are_malformed() {
    let pki = pki("synthetic root");
    let root = sha256_hex(&pki.root);
    for bad in [&b""[..], &[0x83, 0x40, 0xa0, 0x40][..], &[0x9f, 0xff][..]] {
        assert!(
            matches!(
                verify_attestation(bad, &root),
                Err(AttestationError::Malformed(_))
            ),
            "{bad:?}"
        );
    }
}

#[test]
fn the_cbor_reader_reads_arrays_and_maps_of_indefinite_length() {
    let one = Cbor::Uint(1);
    let two = Cbor::Uint(2);
    assert_eq!(cbor_decode(&[0x9f, 0xff]), Ok(Cbor::Array(vec![])));
    assert_eq!(
        cbor_decode(&[0x9f, 0x01, 0x9f, 0x02, 0xff, 0xff]),
        Ok(Cbor::Array(vec![
            one.clone(),
            Cbor::Array(vec![two.clone()])
        ]))
    );
    assert_eq!(cbor_decode(&[0xbf, 0xff]), Ok(Cbor::Map(vec![])));
    assert_eq!(
        cbor_decode(&[0xbf, 0x01, 0x02, 0xff]),
        Ok(Cbor::Map(vec![(one, two)]))
    );
}

#[test]
fn the_cbor_reader_refuses_trailing_truncated_and_unclosed_input() {
    assert_eq!(cbor_decode(&[0x01]), Ok(Cbor::Uint(1)));
    assert_eq!(cbor_decode(&[0x38, 0x22]), Ok(Cbor::Nint(34)));
    assert_eq!(cbor_decode(&[0xf6]), Ok(Cbor::Null));
    assert!(cbor_decode(&[0x01, 0x02]).is_err(), "trailing byte");
    assert!(cbor_decode(&[0x58, 0x05, 0x00]).is_err(), "truncated bytes");
    assert!(
        cbor_decode(&[0x5f, 0x40, 0xff]).is_err(),
        "indefinite bytes"
    );
    assert!(cbor_decode(&[0xfa, 0, 0, 0, 0]).is_err(), "float");
    for (bad, why) in [
        (&[0x9f, 0x01][..], "an array without its end"),
        (&[0xbf, 0x01, 0x02][..], "a map without its end"),
        (&[0xbf, 0x01, 0xff][..], "a key without a value"),
        (&[0xff][..], "an end with nothing open"),
        (&[0x81, 0xff][..], "an end inside a definite array"),
        (&[0x9f, 0xff, 0x00][..], "trailing bytes after the end"),
        (&[0x7f, 0x61, 0x61, 0xff][..], "indefinite text"),
        (&[0x1f][..], "an indefinite integer"),
    ] {
        assert!(cbor_decode(bad).is_err(), "{why}");
    }
    assert!(cbor_decode(&[0x9f; 64]).is_err(), "nested too deep");
    assert!(
        cbor_decode(&[0x9b, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]).is_err(),
        "a count past the input is refused before allocating"
    );
    let deep: Vec<u8> = std::iter::repeat_n(0x81, 40).chain([0x01]).collect();
    assert!(cbor_decode(&deep).is_err(), "nesting");
}

#[test]
fn the_console_contract_round_trips_and_ignores_what_is_cut_or_incomplete() {
    let pki = pki("synthetic root");
    let doc = document(&pki);
    let lines = attestation_lines(7, &doc, 300);
    assert!(lines.len() > 2, "the document spans several lines");
    let mut console = String::from("[    1.0] kernel noise\n");
    // Sequence 6 lost its first chunk to the snapshot's start.
    for line in attestation_lines(6, &doc, 300).iter().skip(1) {
        console.push_str(&format!("{line}\r\n"));
    }
    // Sequence 7, out of order and behind a kernel prefix.
    for line in lines.iter().rev() {
        console.push_str(&format!("<3>[   12.5] {line}\n"));
    }
    // Sequence 8 is cut mid-line by the snapshot's end.
    let eight = attestation_lines(8, &doc, 300);
    console.push_str(&format!("{}\n", eight[0]));
    console.push_str(&eight[1][..eight[1].len() / 2]);

    let docs = attestation_documents(&console);
    assert_eq!(docs.len(), 1, "only sequence 7 is complete: {docs:?}");
    assert_eq!(docs[0].0, 7);
    assert_eq!(docs[0].1.as_deref(), Ok(doc.as_slice()));
    assert!(verify_attestation(docs[0].1.as_ref().unwrap(), &sha256_hex(&pki.root)).is_ok());
}

#[test]
fn chunks_that_disagree_mark_the_document_broken() {
    let console = "banlieue-e2e-enclave attestation 1 1/2 QUJD\n\
                   banlieue-e2e-enclave attestation 1 2/3 REVG\n";
    let docs = attestation_documents(console);
    assert_eq!(docs.len(), 1);
    assert!(docs[0].1.is_err());
}

#[test]
fn error_lines_are_reported() {
    let console = "x banlieue-e2e-enclave error nsm: device missing\n\
                   banlieue-e2e-enclave attestation 1 1/1 QUJD\n\
                   banlieue-e2e-enclave error never finished";
    assert_eq!(enclave_errors(console), vec!["nsm: device missing"]);
}

#[test]
fn the_shipped_key_policy_renders_for_the_consumer_and_pcr0() {
    let pcr0 = "ab".repeat(48);
    let policy = render_enclave_key_policy(CONSUMER, &pcr0).expect("renders");
    let value: serde_json::Value = serde_json::from_str(&policy).expect("JSON");
    let text = value.to_string();
    assert!(text.contains(CONSUMER));
    assert!(text.contains("arn:aws:iam::123456789012:root"));
    assert_eq!(
        text.matches(&pcr0).count(),
        2,
        "allow and deny both name it"
    );
    assert!(ENCLAVE_KEY_POLICY_TEMPLATE.contains("kms:RecipientAttestation:ImageSha384"));
}

#[test]
fn the_actor_statement_is_added_and_never_allows_decrypt() {
    const ACTOR: &str = "arn:aws:iam::123456789012:role/banlieue-e2e-actor";
    let shipped = render_enclave_key_policy(CONSUMER, &"ab".repeat(48)).expect("renders");
    let before: serde_json::Value = serde_json::from_str(&shipped).expect("JSON");
    let after: serde_json::Value =
        serde_json::from_str(&with_actor_statement(&shipped, ACTOR).expect("adds")).expect("JSON");
    let (before, after) = (
        before["Statement"].as_array().expect("list"),
        after["Statement"].as_array().expect("list"),
    );
    assert_eq!(after.len(), before.len() + 1);
    assert_eq!(
        &after[..before.len()],
        &before[..],
        "the shipped part is kept"
    );
    let added = &after[before.len()];
    assert_eq!(added["Principal"]["AWS"], ACTOR);
    let actions = added["Action"].as_array().expect("actions");
    assert!(actions.iter().any(|a| a == "kms:PutKeyPolicy"));
    assert!(!actions.iter().any(|a| a == "kms:Decrypt" || a == "kms:*"));
    assert!(with_actor_statement("{}", ACTOR).is_err());
}

#[test]
fn only_a_role_arn_names_the_account() {
    assert_eq!(account_of_role(CONSUMER).as_deref(), Ok("123456789012"));
    assert!(account_of_role("arn:aws:iam::123456789012:user/someone").is_err());
    assert!(account_of_role("arn:aws:sts::123456789012:assumed-role/r/s").is_err());
    assert!(render_enclave_key_policy("not-an-arn", "00").is_err());
}

#[test]
fn another_pcr_differs_in_its_last_digit_only() {
    let pcr0 = "a0".repeat(48);
    let other = other_pcr(&pcr0);
    assert_ne!(other, pcr0);
    assert_eq!(other.len(), pcr0.len());
    assert_eq!(other[..other.len() - 1], pcr0[..pcr0.len() - 1]);
    assert_ne!(other_pcr(&other), other);
}

#[test]
fn the_pinned_aws_root_fingerprint_is_a_sha256() {
    assert_eq!(AWS_NITRO_ROOT_SHA256_HEX.len(), 64);
    assert!(
        AWS_NITRO_ROOT_SHA256_HEX
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    );
}

/// Measured 2026-12-28: `CreateAlias` answers 200 with nothing in the body.
#[test]
fn an_empty_kms_answer_is_a_success_and_a_broken_one_is_not() {
    assert!(kms_answer("").expect("empty").is_null());
    assert_eq!(kms_answer(r#"{"KeyId":"k"}"#).expect("JSON")["KeyId"], "k");
    assert!(kms_answer("<html>").is_err());
}
