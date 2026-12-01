// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `grow.rs`: the whole command against an in-memory disk,
//! a fake sysfs and a recording program runner.

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::ec2::{BootMode, RECOVERY_MODE_FILE};
    use crate::gpt::Plan;
    use crate::test_support::{
        FakeBlock, FakeHost, FakeSystem, captured, ext4_superblock, gpt_disk, quiet, sector,
        set_sysfs_size,
    };
    use std::path::PathBuf;

    const SS: usize = 512;
    const SMALL: u64 = 16_384;
    const LARGE: u64 = 32_768;
    const ENTRIES_SECTORS: u64 = 32;
    const P5_FIRST: u64 = 10_240;
    /// A LUKS2 header, scaled down with the disk.
    const LUKS_HEADER: u64 = 16 * 1024;
    const LUKS_UUID: &str = "CRYPT-LUKS2-0123456789abcdef0123456789abcdef-COS_PERSISTENT";
    const FS_BLOCK: u64 = 1024;

    fn last_usable(disk_sectors: u64) -> u64 {
        disk_sectors - 1 - ENTRIES_SECTORS - 1
    }

    fn part_bytes(disk_sectors: u64) -> u64 {
        (last_usable(disk_sectors) - P5_FIRST + 1) * SS as u64
    }

    fn template_on_volume() -> Vec<u8> {
        let parts = [
            (2048, 4095),
            (4096, 6143),
            (6144, 8191),
            (8192, 10_239),
            (P5_FIRST, last_usable(SMALL)),
        ];
        let mut disk = gpt_disk(SS, SMALL, &parts);
        disk.resize(SS * LARGE as usize, 0);
        disk
    }

    /// A superblock-bearing device whose filesystem is `fs_bytes`.
    fn fs_device(fs_bytes: u64) -> Vec<u8> {
        let mut dev = vec![0u8; 2048];
        dev[1024..2048].copy_from_slice(&ext4_superblock(FS_BLOCK, fs_bytes / FS_BLOCK, false));
        dev
    }

    struct Guest {
        host: FakeHost,
        block: FakeBlock,
        disk: PathBuf,
        fs: PathBuf,
    }

    /// An unsealed guest whose template sits on a volume twice its size.
    fn plain_guest() -> Guest {
        let block = FakeBlock::new();
        block
            .disk("nvme0n1", LARGE * SS as u64, SS as u64)
            .partition("nvme0n1", "nvme0n1p5", 5, part_bytes(SMALL))
            .label("nvme0n1p5");
        let disk = block.paths.dev_dir.join("nvme0n1");
        let fs = block.paths.dev_dir.join("nvme0n1p5");
        Guest {
            host: FakeHost::active(),
            block,
            disk,
            fs,
        }
    }

    /// A sealed guest: the label names the mapping.
    fn sealed_guest() -> Guest {
        let block = FakeBlock::new();
        block
            .disk("nvme0n1", LARGE * SS as u64, SS as u64)
            .partition("nvme0n1", "nvme0n1p5", 5, part_bytes(SMALL))
            .mapping(
                "nvme0n1p5",
                "dm-0",
                "COS_PERSISTENT",
                LUKS_UUID,
                part_bytes(SMALL) - LUKS_HEADER,
            )
            .label("dm-0");
        let disk = block.paths.dev_dir.join("nvme0n1");
        let fs = block.paths.dev_dir.join("mapper/COS_PERSISTENT");
        Guest {
            host: FakeHost::active(),
            block,
            disk,
            fs,
        }
    }

    /// Plays the kernel: a partition resize changes its sysfs size, and a
    /// `cryptsetup resize` the mapping's.
    fn kernel(sys_block: PathBuf) -> impl FnMut(&str) {
        move |event: &str| {
            let words: Vec<&str> = event.split(' ').collect();
            match words.as_slice() {
                ["resize", "5", _, len] => {
                    set_sysfs_size(&sys_block, "nvme0n1p5", len.parse().expect("len"));
                }
                ["run", "cryptsetup", "resize", _] => {
                    set_sysfs_size(&sys_block, "dm-0", part_bytes(LARGE) - LUKS_HEADER);
                }
                _ => {}
            }
        }
    }

    fn resize_event() -> String {
        format!("resize 5 {} {}", P5_FIRST * SS as u64, part_bytes(LARGE))
    }

    fn plan_after(sys: &FakeSystem, disk: &std::path::Path) -> Plan {
        let data = sys.data(disk);
        let at = 2 * SS;
        crate::gpt::plan(
            sector(&data, SS, 1),
            &data[at..at + 16 * 1024],
            SS,
            LARGE,
            5,
        )
        .expect("plan")
    }

    #[test]
    fn off_ec2_nothing_is_touched() {
        let g = plain_guest();
        let host = FakeHost::new(false, Some(crate::ec2::ACTIVE_MODE_FILE));
        let mut sys = FakeSystem::default();
        let out = run_with(&host.host, &g.block.paths, &mut sys, &mut quiet()).expect("ok");
        assert_eq!(out, Outcome::Skipped(Gate::NotEc2));
        assert!(sys.events.borrow().is_empty());
    }

    #[test]
    fn a_recovery_boot_is_not_grown() {
        let g = plain_guest();
        let host = FakeHost::new(true, Some(RECOVERY_MODE_FILE));
        let mut sys = FakeSystem::default();
        let out = run_with(&host.host, &g.block.paths, &mut sys, &mut quiet()).expect("ok");
        assert_eq!(
            out,
            Outcome::Skipped(Gate::NotInstalledBoot(BootMode::Recovery))
        );
    }

    #[test]
    fn a_plain_partition_grows_then_the_kernel_then_the_filesystem() {
        let g = plain_guest();
        let mut sys = FakeSystem::default()
            .with_device(g.disk.clone(), template_on_volume())
            .with_device(g.fs.clone(), fs_device(part_bytes(SMALL)))
            .on_event(kernel(g.block.paths.sys_block.clone()));
        let (mut log, sink) = captured();
        let out = run_with(&g.host.host, &g.block.paths, &mut sys, &mut log).expect("grow");
        assert_eq!(
            out,
            Outcome::Grew(Changes {
                gpt: true,
                kernel: true,
                mapping: false,
                filesystem: true,
            })
        );
        assert_eq!(
            sys.actions(),
            [resize_event(), format!("run resize2fs {}", g.fs.display()),]
        );
        assert!(matches!(plan_after(&sys, &g.disk), Plan::Filled(_)));
        assert!(sink.text().contains("partition 5 extended"));
    }

    #[test]
    fn the_gpt_is_synced_before_the_kernel_is_told() {
        let g = plain_guest();
        let mut sys = FakeSystem::default()
            .with_device(g.disk.clone(), template_on_volume())
            .with_device(g.fs.clone(), fs_device(part_bytes(SMALL)))
            .on_event(kernel(g.block.paths.sys_block.clone()));
        run_with(&g.host.host, &g.block.paths, &mut sys, &mut quiet()).expect("grow");
        let events = sys.events.borrow().clone();
        let resize = events
            .iter()
            .position(|e| e.starts_with("resize"))
            .expect("resize");
        assert!(events[..resize].iter().filter(|e| *e == "sync").count() >= 2);
    }

    #[test]
    fn a_sealed_partition_resizes_its_mapping_before_the_filesystem() {
        let g = sealed_guest();
        let mut sys = FakeSystem::default()
            .with_device(g.disk.clone(), template_on_volume())
            .with_device(g.fs.clone(), fs_device(part_bytes(SMALL) - LUKS_HEADER))
            .on_event(kernel(g.block.paths.sys_block.clone()));
        let out = run_with(&g.host.host, &g.block.paths, &mut sys, &mut quiet()).expect("grow");
        assert_eq!(
            out,
            Outcome::Grew(Changes {
                gpt: true,
                kernel: true,
                mapping: true,
                filesystem: true,
            })
        );
        assert_eq!(
            sys.actions(),
            [
                resize_event(),
                "run cryptsetup resize COS_PERSISTENT".to_string(),
                format!("run resize2fs {}", g.fs.display()),
            ]
        );
    }

    /// Finding 5: the same disk on a restart is a no-op.
    #[test]
    fn a_restart_changes_nothing() {
        let g = plain_guest();
        let mut first = FakeSystem::default()
            .with_device(g.disk.clone(), template_on_volume())
            .with_device(g.fs.clone(), fs_device(part_bytes(SMALL)))
            .on_event(kernel(g.block.paths.sys_block.clone()));
        run_with(&g.host.host, &g.block.paths, &mut first, &mut quiet()).expect("grow");

        let mut again = FakeSystem::default()
            .with_device(g.disk.clone(), first.data(&g.disk))
            .with_device(g.fs.clone(), fs_device(part_bytes(LARGE)));
        let out = run_with(&g.host.host, &g.block.paths, &mut again, &mut quiet()).expect("ok");
        assert_eq!(out, Outcome::Filled);
        assert!(again.actions().is_empty(), "{:?}", again.actions());
    }

    /// A crash after the GPT and the kernel but before `resize2fs`: the
    /// next boot finishes the filesystem only.
    #[test]
    fn a_filesystem_left_small_is_grown_on_the_next_boot() {
        let g = plain_guest();
        let mut first = FakeSystem::default()
            .with_device(g.disk.clone(), template_on_volume())
            .with_device(g.fs.clone(), fs_device(part_bytes(SMALL)))
            .on_event(kernel(g.block.paths.sys_block.clone()));
        run_with(&g.host.host, &g.block.paths, &mut first, &mut quiet()).expect("grow");

        let mut next = FakeSystem::default()
            .with_device(g.disk.clone(), first.data(&g.disk))
            .with_device(g.fs.clone(), fs_device(part_bytes(SMALL)));
        let out = run_with(&g.host.host, &g.block.paths, &mut next, &mut quiet()).expect("ok");
        assert_eq!(
            out,
            Outcome::Grew(Changes {
                filesystem: true,
                ..Changes::default()
            })
        );
        assert_eq!(
            next.actions(),
            [format!("run resize2fs {}", g.fs.display())]
        );
    }

    #[test]
    fn a_filesystem_that_is_not_ext4_is_left_alone() {
        let g = plain_guest();
        let mut sys = FakeSystem::default()
            .with_device(g.disk.clone(), template_on_volume())
            .with_device(g.fs.clone(), vec![0u8; 2048])
            .on_event(kernel(g.block.paths.sys_block.clone()));
        let out = run_with(&g.host.host, &g.block.paths, &mut sys, &mut quiet()).expect("grow");
        assert_eq!(
            out,
            Outcome::Grew(Changes {
                gpt: true,
                kernel: true,
                ..Changes::default()
            })
        );
        assert_eq!(sys.actions(), [resize_event()]);
    }

    #[test]
    fn a_failing_resize2fs_is_an_error() {
        let g = plain_guest();
        let mut sys = FakeSystem::default()
            .with_device(g.disk.clone(), template_on_volume())
            .with_device(g.fs.clone(), fs_device(part_bytes(SMALL)))
            .on_event(kernel(g.block.paths.sys_block.clone()));
        sys.failing.push(RESIZE2FS);
        let err = run_with(&g.host.host, &g.block.paths, &mut sys, &mut quiet())
            .expect_err("resize2fs failed");
        assert!(matches!(err, GrowError::Command(_)), "{err}");
    }

    #[test]
    fn a_failing_cryptsetup_stops_before_resize2fs() {
        let g = sealed_guest();
        let mut sys = FakeSystem::default()
            .with_device(g.disk.clone(), template_on_volume())
            .with_device(g.fs.clone(), fs_device(part_bytes(SMALL) - LUKS_HEADER))
            .on_event(kernel(g.block.paths.sys_block.clone()));
        sys.failing.push(CRYPTSETUP);
        assert!(run_with(&g.host.host, &g.block.paths, &mut sys, &mut quiet()).is_err());
        assert!(!sys.actions().iter().any(|a| a.contains(RESIZE2FS)));
    }

    #[test]
    fn a_refused_gpt_writes_nothing() {
        let g = plain_guest();
        let mut disk = template_on_volume();
        disk[2 * SS + 4 * 128 + 40] ^= 1; // corrupt the partition array
        let original = disk.clone();
        let mut sys = FakeSystem::default()
            .with_device(g.disk.clone(), disk)
            .with_device(g.fs.clone(), fs_device(part_bytes(SMALL)));
        let err =
            run_with(&g.host.host, &g.block.paths, &mut sys, &mut quiet()).expect_err("refused");
        assert!(matches!(err, GrowError::Gpt(_)), "{err}");
        assert_eq!(sys.data(&g.disk), original);
        assert!(sys.actions().is_empty());
    }

    #[test]
    fn the_protective_mbr_is_updated_with_the_gpt() {
        let g = plain_guest();
        let mut sys = FakeSystem::default()
            .with_device(g.disk.clone(), template_on_volume())
            .with_device(g.fs.clone(), fs_device(part_bytes(SMALL)))
            .on_event(kernel(g.block.paths.sys_block.clone()));
        run_with(&g.host.host, &g.block.paths, &mut sys, &mut quiet()).expect("grow");
        let data = sys.data(&g.disk);
        assert_eq!(
            u32::from_le_bytes(data[458..462].try_into().expect("4")),
            u32::try_from(LARGE - 1).expect("fits")
        );
    }
}
