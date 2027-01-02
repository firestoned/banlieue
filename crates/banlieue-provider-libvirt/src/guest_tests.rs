// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `guest.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;

    /// base64 of "installed\n" — what a shell `echo installed > marker`
    /// produces, which is what every real image will actually write.
    const INSTALLED_B64: &str = "aW5zdGFsbGVkCg==";
    /// base64 of "installing\n".
    const INSTALLING_B64: &str = "aW5zdGFsbGluZwo=";

    fn read_reply(b64: &str, eof: bool) -> String {
        format!(r#"{{"return":{{"count":10,"buf-b64":"{b64}","eof":{eof}}}}}"#)
    }

    // ------------------------------------------------------------------
    // Command construction
    // ------------------------------------------------------------------

    /// Read-only, explicitly. A reconcile loop must never be able to modify
    /// a guest it is only inspecting, and `guest-file-open` defaults are
    /// not something to rely on.
    #[test]
    fn the_marker_is_opened_read_only() {
        let cmd = guest_file_open_cmd(MARKER_PATH);
        assert!(cmd.contains(r#""execute":"guest-file-open""#), "{cmd}");
        assert!(cmd.contains(MARKER_PATH), "{cmd}");
        assert!(cmd.contains(r#""mode":"r""#), "{cmd}");
    }

    #[test]
    fn read_and_close_carry_the_handle() {
        const HANDLE: i64 = 7;
        let read = guest_file_read_cmd(HANDLE, MARKER_READ_MAX);
        assert!(read.contains(r#""execute":"guest-file-read""#), "{read}");
        assert!(read.contains(r#""handle":7"#), "{read}");
        assert!(
            read.contains(&format!(r#""count":{MARKER_READ_MAX}"#)),
            "{read}"
        );

        let close = guest_file_close_cmd(HANDLE);
        assert!(close.contains(r#""execute":"guest-file-close""#), "{close}");
        assert!(close.contains(r#""handle":7"#), "{close}");
    }

    // ------------------------------------------------------------------
    // guest-file-open
    // ------------------------------------------------------------------

    #[test]
    fn a_successful_open_yields_its_handle() {
        assert_eq!(parse_file_handle(r#"{"return":7}"#), Some(7));
    }

    /// The marker is absent for the whole install, which is the *expected*
    /// state for most of a Deferred member's life — not an error.
    #[test]
    fn a_missing_marker_yields_no_handle() {
        let reply = r#"{"error":{"class":"GenericError","desc":"Failed to open file"}}"#;
        assert_eq!(parse_file_handle(reply), None);
    }

    #[test]
    fn garbage_yields_no_handle() {
        for junk in ["", "not json", "{}", r#"{"return":"seven"}"#] {
            assert_eq!(parse_file_handle(junk), None, "{junk:?}");
        }
    }

    // ------------------------------------------------------------------
    // guest-file-read → phase
    // ------------------------------------------------------------------

    #[test]
    fn a_marker_reading_installed_means_installed() {
        let reply = read_reply(INSTALLED_B64, true);
        assert_eq!(guest_phase_from_read(&reply).as_deref(), Some("installed"));
        assert!(guest_is_installed(&reply));
    }

    /// The entire point of ADR-0043: a guest that is still installing must
    /// not read as installed. Every cheap liveness signal fails this test.
    #[test]
    fn a_guest_still_installing_is_not_installed() {
        let reply = read_reply(INSTALLING_B64, true);
        assert_eq!(guest_phase_from_read(&reply).as_deref(), Some("installing"));
        assert!(!guest_is_installed(&reply));
    }

    /// A shell `echo` appends a newline and an operator may indent. A
    /// matcher that only worked on the exact bytes would pass here and fail
    /// against every real image.
    #[test]
    fn surrounding_whitespace_is_tolerated() {
        // "  installed \n"
        let reply = read_reply("ICBpbnN0YWxsZWQgCg==", true);
        assert!(guest_is_installed(&reply));
    }

    /// Matching is exact after trimming: a marker that merely *contains*
    /// the word must not count, or "not-installed" would read as installed.
    #[test]
    fn a_substring_match_is_not_enough() {
        // "not-installed\n"
        let reply = read_reply("bm90LWluc3RhbGxlZAo=", true);
        assert_eq!(
            guest_phase_from_read(&reply).as_deref(),
            Some("not-installed")
        );
        assert!(!guest_is_installed(&reply));
    }

    #[test]
    fn an_agent_error_is_not_installed_rather_than_a_failure() {
        let reply = r#"{"error":{"class":"GenericError","desc":"handle not found"}}"#;
        assert_eq!(guest_phase_from_read(reply), None);
        assert!(!guest_is_installed(reply));
    }

    #[test]
    fn garbage_from_the_agent_is_not_installed() {
        for junk in ["", "not json", "{}", r#"{"return":{}}"#] {
            assert!(
                !guest_is_installed(junk),
                "{junk:?} must not read installed"
            );
        }
    }

    /// Invalid base64 must not panic: the payload crosses a trust boundary
    /// from inside the guest, and a guest that can crash the provider's
    /// reconcile loop is a denial of service.
    #[test]
    fn undecodable_base64_is_not_installed() {
        let reply = read_reply("!!!!not-base64!!!!", true);
        assert!(!guest_is_installed(&reply));
        assert_eq!(guest_phase_from_read(&reply), None);
    }

    /// A guest could return megabytes. The marker is one short word, so
    /// anything larger is either a wrong file or an attempt to make the
    /// provider allocate — cap it rather than trust the guest.
    #[test]
    fn an_oversized_marker_is_rejected() {
        use base64::Engine as _;
        let huge = "x".repeat(MARKER_READ_MAX * 2);
        let b64 = base64::engine::general_purpose::STANDARD.encode(&huge);
        let reply = read_reply(&b64, true);
        assert_eq!(guest_phase_from_read(&reply), None);
        assert!(!guest_is_installed(&reply));
    }

    // ==================================================================
    // ADR-0045 — the vTPM endorsement key certificate
    // ==================================================================

    /// A real `swtpm_localca`-issued EK certificate, read out of NV index
    /// `0x01c00002` of a live libvirt domain on 2026-09-23. Kept verbatim
    /// because the two things this code depends on are properties of the
    /// real issuer, not of a certificate we could mint ourselves: the
    /// subject CN is `<domain-name>:<domain-uuid>` (libvirt's `--vmid`),
    /// and the issuer is the host's local CA.
    const SWTPM_EK_PEM: &str = concat!(
        "-----BEGIN CERTIFICATE-----\n",
        "MIIEIzCCAougAwIBAgIBejANBgkqhkiG9w0BAQsFADAYMRYwFAYDVQQDEw1zd3Rw\n",
        "bS1sb2NhbGNhMCAXDTI2MDkyMzIwNDYxM1oYDzk5OTkxMjMxMjM1OTU5WjBBMT8w\n",
        "PQYDVQQDEzZiYW5saWV1ZS1lay1wcm9iZTo3YTk4NTZkNS1lNTE1LTQ5ZDUtODI2\n",
        "Zi05YTI2MWE3OGZiYzYwggEiMA0GCSqGSIb3DQEBAQUAA4IBDwAwggEKAoIBAQCf\n",
        "gLNYGXZZsnQEos7jSNOpr6sQxV7GJyBcdlwc1ddhp4zrg8aLe07WbIToDZnOtlmD\n",
        "++XwplOL3zwdnrzU7DwrrEKYqwDY8p58pWP20c+6WnsxXw+iwUaT8NDm2bRpnSOn\n",
        "0Ov8jHSs1LfZ0Y+nkRUR9JZcGALSZgFZSR9d3ZLebmYO39bQ6OjAgtJc4X11VMH7\n",
        "7kE5NFqTRm5qAOEVX5ONQKKIROkx6tgx+ro8VzArkgUn7G4C8DtoR/loEO3YSjK+\n",
        "wusOJ/qxS5Xy/VKmCTa64aYRVl29lhdXzm+ixQ/cAX9+sAmFYdUUUSS8U+RqHv7N\n",
        "i0drmW0qVa8F57wNf4FZAgMBAAGjgcwwgckwEAYDVR0lBAkwBwYFZ4EFCAEwUgYD\n",
        "VR0RAQH/BEgwRqREMEIxFjAUBgVngQUCAQwLaWQ6MDAwMDEwMTQxEDAOBgVngQUC\n",
        "AgwFc3d0cG0xFjAUBgVngQUCAwwLaWQ6MjAxOTEwMjMwDAYDVR0TAQH/BAIwADAi\n",
        "BgNVHQkEGzAZMBcGBWeBBQIQMQ4wDAwDMi4wAgEAAgIApDAfBgNVHSMEGDAWgBQO\n",
        "YCq1aXCJDugkKlbr9yBJBYdFKTAOBgNVHQ8BAf8EBAMCBSAwDQYJKoZIhvcNAQEL\n",
        "BQADggGBACvb8XeJjThq/yXH6pCVtiqVDb7i2+m39dIs4be0t40HYJDlbpd9XPeH\n",
        "suih5MFxzq6ySFAxpxdGG4OIke22FOHLidrJosr4XVD6I+0NbAZlS96yGOJbJWE0\n",
        "CjDHmXIBTpVuwGOc1TSc+PqyMKZoYglMv2nvFfnA3XjMlQDl/Yoe35Cl/fWN7bFy\n",
        "+ilSMkI3ElR82CC5nukuABX2qOqaiGurNs2u1zr8a2RbxjK3Yg+2Dr6urjdSsVMt\n",
        "5akTHhHzjUSnj0EzZ6AQLclMzI9mzswRGFsKsWTE88XG+F9jgh8/kVMbWwdmzwBe\n",
        "Q/nMmFNFPy62W5+E408VWzcM0qpPV+JAFKA0NydT+60Sa+SIDjNjLN690xq00yJb\n",
        "wi9nvQ1yezvB+ajm5Lzf4RGDRxphYCsGBYMEgyNyaPPf9Z/aEleX6a1ZUwO/OLhu\n",
        "Le+LL/CtTmtGn50h/Jsp/nkaaQDq5ruwEYVZZe52k2YelD722ktCIa924zdlYyWn\n",
        "jqEhDVZYlw==\n",
        "-----END CERTIFICATE-----\n",
    );

    /// The domain the fixture above was issued to.
    const FIXTURE_DOMAIN: &str = "banlieue-ek-probe";
    const FIXTURE_UUID: &str = "7a9856d5-e515-49d5-826f-9a261a78fbc6";

    /// The ECC P-384 EK certificate swtpm issues next to the RSA one, at NV
    /// index `0x01c00016`. Minted by `swtpm_setup --create-ek-cert --vmid
    /// banlieue-ek-probe:<FIXTURE_UUID>` against a real `swtpm_localca`
    /// (swtpm 0.7.1) on 2026-09-25, so it has the real issuer's shape; its
    /// CA is a different one from the RSA fixture's, which the CN check does
    /// not care about.
    const SWTPM_EK_ECC_PEM: &str = concat!(
        "-----BEGIN CERTIFICATE-----\n",
        "MIIDdTCCAd2gAwIBAgIBCDANBgkqhkiG9w0BAQsFADAYMRYwFAYDVQQDEw1zd3Rw\n",
        "bS1sb2NhbGNhMCAXDTI2MDkyNTE1NDAxMVoYDzk5OTkxMjMxMjM1OTU5WjBBMT8w\n",
        "PQYDVQQDEzZiYW5saWV1ZS1lay1wcm9iZTo3YTk4NTZkNS1lNTE1LTQ5ZDUtODI2\n",
        "Zi05YTI2MWE3OGZiYzYwdjAQBgcqhkjOPQIBBgUrgQQAIgNiAAQNqyOsvR6MBA6H\n",
        "b3yUhQv6pV+Qp9Gam/QqORWriOgBaSVH5L6zFKX83gPMuJXIbfT8qpwqxBNsH1y/\n",
        "5pJlXE3dfIQfWG8yKkqFYrzCm0pT7M+s7KR9Em/D3u0HCg39qsCjgcwwgckwEAYD\n",
        "VR0lBAkwBwYFZ4EFCAEwUgYDVR0RAQH/BEgwRqREMEIxFjAUBgVngQUCAQwLaWQ6\n",
        "MDAwMDEwMTQxEDAOBgVngQUCAgwFc3d0cG0xFjAUBgVngQUCAwwLaWQ6MjAxOTEw\n",
        "MjMwDAYDVR0TAQH/BAIwADAiBgNVHQkEGzAZMBcGBWeBBQIQMQ4wDAwDMi4wAgEA\n",
        "AgIApDAfBgNVHSMEGDAWgBSHbWpWY/Ik9xMu0jlzzR4Pum5yfjAOBgNVHQ8BAf8E\n",
        "BAMCAwgwDQYJKoZIhvcNAQELBQADggGBAI84pIS3Osr5tUG2/Fst2E3K/PsvaqKM\n",
        "neI9Emh2U32jUvrNsBfam4azyAGx3iv03RiOuU4oDKGD2I1bPE0UltOsHyZp23C5\n",
        "w+f0MIvDDDiPXEGYSEGAJim8nvShwMM8dY25VjnSMVhR9PLhiT46xQhsoLZcQ7DH\n",
        "eu+0FewpxOTlDLo6uCu35Y5pAHLEE2quYp+ajfhmG8bkYp0YMQ7DO+IvLNNS6T1D\n",
        "d+jf8P6rT2L3Th7o6z/cNiub1/bfaqo+dDS78R2pB59eU2JdztNnh0HvXepupJ6S\n",
        "7tI0TabCYFFVkyqTxmwSRXyqqYRf6LqeBbddnjV45kr76FGIqKgJiNqi6ORLTKNl\n",
        "yWnai9e9zSBfNllKxC8yJNCw4NGDCfqFNpYyWGln5zEOgLIzk+Y0D7WSykCAWRr9\n",
        "+Th9vwGZJiyVsOhNPNqDX5QFtHlTCnGyBlo9QclqkpK5LQXwtSHn7ZuclHu5hiy+\n",
        "eq6mrVvxXdrGi5KJz95+/Y/i/gSxWMA7Ug==\n",
        "-----END CERTIFICATE-----\n",
    );

    /// A real P-384 EK certificate issued to a *different* domain, minted the
    /// same way with `--vmid banlieue-ek-other:…`.
    const OTHER_DOMAIN_EK_ECC_PEM: &str = concat!(
        "-----BEGIN CERTIFICATE-----\n",
        "MIIDdTCCAd2gAwIBAgIBCjANBgkqhkiG9w0BAQsFADAYMRYwFAYDVQQDEw1zd3Rw\n",
        "bS1sb2NhbGNhMCAXDTI2MDkyNTE1NDAzMFoYDzk5OTkxMjMxMjM1OTU5WjBBMT8w\n",
        "PQYDVQQDEzZiYW5saWV1ZS1lay1vdGhlcjowZTFiN2MzNC01ZDJhLTRmNmUtOWI4\n",
        "MC0yYzRkNmE4ZTFmMzUwdjAQBgcqhkjOPQIBBgUrgQQAIgNiAARcfbywF4fJF/0g\n",
        "CEKVsjlTA0NfCv2J0fX0sEzANbPn2t74vIhKqToPaf6s2tz9Vhz+VrnkAsxfK4HL\n",
        "DeJmi5dkcHBoseIGKIG0kLtZi8bvi5+bjyVuXSayYvyoDNTI/8CjgcwwgckwEAYD\n",
        "VR0lBAkwBwYFZ4EFCAEwUgYDVR0RAQH/BEgwRqREMEIxFjAUBgVngQUCAQwLaWQ6\n",
        "MDAwMDEwMTQxEDAOBgVngQUCAgwFc3d0cG0xFjAUBgVngQUCAwwLaWQ6MjAxOTEw\n",
        "MjMwDAYDVR0TAQH/BAIwADAiBgNVHQkEGzAZMBcGBWeBBQIQMQ4wDAwDMi4wAgEA\n",
        "AgIApDAfBgNVHSMEGDAWgBSHbWpWY/Ik9xMu0jlzzR4Pum5yfjAOBgNVHQ8BAf8E\n",
        "BAMCAwgwDQYJKoZIhvcNAQELBQADggGBALNp30jYDmWWQ3vKK6i2SXY4WBXQpQZc\n",
        "JKTi8V8YPiOVyqTv7Ez2Wy9+ZP4glS+nkcnYHgPQ99U8yNEBnPG/69iXrj2qRWgF\n",
        "Jz//7Hy96gAWY3DA7vByWBPTwBr0RuznJhKVzLMybz5QfLLPQw5O64kOhlzxEGAZ\n",
        "U00937V2MBqn2eAEF+YVLDyMYVVUwvif3dkiuKq14/guhZJio+r/USh68PjQ1aH+\n",
        "vS6tmVx77roSF7XolmTm0X94TBNIjBh/znBNIZ/xcLjDm+pqmIYBHQqadGtsjAQo\n",
        "N6ZFjX8cHB1uVQkHSxNi7aEkabFuZTBOxaF1t/0bq68UUnFbo5F102638AIkJR6W\n",
        "Qhw9VBFp3KnVEiyEMMIQqu2SeR75oanqSM0XPsp6OvCJxNUD0bPQGw0STf2ufVIz\n",
        "/ZUyeUAWIIDG/eagclsZMhz/496Djembyu0o9xzxOb/4TPPxJ6qUfvh79NlnW7tp\n",
        "C8CKBdG6HyhmZbYUU8zQ6aTCpWQfPiiBtg==\n",
        "-----END CERTIFICATE-----\n",
    );

    fn ek_reply(pem: &str) -> String {
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::STANDARD.encode(pem);
        format!(
            r#"{{"return":{{"count":{},"buf-b64":"{b64}","eof":true}}}}"#,
            pem.len()
        )
    }

    /// The certificate lives beside the phase marker, on the same tmpfs, for
    /// the same reason (ADR-0043 Decision 3 / ADR-0045 Decision 2): a
    /// stale assertion must not survive a power cycle.
    #[test]
    fn the_ek_certificate_lives_beside_the_phase_marker() {
        assert!(EK_PATH.starts_with("/run/"), "{EK_PATH}");
        let marker_dir = MARKER_PATH.rsplit_once('/').expect("marker has a dir").0;
        assert!(
            EK_PATH.starts_with(marker_dir),
            "{EK_PATH} vs {MARKER_PATH}"
        );
    }

    /// banlieue reads the certificate; it must never be able to write it.
    /// The whole reason ADR-0045 rejects `guest-exec` is to keep this true.
    #[test]
    fn the_ek_certificate_is_opened_read_only() {
        let cmd = guest_file_open_cmd(EK_PATH);
        assert!(cmd.contains(r#""mode":"r""#), "{cmd}");
    }

    #[test]
    fn a_real_swtpm_certificate_parses() {
        let got = parse_ek_pems(&ek_reply(SWTPM_EK_PEM)).expect("fixture must parse");
        assert_eq!(got.len(), 1, "{got:?}");
        assert!(got[0].starts_with("-----BEGIN CERTIFICATE-----"), "{got:?}");
        assert!(
            got[0].trim_end().ends_with("-----END CERTIFICATE-----"),
            "{got:?}"
        );
    }

    /// libvirt passes `--vmid <domain-name>:<domain-uuid>` and swtpm_localca
    /// puts it in the subject CN. Both halves are values banlieue itself
    /// assigned when it defined the domain.
    #[test]
    fn the_expected_cn_is_name_colon_uuid() {
        assert_eq!(
            expected_ek_cn(FIXTURE_DOMAIN, FIXTURE_UUID),
            format!("{FIXTURE_DOMAIN}:{FIXTURE_UUID}")
        );
    }

    #[test]
    fn a_certificate_issued_to_this_domain_matches() {
        assert!(ek_cn_matches(SWTPM_EK_PEM, FIXTURE_DOMAIN, FIXTURE_UUID));
    }

    /// The substitution this check exists to catch: a guest reporting some
    /// *other* member's EK certificate. ADR-0049's activation would catch it
    /// cryptographically; this catches it one step earlier and for free.
    #[test]
    fn another_members_certificate_does_not_match() {
        assert!(!ek_cn_matches(
            SWTPM_EK_PEM,
            FIXTURE_DOMAIN,
            "00000000-0000-0000-0000-000000000000"
        ));
        assert!(!ek_cn_matches(
            SWTPM_EK_PEM,
            "some-other-domain",
            FIXTURE_UUID
        ));
    }

    /// A guest that reports something that is not a certificate must not get
    /// it published into a status field consumers treat as one.
    #[test]
    fn a_non_certificate_is_not_published() {
        let junk = [
            "",
            "hello",
            "-----BEGIN CERTIFICATE-----\nnot base64 at all\n-----END CERTIFICATE-----\n",
            "-----BEGIN PRIVATE KEY-----\nMIIB\n-----END PRIVATE KEY-----\n",
        ];
        for j in junk {
            assert_eq!(parse_ek_pems(&ek_reply(j)), None, "{j:?} must not parse");
            assert!(!ek_cn_matches(j, FIXTURE_DOMAIN, FIXTURE_UUID), "{j:?}");
        }
    }

    #[test]
    fn agent_garbage_yields_no_certificate() {
        for junk in ["", "not json", "{}", r#"{"return":{}}"#] {
            assert_eq!(parse_ek_pems(junk), None, "{junk:?}");
        }
    }

    /// Same reasoning as the marker cap: the payload crosses a boundary from
    /// inside a VM that may already be somebody else's.
    #[test]
    fn an_oversized_certificate_is_rejected() {
        use base64::Engine as _;
        let huge = "x".repeat(EK_READ_MAX * 2);
        let b64 = base64::engine::general_purpose::STANDARD.encode(&huge);
        let reply = format!(r#"{{"return":{{"count":1,"buf-b64":"{b64}","eof":true}}}}"#);
        assert_eq!(parse_ek_pems(&reply), None);
    }

    /// A certificate is bigger than a one-word marker, so the read must ask
    /// for enough of it — a cap sized for the marker would truncate every
    /// certificate and silently publish nothing.
    #[test]
    fn the_certificate_cap_is_large_enough_for_a_real_certificate() {
        assert!(
            EK_READ_MAX > SWTPM_EK_PEM.len(),
            "cap {EK_READ_MAX} must exceed a real certificate ({})",
            SWTPM_EK_PEM.len()
        );
    }

    /// swtpm issues two EK certificates, RSA-2048 at `0x01c00002` and ECC
    /// P-384 at `0x01c00016`, and the guest exports both into the one file.
    /// Both are published, in the order the guest wrote them. Before this,
    /// only the first block was read and the ECC certificate was silently
    /// dropped (found in the roadmap 09 spike, 2026-09-25).
    #[test]
    fn an_rsa_and_ecc_pair_publishes_both() {
        let both = format!("{SWTPM_EK_PEM}{SWTPM_EK_ECC_PEM}");
        let got = parse_ek_pems(&ek_reply(&both)).expect("pair must parse");
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(ek_cn_matches(&got[0], FIXTURE_DOMAIN, FIXTURE_UUID));
        assert!(ek_cn_matches(&got[1], FIXTURE_DOMAIN, FIXTURE_UUID));
        assert_ne!(got[0], got[1]);
    }

    /// Both real certificates together must fit under the read cap, or the
    /// second one is truncated away and never published.
    #[test]
    fn the_certificate_cap_is_large_enough_for_the_pair() {
        let pair = SWTPM_EK_PEM.len() + SWTPM_EK_ECC_PEM.len();
        assert!(EK_READ_MAX > pair, "cap {EK_READ_MAX} vs pair {pair}");
    }

    /// A TPM has at most one EK certificate per key type that swtpm issues.
    /// A guest reporting more than that is not describing a vTPM, so nothing
    /// is published rather than an arbitrary subset.
    #[test]
    fn more_certificates_than_a_vtpm_has_are_rejected() {
        let three = format!("{SWTPM_EK_PEM}{SWTPM_EK_ECC_PEM}{OTHER_DOMAIN_EK_ECC_PEM}");
        assert_eq!(parse_ek_pems(&ek_reply(&three)), None);
        const { assert!(EK_CERTS_MAX >= 2, "RSA and ECC must both fit") };
    }

    /// The same certificate twice is one certificate.
    #[test]
    fn a_repeated_certificate_is_published_once() {
        let twice = format!("{SWTPM_EK_PEM}{SWTPM_EK_PEM}");
        let got = parse_ek_pems(&ek_reply(&twice)).expect("must parse");
        assert_eq!(got.len(), 1, "{got:?}");
    }

    /// Every certificate the guest reports is checked, not just the first. A
    /// guest pairing its own RSA certificate with another member's ECC one
    /// gets nothing published: the file is treated as a mismatch.
    #[test]
    fn one_foreign_certificate_makes_the_whole_report_a_mismatch() {
        let mixed = vec![
            SWTPM_EK_PEM.to_string(),
            OTHER_DOMAIN_EK_ECC_PEM.to_string(),
        ];
        assert_eq!(
            ek_probe_from_certificates(mixed, FIXTURE_DOMAIN, FIXTURE_UUID),
            EkProbe::Mismatch
        );
    }

    #[test]
    fn a_pair_issued_to_this_domain_is_published() {
        let pair = vec![SWTPM_EK_PEM.to_string(), SWTPM_EK_ECC_PEM.to_string()];
        assert_eq!(
            ek_probe_from_certificates(pair.clone(), FIXTURE_DOMAIN, FIXTURE_UUID),
            EkProbe::Published(pair)
        );
    }

    /// A guest may wrap anything around a valid certificate. Only the
    /// certificate is published — nothing the guest bolted on reaches a
    /// status field consumers feed to a certificate library.
    ///
    /// Both directions, because the first fix here only handled one. Slicing
    /// the input by what the parser did not consume dropped trailing bytes
    /// but kept LEADING ones: `x509_parser` skips lines that do not start a
    /// PEM block and counts them in its position, so the slice still carried
    /// them and `ek_cn_matches` still passed. Publication now re-encodes from
    /// the parsed DER, so no input layout can smuggle bytes through.
    #[test]
    fn bytes_wrapped_around_a_certificate_are_not_published() {
        let cases = [
            (
                "trailing block",
                format!("{SWTPM_EK_PEM}-----BEGIN EVIL-----\ngotcha\n-----END EVIL-----\n"),
            ),
            ("trailing junk", format!("{SWTPM_EK_PEM}gotcha\n")),
            (
                "leading junk",
                format!("EVIL-PREFIX: gotcha\nsecond line\n{SWTPM_EK_PEM}"),
            ),
            (
                "both",
                format!("EVIL-PREFIX: gotcha\n{SWTPM_EK_PEM}trailing gotcha\n"),
            ),
        ];
        for (what, raw) in cases {
            let got = parse_ek_pems(&ek_reply(&raw))
                .unwrap_or_else(|| panic!("{what}: the certificate should still parse"));
            assert_eq!(got.len(), 1, "{what}: {got:?}");
            let got = &got[0];
            assert!(
                got.starts_with("-----BEGIN CERTIFICATE-----"),
                "{what}: leading bytes leaked: {got}"
            );
            assert!(
                got.trim_end().ends_with("-----END CERTIFICATE-----"),
                "{what}: trailing bytes leaked: {got}"
            );
            assert!(!got.contains("gotcha"), "{what}: junk leaked: {got}");
            assert!(!got.contains("EVIL"), "{what}: junk leaked: {got}");
            // And it is still the certificate it claims to be.
            assert!(ek_cn_matches(got, FIXTURE_DOMAIN, FIXTURE_UUID), "{what}");
        }
    }

    // ---- sealing report (ADR-0088 Decision 5) -------------------------

    fn b64(text: &str) -> String {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(text)
    }

    #[test]
    fn the_sealing_report_is_parsed_from_a_read_reply() {
        let reply = read_reply(&b64("COS_PERSISTENT,COS_DATA\n"), true);
        assert_eq!(
            sealed_from_read(&reply),
            vec!["COS_PERSISTENT".to_string(), "COS_DATA".to_string()]
        );
    }

    #[test]
    fn a_garbled_or_oversized_report_seals_nothing() {
        assert!(sealed_from_read("not json").is_empty());
        assert!(
            sealed_from_read(&read_reply(&b64(&"A".repeat(SEALED_READ_MAX + 1)), true)).is_empty()
        );
    }

    #[test]
    fn the_sealing_report_path_is_beside_the_phase_marker() {
        assert_eq!(SEALED_PATH, "/run/banlieue/sealed");
    }
}
