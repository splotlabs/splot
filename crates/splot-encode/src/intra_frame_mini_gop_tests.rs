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
    let pairs: Vec<u64> = (0..34).step_by(2).chain([33]).collect();
    assert_eq!(vbr.bases, pairs);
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

/// Two mini-GOPs coded as one wave, where frames start as soon as their
/// references are coded, give the bytes of the same frames coded one by one,
/// which also see the frames that they do not reference.
#[test]
fn a_wave_of_two_mini_gops_codes_as_its_frames_one_by_one() {
    let units = |layers: u8, threads: usize, whole: bool| {
        let mut config = config(160, 64, BitDepth::Eight, 8, 160);
        config.threads = crate::ThreadCount::from(threads);
        let mut coder = IntraFrameCoder::new(&config).unwrap();
        let mut planner = crate::gop::GopPlanner::new(config.keyint, 8)
            .with_reference_layers(layers)
            .with_free_siblings(true);
        let mut units = Vec::new();
        for lens in [&[1][..], &[8, 8]] {
            let plans: Vec<GopFrame> = lens
                .iter()
                .flat_map(|&len| planner.plan(len).unwrap())
                .filter_map(|step| match step {
                    crate::gop::GopStep::Code(plan) => Some(plan),
                    crate::gop::GopStep::ShowExisting { .. } => None,
                })
                .collect();
            let sources: Vec<SourceFrame> = plans
                .iter()
                .map(|plan| pan_frame(&config, plan.display_index as u32))
                .collect();
            let jobs: Vec<_> = sources
                .iter()
                .zip(plans)
                .map(|(s, p)| (s, p, 160))
                .collect();
            for wave in jobs.chunks(if whole { jobs.len() } else { 1 }) {
                for mut frame in coder.encode_wave(wave).unwrap() {
                    coder.commit(&mut frame).unwrap();
                    units.push(frame.temporal_unit);
                }
            }
        }
        units
    };
    each_case([1, 2], |layers| {
        let one_by_one = units(layers, 1, false);
        assert_eq!(one_by_one.len(), 17);
        for threads in [1, 3] {
            let wave = units(layers, threads, true);
            assert!(wave == one_by_one, "{layers} layers, {threads} threads");
        }
    });
}

/// Codes with [`IntraFrameCoder`] and records the frames of each wave.
struct WaveRecording {
    coder: IntraFrameCoder,
    costs: Vec<u64>,
    seen: Arc<std::sync::Mutex<Vec<Vec<u64>>>>,
}

impl FrameCoder for WaveRecording {
    fn encode_wave(&self, wave: &[(&SourceFrame, GopFrame, u16)]) -> Result<Vec<CodedFrame>> {
        let frames: Vec<u64> = wave.iter().map(|(_, plan, _)| plan.display_index).collect();
        for (_, plan, _) in wave {
            let (frame, top) = (plan.display_index, plan.layer == 0);
            assert_eq!(self.costs.contains(&frame), top, "{:?}", self.costs);
        }
        self.seen.lock().unwrap().push(frames);
        self.coder.encode_wave(wave)
    }

    fn commit(&mut self, frame: &mut CodedFrame) -> Result<()> {
        self.coder.commit(frame)
    }

    fn start_wave(&mut self, first: &GopFrame) -> Result<()> {
        self.coder.start_wave(first)
    }

    fn show_existing_frame(
        &mut self,
        slot: u32,
        order_hint: Option<u32>,
        flags: crate::gop::ShowExistingFlags,
        display_index: u64,
    ) -> Result<Vec<u8>> {
        self.coder
            .show_existing_frame(slot, order_hint, flags, display_index)
    }

    fn set_steady_frames(&mut self, frames: Vec<u64>) {
        self.coder.set_steady_frames(frames);
    }

    fn set_block_importance(&mut self, importance: crate::tpl::BlockImportance) {
        self.costs = importance.frames.keys().copied().collect();
        assert!(self.costs.len() <= 4, "{:?}", self.costs);
        self.coder.set_block_importance(importance);
    }
}

/// Under `reference_layers` the frames between two base frames code with the
/// second one, up to a key frame. Without the XPSNR weights, key and base
/// frames, and no others, have block importances, and the encoder drops those of coded
/// frames.
/// `warp = 3` ends a wave after each reference.
#[test]
fn mini_gops_overlap_and_keep_the_plan_of_waiting_frames() {
    let expected: [&[u64]; 7] = [
        &[0],
        &[8, 4, 1, 2, 3, 5, 6, 7, 16],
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
    let waves: Arc<std::sync::Mutex<Vec<Vec<u64>>>> = Arc::default();
    let coder = WaveRecording {
        coder: IntraFrameCoder::new(&config).unwrap(),
        costs: Vec::new(),
        seen: Arc::clone(&waves),
    };
    let mut encoder = Encoder::with_coder(config.clone(), Box::new(coder)).unwrap();
    for index in 0..34 {
        encoder.send_frame(pan_frame(&config, 2 * index)).unwrap();
    }
    encoder.flush().unwrap();
    while encoder.receive_packet().unwrap().is_some() {}
    waves.lock().unwrap().clone()
}

struct PyramidRecorder {
    coder: IntraFrameCoder,
    bit_depth: BitDepth,
    recon: Arc<std::sync::Mutex<std::collections::BTreeMap<u64, Vec<u8>>>>,
    /// The base frames of each wave.
    bases: Arc<std::sync::Mutex<Vec<Vec<u64>>>>,
}

impl FrameCoder for PyramidRecorder {
    fn encode_wave(&self, wave: &[(&SourceFrame, GopFrame, u16)]) -> Result<Vec<CodedFrame>> {
        let coded = self.coder.encode_wave(wave)?;
        let bases = wave.iter().filter(|(_, plan, _)| plan.layer == 0);
        let bases = bases.map(|(_, plan, _)| plan.display_index).collect();
        self.bases.lock().unwrap().push(bases);
        let mut recon = self.recon.lock().unwrap();
        for ((_, plan, _), frame) in wave.iter().zip(&coded) {
            recon.insert(plan.display_index, recon_bytes(frame, self.bit_depth));
        }
        Ok(coded)
    }

    fn commit(&mut self, frame: &mut CodedFrame) -> Result<()> {
        self.coder.commit(frame)
    }

    fn start_wave(&mut self, first: &GopFrame) -> Result<()> {
        self.coder.start_wave(first)
    }

    fn show_existing_frame(
        &mut self,
        slot: u32,
        order_hint: Option<u32>,
        flags: crate::gop::ShowExistingFlags,
        display_index: u64,
    ) -> Result<Vec<u8>> {
        self.coder
            .show_existing_frame(slot, order_hint, flags, display_index)
    }

    fn set_block_importance(&mut self, importance: crate::tpl::BlockImportance) {
        self.coder.set_block_importance(importance);
    }

    fn set_steady_frames(&mut self, frames: Vec<u64>) {
        self.coder.set_steady_frames(frames);
    }

    fn set_global_motion(&mut self, models: crate::global_motion::GlobalModels) {
        self.coder.set_global_motion(models);
    }

    fn wants_global_motion(&self) -> bool {
        self.coder.wants_global_motion()
    }

    fn set_open_loop_motion(&mut self, motion: crate::lookahead::OpenLoopMotion) {
        self.coder.set_open_loop_motion(motion);
    }

    fn pool(&self) -> Option<splot_parallel::WorkerPool> {
        self.coder.pool()
    }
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
        .push(("tpl_delta_q".into(), "100".into()));
    let recon: Arc<std::sync::Mutex<std::collections::BTreeMap<u64, Vec<u8>>>> = Arc::default();
    let bases: Arc<std::sync::Mutex<Vec<Vec<u64>>>> = Arc::default();
    let coder = PyramidRecorder {
        coder: IntraFrameCoder::new(&config).unwrap(),
        bit_depth: config.bit_depth,
        recon: Arc::clone(&recon),
        bases: Arc::clone(&bases),
    };
    let mut encoder =
        Encoder::with_coder_tpl_pyramid(config.clone(), Box::new(coder), true).unwrap();
    let mut units = Vec::new();
    for index in 0..count {
        encoder.send_frame(make(&config, index)).unwrap();
        while let Some(packet) = encoder.receive_packet().unwrap() {
            units.push(packet.data);
        }
    }
    encoder.flush().unwrap();
    while let Some(packet) = encoder.receive_packet().unwrap() {
        units.push(packet.data);
    }
    let recon = recon
        .lock()
        .unwrap()
        .values()
        .flat_map(|bytes| bytes.iter().copied())
        .collect();
    let bases = bases.lock().unwrap().clone();
    (units, recon, bases)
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
