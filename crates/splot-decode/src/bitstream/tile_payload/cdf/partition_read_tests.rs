// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::{
    CdfSelectorAxis as Ax, FrameCdfSubset, TileCdfArray as A, TileCdfSelector as S,
};
use super::*;
use PartitionEntrySymbolReadError as E;
use splot_core::error::SymbolCdfErrorKind;
use splot_core::span::ByteOffset;
use splot_core::symbol::{CdfUpdateMode, SymbolDecoderConfig};

const PAYLOAD: [u8; 2] = [0x80, 0x00];
const EN: CdfUpdateMode = CdfUpdateMode::Enabled;

macro_rules! eqs { ($($a:expr => $b:expr);* $(;)?) => { $(assert_eq!($a, $b);)* }; }
macro_rules! ok { ($($c:expr);* $(;)?) => { $(assert!($c);)* }; }

fn dec(payload: &'static [u8], mode: CdfUpdateMode) -> SymbolDecoder<'static> {
    let cfg = SymbolDecoderConfig::new().with_cdf_update_mode(mode);
    SymbolDecoder::with_base_and_config(payload, ByteOffset::new(0), cfg).unwrap()
}
fn row(tile: &mut TileCdfSubset, sel: S) -> Vec<u16> {
    tile.with_row_mut(sel, |r| r.to_vec()).unwrap()
}
fn ds(plane_start: usize, ctx: usize) -> S {
    S::DoSplit { plane_start, ctx }
}
fn dsq(plane_start: usize, ctx: usize) -> S {
    S::DoSquareSplit { plane_start, ctx }
}

#[test]
fn partition_entry_reads_update_modes_and_errors() {
    #[rustfmt::skip]
    const SELS: [S; 5] = [
        S::DoSplit { plane_start: 0, ctx: 0 }, S::DoSquareSplit { plane_start: 0, ctx: 0 },
        S::RectType { plane_start: 0, ctx: 4 }, S::DoExtPartition { plane_start: 0, ctx: 4 },
        S::DoUneven4WayPartition { plane_start: 0, ctx: 8 },
    ];
    let frame = FrameCdfSubset::from_defaults();
    let rt = SELS[2];
    for (sel, pay) in SELS
        .into_iter()
        .map(|s| (s, &PAYLOAD[..]))
        .chain([(ds(0, 0), &[][..])])
    {
        let (mut dt, mut ht) = (frame.tile_copy(), frame.tile_copy());
        let (mut d, mut h) = (dec(pay, EN), dec(pay, EN));
        let exp = dt
            .with_row_mut(sel, |r| d.read_symbol_u16(r))
            .unwrap()
            .unwrap();
        let got = ht.read_partition_entry_symbol(sel, &mut h).unwrap();
        eqs! { (got, h.consumed_bits(), row(&mut ht, sel)) => (exp, d.consumed_bits(), row(&mut dt, sel)); }
    }

    let mut t = frame.tile_copy();
    let (b_sel, b_unt) = (row(&mut t, ds(0, 0)), row(&mut t, rt));
    t.read_partition_entry_symbol(ds(0, 0), &mut dec(&PAYLOAD, EN))
        .unwrap();
    ok! { row(&mut t, ds(0, 0)) != b_sel && row(&mut t, rt) == b_unt; }

    let mut t_dis = frame.tile_copy();
    let b_dis = row(&mut t_dis, dsq(0, 0));
    t_dis
        .read_partition_entry_symbol(dsq(0, 0), &mut dec(&PAYLOAD, CdfUpdateMode::Disabled))
        .unwrap();
    eqs! { row(&mut t_dis, dsq(0, 0)) => b_dis; }

    for (valid, inv, arr, ax, bound) in [
        (ds(0, 0), ds(0, 64), A::DoSplit, Ax::Ctx, 64),
        (dsq(0, 0), dsq(1, 0), A::DoSquareSplit, Ax::PlaneStart, 1),
    ] {
        let mut ti = frame.tile_copy();
        let (before, mut sym) = (row(&mut ti, valid), dec(&PAYLOAD, EN));
        let bits = sym.consumed_bits();
        let err = ti.read_partition_entry_symbol(inv, &mut sym).unwrap_err();
        ok! {
            matches!(err, E::Cdf(TileCdfError::SelectorOutOfRange { array, index_name, actual, max_exclusive }) if (array, index_name, actual, max_exclusive) == (arr, ax, bound, bound));
            sym.consumed_bits() == bits && row(&mut ti, valid) == before;
        }
    }

    let mut bad = frame.tile_copy();
    bad.rows.do_split()[0][0] = [0, 0, 0];
    let b_bad = row(&mut bad, ds(0, 0));
    let err = bad
        .read_partition_entry_symbol(ds(0, 0), &mut dec(&PAYLOAD, EN))
        .unwrap_err();
    ok! { matches!(err, E::Symbol(CoreError::InvalidSymbolCdf { kind: SymbolCdfErrorKind::ProbabilityOutOfRange { index: 0, value: 0 }, .. })); }
    eqs! { row(&mut bad, ds(0, 0)) => b_bad; }
}
