// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::span::ByteOffset;
use splot_core::symbol::{CdfUpdateMode, SymbolDecoder, SymbolDecoderConfig};
use splot_recon::ReconError;

use super::super::{
    WienerNsLrTxSkipLookup, derive_cdef_skip_grid, derive_wienerns_lr_tx_skip_grid_retention,
    derive_wienerns_lr_tx_skip_grid_reusing,
};
use super::*;
use crate::bitstream::tile_payload::{encode_symbol_sequence, make_test_work_unit};

const TX_8X8: usize = 1;
const TX_16X16: usize = 2;
const TX_32X32: usize = 3;
const TX_64X64: usize = 4;
const TX_4X32: usize = 19;

fn rec(
    row: u16,
    col: u16,
    rows: u8,
    cols: u8,
    skip_flag: bool,
    empty: bool,
) -> WienerNsLrTxSkipTransformRecord {
    WienerNsLrTxSkipTransformRecord {
        row,
        col,
        rows,
        cols,
        skip_flag,
        empty,
    }
}

fn collect(
    (row, col): (usize, usize),
    (rh, rw): (usize, usize),
    (rows, cols): (usize, usize),
    tx: usize,
    part: LumaTxPartition,
) -> std::result::Result<Vec<SelectableLumaTxRecord>, SelectableTransformRecordError> {
    let end = ((row + rh).min(rows), (col + rw).min(cols));
    Ok(inter_luma_transforms((row, col), end, tx, part)?.collect())
}

fn read_part(
    seq: &[(TileCdfSelector, u8)],
    tx: usize,
    group: usize,
    reduced: bool,
    offset: u64,
) -> LumaTxPartition {
    let payload = encode_symbol_sequence(seq);
    let mut wu = make_test_work_unit(&payload, CdfUpdateMode::Disabled);
    let mut syms = SymbolDecoder::with_base_and_config(
        &payload,
        ByteOffset::new(offset),
        SymbolDecoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Disabled),
    )
    .unwrap();
    let part = read_tx_partition_symbols(
        &mut wu,
        &mut syms,
        tx,
        group,
        0,
        reduced,
        ByteOffset::new(offset),
    )
    .unwrap();
    syms.exit_symbol().unwrap();
    part
}

#[test]
fn tx_partition_symbols_and_error_mapping() {
    for reduced in [false, true] {
        assert_eq!(
            read_part(
                &[
                    (
                        TileCdfSelector::TxDoPartition {
                            fsc_mode: 0,
                            is_inter: 1,
                            txfm_split_group: 3
                        },
                        1
                    ),
                    (
                        TileCdfSelector::TxPartitionType {
                            fsc_mode: 0,
                            is_inter: 1,
                            ctx: 3,
                            reduced
                        },
                        3
                    ),
                ],
                TX_16X16,
                6,
                reduced,
                0,
            ),
            LumaTxPartition::Horz4
        );
    }
    let do_part = (
        TileCdfSelector::TxDoPartition {
            fsc_mode: 0,
            is_inter: 1,
            txfm_split_group: 8,
        },
        1,
    );
    assert_eq!(
        read_part(
            &[
                do_part,
                (
                    TileCdfSelector::Tx2Or3PartitionType {
                        fsc_mode: 0,
                        is_inter: 1,
                        ctx: 0
                    },
                    1
                )
            ],
            TX_4X32,
            19,
            false,
            0,
        ),
        LumaTxPartition::Horz4
    );
    assert_eq!(
        read_part(&[do_part], TX_4X32, 19, true, 0),
        LumaTxPartition::Horz
    );

    for (sym, (h4, w4)) in [(3, (0, 2)), (4, (2, 0)), (5, (0, 1)), (6, (1, 0))] {
        let part = read_part(
            &[
                (
                    TileCdfSelector::TxDoPartition {
                        fsc_mode: 0,
                        is_inter: 1,
                        txfm_split_group: 1,
                    },
                    1,
                ),
                (
                    TileCdfSelector::TxPartitionType {
                        fsc_mode: 0,
                        is_inter: 1,
                        ctx: 0,
                        reduced: false,
                    },
                    sym,
                ),
            ],
            TX_8X8,
            3,
            false,
            41,
        );
        let geom = collect((0, 0), (2, 2), (2, 2), TX_8X8, part).unwrap_err();
        assert_eq!(
            geom,
            SelectableTransformRecordError::EmptyTransform { h4, w4 }
        );
        match selectable_transform_partition_error(geom, ByteOffset::new(41)) {
            crate::error::DecodeError::MalformedSource { issue } => {
                assert_eq!(
                    (issue.spec_section(), issue.offset()),
                    (Some("6.19.6.3"), Some(ByteOffset::new(41)))
                );
            }
            other => panic!("unexpected decode error: {other:?}"),
        }
    }
    assert!(matches!(
        selectable_symbol_read_error(ByteOffset::new(9), "5.20.5.11"),
        crate::error::DecodeError::MalformedSource { .. }
    ));
}

#[test]
fn inter_luma_layouts_scan_order_edge_retention_and_exact_coverage() {
    let v5 = collect((0, 0), (8, 8), (8, 8), TX_32X32, LumaTxPartition::Vert5).unwrap();
    assert_eq!(
        v5.iter()
            .map(|r| (r.row, r.col, r.rows, r.cols))
            .collect::<Vec<_>>(),
        [
            (0, 0, 4, 2),
            (4, 0, 4, 2),
            (0, 2, 8, 4),
            (0, 6, 4, 2),
            (4, 6, 4, 2)
        ]
    );
    let edge = collect(
        (256, 16),
        (32, 32),
        (270, 46),
        TX_64X64,
        LumaTxPartition::None,
    )
    .unwrap();
    assert_eq!(
        edge.iter()
            .map(|r| (r.row, r.col, r.rows, r.cols, r.tx_size))
            .collect::<Vec<_>>(),
        [(256, 16, 16, 16, TX_64X64), (256, 32, 16, 16, TX_64X64)]
    );
    let kinds = [
        (LumaTxPartition::None, 4, 4),
        (LumaTxPartition::Split, 8, 8),
        (LumaTxPartition::Horz, 4, 8),
        (LumaTxPartition::Vert, 8, 4),
        (LumaTxPartition::Horz4, 4, 16),
        (LumaTxPartition::Vert4, 16, 4),
        (LumaTxPartition::Horz5, 8, 16),
        (LumaTxPartition::Vert5, 16, 8),
    ];
    for (tx, (&w, &h)) in TX_WIDTH.iter().zip(&TX_HEIGHT).enumerate() {
        let (eh, ew) = (h as usize / MI_SIZE, w as usize / MI_SIZE);
        for (part, min_w, min_h) in kinds {
            let valid = w >= min_w && h >= min_h;
            for rows in 1..=eh {
                for cols in 1..=ew {
                    let Ok(recs) = collect((8, 24), (eh, ew), (8 + rows, 24 + cols), tx, part)
                    else {
                        assert!(!valid);
                        continue;
                    };
                    assert!(valid);
                    assert!(
                        recs.is_sorted_by_key(|r| if part == LumaTxPartition::Vert5 {
                            (r.col, r.row)
                        } else {
                            (r.row, r.col)
                        })
                    );
                    let mut covered = [[false; 16]; 16];
                    for r in &recs {
                        let (rr, cc) = (r.row - 8, r.col - 24);
                        assert!(rr < rows && cc < cols);
                        assert_eq!(
                            (r.rows, r.cols),
                            (
                                TX_HEIGHT[r.tx_size] as usize / MI_SIZE,
                                TX_WIDTH[r.tx_size] as usize / MI_SIZE
                            )
                        );
                        for row in &mut covered[rr..(rr + r.rows).min(rows)] {
                            for cell in &mut row[cc..(cc + r.cols).min(cols)] {
                                assert!(!std::mem::replace(cell, true));
                            }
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
    let lookup = |g: &super::super::WienerNsLrTxSkipGrid, row, col| {
        g.lookup(WienerNsLrTxSkipLookup { row, col }).unwrap()
    };
    let large =
        derive_wienerns_lr_tx_skip_grid_reusing(2, 3, &[rec(0, 0, 2, 3, true, true)], vec![7])
            .unwrap();
    assert_eq!(lookup(&large, 1, 2), 1);
    let vals = large.into_values();
    let cap = vals.capacity();
    assert!(cap >= 6);
    let small =
        derive_wienerns_lr_tx_skip_grid_reusing(1, 1, &[rec(0, 0, 1, 1, false, false)], vals)
            .unwrap();
    assert_eq!(
        (lookup(&small, 0, 0), small.into_values().capacity()),
        (0, cap)
    );

    let ret = derive_wienerns_lr_tx_skip_grid_retention(
        1,
        2,
        &[rec(0, 0, 1, 1, true, false), rec(0, 1, 1, 1, false, false)],
    )
    .unwrap();
    assert_eq!((lookup(&ret, 0, 0), lookup(&ret, 0, 1)), (1, 0));

    let mixed = [
        rec(0, 0, 1, 2, true, false),
        rec(0, 2, 1, 1, false, true),
        rec(1, 0, 1, 3, false, true),
    ];
    assert_eq!(
        derive_cdef_skip_grid(2, 3, &mixed, Vec::new()).unwrap(),
        crate::filters::cdef::CdefSkipGrid::new(2, 3, vec![1, 1, 0, 0, 0, 0]).unwrap()
    );
    let over = [rec(0, 0, 2, 2, true, false), rec(2, 0, 3, 2, false, true)];
    assert_eq!(
        derive_cdef_skip_grid(3, 2, &over, Vec::new()).unwrap(),
        crate::filters::cdef::CdefSkipGrid::new(3, 2, vec![1, 1, 1, 1, 0, 0]).unwrap()
    );

    let empty_only = [rec(0, 0, 1, 2, false, true)];
    assert_eq!(
        derive_cdef_skip_grid(1, 2, &empty_only, Vec::new()).unwrap(),
        crate::filters::cdef::CdefSkipGrid::new(1, 2, vec![0, 0]).unwrap()
    );
    let lr_e = derive_wienerns_lr_tx_skip_grid_retention(1, 2, &empty_only).unwrap();
    assert_eq!((lookup(&lr_e, 0, 0), lookup(&lr_e, 0, 1)), (1, 1));

    let bot = derive_wienerns_lr_tx_skip_grid_retention(
        4,
        1,
        &[rec(0, 0, 2, 1, true, true), rec(2, 0, 4, 1, false, false)],
    )
    .unwrap();
    assert_eq!(
        (0..4).map(|r| lookup(&bot, r, 0)).collect::<Vec<_>>(),
        [1, 1, 0, 0]
    );
    let right =
        derive_wienerns_lr_tx_skip_grid_retention(1, 2, &[rec(0, 0, 1, 4, true, true)]).unwrap();
    assert_eq!((lookup(&right, 0, 0), lookup(&right, 0, 1)), (1, 1));

    let conflict = [rec(0, 0, 1, 2, true, false), rec(0, 1, 1, 1, false, false)];
    assert!(matches!(
        derive_cdef_skip_grid(1, 2, &conflict, Vec::new()).unwrap_err(),
        ReconError::InvalidBounds {
            context: "LrTxSkip conflicting transform records"
        }
    ));
    assert!(matches!(
        derive_wienerns_lr_tx_skip_grid_retention(1, 2, &conflict).unwrap_err(),
        ReconError::InvalidBounds {
            context: "LrTxSkip conflicting transform records"
        }
    ));
    assert!(matches!(
        derive_wienerns_lr_tx_skip_grid_retention(4, 1, &[rec(4, 0, 1, 1, true, true)])
            .unwrap_err(),
        ReconError::InvalidBounds {
            context: "LrTxSkip transform record bounds"
        }
    ));

    let split = collect((0, 0), (8, 8), (8, 8), TX_32X32, LumaTxPartition::Split).unwrap();
    let skip_recs: Vec<_> = split
        .iter()
        .enumerate()
        .map(|(i, r)| {
            rec(
                r.row as u16,
                r.col as u16,
                r.rows as u8,
                r.cols as u8,
                false,
                i != 0,
            )
        })
        .collect();
    let grid = derive_wienerns_lr_tx_skip_grid_retention(8, 8, &skip_recs).unwrap();
    assert_eq!(
        (0..8).map(|r| lookup(&grid, r, 0)).collect::<Vec<_>>(),
        [0, 0, 0, 0, 1, 1, 1, 1]
    );
}
