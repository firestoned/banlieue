// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `grow.rs`: the whole grow against an in-memory disk, a
//! fake sysfs and a recording program runner.

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::gpt::Plan;
    use crate::test_support::{
        FakeSystem, LARGE_SECTORS, PERSISTENT_NUMBER, Recorded, TEMPLATE_SECTORS, VOLUME_SECTOR,
        Volume, fs_device, persistent_bytes, sector,
    };

    const SS: usize = VOLUME_SECTOR;

    fn plain() -> Volume {
        Volume::plain("nvme0n1", "nvme0n1p5", LARGE_SECTORS)
    }

    fn sealed() -> Volume {
        Volume::sealed("nvme0n1", "nvme0n1p5", LARGE_SECTORS)
    }

    fn plan_after(sys: &FakeSystem, disk: &std::path::Path) -> Plan {
        let data = sys.data(disk);
        let at = 2 * SS;
        crate::gpt::plan(
            sector(&data, SS, 1),
            &data[at..at + 16 * 1024],
            SS,
            LARGE_SECTORS,
            PERSISTENT_NUMBER,
        )
        .expect("plan")
    }

    #[test]
    fn a_plain_partition_grows_then_the_kernel_then_the_filesystem() {
        let v = plain();
        let mut sys = v.first_boot();
        let mut log = Recorded::default();
        let changes = grow(&v.block.paths, &mut sys, &mut log).expect("grow");
        assert_eq!(
            changes,
            Changes {
                gpt: true,
                kernel: true,
                mapping: false,
                filesystem: true,
            }
        );
        assert_eq!(
            sys.actions(),
            [
                v.resize_event(),
                format!("run resize2fs {}", v.fs.display()),
            ]
        );
        assert!(matches!(plan_after(&sys, &v.disk), Plan::Filled(_)));
        assert!(log.text().contains("partition 5 extended"));
    }

    #[test]
    fn the_gpt_is_synced_before_the_kernel_is_told() {
        let v = plain();
        let mut sys = v.first_boot();
        grow(&v.block.paths, &mut sys, &mut Recorded::default()).expect("grow");
        let events = sys.events.borrow().clone();
        let resize = events
            .iter()
            .position(|e| e.starts_with("resize"))
            .expect("resize");
        assert!(events[..resize].iter().filter(|e| *e == "sync").count() >= 2);
    }

    #[test]
    fn a_sealed_partition_resizes_its_mapping_before_the_filesystem() {
        let v = sealed();
        let mut sys = v.first_boot();
        let changes = grow(&v.block.paths, &mut sys, &mut Recorded::default()).expect("grow");
        assert_eq!(
            changes,
            Changes {
                gpt: true,
                kernel: true,
                mapping: true,
                filesystem: true,
            }
        );
        assert_eq!(
            sys.actions(),
            [
                v.resize_event(),
                "run cryptsetup resize COS_PERSISTENT".to_string(),
                format!("run resize2fs {}", v.fs.display()),
            ]
        );
    }

    /// A disk that was not pre-laid smaller: the partition already ends at
    /// the disk's end and nothing is written or run.
    #[test]
    fn a_disk_already_filled_changes_nothing() {
        let v = Volume::plain("sda", "sda5", TEMPLATE_SECTORS);
        let mut sys = v.first_boot();
        let changes = grow(&v.block.paths, &mut sys, &mut Recorded::default()).expect("ok");
        assert_eq!(changes, Changes::default());
        assert!(!changes.any());
        assert!(sys.actions().is_empty(), "{:?}", sys.actions());
    }

    /// Finding 5: the same disk on a restart is a no-op.
    #[test]
    fn a_restart_changes_nothing() {
        let v = plain();
        let mut first = v.first_boot();
        grow(&v.block.paths, &mut first, &mut Recorded::default()).expect("grow");

        let mut again = FakeSystem::default()
            .with_device(v.disk.clone(), first.data(&v.disk))
            .with_device(v.fs.clone(), fs_device(persistent_bytes(LARGE_SECTORS)));
        let changes = grow(&v.block.paths, &mut again, &mut Recorded::default()).expect("ok");
        assert_eq!(changes, Changes::default());
        assert!(again.actions().is_empty(), "{:?}", again.actions());
    }

    /// A crash after the GPT and the kernel but before `resize2fs`: the
    /// next boot finishes the filesystem only.
    #[test]
    fn a_filesystem_left_small_is_grown_on_the_next_boot() {
        let v = plain();
        let mut first = v.first_boot();
        grow(&v.block.paths, &mut first, &mut Recorded::default()).expect("grow");

        let mut next = FakeSystem::default()
            .with_device(v.disk.clone(), first.data(&v.disk))
            .with_device(v.fs.clone(), fs_device(persistent_bytes(TEMPLATE_SECTORS)));
        let changes = grow(&v.block.paths, &mut next, &mut Recorded::default()).expect("ok");
        assert_eq!(
            changes,
            Changes {
                filesystem: true,
                ..Changes::default()
            }
        );
        assert_eq!(
            next.actions(),
            [format!("run resize2fs {}", v.fs.display())]
        );
    }

    #[test]
    fn a_filesystem_that_is_not_ext4_is_left_alone() {
        let v = plain();
        let mut sys = FakeSystem::default()
            .with_device(
                v.disk.clone(),
                crate::test_support::template_on_disk(LARGE_SECTORS),
            )
            .with_device(v.fs.clone(), vec![0u8; 2048])
            .on_event(v.kernel());
        let changes = grow(&v.block.paths, &mut sys, &mut Recorded::default()).expect("grow");
        assert_eq!(
            changes,
            Changes {
                gpt: true,
                kernel: true,
                ..Changes::default()
            }
        );
        assert_eq!(sys.actions(), [v.resize_event()]);
    }

    #[test]
    fn a_failing_resize2fs_is_an_error() {
        let v = plain();
        let mut sys = v.first_boot();
        sys.failing.push(RESIZE2FS);
        let err =
            grow(&v.block.paths, &mut sys, &mut Recorded::default()).expect_err("resize2fs failed");
        assert!(matches!(err, GrowError::Command(_)), "{err}");
    }

    #[test]
    fn a_failing_cryptsetup_stops_before_resize2fs() {
        let v = sealed();
        let mut sys = v.first_boot();
        sys.failing.push(CRYPTSETUP);
        assert!(grow(&v.block.paths, &mut sys, &mut Recorded::default()).is_err());
        assert!(!sys.actions().iter().any(|a| a.contains(RESIZE2FS)));
    }

    #[test]
    fn a_refused_gpt_writes_nothing() {
        let v = plain();
        let mut disk = crate::test_support::template_on_disk(LARGE_SECTORS);
        disk[2 * SS + 4 * 128 + 40] ^= 1; // corrupt the partition array
        let original = disk.clone();
        let mut sys = FakeSystem::default()
            .with_device(v.disk.clone(), disk)
            .with_device(v.fs.clone(), fs_device(persistent_bytes(TEMPLATE_SECTORS)));
        let err = grow(&v.block.paths, &mut sys, &mut Recorded::default()).expect_err("refused");
        assert!(matches!(err, GrowError::Gpt(_)), "{err}");
        assert_eq!(sys.data(&v.disk), original);
        assert!(sys.actions().is_empty());
    }

    #[test]
    fn the_protective_mbr_is_updated_with_the_gpt() {
        let v = plain();
        let mut sys = v.first_boot();
        grow(&v.block.paths, &mut sys, &mut Recorded::default()).expect("grow");
        let data = sys.data(&v.disk);
        assert_eq!(
            u32::from_le_bytes(data[458..462].try_into().expect("4")),
            u32::try_from(LARGE_SECTORS - 1).expect("fits")
        );
    }

    #[test]
    fn no_labelled_partition_is_a_topology_error() {
        let block = crate::test_support::FakeBlock::new();
        let mut sys = FakeSystem::default();
        let err = grow(&block.paths, &mut sys, &mut Recorded::default()).expect_err("no label");
        assert!(matches!(err, GrowError::Topology(_)), "{err}");
        assert!(sys.events.borrow().is_empty());
    }
}
