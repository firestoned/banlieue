// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `stopped.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::ec2::ACTIVE_MODE_FILE;
    use crate::state::State;
    use crate::test_support::{BOOT_ID, FakeHost, INSTANCE_ID, captured, quiet};

    struct Fixed(Option<bool>);

    impl SystemState for Fixed {
        fn stopping(&self) -> Option<bool> {
            self.0
        }
    }

    struct Rig {
        g: FakeHost,
        run: tempfile::TempDir,
    }

    impl Rig {
        fn new() -> Self {
            let g = FakeHost::active();
            State {
                instance_id: INSTANCE_ID.to_string(),
                boot_id: BOOT_ID.to_string(),
            }
            .write(&g.oem_dir)
            .expect("state");
            Self {
                g,
                run: tempfile::tempdir().expect("run"),
            }
        }

        fn markers(&self) -> Markers {
            Markers::at(self.run.path())
        }

        fn post(
            &self,
            result: Option<&str>,
            system: &dyn SystemState,
            log: &mut Logger,
        ) -> Result<Outcome, StoppedError> {
            let service = ServiceExit {
                result: result.map(str::to_string),
                code: Some("killed".to_string()),
                status: Some("KILL".to_string()),
            };
            run_with(
                &self.g.host,
                &self.g.oem_dir,
                &self.markers(),
                &service,
                system,
                log,
            )
        }
    }

    #[test]
    fn an_abnormal_death_while_running_is_reported_once_and_recorded() {
        let rig = Rig::new();
        rig.markers().write_running(BOOT_ID).expect("running");
        let (mut log, sink) = captured();
        let out = rig
            .post(Some("oom-kill"), &Fixed(Some(false)), &mut log)
            .expect("post");
        assert_eq!(out, Outcome::Reported("OomKill"));
        assert!(
            !rig.markers().running_on(BOOT_ID),
            "the running marker is removed"
        );
        assert_eq!(
            rig.markers().stopped_on(BOOT_ID).as_deref(),
            Some("OomKill")
        );
        let line = format!(
            "<3>banlieue-ec2-guest: EnclaveStopped instance={INSTANCE_ID} boot={BOOT_ID} reason=OomKill\n"
        );
        assert_eq!(sink.text().matches(&line).count(), 1, "{}", sink.text());
    }

    #[test]
    fn a_stop_of_the_unit_while_the_system_runs_is_reported() {
        let rig = Rig::new();
        rig.markers().write_running(BOOT_ID).expect("running");
        let out = rig
            .post(Some("success"), &Fixed(Some(false)), &mut quiet())
            .expect("post");
        assert_eq!(out, Outcome::Reported(REASON_SERVICE_STOPPED));
    }

    #[test]
    fn a_system_shutdown_or_reboot_writes_no_stopped_line() {
        let rig = Rig::new();
        rig.markers().write_running(BOOT_ID).expect("running");
        let (mut log, sink) = captured();
        let out = rig
            .post(Some("success"), &Fixed(Some(true)), &mut log)
            .expect("post");
        assert_eq!(out, Outcome::Shutdown);
        assert!(!sink.text().contains("EnclaveStopped"), "{}", sink.text());
        assert_eq!(rig.markers().stopped_on(BOOT_ID), None);
    }

    #[test]
    fn an_unknown_system_state_reports_rather_than_hides_a_dead_enclave() {
        let rig = Rig::new();
        rig.markers().write_running(BOOT_ID).expect("running");
        let out = rig
            .post(Some("signal"), &Fixed(None), &mut quiet())
            .expect("post");
        assert_eq!(out, Outcome::Reported("Signal"));
    }

    #[test]
    fn nothing_is_written_when_no_enclave_was_running() {
        let rig = Rig::new();
        let (mut log, sink) = captured();
        assert_eq!(
            rig.post(Some("exit-code"), &Fixed(Some(false)), &mut log),
            Ok(Outcome::NotRunning)
        );
        rig.markers()
            .write_running("5c4b2d1e-0000-4000-8000-0000000000ff")
            .expect("an earlier boot");
        assert_eq!(
            rig.post(Some("signal"), &Fixed(Some(false)), &mut log),
            Ok(Outcome::NotRunning)
        );
        assert!(!sink.text().contains("EnclaveStopped"));
        assert_eq!(rig.markers().stopped_on(BOOT_ID), None);
    }

    #[test]
    fn off_ec2_nothing_happens() {
        let mut rig = Rig::new();
        rig.g = FakeHost::new(false, Some(ACTIVE_MODE_FILE));
        rig.markers().write_running(BOOT_ID).expect("running");
        assert_eq!(
            rig.post(Some("signal"), &Fixed(Some(false)), &mut quiet()),
            Ok(Outcome::Skipped(crate::ec2::Gate::NotEc2))
        );
    }

    #[test]
    fn service_results_map_to_one_word_reasons() {
        assert_eq!(service_reason(Some("success")), REASON_SERVICE_STOPPED);
        assert_eq!(service_reason(Some("exit-code")), "ServiceExited");
        assert_eq!(service_reason(Some("signal")), "Signal");
        assert_eq!(service_reason(Some("core-dump")), "CoreDump");
        assert_eq!(service_reason(Some("oom-kill")), "OomKill");
        assert_eq!(service_reason(Some("timeout")), "Timeout");
        assert_eq!(service_reason(Some("watchdog")), "Watchdog");
        assert_eq!(service_reason(Some("resources")), REASON_SERVICE_FAILED);
        assert_eq!(service_reason(Some("evil reason=x")), REASON_SERVICE_FAILED);
        assert_eq!(service_reason(None), REASON_SERVICE_FAILED);
    }

    #[test]
    fn the_system_is_stopping_only_when_systemd_says_so() {
        assert_eq!(parse_system_state("stopping\n"), Some(true));
        assert_eq!(parse_system_state("running\n"), Some(false));
        assert_eq!(parse_system_state("degraded\n"), Some(false));
        assert_eq!(parse_system_state(""), None);
    }
}
