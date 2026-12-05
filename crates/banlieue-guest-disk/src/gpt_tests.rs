// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for `gpt.rs`, against whole disk images built in memory.

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::crc32::crc32;
    use crate::test_support::{TEST_ENTRY_SIZE, TEST_NUM_ENTRIES, gpt_disk, sector};

    const SS: usize = 512;
    /// 8 MiB of 512-byte sectors: the "template".
    const SMALL: u64 = 16_384;
    /// 16 MiB: the "volume" the template was written to.
    const LARGE: u64 = 32_768;
    const ENTRIES_LEN: usize = (TEST_NUM_ENTRIES * TEST_ENTRY_SIZE) as usize;

    /// A Kairos-like layout: four partitions, the persistent one (5) last
    /// and ending at the template's last usable sector.
    fn kairos_parts(disk_sectors: u64) -> Vec<(u64, u64)> {
        let last_usable = disk_sectors - 1 - (ENTRIES_LEN / SS) as u64 - 1;
        vec![
            (2048, 4095),
            (4096, 6143),
            (6144, 8191),
            (8192, 10_239),
            (10_240, last_usable),
        ]
    }

    /// The template written to a larger volume: the old GPT, then zeros.
    fn grown_volume(sector_size: usize, small: u64, large: u64, parts: &[(u64, u64)]) -> Vec<u8> {
        let mut disk = gpt_disk(sector_size, small, parts);
        disk.resize(sector_size * large as usize, 0);
        disk
    }

    fn plan_for(disk: &[u8], sector_size: usize, number: u32) -> Result<Plan, GptError> {
        let disk_sectors = (disk.len() / sector_size) as u64;
        let at = 2 * sector_size;
        plan(
            sector(disk, sector_size, 1),
            &disk[at..at + ENTRIES_LEN],
            sector_size,
            disk_sectors,
            number,
        )
    }

    fn apply(disk: &mut [u8], sector_size: usize, g: &Grown) {
        let put = |disk: &mut [u8], lba: u64, bytes: &[u8]| {
            let at = lba as usize * sector_size;
            disk[at..at + bytes.len()].copy_from_slice(bytes);
        };
        put(disk, g.backup_entries_lba, &g.entries);
        put(disk, g.backup_header_lba, &g.backup_header);
        put(disk, g.primary_entries_lba, &g.entries);
        put(disk, PRIMARY_HEADER_LBA, &g.primary_header);
    }

    fn grown(plan: Plan) -> Grown {
        match plan {
            Plan::Grow(g) => *g,
            Plan::Filled(e) => panic!("expected a grow, got Filled({e:?})"),
        }
    }

    // ---- the header ----

    #[test]
    fn a_built_header_parses() {
        let disk = gpt_disk(SS, SMALL, &kairos_parts(SMALL));
        let h = parse_header(sector(&disk, SS, 1)).expect("header");
        assert_eq!(h.alternate_lba, SMALL - 1);
        assert_eq!(h.entries_lba, 2);
        assert_eq!(h.entries_len(), ENTRIES_LEN);
        assert_eq!(h.entries_sectors(SS), 32);
    }

    #[test]
    fn not_a_gpt_is_refused() {
        assert_eq!(parse_header(&[0u8; SS]), Err(GptError::NotGpt));
        assert_eq!(parse_header(b"EFI PART"), Err(GptError::NotGpt));
    }

    #[test]
    fn a_corrupt_header_is_refused() {
        let mut disk = gpt_disk(SS, SMALL, &kairos_parts(SMALL));
        disk[SS + 40] ^= 1; // FirstUsableLBA
        assert_eq!(parse_header(sector(&disk, SS, 1)), Err(GptError::HeaderCrc));
    }

    #[test]
    fn the_backup_header_is_not_taken_for_the_primary() {
        let disk = gpt_disk(SS, SMALL, &kairos_parts(SMALL));
        assert_eq!(
            parse_header(sector(&disk, SS, SMALL - 1)),
            Err(GptError::Malformed("not the primary header"))
        );
    }

    // ---- planning ----

    #[test]
    fn a_disk_already_filled_is_left_alone() {
        let parts = kairos_parts(SMALL);
        let disk = gpt_disk(SS, SMALL, &parts);
        let (first, last) = parts[4];
        assert_eq!(
            plan_for(&disk, SS, 5),
            Ok(Plan::Filled(Extent { first, last }))
        );
    }

    #[test]
    fn a_larger_volume_moves_the_backup_and_extends_the_last_partition() {
        let parts = kairos_parts(SMALL);
        let disk = grown_volume(SS, SMALL, LARGE, &parts);
        let g = grown(plan_for(&disk, SS, 5).expect("plan"));
        assert_eq!(g.backup_header_lba, LARGE - 1);
        assert_eq!(g.backup_entries_lba, LARGE - 1 - 32);
        assert_eq!(
            g.before,
            Extent {
                first: 10_240,
                last: parts[4].1
            }
        );
        assert_eq!(
            g.after,
            Extent {
                first: 10_240,
                last: LARGE - 1 - 32 - 1
            }
        );
        assert_eq!(g.primary_header.len(), SS);
        assert_eq!(g.backup_header.len(), SS);
        assert_eq!(g.entries.len(), ENTRIES_LEN);
    }

    #[test]
    fn the_written_gpt_checks_out_and_a_second_plan_is_a_no_op() {
        let parts = kairos_parts(SMALL);
        let mut disk = grown_volume(SS, SMALL, LARGE, &parts);
        let g = grown(plan_for(&disk, SS, 5).expect("plan"));
        apply(&mut disk, SS, &g);

        // The primary parses with the new last usable sector.
        let h = parse_header(sector(&disk, SS, 1)).expect("primary");
        assert_eq!(h.alternate_lba, LARGE - 1);
        assert_eq!(h.last_usable, g.after.last);

        // The backup header's CRC checks and it points back at LBA 1.
        let backup = sector(&disk, SS, LARGE - 1);
        assert_eq!(&backup[..8], b"EFI PART");
        let mut raw = backup[..92].to_vec();
        let stored = u32::from_le_bytes(raw[16..20].try_into().expect("4"));
        raw[16..20].fill(0);
        assert_eq!(crc32(&raw), stored);
        assert_eq!(
            u64::from_le_bytes(raw[24..32].try_into().expect("8")),
            LARGE - 1
        );
        assert_eq!(u64::from_le_bytes(raw[32..40].try_into().expect("8")), 1);
        assert_eq!(
            u64::from_le_bytes(raw[72..80].try_into().expect("8")),
            g.backup_entries_lba
        );

        // Restart: same disk, nothing to do (finding 5).
        assert_eq!(plan_for(&disk, SS, 5), Ok(Plan::Filled(g.after)));
    }

    #[test]
    fn other_partitions_are_untouched() {
        let parts = kairos_parts(SMALL);
        let mut disk = grown_volume(SS, SMALL, LARGE, &parts);
        let before = disk[2 * SS..2 * SS + 4 * 128].to_vec();
        let g = grown(plan_for(&disk, SS, 5).expect("plan"));
        apply(&mut disk, SS, &g);
        assert_eq!(&disk[2 * SS..2 * SS + 4 * 128], &before[..]);
    }

    #[test]
    fn four_kib_sectors_work_the_same() {
        const SS4K: usize = 4096;
        let entries_sectors = (ENTRIES_LEN / SS4K) as u64;
        let small = 2048;
        let large = 4096;
        let parts = vec![(256, 511), (512, small - 1 - entries_sectors - 1)];
        let mut disk = grown_volume(SS4K, small, large, &parts);
        let g = grown(plan_for(&disk, SS4K, 2).expect("plan"));
        assert_eq!(g.backup_entries_lba, large - 1 - entries_sectors);
        assert_eq!(g.after.last, large - 2 - entries_sectors);
        apply(&mut disk, SS4K, &g);
        assert_eq!(plan_for(&disk, SS4K, 2), Ok(Plan::Filled(g.after)));
    }

    #[test]
    fn a_partition_that_is_not_last_is_refused() {
        let parts = kairos_parts(SMALL);
        let disk = grown_volume(SS, SMALL, LARGE, &parts);
        assert_eq!(plan_for(&disk, SS, 4), Err(GptError::NotLastPartition(4)));
    }

    #[test]
    fn a_missing_partition_is_refused() {
        let disk = grown_volume(SS, SMALL, LARGE, &kairos_parts(SMALL));
        assert_eq!(plan_for(&disk, SS, 6), Err(GptError::NoSuchPartition(6)));
        assert_eq!(plan_for(&disk, SS, 0), Err(GptError::NoSuchPartition(0)));
        assert_eq!(
            plan_for(&disk, SS, 129),
            Err(GptError::NoSuchPartition(129))
        );
    }

    #[test]
    fn a_corrupt_partition_array_is_refused() {
        let mut disk = grown_volume(SS, SMALL, LARGE, &kairos_parts(SMALL));
        disk[2 * SS + 4 * 128 + 40] ^= 1;
        assert_eq!(plan_for(&disk, SS, 5), Err(GptError::EntriesCrc));
    }

    #[test]
    fn a_disk_smaller_than_its_gpt_is_refused() {
        let disk = gpt_disk(SS, SMALL, &kairos_parts(SMALL));
        let at = 2 * SS;
        assert_eq!(
            plan(
                sector(&disk, SS, 1),
                &disk[at..at + ENTRIES_LEN],
                SS,
                SMALL - 8,
                5
            ),
            Err(GptError::DiskShrank)
        );
    }

    // ---- the protective MBR ----

    #[test]
    fn the_protective_mbr_is_resized_to_the_disk() {
        let disk = grown_volume(SS, SMALL, LARGE, &kairos_parts(SMALL));
        let mbr = protective_mbr_update(&disk[..MBR_LEN], LARGE).expect("update");
        assert_eq!(
            u32::from_le_bytes(mbr[458..462].try_into().expect("4")),
            u32::try_from(LARGE - 1).expect("fits")
        );
        assert_eq!(
            protective_mbr_update(&mbr, LARGE),
            None,
            "already covers it"
        );
    }

    #[test]
    fn a_non_protective_mbr_is_left_alone() {
        assert_eq!(protective_mbr_update(&[0u8; MBR_LEN], LARGE), None);
        let mut disk = gpt_disk(SS, SMALL, &kairos_parts(SMALL));
        disk[446 + 4] = 0x83;
        assert_eq!(protective_mbr_update(&disk[..MBR_LEN], LARGE), None);
    }

    #[test]
    fn a_huge_disk_saturates_the_mbr_size() {
        let disk = gpt_disk(SS, SMALL, &kairos_parts(SMALL));
        let mbr =
            protective_mbr_update(&disk[..MBR_LEN], u64::from(u32::MAX) + 10).expect("update");
        assert_eq!(
            u32::from_le_bytes(mbr[458..462].try_into().expect("4")),
            u32::MAX
        );
    }
}
