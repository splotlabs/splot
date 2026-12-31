// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! CCSO (§ 7.19) in key and inter frames.

use super::*;
use crate::preset::PresetParams;

/// `preset` without CCSO.
fn without_ccso(preset: &PresetParams) -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        ccso_candidates: 0,
        ..*preset
    }))
}

/// A key frame and two inter frames of a two-tile `chroma` pan on `threads` threads:
/// the units, the encoder recon, whether each frame codes CCSO, and whether
/// the sequence enables it.
fn ccso_stream(
    (threads, chroma): (usize, PixelFormat),
    preset: &'static PresetParams,
) -> (Vec<Vec<u8>>, Vec<u8>, Vec<bool>, bool) {
    ccso_stream_with((threads, chroma, 170), preset, |core| {
        core.ccso_params
            .as_ref()
            .is_some_and(|params| params.ccso_frame_flag == Some(true))
    })
}

/// [`ccso_stream`] at `qp` with `flag` of each frame header.
fn ccso_stream_with(
    stream: (usize, PixelFormat, u16),
    preset: &'static PresetParams,
    flag: fn(&FrameHeaderCore) -> bool,
) -> (Vec<Vec<u8>>, Vec<u8>, Vec<bool>, bool) {
    ccso_stream_tiles(stream, 1, preset, flag)
}

/// [`ccso_stream_with`] with `1 << cols_log2` tile columns.
fn ccso_stream_tiles(
    (threads, chroma, qp): (usize, PixelFormat, u16),
    cols_log2: u8,
    preset: &'static PresetParams,
    flag: fn(&FrameHeaderCore) -> bool,
) -> (Vec<Vec<u8>>, Vec<u8>, Vec<bool>, bool) {
    let mut config = config(200, 96, BitDepth::Eight, 9, qp);
    config.chroma = chroma;
    config.tiles = TileLayout::Uniform {
        cols_log2,
        rows_log2: 0,
    };
    config.threads = splot_parallel::ThreadCount::from(threads);
    let mut coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    let (mut units, mut recon, mut flags) = (Vec::new(), Vec::new(), Vec::new());
    for index in 0..3 {
        let plan = crate::gop::plan(u64::from(index), config.keyint);
        let mut coded = coder
            .code_frame(&panning_frame(&config, index), &plan, qp, &[])
            .unwrap();
        let core = &coded.reference.as_ref().unwrap().0;
        flags.push(flag(core));
        coder.commit(&mut coded).unwrap();
        recon.extend(recon_bytes(&coded, config.bit_depth));
        units.push(coded.temporal_unit);
    }
    let enabled = coder.sequence.filter.enable_ccso;
    (units, recon, flags, enabled)
}

/// Key and inter frames code CCSO, decode to the encoder recon, and 1, 2 and
/// 8 threads write the same bytes. Without CCSO the sequence does not enable
/// it and no frame codes it.
#[test]
fn ccso_frames_decode_to_the_encoder_recon_on_any_thread_count() {
    let on = crate::test_support::tool_row(9);
    let (one, recon, flags, enabled) = ccso_stream((1, PixelFormat::Yuv420), on);
    assert!(
        enabled && flags[0] && flags[1..].contains(&true),
        "{flags:?}"
    );
    assert_same_samples(&decode(&one.concat()), &recon, "ccso");
    {
        let threads = 2;
        assert!(
            ccso_stream((threads, PixelFormat::Yuv420), on).0 == one,
            "{threads} threads"
        );
    }
    let (off, off_recon, off_flags, off_enabled) =
        ccso_stream((1, PixelFormat::Yuv420), without_ccso(on));
    assert!(!off_enabled && !off_flags.contains(&true), "{off_flags:?}");
    assert_same_samples(&decode(&off.concat()), &off_recon, "no ccso");
    assert_ne!(off, one);
}

/// Two-tile 4:2:2 and 4:4:4 frames code CCSO and decode to the encoder recon:
/// the tiles merge with the chroma subsampling of the stream.
#[test]
fn ccso_422_and_444_tiles_decode_to_the_encoder_recon() {
    let on = crate::test_support::tool_row(9);
    for chroma in [PixelFormat::Yuv422, PixelFormat::Yuv444] {
        let (units, recon, flags, _) = ccso_stream((2, chroma), on);
        assert!(flags.contains(&true), "{chroma:?}: {flags:?}");
        assert_same_samples(&decode(&units.concat()), &recon, &format!("{chroma:?}"));
    }
}

/// AVM decodes the CCSO key and inter frames to the encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_ccso_frames_like_splot() {
    let avmdec = required_avm_decoder();
    let (units, recon, flags, _) =
        ccso_stream((2, PixelFormat::Yuv420), crate::test_support::tool_row(9));
    assert!(flags.contains(&true), "{flags:?}");
    let avm = avm_decode(&avmdec, &units, (200, 96), BitDepth::Eight, "ccso");
    assert!(avm == recon, "AVM output differs");
}

/// Preset 9 with every CCSO triple of the ladder.
fn with_full_ladder() -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        ccso_candidates: 112,
        ..*crate::test_support::tool_row(9)
    }))
}

/// Whether some plane of `core` codes CCSO with a triple outside the first 8
/// of the ladder (`ccso_ext_filter` above 3, `ccso_scale_idx` or
/// `ccso_quant_idx` above 1, or band offsets at a scale above 0).
fn new_ccso_choice(core: &FrameHeaderCore) -> bool {
    core.ccso_params.as_ref().is_some_and(|params| {
        params
            .planes
            .iter()
            .filter(|plane| plane.ccso_planes)
            .any(|plane| {
                let (ext, scale, quant) = (
                    plane.ccso_ext_filter.unwrap_or(0),
                    plane.ccso_scale_idx.unwrap_or(0),
                    plane.ccso_quant_idx.unwrap_or(0),
                );
                ext > 3 || quant > 1 || (scale > 1 || plane.ccso_bo_only == Some(true)) && scale > 0
            })
    })
}

/// With all 112 triples some frame of a qp-90 pan codes a new CCSO choice; the stream
/// decodes to the encoder recon and 1, 2 and 8 threads write the same bytes.
/// With the ladder of preset 9, no frame does.
#[test]
fn full_ccso_ladder_frames_decode_to_the_encoder_recon_on_any_thread_count() {
    let yuv = PixelFormat::Yuv420;
    let (one, recon, flags, _) =
        ccso_stream_with((1, yuv, 90), with_full_ladder(), new_ccso_choice);
    assert!(flags.contains(&true), "{flags:?}");
    assert_same_samples(&decode(&one.concat()), &recon, "full ccso ladder");
    {
        let threads = 2;
        assert!(
            ccso_stream_with((threads, yuv, 90), with_full_ladder(), new_ccso_choice).0 == one,
            "{threads} threads"
        );
    }
    let base = crate::test_support::tool_row(9);
    let (_, _, off, _) = ccso_stream_with((1, yuv, 90), base, new_ccso_choice);
    assert!(!off.contains(&true), "{off:?}");
}

/// AVM decodes frames of the full CCSO ladder to the encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_full_ccso_ladder_frames_like_splot() {
    let avmdec = required_avm_decoder();
    let yuv = PixelFormat::Yuv420;
    let (units, recon, flags, _) =
        ccso_stream_with((2, yuv, 90), with_full_ladder(), new_ccso_choice);
    assert!(flags.contains(&true), "{flags:?}");
    let avm = avm_decode(&avmdec, &units, (200, 96), BitDepth::Eight, "ccso-ladder");
    assert!(avm == recon, "AVM output differs");
}

/// Whether some plane of `core` codes band offsets of more than 8 bands.
fn wide_band_offsets(core: &FrameHeaderCore) -> bool {
    core.ccso_params.as_ref().is_some_and(|params| {
        params.planes.iter().any(|plane| {
            plane.ccso_bo_only == Some(true)
                && plane.ccso_max_band_log2.is_some_and(|log2| log2 > 3)
        })
    })
}

/// Band offsets of 16 to 64 bands (`ccso_bo_band_log2` 6, forced by the test
/// hook) code in key and inter frames and decode to the encoder recon. With
/// `ccso_bo_band_log2` 3 the hook finds no variant and no frame codes them.
#[test]
fn wide_band_offsets_decode_to_the_encoder_recon() {
    let wide: &'static PresetParams = Box::leak(Box::new(PresetParams {
        ccso_bo_band_log2: 6,
        ..*crate::test_support::tool_row(9)
    }));
    let forced = |preset| {
        crate::loop_filter::ccso::FORCE_WIDE_BANDS.with(|force| force.set(true));
        let stream = ccso_stream_with((1, PixelFormat::Yuv420, 170), preset, wide_band_offsets);
        crate::loop_filter::ccso::FORCE_WIDE_BANDS.with(|force| force.set(false));
        stream
    };
    let (units, recon, flags, _) = forced(wide);
    assert!(flags.iter().all(|&flag| flag), "{flags:?}");
    assert_same_samples(&decode(&units.concat()), &recon, "wide band offsets");
    let (_, _, off, _) = forced(crate::test_support::tool_row(9));
    assert!(!off.contains(&true), "{off:?}");
}

/// Preset 9 with CCSO reuse.
fn with_reuse() -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        ccso_reuse: 1,
        ..*crate::test_support::tool_row(9)
    }))
}

/// Whether some plane of `core` codes `reuse_ccso`.
fn reuses_ccso(core: &FrameHeaderCore) -> bool {
    core.ccso_params
        .as_ref()
        .is_some_and(|params| params.planes.iter().any(|plane| plane.reuse_ccso))
}

/// With `ccso_reuse` and the test hook that takes the cheapest reuse, the
/// inter frames reuse the saved CCSO parameters of a reference (§ 5.18.7.12)
/// and the decoder loads them; the stream decodes to the encoder recon and 1,
/// 2 and 8 threads write the same bytes. Without the hook no frame of this
/// pan or of a still source reuses at qp 110 to 220 (CCSO off or fresh
/// parameters cost less). Without the field the hook finds nothing.
#[test]
fn ccso_reuse_frames_decode_to_the_encoder_recon_on_any_thread_count() {
    let yuv = PixelFormat::Yuv420;
    let forced = |threads, preset| {
        crate::loop_filter::ccso::FORCE_REUSE.with(|force| force.set(true));
        let stream = ccso_stream_with((threads, yuv, 170), preset, reuses_ccso);
        crate::loop_filter::ccso::FORCE_REUSE.with(|force| force.set(false));
        stream
    };
    let (one, recon, flags, _) = forced(1, with_reuse());
    assert!(
        !flags[0] && flags[1..].iter().all(|&flag| flag),
        "{flags:?}"
    );
    assert_same_samples(&decode(&one.concat()), &recon, "ccso reuse");
    {
        let threads = 2;
        assert!(forced(threads, with_reuse()).0 == one, "{threads} threads");
    }
    let (_, _, off, _) = forced(1, crate::test_support::tool_row(9));
    assert!(!off.contains(&true), "{off:?}");
    let (_, _, natural, _) = ccso_stream_with((1, yuv, 170), with_reuse(), reuses_ccso);
    assert!(
        !natural.contains(&true),
        "a natural pick: drop the hook {natural:?}"
    );
}

/// AVM decodes frames that reuse CCSO parameters to the encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_ccso_reuse_frames_like_splot() {
    let avmdec = required_avm_decoder();
    crate::loop_filter::ccso::FORCE_REUSE.with(|force| force.set(true));
    let stream = ccso_stream_with((1, PixelFormat::Yuv420, 170), with_reuse(), reuses_ccso);
    crate::loop_filter::ccso::FORCE_REUSE.with(|force| force.set(false));
    let (units, recon, flags, _) = stream;
    assert!(flags.contains(&true), "{flags:?}");
    let avm = avm_decode(&avmdec, &units, (200, 96), BitDepth::Eight, "ccso-reuse");
    assert!(avm == recon, "AVM output differs");
}

/// Preset 9 with CCSO reuse of parameters and `ccso_blk` flags.
fn with_block_reuse() -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        ccso_reuse: 2,
        ..*crate::test_support::tool_row(9)
    }))
}

/// Whether some plane of `core` codes `sb_reuse_ccso`.
fn sb_reuses_ccso(core: &FrameHeaderCore) -> bool {
    core.ccso_params
        .as_ref()
        .is_some_and(|params| params.planes.iter().any(|plane| plane.sb_reuse_ccso))
}

/// `ccso_reuse` 2 on a one-tile pan at qp 138 (`CcsoLumaSizeLog2` 8,
/// § 6.17.7.8): both inter frames pick `sb_reuse_ccso` by RD, so they load
/// the saved `ccso_blk` flags of a reference and code none (§ 5.20.10.2), and
/// the second loads flags the first reused. The stream decodes to the encoder
/// recon and 1, 2 and 8 threads write the same bytes. With `ccso_reuse` 1, or
/// two tiles (`CcsoLumaSizeLog2` 7), no frame codes it.
#[test]
fn ccso_block_reuse_frames_decode_to_the_encoder_recon_on_any_thread_count() {
    let stream = |threads, cols_log2, preset| {
        ccso_stream_tiles(
            (threads, PixelFormat::Yuv420, 138),
            cols_log2,
            preset,
            sb_reuses_ccso,
        )
    };
    let (one, recon, flags, _) = stream(1, 0, with_block_reuse());
    assert!(
        !flags[0] && flags[1..].iter().all(|&flag| flag),
        "{flags:?}"
    );
    assert_same_samples(&decode(&one.concat()), &recon, "ccso block reuse");
    {
        let threads = 2;
        assert!(
            stream(threads, 0, with_block_reuse()).0 == one,
            "{threads} threads"
        );
    }
    for (cols_log2, preset) in [(0, with_reuse()), (1, with_block_reuse())] {
        let (_, _, off, _) = stream(1, cols_log2, preset);
        assert!(!off.contains(&true), "{cols_log2}: {off:?}");
    }
}

/// AVM decodes frames that reuse CCSO `ccso_blk` flags to the encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_ccso_block_reuse_frames_like_splot() {
    let avmdec = required_avm_decoder();
    let (units, recon, flags, _) = ccso_stream_tiles(
        (1, PixelFormat::Yuv420, 140),
        0,
        with_block_reuse(),
        sb_reuses_ccso,
    );
    assert!(flags.contains(&true), "{flags:?}");
    let avm = avm_decode(
        &avmdec,
        &units,
        (200, 96),
        BitDepth::Eight,
        "ccso-block-reuse",
    );
    assert!(avm == recon, "AVM output differs");
}

/// The facade keeps the `ccso_params()` of each reference slot as § 7.23
/// saves them: after a key frame slot 0 holds the key frame's parameters and
/// the other slots hold none (only slot 0 is valid, § 7.20), a frame that
/// refreshes slots overwrites exactly those slots, and a frame that refreshes
/// none and a show-existing frame leave every slot as it was.
#[test]
fn facade_saves_the_ccso_parameters_of_each_slot() {
    let mut config = config(200, 96, BitDepth::Eight, 9, 170);
    config.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 0,
    };
    let mut coder = IntraFrameCoder::with_preset(&config, with_reuse()).unwrap();
    let mut planner = crate::gop::GopPlanner::new(config.keyint, coder.preset.mini_gop_size.min(4));
    let saved = |coder: &IntraFrameCoder| -> Vec<Option<splot_core::headers::frame::CcsoParams>> {
        (0..8)
            .map(|slot| coder.state.references.ccso_params(slot).cloned())
            .collect()
    };
    let (mut queued, mut cases) = (9, [0usize; 4]);
    while let Some(len) = planner.next_len(queued, true) {
        queued -= len;
        for step in planner.plan(len).unwrap() {
            let before = saved(&coder);
            match step {
                crate::gop::GopStep::Code(plan) => {
                    let source = panning_frame(&config, plan.display_index as u32);
                    let mut coded = coder.code_frame(&source, &plan, 170, &[]).unwrap();
                    let core = coded.reference.as_ref().unwrap().0.ccso_params.clone();
                    coder.commit(&mut coded).unwrap();
                    let after = saved(&coder);
                    for slot in 0..8 {
                        let refreshed = plan.refresh_frame_flags >> slot & 1 == 1;
                        let expected = match (plan.frame_type, refreshed) {
                            (FrameType::Key, _) if slot > 0 => &None,
                            (_, true) => &core,
                            (_, false) => &before[slot],
                        };
                        assert_eq!(&after[slot], expected, "slot {slot} of {plan:?}");
                    }
                    let kind = match (plan.frame_type, plan.refresh_frame_flags) {
                        (FrameType::Key, _) => 0,
                        (_, 0) => 1,
                        _ => 2,
                    };
                    cases[kind] += 1;
                }
                crate::gop::GopStep::ShowExisting {
                    slot,
                    display_index,
                    ..
                } => {
                    coder
                        .show_existing_frame(
                            slot,
                            None,
                            crate::gop::ShowExistingFlags::REGULAR,
                            display_index,
                        )
                        .unwrap();
                    assert_eq!(saved(&coder), before, "show-existing slot {slot}");
                    cases[3] += 1;
                }
            }
        }
    }
    assert!(
        cases.iter().all(|&count| count > 0),
        "key, no refresh, refresh, show-existing: {cases:?}"
    );
}

fn ccso_preset(
    candidates: u8,
    bo_band_log2: u8,
    bo_all_scales: bool,
    reuse: u8,
    fast: Option<u8>,
) -> &'static PresetParams {
    let base = crate::test_support::tool_row(9);
    Box::leak(Box::new(PresetParams {
        ccso_candidates: candidates,
        ccso_bo_band_log2: bo_band_log2,
        ccso_bo_all_scales: bo_all_scales,
        ccso_reuse: reuse,
        fast_filter_search: fast.map_or(base.fast_filter_search, crate::preset::Levels::all),
        ..*base
    }))
}

fn striped_10bit_frame(config: &Config, seed: u32) -> SourceFrame {
    let sizes = config.plane_sizes().unwrap();
    let planes = core::array::from_fn(|p| {
        let s = sizes[p];
        (0..s.height())
            .flat_map(|y| (0..s.width()).map(move |x| (x, y)))
            .map(|(x, y)| {
                let stripe = if ((x + y + seed as usize * 3) / 4).is_multiple_of(2) {
                    140u16
                } else {
                    860
                };
                let bias = ((x * 3 + y * 5 + p * 37) as u16) & 127;
                (stripe + bias).min(1023)
            })
            .collect()
    });
    SourceFrame::new(config, u64::from(seed), planes).unwrap()
}

fn encode_10bit_ccso_pair(
    preset: &'static PresetParams,
    threads: usize,
) -> (
    Vec<Vec<u8>>,
    Vec<u8>,
    Vec<Vec<splot_core::headers::frame::CcsoPlaneParams>>,
) {
    let mut cfg = config(128, 128, BitDepth::Ten, 9, 220);
    cfg.threads = splot_parallel::ThreadCount::from(threads);
    let mut coder = IntraFrameCoder::with_preset(&cfg, preset).unwrap();
    let (mut units, mut recon, mut ccso) = (Vec::new(), Vec::new(), Vec::new());
    for index in 0..2 {
        let plan = crate::gop::plan(u64::from(index), cfg.keyint);
        let mut coded = coder
            .code_frame(&striped_10bit_frame(&cfg, index), &plan, 220, &[])
            .unwrap();
        let planes = coded
            .reference
            .as_ref()
            .unwrap()
            .0
            .ccso_params
            .as_ref()
            .map_or_else(Vec::new, |p| p.planes.clone());
        ccso.push(planes);
        coder.commit(&mut coded).unwrap();
        recon.extend(recon_bytes(&coded, cfg.bit_depth));
        units.push(coded.temporal_unit);
    }
    (units, recon, ccso)
}

/// On 10-bit content, `ccso_candidates = 1` keeps `scale_idx = 0` when
/// `ccso_bo_all_scales` is off, while `ccso_candidates = 4` picks `scale_idx >= 1`
/// from the bit-depth-aware ladder, decodes exact, and matches across threads.
#[test]
fn ccso_10bit_ladder_selects_higher_scale_and_decodes_exact() {
    let one_cand = ccso_preset(1, 3, false, 0, Some(0));
    let (_, _, c1_planes) = encode_10bit_ccso_pair(one_cand, 1);
    assert!(
        c1_planes
            .iter()
            .flatten()
            .all(|p| !p.ccso_planes || p.ccso_scale_idx == Some(0)),
        "expected scale 0 with 1 candidate: {c1_planes:?}"
    );
    let four_cand = ccso_preset(4, 3, false, 0, Some(0));
    let (one, recon, c4_planes) = encode_10bit_ccso_pair(four_cand, 1);
    assert!(
        c4_planes
            .iter()
            .flatten()
            .any(|p| p.ccso_planes && p.ccso_scale_idx >= Some(1)),
        "expected scale >= 1 with 4 10-bit candidates: {c4_planes:?}"
    );
    assert_same_samples(&decode(&one.concat()), &recon, "10bit ccso ladder");
    assert_eq!(
        encode_10bit_ccso_pair(four_cand, 2).0,
        one,
        "10bit ccso ladder 2T differs from 1T"
    );
}

/// `fast_level = 2` retains `bo_only` + primary reuse, `fast_level = 1` keeps
/// chroma CCSO on mid frames, and `bo_only` reuse (`band_log2 > 3`) decodes
/// deterministically across 1, 2 and 8 threads.
#[test]
fn ccso_bo_only_reuse_and_fast_levels_decode_deterministically() {
    let bo_reuse = ccso_preset(4, 6, true, 2, Some(0));
    let force_bo = |threads: usize| {
        crate::loop_filter::ccso::FORCE_WIDE_BANDS.with(|f| f.set(true));
        let key_stream = ccso_stream_tiles((threads, PixelFormat::Yuv420, 170), 0, bo_reuse, |c| {
            c.ccso_params
                .as_ref()
                .is_some_and(|p| p.planes.iter().any(|pl| pl.ccso_bo_only == Some(true)))
        });
        crate::loop_filter::ccso::FORCE_WIDE_BANDS.with(|f| f.set(false));
        key_stream
    };
    let (bo_units, bo_recon, bo_flags, _) = force_bo(1);
    assert!(bo_flags[0], "expected bo_only key frame: {bo_flags:?}");
    assert_same_samples(&decode(&bo_units.concat()), &bo_recon, "bo_only reuse");
    for threads in [2, 8] {
        assert_eq!(force_bo(threads).0, bo_units, "bo_only reuse {threads}T");
    }

    let fast2 = ccso_preset(4, 3, true, 1, Some(2));
    let (f2_units, f2_recon, f2_flags, _) = ccso_stream((1, PixelFormat::Yuv420), fast2);
    assert!(f2_flags.contains(&true), "fast2 ccso off: {f2_flags:?}");
    assert_same_samples(&decode(&f2_units.concat()), &f2_recon, "fast2 ccso");
    assert_eq!(ccso_stream((2, PixelFormat::Yuv420), fast2).0, f2_units);

    let bo_cfg = config(128, 128, BitDepth::Ten, 9, 240);
    let bo_coded = IntraFrameCoder::with_preset(&bo_cfg, fast2)
        .unwrap()
        .code_frame(
            &striped_10bit_frame(&bo_cfg, 0),
            &crate::gop::plan(0, bo_cfg.keyint),
            240,
            &[],
        )
        .unwrap();
    assert!(
        bo_coded
            .reference
            .as_deref()
            .and_then(|r| r.0.ccso_params.as_ref())
            .is_some_and(|p| p.planes.iter().any(|pl| pl.ccso_bo_only == Some(true))),
        "fast2 expected a plane to select ccso_bo_only"
    );
    assert_same_samples(
        &decode(&bo_coded.temporal_unit),
        &recon_bytes(&bo_coded, bo_cfg.bit_depth),
        "fast2 bo_only",
    );

    crate::loop_filter::ccso::FORCE_REUSE.with(|f| f.set(true));
    let (f2r_units, f2r_recon, f2r_reuse, _) =
        ccso_stream_with((1, PixelFormat::Yuv420, 170), fast2, reuses_ccso);
    crate::loop_filter::ccso::FORCE_REUSE.with(|f| f.set(false));
    assert!(
        !f2r_reuse[0] && f2r_reuse[1..].iter().any(|&r| r),
        "fast2 expected reuse_ccso on inter frame: {f2r_reuse:?}"
    );
    assert_same_samples(&decode(&f2r_units.concat()), &f2r_recon, "fast2 reuse");

    let mut cfg = config(160, 128, BitDepth::Ten, 9, 220);
    cfg.chroma = PixelFormat::Yuv444;
    cfg.preset_overrides = vec![
        ("mini_gop_size".into(), "4".into()),
        ("fast_filter_search".into(), "1".into()),
        ("ccso_candidates".into(), "4".into()),
        ("ccso_bo_all_scales".into(), "true".into()),
    ];
    let mut coder = IntraFrameCoder::new(&cfg).unwrap();
    let mut planner = crate::gop::GopPlanner::new(cfg.keyint, 4);
    let frames: Vec<_> = (0..5).map(|i| striped_10bit_frame(&cfg, i)).collect();
    let (mut units, mut by_display, mut mid_chroma) =
        (Vec::new(), std::collections::BTreeMap::new(), Vec::new());
    let mut cursor = 0usize;
    while cursor < frames.len() {
        let len = planner.next_len(frames.len() - cursor, true).unwrap();
        for step in planner.plan(len).unwrap() {
            match step {
                crate::gop::GopStep::Code(plan) => {
                    let frame = &frames[plan.display_index as usize];
                    let mut coded = coder.code_frame(frame, &plan, 220, &[]).unwrap();
                    if crate::preset::FrameKind::of(
                        plan.frame_type == FrameType::Key,
                        plan.layer,
                        plan.refresh_frame_flags,
                    ) == crate::preset::FrameKind::Mid
                    {
                        let has_chroma = coded.reference.as_deref().is_some_and(|ref_data| {
                            ref_data.0.ccso_params.as_ref().is_some_and(|c| {
                                c.planes.get(1).is_some_and(|p| p.ccso_planes)
                                    || c.planes.get(2).is_some_and(|p| p.ccso_planes)
                            })
                        });
                        mid_chroma.push(has_chroma);
                    }
                    by_display.insert(plan.display_index, recon_bytes(&coded, cfg.bit_depth));
                    coder.commit(&mut coded).unwrap();
                    units.push(coded.temporal_unit);
                }
                crate::gop::GopStep::ShowExisting {
                    slot,
                    display_index,
                    ..
                } => {
                    units.push(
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
        cursor += len;
    }
    assert!(
        mid_chroma.iter().any(|&on| on),
        "expected fast_level=1 mid frame to allow chroma CCSO: {mid_chroma:?}"
    );
    let recon: Vec<u8> = by_display.into_values().flatten().collect();
    assert_same_samples(&decode(&units.concat()), &recon, "fast1 mid chroma ccso");
}

/// On `use_bru = 1` frames where `64x64` superblocks mix `BRU_ACTIVE`,
/// `BRU_SUPPORT` and `BRU_INACTIVE` inside a single `256x256` CCSO unit,
/// CCSO statistics mask inactive/support superblocks like the decoder and
/// match across threads.
#[test]
fn ccso_bru_masks_inactive_superblocks_inside_large_units() {
    let build_cfg = |threads: usize| {
        let mut cfg = config(256, 192, BitDepth::Ten, 9, 200);
        cfg.bru = true;
        cfg.threads = splot_parallel::ThreadCount::from(threads);
        cfg.preset_overrides = vec![
            ("mini_gop_size".into(), "1".into()),
            ("bitrate_mini_gop_size".into(), "1".into()),
            ("lookahead_frames".into(), "1".into()),
            ("max_block_log2".into(), "6".into()),
            ("ccso_candidates".into(), "4".into()),
            ("ccso_bo_all_scales".into(), "true".into()),
        ];
        cfg
    };
    let make_frames = |cfg: &Config| {
        let f0 = striped_10bit_frame(cfg, 0);
        let sizes = cfg.plane_sizes().unwrap();
        let patch = |base: &SourceFrame, seed: u32, delta: u16| {
            let mut planes = base.samples();
            for y in 0..48 {
                for x in 0..48 {
                    let idx = y * sizes[0].width() + x;
                    planes[0][idx] = (planes[0][idx] + delta) % 1024;
                }
            }
            SourceFrame::new(cfg, u64::from(seed), planes).unwrap()
        };
        let f1 = patch(&f0, 1, 240);
        let f2 = patch(&f1, 2, 240);
        [f0, f1, f2]
    };
    let encode_pair = |threads: usize| {
        let cfg = build_cfg(threads);
        let frames = make_frames(&cfg);
        let mut coder = IntraFrameCoder::new(&cfg).unwrap();
        let mut planner = crate::gop::GopPlanner::new(cfg.keyint, 1).with_bru(true);
        let (mut units, mut recon, mut flags) = (Vec::new(), Vec::new(), Vec::new());
        let mut cursor = 0usize;
        while cursor < frames.len() {
            let len = planner.next_len(frames.len() - cursor, true).unwrap();
            for step in planner.plan(len).unwrap() {
                if let crate::gop::GopStep::Code(plan) = step {
                    let frame = &frames[plan.display_index as usize];
                    let mut coded = coder.code_frame(frame, &plan, 200, &[]).unwrap();
                    if let Some(reference) = coded.reference.as_deref() {
                        let core = &reference.0;
                        let is_bru = core.inter.as_ref().and_then(|x| x.use_bru) == Some(true);
                        let has_ccso = core
                            .ccso_params
                            .as_ref()
                            .is_some_and(|c| c.ccso_frame_flag == Some(true));
                        flags.push((plan.display_index, is_bru, has_ccso));
                    }
                    coder.commit(&mut coded).unwrap();
                    recon.extend(recon_bytes(&coded, cfg.bit_depth));
                    units.push(coded.temporal_unit);
                }
            }
            cursor += len;
        }
        (units, recon, flags)
    };
    let (units, recon, flags) = encode_pair(1);
    assert!(
        flags.iter().any(|&(_, bru, ccso)| bru && ccso),
        "expected frame with both use_bru=1 and CCSO: {flags:?}"
    );
    assert_same_samples(&decode(&units.concat()), &recon, "bru + ccso");
    assert_eq!(encode_pair(2).0, units, "bru + ccso 2T differs from 1T");
}

/// AVM decodes 10-bit CCSO ladder frames to the encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_ccso_10bit_ladder_like_splot() {
    let avmdec = required_avm_decoder();
    let (units, recon, _) = encode_10bit_ccso_pair(ccso_preset(4, 3, false, 0, Some(0)), 2);
    let avm = avm_decode(&avmdec, &units, (128, 128), BitDepth::Ten, "ccso-10bit");
    assert!(avm == recon, "AVM output differs");
}
