// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `ready.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::clock::VirtualClock;
    use crate::ec2::{ACTIVE_MODE_FILE, BootMode, RECOVERY_MODE_FILE};
    use crate::markers::Markers;
    use crate::request::REQUEST_FILE_NAME;
    use crate::test_support::{BOOT_ID, FakeHost, INSTANCE_ID, captured};

    /// `ready` with no enclave markers and a virtual clock.
    fn run_ready(g: &FakeHost, log: &mut Logger) -> Result<Outcome, ReadyError> {
        let run = tempfile::tempdir().expect("run");
        let markers = Markers::at(run.path());
        let mut clock = VirtualClock::default();
        run_with(&g.host, &g.oem_dir, &mut wait(&markers, &mut clock), log)
    }

    fn wait<'a>(markers: &'a Markers, clock: &'a mut VirtualClock) -> EnclaveWait<'a> {
        EnclaveWait {
            markers,
            eif: markers.dir().join("enclave.eif"),
            clock,
            poll: Duration::from_secs(ENCLAVE_POLL_SECS),
        }
    }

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
        let out = run_ready(&g, &mut log).expect("ready");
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
        assert_eq!(run_ready(&g, &mut log), Err(ReadyError::UserDataNotApplied));
        record_boot(&g, "5c4b2d1e-0000-4000-8000-0000000000ff");
        assert_eq!(
            run_ready(&g, &mut log),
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
            run_ready(&recovery, &mut log),
            Ok(Outcome::Skipped(Gate::NotInstalledBoot(BootMode::Recovery)))
        );
        let off = FakeHost::new(false, Some(ACTIVE_MODE_FILE));
        record_boot(&off, BOOT_ID);
        assert_eq!(
            run_ready(&off, &mut log),
            Ok(Outcome::Skipped(Gate::NotEc2))
        );
        assert!(!sink.text().contains("GuestReady"));
    }

    fn enclave_host(body: &str) -> FakeHost {
        let g = FakeHost::active();
        record_boot(&g, BOOT_ID);
        std::fs::write(g.oem_dir.join(REQUEST_FILE_NAME), body).expect("request");
        g
    }

    const WITH_EIF: &str = "cpus=2\nmemoryMiB=512\nimageSha256=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n";

    #[test]
    fn an_enclave_machine_reports_once_its_heartbeat_was_echoed_this_boot() {
        let g = enclave_host(WITH_EIF);
        let run = tempfile::tempdir().expect("run");
        let markers = Markers::at(run.path());
        markers.write_running(BOOT_ID).expect("running");
        let mut clock = VirtualClock::default();
        let (mut log, sink) = captured();
        let out = run_with(
            &g.host,
            &g.oem_dir,
            &mut wait(&markers, &mut clock),
            &mut log,
        );
        assert_eq!(out, Ok(Outcome::Reported(INSTANCE_ID.to_string())));
        assert!(clock.sleeps.is_empty(), "no wait when it already runs");
        assert!(sink.text().contains("GuestReady"));
    }

    #[test]
    fn an_enclave_machine_waits_bounded_and_says_so() {
        let g = enclave_host(WITH_EIF);
        let run = tempfile::tempdir().expect("run");
        let markers = Markers::at(run.path());
        markers.write_carved(BOOT_ID).expect("carved, not running");
        markers
            .write_running("5c4b2d1e-0000-4000-8000-0000000000ff")
            .expect("an old boot");
        let mut clock = VirtualClock::default();
        let (mut log, sink) = captured();
        let out = run_with(
            &g.host,
            &g.oem_dir,
            &mut wait(&markers, &mut clock),
            &mut log,
        );
        let req = crate::request::EnclaveRequest::parse(WITH_EIF.as_bytes()).expect("req");
        let bound = enclave_wait_bound(&req, 0);
        assert_eq!(out, Err(ReadyError::EnclaveNotRunning(bound)));
        assert!(clock.now <= bound && clock.now + Duration::from_secs(ENCLAVE_POLL_SECS) > bound);
        assert_eq!(bound, Duration::from_secs(180 + ENCLAVE_WAIT_MARGIN_SECS));
        let text = sink.text();
        assert_eq!(
            text.matches("waiting up to").count(),
            1,
            "said once: {text}"
        );
        assert!(
            text.starts_with("<3>banlieue-ec2-guest: ready: waiting up to"),
            "{text}"
        );
        assert!(!text.contains("GuestReady"));
    }

    #[test]
    fn an_enclave_that_already_stopped_this_boot_never_reports() {
        let g = enclave_host(WITH_EIF);
        let run = tempfile::tempdir().expect("run");
        let markers = Markers::at(run.path());
        markers.write_stopped(BOOT_ID, "OomKill").expect("stopped");
        let mut clock = VirtualClock::default();
        let (mut log, sink) = captured();
        let out = run_with(
            &g.host,
            &g.oem_dir,
            &mut wait(&markers, &mut clock),
            &mut log,
        );
        assert_eq!(out, Err(ReadyError::EnclaveStopped("OomKill".to_string())));
        assert!(
            clock.sleeps.is_empty(),
            "no wait for an enclave that is gone"
        );
        assert!(!sink.text().contains("GuestReady"));
    }

    #[test]
    fn a_refused_enclave_never_reports() {
        let g = enclave_host(WITH_EIF);
        let run = tempfile::tempdir().expect("run");
        let markers = Markers::at(run.path());
        markers.write_running(BOOT_ID).expect("running");
        markers.write_refused("EifMismatch").expect("refused");
        let mut clock = VirtualClock::default();
        let (mut log, sink) = captured();
        let out = run_with(
            &g.host,
            &g.oem_dir,
            &mut wait(&markers, &mut clock),
            &mut log,
        );
        assert_eq!(
            out,
            Err(ReadyError::EnclaveRefused("EifMismatch".to_string()))
        );
        assert!(clock.sleeps.is_empty());
        assert!(!sink.text().contains("GuestReady"));
        assert!(
            out.expect_err("refused")
                .to_string()
                .contains("reason=EifMismatch")
        );
    }

    #[test]
    fn without_an_eif_the_carve_is_enough() {
        let g = enclave_host("cpus=2\nmemoryMiB=512\n");
        let run = tempfile::tempdir().expect("run");
        let markers = Markers::at(run.path());
        let mut clock = VirtualClock::default();
        let (mut log, _) = captured();
        let req = crate::request::EnclaveRequest::parse(b"cpus=2\nmemoryMiB=512\n").expect("req");
        assert_eq!(
            run_with(
                &g.host,
                &g.oem_dir,
                &mut wait(&markers, &mut clock),
                &mut log
            ),
            Err(ReadyError::EnclaveNotCarved(enclave_wait_bound(&req, 0)))
        );
        markers.write_carved(BOOT_ID).expect("carved");
        let mut clock = VirtualClock::default();
        assert_eq!(
            run_with(
                &g.host,
                &g.oem_dir,
                &mut wait(&markers, &mut clock),
                &mut log
            ),
            Ok(Outcome::Reported(INSTANCE_ID.to_string()))
        );
    }

    #[test]
    fn a_malformed_request_never_reports() {
        let g = enclave_host("cpus=2\n");
        let (mut log, sink) = captured();
        assert_eq!(
            run_ready(&g, &mut log),
            Err(ReadyError::EnclaveRequest(
                crate::request::RequestError::MissingMemory
            ))
        );
        assert!(!sink.text().contains("GuestReady"));
    }

    #[test]
    fn the_bound_grows_with_the_eif_and_memory() {
        let req = crate::request::EnclaveRequest::parse(WITH_EIF.as_bytes()).expect("req");
        let small = enclave_wait_bound(&req, 0);
        let big = enclave_wait_bound(&req, 7 * (1 << 30));
        assert!(big > small);
    }

    #[test]
    fn the_message_is_the_marker_text() {
        assert_eq!(
            ready_message("i-0123abcd"),
            "GuestReady instance=i-0123abcd"
        );
    }
}
