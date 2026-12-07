// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Extended-layer header tagging tests for inter and auxiliary encoder OBUs.

use super::tests::{Slots, sequence};
use super::*;
use splot_core::annexb::parse_annex_b_obus_partial;
use splot_core::headers::metadata::MetadataHdrCll;
use splot_core::headers::sequence::BitDepthIdc;

/// Non-zero `obu_xlayer_id` writes the 2-byte OBU header extension on inter,
/// SEF, MFH, content interpretation, BRT, and metadata OBUs, and rejects
/// global/out-of-range xlayer ids (§ 5.2.2, § 6.2.2).
#[test]
fn extended_layer_tags_all_inter_and_auxiliary_obus() {
    let seq = sequence(64, 64, BitDepthIdc::Eight, SuperblockSize::Block64x64);
    let view = CoreSeqView::from_sequence(&seq).unwrap();
    let slots = Slots::after_key(64, 64, 0);
    let refs = slots.view();
    let xlayer = ExtendedLayerId::from_bits(7);

    let inter = build_inter_frame_header(
        &view,
        &refs,
        &InterFrameParams {
            base_q_idx: 80,
            order_hint: 1,
            refresh_frame_flags: 1 << 1,
            show_frame: true,
            xlayer,
            ..InterFrameParams::default()
        },
    )
    .unwrap();
    let inter_obu = encode_inter_frame_obu(&inter, &[&[0x5a; 3]], 1).unwrap();
    let env = &parse_annex_b_obus_partial(&inter_obu).obus[0];
    assert!(env.header.has_header_extension);
    assert_eq!(env.header.header_size_bytes, 2);
    assert_eq!(env.header.extended_layer_id, xlayer);

    assert!(
        build_inter_frame_header(
            &view,
            &refs,
            &InterFrameParams {
                base_q_idx: 80,
                order_hint: 1,
                refresh_frame_flags: 1 << 1,
                show_frame: true,
                xlayer: GLOBAL_XLAYER_ID,
                ..InterFrameParams::default()
            },
        )
        .is_err()
    );

    let sef = encode_show_existing_frame_obu_in_xlayer(
        &view,
        0,
        None,
        None,
        ShowExistingFrameOptions {
            xlayer,
            ..ShowExistingFrameOptions::default()
        },
    )
    .unwrap();
    let sef_env = &parse_annex_b_obus_partial(&sef).obus[0];
    assert!(sef_env.header.has_header_extension);
    assert_eq!(sef_env.header.extended_layer_id, xlayer);
    assert!(
        encode_show_existing_frame_obu_in_xlayer(
            &view,
            0,
            None,
            None,
            ShowExistingFrameOptions {
                xlayer: GLOBAL_XLAYER_ID,
                ..ShowExistingFrameOptions::default()
            },
        )
        .is_err()
    );

    let mfh = encode_multi_frame_header_obu(xlayer, 0).unwrap();
    assert_eq!(
        parse_annex_b_obus_partial(&mfh).obus[0]
            .header
            .extended_layer_id,
        xlayer
    );
    assert!(encode_multi_frame_header_obu(GLOBAL_XLAYER_ID, 0).is_err());

    let ci =
        encode_content_interpretation_obu(&ContentInterpretation::progressive(), xlayer).unwrap();
    assert_eq!(
        parse_annex_b_obus_partial(&ci).obus[0]
            .header
            .extended_layer_id,
        xlayer
    );
    assert!(
        encode_content_interpretation_obu(&ContentInterpretation::progressive(), GLOBAL_XLAYER_ID)
            .is_err()
    );

    let brt = encode_buffer_removal_timing_obu(1, xlayer, TemporalLayerId::from_bits(1)).unwrap();
    let brt_env = &parse_annex_b_obus_partial(&brt).obus[0];
    assert!(brt_env.header.has_header_extension);
    assert_eq!(brt_env.header.extended_layer_id, xlayer);
    assert_eq!(brt_env.header.temporal_layer_id.get(), 1);
    assert!(encode_buffer_removal_timing_obu(1, GLOBAL_XLAYER_ID, TemporalLayerId::BASE).is_err());

    let cll = MetadataPayload::HdrCll(MetadataHdrCll {
        max_cll: 100,
        max_fall: 50,
    });
    let meta = encode_metadata_obu(
        MetadataType::HdrCll,
        cll.clone(),
        &[],
        MetadataObuScope {
            xlayer,
            ..MetadataObuScope::default()
        },
    )
    .unwrap();
    assert_eq!(
        parse_annex_b_obus_partial(&meta).obus[0]
            .header
            .extended_layer_id,
        xlayer
    );
    assert!(
        encode_metadata_obu(
            MetadataType::HdrCll,
            cll,
            &[],
            MetadataObuScope {
                xlayer: GLOBAL_XLAYER_ID,
                ..MetadataObuScope::default()
            },
        )
        .is_err()
    );

    let model = splot_core::headers::film_grain::FilmGrainModel::default();
    let fg = encode_film_grain_slot_obu(
        ChromaFormatIdc::Yuv420,
        3,
        ObuLayerScope {
            xlayer,
            tlayer: TemporalLayerId::from_bits(1),
            ..ObuLayerScope::default()
        },
        &model,
    )
    .unwrap();
    let fg_env = &parse_annex_b_obus_partial(&fg).obus[0];
    assert!(fg_env.header.has_header_extension);
    assert_eq!(fg_env.header.extended_layer_id, xlayer);
    assert_eq!(fg_env.header.temporal_layer_id.get(), 1);
    assert!(
        encode_film_grain_slot_obu(
            ChromaFormatIdc::Yuv420,
            3,
            ObuLayerScope {
                xlayer: GLOBAL_XLAYER_ID,
                ..ObuLayerScope::default()
            },
            &model,
        )
        .is_err()
    );
}
