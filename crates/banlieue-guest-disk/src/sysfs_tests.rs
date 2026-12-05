// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `sysfs.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;

    #[test]
    fn the_kernels_newline_and_padding_are_trimmed() {
        assert_eq!(trim_sysfs(b"512\n"), b"512");
        assert_eq!(trim_sysfs(b"  Amazon EC2 \0\0"), b"Amazon EC2");
    }

    #[test]
    fn inner_spaces_are_kept() {
        assert_eq!(trim_sysfs(b"a b\n"), b"a b");
    }

    #[test]
    fn padding_only_is_empty() {
        assert_eq!(trim_sysfs(b""), b"");
        assert_eq!(trim_sysfs(b"\n \0"), b"");
    }
}
