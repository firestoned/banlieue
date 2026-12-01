// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `client.rs`: the `Provider`-to-client mapping, offline.

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use banlieue_api::common::LocalObjectReference;
    use banlieue_aws::FakeEc2;
    use banlieue_aws::sts::SESSION_DURATION;
    use k8s_openapi::ByteString;

    use super::super::*;
    use crate::reconciler::provider::{failure_reason, reasons};
    use crate::test_support::{self, ENDPOINT, HOME, PROVIDER, REGION, ROLE_ARN};

    const TOKEN_FILE: &str = "/var/run/secrets/aws/tokens/aws-identity-token";
    const STS_VPCE: &str =
        "https://vpce-0123456789abcdef0-abcd1234.sts.ca-central-1.vpce.amazonaws.com";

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
    fn a_missing_ec2_block_or_a_credentials_ref_is_refused() {
        let mut bare = provider();
        bare.spec.connection.ec2 = None;
        let mut with_secret = provider();
        with_secret.spec.connection.credentials_ref = Some(LocalObjectReference {
            name: "aws-keys".into(),
        });
        for p in [bare, with_secret] {
            let err = config(&p).expect_err("refused");
            assert_eq!(failure_reason(&err), reasons::CONNECTION_INVALID);
        }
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
        let factory = HttpClientFactory::new(PathBuf::from(TOKEN_FILE));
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
        let factory = HttpClientFactory::new(PathBuf::from(TOKEN_FILE));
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
    // ----- access key and AssumeRole (EXPERIMENTAL: ADR pending) ---------------

    fn with_key() -> Provider {
        let mut p = provider();
        p.spec.connection.credentials_ref = Some(LocalObjectReference {
            name: "aws-keys".into(),
        });
        p
    }

    fn secret_data(pairs: &[(&str, &str)]) -> BTreeMap<String, ByteString> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), ByteString(v.as_bytes().to_vec())))
            .collect()
    }

    /// A `credentialsRef` selects the access key mode: the connection check
    /// allows it, and the token exchange (which has no use for one) refuses it.
    #[test]
    fn a_credentials_ref_selects_the_access_key_mode() {
        let p = with_key();
        checked_ec2_connection(&p.spec.connection).expect("key mode is allowed");
        assert!(config(&p).is_err(), "the token exchange refuses a Secret");
    }

    #[test]
    fn the_access_key_comes_from_the_secret_and_is_never_echoed() {
        let data = secret_data(&[
            (SECRET_ACCESS_KEY_ID, "AKIDEXAMPLE\n"),
            (SECRET_SECRET_ACCESS_KEY, "shh-secret-EXAMPLE"),
            (SECRET_EXTERNAL_ID, "ext-id-1"),
        ]);
        let (_, external_id) = access_key_from_secret(&data).expect("key");
        assert_eq!(external_id.as_deref(), Some("ext-id-1"));

        let no_secret = secret_data(&[(SECRET_ACCESS_KEY_ID, "AKIDEXAMPLE")]);
        let err = access_key_from_secret(&no_secret).expect_err("missing");
        assert!(err.to_string().contains(SECRET_SECRET_ACCESS_KEY));
        assert!(!err.to_string().contains("AKIDEXAMPLE"));

        let blank = secret_data(&[(SECRET_ACCESS_KEY_ID, " "), (SECRET_SECRET_ACCESS_KEY, "x")]);
        assert!(access_key_from_secret(&blank).is_err());
        let (_, none) = access_key_from_secret(&secret_data(&[
            (SECRET_ACCESS_KEY_ID, "AKIDEXAMPLE"),
            (SECRET_SECRET_ACCESS_KEY, "shh"),
        ]))
        .expect("key");
        assert_eq!(none, None, "the external ID is optional");
    }

    #[test]
    fn a_provider_maps_to_its_assume_role_exchange() {
        let base: Arc<dyn banlieue_aws::CredentialSource> =
            Arc::new(banlieue_aws::StaticSource::new(
                banlieue_aws::sigv4::Credentials::new("AKIDEXAMPLE", "shh", None),
            ));
        let c = assume_role_config(&with_key(), base, Some("ext-id-1".into())).expect("config");
        assert_eq!(c.region, REGION);
        assert_eq!(c.role_arn, ROLE_ARN);
        assert_eq!(c.role_session_name, format!("{HOME}.{PROVIDER}"));
        assert_eq!(c.external_id.as_deref(), Some("ext-id-1"));
        assert_eq!(c.session_duration, SESSION_DURATION);
        assert_eq!(
            c.sts_endpoint.as_deref(),
            Some("https://sts.ca-central-1.amazonaws.com")
        );
    }

    /// Key mode needs a Kubernetes client to read the Secret: a factory
    /// without one says so instead of falling back to the token exchange.
    #[tokio::test]
    async fn key_mode_without_a_kube_client_is_refused() {
        install_default_crypto_provider();
        let factory = HttpClientFactory::new(PathBuf::from(TOKEN_FILE));
        let Err(err) = factory.build(&with_key()).await else {
            panic!("key mode with no kube client must be refused");
        };
        assert_eq!(failure_reason(&err), reasons::CONNECTION_INVALID);
    }

    // ----- the default access key Secret (dev flag; CRD support is future) ------

    #[test]
    fn a_secret_ref_is_namespace_slash_name() {
        let r = SecretRef::parse("banlieue-system/aws-keys").expect("parsed");
        assert_eq!(r.namespace, "banlieue-system");
        assert_eq!(r.name, "aws-keys");
        for bad in ["", "name", "/name", "ns/", "a/b/c", " / "] {
            assert!(SecretRef::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_providers_credentials_ref_wins_over_the_default_in_its_namespace() {
        let default = SecretRef::parse("other/default-keys").unwrap();
        let r = key_secret_ref(&with_key(), Some(&default)).expect("a ref");
        assert_eq!(r.name, "aws-keys");
        assert_eq!(r.namespace, provider().namespace().unwrap());
    }

    #[test]
    fn without_a_credentials_ref_the_default_selects_key_mode() {
        let default = SecretRef::parse("other/default-keys").unwrap();
        assert_eq!(key_secret_ref(&provider(), Some(&default)), Some(default));
    }

    #[test]
    fn with_neither_there_is_no_key_mode() {
        assert_eq!(key_secret_ref(&provider(), None), None);
    }

    #[tokio::test]
    async fn the_default_secret_without_a_kube_client_is_refused() {
        install_default_crypto_provider();
        let factory = HttpClientFactory::new(PathBuf::from(TOKEN_FILE))
            .with_default_key_secret(SecretRef::parse("ns/keys").unwrap());
        let Err(err) = factory.build(&provider()).await else {
            panic!("key mode with no kube client must be refused");
        };
        assert_eq!(failure_reason(&err), reasons::CONNECTION_INVALID);
    }
}
