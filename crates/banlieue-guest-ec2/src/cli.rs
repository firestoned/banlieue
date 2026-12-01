// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! The command line: three subcommands, no flags. Nothing the helper does
//! is configurable at run time (ADR-0175 Decision 5): paths, the IMDS
//! address and the wait policy are constants.

use crate::kmsg::Logger;
use crate::{grow, ready, userdata};

/// Usage text.
pub const USAGE: &str = "usage: banlieue-ec2-guest <userdata|grow|ready>\n\
\n\
  userdata  copy user data from IMDSv2 to /oem/91_ec2_userdata.yaml (0600)\n\
  grow      grow COS_PERSISTENT to fill the volume, online\n\
  ready     write the GuestReady line to the console (after userdata)\n\
\n\
All three act only on an installed boot on EC2, and exit 0 otherwise.\n";

/// Exit code: success, or nothing to do.
pub const EXIT_OK: i32 = 0;
/// Exit code: the command ran and failed.
pub const EXIT_FAILED: i32 = 1;
/// Exit code: the command line was wrong.
pub const EXIT_USAGE: i32 = 2;

/// What the command line asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// `userdata`.
    UserData,
    /// `grow`.
    Grow,
    /// `ready`.
    Ready,
    /// `--help` / `-h`.
    Help,
    /// `--version` / `-V`.
    Version,
}

/// Parse the arguments after the program name.
///
/// # Errors
/// The usage text, for anything but exactly one known word.
pub fn parse(args: &[String]) -> Result<Command, &'static str> {
    let [arg] = args else {
        return Err(USAGE);
    };
    match arg.as_str() {
        "userdata" => Ok(Command::UserData),
        "grow" => Ok(Command::Grow),
        "ready" => Ok(Command::Ready),
        "--help" | "-h" => Ok(Command::Help),
        "--version" | "-V" => Ok(Command::Version),
        _ => Err(USAGE),
    }
}

fn exit_code<T, E: std::fmt::Display>(what: &str, result: Result<T, E>, log: &mut Logger) -> i32 {
    match result {
        Ok(_) => EXIT_OK,
        Err(e) => {
            log.error(&format!("{what}: {e}"));
            EXIT_FAILED
        }
    }
}

/// Run `command`, logging to `log`; returns the process exit code.
pub fn execute(command: Command, log: &mut Logger) -> i32 {
    match command {
        Command::Help => {
            print!("{USAGE}");
            EXIT_OK
        }
        Command::Version => {
            println!("banlieue-ec2-guest {}", env!("CARGO_PKG_VERSION"));
            EXIT_OK
        }
        Command::UserData => {
            let result = userdata::run(log);
            exit_code("userdata", result, log)
        }
        Command::Grow => {
            let result = grow::run(log);
            exit_code("grow", result, log)
        }
        Command::Ready => {
            let result = ready::run(log);
            exit_code("ready", result, log)
        }
    }
}

#[cfg(test)]
#[path = "cli_tests.rs"]
mod cli_tests;
