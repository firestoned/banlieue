// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `client.rs`: the `Provider`-to-client mapping, offline.

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use banlieue_api::banlieue::Ec2Publisher;
    use banlieue_api::common::LocalObjectReference;
    use banlieue_aws::sigv4::Credentials;
    use banlieue_aws::sts::{SESSION_DURATION, SessionCredentials};
    use banlieue_aws::{AssumeRoleConfig, FakeEc2, StaticSource};
    use k8s_openapi::ByteString;
    use k8s_openapi::api::core::v1::Secret;

    use super::super::*;
    use crate::reconciler::provider::{failure_reason, reasons};
    use crate::test_support::{self, ENDPOINT, HOME, PROVIDER, REGION, ROLE_ARN};

    const TOKEN_FILE: &str = "/var/run/secrets/aws/tokens/aws-identity-token";
    const STS_VPCE: &str =
        "https://vpce-0123456789abcdef0-abcd1234.sts.ca-central-1.vpce.amazonaws.com";

    /// A kube client that is never used to make a request.
    fn offline_client() -> kube::Client {
        let url = "http://127.0.0.1:1".parse().expect("valid URL");
        kube::Client::try_from(kube::Config::new(url)).expect("client from static config")
    }

    fn provider() -> Provider {
        test_support::provider(Default::default())
    }

    fn config(p: &Provider) -> Result<WebIdentityConfig> {
        web_identity_config(p, PathBuf::from(TOKEN_FILE))
    }

    #[test]
    fn the_default_token_path_is_where_the_operator_mounts_it() {
        assert_eq!(DEFAULT_WEB_IDENTITY_TOKEN_FILE, TOKEN_FILE);
    }

    /// ADR-0174 Decision 6: the role, the region's STS, a fifteen-minute
    /// session named after the `Provider`.
    #[test]
    fn a_provider_maps_to_its_web_identity_exchange() {
        let c = config(&provider()).expect("config");
        assert_eq!(c.region, REGION);
        assert_eq!(c.role_arn, ROLE_ARN);
        assert_eq!(c.role_session_name, format!("{HOME}.{PROVIDER}"));
        assert_eq!(c.token_file, Path::new(TOKEN_FILE));
        assert_eq!(c.session_duration, SESSION_DURATION);
        assert_eq!(SESSION_DURATION.as_secs(), 900);
        assert_eq!(
            c.sts_endpoint.as_deref(),
            Some("https://sts.ca-central-1.amazonaws.com")
        );
    }

    #[test]
    fn a_sts_vpc_endpoint_replaces_the_regional_one() {
        let mut p = provider();
        let mut ec2 = test_support::ec2();
        ec2.sts_endpoint = Some(STS_VPCE.into());
        p.spec.connection.ec2 = Some(ec2);
        assert_eq!(
            config(&p).expect("config").sts_endpoint.as_deref(),
            Some(STS_VPCE)
        );
    }

    /// The hosts that receive tokens are never taken from the `Provider` on
    /// trust, and each refusal is a `ConnectionInvalid` condition.
    #[test]
    fn a_token_destination_outside_the_region_is_refused() {
        let mut elsewhere = provider();
        elsewhere.spec.connection.endpoint = "https://ec2.example.com".into();
        let mut other_sts = provider();
        let mut ec2 = test_support::ec2();
        ec2.sts_endpoint = Some("https://sts.us-east-1.amazonaws.com".into());
        other_sts.spec.connection.ec2 = Some(ec2);
        let mut other_region = provider();
        other_region.spec.connection.endpoint = "https://ec2.us-east-1.amazonaws.com".into();
        for p in [elsewhere, other_sts, other_region] {
            let err = config(&p).expect_err("refused");
            assert!(matches!(err, Error::Invalid { .. }), "{err}");
            assert_eq!(failure_reason(&err), reasons::CONNECTION_INVALID);
        }
    }

    #[test]
    fn a_missing_ec2_block_is_refused() {
        let mut bare = provider();
        bare.spec.connection.ec2 = None;
        let err = config(&bare).expect_err("refused");
        assert_eq!(failure_reason(&err), reasons::CONNECTION_INVALID);
    }

    #[test]
    fn invalid_extra_tags_are_refused() {
        let mut p = provider();
        let mut ec2 = test_support::ec2();
        ec2.tags.insert("banlieue-owner-uid".into(), "x".into());
        p.spec.connection.ec2 = Some(ec2);
        assert!(matches!(config(&p), Err(Error::Invalid { .. })));
    }

    /// The real factory builds a client without a request, and hands the
    /// same one (and so the same cached session) back for the same
    /// connection.
    #[tokio::test]
    async fn the_http_factory_caches_one_client_per_connection() {
        install_default_crypto_provider();
        let factory = HttpClientFactory::new(PathBuf::from(TOKEN_FILE), offline_client());
        let a = factory.build(&provider()).await.expect("client");
        let b = factory.build(&provider()).await.expect("client");
        assert!(Arc::ptr_eq(&a, &b));
        let mut bad = provider();
        bad.spec.connection.endpoint = "https://ec2.example.com".into();
        assert!(factory.build(&bad).await.is_err());
    }

    /// A Service Quotas VPC endpoint is its own client (its own cache key);
    /// one outside the region is refused before any token is sent.
    #[tokio::test]
    async fn the_service_quotas_endpoint_is_part_of_the_connection() {
        install_default_crypto_provider();
        let factory = HttpClientFactory::new(PathBuf::from(TOKEN_FILE), offline_client());
        let regional = factory.build(&provider()).await.expect("client");
        let mut vpce = provider();
        let mut ec2 = test_support::ec2();
        ec2.service_quotas_endpoint = Some(
            "https://vpce-0123456789abcdef0-abcd1234.servicequotas.ca-central-1.vpce.amazonaws.com"
                .into(),
        );
        vpce.spec.connection.ec2 = Some(ec2.clone());
        let private = factory.build(&vpce).await.expect("client");
        assert!(!Arc::ptr_eq(&regional, &private));
        ec2.service_quotas_endpoint = Some("https://servicequotas.us-east-1.amazonaws.com".into());
        vpce.spec.connection.ec2 = Some(ec2);
        let err = factory.build(&vpce).await.err().expect("refused");
        assert_eq!(failure_reason(&err), reasons::CONNECTION_INVALID);
    }

    #[tokio::test]
    async fn the_static_factory_still_checks_the_connection() {
        let factory = StaticClientFactory::new(Arc::new(FakeEc2::ca_central_1()));
        factory.build(&provider()).await.expect("valid");
        let mut bad = provider();
        bad.spec.connection.endpoint = ENDPOINT.replace("ca-central-1", "eu-west-1");
        assert!(factory.build(&bad).await.is_err());
    }

    // ----- static access key mode (ADR-0185) -----------------------------------

    const SECRET: &str = "aws-keys";
    const KEY_ID: &str = "AKIDEXAMPLE";
    const SECRET_KEY: &str = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
    const SESSION: &str = "IQoJb3JpZ2luX2VjEXAMPLESESSIONTOKEN";

    fn static_provider() -> Provider {
        let mut p = provider();
        let mut ec2 = test_support::ec2();
        ec2.role_arn = None;
        p.spec.connection.ec2 = Some(ec2);
        p.spec.connection.credentials_ref = Some(LocalObjectReference {
            name: SECRET.into(),
        });
        p
    }

    fn secret(pairs: &[(&str, &str)]) -> Secret {
        Secret {
            metadata: kube::api::ObjectMeta {
                name: Some(SECRET.into()),
                namespace: Some(HOME.into()),
                ..Default::default()
            },
            data: Some(
                pairs
                    .iter()
                    .map(|(k, v)| ((*k).to_string(), ByteString(v.as_bytes().to_vec())))
                    .collect(),
            ),
            ..Default::default()
        }
    }

    #[test]
    fn the_secret_key_names_are_the_documented_ones() {
        assert_eq!(SECRET_KEY_ACCESS_KEY_ID, "accessKeyId");
        assert_eq!(SECRET_KEY_SECRET_ACCESS_KEY, "secretAccessKey");
        assert_eq!(SECRET_KEY_SESSION_TOKEN, "sessionToken");
    }

    #[test]
    fn a_credentials_ref_alone_passes_the_connection_check() {
        let p = static_provider();
        let ec2 = checked_ec2_connection(&p.spec.connection).expect("valid");
        assert!(ec2.role_arn.is_none());
        assert!(is_static_key(&p.spec.connection));
        assert!(!is_static_key(&provider().spec.connection));
    }

    #[test]
    fn naming_neither_is_connection_invalid_and_both_assumes_a_role() {
        let mut neither = static_provider();
        neither.spec.connection.credentials_ref = None;
        let err = checked_ec2_connection(&neither.spec.connection).expect_err("refused");
        assert_eq!(failure_reason(&err), reasons::CONNECTION_INVALID);

        // credentialsRef and roleArn: the key assumes the role (ADR-0185).
        let both = assume_role_provider();
        checked_ec2_connection(&both.spec.connection).expect("valid");
        assert!(both.spec.connection.ec2_assumes_role());
        assert!(is_static_key(&both.spec.connection));
    }

    #[test]
    fn web_identity_config_refuses_a_static_key_provider() {
        let err = config(&static_provider()).expect_err("no role to assume");
        assert_eq!(failure_reason(&err), reasons::CONNECTION_INVALID);
    }

    #[test]
    fn credentials_come_from_the_three_secret_keys() {
        let full = secret(&[
            ("accessKeyId", KEY_ID),
            ("secretAccessKey", SECRET_KEY),
            ("sessionToken", SESSION),
        ]);
        let c = credentials_from_secret(&full, SECRET).expect("credentials");
        assert_eq!(c.access_key_id, KEY_ID);
        assert_eq!(c.secret_access_key, SECRET_KEY);
        assert_eq!(c.session_token.as_deref(), Some(SESSION));

        let plain = secret(&[("accessKeyId", KEY_ID), ("secretAccessKey", SECRET_KEY)]);
        let c = credentials_from_secret(&plain, SECRET).expect("credentials");
        assert_eq!(c.session_token, None);
    }

    /// Values are trimmed of surrounding whitespace (a trailing newline from
    /// `echo` or a mounted file), and an empty session token is no token.
    #[test]
    fn values_are_trimmed_and_an_empty_session_token_is_none() {
        let s = secret(&[
            ("accessKeyId", "AKIDEXAMPLE\n"),
            (
                "secretAccessKey",
                " wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY\n",
            ),
            ("sessionToken", "  \n"),
        ]);
        let c = credentials_from_secret(&s, SECRET).expect("credentials");
        assert_eq!(c.access_key_id, KEY_ID);
        assert_eq!(c.secret_access_key, SECRET_KEY);
        assert_eq!(c.session_token, None);
    }

    #[test]
    fn a_missing_or_empty_key_names_the_secret_and_key_never_the_value() {
        let cases = [
            secret(&[("secretAccessKey", SECRET_KEY)]),
            secret(&[("accessKeyId", KEY_ID)]),
            secret(&[("accessKeyId", ""), ("secretAccessKey", SECRET_KEY)]),
            secret(&[("accessKeyId", KEY_ID), ("secretAccessKey", " \n")]),
            Secret::default(),
        ];
        let named = [
            "accessKeyId",
            "secretAccessKey",
            "accessKeyId",
            "secretAccessKey",
        ];
        for (i, s) in cases.iter().enumerate() {
            let err = credentials_from_secret(s, SECRET).expect_err("refused");
            assert_eq!(failure_reason(&err), reasons::CONNECTION_INVALID);
            let message = err.to_string();
            assert!(message.contains(SECRET), "{message}");
            if let Some(key) = named.get(i) {
                assert!(message.contains(key), "{message}");
            }
            for value in [KEY_ID, SECRET_KEY] {
                assert!(!message.contains(value), "{message}");
            }
        }
    }

    #[test]
    fn a_non_utf8_value_is_refused_without_echoing_it() {
        let mut s = secret(&[("accessKeyId", KEY_ID)]);
        s.data
            .get_or_insert_with(Default::default)
            .insert("secretAccessKey".into(), ByteString(vec![0xff, 0xfe, 0xfd]));
        let err = credentials_from_secret(&s, SECRET).expect_err("refused");
        let message = err.to_string();
        assert!(message.contains("secretAccessKey"), "{message}");
        assert!(message.contains("UTF-8"), "{message}");
    }

    #[test]
    fn credentials_never_show_in_debug_output() {
        let s = secret(&[
            ("accessKeyId", KEY_ID),
            ("secretAccessKey", SECRET_KEY),
            ("sessionToken", SESSION),
        ]);
        let c = credentials_from_secret(&s, SECRET).expect("credentials");
        let shown = format!("{c:?}");
        for value in [SECRET_KEY, SESSION] {
            assert!(!shown.contains(value), "{shown}");
        }
    }

    #[test]
    fn the_static_client_keeps_the_endpoint_pins() {
        install_default_crypto_provider();
        let creds = Credentials::new(KEY_ID, SECRET_KEY, None);
        static_client(&static_provider(), creds.clone()).expect("client");
        let mut elsewhere = static_provider();
        elsewhere.spec.connection.endpoint = "https://ec2.example.com".into();
        let err = static_client(&elsewhere, creds.clone())
            .err()
            .expect("refused");
        assert_eq!(failure_reason(&err), reasons::CONNECTION_INVALID);
        let mut quotas = static_provider();
        let mut ec2 = quotas.spec.connection.ec2.clone().expect("ec2");
        ec2.service_quotas_endpoint = Some("https://servicequotas.example.com".into());
        quotas.spec.connection.ec2 = Some(ec2);
        assert!(static_client(&quotas, creds).is_err());
    }

    fn assume_role_provider() -> Provider {
        let mut p = static_provider();
        let mut ec2 = p.spec.connection.ec2.clone().expect("ec2");
        ec2.role_arn = Some(ROLE_ARN.into());
        p.spec.connection.ec2 = Some(ec2);
        p
    }

    fn assume_config(p: &Provider) -> Result<AssumeRoleConfig> {
        assume_role_config(p, Arc::new(StaticSource::new(creds())))
    }

    fn creds() -> Credentials {
        Credentials::new(KEY_ID, SECRET_KEY, None)
    }

    /// ADR-0185 Decision 2: the role, the region's STS, the default session
    /// name and duration.
    #[test]
    fn an_assume_role_provider_maps_to_its_exchange_with_defaults() {
        let p = assume_role_provider();
        assert!(p.spec.connection.ec2_assumes_role());
        let c = assume_config(&p).expect("config");
        assert_eq!(c.region, REGION);
        assert_eq!(c.role_arn, ROLE_ARN);
        assert_eq!(c.role_session_name, format!("{HOME}.{PROVIDER}"));
        assert_eq!(c.external_id, None);
        assert_eq!(c.session_duration, SESSION_DURATION);
        assert_eq!(
            c.sts_endpoint.as_deref(),
            Some("https://sts.ca-central-1.amazonaws.com")
        );
    }

    #[test]
    fn assume_role_options_and_a_pinned_sts_endpoint_are_carried() {
        let mut p = assume_role_provider();
        let mut ec2 = p.spec.connection.ec2.clone().expect("ec2");
        ec2.role_session_name = Some("my-session".into());
        ec2.external_id = Some("ext-id-EXAMPLE-0001".into());
        ec2.session_duration_seconds = Some(3600);
        ec2.sts_endpoint = Some(STS_VPCE.into());
        p.spec.connection.ec2 = Some(ec2);
        let c = assume_config(&p).expect("config");
        assert_eq!(c.role_session_name, "my-session");
        assert_eq!(c.external_id.as_deref(), Some("ext-id-EXAMPLE-0001"));
        assert_eq!(c.session_duration.as_secs(), 3600);
        assert_eq!(c.sts_endpoint.as_deref(), Some(STS_VPCE));
        let shown = format!("{c:?}");
        assert!(!shown.contains("ext-id-EXAMPLE-0001"), "{shown}");
        assert!(!shown.contains(SECRET_KEY), "{shown}");
    }

    #[test]
    fn an_assume_role_config_refuses_what_admission_refuses() {
        let mut elsewhere = assume_role_provider();
        let mut ec2 = elsewhere.spec.connection.ec2.clone().expect("ec2");
        ec2.sts_endpoint = Some("https://sts.example.com".into());
        elsewhere.spec.connection.ec2 = Some(ec2);
        let err = assume_config(&elsewhere).expect_err("refused");
        assert_eq!(failure_reason(&err), reasons::CONNECTION_INVALID);

        let mut long = assume_role_provider();
        long.metadata.name = Some("x".repeat(70));
        let err = assume_config(&long).expect_err("name too long");
        assert_eq!(failure_reason(&err), reasons::CONNECTION_INVALID);

        let err = assume_config(&static_provider()).expect_err("no role");
        assert_eq!(failure_reason(&err), reasons::CONNECTION_INVALID);
    }

    #[test]
    fn the_static_client_over_assume_role_builds_without_a_request() {
        install_default_crypto_provider();
        static_client(&assume_role_provider(), creds()).expect("client");
        let mut elsewhere = assume_role_provider();
        elsewhere.spec.connection.endpoint = "https://ec2.example.com".into();
        assert!(static_client(&elsewhere, creds()).is_err());
    }

    /// The factory reads the Secret on every build (rotation without a
    /// restart), so with no reachable API server a static-key build fails
    /// with a kube error rather than reusing a client; and a
    /// web-identity provider never touches the API server.
    #[tokio::test]
    async fn the_http_factory_reads_the_secret_for_a_static_key_provider() {
        install_default_crypto_provider();
        let factory = HttpClientFactory::new(PathBuf::from(TOKEN_FILE), offline_client());
        let Err(err) = factory.build(&static_provider()).await else {
            panic!("the Secret cannot be read with no API server");
        };
        assert!(matches!(err, Error::Kube(_)), "{err}");
        factory.build(&provider()).await.expect("web identity");
    }

    #[tokio::test]
    async fn both_factories_refuse_neither_before_any_request() {
        install_default_crypto_provider();
        let http = HttpClientFactory::new(PathBuf::from(TOKEN_FILE), offline_client());
        let fake = StaticClientFactory::new(Arc::new(FakeEc2::ca_central_1()));
        let mut neither = static_provider();
        neither.spec.connection.credentials_ref = None;
        for p in [neither] {
            for factory in [&http as &dyn Ec2ClientFactory, &fake] {
                let Err(err) = factory.build(&p).await else {
                    panic!("must be refused");
                };
                assert_eq!(failure_reason(&err), reasons::CONNECTION_INVALID);
            }
        }
    }

    /// An `AssumeRole` Provider reads its Secret on every build too.
    #[tokio::test]
    async fn the_http_factory_reads_the_secret_for_an_assume_role_provider() {
        install_default_crypto_provider();
        let factory = HttpClientFactory::new(PathBuf::from(TOKEN_FILE), offline_client());
        let Err(err) = factory.build(&assume_role_provider()).await else {
            panic!("the Secret cannot be read with no API server");
        };
        assert!(matches!(err, Error::Kube(_)), "{err}");
    }

    /// A client over `key`, from a factory that has just read that key.
    fn key_client(f: &HttpClientFactory, p: &Provider, key: &str) -> Arc<dyn Ec2Api> {
        f.key_client(p, Credentials::new("AKIDEXAMPLE", key, None))
            .expect("client")
    }

    /// The session an `AssumeRole` client holds must outlive one reconcile:
    /// a client built anew each time asked STS for a session every time
    /// (68 calls in five minutes with one machine, measured live).
    #[tokio::test]
    async fn an_unchanged_key_keeps_its_client_and_so_its_session() {
        install_default_crypto_provider();
        let factory = HttpClientFactory::new(PathBuf::from(TOKEN_FILE), offline_client());
        for p in [assume_role_provider(), static_provider()] {
            let first = key_client(&factory, &p, "one");
            assert!(Arc::ptr_eq(&first, &key_client(&factory, &p, "one")));
        }
    }

    /// A rotated key replaces the client, and the old key's session is not
    /// kept to come back to.
    #[tokio::test]
    async fn a_rotated_key_gets_a_new_client_and_the_old_one_is_dropped() {
        install_default_crypto_provider();
        let factory = HttpClientFactory::new(PathBuf::from(TOKEN_FILE), offline_client());
        let p = assume_role_provider();
        let old = key_client(&factory, &p, "one");
        let new = key_client(&factory, &p, "two");
        assert!(!Arc::ptr_eq(&old, &new));
        assert_eq!(Arc::strong_count(&old), 1, "the factory still holds it");
        assert!(!Arc::ptr_eq(&old, &key_client(&factory, &p, "one")));
    }

    /// Another role, or another `Provider` with the same key, is another
    /// client.
    #[tokio::test]
    async fn a_changed_connection_or_another_provider_gets_its_own_client() {
        install_default_crypto_provider();
        let factory = HttpClientFactory::new(PathBuf::from(TOKEN_FILE), offline_client());
        let p = assume_role_provider();
        let mut other = p.clone();
        other.metadata.name = Some("another".into());
        let first = key_client(&factory, &p, "one");
        assert!(!Arc::ptr_eq(&first, &key_client(&factory, &other, "one")));
        assert!(Arc::ptr_eq(&first, &key_client(&factory, &p, "one")));

        let mut changed = p.clone();
        changed
            .spec
            .connection
            .ec2
            .as_mut()
            .expect("ec2")
            .external_id = Some("another-external-id".into());
        assert!(!Arc::ptr_eq(&first, &key_client(&factory, &changed, "one")));
    }

    /// A Secret that can no longer be read drops the client: the old key is
    /// not kept in memory, and nothing is served from it.
    #[tokio::test]
    async fn an_unreadable_secret_drops_the_client() {
        install_default_crypto_provider();
        let factory = HttpClientFactory::new(PathBuf::from(TOKEN_FILE), offline_client());
        let p = assume_role_provider();
        let client = key_client(&factory, &p, "one");
        assert!(factory.build(&p).await.is_err());
        assert_eq!(Arc::strong_count(&client), 1, "the factory still holds it");
    }

    #[tokio::test]
    async fn the_fake_factory_accepts_a_static_key_provider() {
        let fake = StaticClientFactory::new(Arc::new(FakeEc2::ca_central_1()));
        fake.build(&static_provider()).await.expect("valid");
    }

    // ----- the publish session (ADR-0192) --------------------------------------

    const PUBLISHER_ROLE: &str = "arn:aws:iam::111122223333:role/banlieue-publisher";

    fn publisher() -> Ec2Publisher {
        Ec2Publisher {
            role_arn: PUBLISHER_ROLE.into(),
            staging_bucket: "staging-bucket".into(),
            vm_import_role_name: "vmimport".into(),
            kms_key_id: None,
            session_duration_seconds: None,
        }
    }

    fn publishing_provider() -> Provider {
        let mut p = assume_role_provider();
        let mut ec2 = p.spec.connection.ec2.clone().expect("ec2");
        ec2.publisher = Some(publisher());
        p.spec.connection.ec2 = Some(ec2);
        p
    }

    fn publish_config(p: &Provider) -> Result<AssumeRoleConfig> {
        let ec2 = p.spec.connection.ec2.as_ref().expect("ec2");
        publish_session_config(
            p,
            ec2.publisher.as_ref().expect("publisher"),
            Arc::new(StaticSource::new(creds())),
        )
    }

    #[test]
    fn the_publish_session_assumes_the_publisher_role_not_the_runtime_role() {
        let c = publish_config(&publishing_provider()).expect("config");
        assert_eq!(c.role_arn, PUBLISHER_ROLE);
        assert_eq!(c.region, REGION);
        assert_eq!(
            c.sts_endpoint.as_deref(),
            Some("https://sts.ca-central-1.amazonaws.com")
        );
    }

    #[test]
    fn the_publish_session_is_named_for_the_provider_and_for_publishing() {
        let c = publish_config(&publishing_provider()).expect("config");
        assert_eq!(c.role_session_name, format!("{HOME}.{PROVIDER}.publish"));
    }

    #[test]
    fn the_publish_session_lasts_an_hour_unless_the_publisher_says_otherwise() {
        let c = publish_config(&publishing_provider()).expect("config");
        assert_eq!(c.session_duration, std::time::Duration::from_secs(3600));
        let mut p = publishing_provider();
        let mut ec2 = p.spec.connection.ec2.clone().expect("ec2");
        ec2.publisher
            .as_mut()
            .expect("publisher")
            .session_duration_seconds = Some(7200);
        p.spec.connection.ec2 = Some(ec2);
        let c = publish_config(&p).expect("config");
        assert_eq!(c.session_duration, std::time::Duration::from_secs(7200));
    }

    #[test]
    fn the_publish_session_carries_the_external_id_and_an_inline_policy() {
        let mut p = publishing_provider();
        let mut ec2 = p.spec.connection.ec2.clone().expect("ec2");
        ec2.external_id = Some("ext-id-EXAMPLE-0001".into());
        p.spec.connection.ec2 = Some(ec2);
        let c = publish_config(&p).expect("config");
        assert_eq!(c.external_id.as_deref(), Some("ext-id-EXAMPLE-0001"));
        let policy = c.policy.expect("an inline policy");
        assert!(policy.len() <= banlieue_aws::sts::MAX_SESSION_POLICY_LEN);
    }

    #[test]
    fn a_publish_session_name_over_the_sts_limit_is_connection_invalid() {
        let mut p = publishing_provider();
        // 62 characters pass for the runtime session, but ".publish" pushes
        // the publish session's name over 64.
        let mut ec2 = p.spec.connection.ec2.clone().expect("ec2");
        ec2.role_session_name = Some("x".repeat(60));
        p.spec.connection.ec2 = Some(ec2);
        assume_config(&p).expect("the runtime session is fine");
        let err = publish_config(&p).expect_err("too long");
        assert_eq!(failure_reason(&err), reasons::CONNECTION_INVALID);
    }

    #[test]
    fn the_session_policy_is_json_scoped_to_this_publisher_and_never_reads_s3() {
        let policy = publisher_session_policy(&publisher(), REGION);
        let doc: serde_json::Value = serde_json::from_str(&policy).expect("JSON");
        assert_eq!(doc["Version"], "2012-10-17");
        assert!(
            policy.len() <= banlieue_aws::sts::MAX_SESSION_POLICY_LEN,
            "{}",
            policy.len()
        );
        assert!(policy.contains("arn:aws:s3:::staging-bucket"), "{policy}");
        assert!(policy.contains("arn:aws:s3:::staging-bucket/*"), "{policy}");
        assert!(
            policy.contains("arn:aws:iam::111122223333:role/vmimport"),
            "{policy}"
        );
        assert!(policy.contains("ec2:ImportSnapshot"), "{policy}");
        assert!(policy.contains("ec2:RegisterImage"), "{policy}");
        assert!(!policy.contains("s3:GetObject"), "{policy}");
        assert!(!policy.contains("\"Action\":\"*\""), "{policy}");
        assert!(
            !policy.contains("ec2:*") && !policy.contains("s3:*"),
            "{policy}"
        );
        assert!(!policy.contains("kms:"), "no key named, no kms statement");
    }

    #[test]
    fn the_session_policy_names_the_partition_and_adds_kms_only_when_a_key_is_set() {
        let mut p = publisher();
        p.role_arn = "arn:aws-cn:iam::111122223333:role/banlieue-publisher".into();
        p.kms_key_id = Some("alias/banlieue".into());
        let policy = publisher_session_policy(&p, "cn-north-1");
        assert!(
            policy.contains("arn:aws-cn:s3:::staging-bucket"),
            "{policy}"
        );
        assert!(
            policy.contains("arn:aws-cn:iam::111122223333:role/vmimport"),
            "{policy}"
        );
        assert!(policy.contains("kms:CreateGrant"), "{policy}");
        assert!(
            policy.len() <= banlieue_aws::sts::MAX_SESSION_POLICY_LEN,
            "{}",
            policy.len()
        );
    }

    #[tokio::test]
    async fn a_web_identity_provider_gets_no_publish_session() {
        install_default_crypto_provider();
        let http = HttpClientFactory::new(PathBuf::from(TOKEN_FILE), offline_client());
        assert!(
            http.publish_session(&provider())
                .await
                .expect("ok")
                .is_none()
        );
        let fake = StaticClientFactory::new(Arc::new(FakeEc2::ca_central_1()));
        assert!(
            fake.publish_session(&provider())
                .await
                .expect("ok")
                .is_none()
        );
    }

    #[tokio::test]
    async fn the_http_factory_reads_the_secret_to_mint_a_publish_session() {
        install_default_crypto_provider();
        let factory = HttpClientFactory::new(PathBuf::from(TOKEN_FILE), offline_client());
        let Err(err) = factory.publish_session(&publishing_provider()).await else {
            panic!("the Secret cannot be read with no API server");
        };
        assert!(matches!(err, Error::Kube(_)), "{err}");
    }

    #[tokio::test]
    async fn a_static_key_provider_without_a_publisher_cannot_mint_a_session() {
        install_default_crypto_provider();
        let factory = HttpClientFactory::new(PathBuf::from(TOKEN_FILE), offline_client());
        let Err(err) = factory.publish_session(&assume_role_provider()).await else {
            panic!("no publisher");
        };
        assert_eq!(failure_reason(&err), reasons::CONNECTION_INVALID);
    }

    #[tokio::test]
    async fn the_fake_factory_hands_a_static_key_provider_the_session_it_was_given() {
        let session = SessionCredentials {
            credentials: Credentials::new("ASIAEXAMPLE", "secret", Some("token".into())),
            expiration: jiff::Timestamp::now(),
        };
        let fake = StaticClientFactory::new(Arc::new(FakeEc2::ca_central_1()))
            .with_publish_session(session);
        let got = fake
            .publish_session(&publishing_provider())
            .await
            .expect("ok")
            .expect("a session");
        assert_eq!(got.credentials.access_key_id, "ASIAEXAMPLE");
    }
}
