// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `ready.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::ec2::{ACTIVE_MODE_FILE, BootMode, RECOVERY_MODE_FILE};
    use crate::test_support::{BOOT_ID, FakeHost, INSTANCE_ID, captured};

    fn record_boot(g: &FakeHost, boot: &str) {
        State {
            instance_id: INSTANCE_ID.to_string(),
            boot_id: boot.to_string(),
        }
        .write(&g.oem_dir)
        .expect("state");
    }

    #[test]
    fn the_line_is_level_three_with_the_instance_id() {
        let g = FakeHost::active();
        record_boot(&g, BOOT_ID);
        let (mut log, sink) = captured();
        let out = run_with(&g.host, &g.oem_dir, &mut log).expect("ready");
        assert_eq!(out, Outcome::Reported(INSTANCE_ID.to_string()));
        assert_eq!(
            sink.text(),
            format!("<3>banlieue-ec2-guest: GuestReady instance={INSTANCE_ID}\n")
        );
    }

    #[test]
    fn no_record_of_this_boot_means_no_report() {
        let g = FakeHost::active();
        let (mut log, sink) = captured();
        assert_eq!(
            run_with(&g.host, &g.oem_dir, &mut log),
            Err(ReadyError::UserDataNotApplied)
        );
        record_boot(&g, "5c4b2d1e-0000-4000-8000-0000000000ff");
        assert_eq!(
            run_with(&g.host, &g.oem_dir, &mut log),
            Err(ReadyError::UserDataNotApplied),
            "a record from an earlier boot does not count"
        );
        assert!(!sink.text().contains("GuestReady"));
    }

    #[test]
    fn recovery_and_off_ec2_never_report() {
        let recovery = FakeHost::new(true, Some(RECOVERY_MODE_FILE));
        record_boot(&recovery, BOOT_ID);
        let (mut log, sink) = captured();
        assert_eq!(
            run_with(&recovery.host, &recovery.oem_dir, &mut log),
            Ok(Outcome::Skipped(Gate::NotInstalledBoot(BootMode::Recovery)))
        );
        let off = FakeHost::new(false, Some(ACTIVE_MODE_FILE));
        record_boot(&off, BOOT_ID);
        assert_eq!(
            run_with(&off.host, &off.oem_dir, &mut log),
            Ok(Outcome::Skipped(Gate::NotEc2))
        );
        assert!(!sink.text().contains("GuestReady"));
    }

    #[test]
    fn the_message_is_the_marker_text() {
        assert_eq!(
            ready_message("i-0123abcd"),
            "GuestReady instance=i-0123abcd"
        );
    }
}
