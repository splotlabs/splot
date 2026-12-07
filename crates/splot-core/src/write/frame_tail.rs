// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 frame-header **intra-tail** writers (`ENC-BITSTREAM-WRITER`) — the inverses of the
//! § 5.18.8.1 / § 5.18.10.1 / § 5.18.2 intra-tail parsers in [`crate::headers::frame`]:

use crate::headers::frame::{FilmGrainConfig, FrameHeaderTail, FrameTailInput, TxMode};
use crate::write::bit_writer::BitWriter;
use crate::write::error::{WriteError, WriteResult};

const FGM_ID_MAX_PLUS_1: u8 = 8;
const REDUCED_TX_SET_MAX_PLUS_1: u8 = 4;

/// Writes `read_tx_mode()` (AV2 v1.0.0 § 5.18.8.1,
/// `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-8-1`), the inverse of
/// [`crate::headers::frame::read_tx_mode`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_tx_mode(
    writer: &mut BitWriter,
    tx_mode: TxMode,
    coded_lossless: bool,
) -> WriteResult<()> {
    if coded_lossless {
        if tx_mode != TxMode::Only4x4 {
            return Err(WriteError::NonCanonicalFrameHeader { what: "tx_mode" });
        }
        return Ok(());
    }
    let bit = match tx_mode {
        TxMode::Largest => 0,
        TxMode::Select => 1,
        TxMode::Only4x4 => {
            return Err(WriteError::NonCanonicalFrameHeader { what: "tx_mode" });
        }
    };
    writer.write_bit(bit)
}

/// Writes `film_grain_config()` (AV2 v1.0.0 § 5.18.10.1,
/// `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-10-1`), the inverse of
/// [`crate::headers::frame::parse_film_grain_config`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_film_grain_config(
    writer: &mut BitWriter,
    fg: &FilmGrainConfig,
    input: &FrameTailInput,
) -> WriteResult<()> {
    check_film_grain_encodable(*fg, *input)?;

    let grain_gated_off = !input.film_grain_params_present
        || (!input.immediate_output_frame && !input.implicit_output_frame);
    if !grain_gated_off && !input.single_picture_header_flag {
        writer.write_flag(fg.apply_grain)?;
    }

    if fg.apply_grain {
        if let Some(fgm_id) = fg.fgm_id {
            writer.write_bits_u8(fgm_id, 3)?;
        }
        if let Some(grain_seed) = fg.grain_seed {
            writer.write_bits(u32::from(grain_seed), 16)?;
        }
    }
    Ok(())
}

fn check_film_grain_encodable(fg: FilmGrainConfig, input: FrameTailInput) -> WriteResult<()> {
    let grain_gated_off = !input.film_grain_params_present
        || (!input.immediate_output_frame && !input.implicit_output_frame);
    if grain_gated_off {
        if fg.apply_grain {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "film_grain_apply_grain",
            });
        }
    } else if input.single_picture_header_flag && !fg.apply_grain {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "film_grain_apply_grain",
        });
    }

    if fg.apply_grain {
        let Some(fgm_id) = fg.fgm_id else {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "film_grain_fields",
            });
        };
        if fg.grain_seed.is_none() {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "film_grain_fields",
            });
        }
        if fgm_id >= FGM_ID_MAX_PLUS_1 {
            return Err(WriteError::NonCanonicalFrameHeader {
                what: "film_grain_fgm_id",
            });
        }
    } else if fg.fgm_id.is_some() || fg.grain_seed.is_some() {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "film_grain_fields",
        });
    }
    Ok(())
}

/// Writes the § 5.18.2 intra tail (AV2 v1.0.0 § 5.18.2,
/// `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-18-2`), the inverse of
/// [`crate::headers::frame::parse_intra_tail`]: `read_tx_mode()`, the no-bit intra inferences,
/// `reduced_tx_set` `f(2)`, and `film_grain_config()`.
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_intra_tail(
    writer: &mut BitWriter,
    tail: &FrameHeaderTail,
    input: &FrameTailInput,
) -> WriteResult<()> {
    check_intra_tail_encodable(tail, *input)?;

    write_tx_mode(writer, tail.tx_mode, input.coded_lossless)?;
    writer.write_bits_u8(tail.reduced_tx_set, 2)?;
    write_film_grain_config(writer, &tail.film_grain, input)?;
    Ok(())
}

fn check_intra_tail_encodable(tail: &FrameHeaderTail, input: FrameTailInput) -> WriteResult<()> {
    if tail.reference_select
        || tail.skip_mode_present
        || tail.allow_bawp
        || tail.allow_warpmv_mode
        || tail.use_global_motion
    {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "intra_tail_inference",
        });
    }
    if tail.reduced_tx_set >= REDUCED_TX_SET_MAX_PLUS_1 {
        return Err(WriteError::NonCanonicalFrameHeader {
            what: "reduced_tx_set",
        });
    }
    if input.coded_lossless && tail.tx_mode != TxMode::Only4x4 {
        return Err(WriteError::NonCanonicalFrameHeader { what: "tx_mode" });
    }
    if !input.coded_lossless && tail.tx_mode == TxMode::Only4x4 {
        return Err(WriteError::NonCanonicalFrameHeader { what: "tx_mode" });
    }
    check_film_grain_encodable(tail.film_grain, input)?;
    Ok(())
}

#[cfg(test)]
include!("frame_tail_tests.rs");
#[cfg(test)]
include!("frame_tail_proptests.rs");
