// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `markers.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::test_support::BOOT_ID;
    use std::os::unix::fs::PermissionsExt;

    const OTHER_BOOT: &str = "5c4b2d1e-0000-4000-8000-0000000000ff";

    fn markers() -> (tempfile::TempDir, Markers) {
        let root = tempfile::tempdir().expect("dir");
        let m = Markers::at(&root.path().join("run").join("banlieue-ec2-guest"));
        (root, m)
    }

    #[test]
    fn nothing_is_recorded_until_written() {
        let (_root, m) = markers();
        assert!(!m.carved_on(BOOT_ID));
        assert!(!m.running_on(BOOT_ID));
        assert_eq!(m.refused(), None);
        m.clear_running().expect("clearing nothing is fine");
    }

    #[test]
    fn running_is_per_boot_and_cleared_on_stop() {
        let (_root, m) = markers();
        m.write_running(BOOT_ID).expect("write");
        assert!(m.running_on(BOOT_ID));
        assert!(
            !m.running_on(OTHER_BOOT),
            "an earlier boot's marker does not count"
        );
        let content = std::fs::read_to_string(m.dir().join(RUNNING_FILE_NAME)).expect("read");
        assert_eq!(content, format!("{BOOT_ID}\n"), "the contract: the boot id");
        let mode = std::fs::metadata(m.dir())
            .expect("dir")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, RUN_DIR_MODE);
        m.clear_running().expect("clear");
        assert!(!m.running_on(BOOT_ID));
    }

    #[test]
    fn carved_and_refused_are_recorded() {
        let (_root, m) = markers();
        m.write_carved(BOOT_ID).expect("carved");
        assert!(m.carved_on(BOOT_ID));
        m.write_refused("EifMismatch").expect("refused");
        assert_eq!(m.refused().as_deref(), Some("EifMismatch"));
        let content = std::fs::read_to_string(m.dir().join(REFUSED_FILE_NAME)).expect("read");
        assert_eq!(content, "EifMismatch\n", "the contract: the reason word");
    }

    #[test]
    fn the_paths_are_the_contracts() {
        assert_eq!(RUN_DIR, "/run/banlieue-ec2-guest");
        assert_eq!(RUNNING_FILE_NAME, "enclave-running");
        assert_eq!(REFUSED_FILE_NAME, "enclave-refused");
        assert_eq!(Markers::system().dir(), std::path::Path::new(RUN_DIR));
    }

    #[test]
    fn stopped_is_per_boot_and_carries_its_reason() {
        let (_root, m) = markers();
        assert_eq!(m.stopped_on(BOOT_ID), None);
        m.write_stopped(BOOT_ID, "OomKill").expect("write");
        assert_eq!(m.stopped_on(BOOT_ID).as_deref(), Some("OomKill"));
        assert_eq!(
            m.stopped_on(OTHER_BOOT),
            None,
            "an earlier boot's stop does not count"
        );
        let content = std::fs::read_to_string(m.dir().join(STOPPED_FILE_NAME)).expect("read");
        assert_eq!(content, format!("{BOOT_ID} OomKill\n"));
    }
}
