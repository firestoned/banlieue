// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `topology.rs`, against a fake `/dev` and sysfs.

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::test_support::FakeBlock;

    const GIB: u64 = 1024 * 1024 * 1024;
    const LUKS_UUID: &str = "CRYPT-LUKS2-0123456789abcdef0123456789abcdef-COS_PERSISTENT";

    fn plain() -> FakeBlock {
        let b = FakeBlock::new();
        b.disk("nvme0n1", 16 * GIB, 512)
            .partition("nvme0n1", "nvme0n1p5", 5, 2 * GIB)
            .label("nvme0n1p5");
        b
    }

    fn sealed(label_target: &str) -> FakeBlock {
        let b = FakeBlock::new();
        b.disk("nvme0n1", 16 * GIB, 512)
            .partition("nvme0n1", "nvme0n1p5", 5, 2 * GIB)
            .mapping(
                "nvme0n1p5",
                "dm-0",
                "COS_PERSISTENT",
                LUKS_UUID,
                2 * GIB - 16 * 1024 * 1024,
            )
            .label(label_target);
        b
    }

    #[test]
    fn a_plain_partition_and_its_disk_are_found() {
        let b = plain();
        let p = b.paths.locate().expect("locate");
        assert_eq!(
            p,
            Persistent {
                partition: "nvme0n1p5".to_string(),
                number: 5,
                disk: "nvme0n1".to_string(),
                luks: None,
            }
        );
        assert_eq!(b.paths.disk_device(&p), b.paths.dev_dir.join("nvme0n1"));
        assert_eq!(
            b.paths.filesystem_device(&p),
            b.paths.dev_dir.join("nvme0n1p5")
        );
        assert_eq!(Paths::filesystem_kernel_name(&p), "nvme0n1p5");
    }

    /// The disk is the sysfs parent, not a name derived from the partition's
    /// (finding 5: `PKNAME` named the partition itself on NVMe).
    #[test]
    fn the_disk_is_the_sysfs_parent_whatever_the_names() {
        let b = FakeBlock::new();
        b.disk("xvda", 16 * GIB, 512)
            .partition("xvda", "xvda5", 5, 2 * GIB)
            .label("xvda5");
        assert_eq!(b.paths.locate().expect("locate").disk, "xvda");
    }

    #[test]
    fn a_label_on_the_mapping_finds_the_partition_under_it() {
        let b = sealed("dm-0");
        let p = b.paths.locate().expect("locate");
        assert_eq!(p.partition, "nvme0n1p5");
        assert_eq!(p.disk, "nvme0n1");
        assert_eq!(
            p.luks,
            Some(Mapping {
                kernel_name: "dm-0".to_string(),
                name: "COS_PERSISTENT".to_string(),
            })
        );
        assert_eq!(
            b.paths.filesystem_device(&p),
            b.paths.dev_dir.join("mapper/COS_PERSISTENT")
        );
        assert_eq!(Paths::filesystem_kernel_name(&p), "dm-0");
    }

    #[test]
    fn a_label_on_the_luks_header_finds_the_mapping_above_it() {
        let b = sealed("nvme0n1p5");
        let p = b.paths.locate().expect("locate");
        assert_eq!(p.partition, "nvme0n1p5");
        assert_eq!(p.luks.map(|m| m.name).as_deref(), Some("COS_PERSISTENT"));
    }

    #[test]
    fn a_mapping_that_is_not_luks_is_refused() {
        let b = FakeBlock::new();
        b.disk("nvme0n1", 16 * GIB, 512)
            .partition("nvme0n1", "nvme0n1p5", 5, 2 * GIB)
            .mapping("nvme0n1p5", "dm-0", "vg-lv", "LVM-abc", 2 * GIB)
            .label("dm-0");
        assert!(matches!(
            b.paths.locate(),
            Err(TopologyError::Unsupported(_))
        ));
    }

    #[test]
    fn no_label_is_an_error() {
        let b = FakeBlock::new();
        assert!(matches!(b.paths.locate(), Err(TopologyError::NoLabel(_))));
    }

    #[test]
    fn a_filesystem_on_the_whole_disk_is_refused() {
        let b = FakeBlock::new();
        b.disk("nvme0n1", 16 * GIB, 512).label("nvme0n1");
        assert!(b.paths.locate().is_err());
    }

    #[test]
    fn sizes_and_sector_sizes_come_from_sysfs() {
        let b = plain();
        assert_eq!(b.paths.size_bytes("nvme0n1").expect("size"), 16 * GIB);
        assert_eq!(b.paths.size_bytes("nvme0n1p5").expect("size"), 2 * GIB);
        assert_eq!(b.paths.logical_block_size("nvme0n1").expect("lbs"), 512);
        b.set_size("nvme0n1p5", 3 * GIB);
        assert_eq!(b.paths.size_bytes("nvme0n1p5").expect("size"), 3 * GIB);
    }

    #[test]
    fn an_odd_sector_size_is_refused() {
        let b = FakeBlock::new();
        b.disk("nvme0n1", 16 * GIB, 520);
        assert!(b.paths.logical_block_size("nvme0n1").is_err());
    }
}
