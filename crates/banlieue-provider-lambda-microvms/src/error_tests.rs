// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for [`super::super::error`]: the metric `kind` of each variant.

#[cfg(test)]
mod tests {
    use banlieue_provider_sdk::metrics::ErrorKind;

    use super::super::*;

    #[test]
    fn kind_is_the_variant_name_not_the_message() {
        assert_eq!(
            Error::Invalid {
                what: "connection",
                detail: "spec.connection.lambdaMicrovms is not set".into()
            }
            .kind(),
            "Invalid"
        );
        assert_eq!(Error::Missing("metadata.uid").kind(), "Missing");
        assert_eq!(
            Error::Aws(banlieue_aws::Error::Transport("refused".into())).kind(),
            "Aws"
        );
        assert_eq!(
            Error::Sdk(banlieue_provider_sdk::Error::Missing("x")).kind(),
            "Sdk"
        );
    }

    fn denied(request_id: &str) -> Error {
        Error::Aws(banlieue_aws::classify(banlieue_aws::AwsFault::new(
            403,
            "AccessDeniedException",
            "not authorized",
            request_id,
        )))
    }

    #[test]
    fn status_message_leaves_out_the_aws_request_id() {
        assert!(denied("req-1").to_string().contains("req-1"));
        assert_eq!(
            denied("req-1").status_message(),
            "aws: forbidden: HTTP 403 AccessDeniedException: not authorized"
        );
        assert_eq!(
            denied("req-1").status_message(),
            denied("req-2").status_message()
        );
    }

    #[test]
    fn status_message_of_a_non_aws_error_is_the_display_text() {
        let e = Error::Missing("metadata.uid");
        assert_eq!(e.status_message(), e.to_string());
    }
}
