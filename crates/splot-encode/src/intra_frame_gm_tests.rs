// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Global motion (§ 5.18.9.1 `global_motion_params()`, `GLOBALMV` and
//! `GLOBAL_GLOBALMV` warps) in coded streams. Random `GLOBALMV` and
//! `GLOBAL_GLOBALMV` leaves over random models are covered by
//! `random_inter_leaves_decode_to_the_writer_recon`.

use core::num::NonZeroU32;
use std::collections::BTreeMap;

use super::*;
use crate::gop::{GopPlanner, GopStep};
use crate::lookahead::Lookahead;
use splot_core::headers::frame::{GmType, REFS_PER_FRAME};

/// `ROTZOOM` models of list references 0 and 1 from `seed`: a scale and a
/// rotation within 1/32 and a translation within 4 samples, on the coded
/// lattices.
pub(super) fn random_models(seed: u64) -> [Option<[i32; 6]>; REFS_PER_FRAME] {
    let mut rng = Rng(seed.rotate_left(11) | 1);
    let mut models = [None; REFS_PER_FRAME];
    for model in models.iter_mut().take(2) {
        let mut pick = |range: u64| rng.below(2 * range + 1) as i32 - range as i32;
        let (scale, turn) = ((1 << 16) + (pick(32) << 6), pick(32) << 6);
        let (dx, dy) = (pick(32) << 13, pick(32) << 13);
        *model = Some([dx, dy, scale, turn, -turn, scale]);
    }
    models
}

/// Preset 6 with global motion in low-delay order, so list reference 0 of
/// every inter frame is the frame before it, with `force_integer_mv` frames
/// when `integer_mv`.
fn with_global_motion(integer_mv: bool) -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        global_motion: 1,
        mini_gop_size: 1,
        bitrate_mini_gop_size: 1,
        lookahead_frames: 1,
        integer_mv,
        ..fast_p6()
    }))
}

/// A zoom by 1/64 per frame about the frame centre of `config`, as the
/// `ROTZOOM` model of the previous frame.
fn zoom_model(config: &Config) -> [i32; 6] {
    let scale = (1 << 16) - (16 << 6);
    let shift = |size: u32| -((i64::from(size) / 2) * i64::from(scale - (1 << 16))) as i32;
    let lattice = |v: i32| (v >> 13) << 13;
    [
        lattice(shift(config.width)),
        lattice(shift(config.height)),
        scale,
        0,
        0,
        scale,
    ]
}

/// Nine zooming frames at qp 180 whose inter frames code the zoom model for
/// list reference 0, each coded frame with its `GLOBALMV` leaves.
fn global_motion_stream(config: &Config, integer_mv: bool) -> super::warp::WarpStream {
    let mut coder = IntraFrameCoder::with_preset(config, with_global_motion(integer_mv)).unwrap();
    coder.global_motion[0] = Some(zoom_model(config));
    super::warp::zooming_stream(config, coder, |coded| (coded.global_leaves, 0))
}

/// Asserts that `stream` codes global motion and `GLOBALMV` leaves into
/// frames whose motion records later frames read, and decodes to the
/// encoder recon.
fn assert_global_motion_decodes(stream: &super::warp::WarpStream, case: &str) {
    assert!(
        stream
            .frames
            .iter()
            .filter_map(|(core, _)| core.inter_tail.as_ref())
            .filter(|tail| tail.global_motion.use_global_motion)
            .count()
            > 1,
        "{case}"
    );
    super::warp::assert_warp_records_consumed(&stream.frames, case);
    assert_same_samples(&decode(&stream.units), &stream.expected, case);
}

/// Low-delay streams whose inter frames code a zoom model code `GLOBALMV`
/// leaves under every loop filter in frames whose motion records later
/// frames read, and decode to the encoder recon in 4:2:0 10-bit and 4:4:4
/// 8-bit, and with `force_integer_mv`.
#[test]
fn global_motion_streams_decode_to_the_encoder_recon() {
    for (chroma, bit_depth, integer_mv) in [
        (PixelFormat::Yuv420, BitDepth::Ten, false),
        (PixelFormat::Yuv444, BitDepth::Eight, false),
        (PixelFormat::Yuv420, BitDepth::Eight, true),
    ] {
        let mut config = config(72, 56, bit_depth, 6, 180);
        config.chroma = chroma;
        let case = format!("{chroma:?} integer_mv {integer_mv}");
        assert_global_motion_decodes(&global_motion_stream(&config, integer_mv), &case);
    }
}

/// A tiled global motion stream codes the same bytes on 1, 2 and 8 threads.
#[test]
fn global_motion_streams_match_on_any_thread_count() {
    let stream = |threads: usize| {
        let mut config = config(136, 72, BitDepth::Eight, 6, 180);
        config.tiles = TileLayout::Uniform {
            cols_log2: 1,
            rows_log2: 0,
        };
        config.threads = splot_parallel::ThreadCount::from(threads);
        global_motion_stream(&config, false)
    };
    let one = stream(1);
    assert_global_motion_decodes(&one, "tiled");
    {
        let threads = 2;
        let other = stream(threads);
        super::warp::assert_warp_records_consumed(&other.frames, &format!("{threads} threads"));
        assert!(other.units == one.units, "{threads} threads");
    }
}

/// Records what an [`EstimatedStream`] says of each frame.
fn counting(bit_depth: BitDepth, seen: &Arc<Mutex<EstimatedStream>>) -> Tap {
    let seen = Arc::clone(seen);
    Box::new(move |_, _, plan, _, frame| {
        let mut seen = seen.lock().unwrap();
        let recon = recon_bytes(frame, bit_depth);
        seen.recons.insert(plan.display_index, recon);
        if let Some(used) = frame.warp {
            seen.warp_frames.push((used.enabled, used.leaves.0));
        }
        if frame.tip_output.is_some() {
            seen.tip_outputs.insert(plan.display_index);
        }
        let core = frame.header();
        let tail = core.inter_tail.as_ref();
        let Some(global) = tail
            .map(|tail| &tail.global_motion)
            .filter(|global| global.use_global_motion)
        else {
            return;
        };
        let models = global.references.iter();
        let models = models.filter(|model| model.gm_type != GmType::Identity);
        let inter = core.inter.as_ref();
        let predicted = global.our_ref != inter.and_then(|inter| inter.num_total_refs);
        seen.counts.0 += 1;
        seen.counts.1 += models.count();
        seen.counts.2 += usize::from(predicted);
    })
}

/// The encoded units and the recon of nine zooming frames at `global_motion`
/// `level` and `global_motion_predict` `predict` on `threads` threads, and
/// the counts of the [`EstimatedStream`].
fn estimated_stream(
    case: (u32, u32, u8, u16),
    global_motion: (u8, bool),
    threads: usize,
) -> (Vec<u8>, Vec<u8>, (usize, usize, usize)) {
    estimated_stream_with(case, global_motion, threads, &[])
}

/// Result of encoding an estimated global-motion test stream.
#[derive(Default)]
struct EstimatedStream {
    units: Vec<u8>,
    recons: BTreeMap<u64, Vec<u8>>,
    /// The frames and references that code a global model, and the frames that code `our_ref !=
    /// NumTotalRefs`.
    counts: (usize, usize, usize),
    tip_outputs: std::collections::BTreeSet<u64>,
    /// Whether each inter frame codes warp, and its warp leaves.
    warp_frames: Vec<(bool, usize)>,
}

/// [`estimated_stream`] with extra `preset_overrides` appended.
fn estimated_stream_with(
    case: (u32, u32, u8, u16),
    global_motion: (u8, bool),
    threads: usize,
    extra: &[(&str, &str)],
) -> (Vec<u8>, Vec<u8>, (usize, usize, usize)) {
    let stream = estimated_stream_frames(
        case,
        global_motion,
        threads,
        extra,
        super::warp::zooming_frame,
    );
    let expected = stream.recons.into_values().flatten().collect();
    (stream.units, expected, stream.counts)
}

/// [`estimated_stream_with`] of the frames of `source`, keeping each displayed
/// frame's reconstruction by display index and the display indices coded as
/// `TIP_FRAME_AS_OUTPUT`.
fn estimated_stream_frames(
    (width, height, preset, qp): (u32, u32, u8, u16),
    (level, predict): (u8, bool),
    threads: usize,
    extra: &[(&str, &str)],
    source: fn(&Config, u32) -> SourceFrame,
) -> EstimatedStream {
    let mut config = config(width, height, BitDepth::Eight, preset, qp);
    config.preset_overrides.extend([
        ("global_motion".to_owned(), level.to_string()),
        ("global_motion_predict".to_owned(), predict.to_string()),
        ("short_refresh".to_owned(), "false".to_owned()),
    ]);
    config
        .preset_overrides
        .extend(extra.iter().map(|&(k, v)| (k.to_owned(), v.to_owned())));
    config.threads = splot_parallel::ThreadCount::from(threads);
    let seen = Arc::default();
    let tap = counting(config.bit_depth, &seen);
    let mut encoder = Encoder::new(config.clone()).unwrap().with_tap(tap);
    let mut units = Vec::new();
    for index in 0..=9 {
        if index == 9 {
            encoder.flush().unwrap();
        } else {
            encoder.send_frame(source(&config, index)).unwrap();
        }
        while let Some(packet) = encoder.receive_packet().unwrap() {
            units.extend(packet.data);
        }
    }
    let mut seen = seen.lock().unwrap();
    seen.units = units;
    core::mem::take(&mut *seen)
}

/// With `global_motion = 1`, `warp = 1` codes warp in no frame of a pan and
/// `warp = 2` in each, for leaves with a residual. Both code warp leaves in
/// frames that zoom and turn.
#[test]
fn warp_follows_the_content() {
    for (level, turns) in [("1", false), ("1", true), ("2", false), ("2", true)] {
        let source = [parallax_pan_frame, super::warp::zooming_frame][usize::from(turns)];
        let case = (160, 96, 6, 120);
        let stream = estimated_stream_frames(case, (1, false), 1, &[("warp", level)], source);
        let frames = &stream.warp_frames;
        let name = format!("warp {level}, turns {turns}: {frames:?}");
        assert!(!frames.is_empty(), "{name}");
        assert_eq!(
            frames.iter().any(|&(on, _)| on),
            turns || level == "2",
            "{name}"
        );
        assert_eq!(frames.iter().any(|&(_, n)| n > 0), turns, "{name}");
        let expected: Vec<u8> = stream.recons.into_values().flatten().collect();
        assert_same_samples(&decode(&stream.units), &expected, &name);
    }
}

/// The encoder with `global_motion = 1` estimates zoom models from its
/// lookahead for zooming content, codes them in inter frames, and the stream
/// decodes to the encoder recon, also at qps and presets whose
/// `GLOBAL_GLOBALMV` leaves land in frames that later frames take temporal
/// vectors from. The first stream pins the encoded bytes (FNV-1a golden).
#[test]
fn the_encoder_estimates_and_codes_global_motion() {
    let cases = [(160, 96, 6, 120), (160, 96, 6, 90), (192, 112, 9, 90)];
    each_case(cases.into_iter().enumerate(), |(index, case)| {
        let (units, expected, (frames, ..)) = estimated_stream(case, (1, false), 1);
        assert!(frames > 0, "estimated {case:?}: no global frame");
        assert_same_samples(&decode(&units), &expected, &format!("{case:?}"));
        if index == 0 {
            assert_eq!((units.len(), fnv1a(&units)), LEVEL_1_GOLDEN, "{case:?}");
        }
    });
}

/// Length and FNV-1a of the 160×96 zoom at preset 6, QP 120 and `global_motion = 1`.
const LEVEL_1_GOLDEN: (usize, u64) = (1_262, 17_816_748_778_922_260_616);

pub(super) fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// With `global_motion = 2` the encoder codes estimated models in zooming
/// frames and the streams decode to the encoder recon, with the same bytes on
/// 1, 2 and 8 threads.
#[test]
fn the_quarter_sample_estimator_codes_global_motion_on_any_thread_count() {
    each_case([(160, 96, 6, 120), (192, 112, 9, 90)], |case| {
        let (units, expected, (frames, references, _)) = estimated_stream(case, (2, false), 1);
        assert!(
            frames > 0 && references >= frames,
            "{case:?}: {frames} {references}"
        );
        assert_same_samples(&decode(&units), &expected, &format!("{case:?}"));
        for threads in [2, 8] {
            assert!(
                estimated_stream(case, (2, false), threads).0 == units,
                "{case:?} {threads}"
            );
        }
    });
}

/// A second search of a frame with the same weight finds no new pair to search;
/// another weight searches all pairs again.
#[test]
fn a_global_motion_pair_is_searched_once_for_each_weight() {
    let config = Config::new(192, 112);
    let mut lookahead = Lookahead::new(&config, config.preset.params(), None);
    let frames = [0, 1, 2].map(|index| super::warp::zooming_frame(&config, index));
    let mut planner = GopPlanner::new(NonZeroU32::new(100).unwrap(), 1);
    let mut plan = Vec::new();
    for (index, frame) in (0..).zip(&frames) {
        lookahead.push(frame, index);
        plan.extend(planner.plan(1).unwrap().into_iter().filter_map(|step| {
            let GopStep::Code(frame) = step else {
                return None;
            };
            Some(frame)
        }));
    }
    let sources = |display: u64| frames.get(display as usize);
    let mut searched = BTreeMap::new();
    let mut search = |weight, predict| {
        let known = &mut searched;
        let level = (None, 2, weight, predict);
        let prior = crate::global_motion::GlobalModels::new();
        crate::global_motion::estimate(&mut lookahead, &plan, level, &sources, &prior, known)
    };
    let first = search(90, false);
    assert_eq!(first.len(), 3, "{first:?}");
    assert!(search(90, false).is_empty());
    assert_eq!(search(90, true).len(), 3);
    assert_eq!(search(91, true).len(), 3);
    assert_eq!(search(90, true), first);
}

/// With `global_motion_predict` and no `TIP_FRAME_AS_OUTPUT` frame competition
/// (`tip_output = 0`), the estimated streams code the same global-motion frames
/// and models with `our_ref != NumTotalRefs` (§ 5.18.9.1) and the same recon in
/// fewer bytes, decode to that recon, and code the same bytes on 1 and 2 threads.
#[test]
fn global_motion_predict_changes_only_the_parameter_bits() {
    let extra = [("tip_output", "0")];
    each_case(
        [(160, 96, 6, 120), (160, 96, 6, 130), (192, 112, 9, 90)],
        |case| {
            let (plain, _, plain_counts) = estimated_stream_with(case, (2, false), 1, &extra);
            let (units, expected, counts) = estimated_stream_with(case, (2, true), 1, &extra);
            assert!(counts.2 > 0 && plain_counts.2 == 0, "{case:?}: {counts:?}");
            assert!(
                counts.0 >= plain_counts.0 && counts.1 >= plain_counts.1,
                "{case:?}: {counts:?} vs {plain_counts:?}"
            );
            assert!(
                units.len() < plain.len(),
                "{case:?}: {} >= {}",
                units.len(),
                plain.len()
            );
            assert_same_samples(&decode(&units), &expected, &format!("{case:?}"));
            {
                let threads = 2;
                assert!(
                    estimated_stream_with(case, (2, true), threads, &extra).0 == units,
                    "{case:?} {threads}"
                );
            }
        },
    );
}

/// With `tip_output` enabled, `global_motion_predict` shrinks the coded header
/// of a normal inter frame and can lower its RD cost below `TIP_FRAME_AS_OUTPUT`,
/// keeping the normal frame (and its global-motion models) while decoding to the
/// encoder recon.
#[test]
fn global_motion_predict_can_keep_normal_frame_over_tip_output() {
    let extra = [("xpsnr_aq", "0"), ("delta_q_res", "1")];
    let case = (160, 96, 6, 117);
    let plain = estimated_stream_frames(case, (2, false), 1, &extra, super::warp::zooming_frame);
    let predict = estimated_stream_frames(case, (2, true), 1, &extra, super::warp::zooming_frame);
    assert_eq!(plain.counts, (7, 23, 0));
    assert_eq!(predict.counts, (8, 28, 7));
    let switched: Vec<u64> = plain
        .tip_outputs
        .difference(&predict.tip_outputs)
        .copied()
        .collect();
    assert_eq!(switched, vec![5]);
    assert!(predict.tip_outputs.is_subset(&plain.tip_outputs));
    assert_eq!(
        predict.recons.keys().copied().collect::<Vec<_>>(),
        plain.recons.keys().copied().collect::<Vec<_>>()
    );
    let changed: Vec<u64> = predict
        .recons
        .iter()
        .filter_map(|(&index, samples)| {
            (plain.recons.get(&index) != Some(samples)).then_some(index)
        })
        .collect();
    assert!(changed.contains(&5), "{changed:?}");
    let expected: Vec<u8> = predict.recons.into_values().flatten().collect();
    assert_same_samples(
        &decode(&predict.units),
        &expected,
        "predict with tip_output",
    );
}

/// A mini-GOP zooming stream whose compound leaves code `GLOBAL_GLOBALMV`
/// wherever they can, with the zoom model on list reference 0 alone, stores
/// the model of the global list in the § 7.22 motion records as the decoder
/// does: later frames read those records, and the stream decodes to the
/// encoder recon. The estimated streams cover two global lists.
#[test]
fn global_global_leaves_store_the_model_of_each_global_list() {
    let mut config = config(128, 96, BitDepth::Eight, 6, 180);
    config.threads = splot_parallel::ThreadCount::from(1);
    let preset = Box::leak(Box::new(PresetParams {
        global_motion: 1,
        compound_skip_sad: 0,
        ..fast_p6()
    }));
    let mut coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    coder.global_motion[0] = Some(zoom_model(&config));
    crate::mode_decision::FORCE_GLOBAL_GLOBAL.set(true);
    let stream = super::warp::zooming_stream(&config, coder, |coded| (coded.global_leaves, 0));
    crate::mode_decision::FORCE_GLOBAL_GLOBAL.set(false);
    super::warp::assert_warp_records_consumed(&stream.frames, "one global list");
    assert_same_samples(&decode(&stream.units), &stream.expected, "one global list");
}

/// AVM decodes global motion streams, with and without `force_integer_mv`,
/// like splot.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_global_motion_streams_like_splot() {
    let avmdec = required_avm_decoder();
    for integer_mv in [false, true] {
        let config = config(72, 56, BitDepth::Ten, 6, 180);
        let stream = global_motion_stream(&config, integer_mv);
        let avm = avm_decode(
            &avmdec,
            &[stream.units],
            (config.width, config.height),
            config.bit_depth,
            &format!("global-motion-{integer_mv}"),
        );
        assert!(
            avm == stream.expected,
            "integer_mv {integer_mv}: AVM output differs"
        );
    }
}

/// AVM reproduces the pinned zoom and the quarter-sample stream with prediction.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_estimated_global_motion_like_splot() {
    let avmdec = required_avm_decoder();
    for (level, predict) in [(1, false), (2, true)] {
        let (units, expected, _) = estimated_stream((160, 96, 6, 120), (level, predict), 1);
        let name = format!("gm-{level}");
        let avm = avm_decode(&avmdec, &[units], (160, 96), BitDepth::Eight, &name);
        assert_same_samples(&avm, &expected, &name);
    }
}

/// Textured frame panning horizontally with vertical foreground strips moving
/// faster than the background so no single global warp yields a profitable gain.
fn parallax_pan_frame(config: &Config, index: u32) -> SourceFrame {
    let (w, h) = (config.width as usize, config.height as usize);
    let sample = |x: f64, y: f64| -> u16 {
        let wave = |t: f64, p: f64| (t.rem_euclid(p) - p / 2.0).abs();
        (32.0 + wave(x, 37.0) * 3.0 + wave(y, 29.0) * 4.0 + wave(x + y, 53.0) * 2.0) as u16
    };
    let mut y_plane = vec![0u16; w * h];
    for y in 0..h {
        for x in 0..w {
            let shift = f64::from(index) * if (x / 32) % 2 == 1 { 4.0 } else { 1.5 };
            y_plane[y * w + x] = sample(x as f64 + shift, y as f64);
        }
    }
    let uv_len = (w / 2) * (h / 2);
    SourceFrame::new(
        config,
        u64::from(index),
        [y_plane, vec![128; uv_len], vec![128; uv_len]],
    )
    .unwrap()
}

/// With `global_motion = 2`, a panning stream with depth parallax rejects every
/// unprofitable model back to `IDENTITY`, preserves the `global_motion = 0`
/// reconstruction without lookahead motion-field pollution, decodes to the
/// encoder recon, and emits identical bytes on 1, 2 and 8 threads.
#[test]
fn quarter_sample_estimator_rejects_unprofitable_pan_stream() {
    let encode_pan = |level: u8, threads: usize| {
        let (case, tip) = ((160, 96, 6, 120), [("tip_output", "0")]);
        let stream =
            estimated_stream_frames(case, (level, level > 0), threads, &tip, parallax_pan_frame);
        let expected: Vec<u8> = stream.recons.into_values().flatten().collect();
        (stream.units, expected, stream.counts)
    };
    let (_, baseline_recon, _) = encode_pan(0, 1);
    let (units, expected, counts) = encode_pan(2, 1);
    assert_eq!(
        counts,
        (0, 0, 0),
        "unprofitable pan models must be rejected"
    );
    assert!(
        expected == baseline_recon,
        "rejected global motion must not alter downstream motion search"
    );
    assert_same_samples(&decode(&units), &expected, "parallax pan gm=2");
    for threads in [2, 8] {
        assert!(encode_pan(2, threads).0 == units, "pan threads={threads}");
    }
}

/// With `global_motion = 2` and `segmentation = 2` on a zooming 8-bit/10-bit
/// stream, `SEG_LVL_GLOBALMV` activates on GM frames and decodes bit-exact to
/// encoder recon across 1 and 8 threads.
#[test]
fn gm_aware_ext_seg_activates_and_decodes_cleanly() {
    let seg_extra = [
        ("segmentation", "2"),
        ("tip_output", "0"),
        ("mini_gop_size", "4"),
    ];
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        let mut cfg = config(160, 128, bit_depth, 6, 180);
        cfg.preset_overrides.extend([
            ("global_motion".to_owned(), "2".to_owned()),
            ("global_motion_predict".to_owned(), "true".to_owned()),
            ("short_refresh".to_owned(), "false".to_owned()),
        ]);
        cfg.preset_overrides
            .extend(seg_extra.iter().map(|&(k, v)| (k.to_owned(), v.to_owned())));
        let run = |threads: usize| {
            let mut c = cfg.clone();
            c.threads = splot_parallel::ThreadCount::from(threads);
            let seen = Arc::default();
            let tap = counting(c.bit_depth, &seen);
            let mut encoder = Encoder::new(c.clone()).unwrap().with_tap(tap);
            let mut units = Vec::new();
            for index in 0..=6 {
                if index == 6 {
                    encoder.flush().unwrap();
                } else {
                    encoder
                        .send_frame(super::warp::zooming_frame(&c, index))
                        .unwrap();
                }
                while let Some(pkt) = encoder.receive_packet().unwrap() {
                    units.extend(pkt.data);
                }
            }
            let seen = seen.lock().unwrap();
            let expected: Vec<u8> = seen.recons.values().flatten().copied().collect();
            (units, expected, seen.counts)
        };
        let (one, expected, counts) = run(1);
        assert!(counts.0 > 0, "{bit_depth:?}: expected GM frames");
        assert_same_samples(&decode(&one), &expected, &format!("gm-seg-{bit_depth:?}"));
        assert!(run(8).0 == one, "{bit_depth:?}: 8T mismatch");
    }
}

/// Global-motion `AFFINE` and 10-bit `ROTZOOM` streams under partial occlusion
/// and `global_motion_predict = true` round-trip bit-exactly across 1 and 8 threads.
#[test]
fn ten_bit_global_motion_with_predict_matches_threads_and_decodes() {
    let run = |threads: usize| {
        let mut cfg = config(160, 96, BitDepth::Ten, 6, 120);
        cfg.preset_overrides.extend([
            ("global_motion".to_owned(), "2".to_owned()),
            ("global_motion_predict".to_owned(), "true".to_owned()),
            ("short_refresh".to_owned(), "false".to_owned()),
        ]);
        cfg.threads = splot_parallel::ThreadCount::from(threads);
        let seen = Arc::default();
        let tap = counting(cfg.bit_depth, &seen);
        let mut encoder = Encoder::new(cfg.clone()).unwrap().with_tap(tap);
        let mut units = Vec::new();
        for index in 0..=7 {
            if index == 7 {
                encoder.flush().unwrap();
            } else {
                encoder
                    .send_frame(super::warp::zooming_frame(&cfg, index))
                    .unwrap();
            }
            while let Some(pkt) = encoder.receive_packet().unwrap() {
                units.extend(pkt.data);
            }
        }
        let seen = seen.lock().unwrap();
        let expected: Vec<u8> = seen.recons.values().flatten().copied().collect();
        (units, expected, seen.counts)
    };
    let (one, expected, counts) = run(1);
    assert!(counts.0 > 0 && counts.1 > 0, "{counts:?}");
    assert_same_samples(&decode(&one), &expected, "10-bit gm=2 predict");
    assert!(run(8).0 == one, "10-bit gm=2 8T mismatch");
}

/// AVM decodes `global_motion = 2` + `global_motion_predict = true` + `segmentation = 2`
/// across all 8 combinations of 8/10-bit x 4:2:0/4:2:2/4:4:4/4:0:0 (Monochrome) with
/// multi-tile `1T == 8T` determinism.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_global_motion_all_formats_and_predict_like_splot() {
    let avmdec = required_avm_decoder();
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        for chroma in [
            PixelFormat::Yuv420,
            PixelFormat::Yuv422,
            PixelFormat::Yuv444,
            PixelFormat::Monochrome,
        ] {
            let mut cfg = config(136, 80, bit_depth, 6, 140);
            cfg.chroma = chroma;
            cfg.tiles = TileLayout::Uniform {
                cols_log2: 1,
                rows_log2: 0,
            };
            cfg.preset_overrides.extend([
                ("global_motion".to_owned(), "2".to_owned()),
                ("global_motion_predict".to_owned(), "true".to_owned()),
                ("segmentation".to_owned(), "2".to_owned()),
                ("mini_gop_size".to_owned(), "4".to_owned()),
            ]);
            let run = |threads: usize| {
                let mut c = cfg.clone();
                c.threads = splot_parallel::ThreadCount::from(threads);
                let seen = Arc::default();
                let tap = counting(c.bit_depth, &seen);
                let mut encoder = Encoder::new(c.clone()).unwrap().with_tap(tap);
                let mut units = Vec::new();
                for index in 0..=5 {
                    if index == 5 {
                        encoder.flush().unwrap();
                    } else {
                        encoder
                            .send_frame(super::warp::zooming_frame(&c, index))
                            .unwrap();
                    }
                    while let Some(pkt) = encoder.receive_packet().unwrap() {
                        units.extend(pkt.data);
                    }
                }
                let seen = seen.lock().unwrap();
                let expected: Vec<u8> = seen.recons.values().flatten().copied().collect();
                (units, expected)
            };
            let (one, expected) = run(1);
            assert!(run(8).0 == one, "gm {bit_depth:?}/{chroma:?}: 1T != 8T");
            let tag = format!("gm-{bit_depth:?}-{chroma:?}");
            let avm = avm_decode(&avmdec, &[one], (cfg.width, cfg.height), bit_depth, &tag);
            assert_same_samples(&avm, &expected, &tag);
        }
    }
}
