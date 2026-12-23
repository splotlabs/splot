// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Encoder-owned AV2 sequence, frame, multi-frame, and multistream header
//! builders.

use crate::write::{BitWriter, WriteError, write_annexb_obu};
use splot_core::obu::ObuHeader;
use splot_core::types::{
    EmbeddedLayerId, ExtendedLayerId, GLOBAL_XLAYER_ID, ObuType, TemporalLayerId,
};

mod bridge;
mod inter_stream;
mod multistream;
mod stream;

pub use bridge::{BridgeFrameParams, build_bridge_frame_header, encode_bridge_frame_obu};
#[cfg(test)]
pub use inter_stream::encode_show_existing_frame_obu;
pub use inter_stream::{
    BruFrameParams, EncodedFrameHeader, InterFrameParams, MAX_FILM_GRAIN_POINTS, MetadataObuScope,
    ObuLayerScope, ShowExistingFrameOptions, SwitchFrameParams, build_inter_frame_header,
    build_intra_only_frame_header, build_open_loop_key_frame_header, build_tip_output_frame_header,
    encode_buffer_removal_timing_obu, encode_content_interpretation_obu, encode_film_grain_obu,
    encode_film_grain_slot_obu, encode_inter_frame_obu_with_bru, encode_local_lcr_obu,
    encode_local_ops_obu, encode_metadata_obu, encode_multi_frame_header_obu,
    encode_quantizer_matrix_obu, encode_show_existing_frame_obu_in_xlayer, encode_single_atlas_obu,
    encode_tip_output_frame_obu,
};
pub use multistream::{
    MultistreamDescriptor, MultistreamSubStreamInfo, build_msdo, encode_global_lcr_obu,
    encode_global_ops_obus, encode_msdo_obu, encode_multistream_atlas_obu,
};
pub use stream::{
    EncoderHeaderError, EncoderSegmentation, EncoderStreamParams, EncoderToolFlags, FrameFilmGrain,
    FrameFilterParams, FrameGdf, FrameTiles, FrameWienerNs, KeyFrameTxParams, SegmentQmLevels,
    SeqTiles, build_encoder_sequence_header, build_hidden_key_frame_header, build_key_frame_header,
    encode_access_prefix, encode_key_frame_temporal_unit,
};

/// Encodes a zero-payload Annex B `OBU_TEMPORAL_DELIMITER` (§ 5.3).
///
/// # Errors
/// Returns [`WriteError`] if Annex B OBU framing fails.
pub fn encode_temporal_delimiter_obu() -> Result<Vec<u8>, WriteError> {
    let header = ObuHeader {
        has_header_extension: false,
        obu_type: ObuType::TemporalDelimiter,
        temporal_layer_id: TemporalLayerId::from_bits(0),
        embedded_layer_id: EmbeddedLayerId::from_bits(0),
        extended_layer_id: GLOBAL_XLAYER_ID,
        header_size_bytes: 1,
    };
    let mut writer = BitWriter::with_capacity(4);
    write_annexb_obu(&mut writer, &header, &[])?;
    Ok(writer.into_bytes())
}

/// Encodes an Annex B `OBU_PADDING` of at least `bytes` bytes on base layer 0.
///
/// # Errors
/// Returns [`WriteError`] if Annex B OBU framing fails.
#[cfg(test)]
pub fn encode_padding_obu(bytes: usize) -> Result<Vec<u8>, WriteError> {
    encode_padding_obu_in_xlayer(bytes, ExtendedLayerId::BASE)
}

/// Encodes an Annex B `OBU_PADDING` tagged with `xlayer` (§ 5.2.2, § 7.3.6).
///
/// # Errors
/// Returns [`WriteError`] if `xlayer` exceeds 5 bits or Annex B OBU framing fails.
pub fn encode_padding_obu_in_xlayer(
    bytes: usize,
    xlayer: ExtendedLayerId,
) -> Result<Vec<u8>, WriteError> {
    let has_header_extension = xlayer.get() > 0;
    let header_size_bytes = if has_header_extension { 2 } else { 1 };
    let header = ObuHeader {
        has_header_extension,
        obu_type: ObuType::Padding,
        temporal_layer_id: TemporalLayerId::from_bits(0),
        embedded_layer_id: EmbeddedLayerId::from_bits(0),
        extended_layer_id: xlayer,
        header_size_bytes,
    };
    let header_len = usize::from(header_size_bytes);
    let leb128_len =
        |value: usize| (usize::BITS - value.max(1).leading_zeros()).div_ceil(7) as usize;
    let total = |payload: usize| leb128_len(header_len + payload) + header_len + payload;
    let mut payload = bytes.saturating_sub(header_len + 1);
    while payload > 0 && total(payload - 1) >= bytes {
        payload -= 1;
    }
    while total(payload) < bytes {
        payload += 1;
    }
    let mut body = vec![0; payload];
    if let Some(last) = body.last_mut() {
        *last = 0x80;
    }
    let mut writer = BitWriter::with_capacity(body.len() + 7);
    write_annexb_obu(&mut writer, &header, &body)?;
    Ok(writer.into_bytes())
}

#[cfg(test)]
mod tests {
    use splot_core::annexb::parse_annex_b_obus_partial;
    use splot_core::headers::frame::{FrameType, RefSlotFacts, RefSlotState, ReferenceHeaderState};

    use super::*;

    pub(super) struct TestRefSlots {
        pub(super) valid: [bool; 8],
        pub(super) hints: [u32; 8],
        pub(super) widths: [u32; 8],
        pub(super) heights: [u32; 8],
        pub(super) base_q: [u32; 8],
        pub(super) shown: [bool; 8],
        pub(super) hidden: [bool; 8],
        pub(super) counters: [u32; 8],
        pub(super) is_inter: [bool; 8],
        pub(super) long_term: [Option<u32>; 8],
    }

    impl TestRefSlots {
        pub(super) fn empty(base_q: u32) -> Self {
            Self {
                valid: [false; 8],
                hints: [0; 8],
                widths: [0; 8],
                heights: [0; 8],
                base_q: [base_q; 8],
                shown: [true; 8],
                hidden: [false; 8],
                counters: [0; 8],
                is_inter: [false; 8],
                long_term: [None; 8],
            }
        }

        pub(super) fn after_key(width: u32, height: u32, hint: u32) -> Self {
            let mut s = Self::empty(60);
            s.valid[0] = true;
            s.hints = [hint; 8];
            s.widths = [width; 8];
            s.heights = [height; 8];
            s
        }

        pub(super) fn set(
            &mut self,
            slot: usize,
            hint: u32,
            width: u32,
            height: u32,
            counter: u32,
        ) {
            self.valid[slot] = true;
            self.hints[slot] = hint;
            self.widths[slot] = width;
            self.heights[slot] = height;
            self.counters[slot] = counter;
        }

        pub(super) fn view(&self) -> ReferenceHeaderState {
            let mut state = ReferenceHeaderState::empty(8);
            for i in 0..8 {
                state.counters[i] = self.counters[i];
                if self.valid[i] {
                    let mut facts =
                        RefSlotFacts::minimal(self.widths[i], self.heights[i], self.hints[i]);
                    facts.base_q_idx = self.base_q[i];
                    facts.implicit_output_frame = self.hidden[i];
                    facts.immediate_output_frame = self.shown[i];
                    facts.frame_type = if self.is_inter[i] {
                        FrameType::Inter
                    } else {
                        FrameType::Key
                    };
                    facts.long_term_id = self.long_term[i];
                    state.slots[i] = RefSlotState::Valid(facts);
                }
            }
            state
        }
    }

    #[test]
    fn encode_temporal_delimiter_obu_round_trips() {
        let bytes = encode_temporal_delimiter_obu().unwrap();
        assert_eq!(bytes, vec![0x01, 0x08]);
        let parsed = parse_annex_b_obus_partial(&bytes);
        assert!(parsed.error.is_none());
        assert_eq!(parsed.obus.len(), 1);
        assert_eq!(parsed.obus[0].header.obu_type, ObuType::TemporalDelimiter);
        assert!(parsed.obus[0].payload.is_empty());
    }

    #[test]
    fn padding_obus_take_the_asked_size() {
        for bytes in 0..400 {
            let obu = encode_padding_obu(bytes).unwrap();
            let want = bytes.max(2);
            assert!(
                obu.len() == want || (obu.len() == want + 1 && want == 129),
                "{bytes}"
            );
            let parsed = parse_annex_b_obus_partial(&obu);
            assert!(parsed.error.is_none(), "{bytes}");
            assert_eq!(parsed.obus.len(), 1);
            assert_eq!(parsed.obus[0].header.obu_type, ObuType::Padding);
            assert_ne!(parsed.obus[0].payload.last().copied(), Some(0));
        }
    }
}
