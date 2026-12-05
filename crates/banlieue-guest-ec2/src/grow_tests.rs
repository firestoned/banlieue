// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `grow.rs`: the EC2 gate in front of the shared grow,
//! whose own steps are tested in `banlieue-guest-disk`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::ec2::{ACTIVE_MODE_FILE, BootMode, RECOVERY_MODE_FILE};
    use crate::test_support::{FakeHost, captured, quiet};
    use banlieue_guest_disk::test_support::{FakeSystem, LARGE_SECTORS, TEMPLATE_SECTORS, Volume};

    fn nitro_volume() -> Volume {
        Volume::plain("nvme0n1", "nvme0n1p5", LARGE_SECTORS)
    }

    #[test]
    fn off_ec2_nothing_is_touched() {
        let v = nitro_volume();
        let host = FakeHost::new(false, Some(ACTIVE_MODE_FILE));
        let mut sys = FakeSystem::default();
        let out = run_with(&host.host, &v.block.paths, &mut sys, &mut quiet()).expect("ok");
        assert_eq!(out, Outcome::Skipped(Gate::NotEc2));
        assert!(sys.events.borrow().is_empty());
    }

    #[test]
    fn a_recovery_boot_is_not_grown() {
        let v = nitro_volume();
        let host = FakeHost::new(true, Some(RECOVERY_MODE_FILE));
        let mut sys = FakeSystem::default();
        let out = run_with(&host.host, &v.block.paths, &mut sys, &mut quiet()).expect("ok");
        assert_eq!(
            out,
            Outcome::Skipped(Gate::NotInstalledBoot(BootMode::Recovery))
        );
        assert!(sys.events.borrow().is_empty());
    }

    #[test]
    fn an_installed_boot_on_ec2_grows_and_logs_under_the_helpers_name() {
        let v = nitro_volume();
        let host = FakeHost::active();
        let mut sys = v.first_boot();
        let (mut log, sink) = captured();
        let out = run_with(&host.host, &v.block.paths, &mut sys, &mut log).expect("grow");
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
        assert!(
            sink.text()
                .contains("<6>banlieue-ec2-guest: grow: partition 5 extended"),
            "{}",
            sink.text()
        );
    }

    #[test]
    fn a_volume_already_filled_is_reported_filled() {
        let v = Volume::plain("nvme0n1", "nvme0n1p5", TEMPLATE_SECTORS);
        let host = FakeHost::active();
        let mut sys = v.first_boot();
        let (mut log, sink) = captured();
        let out = run_with(&host.host, &v.block.paths, &mut sys, &mut log).expect("ok");
        assert_eq!(out, Outcome::Filled);
        assert!(sys.actions().is_empty());
        assert!(sink.text().contains("already fills the volume"));
    }

    #[test]
    fn a_failing_resize2fs_is_an_error() {
        let v = nitro_volume();
        let host = FakeHost::active();
        let mut sys = v.first_boot();
        sys.failing.push(RESIZE2FS);
        let err = run_with(&host.host, &v.block.paths, &mut sys, &mut quiet())
            .expect_err("resize2fs failed");
        assert!(matches!(err, GrowError::Command(_)), "{err}");
    }
}
