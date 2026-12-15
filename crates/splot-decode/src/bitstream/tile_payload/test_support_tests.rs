// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Shared tile-payload test helpers.

use super::cdf::{FrameCdfSubset, TileCdfSelector, TileCdfSubset};
use crate::test_support::symbol_encoder::{SymbolEncoder, SymbolEncoderConfig};
use splot_core::span::ByteOffset;
use splot_core::symbol::{CdfUpdateMode, Symbol, SymbolDecoder, SymbolDecoderConfig};

pub(crate) fn encode_symbol_sequence(sequence: &[(TileCdfSelector, u8)]) -> Vec<u8> {
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    let cfg = SymbolEncoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Disabled);
    let mut enc = SymbolEncoder::with_config(cfg);
    for &(sel, val) in sequence {
        write_symbol(&mut tile, &mut enc, sel, val);
    }
    enc.finish().unwrap().into_bytes()
}

pub(crate) fn symbol_decoder(p: &[u8], base: ByteOffset, mode: CdfUpdateMode) -> SymbolDecoder<'_> {
    let cfg = SymbolDecoderConfig::new().with_cdf_update_mode(mode);
    SymbolDecoder::with_base_and_config(p, base, cfg).unwrap()
}

pub(crate) fn write_symbol(
    tile: &mut TileCdfSubset,
    enc: &mut SymbolEncoder,
    sel: TileCdfSelector,
    sym: u8,
) {
    tile.with_row_mut(sel, |r| enc.write_symbol_u16(r, Symbol::new(sym)))
        .unwrap()
        .unwrap();
}

pub(crate) fn try_write_symbol(
    tile: &mut TileCdfSubset,
    enc: &mut SymbolEncoder,
    sel: TileCdfSelector,
    sym: u8,
) -> Result<(), Box<dyn std::error::Error>> {
    tile.with_row_mut(sel, |r| enc.write_symbol_u16(r, Symbol::new(sym)))??;
    Ok(())
}
