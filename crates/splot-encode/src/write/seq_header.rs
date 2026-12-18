// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 sequence-header **general-field** writers — the inverse of the § 5.4.1 general parser ([`splot_core::headers::sequence::parse_sequence_header_general`]; `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-4-1`) and `seq_decoder_model_info()` (§ 5.4.13; `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-4-13`) (`ENC-BITSTREAM-WRITER`).

use crate::write::SeqBitWriterExt as _;
use crate::write::guard::{WriteError, WriteResult, ensure_seq};
use splot_core::headers::frame::ceil_log2;
use splot_core::headers::sequence::{
    CroppingWindow, MLayerDependencyMap, SequenceDecoderModelInfo, SequenceHeaderGeneral,
    TLayerDependencyMap, Tier,
};
use splot_core::types::{EmbeddedLayerId, TemporalLayerId};
use splot_core::write::BitWriter;

const MAX_NUM_TLAYERS: u8 = 4;
const MAX_NUM_MLAYERS: u8 = 8;

/// Writes the general sequence-header fields through the dependency maps (AV2 v1.0.0 § 5.4.1), the exact inverse of [`splot_core::headers::sequence::parse_sequence_header_general`].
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
        w.write_flag_or_seq(
            general.seq_level_idx.get() > 3 && !general.single_picture_header_flag,
            matches!(general.seq_tier, Tier::High),
            false,
            "seq_tier",
        )?;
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

/// Writes `seq_decoder_model_info()` (AV2 v1.0.0 § 5.4.13), the inverse of [`splot_core::headers::sequence::parse_sequence_decoder_model_info`].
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
        w.write_flag_or_seq(
            max_m > 0,
            general.mlayer_dependency_present_flag,
            false,
            "mlayer_dependency_present_flag",
        )?;
        if !general.mlayer_dependency_present_flag {
            ensure_seq(
                general.mlayer_dependency_map == m_def,
                "mlayer_dependency_map",
            )?;
        } else {
            for curr in 0..MAX_NUM_MLAYERS {
                for r in 0..MAX_NUM_MLAYERS {
                    if !((1..=max_m).contains(&curr) && r <= curr) {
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
        let t_def = TLayerDependencyMap::default_for(general.max_tlayer_id, general.max_mlayer_id);
        w.write_flag_or_seq(
            max_t > 0,
            general.tlayer_dependency_present_flag,
            false,
            "tlayer_dependency_present_flag",
        )?;
        if !general.tlayer_dependency_present_flag {
            ensure_seq(
                !general.multi_tlayer_dependency_map_present_flag,
                if max_t == 0 {
                    "tlayer_dependency_present_flag"
                } else {
                    "multi_tlayer_dependency_map_present_flag"
                },
            )?;
            ensure_seq(
                general.tlayer_dependency_map == t_def,
                "tlayer_dependency_map",
            )?;
        } else {
            let multi = general.multi_tlayer_dependency_map_present_flag;
            w.write_flag_or_seq(
                max_m > 0,
                multi,
                false,
                "multi_tlayer_dependency_map_present_flag",
            )?;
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
                if multi || m == 0 {
                    for c in 1..=max_t {
                        for r in (0..=c).rev() {
                            w.write_flag(dep(&general.tlayer_dependency_map, m, c, r))?;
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
    use crate::write::test_bits::{Bits, bits_bytes, reader_at_zero, tbits};
    use splot_core::headers::sequence::{
        ChromaFormatIdc, FrameWidth, LevelIdx, Tier, parse_sequence_header_general,
    };

    fn parse(bytes: &[u8]) -> SequenceHeaderGeneral {
        parse_sequence_header_general(&mut reader_at_zero(bytes)).unwrap()
    }

    fn write(general: &SequenceHeaderGeneral) -> Vec<u8> {
        let mut w = BitWriter::new();
        write_sequence_header_general(&mut w, general).unwrap();
        w.into_bytes()
    }

    fn assert_roundtrip(general: &SequenceHeaderGeneral) {
        let bytes = write(general);
        let reparsed = parse(&bytes);
        assert_eq!(&reparsed, general);
        assert_eq!(write(&reparsed), bytes);
    }

    fn general_with_deps(mt: u32, mm: u32, tail: impl FnOnce(&mut Bits)) -> SequenceHeaderGeneral {
        let mut b = Bits::default();
        b.uvlc(0);
        b.f(0, 5).bit(0).f(0, 5);
        b.uvlc(0);
        b.uvlc(0);
        b.f(0, 3).bit(0).f(mt, 2).f(mm, 3);
        if mm > 0 {
            b.f(mm, mm.ilog2() + 1);
        }
        for (val, width) in [(0, 1), (3, 4), (3, 4), (15, 4), (7, 4), (0, 3)] {
            b.f(val, width);
        }
        tail(&mut b);
        parse(&b.into_bytes())
    }

    fn single_picture_fixture() -> Vec<u8> {
        let mut w = BitWriter::new();
        w.write_uvlc(0).unwrap();
        w.write_bits(0, 5).unwrap();
        w.write_flag(true).unwrap();
        w.write_bits(0, 5).unwrap();
        w.write_uvlc(0).unwrap();
        w.write_uvlc(0).unwrap();
        for (val, width) in [(3, 4), (3, 4), (15, 4), (7, 4), (0, 1)] {
            w.write_bits(val, width).unwrap();
        }
        w.into_bytes()
    }

    #[test]
    fn roundtrip_single_picture_cropping_window_decoder_model_and_deps() {
        let sp = single_picture_fixture();
        let g = parse(&sp);
        assert_eq!(
            (write(&g), g.chroma_format_idc),
            (sp, ChromaFormatIdc::Yuv420)
        );
        assert_roundtrip(&g);

        let g_crop = parse(&bits_bytes(|b| {
            tbits! { b; uvlc(3), f(31, 5), bit(0), f(2, 5), uvlc(2), uvlc(1), f(5, 3), bit(1), f(0, 2), f(0, 3), bit(0), f(3, 4), f(3, 4), f(15, 4), f(7, 4), bit(1), uvlc(1), uvlc(2), uvlc(3), uvlc(4), bit(1), f(2, 4), bit(0) }
        }));
        assert_eq!(
            (
                g_crop.seq_header_id.get(),
                g_crop.seq_profile_idc.get(),
                g_crop.cropping_window.left,
                g_crop.cropping_window.bottom,
                g_crop.seq_initial_display_delay_minus_1
            ),
            (3, 31, 1, 4, Some(2))
        );
        assert_roundtrip(&g_crop);

        let g_dm = parse(&bits_bytes(|b| {
            tbits! { b; uvlc(1), f(0, 5), bit(0), f(5, 5), bit(1), uvlc(0), uvlc(0), f(0, 3), bit(0), f(0, 2), f(0, 3), bit(1), f(3, 4), f(3, 4), f(15, 4), f(7, 4), raw("001"), f(48000, 32), bit(1), uvlc(7), uvlc(9), bit(1) }
        }));
        let m = g_dm.decoder_model_info.unwrap();
        assert_eq!(
            (
                g_dm.seq_tier,
                g_dm.num_units_in_decoding_tick,
                m.decoder_buffer_delay,
                m.encoder_buffer_delay,
                m.low_delay_mode_flag
            ),
            (Tier::High, Some(48000), 7, 9, true)
        );
        assert_roundtrip(&g_dm);

        for (mt, mm, bits, exp_m, exp_t, exp_multi) in [
            (0, 2, "101110", true, false, false),
            (1, 1, "01010", false, true, false),
            (1, 1, "0111001", false, true, true),
        ] {
            let g = general_with_deps(mt, mm, |b| b.raw(bits));
            assert_eq!(
                (
                    g.mlayer_dependency_present_flag,
                    g.tlayer_dependency_present_flag,
                    g.multi_tlayer_dependency_map_present_flag
                ),
                (exp_m, exp_t, exp_multi)
            );
            assert_roundtrip(&g);
        }

        let g_max = general_with_deps(3, 7, |b| {
            b.bit(1);
            for curr in 1u32..=7 {
                for r in (0..=curr).rev() {
                    b.bit(((curr + r) % 2) as u8);
                }
            }
            b.raw("11");
            for m in 0u32..=7 {
                for curr in 1u32..=3 {
                    for r in (0..=curr).rev() {
                        b.bit(((m + curr + r) % 2) as u8);
                    }
                }
            }
        });
        assert!(
            g_max.mlayer_dependency_present_flag && g_max.multi_tlayer_dependency_map_present_flag
        );
        assert_roundtrip(&g_max);
    }

    #[test]
    fn rejects_invalid_general_header_cropping_window_and_decoder_model() {
        let base_sp = parse(&single_picture_fixture());
        let mut unaligned = BitWriter::new();
        unaligned.write_bit(1).unwrap();
        assert!(matches!(
            write_sequence_header_general(&mut unaligned, &base_sp),
            Err(WriteError::WriterNotByteAligned)
        ));
        assert_eq!(unaligned.bit_len(), 1);

        let check_err = |g: &SequenceHeaderGeneral, pred: fn(&WriteError) -> bool| {
            let mut w = BitWriter::new();
            let err = write_sequence_header_general(&mut w, g).unwrap_err();
            assert!(pred(&err) && w.bit_len() == 0, "unexpected {err:?}");
        };

        let mut g = base_sp;
        g.seq_tier = Tier::High;
        check_err(&g, |e| {
            matches!(
                e,
                WriteError::NonCanonicalSequenceValue { what: "seq_tier" }
            )
        });
        let mut g = base_sp;
        g.seq_level_idx = LevelIdx::from_bits(32);
        check_err(&g, |e| {
            matches!(e, WriteError::ValueTooWide { width_bits: 5, .. })
        });
        let mut g = base_sp;
        g.max_frame_width = FrameWidth::from_minus_1(16);
        check_err(&g, |e| {
            matches!(e, WriteError::ValueTooWide { width_bits: 4, .. })
        });
        let mut g = base_sp;
        g.cropping_window.left = 1;
        check_err(&g, |e| {
            matches!(
                e,
                WriteError::NonCanonicalSequenceValue {
                    what: "cropping_window"
                }
            )
        });
        let mut w2 = BitWriter::new();
        assert!(
            matches!(
                write_cropping_window(&mut w2, &g),
                Err(WriteError::NonCanonicalSequenceValue {
                    what: "cropping_window"
                })
            ) && w2.bit_len() == 0
        );
        let mut g = base_sp;
        g.mlayer_dependency_present_flag = true;
        check_err(&g, |e| {
            matches!(
                e,
                WriteError::NonCanonicalSequenceValue {
                    what: "mlayer_dependency_present_flag"
                }
            )
        });
        let mut g = base_sp;
        g.still_picture = false;
        check_err(&g, |e| {
            matches!(
                e,
                WriteError::NonCanonicalSequenceValue {
                    what: "single_picture_layer_block"
                }
            )
        });

        let mut g_crop = parse(&bits_bytes(|b| {
            tbits! { b; uvlc(0), f(0, 5), bit(0), f(0, 5), uvlc(0), uvlc(0), f(0, 3), bit(0), f(0, 2), f(0, 3), bit(0), f(3, 4), f(3, 4), f(15, 4), f(7, 4), bit(1), uvlc(0), uvlc(0), uvlc(0), uvlc(0), raw("00") }
        }));
        g_crop.cropping_window.left = g_crop.max_frame_width.minus_1() + 1;
        check_err(&g_crop, |e| {
            matches!(
                e,
                WriteError::NonCanonicalSequenceValue {
                    what: "cropping_window"
                }
            )
        });

        let mut g_ml = general_with_deps(0, 2, |b| {
            b.bit(0);
        });
        g_ml.mlayer_dependency_map =
            MLayerDependencyMap::default_for(EmbeddedLayerId::from_bits(1));
        check_err(&g_ml, |e| {
            matches!(
                e,
                WriteError::NonCanonicalSequenceValue {
                    what: "mlayer_dependency_map"
                }
            )
        });

        let base_non_sp = general_with_deps(0, 0, |b| {
            b.bit(0);
        });
        for num_units in [None, Some(0)] {
            let mut g = base_non_sp;
            g.decoder_model_info_present_flag = true;
            g.num_units_in_decoding_tick = num_units;
            check_err(&g, |e| {
                matches!(
                    e,
                    WriteError::NonCanonicalSequenceValue {
                        what: "num_units_in_decoding_tick"
                    }
                )
            });
        }
        let mut g_dd = base_non_sp;
        g_dd.seq_initial_display_delay_minus_1 = Some(16);
        check_err(&g_dd, |e| {
            matches!(
                e,
                WriteError::ValueTooWide {
                    value: 16,
                    width_bits: 4
                }
            )
        });

        let mut g_dm = parse(&bits_bytes(|b| {
            tbits! { b; uvlc(1), f(0, 5), bit(0), f(5, 5), bit(1), uvlc(0), uvlc(0), f(0, 3), bit(0), f(0, 2), f(0, 3), bit(1), f(3, 4), f(3, 4), f(15, 4), f(7, 4), raw("001"), f(48000, 32), bit(1), uvlc(7), uvlc(9), bit(1) }
        }));
        let mut model = g_dm.decoder_model_info.unwrap();
        model.encoder_buffer_delay = u32::MAX;
        g_dm.decoder_model_info = Some(model);
        check_err(&g_dm, |e| {
            matches!(
                e,
                WriteError::ValueOutOfRange {
                    descriptor: "uvlc",
                    ..
                }
            )
        });
        let mut w3 = BitWriter::new();
        assert!(
            matches!(
                write_sequence_decoder_model_info(&mut w3, &model),
                Err(WriteError::ValueOutOfRange {
                    descriptor: "uvlc",
                    ..
                })
            ) && w3.bit_len() == 0
        );
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use crate::write::test_bits::{bits_bytes, reader_at_zero, tbits};
    use proptest::prelude::*;
    use splot_core::headers::sequence::parse_sequence_header_general;

    fn parse_ok(bytes: &[u8]) -> Option<SequenceHeaderGeneral> {
        parse_sequence_header_general(&mut reader_at_zero(bytes)).ok()
    }

    proptest! {
        #[test]
        fn roundtrip_general_header(
            p1 in (any::<bool>(), 0u32..16, 0u32..32, 0u32..32, 0u8..2, 0u32..4, 0u32..2, 0u32..8),
            p2 in (0u8..2, 0u32..4, 0u32..8, 0u8..2, any::<bool>(), any::<bool>(), 0u32..16, any::<bool>()),
            p3 in (any::<bool>(), any::<bool>(), any::<bool>(), proptest::collection::vec(0u8..2, 0..128)),
        ) {
            let (single, seq_id, profile, level, tier_bit, chroma, bit_depth, lcr) = p1;
            let (still, max_t, max_m, mono, crop, delay, delay_m1, dm) = p2;
            let (ml_p, tl_p, multi, dep_bits) = p3;
            let fixture = bits_bytes(|b| {
                tbits! { b; uvlc(seq_id), f(profile, 5), bit(u8::from(single)), f(level, 5) }
                if level > 3 && !single { b.bit(tier_bit); }
                tbits! { b; uvlc(chroma), uvlc(bit_depth) }
                let (mt, mm) = if single { (0, 0) } else {
                    tbits! { b; f(lcr, 3), bit(still), f(max_t, 2), f(max_m, 3) }
                    if max_m > 0 { b.f(max_m, u32::BITS - max_m.leading_zeros()); }
                    b.bit(mono);
                    (max_t, max_m)
                };
                tbits! { b; f(3, 4), f(3, 4), f(15, 4), f(7, 4), bit(u8::from(crop)) }
                if crop { tbits! { b; uvlc(0), uvlc(1), uvlc(2), uvlc(3) } }
                if !single {
                    b.bit(u8::from(delay));
                    if delay { b.f(delay_m1 & 0xF, 4); }
                    b.bit(u8::from(dm));
                    if dm { tbits! { b; f(48000, 32), bit(0) } }
                }
                let mut it = dep_bits.iter().copied();
                let mut next = || it.next().unwrap_or(0) & 1;
                if mm > 0 {
                    b.bit(u8::from(ml_p));
                    if ml_p { for c in 1..=mm { for _ in 0..=c { b.bit(next()); } } }
                }
                if mt > 0 {
                    b.bit(u8::from(tl_p));
                    if tl_p {
                        let me = if mm > 0 { b.bit(u8::from(multi)); multi } else { false };
                        for m in 0..=mm { if me || m == 0 { for c in 1..=mt { for _ in 0..=c { b.bit(next()); } } } }
                    }
                }
            });
            let Some(general) = parse_ok(&fixture) else { return Ok(()); };
            let mut w = BitWriter::new();
            write_sequence_header_general(&mut w, &general).unwrap();
            let bytes = w.into_bytes();
            let reparsed = parse_ok(&bytes).unwrap();
            prop_assert_eq!(&reparsed, &general);
            let mut w2 = BitWriter::new();
            write_sequence_header_general(&mut w2, &reparsed).unwrap();
            prop_assert_eq!(w2.into_bytes(), bytes);
        }
        #[test]
        fn writer_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..48)) {
            if let Some(g) = parse_ok(&bytes) {
                let _ = write_sequence_header_general(&mut BitWriter::new(), &g);
                let _ = write_cropping_window(&mut BitWriter::new(), &g);
                let _ = write_dependency_maps(&mut BitWriter::new(), &g);
            }
        }
    }
}
