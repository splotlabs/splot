// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Header tests for extended segmentation (`enable_ext_seg`), `SEG_LVL_SKIP`,
//! `SEG_LVL_GLOBALMV`, `segmentation_temporal_update`, and per-segment
//! quantizer matrices (`pic_qm_num_minus_1 > 0`).

use super::*;
use crate::headers::tests::TestRefSlots;
use crate::headers::{InterFrameParams, SwitchFrameParams, build_inter_frame_header};
use splot_core::headers::frame::{
    FrameHeaderParseInput, ReferenceHeaderState, parse_frame_header_core,
};
use splot_core::headers::sequence::ChromaFormatIdc;

fn base_stream(ext_seg: bool, chroma: ChromaFormatIdc) -> (SequenceHeader, SequenceHeader) {
    let params = EncoderStreamParams {
        width: 136,
        height: 72,
        bit_depth: BitDepthIdc::Eight,
        chroma,
        sb_size: SuperblockSize::Block64x64,
        tools: EncoderToolFlags {
            ext_seg,
            ..EncoderToolFlags::default()
        },
    };
    let seq = build_encoder_sequence_header(&params).unwrap();
    let view = seq.clone();
    (seq, view)
}

fn slots_after_key() -> TestRefSlots {
    let mut s = TestRefSlots::empty(120);
    s.widths = [136; 8];
    s.heights = [72; 8];
    s.valid[0] = true;
    s
}

fn header_bytes(bits: &splot_core::headers::tile_group::RecordedFrameHeaderBits) -> Vec<u8> {
    let mut w = BitWriter::new();
    for i in 0..bits.num_frame_header_bits() {
        w.write_flag(bits.bit(i).unwrap()).unwrap();
    }
    w.into_bytes()
}

fn reparse_inter(
    encoded: &crate::headers::EncodedFrameHeader,
    seq: &SequenceHeader,
    refs: &ReferenceHeaderState,
) -> FrameHeaderCore {
    let bytes = header_bytes(&encoded.bits);
    let mut reader = BitReader::new(&bytes, ByteOffset::new(0));
    parse_frame_header_core(
        &mut reader,
        &FrameHeaderParseInput {
            obu_type: encoded.core.obu_type,
            obu_mlayer_id: encoded.mlayer,
            obu_tlayer_id: encoded.tlayer,
            first_picture_in_tu: true,
            active_sequence: Some(seq),
            mfh_record: None,
            reference_state: Some(refs),
        },
    )
    .unwrap()
}

#[test]
fn ext_seg_16_segments_and_per_segment_qm_round_trip_key_and_inter() {
    for chroma in [ChromaFormatIdc::Yuv420, ChromaFormatIdc::Monochrome] {
        let (seq, view) = base_stream(true, chroma);
        assert!(seq.segment.enable_ext_seg);
        assert_eq!(seq.segment.max_segments, 16);

        let mut alt_q = [None; MAX_SEGMENTS];
        for (i, slot) in alt_q.iter_mut().enumerate().take(12) {
            *slot = Some((i as i16 - 6) * 2);
        }
        let seg = EncoderSegmentation {
            alt_q,
            skip_mask: 1 << 13,
            globalmv_mask: 1 << 14,
            temporal_update: false,
        };
        let seg_indices: [u8; MAX_SEGMENTS] = core::array::from_fn(|i| (i % 4) as u8);
        let set = |qm_y, qm_u, qm_v| QmSetLevels { qm_y, qm_u, qm_v };
        let seg_qm = SegmentQmLevels {
            count: 4,
            levels: [set(8, 6, 7), set(6, 5, 5), set(7, 6, 6), set(9, 8, 8)],
            seg_indices,
        };
        let key_tx = KeyFrameTxParams {
            segmentation: Some(seg),
            segment_qm: Some(seg_qm),
            ..KeyFrameTxParams::default()
        };
        let key = build_key_frame_header(
            &view,
            120,
            0,
            &FrameFilterParams::default(),
            key_tx,
            &FrameTiles::default(),
        )
        .unwrap();
        let parsed_seg = key.segmentation_params.unwrap();
        assert!(parsed_seg.segmentation_enabled);
        assert!(parsed_seg.seg_id_pre_skip);
        assert_eq!(parsed_seg.last_active_seg_id, 14);
        assert!(parsed_seg.features[13][1].enabled);
        assert!(parsed_seg.features[14][2].enabled);
        assert!(!parsed_seg.segmentation_temporal_update);
        let parsed_qm = key.setup_qm_params.unwrap();
        assert!(parsed_qm.using_qmatrix);
        assert_eq!(parsed_qm.pic_qm_num_minus_1, 3);
        let lossless = key.lossless_info.as_ref().unwrap();
        let uv = |lvl| {
            if chroma == ChromaFormatIdc::Monochrome {
                0
            } else {
                lvl
            }
        };
        for i in 0..16 {
            let expected = seg_qm.levels[usize::from(seg_indices[i])];
            assert_eq!(
                lossless.seg_qm_levels[i],
                [expected.qm_y, uv(expected.qm_u), uv(expected.qm_u)]
            );
        }

        let slots = slots_after_key();
        let ref_state = slots.view();
        let mut inter_seg = seg;
        inter_seg.temporal_update = true;
        let inter_qm = SegmentQmLevels {
            count: 3,
            levels: [
                set(10, 9, 9),
                set(5, 4, 4),
                set(12, 11, 11),
                QmSetLevels::default(),
            ],
            seg_indices: core::array::from_fn(|i| (i % 3) as u8),
        };
        let inter = build_inter_frame_header(
            &view,
            &ref_state,
            &InterFrameParams {
                base_q_idx: 120,
                order_hint: 1,
                primary_slot: Some(0),
                refresh_frame_flags: 1,
                show_frame: true,
                tx: KeyFrameTxParams {
                    segmentation: Some(inter_seg),
                    segment_qm: Some(inter_qm),
                    ..KeyFrameTxParams::default()
                },
                ..InterFrameParams::default()
            },
        )
        .unwrap();
        let reparsed = reparse_inter(&inter, &seq, &ref_state);
        assert_eq!(reparsed, inter.core);
        let iseg = reparsed.segmentation_params.unwrap();
        assert!(iseg.segmentation_temporal_update);
        assert!(iseg.seg_id_pre_skip);
        assert_eq!(iseg.last_active_seg_id, 14);
        assert_eq!(reparsed.setup_qm_params.unwrap().pic_qm_num_minus_1, 2);
        let ilossless = reparsed.lossless_info.as_ref().unwrap();
        for i in 0..16 {
            let expected = inter_qm.levels[i % 3];
            assert_eq!(
                ilossless.seg_qm_levels[i],
                [expected.qm_y, uv(expected.qm_u), uv(expected.qm_u)]
            );
        }

        let bytes = header_bytes(&inter.bits);
        for trunc in 1..bytes.len() {
            let mut reader = BitReader::new(&bytes[..trunc], ByteOffset::new(0));
            let res = parse_frame_header_core(
                &mut reader,
                &FrameHeaderParseInput {
                    obu_type: inter.core.obu_type,
                    obu_mlayer_id: inter.mlayer,
                    obu_tlayer_id: inter.tlayer,
                    first_picture_in_tu: true,
                    active_sequence: Some(&seq),
                    mfh_record: None,
                    reference_state: Some(&ref_state),
                },
            );
            assert!(
                res.is_err()
                    || res.is_ok_and(|c| c.status != FrameHeaderParseStatus::InterHeaderComplete),
                "truncated header at {trunc} bytes must not parse completely"
            );
        }
    }
}

#[test]
fn invalid_ext_seg_temporal_and_segment_qm_headers_are_rejected() {
    let (_, view8) = base_stream(false, ChromaFormatIdc::Yuv420);
    let (_, view16) = base_stream(true, ChromaFormatIdc::Yuv420);
    let slots = slots_after_key();
    let ref_state = slots.view();

    let seg_over8 = EncoderSegmentation {
        skip_mask: 1 << 8,
        ..EncoderSegmentation::default()
    };
    assert!(
        build_key_frame_header(
            &view8,
            100,
            0,
            &FrameFilterParams::default(),
            KeyFrameTxParams {
                segmentation: Some(seg_over8),
                ..KeyFrameTxParams::default()
            },
            &FrameTiles::default(),
        )
        .is_err()
    );

    let temporal = EncoderSegmentation {
        temporal_update: true,
        ..EncoderSegmentation::alt_q_4([-4, 0, 4, 8])
    };
    assert!(
        build_key_frame_header(
            &view16,
            100,
            0,
            &FrameFilterParams::default(),
            KeyFrameTxParams {
                segmentation: Some(temporal),
                ..KeyFrameTxParams::default()
            },
            &FrameTiles::default(),
        )
        .is_err()
    );
    assert!(
        build_inter_frame_header(
            &view16,
            &ref_state,
            &InterFrameParams {
                base_q_idx: 100,
                order_hint: 1,
                primary_slot: None,
                refresh_frame_flags: 1,
                show_frame: true,
                tx: KeyFrameTxParams {
                    segmentation: Some(temporal),
                    ..KeyFrameTxParams::default()
                },
                ..InterFrameParams::default()
            },
        )
        .is_err()
    );
    let ras_seq = build_encoder_sequence_header(&EncoderStreamParams {
        width: 128,
        height: 128,
        bit_depth: BitDepthIdc::Eight,
        chroma: ChromaFormatIdc::Yuv420,
        sb_size: SuperblockSize::Block64x64,
        tools: EncoderToolFlags {
            ext_seg: true,
            long_term_frame_id_bits: 4,
            ..EncoderToolFlags::default()
        },
    })
    .unwrap();
    let ras_view = ras_seq.clone();
    let mut ras_slots = slots_after_key();
    ras_slots.widths = [128; 8];
    ras_slots.heights = [128; 8];
    ras_slots.long_term[0] = Some(3);
    let ras_refs = ras_slots.view();
    let ras_base = InterFrameParams {
        base_q_idx: 100,
        order_hint: 1,
        primary_slot: None,
        refresh_frame_flags: ((1 << ras_view.inter.num_ref_frames) - 1) & !1,
        show_frame: true,
        switch: Some(SwitchFrameParams::Ras { long_term_id: 3 }),
        tx: KeyFrameTxParams {
            segmentation: Some(EncoderSegmentation::alt_q_4([-4, 0, 4, 8])),
            ..KeyFrameTxParams::default()
        },
        ..InterFrameParams::default()
    };
    assert!(build_inter_frame_header(&ras_view, &ras_refs, &ras_base).is_ok());
    assert!(
        build_inter_frame_header(
            &ras_view,
            &ras_refs,
            &InterFrameParams {
                tx: KeyFrameTxParams {
                    segmentation: Some(temporal),
                    ..ras_base.tx
                },
                ..ras_base
            },
        )
        .is_err()
    );

    let all_lossless_seg = EncoderSegmentation {
        alt_q: [Some(-100); MAX_SEGMENTS],
        ..EncoderSegmentation::default()
    };
    assert!(matches!(
        build_key_frame_header(
            &view16,
            100,
            0,
            &FrameFilterParams::default(),
            KeyFrameTxParams {
                segmentation: Some(all_lossless_seg),
                ..KeyFrameTxParams::default()
            },
            &FrameTiles::default(),
        ),
        Err(EncoderHeaderError::LosslessWith {
            what: "segmentation"
        })
    ));
    assert!(
        build_key_frame_header(
            &view16,
            100,
            0,
            &FrameFilterParams::default(),
            KeyFrameTxParams {
                segmentation: Some(all_lossless_seg),
                delta_q_res: Some(0),
                ..KeyFrameTxParams::default()
            },
            &FrameTiles::default(),
        )
        .is_ok()
    );

    let set = |qm_y, qm_u, qm_v| QmSetLevels { qm_y, qm_u, qm_v };
    let valid_qm = SegmentQmLevels {
        count: 2,
        levels: [
            set(6, 5, 5),
            set(10, 9, 9),
            QmSetLevels::default(),
            QmSetLevels::default(),
        ],
        seg_indices: [0; MAX_SEGMENTS],
    };
    for tx in [
        KeyFrameTxParams {
            segment_qm: Some(valid_qm),
            ..KeyFrameTxParams::default()
        },
        KeyFrameTxParams {
            qm_levels: Some(set(8, 8, 8)),
            segment_qm: Some(valid_qm),
            segmentation: Some(EncoderSegmentation::alt_q_4([0; 4])),
            ..KeyFrameTxParams::default()
        },
        KeyFrameTxParams {
            segment_qm: Some(SegmentQmLevels {
                count: 0,
                levels: [QmSetLevels::default(); 4],
                seg_indices: [0; MAX_SEGMENTS],
            }),
            segmentation: Some(EncoderSegmentation::alt_q_4([0; 4])),
            ..KeyFrameTxParams::default()
        },
        KeyFrameTxParams {
            segment_qm: Some(SegmentQmLevels {
                count: 5,
                levels: [set(1, 1, 1), set(2, 2, 2), set(3, 3, 3), set(4, 4, 4)],
                seg_indices: [0; MAX_SEGMENTS],
            }),
            segmentation: Some(EncoderSegmentation::alt_q_4([0; 4])),
            ..KeyFrameTxParams::default()
        },
        KeyFrameTxParams {
            segment_qm: Some(SegmentQmLevels {
                count: 2,
                levels: [
                    set(8, 8, 8),
                    set(16, 10, 10),
                    QmSetLevels::default(),
                    QmSetLevels::default(),
                ],
                seg_indices: [0; MAX_SEGMENTS],
            }),
            segmentation: Some(EncoderSegmentation::alt_q_4([0; 4])),
            ..KeyFrameTxParams::default()
        },
        KeyFrameTxParams {
            segment_qm: Some(SegmentQmLevels {
                count: 1,
                levels: [
                    set(8, 8, 8),
                    set(1, 0, 0),
                    QmSetLevels::default(),
                    QmSetLevels::default(),
                ],
                seg_indices: [0; MAX_SEGMENTS],
            }),
            segmentation: Some(EncoderSegmentation::alt_q_4([0; 4])),
            ..KeyFrameTxParams::default()
        },
        KeyFrameTxParams {
            segment_qm: Some(SegmentQmLevels {
                count: 2,
                levels: [
                    set(8, 8, 8),
                    set(10, 10, 10),
                    QmSetLevels::default(),
                    QmSetLevels::default(),
                ],
                seg_indices: {
                    let mut idx = [0u8; MAX_SEGMENTS];
                    idx[3] = 2;
                    idx
                },
            }),
            segmentation: Some(EncoderSegmentation::alt_q_4([0; 4])),
            ..KeyFrameTxParams::default()
        },
    ] {
        assert!(
            build_key_frame_header(
                &view8,
                100,
                0,
                &FrameFilterParams::default(),
                tx,
                &FrameTiles::default(),
            )
            .is_err(),
            "expected error for {tx:?}"
        );
    }

    assert!(matches!(
        build_key_frame_header(
            &view8,
            0,
            0,
            &FrameFilterParams::default(),
            KeyFrameTxParams {
                tx_mode: TxMode::Only4x4,
                segment_qm: Some(SegmentQmLevels {
                    count: 1,
                    levels: [
                        set(8, 8, 8),
                        QmSetLevels::default(),
                        QmSetLevels::default(),
                        QmSetLevels::default()
                    ],
                    seg_indices: [0; MAX_SEGMENTS],
                }),
                ..KeyFrameTxParams::default()
            },
            &FrameTiles::default(),
        ),
        Err(EncoderHeaderError::LosslessWith {
            what: "quantizer matrices"
        })
    ));

    let sep_params = EncoderStreamParams {
        width: 136,
        height: 72,
        bit_depth: BitDepthIdc::Eight,
        chroma: ChromaFormatIdc::Yuv420,
        sb_size: SuperblockSize::Block64x64,
        tools: EncoderToolFlags {
            ext_seg: true,
            plane_delta_q: [0, 1, 0],
            ..EncoderToolFlags::default()
        },
    };
    let sep_seq = build_encoder_sequence_header(&sep_params).unwrap();
    let sep_seg = SegmentQmLevels {
        count: 2,
        levels: [
            set(14, 12, 10),
            set(11, 9, 8),
            QmSetLevels::default(),
            QmSetLevels::default(),
        ],
        seg_indices: [0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1, 0, 1],
    };
    let sep_key = build_key_frame_header(
        &sep_seq,
        100,
        0,
        &FrameFilterParams::default(),
        KeyFrameTxParams {
            segmentation: Some(EncoderSegmentation::alt_q_4([-4, 0, 4, 8])),
            segment_qm: Some(sep_seg),
            ..KeyFrameTxParams::default()
        },
        &FrameTiles::default(),
    )
    .unwrap();
    let sep_info = sep_key.lossless_info.as_ref().unwrap();
    assert_eq!(sep_info.seg_qm_levels[0], [14, 12, 10]);
    assert_eq!(sep_info.seg_qm_levels[1], [11, 9, 8]);
}

#[test]
fn choose_primary_ref_frame_syncs_segmentation_syntax_with_parser() {
    let (seq, view) = base_stream(true, ChromaFormatIdc::Yuv420);
    let seg = EncoderSegmentation::alt_q_4([-4, 0, 4, 8]);
    let mut inter_slots = slots_after_key();
    inter_slots.is_inter[0] = true;
    let inter_refs = inter_slots.view();
    let header_with_primary = build_inter_frame_header(
        &view,
        &inter_refs,
        &InterFrameParams {
            base_q_idx: 120,
            order_hint: 1,
            primary_slot: None,
            refresh_frame_flags: 1,
            show_frame: true,
            tx: KeyFrameTxParams {
                choose_primary_ref_frame: true,
                segmentation: Some(EncoderSegmentation {
                    temporal_update: true,
                    ..seg
                }),
                ..KeyFrameTxParams::default()
            },
            ..InterFrameParams::default()
        },
    )
    .unwrap();
    let reparsed = reparse_inter(&header_with_primary, &seq, &inter_refs);
    assert_eq!(reparsed, header_with_primary.core);
    assert!(
        reparsed
            .segmentation_params
            .unwrap()
            .segmentation_temporal_update
    );

    let key_slots = slots_after_key();
    let key_refs = key_slots.view();
    let header_without_primary = build_inter_frame_header(
        &view,
        &key_refs,
        &InterFrameParams {
            base_q_idx: 120,
            order_hint: 1,
            primary_slot: None,
            refresh_frame_flags: 1,
            show_frame: true,
            tx: KeyFrameTxParams {
                choose_primary_ref_frame: true,
                segmentation: Some(seg),
                ..KeyFrameTxParams::default()
            },
            ..InterFrameParams::default()
        },
    )
    .unwrap();
    let reparsed_key = reparse_inter(&header_without_primary, &seq, &key_refs);
    assert_eq!(reparsed_key, header_without_primary.core);
    assert!(
        !reparsed_key
            .segmentation_params
            .unwrap()
            .segmentation_temporal_update
    );
}

fn radial_matrix(
    w: usize,
    h: usize,
    slope: usize,
) -> splot_core::headers::quantizer_matrix::UserDefinedQmPlane {
    let mut values = Vec::with_capacity(w * h);
    for row in 0..h {
        let fy = row * (8 / h);
        for col in 0..w {
            let fx = col * (8 / w);
            let r2 = fx * fx + fy * fy;
            values.push((32 + (r2 * slope + 49) / 98) as u8);
        }
    }
    splot_core::headers::quantizer_matrix::UserDefinedQmPlane::new(w as u8, h as u8, values)
}

fn symmetric_3plane_obu(level: u8) -> splot_core::headers::quantizer_matrix::QuantizerMatrixObu {
    use splot_core::headers::quantizer_matrix::{
        FundamentalQmTransform, QuantizerMatrixLevel, QuantizerMatrixObu, UserDefinedQmTransform,
    };
    let transforms = FundamentalQmTransform::ALL
        .into_iter()
        .map(|transform| {
            let (w, h) = transform.dimensions();
            let y = radial_matrix(usize::from(w), usize::from(h), 40);
            let uv = radial_matrix(usize::from(w), usize::from(h), 24);
            UserDefinedQmTransform::new(transform, vec![y, uv.clone(), uv])
        })
        .collect();
    QuantizerMatrixObu::new(
        1u16 << level,
        true,
        vec![QuantizerMatrixLevel::user_defined(level, transforms)],
    )
}

fn monochrome_obu(level: u8) -> splot_core::headers::quantizer_matrix::QuantizerMatrixObu {
    use splot_core::headers::quantizer_matrix::{
        FundamentalQmTransform, QuantizerMatrixLevel, QuantizerMatrixObu, UserDefinedQmTransform,
    };
    let transforms = FundamentalQmTransform::ALL
        .into_iter()
        .map(|transform| {
            let (w, h) = transform.dimensions();
            let y = radial_matrix(usize::from(w), usize::from(h), 40);
            UserDefinedQmTransform::new(transform, vec![y])
        })
        .collect();
    QuantizerMatrixObu::new(
        1u16 << level,
        false,
        vec![QuantizerMatrixLevel::user_defined(level, transforms)],
    )
}

#[test]
fn encode_quantizer_matrix_obu_round_trips_compact_3plane_and_monochrome() {
    use crate::headers::{ObuLayerScope, encode_quantizer_matrix_obu};
    use crate::write::{BitWriter, write_quantizer_matrix};
    use splot_core::annexb::parse_annex_b_obus_partial;
    use splot_core::bitio::BitReader;
    use splot_core::headers::quantizer_matrix::parse_quantizer_matrix;
    use splot_core::headers::sequence::ChromaFormatIdc;
    use splot_core::obu::{
        ParsedObu, PayloadStatus, dispatch_obu_payload_observed, finish_obu_payload,
    };
    use splot_core::span::ByteOffset;
    use splot_core::syntax::{SyntaxLimits, SyntaxRecorder, SyntaxValue};
    use splot_core::types::{EmbeddedLayerId, ObuType, TemporalLayerId};

    let model = symmetric_3plane_obu(8);
    let obu =
        encode_quantizer_matrix_obu(ChromaFormatIdc::Yuv420, ObuLayerScope::default(), &model)
            .unwrap();
    let parsed = parse_annex_b_obus_partial(&obu);
    assert!(parsed.error.is_none());
    let [env] = &parsed.obus[..] else {
        panic!("expected one OBU");
    };
    assert_eq!(env.header.obu_type, ObuType::QuantizationMatrix);
    assert_eq!(env.header.embedded_layer_id, EmbeddedLayerId::BASE);
    assert_eq!(env.header.temporal_layer_id, TemporalLayerId::BASE);

    let mut recorder = SyntaxRecorder::new(SyntaxLimits::new(1024, 16));
    let PayloadStatus::Parsed(ParsedObu::QuantizationMatrix(decoded)) =
        dispatch_obu_payload_observed(env.header, env.payload, ByteOffset::new(0), &mut recorder)
            .unwrap()
    else {
        panic!("expected parsed QM");
    };
    assert_eq!(*decoded, model);
    let trace = recorder.finish();
    let count_true = |name: &str| {
        trace
            .fields_read()
            .filter(|f| f.name == name && f.value == SyntaxValue::Bool(true))
            .count()
    };
    assert_eq!(count_true("qm_8x8_is_symmetric"), 2);
    assert_eq!(count_true("qm_4x8_is_transpose_of_8x4"), 2);
    assert_eq!(count_true("qm_copy_from_previous_plane"), 3);
    let mut long_w = BitWriter::new();
    write_quantizer_matrix(&mut long_w, &model).unwrap();
    assert!(env.payload.len() < long_w.into_bytes().len());

    let mono = monochrome_obu(4);
    let mono_obu =
        encode_quantizer_matrix_obu(ChromaFormatIdc::Monochrome, ObuLayerScope::default(), &mono)
            .unwrap();
    let mono_env = &parse_annex_b_obus_partial(&mono_obu).obus[0];
    let mut reader = BitReader::new(mono_env.payload, ByteOffset::new(0));
    let mono_decoded = parse_quantizer_matrix(&mut reader).unwrap();
    finish_obu_payload(&mut reader, mono_env.payload, false).unwrap();
    assert_eq!(mono_decoded, mono);
}

#[test]
fn encode_quantizer_matrix_obu_round_trips_asymmetric_extreme_values() {
    use crate::headers::{ObuLayerScope, encode_quantizer_matrix_obu};
    use splot_core::annexb::parse_annex_b_obus_partial;
    use splot_core::bitio::BitReader;
    use splot_core::headers::quantizer_matrix::{
        FundamentalQmTransform, QuantizerMatrixLevel, QuantizerMatrixObu, UserDefinedQmPlane,
        UserDefinedQmTransform, parse_quantizer_matrix,
    };
    use splot_core::headers::sequence::ChromaFormatIdc;
    use splot_core::obu::finish_obu_payload;
    use splot_core::span::ByteOffset;

    let make_plane = |w: usize, h: usize, seed: usize| {
        let values = (0..w * h)
            .map(|i| match (i + seed) % 5 {
                0 => 1u8,
                1 => 255,
                2 => 32,
                3 => 160,
                _ => ((i * 13 + seed * 7) % 255 + 1) as u8,
            })
            .collect();
        UserDefinedQmPlane::new(w as u8, h as u8, values)
    };
    let transforms = FundamentalQmTransform::ALL
        .into_iter()
        .enumerate()
        .map(|(t, transform)| {
            let (w, h) = transform.dimensions();
            let planes = (0..3)
                .map(|p| make_plane(usize::from(w), usize::from(h), t * 11 + p * 3 + 1))
                .collect();
            UserDefinedQmTransform::new(transform, planes)
        })
        .collect();
    let model = QuantizerMatrixObu::new(
        1u16 << 14,
        true,
        vec![QuantizerMatrixLevel::user_defined(14, transforms)],
    );
    let obu =
        encode_quantizer_matrix_obu(ChromaFormatIdc::Yuv444, ObuLayerScope::default(), &model)
            .unwrap();
    let env = &parse_annex_b_obus_partial(&obu).obus[0];
    let mut reader = BitReader::new(env.payload, ByteOffset::new(0));
    let decoded = parse_quantizer_matrix(&mut reader).unwrap();
    finish_obu_payload(&mut reader, env.payload, false).unwrap();
    assert_eq!(decoded, model);
}

#[test]
fn encode_quantizer_matrix_obu_rejects_invalid_models() {
    use crate::headers::{ObuLayerScope, encode_quantizer_matrix_obu};
    use splot_core::headers::sequence::ChromaFormatIdc;

    let base = ObuLayerScope::default();
    let model = symmetric_3plane_obu(8);

    assert!(encode_quantizer_matrix_obu(ChromaFormatIdc::Monochrome, base, &model).is_err());
    assert!(
        encode_quantizer_matrix_obu(ChromaFormatIdc::Yuv420, base, &monochrome_obu(8)).is_err()
    );
    let mut bad_bitmap = model.clone();
    bad_bitmap.qm_bit_map = 1u16 << 15;
    assert!(encode_quantizer_matrix_obu(ChromaFormatIdc::Yuv420, base, &bad_bitmap).is_err());
    let mut bad_planes = model.clone();
    bad_planes.num_planes = 1;
    assert!(encode_quantizer_matrix_obu(ChromaFormatIdc::Yuv420, base, &bad_planes).is_err());
    let mut zero_in_copied_v = model.clone();
    zero_in_copied_v.levels[0].matrices.as_mut().unwrap()[0].planes[2].values[63] = 0;
    assert!(encode_quantizer_matrix_obu(ChromaFormatIdc::Yuv420, base, &zero_in_copied_v).is_err());
    let mut zero_in_4x8 = model;
    zero_in_4x8.levels[0].matrices.as_mut().unwrap()[2].planes[0].values[7] = 0;
    assert!(encode_quantizer_matrix_obu(ChromaFormatIdc::Yuv420, base, &zero_in_4x8).is_err());
}

#[test]
fn encode_quantizer_matrix_obu_truncations_error_without_panic() {
    use crate::headers::{ObuLayerScope, encode_quantizer_matrix_obu};
    use splot_core::annexb::parse_annex_b_obus_partial;
    use splot_core::bitio::BitReader;
    use splot_core::headers::quantizer_matrix::parse_quantizer_matrix;
    use splot_core::headers::sequence::ChromaFormatIdc;
    use splot_core::obu::finish_obu_payload;
    use splot_core::span::ByteOffset;

    let obu = encode_quantizer_matrix_obu(
        ChromaFormatIdc::Yuv420,
        ObuLayerScope::default(),
        &symmetric_3plane_obu(8),
    )
    .unwrap();
    let env = &parse_annex_b_obus_partial(&obu).obus[0];
    for len in 0..env.payload.len() {
        let slice = &env.payload[..len];
        let mut reader = BitReader::new(slice, ByteOffset::new(0));
        let res = parse_quantizer_matrix(&mut reader)
            .and_then(|_| finish_obu_payload(&mut reader, slice, false));
        assert!(res.is_err(), "truncated payload len {len} must error");
    }
}
