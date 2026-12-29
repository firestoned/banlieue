// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `request.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn ok(body: &str) -> EnclaveRequest {
        EnclaveRequest::parse(body.as_bytes()).expect(body)
    }

    fn refused(body: &str) -> RequestError {
        EnclaveRequest::parse(body.as_bytes()).expect_err(body)
    }

    #[test]
    fn the_providers_body_parses_with_crlf_or_lf() {
        let want = EnclaveRequest {
            cpus: 2,
            memory_mib: 512,
            image_sha256: Some(SHA.to_string()),
        };
        assert_eq!(
            ok(&format!("cpus=2\r\nmemoryMiB=512\r\nimageSha256={SHA}\r\n")),
            want
        );
        assert_eq!(
            ok(&format!("cpus=2\nmemoryMiB=512\nimageSha256={SHA}\n")),
            want
        );
        assert_eq!(
            ok(&format!("imageSha256={SHA}\nmemoryMiB=512\ncpus=2")),
            want,
            "any order, last line without a break"
        );
    }

    #[test]
    fn the_image_hash_is_optional() {
        assert_eq!(
            ok("cpus=1\r\nmemoryMiB=64\r\n"),
            EnclaveRequest {
                cpus: 1,
                memory_mib: 64,
                image_sha256: None,
            }
        );
    }

    #[test]
    fn an_unknown_or_duplicate_key_is_refused() {
        assert_eq!(
            refused("cpus=2\nmemoryMiB=512\ndebugMode=1\n"),
            RequestError::UnknownKey
        );
        assert_eq!(
            refused("cpus=2\ncpus=2\nmemoryMiB=512\n"),
            RequestError::DuplicateKey
        );
        assert_eq!(refused("CPUS=2\nmemoryMiB=512\n"), RequestError::UnknownKey);
    }

    #[test]
    fn a_missing_size_is_refused() {
        assert_eq!(refused("cpus=2\n"), RequestError::MissingMemory);
        assert_eq!(refused("memoryMiB=512\n"), RequestError::MissingCpus);
        assert_eq!(refused(""), RequestError::MissingCpus);
    }

    #[test]
    fn values_are_strict() {
        for body in [
            "cpus=0\nmemoryMiB=512\n",
            "cpus=02\nmemoryMiB=512\n",
            "cpus=+2\nmemoryMiB=512\n",
            "cpus= 2\nmemoryMiB=512\n",
            "cpus=4294967296\nmemoryMiB=512\n",
        ] {
            assert_eq!(refused(body), RequestError::BadCpus, "{body:?}");
        }
        for body in [
            "cpus=2\nmemoryMiB=62\n",
            "cpus=2\nmemoryMiB=513\n",
            "cpus=2\nmemoryMiB=0x200\n",
        ] {
            assert_eq!(refused(body), RequestError::BadMemory, "{body:?}");
        }
        for sha in [&SHA[1..], &SHA.to_uppercase(), &format!("{}g", &SHA[1..])] {
            assert_eq!(
                refused(&format!("cpus=2\nmemoryMiB=512\nimageSha256={sha}\n")),
                RequestError::BadImageSha256
            );
        }
    }

    #[test]
    fn the_shape_is_strict() {
        assert_eq!(
            refused("cpus=2\n\nmemoryMiB=512\n"),
            RequestError::MalformedLine
        );
        assert_eq!(
            refused("cpus\nmemoryMiB=512\n"),
            RequestError::MalformedLine
        );
        assert_eq!(
            refused("cpus=2\r\r\nmemoryMiB=512\n"),
            RequestError::BadCpus,
            "only one CR before a LF"
        );
        assert_eq!(refused("cpus=2\0\nmemoryMiB=512\n"), RequestError::BadCpus);
        assert_eq!(
            EnclaveRequest::parse(&[b'c', 0xff]),
            Err(RequestError::NotText)
        );
        let long = format!("cpus=2\nmemoryMiB=512\n{}", "\n".repeat(MAX_REQUEST_BYTES));
        assert_eq!(refused(&long), RequestError::TooLarge);
    }

    #[test]
    fn the_file_round_trips_through_oem_with_mode_0600() {
        let dir = tempfile::tempdir().expect("dir");
        assert_eq!(read_request(dir.path()), Ok(None), "absent is no request");
        let body = format!("cpus=2\r\nmemoryMiB=512\r\nimageSha256={SHA}\r\n");
        assert!(write_request(dir.path(), body.as_bytes()).expect("write"));
        assert!(
            !write_request(dir.path(), body.as_bytes()).expect("again"),
            "the same bytes change nothing"
        );
        let path = dir.path().join(REQUEST_FILE_NAME);
        assert_eq!(fs::read(&path).expect("read"), body.as_bytes(), "verbatim");
        assert_eq!(
            fs::metadata(&path).expect("meta").permissions().mode() & 0o777,
            REQUEST_FILE_MODE
        );
        assert_eq!(read_request(dir.path()), Ok(Some(ok(&body))));
        assert!(
            !REQUEST_FILE_NAME.ends_with(".yaml"),
            "Kairos never applies it"
        );
        assert!(REQUEST_FILE_NAME.starts_with('.'));
    }

    #[test]
    fn a_damaged_file_is_an_error_not_an_absent_request() {
        let dir = tempfile::tempdir().expect("dir");
        fs::write(dir.path().join(REQUEST_FILE_NAME), "cpus=2\n").expect("write");
        assert_eq!(read_request(dir.path()), Err(RequestError::MissingMemory));
    }

    #[test]
    fn errors_name_a_reason_word() {
        assert_eq!(RequestError::UnknownKey.reason(), "BadRequest");
        assert!(
            RequestError::BadImageSha256
                .to_string()
                .contains("imageSha256")
        );
    }
}
