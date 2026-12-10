// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `error.rs`. Every body below is the shape ARM returned to
//! the roadmap 23 phase 0 investigation.

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::super::*;

    fn body(code: &str, message: &str) -> Vec<u8> {
        format!(r#"{{"error":{{"code":"{code}","message":"{message}"}}}}"#).into_bytes()
    }

    #[test]
    fn a_429_is_throttled_with_the_hint() {
        let e = classify(
            429,
            Some(Duration::from_secs(1)),
            &body(
                "SubscriptionRequestsThrottled",
                "Number of 'delete' requests exceeded.",
            ),
        );
        assert!(
            matches!(e, Error::Throttled { retry_after } if retry_after == Duration::from_secs(1))
        );
        assert!(e.is_retryable());
    }

    #[test]
    fn a_429_without_a_hint_uses_the_default_delay() {
        let e = classify(429, None, b"");
        assert!(
            matches!(e, Error::Throttled { retry_after } if retry_after == crate::retry::DEFAULT_RETRY_AFTER)
        );
    }

    #[test]
    fn a_404_is_not_found() {
        let e = classify(
            404,
            None,
            &body("ResourceNotFound", "The Resource was not found."),
        );
        assert!(e.is_not_found());
        assert_eq!(e.code(), Some("ResourceNotFound"));
    }

    #[test]
    fn size_restrictions_are_their_own_kind() {
        for code in ["SkuNotAvailable", "NotAvailableForSubscription"] {
            let e = classify(409, None, &body(code, "not available in zone 2"));
            assert!(matches!(e, Error::SkuNotAvailable { .. }), "{code}");
            assert!(e.is_zone_specific(), "{code}");
        }
    }

    #[test]
    fn allocation_failures_are_zone_specific_and_retryable_elsewhere() {
        for code in [
            "ZonalAllocationFailed",
            "AllocationFailed",
            "OverconstrainedAllocationRequest",
            "OverconstrainedZonalAllocationRequest",
        ] {
            let e = classify(409, None, &body(code, "no capacity"));
            assert!(matches!(e, Error::AllocationFailed { .. }), "{code}");
            assert!(e.is_zone_specific(), "{code}");
        }
    }

    #[test]
    fn quota_exceeded_is_its_own_kind() {
        let e = classify(
            409,
            None,
            &body(
                "QuotaExceeded",
                "Operation could not be completed as it results in exceeding approved Total Regional Cores quota.",
            ),
        );
        assert!(matches!(e, Error::QuotaExceeded { .. }));
        assert!(!e.is_retryable());
    }

    #[test]
    fn invalid_tag_and_controller_mismatch_are_invalid_requests() {
        let e = classify(
            400,
            None,
            &body("InvalidTagNameCharacters", "reserved characters"),
        );
        assert!(
            matches!(e, Error::InvalidRequest { ref code, .. } if code == "InvalidTagNameCharacters")
        );

        let e = classify(
            400,
            None,
            &body(
                "InvalidParameter",
                "The VM size 'Standard_D2s_v7' cannot boot with OS image or disk.",
            ),
        );
        assert!(matches!(e, Error::InvalidRequest { ref code, .. } if code == "InvalidParameter"));
        assert!(!e.is_retryable());
    }

    #[test]
    fn a_409_with_another_code_is_a_conflict() {
        let e = classify(
            409,
            None,
            &body(
                "Conflict",
                "does not have a matching diskControllerType feature support",
            ),
        );
        assert!(matches!(e, Error::Conflict { .. }));
    }

    #[test]
    fn auth_failures_are_distinguished() {
        assert!(matches!(
            classify(401, None, &body("InvalidAuthenticationToken", "expired")),
            Error::Unauthorized { .. }
        ));
        let e = classify(
            403,
            None,
            &body("AuthorizationFailed", "does not have authorization"),
        );
        assert!(matches!(e, Error::Forbidden { .. }));
        assert!(!e.is_retryable());
    }

    #[test]
    fn server_errors_are_retryable() {
        let e = classify(503, None, b"");
        assert!(matches!(e, Error::Server { status: 503, .. }));
        assert!(e.is_retryable());
    }

    #[test]
    fn an_unparseable_body_still_classifies_by_status() {
        let e = classify(400, None, b"<html>bad gateway</html>");
        assert!(matches!(e, Error::InvalidRequest { ref code, .. } if code.is_empty()));
    }

    #[test]
    fn messages_are_truncated_so_a_huge_body_cannot_flood_logs() {
        let long = "x".repeat(MAX_MESSAGE_LEN * 2);
        let e = classify(400, None, &body("InvalidParameter", &long));
        let Error::InvalidRequest { message, .. } = e else {
            panic!("expected InvalidRequest");
        };
        assert!(message.chars().count() <= MAX_MESSAGE_LEN);
    }

    #[test]
    fn a_failed_operation_with_a_placement_code_reads_as_a_placement_error() {
        let zonal = operation_failure("ZonalAllocationFailed", "no capacity");
        assert!(matches!(zonal, Error::AllocationFailed { .. }));
        assert!(zonal.is_zone_specific());
        assert!(operation_failure("SkuNotAvailable", "").is_zone_specific());
        assert!(matches!(
            operation_failure("QuotaExceeded", ""),
            Error::QuotaExceeded { .. }
        ));
    }

    #[test]
    fn a_failed_operation_with_any_other_code_is_operation_failed() {
        let e = operation_failure("OSProvisioningTimedOut", "the guest never reported");
        assert!(matches!(e, Error::OperationFailed { .. }));
        assert_eq!(e.code(), Some("OSProvisioningTimedOut"));
        assert!(!e.is_zone_specific());
        assert!(!e.is_retryable());
    }

    /// reqwest's own text is only "error sending request"; the reason (refused,
    /// DNS, proxy, TLS) is in the source chain and must reach the log.
    #[tokio::test]
    async fn a_transport_failure_names_its_cause_and_not_the_url() {
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let url = format!("http://127.0.0.1:{port}/secret-path?sig=sas-secret");
        let reqwest_error = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(&url)
            .send()
            .await
            .expect_err("nothing listens on the port");
        let message = Error::transport(reqwest_error).to_string();
        assert!(message.starts_with("transport: "), "{message}");
        assert!(
            message.matches(": ").count() >= 2,
            "no cause in the message: {message}"
        );
        assert!(!message.contains("sas-secret"), "{message}");
        assert!(!message.contains("secret-path"), "{message}");
    }

    #[test]
    fn a_create_failure_is_the_zones_the_quotas_transient_or_a_refusal() {
        use banlieue_cloud::create_retry::{CreateFailure, CreateFailureClass};
        let arm = |code: &str| (code.to_string(), "m".to_string());
        let (code, message) = arm("SkuNotAvailable");
        assert_eq!(
            Error::SkuNotAvailable { code, message }.create_failure(),
            CreateFailureClass::ZoneUnavailable
        );
        let (code, message) = arm("ZonalAllocationFailed");
        assert_eq!(
            Error::AllocationFailed { code, message }.create_failure(),
            CreateFailureClass::ZoneUnavailable
        );
        let (code, message) = arm("QuotaExceeded");
        assert_eq!(
            Error::QuotaExceeded { code, message }.create_failure(),
            CreateFailureClass::QuotaExceeded
        );
        assert_eq!(
            Error::Throttled {
                retry_after: Duration::from_secs(1)
            }
            .create_failure(),
            CreateFailureClass::Transient
        );
        assert_eq!(
            Error::Transport("reset".into()).create_failure(),
            CreateFailureClass::Transient
        );
        let (code, message) = arm("AuthorizationFailed");
        assert_eq!(
            Error::Forbidden { code, message }.create_failure(),
            CreateFailureClass::Refused
        );
        let (code, message) = arm("ImageNotFound");
        assert_eq!(
            Error::OperationFailed { code, message }.create_failure(),
            CreateFailureClass::Refused
        );
    }

    /// The shape of an Entra ID `error_description`: the per-request
    /// identifiers follow the text, on their own lines.
    fn entra_refusal(trace: &str, correlation: &str, at: &str) -> Error {
        Error::TokenExchange {
            code: "AADSTS700213".into(),
            message: format!(
                "AADSTS700213: No matching federated identity record found for presented assertion subject.\r\nTrace ID: {trace}\r\nCorrelation ID: {correlation}\r\nTimestamp: {at}"
            ),
        }
    }

    #[test]
    fn display_keeps_the_entra_identifiers_for_logs() {
        let e = entra_refusal("t-1", "c-1", "2026-12-10 10:00:00Z");
        assert!(e.to_string().contains("Trace ID: t-1"));
    }

    #[test]
    fn status_message_leaves_out_the_entra_identifiers() {
        let message = entra_refusal("t-1", "c-1", "2026-12-10 10:00:00Z").status_message();
        assert_eq!(
            message,
            "token exchange refused (AADSTS700213): AADSTS700213: No matching federated identity record found for presented assertion subject."
        );
    }

    #[test]
    fn the_same_refusal_twice_has_the_same_status_message() {
        assert_eq!(
            entra_refusal("t-1", "c-1", "2026-12-10 10:00:00Z").status_message(),
            entra_refusal("t-2", "c-2", "2026-12-10 10:00:05Z").status_message()
        );
    }

    #[test]
    fn status_message_of_an_arm_error_is_the_display_text() {
        let e = Error::Forbidden {
            code: "AuthorizationFailed".into(),
            message: "The client does not have authorization to perform action.".into(),
        };
        assert_eq!(e.status_message(), e.to_string());
    }
}
