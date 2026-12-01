// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `ext4.rs`.

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::test_support::ext4_superblock;

    #[test]
    fn a_32_bit_superblock_is_read() {
        let sb = ext4_superblock(4096, 524_288, false);
        let size = parse_superblock(&sb).expect("ext4");
        assert_eq!(
            size,
            Ext4Size {
                block_size: 4096,
                blocks: 524_288
            }
        );
        assert_eq!(size.bytes(), 2 * 1024 * 1024 * 1024);
    }

    #[test]
    fn a_64_bit_superblock_uses_the_high_word() {
        let blocks = (1u64 << 32) + 7;
        let sb = ext4_superblock(4096, blocks, true);
        assert_eq!(parse_superblock(&sb).expect("ext4").blocks, blocks);
    }

    #[test]
    fn the_high_word_is_ignored_without_the_64bit_feature() {
        let mut sb = ext4_superblock(1024, 100, false);
        sb[336] = 1;
        assert_eq!(parse_superblock(&sb).expect("ext4").blocks, 100);
    }

    #[test]
    fn not_ext4_is_none() {
        assert_eq!(parse_superblock(&[0u8; SUPERBLOCK_LEN]), None);
        assert_eq!(parse_superblock(&[0u8; 10]), None);
        let mut sb = ext4_superblock(4096, 100, false);
        sb[24] = 30; // absurd block size
        assert_eq!(parse_superblock(&sb), None);
    }

    #[test]
    fn growth_needs_room_for_a_whole_block() {
        let size = Ext4Size {
            block_size: 4096,
            blocks: 10,
        };
        assert!(!size.can_grow_into(40_960));
        assert!(!size.can_grow_into(40_960 + 4095));
        assert!(size.can_grow_into(40_960 + 4096));
    }
}
