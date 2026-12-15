// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 frame-header intra-tail writers (§ 5.18.8.1 / § 5.18.10.1 / § 5.18.2, `ENC-BITSTREAM-WRITER`).

use crate::write::guard::{WriteError, WriteResult, reject_fh};
use splot_core::headers::frame::{FilmGrainConfig, FrameHeaderTail, FrameTailInput, TxMode};
use splot_core::write::BitWriter;

const FGM_ID_MAX_PLUS_1: u8 = 8;
const REDUCED_TX_SET_MAX_PLUS_1: u8 = 4;

/// Writes `read_tx_mode()` (AV2 v1.0.0 § 5.18.8.1), the inverse of [`splot_core::headers::frame::read_tx_mode`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_tx_mode(
    writer: &mut BitWriter,
    tx_mode: TxMode,
    coded_lossless: bool,
) -> WriteResult<()> {
    if coded_lossless {
        return reject_fh(tx_mode != TxMode::Only4x4, "tx_mode");
    }
    match tx_mode {
        TxMode::Largest => writer.write_bit(0),
        TxMode::Select => writer.write_bit(1),
        _ => Err(WriteError::NonCanonicalFrameHeader { what: "tx_mode" }),
    }
}

/// Writes `film_grain_config()` (AV2 v1.0.0 § 5.18.10.1), the inverse of [`splot_core::headers::frame::parse_film_grain_config`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_film_grain_config(
    writer: &mut BitWriter,
    fg: &FilmGrainConfig,
    input: &FrameTailInput,
) -> WriteResult<()> {
    writer.draft(|w| {
        let gated_off = !input.film_grain_params_present
            || (!input.immediate_output_frame && !input.implicit_output_frame);
        if gated_off {
            reject_fh(fg.apply_grain, "film_grain_apply_grain")?;
        } else if input.single_picture_header_flag {
            reject_fh(!fg.apply_grain, "film_grain_apply_grain")?;
        } else {
            w.write_flag(fg.apply_grain)?;
        }
        if fg.apply_grain {
            let (Some(fgm_id), Some(grain_seed)) = (fg.fgm_id, fg.grain_seed) else {
                return Err(WriteError::NonCanonicalFrameHeader {
                    what: "film_grain_fields",
                });
            };
            reject_fh(fgm_id >= FGM_ID_MAX_PLUS_1, "film_grain_fgm_id")?;
            w.write_bits_u8(fgm_id, 3)?;
            w.write_bits(u32::from(grain_seed), 16)
        } else {
            reject_fh(
                fg.fgm_id.is_some() || fg.grain_seed.is_some(),
                "film_grain_fields",
            )
        }
    })
}

/// Writes the § 5.18.2 intra tail, the inverse of [`splot_core::headers::frame::parse_intra_tail`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_intra_tail(
    writer: &mut BitWriter,
    tail: &FrameHeaderTail,
    input: &FrameTailInput,
) -> WriteResult<()> {
    writer.draft(|w| {
        reject_fh(
            tail.reference_select
                || tail.skip_mode_present
                || tail.allow_bawp
                || tail.allow_warpmv_mode
                || tail.use_global_motion,
            "intra_tail_inference",
        )?;
        reject_fh(
            tail.reduced_tx_set >= REDUCED_TX_SET_MAX_PLUS_1,
            "reduced_tx_set",
        )?;
        write_tx_mode(w, tail.tx_mode, input.coded_lossless)?;
        w.write_bits_u8(tail.reduced_tx_set, 2)?;
        write_film_grain_config(w, &tail.film_grain, input)
    })
}

#[cfg(test)]
#[path = "frame_tail_proptests.rs"]
mod proptests;
#[cfg(test)]
#[path = "frame_tail_tests.rs"]
mod tests;
