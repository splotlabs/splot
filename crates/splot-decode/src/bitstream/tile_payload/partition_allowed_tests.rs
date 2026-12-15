// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use PartitionTreeType as T;
use PartitionType as P;
use RectPartitionType as R;

const B16: usize = 6;
const B32: usize = 9;

macro_rules! eqs { ($($a:expr => $b:expr);* $(;)?) => { $(assert_eq!($a, $b);)* }; }
macro_rules! ok { ($($c:expr);* $(;)?) => { $(assert!($c);)* }; }

fn feats() -> PartitionFeatureFlags {
    PartitionFeatureFlags::new(true, true)
}
fn inp(b: usize, f: impl FnOnce(&mut PartitionAllowedInput)) -> PartitionAllowedInput {
    let mut x = PartitionAllowedInput::new(
        0,
        0,
        128,
        128,
        b,
        T::Shared,
        false,
        false,
        feats(),
        true,
        false,
        8,
        false,
        false,
        1,
        None,
    )
    .unwrap();
    f(&mut x);
    x
}
fn edge(
    b: usize,
    (r, c, mi): (usize, usize, usize),
    hc: bool,
    intra: bool,
    mix: bool,
) -> PartitionAllowedInput {
    inp(b, |x| {
        (
            x.r,
            x.c,
            x.mi_rows,
            x.mi_cols,
            x.num_planes,
            x.has_chroma,
            x.chroma_offset,
        ) = (r, c, mi, mi, 3, hc, true);
        (
            x.subsampling_x,
            x.subsampling_y,
            x.frame_is_intra,
            x.mixed_region,
        ) = (true, true, intra, mix);
    })
}

#[test]
fn residual_size_implications_edge_fallbacks_and_bounds() {
    #[rustfmt::skip]
    const RES: [(usize, bool, bool, Option<usize>); 5] = [
        (BLOCK_4X4, true, false, Some(BLOCK_4X4)), (BLOCK_4X8, true, false, None),
        (BLOCK_4X16, true, true, Some(BLOCK_4X8)), (BLOCK_64X128, true, false, None),
        (BLOCK_64X128, true, true, Some(10)),
    ];
    #[rustfmt::skip]
    const RECT: [(usize, T, Option<R>); 4] = [
        (BLOCK_4X8, T::Shared, Some(R::Horz)), (BLOCK_8X16, T::ChromaPart, Some(R::Horz)),
        (BLOCK_16X8, T::ChromaPart, Some(R::Vert)), (B16, T::Shared, None),
    ];
    for (bs, sx, sy, exp) in RES {
        let b = BlockSize::new(bs).unwrap();
        eqs! { get_plane_residual_size(b, 1, sx, sy).map(BlockSize::index) => exp; }
    }
    for (bs, tt, exp) in RECT {
        eqs! { rect_type_implied_by_bsize(BlockSize::new(bs).unwrap(), tt) => exp; }
    }
    let imp = |b, f: fn(&mut PartitionAllowedInput)| partition_implied(inp(b, f)).unwrap();
    let imp_b =
        |b, f: fn(&mut PartitionAllowedInput)| partition_implied_at_boundary(inp(b, f)).unwrap();
    let allow =
        |b, p, f: fn(&mut PartitionAllowedInput)| is_partition_allowed(inp(b, f), p).unwrap();
    let mixed = inp(BLOCK_4X8, |x| {
        (x.frame_is_intra, x.mixed_region) = (false, true)
    });
    let no_u4 = inp(B32, |x| {
        x.features = PartitionFeatureFlags::new(true, false)
    });
    eqs! {
        imp(BLOCK_4X4, |_| {}) => Some(P::None);
        imp_b(B16, |x| { (x.c, x.mi_cols) = (2, 4); }) => Some(P::Vert);
        imp_b(B16, |x| { (x.r, x.mi_rows) = (2, 4); }) => Some(P::Horz);
        imp(BLOCK_8X8, |x| x.tree_type = T::ChromaPart) => Some(P::None);
        imp(BLOCK_64X64, |x| { (x.tree_type, x.known_chroma_luma_partition) = (T::ChromaPart, Some(P::Vert3)); }) => Some(P::Vert3);
    }
    ok! {
        !allow(BLOCK_4X4, P::Horz, |_| {});
        !is_partition_allowed(mixed, P::Horz).unwrap(); init_allowed_partitions(mixed).unwrap().contains(P::None);
        !allow(BLOCK_64X128, P::None, |x| { (x.has_chroma, x.num_planes, x.subsampling_x) = (true, 3, true); });
        !allow(BLOCK_4X16, P::None, |x| x.max_pb_aspect_ratio = 2);
        !allow(B16, P::None, |x| { (x.r, x.mi_rows) = (2, 4); });
        init_allowed_partitions(inp(BLOCK_4X4, |x| x.max_pb_aspect_ratio = 0)).unwrap().contains(P::None);
        !allow(B32, P::Horz3, |x| x.features = PartitionFeatureFlags::new(false, true));
        is_partition_allowed(no_u4, P::Horz3).unwrap(); !is_partition_allowed(no_u4, P::Horz4A).unwrap();
        !allow(BLOCK_8X16, P::Vert, |x| x.tree_type = T::ChromaPart);
        !allow(B16, P::Horz, |x| { (x.r, x.mi_rows, x.has_chroma, x.chroma_offset, x.num_planes) = (2, 4, true, true, 3); });
        allow(BLOCK_64X64, P::None, |x| { (x.tree_type, x.has_chroma, x.num_planes) = (T::LumaPart, true, 3); });
        matches!(partition_implied_at_boundary(inp(B16, |x| x.r = usize::MAX)).unwrap_err(), PartitionAllowedError::CoordinateOverflow { coordinate: "r", .. });
    }
    let none_bits = AllowedPartitions::from_bits(1 << P::None.index()).bits();
    for (bs, r, c, part) in [(BLOCK_16X4, 89, 88, P::Vert), (BLOCK_4X16, 88, 89, P::Horz)] {
        for bits in 0..4u8 {
            let x = edge(bs, (r, c, 90), true, bits & 1 != 0, bits & 2 != 0);
            let (facts, implied) = partition_decision_facts(x).unwrap();
            eqs! {
                partition_implied_at_boundary(x).unwrap() => Some(part);
                init_allowed_partitions(x).unwrap().bits() => none_bits;
                (implied, facts.unread_partition()) => (Some(part), Some(P::None));
                PartitionDecisionMemo::default().facts(x).unwrap() => facts;
            }
            ok! { !is_partition_allowed(x, part).unwrap(); !is_partition_allowed(x, P::None).unwrap(); }
        }
        let half = edge(bs, (88, 88, 90), false, true, false);
        eqs! { partition_decision_facts(half).unwrap().0.unread_partition() => Some(part); }
    }
    let inside = edge(BLOCK_16X4, (89, 88, 92), true, true, false);
    eqs! { partition_implied_at_boundary(inside).unwrap() => None; }
    let fs = [
        PartitionFeatureFlags::new(false, false),
        PartitionFeatureFlags::new(true, false),
        feats(),
    ];
    for b_size in 0..29 {
        let mut inp_x = inp(b_size, |x| x.known_chroma_luma_partition = Some(P::Split));
        for tt in [T::Shared, T::LumaPart, T::ChromaPart] {
            for feat in fs {
                for bits in 0..32u8 {
                    (inp_x.tree_type, inp_x.features) = (tt, feat);
                    (inp_x.subsampling_x, inp_x.subsampling_y) = (bits & 1 != 0, bits & 2 != 0);
                    (inp_x.has_chroma, inp_x.chroma_offset) = (bits & 4 != 0, bits & 8 != 0);
                    inp_x.max_pb_aspect_ratio = if bits & 16 != 0 { 8 } else { 0 };
                    inp_x.num_planes = if inp_x.has_chroma { 3 } else { 1 };
                    for (mr, mc) in [(0, 0), (4, 4)] {
                        (inp_x.mi_rows, inp_x.mi_cols) = (mr, mc);
                        for row in [0, 2, usize::MAX - 1] {
                            for col in [0, 2, usize::MAX - 1] {
                                (inp_x.r, inp_x.c) = (row, col);
                                let _ = partition_decision_facts(inp_x);
                                for part in P::ALL {
                                    let _ = is_partition_allowed(inp_x, part);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
