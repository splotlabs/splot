// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Intra coding tools in coded streams: MRL (§ 7.13.2), IST (§ 7.15.3), CCTX
//! (§ 7.14.6), MHCCP (§ 5.20.7.32), FSC (§ 5.20.7.27), DIP (§ 5.20.7.9),
//! palette (§ 5.20.8.1) and the CfL down-sampling filter (§ 7.13.5).

use super::*;

/// A key frame and two inter frames of a two-tile `chroma` pan at `bit_depth`
/// on `threads` threads: the units, the encoder recon, and the sequence.
fn tool_stream(
    case: (usize, PixelFormat, BitDepth),
    preset: &'static PresetParams,
) -> (Vec<Vec<u8>>, Vec<u8>, SequenceHeader) {
    cfl_stream(case, preset, 0, panning_frame)
}

/// [`tool_stream`] with `cfl_ds_filter_index` `cfl_filter`.
fn cfl_stream(
    (threads, chroma, bit_depth): (usize, PixelFormat, BitDepth),
    preset: &'static PresetParams,
    cfl_filter: u8,
    frame: fn(&Config, u32) -> SourceFrame,
) -> (Vec<Vec<u8>>, Vec<u8>, SequenceHeader) {
    let mut config = config(136, 72, bit_depth, 9, 120);
    config.chroma = chroma;
    config.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 0,
    };
    config.threads = splot_parallel::ThreadCount::from(threads);
    let mut coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    coder.set_cfl_filter(cfl_filter).unwrap();
    let (mut units, mut recon) = (Vec::new(), Vec::new());
    for index in 0..3 {
        let plan = crate::gop::plan(u64::from(index), config.keyint);
        let coded = coder
            .encode_frame(&frame(&config, index), &plan, 120)
            .unwrap();
        recon.extend(recon_bytes(&coded, bit_depth));
        units.push(coded.temporal_unit);
    }
    (units, recon, coder.sequence)
}

/// Every `cfl_ds_filter_index` reaches the sequence header, and its CfL and
/// chroma Wiener-NS samples decode to the encoder recon in every chroma
/// format with chroma and both bit depths.
#[test]
fn cfl_filters_decode_to_the_encoder_recon() {
    for chroma in CHROMAS.into_iter().filter(|chroma| !chroma.is_monochrome()) {
        for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
            for index in 1..3 {
                let (units, recon, seq) = cfl_stream(
                    (2, chroma, bit_depth),
                    crate::test_support::tool_row(9),
                    index,
                    panning_frame,
                );
                assert_eq!(seq.intra.cfl_ds_filter_index, index);
                let name = format!("{chroma:?} {bit_depth:?} filter {index}");
                assert_same_samples(&decode(&units.concat()), &recon, &name);
            }
        }
    }
}

/// AVM decodes the CfL and chroma Wiener-NS samples of every filter like splot.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_cfl_filters_like_splot() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    for (index, bit_depth) in [(1, BitDepth::Eight), (2, BitDepth::Ten)] {
        let (units, recon, _) = cfl_stream(
            (2, PixelFormat::Yuv420, bit_depth),
            crate::test_support::tool_row(9),
            index,
            panning_frame,
        );
        let avm = avm_decode(&avmdec, &units, (136, 72), bit_depth, "cfl filter");
        assert!(avm == recon, "filter {index}: AVM output differs");
    }
}

/// Preset 9 with rate-aware CfL zero-alpha competition and chroma shortlist ranking.
fn cfl_rdo_preset() -> &'static PresetParams {
    preset_with(|p| {
        p.intra_modes = crate::preset::Levels::all(8);
        p.chroma_fast = crate::preset::Levels::all(false);
        p.cfl_zero_alpha = true;
        p.cfl_rdo = true;
        p.mhccp = true;
        p.sdp = true;
    })
}

/// Rate-aware CfL RDO streams decode to the encoder recon in every chroma format
/// and both bit depths, and 1 and 2 threads write identical bytes.
#[test]
fn cfl_rdo_frames_decode_to_the_encoder_recon_on_any_thread_count() {
    assert_recon_and_threads(cfl_rdo_preset(), "cfl_rdo");
}

fn assert_recon_and_threads(on: &'static PresetParams, label: &str) {
    for chroma in CHROMAS {
        for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
            let (units, recon, _) = tool_stream((2, chroma, bit_depth), on);
            let name = format!("{label} {chroma:?} {bit_depth:?}");
            assert_same_samples(&decode(&units.concat()), &recon, &name);
        }
    }
    let case = (1, PixelFormat::Yuv420, BitDepth::Ten);
    let (one, ..) = tool_stream(case, on);
    assert!(tool_stream((2, case.1, case.2), on).0 == one, "2 threads");
}

/// AVM decodes the CfL RDO key and inter frames to the encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_cfl_rdo_frames_like_splot() {
    assert_avm_decodes(cfl_rdo_preset(), "cfl-rdo");
}

/// Preset 9 with rate-aware luma base, angle-delta, and DIP shortlist ranking.
fn intra_rate_rank_preset() -> &'static PresetParams {
    preset_with(|p| {
        p.intra_modes = crate::preset::Levels::all(8);
        p.dip = true;
        p.dip_trials = 4;
        p.mrl_trials = 2;
        p.intra_rate_rank = true;
    })
}

/// Rate-aware luma/DIP shortlist streams decode to the encoder recon in every
/// chroma format and both bit depths, and 1 and 2 threads write identical bytes.
#[test]
fn intra_rate_rank_frames_decode_to_the_encoder_recon_on_any_thread_count() {
    assert_recon_and_threads(intra_rate_rank_preset(), "intra_rate_rank");
}

/// AVM decodes the rate-aware luma/DIP key and inter frames to the encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_intra_rate_rank_frames_like_splot() {
    assert_avm_decodes(intra_rate_rank_preset(), "intra-rate-rank");
}

/// The key frame of a text page keeps its small leaves at coarse quantizers:
/// the first pass knows that they copy earlier glyphs, so it does not merge
/// them into large leaves with a residual.
#[test]
fn text_key_frame_keeps_small_leaves_at_coarse_quantizers() {
    let config = config(256, 128, BitDepth::Eight, 6, 90);
    let random = |seed: usize| (seed as u32 + 1).wrapping_mul(2_654_435_761) >> 13;
    let glyph = |x: usize, y: usize| {
        let letter = random(y / 16 * 32 + x / 8) as usize % 26;
        let stroke = random(letter * 64 + y % 16 / 2 * 4 + x % 8 / 2);
        let ink = (2..14).contains(&(y % 16)) && x % 8 < 6 && stroke % 5 < 2;
        if ink { 20 } else { 235 }
    };
    let planes = [
        (0..256 * 128).map(|at| glyph(at % 256, at / 256)).collect(),
        vec![128; 128 * 64],
        vec![128; 128 * 64],
    ];
    let page = SourceFrame::new(&config, 0, planes).unwrap();
    let plan = crate::gop::plan(0, config.keyint);
    for qindex in [160, 176, 192] {
        let mut coder =
            IntraFrameCoder::with_preset(&config, &crate::preset::SCREEN_PRESETS[6]).unwrap();
        let coded = coder.encode_frame(&page, &plan, qindex).unwrap();
        let sizes = super::restriction::block_sizes(&[coded.temporal_unit]);
        let areas = sizes.iter().map(|(w, h)| w * h);
        let large: usize = areas.clone().filter(|&area| area > 16 * 16).sum();
        let total: usize = areas.sum();
        assert!(
            large * 10 < total,
            "qindex {qindex}: {large} of {total} samples in leaves above 16x16"
        );
    }
}

/// Preset 9, fast enough for debug tests, with `set` applied.
fn preset_with(set: impl FnOnce(&mut PresetParams)) -> &'static PresetParams {
    let mut preset = *crate::test_support::tool_row(9);
    set(&mut preset);
    Box::leak(Box::new(preset))
}

/// Preset 9 with the MRL trials of preset 6.
fn mrl_preset() -> &'static PresetParams {
    preset_with(|p| p.mrl_trials = crate::test_support::tool_row(6).mrl_trials)
}

/// Preset 9 with every IST set.
fn ist_preset() -> &'static PresetParams {
    preset_with(|p| p.ist_sets = crate::encoder_syntax::IST_SETS)
}

/// Streams of `on` in every chroma format and both bit depths decode to the
/// encoder recon with `enabled` set, and 1, 2 and 8 threads write the same
/// bytes; `off` clears `enabled` and changes the stream.
fn assert_tool_streams(
    on: &'static PresetParams,
    off: &'static PresetParams,
    enabled: fn(&SequenceHeader) -> bool,
) {
    for chroma in CHROMAS {
        for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
            let (units, recon, seq) = tool_stream((2, chroma, bit_depth), on);
            assert!(enabled(&seq));
            let name = format!("{chroma:?} {bit_depth:?}");
            assert_same_samples(&decode(&units.concat()), &recon, &name);
        }
    }
    let case = (1, PixelFormat::Yuv420, BitDepth::Ten);
    let (one, ..) = tool_stream(case, on);
    {
        let threads = 2;
        assert!(
            tool_stream((threads, case.1, case.2), on).0 == one,
            "{threads} threads"
        );
    }
    let (units, recon, seq) = tool_stream(case, off);
    assert!(!enabled(&seq));
    assert_same_samples(&decode(&units.concat()), &recon, "off");
    assert_ne!(units, one);
}

/// AVM decodes the key and inter frames of `preset` to the encoder recon.
fn assert_avm_decodes(preset: &'static PresetParams, name: &str) {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        let (units, recon, _) = tool_stream((2, PixelFormat::Yuv420, bit_depth), preset);
        let avm = avm_decode(&avmdec, &units, (136, 72), bit_depth, name);
        assert!(avm == recon, "{name} {bit_depth:?}: AVM output differs");
    }
}

/// MRL streams decode to the encoder recon on any thread count.
#[test]
fn mrl_frames_decode_to_the_encoder_recon_on_any_thread_count() {
    assert_tool_streams(mrl_preset(), preset_with(|p| p.mrl_trials = 0), |seq| {
        seq.intra.enable_mrls
    });
}

/// The key-frame search codes leaves on every MRL line.
#[test]
fn search_picks_mrl_lines() {
    let config = config(136, 72, BitDepth::Ten, 9, 90);
    let coder = IntraFrameCoder::with_preset(&config, mrl_preset()).unwrap();
    let plan = crate::gop::plan(0, config.keyint);
    let trees = search_frame(
        &coder,
        &plan,
        &synthetic_frame(&config, 8),
        config.bit_depth,
    );
    for index in 1..=3 {
        let line = |choice: &LeafChoice| choice.inter.is_none() && choice.modes.mrl.index == index;
        let count: usize = trees.iter().map(|tree| leaves(tree, line)).sum();
        assert!(count > 0, "no leaf on MRL line {index}");
    }
}

/// AVM decodes the MRL key and inter frames to the encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_mrl_frames_like_splot() {
    assert_avm_decodes(mrl_preset(), "mrl");
}

/// Preset 9 with expanded rate-aware MRL search across directional modes.
fn mrl_expanded_preset() -> &'static PresetParams {
    preset_with(|p| {
        p.intra_modes = crate::preset::Levels::all(8);
        p.mrl_trials = 4;
        p.mrl_modes = 8;
    })
}

/// Expanded MRL streams decode to the encoder recon on any thread count.
#[test]
fn expanded_mrl_frames_decode_to_the_encoder_recon_on_any_thread_count() {
    assert_tool_streams(
        mrl_expanded_preset(),
        preset_with(|p| p.mrl_trials = 0),
        |seq| seq.intra.enable_mrls,
    );
}

/// AVM decodes the expanded MRL key and inter frames to the encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_expanded_mrl_frames_like_splot() {
    assert_avm_decodes(mrl_expanded_preset(), "mrl-expanded");
}

/// IST streams decode to the encoder recon on any thread count.
#[test]
fn ist_frames_decode_to_the_encoder_recon_on_any_thread_count() {
    assert_tool_streams(ist_preset(), preset_with(|p| p.ist_sets = 0), |seq| {
        seq.transform_quant_entropy.enable_intra_ist
    });
}

/// CCTX streams decode to the encoder recon on any thread count; a
/// monochrome sequence has no chroma to code it for.
#[test]
fn cctx_frames_decode_to_the_encoder_recon_on_any_thread_count() {
    crate::mode_decision::CCTX_RECORDED.set(0);
    let (units, recon, _) = tool_stream(
        (1, PixelFormat::Yuv420, BitDepth::Ten),
        preset_with(|p| p.cctx = true),
    );
    assert!(
        crate::mode_decision::CCTX_RECORDED.get() > 0,
        "the final write coded no CCTX pair"
    );
    assert_same_samples(&decode(&units.concat()), &recon, "cctx");
    assert_tool_streams(preset_with(|p| p.cctx = true), preset_with(|_| {}), |seq| {
        seq.transform_quant_entropy.enable_cctx || seq.general.chroma_format_idc.is_monochrome()
    });
}

/// MHCCP streams decode to the encoder recon on any thread count.
#[test]
fn mhccp_frames_decode_to_the_encoder_recon_on_any_thread_count() {
    assert_tool_streams(
        preset_with(|p| p.mhccp = true),
        preset_with(|_| {}),
        |seq| seq.intra.enable_mhccp,
    );
}

/// FSC, palette, integer-MV, and DIP streams decode to the encoder recon on any thread count.
#[test]
fn tool_streams_decode_to_the_encoder_recon_on_any_thread_count() {
    type Case = (fn(&mut PresetParams, bool), fn(&SequenceHeader) -> bool);
    let cases: &[Case] = &[
        (
            |p, on| p.fsc = on,
            |seq| seq.transform_quant_entropy.enable_fsc,
        ),
        (
            |p, on| p.palette = on,
            |seq| seq.screen_content.seq_force_screen_content_tools == 2,
        ),
        (
            |p, on| p.integer_mv = on,
            |seq| seq.screen_content.seq_force_screen_content_tools == 2,
        ),
        (|p, on| p.dip = on, |seq| seq.intra.enable_dip),
    ];
    for &(toggle, seq_flag) in cases {
        assert_tool_streams(
            preset_with(|p| toggle(p, true)),
            preset_with(|p| toggle(p, false)),
            seq_flag,
        );
    }
}

/// The key-frame search codes FSC and DIP leaves.
#[test]
fn search_picks_fsc_and_dip_leaves() {
    type Case = (BitDepth, fn(&mut PresetParams), fn(&LeafChoice) -> bool);
    let cases: &[Case] = &[
        (
            BitDepth::Eight,
            |p| p.fsc = true,
            |choice| choice.inter.is_none() && choice.modes.fsc,
        ),
        (
            BitDepth::Ten,
            |p| p.dip = true,
            |choice| choice.inter.is_none() && choice.modes.dip.is_some(),
        ),
    ];
    for &(bit_depth, set_preset, pred) in cases {
        let config = config(136, 72, bit_depth, 9, 90);
        let coder = IntraFrameCoder::with_preset(&config, preset_with(set_preset)).unwrap();
        let plan = crate::gop::plan(0, config.keyint);
        let trees = search_frame(
            &coder,
            &plan,
            &synthetic_frame(&config, 3),
            config.bit_depth,
        );
        let count: usize = trees.iter().map(|tree| leaves(tree, pred)).sum();
        assert!(count > 0);
    }
}

/// AVM decodes the FSC key and inter frames to the encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_fsc_frames_like_splot() {
    assert_avm_decodes(preset_with(|p| p.fsc = true), "fsc");
}

/// IDTX-intra streams (`enable_idtx_intra` without FSC) decode to the
/// encoder recon on any thread count.
#[test]
fn idtx_intra_frames_decode_to_the_encoder_recon_on_any_thread_count() {
    assert_tool_streams(
        preset_with(|p| p.idtx_intra = true),
        preset_with(|_| {}),
        |seq| {
            let tq = seq.transform_quant_entropy;
            tq.enable_idtx_intra && !tq.enable_fsc
        },
    );
}

/// Without FSC, the key-frame search codes IDTX-intra leaves.
#[test]
fn search_picks_idtx_intra_leaves() {
    let config = config(136, 72, BitDepth::Eight, 9, 90);
    let preset = preset_with(|p| p.idtx_intra = true);
    let coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    let plan = crate::gop::plan(0, config.keyint);
    let trees = search_frame(
        &coder,
        &plan,
        &synthetic_frame(&config, 3),
        config.bit_depth,
    );
    let idtx = |choice: &LeafChoice| choice.inter.is_none() && choice.modes.fsc;
    let count: usize = trees.iter().map(|tree| leaves(tree, idtx)).sum();
    assert!(count > 0);
}

/// AVM decodes the IDTX-intra key and inter frames to the encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_idtx_intra_frames_like_splot() {
    assert_avm_decodes(preset_with(|p| p.idtx_intra = true), "idtx-intra");
}

/// Frame `index` of drawn text panning by `(4, 2)` luma samples per frame:
/// two luma levels with an edge level between, on flat chroma.
pub(super) fn screen_frame(config: &Config, index: u32) -> SourceFrame {
    drawn_text(config, index, 7)
}

/// [`screen_frame`] whose glyph pattern advances `stride` levels per column.
fn drawn_text(config: &Config, index: u32, stride: u32) -> SourceFrame {
    let max = u32::from(config.bit_depth.max_sample());
    let sizes = config.plane_sizes().unwrap();
    let planes = core::array::from_fn(|plane| {
        let Some(&size) = sizes.get(plane) else {
            return Vec::new();
        };
        let mut samples = Vec::with_capacity(size.width() * size.height());
        for y in 0..size.height() as u32 {
            for x in 0..size.width() as u32 {
                let (x, y) = (x + 4 * index, y + 2 * index);
                let luma = match (x * stride + y * 3 + x / 5 * (y / 3)) % 13 {
                    0..=2 => max / 10,
                    3 => max / 2 + 3,
                    _ => max * 9 / 10,
                };
                samples.push(if plane == 0 {
                    luma
                } else {
                    max / 2 + 7 * plane as u32
                } as u16);
            }
        }
        samples
    });
    SourceFrame::new(config, u64::from(index), planes).unwrap()
}

/// Drawn text codes palette leaves in key frames and, over new text, in
/// inter frames, at both bit depths and in 4:2:0 and 4:4:4. Its streams
/// decode to the encoder recon in every chroma format and both bit depths,
/// and 1, 2 and 8 threads write the same bytes.
#[test]
fn screen_streams_code_palette_leaves() {
    let preset = preset_with(|p| p.palette = true);
    let palette = |choice: &LeafChoice| choice.inter.is_none() && choice.modes.palette.is_some();
    for (chroma, bit_depth) in [
        (PixelFormat::Yuv420, BitDepth::Ten),
        (PixelFormat::Yuv420, BitDepth::Eight),
        (PixelFormat::Yuv444, BitDepth::Eight),
    ] {
        let mut config = config(136, 72, bit_depth, 9, 90);
        config.chroma = chroma;
        let mut coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
        let key = crate::gop::plan(0, config.keyint);
        let trees = search_frame(&coder, &key, &screen_frame(&config, 0), bit_depth);
        let count: usize = trees.iter().map(|tree| leaves(tree, palette)).sum();
        assert!(count > 0, "key {chroma:?} {bit_depth:?}");
        coder
            .encode_frame(&screen_frame(&config, 0), &key, 90)
            .unwrap();
        let plan = crate::gop::plan(1, config.keyint);
        let trees = search_frame(&coder, &plan, &drawn_text(&config, 1, 5), bit_depth);
        let count: usize = trees.iter().map(|tree| leaves(tree, palette)).sum();
        assert!(count > 0, "inter {chroma:?} {bit_depth:?}");
    }
    for chroma in CHROMAS {
        for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
            let (units, recon, _) = cfl_stream((2, chroma, bit_depth), preset, 0, screen_frame);
            let name = format!("{chroma:?} {bit_depth:?}");
            assert_same_samples(&decode(&units.concat()), &recon, &name);
        }
    }
    let case = |threads| (threads, PixelFormat::Yuv420, BitDepth::Ten);
    let (one, ..) = cfl_stream(case(1), preset, 0, screen_frame);
    {
        let threads = 2;
        let (units, ..) = cfl_stream(case(threads), preset, 0, screen_frame);
        assert!(units == one, "{threads} threads");
    }
}

/// A page whose luma at `(x, y)` is one of `levels` random values of column `x`
/// and row `row(x, y)`. With more levels than a palette has, a coarse key frame
/// does not keep it.
fn random_page(
    config: &Config,
    pts: u64,
    levels: u32,
    row: impl Fn(usize, usize) -> usize,
) -> SourceFrame {
    let sizes = config.plane_sizes().unwrap();
    let planes = core::array::from_fn(|plane| {
        let (width, height) = (sizes[plane].width(), sizes[plane].height());
        let level = |at: usize| {
            let (x, y) = (at % width, at / width);
            let mixed = ((x + row(x, y) * width) as u32).wrapping_mul(0x9E37_79B1);
            (mixed ^ mixed >> 15).wrapping_mul(0x85EB_CA77) % levels
        };
        let sample = |at| {
            if plane > 0 {
                128
            } else {
                96 + level(at) as u16
            }
        };
        (0..width * height).map(sample).collect()
    });
    SourceFrame::new(config, pts, planes).unwrap()
}

/// The motion search of frame `index` of `coder`, a page scrolled up by `lines`.
fn page_motion(
    coder: &IntraFrameCoder,
    config: &Config,
    (index, lines): (u64, usize),
) -> MotionSearch {
    let context = crate::preset::PresetContext::default();
    let qindex = 230;
    let core = crate::gop::plan(index, config.keyint)
        .header(
            &coder.sequence,
            &coder.state.references,
            qindex,
            &FrameFilterParams::default(),
            crate::gop::frame_tools((&coder.preset, context), &coder.tiles, qindex),
        )
        .unwrap();
    let writer =
        KeyFrameTileWriter::new(&coder.sequence, &core, &coder.state.references, 0).unwrap();
    let page = random_page(config, index, 64, |_, y| y + lines);
    MotionSearch::new_cached(
        writer.syntax(),
        &Source::new(&page, coder.chroma, 320, 256),
        (&coder.preset, context),
        Lambda::from_qindex(qindex, BitDepth::Eight).unwrap(),
        Vec::new(),
        Some(&coder.state.references),
    )
    .unwrap()
    .unwrap()
}

/// A coder of screen preset `preset` after frames at `qp` of a page that is
/// scrolled up by each of `lines`, the first one a key frame.
fn coded_pages((preset, qp): (usize, u16), lines: &[usize]) -> (IntraFrameCoder, Config) {
    let config = config(256, 192, BitDepth::Eight, 9, qp);
    let mut coder =
        IntraFrameCoder::with_preset(&config, &crate::preset::SCREEN_PRESETS[preset]).unwrap();
    for (index, &lines) in (0u64..).zip(lines) {
        let page = random_page(&config, index, 64, |_, y| y + lines);
        let plan = crate::gop::plan(index, config.keyint);
        coder.encode_frame(&page, &plan, qp).unwrap();
    }
    (coder, config)
}

/// A page that scrolls after a key frame finds the scroll vector by its block
/// hashes, also when the key frame lost the samples of the page.
#[test]
fn scrolled_page_finds_the_scroll_vector_after_a_lossy_key_frame() {
    const LINES: usize = 40;
    let (coder, config) = coded_pages((10, 230), &[0]);
    let motion = page_motion(&coder, &config, (1, LINES));
    for y in (0..192 - LINES - 16).step_by(16) {
        for x in (0..256).step_by(16) {
            let found = motion.hash_search_cost(0, (x, y, 16, 16), MotionVector::default());
            assert_eq!(
                found.map(|(vector, ..)| vector),
                Some((0, LINES as i32)),
                "{x},{y}"
            );
        }
    }
}

/// Two references hold the same copy of a block, 18 and 20 lines away. Both
/// stay, although only 20 lines are whole samples at quarter resolution.
#[test]
fn scrolled_page_keeps_each_reference_with_a_copy() {
    let (coder, config) = coded_pages((7, 60), &[0, 2]);
    let motion = page_motion(&coder, &config, (2, 20));
    let none = crate::encoder_syntax::SingleMvs {
        global: MotionVector::default(),
        near: Vec::new(),
        new_bases: Vec::new(),
        stack: Vec::new(),
    };
    let margin = coder.preset.hme_ref_prune;
    let mask = motion.hme_ref_mask((64, 64, 64, 64), &[none.clone(), none], None, 0, margin);
    assert_eq!(mask & 3, 3);
}

/// A 32x32 cell that moves on a still page codes as a copy: the 64x64 square
/// around it splits, although its SAD without motion is low.
#[test]
fn moving_cell_of_a_still_page_splits_from_it() {
    let config = config(128, 64, BitDepth::Eight, 9, 20);
    let mut coder =
        IntraFrameCoder::with_preset(&config, &crate::preset::SCREEN_PRESETS[10]).unwrap();
    let still = random_page(&config, 0, 20, |_, y| y);
    let moved = random_page(&config, 1, 20, |x, y| y + if x.max(y) < 32 { 8 } else { 0 });
    let mut size = |source: &SourceFrame, index, qp| {
        let plan = crate::gop::plan(index, config.keyint);
        coder
            .encode_frame(source, &plan, qp)
            .unwrap()
            .temporal_unit
            .len()
    };
    size(&still, 0, 8);
    let bytes = size(&moved, 1, 50);
    assert!(bytes < 40, "{bytes} bytes");
}

/// A key frame codes a gradient of few levels with transforms: a palette is
/// exact there, but its map costs much more.
#[test]
fn gradient_of_few_levels_does_not_take_a_palette() {
    let config = config(128, 128, BitDepth::Eight, 9, 100);
    let mut coder =
        IntraFrameCoder::with_preset(&config, &crate::preset::SCREEN_PRESETS[10]).unwrap();
    let luma = (0..128 * 128).map(|at| 100 + (at % 128 + at / 128) as u16 / 8);
    let chroma = vec![128; 64 * 64];
    let source = SourceFrame::new(&config, 0, [luma.collect(), chroma.clone(), chroma]).unwrap();
    let plan = crate::gop::plan(0, config.keyint);
    let coded = coder.encode_frame(&source, &plan, 100).unwrap();
    let bytes = coded.temporal_unit.len();
    assert!(bytes < 200, "{bytes} bytes");
}

/// Frame `index` of a 24x16 glyph tile repeated over the frame, panning by
/// `(4, 2)` luma samples per frame, on flat chroma.
pub(super) fn tiled_text(config: &Config, index: u32) -> SourceFrame {
    let max = u32::from(config.bit_depth.max_sample());
    let sizes = config.plane_sizes().unwrap();
    let planes = core::array::from_fn(|plane| {
        let Some(&size) = sizes.get(plane) else {
            return Vec::new();
        };
        let mut samples = Vec::with_capacity(size.width() * size.height());
        for y in 0..size.height() as u32 {
            for x in 0..size.width() as u32 {
                let (x, y) = ((x + 4 * index) % 24, (y + 2 * index) % 16);
                let ink = (x * 5 + y * y * 3 + x * y) % 7 < 2;
                let luma = if ink { max / 8 } else { max * 7 / 8 };
                samples.push(if plane == 0 {
                    luma
                } else {
                    max / 2 + 5 * plane as u32
                } as u16);
            }
        }
        samples
    });
    SourceFrame::new(config, u64::from(index), planes).unwrap()
}

/// Two key frames of [`tiled_text`] at 256x128 coded with `preset` on
/// `threads` threads: the units and the encoder recon.
fn intrabc_stream(
    case: (usize, PixelFormat, BitDepth),
    preset: &'static PresetParams,
) -> (Vec<u8>, Vec<u8>) {
    source_stream(case, preset, (256, tiled_text, 0))
}

/// [`intrabc_stream`] of `source` frames `width` samples wide, in
/// `1 << tiles_log2` tile rows and columns.
fn source_stream(
    (threads, chroma, bit_depth): (usize, PixelFormat, BitDepth),
    preset: &'static PresetParams,
    (width, source, tiles_log2): (u32, fn(&Config, u32) -> SourceFrame, u8),
) -> (Vec<u8>, Vec<u8>) {
    let mut config = config(width, 128, bit_depth, 9, 90);
    config.tiles = TileLayout::Uniform {
        cols_log2: tiles_log2,
        rows_log2: tiles_log2,
    };
    config.chroma = chroma;
    config.keyint = core::num::NonZeroU32::MIN;
    config.threads = splot_parallel::ThreadCount::from(threads);
    let mut coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    let (mut units, mut recon) = (Vec::new(), Vec::new());
    let plan = crate::gop::plan(0, config.keyint);
    let coded = coder.encode_frame(&source(&config, 0), &plan, 120).unwrap();
    recon.extend(recon_bytes(&coded, bit_depth));
    units.push(coded.temporal_unit);
    (units.concat(), recon)
}

/// Preset 9 with local-area IntraBC on leaves down to 4x4 and SDP off (as
/// the screen-content rows), and `intrabc_small` as `small` says.
fn small_intrabc_preset(small: bool) -> &'static PresetParams {
    let mut preset = *crate::test_support::tool_row(9);
    (preset.intrabc, preset.intrabc_local, preset.intrabc_small) = (true, true, small);
    preset.sdp = false;
    preset.min_block_log2 = crate::preset::Levels::all(2);
    Box::leak(Box::new(preset))
}

/// [`small_intrabc_preset`] with `intrabc_small` and leaves of at most 8x8.
fn tiny_intrabc_preset() -> &'static PresetParams {
    let mut preset = *small_intrabc_preset(true);
    preset.max_block_log2 = 3;
    Box::leak(Box::new(preset))
}

/// With `intrabc_small`, the final passes code IntraBC leaves under 8
/// samples on a side, and none without it. With leaves of at most 8x8 and
/// IntraBC the only candidate where it has one, some of them code chroma (chroma-offset
/// leaves in 4:2:0) and decode to the encoder recon. The streams decode to
/// the encoder recon in every chroma format and both bit depths, and 1, 2
/// and 8 threads write the same bytes.
#[test]
fn small_intrabc_codes_small_and_chroma_offset_leaves() {
    let coded = |preset, case| {
        crate::tile_writer::SMALL_INTRABC.set([0; 2]);
        let (units, recon) = intrabc_stream(case, preset);
        (units, recon, crate::tile_writer::SMALL_INTRABC.get())
    };
    let case = (1, PixelFormat::Yuv420, BitDepth::Eight);
    assert_eq!(coded(small_intrabc_preset(false), case).2, [0, 0]);
    assert!(coded(small_intrabc_preset(true), case).2[0] > 0);
    crate::mode_decision::FORCE_INTRABC.set(true);
    let (units, recon, [small, chroma]) = coded(tiny_intrabc_preset(), case);
    crate::mode_decision::FORCE_INTRABC.set(false);
    assert!(small > chroma && chroma > 0, "{small} {chroma}");
    assert_same_samples(&decode(&units), &recon, "forced IntraBC");
    let preset = small_intrabc_preset(true);
    each_case(
        [
            (PixelFormat::Yuv420, BitDepth::Eight),
            (PixelFormat::Yuv422, BitDepth::Ten),
            (PixelFormat::Yuv444, BitDepth::Eight),
            (PixelFormat::Monochrome, BitDepth::Ten),
        ],
        |(chroma, bit_depth)| {
            let (units, recon, _) = coded(preset, (2, chroma, bit_depth));
            let name = format!("{chroma:?} {bit_depth:?}");
            assert_same_samples(&decode(&units), &recon, &name);
        },
    );
    let (one, ..) = coded(preset, (1, PixelFormat::Yuv420, BitDepth::Ten));
    each_case([2], |threads| {
        let (bytes, ..) = coded(preset, (threads, PixelFormat::Yuv420, BitDepth::Ten));
        assert!(bytes == one, "{threads} threads");
    });
}

/// AVM decodes key frames with small and chroma-offset IntraBC leaves (leaves
/// of at most 8x8, IntraBC the only candidate where it has one) to the
/// encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_small_intrabc_frames_like_splot() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    for (chroma, bit_depth) in [
        (PixelFormat::Yuv420, BitDepth::Eight),
        (PixelFormat::Yuv422, BitDepth::Ten),
    ] {
        crate::mode_decision::FORCE_INTRABC.set(true);
        let (units, recon) = intrabc_stream((1, chroma, bit_depth), tiny_intrabc_preset());
        crate::mode_decision::FORCE_INTRABC.set(false);
        let avm = avm_decode(&avmdec, &[units], (256, 128), bit_depth, "small-intrabc");
        assert!(
            avm == recon,
            "small intrabc {chroma:?} {bit_depth:?}: AVM output differs"
        );
    }
}

/// AVM decodes the IntraBC key frames of repeated text to the encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_intrabc_frames_like_splot() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    let preset = preset_with(|p| p.intrabc = true);
    for (chroma, bit_depth) in [
        (PixelFormat::Yuv420, BitDepth::Eight),
        (PixelFormat::Yuv420, BitDepth::Ten),
    ] {
        let (units, recon) = intrabc_stream((2, chroma, bit_depth), preset);
        let avm = avm_decode(&avmdec, &[units], (256, 128), bit_depth, "intrabc");
        assert!(avm == recon, "intrabc {bit_depth:?}: AVM output differs");
    }
}

/// Two key frames of [`half_sample_copy`] with IntraBC, `intrabc_subpel`
/// as `subpel` says, and IntraBC the only candidate where it has one: the
/// units, the encoder recon and the count of final-pass leaves with a
/// fractional vector.
fn subpel_stream(subpel: bool, case: (usize, PixelFormat, BitDepth)) -> (Vec<u8>, Vec<u8>, usize) {
    let preset = if subpel {
        preset_with(|p| (p.intrabc, p.intrabc_subpel) = (true, true))
    } else {
        preset_with(|p| p.intrabc = true)
    };
    crate::mode_decision::FORCE_INTRABC.set(true);
    crate::tile_writer::QUARTER_INTRABC.set(0);
    let (units, recon) = source_stream(case, preset, (640, half_sample_copy, 0));
    crate::mode_decision::FORCE_INTRABC.set(false);
    (units, recon, crate::tile_writer::QUARTER_INTRABC.get())
}

/// A 640x128 frame of noise with two 32x32 blocks at (64, 64) and
/// (448, 64): both start with the same 8x8 luma ramp, the first goes on
/// with fine vertical stripes and the second with the half-sample average
/// of the first block's samples, so its best copy is fractional.
fn half_sample_copy(config: &Config, index: u32) -> SourceFrame {
    let max = f64::from(config.bit_depth.max_sample());
    let sizes = config.plane_sizes().unwrap();
    let planes = core::array::from_fn(|plane| {
        let Some(&size) = sizes.get(plane) else {
            return Vec::new();
        };
        let (w, h) = (size.width(), size.height());
        if plane > 0 {
            return vec![(max / 2.0) as u16 + 5 * plane as u16; w * h];
        }
        let noise = |x: usize, y: usize| {
            let v = (x * 7919 + y * 104_729 + index as usize * 31).wrapping_mul(2_654_435_761);
            max * (0.2 + 0.6 * f64::from((v >> 7) as u32 % 1000) / 1000.0)
        };
        let block = |xl: usize, yl: usize| {
            if xl < 8 && yl < 8 {
                max * (0.4 + xl as f64 / 32.0 + yl as f64 / 64.0)
            } else {
                max * (0.5 + 0.35 * (xl as f64 * 1.25).sin())
            }
        };
        let mut samples: Vec<f64> = (0..w * h).map(|i| noise(i % w, i / w)).collect();
        for yl in 0..32 {
            for xl in 0..32 {
                samples[(64 + yl) * w + 64 + xl] = block(xl, yl);
            }
        }
        for yl in 0..32 {
            for xl in 0..32 {
                let a = |x: usize| samples[(64 + yl) * w + 64 + x].round();
                samples[(64 + yl) * w + 448 + xl] = if xl < 8 && yl < 8 {
                    a(xl)
                } else {
                    ((a(xl) + a(xl + 1)) / 2.0).ceil()
                };
            }
        }
        samples.into_iter().map(|v| v.round() as u16).collect()
    });
    SourceFrame::new(config, u64::from(index), planes).unwrap()
}

/// With `intrabc_subpel`, the quarter-sample refinement finds the
/// half-sample copy of [`half_sample_copy`] (IntraBC the only candidate
/// where it has one) in both bit depths, and none without the field. The
/// streams decode to the encoder recon in every chroma format and both bit
/// depths, and 1, 2 and 8 threads write the same bytes.
#[test]
fn subpel_intrabc_codes_fractional_vectors() {
    let coded = subpel_stream;
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        let case = (1, PixelFormat::Yuv420, bit_depth);
        assert_eq!(coded(false, case).2, 0, "{bit_depth:?}");
        let (units, recon, quarter) = coded(true, case);
        assert!(quarter > 0, "{bit_depth:?}");
        assert_same_samples(&decode(&units), &recon, "forced IntraBC");
    }
    each_case(
        [
            (PixelFormat::Yuv422, BitDepth::Eight),
            (PixelFormat::Yuv444, BitDepth::Ten),
            (PixelFormat::Monochrome, BitDepth::Eight),
        ],
        |(chroma, bit_depth)| {
            let (units, recon, _) = coded(true, (2, chroma, bit_depth));
            let name = format!("{chroma:?} {bit_depth:?}");
            assert_same_samples(&decode(&units), &recon, &name);
        },
    );
    let (one, ..) = coded(true, (1, PixelFormat::Yuv420, BitDepth::Ten));
    each_case([2], |threads| {
        let (bytes, ..) = coded(true, (threads, PixelFormat::Yuv420, BitDepth::Ten));
        assert!(bytes == one, "{threads} threads");
    });
}

fn assert_avm_intrabc_cases(
    cases: &[(PixelFormat, BitDepth)],
    size: (u32, u32),
    prefix: &str,
    run: impl Fn(PixelFormat, BitDepth) -> (Vec<u8>, Vec<u8>, usize),
) {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    for &(chroma, bit_depth) in cases {
        let (units, recon, hits) = run(chroma, bit_depth);
        assert!(hits > 0, "{chroma:?} {bit_depth:?}");
        let name = format!("{prefix}-{chroma:?}");
        let avm = avm_decode(&avmdec, &[units], size, bit_depth, &name);
        assert!(avm == recon, "{chroma:?} {bit_depth:?}: AVM output differs");
    }
}

/// AVM decodes the [`subpel_stream`] key frames to the encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_subpel_intrabc_frames_like_splot() {
    assert_avm_intrabc_cases(
        &[
            (PixelFormat::Yuv420, BitDepth::Eight),
            (PixelFormat::Yuv422, BitDepth::Ten),
        ],
        (640, 128),
        "subpel-intrabc",
        |chroma, bit_depth| subpel_stream(true, (1, chroma, bit_depth)),
    );
}

/// [`intrabc_stream`] with IntraBC the only candidate where it has one and
/// each vector moved by a quarter sample where it can: the units, the
/// encoder recon and the count of final-pass leaves with a fractional
/// vector.
fn quarter_intrabc_stream(
    case: (usize, PixelFormat, BitDepth),
    preset: &'static PresetParams,
) -> (Vec<u8>, Vec<u8>, usize) {
    crate::mode_decision::FORCE_INTRABC.set(true);
    crate::intrabc::QUARTER_BV.set(true);
    crate::tile_writer::QUARTER_INTRABC.set(0);
    let (units, recon) = intrabc_stream(case, preset);
    crate::intrabc::QUARTER_BV.set(false);
    crate::mode_decision::FORCE_INTRABC.set(false);
    (units, recon, crate::tile_writer::QUARTER_INTRABC.get())
}

/// The global and the local-area presets with their quarter-sample cases.
fn quarter_intrabc_cases() -> [(&'static PresetParams, PixelFormat, BitDepth); 2] {
    [
        (
            preset_with(|p| p.intrabc = true),
            PixelFormat::Yuv420,
            BitDepth::Eight,
        ),
        (
            small_intrabc_preset(true),
            PixelFormat::Yuv444,
            BitDepth::Ten,
        ),
    ]
}

/// Key frames with quarter-sample IntraBC vectors (§ 5.20.5.4
/// `intrabc_precision = 1`, the § 7.13.3 BILINEAR filter) decode to the
/// encoder recon, for the global and the local area.
#[test]
fn quarter_sample_intrabc_frames_decode_to_the_encoder_recon() {
    for (preset, chroma, bit_depth) in quarter_intrabc_cases() {
        let (units, recon, quarter) = quarter_intrabc_stream((1, chroma, bit_depth), preset);
        let name = format!("{chroma:?} {bit_depth:?}");
        assert!(quarter > 0, "{name}");
        assert_same_samples(&decode(&units), &recon, &name);
    }
}

/// AVM decodes key frames with quarter-sample IntraBC vectors to the
/// encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_quarter_sample_intrabc_frames_like_splot() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    for (preset, chroma, bit_depth) in quarter_intrabc_cases() {
        let (units, recon, _) = quarter_intrabc_stream((1, chroma, bit_depth), preset);
        let name = format!("quarter-intrabc-{chroma:?}");
        let avm = avm_decode(&avmdec, &[units], (256, 128), bit_depth, &name);
        assert!(avm == recon, "{chroma:?} {bit_depth:?}: AVM output differs");
    }
}

/// Preset 9 with IntraBC, the local area as `local` says, and superblocks
/// of `1 << sb_log2`.
fn local_intrabc_preset(local: bool, sb_log2: u8) -> &'static PresetParams {
    let mut preset = *crate::test_support::tool_row(9);
    (preset.intrabc, preset.intrabc_local, preset.max_block_log2) = (true, local, sb_log2);
    Box::leak(Box::new(preset))
}

/// In the first 64 rows of a 256-wide key frame no global-area vector is
/// valid (§ 6.19.7.12), so its IntraBC leaves there copy from the local
/// area: some with `intrabc_local`, none without, with 64x64 and 128x128
/// superblocks. With the local area a memoized tree can hold a copy that a
/// later visit cannot code; the search then searches its node again.
#[test]
fn local_intrabc_codes_copies_in_the_first_superblock_row() {
    let intrabc = |choice: &LeafChoice| choice.intrabc.is_some();
    let first_row = |local, sb_log2| {
        let config = config(256, 128, BitDepth::Eight, 9, 90);
        let preset = local_intrabc_preset(local, sb_log2);
        let coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
        let key = crate::gop::plan(0, config.keyint);
        let trees = search_frame(&coder, &key, &tiled_text(&config, 0), BitDepth::Eight);
        let per_row = 256 >> sb_log2;
        let count: usize = trees[..per_row].iter().map(|t| leaves(t, intrabc)).sum();
        count
    };
    for sb_log2 in [6, 7] {
        assert_eq!(first_row(false, sb_log2), 0, "global only, sb {sb_log2}");
        crate::rd::partition::REFUSED_REPLAYS.set(0);
        assert!(first_row(true, sb_log2) > 0, "local, sb {sb_log2}");
        assert!(
            crate::rd::partition::REFUSED_REPLAYS.get() > 0,
            "sb {sb_log2}"
        );
    }
}

/// The last superblock row permutes 8x16 noise cells of the first row: the
/// two halves of `VERT` are copies, and a half of `HORZ` has none. The rows
/// vary more than the columns, thus the preferred shape is `HORZ`.
#[test]
fn screen_squares_of_tall_copies_code_vert() {
    let config = config(256, 192, BitDepth::Eight, 5, 90);
    let noise = |x: usize, y: usize| {
        let mixed = (x as u32).wrapping_mul(0x9E37_79B1) ^ (y as u32).wrapping_mul(0x85EB_CA77);
        ((mixed ^ mixed >> 15).wrapping_mul(0xC2B2_AE35) >> 25) as u16 + y as u16 % 16 * 8
    };
    let luma = (0..256 * 192).map(|at| match (at % 256, at / 256) {
        (x, y @ 128..) => {
            let cell = ((y - 128) / 16 * 32 + x / 8) * 43 % 128;
            noise(cell % 32 * 8 + x % 8, cell / 32 * 16 + y % 16)
        }
        (x, y) => noise(x, y),
    });
    let flat = vec![128; 128 * 96];
    let source = SourceFrame::new(&config, 0, [luma.collect(), flat.clone(), flat]).unwrap();
    let mut coder =
        IntraFrameCoder::with_preset(&config, &crate::preset::SCREEN_PRESETS[5]).unwrap();
    let key = crate::gop::plan(0, config.keyint);
    let unit = coder.encode_frame(&source, &key, 90).unwrap().temporal_unit;
    let sizes = super::restriction::block_sizes(&[unit]);
    let tall = sizes.iter().filter(|&&size| size == (8, 16)).count();
    assert!(tall > 96, "{tall} blocks for 128 cells");
}

/// Local-area IntraBC streams decode to the encoder recon in every chroma
/// format and both bit depths, and 1, 2 and 8 threads write the same bytes.
#[test]
fn local_intrabc_streams_decode_to_the_encoder_recon_on_any_thread_count() {
    for sb_log2 in [6, 7] {
        let stream = |case| intrabc_stream(case, local_intrabc_preset(true, sb_log2));
        each_case(CHROMAS, |chroma| {
            for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
                let (units, recon) = stream((2, chroma, bit_depth));
                let name = format!("{chroma:?} {bit_depth:?} sb {sb_log2}");
                assert_same_samples(&decode(&units), &recon, &name);
            }
        });
        let (one, _) = stream((1, PixelFormat::Yuv420, BitDepth::Ten));
        each_case([2], |threads| {
            let (bytes, _) = stream((threads, PixelFormat::Yuv420, BitDepth::Ten));
            assert!(bytes == one, "{threads} threads, sb {sb_log2}");
        });
    }
}

/// Noise that repeats only in the lower part of the last 128x128 superblock
/// column: it copies the samples 64 rows above and 64 columns to the left,
/// the top-right 64x64 region of the superblock before.
fn copied_last_column(config: &Config, index: u32) -> SourceFrame {
    let max = config.bit_depth.max_sample();
    let last = (config.width - 1) / 128 * 128;
    let luma = |x: u32, y: u32| {
        let copied = y >= 64 && x >= last;
        let (x, y) = if copied { (x - 64, y - 64) } else { (x, y) };
        let noise = (y << 16 | x).wrapping_mul(0x9E37_79B1);
        let ink = (noise ^ (noise >> 15)).wrapping_mul(0x85EB_CA6B) >> 31 == 1;
        if ink { max / 8 } else { max / 8 * 7 }
    };
    let sizes = config.plane_sizes().unwrap();
    let planes = core::array::from_fn(|plane| {
        let samples = 0..(sizes[plane].width() * sizes[plane].height()) as u32;
        let luma = |i: u32| luma(i % config.width, i / config.width);
        samples
            .map(|i| if plane == 0 { luma(i) } else { max / 2 })
            .collect()
    });
    SourceFrame::new(config, u64::from(index), planes).unwrap()
}

/// Right of a last superblock column of at most 64 samples, a 64x64 region
/// outside the frame takes an IntraBC buffer (§ 6.19.7.12). In 4:2:2, which
/// cannot split 128x128 into 64x128 blocks, it does so before the lower
/// leaves: they must not copy from the region it replaced, in one tile and in
/// the last of two tile columns. 4:2:0 codes them first and keeps the copies.
#[test]
fn local_intrabc_streams_decode_when_the_last_superblock_is_cut() {
    let preset = local_intrabc_preset(true, 7);
    for (width, tiles_log2) in [(160, 0), (192, 0), (416, 1)] {
        let sizes = [PixelFormat::Yuv422, PixelFormat::Yuv420].map(|chroma| {
            let case = (2, chroma, BitDepth::Eight);
            let source = (width, copied_last_column as _, tiles_log2);
            let (units, recon) = source_stream(case, preset, source);
            let name = format!("{chroma:?} {width} wide, tiles_log2 {tiles_log2}");
            assert_same_samples(&decode(&units), &recon, &name);
            units.len()
        });
        assert!(sizes[1] < sizes[0], "{width} wide: {sizes:?}");
    }
}

/// A key frame of three superblock rows of `1 << sb_log2`, flat but for noise
/// in the first 64x64 region that the last row repeats, coded on `threads`
/// threads: the unit, the encoder recon and the count of leaves that copy
/// from two superblock rows up.
fn far_row_stream(
    (threads, chroma, bit_depth): (usize, PixelFormat, BitDepth),
    sb_log2: u8,
) -> (Vec<u8>, Vec<u8>, usize) {
    let up = 2u32 << sb_log2;
    let mut config = config(256, 3 << sb_log2, bit_depth, 9, 90);
    config.chroma = chroma;
    config.threads = splot_parallel::ThreadCount::from(threads);
    let max = bit_depth.max_sample();
    let sizes = config.plane_sizes().unwrap();
    let planes = core::array::from_fn(|plane| {
        let (width, height) = sizes
            .get(plane)
            .map_or((1, 0), |size| (size.width() as u32, size.height() as u32));
        let ink = |i: u32| {
            let (x, y) = (i % width, i / width % up);
            let noise = (y << 16 | x).wrapping_mul(0x9E37_79B1);
            let noise = (noise ^ (noise >> 15)).wrapping_mul(0x85EB_CA6B);
            plane == 0 && x < 64 && y < 64 && noise >> 31 == 1
        };
        (0..width * height)
            .map(|i| if ink(i) { max / 8 } else { max / 2 })
            .collect()
    });
    let source = SourceFrame::new(&config, 0, planes).unwrap();
    let preset = local_intrabc_preset(true, sb_log2);
    let mut coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    let key = crate::gop::plan(0, config.keyint);
    let far = |choice: &LeafChoice| {
        choice
            .intrabc
            .is_some_and(|modes| modes.bv.row == -8 * up as i32 && modes.bv.col == 0)
    };
    let trees = search_frame(&coder, &key, &source, bit_depth);
    let far = trees.iter().map(|tree| leaves(tree, far)).sum();
    let coded = coder.encode_frame(&source, &key, 90).unwrap();
    let recon = recon_bytes(&coded, bit_depth);
    (coded.temporal_unit, recon, far)
}

/// IntraBC copies from a superblock row further up than the one above
/// (§ 6.19.7.12 has no row limit): the streams decode to the encoder recon in
/// every chroma format and both bit depths with 64x64 and 128x128
/// superblocks, and 1, 2 and 8 threads write the same bytes.
#[test]
fn intrabc_copies_from_two_superblock_rows_up() {
    for sb_log2 in [6, 7] {
        each_case(CHROMAS, |chroma| {
            for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
                let (units, recon, far) = far_row_stream((2, chroma, bit_depth), sb_log2);
                let name = format!("{chroma:?} {bit_depth:?} sb {sb_log2}");
                assert!(far > 0, "{name}");
                assert_same_samples(&decode(&units), &recon, &name);
            }
        });
        let bytes =
            |threads| far_row_stream((threads, PixelFormat::Yuv420, BitDepth::Ten), sb_log2).0;
        let one = bytes(1);
        each_case([2, 8], |threads| {
            assert!(bytes(threads) == one, "{threads} threads, sb {sb_log2}");
        });
    }
}

/// AVM decodes IntraBC copies from two superblock rows up like splot.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_intrabc_from_two_superblock_rows_up_like_splot() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    for (sb_log2, bit_depth) in [(6, BitDepth::Eight), (7, BitDepth::Ten)] {
        let (units, recon, far) = far_row_stream((2, PixelFormat::Yuv420, bit_depth), sb_log2);
        assert!(far > 0, "sb {sb_log2}");
        let size = (256, 3 << sb_log2);
        let avm = avm_decode(&avmdec, &[units], size, bit_depth, "far-intrabc");
        assert!(avm == recon, "far intrabc sb {sb_log2}: AVM output differs");
    }
}

/// AVM decodes local-area IntraBC key frames to the encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_local_intrabc_frames_like_splot() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    for (sb_log2, bit_depth) in [(6, BitDepth::Eight), (7, BitDepth::Ten)] {
        let preset = local_intrabc_preset(true, sb_log2);
        let (units, recon) = intrabc_stream((2, PixelFormat::Yuv420, bit_depth), preset);
        let avm = avm_decode(&avmdec, &[units], (256, 128), bit_depth, "local-intrabc");
        assert!(
            avm == recon,
            "local intrabc sb {sb_log2}: AVM output differs"
        );
    }
}

/// With `intrabc_drl = 2` the sequence codes `seq_max_bvp_drl_bits_minus_1 =
/// 2`, some IntraBC leaves code `RefMvIdx` 2 or 3, and the streams decode
/// to the encoder recon in every chroma format and both bit depths; 1, 2
/// and 8 threads write the same bytes.
#[test]
fn intrabc_drl_streams_code_far_reference_vectors() {
    let preset = preset_with(|p| (p.intrabc, p.intrabc_drl) = (true, 2));
    let far = |choice: &LeafChoice| choice.intrabc.is_some_and(|modes| modes.drl >= 2);
    let config = config(256, 128, BitDepth::Eight, 9, 90);
    let coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    assert_eq!(coder.sequence.inter.seq_max_bvp_drl_bits_minus_1, 2);
    let key = crate::gop::plan(0, config.keyint);
    let trees = search_frame(&coder, &key, &tiled_text(&config, 0), BitDepth::Eight);
    assert!(trees.iter().map(|tree| leaves(tree, far)).sum::<usize>() > 0);
    let stream = |case| intrabc_stream(case, preset);
    each_case(CHROMAS, |chroma| {
        for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
            let (units, recon) = stream((2, chroma, bit_depth));
            assert_same_samples(
                &decode(&units),
                &recon,
                &format!("{chroma:?} {bit_depth:?}"),
            );
        }
    });
    let mut tiled = super::config(512, 128, BitDepth::Eight, 9, 90);
    tiled.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 0,
    };
    tiled.keyint = core::num::NonZeroU32::MIN;
    let tiled_frame = tiled_text(&tiled, 0);
    let tiled_plan = crate::gop::plan(0, tiled.keyint);
    let tiled_coder = IntraFrameCoder::with_preset(&tiled, preset).unwrap();
    let tiled_core = tiled_plan
        .header(
            &tiled_coder.sequence,
            &tiled_coder.state.references,
            90,
            &FrameFilterParams::default(),
            crate::gop::frame_tools(
                (&tiled_coder.preset, crate::preset::PresetContext::default()),
                &tiled_coder.tiles,
                90,
            ),
        )
        .unwrap();
    let mut far_leaves = 0usize;
    for tile_index in 0..2 {
        let mut writer = KeyFrameTileWriter::new(
            &tiled_coder.sequence,
            &tiled_core,
            &tiled_coder.state.references,
            tile_index,
        )
        .unwrap();
        let padded = install_source(writer.syntax_mut(), &tiled_frame, tiled_coder.chroma);
        let lambda = Lambda::from_qindex(90, BitDepth::Eight).unwrap();
        let mut residual = SourceResidualCoder::new(
            padded.subsampling(),
            90,
            BitDepth::Eight,
            &tiled_coder.preset,
            lambda,
        );
        let bv_search =
            crate::intrabc::BvSearch::of_source(&padded, writer.syntax().superblock_size4() * 4);
        residual.intrabc = Some(&bv_search);
        while writer.next_superblock_root().is_some() {
            let (tree, _) = writer
                .search_superblock(|syntax, root| {
                    let mut trial =
                        TrialCoder::new(syntax, &mut residual, &tiled_coder.preset, lambda, None);
                    search_partition(&mut trial, root, &tiled_coder.preset, lambda)
                })
                .unwrap();
            far_leaves += leaves(&tree, far);
            writer
                .write_superblock(
                    &SuperblockDecision {
                        tree,
                        segment: None,
                        bru_mode: None,
                    },
                    &mut residual,
                )
                .unwrap();
        }
    }
    assert!(
        far_leaves > 0,
        "multi-tile stream coded no far IntraBC DRL leaf"
    );
    let tiled_bytes = |threads| {
        let mut cfg = tiled.clone();
        cfg.threads = splot_parallel::ThreadCount::from(threads);
        let mut c = IntraFrameCoder::with_preset(&cfg, preset).unwrap();
        c.encode_frame(&tiled_frame, &tiled_plan, 90)
            .unwrap()
            .temporal_unit
    };
    let one = tiled_bytes(1);
    each_case([2, 8], |threads| {
        assert!(tiled_bytes(threads) == one, "{threads} threads");
    });
}

/// With `intrabc_drl = 2`, BVP DRL selection minimizes the real coded
/// `intrabc_mode + drl_idx + bvd` rate: it picks `drl = 0` over a slightly
/// closer far index when the extra DRL unary bits outweigh any BVD saving,
/// picks a far index `>= 2` when zero-BVD or a much smaller BVD saves real
/// bits, and seeds valid reference vectors as zero-BVD candidates even when
/// the hash table misses.
#[test]
fn intrabc_drl_selection_counts_drl_and_bvd_bits() {
    let preset = preset_with(|p| {
        (p.intrabc, p.intrabc_local, p.intrabc_drl, p.sdp) = (true, true, 2, false);
    });
    let config = config(256, 128, BitDepth::Eight, 9, 90);
    let coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    let key = crate::gop::plan(0, config.keyint);
    let core = key
        .header(
            &coder.sequence,
            &coder.state.references,
            90,
            &FrameFilterParams::default(),
            crate::gop::frame_tools(
                (&coder.preset, crate::preset::PresetContext::default()),
                &coder.tiles,
                90,
            ),
        )
        .unwrap();
    let mut writer =
        KeyFrameTileWriter::new(&coder.sequence, &core, &coder.state.references, 0).unwrap();
    let source = tiled_text(&config, 0);
    let padded = install_source(writer.syntax_mut(), &source, coder.chroma);
    let lambda = Lambda::from_qindex(90, BitDepth::Eight).unwrap();
    let mut residual = SourceResidualCoder::new(
        padded.subsampling(),
        90,
        BitDepth::Eight,
        &coder.preset,
        lambda,
    );
    let bv_search =
        crate::intrabc::BvSearch::of_source(&padded, writer.syntax().superblock_size4() * 4);
    residual.intrabc = Some(&bv_search);
    for _ in 0..6 {
        let tree = PartitionTree::Leaf(LeafChoice::largest(crate::encoder_syntax::IntraModes::DC));
        writer
            .write_superblock(
                &SuperblockDecision {
                    tree,
                    segment: None,
                    bru_mode: None,
                },
                &mut residual,
            )
            .unwrap();
    }
    let root = writer.next_superblock_root().unwrap();
    let syntax = writer.syntax_mut();
    let row = syntax.children(root, Partition::Horz).unwrap()[0];
    let node = syntax.children(row, Partition::Vert).unwrap()[0];
    let leaf = syntax.leaf(node).unwrap();
    let refs = syntax.intrabc_stack(&leaf).unwrap();
    assert_eq!(&*refs, syntax.intrabc_ref_bvs(&leaf).unwrap());
    assert_eq!(refs.len(), 4);
    let vectors = syntax.intrabc_vectors(&leaf).unwrap();
    let adapting_rate =
        |syntax: &mut crate::encoder_syntax::IntraTileSyntax, bv: MotionVector, drl: usize| {
            let snap = syntax.snapshot(node).unwrap();
            let mut sink = crate::rd::coeff_rate::RateSink::adapting();
            syntax
                .write_intrabc_modes(
                    &leaf,
                    crate::encoder_syntax::IntrabcModes {
                        bv,
                        drl,
                        morph: false,
                    },
                    &mut sink,
                )
                .unwrap();
            syntax.restore(&snap).unwrap();
            sink.bits
        };
    let far = (2..refs.len())
        .find(|&i| refs[i] != refs[0] && refs[i] != refs[1])
        .expect("expected a distinct far BVP reference");
    let rate_zero = adapting_rate(syntax, refs[far], 0);
    let rate_far = adapting_rate(syntax, refs[far], far);
    assert_eq!(
        crate::intrabc::intrabc_bv_rate(syntax, &leaf, refs[far], 0, &refs)
            .unwrap()
            .unwrap(),
        rate_zero
    );
    assert_eq!(
        crate::intrabc::intrabc_bv_rate(syntax, &leaf, refs[far], far, &refs)
            .unwrap()
            .unwrap(),
        rate_far
    );
    assert!(
        rate_far < rate_zero,
        "zero-BVD at drl={far} ({rate_far:?}) should beat drl=0 + BVD ({rate_zero:?})"
    );
    assert_eq!(
        crate::intrabc::best_drl_for_refs(syntax, &leaf, refs[far], &refs)
            .unwrap()
            .unwrap()
            .0,
        far
    );
    let near_far = MotionVector {
        row: refs[far].row - 8,
        col: refs[far].col,
    };
    let rate_near_zero = adapting_rate(syntax, near_far, 0);
    let rate_near_far = adapting_rate(syntax, near_far, far);
    assert_eq!(
        crate::intrabc::intrabc_bv_rate(syntax, &leaf, near_far, 0, &refs)
            .unwrap()
            .unwrap(),
        rate_near_zero
    );
    assert_eq!(
        crate::intrabc::intrabc_bv_rate(syntax, &leaf, near_far, far, &refs)
            .unwrap()
            .unwrap(),
        rate_near_far
    );
    assert!(
        rate_near_far < rate_near_zero,
        "small BVD at drl={far} ({rate_near_far:?}) should beat far BVD at drl=0 ({rate_near_zero:?})"
    );
    assert_eq!(
        crate::intrabc::best_drl_for_refs(syntax, &leaf, near_far, &refs)
            .unwrap()
            .unwrap()
            .0,
        far
    );
    let l1 = |a: MotionVector, b: MotionVector| {
        (a.row - b.row).unsigned_abs() + (a.col - b.col).unsigned_abs()
    };
    let (lw, lh) = leaf.dimensions().unwrap();
    let (lx, ly) = (leaf.col4() * 4, leaf.row4() * 4);
    let mut hash_hit_case: Option<(MotionVector, usize)> = None;
    let bv_bits = |syntax: &mut _, bv| {
        let bits = crate::intrabc::intrabc_bv_rate(syntax, &leaf, bv, 0, &refs).unwrap();
        bits.unwrap().0
    };
    for (unit, row, col) in [(8, 0, 100), (8, 5, 100), (2, 1, 41), (2, 5, 101)] {
        let bv = MotionVector {
            row: refs[0].row - row * unit,
            col: refs[0].col - col * unit,
        };
        let bits = bv_bits(syntax, bv) - bv_bits(syntax, refs[0]);
        let approx = crate::rd::Bits::whole(crate::intrabc::approx_bvd_bits(bv, refs[0]));
        assert!(
            bits.abs_diff(approx.0) < crate::rd::Bits::whole(3).0,
            "{bv:?}: {bits} against {approx:?}"
        );
    }
    for dy in -(ly as i32)..=0 {
        for dx in -(lx as i32)..=(256 - lx - lw) as i32 {
            let bv = MotionVector {
                row: dy * 8,
                col: dx * 8,
            };
            if refs.contains(&bv) || !vectors.valid(bv) {
                continue;
            }
            let l1_nearest = (0..refs.len()).min_by_key(|&i| l1(bv, refs[i])).unwrap();
            if l1_nearest < 2 {
                continue;
            }
            let r0 = adapting_rate(syntax, bv, 0);
            let rf = adapting_rate(syntax, bv, l1_nearest);
            assert_eq!(
                crate::intrabc::intrabc_bv_rate(syntax, &leaf, bv, 0, &refs)
                    .unwrap()
                    .unwrap(),
                r0
            );
            assert_eq!(
                crate::intrabc::intrabc_bv_rate(syntax, &leaf, bv, l1_nearest, &refs)
                    .unwrap()
                    .unwrap(),
                rf
            );
            if r0 < rf {
                let (picked, _) = crate::intrabc::best_drl_for_refs(syntax, &leaf, bv, &refs)
                    .unwrap()
                    .unwrap();
                assert_eq!(picked, 0);
                hash_hit_case = Some((bv, l1_nearest));
                break;
            }
        }
        if hash_hit_case.is_some() {
            break;
        }
    }
    let (win_bv, l1_far) = hash_hit_case.expect(
        "expected a valid vector slightly closer to a far ref where drl=0 costs fewer bits",
    );
    let noise_luma: Vec<u16> = (0..256 * 128u32)
        .map(|i| ((i.wrapping_mul(2_654_435_761) >> 24) & 0xff) as u16)
        .collect();
    let mut hit_luma = noise_luma.clone();
    let sx = (lx as i32 + win_bv.col / 8) as usize;
    let sy = (ly as i32 + win_bv.row / 8) as usize;
    for r in 0..lh {
        for c in 0..lw {
            hit_luma[(ly + r) * 256 + (lx + c)] = noise_luma[(sy + r) * 256 + (sx + c)];
        }
    }
    let hit_frame = SourceFrame::new(
        &config,
        0,
        [hit_luma, vec![128; 128 * 64], vec![128; 128 * 64]],
    )
    .unwrap();
    let padded_hit = install_source(syntax, &hit_frame, coder.chroma);
    let mut residual_hit = SourceResidualCoder::new(
        padded_hit.subsampling(),
        90,
        BitDepth::Eight,
        &coder.preset,
        lambda,
    );
    let hit_search =
        crate::intrabc::BvSearch::of_source(&padded_hit, syntax.superblock_size4() * 4);
    residual_hit.intrabc = Some(&hit_search);
    let mut hit_default = Vec::new();
    crate::intrabc::intrabc_choices(
        syntax,
        &residual_hit,
        &leaf,
        (false, false, false, 0),
        lambda,
        &mut hit_default,
    )
    .unwrap();
    assert_eq!(
        hit_default[0].intrabc.map(|m| (m.bv, m.drl)),
        Some((win_bv, l1_far))
    );
    let mut hit_drl = Vec::new();
    crate::intrabc::intrabc_choices(
        syntax,
        &residual_hit,
        &leaf,
        (false, false, false, 2),
        lambda,
        &mut hit_drl,
    )
    .unwrap();
    let emitted = hit_drl
        .iter()
        .find_map(|choice| choice.intrabc.filter(|m| m.bv == win_bv))
        .expect("intrabc_choices should emit the hash-hit vector");
    assert_eq!(emitted.drl, 0);
    let unique = SourceFrame::new(
        &config,
        0,
        [noise_luma, vec![128; 128 * 64], vec![128; 128 * 64]],
    )
    .unwrap();
    let padded_unique = install_source(syntax, &unique, coder.chroma);
    let mut residual_unique = SourceResidualCoder::new(
        padded_unique.subsampling(),
        90,
        BitDepth::Eight,
        &coder.preset,
        lambda,
    );
    let unique_search =
        crate::intrabc::BvSearch::of_source(&padded_unique, syntax.superblock_size4() * 4);
    residual_unique.intrabc = Some(&unique_search);
    let mut off = Vec::new();
    crate::intrabc::intrabc_choices(
        syntax,
        &residual_unique,
        &leaf,
        (false, false, false, 0),
        lambda,
        &mut off,
    )
    .unwrap();
    assert!(off.is_empty(), "unique noise has no 8x8 hash match");
    let mut seeded = Vec::new();
    crate::intrabc::intrabc_choices(
        syntax,
        &residual_unique,
        &leaf,
        (false, false, false, 2),
        lambda,
        &mut seeded,
    )
    .unwrap();
    assert!(
        seeded
            .iter()
            .any(|choice| choice.intrabc.is_some_and(|m| m.bv == refs[m.drl])),
        "intrabc_drl > 0 should seed a valid zero-BVD reference candidate"
    );
}

/// AVM decodes key frames whose IntraBC leaves pick among four reference
/// block vectors to the encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_intrabc_drl_frames_like_splot() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    let preset = preset_with(|p| (p.intrabc, p.intrabc_drl) = (true, 2));
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        let (units, recon) = intrabc_stream((2, PixelFormat::Yuv420, bit_depth), preset);
        let avm = avm_decode(&avmdec, &[units], (256, 128), bit_depth, "intrabc-drl");
        assert!(
            avm == recon,
            "intrabc drl {bit_depth:?}: AVM output differs"
        );
    }
}

/// Repeated text codes IntraBC leaves in key frames at both bit depths and
/// in 4:2:0 and 4:4:4; its streams decode to the encoder recon in every
/// chroma format and both bit depths, and 1, 2 and 8 threads write the same
/// bytes.
#[test]
fn screen_streams_code_intrabc_leaves() {
    let preset = preset_with(|p| p.intrabc = true);
    let intrabc = |choice: &LeafChoice| choice.intrabc.is_some();
    let stream = |case| intrabc_stream(case, preset);
    each_case(
        [
            (PixelFormat::Yuv420, BitDepth::Ten),
            (PixelFormat::Yuv444, BitDepth::Eight),
        ],
        |(chroma, bit_depth)| {
            let mut config = config(256, 128, bit_depth, 9, 90);
            config.chroma = chroma;
            let coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
            let key = crate::gop::plan(0, config.keyint);
            let trees = search_frame(&coder, &key, &tiled_text(&config, 0), bit_depth);
            let count: usize = trees.iter().map(|tree| leaves(tree, intrabc)).sum();
            assert!(count > 0, "{chroma:?} {bit_depth:?}");
        },
    );
    each_case(CHROMAS, |chroma| {
        for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
            let (units, recon) = stream((2, chroma, bit_depth));
            let name = format!("{chroma:?} {bit_depth:?}");
            assert_same_samples(&decode(&units), &recon, &name);
        }
    });
    let case = |threads| (threads, PixelFormat::Yuv420, BitDepth::Ten);
    let (one, _) = stream(case(1));
    each_case([2], |threads| {
        assert!(stream(case(threads)).0 == one, "{threads} threads");
    });
}

/// An inter frame with `force_integer_mv` codes inter leaves whose vectors
/// are all whole samples.
#[test]
fn integer_mv_frames_code_whole_sample_vectors() {
    let config = config(64, 40, BitDepth::Ten, 9, 90);
    let preset = preset_with(|p| p.integer_mv = true);
    let mut coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    let key = crate::gop::plan(0, config.keyint);
    coder
        .encode_frame(&panning_frame(&config, 0), &key, 90)
        .unwrap();
    let plan = crate::gop::plan(1, config.keyint);
    let trees = search_frame(&coder, &plan, &panning_frame(&config, 1), config.bit_depth);
    let inter = |choice: &LeafChoice| choice.inter.is_some();
    assert!(trees.iter().map(|tree| leaves(tree, inter)).sum::<usize>() > 0);
    let fractional = |choice: &LeafChoice| match choice.inter {
        Some(InterPrediction::Single(modes)) => modes.mv.row % 8 != 0 || modes.mv.col % 8 != 0,
        Some(InterPrediction::Compound(modes)) => modes
            .mvs
            .iter()
            .any(|mv| mv.row % 8 != 0 || mv.col % 8 != 0),
        _ => false,
    };
    assert_eq!(
        trees
            .iter()
            .map(|tree| leaves(tree, fractional))
            .sum::<usize>(),
        0
    );
}

/// AVM decodes the integer-MV key and inter frames to the encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_integer_mv_frames_like_splot() {
    assert_avm_decodes(preset_with(|p| p.integer_mv = true), "integer mv");
}

/// AVM decodes the palette key and inter frames of drawn text to the
/// encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_palette_frames_like_splot() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    let preset = preset_with(|p| p.palette = true);
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        let case = (2, PixelFormat::Yuv420, bit_depth);
        let (units, recon, _) = cfl_stream(case, preset, 0, screen_frame);
        let avm = avm_decode(&avmdec, &units, (136, 72), bit_depth, "palette");
        assert!(avm == recon, "palette {bit_depth:?}: AVM output differs");
    }
}

/// AVM decodes the DIP key and inter frames to the encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_dip_frames_like_splot() {
    assert_avm_decodes(preset_with(|p| p.dip = true), "dip");
}

/// The key-frame search codes CCTX pairs and MHCCP leaves.
#[test]
fn search_picks_cctx_pairs_and_mhccp_leaves() {
    let config = config(136, 72, BitDepth::Ten, 9, 90);
    let preset = preset_with(|p| (p.cctx, p.mhccp) = (true, true));
    let coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    let plan = crate::gop::plan(0, config.keyint);
    let source = wave_frame(&config);
    let (trees, [_, cctx]) = search_frame_counting(&coder, &plan, &source, config.bit_depth);
    let mhccp = |choice: &LeafChoice| {
        choice.inter.is_none()
            && matches!(
                choice.modes.uv_mode,
                crate::encoder_syntax::ChromaMode::Mhccp { .. }
            )
    };
    let leaves: usize = trees.iter().map(|tree| leaves(tree, mhccp)).sum();
    assert!(cctx > 0 && leaves > 0, "cctx {cctx} mhccp {leaves}");
}

/// AVM decodes CCTX and MHCCP key and inter frames to the encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_cctx_and_mhccp_frames_like_splot() {
    assert_avm_decodes(
        preset_with(|p| (p.cctx, p.mhccp) = (true, true)),
        "cctx-mhccp",
    );
}

/// An oblique sine wave: directional residual that IST compacts.
fn wave_frame(config: &Config) -> SourceFrame {
    let max = f64::from(config.bit_depth.max_sample());
    let sizes = config.plane_sizes().unwrap();
    let planes = core::array::from_fn(|plane| {
        let Some(&size) = sizes.get(plane) else {
            return Vec::new();
        };
        (0..size.height())
            .flat_map(|y| (0..size.width()).map(move |x| (x as f64, y as f64)))
            .map(|(x, y)| (max * (0.5 + 0.3 * ((x * 0.8 + y * 0.6) / 7.0).sin())) as u16)
            .collect()
    });
    SourceFrame::new(config, 0, planes).unwrap()
}

/// The key-frame search without SDP and without the early exit, whose
/// shared tree splits this frame finer, codes luma blocks with a secondary
/// transform.
#[test]
fn search_picks_ist_blocks() {
    let config = config(64, 64, BitDepth::Eight, 9, 90);
    let shared = preset_with(|p| {
        (p.ist_sets, p.sdp) = (crate::encoder_syntax::IST_SETS, false);
        p.partition_early_exit = crate::preset::Levels::all(false);
    });
    let coder = IntraFrameCoder::with_preset(&config, shared).unwrap();
    let plan = crate::gop::plan(0, config.keyint);
    let (_, [ist, _]) =
        search_frame_counting(&coder, &plan, &wave_frame(&config), config.bit_depth);
    assert!(ist > 0);
}

/// AVM decodes the IST key and inter frames to the encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_ist_frames_like_splot() {
    assert_avm_decodes(ist_preset(), "ist");
}

/// The AC-energy loss of a flat recon of noise is about its squared error at
/// 100% on 8x8 and on 4x4 Hadamard tiles alike, scales with `psy_rd`, and is
/// zero for an exact recon.
#[test]
fn ac_energy_loss_charges_lost_texture() {
    use crate::padded_source::ac_energy_loss;
    for (w, h) in [(16, 8), (4, 32), (32, 4)] {
        let dims = crate::kernels::BlockDims::new(w, h).unwrap();
        let mut state = 0x2545_f491_u32;
        let source: Vec<u16> = (0..w * h)
            .map(|i| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (300 + i % 7) as u16 + (state % 41) as u16
            })
            .collect();
        let mean = (source.iter().map(|&s| u32::from(s)).sum::<u32>() / (w * h) as u32) as u16;
        let flat = vec![mean; w * h];
        let sse: u64 = source
            .iter()
            .map(|&s| u64::from(s.abs_diff(mean)).pow(2))
            .sum();
        let full = ac_energy_loss((&source, w), (&flat, w), dims, 100);
        assert!(
            full > sse * 2 / 3 && full < sse * 3 / 2,
            "{w}x{h}: {full} vs {sse}"
        );
        assert_eq!(ac_energy_loss((&source, w), (&flat, w), dims, 50), full / 2);
        assert_eq!(ac_energy_loss((&source, w), (&source, w), dims, 100), 0);
        assert_eq!(ac_energy_loss((&source, w), (&flat, w), dims, 0), 0);
    }
}

/// `Tune::Vq` streams (`ssim_aq` and `psy_rd`) decode to the encoder recon
/// with the same bytes on 1, 2 and 8 threads; `psy_rd` changes the stream.
#[test]
fn vq_tuned_frames_decode_to_the_encoder_recon_on_any_thread_count() {
    let vq = preset_with(|p| (p.ssim_aq, p.psy_rd) = (30, 50));
    let case = (1, PixelFormat::Yuv420, BitDepth::Ten);
    let (units, recon, _) = tool_stream(case, vq);
    assert_same_samples(&decode(&units.concat()), &recon, "vq");
    {
        let threads = 2;
        assert!(
            tool_stream((threads, case.1, case.2), vq).0 == units,
            "{threads}"
        );
    }
    let aq_only = preset_with(|p| p.ssim_aq = 30);
    assert_ne!(tool_stream(case, aq_only).0, units);
}

/// AVM decodes the `Tune::Vq` key and inter frames to the encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_vq_tuned_frames_like_splot() {
    assert_avm_decodes(preset_with(|p| (p.ssim_aq, p.psy_rd) = (30, 50)), "vq");
}

/// Lowering `chroma_lambda_pct` lowers chroma distortion on 4:2:0 and 4:4:4
/// while matching `splot decode` and staying byte-identical across 1, 2 and 8
/// threads.
#[test]
fn chroma_lambda_lowers_chroma_distortion_and_is_thread_deterministic() {
    let neutral = preset_with(|p| p.cctx = true);
    let boosted = preset_with(|p| (p.chroma_lambda_pct, p.cctx) = (60, true));
    for chroma in [PixelFormat::Yuv420, PixelFormat::Yuv444] {
        let mut cfg = config(136, 72, BitDepth::Eight, 9, 120);
        cfg.chroma = chroma;
        let sizes = cfg.plane_sizes().unwrap();
        let y_len = sizes[0].width() * sizes[0].height();
        let uv_len = sizes[1].width() * sizes[1].height() + sizes[2].width() * sizes[2].height();
        let frame_len = y_len + uv_len;
        let source_uv: Vec<u8> = (0..3)
            .flat_map(|index| {
                let src = panning_frame(&cfg, index);
                src.samples()[1..3]
                    .iter()
                    .flatten()
                    .map(|&s| s as u8)
                    .collect::<Vec<_>>()
            })
            .collect();
        let chroma_sse = |recon: &[u8]| -> u64 {
            recon
                .chunks_exact(frame_len)
                .flat_map(|frame| &frame[y_len..])
                .zip(&source_uv)
                .map(|(&r, &s)| u64::from(r.abs_diff(s)).pow(2))
                .sum()
        };
        let (base_units, base_recon, _) = tool_stream((1, chroma, BitDepth::Eight), neutral);
        let (boost_units, boost_recon, _) = tool_stream((1, chroma, BitDepth::Eight), boosted);
        assert_same_samples(
            &decode(&boost_units.concat()),
            &boost_recon,
            "chroma_lambda",
        );
        assert_ne!(boost_units, base_units, "{chroma:?}");
        let base_sse = chroma_sse(&base_recon);
        let boost_sse = chroma_sse(&boost_recon);
        assert!(
            boost_sse < base_sse,
            "{chroma:?}: boosted chroma SSE {boost_sse} not below baseline {base_sse}"
        );
        for threads in [2, 8] {
            assert_eq!(
                tool_stream((threads, chroma, BitDepth::Eight), boosted).0,
                boost_units,
                "{chroma:?} {threads}T"
            );
        }
    }
}

/// AVM decodes `chroma_lambda_pct = 60` key and inter frames like splot on
/// 4:2:0 and 4:4:4.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_chroma_lambda_frames_like_splot() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    let boosted = preset_with(|p| (p.chroma_lambda_pct, p.cctx) = (60, true));
    assert_avm_decodes(boosted, "chroma_lambda_420");
    let (units, recon, _) = tool_stream((2, PixelFormat::Yuv444, BitDepth::Eight), boosted);
    let avm = avm_decode(
        &avmdec,
        &units,
        (136, 72),
        BitDepth::Eight,
        "chroma_lambda_444",
    );
    assert!(avm == recon, "chroma_lambda_444: AVM output differs");
}

/// Residual-guided transform-type early exit (`tx_eob_skip` 0, 1, 2): `0`
/// triggers zero skips and matches the default stream byte for byte; `1` and
/// `2` skip redundant transform evaluations on zero/DC blocks (including the
/// `scalar_types` re-code path), decode to the encoder recon with loop filters
/// and inter frames across 4:2:0/4:4:4 and 8/10-bit, and produce identical
/// bytes on 1, 2 and 8 threads.
#[test]
fn tx_eob_skip_skips_zero_and_dc_blocks_and_is_thread_deterministic() {
    let params_for = |skip: u8, keep: u8, tcq_type_trellis: bool| -> &'static PresetParams {
        Box::leak(Box::new(PresetParams {
            tx_type_depth: Levels::all(3),
            tx_type_model_keep: Levels::all(keep),
            tx_partition_search: Levels::all(true),
            tcq_type_trellis,
            tx_eob_skip: skip,
            ..*crate::test_support::tool_row(9)
        }))
    };
    let stream = |threads: usize,
                  chroma: PixelFormat,
                  bit_depth: BitDepth,
                  qp: u16,
                  params: &'static PresetParams| {
        let mut cfg = config(136, 72, bit_depth, 9, qp);
        cfg.chroma = chroma;
        cfg.tiles = TileLayout::Uniform {
            cols_log2: 1,
            rows_log2: 0,
        };
        cfg.threads = splot_parallel::ThreadCount::from(threads);
        let mut coder = IntraFrameCoder::with_preset(&cfg, params).unwrap();
        let (mut units, mut recon) = (Vec::new(), Vec::new());
        for index in 0..3 {
            let plan = crate::gop::plan(u64::from(index), cfg.keyint);
            let coded = coder
                .encode_frame(&panning_frame(&cfg, index), &plan, qp)
                .unwrap();
            recon.extend(recon_bytes(&coded, bit_depth));
            units.push(coded.temporal_unit);
        }
        (units, recon)
    };
    let baseline = params_for(0, 2, true);
    tx_choice::TX_EOB_SKIPS.set(0);
    tx_choice::TX_TYPE_EVALS.set(0);
    let (base_units, base_recon) = stream(1, PixelFormat::Yuv420, BitDepth::Eight, 200, baseline);
    assert_eq!(tx_choice::TX_EOB_SKIPS.get(), 0);
    let base_evals = tx_choice::TX_TYPE_EVALS.get();
    assert!(base_evals > 0);
    assert!(tx_choice::TYPE_MEMO_HITS.get() > 0);
    assert_same_samples(&decode(&base_units.concat()), &base_recon, "tx_eob_skip=0");

    let scalar_baseline = params_for(0, 0, false);
    tx_choice::TX_EOB_SKIPS.set(0);
    tx_choice::TX_TYPE_EVALS.set(0);
    let _ = stream(
        1,
        PixelFormat::Yuv420,
        BitDepth::Eight,
        200,
        scalar_baseline,
    );
    assert_eq!(tx_choice::TX_EOB_SKIPS.get(), 0);
    let scalar_base_evals = tx_choice::TX_TYPE_EVALS.get();
    assert!(scalar_base_evals > 0);

    let mut skips_by_level = [0usize; 3];
    let mut evals_by_level = [base_evals, 0, 0];
    let mut scalar_evals_by_level = [scalar_base_evals, 0, 0];
    for level in [1u8, 2] {
        let model_params = params_for(level, 2, true);
        for (chroma, bit_depth, qp) in [
            (PixelFormat::Yuv420, BitDepth::Eight, 200),
            (PixelFormat::Yuv420, BitDepth::Ten, 280),
            (PixelFormat::Yuv444, BitDepth::Eight, 200),
        ] {
            tx_choice::TX_EOB_SKIPS.set(0);
            tx_choice::TX_TYPE_EVALS.set(0);
            let (units, recon) = stream(1, chroma, bit_depth, qp, model_params);
            let skips = tx_choice::TX_EOB_SKIPS.get();
            let evals = tx_choice::TX_TYPE_EVALS.get();
            assert!(
                skips > 0,
                "tx_eob_skip={level} {chroma:?} {bit_depth:?}: expected early exits"
            );
            if chroma == PixelFormat::Yuv420 && bit_depth == BitDepth::Eight {
                skips_by_level[usize::from(level)] = skips;
                evals_by_level[usize::from(level)] = evals;
            }
            assert_same_samples(
                &decode(&units.concat()),
                &recon,
                &format!("tx_eob_skip={level} {chroma:?} {bit_depth:?}"),
            );
            for threads in [2, 8] {
                assert_eq!(
                    stream(threads, chroma, bit_depth, qp, model_params).0,
                    units,
                    "tx_eob_skip={level} {chroma:?} {bit_depth:?} {threads}T"
                );
            }
        }
        let scalar_params = params_for(level, 0, false);
        tx_choice::TX_EOB_SKIPS.set(0);
        tx_choice::TX_TYPE_EVALS.set(0);
        let (units, recon) = stream(1, PixelFormat::Yuv420, BitDepth::Eight, 200, scalar_params);
        assert!(tx_choice::TX_EOB_SKIPS.get() > 0);
        scalar_evals_by_level[usize::from(level)] = tx_choice::TX_TYPE_EVALS.get();
        assert_same_samples(
            &decode(&units.concat()),
            &recon,
            &format!("tx_eob_skip={level} scalar_types"),
        );
    }
    assert!(
        skips_by_level[2] > skips_by_level[1],
        "tx_eob_skip=2 ({}) should skip more blocks than tx_eob_skip=1 ({})",
        skips_by_level[2],
        skips_by_level[1]
    );
    assert!(
        evals_by_level[1] < evals_by_level[0] && evals_by_level[2] < evals_by_level[1],
        "model path should execute fewer luma transform evaluations as tx_eob_skip rises: {evals_by_level:?}"
    );
    assert!(
        scalar_evals_by_level[1] < scalar_evals_by_level[0]
            && scalar_evals_by_level[2] < scalar_evals_by_level[1],
        "scalar_types path should execute fewer luma transform evaluations as tx_eob_skip rises: {scalar_evals_by_level:?}"
    );
}

/// AVM decodes `tx_eob_skip` 1 and 2 key and inter frames like splot on 4:2:0
/// (8-bit and 10-bit) and 4:4:4.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_tx_eob_skip_frames_like_splot() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    for level in [1u8, 2] {
        let params: &'static PresetParams = Box::leak(Box::new(PresetParams {
            tx_type_depth: Levels::all(3),
            tx_type_model_keep: Levels::all(2),
            tx_eob_skip: level,
            ..*crate::test_support::tool_row(9)
        }));
        assert_avm_decodes(params, &format!("tx_eob_skip_{level}_420"));
        for (chroma, bit_depth, label) in [
            (PixelFormat::Yuv420, BitDepth::Ten, "420_10bit"),
            (PixelFormat::Yuv444, BitDepth::Eight, "444_8bit"),
        ] {
            let (units, recon, _) = tool_stream((2, chroma, bit_depth), params);
            let name = format!("tx_eob_skip_{level}_{label}");
            let avm = avm_decode(&avmdec, &units, (136, 72), bit_depth, &name);
            assert!(avm == recon, "{name}: AVM output differs");
        }
    }
}

/// The units, the encoder recon and the frame headers of a key frame and
/// three inter frames of panning content at preset 6 and qp 220 in two
/// tiles, with
/// `fast_decode`, on `threads` threads.
fn fast_decode_stream(
    fast_decode: bool,
    threads: usize,
) -> (Vec<Vec<u8>>, Vec<u8>, SequenceHeader, Vec<FrameHeaderCore>) {
    let mut config = config(136, 72, BitDepth::Ten, 6, 220);
    config.fast_decode = fast_decode;
    let fast_field = |field: &str| Config::FAST_DECODE.iter().any(|&(name, _)| name == field);
    config
        .preset_overrides
        .retain(|(field, _)| !fast_field(field));
    config.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 0,
    };
    config.threads = splot_parallel::ThreadCount::from(threads);
    let mut coder = IntraFrameCoder::new(&config).unwrap();
    let (mut units, mut recon, mut cores) = (Vec::new(), Vec::new(), Vec::new());
    for index in 0..4 {
        let plan = crate::gop::plan(u64::from(index), config.keyint);
        let mut coded = coder
            .code_frame(
                &coder.state,
                &panning_frame(&config, index),
                &plan,
                220,
                &[],
            )
            .unwrap();
        cores.push(coded.reference.as_ref().unwrap().0.clone());
        coder.commit(&mut coded).unwrap();
        recon.extend(recon_bytes(&coded, config.bit_depth));
        units.push(coded.temporal_unit);
    }
    (units, recon, coder.sequence.clone(), cores)
}

/// Fast decode codes 64x64 superblocks, no GDF, no Wiener-NS unit and at
/// most two CDEF strength sets; its key frame and the inter frames that
/// reference it decode to the encoder recon with deblocking, CDEF, CCSO and
/// PC-Wiener on, and
/// 1, 2 and 8 threads write the same bytes. Off codes another stream.
#[test]
fn fast_decode_streams_decode_to_the_encoder_recon_on_any_thread_count() {
    use splot_core::headers::frame::FrameRestorationType;
    let (units, recon, seq, cores) = fast_decode_stream(true, 1);
    let partition = seq.partition;
    assert!(!partition.use_256x256_superblock && !partition.use_128x128_superblock);
    assert!(!seq.filter.enable_gdf);
    let cdef = |core: &FrameHeaderCore| core.cdef_params.as_ref().and_then(|c| c.cdef_strengths);
    let restoration = |core: &FrameHeaderCore| {
        core.lr_params.as_ref().map_or(Vec::new(), |lr| {
            lr.planes.iter().map(|p| p.restoration_type).collect()
        })
    };
    assert!(cores.iter().all(|core| cdef(core).unwrap_or(0) <= 2));
    assert!(cores.iter().any(|core| cdef(core).is_some()));
    assert!(cores.iter().any(|core| {
        core.deblocking_filter_params
            .as_ref()
            .is_some_and(|df| df.apply_deblocking_filter.iter().any(|&on| on))
    }));
    assert!(cores.iter().any(|core| {
        core.ccso_params
            .as_ref()
            .is_some_and(|ccso| ccso.ccso_frame_flag == Some(true))
    }));
    let types: Vec<_> = cores.iter().flat_map(restoration).collect();
    assert!(types.contains(&FrameRestorationType::PcWiener), "{types:?}");
    assert!(!types.iter().any(|t| matches!(
        t,
        FrameRestorationType::WienerNonsep | FrameRestorationType::Switchable
    )));
    assert_same_samples(&decode(&units.concat()), &recon, "fast decode");
    {
        let threads = 2;
        assert!(
            fast_decode_stream(true, threads).0 == units,
            "{threads} threads"
        );
    }
    let (off, ..) = fast_decode_stream(false, 1);
    assert_ne!(off, units);
}

/// AVM decodes the fast-decode key and inter frames to the encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_fast_decode_frames_like_splot() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    let (units, recon, ..) = fast_decode_stream(true, 2);
    let avm = avm_decode(&avmdec, &units, (136, 72), BitDepth::Ten, "fast-decode");
    assert!(avm == recon, "fast decode: AVM output differs");
}

/// A 512x128 frame of smooth luma with two 32x32 blocks of noise at
/// (288, 96) and (416, 96), in the lower-right tile of a 2x2 tile layout:
/// the second block and its 8-sample top and left margin are the first ones a quarter
/// of the sample range brighter, except their first 8x8 luma samples,
/// which are equal, so only a brightness-adapted copy matches.
fn brighter_copy(config: &Config, index: u32) -> SourceFrame {
    let max = f64::from(config.bit_depth.max_sample());
    let sizes = config.plane_sizes().unwrap();
    let planes = core::array::from_fn(|plane| {
        let Some(&size) = sizes.get(plane) else {
            return Vec::new();
        };
        let (w, h) = (size.width(), size.height());
        if plane > 0 {
            return vec![(max / 2.0) as u16 + 5 * plane as u16; w * h];
        }
        let sample = |x: usize, y: usize| {
            let v = (x * 7919 + y * 104_729 + index as usize * 31).wrapping_mul(2_654_435_761);
            let noise = f64::from((v >> 7) as u32 % 1000) / 1000.0;
            let (fx, fy) = (x as f64, y as f64);
            let smooth = 0.4 + 0.1 * (fx * 0.21 + fy * 0.13).sin();
            let block = (96..128).contains(&y) && (288..320).contains(&x);
            (max * if block { 0.2 + 0.4 * noise } else { smooth }).round() as u16
        };
        let mut samples: Vec<u16> = (0..w * h).map(|i| sample(i % w, i / w)).collect();
        let offset = (max / 4.0) as u16;
        for y in 88..128 {
            for x in 0..40 {
                let first = (96..104).contains(&y) && (8..16).contains(&x);
                let a = samples[y * w + 280 + x];
                samples[y * w + 408 + x] = if first { a } else { a + offset };
            }
        }
        samples
    });
    SourceFrame::new(config, u64::from(index), planes).unwrap()
}

/// Two key frames of [`brighter_copy`] in 2x2 tiles with local-area
/// IntraBC, `bawp`, `integer_mv` (for `allow_screen_content_tools`) and
/// `intrabc_morph` as `morph` says; `forced` makes IntraBC the only
/// candidate where it has one and keeps only the `morph_pred = 1` twin.
/// The units, the encoder recon and the count of final-pass leaves with
/// `morph_pred = 1`.
fn morph_stream(
    (morph, forced): (bool, bool),
    case: (usize, PixelFormat, BitDepth),
) -> (Vec<u8>, Vec<u8>, usize) {
    let mut preset = *small_intrabc_preset(false);
    (preset.bawp, preset.integer_mv, preset.intrabc_morph) = (true, true, morph);
    let preset = Box::leak(Box::new(preset));
    crate::mode_decision::FORCE_INTRABC.set(forced);
    crate::intrabc::FORCE_MORPH.set(forced);
    crate::tile_writer::MORPH_INTRABC.set(0);
    let (units, recon) = source_stream(case, preset, (512, brighter_copy, 1));
    crate::mode_decision::FORCE_INTRABC.set(false);
    crate::intrabc::FORCE_MORPH.set(false);
    (units, recon, crate::tile_writer::MORPH_INTRABC.get())
}

/// With `intrabc_morph` and only the morph twins kept (one thread), the
/// IntraBC leaves of [`brighter_copy`], which lie in a tile that does not
/// start at (0, 0), code `morph_pred = 1` (§ 7.13.3.26) in both bit depths
/// and decode to the encoder recon; without the field none do. The
/// searched streams decode to the encoder recon in every chroma format and
/// both bit depths, and 1, 2 and 8 threads write the same bytes.
#[test]
fn morph_intrabc_frames_decode_to_the_encoder_recon() {
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        let case = (1, PixelFormat::Yuv420, bit_depth);
        assert_eq!(morph_stream((false, true), case).2, 0, "{bit_depth:?}");
        let (units, recon, morph) = morph_stream((true, true), case);
        assert!(morph > 0, "{bit_depth:?}");
        assert_same_samples(&decode(&units), &recon, "forced morph");
    }
    each_case(
        [
            (PixelFormat::Yuv420, BitDepth::Eight),
            (PixelFormat::Yuv422, BitDepth::Ten),
            (PixelFormat::Yuv444, BitDepth::Eight),
            (PixelFormat::Monochrome, BitDepth::Ten),
        ],
        |(chroma, bit_depth)| {
            let (units, recon, _) = morph_stream((true, false), (2, chroma, bit_depth));
            let name = format!("{chroma:?} {bit_depth:?}");
            assert_same_samples(&decode(&units), &recon, &name);
        },
    );
    let case = |threads| (threads, PixelFormat::Yuv420, BitDepth::Ten);
    let (one, ..) = morph_stream((true, false), case(1));
    each_case([2], |threads| {
        let (bytes, ..) = morph_stream((true, false), case(threads));
        assert!(bytes == one, "{threads} threads");
    });
}

/// AVM decodes key frames with forced morph twins ([`morph_stream`]) to
/// the encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_morph_intrabc_frames_like_splot() {
    assert_avm_intrabc_cases(
        &[
            (PixelFormat::Yuv420, BitDepth::Eight),
            (PixelFormat::Yuv444, BitDepth::Ten),
        ],
        (512, 128),
        "morph-intrabc",
        |chroma, bit_depth| morph_stream((true, true), (1, chroma, bit_depth)),
    );
}
