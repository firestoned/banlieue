// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for reading the guest's enclave lines (ADR-0197 Decision 3).

#[cfg(test)]
mod tests {
    use super::super::*;

    const ID: &str = "i-0123456789abcdef0";
    const OTHER: &str = "i-0aaaaaaaaaaaaaaaa";

    fn running(id: &str, boot: &str) -> String {
        format!("[   20.1] banlieue-ec2-guest: EnclaveRunning instance={id} boot={boot}\r\n")
    }

    fn stopped(id: &str, boot: &str, reason: &str) -> String {
        format!(
            "[   90.2] banlieue-ec2-guest: EnclaveStopped instance={id} boot={boot} reason={reason}\r\n"
        )
    }

    fn run(boot: &str) -> EnclaveReport {
        EnclaveReport::Running {
            boot: Some(boot.into()),
        }
    }

    fn stop(boot: &str, reason: &str) -> EnclaveReport {
        EnclaveReport::Stopped {
            boot: Some(boot.into()),
            reason: reason.into(),
        }
    }

    #[test]
    fn no_enclave_line_is_no_report() {
        assert_eq!(latest_enclave_report("", ID), None);
        assert_eq!(
            latest_enclave_report(
                "[ 1.0] booting\r\nbanlieue-ec2-guest: GuestReady instance=i-0123456789abcdef0\r\n",
                ID
            ),
            None
        );
    }

    #[test]
    fn a_running_line_for_this_instance_is_running() {
        assert_eq!(
            latest_enclave_report(&running(ID, "b1"), ID),
            Some(run("b1"))
        );
    }

    #[test]
    fn the_latest_line_wins() {
        let text = format!("{}{}", running(ID, "b1"), stopped(ID, "b1", "exited"));
        assert_eq!(latest_enclave_report(&text, ID), Some(stop("b1", "exited")));

        // A later boot's running line turns it back.
        let text = format!("{text}{}", running(ID, "b2"));
        assert_eq!(latest_enclave_report(&text, ID), Some(run("b2")));
    }

    #[test]
    fn a_line_naming_another_instance_is_ignored() {
        let text = format!("{}{}", running(ID, "b1"), stopped(OTHER, "b9", "exited"));
        assert_eq!(latest_enclave_report(&text, ID), Some(run("b1")));
        assert_eq!(latest_enclave_report(&stopped(OTHER, "b9", "x"), ID), None);
        // A prefix of the ID, or a longer one, is another instance.
        assert_eq!(
            latest_enclave_report(&running("i-0123456789abcdef", "b"), ID),
            None
        );
        assert_eq!(
            latest_enclave_report(&running("i-0123456789abcdef00", "b"), ID),
            None
        );
    }

    #[test]
    fn a_cut_off_last_line_waits_for_the_next_read() {
        let text = format!("{}{}", running(ID, "b1"), stopped(ID, "b1", "exited"));
        let cut = text.trim_end_matches("\r\n");
        assert_eq!(latest_enclave_report(cut, ID), Some(run("b1")));
    }

    #[test]
    fn a_stopped_line_without_a_usable_reason_says_unspecified() {
        let line = format!("banlieue-ec2-guest: EnclaveStopped instance={ID} boot=b1\n");
        assert_eq!(
            latest_enclave_report(&line, ID),
            Some(stop("b1", UNSPECIFIED_REASON))
        );
        let long = "r".repeat(MAX_REPORTED_WORD_LEN + 1);
        assert_eq!(
            latest_enclave_report(&stopped(ID, "b1", &long), ID),
            Some(stop("b1", UNSPECIFIED_REASON))
        );
        assert_eq!(
            latest_enclave_report(&stopped(ID, "b1", "<script>"), ID),
            Some(stop("b1", UNSPECIFIED_REASON))
        );
    }

    #[test]
    fn a_line_without_an_instance_is_ignored() {
        let line = "banlieue-ec2-guest: EnclaveRunning boot=b1\n";
        assert_eq!(latest_enclave_report(line, ID), None);
    }

    #[test]
    fn an_unusable_boot_id_is_left_out() {
        let line = format!("banlieue-ec2-guest: EnclaveRunning instance={ID} boot=\n");
        assert_eq!(
            latest_enclave_report(&line, ID),
            Some(EnclaveReport::Running { boot: None })
        );
    }

    #[test]
    fn an_empty_expected_id_matches_nothing() {
        assert_eq!(latest_enclave_report(&running("", "b"), ""), None);
    }
}
