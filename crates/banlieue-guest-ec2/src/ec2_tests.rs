// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `ec2.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::test_support::FakeHost;
    use std::fs;

    #[test]
    fn vendor_with_the_kernels_newline_is_ec2() {
        assert!(vendor_is_ec2(b"Amazon EC2\n"));
        assert!(vendor_is_ec2(b"  Amazon EC2 \0\0"));
    }

    #[test]
    fn other_vendors_are_not_ec2() {
        for other in [
            &b""[..],
            b"\n",
            b"Xen\n",
            b"amazon ec2\n",
            b"Amazon EC2 Nitro\n",
            b"Microsoft Corporation\n",
        ] {
            assert!(!vendor_is_ec2(other), "{other:?}");
        }
    }

    #[test]
    fn both_vendor_files_must_name_ec2() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sys = dir.path().join("sys_vendor");
        let board = dir.path().join("board_vendor");
        assert!(!is_ec2(&sys, &board), "missing files are not EC2");
        fs::write(&sys, "Amazon EC2\n").expect("write");
        assert!(!is_ec2(&sys, &board), "board_vendor missing");
        fs::write(&board, "QEMU\n").expect("write");
        assert!(!is_ec2(&sys, &board), "board_vendor is not EC2");
        fs::write(&board, "Amazon EC2\n").expect("write");
        assert!(is_ec2(&sys, &board));
    }

    #[test]
    fn instance_ids_are_i_and_8_or_17_lowercase_hex() {
        assert!(is_instance_id("i-0123abcd"));
        assert!(is_instance_id("i-0123456789abcdef0"));
        for bad in [
            "",
            "i-",
            "i-0123abc",
            "i-0123456789abcdef",
            "i-0123456789abcdef01",
            "i-0123ABCD",
            "x-0123abcd",
            "i-0123abc\n",
            "i-0123abcd extra",
            "ami-0123abcd",
        ] {
            assert!(!is_instance_id(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_nitro_asset_tag_holds_the_instance_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tag = dir.path().join("board_asset_tag");
        assert_eq!(instance_id_from_asset_tag(&tag), None);
        fs::write(&tag, "i-0123456789abcdef0\n").expect("write");
        assert_eq!(
            instance_id_from_asset_tag(&tag).as_deref(),
            Some("i-0123456789abcdef0")
        );
        fs::write(&tag, "Not Specified\n").expect("write");
        assert_eq!(instance_id_from_asset_tag(&tag), None);
    }

    #[test]
    fn boot_id_is_trimmed_and_never_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("boot_id");
        assert_eq!(boot_id(&path), None);
        fs::write(&path, "\n").expect("write");
        assert_eq!(boot_id(&path), None);
        fs::write(&path, "5c4b2d1e-0000-4000-8000-000000000001\n").expect("write");
        assert_eq!(
            boot_id(&path).as_deref(),
            Some("5c4b2d1e-0000-4000-8000-000000000001")
        );
    }

    #[test]
    fn boot_mode_reads_the_kairos_markers() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(boot_mode(dir.path()), BootMode::Unknown);
        fs::write(dir.path().join(PASSIVE_MODE_FILE), "").expect("write");
        assert_eq!(boot_mode(dir.path()), BootMode::Passive);
        fs::write(dir.path().join(ACTIVE_MODE_FILE), "").expect("write");
        assert_eq!(boot_mode(dir.path()), BootMode::Active);
    }

    #[test]
    fn recovery_wins_over_any_other_marker() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join(ACTIVE_MODE_FILE), "").expect("write");
        fs::write(dir.path().join(RECOVERY_MODE_FILE), "").expect("write");
        assert_eq!(boot_mode(dir.path()), BootMode::Recovery);
    }

    #[test]
    fn only_active_and_passive_are_installed_boots() {
        assert!(BootMode::Active.is_installed());
        assert!(BootMode::Passive.is_installed());
        assert!(!BootMode::Recovery.is_installed());
        assert!(!BootMode::Unknown.is_installed());
    }

    #[test]
    fn the_gate_acts_only_on_an_installed_ec2_boot() {
        let off = FakeHost::new(false, Some(ACTIVE_MODE_FILE));
        assert_eq!(gate(&off.host), Gate::NotEc2);
        let recovery = FakeHost::new(true, Some(RECOVERY_MODE_FILE));
        assert_eq!(
            gate(&recovery.host),
            Gate::NotInstalledBoot(BootMode::Recovery)
        );
        let live = FakeHost::new(true, None);
        assert_eq!(gate(&live.host), Gate::NotInstalledBoot(BootMode::Unknown));
        let passive = FakeHost::new(true, Some(PASSIVE_MODE_FILE));
        assert_eq!(gate(&passive.host), Gate::Act);
        let active = FakeHost::new(true, Some(ACTIVE_MODE_FILE));
        assert_eq!(gate(&active.host), Gate::Act);
    }
}
