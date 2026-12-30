// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use splot_recon::BitDepth;

use super::*;
use crate::config::{Config, RateControlMode, TileLayout};
use crate::encoder::Encoder;
use crate::frame::SourceFrame;
use crate::lookahead::tests::frame;
use crate::preset::Preset;
use crate::test_support::{
    assert_same_samples, avm_decode, decode, each_case, recon_bytes, required_avm_decoder,
    tool_overrides,
};

fn plan(frame_index: u64, frame_type: FrameType, offset: i16) -> FramePlanInfo {
    FramePlanInfo {
        frame_index,
        display_index: frame_index,
        frame_type,
        layer: 0,
        complexity: 50_000,
        min_complexity: 1_000,
        intra_complexity: 50_000,
        qindex_offset: offset,
        bit_depth: BitDepth::Eight,
        is_screen: false,
        repeated_rows: false,
        group_end: u64::MAX,
        window_extent: StreamExtent::Unknown,
        conserved_budget: None,
        scene_cut: false,
        queue_boundary: false,
    }
}

/// A key ahead in the window costs the frames before it only the window's share
/// of its group. With a first pass each frame has a budget of its own.
#[test]
fn a_key_ahead_shares_its_cost_with_its_group() {
    let base = |group_end, first_pass: &[u64]| {
        let mut vbr = Vbr::new(200, (30, 1)).unwrap().with_first_pass(first_pass);
        let mut window: Vec<_> = (0..16).map(|i| plan(i, FrameType::Inter, 0)).collect();
        window[8] = FramePlanInfo {
            complexity: 400_000,
            group_end,
            ..plan(8, FrameType::Key, 0)
        };
        vbr.plan_window(&window);
        vbr.base
    };
    assert!(base(128, &[]) < base(16, &[]));
    assert_eq!(base(128, &[1; 16]), base(128, &[]));
    let mut key_weighted = [1u64; 16];
    key_weighted[8] = 20;
    assert_eq!(base(128, &key_weighted), base(16, &key_weighted));
}

#[test]
fn crf_adds_the_offset_and_clamps() {
    let mut crf = Crf { crf: 30 };
    assert_eq!(crf.frame_qp(&plan(0, FrameType::Inter, -20)), 100);
    assert_eq!(crf.frame_qp(&plan(0, FrameType::Inter, 200)), 255);
    assert_eq!(Crf { crf: 1 }.frame_qp(&plan(0, FrameType::Key, -20)), 1);
    let ten = FramePlanInfo {
        bit_depth: BitDepth::Ten,
        ..plan(0, FrameType::Inter, -20)
    };
    assert_eq!(crf.frame_qp(&ten), 148);
    assert_eq!(Crf { crf: Crf::MAX }.base_qindex(BitDepth::Ten), 300);
    assert_eq!(
        crf.frame_qp(&FramePlanInfo {
            qindex_offset: 200,
            ..ten
        }),
        303
    );
}

/// The base qindex is that of the window, also when the offset of a frame
/// takes its qindex to a bound.
#[test]
fn bitrate_controllers_report_the_base_without_frame_offsets() {
    let vbr = Vbr::new(100_000, (30, 1)).unwrap();
    let cbr = Cbr::new(100_000, (500, 250), (30, 1)).unwrap();
    for mut control in [Box::new(vbr) as Box<dyn RateController>, Box::new(cbr)] {
        assert_eq!(control.window_base_qindex(), None);
        let window = [0, -250].map(|offset| plan(0, FrameType::Inter, offset));
        control.plan_window(&window);
        let base = control.window_base_qindex();
        assert_eq!(base, Some(control.frame_qp(&window[0])));
        assert_eq!(control.frame_qp(&window[1]), 1);
        assert_eq!(control.window_base_qindex(), base);
    }
    assert_eq!(ConstantQp { qp: 80 }.window_base_qindex(), None);
}

#[test]
fn bitrate_plans_keep_the_same_relative_step_at_both_depths() {
    for (kind, layer) in [
        (FrameType::Key, 0),
        (FrameType::Inter, 0),
        (FrameType::Inter, 1),
        (FrameType::Inter, 3),
    ] {
        for (is_screen, kbps) in [(false, 6), (true, 3)] {
            let [eight, ten] = [BitDepth::Eight, BitDepth::Ten].map(|bit_depth| {
                let frame = FramePlanInfo {
                    layer,
                    bit_depth,
                    is_screen,
                    ..plan(0, kind, 0)
                };
                let mut vbr = Vbr::new(kbps, (30, 1)).unwrap();
                vbr.plan_window(&[frame]);
                let first = vbr.frame_qp(&frame);
                vbr.update(&stats(0, first, u64::from(kbps) * 1000 / 30));
                let next = FramePlanInfo {
                    frame_index: 1,
                    display_index: 1,
                    ..frame
                };
                vbr.plan_window(&[next]);
                [first, vbr.frame_qp(&next)]
            });
            assert_eq!(
                ten,
                eight.map(|q| q + 48),
                "{kind:?} layer {layer} screen {is_screen}"
            );
        }
    }
}

#[test]
fn short_cbr_stream_spends_credit_after_motion_slows() {
    let mut cbr = Cbr::new(200, (1000, 500), (30, 1)).unwrap();
    let bits = simulate(&mut cbr, 4, |i| FramePlanInfo {
        complexity: if i < 4 { 50_000 } else { 30_000 },
        ..plan(i, FrameType::Inter, 0)
    });
    let target = 16 * (200_000 / 30);
    let actual = bits.iter().sum::<u64>();
    assert!(actual.abs_diff(target) * 20 < target, "{bits:?}");
}

#[test]
fn short_cbr_stream_keeps_spending_after_an_expensive_key() {
    let frame_bits = 200_000 / 30;
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        let mut cbr = Cbr::new(200, (1000, 500), (30, 1)).unwrap();
        let k = 24 << (bit_depth.bits() - 8);
        let mut spent = 0u64;
        for (start, count) in [(0, 1), (1, 16), (17, 16), (33, 16)] {
            let end = (start + 24).min(49);
            let frames: Vec<_> = (start..end)
                .map(|i| {
                    let mut frame = if i == 0 {
                        plan(i, FrameType::Key, -20)
                    } else {
                        plan(i, FrameType::Inter, 0)
                    };
                    if i == 0 {
                        frame.complexity *= 9;
                    }
                    frame.bit_depth = bit_depth;
                    frame.group_end = 49;
                    frame
                })
                .collect();
            cbr.plan_window(&frames);
            for f in &frames[..count] {
                let qp = cbr.frame_qp(f);
                let bits = if f.frame_index == 0 {
                    13 * frame_bits
                } else {
                    k * f.complexity / step(qp, bit_depth)
                };
                cbr.update(&stats(f.frame_index, qp, bits));
                spent += bits;
            }
        }
        let target = 49 * frame_bits;
        assert!(
            spent.abs_diff(target) * 20 < target,
            "{bit_depth:?} {spent}"
        );
    }
}

/// With almost no budget even the frames with a negative offset reach MaxQ.
#[test]
fn a_negative_offset_does_not_keep_a_frame_below_the_maximum() {
    for is_screen in [false, true] {
        let mut vbr = Vbr::new(1, (30, 1)).unwrap();
        let mut window = [plan(0, FrameType::Inter, 0), plan(1, FrameType::Inter, -38)];
        for info in &mut window {
            (info.is_screen, info.complexity) = (is_screen, 50_000_000);
        }
        vbr.plan_window(&window);
        assert_eq!(window.map(|info| vbr.frame_qp(&info)), [255; 2]);
    }
}

#[test]
fn cbr_spreads_opening_debt_only_while_the_stream_continues() {
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        let q = |bits, group_end| {
            let mut cbr = Cbr::new(60, (1000, 500), (30, 1)).unwrap();
            let key = FramePlanInfo {
                bit_depth,
                ..plan(0, FrameType::Key, 0)
            };
            cbr.plan_window(&[key]);
            let qp = cbr.frame_qp(&key);
            cbr.update(&stats(0, qp, bits));
            let frames: Vec<_> = (1..=24)
                .map(|i| FramePlanInfo {
                    bit_depth,
                    group_end,
                    complexity: 90_000,
                    ..plan(i, FrameType::Inter, 0)
                })
                .collect();
            cbr.plan_window(&frames);
            cbr.frame_qp(&frames[0])
        };
        assert_eq!(q(2_000, 25), q(2_000, u64::MAX));
        let spread = q(10_000, u64::MAX);
        assert!(q(2_000, 33) < spread && spread < q(10_000, 25));
        assert_eq!(q(10_000, 32), q(10_000, 25));
        assert_eq!(q(10_000, 33), spread);
    }
}

#[test]
fn a_base_only_plan_leaves_more_for_inter_frames() {
    let qp = |end, complexity, second, layer| {
        let mut frames: Vec<_> = (0..8)
            .map(|i| FramePlanInfo {
                bit_depth: BitDepth::Ten,
                group_end: end,
                ..plan(i, FrameType::Inter, 0)
            })
            .collect();
        frames[0].frame_type = FrameType::Key;
        frames[0].complexity = complexity;
        frames[0].qindex_offset = -20;
        frames[1].layer = layer;
        frames[7].frame_type = second;
        frames[7].group_end = 64;
        let mut vbr = Vbr::new(60, (30, 1)).unwrap();
        vbr.plan_window(&frames);
        vbr.frame_qp(&frames[0])
    };
    let inter = FrameType::Inter;
    assert!(qp(64, 150_000, inter, 0) > qp(64, 150_000, inter, 1));
    for cost in [10_000, 400_000, u64::MAX] {
        assert_eq!(qp(64, cost, inter, 0), qp(8, cost, inter, 0));
    }
    let key = FrameType::Key;
    assert_eq!(qp(64, 150_000, key, 1), qp(8, 150_000, key, 1));
}

/// A closing plan always adjusts, another one only to an anchor that takes the room
/// of the frames after it.
#[test]
fn a_closing_plan_adjusts_to_the_actual_size_of_the_anchor() {
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        let next = |group_end, bits| {
            let mut cbr = Cbr::new(60, (1000, 500), (30, 1)).unwrap();
            let frames: Vec<_> = (17..=32)
                .map(|i| FramePlanInfo {
                    bit_depth,
                    group_end,
                    layer: u8::from(i != 17),
                    ..plan(i, FrameType::Inter, 0)
                })
                .collect();
            cbr.plan_window(&frames);
            let qp = cbr.frame_qp(&frames[0]);
            cbr.update(&stats(17, qp, bits));
            cbr.frame_qp(&frames[1])
        };
        let open = next(u64::MAX, 1_000);
        assert_eq!(open, next(u64::MAX, 4_000));
        assert!(open < next(u64::MAX, 20_000));
        assert!(next(33, 1_000) < next(33, 4_000));
        assert!(next(33, 4_000) < next(33, 20_000));
    }
}

#[test]
fn an_active_hidden_anchor_keeps_room_after_the_key() {
    let key = plan(0, FrameType::Key, 0);
    let anchor = FramePlanInfo {
        display_index: 16,
        ..plan(1, FrameType::Inter, 0)
    };
    let mut cbr = Cbr::new(50, (1000, 500), (30, 1)).unwrap();
    cbr.plan_window(&[key, anchor]);
    let room = cbr.frame_limit(&key).unwrap();
    assert_eq!(room, 25_000 - 50_000 / 30);
    assert!(25_000 - room + 50_000 / 30 >= 1_784);
    assert_eq!(cbr.frame_limit(&anchor), None);

    let mut bundled = [anchor; 6];
    bundled[0] = key;
    for (i, frame) in bundled[1..].iter_mut().enumerate() {
        frame.frame_index = i as u64 + 1;
        frame.display_index = 16 >> i;
    }
    let mut tiny = Cbr::new(11, (1000, 500), (30_000, 1001)).unwrap();
    tiny.plan_window(&bundled);
    assert!(5_500 - tiny.frame_limit(&key).unwrap() + 367 >= 856);

    let mut small = Cbr::new(50, (1000, 20), (30, 1)).unwrap();
    small.plan_window(&[key, anchor]);
    assert_eq!(small.frame_limit(&key), Some(500));

    let mut empty = Cbr::new(50, (1000, 0), (30, 1)).unwrap();
    empty.plan_window(&[key, anchor]);
    assert_eq!(empty.frame_limit(&key), Some(1));

    let mut still = anchor;
    still.complexity = still.min_complexity;
    for next in [still, plan(1, FrameType::Inter, 0)] {
        cbr.plan_window(&[key, next]);
        assert_eq!(cbr.frame_limit(&key), None);
    }
    let screen = FramePlanInfo {
        is_screen: true,
        ..key
    };
    cbr.plan_window(&[screen, anchor]);
    assert_eq!(cbr.frame_limit(&screen), None);
}

#[test]
fn short_cbr_credit_yields_to_a_burst_of_motion() {
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        let mut cbr = Cbr::new(200, (500, 250), (30, 1)).unwrap();
        let key = FramePlanInfo {
            bit_depth,
            complexity: 200_000,
            ..plan(0, FrameType::Key, 0)
        };
        cbr.plan_window(&[key]);
        let qp = cbr.frame_qp(&key);
        cbr.update(&stats(0, qp, 6_000));
        for i in 1..=3 {
            cbr.update_repeat(48, i);
        }
        let next = |complexity| {
            let frame = FramePlanInfo {
                bit_depth,
                complexity,
                group_end: 5,
                ..plan(4, FrameType::Inter, 0)
            };
            let mut probe = cbr.clone();
            probe.plan_window(&[frame]);
            probe.frame_qp(&frame)
        };
        assert!(next(10_000) < qp);
        assert!(next(2_000_000) > qp);
        assert_eq!(next(u64::MAX), max_qindex(bit_depth));
    }
}

#[test]
fn cbr_stays_on_budget_when_a_key_follows_a_burst_of_motion() {
    let mut config = Config::new(192, 128);
    config.threads = splot_parallel::ThreadCount::from(1usize);
    config.preset = Preset::new(6).unwrap();
    config.keyint = core::num::NonZeroU32::new(32).unwrap();
    config.frame_count_hint = Some(49);
    config.rate_control = RateControlMode::Cbr {
        bitrate_kbps: 260,
        buffer_ms: 2000,
        initial_ms: 1000,
    };
    let frames = (0..49u64).map(|i| {
        let shift = i.saturating_sub(15) * 3;
        let mut y = Vec::with_capacity(192 * 128);
        for v in 0..128 {
            for u in shift..shift + 192 {
                let tile = (u / 12 * 5 + v / 9 * 3) % 7 * 17;
                let mut noise = (u * 73_471 + v * 14_599) ^ (u / 3 * v * 3121);
                if i >= 16 {
                    noise ^= i * ((u + 1) * 143 + v * 1177);
                }
                y.push((30 + tile + ((noise >> 6) & 63)) as u16);
            }
        }
        let uv = vec![128; 96 * 64];
        SourceFrame::new(&config, i, [y, uv.clone(), uv]).unwrap()
    });
    let units = crate::test_support::encode_units(&config, frames);
    assert_eq!(units.len(), 49);
    assert!(underflows(&units, 260, (2000, 1000)).is_empty());
    let bits = stream_bits(&units);
    let target = 260_000 * 49 / 30;
    assert!(bits.abs_diff(target) * 10 < target, "{bits} bits");
}

#[test]
fn the_first_inter_projection_leaves_the_initial_buffer_deficit_alone() {
    let mut cbr = Cbr::new(60, (1000, 250), (30, 1)).unwrap();
    let key = plan(0, FrameType::Key, 0);
    cbr.plan_window(&[key]);
    let qp = cbr.frame_qp(&key);
    cbr.update(&stats(0, qp, 8_000));
    let projected = |complexity, layer, bit_depth| {
        let anchor = FramePlanInfo {
            complexity,
            bit_depth,
            ..plan(1, FrameType::Inter, 0)
        };
        let next = FramePlanInfo {
            frame_index: 2,
            display_index: 2,
            layer,
            ..anchor
        };
        let mut frames: Vec<_> = (1..=24)
            .map(|i| FramePlanInfo {
                layer: 1,
                ..plan(i, FrameType::Inter, 0)
            })
            .collect();
        frames[0] = anchor;
        frames[1] = next;
        cbr.vbr.window_drift(&frames, false)
    };
    assert_eq!(projected(25_000, 1, BitDepth::Eight), 21_000);
    assert_eq!(projected(25_000, 0, BitDepth::Eight), 19_000);
    assert_eq!(projected(25_000, 0, BitDepth::Ten), 18_000);
    assert_eq!(projected(u64::MAX, 0, BitDepth::Eight), 18_000);
    assert_eq!(cbr.vbr.drift, 21_000);
}

#[test]
fn inter_windows_limit_refinement_as_credit_grows() {
    let mut vbr = Vbr::new(60, (30, 1)).unwrap();
    let first = plan(0, FrameType::Key, 0);
    vbr.plan_window(&[first]);
    let key = vbr.frame_qp(&first);
    vbr.update(&stats(0, key, 2_000));
    let quiet = |kind, repeats| {
        let mut controller = vbr.clone();
        for i in 1..=repeats {
            controller.update_repeat(0, i);
        }
        let frame = FramePlanInfo {
            complexity: 1_000,
            ..plan(repeats + 1, kind, 0)
        };
        controller.plan_window(&[frame]);
        controller.frame_qp(&frame)
    };
    assert_eq!(quiet(FrameType::Inter, 0), key - 12);
    assert_eq!(quiet(FrameType::Inter, 4), key - 18);
    assert_eq!(quiet(FrameType::Inter, 8), key - 24);
    assert_eq!(quiet(FrameType::Inter, 20), key - 24);
    assert!(quiet(FrameType::Key, 0) < key - 12);
}

/// A coder whose frames cost `k * complexity / step` bits, with `k` far from
/// the initial model: the controllers meet the target within a few windows.
#[test]
fn bitrate_controllers_meet_a_simulated_target() {
    for (cbr, flat) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut control = if cbr {
            Box::new(Cbr::new(200, (500, 250), (30, 1)).unwrap()) as Box<dyn RateController>
        } else {
            Box::new(Vbr::new(200, (30, 1)).unwrap())
        };
        let sizes = simulate(control.as_mut(), 10, |index| {
            if flat {
                return FramePlanInfo {
                    min_complexity: 30_000,
                    ..plan(index, FrameType::Inter, 0)
                };
            }
            let kind = if index % 20 == 0 {
                FrameType::Key
            } else {
                FrameType::Inter
            };
            plan(index, kind, -4 * (index % 4) as i16)
        });
        let (total, largest) = (sizes.iter().sum::<u64>(), sizes.iter().max());
        let target = 200_000 * 40 / 30;
        assert!(
            total.abs_diff(target) * 20 < target,
            "cbr {cbr}, flat {flat}, {total} vs {target}"
        );
        if cbr {
            assert!(
                largest < Some(&(200 * 500 / 2 + 200_000 / 30)),
                "{largest:?}"
            );
        }
    }
}

/// A coded stream: its temporal units, the encoder reconstruction in display
/// order, each packet's frame type, the stats of each coded frame, and the
/// codings past the first of a frame.
struct Stream {
    units: Vec<Vec<u8>>,
    expected: Vec<u8>,
    types: Vec<FrameType>,
    stats: Vec<FrameStats>,
    recodes: usize,
}

fn stream_bits(units: &[Vec<u8>]) -> u64 {
    units.iter().map(|unit| unit.len() as u64 * 8).sum()
}

impl Stream {
    fn kbps(&self) -> u64 {
        stream_bits(&self.units) * 30 / self.units.len() as u64 / 1000
    }
}

const SIZE: (u32, u32) = (48, 32);
const FRAMES: u64 = 30;

/// Thirty frames of a texture panning by two samples a frame, with a new
/// texture from frame 17, coded at preset 9 (mini-GOPs of 2) with its
/// [`tool_overrides`]; the first frame is black when `black_first` is set.
fn encode(rate_control: RateControlMode, black_first: bool) -> Stream {
    encode_overriding(rate_control, black_first, &[])
}

/// [`encode`] with the preset fields `overrides`.
fn encode_overriding(
    rate_control: RateControlMode,
    black_first: bool,
    overrides: &[(&str, &str)],
) -> Stream {
    let mut config = Config::new(SIZE.0, SIZE.1);
    config.preset = Preset::new(9).unwrap();
    config.rate_control = rate_control;
    config.preset_overrides = tool_overrides(9);
    config.preset_overrides.extend(
        overrides
            .iter()
            .map(|&(name, value)| (name.to_owned(), value.to_owned())),
    );
    encode_config(&config, |config, index| {
        let scene = u32::from(index >= 17);
        let mut source = frame(config, index, 2 * index as usize, scene);
        if black_first && index == 0 {
            let planes = source.samples().map(|plane| vec![16; plane.len()]);
            source = SourceFrame::new(config, 0, planes).unwrap();
        }
        source
    })
}

/// The [`FRAMES`] frames `source` makes, through the [`Encoder`] of `config`.
fn encode_config(config: &Config, source: impl Fn(&Config, u64) -> SourceFrame) -> Stream {
    type Seen = (BTreeMap<u64, Vec<u8>>, usize);
    let seen: Arc<Mutex<Seen>> = Arc::default();
    let (tapped, bit_depth) = (Arc::clone(&seen), config.bit_depth);
    let encoder = Encoder::new(config.clone()).unwrap();
    let mut encoder = encoder.with_tap(Box::new(move |_, _, plan, _, frame| {
        let mut seen = tapped.lock().unwrap();
        seen.0
            .insert(plan.display_index, recon_bytes(frame, bit_depth));
        seen.1 += 1;
    }));
    let mut packets = Vec::new();
    for index in 0..=FRAMES {
        if index == FRAMES {
            encoder.flush().unwrap();
        } else {
            encoder.send_frame(source(config, index)).unwrap();
        }
        while let Some(packet) = encoder.receive_packet().unwrap() {
            packets.push(packet);
        }
    }
    let (recons, codings) = core::mem::take(&mut *seen.lock().unwrap());
    let expected = recons.into_values().flatten().collect();
    let stats: Vec<FrameStats> = packets.iter().flat_map(|p| p.stats.clone()).collect();
    Stream {
        types: packets.iter().map(|packet| packet.frame_type).collect(),
        recodes: codings - stats.len(),
        stats,
        units: packets.into_iter().map(|packet| packet.data).collect(),
        expected,
    }
}

#[test]
fn input_length_guides_the_first_key_without_truncating_the_stream() {
    let mut config = Config::new(96, 64);
    config.bit_depth = BitDepth::Ten;
    config.preset = Preset::new(8).unwrap();
    config.rate_control = RateControlMode::Vbr { bitrate_kbps: 60 };
    config.content_class = crate::config::ContentClass::Natural;
    config.scene_cut = false;
    let source = |c: &Config, i: u64| {
        let picture = frame(c, i, 2 * i as usize, 0);
        if i == 21 {
            picture.with_key_frame()
        } else {
            picture
        }
    };
    let stream = encode_config(&config, source);
    let first = stream.stats[0].qp;
    let queued = |n| {
        let mut queued = Encoder::new(config.clone()).unwrap();
        for i in 0..n {
            queued.send_frame(source(&config, i)).unwrap();
        }
        queued.flush().unwrap();
        queued.receive_packet().unwrap().unwrap().stats[0].qp
    };
    assert_eq!(queued(FRAMES), first);
    assert!(queued(8) > first);
    config.frame_count_hint = Some(8);
    let short = encode_config(&config, source);
    assert_eq!(short.units.len(), FRAMES as usize);
}

/// `key_qindex_boost` lowers the key frames' qindex in CRF mode by its
/// cell and leaves the other frames and constant-qp streams as they are.
#[test]
fn key_qindex_boost_lowers_only_key_frames_in_crf() {
    let boost = [("key_qindex_boost", "6,0,0,0")];
    let crf = RateControlMode::Crf { crf: 30 };
    let (plain, boosted) = (encode(crf, false), encode_overriding(crf, false, &boost));
    let qps = |stream: &Stream| stream.stats.iter().map(|s| s.qp).collect::<Vec<_>>();
    let (plain_qps, boosted_qps) = (qps(&plain), qps(&boosted));
    assert_eq!(plain_qps.len(), boosted_qps.len());
    for (index, (&p, &b)) in plain_qps.iter().zip(&boosted_qps).enumerate() {
        let key = plain.types[index] == FrameType::Key;
        assert_eq!(
            b + if key { 6 } else { 0 },
            p,
            "frame {index}: {plain_qps:?} {boosted_qps:?}"
        );
    }
    assert_same_samples(
        &decode(&boosted.units.concat()),
        &boosted.expected,
        "boosted",
    );
    let flat = RateControlMode::ConstantQp { qp: 120 };
    assert_eq!(
        encode(flat, false).units,
        encode_overriding(flat, false, &boost).units
    );
}

fn cases() -> [RateControlMode; 3] {
    [
        RateControlMode::Crf { crf: 30 },
        RateControlMode::Vbr { bitrate_kbps: 60 },
        RateControlMode::Cbr {
            bitrate_kbps: 60,
            buffer_ms: 1000,
            initial_ms: 500,
        },
    ]
}

/// VBR and CBR land within 15% of the target, CRF spends fewer bits as the
/// rate factor rises, and every stream decodes to the encoder recon with a
/// key frame at the scene cut.
#[test]
fn rate_controlled_streams_meet_targets_and_decode_to_the_recon() {
    let mut crf_kbps = Vec::new();
    for mode in cases() {
        let stream = encode(mode, false);
        if matches!(mode, RateControlMode::Crf { .. }) {
            crf_kbps.push(stream.kbps());
        }
        assert_same_samples(
            &decode(&stream.units.concat()),
            &stream.expected,
            &format!("{mode:?}"),
        );
        let keys: Vec<usize> = (0..stream.types.len())
            .filter(|&i| stream.types[i] == FrameType::Key)
            .collect();
        assert_eq!(keys, [0, 17], "{mode:?}");
        let qps: std::collections::BTreeSet<u16> = stream.stats.iter().map(|s| s.qp).collect();
        assert!(qps.len() > 1, "{mode:?}: one qindex {qps:?}");
        if let RateControlMode::Vbr { bitrate_kbps } | RateControlMode::Cbr { bitrate_kbps, .. } =
            mode
        {
            let target = u64::from(bitrate_kbps);
            assert!(
                stream.kbps().abs_diff(target) * 100 <= target * 15,
                "{mode:?}: {} kbps",
                stream.kbps()
            );
        }
    }
    let kbps = [20, 40].map(|crf| encode(RateControlMode::Crf { crf }, false).kbps());
    assert!(
        kbps[0] > crf_kbps[0] && crf_kbps[0] > kbps[1],
        "{kbps:?} {crf_kbps:?}"
    );
}

/// CRF, VBR, capped CRF with a cap that codes frames again, and CBR with a
/// 250 ms buffer: streams of 24 panning frames in two tiles are the same
/// bytes at 1, 2 and 8 threads.
#[test]
fn rate_controlled_streams_do_not_depend_on_the_thread_count() {
    let small_cbr = RateControlMode::Cbr {
        bitrate_kbps: 150,
        buffer_ms: 250,
        initial_ms: 125,
    };
    let modes = [
        (cases()[0], BitDepth::Eight),
        (cases()[1], BitDepth::Eight),
        (capped(30, 100, (500, 250)), BitDepth::Eight),
        (small_cbr, BitDepth::Eight),
        (cases()[1], BitDepth::Ten),
        (small_cbr, BitDepth::Ten),
    ];
    let mut streams = Vec::new();
    for (mode, bit_depth) in modes {
        let stream = |threads: usize| {
            let mut config = Config::new(144, 32);
            config.preset = Preset::new(9).unwrap();
            config.rate_control = mode;
            config.bit_depth = bit_depth;
            config.tiles = TileLayout::Uniform {
                cols_log2: 1,
                rows_log2: 0,
            };
            config.threads = splot_parallel::ThreadCount::from(threads);
            let mut encoder = Encoder::new(config.clone()).unwrap();
            let mut bytes = Vec::new();
            for index in 0..24 {
                let source = frame(&config, index, 2 * index as usize, u32::from(index >= 17));
                encoder.send_frame(source).unwrap();
                while let Some(packet) = encoder.receive_packet().unwrap() {
                    bytes.extend(packet.data);
                }
            }
            encoder.flush().unwrap();
            while let Some(packet) = encoder.receive_packet().unwrap() {
                bytes.extend(packet.data);
            }
            bytes
        };
        let one = stream(1);
        assert!(!one.is_empty());
        for threads in [2, 8] {
            assert!(
                stream(threads) == one,
                "{mode:?} {bit_depth:?} at {threads}"
            );
        }
        streams.push(one);
    }
    assert!(streams[2] != streams[0], "the cap does not bind");
}

/// VBR meets its targets within 3% over 60 frames of a pan, key frames every
/// 30: with the full lookahead analysis (preset 9), and with the fast one
/// (preset 10) at half and, from 352x288, at quarter scale.
#[test]
fn vbr_meets_targets_within_three_percent() {
    let small = (96, 64);
    let cases = [
        (9, small, 40),
        (9, small, 100),
        (9, small, 250),
        (10, small, 40),
        (10, small, 250),
        (10, (352, 288), 400),
    ];
    each_case(cases, |(preset, (width, height), target)| {
        let mut config = Config::new(width, height);
        config.preset = Preset::new(preset).unwrap();
        config.rate_control = RateControlMode::Vbr {
            bitrate_kbps: target,
        };
        config.keyint = core::num::NonZeroU32::new(30).unwrap();
        let mut encoder = Encoder::new(config.clone()).unwrap();
        let mut bits = 0;
        for index in 0..=60u64 {
            if index == 60 {
                encoder.flush().unwrap();
            } else {
                encoder
                    .send_frame(frame(&config, index, 2 * index as usize, 0))
                    .unwrap();
            }
            while let Some(packet) = encoder.receive_packet().unwrap() {
                bits += packet.data.len() as u64 * 8;
            }
        }
        let budget = u64::from(target) * 2000;
        assert!(
            bits.abs_diff(budget) * 100 <= budget * 3,
            "preset {preset}, {width}x{height}, {target}: {bits} bits"
        );
    });
}

/// AVM decodes the rate-controlled streams to the encoder recon.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_rate_controlled_streams_like_splot() {
    let avmdec = required_avm_decoder();
    let small_cbr = RateControlMode::Cbr {
        bitrate_kbps: 60,
        buffer_ms: 250,
        initial_ms: 125,
    };
    let modes = cases()
        .into_iter()
        .chain([capped(20, 40, (500, 250)), small_cbr]);
    for (index, mode) in modes.enumerate() {
        let stream = encode(mode, false);
        let name = format!("rc{index}");
        let avm = avm_decode(&avmdec, &stream.units, SIZE, BitDepth::Eight, &name);
        assert!(avm == stream.expected, "{mode:?}: AVM output differs");
    }
}

fn stats(frame_index: u64, qp: u16, bits: u64) -> FrameStats {
    FrameStats {
        frame_index,
        display_index: frame_index,
        pts: frame_index,
        qp,
        bits,
        xpsnr_y: 0.0,
        xpsnr_u: 0.0,
        xpsnr_v: 0.0,
        psnr_y: 0.0,
        psnr_u: 0.0,
        psnr_v: 0.0,
    }
}

/// Codes `windows` windows of four frames, `frame(index)` each, through a
/// simulated coder whose key frames cost `120 * complexity / step` bits and
/// inter frames `20 * complexity / step`.
fn simulate(
    control: &mut dyn RateController,
    windows: u64,
    frame: impl Fn(u64) -> FramePlanInfo,
) -> Vec<u64> {
    let mut sizes = Vec::new();
    for window in 0..windows {
        let frames: Vec<FramePlanInfo> = (0..4).map(|i| frame(window * 4 + i)).collect();
        control.plan_window(&frames);
        for info in &frames {
            let qp = control.frame_qp(info);
            let k = if info.frame_type == FrameType::Key {
                120
            } else {
                20
            };
            let bits = k * info.complexity / step(qp, info.bit_depth);
            control.update(&stats(info.frame_index, qp, bits));
            sizes.push(bits);
        }
    }
    sizes
}

/// Ten seconds of static content underspend; the complex content after them
/// keeps CBR inside its buffer, and both modes spend at most their bounded
/// credit in the first second and the target, within 5%, after it.
#[test]
fn static_content_banks_no_unbounded_credit() {
    let frame = |index| FramePlanInfo {
        complexity: if index < 300 { 500 } else { 1_000_000 },
        ..plan(index, FrameType::Inter, 0)
    };
    let frame_bits = 200_000 / 30;
    let buffer = 200 * 1000;
    let cbr = simulate(
        &mut Cbr::new(200, (1000, 500), (30, 1)).unwrap(),
        100,
        frame,
    );
    let mut level = buffer / 2;
    for (index, &bits) in cbr.iter().enumerate() {
        level = (level + bits).saturating_sub(frame_bits);
        assert!(
            bits <= buffer && level <= buffer,
            "frame {index}: {bits} bits, level {level}"
        );
    }
    let vbr = simulate(&mut Vbr::new(200, (30, 1)).unwrap(), 100, frame);
    for (sizes, credit) in [(cbr, buffer / 2), (vbr, 8 * frame_bits)] {
        for (second, sizes) in sizes[300..].chunks(30).enumerate() {
            let bits: u64 = sizes.iter().sum();
            let target = frame_bits * sizes.len() as u64;
            let allowed = if second == 0 { credit } else { target / 20 };
            assert!(
                bits.abs_diff(target) <= allowed,
                "second {second}: {bits} vs {target}"
            );
        }
    }
}

/// A page of drawn text stands still for 60 frames. Then each frame has new
/// text in seven of its eleven rows, which no motion search finds. VBR ends
/// within 1% of its target. The still page gets a fine qindex, the new text brings it
/// back in four windows, and then it does not swing.
#[test]
fn new_text_after_a_still_page_does_not_swing() {
    for (tune, coarse) in [(crate::Tune::Psnr, 160), (crate::Tune::Xpsnr, 159)] {
        new_text_after_a_still_page(tune, coarse);
    }
}

fn new_text_after_a_still_page(tune: crate::Tune, coarse: u16) {
    let mut config = Config::new(192, 128);
    config.preset = Preset::new(10).unwrap();
    config.rate_control = RateControlMode::Vbr { bitrate_kbps: 50 };
    config.tune = tune;
    config.keyint = core::num::NonZeroU32::new(240).unwrap();
    let mut encoder = Encoder::new(config.clone()).unwrap();
    let (mut bits, mut qps) = (0, Vec::new());
    for index in 0..=120u64 {
        if index == 120 {
            encoder.flush().unwrap();
        } else {
            let source = frame(&config, index, 0, 0);
            let mut page = source.samples().map(|plane| vec![128; plane.len()]);
            for (at, luma) in page[0].iter_mut().enumerate() {
                let (x, y) = (at % 192, at / 192);
                let rows = if y < 7 * 12 { 11 } else { 0 };
                let y = y + 12 * rows * index.saturating_sub(60) as usize;
                let glyph = ((x / 8 * 37 + y / 12 * 101 + 1) as u32).wrapping_mul(2_654_435_761);
                let dot = glyph >> (4 + (y % 12 / 2 * 3 + x % 8 / 2 * 2) % 24) & 1;
                *luma = if y % 12 < 8 && x % 8 < 6 && dot == 1 {
                    20
                } else {
                    235
                };
            }
            let page = SourceFrame::new(&config, index, page).unwrap();
            encoder.send_frame(page).unwrap();
        }
        while let Some(packet) = encoder.receive_packet().unwrap() {
            bits += packet.data.len() as u64 * 8;
            qps.extend(packet.stats.iter().map(|stats| stats.qp));
        }
    }
    assert!(bits.abs_diff(50 * 4000) <= 50 * 40, "{bits} bits");
    assert!(qps[20] <= 8 && qps[63] >= coarse, "{tune:?}: {qps:?}");
    let falls = qps[60..]
        .windows(2)
        .map(|pair| pair[0].saturating_sub(pair[1]));
    assert!(falls.max() <= Some(16), "{qps:?}");
}

/// The size of a scroll hardly depends on the qindex, and one frame near its
/// end costs `extra` bits more. The last seven frames do not get coarser if a
/// still page of `still` frames has paid for that, or if the stream ends within
/// 2% of its target. Otherwise only the offset of the last four adds 24.
#[test]
fn a_late_debt_does_not_spoil_the_last_frames_of_a_scroll() {
    for (still, extra, rise) in [(60, 14_000, 0), (0, 14_000, 24), (0, 6_000, 0)] {
        let mut vbr = Vbr::new(50, (30, 1)).unwrap();
        let count = still + 200;
        let frame = |index| FramePlanInfo {
            complexity: if index < still { 5_000 } else { 500_000 },
            qindex_offset: if index + 4 < count { -24 } else { 0 },
            is_screen: true,
            ..plan(index, FrameType::Inter, 0)
        };
        let mut qps = Vec::new();
        for index in 0..count {
            let window: Vec<_> = (index..count.min(index + 8)).map(frame).collect();
            vbr.plan_window(&window);
            let qp = vbr.frame_qp(&window[0]);
            let bits = if index < still {
                8
            } else {
                1_550 + 2_000 / step(qp, BitDepth::Eight).isqrt()
            };
            let extra = if index + 12 == count { extra } else { 0 };
            vbr.update(&stats(index, qp, bits + extra));
            qps.push(qp);
        }
        let (full, last) = qps.split_at(qps.len() - 7);
        let limit = full[full.len() - 1] + rise;
        assert!(last.iter().all(|&qp| qp <= limit), "{qps:?}");
    }
}

/// Natural content does not repay the debt of the screen content before it at
/// once: its first window gets most of its budget.
#[test]
fn natural_content_repays_the_debt_of_screen_content_slowly() {
    let qindex = |debt: u64| {
        let mut vbr = Vbr::new(300, (30, 1)).unwrap();
        for index in 0..40 {
            let frame = FramePlanInfo {
                is_screen: true,
                ..plan(index, FrameType::Inter, 0)
            };
            vbr.plan_window(&[frame]);
            let qp = vbr.frame_qp(&frame);
            vbr.update(&stats(index, qp, 10_000 + debt / 40));
        }
        let window: Vec<_> = (40..48).map(|i| plan(i, FrameType::Inter, 0)).collect();
        vbr.plan_window(&window);
        vbr.frame_qp(&window[0])
    };
    let (even, late) = (qindex(0), qindex(120_000));
    assert!(late > even && late < even + 24, "{even} {late}");
}

/// Settings out of range are rejected, and extreme settings, complexities
/// and frame sizes neither overflow nor panic.
#[test]
fn extreme_inputs_do_not_overflow() {
    assert!(matches!(
        Vbr::new(MAX_BITRATE_KBPS + 1, (30, 1)),
        Err(Error::InvalidBitrate { .. })
    ));
    assert!(matches!(
        Cbr::new(100, (MAX_BUFFER_MS + 1, 0), (30, 1)),
        Err(Error::InvalidBitrate { .. })
    ));
    assert!(matches!(
        Vbr::new(100, (30, 0)),
        Err(Error::InvalidFrameRate { .. })
    ));
    let max = u64::MAX;
    for (weights, budgets) in [
        ([max; 2], [10_000; 3]),
        ([0; 2], [10_000; 3]),
        ([max, 0], [20_000, 0, 10_000]),
    ] {
        let vbr = Vbr::new(300, (30, 1)).unwrap().with_first_pass(&weights);
        assert_eq!([0, 1, 2].map(|i| vbr.budget(i)), budgets);
    }
    assert_eq!(frame_share(1 << 66, 1 << 62, 3 << 88), MAX_FRAME_BITS / 3);
    assert_eq!(frame_share(1 << 66, max, u128::from(max)), MAX_FRAME_BITS);
    let controllers: [Box<dyn RateController>; 4] = [
        Box::new(Vbr::new(MAX_BITRATE_KBPS, (1, u32::MAX)).unwrap()),
        Box::new(Vbr::new(1, (u32::MAX, 1)).unwrap()),
        Box::new(
            Cbr::new(
                MAX_BITRATE_KBPS,
                (MAX_BUFFER_MS, MAX_BUFFER_MS),
                (1, u32::MAX),
            )
            .unwrap(),
        ),
        Box::new(Cbr::new(1, (1, 0), (u32::MAX, 1)).unwrap()),
    ];
    for mut control in controllers {
        for complexity in [0, u64::MAX] {
            let window = [
                FramePlanInfo {
                    complexity,
                    ..plan(0, FrameType::Key, i16::MIN)
                },
                FramePlanInfo {
                    complexity,
                    ..plan(1, FrameType::Inter, i16::MAX)
                },
                FramePlanInfo {
                    layer: 3,
                    complexity,
                    ..plan(2, FrameType::Inter, i16::MAX)
                },
            ];
            control.plan_window(&window);
            for info in &window {
                let qp = control.frame_qp(info);
                assert!((1..=255).contains(&qp), "{qp}");
                for bits in [0, u64::MAX] {
                    control.update(&stats(info.frame_index, qp, bits));
                    control.update_show_existing(bits);
                }
            }
        }
    }
}

/// A black first frame tells the bitrate model nothing about the size of
/// later key frames: they get about the qindex they get without it.
#[test]
fn a_black_first_frame_keeps_key_frame_qindex_sane() {
    for (mode, fast_md) in cases()[1..]
        .iter()
        .flat_map(|mode| [(mode, "1"), (mode, "2")])
    {
        let key_qps = |black_first| {
            let stream = encode_overriding(*mode, black_first, &[("fast_md", fast_md)]);
            stream
                .stats
                .iter()
                .filter(|s| s.pts > 0 && stream.types[s.pts as usize] == FrameType::Key)
                .map(|s| s.qp)
                .collect::<Vec<u16>>()
        };
        let reference = key_qps(false);
        assert_eq!(reference.len(), 1, "{mode:?} fast_md {fast_md}");
        let black = key_qps(true);
        assert!(
            black.iter().all(|&qp| qp <= reference[0] + 16)
                && black
                    .last()
                    .is_some_and(|qp| qp.abs_diff(reference[0]) <= 16),
            "{mode:?} fast_md {fast_md}: {black:?} vs {reference:?}"
        );
    }
}

/// The frames of one wave take their qindex before any of them is coded.
/// After an underspend each frame alone could fill the buffer; CBR counts
/// the predicted size of each for the next, so the predicted level stays
/// inside the buffer after every frame of the wave.
#[test]
fn cbr_keeps_a_whole_wave_inside_the_buffer() {
    let buffer = 200 * 500;
    for step in 0..64 {
        let frame = FramePlanInfo {
            complexity: (1 << 16) + step * (1 << 18),
            ..plan(1, FrameType::Inter, 0)
        };
        let mut cbr = Cbr::new(200, (500, 250), (30, 1)).unwrap();
        for index in 0..30 {
            cbr.update(&stats(index, 100, 0));
        }
        cbr.plan_window(&[frame; 4]);
        for _ in 0..4 {
            let qindex = cbr.frame_qp(&frame);
            let level = buffer / 2 + cbr.vbr.drift + cbr.pending;
            assert!(
                qindex == 255 || level <= buffer,
                "step {step}: qindex {qindex}, level {level}"
            );
        }
    }
}

/// A CBR decoder buffer of half a second that starts at a fifth, half,
/// four fifths or all of its size: simulated frames, with a key frame every 30,
/// never underflow or overflow it, and the first second spends more the
/// fuller the buffer starts.
/// A layer that costs more than planned raises the qindex of the next layer. One
/// that costs less leaves its bits to the next base frame. A layer without a coded
/// frame takes the size error of the layer below it.
#[test]
fn vbr_fits_the_next_layer_to_the_size_of_the_last() {
    let window: Vec<_> = (0..16)
        .map(|i| FramePlanInfo {
            layer: u8::from(i > 0),
            ..plan(i, FrameType::Inter, 0)
        })
        .collect();
    let next = |scale: u64| {
        let mut vbr = Vbr::new(300, (30, 1)).unwrap();
        vbr.plan_window(&window);
        let qindex = vbr.frame_qp(&window[0]);
        let before = vbr.predict(&window[1], qindex);
        let bits = vbr.predict(&window[0], qindex) * scale / 4;
        vbr.update(&stats(0, qindex, bits));
        let after = vbr.predict(&window[1], qindex) * 4;
        assert!(after.abs_diff(before * scale) * 100 <= before * scale);
        vbr.frame_qp(&window[1]).cast_signed() - qindex.cast_signed()
    };
    assert_eq!(next(4), 0);
    assert!((20..=30).contains(&next(8)), "{}", next(8));
    assert_eq!(next(1), 0);
}

/// The last plans of a clip repay the whole debt, and its last frame takes the bits
/// that are left, however much finer than the frames before it.
#[test]
fn the_last_frame_takes_what_is_left() {
    let window: Vec<_> = (0..4).map(|i| plan(i, FrameType::Inter, 0)).collect();
    let last = |spent: u64| {
        let mut vbr = Vbr::new(300, (30, 1)).unwrap();
        for (i, frame) in window.iter().enumerate() {
            vbr.plan_window(&window[i..]);
            let qindex = vbr.frame_qp(frame);
            if i == 3 {
                return (qindex, vbr.predict(frame, qindex));
            }
            vbr.update(&stats(i as u64, qindex, spent));
        }
        unreachable!()
    };
    let (qindex, bits) = last(9_000);
    assert!((12_000..=13_000).contains(&bits), "{bits} bits at {qindex}");
    assert_eq!(last(14_000).0, max_qindex(BitDepth::Eight));
}

#[test]
fn a_cbr_key_leaves_room_for_the_mini_gop_after_it() {
    let hidden = [(0, 0, -50), (4, 0, -32), (2, 1, -16), (1, 2, 0), (3, 2, 0)];
    let still = (5..58).map(|display| (display, 2, 0));
    let window: Vec<_> = (0..)
        .zip(hidden.into_iter().chain(still))
        .map(|(index, (display_index, layer, offset))| {
            let kind = if index == 0 {
                FrameType::Key
            } else {
                FrameType::Inter
            };
            FramePlanInfo {
                display_index,
                layer,
                complexity: if index < 5 { 50_000 } else { 1_000 },
                ..plan(index, kind, offset)
            }
        })
        .collect();
    let room = 200 * 500 + 200_000 / 30;
    let sizes = |percent: [u64; 2]| -> Vec<u64> {
        let mut cbr = Cbr::new(200, (1000, 500), (30, 1)).unwrap();
        cbr.plan_window(&window);
        let mut code = |info: &FramePlanInfo| {
            if info.frame_index == 1 {
                cbr.plan_window(&window[1..]);
            }
            let qindex = cbr.frame_qp(info);
            let percent = percent.get(info.frame_index as usize).unwrap_or(&100);
            let bits = cbr.vbr.predict(info, qindex) * percent / 100;
            cbr.update(&stats(info.frame_index, qindex, bits * 9 / 10));
            cbr.update_show_existing(bits / 10);
            bits
        };
        window[..4].iter().map(&mut code).collect()
    };
    for percent in [[100, 100], [70, 100], [100, 70]] {
        let sizes = sizes(percent);
        let used = sizes.iter().sum::<u64>();
        let case = format!("{percent:?}: {sizes:?} in {room} bits");
        assert!(used <= room, "{case}");
        assert!(used > room * 9 / 10, "{case}");
    }
}

/// The room that a cheap base frame leaves is not only for the frames that it hides:
/// they share it with the next base frame.
#[test]
fn the_frames_after_a_base_frame_leave_room_for_the_next_one() {
    let buffer_base = |next_base: u64| {
        let order = [
            (4, 0),
            (2, 1),
            (1, 2),
            (3, 2),
            (8, 0),
            (6, 1),
            (5, 2),
            (7, 2),
        ];
        let window: Vec<_> = (1..)
            .zip(order)
            .map(|(index, (display_index, layer))| FramePlanInfo {
                display_index,
                layer,
                complexity: if display_index == 8 {
                    next_base
                } else {
                    50_000
                },
                ..plan(index, FrameType::Inter, 0)
            })
            .collect();
        let mut cbr = Cbr::new(200, (1000, 500), (30, 1)).unwrap();
        cbr.plan_window(&window);
        let qindex = cbr.frame_qp(&window[0]);
        let bits = cbr.vbr.predict(&window[0], qindex);
        cbr.update(&stats(1, qindex, bits));
        cbr.frame_qp(&window[1]);
        cbr.buffer_range.0
    };
    let bases = [50_000, 200_000, 800_000].map(buffer_base);
    assert!(bases.is_sorted_by(|a, b| a < b), "{bases:?}");
}

/// Two seconds of quiet frames come before a busy scene in one plan. A buffer of 250 ms
/// cannot save bits for that scene, so the quiet frames spend their own budget but for
/// the half buffer at the start, 6% of it. One of four seconds can save them.
#[test]
fn a_short_cbr_buffer_saves_no_bits_for_a_later_scene() {
    let window: Vec<_> = (0..90)
        .map(|index| FramePlanInfo {
            complexity: if index < 60 { 20_000 } else { 2_000_000 },
            ..plan(index, FrameType::Inter, 0)
        })
        .collect();
    let spent = |buffer_ms| {
        let mut cbr = Cbr::new(200, (buffer_ms, buffer_ms / 2), (30, 1)).unwrap();
        let mut spent = 0;
        for at in 0..60 {
            cbr.plan_window(&window[at..]);
            let qindex = cbr.frame_qp(&window[at]);
            let bits = cbr.vbr.predict(&window[at], qindex);
            cbr.update(&stats(at as u64, qindex, bits));
            spent += bits;
        }
        spent * 100 / (60 * cbr.vbr.frame_bits)
    };
    let (short, long) = (spent(250), spent(4000));
    assert!((92..=100).contains(&short) && long < 80, "{short}% {long}%");
}

/// Frames that cost almost nothing leave an empty buffer empty, however many of them
/// are hidden. A key that the buffer reaches empty does not make them coarser.
#[test]
fn cheap_frames_in_a_small_buffer_have_no_buffer_limit() {
    let order = [
        (16, 0),
        (8, 1),
        (4, 2),
        (2, 3),
        (1, 4),
        (3, 4),
        (6, 3),
        (5, 4),
    ];
    for key in [50_000, 5_000_000] {
        let mini_gop = order.map(|(display, layer)| (display, layer, FrameType::Inter, 1_000));
        let next = [
            (17, 0, FrameType::Key, key),
            (25, 0, FrameType::Inter, 50_000),
        ];
        let window: Vec<_> = (1..)
            .zip(mini_gop.into_iter().chain(next))
            .map(
                |(index, (display_index, layer, kind, complexity))| FramePlanInfo {
                    display_index,
                    layer,
                    complexity,
                    ..plan(index, kind, 0)
                },
            )
            .collect();
        let mut cbr = Cbr::new(1000, (133, 133), (30, 1)).unwrap();
        cbr.plan_window(&window);
        for info in &window[..5] {
            let qindex = cbr.frame_qp(info);
            assert_eq!(
                cbr.buffer_range.0, 1,
                "frame {} before {key}",
                info.frame_index
            );
            cbr.update(&stats(info.frame_index, qindex, 100));
        }
    }
}

/// A base frame with a finer step than its reference also codes the error of the
/// reference, up to its cost without one. The size of the frame teaches the model the
/// rest.
#[test]
fn a_refined_base_frame_codes_the_error_of_its_reference() {
    let key = plan(0, FrameType::Key, 0);
    let base = plan(1, FrameType::Inter, 0);
    let between = FramePlanInfo {
        layer: 1,
        ..plan(2, FrameType::Inter, 0)
    };
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        let [key, base, between] = [key, base, between].map(|info| FramePlanInfo {
            min_complexity: 25_600,
            intra_complexity: 1_000_000,
            bit_depth,
            ..info
        });
        let after = |reference: u16| {
            let mut vbr = Vbr::new(300, (30, 1)).unwrap();
            vbr.plan_window(&[key, base, between]);
            vbr.frame_qp(&key);
            vbr.update(&stats(0, reference, 20_000));
            vbr
        };
        let sizes = |vbr: &Vbr| [&base, &between].map(|info| vbr.predict(info, 120));
        let (equal, coarser) = (after(120), after(168));
        assert_eq!(sizes(&after(100)), sizes(&equal));
        assert_eq!(sizes(&coarser)[1], sizes(&equal)[1]);
        let own = step(120, bit_depth) >> (bit_depth.bits() - 8);
        let error = (own * 3 * 200 * 7 / 10) as f64 / 50_000.0;
        let growth = sizes(&coarser)[0] as f64 / sizes(&equal)[0] as f64 - 1.0;
        assert!((growth / error - 1.0).abs() < 0.05, "{growth} for {error}");
        let growth = sizes(&after(max_qindex(bit_depth)))[0] / sizes(&equal)[0];
        assert!((19..=20).contains(&growth), "{growth}");
        let fine = FramePlanInfo {
            qindex_offset: -48,
            ..base
        };
        let planned: Vec<u64> = equal.plan_sizes(168, [&base, &fine]).collect();
        assert_eq!(planned[1], sizes(&coarser)[0]);

        let mut vbr = coarser;
        vbr.frame_qp(&base);
        let bits = vbr.predict(&base, 120);
        let model = vbr.predict(&base, 168);
        vbr.update(&stats(1, 120, bits));
        assert!(vbr.predict(&base, 168).abs_diff(model) * 100 <= model);
    }
}

#[test]
fn cbr_keeps_the_decoder_buffer_from_any_initial_level() {
    let (frame_bits, buffer) = (200_000 / 30, 200 * 500);
    let mut first_second = Vec::new();
    for initial_ms in [100, 250, 400, 500] {
        let mut cbr = Cbr::new(200, (500, initial_ms), (30, 1)).unwrap();
        let sizes = simulate(&mut cbr, 30, |index| {
            let kind = if index % 30 == 0 {
                FrameType::Key
            } else {
                FrameType::Inter
            };
            plan(index, kind, -4 * (index % 4) as i16)
        });
        let mut level = 200 * u64::from(initial_ms);
        for (index, &bits) in sizes.iter().enumerate() {
            assert!(bits <= level, "{initial_ms} ms: frame {index} underflows");
            level = level - bits + frame_bits;
            assert!(level <= buffer, "{initial_ms} ms: frame {index} overflows");
        }
        first_second.push(sizes[..30].iter().sum::<u64>());
    }
    assert!(first_second.is_sorted_by(|a, b| a < b), "{first_second:?}");
}

/// Sixty frames of a 96x64 texture that holds still for 30 frames and then
/// pans 6 samples a frame, through VBR at preset 9 with `first_pass`, and
/// the bits of each output packet.
fn still_then_pan(config: &Config) -> Vec<u64> {
    let mut encoder = Encoder::new(config.clone()).unwrap();
    let mut bits = Vec::new();
    for index in 0..=60u64 {
        if index == 60 {
            encoder.flush().unwrap();
        } else {
            let shift = 6 * index.saturating_sub(30) as usize;
            encoder.send_frame(frame(config, index, shift, 0)).unwrap();
        }
        while let Some(packet) = encoder.receive_packet().unwrap() {
            bits.push(packet.data.len() as u64 * 8);
        }
    }
    bits
}

#[test]
fn first_pass_stops_on_statistics_without_an_input_slot() {
    let config = Config::new(64, 64);
    let mut pass = FirstPass::new(&config).unwrap();
    pass.encoder.send_frame(frame(&config, 0, 0, 0)).unwrap();
    pass.encoder.flush().unwrap();
    assert!(matches!(pass.drain(), Err(Error::Unsupported { .. })));
    assert!(matches!(
        pass.send_frame(frame(&config, 1, 0, 0)),
        Err(Error::Failed)
    ));
    assert!(matches!(pass.finish(), Err(Error::Failed)));
}

/// The first pass codes the frames at half size in the second pass's
/// mini-GOPs, gives the same bits on 1 and 8 threads, and costs the panning
/// half more than the still half; two-pass VBR then spends a larger share of
/// the same budget on the pan than one pass does.
#[test]
fn two_pass_vbr_follows_the_first_pass() {
    let mut config = Config::new(96, 64);
    config.preset = Preset::new(9).unwrap();
    config.rate_control = RateControlMode::Vbr { bitrate_kbps: 100 };
    let first = config.first_pass_config().unwrap();
    assert_eq!(first.coded().width, 48);
    assert_eq!(
        first.preset_overrides.last().unwrap(),
        &("mini_gop_size".to_owned(), "8".to_owned())
    );
    let pass = |threads: usize| {
        let mut config = config.clone();
        config.threads = splot_parallel::ThreadCount::from(threads);
        let mut pass = FirstPass::new(&config).unwrap();
        for index in 0..60u64 {
            let shift = 6 * index.saturating_sub(30) as usize;
            pass.send_frame(frame(&config, index, shift, 0)).unwrap();
        }
        pass.finish().unwrap()
    };
    let bits = pass(1);
    assert_eq!(bits, pass(8));
    let half = |bits: &[u64]| -> (u64, u64) { (bits[..30].iter().sum(), bits[30..].iter().sum()) };
    let (still, pan) = half(&bits);
    assert!(pan > 2 * still, "{still} {pan}");
    let one = still_then_pan(&config);
    config.first_pass = bits;
    let two = still_then_pan(&config);
    let share = |bits: &[u64]| half(bits).1 * 1000 / bits.iter().sum::<u64>();
    assert!(
        share(&two) > share(&one),
        "{} vs {}",
        share(&two),
        share(&one)
    );
}

fn capped(crf: u8, max_bitrate_kbps: u32, (buffer_ms, initial_ms): (u32, u32)) -> RateControlMode {
    RateControlMode::CappedCrf {
        crf,
        max_bitrate_kbps,
        buffer_ms,
        initial_ms,
    }
}

/// The units of `units` that underflow a decoder buffer of `buffer_ms` at
/// `kbps` that holds `initial_ms` first: each unit leaves, then one frame
/// period at 30 fps arrives, up to the buffer size.
fn underflows(units: &[Vec<u8>], kbps: u64, (buffer_ms, initial_ms): (u64, u64)) -> Vec<usize> {
    use crate::rate_control::allocator::clock_total;
    let (size, bps) = (kbps * buffer_ms, kbps * 1000);
    let mut level = kbps * initial_ms;
    let mut late = Vec::new();
    for (index, unit) in units.iter().enumerate() {
        let bits = unit.len() as u64 * 8;
        if bits > level {
            late.push(index);
        }
        let tick = index as u64;
        let period = clock_total(tick + 1, bps, (30, 1)) - clock_total(tick, bps, (30, 1));
        level = (level.saturating_sub(bits) + period).min(size);
    }
    late
}

/// A cap that the CRF stream never reaches codes that stream byte for byte, with no
/// frame coded twice.
#[test]
fn capped_crf_with_a_loose_cap_is_the_crf_stream() {
    let pyramid = [("reference_layers", "255")];
    let plain = encode_overriding(RateControlMode::Crf { crf: 20 }, false, &pyramid);
    for cap in [2 * plain.kbps() as u32, MAX_BITRATE_KBPS] {
        let loose = encode(capped(20, cap, (1000, 500)), false);
        assert!(loose.units == plain.units, "{cap} kbit/s");
        assert_eq!((plain.recodes, loose.recodes), (0, 0));
    }
}

/// A cap at 60% of the CRF rate underflows the CRF stream; capped CRF codes
/// frames again until no unit underflows, spends less, and still decodes to
/// the encoder recon.
#[test]
fn capped_crf_keeps_the_decoder_buffer_and_decodes_to_the_recon() {
    let plain = encode(RateControlMode::Crf { crf: 20 }, false);
    let cap = plain.kbps() * 6 / 10;
    let buffer = (500, 250);
    assert!(!underflows(&plain.units, cap, buffer).is_empty());
    let mode = capped(20, cap as u32, (500, 250));
    let stream = encode(mode, false);
    assert_eq!(underflows(&stream.units, cap, buffer), [] as [usize; 0]);
    assert!(stream.recodes > 0);
    assert!(stream.kbps() < plain.kbps());
    assert_same_samples(&decode(&stream.units.concat()), &stream.expected, "capped");
}

/// Half of the CRF rate through a buffer of three frames: the stream uses most of it.
#[test]
fn capped_crf_uses_the_maximum_bitrate_of_a_small_buffer() {
    let plain = encode(RateControlMode::Crf { crf: 20 }, false);
    let cap = plain.kbps() / 2;
    let stream = encode(capped(20, cap as u32, (100, 50)), false);
    assert_eq!(underflows(&stream.units, cap, (100, 50)), [] as [usize; 0]);
    let used = 100 * stream.kbps() / cap;
    assert!((80..=105).contains(&used), "{used}% of {cap} kbit/s");
}

/// The plan of capped CRF is at the qindex of its rate factor while the maximum bitrate
/// pays for that, else coarser, and only then limited by the buffer. With more input than
/// the frame count hint, a group ends before its key.
#[test]
fn capped_crf_plans_no_finer_than_its_rate_factor() {
    const FLOOR: u16 = 100;
    for (kbps, limited) in [(20, true), (20_000, false)] {
        for group_end in [50, u64::MAX] {
            let mut frames = [plan(64, FrameType::Inter, 0); 16];
            for (index, info) in (64..).zip(&mut frames) {
                (info.frame_index, info.display_index) = (index, index);
                info.group_end = group_end;
            }
            frames[0].frame_type = FrameType::Key;
            let mut cbr = Cbr::new(kbps, (1000, 500), (30, 1)).unwrap().capped(FLOOR);
            cbr.plan_window(&frames);
            let base = cbr.window_base_qindex().unwrap();
            let case = format!("{kbps} kbit/s, group end {group_end}: base {base}");
            assert_eq!(cbr.is_buffer_limited(), limited, "{case}");
            assert!(if limited { base > FLOOR } else { base == FLOOR }, "{case}");
        }
    }
}

/// A 250 ms CBR buffer that starts half full: the planned qindex of a frame
/// can still overflow it, and the frame is coded again so that no unit
/// underflows the decoder buffer.
#[test]
fn cbr_codes_a_frame_again_instead_of_underflowing_a_small_buffer() {
    let mode = RateControlMode::Cbr {
        bitrate_kbps: 60,
        buffer_ms: 250,
        initial_ms: 125,
    };
    let stream = encode(mode, false);
    assert_eq!(underflows(&stream.units, 60, (250, 125)), [] as [usize; 0]);
    assert!(stream.recodes > 0);
    assert_same_samples(&decode(&stream.units.concat()), &stream.expected, "cbr");
}

/// Low-delay streams with a bitrate give the first frame of each cycle of four the finest
/// step, keep the buffer and decode to the encoder recon. Two-pass VBR has no cycles.
#[test]
fn low_delay_bitrate_modes_plan_whole_cycles() {
    let low_delay = ["lookahead_frames", "mini_gop_size", "bitrate_mini_gop_size"];
    let mut config = Config::new(SIZE.0, SIZE.1);
    config.preset = Preset::new(9).unwrap();
    config.preset_overrides = tool_overrides(9);
    let overrides = low_delay.map(|name| (name.to_owned(), "1".to_owned()));
    config.preset_overrides.extend(overrides);
    let vbr = RateControlMode::Vbr { bitrate_kbps: 60 };
    let cbr = RateControlMode::Cbr {
        bitrate_kbps: 60,
        buffer_ms: 500,
        initial_ms: 250,
    };
    let source = |config: &Config, index| frame(config, index, 2 * index as usize, 0);
    let mut diff_fp = vec![2000; 30];
    diff_fp[0] = 4000;
    for (mode, first_pass, has_cycles) in [
        (vbr, vec![], true),
        (cbr, vec![], true),
        (vbr, vec![2000; 30], true),
        (vbr, diff_fp, false),
    ] {
        config.rate_control = mode;
        config.first_pass = first_pass;
        let stream = encode_config(&config, source);
        let qps: Vec<u16> = stream.stats.iter().map(|stats| stats.qp).collect();
        let mut cycles = qps[8..28].chunks(4);
        let has_base = cycles.all(|cycle| cycle[1..].iter().all(|&qp| qp > cycle[0]));
        assert_eq!(has_base, has_cycles, "{mode:?} {qps:?}");
        if mode == cbr {
            assert_eq!(underflows(&stream.units, 60, (500, 250)), [] as [usize; 0]);
        }
        let decoded = decode(&stream.units.concat());
        assert_same_samples(&decoded, &stream.expected, "low delay");
    }
}

/// The tries of a frame first coded at `first` and coded again while
/// [`recode_qindex`] asks for one of `sizes`, where qindex `q` costs `bits(q)`.
fn fit(sizes: RangeInclusive<u64>, first: u16, bits: impl Fn(u16) -> u64) -> Vec<(u16, u64)> {
    let mut tries = vec![(first, bits(first))];
    while let Some(next) = recode_qindex(&tries, sizes.clone(), BitDepth::Eight) {
        let rises = next > tries.last().unwrap().0;
        assert!(rises || *sizes.start() > 0, "{tries:?} then {next}");
        tries.push((next, bits(next)));
    }
    tries
}

/// A custom controller can leave a frame no room: it goes to `MaxQ`.
#[test]
fn a_frame_without_room_goes_to_the_maximum_qindex() {
    let next = recode_qindex(&[(235, 90)], 0..=0, BitDepth::Eight);
    assert_eq!(next, Some(max_qindex(BitDepth::Eight)));
}

/// At a low rate the size falls much faster than `1 / step`. A retry that is too small
/// for `sizes` is followed by finer ones, and the last coding always fits. A first coding
/// that is small stays: the plan chose it.
#[test]
fn a_retry_that_wastes_the_room_is_followed_by_a_finer_one() {
    let sizes = 6_000..=12_000;
    for power in [2, 3] {
        for first in [112, 140, 165] {
            let to_step = |q| step(q, BitDepth::Eight).pow(power);
            let steep = |q| 130_000 * to_step(first) / to_step(q);
            let capped = fit(0..=12_000, first, steep);
            assert!(capped[1].1 < 6_000, "{capped:?}");
            let tries = fit(sizes.clone(), first, steep);
            assert_eq!(tries[..2], capped[..2]);
            assert!(sizes.contains(&tries.last().unwrap().1), "{tries:?}");
            assert!(tries.len() <= MAX_RECODES + 2, "{tries:?}");
        }
    }
    let cliff = |q| if q < 150 { 40_000 } else { 100 };
    assert_eq!(fit(sizes.clone(), 120, cliff).last().unwrap().1, 100);
    assert_eq!(fit(sizes, 160, cliff), [(160, 100)]);
}

/// The sizes of a frame at preset 2 where a coarser retry took more bits: the next retry
/// went to `MaxQ` and stayed there with 1992 bits.
#[test]
fn a_retry_sent_to_the_maximum_by_noise_is_followed_by_a_finer_one() {
    let depth = BitDepth::Eight;
    let sizes = 216_628..=433_256;
    let bits = |q| match q {
        96 => 438_536,
        97 => 479_128,
        _ => 480_040 * step(92, depth) / step(q, depth),
    };
    let tries = fit(sizes.clone(), 92, bits);
    assert_eq!(tries[3].0, max_qindex(depth), "{tries:?}");
    assert!(sizes.contains(&tries.last().unwrap().1), "{tries:?}");
}

/// Bits that fall slower than `1 / step`, that rise between two tries, that
/// close in on the room from above, or that never fit: the last try fits the
/// room or is at `MaxQ`, within `MAX_RECODES + 8` retries.
#[test]
fn the_buffer_re_code_ends_fitting_or_at_the_maximum_qindex() {
    let buffer = Reservoir::new(30_000, 4_680, 30_000, (30, 1)).unwrap();
    let room = buffer.room((0, 0));
    let max = max_qindex(BitDepth::Eight);
    let flat = |q: u16| 60_000 / step(q, BitDepth::Eight).isqrt();
    let curves: [(&str, &dyn Fn(u16) -> u64); 4] = [
        ("flat", &flat),
        ("noisy", &|q| flat(q) + u64::from(q % 5) * 400),
        ("closing", &|q| {
            room + 4_000_000 / (u64::from(q) * u64::from(q))
        }),
        ("never", &|_| 10_000),
    ];
    for (name, bits) in curves {
        for first in [20, 69, 120, 200] {
            for least in [0, room / 2] {
                let tries = fit(least..=room, first, bits);
                let &(qindex, last) = tries.last().unwrap();
                assert!(last <= room || qindex == max, "{name}: {tries:?}");
                assert!(tries.len() <= MAX_RECODES + 9, "{name}: {tries:?}");
            }
        }
    }
}

/// A repeat spends its bits against its own budget, so VBR and CBR bank the
/// bits it saves for later frames; a show-existing frame of a hidden frame
/// spends against no budget.
#[test]
fn repeats_bank_their_budget() {
    let frame_bits = 200_000 / 30;
    let mut vbr = Vbr::new(200, (30, 1)).unwrap();
    vbr.update_repeat(100, 0);
    assert_eq!(vbr.drift, 100 - frame_bits);
    vbr.update_show_existing(100);
    assert_eq!(vbr.drift, 200 - frame_bits);
    let mut cbr = Cbr::new(200, (1000, 500), (30, 1)).unwrap();
    let before = cbr.vbr.drift;
    cbr.update_repeat(100, 0);
    assert_eq!(cbr.vbr.drift, before + 100 - frame_bits);
}

/// A frame may take its budget and the 32 budgets of overspend that VBR can
/// repay, whatever the frames before it took. A frame coded again above its
/// planned qindex takes the rest of its window with it, further if it still costs
/// more than its share.
#[test]
fn vbr_limits_a_frame_to_what_it_can_repay() {
    let mut vbr = Vbr::new(300, (30, 1)).unwrap();
    let window: Vec<_> = (0..4).map(|i| plan(i, FrameType::Inter, 0)).collect();
    vbr.plan_window(&window);
    let planned = vbr.frame_qp(&window[0]);
    let mut costly = vbr.clone();
    vbr.update(&stats(0, planned + 40, 10_000));
    assert_eq!(vbr.frame_limit(&window[1]), Some(33 * 10_000));
    assert_eq!(vbr.frame_qp(&window[1]), planned + 40);
    costly.update(&stats(0, planned + 40, 33 * 10_000));
    assert_eq!(costly.frame_limit(&window[1]), Some(33 * 10_000));
    assert!(costly.frame_qp(&window[1]) > planned + 40);
    let screen = FramePlanInfo {
        is_screen: true,
        ..window[2]
    };
    assert_eq!(vbr.frame_limit(&screen), Some(4 * 10_000));
    let repeated = FramePlanInfo {
        repeated_rows: true,
        ..screen
    };
    assert_eq!(vbr.frame_limit(&repeated), None);
}

/// A key frame of flat screen content may take up to 96 frame budgets, while
/// unlearned Wave-1 screen inters keep a bounded limit; later keys keep headroom
/// after savings and repeated-row scrolling inters remain unlimited.
#[test]
fn vbr_limits_a_screen_key_to_its_plan() {
    let mut vbr = Vbr::new(300, (30, 1)).unwrap();
    let window = |start: u64| {
        let screen = |i| FramePlanInfo {
            is_screen: true,
            complexity: 100,
            ..plan(i, FrameType::Inter, 0)
        };
        let mut window: Vec<_> = (start..start + 8).map(screen).collect();
        window[0].frame_type = FrameType::Key;
        window[0].complexity = 2_000;
        window
    };
    let first = window(0);
    vbr.plan_window(&first);
    assert_eq!(vbr.frame_limit(&first[0]), Some(96 * 10_000));
    assert_eq!(vbr.frame_limit(&first[1]), Some(4 * 10_000));
    assert_eq!(
        vbr.frame_limit(&FramePlanInfo {
            repeated_rows: true,
            ..first[1]
        }),
        None
    );
    for (i, info) in first.iter().enumerate() {
        let qindex = vbr.frame_qp(info);
        vbr.update(&stats(i as u64, qindex, 100));
    }
    let later = window(8);
    vbr.plan_window(&later);
    let limit = vbr.frame_limit(&later[0]).unwrap();
    assert!((96 * 10_000..=2 * 96 * 10_000).contains(&limit), "{limit}");
}

/// Faint grain disappears at a coarse quantizer, so nine such frames say little
/// about the stronger grain after them. VBR codes the frame that costs more
/// than it can repay again.
#[test]
fn vbr_codes_costly_grain_again() {
    let mut config = Config::new(192, 128);
    config.preset = Preset::new(9).unwrap();
    config.rate_control = RateControlMode::Vbr { bitrate_kbps: 20 };
    config.preset_overrides = tool_overrides(9);
    config
        .preset_overrides
        .push(("bitrate_mini_gop_size".to_owned(), "8".to_owned()));
    let sizes = config.plane_sizes().unwrap();
    let stream = encode_config(&config, |config, index| {
        let planes = core::array::from_fn(|plane| {
            let samples = 0..(sizes[plane].width() * sizes[plane].height()) as u32;
            let bits = if index < 9 { 1 } else { 6 };
            let grain =
                |i: u32| (i + 7919 * index as u32).wrapping_mul(2_654_435_761) >> (32 - bits);
            samples.map(|i| 100 + grain(i) as u16).collect()
        });
        SourceFrame::new(config, index, planes).unwrap()
    });
    assert!(stream.recodes > 0);
    let largest = stream.stats.iter().map(|frame| frame.bits).max();
    assert!(largest <= Some(33 * 20_000 / 30), "{largest:?}");
    assert_same_samples(&decode(&stream.units.concat()), &stream.expected, "grain");
}

fn scrolling_page(cfg: &Config, index: u64, still: u64, dither: bool) -> SourceFrame {
    let depth_shift = cfg.bit_depth.bits() - 8;
    let mut planes = frame(cfg, index, 0, 0)
        .samples()
        .map(|p| vec![128 << depth_shift; p.len()]);
    let width = cfg.width as usize;
    let shift = index.saturating_sub(still) as usize * 6;
    for (at, luma) in planes[0].iter_mut().enumerate() {
        let (x, y) = (at % width, at / width + shift);
        let row = y / 12;
        let bg = if row % 2 == 0 { 236 } else { 226 };
        let glyph = ((x / 7 * 37 + row * 101 + 1) as u32).wrapping_mul(2_654_435_761);
        let dot = glyph >> (4 + (y % 12 / 2 * 3 + x % 7 / 2 * 2) % 24) & 3;
        *luma = if y % 12 < 9 && x % 7 < 5 && dot != 0 {
            match dot {
                1 => 24,
                2 => 72,
                _ => 136,
            }
        } else {
            bg
        };
        if dither {
            let seed = at as u32 + 7919 * index as u32;
            *luma += (seed.wrapping_mul(2_654_435_761) >> 31) as u16;
        }
        *luma <<= depth_shift;
    }
    SourceFrame::new(cfg, index, planes).unwrap()
}

#[test]
fn screen_vbr_leaves_room_for_motion_after_a_dithered_page() {
    let mut cfg = Config::new(192, 128);
    cfg.preset = Preset::new(8).unwrap();
    cfg.rate_control = RateControlMode::Vbr { bitrate_kbps: 50 };
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        cfg.bit_depth = bit_depth;
        let frames = (0..FRAMES).map(|i| scrolling_page(&cfg, i, 24, true));
        let units = crate::test_support::encode_units(&cfg, frames);
        assert_eq!(units.len(), FRAMES as usize);
        let opening = stream_bits(&units[..24]);
        assert!(
            opening < 40_000,
            "{bit_depth:?} {opening} bits before scrolling"
        );
        let total = stream_bits(&units);
        assert!(
            (45_000..=55_000).contains(&total),
            "{bit_depth:?} {total} bits"
        );
    }
}

#[test]
fn screen_vbr_preserves_repeated_rows_and_budgets_rotation() {
    let mut cfg = Config::new(96, 64);
    cfg.preset = Preset::new(8).unwrap();
    cfg.rate_control = RateControlMode::Vbr { bitrate_kbps: 30 };
    for depth in [BitDepth::Eight, BitDepth::Ten] {
        cfg.bit_depth = depth;
        let shift = depth.bits() - 8;
        let pattern = |rotate: bool| {
            encode_config(&cfg, |cfg, i| {
                let luma = (0..96 * 64)
                    .map(|at| {
                        let (x, y) = (at % 96, at / 96);
                        let (u, v) = if rotate {
                            ((32 * x + i * y) / 128, (32 * y + i * (96 - x)) / 128)
                        } else {
                            let scale = 128 + 2 * i;
                            (32 * (x + 4 * i) / scale, 32 * (y + i) / scale)
                        };
                        (32 + 64 * ((u + 3 * v + u * v) % 4) as u16) << shift
                    })
                    .collect();
                let chroma = vec![128 << shift; 48 * 32];
                SourceFrame::new(cfg, i, [luma, chroma.clone(), chroma]).unwrap()
            })
        };
        let moving = pattern(true);
        assert_eq!(moving.units.len(), FRAMES as usize);
        let bits = stream_bits(&moving.units);
        assert!(bits.abs_diff(30_000) <= 3_000, "{depth:?} {bits} bits");
        let opening = stream_bits(&moving.units[..9]);
        assert!(opening < 15_000, "{depth:?} opening of {opening} bits");
        let scaled = pattern(false);
        assert_eq!(scaled.units.len(), FRAMES as usize);
        assert!(stream_bits(&scaled.units) < 30_000);
        assert!(scaled.stats.iter().all(|s| s.psnr_y > 50.0), "{depth:?}");
    }
}

/// A still screen page that starts scrolling at 6 lines a frame: VBR and CBR
/// stay within 3 dB of CRF 28 at its rate, meet the rate within 10%, and CBR
/// has no decoder buffer underflow.
#[test]
fn screen_still_and_scroll_vbr_and_cbr_match_crf() {
    let mut base = Config::new(320, 240);
    base.preset = Preset::new(8).unwrap();
    base.keyint = core::num::NonZeroU32::new(240).unwrap();
    let count = 96u64;
    let run = |mode| {
        let mut cfg = base.clone();
        cfg.rate_control = mode;
        let mut enc = Encoder::new(cfg.clone()).unwrap();
        let (mut units, mut bits, mut psnr_sum, mut n) = (Vec::new(), 0u64, 0.0f64, 0u64);
        for i in 0..=count {
            if i == count {
                enc.flush().unwrap();
            } else {
                enc.send_frame(scrolling_page(&cfg, i, 48, false)).unwrap();
            }
            while let Some(pkt) = enc.receive_packet().unwrap() {
                bits += pkt.data.len() as u64 * 8;
                for s in &pkt.stats {
                    psnr_sum += s.psnr_y.min(60.0);
                    n += 1;
                }
                units.push(pkt.data);
            }
        }
        let kbps = (bits as f64 * 30.0 / count as f64 / 1000.0).round() as u32;
        (units, kbps, psnr_sum / n.max(1) as f64)
    };
    let (crf_units, crf_kbps, crf_psnr) = run(RateControlMode::Crf { crf: 28 });
    let target = crf_kbps.max(1);
    let buffer = (4000u32, 2000u32);
    assert!(underflows(&crf_units, u64::from(target), (4000, 2000)).is_empty());
    let (_, vbr_kbps, vbr_psnr) = run(RateControlMode::Vbr {
        bitrate_kbps: target,
    });
    assert!(
        vbr_psnr + 3.0 >= crf_psnr,
        "VBR {vbr_psnr:.2} dB vs CRF {crf_psnr:.2} dB at {target} kbps (actual {vbr_kbps})"
    );
    assert!(
        vbr_kbps.abs_diff(target) * 10 <= target,
        "VBR rate {vbr_kbps} vs {target}"
    );
    let (cbr_units, cbr_kbps, cbr_psnr) = run(RateControlMode::Cbr {
        bitrate_kbps: target,
        buffer_ms: buffer.0,
        initial_ms: buffer.1,
    });
    assert!(
        cbr_psnr + 3.0 >= crf_psnr,
        "CBR {cbr_psnr:.2} dB vs CRF {crf_psnr:.2} dB at {target} kbps (actual {cbr_kbps})"
    );
    assert!(
        cbr_kbps.abs_diff(target) * 10 <= target,
        "CBR rate {cbr_kbps} vs {target}"
    );
    assert!(underflows(&cbr_units, u64::from(target), (4000, 2000)).is_empty());
}

/// Mapping from public [`Config`] and [`RateControlMode`] variants to the
/// internal `(RateGoal, BufferConstraint, StreamExtent, RateEvidence)` contract.
#[test]
fn rate_request_maps_all_modes_and_constraints() {
    let base = Config::new(64, 64);

    let mut lossless = base.clone();
    lossless.rate_control = RateControlMode::ConstantQp { qp: 0 };
    let req = RateRequest::from_config(&lossless);
    assert_eq!(req.goal, RateGoal::FixedQp { qp: 0 });
    assert_eq!(req.buffer, None);
    assert_eq!(req.extent, StreamExtent::Unknown);
    assert!(!req.has_target_bitrate());
    assert!(req.is_unconstrained_quality());
    assert_eq!(req.max_bitrate_kbps(), None);

    let mut cqp = base.clone();
    cqp.rate_control = RateControlMode::ConstantQp { qp: 80 };
    let req = RateRequest::from_config(&cqp);
    assert_eq!(req.goal, RateGoal::FixedQp { qp: 80 });
    assert_eq!(req.buffer, None);
    assert!(req.is_unconstrained_quality());
    assert_eq!(req.buffer_mini_gop_size(), u8::MAX);

    let mut crf = base.clone();
    crf.rate_control = RateControlMode::Crf { crf: 28 };
    let req = RateRequest::from_config(&crf);
    assert_eq!(req.goal, RateGoal::Quality { crf: 28 });
    assert_eq!(req.buffer, None);
    assert!(!req.has_target_bitrate());
    assert!(req.is_unconstrained_quality());
    assert_eq!(req.max_bitrate_kbps(), None);

    let mut capped = base.clone();
    capped.rate_control = RateControlMode::CappedCrf {
        crf: 28,
        max_bitrate_kbps: 500,
        buffer_ms: 1000,
        initial_ms: 250,
    };
    capped.cbr_padding = true;
    let req = RateRequest::from_config(&capped);
    assert_eq!(req.goal, RateGoal::Quality { crf: 28 });
    assert_eq!(
        req.buffer,
        Some(BufferConstraint {
            bitrate_kbps: 500,
            buffer_ms: 1000,
            initial_ms: 250,
            capacity_bits: 500_000,
            initial_bits: 125_000,
            padding: false,
        })
    );
    assert!(!req.has_target_bitrate());
    assert!(!req.is_unconstrained_quality());
    assert_eq!(req.max_bitrate_kbps(), Some(500));

    let mut vbr_1p = base.clone();
    vbr_1p.rate_control = RateControlMode::Vbr { bitrate_kbps: 412 };
    vbr_1p.frame_count_hint = Some(130);
    let req = RateRequest::from_config(&vbr_1p);
    assert_eq!(req.goal, RateGoal::Average { bitrate_kbps: 412 });
    assert_eq!(req.buffer, None);
    assert_eq!(req.extent, StreamExtent::Hint(130));
    assert!(!req.evidence.has_differential_first_pass);
    assert!(req.has_target_bitrate());
    assert!(!req.is_unconstrained_quality());
    assert_eq!(req.max_bitrate_kbps(), Some(412));

    let mut vbr_2p = vbr_1p.clone();
    vbr_2p.first_pass = vec![0, 1_200, 800];
    let req = RateRequest::from_config(&vbr_2p);
    assert!(req.evidence.has_differential_first_pass);

    let mut vbr_uniform = vbr_1p.clone();
    vbr_uniform.first_pass = vec![5_000, 5_000];
    let req = RateRequest::from_config(&vbr_uniform);
    assert!(!req.evidence.has_differential_first_pass);

    let mut vbr_zero = vbr_1p;
    vbr_zero.first_pass = vec![0, 0];
    let req = RateRequest::from_config(&vbr_zero);
    assert!(!req.evidence.has_differential_first_pass);

    for (padding, low_delay, expected_delay) in [(false, false, 57), (true, true, 0)] {
        let mut cbr = base.clone();
        cbr.rate_control = RateControlMode::Cbr {
            bitrate_kbps: 300,
            buffer_ms: 500,
            initial_ms: 100,
        };
        cbr.cbr_padding = padding;
        if low_delay {
            cbr.preset_overrides = vec![
                ("mini_gop_size".to_owned(), "1".to_owned()),
                ("bitrate_mini_gop_size".to_owned(), "1".to_owned()),
                ("lookahead_frames".to_owned(), "1".to_owned()),
            ];
        }
        let req = RateRequest::from_config(&cbr);
        assert_eq!(req.goal, RateGoal::Track { bitrate_kbps: 300 });
        assert_eq!(
            req.buffer,
            Some(BufferConstraint {
                bitrate_kbps: 300,
                buffer_ms: 500,
                initial_ms: 100,
                capacity_bits: 150_000,
                initial_bits: 30_000,
                padding,
            })
        );
        assert!(req.has_target_bitrate());
        assert!(!req.is_unconstrained_quality());
        assert_eq!(req.max_bitrate_kbps(), Some(300));
        let enc = Encoder::new(cbr).unwrap();
        assert_eq!(enc.packet_delay().frames, expected_delay);
    }

    let custom = req.with_custom_controller(true);
    assert!(!custom.is_unconstrained_quality());
    assert!(!crf_custom_is_unconstrained(&crf));
}

fn crf_custom_is_unconstrained(config: &Config) -> bool {
    RateRequest::from_config(config)
        .with_custom_controller(true)
        .is_unconstrained_quality()
}

/// [`StreamExtent`] distinguishes open streams, non-verified `--limit` hints,
/// verified regular-file lengths, and drained end-of-stream states.
#[test]
fn stream_extent_separates_hint_from_verified_length() {
    use crate::cli_driver::input_stream_extent;

    assert_eq!(input_stream_extent(None, u64::MAX), StreamExtent::Unknown);
    assert_eq!(input_stream_extent(None, 25), StreamExtent::Hint(25));
    assert_eq!(
        input_stream_extent(Some(100), u64::MAX),
        StreamExtent::Verified(100)
    );
    assert_eq!(
        input_stream_extent(Some(100), 25),
        StreamExtent::Verified(25)
    );
    assert_eq!(
        input_stream_extent(Some(10), 25),
        StreamExtent::Verified(10)
    );

    for (extent, expected) in [
        (StreamExtent::Unknown, None),
        (StreamExtent::Hint(12), Some(12)),
        (StreamExtent::Verified(34), Some(34)),
        (StreamExtent::Drained(56), Some(56)),
    ] {
        assert_eq!(extent.legacy_hint(), expected);
    }
}

/// [`Ledger`] overlap, sibling replacement, and reservation cancellation.
#[test]
fn ledger_overlap_and_sibling() {
    use crate::rate_control::ledger::Ledger;

    let mut book = Ledger::new(1_000_000);
    for token in [1, 2, 3] {
        book.admit(token, 250_000, 0, true).unwrap();
    }
    book.attempt(1, 630_000, true, false, 0).unwrap();
    assert_eq!(book.available(2, 0), 120_000);
    assert_eq!(book.available(4, 0), -130_000);
    book.admit(2, 120_000, 0, true).unwrap();
    assert_eq!(book.free(), 0);
    book.cancel(2).unwrap();
    assert_eq!(book.free(), 120_000);
}

/// [`Ledger`] keeps reservations untouched on rejected retries, enforces `future_floor`
/// on strict commit, and rejects duplicate commits.
#[test]
fn ledger_retries_and_future_floor() {
    use crate::rate_control::ledger::{Ledger, LedgerError};

    let mut book = Ledger::new(1_000);
    book.admit(0, 500, 350, true).unwrap();
    book.attempt(0, 850, false, true, 0).unwrap();
    assert_eq!(book.free(), 500);
    assert_eq!(book.committed(), 0);
    assert_eq!(book.attempts(), 1);
    assert_eq!(
        book.attempt(0, 740, true, true, 350),
        Err(LedgerError::Infeasible {
            needed: 740,
            available: 650,
        })
    );
    assert_eq!(book.free(), 500);
    assert_eq!(book.reserved_count(), 1);
    assert_eq!(book.attempts(), 1);
    book.attempt(0, 640, true, true, 350).unwrap();
    assert_eq!(book.free(), 360);
    assert_eq!(book.reserved_count(), 0);
    assert_eq!(book.committed_count(), 1);
    assert_eq!(
        book.attempt(0, 100, true, true, 0),
        Err(LedgerError::UnknownReservation)
    );
    assert_eq!(
        book.admit(0, 100, 0, true),
        Err(LedgerError::AlreadyCommitted)
    );
}

/// [`Ledger`] preserves signed overdraw without unsigned wrap or clamping.
#[test]
fn ledger_signed_overdraw() {
    use crate::rate_control::ledger::Ledger;

    let mut book = Ledger::new(100);
    book.admit(0, 100, 0, true).unwrap();
    book.attempt(0, 128, true, false, 0).unwrap();
    assert_eq!(book.free(), -28);
    assert_eq!(book.committed(), 128);
}

/// Worker completion order does not alter coding-order [`Ledger`] commits or balance.
#[test]
fn ledger_completion_order() {
    use crate::rate_control::ledger::Ledger;

    let permutations = [
        [0usize, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    let sizes = [260i128, 310, 270];
    let mut outcomes = Vec::new();
    for order in permutations {
        let mut book = Ledger::new(900);
        for token in 0..3u64 {
            book.admit(token, 300, 0, true).unwrap();
        }
        let mut completed = [0i128; 3];
        for idx in order {
            completed[idx] = sizes[idx];
        }
        for (token, &bits) in completed.iter().enumerate() {
            book.attempt(token as u64, bits, true, true, 0).unwrap();
        }
        outcomes.push((book.free(), book.committed(), book.committed_count()));
    }
    assert!(outcomes.iter().all(|&x| x == (60, 840, 3)));
}

/// Coding-order ledger commits and output-order temporal-unit closures reconcile to
/// total IVF payload bytes across VBR 1p/2p, CBR padded/unpadded, Capped CRF retries,
/// sequence changes, and multi-thread execution.
#[test]
fn coding_and_output_clocks_reconcile_to_ivf_payload() {
    use splot_core::ivf::{IvfFrameCursor, IvfFrameRead, parse_ivf_header};
    use splot_parallel::ThreadCount;

    use crate::FirstPass;
    use crate::ivf::IvfWriter;
    use crate::trace::{DecisionTraceRequest, FrameOutcome};

    let base = |rc: RateControlMode, padding: bool, threads: usize| {
        let mut cfg = Config::new(SIZE.0, SIZE.1);
        cfg.preset = Preset::new(9).unwrap();
        cfg.preset_overrides = tool_overrides(9);
        cfg.rate_control = rc;
        cfg.cbr_padding = padding;
        cfg.threads = ThreadCount::from(threads);
        cfg
    };

    let mut vbr_base = base(RateControlMode::Vbr { bitrate_kbps: 80 }, false, 1);
    let mut pass1 = FirstPass::new(&vbr_base).unwrap();
    for i in 0..24 {
        pass1
            .send_frame(frame(&vbr_base, i, 3 * i as usize, 0))
            .unwrap();
    }
    let fp = pass1.finish().unwrap();
    vbr_base.first_pass = fp;

    let modes = [
        (
            "crf_parallel",
            base(RateControlMode::Crf { crf: 28 }, false, 1),
        ),
        (
            "vbr_1p",
            base(RateControlMode::Vbr { bitrate_kbps: 80 }, false, 1),
        ),
        ("vbr_2p", vbr_base),
        (
            "cbr_unpadded",
            base(
                RateControlMode::Cbr {
                    bitrate_kbps: 60,
                    buffer_ms: 250,
                    initial_ms: 125,
                },
                false,
                1,
            ),
        ),
        (
            "cbr_padded",
            base(
                RateControlMode::Cbr {
                    bitrate_kbps: 60,
                    buffer_ms: 250,
                    initial_ms: 125,
                },
                true,
                1,
            ),
        ),
        (
            "capped_crf_retries",
            base(
                RateControlMode::CappedCrf {
                    crf: 10,
                    max_bitrate_kbps: 20,
                    buffer_ms: 250,
                    initial_ms: 125,
                },
                false,
                1,
            ),
        ),
    ];

    for (name, cfg) in modes {
        let run = |threads: usize, with_trace: bool| {
            let mut cfg = cfg.clone();
            cfg.threads = ThreadCount::from(threads);
            let mut enc = Encoder::new(cfg.clone()).unwrap();
            if with_trace {
                enc.start_decision_trace(DecisionTraceRequest::new(0..24, usize::MAX, usize::MAX));
            }
            let mut ivf = IvfWriter::new(Vec::new(), &cfg).unwrap();
            let mut packets = Vec::new();
            for i in 0..24 {
                let shift = if name == "cbr_padded" {
                    0
                } else {
                    3 * i as usize
                };
                let src = if name == "cbr_padded" {
                    frame(&cfg, 0, 0, 0)
                } else {
                    frame(&cfg, i, shift, 0)
                };
                enc.send_frame(src).unwrap();
                while let Some(pkt) = enc.receive_packet().unwrap() {
                    ivf.write_packet(&pkt).unwrap();
                    packets.push(pkt);
                }
            }
            enc.flush().unwrap();
            while let Some(pkt) = enc.receive_packet().unwrap() {
                ivf.write_packet(&pkt).unwrap();
                packets.push(pkt);
            }
            let ivf_bytes = ivf.finish().unwrap();
            let header = parse_ivf_header(&ivf_bytes).unwrap();
            let mut cursor = IvfFrameCursor::new(&ivf_bytes, header);
            let mut ivf_payload_bits = 0u64;
            while let IvfFrameRead::Frame(ivf_frame) = cursor.next_frame_record().unwrap() {
                ivf_payload_bits += ivf_frame.payload.len() as u64 * 8;
            }
            assert!(enc.clock.is_balanced(), "{name}");
            assert!(enc.clock.matches_ledger(&enc.ledger), "{name}");
            assert_eq!(enc.ledger.reserved_count(), 0, "{name}");
            assert_eq!(enc.clock.emitted_payload, ivf_payload_bits, "{name}");
            assert_eq!(
                enc.clock.useful_bits() + enc.clock.padding,
                ivf_payload_bits,
                "{name}"
            );
            if name == "cbr_padded" {
                assert!(enc.clock.padding > 0, "{name}");
            }
            let trace = enc.take_decision_trace();
            (packets, enc.ledger, enc.clock, trace)
        };

        let (p1, l1, c1, trace) = run(1, true);
        let (p4, l4, c4, _) = run(4, false);
        assert_eq!(p1, p4, "{name}: 1T == 4T packets");
        assert_eq!(l1.committed(), l4.committed(), "{name}: 1T == 4T committed");
        assert_eq!(c1, c4, "{name}: 1T == 4T clock");
        let trace = trace.unwrap();
        let rec = trace.reconciliation.unwrap();
        assert_eq!(rec.emitted_payload_bits, c1.emitted_payload, "{name}");
        assert_eq!(rec.ledger_committed, l1.committed(), "{name}");
        let recoded_events = trace
            .events
            .iter()
            .filter(|e| matches!(e, crate::DecisionEvent::Frame(a) if a.outcome == FrameOutcome::Recoded))
            .count() as u64;
        assert_eq!(rec.retries, recoded_events, "{name}");
        if name == "capped_crf_retries" {
            assert!(rec.retries > 0, "{name}");
        }
        assert_eq!(
            rec.ledger_attempts,
            l1.committed_count() as u64 + rec.retries,
            "{name}"
        );
    }

    let cfg1 = base(RateControlMode::Vbr { bitrate_kbps: 80 }, false, 1);
    let cfg2 = base(
        RateControlMode::Cbr {
            bitrate_kbps: 90,
            buffer_ms: 500,
            initial_ms: 250,
        },
        true,
        1,
    );
    let mut enc = Encoder::new(cfg1.clone()).unwrap();
    let mut total_packet_bits = 0u64;
    for i in 0..12 {
        enc.send_frame(frame(&cfg1, i, 2 * i as usize, 0)).unwrap();
        while let Some(pkt) = enc.receive_packet().unwrap() {
            total_packet_bits += pkt.data.len() as u64 * 8;
        }
    }
    for pkt in enc.reconfigure(cfg2.clone()).unwrap() {
        total_packet_bits += pkt.data.len() as u64 * 8;
    }
    for i in 12..24 {
        enc.send_frame(frame(&cfg2, i, 2 * i as usize, 0)).unwrap();
        while let Some(pkt) = enc.receive_packet().unwrap() {
            total_packet_bits += pkt.data.len() as u64 * 8;
        }
    }
    enc.flush().unwrap();
    while let Some(pkt) = enc.receive_packet().unwrap() {
        total_packet_bits += pkt.data.len() as u64 * 8;
    }
    assert!(enc.clock.is_balanced());
    assert!(enc.clock.matches_ledger(&enc.ledger));
    assert_eq!(enc.ledger.reserved_count(), 0);
    assert_eq!(enc.clock.emitted_payload, total_packet_bits);
}

#[path = "rate_control_allocator_tests.rs"]
mod allocator_tests;
#[path = "rate_control_firstpass_tests.rs"]
mod firstpass_tests;
#[path = "rate_control_lookahead_tests.rs"]
mod lookahead_tests;
#[path = "rate_control_opening_tests.rs"]
mod opening_tests;
#[path = "rate_control_padding_tests.rs"]
mod padding;
#[path = "rate_control_qsearch_tests.rs"]
mod qsearch_tests;
#[path = "rate_control_reservoir_tests.rs"]
mod reservoir_tests;
