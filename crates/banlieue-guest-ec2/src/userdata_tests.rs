// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `userdata.rs`, against a scripted IMDS, a virtual clock
//! and a temporary `/oem`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::clock::VirtualClock;
    use crate::ec2::{ACTIVE_MODE_FILE, BootMode, RECOVERY_MODE_FILE};
    use crate::state::STATE_FILE_NAME;
    use crate::test_support::{BOOT_ID, FakeHost, INSTANCE_ID, captured, quiet};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    const USER_DATA: &[u8] = b"#cloud-config\nk0s:\n  args: [--token=placeholder-join-secret]\n";

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum TokenMode {
        Ok,
        Off,
        Unreachable,
    }

    struct FakeImds {
        /// The first `unreachable_for` token attempts find no route.
        unreachable_for: usize,
        mode: TokenMode,
        instance: Option<Vec<u8>>,
        user_data: Option<Vec<u8>>,
        calls: Vec<String>,
    }

    impl FakeImds {
        fn new() -> Self {
            Self {
                unreachable_for: 0,
                mode: TokenMode::Ok,
                instance: Some(format!("{INSTANCE_ID}\n").into_bytes()),
                user_data: Some(USER_DATA.to_vec()),
                calls: Vec::new(),
            }
        }
    }

    impl Imds for FakeImds {
        fn token(&mut self) -> Result<String, ImdsError> {
            self.calls.push("token".to_string());
            if self.unreachable_for > 0 {
                self.unreachable_for -= 1;
                return Err(ImdsError::Unreachable("no route".to_string()));
            }
            match self.mode {
                TokenMode::Ok => Ok("tok".to_string()),
                TokenMode::Off => Err(ImdsError::Off("403".to_string())),
                TokenMode::Unreachable => Err(ImdsError::Unreachable("timed out".to_string())),
            }
        }

        fn get(&mut self, token: &str, path: &'static str) -> Result<Option<Vec<u8>>, ImdsError> {
            assert_eq!(token, "tok", "every read carries the token");
            self.calls.push(path.to_string());
            Ok(match path {
                imds::INSTANCE_ID_PATH => self.instance.clone(),
                imds::USER_DATA_PATH => self.user_data.clone(),
                _ => None,
            })
        }
    }

    fn policy() -> WaitPolicy {
        WaitPolicy::system()
    }

    fn run(
        g: &FakeHost,
        imds: &mut FakeImds,
        clock: &mut VirtualClock,
    ) -> Result<Outcome, UserDataError> {
        run_with(&g.host, &g.oem_dir, imds, clock, &policy(), &mut quiet())
    }

    fn user_data_file(g: &FakeHost) -> std::path::PathBuf {
        g.oem_dir.join(USER_DATA_FILE_NAME)
    }

    fn recorded(g: &FakeHost) -> Option<State> {
        State::read(&g.oem_dir)
    }

    fn expected_state(boot: &str) -> State {
        State {
            instance_id: INSTANCE_ID.to_string(),
            boot_id: boot.to_string(),
        }
    }

    // ---- validation ----

    #[test]
    fn a_cloud_config_is_accepted() {
        validate_user_data(USER_DATA).expect("ok");
        validate_user_data(b"#cloud-config  \r\nhostname: a\n").expect("trailing whitespace");
    }

    #[test]
    fn anything_but_a_cloud_config_is_refused() {
        for bad in [
            &b""[..],
            b"#!/bin/sh\necho hi\n",
            b" #cloud-config\n",
            b"#cloud-config-archive\n",
            b"#cloud-config\n\0",
            b"#cloud-config\n\xff\xfe",
        ] {
            assert!(
                matches!(validate_user_data(bad), Err(UserDataError::Refused(_))),
                "{bad:?}"
            );
        }
        let mut big = b"#cloud-config\n".to_vec();
        big.resize(USER_DATA_MAX_BYTES + 1, b'#');
        assert!(matches!(
            validate_user_data(&big),
            Err(UserDataError::Refused("larger than 16 KiB"))
        ));
    }

    // ---- the gate ----

    #[test]
    fn off_ec2_imds_is_never_asked() {
        let g = FakeHost::new(false, Some(ACTIVE_MODE_FILE));
        let mut imds = FakeImds::new();
        let out = run(&g, &mut imds, &mut VirtualClock::default()).expect("ok");
        assert_eq!(out, Outcome::Skipped(Gate::NotEc2));
        assert!(imds.calls.is_empty());
    }

    #[test]
    fn a_recovery_boot_does_nothing() {
        let g = FakeHost::new(true, Some(RECOVERY_MODE_FILE));
        let mut imds = FakeImds::new();
        let out = run(&g, &mut imds, &mut VirtualClock::default()).expect("ok");
        assert_eq!(
            out,
            Outcome::Skipped(Gate::NotInstalledBoot(BootMode::Recovery))
        );
        assert!(imds.calls.is_empty());
    }

    // ---- the first boot ----

    #[test]
    fn user_data_is_written_0600_and_the_boot_recorded() {
        let g = FakeHost::active();
        let mut imds = FakeImds::new();
        let out = run(&g, &mut imds, &mut VirtualClock::default()).expect("ok");
        assert_eq!(out, Outcome::Written(USER_DATA.len()));
        assert_eq!(fs::read(user_data_file(&g)).expect("read"), USER_DATA);
        let mode = fs::metadata(user_data_file(&g))
            .expect("meta")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, USER_DATA_FILE_MODE);
        assert_eq!(recorded(&g), Some(expected_state(BOOT_ID)));
        assert_eq!(
            imds.calls,
            ["token", imds::INSTANCE_ID_PATH, imds::USER_DATA_PATH]
        );
    }

    #[test]
    fn the_same_user_data_again_is_unchanged() {
        let g = FakeHost::active();
        run(&g, &mut FakeImds::new(), &mut VirtualClock::default()).expect("first");
        g.reboot("5c4b2d1e-0000-4000-8000-000000000002");
        let out = run(&g, &mut FakeImds::new(), &mut VirtualClock::default()).expect("again");
        assert_eq!(out, Outcome::Unchanged);
        assert_eq!(
            recorded(&g),
            Some(expected_state("5c4b2d1e-0000-4000-8000-000000000002"))
        );
    }

    #[test]
    fn no_user_data_writes_nothing_but_records_the_boot() {
        let g = FakeHost::active();
        let mut imds = FakeImds::new();
        imds.user_data = None;
        let out = run(&g, &mut imds, &mut VirtualClock::default()).expect("ok");
        assert_eq!(out, Outcome::NoUserData);
        assert!(!user_data_file(&g).exists());
        assert_eq!(recorded(&g), Some(expected_state(BOOT_ID)));
    }

    #[test]
    fn refused_user_data_writes_nothing_and_records_no_boot() {
        let g = FakeHost::active();
        let mut imds = FakeImds::new();
        imds.user_data = Some(b"#!/bin/sh\nreboot\n".to_vec());
        let err = run(&g, &mut imds, &mut VirtualClock::default()).expect_err("refused");
        assert!(matches!(err, UserDataError::Refused(_)), "{err}");
        assert!(!user_data_file(&g).exists());
        assert_eq!(recorded(&g), None, "ready must not report");
    }

    #[test]
    fn a_bad_instance_id_writes_nothing() {
        let g = FakeHost::active();
        let mut imds = FakeImds::new();
        imds.instance = Some(b"i-0abc\nsomething".to_vec());
        let err = run(&g, &mut imds, &mut VirtualClock::default()).expect_err("refused");
        assert!(matches!(err, UserDataError::NoInstanceId), "{err}");
        assert!(!user_data_file(&g).exists());
        assert_eq!(recorded(&g), None);
    }

    #[test]
    fn user_data_is_never_logged() {
        let g = FakeHost::active();
        let (mut log, sink) = captured();
        run_with(
            &g.host,
            &g.oem_dir,
            &mut FakeImds::new(),
            &mut VirtualClock::default(),
            &policy(),
            &mut log,
        )
        .expect("ok");
        let mut refused = FakeImds::new();
        refused.user_data = Some(b"secret-not-cloud-config placeholder-join-secret".to_vec());
        let _ = run_with(
            &g.host,
            &g.oem_dir,
            &mut refused,
            &mut VirtualClock::default(),
            &policy(),
            &mut log,
        );
        assert!(
            !sink.text().contains("placeholder-join-secret"),
            "{}",
            sink.text()
        );
    }

    // ---- waiting for a route ----

    #[test]
    fn it_waits_for_a_route_with_back_off() {
        let g = FakeHost::active();
        let mut imds = FakeImds::new();
        imds.unreachable_for = 4;
        let mut clock = VirtualClock::default();
        let out = run(&g, &mut imds, &mut clock).expect("ok");
        assert_eq!(out, Outcome::Written(USER_DATA.len()));
        assert_eq!(
            clock.sleeps,
            [
                Duration::from_millis(250),
                Duration::from_millis(500),
                Duration::from_secs(1),
                Duration::from_secs(2),
            ]
        );
    }

    #[test]
    fn a_first_boot_that_never_reaches_imds_fails_within_the_deadline() {
        let g = FakeHost::active();
        let mut imds = FakeImds::new();
        imds.mode = TokenMode::Unreachable;
        let mut clock = VirtualClock::default();
        let err = run(&g, &mut imds, &mut clock).expect_err("unreachable");
        assert!(
            matches!(err, UserDataError::Imds(ImdsError::Unreachable(_))),
            "{err}"
        );
        assert!(clock.now <= Duration::from_secs(60), "{:?}", clock.now);
        assert!(clock.now >= Duration::from_secs(55), "{:?}", clock.now);
        assert!(clock.sleeps.iter().all(|s| *s <= Duration::from_secs(5)));
        assert_eq!(recorded(&g), None);
    }

    // ---- IMDS turned off (every boot after the first ready) ----

    #[test]
    fn imds_off_keeps_the_copy_and_records_this_boot() {
        let g = FakeHost::active();
        run(&g, &mut FakeImds::new(), &mut VirtualClock::default()).expect("first boot");
        g.reboot("5c4b2d1e-0000-4000-8000-000000000003");
        let mut off = FakeImds::new();
        off.mode = TokenMode::Off;
        let mut clock = VirtualClock::default();
        let out = run(&g, &mut off, &mut clock).expect("not an error");
        assert_eq!(out, Outcome::ImdsOff);
        assert!(clock.sleeps.is_empty(), "turned off is not waited for");
        assert_eq!(fs::read(user_data_file(&g)).expect("kept"), USER_DATA);
        assert_eq!(
            recorded(&g),
            Some(expected_state("5c4b2d1e-0000-4000-8000-000000000003"))
        );
    }

    #[test]
    fn imds_unreachable_after_the_first_boot_is_treated_as_off() {
        let g = FakeHost::active();
        run(&g, &mut FakeImds::new(), &mut VirtualClock::default()).expect("first boot");
        g.reboot("5c4b2d1e-0000-4000-8000-000000000004");
        let mut gone = FakeImds::new();
        gone.mode = TokenMode::Unreachable;
        let out = run(&g, &mut gone, &mut VirtualClock::default()).expect("not an error");
        assert_eq!(out, Outcome::ImdsOff);
        assert_eq!(
            recorded(&g).map(|s| s.boot_id).as_deref(),
            Some("5c4b2d1e-0000-4000-8000-000000000004")
        );
    }

    #[test]
    fn imds_off_with_no_record_uses_a_nitro_asset_tag() {
        let g = FakeHost::active();
        fs::write(&g.host.board_asset_tag, format!("{INSTANCE_ID}\n")).expect("tag");
        let mut off = FakeImds::new();
        off.mode = TokenMode::Off;
        let out = run(&g, &mut off, &mut VirtualClock::default()).expect("ok");
        assert_eq!(out, Outcome::ImdsOff);
        assert_eq!(recorded(&g), Some(expected_state(BOOT_ID)));
    }

    #[test]
    fn imds_off_with_no_instance_id_anywhere_fails() {
        let g = FakeHost::active();
        let mut off = FakeImds::new();
        off.mode = TokenMode::Off;
        let err = run(&g, &mut off, &mut VirtualClock::default()).expect_err("no id");
        assert!(matches!(err, UserDataError::NoInstanceId), "{err}");
        assert!(!g.oem_dir.join(STATE_FILE_NAME).exists());
    }

    #[test]
    fn no_boot_id_is_an_error() {
        let g = FakeHost::active();
        fs::remove_file(&g.host.boot_id).expect("rm");
        assert!(matches!(
            run(&g, &mut FakeImds::new(), &mut VirtualClock::default()),
            Err(UserDataError::NoBootId)
        ));
    }

    // ---- banlieue's enclave envelope (ADR-0197 Decision 1) ----

    const REQUEST: &str = "cpus=2\r\nmemoryMiB=512\r\nimageSha256=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\r\n";

    fn envelope(user: Option<&[u8]>) -> Vec<u8> {
        let b = "banlieue-0123abcd";
        let mut s = format!(
            "Content-Type: multipart/mixed; boundary=\"{b}\"\r\nMIME-Version: 1.0\r\n\r\n\
             --{b}\r\nContent-Type: application/vnd.banlieue.enclave-request.v1\r\n\r\n{REQUEST}"
        )
        .into_bytes();
        if let Some(u) = user {
            s.extend_from_slice(
                format!("\r\n--{b}\r\nContent-Type: text/cloud-config\r\n\r\n").as_bytes(),
            );
            s.extend_from_slice(u);
        }
        s.extend_from_slice(format!("\r\n--{b}--\r\n").as_bytes());
        s
    }

    fn request_file(g: &FakeHost) -> std::path::PathBuf {
        g.oem_dir.join(crate::request::REQUEST_FILE_NAME)
    }

    #[test]
    fn an_envelope_writes_the_request_and_the_users_part_alone() {
        let g = FakeHost::active();
        let mut imds = FakeImds::new();
        imds.user_data = Some(envelope(Some(USER_DATA)));
        let out = run(&g, &mut imds, &mut VirtualClock::default()).expect("ok");
        assert_eq!(out, Outcome::Written(USER_DATA.len()));
        assert_eq!(
            fs::read(user_data_file(&g)).expect("user"),
            USER_DATA,
            "byte for byte"
        );
        assert_eq!(
            fs::read(request_file(&g)).expect("request"),
            REQUEST.as_bytes(),
            "verbatim"
        );
        let mode = fs::metadata(request_file(&g))
            .expect("meta")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, crate::request::REQUEST_FILE_MODE);
        assert_eq!(recorded(&g), Some(expected_state(BOOT_ID)));
    }

    #[test]
    fn an_envelope_without_user_data_writes_only_the_request() {
        let g = FakeHost::active();
        let mut imds = FakeImds::new();
        imds.user_data = Some(envelope(None));
        let out = run(&g, &mut imds, &mut VirtualClock::default()).expect("ok");
        assert_eq!(out, Outcome::NoUserData);
        assert!(!user_data_file(&g).exists());
        assert!(request_file(&g).exists());
        assert_eq!(recorded(&g), Some(expected_state(BOOT_ID)));
    }

    #[test]
    fn a_refused_user_part_never_drops_the_request() {
        let g = FakeHost::active();
        let mut imds = FakeImds::new();
        imds.user_data = Some(envelope(Some(b"#!/bin/sh\nreboot\n")));
        let err = run(&g, &mut imds, &mut VirtualClock::default()).expect_err("refused");
        assert!(matches!(err, UserDataError::Refused(_)), "{err}");
        assert!(!user_data_file(&g).exists());
        assert_eq!(
            fs::read(request_file(&g)).expect("request"),
            REQUEST.as_bytes()
        );
        assert_eq!(recorded(&g), None, "ready must not report, as before");
    }

    #[test]
    fn a_damaged_envelope_writes_nothing() {
        let g = FakeHost::active();
        let mut imds = FakeImds::new();
        let doc = String::from_utf8(envelope(Some(USER_DATA))).expect("utf8");
        imds.user_data = Some(doc.replace("memoryMiB=512", "memoryMiB=511").into_bytes());
        let err = run(&g, &mut imds, &mut VirtualClock::default()).expect_err("refused");
        assert!(matches!(err, UserDataError::Envelope(_)), "{err}");
        assert!(!user_data_file(&g).exists());
        assert!(!request_file(&g).exists());
        assert_eq!(recorded(&g), None);
    }

    #[test]
    fn a_non_envelope_document_is_handled_as_before() {
        let g = FakeHost::active();
        let mut imds = FakeImds::new();
        let doc = String::from_utf8(envelope(Some(USER_DATA)))
            .expect("utf8")
            .replace(
                "application/vnd.banlieue.enclave-request.v1",
                "text/x-shellscript",
            );
        imds.user_data = Some(doc.into_bytes());
        let err = run(&g, &mut imds, &mut VirtualClock::default()).expect_err("refused");
        assert!(
            matches!(err, UserDataError::Refused(_)),
            "not a #cloud-config document: {err}"
        );
        assert!(!request_file(&g).exists());
    }

    #[test]
    fn later_boots_keep_the_request_on_oem_with_imds_off() {
        let g = FakeHost::active();
        let mut imds = FakeImds::new();
        imds.user_data = Some(envelope(Some(USER_DATA)));
        run(&g, &mut imds, &mut VirtualClock::default()).expect("first");
        g.reboot("5c4b2d1e-0000-4000-8000-000000000002");
        let mut off = FakeImds::new();
        off.mode = TokenMode::Off;
        let out = run(&g, &mut off, &mut VirtualClock::default()).expect("off");
        assert_eq!(out, Outcome::ImdsOff);
        assert_eq!(
            fs::read(request_file(&g)).expect("request"),
            REQUEST.as_bytes()
        );
        assert_eq!(
            crate::request::read_request(&g.oem_dir)
                .expect("parse")
                .map(|r| r.cpus),
            Some(2)
        );
    }
}
