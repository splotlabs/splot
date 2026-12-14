// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Block adaptive weighted prediction syntax of a single-reference block (§ 5.20.7.6).

use super::*;

inter_structs! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)] pub struct BawpParseInput {
        pub allow_bawp: bool, pub reference_scaled: bool, pub frame_is_switch: bool, pub single_mode: u8,
        pub use_amvd: bool, pub n4w: usize, pub n4h: usize, pub has_chroma: bool, pub avail_up: bool, pub avail_left: bool,
    }
}

inter_fns! {
    /// Whether a single-reference block of `input` reads `use_bawp` (§ 5.20.7.6).
    pub const fn bawp_signal_allowed(input: BawpParseInput) -> bool => input.allow_bawp && !input.reference_scaled && !input.frame_is_switch && input.single_mode != SINGLE_MODE_GLOBALMV && input.n4w >= 2 && input.n4h >= 2;
    pub fn read_bawp_syntax(cdfs: &mut TileCdfSubset, symbols: &mut SymbolDecoder<'_>, input: BawpParseInput, tile_offset: ByteOffset) -> Result<BawpSyntax> => {
        if !bawp_signal_allowed(input) || read_row(symbols, cdfs.block_rows_mut().use_bawp()) == 0 {
            return Ok(BawpSyntax::default());
        }
        let list_index = explicit_bawp_context(input.single_mode, input.use_amvd);
        let mut read_flag = |cdfs: &mut TileCdfSubset, sel| -> Result<bool> { Ok(cdfs.read_block_symbol(sel, symbols).map_err(|e| symbol_read_error(e, tile_offset))? != 0) };
        let explicit = read_flag(cdfs, TileCdfSelector::ExplicitBawp { ctx: list_index })?;
        let explicit_scale_positive = if explicit { read_flag(cdfs, TileCdfSelector::ExplicitBawpScale)? } else { false };
        let chroma = if input.has_chroma { read_flag(cdfs, TileCdfSelector::UseBawpChroma)? } else { false };
        Ok(BawpSyntax { enabled: true, explicit, explicit_scale_positive, list_index: list_index as u8, ref_dist_gt4: false, chroma, avail_up: input.avail_up, avail_left: input.avail_left })
    };
    pub fn explicit_bawp_context(single_mode: u8, use_amvd: bool) -> usize => if single_mode == SINGLE_MODE_NEARMV { 0 } else if single_mode == SINGLE_MODE_NEWMV && use_amvd { 1 } else { 2 };
}
