// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Luma and chroma Wiener-NS frame filters (§ 5.20.10.6, § 7.20.3) in key
//! and inter frames.

use splot_core::headers::frame::FrameRestorationType;

use super::*;
use crate::preset::PresetParams;

/// `preset` with `(luma, chroma)` bank fits.
fn with_wiener_ns(
    preset: &PresetParams,
    (wiener_ns, wiener_ns_chroma): (u8, u8),
) -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        wiener_ns,
        wiener_ns_chroma,
        ..*preset
    }))
}

/// Preset 6 without the partition early exit, whose pans code luma and
/// chroma banks.
fn full_split() -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        partition_early_exit: crate::preset::Levels::all(false),
        cctx: false,
        ..*crate::test_support::tool_row(6)
    }))
}

/// What each plane's restoration of a frame codes: `(type, temporal_pred_flag,
/// NumFilterClasses)`.
type FrameLr = [(FrameRestorationType, bool, u8); 3];

/// A key frame and three inter frames of a two-tile `chroma` pan on `threads`
/// threads: the units, the encoder recon and the luma restoration of each frame.
fn wiener_stream(
    (threads, chroma): (usize, PixelFormat),
    preset: &'static PresetParams,
) -> (Vec<Vec<u8>>, Vec<u8>, Vec<FrameLr>) {
    pan_stream((threads, chroma), preset, 1)
}

/// [`wiener_stream`] whose frame `i` shows pan position `i * speed`.
fn pan_stream(
    (threads, chroma): (usize, PixelFormat),
    preset: &'static PresetParams,
    speed: u32,
) -> (Vec<Vec<u8>>, Vec<u8>, Vec<FrameLr>) {
    sized_pan_stream((200, 96), (threads, chroma), preset, speed)
}

/// [`pan_stream`] of a `width x height` frame.
fn sized_pan_stream(
    (width, height): (u32, u32),
    (threads, chroma): (usize, PixelFormat),
    preset: &'static PresetParams,
    speed: u32,
) -> (Vec<Vec<u8>>, Vec<u8>, Vec<FrameLr>) {
    let mut config = config(width, height, BitDepth::Ten, 6, 198);
    config.chroma = chroma;
    config.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 0,
    };
    config.threads = splot_parallel::ThreadCount::from(threads);
    let mut coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    let (mut units, mut recon, mut lr) = (Vec::new(), Vec::new(), Vec::new());
    for index in 0..4 {
        let plan = crate::gop::plan(u64::from(index), config.keyint);
        let mut coded = coder
            .code_frame(&panning_frame(&config, index * speed), &plan, 198, &[])
            .unwrap();
        let core = &coded.reference.as_ref().unwrap().0;
        let params = core.lr_params.as_ref().unwrap();
        if params
            .planes
            .iter()
            .skip(1)
            .any(|p| p.restoration_type != FrameRestorationType::None)
        {
            let sub_y = u32::from(chroma == PixelFormat::Yuv420);
            assert!(params.loop_restoration_size[1] >= 64 >> sub_y, "{params:?}");
        }
        let planes = &params.planes;
        lr.push(core::array::from_fn(|plane| {
            planes
                .get(plane)
                .map_or((FrameRestorationType::None, false, 1), |p| {
                    (
                        p.restoration_type,
                        p.rst_ref_pic_idx.is_some(),
                        p.num_filter_classes.unwrap_or(1),
                    )
                })
        }));
        coder.commit(&mut coded).unwrap();
        recon.extend(recon_bytes(&coded, config.bit_depth));
        units.push(coded.temporal_unit);
    }
    (units, recon, lr)
}

/// Whether a frame codes a Wiener-NS bank on one of `planes`.
fn codes_wiener_ns(lr: &[FrameLr], planes: core::ops::Range<usize>) -> bool {
    lr.iter().any(|frame| {
        frame[planes.clone()].iter().any(|(tool, _, _)| {
            matches!(
                tool,
                FrameRestorationType::WienerNonsep | FrameRestorationType::Switchable
            )
        })
    })
}

/// Key and inter frames code luma and chroma Wiener-NS banks, the stream
/// decodes to the encoder recon, and 1, 2 and 8 threads write the same bytes;
/// so does a frame whose size is not a multiple of 8, whose restoration reads
/// the decoded samples past it. Without the tool no plane codes it; without
/// the chroma fits only luma does.
#[test]
fn wiener_ns_frames_decode_to_the_encoder_recon_on_any_thread_count() {
    let on = full_split();
    let (one, recon, lr) = wiener_stream((1, PixelFormat::Yuv420), on);
    assert!(codes_wiener_ns(&lr[..1], 0..1), "{lr:?}");
    assert!(codes_wiener_ns(&lr[1..], 0..1), "{lr:?}");
    assert!(codes_wiener_ns(&lr, 1..3), "{lr:?}");
    assert_same_samples(&decode(&one.concat()), &recon, "wiener-ns");
    let (odd, odd_recon, odd_lr) = sized_pan_stream((202, 94), (1, PixelFormat::Yuv420), on, 1);
    assert!(codes_wiener_ns(&odd_lr, 0..3), "{odd_lr:?}");
    assert_same_samples(&decode(&odd.concat()), &odd_recon, "202x94 wiener-ns");
    each_case([2], |threads| {
        assert!(
            wiener_stream((threads, PixelFormat::Yuv420), on).0 == one,
            "{threads} threads"
        );
    });
    let (off, off_recon, off_lr) =
        wiener_stream((1, PixelFormat::Yuv420), with_wiener_ns(on, (0, 0)));
    assert!(!codes_wiener_ns(&off_lr, 0..3), "{off_lr:?}");
    assert_same_samples(&decode(&off.concat()), &off_recon, "no wiener-ns");
    assert_ne!(off, one);
    let (luma, luma_recon, luma_lr) =
        wiener_stream((1, PixelFormat::Yuv420), with_wiener_ns(on, (2, 0)));
    assert!(
        codes_wiener_ns(&luma_lr, 0..1) && !codes_wiener_ns(&luma_lr, 1..3),
        "{luma_lr:?}"
    );
    assert_same_samples(&decode(&luma.concat()), &luma_recon, "luma wiener-ns");
    assert_ne!(luma, one);
}

/// [`full_split`] with `lr_tools_disable = mask`.
fn with_lr_tools_disable(mask: [bool; 3]) -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        lr_tools_disable: mask,
        ..*full_split()
    }))
}

/// Each `lr_tools_disable` mask reaches the parsed sequence header, no frame
/// codes a disabled tool (§ 5.18.7.11 `tool_index` cannot carry one), the
/// Wiener-NS filters that stay enabled still code, the stream decodes to the
/// encoder recon, and 1, 2 and 8 threads write the same bytes.
#[test]
fn disabled_restoration_tools_are_never_coded() {
    use FrameRestorationType as T;
    for (mask, chroma) in [
        ([true, false, false], PixelFormat::Yuv420),
        ([false, true, false], PixelFormat::Yuv444),
        ([false, false, true], PixelFormat::Yuv444),
        ([false, false, true], PixelFormat::Yuv420),
        ([true, true, false], PixelFormat::Yuv420),
    ] {
        let preset = with_lr_tools_disable(mask);
        let mut config = config(200, 96, BitDepth::Ten, 6, 190);
        config.chroma = chroma;
        let filter = IntraFrameCoder::with_preset(&config, preset)
            .unwrap()
            .sequence
            .filter;
        assert_eq!(
            [
                filter.lr_pc_wiener_disabled,
                filter.lr_wiener_nonsep_disabled,
                filter.lr_uv_wiener_nonsep_disabled
            ],
            mask
        );
        let (one, recon, lr) = wiener_stream((1, chroma), preset);
        let luma: Vec<T> = lr.iter().map(|frame| frame[0].0).collect();
        let allowed = |tool: T| match tool {
            T::PcWiener => !mask[0],
            T::WienerNonsep => !mask[1],
            T::Switchable => !mask[0] && !mask[1],
            T::None => true,
        };
        assert!(luma.iter().all(|&tool| allowed(tool)), "{mask:?} {lr:?}");
        assert_eq!(codes_wiener_ns(&lr, 1..3), !mask[2], "{mask:?} {lr:?}");
        if !mask[1] {
            assert!(codes_wiener_ns(&lr, 0..1), "{mask:?} {lr:?}");
        }
        assert_same_samples(&decode(&one.concat()), &recon, &format!("{mask:?}"));
        for threads in [2, 8] {
            assert!(
                wiener_stream((threads, chroma), preset).0 == one,
                "{mask:?}: {threads} threads"
            );
        }
    }
}

/// Three frames of a 352x288 pan at preset 9 with banks of up to 16 classes:
/// the units, the encoder recon and the luma `NumFilterClasses` of each frame.
fn class_stream() -> (Vec<Vec<u8>>, Vec<u8>, Vec<Option<u8>>) {
    let preset = Box::leak(Box::new(PresetParams {
        wiener_ns_classes: 16,
        ..*crate::test_support::tool_row(9)
    }));
    let mut config = config(352, 288, BitDepth::Eight, 9, 150);
    config.threads = splot_parallel::ThreadCount::from(2);
    let mut coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    let (mut units, mut recon, mut classes) = (Vec::new(), Vec::new(), Vec::new());
    for index in 0..3 {
        let plan = crate::gop::plan(u64::from(index), config.keyint);
        let mut coded = coder
            .code_frame(&panning_frame(&config, index), &plan, 150, &[])
            .unwrap();
        let core = &coded.reference.as_ref().unwrap().0;
        classes.push(core.lr_params.as_ref().unwrap().planes[0].num_filter_classes);
        coder.commit(&mut coded).unwrap();
        recon.extend(recon_bytes(&coded, config.bit_depth));
        units.push(coded.temporal_unit);
    }
    (units, recon, classes)
}

/// Luma banks of several classes over the § 7.20.4 PC-Wiener classes decode
/// to the encoder recon.
#[test]
fn class_banks_decode_to_the_encoder_recon() {
    let (units, recon, classes) = class_stream();
    assert!(classes.iter().any(|&count| count > Some(1)), "{classes:?}");
    assert_same_samples(&decode(&units.concat()), &recon, "class banks");
}

/// A still scene reuses the bank of the primary reference, which decodes to
/// the encoder recon.
#[test]
fn temporal_wiener_ns_bank_decodes_to_the_encoder_recon() {
    let on: &'static PresetParams = Box::leak(Box::new(PresetParams {
        tx_type_depth: Levels::all(1),
        tx_type_model_keep: Levels::all(0),
        ..*crate::test_support::tool_row(6)
    }));
    let (units, recon, lr) = pan_stream((2, PixelFormat::Yuv420), with_wiener_ns(on, (1, 1)), 0);
    assert!(
        lr.iter().flatten().any(|&(_, temporal, _)| temporal),
        "{lr:?}"
    );
    assert_same_samples(&decode(&units.concat()), &recon, "temporal");
}

/// Two-tile 4:2:2 and 4:4:4 frames code luma and chroma Wiener-NS and
/// decode to the encoder recon.
#[test]
fn wiener_ns_422_and_444_tiles_decode_to_the_encoder_recon() {
    let on = crate::test_support::tool_row(6);
    each_case([PixelFormat::Yuv422, PixelFormat::Yuv444], |chroma| {
        let (units, recon, lr) = wiener_stream((2, chroma), on);
        assert!(
            codes_wiener_ns(&lr, 0..1) && codes_wiener_ns(&lr, 1..3),
            "{chroma:?}: {lr:?}"
        );
        assert_same_samples(&decode(&units.concat()), &recon, &format!("{chroma:?}"));
    });
}

/// AVM decodes the Wiener-NS key and inter frames, coded and temporal banks,
/// to the encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_wiener_ns_frames_like_splot() {
    let avmdec = required_avm_decoder();
    for mask in [
        [true, false, false],
        [false, true, false],
        [false, false, true],
    ] {
        let (units, recon, _) =
            wiener_stream((1, PixelFormat::Yuv444), with_lr_tools_disable(mask));
        let name = format!(
            "lr-disable{}{}{}",
            u8::from(mask[0]),
            u8::from(mask[1]),
            u8::from(mask[2])
        );
        let avm = avm_decode(&avmdec, &units, (200, 96), BitDepth::Ten, &name);
        assert!(avm == recon, "{name}: AVM output differs");
    }
    let on = full_split();
    for (speed, preset) in [(1, on), (0, with_wiener_ns(on, (1, 1)))] {
        let (units, recon, lr) = pan_stream((2, PixelFormat::Yuv420), preset, speed);
        assert!(
            codes_wiener_ns(&lr, 0..1) && codes_wiener_ns(&lr, 1..3),
            "{lr:?}"
        );
        let avm = avm_decode(&avmdec, &units, (200, 96), BitDepth::Ten, "wienerns");
        assert!(avm == recon, "speed {speed}: AVM output differs");
    }
    let (units, recon, classes) = class_stream();
    assert!(classes.iter().any(|&count| count > Some(1)), "{classes:?}");
    let avm = avm_decode(
        &avmdec,
        &units,
        (352, 288),
        BitDepth::Eight,
        "wienerns-classes",
    );
    assert!(avm == recon, "class banks: AVM output differs");
}

/// `(primary_ref_frame, per-plane rst_ref_pic_idx)` recorded for one frame.
type FrameLrRefs = (Option<u8>, [Option<u8>; 3]);

/// A 3-frame stream whose frame 0 codes a Wiener-NS bank, frame 1 is flat (no
/// bank, becomes frame 2's primary reference), and frame 2 returns to textured
/// content so `wiener_ns_all_refs` can reuse frame 0's non-primary bank.
fn all_refs_stream(threads: usize, all_refs: bool) -> (Vec<Vec<u8>>, Vec<u8>, Vec<FrameLrRefs>) {
    let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
        tx_type_depth: Levels::all(1),
        tx_type_model_keep: Levels::all(0),
        fast_filter_search: Levels::by_frame([0, 2, 2, 2]),
        wiener_ns: 1,
        wiener_ns_chroma: 1,
        wiener_ns_all_refs: all_refs,
        ..*crate::test_support::tool_row(6)
    }));
    let mut config = config(200, 96, BitDepth::Ten, 6, 198);
    config.chroma = PixelFormat::Yuv420;
    config.threads = splot_parallel::ThreadCount::from(threads);
    let sizes = config.plane_sizes().unwrap();
    let flat_planes = core::array::from_fn(|p| {
        sizes
            .get(p)
            .map_or_else(Vec::new, |s| vec![512u16; s.width() * s.height()])
    });
    let frames = [
        panning_frame(&config, 0),
        SourceFrame::new(&config, 1, flat_planes).unwrap(),
        panning_frame(&config, 0),
    ];
    let mut coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    let (mut units, mut recon, mut refs_used) = (Vec::new(), Vec::new(), Vec::new());
    for (index, frame) in frames.iter().enumerate() {
        let plan = crate::gop::plan(index as u64, config.keyint);
        let mut coded = coder.code_frame(frame, &plan, 198, &[]).unwrap();
        let core = &coded.reference.as_ref().unwrap().0;
        let primary = coder.state.references.primary_ref_frame(core);
        let planes = &core.lr_params.as_ref().unwrap().planes;
        let used = core::array::from_fn(|p| planes.get(p).and_then(|pl| pl.rst_ref_pic_idx));
        refs_used.push((primary, used));
        coder.commit(&mut coded).unwrap();
        recon.extend(recon_bytes(&coded, config.bit_depth));
        units.push(coded.temporal_unit);
    }
    (units, recon, refs_used)
}

/// With `wiener_ns_all_refs` enabled, an inter frame whose primary reference
/// carries no Wiener-NS bank reuses a non-primary active reference's bank
/// (§ 5.18.7.11 `rst_ref_pic_idx`), decodes bit-exact, and is thread-invariant.
#[test]
fn temporal_wiener_ns_all_refs_reuses_non_primary_reference() {
    let (_, _, off_refs) = all_refs_stream(1, false);
    let (primary_off, used_off) = off_refs[2];
    assert!(
        used_off.iter().all(|&r| r.is_none() || r == primary_off),
        "default must only consider primary ref: {off_refs:?}"
    );
    let (units, recon, on_refs) = all_refs_stream(1, true);
    let (primary_on, used_on) = on_refs[2];
    assert!(
        used_on.iter().any(|&r| r.is_some() && r != primary_on),
        "expected non-primary rst_ref_pic_idx reuse on frame 2: {on_refs:?}"
    );
    assert_same_samples(&decode(&units.concat()), &recon, "wiener-ns all-refs");
    assert_eq!(all_refs_stream(2, true).0, units, "2-thread determinism");
}

/// AVM decodes non-primary `rst_ref_pic_idx` Wiener-NS reuse identically to
/// splot.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_wiener_ns_all_refs_like_splot() {
    let avmdec = required_avm_decoder();
    let (units, recon, on_refs) = all_refs_stream(1, true);
    let (primary, used) = on_refs[2];
    assert!(
        used.iter().any(|&r| r.is_some() && r != primary),
        "{on_refs:?}"
    );
    let avm = avm_decode(
        &avmdec,
        &units,
        (200, 96),
        BitDepth::Ten,
        "wienerns-all-refs",
    );
    assert!(avm == recon, "wiener-ns all-refs: AVM output differs");
}

/// Hybrid `wiener_ns == 0 && wiener_ns_chroma > 0` selects `PC-Wiener` (or `None`)
/// on luma and `WienerNonsep` on chroma, and monochrome `Monochrome` encodes cleanly
/// with LR active on luma only, deterministic across threads.
#[test]
fn hybrid_pc_wiener_luma_and_wiener_ns_chroma_and_monochrome() {
    let hybrid = with_wiener_ns(full_split(), (0, 2));
    let (units, recon, lr) = wiener_stream((1, PixelFormat::Yuv420), hybrid);
    assert!(
        lr.iter().all(|f| !matches!(
            f[0].0,
            FrameRestorationType::WienerNonsep | FrameRestorationType::Switchable
        )),
        "wiener_ns=0 must not emit luma Wiener-NS: {lr:?}"
    );
    assert!(
        codes_wiener_ns(&lr, 1..3),
        "chroma Wiener-NS expected: {lr:?}"
    );
    assert_same_samples(&decode(&units.concat()), &recon, "hybrid (0, 2)");
    assert_eq!(wiener_stream((2, PixelFormat::Yuv420), hybrid).0, units);

    let encode_mono = |threads: usize| {
        let mut cfg = config(200, 96, BitDepth::Ten, 6, 198);
        cfg.chroma = PixelFormat::Monochrome;
        cfg.threads = splot_parallel::ThreadCount::from(threads);
        let mut coder = IntraFrameCoder::with_preset(&cfg, full_split()).unwrap();
        let mut coded = coder
            .code_frame(
                &panning_frame(&cfg, 0),
                &crate::gop::plan(0, cfg.keyint),
                198,
                &[],
            )
            .unwrap();
        let lr = coded
            .reference
            .as_ref()
            .unwrap()
            .0
            .lr_params
            .as_ref()
            .unwrap()
            .clone();
        assert_eq!(lr.planes.len(), 1);
        assert!(lr.uses_lr, "{lr:?}");
        coder.commit(&mut coded).unwrap();
        (
            coded.temporal_unit.clone(),
            recon_bytes(&coded, cfg.bit_depth),
        )
    };
    let (m1, mr) = encode_mono(1);
    assert_same_samples(&decode(&m1), &mr, "Monochrome LR");
    assert_eq!(encode_mono(2).0, m1);
}

/// Drive `count` frames through `GopPlanner` and `IntraFrameCoder`.
fn gop_stream(
    cfg: &Config,
    planner: &mut crate::gop::GopPlanner,
    preset: &'static PresetParams,
    count: usize,
) -> (Vec<Vec<u8>>, Vec<u8>, Vec<FrameHeaderCore>) {
    let qp = match cfg.rate_control {
        RateControlMode::ConstantQp { qp } => qp,
        _ => 185,
    };
    let mut coder = IntraFrameCoder::with_preset(cfg, preset).unwrap();
    let (mut units, mut recon, mut cores) = (Vec::new(), Vec::new(), Vec::new());
    let mut queued = count;
    while let Some(len) = planner.next_len(queued, true) {
        queued -= len;
        for step in planner.plan(len).unwrap() {
            if let crate::gop::GopStep::Code(plan) = step {
                coder.start_wave(&plan).unwrap();
                let mut coded = coder
                    .code_frame(
                        &panning_frame(cfg, plan.display_index as u32),
                        &plan,
                        qp,
                        &[],
                    )
                    .unwrap();
                cores.push(coded.reference.as_ref().unwrap().0.clone());
                coder.commit(&mut coded).unwrap();
                recon.extend(recon_bytes(&coded, cfg.bit_depth));
                units.push(coded.temporal_unit);
            }
        }
    }
    (units, recon, cores)
}

/// `single_picture`, `use_bru`, `Switch` frames, and `fast_level = 2` DPB reuse
/// with LR enabled all decode bit-exact and deterministically across worker threads.
#[test]
fn switchable_bru_single_picture_and_switch_frames_decode_cleanly() {
    let mut sp_cfg = config(200, 96, BitDepth::Eight, 6, 185);
    sp_cfg.single_picture = true;
    let sp_coded = IntraFrameCoder::with_preset(&sp_cfg, full_split())
        .unwrap()
        .encode_frame(
            &panning_frame(&sp_cfg, 2),
            &crate::gop::plan(0, sp_cfg.keyint),
            185,
        )
        .unwrap();
    assert_same_samples(
        &decode(&sp_coded.temporal_unit),
        &recon_bytes(&sp_coded, sp_cfg.bit_depth),
        "single_picture LR",
    );

    let encode_bru = |threads: usize| {
        let mut bru_cfg = config(192, 128, BitDepth::Eight, 6, 190);
        bru_cfg.bru = true;
        bru_cfg.threads = splot_parallel::ThreadCount::from(threads);
        let mut planner = crate::gop::GopPlanner::new(bru_cfg.keyint, 0).with_bru(true);
        gop_stream(&bru_cfg, &mut planner, full_split(), 2)
    };
    let (b1, br, _) = encode_bru(1);
    assert_same_samples(&decode(&b1.concat()), &br, "bru LR");
    assert_eq!(encode_bru(2).0, b1);

    let fast2 = Box::leak(Box::new(PresetParams {
        fast_filter_search: Levels::all(2),
        ..*full_split()
    }));
    let (f_units, f_recon, _) = pan_stream((1, PixelFormat::Yuv420), fast2, 0);
    assert_same_samples(&decode(&f_units.concat()), &f_recon, "fast2 LR");
    assert_eq!(pan_stream((2, PixelFormat::Yuv420), fast2, 0).0, f_units);

    let sw_cfg = config(160, 96, BitDepth::Eight, 6, 185);
    let mut sw_planner = crate::gop::GopPlanner::new(sw_cfg.keyint, 0)
        .with_switch_frames(1, crate::gop::SwitchKind::Switch);
    let (sw_units, sw_recon, sw_cores) = gop_stream(&sw_cfg, &mut sw_planner, full_split(), 2);
    assert_eq!(
        sw_cores[1].frame_type,
        Some(splot_core::headers::frame::FrameType::Switch)
    );
    assert_same_samples(&decode(&sw_units.concat()), &sw_recon, "switch frame LR");
}

/// AVM decodes hybrid `(0, 2)` and `bru` Wiener-NS streams identically to splot.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_sota_lr_modes_like_splot() {
    let avmdec = required_avm_decoder();
    let hybrid = with_wiener_ns(full_split(), (0, 2));
    let (h_units, h_recon, _) = wiener_stream((1, PixelFormat::Yuv420), hybrid);
    assert!(
        avm_decode(&avmdec, &h_units, (200, 96), BitDepth::Ten, "lr-hybrid") == h_recon,
        "hybrid (0, 2): AVM output differs"
    );
    let mut bru_cfg = config(192, 128, BitDepth::Eight, 6, 190);
    bru_cfg.bru = true;
    let mut planner = crate::gop::GopPlanner::new(bru_cfg.keyint, 0).with_bru(true);
    let (b_units, b_recon, _) = gop_stream(&bru_cfg, &mut planner, full_split(), 2);
    assert!(
        avm_decode(&avmdec, &b_units, (192, 128), BitDepth::Eight, "lr-bru") == b_recon,
        "bru LR: AVM output differs"
    );
}

/// Disabling `PC-Wiener` (`lr_tools_disable = [true, false, false]`) at
/// `fast_level == 0` (`preset 2`) keeps post-widen refit headers canonical and
/// decodes bit-exact without failing header serialization.
#[test]
fn pc_wiener_disabled_fast_level_zero_widens_and_decodes_cleanly() {
    let base_p2 = crate::preset::Preset::new(2).unwrap().params();
    let p2_no_pc = Box::leak(Box::new(PresetParams {
        lr_tools_disable: [true, false, false],
        ..*base_p2
    }));
    for (w, h, qp) in [(128, 96, 170), (192, 128, 160)] {
        let mut cfg = config(w, h, BitDepth::Eight, 2, qp);
        cfg.threads = splot_parallel::ThreadCount::from(1);
        let mut planner = crate::gop::GopPlanner::new(cfg.keyint, 0);
        let (units, recon, cores) = gop_stream(&cfg, &mut planner, p2_no_pc, 2);
        assert_eq!(cores.len(), 2);
        for core in &cores {
            if let Some(lr) = core.lr_params.as_ref() {
                assert!(
                    lr.planes
                        .iter()
                        .all(|p| p.restoration_type != FrameRestorationType::PcWiener),
                    "{w}x{h}: coded PC-Wiener while disabled: {:?}",
                    lr.planes
                );
            }
        }
        assert_same_samples(&decode(&units.concat()), &recon, &format!("{w}x{h}"));
    }
}
