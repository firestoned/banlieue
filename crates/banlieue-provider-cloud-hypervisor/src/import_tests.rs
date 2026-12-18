// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `import.rs`, on real directories. The pull itself is
//! covered against a real registry by `banlieue-oci`'s live tests.

#[cfg(test)]
mod tests {
    use super::super::*;

    #[test]
    fn a_held_image_is_copied_not_pulled() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        std::fs::write(b.path().join("x.raw"), b"disk").unwrap();
        let dirs = vec![a.path().to_path_buf(), b.path().to_path_buf()];

        let plan = copy_plan(&dirs, "x.raw");
        assert_eq!(plan.source, Some(b.path().join("x.raw")));
        assert_eq!(plan.missing, vec![a.path().join("x.raw")]);

        place_copy(&b.path().join("x.raw"), &a.path().join("x.raw")).unwrap();
        assert_eq!(std::fs::read(a.path().join("x.raw")).unwrap(), b"disk");
        assert!(!a.path().join("x.raw.partial").exists());
        // Like an admin-placed image: owner and group only (found live as
        // 0644 from the default umask).
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(a.path().join("x.raw"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, CACHE_FILE_MODE);
        assert_eq!(copy_plan(&dirs, "x.raw").missing, Vec::<PathBuf>::new());
    }

    #[test]
    fn nothing_held_means_pull_into_the_first() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let dirs = vec![a.path().to_path_buf(), b.path().to_path_buf()];
        let plan = copy_plan(&dirs, "x.raw");
        assert!(plan.source.is_none());
        assert_eq!(plan.missing.len(), 2);
    }

    /// A stale partial from a crashed run is replaced; a symlink planted at
    /// the final name is not written through (the rename replaces it).
    #[test]
    fn a_stale_partial_is_replaced() {
        let a = tempfile::tempdir().unwrap();
        let src = a.path().join("src.raw");
        std::fs::write(&src, b"disk").unwrap();
        std::fs::write(a.path().join("x.raw.partial"), b"junk").unwrap();
        place_copy(&src, &a.path().join("x.raw")).unwrap();
        assert_eq!(std::fs::read(a.path().join("x.raw")).unwrap(), b"disk");
    }

    // ---- served artifacts (ADR-0190) ----

    const HEX_A: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const HEX_B: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
    const UID: &str = "6f1c2d3e-4a5b-4c6d-8e7f-0a1b2c3d4e5f";

    fn served_args() -> ImportArgs {
        ImportArgs {
            reference: None,
            file: format!("gw-{HEX_A}.raw"),
            served_file: Some(format!("gw-{HEX_A}.raw.gz")),
            vmimage_name: Some("gw".into()),
            vmimage_uid: Some(UID.into()),
            raw_sha256: Some(HEX_A.into()),
            compressed_sha256: Some(HEX_B.into()),
            raw_size: Some(4096),
            compressed_size: Some(512),
        }
    }

    #[test]
    fn served_arguments_are_re_checked_and_must_match_the_cache_name() {
        let t = served_target_from_args(&served_args()).unwrap();
        assert_eq!(t.file, format!("gw-{HEX_A}.raw"));
        assert_eq!(t.served_file, format!("gw-{HEX_A}.raw.gz"));

        let mut wrong_name = served_args();
        wrong_name.file = format!("other-{HEX_A}.raw");
        assert!(served_target_from_args(&wrong_name).is_err());

        for edit in [
            (|a: &mut ImportArgs| a.served_file = Some("../x.raw.gz".into()))
                as fn(&mut ImportArgs),
            |a| a.raw_sha256 = Some("zz".into()),
            |a| a.compressed_sha256 = None,
            |a| a.raw_size = Some(0),
            |a| a.vmimage_name = None,
        ] {
            let mut a = served_args();
            edit(&mut a);
            assert!(served_target_from_args(&a).is_err());
        }
    }

    #[test]
    fn a_file_already_held_is_copied_and_never_fetched() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let t = served_target_from_args(&served_args()).unwrap();
        std::fs::write(b.path().join(&t.file), b"disk").unwrap();
        let dirs = vec![a.path().to_path_buf(), b.path().to_path_buf()];
        let (source, missing) = choose_source(&dirs, &t);
        assert_eq!(source, Source::Held(b.path().join(&t.file)));
        assert_eq!(missing, vec![a.path().join(&t.file)]);
    }

    /// Two VMImages with the same raw hash share bytes: the second is
    /// copied from the first's pulled file, with no fetch.
    #[test]
    fn the_same_raw_hash_under_another_name_is_copied_not_fetched() {
        let a = tempfile::tempdir().unwrap();
        let t = served_target_from_args(&served_args()).unwrap();
        let first = a.path().join(format!("first-{HEX_A}.raw"));
        std::fs::write(&first, b"disk").unwrap();
        crate::vmimage::write_marker(
            &first,
            &crate::vmimage::PulledMarker {
                vmimage_uid: UID.into(),
                raw_sha256: HEX_A.into(),
                compressed_sha256: HEX_B.into(),
            },
        )
        .unwrap();
        let dirs = vec![a.path().to_path_buf()];
        let (source, missing) = choose_source(&dirs, &t);
        assert_eq!(source, Source::SameContent(first));
        assert_eq!(missing, vec![a.path().join(&t.file)]);
    }

    /// An admin's file whose name merely ends in the hash is not a source.
    #[test]
    fn an_unmarked_lookalike_is_not_a_source() {
        let a = tempfile::tempdir().unwrap();
        let t = served_target_from_args(&served_args()).unwrap();
        std::fs::write(a.path().join(format!("admin-{HEX_A}.raw")), b"x").unwrap();
        let (source, _) = choose_source(&[a.path().to_path_buf()], &t);
        assert_eq!(source, Source::Fetch);
    }

    #[test]
    fn a_placed_copy_carries_its_marker() {
        let a = tempfile::tempdir().unwrap();
        let src = a.path().join("src.raw");
        std::fs::write(&src, b"disk").unwrap();
        let dest = a.path().join(format!("gw-{HEX_A}.raw"));
        let marker = crate::vmimage::PulledMarker {
            vmimage_uid: UID.into(),
            raw_sha256: HEX_A.into(),
            compressed_sha256: HEX_B.into(),
        };
        place_marked(&src, &dest, &marker).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"disk");
        assert_eq!(crate::vmimage::read_marker(&dest), Some(marker));
        assert!(crate::vmimage::is_pulled(
            a.path(),
            dest.file_name().unwrap().to_str().unwrap()
        ));
    }
}
