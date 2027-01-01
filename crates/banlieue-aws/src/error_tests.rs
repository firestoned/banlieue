// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `error.rs`.

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::super::*;

    fn fault(status: u16, code: &str) -> AwsFault {
        AwsFault::new(status, code, "message", "req-1")
    }

    #[test]
    fn ec2_throttling_on_503_is_throttled() {
        assert!(classify(fault(503, "RequestLimitExceeded")).is_throttled());
    }

    #[test]
    fn sts_and_s3_throttling_codes_are_throttled() {
        assert!(classify(fault(400, "Throttling")).is_throttled());
        assert!(classify(fault(503, "SlowDown")).is_throttled());
    }

    #[test]
    fn an_unknown_code_on_429_or_503_is_throttled() {
        assert!(classify(fault(429, "")).is_throttled());
        assert!(classify(fault(503, "Whatever")).is_throttled());
    }

    #[test]
    fn insufficient_capacity_re_places_the_machine() {
        let e = classify(fault(500, "InsufficientInstanceCapacity"));
        assert!(matches!(e, Error::InsufficientCapacity(_)));
        assert!(e.is_zone_unavailable());
    }

    #[test]
    fn a_type_not_offered_in_the_zone_re_places_the_machine() {
        let e = classify(fault(400, "Unsupported"));
        assert!(matches!(e, Error::NotOffered(_)));
        assert!(e.is_zone_unavailable());
    }

    #[test]
    fn vcpu_quota_is_quota_exceeded_not_a_zone_problem() {
        let e = classify(fault(400, "VcpuLimitExceeded"));
        assert!(matches!(e, Error::QuotaExceeded(_)));
        assert!(!e.is_zone_unavailable());
    }

    #[test]
    fn a_reused_client_token_with_new_parameters_is_its_own_error() {
        assert!(matches!(
            classify(fault(400, "IdempotentParameterMismatch")),
            Error::IdempotentParameterMismatch(_)
        ));
    }

    #[test]
    fn ec2_dot_not_found_codes_and_s3_no_such_codes_are_not_found() {
        assert!(classify(fault(400, "InvalidInstanceID.NotFound")).is_not_found());
        assert!(classify(fault(400, "InvalidSnapshot.NotFound")).is_not_found());
        assert!(classify(fault(404, "NoSuchUpload")).is_not_found());
    }

    #[test]
    fn policy_refusal_and_bad_credentials_are_told_apart() {
        assert!(matches!(
            classify(fault(403, "UnauthorizedOperation")),
            Error::Forbidden(_)
        ));
        assert!(matches!(
            classify(fault(403, "AccessDenied")),
            Error::Forbidden(_)
        ));
        assert!(matches!(
            classify(fault(401, "AuthFailure")),
            Error::Unauthenticated(_)
        ));
        assert!(matches!(
            classify(fault(400, "ExpiredToken")),
            Error::Unauthenticated(_)
        ));
        assert!(matches!(
            classify(fault(400, "InvalidIdentityToken")),
            Error::Unauthenticated(_)
        ));
    }

    #[test]
    fn unknown_codes_fall_back_to_the_status_class() {
        assert!(matches!(
            classify(fault(400, "InvalidParameterValue")),
            Error::InvalidRequest(_)
        ));
        assert!(matches!(
            classify(fault(500, "InternalError")),
            Error::Server(_)
        ));
    }

    #[test]
    fn an_error_body_on_a_success_status_is_never_success() {
        assert!(matches!(classify(fault(200, "")), Error::Server(_)));
    }

    #[test]
    fn a_long_message_is_cut_on_a_character_boundary() {
        let long = "é".repeat(MAX_MESSAGE_LEN + 10);
        let f = AwsFault::new(400, "X", &long, "");
        assert_eq!(f.message.chars().count(), MAX_MESSAGE_LEN);
    }

    #[test]
    fn display_names_status_code_message_and_request_id() {
        let s = fault(400, "Unsupported").to_string();
        assert!(s.contains("HTTP 400"));
        assert!(s.contains("Unsupported"));
        assert!(s.contains("req-1"));
    }

    #[test]
    fn a_create_failure_is_the_zones_the_quotas_transient_or_a_refusal() {
        use banlieue_cloud::create_retry::{CreateFailure, CreateFailureClass};
        let cases = [
            (
                Error::InsufficientCapacity(fault(500, "x")),
                CreateFailureClass::ZoneUnavailable,
            ),
            (
                Error::NotOffered(fault(400, "x")),
                CreateFailureClass::ZoneUnavailable,
            ),
            (
                Error::QuotaExceeded(fault(400, "x")),
                CreateFailureClass::QuotaExceeded,
            ),
            (
                Error::Throttled(fault(503, "x")),
                CreateFailureClass::Transient,
            ),
            (
                Error::Server(fault(500, "x")),
                CreateFailureClass::Transient,
            ),
            (
                Error::Unauthenticated(fault(401, "x")),
                CreateFailureClass::Transient,
            ),
            (
                Error::Transport("reset".into()),
                CreateFailureClass::Transient,
            ),
            (Error::Decode("x".into()), CreateFailureClass::Transient),
            (
                Error::Forbidden(fault(403, "x")),
                CreateFailureClass::Refused,
            ),
            (
                Error::IdempotentParameterMismatch(fault(400, "x")),
                CreateFailureClass::Refused,
            ),
            (Error::Invalid("x".into()), CreateFailureClass::Refused),
        ];
        for (error, class) in cases {
            assert_eq!(error.create_failure(), class, "{error}");
        }
    }

    #[test]
    fn local_errors_carry_no_fault() {
        assert!(Error::Invalid("x".into()).fault().is_none());
        assert!(Error::Decode("x".into()).fault().is_none());
        assert!(Error::Transport("x".into()).fault().is_none());
    }

    // ----- Lambda MicroVMs (REST-JSON) -----

    #[test]
    fn lambda_microvms_quota_capacity_and_conflict_codes_are_typed() {
        assert!(matches!(
            classify(fault(402, "ServiceQuotaExceededException")),
            Error::QuotaExceeded(_)
        ));
        assert!(matches!(
            classify(fault(500, "InsufficientCapacityException")),
            Error::InsufficientCapacity(_)
        ));
        let conflict = classify(fault(409, "ConflictException"));
        assert!(matches!(conflict, Error::Conflict(_)));
        assert!(conflict.is_conflict());
        assert!(matches!(
            classify(fault(409, "ResourceConflictException")),
            Error::Conflict(_)
        ));
        assert!(classify(fault(404, "ResourceNotFoundException")).is_not_found());
        assert!(matches!(
            classify(fault(400, "ValidationException")),
            Error::InvalidRequest(_)
        ));
        assert!(matches!(
            classify(fault(500, "InternalServerException")),
            Error::Server(_)
        ));
        assert!(classify(fault(429, "ThrottlingException")).is_throttled());
        assert!(matches!(
            classify(fault(403, "UnrecognizedClientException")),
            Error::Unauthenticated(_)
        ));
    }

    #[test]
    fn a_fault_carries_the_retry_after_it_was_given() {
        let f = fault(429, "ThrottlingException").with_retry_after(Some(Duration::from_secs(3)));
        let e = classify(f);
        assert_eq!(e.retry_after(), Some(Duration::from_secs(3)));
        assert_eq!(
            classify(fault(429, "ThrottlingException")).retry_after(),
            None
        );
        assert_eq!(Error::Invalid("x".into()).retry_after(), None);
    }

    #[test]
    fn a_conflict_is_a_refusal_when_it_answers_a_create() {
        use banlieue_cloud::create_retry::{CreateFailure, CreateFailureClass};
        assert_eq!(
            Error::Conflict(fault(409, "ConflictException")).create_failure(),
            CreateFailureClass::Refused
        );
        assert!(Error::Conflict(fault(409, "x")).fault().is_some());
    }

    fn denied(request_id: &str) -> Error {
        classify(AwsFault::new(
            403,
            "AccessDeniedException",
            "User is not authorized to perform: lambda:ListMicrovms",
            request_id,
        ))
    }

    #[test]
    fn display_keeps_the_request_id_for_logs() {
        assert!(denied("req-1").to_string().ends_with(" (request req-1)"));
    }

    #[test]
    fn status_message_leaves_out_the_request_id() {
        let message = denied("req-1").status_message();
        assert_eq!(
            message,
            "forbidden: HTTP 403 AccessDeniedException: User is not authorized to perform: lambda:ListMicrovms"
        );
        assert!(!message.contains("req-1"));
    }

    #[test]
    fn the_same_failure_twice_has_the_same_status_message() {
        assert_eq!(
            denied("6f1c-first").status_message(),
            denied("9b2e-second").status_message()
        );
    }

    /// EC2's refusal as answered on 2026-12-27: IAM adds a console link and
    /// an authorization ID, both new on every call.
    fn denied_with_authorization_id(id: &str, request_id: &str, action: &str) -> Error {
        classify(AwsFault::new(
            403,
            "UnauthorizedOperation",
            &format!(
                "You are not authorized to perform this operation. User: arn:aws:iam::111122223333:user/banlieue is not authorized to perform: {action} because no identity-based policy allows the {action} action. Go to https://ca-central-1.console.aws.amazon.com/iam/home?region=ca-central-1#/authorization-details/{id} for complete details, or call the GetRequestAuthorizationDetails API with the following authorization id: {id}"
            ),
            request_id,
        ))
    }

    #[test]
    fn status_message_leaves_out_iams_authorization_id() {
        let first = denied_with_authorization_id("avolp7vyb8mo", "req-1", "ec2:DescribeImages");
        let second = denied_with_authorization_id("d85ie7j9mcqd", "req-2", "ec2:DescribeImages");
        assert_eq!(first.status_message(), second.status_message());
        assert!(
            first
                .status_message()
                .ends_with("no identity-based policy allows the ec2:DescribeImages action."),
            "{}",
            first.status_message()
        );
        assert!(first.to_string().contains("avolp7vyb8mo"), "logs keep it");
    }

    /// A long message is cut at [`MAX_MESSAGE_LEN`], which can fall inside
    /// the ID.
    #[test]
    fn an_authorization_id_cut_short_is_left_out_too() {
        let action = "a".repeat(80);
        let first = denied_with_authorization_id("avolp7vyb8mo", "req-1", &action);
        let second = denied_with_authorization_id("d85ie7j9mcqd", "req-2", &action);
        assert!(
            !first
                .to_string()
                .contains("with the following authorization id")
        );
        assert_eq!(first.status_message(), second.status_message());
    }

    /// The older form: a blob encoded anew for each refusal.
    #[test]
    fn status_message_leaves_out_an_encoded_authorization_failure() {
        let refused = |blob: &str| {
            classify(AwsFault::new(
                403,
                "UnauthorizedOperation",
                &format!(
                    "You are not authorized to perform this operation. Encoded authorization failure message: {blob}"
                ),
                "",
            ))
        };
        assert_eq!(
            refused("Zm9v").status_message(),
            refused("YmFy").status_message()
        );
        assert!(!refused("Zm9v").status_message().contains("Zm9v"));
    }

    #[test]
    fn status_message_without_a_request_id_is_the_display_text() {
        let e = denied("");
        assert_eq!(e.status_message(), e.to_string());
        let e = Error::Transport("connection refused".into());
        assert_eq!(e.status_message(), e.to_string());
    }

    /// Dedicated Hosts (ADR-0196 Decision 3): the zone, the account and the
    /// one host are three different answers.
    #[test]
    fn dedicated_host_codes_are_told_apart() {
        // EC2's "Error codes" page, read 2027-01-01, on each:
        // - InsufficientCapacityOnHost: "There is not enough capacity on the
        //   Dedicated Host to launch or start the instance."
        // - IncompatibleHostRequirements: "There are no available or
        //   compatible Dedicated Hosts available on which to launch or start
        //   the instance."
        // - UnavailableHostRequirements: "There are no valid Dedicated Hosts
        //   available on which you can launch an instance."
        // - UnsupportedInstanceTypeOnHost: "The instance type is not
        //   supported on the Dedicated Host."
        // - ZonesMismatched: "The Availability Zone for the instance does not
        //   match that of the Dedicated Host."
        // - InvalidHostState: "The Dedicated Host must be in the available
        //   state to complete the operation."
        for code in ["InsufficientHostCapacity", "UnsupportedHostConfiguration"] {
            assert!(classify(fault(400, code)).is_zone_unavailable(), "{code}");
        }
        assert!(matches!(
            classify(fault(400, "HostLimitExceeded")),
            Error::QuotaExceeded(_)
        ));
        for code in [
            "InsufficientCapacityOnHost",
            "IncompatibleHostRequirements",
            "UnavailableHostRequirements",
            "UnsupportedInstanceTypeOnHost",
            "ZonesMismatched",
            "InvalidHostState",
        ] {
            let e = classify(fault(400, code));
            assert!(e.is_host_unavailable(), "{code}");
            assert!(!e.is_zone_unavailable(), "{code}");
            assert!(e.fault().is_some(), "{code}");
        }
        assert!(classify(fault(400, "InvalidHostID.NotFound")).is_not_found());
        assert!(classify(fault(400, "InvalidHost.Occupied")).is_conflict());
    }

    /// Another host may do, so it is not counted as a failed create and
    /// never re-places the machine.
    #[test]
    fn an_unavailable_host_is_a_transient_create_failure() {
        use banlieue_cloud::create_retry::{CreateFailure, CreateFailureClass};
        for code in [
            "InsufficientCapacityOnHost",
            "UnavailableHostRequirements",
            "UnsupportedInstanceTypeOnHost",
            "ZonesMismatched",
        ] {
            assert!(
                matches!(
                    classify(fault(400, code)).create_failure(),
                    CreateFailureClass::Transient
                ),
                "{code}"
            );
        }
    }

    /// EC2 prefixes some codes with the side at fault, as in a refused
    /// release's `Client.InvalidHost.Occupied`.
    #[test]
    fn a_client_or_server_prefix_does_not_hide_the_code() {
        assert!(classify(fault(400, "Client.InvalidHost.Occupied")).is_conflict());
        assert!(classify(fault(500, "Server.InsufficientInstanceCapacity")).is_zone_unavailable());
    }
}
