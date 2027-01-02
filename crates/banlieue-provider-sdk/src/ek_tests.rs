// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `ek.rs`. Real swtpm certificates (an RSA and ECC P-384
//! pair, and one issued to another domain) are checked through
//! `parse_ek_pems_str` in `banlieue-provider-libvirt`'s `guest_tests.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;

    #[test]
    fn the_expected_cn_is_name_colon_uuid() {
        assert_eq!(expected_ek_cn("m", "u-1"), "m:u-1");
    }

    #[test]
    fn anything_but_a_certificate_never_matches() {
        assert!(!ek_cn_matches("", "m", "u"));
        assert!(!ek_cn_matches(
            "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
            "m",
            "u"
        ));
    }

    /// Nothing that is not a parseable `CERTIFICATE` block is ever returned,
    /// and a report with none publishes nothing rather than an empty list.
    #[test]
    fn a_report_without_a_certificate_yields_none() {
        for junk in [
            "",
            "hello",
            "-----BEGIN CERTIFICATE-----\nnot base64 at all\n-----END CERTIFICATE-----\n",
            "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
            "-----BEGIN PRIVATE KEY-----\nMIIB\n-----END PRIVATE KEY-----\n",
        ] {
            assert_eq!(parse_ek_pems_str(junk), None, "{junk:?}");
        }
    }

    /// swtpm issues one RSA and one ECC certificate, so the cap must hold
    /// both.
    #[test]
    fn the_cap_holds_an_rsa_and_an_ecc_certificate() {
        const { assert!(EK_CERTS_MAX >= 2) };
    }
}
