// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! CRC-32 (IEEE 802.3, reflected), the checksum GPT headers and partition
//! arrays carry (UEFI 2.10, 5.3.2). A table-free bitwise form: the helper
//! checksums a few KiB once per boot, so speed does not matter and no
//! dependency is worth it.

/// The reflected IEEE polynomial.
const POLYNOMIAL: u32 = 0xEDB8_8320;

/// Initial register value and final XOR.
const INIT_AND_XOR: u32 = 0xFFFF_FFFF;

/// Bits per byte.
const BITS_PER_BYTE: u32 = 8;

/// The CRC-32 of `data`.
#[must_use]
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = INIT_AND_XOR;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..BITS_PER_BYTE {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (POLYNOMIAL & mask);
        }
    }
    crc ^ INIT_AND_XOR
}

#[cfg(test)]
#[path = "crc32_tests.rs"]
mod crc32_tests;
