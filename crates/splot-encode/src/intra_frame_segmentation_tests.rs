// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Source-activity and extended segmentation maps (§ 5.18.7.1, § 5.20.5.8,
//! § 5.20.7.2) and per-segment quantizer matrices (§ 5.18.6.2, § 7.14.4) in key
//! and inter frames.

use super::delta_q::{half_flat_frame, tpl_stream_of};
use super::*;
use splot_core::types::ObuType;

/// [`tpl_stream_of`] of half-flat frames with `segmentation = 1`.
fn segment_stream(
    mut config: Config,
    strength: u8,
    threads: usize,
) -> (Vec<Vec<u8>>, Vec<u8>, Vec<[bool; 7]>) {
    config
        .preset_overrides
        .push(("segmentation".into(), "1".into()));
    tpl_stream_of(config, strength, threads, half_flat_frame)
}

/// Frame with four distinct superblock regions (supporting both 64x64 and
/// 128x128 superblocks) to exercise every `segmentation = 2` feature on inter
/// frames:
/// - top-left (`x < 128, y < 128`): static identical region (`SEG_LVL_SKIP`)
/// - top-right (`x >= 128, y < 128`): static background with slight temporal
///   ripple (`SEG_LVL_GLOBALMV`)
/// - bottom-left (`x < 128, y >= 128`): strong moving texture (`ALT_Q`)
/// - bottom-right (`x >= 128, y >= 128`): moderate moving gradient (`ALT_Q`)
fn ext_seg_frame(config: &Config, index: u32) -> SourceFrame {
    let shift = config.bit_depth.bits() - 8;
    let peak = (1u16 << config.bit_depth.bits()) - 1;
    let luma = |x: usize, y: usize| -> u16 {
        let v8 = if y < 128 && x < 128 {
            // Flat static region across all frames -> SEG_LVL_SKIP.
            64u16
        } else if y < 128 {
            // Slight temporal change (delta ~12 in 8-bit) -> SEG_LVL_GLOBALMV.
            let base = (96 + ((x + y) & 15) * 3) as i32;
            let ripple = if index.is_multiple_of(2) { 0 } else { 12 };
            (base + ripple).clamp(0, 255) as u16
        } else if x < 128 {
            // High-variance moving texture -> high-activity ALT_Q segment.
            let dx = x.wrapping_add(index as usize * 17);
            let dy = y.wrapping_add(index as usize * 11);
            ((((dx * 37) ^ (dy * 53)) & 1) * 200 + 20) as u16
        } else {
            // Medium-variance moving gradient -> mid-activity ALT_Q segment.
            let dx = x.wrapping_add(index as usize * 23);
            ((dx * 5 + y * 3) % 220 + 16) as u16
        };
        (v8 << shift).min(peak)
    };
    let width = config.width as usize;
    let mut planes = panning_frame(config, index).planes().clone();
    for (i, sample) in planes[0].iter_mut().enumerate() {
        *sample = luma(i % width, i / width);
    }
    SourceFrame::new(config, u64::from(index), planes).unwrap()
}

/// Encodes a 4-frame sequence with `segmentation` (`0..=2`) and
/// `quant_matrices`, returning `(stream_bytes, recon, seq_header,
/// frame_headers, ext_seg_stats)`.
fn ext_segment_stream_mode(
    (chroma, bit_depth, qp): (PixelFormat, BitDepth, u16),
    segmentation: u8,
    quant_matrices: u8,
    strength: u8,
    threads: usize,
) -> (
    Vec<u8>,
    Vec<u8>,
    splot_core::headers::sequence::SequenceHeader,
    Vec<splot_core::headers::frame::FrameHeaderCore>,
    [u64; 5],
) {
    let mut cfg = config(264, 200, bit_depth, 6, qp);
    cfg.chroma = chroma;
    cfg.threads = splot_parallel::ThreadCount::from(threads);
    cfg.preset_overrides
        .push(("segmentation".into(), segmentation.to_string()));
    cfg.preset_overrides
        .push(("quant_matrices".into(), quant_matrices.to_string()));
    cfg.preset_overrides
        .push(("tpl_delta_q".into(), strength.to_string()));
    let coder = IntraFrameCoder::new(&cfg).unwrap();
    let seq = coder.sequence.clone();
    if threads == 1 {
        crate::tile_writer::CODED_EXT_SEG.set([0; 5]);
    }
    let (units, recon, cores, _) = super::carry::planned_stream_of(&cfg, coder, ext_seg_frame, qp);
    let stats = if threads == 1 {
        crate::tile_writer::CODED_EXT_SEG.get()
    } else {
        [0; 5]
    };
    (units, recon, seq, cores, stats)
}

/// Encodes a 4-frame sequence with `segmentation = 2` and `quant_matrices`.
fn ext_segment_stream(
    case: (PixelFormat, BitDepth, u16),
    quant_matrices: u8,
    strength: u8,
    threads: usize,
) -> (
    Vec<u8>,
    Vec<u8>,
    splot_core::headers::sequence::SequenceHeader,
    Vec<splot_core::headers::frame::FrameHeaderCore>,
    [u64; 5],
) {
    ext_segment_stream_mode(case, 2, quant_matrices, strength, threads)
}

/// `segmentation = 1` codes a map in every key and inter frame, alone and
/// over the temporal model's delta-q with quantizer matrices, at 4:2:0 and
/// 4:4:4 and 8 and 10 bits:
/// the stream decodes to the encoder recon with every loop filter coding in
/// some frame, has the same bytes on 1, 2 and 8 threads, and differs from
/// the stream without the map.
#[test]
fn segment_maps_decode_to_the_encoder_recon_on_any_thread_count() {
    each_case(
        [
            (BitDepth::Eight, PixelFormat::Yuv420, 0, "0"),
            (BitDepth::Ten, PixelFormat::Yuv444, 100, "1"),
        ],
        |(bit_depth, chroma, strength, quant_matrices)| {
            let mut config = config(136, 136, bit_depth, 9, 0);
            config.chroma = chroma;
            config
                .preset_overrides
                .push(("quant_matrices".into(), quant_matrices.into()));
            let name = format!("{bit_depth:?} {chroma:?} {strength}");
            let (units, recon, tools) = segment_stream(config.clone(), strength, 1);
            assert_same_samples(&decode(&units.concat()), &recon, &name);
            assert!(tools.iter().all(|t| t[6]), "{name}: {tools:?}");
            assert_eq!(tools.iter().any(|t| t[0]), strength > 0, "{name}");
            let used: [bool; 5] = core::array::from_fn(|i| tools.iter().any(|t| t[i + 1]));
            assert_eq!(used, [true; 5], "{name}: {tools:?}");
            let (off, _, off_tools) = tpl_stream_of(config.clone(), strength, 1, half_flat_frame);
            assert!(off != units && off_tools.iter().all(|t| !t[6]), "{name}");
            if strength > 0 {
                assert!(segment_stream(config, strength, 2).0 == units, "{name}: 2");
            }
        },
    );
}

/// `segmentation = 2` enables `enable_ext_seg` (16 segments), codes
/// `SEG_LVL_SKIP`, `SEG_LVL_GLOBALMV`, `segmentation_temporal_update = 1`,
/// `seg_id_ext_flag = 1`, and per-segment QM (`pic_qm_num_minus_1 = 3`) with
/// both built-in (`quant_matrices = 2`) and user (`quant_matrices = 4`)
/// matrices; decodes bit-for-bit to encoder recon and is byte-identical across
/// 1, 2, and 8 threads.
#[test]
fn ext_segmentation_exercises_skip_globalmv_temporal_ext_and_per_segment_qm() {
    let cases = [
        ((PixelFormat::Yuv420, BitDepth::Eight, 120u16), 0u8, 0u8),
        ((PixelFormat::Yuv444, BitDepth::Ten, 220u16), 2u8, 100u8),
        ((PixelFormat::Yuv422, BitDepth::Eight, 140u16), 4u8, 0u8),
    ];
    each_case(cases, |(case, quant_matrices, strength)| {
        let name = format!("{case:?} qm={quant_matrices} dq={strength}");
        let (units, recon, seq, cores, stats) =
            ext_segment_stream(case, quant_matrices, strength, 1);

        // Sequence header: enable_ext_seg = 1 (16 segments).
        let seq_seg = seq.segment.unwrap();
        assert!(seq_seg.enable_ext_seg, "{name}: enable_ext_seg must be set");
        assert_eq!(seq_seg.max_segments, 16, "{name}: max_segments");

        // Frame headers: key + inter segmentation & per-segment QM.
        let mut saw_key = false;
        let mut saw_inter_features = false;
        let mut saw_temporal_update = false;
        for core in cores
            .iter()
            .filter(|core| core.obu_type != ObuType::RegularTip)
        {
            let seg = core.segmentation_params.unwrap();
            assert!(seg.segmentation_enabled, "{name}");
            assert!(seg.segmentation_update_map, "{name}");
            if core.frame_is_intra == Some(true) {
                saw_key = true;
                assert!(!seg.segmentation_temporal_update, "{name}");
                assert_eq!(seg.last_active_seg_id, 8, "{name}");
            } else {
                if seg.seg_id_pre_skip
                    && seg.features[usize::from(crate::segmentation::GLOBALMV_SEGMENT)][2].enabled
                    && seg.features[usize::from(crate::segmentation::SKIP_SEGMENT)][1].enabled
                {
                    saw_inter_features = true;
                    assert_eq!(seg.last_active_seg_id, 9, "{name}");
                }
                if seg.segmentation_temporal_update {
                    saw_temporal_update = true;
                }
            }
            let qm = core.setup_qm_params.unwrap();
            if quant_matrices > 0 {
                assert!(qm.using_qmatrix, "{name}");
                assert_eq!(qm.pic_qm_num_minus_1, 3, "{name}: 4 per-segment QM sets");
                let lossless = core.lossless_info.as_ref().unwrap();
                let mut distinct: Vec<u8> =
                    lossless.seg_qm_levels[..8].iter().map(|l| l[0]).collect();
                distinct.sort_unstable();
                distinct.dedup();
                assert_eq!(
                    distinct.len(),
                    4,
                    "{name}: expected 4 distinct seg QM levels"
                );
                if quant_matrices == 4 {
                    assert_eq!(
                        qm.levels[0].qm_y,
                        crate::user_qm::USER_QM_LEVEL,
                        "{name}: set 0 must carry user QM level"
                    );
                }
            } else {
                assert!(!qm.using_qmatrix, "{name}");
            }
        }
        assert!(saw_key, "{name}");
        assert!(
            saw_inter_features,
            "{name}: SEG_LVL_SKIP + SEG_LVL_GLOBALMV"
        );
        assert!(saw_temporal_update, "{name}: segmentation_temporal_update");

        // Tile-level proof that every extended segmentation syntax path actually ran.
        assert!(stats[0] > 0, "{name}: SEG_LVL_SKIP leaves = {}", stats[0]);
        assert!(
            stats[1] > 0,
            "{name}: SEG_LVL_GLOBALMV leaves = {}",
            stats[1]
        );
        assert!(
            stats[2] > 0 && stats[3] > 0,
            "{name}: seg_id_predicted coded={}, hits={}",
            stats[2],
            stats[3]
        );
        assert!(
            stats[4] > 0,
            "{name}: seg_id_ext_flag=1 count = {}",
            stats[4]
        );

        // Encoder recon == splot decode bit-for-bit.
        assert_same_samples(&decode(&units), &recon, &name);

        // Byte-identical across 1, 2, and 8 threads.
        for threads in [2usize, 8] {
            let (mt_units, _, _, _, _) =
                ext_segment_stream(case, quant_matrices, strength, threads);
            assert!(mt_units == units, "{name}: {threads} threads differ");
        }

        // Differs from segmentation = 1 (and = 0 when quant_matrices == 0).
        let (seg1_units, _, _, seg1_cores, _) =
            ext_segment_stream_mode(case, 1, quant_matrices, strength, 1);
        assert!(seg1_units != units, "{name}: segmentation=2 matched =1");
        if quant_matrices > 0 {
            assert!(
                seg1_cores
                    .iter()
                    .filter(|core| core.obu_type != ObuType::RegularTip)
                    .all(|core| core.setup_qm_params.unwrap().pic_qm_num_minus_1 == 0),
                "{name}: segmentation=1 must keep pic_qm_num_minus_1 == 0"
            );
        } else {
            let (seg0_units, _, _, _, _) =
                ext_segment_stream_mode(case, 0, quant_matrices, strength, 1);
            assert!(seg0_units != units, "{name}: segmentation=2 matched =0");
        }
    });
}

#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_segment_maps_like_splot() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    for (bit_depth, strength) in [(BitDepth::Eight, 0), (BitDepth::Ten, 100)] {
        let (units, recon, _) = segment_stream(config(200, 136, bit_depth, 6, 0), strength, 2);
        let avm = avm_decode(&avmdec, &units, (200, 136), bit_depth, "segmentation");
        assert!(avm == recon, "{bit_depth:?} {strength}: AVM output differs");
    }
}

#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_ext_segmentation_and_per_segment_qm_like_splot() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    let cases = [
        ((PixelFormat::Yuv420, BitDepth::Eight, 120u16), 0u8, 0u8),
        ((PixelFormat::Yuv420, BitDepth::Ten, 220u16), 0u8, 100u8),
        ((PixelFormat::Yuv420, BitDepth::Eight, 140u16), 2u8, 0u8),
        ((PixelFormat::Yuv444, BitDepth::Ten, 200u16), 4u8, 100u8),
    ];
    for (case, quant_matrices, strength) in cases {
        let (units, recon, _, _, _) = ext_segment_stream(case, quant_matrices, strength, 2);
        let avm = avm_decode(&avmdec, &[units], (264, 200), case.1, "ext-segmentation");
        assert!(
            avm == recon,
            "{case:?} qm={quant_matrices} dq={strength}: AVM output differs"
        );
    }
}
