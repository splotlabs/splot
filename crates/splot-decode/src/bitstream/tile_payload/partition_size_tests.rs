// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use PartitionType as P;

macro_rules! eqs { ($($a:expr => $b:expr);* $(;)?) => { $(assert_eq!($a, $b);)* }; }

fn blk(i: usize) -> BlockSize {
    BlockSize::new(i).unwrap()
}

#[test]
fn block_geometry_helpers_use_generated_tables() {
    eqs! {
        (blk(0).num_4x4_wide(), blk(0).num_4x4_high()) => (1, 1);
        (blk(9).width_samples(), blk(9).height_samples()) => (32, 32);
        (blk(7).mi_width_log2(), blk(7).mi_height_log2()) => (2, 3);
        BlockSize::from_4x4_dimensions(8, 8) => Some(blk(9));
        BlockSize::from_4x4_dimensions(32, 8) => None;
    }
}
#[test]
fn partition_subsize_midsize_bounds_and_dimension_lookup() {
    #[rustfmt::skip]
    const SUBS: [(P, usize, Option<usize>); 12] = [
        (P::Horz, 1, Some(0)), (P::Vert, 2, Some(0)), (P::Split, 15, Some(12)),
        (P::Split, 18, Some(15)), (P::Horz, 0, None), (P::Vert, 1, None),
        (P::Horz3, 4, Some(2)), (P::Vert3, 5, Some(1)), (P::Horz4A, 7, Some(20)),
        (P::Horz4B, 7, Some(20)), (P::Vert4A, 8, Some(19)), (P::Vert4B, 8, Some(19)),
    ];
    let idx = |r: Option<BlockSize>| r.map(BlockSize::index);
    for i in 0..BLOCK_SIZES {
        eqs! { idx(partition_subsize(P::None, blk(i))) => Some(i); }
    }
    for (p, b, exp) in SUBS {
        eqs! { idx(partition_subsize(p, blk(b))) => exp; }
    }
    for (b, exp) in [(4, Some(1)), (12, Some(9)), (0, None)] {
        eqs! { idx(h_partition_midsize(blk(b))) => exp; }
    }
    for b_size in [BLOCK_SIZES, usize::MAX] {
        eqs! { BlockSize::new(b_size).unwrap_err() => PartitionSizeError::BlockSizeOutOfRange { table: "bSize", b_size, max_exclusive: BLOCK_SIZES }; }
    }
    for p in P::ALL {
        let _ = partition_subsize(p, blk(6));
    }
    for w in 0..=130 {
        for h in 0..=130 {
            let exp = (0..29)
                .map(blk)
                .find(|s| s.num_4x4_wide() == w && s.num_4x4_high() == h);
            assert_eq!(BlockSize::from_4x4_dimensions(w, h), exp);
        }
    }
}
