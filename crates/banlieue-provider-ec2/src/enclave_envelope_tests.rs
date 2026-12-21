// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for the enclave user data envelope (ADR-0197 Decision 1).

#[cfg(test)]
mod tests {
    use banlieue_api::infrastructure::ec2_machine::{
        ENCLAVE_ENVELOPE_OVERHEAD_BYTES, MAX_USER_PART_CONTENT_TYPE,
    };
    use banlieue_api::infrastructure::{
        EC2_MAX_ENCLAVE_USER_DATA_BYTES, EC2_MAX_USER_DATA_BYTES, Ec2NitroEnclave,
    };

    use super::super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const CLOUD_CONFIG: &str = "#cloud-config\nhostname: bar\n";

    fn enclave(image_sha256: Option<&str>) -> Ec2NitroEnclave {
        Ec2NitroEnclave {
            cpus: 2,
            memory_mi_b: 2048,
            image_sha256: image_sha256.map(str::to_string),
        }
    }

    fn widest() -> Ec2NitroEnclave {
        Ec2NitroEnclave {
            cpus: u32::MAX,
            memory_mi_b: u32::MAX,
            image_sha256: Some(SHA.to_string()),
        }
    }

    fn text(bytes: &[u8]) -> String {
        String::from_utf8(bytes.to_vec()).expect("UTF-8")
    }

    /// The same layout as banlieue-api's `worst_case_envelope`, byte for
    /// byte: the widest request, the longest boundary and label, and an
    /// empty user part, whose length is the overhead constant.
    #[test]
    fn the_worst_case_layout_is_byte_exact_with_the_api_constant() {
        let b = "b".repeat(MAX_MIME_BOUNDARY_LEN);
        let max = u32::MAX;
        let expected = format!(
            "Content-Type: multipart/mixed; boundary=\"{b}\"\r\n\
             MIME-Version: 1.0\r\n\
             \r\n\
             --{b}\r\n\
             Content-Type: {ENCLAVE_REQUEST_MEDIA_TYPE}\r\n\
             \r\n\
             {ENCLAVE_REQUEST_KEY_CPUS}={max}\r\n\
             {ENCLAVE_REQUEST_KEY_MEMORY_MIB}={max}\r\n\
             {ENCLAVE_REQUEST_KEY_IMAGE_SHA256}={SHA}\r\n\
             \r\n--{b}\r\n\
             Content-Type: {MAX_USER_PART_CONTENT_TYPE}\r\n\
             \r\n\
             \r\n--{b}--\r\n"
        );
        let rendered = render_with_boundary(&widest(), Some((MAX_USER_PART_CONTENT_TYPE, b"")), &b);
        assert_eq!(text(&rendered), expected);
        assert_eq!(rendered.len(), ENCLAVE_ENVELOPE_OVERHEAD_BYTES);
    }

    #[test]
    fn the_envelope_wraps_the_users_bytes_unchanged() {
        let rendered = render_envelope(&enclave(Some(SHA)), Some(CLOUD_CONFIG));
        let b = boundary_for(CLOUD_CONFIG.as_bytes());
        let expected = format!(
            "Content-Type: multipart/mixed; boundary=\"{b}\"\r\n\
             MIME-Version: 1.0\r\n\
             \r\n\
             --{b}\r\n\
             Content-Type: application/vnd.banlieue.enclave-request.v1\r\n\
             \r\n\
             cpus=2\r\n\
             memoryMiB=2048\r\n\
             imageSha256={SHA}\r\n\
             \r\n--{b}\r\n\
             Content-Type: text/cloud-config\r\n\
             \r\n\
             {CLOUD_CONFIG}\
             \r\n--{b}--\r\n"
        );
        assert_eq!(text(&rendered), expected);
    }

    #[test]
    fn without_user_data_only_banlieues_part_is_sent() {
        for user in [None, Some("")] {
            let rendered = text(&render_envelope(&enclave(None), user));
            let b = boundary_for(b"");
            assert_eq!(
                rendered,
                format!(
                    "Content-Type: multipart/mixed; boundary=\"{b}\"\r\n\
                     MIME-Version: 1.0\r\n\
                     \r\n\
                     --{b}\r\n\
                     Content-Type: application/vnd.banlieue.enclave-request.v1\r\n\
                     \r\n\
                     cpus=2\r\n\
                     memoryMiB=2048\r\n\
                     \r\n--{b}--\r\n"
                )
            );
            assert!(!rendered.contains(ENCLAVE_REQUEST_KEY_IMAGE_SHA256));
        }
    }

    #[test]
    fn the_request_body_omits_an_absent_image_digest() {
        assert_eq!(
            enclave_request_body(&enclave(None)),
            "cpus=2\r\nmemoryMiB=2048\r\n"
        );
        assert_eq!(
            enclave_request_body(&enclave(Some(SHA))),
            format!("cpus=2\r\nmemoryMiB=2048\r\nimageSha256={SHA}\r\n")
        );
    }

    /// A retry with the same client token must send the same request.
    #[test]
    fn the_envelope_is_a_pure_function_of_the_spec() {
        let a = render_envelope(&enclave(Some(SHA)), Some(CLOUD_CONFIG));
        let b = render_envelope(&enclave(Some(SHA)), Some(CLOUD_CONFIG));
        assert_eq!(a, b);
        let other = render_envelope(&enclave(Some(SHA)), Some("#cloud-config\n"));
        assert_ne!(
            boundary_for(CLOUD_CONFIG.as_bytes()),
            boundary_for(b"#cloud-config\n"),
            "the boundary follows the user's bytes"
        );
        assert_ne!(a, other);
    }

    #[test]
    fn the_boundary_is_derived_from_the_users_sha256() {
        let b = boundary_for(CLOUD_CONFIG.as_bytes());
        assert_eq!(b.len(), BOUNDARY_LEN);
        assert!(b.len() <= MAX_MIME_BOUNDARY_LEN);
        assert!(b.starts_with(BOUNDARY_PREFIX));
        let digest = Sha256::digest(CLOUD_CONFIG.as_bytes());
        let hex: String = digest.iter().map(|x| format!("{x:02x}")).collect();
        assert_eq!(&b[BOUNDARY_PREFIX.len()..], &hex[..BOUNDARY_DIGEST_HEX_LEN]);
        assert!(
            b.bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-'),
            "RFC 2046 bchars: {b}"
        );
    }

    /// When the first candidate occurs in the body, the next is taken, and
    /// the choice is the same every time.
    #[test]
    fn a_boundary_found_in_the_body_falls_back_deterministically() {
        let seed = b"seed";
        let first = boundary_candidate(seed, 0);
        let body = format!("#cloud-config\n# {first}\n");
        let chosen = first_free_boundary(seed, body.as_bytes());
        assert_ne!(chosen, first);
        assert_eq!(chosen, boundary_candidate(seed, 1));
        assert_eq!(chosen, first_free_boundary(seed, body.as_bytes()));
        assert!(!body.contains(&chosen));

        // Both of the first two present: the third.
        let second = boundary_candidate(seed, 1);
        let body = format!("{first}\n{second}\n");
        assert_eq!(
            first_free_boundary(seed, body.as_bytes()),
            boundary_candidate(seed, 2)
        );
    }

    #[test]
    fn the_boundary_never_occurs_in_the_users_bytes() {
        let user = format!("#cloud-config\n# {BOUNDARY_PREFIX}\n");
        let b = boundary_for(user.as_bytes());
        assert!(!user.contains(&b));
    }

    #[test]
    fn the_user_part_is_labelled_as_cloud_init_labels_it() {
        let cases = [
            ("#cloud-config\n", "text/cloud-config"),
            ("#cloud-config-archive\n- x\n", "text/cloud-config-archive"),
            ("#cloud-config-jsonp\n", "text/cloud-config-jsonp"),
            ("#!/bin/sh\necho hi\n", "text/x-shellscript"),
            ("#include\nhttps://bar.foo.io/x\n", "text/x-include-url"),
            (
                "#include-once\nhttps://bar.foo.io/x\n",
                "text/x-include-once-url",
            ),
            ("#part-handler\n", "text/part-handler"),
            ("#cloud-boothook\n", "text/cloud-boothook"),
            ("## template: jinja\n#cloud-config\n", "text/jinja2"),
            // cloud-init lowercases and skips leading whitespace.
            ("  \n#Cloud-Config\n", "text/cloud-config"),
            ("hello\n", UNKNOWN_DOCUMENT_CONTENT_TYPE),
            ("{\"a\": 1}", UNKNOWN_DOCUMENT_CONTENT_TYPE),
        ];
        for (user, label) in cases {
            assert_eq!(user_part_content_type(user), label, "{user:?}");
        }
    }

    /// The overhead constant counts the longest label; no label may exceed
    /// it, or the envelope could pass 16 KiB.
    #[test]
    fn no_label_is_longer_than_the_api_bound() {
        for (_, label) in CLOUD_INIT_DOCUMENT_TYPES {
            assert!(label.len() <= MAX_USER_PART_CONTENT_TYPE.len(), "{label}");
        }
        assert!(UNKNOWN_DOCUMENT_CONTENT_TYPE.len() <= MAX_USER_PART_CONTENT_TYPE.len());
    }

    /// The largest user data an enclave machine admits, with the widest
    /// request, stays within EC2's 16,384 bytes.
    #[test]
    fn the_largest_admitted_user_data_stays_within_ec2s_limit() {
        let header = "#cloud-config-archive\n";
        let user = format!(
            "{header}{}",
            "x".repeat(EC2_MAX_ENCLAVE_USER_DATA_BYTES - header.len())
        );
        assert_eq!(user.len(), EC2_MAX_ENCLAVE_USER_DATA_BYTES);
        let rendered = render_envelope(&widest(), Some(&user));
        assert!(
            rendered.len() <= EC2_MAX_USER_DATA_BYTES,
            "{} bytes",
            rendered.len()
        );
    }

    fn spec(enclave_enabled: bool, nitro: Option<Ec2NitroEnclave>) -> EC2MachineSpec {
        EC2MachineSpec {
            provider_id: None,
            failure_domain: None,
            provider_ref: banlieue_api::common::ProviderReference {
                name: "ec2".into(),
                namespace: None,
            },
            zone: "ca-central-1a".into(),
            instance_type: "m7i.xlarge".into(),
            image_id: "ami-0123456789abcdef0".into(),
            root_device_name: "/dev/xvda".into(),
            root_volume_gi_b: 10,
            volume_type: banlieue_api::infrastructure::Ec2VolumeType::Gp3,
            iops: None,
            throughput: None,
            kms_key_id: None,
            subnet_id: "subnet-0123456789abcdef0".into(),
            security_group_ids: vec!["sg-0123456789abcdef0".into()],
            tpm_enabled: false,
            user_data: Some(CLOUD_CONFIG.into()),
            desired_power_state: banlieue_api::common::PowerState::PoweredOn,
            enclave_enabled,
            nitro_enclave: nitro,
        }
    }

    #[test]
    fn a_machine_without_an_enclave_sends_the_users_bytes_unchanged() {
        assert_eq!(
            launch_user_data(&spec(false, None)),
            Ok(CLOUD_CONFIG.as_bytes().to_vec())
        );
        let mut none = spec(false, None);
        none.user_data = None;
        assert_eq!(launch_user_data(&none), Ok(Vec::new()));
    }

    #[test]
    fn an_enclave_machine_sends_the_envelope() {
        let s = spec(true, Some(enclave(Some(SHA))));
        assert_eq!(
            launch_user_data(&s),
            Ok(render_envelope(&enclave(Some(SHA)), Some(CLOUD_CONFIG)))
        );
    }

    #[test]
    fn an_enclave_flag_without_its_request_is_refused() {
        let err = launch_user_data(&spec(true, None)).expect_err("no request");
        assert!(err.contains("nitroEnclave"), "{err}");
        let err = launch_user_data(&spec(false, Some(enclave(None)))).expect_err("no flag");
        assert!(err.contains("enclaveEnabled"), "{err}");
    }
}
