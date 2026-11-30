// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `state.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::test_support::{BOOT_ID, INSTANCE_ID};

    fn state() -> State {
        State {
            instance_id: INSTANCE_ID.to_string(),
            boot_id: BOOT_ID.to_string(),
        }
    }

    #[test]
    fn it_renders_two_lines_and_parses_back() {
        let text = state().render();
        assert_eq!(text, format!("instance={INSTANCE_ID}\nboot={BOOT_ID}\n"));
        assert_eq!(State::parse(text.as_bytes()), Some(state()));
    }

    #[test]
    fn anything_else_is_no_state() {
        for bad in [
            "".to_string(),
            format!("instance={INSTANCE_ID}\n"),
            format!("boot={BOOT_ID}\ninstance={INSTANCE_ID}\n"),
            format!("instance={INSTANCE_ID}\nboot={BOOT_ID}\nextra=1\n"),
            format!("instance=i-nothex!\nboot={BOOT_ID}\n"),
            format!("instance={INSTANCE_ID}\nboot=\n"),
            format!("instance={INSTANCE_ID}\nboot=not a boot id\n"),
            format!("instance={INSTANCE_ID}\nboot={}\n", "a".repeat(300)),
        ] {
            assert_eq!(State::parse(bad.as_bytes()), None, "{bad:?}");
        }
    }

    #[test]
    fn it_round_trips_through_a_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(State::read(dir.path()), None);
        state().write(dir.path()).expect("write");
        assert_eq!(State::read(dir.path()), Some(state()));
    }
}
