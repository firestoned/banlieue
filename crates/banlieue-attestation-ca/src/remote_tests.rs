// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `remote.rs`: a fake PKI stands in for OpenBao, signing with
//! a real key so the reply goes through the same parsing a real one would.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use p256::ecdsa::SigningKey;
use x509_cert::der::DecodePem;
use x509_parser::prelude::*;

use super::*;
use crate::serve::GuestSigner;
use crate::testutil::*;

const URI_SAN: &str =
    "x509pop://sandbox.example.com/provider/banlieue-provider-cloud-hypervisor-host-a";
const ISSUER_CN: &str = "node-attestation-intermediate";
const ROOT_CN: &str = "node-attestation-root";

/// One call the fake PKI saw: the CSR it was sent, the CN and the SAN.
#[derive(Clone, Debug)]
struct Seen {
    csr_pem: String,
    common_name: String,
    uri_san: String,
}

type Answer = Box<dyn Fn(&IssueRequest<'_>) -> Result<Issued, IssueError> + Send + Sync>;

struct FakePki {
    seen: Arc<Mutex<Vec<Seen>>>,
    answer: Answer,
}

impl Issuer for FakePki {
    fn issue(
        &self,
        req: &IssueRequest<'_>,
    ) -> impl std::future::Future<Output = Result<Issued, IssueError>> + Send {
        self.seen.lock().unwrap().push(Seen {
            csr_pem: req.csr_pem.to_owned(),
            common_name: req.common_name.to_owned(),
            uri_san: req.uri_san.to_owned(),
        });
        std::future::ready((self.answer)(req))
    }
}

/// The PKI's CA hierarchy: a root, and the intermediate that signs leaves.
struct Hierarchy {
    issuer_key: SigningKey,
    issuer_pem: String,
    root_pem: String,
}

fn hierarchy() -> Hierarchy {
    let (root_key, root_pem) = upstream_root(ROOT_CN);
    let (issuer_key, issuer_pem) = upstream_intermediate(ISSUER_CN, &root_key, ROOT_CN);
    Hierarchy {
        issuer_key,
        issuer_pem,
        root_pem,
    }
}

fn unused_pki() -> FakePki {
    FakePki {
        seen: Arc::default(),
        answer: Box::new(|_| Err(IssueError("unused".into()))),
    }
}

/// A signer whose PKI answers a leaf shaped by `shape`, with `chain` after it.
fn signer_with(
    shape: impl Fn(&str, &str) -> LeafOpts + Send + Sync + 'static,
    chain: impl Fn(&Hierarchy, &str) -> Vec<String> + Send + Sync + 'static,
) -> (RemoteSigner<FakePki>, Arc<Mutex<Vec<Seen>>>) {
    let h = hierarchy();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let answer: Answer = Box::new(move |req| {
        let opts = shape(req.common_name, req.uri_san);
        let leaf = pki_sign_leaf(req.csr_pem, &h.issuer_key, ISSUER_CN, &opts, now());
        Ok(Issued {
            chain: chain(&h, &leaf),
            certificate: leaf,
        })
    });
    let pki = FakePki {
        seen: seen.clone(),
        answer,
    };
    (
        RemoteSigner::new(pki, URI_SAN.to_owned(), RateLimit::default()).unwrap(),
        seen,
    )
}

fn good_signer() -> (RemoteSigner<FakePki>, Arc<Mutex<Vec<Seen>>>) {
    signer_with(LeafOpts::good, |h, _| {
        vec![h.issuer_pem.clone(), h.root_pem.clone()]
    })
}

/// The DER of every certificate in a PEM reply.
fn ders(reply: &str) -> Vec<Vec<u8>> {
    x509_cert::Certificate::load_pem_chain(reply.as_bytes())
        .unwrap()
        .iter()
        .map(|c| x509_cert::der::Encode::to_der(c).unwrap())
        .collect()
}

async fn refused_with(signer: &RemoteSigner<FakePki>) -> SignError {
    let (csr, _) = good_csr();
    signer
        .sign_request(csr.as_bytes(), SUBJECT, now())
        .await
        .unwrap_err()
}

fn cn_of(der: &[u8]) -> String {
    let (_, cert) = X509Certificate::from_der(der).unwrap();
    cert.subject()
        .iter_common_name()
        .next()
        .unwrap()
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn asks_for_the_machine_uid_and_exactly_the_configured_san() {
    let (signer, seen) = good_signer();
    let (csr, key) = good_csr();
    signer
        .sign_request(csr.as_bytes(), SUBJECT, now())
        .await
        .unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].common_name, SUBJECT);
    assert_eq!(seen[0].uri_san, URI_SAN);
    // What is forwarded is the request as parsed, re-encoded: the same key.
    let forwarded = x509_cert::request::CertReq::from_pem(seen[0].csr_pem.as_bytes()).unwrap();
    let forwarded_key = crate::signer::p256_key(&forwarded).unwrap();
    assert_eq!(&forwarded_key, key.verifying_key());
}

#[tokio::test]
async fn answers_the_leaf_then_the_intermediate_and_never_the_root() {
    let (signer, _) = good_signer();
    let (csr, key) = good_csr();
    let reply = signer
        .sign_request(csr.as_bytes(), SUBJECT, now())
        .await
        .unwrap();
    let certs = ders(&reply);
    assert_eq!(
        certs.len(),
        2,
        "leaf and intermediate; the root is excluded"
    );
    assert_eq!(cn_of(&certs[0]), SUBJECT);
    let (_, leaf) = X509Certificate::from_der(&certs[0]).unwrap();
    assert_eq!(
        leaf.public_key().subject_public_key.data.as_ref(),
        key.verifying_key().to_sec1_point(false).as_bytes()
    );
    assert_eq!(cn_of(&certs[1]), ISSUER_CN);
}

#[tokio::test]
async fn a_chain_that_repeats_the_leaf_or_an_intermediate_keeps_each_once() {
    let (signer, _) = signer_with(LeafOpts::good, |h, leaf| {
        vec![
            leaf.to_owned(),
            h.issuer_pem.clone(),
            h.issuer_pem.clone(),
            h.root_pem.clone(),
        ]
    });
    let (csr, _) = good_csr();
    let reply = signer
        .sign_request(csr.as_bytes(), SUBJECT, now())
        .await
        .unwrap();
    let certs = ders(&reply);
    assert_eq!(certs.len(), 2, "leaf once, intermediate once, no root");
    assert_eq!(cn_of(&certs[0]), SUBJECT);
    assert_eq!(cn_of(&certs[1]), ISSUER_CN);
}

#[tokio::test]
async fn an_empty_chain_answers_the_leaf_alone() {
    let (signer, _) = signer_with(LeafOpts::good, |_, _| Vec::new());
    let (csr, _) = good_csr();
    let reply = signer
        .sign_request(csr.as_bytes(), SUBJECT, now())
        .await
        .unwrap();
    assert_eq!(ders(&reply).len(), 1);
}

#[tokio::test]
async fn a_leaf_for_another_key_is_refused() {
    let (signer, _) = signer_with(
        |cn, uri| LeafOpts {
            certify: Some(new_key()),
            ..LeafOpts::good(cn, uri)
        },
        |h, _| vec![h.issuer_pem.clone()],
    );
    assert_eq!(refused_with(&signer).await, SignError::BadIssued);
}

#[tokio::test]
async fn a_leaf_with_another_common_name_is_refused() {
    let (signer, _) = signer_with(
        |_, uri| LeafOpts::good("someone-else", uri),
        |_, _| Vec::new(),
    );
    assert_eq!(refused_with(&signer).await, SignError::BadIssued);
}

#[tokio::test]
async fn a_leaf_with_two_common_names_is_refused() {
    let (signer, _) = signer_with(
        |cn, uri| LeafOpts {
            cns: vec![cn.to_owned(), "other".to_owned()],
            ..LeafOpts::good(cn, uri)
        },
        |_, _| Vec::new(),
    );
    assert_eq!(refused_with(&signer).await, SignError::BadIssued);
}

#[tokio::test]
async fn a_leaf_with_no_common_name_is_refused() {
    let (signer, _) = signer_with(
        |cn, uri| LeafOpts {
            cns: Vec::new(),
            ..LeafOpts::good(cn, uri)
        },
        |_, _| Vec::new(),
    );
    assert_eq!(refused_with(&signer).await, SignError::BadIssued);
}

#[tokio::test]
async fn a_leaf_with_another_uri_san_is_refused() {
    let (signer, _) = signer_with(
        |cn, _| {
            LeafOpts::good(
                cn,
                "x509pop://sandbox.example.com/provider/banlieue-provider-cloud-hypervisor-host-b",
            )
        },
        |_, _| Vec::new(),
    );
    assert_eq!(refused_with(&signer).await, SignError::BadIssued);
}

#[tokio::test]
async fn a_leaf_with_a_second_uri_san_is_refused() {
    let (signer, _) = signer_with(
        |cn, uri| LeafOpts {
            uris: vec![
                uri.to_owned(),
                "x509pop://sandbox.example.com/team/a".to_owned(),
            ],
            ..LeafOpts::good(cn, uri)
        },
        |_, _| Vec::new(),
    );
    assert_eq!(refused_with(&signer).await, SignError::BadIssued);
}

#[tokio::test]
async fn a_leaf_with_a_dns_san_beside_the_uri_is_refused() {
    let (signer, _) = signer_with(
        |cn, uri| LeafOpts {
            dns: vec!["host-a.example.com".to_owned()],
            ..LeafOpts::good(cn, uri)
        },
        |_, _| Vec::new(),
    );
    assert_eq!(refused_with(&signer).await, SignError::BadIssued);
}

#[tokio::test]
async fn a_leaf_without_a_san_is_refused() {
    let (signer, _) = signer_with(
        |cn, uri| LeafOpts {
            no_san: true,
            ..LeafOpts::good(cn, uri)
        },
        |_, _| Vec::new(),
    );
    assert_eq!(refused_with(&signer).await, SignError::BadIssued);
}

#[tokio::test]
async fn a_ca_leaf_is_refused() {
    let (signer, _) = signer_with(
        |cn, uri| LeafOpts {
            ca: true,
            ..LeafOpts::good(cn, uri)
        },
        |_, _| Vec::new(),
    );
    assert_eq!(refused_with(&signer).await, SignError::BadIssued);
}

#[tokio::test]
async fn a_leaf_that_may_sign_certificates_is_refused() {
    let (signer, _) = signer_with(
        |cn, uri| LeafOpts {
            key_cert_sign: true,
            ..LeafOpts::good(cn, uri)
        },
        |_, _| Vec::new(),
    );
    assert_eq!(refused_with(&signer).await, SignError::BadIssued);
}

#[tokio::test]
async fn a_chain_entry_that_is_not_a_certificate_is_refused() {
    let (signer, _) = signer_with(LeafOpts::good, |_, _| {
        vec!["-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n".to_owned()]
    });
    assert_eq!(refused_with(&signer).await, SignError::BadIssued);
}

#[tokio::test]
async fn a_leaf_field_holding_two_certificates_is_refused() {
    let h = hierarchy();
    let pki = FakePki {
        seen: Arc::default(),
        answer: Box::new(move |_| {
            Ok(Issued {
                certificate: format!("{}{}", h.issuer_pem, h.root_pem),
                chain: Vec::new(),
            })
        }),
    };
    let signer = RemoteSigner::new(pki, URI_SAN.to_owned(), RateLimit::default()).unwrap();
    assert_eq!(refused_with(&signer).await, SignError::BadIssued);
}

#[tokio::test]
async fn a_pki_failure_answers_nothing() {
    let pki = FakePki {
        seen: Arc::default(),
        answer: Box::new(|_| Err(IssueError("sign refused (HTTP 403)".into()))),
    };
    let signer = RemoteSigner::new(pki, URI_SAN.to_owned(), RateLimit::default()).unwrap();
    assert_eq!(refused_with(&signer).await, SignError::Upstream);
}

#[tokio::test]
async fn the_guest_side_checks_run_before_the_pki_is_asked() {
    let (signer, seen) = good_signer();
    let key = new_key();
    let big = vec![b'A'; crate::MAX_CSR_BYTES + 1];
    let cases: Vec<(Vec<u8>, &str, SignError)> = vec![
        (big, SUBJECT, SignError::TooLarge),
        (RSA_CSR.as_bytes().to_vec(), SUBJECT, SignError::BadKeyType),
        (P384_CSR.as_bytes().to_vec(), SUBJECT, SignError::BadKeyType),
        (
            tampered_csr(&key).into_bytes(),
            SUBJECT,
            SignError::BadSignature,
        ),
        (b"not a csr".to_vec(), SUBJECT, SignError::Malformed),
        (
            csr_for(&key, "CN=guest").into_bytes(),
            "bad subject/..",
            SignError::InvalidSubject,
        ),
    ];
    for (request, subject, want) in cases {
        let got = signer
            .sign_request(&request, subject, now())
            .await
            .unwrap_err();
        assert_eq!(got, want);
    }
    assert!(seen.lock().unwrap().is_empty(), "the PKI was never asked");
}

#[tokio::test]
async fn the_rate_limit_is_applied_before_the_pki() {
    let h = hierarchy();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let pki = FakePki {
        seen: seen.clone(),
        answer: Box::new(move |req| {
            let opts = LeafOpts::good(req.common_name, req.uri_san);
            Ok(Issued {
                certificate: pki_sign_leaf(req.csr_pem, &h.issuer_key, ISSUER_CN, &opts, now()),
                chain: Vec::new(),
            })
        }),
    };
    let limit = RateLimit {
        max_requests: 1,
        window: Duration::from_secs(60),
    };
    let signer = RemoteSigner::new(pki, URI_SAN.to_owned(), limit).unwrap();
    let (csr, _) = good_csr();
    signer
        .sign_request(csr.as_bytes(), SUBJECT, now())
        .await
        .unwrap();
    let second = signer
        .sign_request(csr.as_bytes(), SUBJECT, now())
        .await
        .unwrap_err();
    assert_eq!(second, SignError::RateLimited);
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[test]
fn a_rate_limit_that_refuses_everything_is_refused() {
    let limit = RateLimit {
        max_requests: 0,
        window: Duration::from_secs(60),
    };
    assert!(matches!(
        RemoteSigner::new(unused_pki(), URI_SAN.to_owned(), limit),
        Err(SignerConfigError::RateLimitInvalid)
    ));
}

#[test]
fn a_san_that_is_not_a_plain_uri_is_refused() {
    for bad in [
        "",
        "x509pop://td/provider/a b",
        "x509pop://td/provider/\u{e9}",
    ] {
        assert!(
            matches!(
                RemoteSigner::new(unused_pki(), bad.to_owned(), RateLimit::default()),
                Err(SignerConfigError::UriSanInvalid)
            ),
            "{bad:?}"
        );
    }
}

#[test]
fn debug_output_names_no_request_or_certificate() {
    let (csr, _) = good_csr();
    let req = IssueRequest {
        csr_pem: &csr,
        common_name: SUBJECT,
        uri_san: URI_SAN,
    };
    let shown = format!("{req:?}");
    assert!(!shown.contains("BEGIN"), "{shown}");
    assert!(shown.contains(SUBJECT));
    let issued = Issued {
        certificate: "-----BEGIN CERTIFICATE-----\nLEAFBODY\n-----END CERTIFICATE-----\n".into(),
        chain: vec!["-----BEGIN CERTIFICATE-----\nX\n-----END CERTIFICATE-----\n".into()],
    };
    let shown = format!("{issued:?}");
    assert!(
        !shown.contains("BEGIN") && !shown.contains("LEAFBODY"),
        "{shown}"
    );
    let (signer, _) = good_signer();
    let shown = format!("{signer:?}");
    assert!(shown.contains(URI_SAN), "{shown}");
}
