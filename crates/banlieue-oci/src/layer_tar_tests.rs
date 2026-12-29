// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `layer_tar.rs`: every rule of ADR-0197 Decision 2, point
//! 1, on tar bytes built here, header by header.

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::super::*;

    const WANTED: &str = "usr/share/banlieue/enclave/enclave.eif";
    const MAX: u64 = 1024 * 1024;
    const FILE_MODE: u64 = 0o644;
    const DIR_MODE: u64 = 0o755;

    /// One tar entry, as a test describes it.
    #[derive(Clone)]
    struct Entry {
        name: String,
        typeflag: u8,
        mode: u64,
        uid: u64,
        gid: u64,
        data: Vec<u8>,
        magic: &'static [u8; 8],
        prefix: String,
        /// Size written in the header, when it must differ from the data.
        size: Option<u64>,
    }

    fn file(name: &str, data: &[u8]) -> Entry {
        Entry {
            name: name.into(),
            typeflag: b'0',
            mode: FILE_MODE,
            uid: 0,
            gid: 0,
            data: data.to_vec(),
            magic: b"ustar\x0000",
            prefix: String::new(),
            size: None,
        }
    }

    fn dir(name: &str) -> Entry {
        Entry {
            typeflag: b'5',
            mode: DIR_MODE,
            ..file(name, b"")
        }
    }

    fn kind(name: &str, typeflag: u8) -> Entry {
        Entry {
            typeflag,
            ..file(name, b"")
        }
    }

    fn pax(records: &[(&str, &str)]) -> Entry {
        let mut body = Vec::new();
        for (k, v) in records {
            let rest = format!(" {k}={v}\n");
            // The length counts its own digits.
            let mut len = rest.len() + 1;
            while format!("{len}{rest}").len() != len {
                len += 1;
            }
            body.extend_from_slice(format!("{len}{rest}").as_bytes());
        }
        Entry {
            typeflag: b'x',
            ..file("PaxHeaders/x", &body)
        }
    }

    fn octal(field: &mut [u8], value: u64) {
        let width = field.len() - 1;
        let text = format!("{value:0width$o}");
        field[..width].copy_from_slice(text.as_bytes());
        field[width] = 0;
    }

    fn header(e: &Entry) -> [u8; TAR_BLOCK] {
        let mut h = [0u8; TAR_BLOCK];
        h[..e.name.len()].copy_from_slice(e.name.as_bytes());
        octal(&mut h[100..108], e.mode);
        octal(&mut h[108..116], e.uid);
        octal(&mut h[116..124], e.gid);
        octal(&mut h[124..136], e.size.unwrap_or(e.data.len() as u64));
        octal(&mut h[136..148], 0);
        h[156] = e.typeflag;
        h[257..265].copy_from_slice(e.magic);
        h[345..345 + e.prefix.len()].copy_from_slice(e.prefix.as_bytes());
        h[148..156].fill(b' ');
        let sum: u64 = h.iter().map(|b| u64::from(*b)).sum();
        let text = format!("{sum:06o}\0 ");
        h[148..156].copy_from_slice(text.as_bytes());
        h
    }

    fn entry_bytes(e: &Entry) -> Vec<u8> {
        let mut out = header(e).to_vec();
        out.extend_from_slice(&e.data);
        let pad = (TAR_BLOCK - e.data.len() % TAR_BLOCK) % TAR_BLOCK;
        out.extend(std::iter::repeat_n(0u8, pad));
        out
    }

    fn archive(entries: &[Entry]) -> Vec<u8> {
        let mut out: Vec<u8> = entries.iter().flat_map(entry_bytes).collect();
        out.extend([0u8; 2 * TAR_BLOCK]);
        out
    }

    fn parents() -> Vec<Entry> {
        [
            "usr/",
            "usr/share/",
            "usr/share/banlieue/",
            "usr/share/banlieue/enclave/",
        ]
        .iter()
        .map(|d| dir(d))
        .collect()
    }

    fn good(data: &[u8]) -> Vec<Entry> {
        let mut entries = parents();
        entries.push(file(WANTED, data));
        entries
    }

    fn read_all(r: &mut dyn Read) -> Vec<u8> {
        let mut v = Vec::new();
        r.read_to_end(&mut v).unwrap();
        v
    }

    fn walk(bytes: &[u8]) -> Result<WalkedFile<Vec<u8>>> {
        single_file(bytes, WANTED, MAX, read_all)
    }

    fn refused_with(entries: &[Entry], needle: &str) {
        refused_bytes(&archive(entries), needle);
    }

    fn refused_bytes(bytes: &[u8], needle: &str) {
        let err = walk(bytes).unwrap_err();
        assert!(matches!(err, Error::Layer(_)), "{err:?}");
        let text = err.to_string();
        assert!(text.contains(needle), "wanted {needle:?} in {text:?}");
    }

    // ------------------------------------------------------------ accepted

    #[test]
    fn the_file_and_its_parents_are_accepted_and_handed_over() {
        let data = b"pretend EIF bytes".repeat(100);
        let walked = walk(&archive(&good(&data))).unwrap();
        assert_eq!(walked.len, data.len() as u64);
        assert_eq!(walked.value, data);
    }

    #[test]
    fn the_file_alone_without_directory_entries_is_accepted() {
        let walked = walk(&archive(&[file(WANTED, b"x")])).unwrap();
        assert_eq!(walked.value, b"x");
    }

    #[test]
    fn a_leading_dot_slash_and_the_root_entry_are_accepted() {
        let entries = [dir("./"), dir("./usr/"), file(&format!("./{WANTED}"), b"x")];
        assert_eq!(walk(&archive(&entries)).unwrap().value, b"x");
    }

    #[test]
    fn an_empty_file_is_accepted() {
        let walked = walk(&archive(&good(b""))).unwrap();
        assert_eq!(walked.len, 0);
    }

    #[test]
    fn a_file_on_a_block_boundary_is_accepted() {
        let data = vec![7u8; 2 * TAR_BLOCK];
        assert_eq!(walk(&archive(&good(&data))).unwrap().value, data);
    }

    #[test]
    fn a_ustar_prefix_is_joined_to_the_name() {
        let mut e = file("enclave.eif", b"x");
        e.prefix = "usr/share/banlieue/enclave".into();
        assert_eq!(walk(&archive(&[e])).unwrap().value, b"x");
    }

    #[test]
    fn the_gnu_magic_is_accepted() {
        let mut e = file(WANTED, b"x");
        e.magic = b"ustar  \x00";
        assert_eq!(walk(&archive(&[e])).unwrap().value, b"x");
    }

    #[test]
    fn pax_times_owner_names_size_and_path_are_honoured() {
        let entries = [
            pax(&[
                ("mtime", "1700000000.5"),
                ("uname", "root"),
                ("path", WANTED),
            ]),
            file("short-name", b"hello"),
        ];
        assert_eq!(walk(&archive(&entries)).unwrap().value, b"hello");
        let mut sized = file(WANTED, b"abc");
        sized.size = Some(0);
        let entries = [pax(&[("size", "3")]), sized];
        assert_eq!(walk(&archive(&entries)).unwrap().value, b"abc");
    }

    #[test]
    fn an_archive_without_its_end_marker_is_refused() {
        // Without the marker an unpacker reads on into whatever follows (a
        // second gzip member, for one), so the walk must not stop early.
        let bytes: Vec<u8> = good(b"x").iter().flat_map(entry_bytes).collect();
        refused_bytes(&bytes, "no end-of-archive marker");
        refused_bytes(&[], "no end-of-archive marker");
    }

    #[test]
    fn a_consumer_that_reads_nothing_still_gets_the_archive_checked() {
        let mut bytes = archive(&good(b"data"));
        bytes.push(1);
        let err = single_file(&bytes[..], WANTED, MAX, |_| ()).unwrap_err();
        assert!(err.to_string().contains("end-of-archive"), "{err}");
        let ok = single_file(&archive(&good(b"data"))[..], WANTED, MAX, |_| 5).unwrap();
        assert_eq!(ok.value, 5);
    }

    #[test]
    fn a_signed_checksum_is_accepted() {
        // A name byte with the high bit set makes the signed and unsigned
        // sums differ; write the signed one.
        let mut bytes = archive(&[file(WANTED, b"x")]);
        // Put a high byte in the (unused) mtime padding position and fix
        // the checksum to the signed sum.
        bytes[147] = 0xff;
        bytes[148..156].fill(b' ');
        let signed: i64 = bytes[..TAR_BLOCK].iter().map(|b| i64::from(*b as i8)).sum();
        let text = format!("{signed:06o}\0 ");
        bytes[148..156].copy_from_slice(text.as_bytes());
        assert_eq!(walk(&bytes).unwrap().value, b"x");
    }

    // ------------------------------------------------------------ refused: entries

    #[test]
    fn another_regular_file_is_refused() {
        let mut entries = good(b"x");
        entries.push(file("etc/passwd", b"root::0:0"));
        refused_with(&entries, "is a file other than");
    }

    #[test]
    fn a_sibling_of_the_file_is_refused() {
        refused_with(
            &[
                file("usr/share/banlieue/enclave/other.eif", b"x"),
                file(WANTED, b"x"),
            ],
            "is a file other than",
        );
    }

    #[test]
    fn a_whiteout_is_refused() {
        refused_with(
            &[file("usr/share/.wh.banlieue", b""), file(WANTED, b"x")],
            "whiteout",
        );
        refused_with(
            &[file("usr/.wh..wh..opq", b""), file(WANTED, b"x")],
            "whiteout",
        );
    }

    #[test]
    fn links_devices_and_fifos_are_refused() {
        for (flag, needle) in [
            (b'1', "hard link"),
            (b'2', "symlink"),
            (b'3', "character device"),
            (b'4', "block device"),
            (b'6', "FIFO"),
            (b'g', "global PAX header"),
            (b'L', "GNU long name"),
            (b'S', "GNU sparse"),
            (b'7', "type this layer may not hold"),
        ] {
            refused_with(&[kind(WANTED, flag)], needle);
        }
    }

    #[test]
    fn a_symlink_at_a_parent_path_is_refused() {
        refused_with(
            &[kind("usr/share/banlieue", b'2'), file(WANTED, b"x")],
            "symlink",
        );
    }

    #[test]
    fn the_file_twice_is_refused() {
        refused_with(&[file(WANTED, b"a"), file(WANTED, b"b")], "appears twice");
    }

    #[test]
    fn a_directory_twice_is_refused() {
        refused_with(
            &[dir("usr/"), dir("usr"), file(WANTED, b"x")],
            "appears twice",
        );
    }

    #[test]
    fn a_directory_that_is_not_a_parent_is_refused() {
        refused_with(&[dir("etc/"), file(WANTED, b"x")], "not a parent");
        refused_with(&[dir("usr/sharex/"), file(WANTED, b"x")], "not a parent");
        refused_with(
            &[dir(&format!("{WANTED}/")), file(WANTED, b"x")],
            "not a parent",
        );
    }

    #[test]
    fn a_file_named_with_a_trailing_slash_is_refused() {
        refused_with(&[file(&format!("{WANTED}/"), b"")], "is a file other than");
    }

    #[test]
    fn no_file_at_all_is_refused() {
        refused_with(&parents(), "does not hold");
    }

    // ------------------------------------------------------------ refused: paths

    #[test]
    fn an_absolute_path_is_refused() {
        refused_with(&[file(&format!("/{WANTED}"), b"x")], "absolute path");
    }

    #[test]
    fn path_traversal_is_refused() {
        for bad in [
            "usr/../usr/share/banlieue/enclave/enclave.eif",
            "../usr/share/banlieue/enclave/enclave.eif",
            "usr/./share/banlieue/enclave/enclave.eif",
            "usr//share/banlieue/enclave/enclave.eif",
        ] {
            refused_with(&[file(bad, b"x")], "component");
        }
        refused_with(
            &[pax(&[("path", "../../etc/shadow")]), file(WANTED, b"x")],
            "component",
        );
    }

    // ------------------------------------------------------------ refused: metadata

    #[test]
    fn special_mode_bits_are_refused() {
        for bits in [0o4755, 0o2755, 0o1755] {
            let mut e = file(WANTED, b"x");
            e.mode = bits;
            refused_with(&[e], "setuid, setgid or sticky");
        }
        let mut d = dir("usr/");
        d.mode = 0o1755;
        refused_with(&[d, file(WANTED, b"x")], "setuid, setgid or sticky");
    }

    #[test]
    fn a_directory_writable_by_others_or_not_owned_by_root_is_refused() {
        let mut d = dir("usr/");
        d.mode = 0o777;
        refused_with(&[d, file(WANTED, b"x")], "not 755");
        let mut d = dir("usr/");
        d.uid = 1000;
        refused_with(&[d, file(WANTED, b"x")], "not owned by root");
        let entries = [pax(&[("gid", "50")]), dir("usr/"), file(WANTED, b"x")];
        refused_with(&entries, "not owned by root");
    }

    #[test]
    fn a_directory_of_any_mode_but_0755_is_refused() {
        // A parent entry's mode is applied to /usr and its children in the
        // image: 0700 or 0000 would lock everyone else out of /usr.
        for mode in [0o700, 0o000, 0o775, 0o750, 0o555] {
            let mut d = dir("usr/");
            d.mode = mode;
            refused_with(&[d, file(WANTED, b"x")], "not 755");
        }
        assert_eq!(walk(&archive(&good(b"x"))).unwrap().value, b"x");
    }

    #[test]
    fn the_file_must_be_root_owned_and_not_writable_or_executable_by_others() {
        let mut e = file(WANTED, b"x");
        e.uid = 1000;
        refused_with(&[e], "not owned by root");
        let entries = [pax(&[("gid", "50")]), file(WANTED, b"x")];
        refused_with(&entries, "not owned by root");
        for mode in [0o666, 0o664, 0o646, 0o755, 0o744, 0o000, 0o044] {
            let mut e = file(WANTED, b"x");
            e.mode = mode;
            refused_with(&[e], "mode");
        }
        for mode in [0o644, 0o444, 0o640, 0o600, 0o400] {
            let mut e = file(WANTED, b"x");
            e.mode = mode;
            assert_eq!(walk(&archive(&[e])).unwrap().value, b"x", "{mode:o}");
        }
    }

    #[test]
    fn a_directory_with_data_is_refused() {
        let mut d = dir("usr/");
        d.data = vec![1; 10];
        refused_with(&[d, file(WANTED, b"x")], "has data");
    }

    #[test]
    fn extended_attributes_and_link_targets_in_pax_are_refused() {
        for key in [
            "SCHILY.xattr.security.capability",
            "linkpath",
            "LIBARCHIVE.xattr.user.x",
        ] {
            refused_with(&[pax(&[(key, "x")]), file(WANTED, b"x")], "is not accepted");
        }
    }

    #[test]
    fn malformed_or_repeated_pax_headers_are_refused() {
        refused_with(
            &[pax(&[("path", "a"), ("path", "b")]), file(WANTED, b"x")],
            "appears twice",
        );
        refused_with(&[pax(&[]), pax(&[]), file(WANTED, b"x")], "two PAX headers");
        refused_with(
            &[pax(&[("size", "lots")]), file(WANTED, b"x")],
            "not a number",
        );
        let mut bad = pax(&[]);
        bad.data = b"99 path=x\n".to_vec();
        refused_with(&[bad, file(WANTED, b"x")], "malformed");
        let mut bad = pax(&[]);
        bad.data = b"nospace".to_vec();
        refused_with(&[bad, file(WANTED, b"x")], "no length");
        refused_with(
            &[file(WANTED, b"x"), pax(&[("mtime", "1")])],
            "PAX header is followed",
        );
    }

    #[test]
    fn an_oversized_pax_header_is_refused() {
        let mut big = pax(&[]);
        big.size = Some(PAX_HEADER_MAX_BYTES + 1);
        refused_bytes(&entry_bytes(&big), "PAX header of");
    }

    #[test]
    fn a_file_over_the_bound_is_refused_before_it_is_read() {
        let data = vec![1u8; 100];
        let err = single_file(&archive(&good(&data))[..], WANTED, 99, |_| -> u8 {
            panic!("consume must not run")
        })
        .unwrap_err();
        assert!(err.to_string().contains("over the 99-byte bound"), "{err}");
    }

    #[test]
    fn a_pax_size_over_the_bound_is_refused() {
        let mut e = file(WANTED, b"x");
        e.size = Some(1);
        let entries = [pax(&[("size", &(MAX + 1).to_string())]), e];
        refused_with(&entries, "-byte bound");
    }

    // ------------------------------------------------------------ refused: framing

    #[test]
    fn a_bad_checksum_is_refused() {
        let mut bytes = archive(&good(b"x"));
        bytes[0] ^= 1;
        refused_bytes(&bytes, "checksum");
    }

    #[test]
    fn a_header_that_is_not_ustar_is_refused() {
        let mut e = file(WANTED, b"x");
        e.magic = b"\0\0\0\0\0\0\0\0";
        refused_with(&[e], "not a ustar");
    }

    #[test]
    fn a_base256_size_is_refused() {
        let mut bytes = archive(&[file(WANTED, b"x")]);
        bytes[124] = 0x80;
        bytes[148..156].fill(b' ');
        let sum: u64 = bytes[..TAR_BLOCK].iter().map(|b| u64::from(*b)).sum();
        bytes[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        refused_bytes(&bytes, "base-256");
    }

    #[test]
    fn a_truncated_archive_is_refused() {
        let bytes = archive(&good(&vec![3u8; 3 * TAR_BLOCK]));
        // Cut inside the file's data.
        let end = bytes.len() - 2 * TAR_BLOCK - 2 * TAR_BLOCK;
        refused_bytes(&bytes[..end], "ends inside");
        // Cut inside a header.
        refused_bytes(&bytes[..TAR_BLOCK / 2], "ends inside a header");
    }

    #[test]
    fn data_after_the_end_marker_is_refused() {
        let mut bytes = archive(&good(b"x"));
        bytes.extend(entry_bytes(&file("etc/shadow", b"x")));
        refused_bytes(&bytes, "follows the end-of-archive marker");
    }

    #[test]
    fn zero_padding_after_the_end_marker_is_accepted() {
        let mut bytes = archive(&good(b"x"));
        bytes.extend([0u8; 10 * TAR_BLOCK]);
        assert_eq!(walk(&bytes).unwrap().value, b"x");
    }

    // ------------------------------------------------------------ helpers

    #[test]
    fn parents_are_proper_prefixes_on_component_boundaries() {
        assert!(is_parent("", WANTED));
        assert!(is_parent("usr", WANTED));
        assert!(is_parent("usr/share/banlieue/enclave", WANTED));
        assert!(!is_parent("us", WANTED));
        assert!(!is_parent(WANTED, WANTED));
    }

    #[test]
    fn normalize_drops_one_leading_dot_slash_and_reports_a_trailing_slash() {
        assert_eq!(normalize("./usr/").unwrap(), ("usr".to_string(), true));
        assert_eq!(normalize("usr").unwrap(), ("usr".to_string(), false));
        assert_eq!(normalize(".").unwrap(), (String::new(), true));
        assert!(normalize("././usr").is_err());
        assert!(normalize("").is_err());
    }
}
