// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `oemfile.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn mode(path: &std::path::Path) -> u32 {
        fs::metadata(path).expect("meta").permissions().mode() & 0o777
    }

    #[test]
    fn a_new_file_is_written_with_the_mode_and_no_temp_left() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(write_atomically(dir.path(), "a.yaml", ".a.tmp", b"x", 0o600).expect("write"));
        assert_eq!(fs::read(dir.path().join("a.yaml")).expect("read"), b"x");
        assert_eq!(mode(&dir.path().join("a.yaml")), 0o600);
        assert!(!dir.path().join(".a.tmp").exists());
    }

    #[test]
    fn the_same_bytes_change_nothing_but_the_mode() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("a.yaml");
        fs::write(&path, b"x").expect("seed");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("chmod");
        assert!(!write_atomically(dir.path(), "a.yaml", ".a.tmp", b"x", 0o600).expect("write"));
        assert_eq!(mode(&path), 0o600);
    }

    #[test]
    fn new_bytes_replace_the_file_and_a_stale_temp_is_ignored() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("a.yaml"), b"old").expect("seed");
        fs::write(dir.path().join(".a.tmp"), b"crash leftover").expect("temp");
        assert!(write_atomically(dir.path(), "a.yaml", ".a.tmp", b"new", 0o600).expect("write"));
        assert_eq!(fs::read(dir.path().join("a.yaml")).expect("read"), b"new");
        assert!(!dir.path().join(".a.tmp").exists());
    }

    #[test]
    fn a_missing_directory_is_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(write_atomically(&dir.path().join("nope"), "a", ".a", b"x", 0o600).is_err());
    }
}
