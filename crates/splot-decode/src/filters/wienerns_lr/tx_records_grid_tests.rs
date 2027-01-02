// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::span::ByteOffset;
use splot_core::symbol::{CdfUpdateMode, SymbolDecoder, SymbolDecoderConfig};
use splot_recon::ReconError;

use super::super::{
    WienerNsLrTxSkipLookup, derive_cdef_skip_grid, derive_wienerns_lr_tx_skip_grid_reusing,
};
use super::*;
use crate::bitstream::tile_payload::{encode_symbol_sequence, make_test_work_unit};

const TX_8X8: usize = 1;
const TX_16X16: usize = 2;
const TX_32X32: usize = 3;
const TX_64X64: usize = 4;
const TX_4X32: usize = 19;

macro_rules! t_items {
    ($($i:item)*) => { $($i)* };
}

t_items! {
fn rec(row: u16, col: u16, rows: u8, cols: u8, skip_flag: bool, empty: bool) -> WienerNsLrTxSkipTransformRecord {
    WienerNsLrTxSkipTransformRecord { row, col, rows, cols, skip_flag, empty }
}
fn collect((row, col): (usize, usize), (rh, rw): (usize, usize), (rows, cols): (usize, usize), tx: usize, part: LumaTxPartition) -> std::result::Result<Vec<SelectableLumaTxRecord>, SelectableTransformRecordError> {
    Ok(inter_luma_transforms((row, col), ((row + rh).min(rows), (col + rw).min(cols)), tx, part)?.collect())
}
fn read_part(seq: &[(TileCdfSelector, u8)], tx: usize, group: usize, reduced: bool, offset: u64) -> LumaTxPartition {
    let payload = encode_symbol_sequence(seq);
    let mut wu = make_test_work_unit(&payload, CdfUpdateMode::Disabled);
    let mut syms = SymbolDecoder::with_base_and_config(&payload, ByteOffset::new(offset), SymbolDecoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Disabled)).unwrap();
    let part = read_tx_partition_symbols(&mut wu, &mut syms, tx, group, 0, reduced, ByteOffset::new(offset)).unwrap();
    syms.exit_symbol().unwrap();
    part
}

#[test]
fn tx_partition_symbols_and_error_mapping() {
    let do_p = |txfm_split_group| (TileCdfSelector::TxDoPartition { fsc_mode: 0, is_inter: 1, txfm_split_group }, 1);
    for reduced in [false, true] {
        assert_eq!(read_part(&[do_p(3), (TileCdfSelector::TxPartitionType { fsc_mode: 0, is_inter: 1, ctx: 3, reduced }, 3)], TX_16X16, 6, reduced, 0), LumaTxPartition::Horz4);
    }
    assert_eq!(read_part(&[do_p(8), (TileCdfSelector::Tx2Or3PartitionType { fsc_mode: 0, is_inter: 1, ctx: 0 }, 1)], TX_4X32, 19, false, 0), LumaTxPartition::Horz4);
    assert_eq!(read_part(&[do_p(8)], TX_4X32, 19, true, 0), LumaTxPartition::Horz);

    for (sym, (h4, w4)) in [(3, (0, 2)), (4, (2, 0)), (5, (0, 1)), (6, (1, 0))] {
        let part = read_part(&[do_p(1), (TileCdfSelector::TxPartitionType { fsc_mode: 0, is_inter: 1, ctx: 0, reduced: false }, sym)], TX_8X8, 3, false, 41);
        let geom = collect((0, 0), (2, 2), (2, 2), TX_8X8, part).unwrap_err();
        assert_eq!(geom, SelectableTransformRecordError::EmptyTransform { h4, w4 });
        assert!(matches!(
            selectable_transform_partition_error(geom, ByteOffset::new(41)),
            crate::error::DecodeError::MalformedSource { issue } if (issue.spec_section(), issue.offset()) == (Some("6.19.6.3"), Some(ByteOffset::new(41)))
        ));
    }
    assert!(matches!(selectable_symbol_read_error(ByteOffset::new(9), "5.20.5.11"), crate::error::DecodeError::MalformedSource { .. }));
}

#[test]
fn inter_luma_layouts_scan_order_edge_retention_and_exact_coverage() {
    let v5 = collect((0, 0), (8, 8), (8, 8), TX_32X32, LumaTxPartition::Vert5).unwrap();
    assert_eq!(v5.iter().map(|r| (r.row, r.col, r.rows, r.cols)).collect::<Vec<_>>(), [(0, 0, 4, 2), (4, 0, 4, 2), (0, 2, 8, 4), (0, 6, 4, 2), (4, 6, 4, 2)]);
    let edge = collect((256, 16), (32, 32), (270, 46), TX_64X64, LumaTxPartition::None).unwrap();
    assert_eq!(edge.iter().map(|r| (r.row, r.col, r.rows, r.cols, r.tx_size)).collect::<Vec<_>>(), [(256, 16, 16, 16, TX_64X64), (256, 32, 16, 16, TX_64X64)]);
    let kinds = [
        (LumaTxPartition::None, 4, 4), (LumaTxPartition::Split, 8, 8), (LumaTxPartition::Horz, 4, 8), (LumaTxPartition::Vert, 8, 4),
        (LumaTxPartition::Horz4, 4, 16), (LumaTxPartition::Vert4, 16, 4), (LumaTxPartition::Horz5, 8, 16), (LumaTxPartition::Vert5, 16, 8),
    ];
    for (tx, (&w, &h)) in TX_WIDTH.iter().zip(&TX_HEIGHT).enumerate() {
        let (eh, ew) = (h as usize / MI_SIZE, w as usize / MI_SIZE);
        for (part, min_w, min_h) in kinds {
            let valid = w >= min_w && h >= min_h;
            for rows in 1..=eh {
                for cols in 1..=ew {
                    let Ok(recs) = collect((8, 24), (eh, ew), (8 + rows, 24 + cols), tx, part) else { assert!(!valid); continue; };
                    assert!(valid && recs.is_sorted_by_key(|r| if part == LumaTxPartition::Vert5 { (r.col, r.row) } else { (r.row, r.col) }));
                    let mut covered = [[false; 16]; 16];
                    for r in &recs {
                        let (rr, cc) = (r.row - 8, r.col - 24);
                        assert!(rr < rows && cc < cols && (r.rows, r.cols) == (TX_HEIGHT[r.tx_size] as usize / MI_SIZE, TX_WIDTH[r.tx_size] as usize / MI_SIZE));
                        for row in &mut covered[rr..(rr + r.rows).min(rows)] {
                            for cell in &mut row[cc..(cc + r.cols).min(cols)] { assert!(!std::mem::replace(cell, true)); }
                        }
                    }
                    assert!(covered[..rows].iter().all(|r| r[..cols].iter().all(|&v| v)));
                }
            }
        }
    }
}

#[test]
fn tx_skip_and_cdef_skip_grids_reuse_clamp_and_reject_conflicts() {
    let lookup = |g: &super::super::WienerNsLrTxSkipGrid, row, col| g.lookup(WienerNsLrTxSkipLookup { row, col }).unwrap();
    let large = derive_wienerns_lr_tx_skip_grid_reusing(2, 3, &[rec(0, 0, 2, 3, true, true)], vec![7]).unwrap();
    assert_eq!(lookup(&large, 1, 2), 1);
    let vals = large.into_values();
    let cap = vals.capacity();
    assert!(cap >= 6);
    let small = derive_wienerns_lr_tx_skip_grid_reusing(1, 1, &[rec(0, 0, 1, 1, false, false)], vals).unwrap();
    assert_eq!((lookup(&small, 0, 0), small.into_values().capacity()), (0, cap));

    let retention = |rows, cols, records: &[_]| derive_wienerns_lr_tx_skip_grid_reusing(rows, cols, records, Vec::new());
    let ret = retention(1, 2, &[rec(0, 0, 1, 1, true, false), rec(0, 1, 1, 1, false, false)]).unwrap();
    assert_eq!((lookup(&ret, 0, 0), lookup(&ret, 0, 1)), (1, 0));

    let be = crate::test_support::test_backend();
    let cdef = |rows, cols, records: &[WienerNsLrTxSkipTransformRecord]| derive_cdef_skip_grid(be, rows, cols, records, Vec::new(), None).map(|p| p.0);
    let both = |rows, cols, records: &[WienerNsLrTxSkipTransformRecord]| derive_cdef_skip_grid(be, rows, cols, records, Vec::new(), Some(vec![7]));
    let mixed = [rec(0, 0, 1, 2, true, false), rec(0, 2, 1, 1, false, true), rec(1, 0, 1, 3, false, true)];
    assert_eq!(cdef(2, 3, &mixed).unwrap(), crate::filters::cdef::CdefSkipGrid::from_8x8(2, 3, vec![0, 0]).unwrap());
    let over = [rec(0, 0, 2, 2, true, false), rec(2, 0, 3, 2, false, true)];
    assert_eq!(cdef(3, 2, &over).unwrap(), crate::filters::cdef::CdefSkipGrid::from_8x8(3, 2, vec![1, 0]).unwrap());

    let empty_only = [rec(0, 0, 1, 2, false, true)];
    assert_eq!(cdef(1, 2, &empty_only).unwrap(), crate::filters::cdef::CdefSkipGrid::from_8x8(1, 2, vec![0]).unwrap());
    let lr_e = retention(1, 2, &empty_only).unwrap();
    assert_eq!((lookup(&lr_e, 0, 0), lookup(&lr_e, 0, 1)), (1, 1));

    let bot = retention(4, 1, &[rec(0, 0, 2, 1, true, true), rec(2, 0, 4, 1, false, false)]).unwrap();
    assert_eq!((0..4).map(|r| lookup(&bot, r, 0)).collect::<Vec<_>>(), [1, 1, 0, 0]);
    let right = retention(1, 2, &[rec(0, 0, 1, 4, true, true)]).unwrap();
    assert_eq!((lookup(&right, 0, 0), lookup(&right, 0, 1)), (1, 1));

    let conflict = [rec(0, 0, 1, 2, true, false), rec(0, 1, 1, 1, false, false)];
    assert!(matches!(cdef(1, 2, &conflict).unwrap_err(), ReconError::InvalidBounds { context: "LrTxSkip conflicting transform records" }));
    assert!(matches!(retention(1, 2, &conflict).unwrap_err(), ReconError::InvalidBounds { context: "LrTxSkip conflicting transform records" }));
    assert!(matches!(retention(4, 1, &[rec(4, 0, 1, 1, true, true)]).unwrap_err(), ReconError::InvalidBounds { context: "LrTxSkip transform record bounds" }));

    for (r, c, cases) in [(2, 3, &mixed[..]), (3, 2, &over), (1, 2, &empty_only)] {
        let (grid, lr) = both(r, c, cases).unwrap();
        assert_eq!(grid, cdef(r, c, cases).unwrap());
        assert_eq!(lr.unwrap(), retention(r, c, cases).unwrap());
    }
    for (skip, empty) in [(true, false), (false, false), (false, true)] {
        let cases = [rec(0, 0, 1, 2, false, true), rec(0, 1, 1, 1, skip, empty)];
        assert_eq!(both(1, 2, &cases).is_ok(), !skip && empty);
    }
    assert!(both(1, 3, &empty_only).is_err());
    assert!(both(1, 2, &[rec(0, 0, 0, 2, true, true)]).is_err());

    let split = collect((0, 0), (8, 8), (8, 8), TX_32X32, LumaTxPartition::Split).unwrap();
    let skip_recs: Vec<_> = split.iter().enumerate().map(|(i, r)| rec(r.row as u16, r.col as u16, r.rows as u8, r.cols as u8, false, i != 0)).collect();
    let grid = retention(8, 8, &skip_recs).unwrap();
    assert_eq!((0..8).map(|r| lookup(&grid, r, 0)).collect::<Vec<_>>(), [0, 0, 0, 0, 1, 1, 1, 1]);
}

#[test]
fn skip_grid_simd_helpers_match_scalar_oracle() {
    let lens = [0usize, 1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 31, 32, 33, 65, 256];
    for backend in crate::test_support::test_backends() {
        for &len in &lens {
            for pat in 0u8..4 {
                let src: Vec<u8> = (0..len).map(|i| match pat {
                    0 => i as u8,
                    1 => if i & 1 == 0 { 0 } else { u8::MAX },
                    2 => if i & 1 == 0 { 0x55 } else { 0xAA },
                    _ => [0, 1, 2, 0x54, 0xAA, 0xFF][i % 6],
                }).collect();
                let (mut clamped, mut mask) = (src.clone(), src.clone());
                super::super::clamp_skip_grid_ones(backend, &mut clamped);
                super::super::finalize_cdef_skip_mask(backend, &mut mask);
                assert_eq!(clamped, src.iter().map(|&v| v.min(1)).collect::<Vec<_>>(), "clamp len={len} pat={pat}");
                assert_eq!(mask, src.iter().map(|&v| u8::from((v & 0x55) == 0)).collect::<Vec<_>>(), "mask len={len} pat={pat}");
            }
        }
    }
}
}
