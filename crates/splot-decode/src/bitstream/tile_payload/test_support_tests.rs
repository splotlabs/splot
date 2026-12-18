// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Shared tile-payload test helpers.

use super::cdf::{FrameCdfSubset, TileCdfSelector, TileCdfSubset};
use crate::test_support::symbol_encoder::{SymbolEncoder, SymbolEncoderConfig};
use splot_core::span::ByteOffset;
use splot_core::symbol::{CdfUpdateMode, Symbol, SymbolDecoder, SymbolDecoderConfig};

pub(crate) fn encode_symbol_sequence(sequence: &[(TileCdfSelector, u8)]) -> Vec<u8> {
    encode_symbol_sequence_with_mode(sequence, CdfUpdateMode::Disabled, |_, _| {}).0
}

pub(crate) fn encode_symbol_sequence_with_tail(
    sequence: &[(TileCdfSelector, u8)],
    tail: impl FnOnce(&mut TileCdfSubset, &mut SymbolEncoder),
) -> (Vec<u8>, TileCdfSubset) {
    encode_symbol_sequence_with_mode(sequence, CdfUpdateMode::Enabled, tail)
}

fn encode_symbol_sequence_with_mode(
    sequence: &[(TileCdfSelector, u8)],
    mode: CdfUpdateMode,
    tail: impl FnOnce(&mut TileCdfSubset, &mut SymbolEncoder),
) -> (Vec<u8>, TileCdfSubset) {
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    let cfg = SymbolEncoderConfig::new().with_cdf_update_mode(mode);
    let mut enc = SymbolEncoder::with_config(cfg);
    for &(sel, val) in sequence {
        write_symbol(&mut tile, &mut enc, sel, val);
    }
    tail(&mut tile, &mut enc);
    (enc.finish().unwrap().into_bytes(), tile)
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
