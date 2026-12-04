// Copyright (c) 2026 Erick Bourgeois, banlieue
// SPDX-License-Identifier: Apache-2.0
//! Unit tests for [`super::delta`] (ADR-0127 Decision 7, amended 2026-12-03).

#[cfg(test)]
mod tests {
    use super::super::*;

    const MIB: u64 = 1 << 20;

    fn data(offset: u64, length: u64) -> Extent {
        Extent {
            offset,
            length,
            shared: false,
            unwritten: false,
        }
    }

    fn shared(offset: u64, length: u64) -> Extent {
        Extent {
            shared: true,
            ..data(offset, length)
        }
    }

    fn copy(offset: u64, length: u64) -> DeltaOp {
        DeltaOp::Copy { offset, length }
    }

    fn punch(offset: u64, length: u64) -> DeltaOp {
        DeltaOp::Punch { offset, length }
    }

    #[test]
    fn an_unchanged_disk_has_no_delta() {
        // Every extent still shared with the precopy clone: nothing was written since.
        let extents = [shared(0, 4 * MIB), shared(4 * MIB, 4 * MIB)];
        assert_eq!(delta(&extents, 8 * MIB), vec![]);
    }

    #[test]
    fn what_was_written_since_the_clone_is_copied() {
        let extents = [
            shared(0, 2 * MIB),
            data(2 * MIB, MIB),
            shared(3 * MIB, 5 * MIB),
        ];
        assert_eq!(delta(&extents, 8 * MIB), vec![copy(2 * MIB, MIB)]);
    }

    #[test]
    fn what_was_discarded_since_the_clone_is_punched() {
        // A hole in the original where the clone still has data: a guest TRIM.
        let extents = [shared(0, 2 * MIB), shared(5 * MIB, 3 * MIB)];
        assert_eq!(delta(&extents, 8 * MIB), vec![punch(2 * MIB, 3 * MIB)]);
    }

    #[test]
    fn a_sparse_tail_is_punched_up_to_the_size() {
        let extents = [shared(0, 2 * MIB)];
        assert_eq!(delta(&extents, 8 * MIB), vec![punch(2 * MIB, 6 * MIB)]);
        assert_eq!(delta(&[], 8 * MIB), vec![punch(0, 8 * MIB)]);
    }

    #[test]
    fn an_extent_past_the_size_is_clipped() {
        // FIEMAP reports whole blocks; the file may end inside the last one.
        let extents = [data(0, 4 * MIB)];
        assert_eq!(delta(&extents, 3 * MIB + 512), vec![copy(0, 3 * MIB + 512)]);
    }

    #[test]
    fn an_unwritten_extent_reads_as_zeros_so_it_is_punched() {
        let extents = [
            data(0, MIB),
            Extent {
                unwritten: true,
                ..data(MIB, MIB)
            },
            shared(2 * MIB, MIB),
        ];
        assert_eq!(
            delta(&extents, 3 * MIB),
            vec![copy(0, MIB), punch(MIB, MIB)]
        );
    }

    #[test]
    fn adjacent_operations_of_one_kind_are_merged() {
        let extents = [
            data(0, MIB),
            data(MIB, MIB),
            shared(2 * MIB, MIB),
            data(4 * MIB, MIB),
        ];
        assert_eq!(
            delta(&extents, 6 * MIB),
            vec![
                copy(0, 2 * MIB),
                punch(3 * MIB, MIB),
                copy(4 * MIB, MIB),
                punch(5 * MIB, MIB),
            ]
        );
    }

    #[test]
    fn extents_out_of_order_give_the_same_delta() {
        let extents = [
            shared(5 * MIB, 3 * MIB),
            data(2 * MIB, MIB),
            shared(0, 2 * MIB),
        ];
        assert_eq!(
            delta(&extents, 8 * MIB),
            vec![copy(2 * MIB, MIB), punch(3 * MIB, 2 * MIB)]
        );
    }

    #[test]
    fn the_delta_counts_the_bytes_it_will_send() {
        let ops = vec![
            copy(0, 3 * MIB),
            punch(3 * MIB, 5 * MIB),
            copy(8 * MIB, MIB),
        ];
        assert_eq!(bytes_to_send(&ops), 4 * MIB);
    }
}
