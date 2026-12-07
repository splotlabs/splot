// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Property (no-panic) tests for the [`super`] frame-header parser.

use super::*;
use crate::headers::sequence::{
    CdefOnSkipTxfm, ChromaFormatIdc, FrameDimensionBits, FrameHeight, FrameWidth, LevelIdx,
    MLayerDependencyMap, SequenceSegmentConfig, SequenceTileConfig, TLayerDependencyMap, Tier,
};
use crate::segment::{MAX_SEGMENTS, SEG_LVL_MAX, SegmentFeature, SegmentInfo};
use crate::span::ByteOffset;
use crate::test_support::arbitrary_quant_seq;
use crate::tile::TileParams;
use crate::types::{EmbeddedLayerId, TemporalLayerId};
use proptest::prelude::*;

fn arbitrary_seq() -> impl Strategy<Value = SequenceHeader> {
    (
        arbitrary_quant_seq(),
        (1u8..=8, 0u8..=8, 0u8..=5, any::<[bool; 4]>(), 0u8..=2),
        (
            (1u8..=16, 1u8..=16),
            (1u32..=65536, 1u32..=65536),
            (0u8..=2, 0u8..=2, any::<bool>()),
        ),
        (
            any::<[bool; 4]>(),
            any::<u8>(),
            0..MAX_SEGMENTS,
            0..SEG_LVL_MAX,
            any::<i32>(),
        ),
        (
            any::<[bool; 4]>(),
            (0u32..=64, 0u32..=64, 0u8..=8, 0u8..=8),
            (0u32..=2048, 0u32..=2048),
            0u8..3,
            (any::<bool>(), 0u8..=3, any::<bool>(), 0u8..=31),
        ),
        (any::<[bool; 8]>(), 0u8..=3, 0u8..3, 0u8..4),
    )
        .prop_map(|(mut seq, general_in, dims, seg_in, tile_in, flt_in)| {
            let (num_ref_frames, order_hint_bits, lt_bits, flags, max_mlayer_id) = general_in;
            let (dim_bits, max_dims, scc) = dims;
            seq.general.monotonic_output_order_flag = flags[1];
            seq.general.single_picture_header_flag = flags[2];
            seq.general.max_mlayer_id = EmbeddedLayerId::from_bits(max_mlayer_id);
            seq.general.mlayer_dependency_map =
                MLayerDependencyMap::default_for(seq.general.max_mlayer_id);
            seq.general.tlayer_dependency_map =
                TLayerDependencyMap::default_for(TemporalLayerId::BASE, seq.general.max_mlayer_id);
            seq.general.frame_width_bits = FrameDimensionBits::from_minus_1(dim_bits.0 - 1);
            seq.general.frame_height_bits = FrameDimensionBits::from_minus_1(dim_bits.1 - 1);
            seq.general.max_frame_width = FrameWidth::from_minus_1(max_dims.0 - 1);
            seq.general.max_frame_height = FrameHeight::from_minus_1(max_dims.1 - 1);
            seq.general.chroma_format_idc = match flt_in.3 {
                0 => ChromaFormatIdc::Yuv420,
                1 => ChromaFormatIdc::Monochrome,
                2 => ChromaFormatIdc::Yuv444,
                _ => ChromaFormatIdc::Yuv422,
            };
            let sc = seq.screen_content.as_mut().unwrap();
            sc.seq_force_screen_content_tools = scc.0;
            sc.seq_force_integer_mv = scc.1;
            let inter = seq.inter.as_mut().unwrap();
            inter.num_ref_frames = num_ref_frames;
            inter.order_hint_bits = order_hint_bits;
            inter.long_term_frame_id_bits = lt_bits;
            inter.enable_short_refresh_frame_flags = flags[0];
            inter.enable_ref_frame_mvs = flags[0];
            inter.explicit_ref_frame_map = flags[1];
            inter.enable_bru = flags[2];
            inter.enable_tip = flags[0];
            inter.enable_tip_hole_fill = flags[1];
            inter.enable_refinemv = flags[2];
            inter.enable_tip_refinemv = flags[0] && (scc.1 != 0 || flags[2]);
            inter.seq_max_drl_bits_minus_1 = u32::from(scc.0);
            inter.allow_frame_max_drl_bits = scc.2;
            inter.allow_frame_max_bvp_drl_bits = scc.2;
            inter.seq_frame_motion_modes_present_flag = flags[2];
            inter.seq_enabled_motion_modes = [false, flags[0], flags[1], flags[2], false];
            inter.enable_opfl_refine = scc.1;
            inter.enable_bawp = flags[0];
            inter.enable_global_motion = flags[1];

            let mut features = [[SegmentFeature::DISABLED; SEG_LVL_MAX]; MAX_SEGMENTS];
            features[seg_in.2][seg_in.3] = SegmentFeature {
                enabled: true,
                data: seg_in.4,
            };
            seq.segment = Some(SequenceSegmentConfig {
                seq_seg_info_present_flag: seg_in.0[0],
                seq_allow_seg_info_change: Some(seg_in.0[1]),
                enable_ext_seg: seg_in.0[2],
                max_segments: seg_in.1,
                segment_info: seg_in.0[3].then_some(SegmentInfo {
                    num_segments: seg_in.1.min(MAX_SEGMENTS as u8),
                    features,
                }),
            });

            let p = seq.partition.as_mut().unwrap();
            p.use_128x128_superblock = tile_in.3 == 1;
            p.use_256x256_superblock = tile_in.3 == 2;
            let tq = seq.transform_quant_entropy.as_mut().unwrap();
            tq.enable_avg_cdf = tile_in.4.0;
            tq.avg_cdf_type = tile_in.4.1;
            seq.general.seq_tier = if tile_in.4.2 { Tier::High } else { Tier::Main };
            seq.general.seq_level_idx = LevelIdx::from_bits(tile_in.4.3);
            seq.tile = Some(SequenceTileConfig {
                seq_tile_info_present_flag: tile_in.0[0],
                allow_tile_info_change: Some(tile_in.0[1]),
                params: tile_in.0[2].then_some(TileParams {
                    tile_cols: tile_in.1.0,
                    tile_rows: tile_in.1.1,
                    tile_cols_log2: tile_in.1.2,
                    tile_rows_log2: tile_in.1.3,
                    sb_cols: tile_in.2.0,
                    sb_rows: tile_in.2.1,
                    uniform_spacing: tile_in.0[3],
                    covers_cols: true,
                    covers_rows: true,
                }),
                seq_sb_col_starts: std::sync::Arc::from(Vec::new()),
                seq_sb_row_starts: std::sync::Arc::from(Vec::new()),
            });

            let f = seq.filter.as_mut().unwrap();
            f.enable_cdef = flt_in.0[0];
            f.enable_gdf = flt_in.0[1];
            f.gdf_unit_matches_sb_size = flt_in.0[2];
            f.disable_loopfilters_across_tiles = flt_in.0[3];
            f.enable_restoration = flt_in.0[4];
            f.lr_pc_wiener_disabled = flt_in.0[5];
            f.lr_wiener_nonsep_disabled = flt_in.0[6];
            f.lr_uv_pc_wiener_disabled = flt_in.0[4];
            f.lr_uv_wiener_nonsep_disabled = flt_in.0[7];
            f.enable_ccso = flags[3];
            f.df_par_bits_minus_2 = flt_in.1;
            f.cdef_on_skip_txfm = match flt_in.2 {
                0 => CdefOnSkipTxfm::Adaptive,
                1 => CdefOnSkipTxfm::AlwaysOn,
                _ => CdefOnSkipTxfm::Disabled,
            };
            seq
        })
}

fn arbitrary_mfh_record(seq: &SequenceHeader, seq_id: SequenceHeaderId) -> MultiFrameHeaderRecord {
    use crate::hls::MfhFrameSize;
    let mut features = [[SegmentFeature::DISABLED; SEG_LVL_MAX]; MAX_SEGMENTS];
    features[0][0] = SegmentFeature {
        enabled: true,
        data: 1,
    };
    let mut rec = MultiFrameHeaderRecord::minimal(MfhId::from_raw(1), seq_id);
    rec.mfh_frame_size = Some(MfhFrameSize {
        width_bits: seq.general.frame_width_bits.get().clamp(1, 16),
        height_bits: seq.general.frame_height_bits.get().clamp(1, 16),
        width_minus_1: 0,
        height_minus_1: 0,
    });
    rec.mfh_seg_info_present_flag = true;
    rec.mfh_ext_seg_flag = Some(false);
    rec.mfh_allow_seg_info_change = Some(false);
    rec.mfh_segment_info = Some(SegmentInfo {
        num_segments: 8,
        features,
    });
    rec
}

proptest! {
    #[test]
    fn parse_frame_header_core_never_panics(
        data in proptest::collection::vec(any::<u8>(), 0..64),
        raw_type in 0u8..=31,
        first_picture in any::<bool>(),
    ) {
        let mut reader = BitReader::new(&data, ByteOffset::new(0));
        let input = FrameHeaderParseInput {
            obu_type: ObuType::from_raw(raw_type),
            obu_mlayer_id: EmbeddedLayerId::BASE,
            obu_tlayer_id: TemporalLayerId::BASE,
            first_picture_in_tu: first_picture,
            active_sequence: None,
            mfh_record: None,
            reference_state: FrameReferenceStateView::unknown(),
        };
        let _ = parse_frame_header_core(&mut reader, &input);
    }

    #[test]
    fn parse_core_body_with_sequence_never_panics(
        data in proptest::collection::vec(any::<u8>(), 0..96),
        raw_type in 0u8..=31,
        first_picture in any::<bool>(),
        seq in arbitrary_seq(),
    ) {
        let obu_type = ObuType::from_raw(raw_type);
        let mut reader = BitReader::new(&data, ByteOffset::new(0));
        if let Ok(prefix) = parse_frame_header_prefix(&mut reader, obu_type, Some(first_picture)) {
            let mut core = init_core_from_prefix(&prefix, obu_type, first_picture);
            let mfh = (!core.cur_mfh_id.is_zero())
                .then(|| SequenceHeaderId::try_new(0).map(|id| arbitrary_mfh_record(&seq, id)))
                .flatten();
            let _ = parse_core_body(&mut reader, &mut core, &seq, mfh.as_ref(), &FrameReferenceStateView::unknown());
            prop_assert!(reader.consumed_bits() <= (data.len() as u64) * 8);
        }
    }
}
