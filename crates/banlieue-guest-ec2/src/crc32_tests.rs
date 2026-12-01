// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `crc32.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;

    #[test]
    fn the_standard_check_value() {
        // The CRC-32/ISO-HDLC check value of "123456789".
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn empty_input_is_zero() {
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn one_bit_changes_the_checksum() {
        assert_ne!(crc32(b"EFI PART"), crc32(b"EFI PARU"));
    }
}
