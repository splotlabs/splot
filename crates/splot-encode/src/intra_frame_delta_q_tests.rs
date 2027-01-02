// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Superblock qindex offsets coded as `delta_q` (§ 5.20.5.11) in key and
//! inter frames.

use super::*;

/// Asymmetric qindex offsets, with the matching lambda log2, for each
/// superblock of `config`: large jumps both ways, zeros, and offsets that
/// the `delta_q_res` step does not divide.
pub(super) fn offsets(config: &Config, seed: usize) -> Vec<(i16, i16)> {
    let mut params = *crate::test_support::tool_row(config.preset.get());
    for (name, value) in &config.preset_overrides {
        params.set(name, value).unwrap();
    }
    let sb = if params.max_block_log2 >= 7 { 128 } else { 64 };
    let count = config.width.div_ceil(sb) * config.height.div_ceil(sb);
    (0..count as usize)
        .map(|index| [-29, 0, 17, -6, 31, 3, -32, 0, 11][(index * 7 + seed) % 9])
        .map(|offset| (offset, offset * 256 / 12))
        .collect()
}

/// Two tiles of a texture that pans every second frame, so inter frames code
/// superblock-sized skipped leaves: a key frame and four inter frames on
/// `threads` threads with superblock offsets, every loop filter coded in
/// some frame. Returns the units, the encoder recon and whether each frame
/// codes `delta_q_present`.
fn delta_q_stream(mut config: Config, threads: usize) -> (Vec<Vec<u8>>, Vec<u8>, Vec<bool>) {
    config.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 0,
    };
    config.threads = splot_parallel::ThreadCount::from(threads);
    let RateControlMode::ConstantQp { qp } = config.rate_control else {
        unreachable!("these tests code at a constant qp")
    };
    let mut coder = IntraFrameCoder::new(&config).unwrap();
    let (mut units, mut recon, mut present) = (Vec::new(), Vec::new(), Vec::new());
    let mut filters = [false; 5];
    for index in 0..5 {
        let plan = crate::gop::plan(u64::from(index), config.keyint);
        let source = panning_frame(&config, index / 2);
        let mut coded = coder
            .code_frame(&source, &plan, qp, &offsets(&config, index as usize))
            .unwrap();
        let core = &coded.reference.as_ref().unwrap().0;
        present.push(core.delta_q_params.is_some_and(|dq| dq.delta_q_present));
        let used = [
            core.deblocking_filter_params
                .is_some_and(|df| df.apply_deblocking_filter.contains(&true)),
            core.cdef_params.is_some_and(|cdef| cdef.cdef_frame_enable),
            core.lr_params.as_ref().is_some_and(|lr| lr.uses_lr),
            core.ccso_params
                .as_ref()
                .is_some_and(|ccso| ccso.ccso_frame_flag == Some(true)),
            core.gdf_params.is_some_and(|gdf| gdf.gdf_frame_enable),
        ];
        filters = core::array::from_fn(|i| filters[i] || used[i]);
        coder.commit(&mut coded).unwrap();
        recon.extend(recon_bytes(&coded, config.bit_depth));
        units.push(coded.temporal_unit);
    }
    assert_eq!(filters, [true; 5], "deblock, CDEF, LR, CCSO, GDF");
    (units, recon, present)
}

/// Every chroma format and both bit depths and superblock sizes decode to the
/// encoder recon, with the same bytes on 1, 2 and 8 threads.
#[test]
fn superblock_offsets_decode_to_the_encoder_recon_on_any_thread_count() {
    each_case(
        [
            (BitDepth::Eight, 9, 200, false),
            (BitDepth::Ten, 9, 240, true),
            (BitDepth::Eight, 10, 200, false),
        ]
        .into_iter()
        .enumerate(),
        |(index, (bit_depth, preset, qp, sb128))| {
            let mut config = config(200, 136, bit_depth, preset, qp);
            config.chroma = CHROMAS[index];
            if sb128 {
                config
                    .preset_overrides
                    .push(("max_block_log2".into(), "7".into()));
            }
            let name = format!("{:?} {bit_depth:?} preset {preset}", config.chroma);
            let (one, recon, present) = delta_q_stream(config.clone(), 1);
            assert!(present.iter().all(|&on| on), "{name}");
            assert_same_samples(&decode(&one.concat()), &recon, &name);
            if index == 0 {
                assert!(delta_q_stream(config, 2).0 == one, "{name}: 2 threads");
            }
        },
    );
}

/// Offsets change the coded frame, no offsets code no `delta_q_present`, and
/// offsets that miss a superblock are refused.
#[test]
fn empty_offsets_code_no_delta_q() {
    let config = config(96, 64, BitDepth::Eight, 9, 150);
    let coder = IntraFrameCoder::new(&config).unwrap();
    let plan = crate::gop::plan(0, config.keyint);
    let source = panning_frame(&config, 0);
    let off = coder.code_frame(&source, &plan, 150, &[]).unwrap();
    let on = coder
        .code_frame(&source, &plan, 150, &offsets(&config, 1))
        .unwrap();
    let mut short = offsets(&config, 1);
    short.pop();
    assert!(matches!(
        coder.code_frame(&source, &plan, 150, &short),
        Err(Error::Unsupported { .. })
    ));
    let present = |coded: &CodedFrame| {
        let core = &coded.reference.as_ref().unwrap().0;
        core.delta_q_params.is_some_and(|dq| dq.delta_q_present)
    };
    assert!(!present(&off) && present(&on));
    assert_ne!(off.temporal_unit, on.temporal_unit);
}

/// Each frame's decoder output and `[delta_q_present, deblock, CDEF, LR,
/// CCSO, GDF, segmentation_enabled]` by display index.
type FrameTools = Arc<Mutex<BTreeMap<u64, (Vec<u8>, [bool; 7])>>>;

/// Records the [`FrameTools`] of each frame.
fn tool_recording(bit_depth: BitDepth, frames: &FrameTools) -> Tap {
    let frames = Arc::clone(frames);
    Box::new(move |_, _, plan, _, frame| {
        let core = frame.header();
        let tools = [
            core.delta_q_params.is_some_and(|dq| dq.delta_q_present),
            core.deblocking_filter_params
                .is_some_and(|df| df.apply_deblocking_filter.contains(&true)),
            core.cdef_params.is_some_and(|cdef| cdef.cdef_frame_enable),
            core.lr_params.as_ref().is_some_and(|lr| lr.uses_lr),
            core.ccso_params
                .as_ref()
                .is_some_and(|ccso| ccso.ccso_frame_flag == Some(true)),
            core.gdf_params.is_some_and(|gdf| gdf.gdf_frame_enable),
            core.segmentation_params
                .is_some_and(|seg| seg.segmentation_enabled),
        ];
        let entry = (recon_bytes(frame, bit_depth), tools);
        frames.lock().unwrap().insert(plan.display_index, entry);
    })
}

/// Nine frames of a texture that pans every second frame, at constant
/// quality (CRF 50 when `config` asks for qp 0, else its constant qp) with
/// the block-level temporal model at `strength` percent on
/// `threads` threads, through the [`Encoder`]: the units, the encoder recon
/// in display order, and the coded tools of each frame.
fn tpl_stream(
    config: Config,
    strength: u8,
    threads: usize,
) -> (Vec<Vec<u8>>, Vec<u8>, Vec<[bool; 7]>) {
    tpl_stream_of(config, strength, threads, panning_frame)
}

/// [`tpl_stream`] of the frames `frame` gives.
pub(super) fn tpl_stream_of(
    mut config: Config,
    strength: u8,
    threads: usize,
    frame: fn(&Config, u32) -> SourceFrame,
) -> (Vec<Vec<u8>>, Vec<u8>, Vec<[bool; 7]>) {
    if config.rate_control == (RateControlMode::ConstantQp { qp: 0 }) {
        config.rate_control = RateControlMode::Crf { crf: 50 };
    }
    config.threads = splot_parallel::ThreadCount::from(threads);
    config
        .preset_overrides
        .push(("tpl_delta_q".into(), strength.to_string()));
    let frames = Arc::default();
    let tap = tool_recording(config.bit_depth, &frames);
    let mut encoder = Encoder::new(config.clone()).unwrap().with_tap(tap);
    let mut units = Vec::new();
    for index in 0..9 {
        encoder.send_frame(frame(&config, index / 2)).unwrap();
        while let Some(packet) = encoder.receive_packet().unwrap() {
            units.push(packet.data);
        }
    }
    encoder.flush().unwrap();
    while let Some(packet) = encoder.receive_packet().unwrap() {
        units.push(packet.data);
    }
    let frames = frames.lock().unwrap();
    let recon = frames
        .values()
        .flat_map(|(recon, _)| recon.iter().copied())
        .collect();
    (
        units,
        recon,
        frames.values().map(|&(_, tools)| tools).collect(),
    )
}

/// Without a perceptual weight, the temporal model's superblock qindex and
/// lambda change the stream, which decodes to the encoder recon in mini-GOPs at
/// both superblock sizes, every
/// chroma format, with the same bytes on 1, 2 and 8 threads. Some
/// frames code `delta_q_present` and some do not, and every loop filter
/// codes in some frame.
#[test]
fn tpl_delta_q_streams_decode_to_the_encoder_recon_on_any_thread_count() {
    each_case(
        [
            (9, BitDepth::Eight, 0, true),
            (9, BitDepth::Ten, 0, false),
            (10, BitDepth::Eight, 200, false),
        ]
        .into_iter()
        .enumerate(),
        |(index, (preset, bit_depth, qp, sb128))| {
            let mut config = config(200, 136, bit_depth, preset, qp);
            config.chroma = CHROMAS[index];
            config.tune = crate::Tune::Psnr;
            if sb128 {
                config
                    .preset_overrides
                    .push(("max_block_log2".into(), "7".into()));
            }
            let name = format!("preset {preset} {bit_depth:?} {:?}", config.chroma);
            let (units, recon, tools) = tpl_stream(config.clone(), 100, 1);
            assert_same_samples(&decode(&units.concat()), &recon, &name);
            let used: [bool; 6] = core::array::from_fn(|i| tools.iter().any(|t| t[i]));
            assert_eq!(used, [true; 6], "{name}: {tools:?}");
            assert!(tools.iter().any(|t| !t[0]), "{name}: {tools:?}");
            assert!(
                units != tpl_stream(config.clone(), 0, 1).0,
                "{name}: no change"
            );
            if index == 0 {
                assert!(tpl_stream(config, 100, 2).0 == units, "{name}: 2");
            }
        },
    );
}

/// [`panning_frame`] with flat luma on its left half.
pub(super) fn half_flat_frame(config: &Config, index: u32) -> SourceFrame {
    let mut planes = panning_frame(config, index).samples();
    let width = config.width as usize;
    for (i, sample) in planes[0].iter_mut().enumerate() {
        if i % width < width / 2 {
            *sample = config.bit_depth.max_sample().div_ceil(2);
        }
    }
    SourceFrame::new(config, u64::from(index), planes).unwrap()
}

/// [`half_flat_frame`] with one step of noise in the flat half, which gives it
/// activity.
pub(super) fn half_quiet_frame(config: &Config, index: u32) -> SourceFrame {
    let mut planes = half_flat_frame(config, index).samples();
    let width = config.width as usize;
    for (at, sample) in planes[0].iter_mut().enumerate() {
        *sample -= u16::from(at % width < width / 2 && at * 7 % 5 == 0);
    }
    SourceFrame::new(config, u64::from(index), planes).unwrap()
}

/// `xpsnr_aq` codes superblock offsets in each rate-control mode, with and
/// without the temporal model. The stream decodes to the encoder recon and has the same
/// bytes on 1, 2 and 8 threads. A lossless stream does not change.
#[test]
fn xpsnr_aq_streams_decode_in_each_rate_control_mode() {
    let rate_modes = [
        RateControlMode::ConstantQp { qp: 150 },
        RateControlMode::Crf { crf: 40 },
        RateControlMode::CappedCrf {
            crf: 20,
            max_bitrate_kbps: 200,
            buffer_ms: 1000,
            initial_ms: 600,
        },
        RateControlMode::Vbr { bitrate_kbps: 200 },
        RateControlMode::Cbr {
            bitrate_kbps: 200,
            buffer_ms: 1000,
            initial_ms: 600,
        },
    ];
    each_case(rate_modes.into_iter().enumerate(), |(at, rate_control)| {
        let depth = [BitDepth::Eight, BitDepth::Ten][at % 2];
        let mut config = config(136, 136, depth, [9, 10][at % 2], 0);
        (config.rate_control, config.chroma) = (rate_control, CHROMAS[at % CHROMAS.len()]);
        let stream = |aq: &str, tpl, threads| {
            let mut config = config.clone();
            config.preset_overrides.push(("xpsnr_aq".into(), aq.into()));
            tpl_stream_of(config, tpl, threads, half_quiet_frame)
        };
        let name = format!("{rate_control:?}");
        let tpl = [80, 0][at % 2];
        let (units, recon, tools) = stream("100", tpl, 1);
        assert_same_samples(&decode(&units.concat()), &recon, &name);
        assert!(tools.iter().any(|t| t[0]), "{name}: {tools:?}");
        assert!(units != stream("0", tpl, 1).0, "{name}: no change");
        for threads in [2, 8] {
            assert!(stream("100", tpl, threads).0 == units, "{name}: {threads}");
        }
    });
}

/// Lossless frames keep their bytes with `xpsnr_aq`.
#[test]
fn xpsnr_aq_does_not_change_lossless_frames() {
    let mut config = config(72, 72, BitDepth::Eight, 9, 0);
    config
        .preset_overrides
        .push(("xpsnr_aq".into(), "0".into()));
    let stream = |config: &Config| {
        let mut encoder = Encoder::new(config.clone()).unwrap();
        for index in 0..3 {
            encoder.send_frame(half_quiet_frame(config, index)).unwrap();
        }
        encoder.flush().unwrap();
        std::iter::from_fn(|| encoder.receive_packet().unwrap())
            .map(|packet| packet.data)
            .collect::<Vec<_>>()
    };
    let off = stream(&config);
    config.preset_overrides.last_mut().unwrap().1 = "100".into();
    assert_eq!(stream(&config), off);
}

/// Each frame moves its superblocks by the visibility of errors in them, and only key
/// and base frames by their importance. Segments take the visibility over in a frame
/// that has them, so no block gets it twice.
#[test]
fn xpsnr_aq_weights_each_block_once() {
    let mut config = config(200, 136, BitDepth::Eight, 9, 150);
    for (name, value) in [("delta_q_res", "1"), ("xpsnr_aq", "100")] {
        config.preset_overrides.push((name.into(), value.into()));
    }
    let source = half_quiet_frame(&config, 0);
    let plan = crate::gop::plan(0, config.keyint);
    let leaf = GopFrame { layer: 1, ..plan };
    let logs = (0..13 * 9).map(|at| crate::tpl::BlockLog {
        log2: 0,
        weight: 1,
        visibility: if at % 13 < 4 { 2048 } else { 1024 },
    });
    let importance = crate::tpl::BlockImportance {
        grid: (13, 9, 16),
        strength: 100,
        xpsnr_aq: 100,
        is_screen: false,
        deep_block_tpl: false,
        frames: [(plan.display_index, logs.collect())].into(),
    };
    let mut coder = IntraFrameCoder::new(&config).unwrap();
    coder.set_block_importance(importance.clone());
    let quant = coder.superblock_quant(&plan, &source);
    assert!(quant[0].1 < -512 && quant[1].1 > 256, "{quant:?}");
    assert_eq!(coder.superblock_quant(&leaf, &source), quant);
    config
        .preset_overrides
        .push(("segmentation".into(), "1".into()));
    let mut coder = IntraFrameCoder::new(&config).unwrap();
    coder.set_block_importance(importance);
    assert!(coder.superblock_quant(&plan, &source).is_empty());
    let (units, recon, tools) = tpl_stream_of(config.clone(), 0, 1, half_quiet_frame);
    assert_same_samples(&decode(&units.concat()), &recon, "segments");
    assert!(
        tools.iter().all(|t| !t[0]) && tools.iter().any(|t| t[6]),
        "{tools:?}"
    );
    config
        .preset_overrides
        .push(("segmentation".into(), "0".into()));
    let (off, ..) = tpl_stream_of(config, 0, 1, half_quiet_frame);
    assert!(off.concat() != units.concat());
}

/// A strength of the temporal model that moves the lambda of leaves but no
/// superblock qindex, in the search with trials and in the single pass, writes the
/// same bytes on any thread count.
#[test]
fn leaf_lambda_streams_are_thread_count_invariant() {
    each_case([8, 10], |preset| {
        let mut config = config(136, 136, BitDepth::Eight, preset, 0);
        config.tune = crate::Tune::Psnr;
        config.rate_control = RateControlMode::Crf { crf: 42 };
        let stream =
            |strength, threads| tpl_stream_of(config.clone(), strength, threads, half_flat_frame);
        let (units, _, tools) = stream(5, 1);
        assert!(stream(5, 2).0 == units, "{preset}: 2 threads");
        assert!(tools.iter().all(|t| !t[0]), "{tools:?}");
        assert!(stream(0, 1).0 != units, "{preset}: no leaf moves");
    });
}

/// In a 256x256 sequence, key and intra-only frames code offsets
/// and segments on a 128x128 grid (§ 5.18.2).
#[test]
fn sb256_sequences_use_the_128_grid_for_intra_frames() {
    let mut config = config(200, 136, BitDepth::Eight, 9, 0);
    config.preset_overrides.extend([
        ("max_block_log2".into(), "8".into()),
        ("sb256_min_height".into(), "64".into()),
    ]);
    let (units, recon, tools) = tpl_stream(config.clone(), 100, 1);
    assert_same_samples(&decode(&units.concat()), &recon, "sb256");
    assert!(tools.iter().any(|t| t[0]), "{tools:?}");
    config.preset_overrides.extend([
        ("intra_only".into(), "1".into()),
        ("segmentation".into(), "1".into()),
        ("xpsnr_aq".into(), "100".into()),
    ]);
    let (units, recon, _) = tpl_stream(config, 100, 1);
    assert_same_samples(&decode(&units.concat()), &recon, "intra-only");
}

/// A frame whose superblock offsets all snap to 0 at the `delta_q_res` step
/// codes no `delta_q_present`; one offset beyond half a step codes it.
#[test]
fn offsets_that_snap_to_zero_code_no_delta_q() {
    let mut config = config(200, 136, BitDepth::Eight, 9, 150);
    config.tune = crate::Tune::Psnr;
    let half_step = 1i16 << (config.preset.params().delta_q_res - 1);
    let mut coder = IntraFrameCoder::new(&config).unwrap();
    let plan = crate::gop::plan(1, config.keyint);
    let (cols, rows) = (13, 9);
    let block = |log2| crate::tpl::BlockLog {
        log2,
        weight: 1,
        visibility: 0,
    };
    let mut logs = vec![block(0); cols * rows];
    logs[0] = block(2560);
    let grid = (cols, rows, 16);
    let (mut empty, mut coded) = (false, false);
    for strength in 1..=100 {
        coder.set_block_importance(crate::tpl::BlockImportance {
            grid,
            strength,
            xpsnr_aq: 0,
            is_screen: false,
            deep_block_tpl: false,
            frames: [(plan.display_index, logs.clone())].into(),
        });
        let quant = coder.superblock_quant(&plan, &synthetic_frame(&config, 1));
        let importance = crate::tpl::FrameImportance {
            logs: &logs,
            grid,
            strength,
            xpsnr_aq: 0,
            is_screen: false,
            q8: None,
        };
        let model = importance.superblock_quant((4, 3, 64));
        let snaps_to_zero = model.iter().all(|&(offset, _)| offset.abs() <= half_step);
        assert_eq!(quant.is_empty(), snaps_to_zero, "{strength}: {model:?}");
        (empty, coded) = (empty || snaps_to_zero, coded || !snaps_to_zero);
    }
    assert!(empty && coded);
}

/// AVM decodes frames with superblock qindex deltas to the splot output.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_delta_q_frames_like_splot() {
    let avmdec = required_avm_decoder();
    for (bit_depth, preset, qp) in [(BitDepth::Eight, 9, 200), (BitDepth::Ten, 6, 240)] {
        let config = config(200, 136, bit_depth, preset, qp);
        let (units, recon, _) = delta_q_stream(config.clone(), 2);
        let avm = avm_decode(&avmdec, &units, (200, 136), bit_depth, "delta-q");
        assert!(avm == recon, "{bit_depth:?}: AVM output differs");
        let (units, recon, _) = tpl_stream(config.clone(), 100, 2);
        let avm = avm_decode(&avmdec, &units, (200, 136), bit_depth, "tpl-delta-q");
        assert!(
            avm == recon,
            "{bit_depth:?}: AVM output of the temporal model differs"
        );
    }
}

/// Preset 6 with TIP output, explicit TIP quantization and the plane
/// quantizer deltas `[y, u, v]`.
fn with_plane_deltas([y, u, v]: [i8; 3]) -> &'static crate::preset::PresetParams {
    Box::leak(Box::new(crate::preset::PresetParams {
        y_dc_delta_q: y,
        u_delta_q: u,
        v_delta_q: v,
        tip: 1,
        tip_output: 200,
        df_sub_pu: true,
        tip_explicit_qp: true,
        ..*crate::test_support::tool_row(9)
    }))
}

/// A panning mini-GOP stream in `chroma` with the plane deltas `d` on
/// `threads` threads: its units, the encoder recon and the frame headers.
fn plane_delta_stream(
    chroma: PixelFormat,
    d: [i8; 3],
    threads: usize,
) -> (
    Vec<u8>,
    Vec<u8>,
    Vec<splot_core::headers::frame::FrameHeaderCore>,
) {
    let mut config = config(72, 40, BitDepth::Eight, 9, 150);
    config.chroma = chroma;
    config.threads = splot_parallel::ThreadCount::from(threads);
    let coder = IntraFrameCoder::with_preset(&config, with_plane_deltas(d)).unwrap();
    let (units, expected, cores, _) =
        super::carry::planned_stream_of(&config, coder, panning_frame, 150);
    (units, expected, cores)
}

const PLANE_DELTAS: [[i8; 3]; 4] = [[-9, 0, 0], [0, 12, 12], [0, 0, -7], [-9, 12, -7]];

/// Each plane quantizer delta alone and all three together, in 4:2:0 and
/// 4:4:4: key and inter frames code them (§ 5.18.6.1), the TIP output
/// frames (4:2:0 here) code the chroma AC deltas of explicit TIP quantization, the stream
/// decodes to the encoder recon, and multiple threads code the same bytes.
#[test]
fn plane_delta_q_streams_decode_alike_on_any_thread_count() {
    let mut tip_outputs = 0;
    for chroma in [PixelFormat::Yuv420, PixelFormat::Yuv444] {
        for d in PLANE_DELTAS {
            let (units, expected, cores) = plane_delta_stream(chroma, d, 1);
            let name = format!("{chroma:?} {d:?}");
            let [y, u, v] = d.map(i32::from);
            let mut kinds = [0; 2];
            for core in &cores {
                let q = core.quantization_params.unwrap();
                if core.obu_type == splot_core::types::ObuType::RegularTip {
                    assert_eq!((q.delta_q_u_ac, q.delta_q_v_ac), (u, v), "{name}");
                    tip_outputs += 1;
                } else {
                    let got = [
                        q.delta_q_y_dc,
                        q.delta_q_u_dc,
                        q.delta_q_u_ac,
                        q.delta_q_v_dc,
                    ];
                    assert_eq!((got, q.delta_q_v_ac), ([y, u, u, v], v), "{name}");
                    kinds[usize::from(core.inter.is_some())] += 1;
                }
            }
            assert!(kinds.iter().all(|&count| count > 0), "{name}: {kinds:?}");
            assert_same_samples(&decode(&units), &expected, &name);
            if chroma == PixelFormat::Yuv420 && d == PLANE_DELTAS[3] {
                let other = plane_delta_stream(chroma, d, 2).0;
                assert!(other == units, "{name}: 2 threads");
            }
        }
    }
    assert!(tip_outputs > 0, "no TIP output frame");
}

/// AVM decodes plane quantizer delta streams like splot.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_plane_delta_q_streams_like_splot() {
    let avmdec = required_avm_decoder();
    for chroma in [PixelFormat::Yuv420, PixelFormat::Yuv444] {
        for d in PLANE_DELTAS {
            let (units, expected, _) = plane_delta_stream(chroma, d, 1);
            let name = format!("planedq{chroma:?}{}", d.map(|x| x.to_string()).join("_"));
            let avm = avm_decode(&avmdec, &[units], (72, 40), BitDepth::Eight, &name);
            assert!(avm == expected, "{chroma:?} {d:?}: AVM output differs");
        }
    }
}

#[test]
fn tpl_pyramid_superblock_delta_q_decodes_to_recon_across_threads() {
    for depth in [BitDepth::Eight, BitDepth::Ten] {
        let mut cfg = config(128, 64, depth, 6, 140);
        cfg.keyint = core::num::NonZeroU32::new(12).unwrap();
        cfg.preset_overrides.extend(
            [("tpl_delta_q", "100"), ("tpl_pyramid", "1")].map(|(k, v)| (k.into(), v.into())),
        );
        let run = |threads: usize| {
            let mut c = cfg.clone();
            c.threads = crate::ThreadCount::from(threads);
            let mut encoder = Encoder::new(c.clone()).unwrap();
            let mut units = Vec::new();
            for index in 0..18 {
                let frame = crate::lookahead::tests::frame(&c, index, index as usize * 2, 0);
                encoder.send_frame(frame).unwrap();
                while let Some(pkt) = encoder.receive_packet().unwrap() {
                    units.push(pkt.data);
                }
            }
            encoder.flush().unwrap();
            while let Some(pkt) = encoder.receive_packet().unwrap() {
                units.push(pkt.data);
            }
            units
        };
        let one = run(1);
        assert!(!one.is_empty());
        let expected_bytes = 18 * (128 * 64 * 3 / 2) * if depth == BitDepth::Eight { 1 } else { 2 };
        assert_eq!(decode(&one.concat()).len(), expected_bytes);
        for threads in [2, 8] {
            assert!(run(threads) == one, "{depth:?} {threads}T mismatch");
        }
    }
}

#[test]
fn sub_half_step_offsets_snap_lambda_to_zero_under_step_two() {
    let config = config(192, 64, BitDepth::Eight, 9, 150);
    let mut coder = IntraFrameCoder::new(&config).unwrap();
    let plan = crate::gop::plan(1, config.keyint);
    let grid = (12, 4, 16);
    let block = |log2| crate::tpl::BlockLog {
        log2,
        weight: 1,
        visibility: 0,
    };
    let mut logs = vec![block(150); grid.0 * grid.1];
    for r in 0..4 {
        for c in 0..4 {
            logs[r * grid.0 + c] = block(250);
        }
    }
    coder.set_block_importance(crate::tpl::BlockImportance {
        grid,
        strength: 100,
        xpsnr_aq: 0,
        is_screen: false,
        deep_block_tpl: false,
        frames: [(plan.display_index, logs)].into(),
    });
    let quant = coder.superblock_quant(&plan, &synthetic_frame(&config, 1));
    assert!(!quant.is_empty());
    for &(offset, lambda_log2) in &quant {
        assert_eq!(offset % 2, 0);
        if offset == 0 {
            assert_eq!(lambda_log2, 0);
        }
    }
}

/// Under `psnr_aq > 0 && xpsnr_aq == 0`, high-spatial-energy superblocks take
/// negative `delta_q` while lambda remains at frame MSE lambda plus TPL-only
/// moves, and under `segmentation > 0 && xpsnr_aq > 0`, `SuperblockImportance`
/// subtracts the segment's `ALT_Q` lambda move rather than double-counting it.
#[test]
fn psnr_aq_and_segmentation_decouple_lambda_from_segment_alt_q() {
    let mut cfg = config(192, 64, BitDepth::Eight, 9, 150);
    cfg.tune = crate::Tune::Psnr;
    cfg.preset_overrides = vec![
        ("segmentation".into(), "1".into()),
        ("delta_q_res".into(), "0".into()),
    ];
    let resolved = cfg.resolve().unwrap().normal.params;
    assert_eq!((resolved.xpsnr_aq, resolved.psnr_aq), (0, 30));

    let logs = [
        crate::tpl::BlockLog {
            log2: 0,
            weight: 1,
            visibility: 4096,
        },
        crate::tpl::BlockLog {
            log2: 0,
            weight: 1,
            visibility: 1024,
        },
    ];
    let no_seg = crate::preset::PresetParams {
        segmentation: 0,
        ..resolved
    };
    let imp = crate::tpl::FrameImportance {
        logs: &logs,
        grid: (2, 1, 16),
        strength: 0,
        xpsnr_aq: 30,
        is_screen: false,
        q8: None,
    };
    let psnr_q = crate::tpl::superblock_quant_with_mask(Some(imp), (2, 1, 16), &no_seg, None, &[]);
    assert!(psnr_q[0].0 < 0 && psnr_q[1].0 > 0, "{psnr_q:?}");
    assert_eq!((psnr_q[0].1, psnr_q[1].1), (0, 0));

    let base_lambda = crate::rd::Lambda::from_qindex(150, BitDepth::Eight).unwrap();
    let mut sb_imp = crate::tpl::SuperblockImportance::new(
        crate::tpl::FrameImportance {
            xpsnr_aq: 100,
            ..imp
        },
        base_lambda.scaled(-192),
    );
    sb_imp.start((0, 0, 16, 16), base_lambda.scaled(-192));
    sb_imp.set_segment_lambda_log2(-192);
    let leaf = sb_imp.leaf_lambda((0, 0, 16, 16));
    let expected = base_lambda.scaled(-1536);
    let ratio = leaf.sse_per_bit_q16() as f64 / expected.sse_per_bit_q16() as f64;
    assert!((ratio - 1.0).abs() < 0.02, "{ratio}");

    let mut seg_cfg = config(192, 64, BitDepth::Eight, 9, 150);
    seg_cfg.tune = crate::Tune::Psnr;
    seg_cfg
        .preset_overrides
        .push(("segmentation".into(), "1".into()));
    let (units, recon, tools) = tpl_stream_of(seg_cfg, 80, 1, half_quiet_frame);
    assert_same_samples(&decode(&units.concat()), &recon, "psnr-aq-seg");
    assert!(tools.iter().any(|t| t[6]), "{tools:?}");
}

/// Clipped `ALT_Q` segments subtract only the surviving clamped delta so
/// [`SuperblockImportance::leaf_lambda`] does not over-subtract the unclipped
/// nominal segment shift.
#[test]
fn clipped_segment_aq_subtracts_only_surviving_lambda_delta() {
    assert_eq!(
        crate::fast_md::clamp_aq_lambda(120, 120, 96, 1, -512, -512),
        (-512, -512)
    );
    assert_eq!(
        crate::fast_md::clamp_aq_lambda(22, 22, 1, 1, -4096, -4096),
        (-480, -480)
    );
    assert_eq!(
        crate::fast_md::clamp_aq_lambda(22, 1, 1, 1, -4608, -4096),
        (-480, 0)
    );

    let mut seg_cfg = config(192, 64, BitDepth::Eight, 9, 22);
    seg_cfg
        .preset_overrides
        .push(("segmentation".into(), "1".into()));
    let (units, recon, _) = tpl_stream_of(seg_cfg, 80, 1, half_quiet_frame);
    assert_same_samples(&decode(&units.concat()), &recon, "clipped-seg-aq");
}
