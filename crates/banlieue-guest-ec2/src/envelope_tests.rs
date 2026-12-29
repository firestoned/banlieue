// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `envelope.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::request::EnclaveRequest;

    const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const USER: &str = "#cloud-config\nk0s:\n  args: [--token=placeholder]\n";

    fn request_body(sha: bool) -> String {
        let mut s = "cpus=2\r\nmemoryMiB=512\r\n".to_string();
        if sha {
            s.push_str(&format!("imageSha256={SHA}\r\n"));
        }
        s
    }

    /// The layout `banlieue-api`'s `worst_case_envelope` test fixes.
    fn envelope(boundary: &str, request: &str, user: Option<(&str, &str)>) -> String {
        let mut s = format!(
            "Content-Type: multipart/mixed; boundary=\"{boundary}\"\r\n\
             MIME-Version: 1.0\r\n\
             \r\n\
             --{boundary}\r\n\
             Content-Type: application/vnd.banlieue.enclave-request.v1\r\n\
             \r\n\
             {request}"
        );
        if let Some((label, bytes)) = user {
            s.push_str(&format!(
                "\r\n--{boundary}\r\nContent-Type: {label}\r\n\r\n{bytes}"
            ));
        }
        s.push_str(&format!("\r\n--{boundary}--\r\n"));
        s
    }

    fn parsed(doc: &str) -> Envelope<'_> {
        parse_envelope(doc.as_bytes())
            .expect("banlieue's envelope")
            .expect("recognised")
    }

    #[test]
    fn the_providers_envelope_splits_into_request_and_user_part() {
        let doc = envelope(
            "b-0123abcd",
            &request_body(true),
            Some(("text/cloud-config", USER)),
        );
        let e = parsed(&doc);
        assert_eq!(e.request_body, request_body(true).as_bytes());
        assert_eq!(
            e.request,
            EnclaveRequest {
                cpus: 2,
                memory_mib: 512,
                image_sha256: Some(SHA.to_string()),
            }
        );
        assert_eq!(e.user_part, Some(USER.as_bytes()), "byte for byte");
    }

    #[test]
    fn a_request_without_user_data_has_no_second_part() {
        let doc = envelope("b", &request_body(false), None);
        let e = parsed(&doc);
        assert_eq!(e.user_part, None);
        assert_eq!(e.request.image_sha256, None);
    }

    #[test]
    fn user_bytes_keep_their_own_line_ends_and_trailing_bytes() {
        let user = "#cloud-config\r\nruncmd: [x]\r\n\r\n";
        let doc = envelope("b", &request_body(false), Some(("text/cloud-config", user)));
        assert_eq!(parsed(&doc).user_part, Some(user.as_bytes()));
        let no_newline = "#cloud-config\nk: v";
        let doc = envelope(
            "b",
            &request_body(false),
            Some(("text/cloud-config", no_newline)),
        );
        assert_eq!(parsed(&doc).user_part, Some(no_newline.as_bytes()));
    }

    #[test]
    fn the_longest_boundary_and_label_parse() {
        let b = "b".repeat(MAX_BOUNDARY_LEN);
        let doc = envelope(
            &b,
            &request_body(true),
            Some(("text/cloud-config-archive", USER)),
        );
        assert_eq!(parsed(&doc).user_part, Some(USER.as_bytes()));
    }

    #[test]
    fn header_names_and_the_media_type_ignore_case_and_unfold() {
        let doc = format!(
            "content-type: Multipart/Mixed;\r\n boundary=b\r\n\
             mime-version: 1.0\r\n\r\n\
             --b\r\ncontent-TYPE: Application/Vnd.Banlieue.Enclave-Request.V1; x=y\r\n\r\n\
             {}\r\n--b--",
            request_body(false)
        );
        assert_eq!(parsed(&doc).request.cpus, 2);
    }

    #[test]
    fn anything_else_is_not_banlieues_envelope() {
        let other_first_part = envelope("b", "#cloud-config\n", Some(("text/plain", USER)))
            .replace(
                "application/vnd.banlieue.enclave-request.v1",
                "text/cloud-config",
            );
        for doc in [
            USER.to_string(),
            String::new(),
            "#!/bin/sh\necho hi\n".to_string(),
            // cloud-init's own multipart, first part not banlieue's.
            other_first_part,
            // multipart/alternative is not multipart/mixed.
            envelope("b", &request_body(false), None).replace("mixed", "alternative"),
            // No boundary parameter.
            envelope("b", &request_body(false), None).replace("; boundary=\"b\"", ""),
            // A part with no headers is text/plain.
            "Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\n\r\ncpus=2\r\n--b--\r\n"
                .to_string(),
            // LF only is not the envelope's form.
            envelope("b", &request_body(false), None).replace("\r\n", "\n"),
        ] {
            assert_eq!(parse_envelope(doc.as_bytes()), Ok(None), "{doc:?}");
        }
    }

    #[test]
    fn a_damaged_banlieue_envelope_is_refused_not_ignored() {
        let good = envelope("b", &request_body(false), Some(("text/cloud-config", USER)));
        let cases = [
            (
                envelope("b", "cpus=2\r\n", None),
                EnvelopeError::Request(crate::request::RequestError::MissingMemory),
            ),
            (
                good.replace("\r\n--b--\r\n", ""),
                EnvelopeError::Unterminated,
            ),
            (
                good.replace(
                    "\r\n--b--\r\n",
                    "\r\n--b\r\nContent-Type: text/plain\r\n\r\nx\r\n--b--\r\n",
                ),
                EnvelopeError::TooManyParts,
            ),
            (
                good.replace("\r\n--b--\r\n", "\r\n--b-- \r\n"),
                EnvelopeError::Malformed,
            ),
            (
                good.replace("\r\n--b--\r\n", "\r\n--b--\r\nepilogue"),
                EnvelopeError::Malformed,
            ),
            (
                good.replace(
                    "Content-Type: text/cloud-config\r\n",
                    "Content-Type: text/cloud-config\r\nContent-Transfer-Encoding: base64\r\n",
                ),
                EnvelopeError::Encoded,
            ),
            (
                good.replace("Content-Type: text/cloud-config\r\n\r\n", ""),
                EnvelopeError::Malformed,
            ),
        ];
        for (doc, want) in cases {
            assert_eq!(parse_envelope(doc.as_bytes()), Err(want), "{doc:?}");
        }
    }

    #[test]
    fn plain_encodings_are_accepted() {
        for cte in ["7bit", "8BIT", "binary"] {
            let doc = envelope("b", &request_body(false), Some(("text/cloud-config", USER)))
                .replace(
                    "Content-Type: text/cloud-config\r\n",
                    &format!(
                        "Content-Type: text/cloud-config\r\nContent-Transfer-Encoding: {cte}\r\n"
                    ),
                );
            assert_eq!(parsed(&doc).user_part, Some(USER.as_bytes()), "{cte}");
        }
    }

    #[test]
    fn a_boundary_over_the_rfc_limit_is_not_ours() {
        let b = "b".repeat(MAX_BOUNDARY_LEN + 1);
        let doc = envelope(&b, &request_body(false), None);
        assert_eq!(parse_envelope(doc.as_bytes()), Ok(None));
    }

    #[test]
    fn the_media_type_matches_the_api_constant() {
        assert_eq!(
            ENCLAVE_REQUEST_MEDIA_TYPE,
            "application/vnd.banlieue.enclave-request.v1"
        );
        assert_eq!(MAX_BOUNDARY_LEN, 70, "RFC 2046 section 5.1.1");
    }
}
