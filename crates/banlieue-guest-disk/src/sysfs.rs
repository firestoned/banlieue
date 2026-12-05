// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Reading the small text files the kernel exposes under `/sys`.

/// `content` with the kernel's newline (and any space or NUL padding)
/// trimmed from both ends; nothing else is changed.
#[must_use]
pub fn trim_sysfs(content: &[u8]) -> &[u8] {
    let pad = |b: &u8| b.is_ascii_whitespace() || *b == 0;
    let Some(end) = content.iter().rposition(|b| !pad(b)) else {
        return &content[..0];
    };
    let start = content.iter().position(|b| !pad(b)).unwrap_or(end);
    &content[start..=end]
}

#[cfg(test)]
#[path = "sysfs_tests.rs"]
mod sysfs_tests;
