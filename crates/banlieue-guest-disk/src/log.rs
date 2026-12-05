// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Where the grow reports progress: each helper's own kernel-log writer,
//! which carries its program name as a prefix.

/// A progress log. A failed write must never stop the grow, so writing
/// cannot fail.
pub trait Log {
    /// Record one informational line.
    fn info(&mut self, message: &str);
}
