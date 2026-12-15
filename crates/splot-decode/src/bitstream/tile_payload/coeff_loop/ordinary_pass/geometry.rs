// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::symbol::SymbolDecoder;
use splot_core::tables::conversion::{MODE_TO_ANGLE, MODE_TO_TXFM, TX_HEIGHT, TX_WIDTH};

use crate::bitstream::tile_payload::general_intra_residual::wide_angle_mapping;

use super::super::super::cdf::block_read::BlockSymbolTraceReadError;
use super::super::super::cdf::{TileCdfSelector, TileCdfSubset};
use super::CoeffOrdinaryBranchError as E;

const DCT_DCT: usize = 0;
const IDTX: usize = 9;
const TX_4X4: usize = 0;
const V_PRED: usize = 1;
const D67_PRED: usize = 8;
const TX_TYPES: usize = 16;
const ANGLE_STEP: i32 = 3;

/// Sets 0..=8 bitmask per `TxType` (0..16); intra set 6 repeats set 5.
const TX_TYPE_IN_SET: [u16; 9] = [
    0x0001, 0x0813, 0x0425, 0x5E13, 0xAE25, 0xFFFF, 0x0FFF, 0x0201, 0x0E01,
];

pub_structs! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct CoeffOrdinaryBranchModeToTxfmBaseConfig {
        pub(crate) tx_set: usize, pub(crate) uv_mode: usize, pub(crate) angle_delta_uv: i32,
        pub(crate) luma_tx_type: usize, pub(crate) chroma_inter_tx_type: usize,
        pub(crate) enable_chroma_dctonly: bool, pub(crate) parity_hiding: bool, pub(crate) use_tcq: bool,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct CoeffOrdinaryBranchTxSetBaseConfig {
        pub(crate) enable_chroma_dctonly: bool, pub(crate) uv_mode: usize, pub(crate) angle_delta_uv: i32,
        pub(crate) luma_tx_type: usize, pub(crate) chroma_inter_tx_type: usize,
        pub(crate) parity_hiding: bool, pub(crate) use_tcq: bool,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct CoeffOrdinaryTxSizeGeometryConfig { pub(crate) plane: usize, pub(crate) tx_size: usize }
}

pub(crate) fn read_lossless_inter_plane_tx_type(
    cdfs: &mut TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
    tx_size: usize,
) -> Result<usize, BlockSymbolTraceReadError> {
    if tx_size != TX_4X4 {
        return Ok(IDTX);
    }
    let sym = cdfs
        .read_block_symbol_trace(TileCdfSelector::LosslessInterTxType, symbols)?
        .get();
    Ok(if sym == 0 { DCT_DCT } else { IDTX })
}

pub(crate) fn lossless_plane_tx_type(
    geom: CoeffOrdinaryTxSizeGeometryConfig,
    is_inter: bool,
    cfg: CoeffOrdinaryBranchTxSetBaseConfig,
) -> usize {
    if is_inter && geom.plane > 0 {
        cfg.chroma_inter_tx_type
    } else if cfg.luma_tx_type == IDTX && (geom.plane == 0 || !is_inter) {
        IDTX
    } else {
        DCT_DCT
    }
}

#[inline]
pub(crate) fn resolve_mode_to_txfm_plane_tx_type(
    geom: CoeffOrdinaryTxSizeGeometryConfig,
    is_inter: bool,
    cfg: CoeffOrdinaryBranchModeToTxfmBaseConfig,
) -> Result<usize, E> {
    if geom.plane == 0 {
        return if cfg.luma_tx_type < TX_TYPES {
            Ok(cfg.luma_tx_type)
        } else {
            Err(E::InvalidLumaTxType {
                tx_type: cfg.luma_tx_type,
            })
        };
    }
    if cfg.enable_chroma_dctonly {
        return Ok(DCT_DCT);
    }
    if is_inter {
        if cfg.chroma_inter_tx_type >= TX_TYPES {
            return Err(E::InvalidChromaInterTxType {
                tx_type: cfg.chroma_inter_tx_type,
            });
        }
        let &mask = TX_TYPE_IN_SET
            .get(cfg.tx_set)
            .ok_or(E::InvalidInterTransformSet { tx_set: cfg.tx_set })?;
        return Ok(if (mask >> cfg.chroma_inter_tx_type) & 1 != 0 {
            cfg.chroma_inter_tx_type
        } else {
            DCT_DCT
        });
    }
    let uv_mode = if (V_PRED..=D67_PRED).contains(&cfg.uv_mode) {
        directional_uv_mode(geom, cfg)?
    } else {
        cfg.uv_mode
    };
    let &raw = MODE_TO_TXFM
        .get(uv_mode)
        .ok_or(E::InvalidUvMode { uv_mode })?;
    let tx_type = usize::try_from(raw).map_err(|_| E::InvalidModeToTxfmTableValue {
        uv_mode,
        value: raw,
    })?;
    if cfg.tx_set > 6 {
        return Err(E::InvalidIntraTransformSet { tx_set: cfg.tx_set });
    }
    if tx_type >= TX_TYPES {
        return Err(E::InvalidModeToTxfmTableValue {
            uv_mode,
            value: tx_type as i32,
        });
    }
    Ok(if (TX_TYPE_IN_SET[cfg.tx_set.min(5)] >> tx_type) & 1 != 0 {
        tx_type
    } else {
        DCT_DCT
    })
}

#[inline]
fn directional_uv_mode(
    geom: CoeffOrdinaryTxSizeGeometryConfig,
    cfg: CoeffOrdinaryBranchModeToTxfmBaseConfig,
) -> Result<usize, E> {
    let &base_angle = MODE_TO_ANGLE.get(cfg.uv_mode).ok_or(E::InvalidUvMode {
        uv_mode: cfg.uv_mode,
    })?;
    let p_angle = cfg
        .angle_delta_uv
        .checked_mul(ANGLE_STEP)
        .and_then(|d| base_angle.checked_add(d))
        .ok_or(E::DirectionalAngleOverflow {
            uv_mode: cfg.uv_mode,
            angle_delta_uv: cfg.angle_delta_uv,
        })?;
    let tx_w = tx_table_val(
        "Tx_Width",
        geom.tx_size,
        TX_WIDTH.get(geom.tx_size).copied(),
    )?;
    let tx_h = tx_table_val(
        "Tx_Height",
        geom.tx_size,
        TX_HEIGHT.get(geom.tx_size).copied(),
    )?;
    Ok(wide_angle_mapping(cfg.uv_mode, tx_w, tx_h, p_angle))
}

fn tx_table_val(table: &'static str, tx_size: usize, val: Option<i32>) -> Result<usize, E> {
    let value = val.ok_or(E::InvalidTransformSize { tx_size })?;
    usize::try_from(value).map_err(|_| E::InvalidTransformSizeTableValue {
        table,
        tx_size,
        value,
    })
}
