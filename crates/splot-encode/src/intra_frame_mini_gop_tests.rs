// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Mini-GOPs of 16 and 32 frames through the [`Encoder`].

use super::*;

/// Mini-GOPs of 16 frames.
const LONG: [(&str, &str); 2] = [("mini_gop_size", "16"), ("lookahead_frames", "16")];

/// Frame `index` of a texture panning one sample a frame.
fn pan_frame(config: &Config, index: u32) -> SourceFrame {
    crate::lookahead::tests::frame(config, u64::from(index), index as usize, 0)
}

fn stream(config: &Config, threads: usize, bulk: bool) -> Stream {
    tf_stream_of(config.clone(), &LONG, (threads, 34), bulk, &pan_frame)
}

/// Two 16-frame mini-GOPs (five layers) code every loop filter in some
/// frame, the frames of the second read the first's base frame, and the
/// stream decodes to the encoder recon with the same bytes on 1, 2 and 8
/// threads and for bulk and interleaved callers. VBR codes the preset's
/// `bitrate_mini_gop_size` instead.
#[test]
fn long_mini_gops_decode_to_the_encoder_recon_on_any_thread_count() {
    let mut config = config(160, 64, BitDepth::Eight, 9, 160);
    let long = stream(&config, 1, false);
    assert_eq!(long.bases, [0, 16, 32, 33]);
    assert_eq!(long.tools, [true; 5]);
    assert_same_samples(&decode(&long.units.concat()), &long.recon, "long");
    each_case([2], |threads| {
        assert!(
            stream(&config, threads, false).units == long.units,
            "{threads} threads"
        );
    });
    assert!(stream(&config, 1, true).units == long.units, "bulk");
    config.rate_control = RateControlMode::Vbr { bitrate_kbps: 200 };
    let vbr = stream(&config, 1, false);
    assert_eq!(vbr.bases, [0, 8, 16, 24, 32, 33]);
}

/// [`pan_frame`] whose right half is a luma ramp that turns and moves each
/// frame, so leaf frames code intra leaves there.
fn ramp_frame(config: &Config, index: u32) -> SourceFrame {
    let mut planes = pan_frame(config, index).samples();
    let width = config.width as usize;
    for (i, sample) in planes[0].iter_mut().enumerate() {
        let (x, y) = ((i % width) as u32, (i / width) as u32);
        if x >= config.width / 2 {
            let along = if index.is_multiple_of(2) { x } else { y };
            *sample = (20 + along * (2 + index % 3) + index * 9) as u16 % 236;
        }
    }
    SourceFrame::new(config, u64::from(index), planes).unwrap()
}

/// p6 leaf frames reuse intra choices too (`leaf_reuse` 2) where the extended
/// shapes reach a block again, and a p6 mini-GOP of 8 still decodes to the encoder recon with the same bytes on
/// 1, 2 and 8 threads.
#[test]
fn p6_leaf_frames_reuse_intra_choices_and_decode_to_the_recon() {
    use crate::preset::{FrameKind, PresetContext};
    let config = config(160, 64, BitDepth::Eight, 6, 160);
    let leaf = PresetContext {
        frame: FrameKind::Leaf,
        ..PresetContext::default()
    };
    assert_eq!(
        crate::test_support::tool_row(config.preset.get())
            .leaf_reuse
            .at(leaf),
        2
    );
    let sets = [("ext_partitions", "2"), ("ext_three_way_margin", "255")];
    let stream = |threads| tf_stream_of(config.clone(), &sets, (threads, 9), false, &ramp_frame);
    crate::mode_decision::REUSED_INTRA.set(0);
    let one = stream(1);
    assert!(crate::mode_decision::REUSED_INTRA.get() > 0);
    assert_same_samples(&decode(&one.units.concat()), &one.recon, "p6");
    each_case([2], |threads| {
        assert!(stream(threads).units == one.units, "{threads} threads");
    });
}

/// AVM decodes a stream with a 32-frame mini-GOP to the encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_32_frame_mini_gops_like_splot() {
    let avmdec = required_avm_decoder();
    let config = config(160, 64, BitDepth::Eight, 6, 160);
    let sets = [("mini_gop_size", "32"), ("lookahead_frames", "32")];
    let stream = tf_stream_of(config, &sets, (2, 40), false, &pan_frame);
    assert_eq!(stream.bases, [0, 32, 36, 38, 39]);
    let avm = avm_decode(
        &avmdec,
        &stream.units,
        (160, 64),
        BitDepth::Eight,
        "minigop",
    );
    assert!(avm == stream.recon, "AVM output differs");
}

/// The frames of overlapping mini-GOPs, which start as soon as their references are coded, give
/// the bytes of the same frames coded one by one, which also see the frames that they do not
/// reference.
#[test]
fn frames_of_overlapping_mini_gops_code_as_one_by_one() {
    each_case([1, 2], |layers| {
        for threads in [1, 3] {
            let mut config = config(160, 64, BitDepth::Eight, 8, 160);
            config.threads = crate::ThreadCount::from(threads);
            let layers = ("reference_layers".into(), format!("{layers}"));
            config.preset_overrides.push(layers.clone());
            let mut alone = None;
            let tap: Tap = Box::new(move |coder, source, plan, qp, frame| {
                let alone = alone.get_or_insert_with(|| coder.fork().unwrap());
                alone.window = coder.window.clone();
                let mut coded = alone.code_planned(source, plan, qp).unwrap();
                let same = coded.temporal_unit == frame.temporal_unit;
                assert!(same, "{layers:?}, {threads} threads: {plan:?}");
                alone.commit(&mut coded).unwrap();
            });
            let mut encoder = Encoder::new(config.clone()).unwrap().with_tap(tap);
            for index in 0..17 {
                encoder.send_frame(pan_frame(&config, index)).unwrap();
            }
            encoder.flush().unwrap();
            let units = core::iter::from_fn(|| encoder.receive_packet().unwrap());
            assert_eq!(units.count(), 17);
        }
    });
}

/// Codes the frames of `make` in the waves that a decision trace asks for, and gives the units,
/// the encoder recon and, for each wave, what `of` finds in its frames.
fn wave_stream_of(
    config: &Config,
    count: u32,
    make: &dyn Fn(&Config, u32) -> SourceFrame,
    of: fn(&IntraFrameCoder, &GopFrame) -> Option<u64>,
) -> (Vec<Vec<u8>>, Vec<u8>, Vec<Vec<u64>>) {
    type Seen = (BTreeMap<u64, Vec<u8>>, BTreeMap<u64, Vec<u64>>);
    let seen: Arc<Mutex<Seen>> = Arc::default();
    let (tapped, bit_depth) = (Arc::clone(&seen), config.bit_depth);
    let encoder = Encoder::new(config.clone()).unwrap();
    let mut encoder = encoder.with_tap(Box::new(move |coder, _, plan, _, frame| {
        let mut seen = tapped.lock().unwrap();
        seen.0
            .insert(plan.display_index, recon_bytes(frame, bit_depth));
        let wave = seen.1.entry(coder.past.frames).or_default();
        wave.extend(of(coder, plan));
    }));
    encoder.start_decision_trace(crate::trace::DecisionTraceRequest::new(0..0, 1, 1));
    let mut units = Vec::new();
    for index in 0..=count {
        if index == count {
            encoder.flush().unwrap();
        } else {
            encoder.send_frame(make(config, index)).unwrap();
        }
        while let Some(packet) = encoder.receive_packet().unwrap() {
            units.push(packet.data);
        }
    }
    let (recon, waves) = core::mem::take(&mut *seen.lock().unwrap());
    let recon = recon.into_values().flatten().collect();
    (units, recon, waves.into_values().collect())
}

/// Under `reference_layers` the frames between two base frames code with the
/// second one, up to a key frame. Without the XPSNR weights, key and base
/// frames, and no others, have block importances, and the encoder drops those of coded
/// frames.
/// `warp = 3` ends a wave after each reference.
#[test]
fn mini_gops_overlap_and_keep_the_plan_of_waiting_frames() {
    let expected: [&[u64]; 8] = [
        &[0],
        &[8],
        &[4, 1, 2, 3, 5, 6, 7, 16],
        &[12, 9, 10, 11, 13, 14, 15, 24],
        &[20, 17, 18, 19, 21, 22, 23],
        &[25],
        &[33],
        &[29, 26, 27, 28, 30, 31, 32],
    ];
    assert_eq!(coded_waves("0"), expected);
    assert_eq!(coded_waves("2"), expected);
    let warp = coded_waves("3");
    let expected: [&[u64]; 5] = [&[0], &[8], &[4], &[1, 2, 3, 5, 6, 7], &[16]];
    assert_eq!(warp[..5], expected, "the warp gate reads each wave");
}

/// The waves of 34 frames with a key frame at 25. The pan of two samples is a
/// whole sample at the half size, so no frame looks like a flash there.
fn coded_waves(warp: &str) -> Vec<Vec<u64>> {
    let mut config = config(160, 64, BitDepth::Eight, 8, 160);
    config.keyint = core::num::NonZeroU32::new(25).unwrap();
    config.tune = crate::Tune::Psnr;
    config.preset_overrides.extend(
        [
            ("reference_layers", "1"),
            ("tpl_delta_q", "100"),
            ("warp", warp),
        ]
        .map(|(k, v)| (k.into(), v.into())),
    );
    let of = |coder: &IntraFrameCoder, plan: &GopFrame| {
        let costs = &coder.window.importance.frames;
        let is_known = costs.contains_key(&plan.display_index);
        assert_eq!(is_known, plan.layer == 0, "{:?}", costs.keys());
        assert!(costs.len() <= 4, "{:?}", costs.keys());
        Some(plan.display_index)
    };
    let frames = |config: &Config, index| pan_frame(config, 2 * index);
    wave_stream_of(&config, 34, &frames, of).2
}

fn pyramid_stream(
    mut config: Config,
    threads: usize,
    count: u32,
    make: &dyn Fn(&Config, u32) -> SourceFrame,
) -> (Vec<Vec<u8>>, Vec<u8>, Vec<Vec<u64>>) {
    config.threads = crate::ThreadCount::from(threads);
    config
        .preset_overrides
        .extend([("tpl_delta_q", "100"), ("tpl_pyramid", "1")].map(|(k, v)| (k.into(), v.into())));
    let of = |_: &IntraFrameCoder, plan: &GopFrame| (plan.layer == 0).then_some(plan.display_index);
    wave_stream_of(&config, count, make, of)
}

/// A pan with a scene cut at frame 27.
fn cut_frame(config: &Config, index: u32) -> SourceFrame {
    let scene = u32::from(index >= 27);
    crate::lookahead::tests::frame(config, u64::from(index), 2 * index as usize, scene)
}

/// The TIP output frames have a header, and so a reference map, of their own.
fn wave_stream(threads: usize) -> (Vec<Vec<u8>>, Vec<u8>, Vec<Vec<u64>>) {
    let mut config = config(160, 64, BitDepth::Eight, 6, 140);
    config.preset_overrides.extend(
        [
            ("reference_layers", "2"),
            ("tip", "1"),
            ("tip_output", "200"),
        ]
        .map(|(k, v)| (k.into(), v.into())),
    );
    pyramid_stream(config, threads, 46, &cut_frame)
}

/// Mini-GOPs before and after a scene cut, of which some code in one wave, and
/// a short last one: the same bytes on 1, 2 and 8 threads, which decode to the
/// encoder recon.
#[test]
fn waves_of_mini_gops_code_the_same_stream_on_any_thread_count() {
    let (units, recon, bases) = wave_stream(1);
    let expected: [&[u64]; 6] = [&[0], &[16, 24, 26], &[], &[27], &[43, 45], &[]];
    assert_eq!(bases, expected);
    assert_same_samples(&decode(&units.concat()), &recon, "waves");
    each_case([2, 8], |threads| {
        assert!(wave_stream(threads).0 == units, "{threads} threads");
    });
}

fn mixed_motion_frame(config: &Config, index: u32) -> SourceFrame {
    if index < 17 {
        pan_frame(config, index)
    } else {
        ramp_frame(config, index)
    }
}

#[test]
fn dynamic_mini_gop_decodes_to_recon_and_stays_deterministic() {
    for (preset, format, depth) in [
        (6, PixelFormat::Yuv420, BitDepth::Eight),
        (8, PixelFormat::Yuv444, BitDepth::Eight),
        (6, PixelFormat::Yuv420, BitDepth::Ten),
    ] {
        let mut cfg = config(160, 64, depth, preset, 140);
        cfg.chroma = format;
        cfg.keyint = core::num::NonZeroU32::new(25).unwrap();
        let (units, recon, bases) = pyramid_stream(cfg.clone(), 1, 30, &mixed_motion_frame);
        assert!(
            bases.contains(&vec![25]),
            "keyframe at 25 missing: {bases:?}"
        );
        assert_same_samples(&decode(&units.concat()), &recon, &format!("{format:?}"));
        for threads in [2, 8] {
            let (other, ..) = pyramid_stream(cfg.clone(), threads, 30, &mixed_motion_frame);
            assert!(other == units, "{format:?} {depth:?} {threads}T mismatch");
        }
    }
}

/// A mini-GOP grows to 32 frames while inter prediction works across it, to 16 under
/// a bitrate, and stays at 8 when the scene moves too fast.
#[test]
fn mini_gops_are_as_long_as_the_prediction_reaches() {
    let vbr = RateControlMode::Vbr { bitrate_kbps: 200 };
    for (mode, moves, len) in [(None, false, 32), (Some(vbr), false, 16), (None, true, 8)] {
        let mut config = config(160, 64, BitDepth::Eight, 7, 160);
        config.rate_control = mode.unwrap_or(config.rate_control);
        let make = |config: &Config, index| {
            if moves {
                ramp_frame(config, index)
            } else {
                pan_frame(config, 0)
            }
        };
        let (.., bases) = pyramid_stream(config, 2, 65, &make);
        let expected: Vec<u64> = (0..65).step_by(len).collect();
        assert_eq!(bases.concat(), expected, "{mode:?}, moves {moves}");
    }
}

/// The filter of the base frame of each 32-frame mini-GOP reads the two frames after it:
/// only these frames differ in a still picture.
#[test]
fn base_frames_filter_with_the_frames_after_them() {
    for preset in [6, 8] {
        let mut config = Config::new(160, 64);
        config.preset = Preset::new(preset).unwrap();
        config.rate_control = RateControlMode::ConstantQp { qp: 160 };
        let make = |config: &Config, index: u32| {
            let mut planes = pan_frame(config, 0).samples();
            let light = 3 * u16::from(matches!(index % 32, 1 | 2));
            planes[0].iter_mut().for_each(|sample| *sample += light);
            SourceFrame::new(config, u64::from(index), planes).unwrap()
        };
        let stream = tf_stream_of(config, &[], (2, 101), false, &make);
        assert_eq!(stream.bases[..4], [0, 32, 64, 96], "preset {preset}");
        let read = [32, 64, 96].map(|base| stream.filtered.contains(&base));
        assert_eq!(read, [true; 3], "preset {preset}");
    }
}

/// AVM decodes [`wave_stream`] to the encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_waves_of_mini_gops_like_splot() {
    let avmdec = required_avm_decoder();
    let (units, recon, _) = wave_stream(2);
    let avm = avm_decode(&avmdec, &units, (160, 64), BitDepth::Eight, "waves");
    assert!(avm == recon, "AVM output differs");
}

#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_dynamic_mini_gop_like_splot() {
    let avmdec = required_avm_decoder();
    for (format, depth) in [
        (PixelFormat::Yuv420, BitDepth::Eight),
        (PixelFormat::Yuv444, BitDepth::Eight),
        (PixelFormat::Yuv420, BitDepth::Ten),
    ] {
        let mut cfg = config(160, 64, depth, 6, 140);
        cfg.chroma = format;
        cfg.keyint = core::num::NonZeroU32::new(20).unwrap();
        let (units, recon, _) = pyramid_stream(cfg, 2, 26, &mixed_motion_frame);
        let name = format!("tpl_pyramid_{format:?}_{depth:?}");
        let avm = avm_decode(&avmdec, &units, (160, 64), depth, &name);
        assert!(avm == recon, "AVM output differs for {format:?} {depth:?}");
    }
}

#[test]
fn tpl_pyramid_respects_eight_slot_limit_with_implicit_output_and_temporal_layers() {
    let mut cfg = config(160, 64, BitDepth::Eight, 6, 140);
    cfg.keyint = core::num::NonZeroU32::new(40).unwrap();
    cfg.preset_overrides.extend(
        [
            ("mini_gop_size", "8"),
            ("num_ref_frames", "8"),
            ("implicit_output", "true"),
            ("max_tlayer_id", "3"),
            ("tpl_pyramid", "1"),
        ]
        .map(|(k, v)| (k.into(), v.into())),
    );
    let (units, recon, _) = pyramid_stream(cfg, 1, 26, &pan_frame);
    assert_same_samples(&decode(&units.concat()), &recon, "8slot_implicit_tlayer3");
}
