// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `grow.rs`: the Azure gate in front of the shared grow,
//! on the disk names Azure gives an OS disk. The grow's own steps are
//! tested in `banlieue-guest-disk`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::azure::{ACTIVE_MODE_FILE, AZURE_CHASSIS_ASSET_TAG, RECOVERY_MODE_FILE};
    use crate::kmsg::Logger;
    use banlieue_guest_disk::test_support::{FakeSystem, LARGE_SECTORS, TEMPLATE_SECTORS, Volume};
    use std::cell::RefCell;
    use std::fs;
    use std::io::{self, Write};
    use std::rc::Rc;

    /// A guest's DMI asset tag and Kairos mode directory.
    struct Guest {
        _root: tempfile::TempDir,
        host: Host,
    }

    fn guest(on_azure: bool, marker: Option<&str>) -> Guest {
        let root = tempfile::tempdir().expect("tempdir");
        let asset_tag = root.path().join("chassis_asset_tag");
        let mode_dir = root.path().join("run-cos");
        fs::create_dir_all(&mode_dir).expect("mode dir");
        let tag = if on_azure {
            AZURE_CHASSIS_ASSET_TAG
        } else {
            "No Asset Tag"
        };
        fs::write(&asset_tag, format!("{tag}\n")).expect("asset tag");
        if let Some(m) = marker {
            fs::write(mode_dir.join(m), "").expect("marker");
        }
        Guest {
            _root: root,
            host: Host {
                asset_tag,
                mode_dir,
            },
        }
    }

    #[derive(Clone, Default)]
    struct Sink(Rc<RefCell<Vec<u8>>>);

    impl Write for Sink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn captured() -> (Logger, Sink) {
        let sink = Sink::default();
        (Logger::to(Box::new(sink.clone())), sink)
    }

    fn text(sink: &Sink) -> String {
        String::from_utf8(sink.0.borrow().clone()).expect("utf8")
    }

    fn quiet() -> Logger {
        Logger::to(Box::new(io::sink()))
    }

    #[test]
    fn off_azure_nothing_is_touched() {
        let v = Volume::plain("sda", "sda5", LARGE_SECTORS);
        let g = guest(false, Some(ACTIVE_MODE_FILE));
        let mut sys = FakeSystem::default();
        let out = run_with(&g.host, &v.block.paths, &mut sys, &mut quiet()).expect("ok");
        assert_eq!(out, Outcome::NotAzure);
        assert!(sys.events.borrow().is_empty());
    }

    #[test]
    fn a_recovery_boot_is_not_grown() {
        let v = Volume::plain("sda", "sda5", LARGE_SECTORS);
        let g = guest(true, Some(RECOVERY_MODE_FILE));
        let mut sys = FakeSystem::default();
        let out = run_with(&g.host, &v.block.paths, &mut sys, &mut quiet()).expect("ok");
        assert_eq!(out, Outcome::NotInstalledBoot(BootMode::Recovery));
        assert!(sys.events.borrow().is_empty());
    }

    #[test]
    fn a_live_boot_without_a_marker_is_not_grown() {
        let v = Volume::plain("sda", "sda5", LARGE_SECTORS);
        let g = guest(true, None);
        let mut sys = FakeSystem::default();
        let out = run_with(&g.host, &v.block.paths, &mut sys, &mut quiet()).expect("ok");
        assert_eq!(out, Outcome::NotInstalledBoot(BootMode::Unknown));
    }

    /// A SCSI OS disk (`sda`, most sizes): found by its label, grown, and
    /// logged under this helper's name.
    #[test]
    fn a_scsi_os_disk_is_grown() {
        let v = Volume::plain("sda", "sda5", LARGE_SECTORS);
        let g = guest(true, Some(ACTIVE_MODE_FILE));
        let mut sys = v.first_boot();
        let (mut log, sink) = captured();
        let out = run_with(&g.host, &v.block.paths, &mut sys, &mut log).expect("grow");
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
            [
                v.resize_event(),
                format!("run resize2fs {}", v.fs.display()),
            ]
        );
        let log = text(&sink);
        assert!(
            log.contains("<6>banlieue-azure-guest: grow: partition 5 extended"),
            "{log}"
        );
    }

    /// An NVMe OS disk (newer sizes): the same grow, whatever the name.
    #[test]
    fn an_nvme_os_disk_is_grown() {
        let v = Volume::plain("nvme0n1", "nvme0n1p5", LARGE_SECTORS);
        let g = guest(true, Some(ACTIVE_MODE_FILE));
        let mut sys = v.first_boot();
        let out = run_with(&g.host, &v.block.paths, &mut sys, &mut quiet()).expect("grow");
        assert!(matches!(out, Outcome::Grew(_)), "{out:?}");
        let disk = v.block.paths.dev_dir.join("nvme0n1");
        assert_eq!(v.disk, disk);
    }

    /// The resource disk (`sdb`) and the provisioning CD-ROM are never
    /// touched: only the disk under `COS_PERSISTENT` is opened.
    #[test]
    fn only_the_disk_holding_the_label_is_opened() {
        let v = Volume::plain("sda", "sda5", LARGE_SECTORS);
        v.block.disk("sdb", LARGE_SECTORS * 512, 512);
        let g = guest(true, Some(ACTIVE_MODE_FILE));
        // Only sda is backed: opening anything else would fail the grow.
        let mut sys = v.first_boot();
        run_with(&g.host, &v.block.paths, &mut sys, &mut quiet()).expect("grow");
        assert!(sys.actions().iter().all(|a| !a.contains("sdb")));
    }

    #[test]
    fn a_sealed_os_disk_resizes_its_mapping() {
        let v = Volume::sealed("sda", "sda5", LARGE_SECTORS);
        let g = guest(true, Some(ACTIVE_MODE_FILE));
        let mut sys = v.first_boot();
        let out = run_with(&g.host, &v.block.paths, &mut sys, &mut quiet()).expect("grow");
        assert_eq!(
            out,
            Outcome::Grew(Changes {
                gpt: true,
                kernel: true,
                mapping: true,
                filesystem: true,
            })
        );
    }

    /// A disk that was not pre-laid, or a restart: nothing changes and the
    /// command succeeds.
    #[test]
    fn a_disk_already_filled_changes_nothing_and_succeeds() {
        let v = Volume::plain("sda", "sda5", TEMPLATE_SECTORS);
        let g = guest(true, Some(ACTIVE_MODE_FILE));
        let mut sys = v.first_boot();
        let (mut log, sink) = captured();
        let out = run_with(&g.host, &v.block.paths, &mut sys, &mut log).expect("ok");
        assert_eq!(out, Outcome::Filled);
        assert!(sys.actions().is_empty(), "{:?}", sys.actions());
        assert!(text(&sink).contains("already fills the disk"));
    }

    #[test]
    fn no_persistent_label_is_an_error() {
        let block = banlieue_guest_disk::test_support::FakeBlock::new();
        let g = guest(true, Some(ACTIVE_MODE_FILE));
        let mut sys = FakeSystem::default();
        let err = run_with(&g.host, &block.paths, &mut sys, &mut quiet()).expect_err("no label");
        assert!(matches!(err, GrowError::Topology(_)), "{err}");
    }

    #[test]
    fn the_system_host_reads_the_real_paths() {
        let h = Host::system();
        assert_eq!(
            h.asset_tag,
            std::path::Path::new(crate::azure::CHASSIS_ASSET_TAG_PATH)
        );
        assert_eq!(
            h.mode_dir,
            std::path::Path::new(crate::azure::KAIROS_MODE_DIR)
        );
    }
}
