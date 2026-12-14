// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::{
    CdfSelectorAxis as Ax, FrameCdfSubset, TileCdfArray as A, TileCdfError, TileCdfSelector as S,
};
use super::*;
use splot_core::tables::cdf::{
    DEFAULT_DO_EXT_PARTITION_CDF, DEFAULT_DO_SPLIT_CDF, DEFAULT_DO_SQUARE_SPLIT_CDF,
    DEFAULT_DO_UNEVEN_4WAY_PARTITION_CDF, DEFAULT_RECT_TYPE_CDF,
};

const B4: usize = 0;
const B16: usize = 6;
const B32: usize = 9;
const B256: usize = BLOCK_256X256_INDEX;
#[rustfmt::skip]
const ABOVE: [u8; BLOCK_SIZES] = [
    63, 63, 62, 62, 62, 60, 60, 60, 56, 56, 56, 48, 48, 48, 32, 32, 32, 0, 0, 63, 60, 62, 56, 60,
    48, 63, 56, 62, 48,
];
#[rustfmt::skip]
const LEFT: [u8; BLOCK_SIZES] = [
    63, 62, 63, 62, 60, 62, 60, 56, 60, 56, 48, 56, 48, 32, 48, 32, 0, 32, 0, 60, 63, 56, 62, 48,
    60, 56, 63, 48, 62,
];

macro_rules! eqs { ($($a:expr => $b:expr);* $(;)?) => { $(assert_eq!($a, $b);)* }; }

fn sq(b: usize, above: Option<usize>, left: Option<usize>) -> S {
    let inp = SquareSplitContextInput::new(b, above.map(|i| ABOVE[i]), left.map(|i| LEFT[i]));
    inp.unwrap().do_square_split_selector()
}

#[test]
fn partition_contexts_selectors_errors_and_defaults() {
    #[rustfmt::skip]
    const SQ: [(usize, Option<usize>, Option<usize>, usize); 7] = [
        (B16, Some(B4), Some(B4), 3), (B16, Some(B4), None, 1), (B16, None, Some(B4), 2),
        (B16, None, None, 0), (B16, Some(B16), Some(B32), 0), (B256, None, None, 4),
        (B256, Some(B4), Some(B4), 7),
    ];
    for (b, a, l, ctx) in SQ {
        eqs! { sq(b, a, l) => S::DoSquareSplit { plane_start: 0, ctx }; }
    }
    let (l0, l1) = ([LEFT[B4]; 8], [LEFT[B256]; 8]);
    let (a0, a1) = ([ABOVE[B4]; 8], [ABOVE[B256]; 8]);
    let (ls4, as4) = ([&l0[..4], &l1[..4]], [&a0[..4], &a1[..4]]);
    let p0 = PartitionContextInput::new(B16, 0, 0, 0, ls4, as4).unwrap();
    let p1 = PartitionContextInput::new(B16, 1, 0, 0, ls4, as4).unwrap();
    let (mut lh, mut av) = ([LEFT[B256]; 8], [ABOVE[B256]; 8]);
    (lh[1], lh[5], av[2], av[6]) = (LEFT[B16], LEFT[B4], ABOVE[B16], ABOVE[B4]);
    let h = PartitionContextInput::new(B32, 0, 1, 0, [&lh, &l1], [&a1, &a1]).unwrap();
    let v = PartitionContextInput::new(B32, 0, 0, 2, [&l1, &l1], [&av, &a1]).unwrap();
    eqs! {
        p0.do_split_selector() => S::DoSplit { plane_start: 0, ctx: 7 };
        p0.rect_type_selector() => S::RectType { plane_start: 0, ctx: 3 };
        p1.do_split_selector() => S::DoSplit { plane_start: 1, ctx: 4 };
        h.do_ext_partition_selector(RectPartitionType::Horz) => S::DoExtPartition { plane_start: 0, ctx: 9 };
        h.do_uneven_4way_partition_selector(RectPartitionType::Horz) => S::DoUneven4WayPartition { plane_start: 0, ctx: 9 };
        v.do_ext_partition_selector(RectPartitionType::Vert) => S::DoExtPartition { plane_start: 0, ctx: 9 };
    }
    let bs = BLOCK_SIZES as u32;
    let berr = TileCdfError::BlockSizeOutOfRange {
        b_size: bs,
        max_exclusive: bs,
    };
    let nerr = TileCdfError::PartitionNeighborOutOfRange {
        is_above: false,
        plane_start: 0,
        index: 4,
        len: 4,
    };
    let perr =
        TileCdfError::selector_out_of_range(A::DoSplit, Ax::PlaneStart, 2, DO_SPLIT_PLANE_CONTEXTS);
    let (empty, ls, as_): ([u8; 0], _, _) = ([], [&l0[..4], &l0[..4]], [&a0[..4], &a0[..4]]);
    eqs! {
        PartitionContextInput::new(BLOCK_SIZES, 0, 0, 0, [&empty, &empty], [&empty, &empty]).unwrap_err() => berr;
        SquareSplitContextInput::new(BLOCK_SIZES, None, None).unwrap_err() => berr;
        PartitionContextInput::new(B16, 2, 0, 0, ls, as_).unwrap_err() => perr;
        PartitionContextInput::new(B16, 0, 4, 0, ls, as_).unwrap_err() => nerr;
        PartitionContextInput::new(B32, 0, 0, 0, ls, as_).unwrap_err() => nerr;
    }
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut row = |sel| tile.with_row_mut(sel, |r| r.to_vec()).unwrap();
    let i16 = PartitionContextInput::new(B16, 0, 0, 0, [&l0, &l1], [&a0, &a1]).unwrap();
    let i32 = PartitionContextInput::new(B32, 0, 0, 0, [&l0, &l1], [&a0, &a1]).unwrap();
    eqs! {
        row(i16.do_split_selector()) => DEFAULT_DO_SPLIT_CDF[0][7];
        row(i16.rect_type_selector()) => DEFAULT_RECT_TYPE_CDF[0][3];
        row(sq(B16, Some(B4), Some(B4))) => DEFAULT_DO_SQUARE_SPLIT_CDF[0][3];
        row(i32.do_ext_partition_selector(RectPartitionType::Horz)) => DEFAULT_DO_EXT_PARTITION_CDF[0][11];
        row(i32.do_uneven_4way_partition_selector(RectPartitionType::Horz)) => DEFAULT_DO_UNEVEN_4WAY_PARTITION_CDF[0][11];
    }
}
