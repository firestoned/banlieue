// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `system.rs`: program lookup, and the real device type
//! against a regular file.

#[cfg(test)]
mod tests {
    use super::super::*;
    use std::fs;

    #[test]
    fn programs_are_found_in_the_first_directory_that_has_them() {
        let root = tempfile::tempdir().expect("tempdir");
        let a = root.path().join("a");
        let b = root.path().join("b");
        fs::create_dir_all(&a).expect("a");
        fs::create_dir_all(&b).expect("b");
        fs::write(b.join("resize2fs"), "").expect("b/resize2fs");
        let dirs = [a.as_path(), b.as_path()];
        assert_eq!(find_program("resize2fs", &dirs), Some(b.join("resize2fs")));
        fs::write(a.join("resize2fs"), "").expect("a/resize2fs");
        assert_eq!(find_program("resize2fs", &dirs), Some(a.join("resize2fs")));
        assert_eq!(find_program("cryptsetup", &dirs), None);
    }

    #[test]
    fn a_name_with_a_slash_is_never_looked_up() {
        let root = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(root.path().join("sub")).expect("sub");
        fs::write(root.path().join("sub/x"), "").expect("x");
        assert_eq!(find_program("sub/x", &[root.path()]), None);
        assert_eq!(find_program("../x", &[root.path()]), None);
    }

    #[test]
    fn the_program_dirs_are_absolute() {
        assert!(PROGRAM_DIRS.iter().all(|d| d.starts_with('/')));
    }

    #[test]
    fn a_device_file_reads_writes_and_sizes() {
        let root = tempfile::tempdir().expect("tempdir");
        let path = root.path().join("disk");
        fs::write(&path, vec![0u8; 4096]).expect("disk");
        let mut dev = RealSystem.open(&path, true).expect("open");
        assert_eq!(dev.size_bytes().expect("size"), 4096);
        dev.write_at(512, b"EFI PART").expect("write");
        dev.sync().expect("sync");
        let mut buf = [0u8; 8];
        dev.read_at(512, &mut buf).expect("read");
        assert_eq!(&buf, b"EFI PART");
        let mut past = [0u8; 8];
        assert!(
            dev.read_at(4092, &mut past).is_err(),
            "short read is an error"
        );
    }

    #[test]
    fn resizing_a_partition_of_a_regular_file_fails() {
        let root = tempfile::tempdir().expect("tempdir");
        let path = root.path().join("disk");
        fs::write(&path, vec![0u8; 4096]).expect("disk");
        let mut dev = RealSystem.open(&path, true).expect("open");
        assert!(dev.resize_partition(5, 0, 4096).is_err());
    }

    #[test]
    fn a_missing_program_is_an_error_not_a_shell_lookup() {
        assert!(RealSystem.run("banlieue-no-such-program", &[]).is_err());
    }
}
