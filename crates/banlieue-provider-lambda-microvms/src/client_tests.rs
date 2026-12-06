// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `client.rs`: the `Provider`-to-client mapping, offline.

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use banlieue_api::common::LocalObjectReference;
    use banlieue_aws::FakeLambdaMicrovms;
    use banlieue_aws::sts::SESSION_DURATION;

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

    /// ADR-0159: the role, the region's STS, a fifteen-minute session named
    /// after the `Provider`.
    #[test]
    fn a_provider_maps_to_its_web_identity_exchange() {
        let c = config(&provider()).expect("config");
        assert_eq!(c.region, REGION);
        assert_eq!(c.role_arn, ROLE_ARN);
        assert_eq!(c.role_session_name, format!("{HOME}.{PROVIDER}"));
        assert_eq!(c.token_file, Path::new(TOKEN_FILE));
        assert_eq!(c.session_duration, SESSION_DURATION);
        assert_eq!(
            c.sts_endpoint.as_deref(),
            Some("https://sts.ca-central-1.amazonaws.com")
        );
    }

    #[test]
    fn a_sts_vpc_endpoint_replaces_the_regional_one() {
        let mut p = provider();
        let mut block = test_support::lmvm();
        block.sts_endpoint = Some(STS_VPCE.into());
        p.spec.connection.lambda_microvms = Some(block);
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
        elsewhere.spec.connection.endpoint = "https://lambda.example.com".into();
        let mut other_sts = provider();
        let mut block = test_support::lmvm();
        block.sts_endpoint = Some("https://sts.us-east-1.amazonaws.com".into());
        other_sts.spec.connection.lambda_microvms = Some(block);
        let mut ec2_endpoint = provider();
        ec2_endpoint.spec.connection.endpoint = "https://ec2.ca-central-1.amazonaws.com".into();
        for p in [elsewhere, other_sts, ec2_endpoint] {
            let err = config(&p).expect_err("refused");
            assert!(matches!(err, Error::Invalid { .. }), "{err}");
            assert_eq!(failure_reason(&err), reasons::CONNECTION_INVALID);
        }
    }

    #[test]
    fn a_provider_without_the_block_is_refused() {
        let mut p = provider();
        p.spec.connection = test_support::connection(None);
        let err = config(&p).expect_err("refused");
        assert!(err.to_string().contains("lambdaMicrovms"), "{err}");
    }

    /// ADR-0159: no Secret, so a `credentialsRef` is refused, not ignored.
    #[test]
    fn a_credentials_ref_is_refused() {
        let mut p = provider();
        p.spec.connection.credentials_ref = Some(LocalObjectReference {
            name: "aws-keys".into(),
        });
        let err = checked_connection(&p.spec.connection).expect_err("refused");
        assert!(err.to_string().contains("credentialsRef"), "{err}");
    }

    #[test]
    fn the_regional_endpoint_is_accepted() {
        assert_eq!(provider().spec.connection.endpoint, ENDPOINT);
        assert!(checked_connection(&provider().spec.connection).is_ok());
    }

    #[tokio::test]
    async fn the_static_factory_still_checks_the_connection() {
        let factory = StaticClientFactory::new(Arc::new(FakeLambdaMicrovms::ca_central_1()));
        assert!(factory.build(&provider()).await.is_ok());
        let mut p = provider();
        p.spec.connection = test_support::connection(None);
        assert!(factory.build(&p).await.is_err());
    }
}
