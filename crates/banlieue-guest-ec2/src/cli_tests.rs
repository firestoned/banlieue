// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `cli.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::test_support::captured;

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn the_subcommands_parse() {
        assert_eq!(parse(&args(&["userdata"])), Ok(Command::UserData));
        assert_eq!(parse(&args(&["grow"])), Ok(Command::Grow));
        assert_eq!(parse(&args(&["enclave"])), Ok(Command::Enclave));
        assert_eq!(parse(&args(&["enclave-run"])), Ok(Command::EnclaveRun));
        assert_eq!(
            parse(&args(&["enclave-stopped"])),
            Ok(Command::EnclaveStopped)
        );
        assert_eq!(parse(&args(&["ready"])), Ok(Command::Ready));
        assert_eq!(parse(&args(&["--help"])), Ok(Command::Help));
        assert_eq!(parse(&args(&["-V"])), Ok(Command::Version));
    }

    #[test]
    fn nothing_else_parses_not_even_an_address() {
        assert_eq!(parse(&args(&[])), Err(USAGE));
        assert_eq!(parse(&args(&["Ready"])), Err(USAGE));
        assert_eq!(parse(&args(&["customdata"])), Err(USAGE));
        assert_eq!(
            parse(&args(&["userdata", "--imds", "127.0.0.1:80"])),
            Err(USAGE)
        );
        assert_eq!(parse(&args(&["grow", "/dev/nvme0n1"])), Err(USAGE));
        assert_eq!(parse(&args(&["enclave", "--debug-mode"])), Err(USAGE));
        assert_eq!(parse(&args(&["enclave-run", "/tmp/other.eif"])), Err(USAGE));
        assert_eq!(parse(&args(&["enclave_run"])), Err(USAGE));
        assert_eq!(parse(&args(&["Enclave"])), Err(USAGE));
    }

    #[test]
    fn the_usage_names_every_subcommand() {
        for word in [
            "userdata",
            "grow",
            "enclave",
            "enclave-run",
            "enclave-stopped",
            "ready",
        ] {
            assert!(USAGE.contains(&format!("\n{word} ")), "{word}");
        }
        assert!(USAGE.starts_with(
            "usage: banlieue-ec2-guest <userdata|grow|enclave|enclave-run|enclave-stopped|ready>\n"
        ));
    }

    #[test]
    fn exit_codes_are_distinct() {
        assert_ne!(EXIT_OK, EXIT_FAILED);
        assert_ne!(EXIT_FAILED, EXIT_USAGE);
    }

    #[test]
    fn a_failure_is_logged_at_error_level_and_exits_one() {
        let (mut log, sink) = captured();
        let code = exit_code::<(), _>("grow", Err("boom"), &mut log);
        assert_eq!(code, EXIT_FAILED);
        assert_eq!(sink.text(), "<3>banlieue-ec2-guest: grow: boom\n");
        assert_eq!(exit_code::<(), &str>("grow", Ok(()), &mut log), EXIT_OK);
    }
}
