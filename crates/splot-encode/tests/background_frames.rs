// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frames that code in the background, through the public API: they never
//! change the packets.

#![expect(clippy::unwrap_used, reason = "fails the test")]

use std::num::NonZeroU32;
use std::ops::Range;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use splot_encode::trace::{DecisionEvent, DecisionKind, DecisionTrace, DecisionTraceRequest};
use splot_encode::{
    CancelToken, Config, Encoder, Error, Packet, Preset, RateControlMode, SourceFrame, ThreadCount,
};

const FRAMES: u64 = 30;
const CUT: u64 = 11;
/// The first frame of a second sequence.
const SEQUENCE: u64 = 23;
/// The frame for which the input requests a key frame.
const REQUEST: u64 = 19;
/// Preset overrides with which a mini-GOP is planned after a few more frames.
const SHORT: [(&str, &str); 4] = [
    ("bitrate_mini_gop_size", "1"),
    ("lookahead_frames", "4"),
    ("mini_gop_size", "2"),
    ("tpl_pyramid", "0"),
];

fn config(preset: u8, overrides: &[(&str, &str)]) -> Config {
    let mut config = Config::new(128, 128);
    config.preset = Preset::new(preset).unwrap();
    config.rate_control = RateControlMode::ConstantQp { qp: 60 };
    config.keyint = NonZeroU32::new(8).unwrap();
    config.threads = ThreadCount::from(1);
    config.preset_overrides = overrides
        .iter()
        .map(|&(name, value)| (name.to_owned(), value.to_owned()))
        .collect();
    config
}

/// A fine texture whose tiles of 16x16 samples each move in their own
/// direction, so that many leaves are inter and few of them warp; another
/// texture from [`CUT`] on.
fn source(config: &Config, index: u64) -> SourceFrame {
    let (width, height) = (config.width as usize, config.height as usize);
    let seed = if index < CUT { 0x9e37 } else { 0x5bd1 };
    let texel = |x: usize, y: usize| {
        let (x, y) = (x as u64 / 3, y as u64 / 3);
        let hash =
            (x * 0x1_f123_bb5b + y * 0x5_9e1d_a7c3 + seed).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        60 + (hash >> 57) as u8
    };
    let luma: Vec<u8> = (0..width * height)
        .map(|at| {
            let (x, y, index) = (at % width, at / width, index as usize);
            let tile = x / 16 + y / 16 * 5;
            texel(x + index * (tile % 3), y + index * (tile / 3 % 3))
        })
        .collect();
    let chroma = vec![128; width * height / 4];
    let planes = [
        (&*luma, width),
        (&*chroma, width / 2),
        (&*chroma, width / 2),
    ];
    SourceFrame::from_u8(config, index, planes).unwrap()
}

/// The packets of a stream, the frames in the order of the stats sink, and the
/// decisions of the frames of `capture`, which starts at its first input frame.
fn encode(
    config: &Config,
    capture: Option<&(u64, Range<u64>)>,
) -> (Vec<Packet>, Vec<u64>, Option<DecisionTrace>) {
    let mut encoder = Encoder::new(config.clone()).unwrap();
    let order = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&order);
    encoder.set_stats_sink(Box::new(move |stats| {
        sink.lock().unwrap().push(stats.frame_index);
    }));
    let mut packets = Vec::new();
    for index in 0..FRAMES {
        if index == SEQUENCE {
            packets.extend(encoder.reconfigure(config.clone()).unwrap());
        }
        let mut frame = source(config, index);
        if index == REQUEST {
            frame = frame.with_key_frame();
        }
        if let Some((_, frames)) = capture.filter(|(start, _)| *start == index) {
            let request = DecisionTraceRequest::new(frames.clone(), 1 << 20, 1 << 28);
            encoder.start_decision_trace(request.with_kind(DecisionKind::CommittedBlocks));
        }
        encoder.send_frame(frame).unwrap();
        while let Some(packet) = encoder.receive_packet().unwrap() {
            packets.push(packet);
        }
        let delay = encoder.packet_delay().frames;
        assert!(packets.len() as u64 + delay > index, "frame {index}");
    }
    encoder.flush().unwrap();
    while let Some(packet) = encoder.receive_packet().unwrap() {
        packets.push(packet);
    }
    assert!((encoder.progress().frames() - FRAMES as f64).abs() < 1e-9);
    let order = order.lock().unwrap().clone();
    (packets, order, encoder.take_decision_trace())
}

/// A name, a preset, its overrides and a change of the configuration.
type Case<'a> = (
    &'a str,
    u8,
    &'a [(&'a str, &'a str)],
    &'a dyn Fn(&mut Config),
);

/// Runs `check` with one thread as the baseline and then with background work.
fn with_background(config: &mut Config, check: impl Fn(&Config, &str)) {
    for threads in [2, 3, 12] {
        config.threads = ThreadCount::from(threads);
        check(config, &format!("{threads} threads"));
    }
}

#[test]
fn background_frames_do_not_change_the_packets() {
    let crf = |config: &mut Config| config.rate_control = RateControlMode::Crf { crf: 40 };
    let bitrate = |config: &mut Config| {
        config.rate_control = RateControlMode::Vbr { bitrate_kbps: 300 };
    };
    let grain = |config: &mut Config| config.film_grain = true;
    let updates = |config: &mut Config| {
        (config.film_grain, config.film_grain_update) = (true, true);
    };
    let same = |_: &mut Config| ();
    let long = |config: &mut Config| config.keyint = Config::DEFAULT_KEYINT;
    let cases: [Case<'_>; 10] = [
        ("overlapping mini-GOPs", 10, &[], &same),
        ("many mini-GOPs", 8, &[("mini_gop_size", "4")], &long),
        ("crf", 8, &[], &crf),
        ("a gate that refuses waves", 8, &[("warp", "3")], &same),
        ("repeats", 10, &[("sef_repeat", "true")], &same),
        ("open-loop keys", 10, &[("open_loop_key", "1")], &same),
        ("temporal layers", 10, &[("max_tlayer_id", "2")], &same),
        ("bitrate", 10, &[], &bitrate),
        ("film grain", 10, &[], &grain),
        ("film grain updates", 8, &SHORT, &updates),
    ];
    for (name, preset, overrides, change) in cases {
        let mut config = config(preset, overrides);
        change(&mut config);
        let expected = encode(&config, None);
        assert_eq!(expected.0.len() as u64, FRAMES, "{name}");
        let in_waves = encode(&config, Some(&(0, 20..22)));
        assert!(in_waves.0 == expected.0, "{name}: in waves");
        with_background(&mut config, |config, context| {
            assert!(encode(config, None) == expected, "{name}: {context}");
        });
    }
}

/// With a long lookahead the frames after a key frame are planned while the coder
/// still has the frames before it. They must not read those, which the noise
/// would show.
#[test]
fn a_waiting_key_frame_empties_the_slots() {
    let mut config = config(10, &[("lookahead_frames", "144")]);
    (config.width, config.height) = (64, 64);
    config.keyint = NonZeroU32::new(150).unwrap();
    let encode = |threads: usize| {
        let mut config = config.clone();
        config.threads = ThreadCount::from(threads);
        let mut encoder = Encoder::new(config.clone()).unwrap();
        for index in 0..300 {
            let noise = |at: u64| (at * 7 + index * 131).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 62;
            let texel = |at: u64| at / 192 * 29 + (at % 64 + index) / 3 * 31;
            let luma: Vec<u8> = (0..64 * 64)
                .map(|at| (50 + texel(at) % 97 + noise(at)) as u8)
                .collect();
            let planes = [(&*luma, 64), (&[128; 32 * 32], 32), (&[128; 32 * 32], 32)];
            let frame = SourceFrame::from_u8(&config, index, planes).unwrap();
            encoder.send_frame(frame).unwrap();
        }
        encoder.flush().unwrap();
        let packets = core::iter::from_fn(|| encoder.receive_packet().unwrap());
        packets.collect::<Vec<_>>()
    };
    let expected = encode(1);
    assert_eq!(expected.len(), 300);
    assert!(encode(4) == expected, "4 threads");
}

/// The capture starts while frames wait or code.
#[test]
fn a_decision_trace_continues_in_order() {
    let in_waves = [&SHORT[..], &[("warp", "3")]].concat();
    for overrides in [&SHORT[..], &in_waves] {
        let mut config = config(8, overrides);
        let expected = encode(&config, Some(&(13, 20..22)));
        let trace = expected.2.as_ref().unwrap();
        assert!(!trace.events.is_empty() && trace.dropped_events == 0);
        config.threads = ThreadCount::from(12);
        let events = encode(&config, Some(&(13, 0..22))).2.unwrap().events;
        let is_frame = |event: &DecisionEvent| matches!(event, DecisionEvent::Frame(_));
        let without_blocks = events.windows(2).any(|pair| pair.iter().all(is_frame));
        assert!(!events.is_empty() && !without_blocks, "{overrides:?}");
        with_background(&mut config, |config, context| {
            assert!(encode(config, Some(&(13, 20..22))) == expected, "{context}");
        });
    }
}

/// A drop stops the threads that code a frame as a cancel does, but it does not
/// cancel the token of the caller.
#[test]
fn a_cancelled_or_dropped_encoder_stops_its_threads() {
    for cancelled in [true, false] {
        let mut config = config(0, &SHORT);
        config.keyint = NonZeroU32::new(2).unwrap();
        config.threads = ThreadCount::from(4);
        let mut encoder = Encoder::new(config.clone()).unwrap();
        let cancel: CancelToken = encoder.cancel_token();
        let delay = encoder.packet_delay().frames;
        let mut first = (0..=delay).filter(|&index| {
            encoder.send_frame(source(&config, index)).unwrap();
            encoder.receive_packet().unwrap().is_some()
        });
        assert!(first.next().is_some(), "no packet after {delay} frames");
        if cancelled {
            cancel.cancel();
            assert!(matches!(encoder.receive_packet(), Err(Error::Cancelled)));
        }
        let start = Instant::now();
        drop(encoder);
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(cancel.is_cancelled(), cancelled);
    }
}

/// The frames that wait for the threads grow with their number, up to a limit for
/// their memory, and one thread holds none.
#[test]
fn the_held_frames_follow_the_threads_and_the_memory() {
    for (preset, threads, keyint, size, held) in [
        (0, 1, 120, 128, 0),
        (0, 2, 120, 128, 480),
        (0, 8, 10, 128, 280),
        (0, 8, 120, 1920, 240),
        (0, 8, 1200, 1920, 0),
        (8, 8, 120, 128, 0),
    ] {
        let mut config = config(preset, &[]);
        (config.width, config.height) = (size, size * 9 / 16);
        config.keyint = NonZeroU32::new(keyint).unwrap();
        config.threads = ThreadCount::from(1);
        let delay = |config: &Config| Encoder::new(config.clone()).unwrap().packet_delay();
        let alone = delay(&config).frames;
        config.threads = ThreadCount::from(threads);
        let found = delay(&config).frames - alone;
        assert_eq!(found, held, "preset {preset}, {threads} threads, {size}");
    }
}
