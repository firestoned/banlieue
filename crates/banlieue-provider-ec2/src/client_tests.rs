// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `client.rs`: the `Provider`-to-client mapping, offline.

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use banlieue_api::common::LocalObjectReference;
    use banlieue_aws::sigv4::Credentials;
    use banlieue_aws::sts::SESSION_DURATION;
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
    /// with a kube error rather than reusing anything cached; and a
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

    /// An `AssumeRole` Provider reads its Secret on every build too, and is
    /// never served from the cache.
    #[tokio::test]
    async fn the_http_factory_reads_the_secret_for_an_assume_role_provider() {
        install_default_crypto_provider();
        let factory = HttpClientFactory::new(PathBuf::from(TOKEN_FILE), offline_client());
        let Err(err) = factory.build(&assume_role_provider()).await else {
            panic!("the Secret cannot be read with no API server");
        };
        assert!(matches!(err, Error::Kube(_)), "{err}");
    }

    #[tokio::test]
    async fn the_fake_factory_accepts_a_static_key_provider() {
        let fake = StaticClientFactory::new(Arc::new(FakeEc2::ca_central_1()));
        fake.build(&static_provider()).await.expect("valid");
    }
}
