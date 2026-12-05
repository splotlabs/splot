// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Parse-backed `OBU_BRIDGE_FRAME` header builder and OBU serializer
//! (AV2 § 5.18.2, § 5.18.4.2, § 5.18.7.3, § 6.17.2).

use crate::bitio::BitReader;
use crate::headers::frame::encoder_inter_stream::{
    EncodedFrameHeader, ObuLayerScope, encode_header_only_obu, ref_scale_valid,
    write_refresh_frame_flags,
};
use crate::headers::frame::encoder_stream::{FrameFilmGrain, write_film_grain_config};
use crate::headers::frame::inter::ref_dims;
use crate::headers::frame::size::ceil_log2;
use crate::headers::frame::{
    CoreSeqView, EncoderHeaderError, FrameHeaderParseStatus, FrameReferenceStateView, FrameSize,
    init_core_from_prefix, parse_core_body_in_layers, parse_frame_header_prefix,
};
use crate::headers::sequence::MAX_REF_FRAMES;
use crate::headers::tile_group::RecordedFrameHeaderBits;
use crate::span::ByteOffset;
use crate::types::{EmbeddedLayerId, ObuType, TemporalLayerId};
use crate::write::{BitWriter, WriteError};

/// Frame-level parameters of [`build_bridge_frame_header`] (AV2 § 5.18.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BridgeFrameParams {
    /// Reference slot index (`bridge_frame_ref_idx`, `0..NumRefFrames`).
    pub ref_idx: u32,
    /// Explicit `refresh_frame_flags` when `Some(flags)`
    /// (`bridge_frame_overwrite_flag = 1`), or `None` for in-place refresh
    /// `1 << ref_idx` (`bridge_frame_overwrite_flag = 0`).
    pub overwrite_refresh_flags: Option<u32>,
    /// Target bridge dimensions (`bridge_frame_width_minus_1 + 1`,
    /// `bridge_frame_height_minus_1 + 1`, § 5.18.4.2).
    pub frame_size: FrameSize,
    /// Optional film grain configuration (`film_grain_config()`, § 5.18.10.1).
    /// Non-single-picture bridge frames are never output, so `Some(_)` is
    /// refused.
    pub film_grain: Option<FrameFilmGrain>,
    /// Layer placement `(obu_xlayer_id, obu_mlayer_id, obu_tlayer_id)`.
    pub layers: ObuLayerScope,
}

impl BridgeFrameParams {
    /// Bridge parameters updating `ref_idx` in place
    /// (`bridge_frame_overwrite_flag = 0`) to `frame_size` at the base layer.
    #[must_use]
    pub const fn in_place(ref_idx: u32, frame_size: FrameSize) -> Self {
        Self {
            ref_idx,
            overwrite_refresh_flags: None,
            frame_size,
            film_grain: None,
            layers: ObuLayerScope {
                xlayer: crate::types::ExtendedLayerId::BASE,
                mlayer: crate::types::EmbeddedLayerId::BASE,
                tlayer: crate::types::TemporalLayerId::BASE,
            },
        }
    }
}

/// Builds the `OBU_BRIDGE_FRAME` header (`frame_header(1)`, § 5.18.2) for
/// `params`, parsed back against `seq` and `refs` with exact bit consumption.
///
/// Emits `seq_header_id_in_frame_header` (`cur_mfh_id` is inferred `0`),
/// `bridge_frame_ref_idx`, `bridge_frame_overwrite_flag` (plus
/// `refresh_frame_flags` when `1`), `frame_size_with_bridge()` (§ 5.18.4.2),
/// zero-bit uniform `tile_info()` (§ 5.18.7.3), and zero-bit
/// `film_grain_config()` (§ 5.18.10.1), then parses the bits back to verify
/// completion and exact bit length.
///
/// # Errors
/// Returns [`EncoderHeaderError`] for a single-picture sequence, an invalid or
/// out-of-range `ref_idx`, zero/oversized/out-of-scale `frame_size` (§ 5.18.4.2,
/// § 6.17.2), invalid `overwrite_refresh_flags` (zero or out of range, § 6.17.2),
/// non-`None` `film_grain`, `xlayer > 30`, `mlayer > max_mlayer_id`,
/// `tlayer > max_tlayer_id`, reference-slot layer dependency violations
/// (`MLayerDependencyMap` / `TLayerDependencyMap`), or missing reference
/// quantizer state.
#[cold]
#[inline(never)]
pub fn build_bridge_frame_header(
    seq: &CoreSeqView,
    refs: &FrameReferenceStateView<'_>,
    params: &BridgeFrameParams,
) -> Result<EncodedFrameHeader, EncoderHeaderError> {
    if seq.single_picture_header_flag {
        return Err(EncoderHeaderError::SinglePictureView);
    }
    if params.layers.xlayer.get() > 30 {
        return Err(unsupported("extended layer id outside 0..=30"));
    }
    if params.layers.mlayer.get() > seq.max_mlayer_id {
        return Err(unsupported("embedded layer id exceeds max_mlayer_id"));
    }
    if params.layers.tlayer.get() > seq.max_tlayer_id {
        return Err(unsupported("temporal layer id exceeds max_tlayer_id"));
    }
    if seq.num_ref_frames == 0 || seq.num_ref_frames > MAX_REF_FRAMES as u32 {
        return Err(unsupported("num_ref_frames outside 1..=MAX_REF_FRAMES"));
    }
    if params.ref_idx >= seq.num_ref_frames {
        return Err(unsupported("bridge_frame_ref_idx out of range"));
    }
    let Some((ref_w, ref_h)) = ref_dims(refs, params.ref_idx) else {
        return Err(unsupported("invalid bridge reference slot"));
    };
    let ref_slot = params.ref_idx as usize;
    if let Some(&ref_mlayer) = refs.ref_mlayer_id.and_then(|layers| layers.get(ref_slot))
        && !seq
            .mlayer_dependency_map
            .depends_on(params.layers.mlayer, EmbeddedLayerId::from_bits(ref_mlayer))
    {
        return Err(unsupported(
            "bridge reference slot violates mlayer_dependency_map",
        ));
    }
    if let Some(&ref_tlayer) = refs.ref_tlayer_id.and_then(|layers| layers.get(ref_slot))
        && !seq.tlayer_dependency_map.depends_on(
            params.layers.mlayer,
            params.layers.tlayer,
            TemporalLayerId::from_bits(ref_tlayer),
        )
    {
        return Err(unsupported(
            "bridge reference slot violates tlayer_dependency_map",
        ));
    }
    let size = params.frame_size;
    if size.width == 0
        || size.height == 0
        || size.width > seq.max_frame_width
        || size.height > seq.max_frame_height
    {
        return Err(unsupported("bridge frame size outside sequence maximum"));
    }
    if size.width > ref_w || size.height > ref_h {
        return Err(unsupported(
            "bridge frame size exceeds reference dimensions",
        ));
    }
    if !ref_scale_valid(size, ref_w, ref_h) {
        return Err(unsupported(
            "bridge frame size outside 2x reference scaling bound",
        ));
    }
    let expected_refresh = match params.overwrite_refresh_flags {
        Some(flags) => {
            if flags == 0 || u64::from(flags) >> seq.num_ref_frames != 0 {
                return Err(unsupported("bridge refresh_frame_flags"));
            }
            flags
        }
        None => 1u32 << params.ref_idx,
    };

    let mut w = BitWriter::new();
    w.write_uvlc(u32::from(seq.seq_header_id.get()))?; // seq_header_id_in_frame_header
    w.write_bits(params.ref_idx, ceil_log2(seq.num_ref_frames))?; // bridge_frame_ref_idx
    w.write_flag(params.overwrite_refresh_flags.is_some())?; // bridge_frame_overwrite_flag
    if let Some(flags) = params.overwrite_refresh_flags {
        write_refresh_frame_flags(&mut w, seq, flags)?;
    }
    w.write_bits(size.width - 1, seq.frame_width_bits)?; // bridge_frame_width_minus_1
    w.write_bits(size.height - 1, seq.frame_height_bits)?; // bridge_frame_height_minus_1
    write_film_grain_config(&mut w, seq, false, params.film_grain)?;

    let bit_len = w.bit_len();
    w.write_trailing_bits(8 - bit_len % 8)?;
    let bytes = w.into_bytes();

    let mut reader = BitReader::new(&bytes, ByteOffset::new(0));
    let prefix = parse_frame_header_prefix(&mut reader, ObuType::BridgeFrame, Some(true))?;
    let mut core = init_core_from_prefix(&prefix, ObuType::BridgeFrame, true);
    parse_core_body_in_layers(
        &mut reader,
        &mut core,
        seq,
        None,
        refs,
        params.layers.mlayer,
        params.layers.tlayer,
    )?;
    core.consumed_bits = reader.consumed_bits();

    let complete = core.status == FrameHeaderParseStatus::InterHeaderComplete
        && core.is_bridge
        && core.consumed_bits == bit_len
        && core.frame_size == Some(size)
        && core.refresh_frame_flags == Some(expected_refresh)
        && core.tile_info.as_ref().is_some_and(|info| {
            info.tile_params
                .as_ref()
                .is_some_and(|params| params.uniform_spacing)
        });
    if !complete {
        return Err(EncoderHeaderError::Incomplete);
    }

    let bits = RecordedFrameHeaderBits::from_parsed_prefix(bytes, core.consumed_bits);
    Ok(EncodedFrameHeader {
        core,
        bits,
        tlayer: params.layers.tlayer,
        mlayer: params.layers.mlayer,
        xlayer: params.layers.xlayer,
    })
}

/// Serializes an `OBU_BRIDGE_FRAME` from `header`: the recorded header bits and
/// `trailing_bits()` wrapped in an Annex B OBU.
///
/// # Errors
/// Returns [`EncoderHeaderError`] if `header` is not an `OBU_BRIDGE_FRAME`, has
/// `xlayer > 30`, or fails OBU serialization.
#[cold]
#[inline(never)]
pub fn encode_bridge_frame_obu(header: &EncodedFrameHeader) -> Result<Vec<u8>, EncoderHeaderError> {
    if header.core.obu_type != ObuType::BridgeFrame || !header.core.is_bridge {
        return Err(unsupported("header is not an OBU_BRIDGE_FRAME"));
    }
    encode_header_only_obu(header)
}

fn unsupported(what: &'static str) -> EncoderHeaderError {
    WriteError::NonCanonicalFrameHeader { what }.into()
}

#[cfg(test)]
#[path = "encoder_bridge_tests.rs"]
mod tests;
