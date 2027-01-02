// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Source-activity and extended segmentation maps (§ 5.18.7.1, § 5.20.5.8,
//! § 5.20.7.2) and per-segment quantizer matrices (§ 5.18.6.2, § 7.14.4) in key
//! and inter frames.

use super::delta_q::{half_quiet_frame, tpl_stream_of};
use super::intra_tools::tiled_text;
use super::*;
use splot_core::types::ObuType;

/// [`tpl_stream_of`] of [`half_quiet_frame`] with `segmentation = 1`.
fn segment_stream(
    mut config: Config,
    strength: u8,
    threads: usize,
) -> (Vec<Vec<u8>>, Vec<u8>, Vec<[bool; 7]>) {
    config
        .preset_overrides
        .push(("segmentation".into(), "1".into()));
    tpl_stream_of(config, strength, threads, half_quiet_frame)
}

/// [`half_quiet_frame`] with [`tiled_text`] luma in its right half. Skipped
/// IntraBC leaves of the text take the segment of the quiet half (§ 5.20.5.8),
/// and the `CHROMA_PART` leaves over them inherit it.
fn half_text_frame(config: &Config, index: u32) -> SourceFrame {
    let mut planes = half_quiet_frame(config, index).samples();
    let text = tiled_text(config, index).samples();
    let width = config.width as usize;
    for (row, text) in planes[0].chunks_mut(width).zip(text[0].chunks(width)) {
        row[width / 2..].copy_from_slice(&text[width / 2..]);
    }
    SourceFrame::new(config, u64::from(index), planes).unwrap()
}

/// The [`tpl_stream_of`] stream of [`half_text_frame`] with `segmentation`
/// and IntraBC.
fn text_segment_stream(segmentation: &str) -> (Vec<Vec<u8>>, Vec<u8>) {
    let mut config = config(200, 136, BitDepth::Eight, 9, 0);
    for (field, value) in [
        ("segmentation", segmentation),
        ("xpsnr_aq", "100"),
        ("intrabc", "true"),
    ] {
        config.preset_overrides.push((field.into(), value.into()));
    }
    let (units, recon, _) = tpl_stream_of(config, 0, 1, half_text_frame);
    (units, recon)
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
            64u16
        } else if y < 128 {
            let base = (96 + ((x + y) & 15) * 3) as i32;
            let ripple = if index.is_multiple_of(2) { 0 } else { 12 };
            (base + ripple).clamp(0, 255) as u16
        } else if x < 128 {
            let dx = x.wrapping_add(index as usize * 17);
            let dy = y.wrapping_add(index as usize * 11);
            ((((dx * 37) ^ (dy * 53)) & 1) * 200 + 20) as u16
        } else {
            let dx = x.wrapping_add(index as usize * 23);
            ((dx * 5 + y * 3) % 220 + 16) as u16
        };
        (v8 << shift).min(peak)
    };
    let width = config.width as usize;
    let base = panning_frame(config, index);
    let mut planes = base.samples();
    let sizes = base.plane_sizes();
    for (i, sample) in planes[0].iter_mut().enumerate() {
        *sample = luma(i % width, i / width);
    }
    let mid = (128u16 << shift).min(peak);
    for plane_idx in 1..planes.len() {
        let cw = sizes[plane_idx].width();
        let ch = sizes[plane_idx].height();
        let sub_y = usize::from(ch * 2 <= config.height as usize);
        let static_rows = (128usize >> sub_y).min(ch);
        planes[plane_idx][..static_rows * cw].fill(mid);
    }
    SourceFrame::new(config, u64::from(index), planes).unwrap()
}

/// Encodes a 5-frame sequence with `segmentation` (`0..=2`), `quant_matrices`,
/// and non-empty superblock `delta_q` offsets when `strength > 0`.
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
    let mut cfg = config(264, 200, bit_depth, 9, qp);
    cfg.preset_overrides
        .push(("max_block_log2".into(), "7".into()));
    cfg.chroma = chroma;
    cfg.threads = splot_parallel::ThreadCount::from(threads);
    cfg.preset_overrides
        .push(("segmentation".into(), segmentation.to_string()));
    cfg.preset_overrides.push(("xpsnr_aq".into(), "100".into()));
    cfg.preset_overrides
        .push(("quant_matrices".into(), quant_matrices.to_string()));
    cfg.preset_overrides
        .push(("tpl_delta_q".into(), strength.to_string()));
    let mut coder = IntraFrameCoder::new(&cfg).unwrap();
    let seq = coder.sequence.clone();
    if threads == 1 {
        crate::tile_writer::CODED_EXT_SEG.set([0; 5]);
    }
    let mini_gop = coder.preset.mini_gop_size.min(4);
    let mut planner =
        crate::gop::GopPlanner::new(cfg.keyint, mini_gop).with_intra_only(coder.preset.intra_only);
    let (mut units, mut recons, mut cores) =
        (Vec::new(), std::collections::BTreeMap::new(), Vec::new());
    let mut queued = 5usize;
    let logs = (0..17 * 13).map(|at| crate::tpl::BlockLog {
        log2: 0,
        weight: 1,
        visibility: if at % 17 < 8 { 2048 } else { 1024 },
    });
    let logs: Vec<_> = logs.collect();
    coder.set_block_importance(crate::tpl::BlockImportance {
        grid: (17, 13, 16),
        strength: 0,
        xpsnr_aq: 100,
        is_screen: false,
        deep_block_tpl: false,
        frames: (0..queued as u64).map(|at| (at, logs.clone())).collect(),
    });
    while let Some(len) = planner.next_len(queued, true) {
        queued -= len;
        for step in planner.plan(len).unwrap() {
            match step {
                crate::gop::GopStep::Code(plan) => {
                    let source = ext_seg_frame(&cfg, plan.display_index as u32);
                    let sb_quant = if strength > 0 {
                        super::delta_q::offsets(&cfg, plan.display_index as usize)
                    } else {
                        Vec::new()
                    };
                    let mut coded = coder.code_frame(&source, &plan, qp, &sb_quant).unwrap();
                    cores.push(
                        coded
                            .tip_output
                            .as_deref()
                            .cloned()
                            .unwrap_or_else(|| coded.reference.as_ref().unwrap().0.clone()),
                    );
                    coder.commit(&mut coded).unwrap();
                    recons.insert(plan.display_index, recon_bytes(&coded, cfg.bit_depth));
                    units.extend(coded.temporal_unit);
                }
                crate::gop::GopStep::ShowExisting {
                    slot,
                    display_index,
                    ..
                } => {
                    units.extend(
                        coder
                            .show_existing_frame(
                                slot,
                                None,
                                crate::gop::ShowExistingFlags::REGULAR,
                                display_index,
                            )
                            .unwrap(),
                    );
                }
            }
        }
    }
    let recon = recons.into_values().flatten().collect();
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
            config
                .preset_overrides
                .push(("xpsnr_aq".into(), "100".into()));
            let name = format!("{bit_depth:?} {chroma:?} {strength}");
            let (units, recon, tools) = segment_stream(config.clone(), strength, 1);
            assert_same_samples(&decode(&units.concat()), &recon, &name);
            let stream_bytes = units.concat();
            let tip_count = splot_core::annexb::parse_annex_b_obus_partial(&stream_bytes)
                .obus
                .iter()
                .filter(|obu| obu.header.obu_type == ObuType::RegularTip)
                .count();
            assert_eq!(
                tools.iter().filter(|&&t| !t[6]).count(),
                tip_count,
                "{name}: {tools:?}"
            );
            assert!(
                tools.iter().filter(|&&t| !t[6]).all(|&t| t == [false; 7]),
                "{name}: {tools:?}"
            );
            assert!(tools.iter().any(|t| t[6]), "{name}: {tools:?}");
            assert_eq!(tools.iter().any(|t| t[0]), strength > 0, "{name}");
            let used: [bool; 5] = core::array::from_fn(|i| tools.iter().any(|t| t[i + 1]));
            assert_eq!(used, [true; 5], "{name}: {tools:?}");
            let (off, _, off_tools) = tpl_stream_of(config.clone(), strength, 1, half_quiet_frame);
            assert!(off != units && off_tools.iter().all(|t| !t[6]), "{name}");
            if strength > 0 {
                assert!(segment_stream(config, strength, 2).0 == units, "{name}: 2");
            }
        },
    );
}

/// A `CHROMA_PART` leaf deblocks at the qindex of the segment it inherits
/// from its luma leaf, not at that of its superblock (§ 7.17.5).
#[test]
fn chroma_leaves_deblock_at_the_segment_of_their_luma_leaf() {
    each_case(["1", "2"], |segmentation| {
        let (units, recon) = text_segment_stream(segmentation);
        assert_same_samples(&decode(&units.concat()), &recon, segmentation);
    });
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

        let seq_seg = seq.segment;
        assert!(seq_seg.enable_ext_seg, "{name}: enable_ext_seg must be set");
        assert_eq!(seq_seg.max_segments, 16, "{name}: max_segments");

        let mut saw_key = false;
        let mut saw_inter_features = false;
        let mut saw_temporal_update = false;
        let mut saw_delta_q = false;
        for core in cores
            .iter()
            .filter(|core| core.obu_type != ObuType::RegularTip)
        {
            if core.delta_q_params.is_some_and(|dq| dq.delta_q_present) {
                saw_delta_q = true;
            }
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
                    assert!(
                        crate::user_qm::USER_QM_LEVELS.contains(&qm.levels[0].qm_y),
                        "{name}: set 0 ({}) must lie in USER_QM_LEVELS",
                        qm.levels[0].qm_y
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
        assert_eq!(saw_delta_q, strength > 0, "{name}: delta_q_present");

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

        assert_same_samples(&decode(&units), &recon, &name);

        for threads in [2usize, 8] {
            let (mt_units, _, _, _, _) =
                ext_segment_stream(case, quant_matrices, strength, threads);
            assert!(mt_units == units, "{name}: {threads} threads differ");
        }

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
fn ext_segmentation_keeps_globalmv_lambda_neutral_and_respects_chroma_changes() {
    let mut preset = *crate::test_support::tool_row(6);
    preset.segmentation = 2;
    let mut inter_header = crate::headers::EncoderSegmentation::default();
    inter_header.alt_q[0] = Some(-10);
    inter_header.globalmv_mask = 1 << crate::segmentation::GLOBALMV_SEGMENT;
    assert_eq!(
        crate::segmentation::segment_lambda_log2(
            &preset,
            Some(&inter_header),
            crate::segmentation::GLOBALMV_SEGMENT,
        ),
        0
    );
    let mut intra_header = crate::headers::EncoderSegmentation::default();
    intra_header.alt_q[usize::from(crate::segmentation::GLOBALMV_SEGMENT)] = Some(10);
    assert!(
        crate::segmentation::segment_lambda_log2(
            &preset,
            Some(&intra_header),
            crate::segmentation::GLOBALMV_SEGMENT,
        ) > 0
    );

    let mut cfg = config(128, 128, BitDepth::Eight, 6, 120);
    cfg.threads = splot_parallel::ThreadCount::from(1usize);
    cfg.preset_overrides
        .push(("segmentation".into(), "2".into()));
    cfg.preset_overrides.push(("xpsnr_aq".into(), "100".into()));
    let mut coder = IntraFrameCoder::new(&cfg).unwrap();
    let mut base_planes = panning_frame(&cfg, 0).samples();
    base_planes[0].fill(64);
    base_planes[1].fill(16);
    base_planes[2].fill(128);
    let f0 = SourceFrame::new(&cfg, 0, base_planes.clone()).unwrap();
    let mut changed_planes = base_planes;
    changed_planes[1].fill(240);
    let f1 = SourceFrame::new(&cfg, 1, changed_planes).unwrap();
    let p0 = crate::gop::plan(0, cfg.keyint);
    let mut c0 = coder.code_frame(&f0, &p0, 120, &[]).unwrap();
    coder.commit(&mut c0).unwrap();
    crate::tile_writer::CODED_EXT_SEG.set([0; 5]);
    let p1 = crate::gop::plan(1, cfg.keyint);
    let mut c1 = coder.code_frame(&f1, &p1, 120, &[]).unwrap();
    let stats = crate::tile_writer::CODED_EXT_SEG.get();
    coder.commit(&mut c1).unwrap();
    assert_eq!(stats[0], 0, "chroma change must not become SEG_LVL_SKIP");
    assert_eq!(
        stats[1], 0,
        "chroma change must not become SEG_LVL_GLOBALMV"
    );
}

#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_segment_maps_like_splot() {
    let avmdec = required_avm_decoder();
    for (bit_depth, strength) in [(BitDepth::Eight, 0), (BitDepth::Ten, 100)] {
        let mut config = config(200, 136, bit_depth, 6, 0);
        config
            .preset_overrides
            .push(("xpsnr_aq".into(), "100".into()));
        let (units, recon, _) = segment_stream(config, strength, 2);
        let avm = avm_decode(&avmdec, &units, (200, 136), bit_depth, "segmentation");
        assert!(avm == recon, "{bit_depth:?} {strength}: AVM output differs");
    }
    for segmentation in ["1", "2"] {
        let (units, recon) = text_segment_stream(segmentation);
        let avm = avm_decode(&avmdec, &units, (200, 136), BitDepth::Eight, "text");
        assert!(avm == recon, "text {segmentation}: AVM output differs");
    }
}

#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_ext_segmentation_and_per_segment_qm_like_splot() {
    let avmdec = required_avm_decoder();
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

#[test]
fn segment_qm_levels_guarantees_four_distinct_levels_and_plane_invariants() {
    use splot_core::headers::frame::QmSetLevels;

    for base_y in 10..=14u8 {
        let base = QmSetLevels {
            qm_y: base_y,
            qm_u: base_y.saturating_sub(2).max(10),
            qm_v: base_y.saturating_sub(1).max(10),
        };
        let seg = crate::segmentation::segment_qm_levels(base, (10, 14), false, false);
        let count = usize::from(seg.count);
        assert_eq!(count, 4);
        assert_eq!(seg.levels[0].qm_y, base_y);
        assert!(seg.levels[..count].iter().all(|l| l.qm_v == l.qm_u));
        for (i, a) in seg.levels[..count].iter().enumerate() {
            assert!(seg.levels[i + 1..count].iter().all(|b| b.qm_y != a.qm_y));
        }
        assert!(seg.levels[1].qm_y < seg.levels[2].qm_y && seg.levels[2].qm_y < seg.levels[3].qm_y);
        assert!(seg.levels.iter().all(|l| (10..=14).contains(&l.qm_y)));
        assert_eq!(seg.seg_indices[8], 0);
        assert_eq!(seg.seg_indices[9], 0);
        assert_eq!(
            (seg.seg_indices[6], seg.seg_indices[4], seg.seg_indices[0]),
            (1, 2, 3)
        );

        let mono = crate::segmentation::segment_qm_levels(base, (10, 14), true, true);
        assert!(mono.levels.iter().all(|l| l.qm_u == 0 && l.qm_v == 0));

        let sep = crate::segmentation::segment_qm_levels(base, (10, 14), false, true);
        assert_eq!(
            (sep.levels[0].qm_u, sep.levels[0].qm_v),
            (base.qm_u, base.qm_v)
        );
    }
}
