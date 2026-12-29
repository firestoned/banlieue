// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `eif.rs`. Synthetic EIFs are built here, section by
//! section; their expected PCRs are pinned as literals computed outside this
//! code (Python `hashlib`, `sha384(b"\0" * 48 + sha384(stream).digest())`),
//! so the reader is checked against an independent implementation, not
//! against itself. PCR8 is pinned against AWS's own reader: the signature
//! section below was cut from an EIF that `eif_build` signed with a
//! throwaway, self-signed P-384 certificate (`CN=eifpcr-test`, two-day
//! validity, its key discarded), and `describe-eif`'s code path printed the
//! PCR8 asserted here for that EIF.

#[cfg(test)]
mod tests {
    use sha2::{Sha256, Sha384};

    use super::super::*;

    const KERNEL: &[u8] = b"kernel-bytes";
    const CMDLINE: &[u8] = b"console=ttyS0";
    const METADATA: &[u8] = b"{}";
    const BOOTSTRAP: &[u8] = b"bootstrap-ramdisk";
    const APP_ONE: &[u8] = b"app-ramdisk-1";
    const APP_TWO: &[u8] = b"app-ramdisk-2";

    /// Computed with Python `hashlib` over the streams the module documents.
    const PCR0_NO_FLAGS: &str = "30c8f351eccbe4cf49b6180e120310cbab1a4645625849a3d314bac242b103f68eb3dcd5a1799b09399ae117acb706bc";
    /// The same sections with flags `0x00c0` (PCIE, PCIE_VSOCK) folded in.
    const PCR0_PCIE_FLAGS: &str = "d7067ede5b862ff25f5384794ad48fa40fd877e4c0fb914e363fbf766b3c61d91e75f71eb8cad582d06bae71fc714109";
    const PCR1: &str = "d29d0af8d8595b778ff13b3c5f0dcf707121263be3599fc87c545b0f838d55a62dd785ae70c9ca777302630a186ab883";
    const PCR2: &str = "6617820070c0064b4579a042d54bdce322ab1fb3bd46c06baf2efcafbc3e8b5a06a7dffb9a4349c5badccc6732f40320";
    /// PCR2 of an EIF with only the bootstrap ramdisk: the extend of an
    /// empty stream.
    const PCR2_EMPTY: &str = "21b9efbc184807662e966d34f390821309eeac6802309798826296bf3e8bec7c10edb30948c90ba67310f7b964fc500a";
    /// What AWS's reader printed as PCR8 for the EIF the section below was
    /// cut from.
    const PCR8_AWS: &str = "efb15d69650a4b27f5d8c6421dd8a51e693232c1705fe2d73ec6f44ef39e179169ef071135323dbdcaf81b643ac51527";
    /// `openssl x509 -outform DER | sha384sum` of that certificate.
    const CERT_DER_SHA384: &str = "f024b1006d941b8abe27a96cd70f71aee11b5016323b450215a6a3aace9eca45c05999cb66c7928930f475f966e946be";

    const ARM64: u16 = 0x0001;
    const PCIE_FLAGS: u16 = 0x00c0;
    const EIF_VERSION: u16 = 4;

    /// The real signature section, hex.
    fn signature_section() -> Vec<u8> {
        let hex: String = [
            "81a2737369676e696e675f6365727469666963617465990298182d182d182d182d182d1842184518471849184e182018",
            "431845185218541849184618491843184118541845182d182d182d182d182d0a184d1849184918421876186a18431843",
            "18411855185318671841187718491842184118671849185518571879187918341850184c186f18551867186118531877",
            "18611862184d1833183218471876184f185918701865184518741862186718771843186718591849184b186f185a1849",
            "187a186a1830184518411877184d18770a1846186a18451855184d184218491847184118311855184518411877187718",
            "4c185a1857186c186d18631847184e1879184c18581852186c1863183318511877184818681863184e184d186a185918",
            "78184d186a18451835184d184418551877184d185418551830185718681863184e184d186a18591878184d186a184918",
            "780a184d184418551877184d1854185518301857186a18411857184d1852185118771845186718591844185618511851",
            "1844184418411874186c18611857185a18771859183318491874186418471856187a1864184418421832184d18421841",
            "184718421879187118471853184d18341839184118671845184718421853187518420a18421841184118691841183218",
            "491841184218421843186a18681877184b18511843187618411877186818751861186d1852185518321850184e186618",
            "6d18531837186b187618691864184618341853184718791841184b1832183618521850186418551879184e1832184518",
            "511855184c18461837184418471843186b18590a186b18451871186d184c18731868185618611834186e186418781873",
            "1865186318381846182b187218411845183218321831186318481847186e187718481873183118721850185a1867186e",
            "185a1866187818541844187118361876186618471849186b186b1863186218331870184e18691878186b185518691834",
            "186318430a1846186d184c1854184b1834184f18621874184b184e1854184d1846184518771848185118591844185618",
            "521830184f18421842185918451846184f187318361872184b1832187318451861182b1864184618781835184e187518",
            "781851186c18521857185818501831185618431859184d18421838184718411831185518640a1849187718511859184d",
            "1842186118411846184f187318361872184b1832187318451861182b1864184618781835184e187518781851186c1852",
            "1857185818501831185618431859184d18411838184718411831185518641845187718451842182f187718511846184d",
            "1841184d1842184118661838187718431867185918490a184b186f185a1849187a186a1830184518411877184d184418",
            "61184118411877185a1851184918781841185018421843182f18581875186d186618791857184e1834187a1865185918",
            "63184c184c184418631864185718431837182f18411851184f18781842186b186a184f18701848186618751856184f18",
            "6a187a183618630a183618521854187218461879184c185a1846184a187118781839187a186b184b183718681846185a",
            "184618671849187718521833186c1878184418571831186b18421841185118751878182b186f18791877186c18631851",
            "1832182f18711835184b18441866186a182f18541859187218391877182f184d185018451869186a0a186c1875186818",
            "58186b185218591830185918631873186b18571851186a1843186d18381849185418431853187918620a182d182d182d",
            "182d182d1845184e1844182018431845185218541849184618491843184118541845182d182d182d182d182d0a697369",
            "676e617475726598ea1884184418a1011838182218a01858187f18a2186e18721865186718691873187418651872185f",
            "1869186e18641865187800186e18721865186718691873187418651872185f18761861186c1875186518981830181818",
            "761818184a1818182e181818b3181818a6181818c61818186818181888181818cc18181895181818b7181818a3181818",
            "18181818291818184f181818831818181d181818be18181881181818ab1018181857181818fa0e181818ba181818d218",
            "18187d18181862181818db181818251818188809181818d5181818c41818181e181818ec181818661818184c18181820",
            "181818d21818184f1818185f181818e7181818dd1818188a18181822181818c71818185218581860189d183c1861189b",
            "18830718c11849186f187218b318cc030d18f71888121860184f080a188a18891418661618a1186a18a718b7182f1118",
            "32189f1826189e18d118c91830182e187f18dc187b06188418c118c91876185218c91855182818c618df18e31832189b",
            "18e8189518c818c2186d18d618f30e182118b8189f184618a418710c18c2188318d7184218c218e91318e91836182c18",
            "8818f4187a188f189c1890185918531869187918360c18dd18a4",
        ]
        .concat();
        (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect()
    }

    /// An EIF of `sections` (type, data) in order, with `flags`, and a header
    /// table that matches them.
    fn eif(flags: u16, sections: &[(u16, &[u8])]) -> Vec<u8> {
        let mut header = vec![0u8; EIF_HEADER_LEN];
        header[..4].copy_from_slice(EIF_MAGIC);
        header[4..6].copy_from_slice(&EIF_VERSION.to_be_bytes());
        header[6..8].copy_from_slice(&flags.to_be_bytes());
        header[26..28].copy_from_slice(&(sections.len() as u16).to_be_bytes());
        let mut body = Vec::new();
        let mut offset = EIF_HEADER_LEN as u64;
        for (i, (kind, data)) in sections.iter().enumerate() {
            header[28 + 8 * i..36 + 8 * i].copy_from_slice(&offset.to_be_bytes());
            let size = data.len() as u64;
            header[284 + 8 * i..292 + 8 * i].copy_from_slice(&size.to_be_bytes());
            body.extend_from_slice(&kind.to_be_bytes());
            body.extend_from_slice(&0u16.to_be_bytes());
            body.extend_from_slice(&size.to_be_bytes());
            body.extend_from_slice(data);
            offset += SECTION_HEADER_LEN as u64 + size;
        }
        header.extend(body);
        header
    }

    /// The order `nitro-cli build-enclave` writes.
    fn standard() -> Vec<(u16, &'static [u8])> {
        vec![
            (1, KERNEL),
            (2, CMDLINE),
            (5, METADATA),
            (3, BOOTSTRAP),
            (3, APP_ONE),
            (3, APP_TWO),
        ]
    }

    fn malformed_with(bytes: &[u8], needle: &str) {
        let err = measure(bytes).unwrap_err();
        let text = err.to_string();
        assert!(text.contains(needle), "wanted {needle:?} in {text:?}");
    }

    // ------------------------------------------------------------ pinned vectors

    #[test]
    fn pcrs_match_the_independently_computed_vectors() {
        let m = measure(&eif(0, &standard())[..]).unwrap();
        assert_eq!(m.pcr0, PCR0_NO_FLAGS);
        assert_eq!(m.pcr1, PCR1);
        assert_eq!(m.pcr2, PCR2);
        assert_eq!(m.pcr8, None);
        assert_eq!(m.architecture, Architecture::Amd64);
    }

    #[test]
    fn the_architecture_bit_is_not_folded_but_names_aarch64() {
        let m = measure(&eif(ARM64, &standard())[..]).unwrap();
        assert_eq!(m.pcr0, PCR0_NO_FLAGS);
        assert_eq!(m.architecture, Architecture::Arm64);
    }

    #[test]
    fn other_header_flags_are_folded_into_pcr0_only() {
        for flags in [PCIE_FLAGS, PCIE_FLAGS | ARM64] {
            let m = measure(&eif(flags, &standard())[..]).unwrap();
            assert_eq!(m.pcr0, PCR0_PCIE_FLAGS);
            assert_eq!(m.pcr1, PCR1);
            assert_eq!(m.pcr2, PCR2);
        }
    }

    #[test]
    fn metadata_and_section_order_of_metadata_do_not_move_the_pcrs() {
        let moved = [
            (1, KERNEL),
            (2, CMDLINE),
            (3, BOOTSTRAP),
            (3, APP_ONE),
            (5, b"{\"BuildTime\":\"another day\"}".as_slice()),
            (3, APP_TWO),
        ];
        let m = measure(&eif(0, &moved)[..]).unwrap();
        assert_eq!(
            (m.pcr0.as_str(), m.pcr1.as_str(), m.pcr2.as_str()),
            (PCR0_NO_FLAGS, PCR1, PCR2)
        );
        let none = [
            (1, KERNEL),
            (2, CMDLINE),
            (3, BOOTSTRAP),
            (3, APP_ONE),
            (3, APP_TWO),
        ];
        assert_eq!(measure(&eif(0, &none)[..]).unwrap().pcr0, PCR0_NO_FLAGS);
    }

    #[test]
    fn an_eif_with_only_the_bootstrap_ramdisk_has_the_empty_pcr2() {
        let m = measure(&eif(0, &[(1, KERNEL), (2, CMDLINE), (3, BOOTSTRAP)])[..]).unwrap();
        assert_eq!(m.pcr2, PCR2_EMPTY);
    }

    #[test]
    fn the_file_sha256_and_length_cover_every_byte() {
        let bytes = eif(0, &standard());
        let m = measure(&bytes[..]).unwrap();
        assert_eq!(
            m.sha256,
            banlieue_oci::manifest::hex(&Sha256::digest(&bytes))
        );
        assert_eq!(m.len, bytes.len() as u64);
    }

    #[test]
    fn pcr8_matches_aws_for_a_real_signature_section() {
        let section = signature_section();
        let der = signing_certificate_der(&section).unwrap();
        assert_eq!(
            banlieue_oci::manifest::hex(&Sha384::digest(&der)),
            CERT_DER_SHA384
        );
        let mut sections = standard();
        sections.push((4, &section));
        let m = measure(&eif(0, &sections)[..]).unwrap();
        assert_eq!(m.pcr8.as_deref(), Some(PCR8_AWS));
        // Signing leaves PCR0 to PCR2 unchanged.
        assert_eq!(
            (m.pcr0.as_str(), m.pcr1.as_str(), m.pcr2.as_str()),
            (PCR0_NO_FLAGS, PCR1, PCR2)
        );
    }

    #[test]
    fn a_stream_read_in_tiny_pieces_measures_the_same() {
        struct Dribble<'a>(&'a [u8]);
        impl std::io::Read for Dribble<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = buf.len().min(3).min(self.0.len());
                buf[..n].copy_from_slice(&self.0[..n]);
                self.0 = &self.0[n..];
                Ok(n)
            }
        }
        let bytes = eif(PCIE_FLAGS, &standard());
        assert_eq!(
            measure(Dribble(&bytes)).unwrap(),
            measure(&bytes[..]).unwrap()
        );
    }

    #[test]
    fn measurements_become_the_status_record() {
        let section = signature_section();
        let mut sections = standard();
        sections.push((4, &section));
        let m = measure(&eif(0, &sections)[..]).unwrap();
        let image = format!("registry.internal:5000/enclave@sha256:{}", "a".repeat(64));
        let status = m.to_status(&image);
        assert_eq!(status.image, image);
        assert_eq!(status.pcr0, PCR0_NO_FLAGS);
        assert_eq!(status.pcr8.as_deref(), Some(PCR8_AWS));
        assert_eq!(status.eif_sha256, m.sha256);
        status.validate().unwrap();
    }

    // ------------------------------------------------------------ architecture

    #[test]
    fn an_eif_of_another_architecture_is_refused() {
        let m = measure(&eif(ARM64, &standard())[..]).unwrap();
        check_architecture(&m, &Architecture::Arm64).unwrap();
        let err = check_architecture(&m, &Architecture::Amd64).unwrap_err();
        assert_eq!(
            err.to_string(),
            "the EIF is built for aarch64, but the VMImage's architecture is amd64"
        );
        let m = measure(&eif(0, &standard())[..]).unwrap();
        assert!(check_architecture(&m, &Architecture::Arm64).is_err());
    }

    #[test]
    fn the_fold_skips_only_the_architecture_bit() {
        assert_eq!(pcr0_flag_fold(0), None);
        assert_eq!(pcr0_flag_fold(ARM64), None);
        assert_eq!(pcr0_flag_fold(PCIE_FLAGS | ARM64), Some([0x00, 0xc0]));
        assert_eq!(architecture_of(PCIE_FLAGS), Architecture::Amd64);
    }

    // ------------------------------------------------------------ refused

    #[test]
    fn a_file_without_the_magic_or_truncated_is_refused() {
        let mut bytes = eif(0, &standard());
        bytes[0] = b'x';
        malformed_with(&bytes, "no .eif magic");
        let bytes = eif(0, &standard());
        malformed_with(&bytes[..100], "ends inside the header");
        malformed_with(&bytes[..EIF_HEADER_LEN + 5], "ends inside a section header");
        malformed_with(&bytes[..bytes.len() - 1], "ends inside a section");
    }

    #[test]
    fn a_section_not_where_the_table_says_is_refused() {
        let mut bytes = eif(0, &standard());
        bytes[28 + 8 + 7] ^= 1;
        malformed_with(&bytes, "is declared at");
        let mut bytes = eif(0, &standard());
        bytes[284 + 7] ^= 1;
        malformed_with(&bytes, "declared");
    }

    #[test]
    fn bytes_after_the_last_section_are_refused() {
        let mut bytes = eif(0, &standard());
        bytes.push(0);
        malformed_with(&bytes, "bytes follow the last section");
    }

    #[test]
    fn too_many_sections_or_an_unknown_type_is_refused() {
        let mut bytes = eif(0, &standard());
        bytes[26..28].copy_from_slice(&33u16.to_be_bytes());
        malformed_with(&bytes, "more than 32");
        let mut sections = standard();
        sections.push((9, b"x"));
        malformed_with(&eif(0, &sections), "unknown type 9");
        sections.pop();
        sections.push((0, b"x"));
        malformed_with(&eif(0, &sections), "unknown type 0");
    }

    #[test]
    fn missing_or_repeated_kernel_cmdline_or_ramdisk_is_refused() {
        malformed_with(&eif(0, &[(2, CMDLINE), (3, BOOTSTRAP)]), "0 kernel");
        malformed_with(
            &eif(0, &[(1, KERNEL), (1, KERNEL), (2, CMDLINE), (3, BOOTSTRAP)]),
            "2 kernel",
        );
        malformed_with(&eif(0, &[(1, KERNEL), (3, BOOTSTRAP)]), "0 cmdline");
        malformed_with(&eif(0, &[(1, KERNEL), (2, CMDLINE)]), "no ramdisk");
        malformed_with(
            &eif(
                0,
                &[
                    (1, KERNEL),
                    (2, CMDLINE),
                    (5, METADATA),
                    (5, METADATA),
                    (3, BOOTSTRAP),
                ],
            ),
            "more than one metadata",
        );
    }

    #[test]
    fn two_or_oversized_signature_sections_are_refused() {
        let section = signature_section();
        let mut sections = standard();
        sections.push((4, &section));
        sections.push((4, &section));
        malformed_with(&eif(0, &sections), "two signature sections");
        let big = vec![0u8; (SIGNATURE_SECTION_MAX_BYTES + 1) as usize];
        let mut sections = standard();
        sections.push((4, &big));
        malformed_with(&eif(0, &sections), "is over");
    }

    #[test]
    fn a_signature_section_that_does_not_decode_is_refused() {
        for (bytes, needle) in [
            (vec![], "truncated"),
            (vec![0x80], "no signature"),
            (vec![0xa0], "expected a CBOR array"),
            (vec![0x9f], "indefinite"),
            (
                vec![0x81, 0xa1, 0x63, b'f', b'o', b'o', 0x40],
                "unknown key",
            ),
            (vec![0x81, 0xa0], "lacks"),
        ] {
            let err = signing_certificate_der(&bytes).unwrap_err();
            assert!(matches!(err, EifError::Signature(_)), "{err:?}");
            assert!(
                err.to_string().contains(needle),
                "wanted {needle:?} in {err}"
            );
        }
        let mut trailing = signature_section();
        trailing.push(0);
        let err = signing_certificate_der(&trailing).unwrap_err();
        assert!(err.to_string().contains("bytes follow"), "{err}");
    }

    /// The smallest certificate-shaped DER: SEQUENCE { SEQUENCE { INTEGER
    /// 0 }, SEQUENCE { NULL }, BIT STRING {} }.
    const MINIMAL_DER: &[u8] = &[
        0x30, 0x0c, 0x30, 0x03, 0x02, 0x01, 0x00, 0x30, 0x02, 0x05, 0x00, 0x03, 0x01, 0x00,
    ];

    fn pem(label: &str, der: &[u8]) -> Vec<u8> {
        use base64::Engine as _;
        let body = base64::engine::general_purpose::STANDARD.encode(der);
        format!("-----BEGIN {label}-----\n{body}\n-----END {label}-----\n").into_bytes()
    }

    #[test]
    fn a_certificate_that_is_not_pem_is_refused() {
        assert!(pem_certificate_der(b"not pem").is_err());
        assert!(
            pem_certificate_der(b"-----BEGIN CERTIFICATE-----\n!!!\n-----END CERTIFICATE-----\n")
                .is_err()
        );
        assert_eq!(
            pem_certificate_der(&pem("CERTIFICATE", MINIMAL_DER)).unwrap(),
            MINIMAL_DER
        );
    }

    #[test]
    fn der_that_openssl_would_re_encode_or_truncate_is_refused() {
        // Where AWS (X509::from_pem then to_der) and a hash of the raw bytes
        // could differ, the certificate is refused rather than mis-measured.
        let mut trailing = MINIMAL_DER.to_vec();
        trailing.push(0);
        let mut long_form = vec![0x30, 0x81, 0x0c];
        long_form.extend_from_slice(&MINIMAL_DER[2..]);
        let mut indefinite = vec![0x30, 0x80];
        indefinite.extend_from_slice(&MINIMAL_DER[2..]);
        indefinite.extend_from_slice(&[0, 0]);
        let two_children = [
            0x30, 0x09, 0x30, 0x03, 0x02, 0x01, 0x00, 0x30, 0x02, 0x05, 0x00,
        ];
        let mut four_children = MINIMAL_DER.to_vec();
        four_children[1] = 0x0f;
        four_children.extend_from_slice(&[0x03, 0x01, 0x00]);
        let mut inner_long = vec![0x30, 0x0d, 0x30, 0x81, 0x03];
        inner_long.extend_from_slice(&MINIMAL_DER[4..]);
        let not_a_sequence = [0x31, 0x00];
        let short = &MINIMAL_DER[..MINIMAL_DER.len() - 1];
        for (der, needle) in [
            (trailing.as_slice(), "bytes follow"),
            (long_form.as_slice(), "not minimal"),
            (indefinite.as_slice(), "indefinite"),
            (two_children.as_slice(), "three"),
            (four_children.as_slice(), "three"),
            (inner_long.as_slice(), "not minimal"),
            (not_a_sequence.as_slice(), "SEQUENCE"),
            (short, "truncated"),
            (&[], "truncated"),
        ] {
            let err = pem_certificate_der(&pem("CERTIFICATE", der)).unwrap_err();
            assert!(
                err.to_string().contains(needle),
                "{der:02x?}: wanted {needle:?} in {err}"
            );
        }
    }

    #[test]
    fn the_first_block_openssl_would_read_is_the_one_measured() {
        // OpenSSL skips blocks of other types (a key) but takes an
        // `X509 CERTIFICATE` block as a certificate: that one is refused,
        // never passed over for a later `CERTIFICATE`.
        let mut key_first = pem("PRIVATE KEY", &[1, 2, 3]);
        key_first.extend(pem("CERTIFICATE", MINIMAL_DER));
        assert_eq!(pem_certificate_der(&key_first).unwrap(), MINIMAL_DER);
        let mut x509_first = pem("X509 CERTIFICATE", MINIMAL_DER);
        x509_first.extend(pem("CERTIFICATE", MINIMAL_DER));
        assert!(pem_certificate_der(&x509_first).is_err());
        assert!(pem_certificate_der(&pem("TRUSTED CERTIFICATE", MINIMAL_DER)).is_err());
    }

    #[test]
    fn byte_strings_and_integer_arrays_both_decode() {
        // {"signing_certificate": h'..', "signature": [1, 2]} as CBOR.
        let pem = pem("CERTIFICATE", MINIMAL_DER);
        let mut cbor = vec![0x81, 0xa2, 0x73];
        cbor.extend_from_slice(b"signing_certificate");
        cbor.push(0x58);
        cbor.push(pem.len() as u8);
        cbor.extend_from_slice(&pem);
        cbor.push(0x69);
        cbor.extend_from_slice(b"signature");
        cbor.extend_from_slice(&[0x82, 0x01, 0x02]);
        assert_eq!(signing_certificate_der(&cbor).unwrap(), MINIMAL_DER);
    }
}
