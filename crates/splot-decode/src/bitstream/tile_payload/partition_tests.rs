// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::cdf::FrameCdfSubset;
use super::*;
use PartitionType as P;
use RectPartitionType as R;
use splot_core::span::ByteOffset;
use splot_core::symbol::{CdfUpdateMode, SymbolDecoderConfig};

macro_rules! eqs { ($($a:expr => $b:expr);* $(;)?) => { $(assert_eq!($a, $b);)* }; }
macro_rules! ok { ($($c:expr);* $(;)?) => { $(assert!($c);)* }; }

type DecOut = (
    Result<P, PartitionDecisionError>,
    TileCdfSubset,
    SymbolDecoder<'static>,
);

fn allowed(ps: &[P]) -> AllowedPartitions {
    let mut flags = [false; EXT_PARTITION_TYPES];
    for p in ps {
        flags[p.index()] = true;
    }
    AllowedPartitions::new(flags)
}
fn inp(a: AllowedPartitions, imp: Option<P>, rect: Option<R>) -> ReadPartitionDecisionInput {
    static Z: [u8; 32] = [0; 32];
    let pctx = PartitionContextInput::new(9, 0, 0, 0, [&Z, &Z], [&Z, &Z]).unwrap();
    let sctx = SquareSplitContextInput::new(6, None, None).unwrap();
    PartitionDecisionFacts::new(imp, a, rect).read_partition_decision_input(pctx, sctx)
}
fn dec(i: ReadPartitionDecisionInput, pay: &'static [u8]) -> DecOut {
    let mut cdfs = FrameCdfSubset::from_defaults().tile_copy();
    let cfg = SymbolDecoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Enabled);
    let mut syms = SymbolDecoder::with_base_and_config(pay, ByteOffset::new(0), cfg).unwrap();
    let res = read_partition_decision(i, &mut cdfs, &mut syms);
    (res, cdfs, syms)
}

#[test]
fn partition_decision_matrix_errors_determinism_and_fuzz_safety() {
    type PartCase<'a> = (
        &'a [P],
        Option<P>,
        Option<R>,
        &'a [u8],
        P,
        u64,
        Option<bool>,
    );
    #[rustfmt::skip]
    const CASES: &[PartCase<'_>] = &[
        (&[P::Horz, P::Vert], Some(P::Vert), None, &[0, 0x80], P::Vert, 0, Some(false)),
        (&[P::Horz4B], None, None, &[0xFF, 0xFF], P::Horz4B, 0, Some(false)),
        (&[P::Horz], Some(P::Vert), None, &[0xFF, 0xFF], P::Horz, 0, Some(false)),
        (&[P::None, P::Horz], Some(P::Vert), Some(R::Horz), &[0, 0x80], P::None, 1, None),
        (&[P::None, P::Split, P::Horz], None, Some(R::Horz), &[0, 0x80], P::None, 1, Some(true)),
        (&[P::Split, P::Horz, P::Vert], None, None, &[0xFF, 0xFF], P::Split, 1, None),
        (&[P::Horz, P::Vert], None, None, &[0xFF, 0xFF], P::Vert, 1, None),
        (&[P::Horz, P::Horz3], None, Some(R::Horz), &[0xFF, 0xFF], P::Horz3, 1, None),
        (&[P::Horz, P::Horz3, P::Horz4A, P::Horz4B], None, Some(R::Horz), &[0xFF, 0xFF], P::Horz4B, 3, None),
        (&[P::Vert, P::Vert4A, P::Vert4B], None, Some(R::Vert), &[0xFF, 0xFF], P::Vert4B, 2, None),
        (&[P::Vert4A, P::Vert4B], None, Some(R::Vert), &[], P::Vert4A, 1, None),
    ];
    #[rustfmt::skip]
    const SETS: [&[P]; 4] = [
        &[P::None, P::Split, P::Horz], &[P::Split, P::Horz, P::Vert],
        &[P::Horz, P::Horz3, P::Horz4A], &[P::Vert, P::Vert3, P::Vert4A],
    ];
    let init = FrameCdfSubset::from_defaults().tile_copy();
    for &(set, imp, rect, pay, exp, cnt, chg) in CASES {
        let (res, cdfs, syms) = dec(inp(allowed(set), imp, rect), pay);
        eqs! { (res.unwrap(), syms.symbol_count()) => (exp, cnt); }
        if let Some(c) = chg {
            assert_eq!(cdfs != init, c);
        }
    }
    let empty = AllowedPartitions::new([false; EXT_PARTITION_TYPES]);
    let (e1, c_e, s_e) = dec(inp(empty, None, None), &[0x80, 0]);
    let (e2, _, _) = dec(
        inp(allowed(&[P::Vert, P::Vert3]), None, Some(R::Horz)),
        &[0, 0x80],
    );
    ok! {
        matches!(e1.unwrap_err(), PartitionDecisionError::EmptyAllowedSet);
        matches!(e2.unwrap_err(), PartitionDecisionError::FinalPartitionDisallowed { partition: P::Horz });
    }
    eqs! { (s_e.symbol_count(), c_e) => (0, init); }
    let di = inp(allowed(&[P::Split, P::Horz, P::Vert]), None, None);
    let ((r1, c1, s1), (r2, c2, s2)) = (dec(di, &[0, 0x80]), dec(di, &[0, 0x80]));
    eqs! { (r1.unwrap(), c1, s1.consumed_bits()) => (r2.unwrap(), c2, s2.consumed_bits()); }
    for set in SETS {
        for p in [&[][..], &[0], &[0x80], &[0, 0x80], &[0xFF, 0xFF]] {
            let _ = dec(inp(allowed(set), None, None), p);
        }
    }
}
