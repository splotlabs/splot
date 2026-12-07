// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 sequence-header **general-field** writers — the inverse of the § 5.4.1 general parser ([`crate::headers::sequence::parse_sequence_header_general`]; `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-4-1`) and `seq_decoder_model_info()` (§ 5.4.13; `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-4-13`) (`ENC-BITSTREAM-WRITER`).

use crate::headers::frame::ceil_log2;
use crate::headers::sequence::{
    CroppingWindow, MLayerDependencyMap, SequenceDecoderModelInfo, SequenceHeaderGeneral,
    TLayerDependencyMap, Tier,
};
use crate::types::{EmbeddedLayerId, TemporalLayerId};
use crate::write::bit_writer::BitWriter;
use crate::write::error::{WriteError, WriteResult, ensure_seq};

const MAX_NUM_TLAYERS: u8 = 4;
const MAX_NUM_MLAYERS: u8 = 8;

/// Writes the general sequence-header fields through the dependency maps (AV2 v1.0.0 § 5.4.1), the exact inverse of [`crate::headers::sequence::parse_sequence_header_general`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_sequence_header_general(
    writer: &mut BitWriter,
    general: &SequenceHeaderGeneral,
) -> WriteResult<()> {
    writer.draft_aligned(|w| {
        w.write_uvlc(u32::from(general.seq_header_id.get()))?;
        w.write_bits_u8(general.seq_profile_idc.get(), 5)?;
        w.write_flag(general.single_picture_header_flag)?;
        w.write_bits_u8(general.seq_level_idx.get(), 5)?;
        if general.seq_level_idx.get() > 3 && !general.single_picture_header_flag {
            w.write_bit(u8::from(matches!(general.seq_tier, Tier::High)))?;
        } else {
            ensure_seq(!matches!(general.seq_tier, Tier::High), "seq_tier")?;
        }
        w.write_uvlc(u32::from(general.chroma_format_idc.get()))?;
        w.write_uvlc(u32::from(general.bit_depth_idc.get()))?;
        if general.single_picture_header_flag {
            ensure_seq(
                general.seq_lcr_id.get() == 0
                    && general.still_picture
                    && general.max_tlayer_id.get() == 0
                    && general.max_mlayer_id.get() == 0
                    && general.seq_max_mlayer_count.get() == 1
                    && general.monotonic_output_order_flag,
                "single_picture_layer_block",
            )?;
            ensure_seq(
                general.seq_initial_display_delay_minus_1.is_none()
                    && !general.decoder_model_info_present_flag
                    && general.num_units_in_decoding_tick.is_none()
                    && !general.seq_decoder_model_info_present_flag
                    && general.decoder_model_info.is_none(),
                "single_picture_decoder_model",
            )?;
        } else {
            w.write_bits_u8(general.seq_lcr_id.get(), 3)?;
            w.write_flag(general.still_picture)?;
            w.write_bits_u8(general.max_tlayer_id.get(), 2)?;
            w.write_bits_u8(general.max_mlayer_id.get(), 3)?;
            let max_m = general.max_mlayer_id.get();
            let count = general.seq_max_mlayer_count.get();
            if max_m > 0 {
                ensure_seq(count != 0 && count - 1 <= max_m, "seq_max_mlayer_count")?;
                w.write_bits(u32::from(count - 1), ceil_log2(u32::from(max_m) + 1))?;
            } else {
                ensure_seq(count == 1, "seq_max_mlayer_count")?;
            }
            w.write_flag(general.monotonic_output_order_flag)?;
        }
        w.write_bits_u8(general.frame_width_bits.get() - 1, 4)?;
        w.write_bits_u8(general.frame_height_bits.get() - 1, 4)?;
        w.write_bits(
            general.max_frame_width.minus_1(),
            u32::from(general.frame_width_bits.get()),
        )?;
        w.write_bits(
            general.max_frame_height.minus_1(),
            u32::from(general.frame_height_bits.get()),
        )?;
        write_cropping_window(w, general)?;
        if !general.single_picture_header_flag {
            w.write_flag(general.seq_initial_display_delay_minus_1.is_some())?;
            if let Some(minus_1) = general.seq_initial_display_delay_minus_1 {
                w.write_bits_u8(minus_1, 4)?;
            }
            w.write_flag(general.decoder_model_info_present_flag)?;
            if general.decoder_model_info_present_flag {
                let num_units = general
                    .num_units_in_decoding_tick
                    .filter(|&v| v != 0)
                    .ok_or(WriteError::NonCanonicalSequenceValue {
                        what: "num_units_in_decoding_tick",
                    })?;
                w.write_bits(num_units, 32)?;
                ensure_seq(
                    general.seq_decoder_model_info_present_flag
                        == general.decoder_model_info.is_some(),
                    "decoder_model_info",
                )?;
                w.write_flag(general.seq_decoder_model_info_present_flag)?;
                if let Some(model) = general.decoder_model_info {
                    write_sequence_decoder_model_info(w, &model)?;
                }
            } else {
                ensure_seq(
                    general.num_units_in_decoding_tick.is_none()
                        && !general.seq_decoder_model_info_present_flag
                        && general.decoder_model_info.is_none(),
                    "decoder_model_info",
                )?;
            }
        }
        write_dependency_maps(w, general)
    })
}

/// Writes `seq_cropping_window_present_flag` and (when set) the four `uvlc` cropping offsets (AV2 v1.0.0 § 5.4.1).
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_cropping_window(
    writer: &mut BitWriter,
    general: &SequenceHeaderGeneral,
) -> WriteResult<()> {
    writer.draft(|w| {
        w.write_flag(general.seq_cropping_window_present_flag)?;
        if !general.seq_cropping_window_present_flag {
            return ensure_seq(
                general.cropping_window == CroppingWindow::default(),
                "cropping_window",
            );
        }
        let (cw, max_w, max_h) = (
            &general.cropping_window,
            general.max_frame_width.minus_1(),
            general.max_frame_height.minus_1(),
        );
        ensure_seq(
            cw.left <= max_w && cw.right <= max_w && cw.top <= max_h && cw.bottom <= max_h,
            "cropping_window",
        )?;
        w.write_uvlc(cw.left)?;
        w.write_uvlc(cw.right)?;
        w.write_uvlc(cw.top)?;
        w.write_uvlc(cw.bottom)
    })
}

/// Writes `seq_decoder_model_info()` (AV2 v1.0.0 § 5.4.13), the inverse of [`crate::headers::sequence::parse_sequence_decoder_model_info`].
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_sequence_decoder_model_info(
    writer: &mut BitWriter,
    info: &SequenceDecoderModelInfo,
) -> WriteResult<()> {
    writer.draft(|w| {
        w.write_uvlc(info.decoder_buffer_delay)?;
        w.write_uvlc(info.encoder_buffer_delay)?;
        w.write_flag(info.low_delay_mode_flag)
    })
}

/// Writes the §5.4.1 dependency-map region (AV2 v1.0.0 § 5.4.1).
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_dependency_maps(
    writer: &mut BitWriter,
    general: &SequenceHeaderGeneral,
) -> WriteResult<()> {
    writer.draft(|w| {
        let (max_m, max_t) = (general.max_mlayer_id.get(), general.max_tlayer_id.get());
        let m_def = MLayerDependencyMap::default_for(general.max_mlayer_id);
        if max_m == 0 {
            ensure_seq(
                !general.mlayer_dependency_present_flag,
                "mlayer_dependency_present_flag",
            )?;
            ensure_seq(
                general.mlayer_dependency_map == m_def,
                "mlayer_dependency_map",
            )?;
        } else {
            w.write_flag(general.mlayer_dependency_present_flag)?;
            if !general.mlayer_dependency_present_flag {
                ensure_seq(
                    general.mlayer_dependency_map == m_def,
                    "mlayer_dependency_map",
                )?;
            } else {
                for curr in 0..MAX_NUM_MLAYERS {
                    for r in 0..MAX_NUM_MLAYERS {
                        if (1..=max_m).contains(&curr) && r <= curr {
                            continue;
                        }
                        let (c, rf) = (
                            EmbeddedLayerId::from_bits(curr),
                            EmbeddedLayerId::from_bits(r),
                        );
                        ensure_seq(
                            general.mlayer_dependency_map.depends_on(c, rf)
                                == m_def.depends_on(c, rf),
                            "mlayer_dependency_map",
                        )?;
                    }
                }
                for curr in 1..=max_m {
                    for r in (0..=curr).rev() {
                        w.write_flag(general.mlayer_dependency_map.depends_on(
                            EmbeddedLayerId::from_bits(curr),
                            EmbeddedLayerId::from_bits(r),
                        ))?;
                    }
                }
            }
        }
        let t_def = TLayerDependencyMap::default_for(general.max_tlayer_id, general.max_mlayer_id);
        if max_t == 0 {
            ensure_seq(
                !general.tlayer_dependency_present_flag
                    && !general.multi_tlayer_dependency_map_present_flag,
                "tlayer_dependency_present_flag",
            )?;
            ensure_seq(
                general.tlayer_dependency_map == t_def,
                "tlayer_dependency_map",
            )?;
        } else {
            w.write_flag(general.tlayer_dependency_present_flag)?;
            if !general.tlayer_dependency_present_flag {
                ensure_seq(
                    !general.multi_tlayer_dependency_map_present_flag,
                    "multi_tlayer_dependency_map_present_flag",
                )?;
                ensure_seq(
                    general.tlayer_dependency_map == t_def,
                    "tlayer_dependency_map",
                )?;
            } else {
                let multi = general.multi_tlayer_dependency_map_present_flag;
                if max_m > 0 {
                    w.write_flag(multi)?;
                } else {
                    ensure_seq(!multi, "multi_tlayer_dependency_map_present_flag")?;
                }
                let dep = |t: &TLayerDependencyMap, m, c, r| {
                    t.depends_on(
                        EmbeddedLayerId::from_bits(m),
                        TemporalLayerId::from_bits(c),
                        TemporalLayerId::from_bits(r),
                    )
                };
                for m in 0..MAX_NUM_MLAYERS {
                    for c in 0..MAX_NUM_TLAYERS {
                        for r in 0..MAX_NUM_TLAYERS {
                            let in_reg = m <= max_m && (1..=max_t).contains(&c) && r <= c;
                            let ok = if !in_reg {
                                dep(&general.tlayer_dependency_map, m, c, r) == dep(&t_def, m, c, r)
                            } else {
                                multi
                                    || m == 0
                                    || dep(&general.tlayer_dependency_map, m, c, r)
                                        == dep(&general.tlayer_dependency_map, 0, c, r)
                            };
                            ensure_seq(ok, "tlayer_dependency_map")?;
                        }
                    }
                }
                for m in 0..=max_m {
                    for c in 1..=max_t {
                        for r in (0..=c).rev() {
                            if multi || m == 0 {
                                w.write_flag(dep(&general.tlayer_dependency_map, m, c, r))?;
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bitio::BitReader;
    use crate::headers::sequence::{ChromaFormatIdc, Tier, parse_sequence_header_general};
    use crate::span::ByteOffset;
    use crate::test_bits::Bits;
    fn parse(bytes: &[u8]) -> SequenceHeaderGeneral {
        let mut reader = BitReader::new(bytes, ByteOffset::new(0));
        parse_sequence_header_general(&mut reader).unwrap()
    }
    fn write(general: &SequenceHeaderGeneral) -> Vec<u8> {
        let mut writer = BitWriter::new();
        write_sequence_header_general(&mut writer, general).unwrap();
        writer.into_bytes()
    }
    fn assert_semantic_roundtrip(general: &SequenceHeaderGeneral) {
        let bytes = write(general);
        let reparsed = parse(&bytes);
        assert_eq!(&reparsed, general, "parse(write(g)) != g");
        assert_eq!(write(&reparsed), bytes, "write not idempotent");
    }
    #[test]
    fn single_picture_prefix_byte_exact() {
        let mut bits = Bits::default();
        crate::test_bits::tbits! { bits; uvlc(0), f(0, 5), bit(1), f(0, 5), uvlc(0), uvlc(0) }
        crate::test_bits::tbits! { bits; f(3, 4), f(3, 4), f(15, 4), f(7, 4), bit(0) }
        let data = bits.into_bytes();
        let general = parse(&data);
        let written = write(&general);
        assert_eq!(written, data, "single-picture prefix not byte-exact");
        assert_semantic_roundtrip(&general);
    }
    #[test]
    fn non_single_picture_with_cropping_and_delay_round_trips() {
        let mut bits = Bits::default();
        crate::test_bits::tbits! { bits; uvlc(3), f(31, 5), bit(0), f(2, 5), uvlc(2), uvlc(1) }
        crate::test_bits::tbits! { bits; f(5, 3), bit(1), f(0, 2), f(0, 3), bit(0), f(3, 4) }
        crate::test_bits::tbits! { bits; f(3, 4), f(15, 4), f(7, 4), bit(1), uvlc(1), uvlc(2) }
        crate::test_bits::tbits! { bits; uvlc(3), uvlc(4), bit(1), f(2, 4), bit(0) }
        let data = bits.into_bytes();
        let general = parse(&data);
        assert_eq!(general.seq_header_id.get(), 3);
        assert_eq!(general.seq_profile_idc.get(), 31);
        assert_eq!(general.cropping_window.left, 1);
        assert_eq!(general.cropping_window.bottom, 4);
        assert_eq!(general.seq_initial_display_delay_minus_1, Some(2));
        assert_semantic_roundtrip(&general);
    }
    #[test]
    fn decoder_model_info_present_round_trips() {
        let mut bits = Bits::default();
        crate::test_bits::tbits! { bits; uvlc(1), f(0, 5), bit(0), f(5, 5), bit(1), uvlc(0) }
        crate::test_bits::tbits! { bits; uvlc(0), f(0, 3), bit(0), f(0, 2), f(0, 3), bit(1) }
        crate::test_bits::tbits! { bits; f(3, 4), f(3, 4), f(15, 4), f(7, 4), raw("001") }
        crate::test_bits::tbits! { bits; f(48000, 32), bit(1), uvlc(7), uvlc(9), bit(1) }
        let data = bits.into_bytes();
        let general = parse(&data);
        assert_eq!(general.seq_tier, Tier::High);
        assert_eq!(general.num_units_in_decoding_tick, Some(48000));
        let model = general.decoder_model_info.unwrap();
        assert_eq!(model.decoder_buffer_delay, 7);
        assert_eq!(model.encoder_buffer_delay, 9);
        assert!(model.low_delay_mode_flag);
        assert_semantic_roundtrip(&general);
    }
    #[test]
    fn mlayer_dependency_override_round_trips() {
        let mut bits = Bits::default();
        push_general_until_deps(&mut bits, 0, 2);
        bits.raw("101110");
        let data = bits.into_bytes();
        let general = parse(&data);
        assert!(general.mlayer_dependency_present_flag);
        assert_semantic_roundtrip(&general);
    }
    #[test]
    fn tlayer_dependency_row0_replication_round_trips() {
        let mut bits = Bits::default();
        push_general_until_deps(&mut bits, 1, 1);
        bits.raw("01010");
        let data = bits.into_bytes();
        let general = parse(&data);
        assert!(general.tlayer_dependency_present_flag);
        assert!(!general.multi_tlayer_dependency_map_present_flag);
        assert_semantic_roundtrip(&general);
    }
    #[test]
    fn tlayer_dependency_multi_round_trips() {
        let mut bits = Bits::default();
        push_general_until_deps(&mut bits, 1, 1);
        bits.raw("0111001");
        let data = bits.into_bytes();
        let general = parse(&data);
        assert!(general.multi_tlayer_dependency_map_present_flag);
        assert_semantic_roundtrip(&general);
    }
    #[test]
    fn max_id_dependency_region_round_trips() {
        let mut bits = Bits::default();
        push_general_until_deps(&mut bits, 3, 7);
        bits.bit(1);
        for curr in 1u32..=7 {
            for reference in (0..=curr).rev() {
                bits.bit(((curr + reference) % 2) as u8);
            }
        }
        bits.raw("11");
        for m in 0u32..=7 {
            for curr in 1u32..=3 {
                for reference in (0..=curr).rev() {
                    bits.bit(((m + curr + reference) % 2) as u8);
                }
            }
        }
        let data = bits.into_bytes();
        let general = parse(&data);
        assert!(general.mlayer_dependency_present_flag);
        assert!(general.multi_tlayer_dependency_map_present_flag);
        assert_semantic_roundtrip(&general);
    }
    fn push_general_until_deps(bits: &mut Bits, max_tlayer_id: u32, max_mlayer_id: u32) {
        crate::test_bits::tbits! { bits; uvlc(0), f(0, 5), bit(0), f(0, 5), uvlc(0), uvlc(0) }
        crate::test_bits::tbits! { bits; f(0, 3), bit(0), f(max_tlayer_id, 2) }
        bits.f(max_mlayer_id, 3);
        if max_mlayer_id > 0 {
            let n = u32::BITS - max_mlayer_id.leading_zeros();
            bits.f(max_mlayer_id, n);
        }
        crate::test_bits::tbits! { bits; bit(0), f(3, 4), f(3, 4), f(15, 4), f(7, 4) }
        bits.raw("000");
    }
    #[test]
    fn rejects_unaligned_writer() {
        let general = parse(&single_picture_fixture());
        let mut writer = BitWriter::new();
        writer.write_bit(1).unwrap();
        assert!(matches!(
            write_sequence_header_general(&mut writer, &general),
            Err(WriteError::WriterNotByteAligned)
        ));
        assert_eq!(writer.bit_len(), 1);
    }
    #[test]
    fn rejects_seq_tier_high_when_gate_false() {
        let mut general = parse(&single_picture_fixture());
        general.seq_tier = Tier::High; // gate is false (single_picture)
        let mut writer = BitWriter::new();
        assert!(matches!(
            write_sequence_header_general(&mut writer, &general),
            Err(WriteError::NonCanonicalSequenceValue { what: "seq_tier" })
        ));
        assert_eq!(writer.bit_len(), 0);
    }
    #[test]
    fn rejects_field_width_overflow() {
        let mut general = parse(&single_picture_fixture());
        general.seq_level_idx = crate::headers::sequence::LevelIdx::from_bits(32);
        let mut writer = BitWriter::new();
        assert!(matches!(
            write_sequence_header_general(&mut writer, &general),
            Err(WriteError::ValueTooWide { width_bits: 5, .. })
        ));
        assert_eq!(writer.bit_len(), 0);
    }
    #[test]
    fn rejects_frame_width_exceeding_bits() {
        let mut general = parse(&single_picture_fixture());
        general.max_frame_width = crate::headers::sequence::FrameWidth::from_minus_1(16);
        let mut writer = BitWriter::new();
        assert!(matches!(
            write_sequence_header_general(&mut writer, &general),
            Err(WriteError::ValueTooWide { width_bits: 4, .. })
        ));
        assert_eq!(writer.bit_len(), 0);
    }
    #[test]
    fn rejects_non_default_window_when_flag_clear() {
        let mut general = parse(&single_picture_fixture());
        assert!(!general.seq_cropping_window_present_flag);
        general.cropping_window.left = 1; // non-default while flag is clear
        let mut writer = BitWriter::new();
        assert!(matches!(
            write_sequence_header_general(&mut writer, &general),
            Err(WriteError::NonCanonicalSequenceValue {
                what: "cropping_window"
            })
        ));
        assert_eq!(writer.bit_len(), 0);
        let mut w2 = BitWriter::new();
        assert!(matches!(
            write_cropping_window(&mut w2, &general),
            Err(WriteError::NonCanonicalSequenceValue {
                what: "cropping_window"
            })
        ));
        assert_eq!(w2.bit_len(), 0);
    }
    #[test]
    fn rejects_cropping_offset_out_of_range() {
        let mut bits = Bits::default();
        push_general_until_crop_present(&mut bits);
        crate::test_bits::tbits! { bits; uvlc(0), uvlc(0), uvlc(0), uvlc(0), raw("00") }
        let data = bits.into_bytes();
        let mut general = parse(&data);
        assert!(general.seq_cropping_window_present_flag);
        general.cropping_window.left = general.max_frame_width.minus_1() + 1;
        let mut writer = BitWriter::new();
        assert!(matches!(
            write_sequence_header_general(&mut writer, &general),
            Err(WriteError::NonCanonicalSequenceValue {
                what: "cropping_window"
            })
        ));
        assert_eq!(writer.bit_len(), 0);
    }
    #[test]
    fn rejects_non_canonical_mlayer_map() {
        let mut bits = Bits::default();
        push_general_until_deps(&mut bits, 0, 2);
        bits.bit(0);
        let data = bits.into_bytes();
        let mut general = parse(&data);
        assert!(!general.mlayer_dependency_present_flag);
        general.mlayer_dependency_map =
            MLayerDependencyMap::default_for(crate::types::EmbeddedLayerId::from_bits(1));
        let mut writer = BitWriter::new();
        assert!(matches!(
            write_sequence_header_general(&mut writer, &general),
            Err(WriteError::NonCanonicalSequenceValue {
                what: "mlayer_dependency_map"
            })
        ));
        assert_eq!(writer.bit_len(), 0);
    }
    #[test]
    fn rejects_inconsistent_present_flag() {
        let mut general = parse(&single_picture_fixture());
        general.mlayer_dependency_present_flag = true;
        let mut writer = BitWriter::new();
        assert!(matches!(
            write_sequence_header_general(&mut writer, &general),
            Err(WriteError::NonCanonicalSequenceValue {
                what: "mlayer_dependency_present_flag"
            })
        ));
        assert_eq!(writer.bit_len(), 0);
    }
    #[test]
    fn rejects_decoder_model_option_mismatch() {
        let mut bits = Bits::default();
        push_general_until_deps(&mut bits, 0, 0);
        bits.bit(0);
        let data = bits.into_bytes();
        let mut general = parse(&data);
        general.decoder_model_info_present_flag = true; // flag set but no num_units
        assert!(general.num_units_in_decoding_tick.is_none());
        let mut writer = BitWriter::new();
        assert!(matches!(
            write_sequence_header_general(&mut writer, &general),
            Err(WriteError::NonCanonicalSequenceValue {
                what: "num_units_in_decoding_tick"
            })
        ));
        assert_eq!(writer.bit_len(), 0);
    }
    #[test]
    fn rejects_zero_num_units() {
        let mut bits = Bits::default();
        push_general_until_deps(&mut bits, 0, 0);
        let mut general = parse(&bits.into_bytes());
        general.decoder_model_info_present_flag = true;
        general.num_units_in_decoding_tick = Some(0);
        general.seq_decoder_model_info_present_flag = false;
        let mut writer = BitWriter::new();
        assert!(matches!(
            write_sequence_header_general(&mut writer, &general),
            Err(WriteError::NonCanonicalSequenceValue {
                what: "num_units_in_decoding_tick"
            })
        ));
        assert_eq!(writer.bit_len(), 0);
    }
    #[test]
    fn rejects_single_picture_non_inferred_constant() {
        let mut general = parse(&single_picture_fixture());
        general.still_picture = false; // inferred true for single-picture
        let mut writer = BitWriter::new();
        assert!(matches!(
            write_sequence_header_general(&mut writer, &general),
            Err(WriteError::NonCanonicalSequenceValue {
                what: "single_picture_layer_block"
            })
        ));
        assert_eq!(writer.bit_len(), 0);
    }
    fn single_picture_fixture() -> Vec<u8> {
        let mut bits = Bits::default();
        crate::test_bits::tbits! { bits; uvlc(0), f(0, 5), bit(1), f(0, 5), uvlc(0), uvlc(0) }
        crate::test_bits::tbits! { bits; f(3, 4), f(3, 4), f(15, 4), f(7, 4), bit(0) }
        bits.into_bytes()
    }
    fn push_general_until_crop_present(bits: &mut Bits) {
        crate::test_bits::tbits! { bits; uvlc(0), f(0, 5), bit(0), f(0, 5), uvlc(0), uvlc(0) }
        crate::test_bits::tbits! { bits; f(0, 3), bit(0), f(0, 2), f(0, 3), bit(0), f(3, 4) }
        crate::test_bits::tbits! { bits; f(3, 4), f(15, 4), f(7, 4), bit(1) }
    }
    #[test]
    fn chroma_and_bit_depth_round_trip() {
        let general = parse(&single_picture_fixture());
        assert_eq!(general.chroma_format_idc, ChromaFormatIdc::Yuv420);
        assert_semantic_roundtrip(&general);
    }
    #[test]
    fn rejects_display_delay_field_width() {
        let mut bits = Bits::default();
        push_general_until_deps(&mut bits, 0, 0);
        bits.bit(0);
        let mut general = parse(&bits.into_bytes());
        general.seq_initial_display_delay_minus_1 = Some(16);
        let mut writer = BitWriter::new();
        assert!(matches!(
            write_sequence_header_general(&mut writer, &general),
            Err(WriteError::ValueTooWide {
                value: 16,
                width_bits: 4
            })
        ));
        assert_eq!(writer.bit_len(), 0);
    }
    #[test]
    fn rejects_decoder_model_delay_uvlc_max() {
        let mut bits = Bits::default();
        crate::test_bits::tbits! { bits; uvlc(1), f(0, 5), bit(0), f(5, 5), bit(1), uvlc(0) }
        crate::test_bits::tbits! { bits; uvlc(0), f(0, 3), bit(0), f(0, 2), f(0, 3), bit(1) }
        crate::test_bits::tbits! { bits; f(3, 4), f(3, 4), f(15, 4), f(7, 4), raw("001") }
        crate::test_bits::tbits! { bits; f(48000, 32), bit(1), uvlc(7), uvlc(9), bit(1) }
        let mut general = parse(&bits.into_bytes());
        let mut model = general.decoder_model_info.unwrap();
        model.encoder_buffer_delay = u32::MAX;
        general.decoder_model_info = Some(model);
        let mut writer = BitWriter::new();
        assert!(matches!(
            write_sequence_header_general(&mut writer, &general),
            Err(WriteError::ValueOutOfRange {
                descriptor: "uvlc",
                ..
            })
        ));
        assert_eq!(writer.bit_len(), 0);
        let mut w2 = BitWriter::new();
        assert!(matches!(
            write_sequence_decoder_model_info(&mut w2, &model),
            Err(WriteError::ValueOutOfRange {
                descriptor: "uvlc",
                ..
            })
        ));
        assert_eq!(w2.bit_len(), 0);
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use crate::bitio::BitReader;
    use crate::headers::sequence::parse_sequence_header_general;
    use crate::span::ByteOffset;
    use crate::test_bits::Bits;
    use proptest::prelude::*;
    #[expect(clippy::too_many_arguments)]
    fn build_general_fixture(
        single_picture: bool,
        seq_header_id: u32,
        profile: u32,
        level: u32,
        tier_bit: u8,
        chroma: u32,
        bit_depth: u32,
        lcr: u32,
        still: u8,
        max_tlayer: u32,
        max_mlayer: u32,
        monotonic: u8,
        crop_present: bool,
        delay_present: bool,
        delay_minus_1: u32,
        decoder_model: bool,
        mlayer_present: bool,
        tlayer_present: bool,
        multi: bool,
        dep_bits: &[u8],
    ) -> Vec<u8> {
        let mut bits = Bits::default();
        crate::test_bits::tbits! { bits; uvlc(seq_header_id), f(profile, 5) }
        crate::test_bits::tbits! { bits; bit(u8::from(single_picture)), f(level, 5) }
        if level > 3 && !single_picture {
            bits.bit(tier_bit);
        }
        crate::test_bits::tbits! { bits; uvlc(chroma), uvlc(bit_depth) }
        let (mt, mm) = if single_picture {
            (0u32, 0u32)
        } else {
            crate::test_bits::tbits! { bits; f(lcr, 3), bit(still), f(max_tlayer, 2) }
            crate::test_bits::tbits! { bits; f(max_mlayer, 3) }
            if max_mlayer > 0 {
                let n = u32::BITS - (max_mlayer + 1 - 1).leading_zeros();
                bits.f(max_mlayer, n);
            }
            bits.bit(monotonic);
            (max_tlayer, max_mlayer)
        };
        crate::test_bits::tbits! { bits; f(3, 4), f(3, 4), f(15, 4), f(7, 4) }
        bits.bit(u8::from(crop_present));
        if crop_present {
            crate::test_bits::tbits! { bits; uvlc(0), uvlc(1), uvlc(2), uvlc(3) }
        }
        if !single_picture {
            bits.bit(u8::from(delay_present));
            if delay_present {
                bits.f(delay_minus_1 & 0xF, 4);
            }
            bits.bit(u8::from(decoder_model));
            if decoder_model {
                crate::test_bits::tbits! { bits; f(48000, 32), bit(0) }
            }
        }
        let mut idx = 0usize;
        let mut next = || {
            let b = dep_bits.get(idx).copied().unwrap_or(0) & 1;
            idx += 1;
            b
        };
        if mm > 0 {
            bits.bit(u8::from(mlayer_present));
            if mlayer_present {
                for curr in 1..=mm {
                    for _ in (0..=curr).rev() {
                        bits.bit(next());
                    }
                }
            }
        }
        if mt > 0 {
            bits.bit(u8::from(tlayer_present));
            if tlayer_present {
                let multi_eff = if mm > 0 {
                    bits.bit(u8::from(multi));
                    multi
                } else {
                    false
                };
                for m in 0..=mm {
                    for curr in 1..=mt {
                        for _ in (0..=curr).rev() {
                            if multi_eff || m == 0 {
                                bits.bit(next());
                            }
                        }
                    }
                }
            }
        }
        bits.into_bytes()
    }
    fn parse_ok(bytes: &[u8]) -> Option<SequenceHeaderGeneral> {
        let mut reader = BitReader::new(bytes, ByteOffset::new(0));
        parse_sequence_header_general(&mut reader).ok()
    }
    proptest! {
        #[test]
        fn roundtrip_general_header(
            single_picture in any::<bool>(),
            seq_header_id in 0u32..16,
            profile in 0u32..32,
            level in 0u32..32,
            tier_bit in 0u8..2,
            chroma in 0u32..4,
            bit_depth in 0u32..2,
            lcr in 0u32..8,
            still in 0u8..2,
            max_tlayer in 0u32..4,
            max_mlayer in 0u32..8,
            monotonic in 0u8..2,
            crop_present in any::<bool>(),
            delay_present in any::<bool>(),
            delay_minus_1 in 0u32..16,
            decoder_model in any::<bool>(),
            mlayer_present in any::<bool>(),
            tlayer_present in any::<bool>(),
            multi in any::<bool>(),
            dep_bits in proptest::collection::vec(0u8..2, 0..128),
        ) {
            let fixture = build_general_fixture(
                single_picture, seq_header_id, profile, level, tier_bit, chroma, bit_depth,
                lcr, still, max_tlayer, max_mlayer, monotonic, crop_present, delay_present,
                delay_minus_1, decoder_model, mlayer_present, tlayer_present, multi, &dep_bits,
            );
            let Some(general) = parse_ok(&fixture) else { return Ok(()); };
            let mut writer = BitWriter::new();
            write_sequence_header_general(&mut writer, &general).unwrap();
            let bytes = writer.into_bytes();
            let reparsed = parse_ok(&bytes).expect("written bytes must reparse");
            prop_assert_eq!(&reparsed, &general);
            let mut w2 = BitWriter::new();
            write_sequence_header_general(&mut w2, &reparsed).unwrap();
            prop_assert_eq!(w2.into_bytes(), bytes);
        }
        #[test]
        fn writer_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..48)) {
            if let Some(general) = parse_ok(&bytes) {
                let mut writer = BitWriter::new();
                let _ = write_sequence_header_general(&mut writer, &general);
                let mut w2 = BitWriter::new();
                let _ = write_cropping_window(&mut w2, &general);
                let mut w3 = BitWriter::new();
                let _ = write_dependency_maps(&mut w3, &general);
            }
        }
    }
}
