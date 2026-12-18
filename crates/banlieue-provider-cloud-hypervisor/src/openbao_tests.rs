// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `openbao.rs`, against a throwaway HTTP server on loopback.
//! The real client refuses `http://`; these build it through the test-only
//! constructor that does not.

#[cfg(test)]
mod tests {
    use super::super::*;
    use banlieue_attestation_ca::{GuestSigner, RateLimit, RemoteSigner, SignError};
    use std::sync::{Arc, Mutex};
    use std::time::SystemTime;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// What the fake TokenRequest hands out: audience-scoped, one per login.
    const JWT: &str = "eyJ.aud-openbao.first-never-printed";
    const JWT_RENEWED: &str = "eyJ.aud-openbao.second-never-printed";
    /// The host's API token, on disk where the kubeconfig reads it. It must
    /// never reach OpenBao.
    const HOST_API_TOKEN: &str = "eyJ.aud-apiserver.host-token-never-sent";
    const CLIENT_TOKEN: &str = "s.one-use-token-never-printed";
    const UID: &str = "0b6f9f0e-2c64-4c61-9f43-0a1b2c3d4e5f";
    const SAN: &str =
        "x509pop://sandbox.example.com/provider/banlieue-provider-cloud-hypervisor-host-a";
    const CSR: &str =
        "-----BEGIN CERTIFICATE REQUEST-----\nAAAA\n-----END CERTIFICATE REQUEST-----\n";
    const CERT: &str = "-----BEGIN CERTIFICATE-----\nLEAF\n-----END CERTIFICATE-----\n";
    const ISSUER: &str = "-----BEGIN CERTIFICATE-----\nISSUER\n-----END CERTIFICATE-----\n";
    const ROOT: &str = "-----BEGIN CERTIFICATE-----\nROOT\n-----END CERTIFICATE-----\n";
    const SECRET_BODY: &str = "an error body that echoes the request";

    /// One request the fake server saw.
    #[derive(Clone, Debug)]
    struct Seen {
        method: String,
        path: String,
        token: Option<String>,
        body: String,
    }

    /// A canned reply: status and body.
    type Reply = (u16, String);
    /// A reply computed from the request.
    type Responder = Box<dyn Fn(&Seen) -> Reply + Send>;

    fn fixed(reply: Reply) -> Responder {
        Box::new(move |_| reply.clone())
    }

    /// Serve `replies`, one per request in order, on a loopback port.
    async fn serve(replies: Vec<Responder>) -> (String, Arc<Mutex<Vec<Seen>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            for respond in replies {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let (head_end, content_length) = loop {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break (0, 0);
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..i]).to_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        break (i + 4, len);
                    }
                };
                while buf.len() < head_end + content_length {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                let first = head.lines().next().unwrap_or_default().to_string();
                let mut parts = first.split(' ');
                let method = parts.next().unwrap_or_default().to_string();
                let path = parts.next().unwrap_or_default().to_string();
                let token = head.lines().find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("x-vault-token")
                        .then(|| v.trim().to_string())
                });
                let seen = Seen {
                    method,
                    path,
                    token,
                    body: String::from_utf8_lossy(&buf[head_end..]).to_string(),
                };
                let (status, body) = respond(&seen);
                log.lock().unwrap().push(seen);
                let reply = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(reply.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        (addr, seen)
    }

    fn login_ok() -> Responder {
        fixed((
            200,
            format!(r#"{{"auth":{{"client_token":"{CLIENT_TOKEN}"}}}}"#),
        ))
    }

    fn sign_ok() -> Responder {
        let body = serde_json::json!({"data": {
            "certificate": CERT,
            "issuing_ca": ISSUER,
            "ca_chain": [ISSUER, ROOT],
        }});
        fixed((200, body.to_string()))
    }

    fn revoke_ok() -> Responder {
        fixed((204, String::new()))
    }

    fn route() -> SigningRoute {
        SigningRoute {
            auth_mount: "kubernetes".into(),
            auth_role: "banlieue-node-certificates".into(),
            pki_mount: "pki-x509pop".into(),
            pki_role: "x509pop-node".into(),
            ttl: "86400s".into(),
        }
    }

    /// A fake TokenRequest: hands out the queued tokens in order, records
    /// the audience asked for, or fails.
    struct FakeTokens {
        audience: String,
        queue: Mutex<Vec<String>>,
        asked: Arc<Mutex<Vec<String>>>,
    }

    impl LoginToken for FakeTokens {
        fn login_token(
            &self,
        ) -> impl std::future::Future<Output = Result<String, OpenBaoError>> + Send {
            self.asked.lock().unwrap().push(self.audience.clone());
            let next = {
                let mut q = self.queue.lock().unwrap();
                (!q.is_empty()).then(|| q.remove(0))
            };
            std::future::ready(next.ok_or_else(|| {
                OpenBaoError("token request for audience \"openbao\": 403 Forbidden".into())
            }))
        }
    }

    struct Rig {
        _tmp: tempfile::TempDir,
        asked: Arc<Mutex<Vec<String>>>,
        issuer: OpenBaoIssuer<FakeTokens>,
    }

    fn rig_with(addr: &str, tokens: &[&str]) -> Rig {
        // The host's API token sits on disk, as on a real host, to prove it is not read.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("token"), HOST_API_TOKEN).unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let fake = FakeTokens {
            audience: "openbao".into(),
            queue: Mutex::new(tokens.iter().map(|t| (*t).to_string()).collect()),
            asked: asked.clone(),
        };
        let client = Client::new_plain_http_for_tests(addr, "test").unwrap();
        let issuer = OpenBaoIssuer::with_client(client, route(), fake).unwrap();
        Rig {
            _tmp: tmp,
            asked,
            issuer,
        }
    }

    fn rig(addr: &str) -> Rig {
        rig_with(addr, &[JWT, JWT_RENEWED])
    }

    fn request() -> IssueRequest<'static> {
        IssueRequest {
            csr_pem: CSR,
            common_name: UID,
            uri_san: SAN,
        }
    }

    fn json(s: &Seen) -> serde_json::Value {
        serde_json::from_str(&s.body).unwrap_or(serde_json::Value::Null)
    }

    #[tokio::test]
    async fn a_kubernetes_login_then_one_signing_with_exactly_the_five_parameters() {
        let (addr, seen) = serve(vec![login_ok(), sign_ok(), revoke_ok()]).await;
        let r = rig(&addr);
        let issued = r.issuer.issue(&request()).await.unwrap();
        assert_eq!(issued.certificate, CERT);
        assert_eq!(issued.chain, vec![ISSUER.to_string(), ROOT.to_string()]);

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        // 1. The login: the role and the ServiceAccount token as the file holds it, trimmed.
        assert_eq!(seen[0].method, "POST");
        assert_eq!(seen[0].path, "/v1/auth/kubernetes/login");
        assert_eq!(
            json(&seen[0]),
            serde_json::json!({"role": "banlieue-node-certificates", "jwt": JWT})
        );
        assert_eq!(seen[0].token, None, "the login carries no token");
        // 2. The signing: exactly these parameters, under the one-use token.
        assert_eq!(seen[1].path, "/v1/pki-x509pop/sign/x509pop-node");
        assert_eq!(seen[1].token.as_deref(), Some(CLIENT_TOKEN));
        assert_eq!(
            json(&seen[1]),
            serde_json::json!({
                "csr": CSR,
                "common_name": UID,
                "uri_sans": SAN,
                "exclude_cn_from_sans": true,
                "ttl": "86400s",
            })
        );
        // 3. The token is revoked.
        assert_eq!(seen[2].path, "/v1/auth/token/revoke-self");
        assert_eq!(seen[2].token.as_deref(), Some(CLIENT_TOKEN));
    }

    #[tokio::test]
    async fn every_login_carries_a_fresh_audience_scoped_token_never_the_host_token() {
        let (addr, seen) = serve(vec![
            login_ok(),
            sign_ok(),
            revoke_ok(),
            login_ok(),
            sign_ok(),
            revoke_ok(),
        ])
        .await;
        let r = rig(&addr);
        r.issuer.issue(&request()).await.unwrap();
        r.issuer.issue(&request()).await.unwrap();
        assert_eq!(
            *r.asked.lock().unwrap(),
            vec!["openbao".to_string(), "openbao".to_string()],
            "one TokenRequest per login, for OpenBao's audience"
        );
        let seen = seen.lock().unwrap();
        assert_eq!(json(&seen[0])["jwt"], JWT);
        assert_eq!(json(&seen[3])["jwt"], JWT_RENEWED);
        for s in seen.iter() {
            assert!(
                !s.body.contains(HOST_API_TOKEN),
                "the host's API token was sent"
            );
            assert_ne!(s.token.as_deref(), Some(HOST_API_TOKEN));
        }
    }

    #[tokio::test]
    async fn a_refused_signing_still_revokes_the_token_and_names_only_step_and_status() {
        let (addr, seen) = serve(vec![
            login_ok(),
            fixed((403, SECRET_BODY.into())),
            revoke_ok(),
        ])
        .await;
        let r = rig(&addr);
        let err = r.issuer.issue(&request()).await.unwrap_err();
        assert_eq!(err.0, "sign refused (HTTP 403)");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[2].path, "/v1/auth/token/revoke-self");
        assert_eq!(seen[2].token.as_deref(), Some(CLIENT_TOKEN));
    }

    #[tokio::test]
    async fn a_refused_login_signs_nothing_and_leaks_nothing() {
        let (addr, seen) = serve(vec![fixed((400, SECRET_BODY.into()))]).await;
        let r = rig(&addr);
        let err = r.issuer.issue(&request()).await.unwrap_err();
        assert_eq!(err.0, "login refused (HTTP 400)");
        for shown in [err.0.clone(), format!("{err:?}")] {
            for secret in [JWT, CLIENT_TOKEN, SECRET_BODY, CSR] {
                assert!(!shown.contains(secret), "{shown}");
            }
        }
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_failed_token_request_logs_in_to_nothing() {
        let (addr, seen) = serve(vec![login_ok()]).await;
        let r = rig_with(&addr, &[]);
        let err = r.issuer.issue(&request()).await.unwrap_err();
        assert!(err.0.contains("token request"), "{err}");
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_chain_falls_back_to_the_issuing_ca() {
        let body = serde_json::json!({"data": {"certificate": CERT, "issuing_ca": ISSUER}});
        let (addr, _) = serve(vec![
            login_ok(),
            fixed((200, body.to_string())),
            revoke_ok(),
        ])
        .await;
        let r = rig(&addr);
        let issued = r.issuer.issue(&request()).await.unwrap();
        assert_eq!(issued.chain, vec![ISSUER.to_string()]);
    }

    #[tokio::test]
    async fn a_reply_without_a_certificate_is_an_error() {
        let body = serde_json::json!({"data": {"issuing_ca": ISSUER}});
        let (addr, _) = serve(vec![
            login_ok(),
            fixed((200, body.to_string())),
            revoke_ok(),
        ])
        .await;
        let r = rig(&addr);
        let err = r.issuer.issue(&request()).await.unwrap_err();
        assert_eq!(err.0, "sign: the reply carries no certificate");
    }

    #[tokio::test]
    async fn an_oversized_reply_is_refused_unread() {
        let huge = "x".repeat(MAX_RESPONSE_BYTES + 1);
        let (addr, _) = serve(vec![fixed((200, huge))]).await;
        let r = rig(&addr);
        let err = r.issuer.issue(&request()).await.unwrap_err();
        assert!(err.0.starts_with("login: reply larger than"), "{err}");
    }

    /// End to end: a real guest CSR through the remote signer, the HTTP
    /// issuer and a fake OpenBao that signs what it is sent.
    #[tokio::test]
    async fn the_remote_signer_answers_what_openbao_signed_and_refuses_another_san() {
        let pki_sign = |san_override: Option<&'static str>| -> Responder {
            Box::new(move |seen: &Seen| {
                let body = json(seen);
                let san = san_override.unwrap_or_else(|| body["uri_sans"].as_str().unwrap());
                let (leaf, issuing, root) =
                    banlieue_attestation_ca::testing::pki_sign_node_certificate(
                        body["csr"].as_str().unwrap(),
                        body["common_name"].as_str().unwrap(),
                        san,
                        SystemTime::now(),
                    );
                let reply = serde_json::json!({"data": {
                    "certificate": leaf,
                    "issuing_ca": issuing,
                    "ca_chain": [issuing, root],
                }});
                (200, reply.to_string())
            })
        };
        let other =
            "x509pop://sandbox.example.com/provider/banlieue-provider-cloud-hypervisor-host-b";
        let (addr, _) = serve(vec![
            login_ok(),
            pki_sign(None),
            revoke_ok(),
            login_ok(),
            pki_sign(Some(other)),
            revoke_ok(),
        ])
        .await;
        let r = rig(&addr);
        let signer = RemoteSigner::new(r.issuer, SAN.to_string(), RateLimit::default()).unwrap();
        let (csr, _) = banlieue_attestation_ca::testing::guest_csr();
        let reply = signer
            .sign_request(csr.as_bytes(), UID, SystemTime::now())
            .await
            .unwrap();
        assert_eq!(
            reply.matches("BEGIN CERTIFICATE").count(),
            2,
            "the leaf and the intermediate, not the root"
        );
        let refused = signer
            .sign_request(csr.as_bytes(), UID, SystemTime::now())
            .await
            .unwrap_err();
        assert_eq!(refused, SignError::BadIssued);
    }

    fn no_tokens() -> FakeTokens {
        FakeTokens {
            audience: "openbao".into(),
            queue: Mutex::new(vec![JWT.into()]),
            asked: Arc::default(),
        }
    }

    #[test]
    fn only_a_bare_https_origin_is_accepted() {
        assert!(Client::new("https://bao.example.com:8200", "t").is_ok());
        for bad in [
            "http://bao.example.com:8200",
            "https://user:pw@bao.example.com",
            "https://bao.example.com/v1",
            "https://bao.example.com/?x=1",
            "not a url",
        ] {
            assert!(Client::new(bad, "t").is_err(), "{bad}");
        }
    }

    #[test]
    fn a_mount_or_role_that_could_leave_its_place_is_refused() {
        for bad in [
            SigningRoute {
                pki_mount: "../sys".into(),
                ..route()
            },
            SigningRoute {
                pki_role: "a/b".into(),
                ..route()
            },
            SigningRoute {
                auth_role: String::new(),
                ..route()
            },
            SigningRoute {
                auth_mount: "kube rnetes".into(),
                ..route()
            },
        ] {
            let client = Client::new("https://bao.example.com", "t").unwrap();
            assert!(
                OpenBaoIssuer::with_client(client, bad.clone(), no_tokens()).is_err(),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn debug_names_no_secret() {
        let client = Client::new("https://bao.example.com", "t").unwrap();
        let issuer = OpenBaoIssuer::with_client(client, route(), no_tokens()).unwrap();
        let shown = format!("{issuer:?}");
        assert!(shown.contains("bao.example.com") && shown.contains("x509pop-node"));
        assert!(!shown.contains(JWT) && !shown.contains(CLIENT_TOKEN));
    }

    #[test]
    fn mount_paths_and_segments() {
        assert!(valid_path("pki/x509pop"));
        assert!(!valid_path("pki//x509pop"));
        assert!(!valid_path(".."));
        assert!(valid_segment("x509pop-node_1.a"));
        assert!(!valid_segment("a/b"));
    }
}
