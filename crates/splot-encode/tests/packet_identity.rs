// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Packet identity, key frame requests and the packet delay through the public API.

#![expect(clippy::unwrap_used, reason = "fails the test")]

use std::num::NonZeroU32;

use splot_decode::{DataProps, Decoder, DecoderSettings, SendStatus};
use splot_encode::{
    Config, Encoder, Error, FirstPass, Packet, Preset, RateControlMode, SourceFrame, SourcePlanes,
    ThreadCount,
};

const FRAMES: u64 = 42;
/// The last request is at the periodic key frame after the request before it.
const REQUESTS: [u64; 4] = [1, 5, 6, 22];

fn config(width: u32, overrides: &[(&str, &str)]) -> Config {
    let mut config = Config::new(width, 64);
    config.preset = Preset::new(10).unwrap();
    config.rate_control = RateControlMode::ConstantQp { qp: 60 };
    config.keyint = NonZeroU32::new(16).unwrap();
    config.threads = ThreadCount::from(1);
    config.preset_overrides = [("reference_layers", "255"), ("tpl_pyramid", "0")]
        .iter()
        .chain(overrides)
        .map(|&(name, value)| (name.to_owned(), value.to_owned()))
        .collect();
    config
}

/// The luma level of input frame `index`; `repeat` makes pairs of equal frames.
fn level(index: u64, repeat: bool) -> u8 {
    let index = if repeat { index / 2 } else { index };
    30 + (7 * index % 210) as u8
}

/// A PTS that repeats and decreases.
fn pts(index: u64) -> u64 {
    100 - index / 3 % 4
}

fn source(config: &Config, index: u64, repeat: bool, requests: &[u64]) -> SourceFrame {
    let width = config.width as usize;
    let luma: Vec<u8> = (0..width * 64)
        .map(|at| level(index, repeat) + (at % width / 8 + at / width / 8) as u8 % 2)
        .collect();
    let chroma = vec![128; width * 16];
    let planes = [
        (&*luma, width),
        (&*chroma, width / 2),
        (&*chroma, width / 2),
    ];
    let frame = SourceFrame::from_u8(config, pts(index), planes).unwrap();
    if requests.contains(&index) {
        frame.with_key_frame()
    } else {
        frame
    }
}

/// Decodes `packets` and returns the submitted display index and the visible
/// samples of each picture, in output order.
fn decode(packets: &[Packet]) -> Vec<(u64, Vec<u8>)> {
    fn drain(decoder: &mut Decoder, pictures: &mut Vec<(u64, Vec<u8>)>) {
        while let Some(picture) = decoder.get_picture().unwrap() {
            let mut samples = Vec::new();
            let frame = picture.decoded_frame().unwrap();
            frame
                .for_each_visible_byte_chunk(picture.simd_backend(), |chunk| samples.extend(chunk));
            pictures.push((picture.props().user_data, samples));
        }
    }
    let mut decoder = Decoder::new(DecoderSettings::default()).unwrap();
    let mut pictures = Vec::new();
    for packet in packets {
        let props = DataProps::default().with_user_data(packet.display_index);
        while decoder.send_data(&packet.data, props).unwrap() == SendStatus::Full {
            drain(&mut decoder, &mut pictures);
        }
        drain(&mut decoder, &mut pictures);
    }
    decoder.drain();
    drain(&mut decoder, &mut pictures);
    pictures
}

/// Asserts that `packets` give the frames `0..FRAMES` once, with their PTS and
/// their samples, and that decoding can start at each random access point.
fn assert_identity(packets: &[Packet], repeat: bool, context: &str) {
    let mut seen: Vec<(u64, u64)> = packets.iter().map(|p| (p.display_index, p.pts)).collect();
    seen.sort_unstable();
    let sent: Vec<(u64, u64)> = (0..FRAMES).map(|index| (index, pts(index))).collect();
    assert_eq!(seen, sent, "{context}: one packet for each frame");
    let pictures = decode(packets);
    assert_eq!(pictures.len(), packets.len(), "{context}");
    for (at, (index, samples)) in pictures.iter().enumerate() {
        assert_eq!(*index, at as u64, "{context}: output order");
        let expected = i16::from(level(*index, repeat));
        let centre = i16::from(samples[0]);
        assert!(
            (centre - expected).abs() <= 3,
            "{context}: frame {index} shows {centre}"
        );
    }
    for (at, packet) in packets.iter().enumerate().filter(|(_, p)| p.random_access) {
        let tail = decode(&packets[at..]);
        let expected = &pictures[packet.display_index as usize..];
        assert!(
            tail == expected,
            "{context}: start at {}",
            packet.display_index
        );
    }
}

fn random_access(packets: &[Packet]) -> Vec<u64> {
    packets
        .iter()
        .filter(|packet| packet.random_access)
        .map(|packet| packet.display_index)
        .collect()
}

#[test]
fn packets_identify_their_frames_and_honour_requests() {
    let hidden = &[("lookahead_frames", "12")][..];
    let implicit = &[("implicit_output", "true")][..];
    let layers = &[("max_tlayer_id", "2")][..];
    let open_loop = &[("open_loop_key", "1")][..];
    let repeats = &[("sef_repeat", "true"), ("mini_gop_size", "4")][..];
    let implicit_repeats = &[
        ("implicit_output", "true"),
        ("reference_layers", "0"),
        ("sef_repeat", "true"),
    ][..];
    let layered_repeats = &[("sef_repeat", "true"), ("max_tlayer_id", "2")][..];
    let switches = &[("switch_frames", "1"), ("switch_type", "2")][..];
    let low_delay = &[
        ("mini_gop_size", "1"),
        ("bitrate_mini_gop_size", "1"),
        ("lookahead_frames", "1"),
    ][..];
    let implicit_runs = &[("implicit_output", "true"), ("reference_layers", "1")][..];
    let low_delay_repeats = &[
        ("sef_repeat", "true"),
        ("mini_gop_size", "1"),
        ("bitrate_mini_gop_size", "1"),
        ("lookahead_frames", "1"),
    ][..];
    for (name, overrides, (delay, reorder)) in [
        ("default", &[][..], (7, 0)),
        ("runs", &[("reference_layers", "0")][..], (19, 0)),
        ("implicit runs", implicit_runs, (19, 2)),
        ("hidden", hidden, (11, 0)),
        ("implicit", implicit, (7, 3)),
        ("layers", layers, (8, 0)),
        ("open loop", open_loop, (7, 0)),
        ("repeats", repeats, (15, 0)),
        ("implicit repeats", implicit_repeats, (15, 3)),
        ("layered repeats", layered_repeats, (16, 0)),
        ("switches", switches, (7, 0)),
        ("low delay", low_delay, (0, 0)),
        ("low delay repeats", low_delay_repeats, (0, 0)),
    ] {
        let config = config(64, overrides);
        let repeat = name.contains("repeats");
        for requests in [&[][..], &REQUESTS] {
            let context = format!("{name} {requests:?}");
            let mut encoder = Encoder::new(config.clone()).unwrap();
            let reported = encoder.packet_delay();
            assert_eq!(
                (reported.frames, reported.reorder),
                (delay, reorder),
                "{context}"
            );
            let input = |index| source(&config, index, repeat, requests);
            let mut packets = Vec::new();
            let mut longest = 0;
            for index in 0..FRAMES {
                encoder.send_frame(input(index)).unwrap();
                while let Some(packet) = encoder.receive_packet().unwrap() {
                    longest = longest.max(index - packet.display_index);
                    packets.push(packet);
                }
            }
            encoder.flush().unwrap();
            while let Some(packet) = encoder.receive_packet().unwrap() {
                packets.push(packet);
            }
            let early = |packet: &Packet, before: &[Packet]| {
                let later = |other: &&Packet| other.display_index > packet.display_index;
                before.iter().filter(later).count() as u32
            };
            let depth = (0..packets.len())
                .map(|at| early(&packets[at], &packets[..at]))
                .max()
                .unwrap();
            assert!(longest <= delay, "{context}: waited {longest} frames");
            assert!(depth <= reorder, "{context}: reorder depth {depth}");
            if !repeat {
                assert_eq!(
                    (longest, depth),
                    (delay, reorder),
                    "{context}: tight bounds"
                );
            }
            if name == "default" {
                assert!(packets.iter().any(|packet| packet.stats.is_empty()));
            }
            for stats in packets.iter().flat_map(|packet| &packet.stats) {
                assert_eq!(stats.pts, pts(stats.display_index), "{context}");
            }
            let points = random_access(&packets);
            assert_eq!(points[0], 0, "{context}");
            for request in requests {
                assert!(points.contains(request), "{context}: {points:?}");
            }
            assert_identity(&packets, repeat, &context);

            let mut config = config.clone();
            config.threads = ThreadCount::from(3);
            let mut encoder = Encoder::new(config).unwrap();
            for index in 0..FRAMES {
                encoder.send_frame(input(index)).unwrap();
            }
            encoder.flush().unwrap();
            for packet in &packets {
                let bulk = encoder.receive_packet().unwrap().unwrap();
                assert!(bulk.data == packet.data, "{context}: bulk input");
            }
            assert!(encoder.receive_packet().unwrap().is_none(), "{context}");
        }
    }
}

#[test]
fn a_reconfiguration_continues_the_identity() {
    let before = config(64, &[]);
    let after = config(96, &[("implicit_output", "true")]);
    let mut encoder = Encoder::new(before.clone()).unwrap();
    for index in 0..11 {
        encoder
            .send_frame(source(&before, index, false, &[10]))
            .unwrap();
    }
    let mut packets = vec![encoder.receive_packet().unwrap().unwrap()];
    packets.extend(encoder.reconfigure(after.clone()).unwrap());
    assert_eq!(packets.len(), 11, "the old sequence is complete");
    assert_eq!(encoder.packet_delay().reorder, 3);
    for index in 11..FRAMES {
        encoder
            .send_frame(source(&after, index, false, &[11]))
            .unwrap();
    }
    encoder.flush().unwrap();
    while let Some(packet) = encoder.receive_packet().unwrap() {
        packets.push(packet);
    }
    assert_eq!(random_access(&packets), [0, 10, 11, 27]);
    assert_identity(&packets, false, "reconfiguration");
}

#[test]
fn the_first_pass_does_not_depend_on_the_pts() {
    let mut config = config(64, &[]);
    config.rate_control = RateControlMode::Vbr { bitrate_kbps: 200 };
    let bits = |repeated: bool| {
        let mut pass = FirstPass::new(&config).unwrap();
        for index in 0..FRAMES {
            let frame = source(&config, index, false, &[]);
            let SourcePlanes::Eight(planes) = frame.planes() else {
                panic!("the configuration has 8 bits");
            };
            let pts = if repeated { pts(index) } else { index };
            pass.send_frame(SourceFrame::from_u8(&config, pts, planes).unwrap())
                .unwrap();
        }
        pass.finish().unwrap()
    };
    assert_eq!(bits(true), bits(false));
}

#[test]
fn rejected_frames_do_not_change_first_pass_sizes() {
    let wrong = source(&config(96, &[]), 0, false, &[]);
    let mut config = config(
        64,
        &[("bitrate_mini_gop_size", "4"), ("sef_repeat", "true")],
    );
    config.rate_control = RateControlMode::Vbr { bitrate_kbps: 200 };
    let input = |index| source(&config, index, true, &REQUESTS);
    let mut encoder = Encoder::new(config.first_pass_config().unwrap()).unwrap();
    for index in 0..FRAMES {
        encoder.send_frame(input(index)).unwrap();
    }
    encoder.flush().unwrap();
    assert!(matches!(
        encoder.send_frame(input(FRAMES)),
        Err(Error::SendAfterFlush)
    ));
    let mut expected = [0; FRAMES as usize];
    let (mut hidden, mut display_only) = (false, false);
    while let Some(packet) = encoder.receive_packet().unwrap() {
        hidden |= packet.stats.len() > 1;
        display_only |= packet.stats.is_empty();
        for stats in packet.stats {
            expected[stats.display_index as usize] += stats.bits;
        }
    }
    assert!(hidden && display_only && expected.contains(&0));
    for threads in [1, 4] {
        let mut settings = config.clone();
        settings.threads = ThreadCount::from(threads);
        for reject in [&[][..], &[0, 10, FRAMES - 1, FRAMES]] {
            let mut pass = FirstPass::new(&settings).unwrap();
            for index in 0..=FRAMES {
                if reject.contains(&index) {
                    assert!(matches!(
                        pass.send_frame(wrong.clone()),
                        Err(Error::FrameConfigMismatch)
                    ));
                }
                if index < FRAMES {
                    pass.send_frame(input(index)).unwrap();
                }
            }
            assert_eq!(
                pass.finish().unwrap(),
                expected,
                "{threads} threads, rejected at {reject:?}"
            );
        }
    }
}

#[test]
fn a_rejected_second_picture_keeps_the_first_pass_complete() {
    let mut config = config(64, &[("mini_gop_size", "1"), ("lookahead_frames", "1")]);
    config.single_picture = true;
    let mut pass = FirstPass::new(&config).unwrap();
    pass.send_frame(source(&config, 0, false, &[])).unwrap();
    assert!(pass.progress().frames() >= 1.0);
    assert!(matches!(
        pass.send_frame(source(&config, 1, false, &[])),
        Err(Error::SecondSinglePicture)
    ));
    assert!(matches!(pass.finish().unwrap().as_slice(), [bits] if *bits > 0));
}
