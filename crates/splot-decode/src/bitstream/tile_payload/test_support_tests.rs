// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Shared tile-payload test helpers.

use crate::test_support::symbol_encoder::{SymbolEncoder, SymbolEncoderConfig};
use splot_core::span::ByteOffset;
use splot_core::symbol::{CdfUpdateMode, Symbol, SymbolDecoder, SymbolDecoderConfig};

use super::cdf::{FrameCdfSubset, TileCdfSelector, TileCdfSubset};

pub(crate) fn encode_symbol_sequence(sequence: &[(TileCdfSelector, u8)]) -> Vec<u8> {
    let mut tile = FrameCdfSubset::from_defaults().tile_copy();
    let mut encoder = SymbolEncoder::with_config(
        SymbolEncoderConfig::new().with_cdf_update_mode(CdfUpdateMode::Disabled),
    );
    for &(selector, value) in sequence {
        tile.with_row_mut(selector, |row| {
            encoder.write_symbol_u16(row, Symbol::new(value))
        })
        .unwrap()
        .unwrap();
    }
    encoder.finish().unwrap().into_bytes()
}

pub(crate) fn symbol_decoder(
    payload: &[u8],
    base: ByteOffset,
    mode: CdfUpdateMode,
) -> SymbolDecoder<'_> {
    SymbolDecoder::with_base_and_config(
        payload,
        base,
        SymbolDecoderConfig::new().with_cdf_update_mode(mode),
    )
    .unwrap()
}

pub(crate) fn write_symbol(
    tile: &mut TileCdfSubset,
    encoder: &mut SymbolEncoder,
    selector: TileCdfSelector,
    symbol: u8,
) {
    tile.with_row_mut(selector, |row| {
        encoder.write_symbol_u16(row, Symbol::new(symbol))
    })
    .unwrap()
    .unwrap();
}

pub(crate) fn try_write_symbol(
    tile: &mut TileCdfSubset,
    encoder: &mut SymbolEncoder,
    selector: TileCdfSelector,
    symbol: u8,
) -> Result<(), Box<dyn std::error::Error>> {
    tile.with_row_mut(selector, |row| {
        encoder.write_symbol_u16(row, Symbol::new(symbol))
    })??;
    Ok(())
}
