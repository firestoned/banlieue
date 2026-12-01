// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `quotas.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::error::Error;

    const QUOTA: &str = include_str!("../tests/fixtures/quotas/get-service-quota.json");
    const NO_SUCH: &str = include_str!("../tests/fixtures/quotas/error-no-such-resource.json");
    const RAISED_VCPU_QUOTA: u32 = 16;

    #[test]
    fn the_endpoint_is_regional_in_each_partition() {
        assert_eq!(
            service_quotas_endpoint("ca-central-1").unwrap(),
            "https://servicequotas.ca-central-1.amazonaws.com/"
        );
        assert_eq!(
            service_quotas_endpoint("us-gov-west-1").unwrap(),
            "https://servicequotas.us-gov-west-1.amazonaws.com/"
        );
        assert_eq!(
            service_quotas_endpoint("cn-north-1").unwrap(),
            "https://servicequotas.cn-north-1.amazonaws.com.cn/"
        );
        assert!(matches!(
            service_quotas_endpoint("bar.foo.io/x"),
            Err(Error::Invalid(_))
        ));
    }

    #[test]
    fn the_request_is_json_with_the_pinned_target() {
        let request = get_service_quota(EC2_SERVICE_CODE, QUOTA_STANDARD).unwrap();
        assert_eq!(request.target, "ServiceQuotasV20190624.GetServiceQuota");
        let body: serde_json::Value = serde_json::from_str(&request.body).unwrap();
        assert_eq!(
            body,
            serde_json::json!({"ServiceCode": "ec2", "QuotaCode": "L-1216C47A"})
        );
    }

    #[test]
    fn the_request_refuses_a_bad_code_before_sending() {
        for (service, quota) in [
            ("", QUOTA_STANDARD),
            ("EC2", QUOTA_STANDARD),
            ("ec2\"}", QUOTA_STANDARD),
            (EC2_SERVICE_CODE, ""),
            (EC2_SERVICE_CODE, "L-1216c47a"),
            (EC2_SERVICE_CODE, "L-1216C47"),
            (EC2_SERVICE_CODE, "Q-1216C47A"),
            (EC2_SERVICE_CODE, "L-1216C47A\",\"x\":\"y"),
        ] {
            assert!(
                matches!(get_service_quota(service, quota), Err(Error::Invalid(_))),
                "{service:?} {quota:?} accepted"
            );
        }
    }

    #[test]
    fn every_mapped_code_is_a_quota_code() {
        for code in [
            QUOTA_STANDARD,
            QUOTA_G_AND_VT,
            QUOTA_P,
            QUOTA_X,
            QUOTA_F,
            QUOTA_INF,
        ] {
            assert!(is_quota_code(code), "{code}");
        }
    }

    #[test]
    fn families_are_the_letters_before_the_generation() {
        assert_eq!(instance_family("m7i.large"), "m");
        assert_eq!(instance_family("inf2.xlarge"), "inf");
        assert_eq!(instance_family("im4gn.large"), "im");
        assert_eq!(instance_family("u-6tb1.metal"), "u");
        assert_eq!(instance_family("7xl"), "");
    }

    #[test]
    fn each_type_maps_to_its_buckets_quota() {
        for (instance_type, code) in [
            ("t3.small", Some(QUOTA_STANDARD)),
            ("m7i.large", Some(QUOTA_STANDARD)),
            ("m8g.xlarge", Some(QUOTA_STANDARD)),
            ("c7gn.large", Some(QUOTA_STANDARD)),
            ("r7iz.large", Some(QUOTA_STANDARD)),
            ("z1d.large", Some(QUOTA_STANDARD)),
            ("i4i.large", Some(QUOTA_STANDARD)),
            ("is4gen.large", Some(QUOTA_STANDARD)),
            ("g5.xlarge", Some(QUOTA_G_AND_VT)),
            ("vt1.3xlarge", Some(QUOTA_G_AND_VT)),
            ("p5.48xlarge", Some(QUOTA_P)),
            ("x2idn.16xlarge", Some(QUOTA_X)),
            ("f1.2xlarge", Some(QUOTA_F)),
            ("inf2.xlarge", Some(QUOTA_INF)),
            // Buckets not mapped: no headroom rather than a wrong one.
            ("dl1.24xlarge", None),
            ("trn1.2xlarge", None),
            ("hpc7g.4xlarge", None),
            ("mac2.metal", None),
            ("u-6tb1.metal", None),
            ("", None),
        ] {
            assert_eq!(vcpu_quota_code(instance_type), code, "{instance_type}");
        }
    }

    #[test]
    fn parses_the_quota_and_keeps_no_arn() {
        let quota = parse_get_service_quota(QUOTA).unwrap();
        assert_eq!(quota.service_code, "ec2");
        assert_eq!(quota.quota_code, QUOTA_STANDARD);
        assert!(quota.quota_name.starts_with("Running On-Demand Standard"));
        assert_eq!(quota.whole_units(), RAISED_VCPU_QUOTA);
        assert!(!format!("{quota:?}").contains("111122223333"));
    }

    #[test]
    fn a_quota_without_a_value_is_a_decode_error() {
        assert!(matches!(
            parse_get_service_quota(r#"{"Quota":{"QuotaCode":"L-1216C47A"}}"#),
            Err(Error::Decode(_))
        ));
        assert!(matches!(
            parse_get_service_quota("{}"),
            Err(Error::Decode(_))
        ));
        assert!(matches!(
            parse_get_service_quota("<xml/>"),
            Err(Error::Decode(_))
        ));
    }

    #[test]
    fn whole_units_round_down_and_clamp() {
        let with = |value: f64| ServiceQuota {
            service_code: String::new(),
            quota_code: String::new(),
            quota_name: String::new(),
            value,
        };
        assert_eq!(with(16.9).whole_units(), 16);
        assert_eq!(with(-1.0).whole_units(), 0);
        assert_eq!(with(f64::NAN).whole_units(), 0);
        assert_eq!(with(f64::INFINITY).whole_units(), u32::MAX);
    }

    #[test]
    fn json_errors_are_classified_by_their_type() {
        assert!(parse_json_error(400, NO_SUCH).is_not_found());
        assert!(
            parse_json_error(
                400,
                r#"{"__type":"com.amazonaws.servicequotas#TooManyRequestsException","message":"slow down"}"#
            )
            .is_throttled()
        );
        let denied = parse_json_error(400, r#"{"__type":"AccessDeniedException","Message":"no"}"#);
        assert!(matches!(denied, Error::Forbidden(_)), "{denied}");
        assert_eq!(denied.fault().unwrap().message, "no");
        // Not JSON: the status decides.
        assert!(matches!(
            parse_json_error(500, "<html>bad gateway</html>"),
            Error::Server(_)
        ));
        assert!(parse_json_error(429, "").is_throttled());
    }
}
