// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use crate::encoder_syntax::{
    CcsoGrid, FilterRecorder, apply_loop_filters, ccso_offset, tile_count,
};
use crate::headers::{FrameFilterParams, FrameTiles, KeyFrameTxParams, build_key_frame_header};
use splot_core::annexb::parse_annex_b_obus_partial;
use splot_core::bitio::BitReader;
use splot_core::headers::frame::{CcsoOffsets, CcsoPlaneParams};
use splot_core::headers::frame::{FrameHeaderCore, FrameHeaderParseInput, parse_frame_header_core};
use splot_core::headers::sequence::{SequenceHeader, parse_sequence_header};
use splot_core::span::ByteOffset;
use splot_core::types::ObuType;
use splot_parallel::ThreadCount;
use splot_recon::BitDepth;

use super::ccso::{CcsoInput, class_sums};
use super::samples::{FilterFrames, Stage};
use super::{CdefUnit, cdef_indices};
use crate::config::{Config, RateControlMode, TileLayout};
use crate::encoder::CodedFrame;
use crate::frame::{SourceFrame, by_depth};
use crate::intra_frame::IntraFrameCoder;
use crate::padded_source::Source;
use crate::preset::Preset;
use crate::rd::{Bits, Lambda, RdCost};
use crate::test_support::{
    assert_same_samples, avm_decode, avm_decoder, decode, recon_bytes, required_avm_decoder,
    tool_overrides,
};

/// `(width, height, bit depth, preset, qp)`: both superblock sizes (presets 0
/// to 6 code 128x128, 9 and 10 code 64x64), odd sizes, and qps where filters pay.
/// The slow presets code small frames, so debug test runs stay short.
const CASES: [(u32, u32, BitDepth, u8, u16); 8] = [
    (64, 64, BitDepth::Eight, 6, 160),
    (130, 34, BitDepth::Ten, 6, 220),
    (200, 136, BitDepth::Eight, 6, 200),
    (257, 131, BitDepth::Ten, 10, 240),
    (352, 288, BitDepth::Eight, 9, 120),
    (96, 200, BitDepth::Ten, 9, 250),
    (33, 23, BitDepth::Eight, 0, 200),
    (40, 24, BitDepth::Eight, 3, 120),
];

/// Smooth shapes with sharp edges and light noise, which blocky coding damages.
fn source(config: &Config, seed: u32) -> SourceFrame {
    let max = f64::from(config.bit_depth.max_sample());
    let sizes = config.plane_sizes().unwrap();
    let mut state = seed.wrapping_mul(2_654_435_761) | 1;
    let planes = core::array::from_fn(|plane| {
        let size = sizes[plane];
        let scale = if plane == 0 { 1.0 } else { 2.0 };
        let mut samples = Vec::with_capacity(size.width() * size.height());
        for y in 0..size.height() {
            for x in 0..size.width() {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                let (fx, fy) = (x as f64 * scale, y as f64 * scale);
                let wave = (fx / 9.0).sin() * (fy / 13.0).cos();
                let disc = f64::from(u8::from((fx - 60.0).hypot(fy - 50.0) < 35.0));
                let noise = f64::from(state % 64) / 64.0 - 0.5;
                let value = 0.5 + 0.2 * wave + 0.2 * disc + 0.02 * noise + plane as f64 * 0.03;
                samples.push((value.clamp(0.0, 1.0) * max) as u16);
            }
        }
        samples
    });
    SourceFrame::new(config, u64::from(seed), planes).unwrap()
}

fn code(case: (u32, u32, BitDepth, u8, u16), seed: u32) -> (Config, CodedFrame) {
    code_with(case, seed, &[])
}

/// [`code`] with the preset `overrides`.
fn code_with(
    case: (u32, u32, BitDepth, u8, u16),
    seed: u32,
    overrides: &[(&str, &str)],
) -> (Config, CodedFrame) {
    let (width, height, bit_depth, preset, qp) = case;
    let mut config = Config::new(width, height);
    config.preset_overrides = tool_overrides(preset);
    config.preset_overrides.extend(
        overrides
            .iter()
            .map(|&(field, value)| (field.into(), value.into())),
    );
    config.bit_depth = bit_depth;
    config.preset = Preset::new(preset).unwrap();
    config.rate_control = RateControlMode::ConstantQp { qp };
    let coded = IntraFrameCoder::new(&config)
        .unwrap()
        .encode_frame(
            &source(&config, seed),
            &crate::gop::plan(0, config.keyint),
            qp,
        )
        .unwrap();
    (config, coded)
}

/// The sequence and frame headers of a coded temporal unit.
fn headers(unit: &[u8]) -> (SequenceHeader, FrameHeaderCore) {
    let parsed = parse_annex_b_obus_partial(unit);
    let obu = |obu_type| {
        parsed
            .obus
            .iter()
            .find(|obu| obu.header.obu_type == obu_type)
            .unwrap()
            .payload
    };
    let seq_payload = obu(ObuType::SequenceHeader);
    let seq = parse_sequence_header(&mut BitReader::new(seq_payload, ByteOffset::new(0))).unwrap();
    let mut reader = BitReader::new(obu(ObuType::ClosedLoopKey), ByteOffset::new(0));
    assert_eq!(reader.read_bit().unwrap(), 1, "is_first_tile_group");
    let core = parse_frame_header_core(
        &mut reader,
        &FrameHeaderParseInput {
            obu_type: ObuType::ClosedLoopKey,
            obu_mlayer_id: splot_core::types::EmbeddedLayerId::BASE,
            obu_tlayer_id: splot_core::types::TemporalLayerId::BASE,
            first_picture_in_tu: true,
            active_sequence: Some(&seq),
            mfh_record: None,
            reference_state: None,
        },
    )
    .unwrap();
    (seq, core)
}

#[test]
fn filtered_frames_decode_to_the_encoder_recon() {
    let mut used = [0; 4];
    for (index, case) in CASES.into_iter().enumerate() {
        let (config, coded) = code(case, index as u32);
        let name = format!("case {index} {case:?}");
        assert_same_samples(
            &decode(&coded.temporal_unit),
            &recon_bytes(&coded, config.bit_depth),
            &name,
        );
        let (_, core) = headers(&coded.temporal_unit);
        let deblock = core
            .deblocking_filter_params
            .unwrap()
            .apply_deblocking_filter;
        used[0] += usize::from(deblock.contains(&true));
        used[1] += usize::from(core.cdef_params.unwrap().cdef_frame_enable);
        used[2] += usize::from(core.lr_params.unwrap().uses_lr);
        used[3] += usize::from(core.ccso_params.unwrap().ccso_frame_flag == Some(true));
    }
    assert!(
        used[..3].iter().all(|&count| count >= 2) && used[3] >= 1,
        "filters used {used:?}"
    );
}

/// `cdef_strengths` caps the CDEF strength sets of a frame; uncapped, some
/// case codes more than one.
#[test]
fn cdef_strengths_cap_the_coded_sets() {
    let sets = |overrides: &[(&str, &str)]| -> Vec<u8> {
        CASES
            .into_iter()
            .enumerate()
            .map(|(index, case)| {
                let (_, coded) = code_with(case, index as u32, overrides);
                let core = headers(&coded.temporal_unit).1;
                core.cdef_params
                    .and_then(|cdef| cdef.cdef_strengths)
                    .unwrap_or(0)
            })
            .collect()
    };
    let open = sets(&[("cdef_pairs", "64")]);
    assert!(open.iter().any(|&count| count > 1), "{open:?}");
    let capped = sets(&[("cdef_pairs", "64"), ("cdef_strengths", "1")]);
    assert!(capped.iter().all(|&count| count <= 1), "{capped:?}");
}

/// Every GDF pair is tried once; the first takes the largest
/// `gdf_pic_qc_idx` and the scale index of its qindex at either bit depth.
#[test]
fn gdf_candidates_start_from_the_qindex_scale() {
    for (qindex, bit_depth, first) in [
        (100, 8, (3, 1)),
        (140, 8, (3, 2)),
        (200, 8, (3, 3)),
        (188, 10, (3, 2)),
    ] {
        let order = super::gdf::candidates(qindex, bit_depth);
        assert_eq!(order[0], first, "q{qindex} {bit_depth}-bit");
        let mut sorted = order;
        sorted.sort_unstable();
        assert_eq!(sorted, core::array::from_fn(|i| (i as u8 / 4, i as u8 % 4)));
    }
}

/// A frame with a lossless segment keeps GDF off: the search skips it and
/// the facade refuses its errors, since GDF leaves lossless samples alone.
#[test]
fn gdf_skips_frames_with_a_lossless_segment() {
    let mut config = Config::new(64, 64);
    config.preset = Preset::new(9).unwrap();
    let coded = IntraFrameCoder::new(&config)
        .unwrap()
        .code_planned(
            &source(&config, 3),
            &crate::gop::plan(0, config.keyint),
            160,
        )
        .unwrap();
    let (seq, mut core) = headers(&coded.temporal_unit);
    assert!(!super::gdf::has_lossless_segment(&core));
    if let Some(info) = core.lossless_info.as_mut() {
        info.has_lossless_segment = true;
    }
    assert!(super::gdf::has_lossless_segment(&core));
    let recon = &coded.recon;
    let refs = crate::encoder_syntax::EncoderReferences::new(&seq).unwrap();
    let flags = crate::encoder_syntax::GdfFlags {
        blocks: &[],
        refs: &refs,
    };
    let errors = by_depth!(recon, recon => {
        crate::encoder_syntax::gdf_errors(&seq, &core, (recon, recon), flags, None, None).is_err()
    });
    assert!(errors);
}

/// A unit takes the set of least error unless the `cdef_idx` of another one
/// saves more; the CDFs adapt from unit to unit and one set codes no index.
#[test]
fn cdef_indices_weigh_error_against_the_adapting_rate() {
    let mut cdfs = vec![vec![16384, 0, 0]; 4];
    cdfs.extend((3..=8u16).map(|sets| {
        let row = (1..sets - 1).map(|symbol| symbol * (32768 / (sets - 1)));
        row.chain([0, 0]).collect()
    }));
    let lambda = Lambda::from_qindex(160, BitDepth::Eight).unwrap();
    let bit = lambda.sse_per_bit_q16() >> 16;
    let tile: Vec<_> = (0..12usize)
        .map(|unit| CdefUnit {
            unit,
            neighbors: [unit.checked_sub(1), None],
        })
        .collect();
    let run = |sets: usize, sse: &dyn Fn(usize, usize) -> u64| {
        cdef_indices(
            sets,
            (core::slice::from_ref(&tile), 12),
            (&cdfs, lambda),
            sse,
        )
        .unwrap()
    };
    for (sets, least, margin, expected) in [
        (1, 0, 0, 0),
        (2, 1, 100, 1),
        (3, 2, 100, 2),
        (8, 5, 100, 5),
        (3, 2, 0, 0),
        (8, 5, 1, 0),
    ] {
        let sse = |_, set| 1000 * bit + if set == least { 0 } else { margin * bit };
        let (cost, indices) = run(sets, &sse);
        assert_eq!(
            indices,
            [Some(expected); 12],
            "{sets} sets, margin {margin}"
        );
        let error = RdCost {
            distortion: 12 * sse(0, expected),
            rate: Bits(0),
        }
        .cost(lambda);
        assert_eq!(cost > error, sets > 1, "{sets} sets, margin {margin}");
    }
    let (_, indices) = run(2, &|unit, set| {
        if unit < 11 && set == 1 {
            100 * bit
        } else {
            bit / 4 * (1 - set as u64)
        }
    });
    assert_eq!(
        indices,
        [Some(0); 12],
        "the last unit follows the adapted CDF"
    );
}

/// A leaf larger than 64x64 codes one `cdef_idx` for all units it covers
/// (§ 5.20.10.1). The search gives those one index, so the tile writer codes the
/// searched index of every unit, also with CDEF on skipped blocks.
#[test]
fn cdef_codes_the_searched_index_of_large_leaves() {
    let yuv420 = splot_recon::PixelFormat::Yuv420;
    let case = (328, 264, BitDepth::Eight, yuv420, 6, 96);
    for on_skip in ["0", "1"] {
        let overrides = [
            ("mini_gop_size", "4"),
            ("max_block_log2", "7"),
            ("cdef_pairs", "16"),
            ("fast_filter_search", "0"),
            ("cdef_on_skip_mode", on_skip),
            ("sdp_chroma_search", "0"),
        ];
        let (_, counts) = encode_stream_with_counts(case, 5, 1, &overrides);
        assert_eq!(counts.cdef_changed, 0, "mode {on_skip}: {counts:?}");
        assert!(counts.cdef_shared > 0, "mode {on_skip}: {counts:?}");
    }
}

/// AVM decodes every filtered frame to the splot output.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_filtered_frames_like_splot() {
    let avmdec = required_avm_decoder();
    for (index, case) in CASES.into_iter().enumerate() {
        let units: Vec<Vec<u8>> = (0..2)
            .map(|seed| code(case, index as u32 * 2 + seed).1.temporal_unit)
            .collect();
        let avm = avm_decode(
            &avmdec,
            &units,
            (case.0, case.1),
            case.2,
            &format!("filters{index}"),
        );
        assert!(
            avm == decode(&units.concat()),
            "case {index} {case:?}: AVM output differs"
        );
    }
}

/// One plane of `ccso_params()` with offsets `offset_idx`.
fn ccso_plane(
    (bo_only, ext_filter, edge_clf): (bool, u8, bool),
    (scale_idx, quant_idx, band_log2): (u8, u8, u8),
    offset_idx: impl Fn(usize) -> u8,
) -> CcsoPlaneParams {
    let interval = match (bo_only, edge_clf) {
        (true, _) => 1,
        (false, true) => 2,
        (false, false) => 3,
    };
    CcsoPlaneParams {
        ccso_planes: true,
        ccso_bo_only: Some(bo_only),
        ccso_scale_idx: Some(scale_idx),
        ccso_quant_idx: Some(quant_idx),
        ccso_ext_filter: Some(ext_filter),
        ccso_edge_clf: Some(edge_clf),
        ccso_max_band_log2: Some(band_log2),
        ccso_offset_idx: CcsoOffsets::from_iter_checked(
            (0..(interval * interval) << band_log2).map(offset_idx),
        )
        .unwrap(),
        ..CcsoPlaneParams::default()
    }
}

/// The search classes are the decoder's: on a frame with every `ccso_blk`
/// on and deblocking and CDEF off, the decoder output minus its input sums,
/// over each class the search counts, to the count times the class offset,
/// in every plane and for edge, edge-classifier and band-only parameters.
/// The decoder clamps each output sample to the sample range, so a sample
/// whose applied change differs from its class offset ends on a range
/// limit; a class may miss at most the largest offset per output sample on
/// a limit. The p9 key frame with RDOQ clamps one chroma sample. The same
/// holds for 2x2 tiles with `disable_loopfilters_across_tiles`, whose taps
/// stop at the tile edges.
#[test]
fn ccso_search_classes_match_the_decoder_output() {
    for tiled in [false, true] {
        ccso_classes_match_the_decoder_output(tiled);
    }
}

fn ccso_classes_match_the_decoder_output(tiled: bool) {
    let (width, height, qp) = (300, 270, 150);
    let mut config = Config::new(width, height);
    if tiled {
        config.tiles = TileLayout::Uniform {
            cols_log2: 1,
            rows_log2: 1,
        };
        config.disable_loopfilters_across_tiles = true;
    }
    config.bit_depth = BitDepth::Ten;
    config.preset = Preset::new(9).unwrap();
    config.preset_overrides = tool_overrides(9);
    config.preset_overrides.extend([
        ("wavefront".into(), "false".into()),
        ("rdoq".into(), "true".into()),
    ]);
    let tiles = FrameTiles {
        cols_log2: u8::from(tiled),
        rows_log2: u8::from(tiled),
        ..FrameTiles::default()
    };
    let coded = IntraFrameCoder::new(&config)
        .unwrap()
        .code_planned(&source(&config, 5), &crate::gop::plan(0, config.keyint), qp)
        .unwrap();
    let (seq, _) = headers(&coded.temporal_unit);
    assert_eq!(seq.filter.disable_loopfilters_across_tiles, tiled);
    let view = seq.clone();
    let (_, start, ..) = *coded.reference.unwrap();
    let mut recon = by_depth!(map coded.recon, recon => recon.into_inner().unwrap());
    let cases = [
        ccso_plane((false, 2, false), (1, 0, 3), |k| ((k * 5 + 3) % 8) as u8),
        ccso_plane((false, 5, true), (0, 1, 1), |k| (7 - k % 8) as u8),
        ccso_plane((true, 0, false), (0, 0, 2), |k| (k * 3 % 8) as u8),
        ccso_plane((true, 0, false), (0, 0, 6), |k| (k * 5 % 8) as u8),
        ccso_plane((false, 6, false), (2, 2, 0), |k| ((k + 1) % 8) as u8),
    ];
    for (index, params) in cases.into_iter().enumerate() {
        let filters = FrameFilterParams {
            ccso: [params; 3],
            ..FrameFilterParams::default()
        };
        let core = build_key_frame_header(
            &view,
            u32::from(qp),
            0,
            &filters,
            KeyFrameTxParams::default(),
            &tiles,
        )
        .unwrap();
        assert_eq!(tile_count(&core), if tiled { 4 } else { 1 });
        let grid = CcsoGrid::new(&seq, &core).unwrap();
        assert!(grid.rows * grid.cols > 1, "{grid:?}");
        let on = vec![vec![1; grid.rows * grid.cols]; 3];
        let recorder = FilterRecorder::new(&seq, &core).unwrap();
        let out = by_depth!(map &recon, recon => {
            apply_loop_filters(&seq, &core, &recorder, recon, (&[], &on, None), &[], None).unwrap()
        });
        let source = SourceFrame::new(&config, 0, out.samples()).unwrap();
        let (width, height) = (config.width as usize, config.height as usize);
        let padded = Source::new(&source, config.chroma, width + 8, height + 8);
        let tiles = (0..tile_count(&core)).map(|_| recon.tile()).collect();
        let frames = FilterFrames::new(&seq, &recorder, &padded, None, (&core, tiles)).unwrap();
        let input = CcsoInput {
            seq: &seq,
            core: &core,
            start: &start,
            frames: &frames,
            lambdas: [Lambda::from_qindex(u32::from(qp), config.bit_depth).unwrap(); 3],
            pool: None,
            reuse: None,
            reuse_blocks: false,
            fast: false,
            luma_only: false,
            trial_counts: None,
        };
        let max = config.bit_depth.max_sample();
        for plane in 0..3 {
            let sums = class_sums(&input, plane, &params).unwrap();
            let samples = source.plane_sizes()[plane];
            assert_eq!(
                sums.iter().map(|&(_, count)| count as usize).sum::<usize>(),
                samples.width() * samples.height()
            );
            let clamped = source.samples()[plane]
                .iter()
                .filter(|&&out| out == max || out == 0)
                .count() as i64;
            assert!(
                clamped <= 2,
                "case {index} plane {plane}: {clamped} clamped"
            );
            let scale = i64::from(params.ccso_scale_idx.unwrap()) + 1;
            let offsets: Vec<i64> = params
                .ccso_offset_idx
                .iter()
                .map(|&index| i64::from(ccso_offset(index, 0).unwrap()) * scale)
                .collect();
            let slack = clamped * offsets.iter().map(|o| o.abs()).max().unwrap_or(0);
            let mut moved = 0;
            let mut missed = 0;
            for (class, &(sum, count)) in sums.iter().enumerate() {
                missed += (sum - offsets[class] * i64::from(count)).abs();
                moved += usize::from(sum != 0);
            }
            assert!(
                missed <= slack,
                "case {index} plane {plane}: {missed} off with {clamped} clamped: {sums:?}"
            );
            assert!(moved >= 2, "case {index} plane {plane}: {sums:?}");
        }
        recon = frames.into_frame(Stage::Recon);
    }
}

/// With `lr_chroma_unit_sizes` 4 and the test hook that keeps the largest
/// chroma unit size whose U or V plane still restores, the 352x288 case codes
/// chroma units above the size derived from luma and decodes to the encoder
/// recon; AVM decodes it alike when `SPLOT_AVM_DECODER` is set.
#[test]
fn large_chroma_lr_units_decode_to_the_encoder_recon() {
    let case = CASES[4];
    super::wienerns::FORCE_LARGE_CHROMA.with(|force| force.set(true));
    let (config, coded) = code_with(case, 4, &[("lr_chroma_unit_sizes", "4")]);
    super::wienerns::FORCE_LARGE_CHROMA.with(|force| force.set(false));
    let lr = headers(&coded.temporal_unit).1.lr_params.unwrap();
    assert!(
        lr.uses_lr && lr.loop_restoration_size[1] > 32,
        "{:?}",
        lr.loop_restoration_size
    );
    let recon = recon_bytes(&coded, config.bit_depth);
    assert_same_samples(&decode(&coded.temporal_unit), &recon, "large chroma units");
    if let Some(avmdec) = avm_decoder() {
        let units = [coded.temporal_unit.clone()];
        let avm = avm_decode(&avmdec, &units, (case.0, case.1), case.2, "chroma-lr");
        assert!(avm == recon, "AVM output differs");
    }
}

/// Parallel CDEF (strength pairs, damping, and on-skip trials) and deblocking
/// (delta-q ladder and split-luma trials) produce byte-identical frames and
/// reconstructions across 1, 2, and 8 worker threads.
#[test]
fn parallel_cdef_and_deblocking_match_across_thread_counts() {
    let encode_with_threads =
        |case: (u32, u32, BitDepth, u8, u16), overrides: &[(&str, &str)], threads: usize| {
            let (width, height, bit_depth, preset, qp) = case;
            let mut config = Config::new(width, height);
            config.bit_depth = bit_depth;
            config.preset = Preset::new(preset).unwrap();
            config.rate_control = RateControlMode::ConstantQp { qp };
            config.threads = ThreadCount::from(threads);
            config.preset_overrides = overrides
                .iter()
                .map(|&(field, value)| (field.into(), value.into()))
                .collect();
            let counts = std::sync::Arc::new(super::TrialCounts::default());
            super::ACTIVE_TRIAL_COUNTS
                .with(|slot| *slot.borrow_mut() = Some(std::sync::Arc::clone(&counts)));
            let _guard = TrialCountGuard;
            let coded = IntraFrameCoder::new(&config)
                .unwrap()
                .encode_frame(&source(&config, 7), &crate::gop::plan(0, config.keyint), qp)
                .unwrap();
            (
                coded,
                counts.deblock.load(core::sync::atomic::Ordering::Relaxed),
                counts.cdef.load(core::sync::atomic::Ordering::Relaxed),
            )
        };

    let check = |index: usize, case: (u32, u32, BitDepth, u8, u16), overrides: &[(&str, &str)]| {
        let (baseline, deblock_1t, cdef_1t) = encode_with_threads(case, overrides, 1);
        assert_eq!(
            (deblock_1t, cdef_1t),
            (0, 0),
            "case {index}: 1T should run trials on the calling thread"
        );
        let (_, core) = headers(&baseline.temporal_unit);
        assert!(
            core.deblocking_filter_params
                .unwrap()
                .apply_deblocking_filter
                .contains(&true),
            "case {index}: expected deblocking enabled"
        );
        assert!(
            core.cdef_params.unwrap().cdef_frame_enable,
            "case {index}: expected CDEF enabled"
        );
        for threads in [2, 8] {
            let (parallel, deblock_ran, cdef_ran) = encode_with_threads(case, overrides, threads);
            assert!(
                deblock_ran >= 3,
                "case {index} threads {threads}: expected worker-pool deblock trials, got {deblock_ran}"
            );
            assert!(
                cdef_ran >= 12,
                "case {index} threads {threads}: expected worker-pool CDEF trials, got {cdef_ran}"
            );
            assert_eq!(
                parallel.temporal_unit, baseline.temporal_unit,
                "case {index} threads {threads}: temporal unit differs from 1T"
            );
            assert!(
                parallel.recon.same_frame(&baseline.recon),
                "case {index} threads {threads}: recon differs from 1T"
            );
        }
    };

    check(0, (130, 130, BitDepth::Eight, 6, 180), &[]);
    check(
        1,
        (130, 130, BitDepth::Ten, 6, 210),
        &[
            ("loop_filter_search", "3"),
            ("deblock_luma_split", "true"),
            ("cdef_damping_search", "true"),
            ("cdef_on_skip", "true"),
            ("cdef_pairs", "12"),
        ],
    );
}

/// Snapshot of filter-search evaluation counts collected under `#[cfg(test)]`.
#[derive(Debug, Default, Clone, Copy)]
struct FilterCounts {
    deblock: usize,
    cdef: usize,
    cdef_shared: usize,
    cdef_changed: usize,
    ccso_variants: usize,
    wiener_fits: usize,
    gdf_candidates: usize,
    tile_replays: usize,
}

impl FilterCounts {
    fn load(counts: &super::TrialCounts) -> Self {
        let get =
            |a: &core::sync::atomic::AtomicUsize| a.load(core::sync::atomic::Ordering::Relaxed);
        Self {
            deblock: get(&counts.deblock_total),
            cdef: get(&counts.cdef_total),
            cdef_shared: get(&counts.cdef_shared),
            cdef_changed: get(&counts.cdef_changed),
            ccso_variants: get(&counts.ccso_variants),
            wiener_fits: get(&counts.wiener_fits),
            gdf_candidates: get(&counts.gdf_candidates),
            tile_replays: get(&counts.tile_replays),
        }
    }
}

struct TrialCountGuard;

impl Drop for TrialCountGuard {
    fn drop(&mut self) {
        super::ACTIVE_TRIAL_COUNTS.with(|slot| *slot.borrow_mut() = None);
    }
}

/// Encodes `frames` with `Encoder` and returns the Annex B stream packets and
/// filter-search evaluation counts.
fn encode_stream_with_counts(
    (width, height, bit_depth, chroma, preset, qp): (
        u32,
        u32,
        BitDepth,
        splot_recon::PixelFormat,
        u8,
        u16,
    ),
    frames: u32,
    threads: usize,
    overrides: &[(&str, &str)],
) -> (Vec<Vec<u8>>, FilterCounts) {
    let mut config = Config::new(width, height);
    config.bit_depth = bit_depth;
    config.chroma = chroma;
    config.preset = Preset::new(preset).unwrap();
    config.rate_control = RateControlMode::ConstantQp { qp };
    config.threads = ThreadCount::from(threads);
    config.preset_overrides = overrides
        .iter()
        .map(|&(field, value)| (field.into(), value.into()))
        .collect();
    let counts = std::sync::Arc::new(super::TrialCounts::default());
    super::ACTIVE_TRIAL_COUNTS
        .with(|slot| *slot.borrow_mut() = Some(std::sync::Arc::clone(&counts)));
    let _guard = TrialCountGuard;
    let mut encoder = crate::Encoder::new(config.clone()).unwrap();
    for index in 0..frames {
        encoder.send_frame(source(&config, index + 1)).unwrap();
    }
    encoder.flush().unwrap();
    let mut units = Vec::new();
    while let Some(packet) = encoder.receive_packet().unwrap() {
        units.push(packet.data);
    }
    (units, FilterCounts::load(&counts))
}

/// Unit tests for `fast_filter_search` helpers: qindex-derived CDEF strength,
/// `needs_tile_replay`, and `frame_preset_context` parity with `IntraFrameCoder::preset_context`.
/// A TIP output frame with the quality of its references gets no normal frame,
/// so it derives no context.
#[test]
fn fast_filter_search_helpers_and_frame_context_match_coder() {
    assert_eq!(super::cdef_strength_for_qindex(40, BitDepth::Eight), (1, 0));
    assert_eq!(
        super::cdef_strength_for_qindex(100, BitDepth::Eight),
        (2, 0)
    );
    assert_eq!(
        super::cdef_strength_for_qindex(150, BitDepth::Eight),
        (4, 1)
    );
    assert_eq!(
        super::cdef_strength_for_qindex(220, BitDepth::Eight),
        (8, 2)
    );
    assert_eq!(super::cdef_strength_for_qindex(148, BitDepth::Ten), (2, 0));

    let mut params = FrameFilterParams::default();
    assert!(!super::needs_tile_replay(&params));
    params.deblocking = [true, true, true, true];
    assert!(!super::needs_tile_replay(&params));
    params.gdf = Some(crate::headers::FrameGdf {
        qc_idx: 3,
        scale_idx: 2,
    });
    assert!(super::needs_tile_replay(&params));

    for (explicit_refs, tip_output) in [("0", "0"), ("2", "0"), ("0", "100")] {
        let mut config = Config::new(136, 72);
        config.preset = Preset::new(9).unwrap();
        config.rate_control = RateControlMode::ConstantQp { qp: 160 };
        config.threads = ThreadCount::from(1);
        config.preset_overrides = vec![
            ("mini_gop_size".into(), "4".into()),
            ("explicit_refs".into(), explicit_refs.into()),
            ("tip_output".into(), tip_output.into()),
        ];
        let counts = std::sync::Arc::new(super::TrialCounts::default());
        super::ACTIVE_TRIAL_COUNTS
            .with(|slot| *slot.borrow_mut() = Some(std::sync::Arc::clone(&counts)));
        let _guard = TrialCountGuard;
        let mut coder = IntraFrameCoder::new(&config).unwrap();
        let mut planner = crate::gop::GopPlanner::new(config.keyint, 4);
        let mut queued = 5usize;
        let (mut expected_contexts, mut outputs) = (Vec::new(), 0);
        while let Some(len) = planner.next_len(queued, true) {
            queued -= len;
            for step in planner.plan(len).unwrap() {
                if let crate::gop::GopStep::Code(plan) = step {
                    let frame = source(&config, plan.display_index as u32 + 1);
                    let mut coded = coder.code_planned(&frame, &plan, 160).unwrap();
                    if coded.tip_output.is_some() {
                        outputs += 1;
                    } else {
                        expected_contexts.push(coder.preset_context(&plan, 160));
                    }
                    coder.commit(&mut coded).unwrap();
                }
            }
        }
        let derived_contexts = counts.frame_contexts.lock().unwrap().clone();
        assert_eq!(
            derived_contexts, expected_contexts,
            "explicit_refs={explicit_refs} tip_output={tip_output}"
        );
        assert_eq!(outputs > 0, tip_output != "0");
        if outputs > 0 {
            continue;
        }
        let mut seen_kinds = [false; 4];
        for ctx in derived_contexts {
            seen_kinds[ctx.frame as usize] = true;
        }
        assert_eq!(
            seen_kinds, [true; 4],
            "expected Key, Base, Mid, and Leaf frames (explicit_refs={explicit_refs})"
        );
    }
}

/// At level 2 a mid frame of the single-pass decision tries no CCSO and no GDF,
/// as at level 3. A mid frame of the two-pass decision tries both.
#[test]
fn single_pass_mid_frames_try_no_ccso_and_no_gdf() {
    let case = (
        136,
        72,
        BitDepth::Eight,
        splot_recon::PixelFormat::Yuv420,
        8,
        180,
    );
    let trials = |fast_md, level| {
        let overrides = [
            ("mini_gop_size", "4"),
            ("fast_md", fast_md),
            ("fast_filter_search", level),
        ];
        let (_, counts) = encode_stream_with_counts(case, 5, 1, &overrides);
        [counts.ccso_variants, counts.gdf_candidates]
    };
    let single = trials("1,1,2,2", "1,2,2,3");
    assert_eq!(single, trials("1,1,2,2", "1,2,3,3"));
    let two_pass = trials("1,1,1,2", "1,2,2,3");
    assert!(two_pass[0] > single[0] && two_pass[1] > single[1]);
}

/// `fast_filter_search` levels `1..=4` reduce filter evaluations against level
/// `0`, decode bit-identically to encoder recon with all filters enabled, and produce byte-identical streams on 1, 2, and 8 threads. The leaf
/// frames of the clip need coded blocks, or no level tries CDEF on them.
#[test]
fn fast_filter_search_reduces_trials_decodes_and_is_thread_deterministic() {
    let base_case = (
        136,
        72,
        BitDepth::Eight,
        splot_recon::PixelFormat::Yuv420,
        6,
        80,
    );
    let (_, counts0) = encode_stream_with_counts(
        base_case,
        5,
        1,
        &[
            ("mini_gop_size", "4"),
            ("loop_filter_search", "1"),
            ("fast_filter_search", "0"),
        ],
    );
    let mut counts = [counts0; 5];
    for level in 1u8..=4 {
        let level_str = level.to_string();
        let overrides = [
            ("mini_gop_size", "4"),
            ("loop_filter_search", "1"),
            ("fast_filter_search", level_str.as_str()),
        ];
        let (units_1t, c) = encode_stream_with_counts(base_case, 5, 1, &overrides);
        counts[usize::from(level)] = c;
        let decoded = decode(&units_1t.concat());
        assert!(!decoded.is_empty());
        for threads in [2, 8] {
            let (units_nt, _) = encode_stream_with_counts(base_case, 5, threads, &overrides);
            assert_eq!(
                units_nt, units_1t,
                "fast_filter_search={level} {threads}T differs from 1T"
            );
        }
    }
    assert!(
        counts[0].cdef == counts[1].cdef
            && counts[1].cdef > counts[2].cdef
            && counts[2].cdef > counts[3].cdef
            && counts[3].cdef > 0
            && counts[4].cdef == 0,
        "CDEF trials should drop at levels 2, 3 and 4: {counts:?}"
    );
    assert!(
        counts[0].gdf_candidates > counts[1].gdf_candidates
            && counts[1].gdf_candidates > counts[2].gdf_candidates
            && counts[2].gdf_candidates > counts[3].gdf_candidates,
        "GDF candidates should strictly drop across levels 0..=3: {counts:?}"
    );
    assert!(
        counts[0].ccso_variants > counts[2].ccso_variants
            && counts[2].ccso_variants > counts[3].ccso_variants,
        "CCSO variants should drop at levels 2 and 3: {counts:?}"
    );
    assert!(
        counts[0].wiener_fits > 0 && counts[2].wiener_fits == 0 && counts[3].wiener_fits == 0,
        "Wiener-NS fits should skip at levels 2 and 3: {counts:?}"
    );
    assert!(
        counts[0].deblock > 0 && counts[3].deblock == 0,
        "deblocking ladder trials should skip at level 3: {counts:?}"
    );
    assert!(
        counts[3].tile_replays <= counts[0].tile_replays,
        "level 3 should not increase tile replays: {counts:?}"
    );
    let (sub_pu_units, _) = encode_stream_with_counts(
        base_case,
        3,
        1,
        &[
            ("mini_gop_size", "4"),
            ("df_sub_pu", "true"),
            ("fast_filter_search", "3"),
        ],
    );
    assert!(!decode(&sub_pu_units.concat()).is_empty());

    let (asym_1t, asym_counts) = encode_stream_with_counts(
        base_case,
        5,
        1,
        &[
            ("mini_gop_size", "4"),
            ("loop_filter_search", "1"),
            ("fast_filter_search", "1,1,2,3"),
        ],
    );
    assert!(
        asym_counts.cdef < counts[0].cdef && asym_counts.gdf_candidates < counts[0].gdf_candidates,
        "asymmetric 1,1,2,3 should reduce filter trials: {asym_counts:?}"
    );
    for threads in [2, 8] {
        let (asym_nt, _) = encode_stream_with_counts(
            base_case,
            5,
            threads,
            &[
                ("mini_gop_size", "4"),
                ("loop_filter_search", "1"),
                ("fast_filter_search", "1,1,2,3"),
            ],
        );
        assert_eq!(asym_nt, asym_1t, "1,1,2,3 {threads}T differs from 1T");
    }

    for (chroma, bit_depth, qp, label) in [
        (
            splot_recon::PixelFormat::Yuv420,
            BitDepth::Eight,
            170,
            "420_8b",
        ),
        (
            splot_recon::PixelFormat::Yuv420,
            BitDepth::Ten,
            240,
            "420_10b",
        ),
        (
            splot_recon::PixelFormat::Yuv444,
            BitDepth::Eight,
            170,
            "444_8b",
        ),
    ] {
        for level in ["1", "2", "3", "4", "1,1,2,3"] {
            let mut config = Config::new(136, 72);
            config.bit_depth = bit_depth;
            config.chroma = chroma;
            config.preset = Preset::new(8).unwrap();
            config.rate_control = RateControlMode::ConstantQp { qp };
            config.preset_overrides = vec![
                ("mini_gop_size".into(), "4".into()),
                ("fast_filter_search".into(), level.into()),
            ];
            let mut coder = IntraFrameCoder::new(&config).unwrap();
            let mut units = Vec::new();
            let mut recon = Vec::new();
            for index in 0..3 {
                let coded = coder
                    .encode_frame(
                        &source(&config, index + 1),
                        &crate::gop::plan(u64::from(index), config.keyint),
                        qp,
                    )
                    .unwrap();
                if index == 0 {
                    let core = headers(&coded.temporal_unit).1;
                    let sets = core.cdef_params.and_then(|c| c.cdef_strengths).unwrap_or(0);
                    let max_allowed = match level {
                        "1" | "1,1,2,3" => 4,
                        "2" => 2,
                        "3" => 1,
                        "4" => 0,
                        _ => 8,
                    };
                    assert!(
                        sets <= max_allowed,
                        "{label} level={level}: CDEF sets {sets} > {max_allowed}"
                    );
                }
                recon.extend(recon_bytes(&coded, bit_depth));
                units.push(coded.temporal_unit);
            }
            assert_same_samples(
                &decode(&units.concat()),
                &recon,
                &format!("fast_filter_search={level} {label}"),
            );
            let (mt_1t, _) = encode_stream_with_counts(
                (136, 72, bit_depth, chroma, 8, qp),
                5,
                1,
                &[("mini_gop_size", "4"), ("fast_filter_search", level)],
            );
            let (mt_8t, _) = encode_stream_with_counts(
                (136, 72, bit_depth, chroma, 8, qp),
                5,
                8,
                &[("mini_gop_size", "4"), ("fast_filter_search", level)],
            );
            assert_eq!(mt_8t, mt_1t, "{label} level={level} 8T differs from 1T");
        }
    }
}

/// AVM decodes `fast_filter_search` levels 1 to 4 and asymmetric `1,1,2,3`
/// multi-frame streams identically to splot across 4:2:0 (8/10-bit) and 4:4:4.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_fast_filter_search_frames_like_splot() {
    let avmdec = required_avm_decoder();
    for (chroma, bit_depth, qp, label) in [
        (
            splot_recon::PixelFormat::Yuv420,
            BitDepth::Eight,
            170,
            "420_8b",
        ),
        (
            splot_recon::PixelFormat::Yuv420,
            BitDepth::Ten,
            240,
            "420_10b",
        ),
        (
            splot_recon::PixelFormat::Yuv444,
            BitDepth::Eight,
            170,
            "444_8b",
        ),
    ] {
        for level in ["1", "2", "3", "4", "1,1,2,3"] {
            let (units, _) = encode_stream_with_counts(
                (136, 72, bit_depth, chroma, 8, qp),
                5,
                1,
                &[("mini_gop_size", "4"), ("fast_filter_search", level)],
            );
            let name = format!("fast_filter_{level}_{label}").replace(',', "_");
            let avm = avm_decode(&avmdec, &units, (136, 72), bit_depth, &name);
            assert!(
                avm == decode(&units.concat()),
                "{name}: AVM output differs from splot decode"
            );
        }
    }
}

const CDEF_REFINE_OVERRIDES: &[(&str, &str)] = &[
    ("cdef_refine", "1"),
    ("cdef_strengths", "8"),
    ("cdef_pairs", "16"),
];

const DEBLOCK_RD_OVERRIDES: &[(&str, &str)] = &[
    ("deblock_rd", "1"),
    ("deblock_luma_split", "1"),
    ("deblock_offset_bits", "5"),
];

fn filter_override_stream(threads: usize, overrides: &[(&str, &str)]) -> Vec<Vec<u8>> {
    encode_stream_with_counts(
        (
            200,
            136,
            BitDepth::Eight,
            splot_recon::PixelFormat::Yuv420,
            6,
            200,
        ),
        3,
        threads,
        overrides,
    )
    .0
}

fn assert_avm_decodes_filter_overrides(label: &str, overrides: &[(&str, &str)]) {
    let avmdec = required_avm_decoder();
    let units = filter_override_stream(1, overrides);
    let avm = avm_decode(&avmdec, &units, (200, 136), BitDepth::Eight, label);
    assert!(avm == decode(&units.concat()), "{label}: AVM differs");
}

#[test]
fn cdef_refine_frames_decode_bit_exact_across_thread_counts() {
    let units_1t = filter_override_stream(1, CDEF_REFINE_OVERRIDES);
    assert_eq!(
        units_1t,
        filter_override_stream(2, CDEF_REFINE_OVERRIDES),
        "1t vs 2t determinism"
    );
    assert!(headers(&units_1t[0]).1.cdef_params.is_some());
    assert!(!decode(&units_1t.concat()).is_empty());
}

#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_cdef_refine_like_splot() {
    assert_avm_decodes_filter_overrides("cdef-refine", CDEF_REFINE_OVERRIDES);
}

#[test]
fn deblocking_header_bits_matches_bit_writer_and_prunes_costly_offsets() {
    for (has_chroma, planes) in [
        (true, [None, None, None, None]),
        (true, [Some(0), Some(0), None, None]),
        (true, [Some(3), Some(3), Some(0), Some(-2)]),
        (true, [Some(3), Some(-1), None, Some(2)]),
        (true, [None, Some(0), None, None]),
        (true, [None, Some(3), Some(1), None]),
        (false, [None, None, None, None]),
        (false, [Some(2), Some(2), None, None]),
        (false, [Some(2), Some(-1), None, None]),
    ] {
        for minus_2 in 1..=3u8 {
            let bits = u32::from(minus_2) + 2;
            let apply = planes.map(|p| p.is_some());
            let delta = planes.map(|p| p.unwrap_or(0));
            let present =
                core::array::from_fn(|i| apply[i] && delta[i] != if i == 1 { delta[0] } else { 0 });
            let params =
                splot_core::headers::frame::DeblockingFilterParams::new(apply, present, delta);
            let mut w = crate::write::BitWriter::new();
            crate::write::write_deblocking_filter_params(
                &mut w,
                &params,
                false,
                if has_chroma { 3 } else { 1 },
                minus_2,
                false,
                None,
            )
            .unwrap();
            assert_eq!(
                u64::from(super::deblocking_header_bits(planes, has_chroma, bits)),
                w.bit_len(),
                "chroma={has_chroma} bits={bits} planes={planes:?}"
            );
        }
    }
    let lambda = Lambda::from_qindex(120, BitDepth::Eight).unwrap();
    let off = [100_000u64, 50_000, 50_000];
    let ladder = [0, 3];
    let tiny_gain = [[90_000, 49_999, 50_000], [89_999, 49_998, 50_000]];
    assert_eq!(
        super::choose_deblock_planes_rd(&off, &ladder, &tiny_gain, (true, 5), (lambda, lambda)).0,
        [Some(0), Some(0), None, None]
    );
    let large_gain = [[90_000, 40_000, 50_000], [50_000, 20_000, 50_000]];
    assert_eq!(
        super::choose_deblock_planes_rd(&off, &ladder, &large_gain, (true, 5), (lambda, lambda)).0,
        [Some(3), Some(3), Some(3), None]
    );
    let bit1 = (lambda.sse_per_bit_q16() >> 16).max(1);
    let chroma_edge = [
        [90_000, 50_000, 50_000],
        [50_000, 50_000 - 3 * bit1, 50_000],
    ];
    assert_eq!(
        super::choose_deblock_planes_rd(&off, &ladder, &chroma_edge, (true, 5), (lambda, lambda)).0,
        [Some(3), Some(3), None, None]
    );
    let low_chroma = lambda.for_chroma(25, 1, 1);
    assert_eq!(
        super::choose_deblock_planes_rd(
            &off,
            &ladder,
            &chroma_edge,
            (true, 5),
            (lambda, low_chroma)
        )
        .0,
        [Some(3), Some(3), Some(3), None]
    );
}

#[test]
fn deblock_rd_frames_decode_bit_exact_across_thread_counts() {
    let units_1t = filter_override_stream(1, DEBLOCK_RD_OVERRIDES);
    assert_eq!(
        units_1t,
        filter_override_stream(2, DEBLOCK_RD_OVERRIDES),
        "1t vs 2t determinism"
    );
    assert!(!decode(&units_1t.concat()).is_empty());
}

#[test]
fn cdef_pairs_places_secondary_only_after_ladder() {
    assert_eq!(super::cdef_pairs(16), super::CDEF_LADDER);
    let pairs20 = super::cdef_pairs(20);
    assert_eq!(pairs20.len(), 20);
    assert_eq!(&pairs20[..16], &super::CDEF_LADDER);
    assert_eq!(&pairs20[16..19], &[(0, 1), (0, 2), (0, 4)]);
    assert_eq!(super::cdef_pairs(64).len(), 64);
}

#[test]
fn sota_deblock_and_cdef_are_bit_exact_across_threads_and_formats() {
    let overrides = &[
        ("mini_gop_size", "4"),
        ("loop_filter_search", "3"),
        ("deblock_rd", "1"),
        ("deblock_luma_split", "1"),
        ("deblock_offset_bits", "5"),
        ("cdef_pairs", "20"),
        ("cdef_refine", "1"),
        ("cdef_damping_search", "1"),
        ("cdef_on_skip", "1"),
    ];
    for (bd, fmt, qp, label) in [
        (
            BitDepth::Eight,
            splot_recon::PixelFormat::Yuv420,
            180,
            "420_8b",
        ),
        (
            BitDepth::Ten,
            splot_recon::PixelFormat::Yuv422,
            220,
            "422_10b",
        ),
        (
            BitDepth::Eight,
            splot_recon::PixelFormat::Yuv444,
            180,
            "444_8b",
        ),
    ] {
        let case = (96, 72, bd, fmt, 6, qp);
        let (u1, _) = encode_stream_with_counts(case, 3, 1, overrides);
        assert!(!decode(&u1.concat()).is_empty(), "{label} decode failed");
        for threads in [2, 8] {
            let (ut, _) = encode_stream_with_counts(case, 3, threads, overrides);
            assert_eq!(ut, u1, "{label} {threads}T differs from 1T");
        }
    }
    let base_fast = (
        136,
        72,
        BitDepth::Eight,
        splot_recon::PixelFormat::Yuv420,
        8,
        170,
    );
    let fast_ovr = &[
        ("mini_gop_size", "4"),
        ("fast_md", "2"),
        ("fast_filter_search", "3"),
    ];
    let (f1, fc) = encode_stream_with_counts(base_fast, 5, 1, fast_ovr);
    assert!(fc.cdef > 0 && !decode(&f1.concat()).is_empty());
    assert_eq!(f1, encode_stream_with_counts(base_fast, 5, 2, fast_ovr).0);
}

#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_deblock_rd_like_splot() {
    assert_avm_decodes_filter_overrides("deblock-rd", DEBLOCK_RD_OVERRIDES);
}

/// `may_need_tile_replay` enables replay when only chroma Wiener-NS is active
/// (`wiener_ns == 0 && wiener_ns_chroma > 0 && lr_tools_disable = [true, true, false]`),
/// and multi-tile `disable_loopfilters_across_tiles` frames decode bit-exact and
/// deterministically across threads.
#[test]
fn may_need_tile_replay_respects_chroma_only_wiener_ns_and_tile_across() {
    use splot_core::headers::sequence::{BitDepthIdc, SuperblockSize};
    let seq = crate::headers::build_encoder_sequence_header(&crate::headers::EncoderStreamParams {
        width: 128,
        height: 128,
        bit_depth: BitDepthIdc::Eight,
        chroma: splot_core::headers::sequence::ChromaFormatIdc::Yuv420,
        sb_size: SuperblockSize::Block64x64,
        tools: crate::headers::EncoderToolFlags {
            loop_restoration: true,
            lr_tools_disable: [true, true, false],
            ..crate::headers::EncoderToolFlags::default()
        },
    })
    .unwrap();
    let mut base = *crate::preset::Preset::new(6).unwrap().params();
    base.cdef_strengths = 0;
    base.ccso_candidates = 0;
    base.gdf_candidates = 0;
    base.wiener_ns = 0;
    base.wiener_ns_chroma = 2;
    let ctx = super::PresetContext {
        resolution: crate::preset::ResolutionClass::of(128, 128),
        frame: crate::preset::FrameKind::Key,
        coeff: crate::preset::CoeffLevel::of(180),
    };
    assert!(super::may_need_tile_replay(&seq, &base, ctx, 180));
    base.wiener_ns_chroma = 0;
    assert!(!super::may_need_tile_replay(&seq, &base, ctx, 180));

    let mut config = Config::new(128, 128);
    config.preset = Preset::new(6).unwrap();
    config.rate_control = RateControlMode::ConstantQp { qp: 180 };
    config.disable_loopfilters_across_tiles = true;
    config.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 1,
    };
    let mut encode_tiles = |threads: usize| {
        config.threads = ThreadCount::from(threads);
        let mut coder = IntraFrameCoder::new(&config).unwrap();
        assert!(coder.sequence.filter.disable_loopfilters_across_tiles);
        let coded = coder
            .encode_frame(
                &source(&config, 19),
                &crate::gop::plan(0, config.keyint),
                180,
            )
            .unwrap();
        (
            coded.temporal_unit.clone(),
            recon_bytes(&coded, config.bit_depth),
        )
    };
    let (u1, r1) = encode_tiles(1);
    assert_same_samples(&decode(&u1), &r1, "disable_loopfilters_across_tiles");
    assert_eq!(encode_tiles(2).0, u1, "2T determinism across tiles");

    super::wienerns::FORCE_LARGE_CHROMA.with(|f| f.set(true));
    let mut c444 = Config::new(512, 512);
    c444.chroma = splot_recon::PixelFormat::Yuv444;
    c444.preset = Preset::new(6).unwrap();
    c444.rate_control = RateControlMode::ConstantQp { qp: 195 };
    c444.preset_overrides = vec![("lr_chroma_unit_sizes".into(), "4".into())];
    let coded444 = IntraFrameCoder::new(&c444)
        .unwrap()
        .encode_frame(&source(&c444, 23), &crate::gop::plan(0, c444.keyint), 195)
        .unwrap();
    super::wienerns::FORCE_LARGE_CHROMA.with(|f| f.set(false));
    let lr444 = headers(&coded444.temporal_unit).1.lr_params.unwrap();
    assert!(
        lr444.uses_lr && lr444.loop_restoration_size[1] == 512,
        "{lr444:?}"
    );
    assert_same_samples(
        &decode(&coded444.temporal_unit),
        &recon_bytes(&coded444, c444.bit_depth),
        "4:4:4 widen 512",
    );
}

#[test]
fn xpsnr_weighted_and_cascade_filter_rdo_decodes_bit_exact_across_tunes_and_threads() {
    let base_ovr = &[
        ("mini_gop_size", "2"),
        ("loop_filter_search", "2"),
        ("fast_filter_search", "0"),
        ("deblock_luma_split", "true"),
        ("deblock_rd", "true"),
        ("cdef_pairs", "16"),
        ("ccso_candidates", "8"),
        ("wiener_ns", "2"),
        ("gdf_candidates", "16"),
    ];
    for (bd, qp, label) in [(BitDepth::Eight, 175u16, "8b"), (BitDepth::Ten, 220, "10b")] {
        let mut streams = Vec::new();
        for (aq, tune_label) in [("50", "xpsnr"), ("0", "psnr")] {
            let mut ovr = base_ovr.to_vec();
            ovr.push(("xpsnr_aq", aq));
            let case = (128, 72, bd, splot_recon::PixelFormat::Yuv420, 6, qp);
            let (u1, _) = encode_stream_with_counts(case, 3, 1, &ovr);
            let (u2, _) = encode_stream_with_counts(case, 3, 2, &ovr);
            assert_eq!(u1, u2, "{label} {tune_label}: 2T differs from 1T");
            assert!(
                !decode(&u1.concat()).is_empty(),
                "{label} {tune_label}: decode failed"
            );
            streams.push(u1);
        }
        assert_ne!(
            streams[0], streams[1],
            "{label}: xpsnr-weighted filter RDO should differ from unweighted psnr"
        );
    }
}
