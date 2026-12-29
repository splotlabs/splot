// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use super::*;
use crate::config::TileLayout;
use crate::preset::{Preset, PresetError};
use crate::test_support::{FakeFrames, Tap};

impl Encoder {
    /// The encoder of `config` on one thread with [`FakeFrames`], which fail at `fail_at`.
    fn with_fake_frames(mut config: Config, fail_at: Option<u64>) -> Result<Self> {
        config.threads = crate::ThreadCount::from(1);
        let mut encoder = Self::new(config)?;
        let other = encoder.other.as_deref_mut().map(|row| &mut row.coder);
        for coder in core::iter::once(&mut encoder.coder).chain(other) {
            coder.fake = Some(FakeFrames { fail_at });
        }
        Ok(encoder)
    }

    /// The encoder whose codings `tap` reads.
    pub(crate) fn with_tap(mut self, tap: Tap) -> Self {
        self.tap = Some(tap);
        self
    }
}

fn encoder(fail_at: Option<u64>, preset: u8) -> Result<Encoder> {
    let mut config = Config::new(4, 4);
    config.keyint = core::num::NonZeroU32::MIN.saturating_add(1);
    config.rate_control = RateControlMode::ConstantQp { qp: 40 };
    config.preset = Preset::new(preset).unwrap_or_default();
    Encoder::with_fake_frames(config, fail_at)
}

fn frame(encoder: &Encoder, pts: u64) -> Result<SourceFrame> {
    SourceFrame::new(
        encoder.config(),
        pts,
        [vec![10; 16], vec![20; 4], vec![30; 4]],
    )
}

fn drain(encoder: &mut Encoder) -> Result<Vec<Packet>> {
    let mut packets = Vec::new();
    while let Some(packet) = encoder.receive_packet()? {
        packets.push(packet);
    }
    Ok(packets)
}

#[test]
fn encodes_flat_frames_through_the_public_api() -> Result<()> {
    assert!(matches!(
        Encoder::new(Config::new(0, 64)),
        Err(Error::InvalidDimensions { .. })
    ));
    let config = Config::new(40, 24);
    let mut encoder = Encoder::new(config.clone())?;
    for pts in 0..2 {
        let planes = [vec![90; 40 * 24], vec![128; 20 * 12], vec![160; 20 * 12]];
        encoder.send_frame(SourceFrame::new(&config, pts, planes)?)?;
    }
    encoder.flush()?;
    let packets = drain(&mut encoder)?;
    assert_eq!(packets.len(), 2);
    for (pts, packet) in packets.iter().enumerate() {
        assert_eq!(packet.pts, pts as u64);
        assert!(packet.stats[0].psnr_y > 40.0, "{:?}", packet.stats);
    }
    let types: Vec<_> = packets.iter().map(|packet| packet.frame_type).collect();
    assert_eq!(types, [FrameType::Key, FrameType::Inter]);
    Ok(())
}

/// The low-delay overrides: every frame is coded and shown as soon as it
/// is sent, in display order.
#[test]
fn mini_gop_and_lookahead_of_one_emit_each_frame_at_once() -> Result<()> {
    let mut config = encoder(None, 6)?.config().clone();
    config.keyint = Config::DEFAULT_KEYINT;
    config.preset_overrides = vec![
        ("mini_gop_size".into(), "1".into()),
        ("bitrate_mini_gop_size".into(), "1".into()),
        ("lookahead_frames".into(), "1".into()),
    ];
    let mut encoder = Encoder::with_fake_frames(config, None)?;
    for pts in 0..6 {
        encoder.send_frame(frame(&encoder, pts)?)?;
        let packet = encoder.receive_packet()?.ok_or(Error::Failed)?;
        assert_eq!((packet.pts, packet.data[1]), (pts, pts as u8));
        assert!(encoder.receive_packet()?.is_none());
    }
    Ok(())
}

/// A resized stream takes input-size frames, codes them at 8/16 of the
/// size with every loop filter, and decodes to the coded size; the stats
/// compare the recon with the resized source.
#[test]
fn resized_streams_code_input_frames_at_the_scaled_size() -> Result<()> {
    let mut config = Config::new(67, 48);
    config.resize_denominator = Some(16);
    config.keyint = core::num::NonZeroU32::MIN.saturating_add(1);
    let coded = config.coded();
    assert_eq!((coded.width, coded.height), (34, 24));
    let mut encoder = Encoder::new(config.clone())?;
    let small = SourceFrame::new(
        &coded,
        0,
        [vec![0; 34 * 24], vec![0; 17 * 12], vec![0; 17 * 12]],
    )?;
    assert!(matches!(
        encoder.send_frame(small),
        Err(Error::FrameConfigMismatch)
    ));
    let sizes = config.plane_sizes()?;
    for pts in 0..3u16 {
        let planes = core::array::from_fn(|plane| {
            let (w, h) = (sizes[plane].width(), sizes[plane].height());
            (0..w * h)
                .map(|i| (60 + i % w + (i / w) * 2 + usize::from(pts) * 5) as u16)
                .collect()
        });
        encoder.send_frame(SourceFrame::new(&config, u64::from(pts), planes)?)?;
    }
    encoder.flush()?;
    let packets = drain(&mut encoder)?;
    let stream: Vec<u8> = packets.iter().flat_map(|p| p.data.clone()).collect();
    assert_eq!(
        crate::test_support::decode(&stream).len(),
        3 * (34 * 24 + 2 * 17 * 12)
    );
    assert!(
        packets.iter().all(|p| p.stats[0].psnr_y > 35.0),
        "{packets:?}"
    );
    Ok(())
}

/// The stream of three flat 40x24 frames at preset 6 with `overrides`.
fn stream_with(overrides: &[(&str, &str)]) -> Result<Vec<u8>> {
    let mut config = Config::new(40, 24);
    config.preset_overrides = overrides
        .iter()
        .map(|&(field, value)| (field.into(), value.into()))
        .collect();
    let mut encoder = Encoder::new(config.clone())?;
    for pts in 0..3 {
        let planes = [
            vec![90 + pts as u16; 40 * 24],
            vec![128; 20 * 12],
            vec![160; 20 * 12],
        ];
        encoder.send_frame(SourceFrame::new(&config, pts, planes)?)?;
    }
    encoder.flush()?;
    Ok(drain(&mut encoder)?
        .into_iter()
        .flat_map(|packet| packet.data)
        .collect())
}

#[test]
fn preset_overrides_change_the_stream() -> Result<()> {
    let plain = stream_with(&[])?;
    assert_eq!(
        stream_with(&[("max_block_log2", "6"), ("mini_gop_size", "4")])?,
        plain
    );
    assert_ne!(stream_with(&[("max_block_log2", "7")])?, plain);
    let ippp = [("mini_gop_size", "1"), ("bitrate_mini_gop_size", "1")];
    assert_ne!(stream_with(&ippp)?, plain);
    assert!(matches!(
        stream_with(&[("mini_gop", "1")]),
        Err(Error::Preset(error)) if matches!(*error, PresetError::UnknownField { .. })
    ));
    assert!(matches!(
        stream_with(&[("mini_gop_size", "x")]),
        Err(Error::Preset(error)) if matches!(*error, PresetError::InvalidValue { .. })
    ));
    Ok(())
}

#[test]
fn codes_frames_in_order_with_stats() -> Result<()> {
    let mut encoder = encoder(None, Preset::MAX)?;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink_seen = Arc::clone(&seen);
    encoder.set_stats_sink(Box::new(move |stats| {
        if let Ok(mut seen) = sink_seen.lock() {
            seen.push(stats.frame_index);
        }
    }));
    assert_eq!(encoder.receive_packet()?, None);
    for pts in [5, 6, 7] {
        let frame = frame(&encoder, pts)?;
        encoder.send_frame(frame)?;
    }
    encoder.flush()?;
    let packets = drain(&mut encoder)?;
    let types: Vec<_> = packets.iter().map(|p| (p.pts, p.frame_type)).collect();
    assert_eq!(
        types,
        [
            (5, FrameType::Key),
            (6, FrameType::Inter),
            (7, FrameType::Key)
        ]
    );
    let stats = packets[1].stats[0];
    assert_eq!((stats.frame_index, stats.pts), (1, 6));
    assert_eq!((stats.qp, stats.bits), (40, 24));
    assert!((stats.psnr_y - 48.130_803_608).abs() < 1e-6);
    assert_eq!(packets[2].data, [0xd0, 2, 40]);
    assert_eq!(seen.lock().map(|s| s.clone()).ok(), Some(vec![0, 1, 2]));
    Ok(())
}

/// The first key frame selects one row for the planner, the lookahead, the
/// sequence tools and the frame coder: a stream that selects a row is the
/// stream of an encoder that has only this row. The packet delay is the one of
/// the slower row.
#[test]
fn the_first_key_frame_selects_one_row_for_the_sequence() -> Result<()> {
    let mut config = Config::new(64, 64);
    config.preset = Preset::new(10)?;
    config.threads = crate::ThreadCount::from(1);
    let [natural, screen] = config.validated_presets(|_, _| {})?;
    let screen = PresetParams {
        mini_gop_size: 4,
        bitrate_mini_gop_size: 1,
        lookahead_frames: 4,
        reference_layers: u8::MAX,
        tf_frames: crate::preset::Levels::all(2),
        tcq: crate::preset::Levels::all(true),
        ..screen
    };
    let stream = |rows: &[PresetParams; 2], text: Option<usize>| -> Result<_> {
        let rate_control = rate_controller(&config)?;
        let mut encoder = Encoder::open(config.clone(), rows, rate_control, false)?;
        for pts in 0..9 {
            let luma = (0..64 * 64).map(|i| match (i % 64 + 2 * pts, i / 64) {
                _ if text.is_some_and(|start| pts < start) => 16,
                (x, y) if text.is_some() => 20 + 210 * u16::from((x * 7 + y * 3) % 11 < 3),
                (x, y) => 60 + ((x * 37 + y * 91 + x * y * 13) % 97) as u16,
            });
            let planes = [luma.collect(), vec![128; 32 * 32], vec![128; 32 * 32]];
            encoder.send_frame(SourceFrame::new(&config, pts as u64, planes)?)?;
        }
        let delay = encoder.packet_delay();
        encoder.flush()?;
        Ok((drain(&mut encoder)?, delay))
    };
    let rows = [natural, screen];
    for (text, row) in [(None, natural), (Some(0), screen), (Some(3), screen)] {
        let (packets, delay) = stream(&rows, text)?;
        assert_eq!(packets, stream(&[row; 2], text)?.0, "text from {text:?}");
        assert_eq!(delay, stream(&[natural; 2], text)?.1, "text from {text:?}");
        assert!(delay.frames > stream(&[screen; 2], text)?.1.frames);
    }
    Ok(())
}

/// A mini-GOP of 4 waits for its frames and packs hidden frames with the
/// next output: coding order 4 2 1 [2] 3 [4], with 4 and 2 hidden in slots 1 and 2.
#[test]
fn packs_hidden_frames_into_the_next_output_unit() -> Result<()> {
    let mut config = encoder(None, 6)?.config().clone();
    config.keyint = Config::DEFAULT_KEYINT;
    config.preset_overrides = [
        ("mini_gop_size", "4"),
        ("lookahead_frames", "4"),
        ("reference_layers", "255"),
        ("tpl_pyramid", "0"),
    ]
    .map(|(field, value)| (field.to_owned(), value.to_owned()))
    .into();
    let mut encoder = Encoder::with_fake_frames(config, None)?;
    for pts in 0..4 {
        let frame = frame(&encoder, pts)?;
        encoder.send_frame(frame)?;
    }
    let key = drain(&mut encoder)?;
    assert_eq!(key.len(), 1, "the mini-GOP after the key frame waits");
    let frame = frame(&encoder, 4)?;
    encoder.send_frame(frame)?;
    encoder.flush()?;
    let packets = drain(&mut encoder)?;
    let data: Vec<_> = packets.iter().map(|p| p.data.clone()).collect();
    assert_eq!(
        data,
        [
            vec![0xd0, 1, 40, 2, 40, 3, 40],
            vec![0xd0, 0x5e, 2],
            vec![0xd0, 4, 40],
            vec![0xd0, 0x5e, 1],
        ]
    );
    let pts: Vec<_> = packets.iter().map(|p| p.pts).collect();
    assert_eq!(pts, [1, 2, 3, 4]);
    let stats: Vec<Vec<u64>> = packets
        .iter()
        .map(|p| p.stats.iter().map(|s| s.pts).collect())
        .collect();
    assert_eq!(stats, [vec![4, 2, 1], vec![], vec![3], vec![]]);
    Ok(())
}

/// A call codes the frames its packet needs and no more: of a mini-GOP of 8, the unit of frame 1
/// needs frames 8, 4 and 2 too.
#[test]
fn a_call_codes_only_the_frames_of_its_packet() -> Result<()> {
    let mut config = encoder(None, 6)?.config().clone();
    config.preset_overrides = crate::test_support::tool_overrides(6);
    config.keyint = Config::DEFAULT_KEYINT;
    let mut encoder = Encoder::with_fake_frames(config, None)?;
    let progress = encoder.progress();
    for pts in 0..9 {
        encoder.send_frame(frame(&encoder, pts)?)?;
    }
    encoder.flush()?;
    let mut coded = Vec::new();
    while let Some(packet) = encoder.receive_packet()? {
        coded.push((packet.pts, progress.frames() as u64));
    }
    let expected = [1, 5, 5, 6, 6, 8, 8, 9, 9];
    assert!(coded.into_iter().eq((0..).zip(expected)));
    Ok(())
}

/// The superblocks of a frame add up to one frame before its commit, and
/// the count is whole after it.
#[test]
fn progress_counts_the_superblocks_of_a_frame() -> Result<()> {
    let mut config = Config::new(320, 192);
    config.preset = Preset::new(Preset::MAX)?;
    let mut encoder = Encoder::new(config.clone())?;
    let progress = encoder.progress();
    let at_commit = Arc::new(Mutex::new(Vec::new()));
    let (seen, sink_progress) = (Arc::clone(&at_commit), progress.clone());
    encoder.set_stats_sink(Box::new(move |_| {
        if let Ok(mut seen) = seen.lock() {
            seen.push(sink_progress.frames());
        }
    }));
    let planes = [
        vec![90; 320 * 192],
        vec![128; 160 * 96],
        vec![160; 160 * 96],
    ];
    encoder.send_frame(SourceFrame::new(&config, 0, planes)?)?;
    encoder.flush()?;
    assert_eq!(progress.frames().to_bits(), 0f64.to_bits());
    assert_eq!(drain(&mut encoder)?.len(), 1);
    let at_commit = at_commit.lock().map(|seen| seen.clone()).ok();
    let [searched] = at_commit.as_deref().unwrap_or(&[]) else {
        return Err(Error::Failed);
    };
    assert!((0.999..=1.0).contains(searched), "{searched}");
    assert_eq!(progress.frames().to_bits(), 1f64.to_bits());
    Ok(())
}

/// Codes 24 frames of a 64x64 texture panning by `shift` samples a
/// frame, with a new texture from frame `cut`, through the fake coder.
fn textured(rate_control: RateControlMode, shift: usize, cut: u64) -> Result<Vec<Packet>> {
    let mut config = Config::new(64, 64);
    config.rate_control = rate_control;
    config.preset_overrides = crate::test_support::tool_overrides(6);
    let mut encoder = Encoder::with_fake_frames(config.clone(), None)?;
    for pts in 0..24 {
        let scene = u32::from(pts >= cut);
        let frame = crate::lookahead::tests::frame(&config, pts, shift * pts as usize, scene);
        encoder.send_frame(frame)?;
    }
    encoder.flush()?;
    drain(&mut encoder)
}

#[test]
fn a_scene_cut_starts_a_key_frame() -> Result<()> {
    let packets = textured(RateControlMode::ConstantQp { qp: 40 }, 2, 19)?;
    let keys: Vec<u64> = packets
        .iter()
        .filter(|packet| packet.frame_type == FrameType::Key)
        .map(|packet| packet.pts)
        .collect();
    assert_eq!(keys, [0, 19]);
    Ok(())
}

/// The key frames and the bytes of 40 frames of `config` through the fake
/// coder, drained after every `chunk` frames.
fn cut_stream(
    config: &Config,
    content: &dyn Fn(u64) -> SourceFrame,
    chunk: u64,
) -> Result<(Vec<u64>, Vec<u8>)> {
    let mut encoder = Encoder::with_fake_frames(config.clone(), None)?;
    let mut packets = Vec::new();
    for pts in 0..40 {
        encoder.send_frame(content(pts))?;
        if (pts + 1) % chunk == 0 {
            packets.extend(drain(&mut encoder)?);
        }
    }
    encoder.flush()?;
    packets.extend(drain(&mut encoder)?);
    let keys = packets.iter().filter(|p| p.frame_type == FrameType::Key);
    let keys = keys.map(|packet| packet.display_index).collect();
    Ok((keys, packets.into_iter().flat_map(|p| p.data).collect()))
}

/// A cut starts a key frame at each place of a mini-GOP and of the lookahead.
/// A flash, one frame between two frames of a scene, does not, unless it has a
/// key request or the encoder codes it before the next frame arrives. The call
/// pattern changes no decision, also when a cut follows the flash.
#[test]
fn a_flash_starts_no_key_frame() -> Result<()> {
    let low_delay = [
        ("mini_gop_size", "1"),
        ("bitrate_mini_gop_size", "1"),
        ("lookahead_frames", "1"),
    ];
    let rows = [
        (0, &[][..]),
        (6, &[]),
        (8, &[]),
        (6, &[("sef_repeat", "true")]),
        (6, &low_delay),
    ];
    for (preset, overrides) in rows {
        let mut config = Config::new(64, 64);
        config.preset = Preset::new(preset)?;
        config.rate_control = RateControlMode::Crf { crf: 30 };
        let named = |&(name, value): &(&str, &str)| (name.to_owned(), value.to_owned());
        config.preset_overrides = overrides.iter().map(named).collect();
        let waits = overrides.len() < low_delay.len();
        for at in [16, 17, 20, 24, 29, 31, 32, 33] {
            for case in ["cut", "flash", "flash with a request", "flash and cut"] {
                let content = |pts| {
                    let still = overrides.len() == 1 && (3..7).contains(&pts);
                    let shift = 2 * if still { 2 } else { pts as usize };
                    let scene = match case {
                        "cut" => u32::from(pts >= at),
                        "flash and cut" if pts >= at + 2 => 3,
                        _ => u32::from(pts == at),
                    };
                    let frame = crate::lookahead::tests::frame(&config, pts, shift, scene);
                    if case == "flash with a request" && pts == at {
                        return frame.with_key_frame();
                    }
                    frame
                };
                let keys = match case {
                    "flash" if waits => vec![0],
                    "flash and cut" if waits => vec![0, at + 2],
                    _ => vec![0, at],
                };
                let context = format!("preset {preset} {overrides:?} {case} at {at}");
                let each = cut_stream(&config, &content, 1)?;
                assert_eq!(each.0, keys, "{context}");
                for chunk in [2, 40] {
                    let other = cut_stream(&config, &content, chunk)?;
                    assert!(each == other, "{context} chunk {chunk}: {:?}", other.0);
                }
            }
        }
    }
    Ok(())
}

/// Changes of the scene that take several frames, each with its key frames. A
/// flash or a fade starts none. A scene starts after a frame that blends it with
/// the scene before, and a still one where a fade is complete, when the lookahead
/// shows its first 9 frames. The call pattern changes no decision.
#[test]
fn a_change_over_several_frames_starts_at_most_one_key_frame() -> Result<()> {
    use crate::lookahead::tests::{BLEND, shot};
    type Content<'a> = &'a dyn Fn(u64) -> (u32, usize);
    let fade = |pts: u64| match pts {
        ..8 => (0, 16),
        8..16 => (0, 30 - 2 * pts as usize),
        16 => (0, 0),
        _ => (1, 16.min(2 * (pts as usize - 16))),
    };
    let flash = |frames: u64| move |pts| (u32::from((20..20 + frames).contains(&pts)), 16);
    let blend = |pts: u64| match pts {
        ..20 => (0, 16),
        20 => (BLEND, 16),
        _ => (1000, 16),
    };
    let cases: [(&str, Content<'_>, usize, &[u64]); 6] = [
        ("flash of 2", &flash(2), 2, &[0]),
        ("flash of 3", &flash(3), 2, &[0]),
        ("flash of 4", &flash(4), 2, &[0]),
        ("blend", &blend, 2, &[0, 21]),
        ("fade to a still scene", &fade, 0, &[0, 24]),
        ("fade to a pan", &fade, 3, &[0]),
    ];
    let crf = RateControlMode::Crf { crf: 30 };
    let vbr = RateControlMode::Vbr { bitrate_kbps: 300 };
    for (preset, rate_control) in [(0, crf), (6, crf), (8, crf), (10, crf), (8, vbr)] {
        let mut config = Config::new(128, 128);
        config.preset = Preset::new(preset)?;
        config.rate_control = rate_control;
        for (case, content, pan, keys) in cases {
            let keys = if preset == 10 && pan == 0 { &[0] } else { keys };
            let content = |pts| shot(&config, pts, pan * pts as usize, content(pts));
            let each = cut_stream(&config, &content, 1)?;
            assert_eq!(each.0, keys, "preset {preset} {case}");
            let once = cut_stream(&config, &content, 40)?;
            assert!(each == once, "preset {preset} {case}: {:?}", once.0);
        }
    }
    Ok(())
}

/// Fresh noise in every frame predicts badly from the frame before, like
/// a cut, but no worse than the frame before did: only frame 0 is a key.
#[test]
fn noise_makes_no_scene_cuts() -> Result<()> {
    let config = Config::new(64, 64);
    let mut encoder = Encoder::with_fake_frames(config.clone(), None)?;
    let mut random = xorshift(5);
    for pts in 0..12 {
        let sizes = config.plane_sizes()?;
        let planes = core::array::from_fn(|plane| {
            (0..sizes[plane].width() * sizes[plane].height())
                .map(|_| 16 + 37 * random() as u16)
                .collect()
        });
        encoder.send_frame(SourceFrame::new(&config, pts, planes)?)?;
    }
    encoder.flush()?;
    let keys = drain(&mut encoder)?
        .iter()
        .filter(|packet| packet.frame_type == FrameType::Key)
        .count();
    assert_eq!(keys, 1);
    Ok(())
}

/// On static content the alt-ref of each mini-GOP of 8 gets a finer
/// quantizer than its middle frame, that one than the quarter frames, and
/// those than the leaves.
#[test]
fn crf_gives_referenced_frames_lower_qindex_on_static_content() -> Result<()> {
    let packets = textured(RateControlMode::Crf { crf: 30 }, 0, u64::MAX)?;
    let qp: BTreeMap<u64, u16> = packets
        .iter()
        .flat_map(|packet| &packet.stats)
        .map(|stats| (stats.pts, stats.qp))
        .collect();
    let layers = [8, 4, 2, 1].map(|display| qp[&display]);
    assert!(layers.is_sorted_by(|a, b| a < b), "{qp:?}");
    assert_eq!(qp[&1], qp[&3], "{qp:?}");
    assert!(qp[&0] < qp[&2], "{qp:?}");
    Ok(())
}

/// The motion search of a window reads the last coded frame, the past
/// reference of the window's first coded frame. A window of six frames
/// over mini-GOPs of four plans frame 11 against frame 8 only after 8 is
/// coded; on a pan frame 11 then costs far less than intra.
#[test]
fn a_window_searches_against_the_last_coded_frame() -> Result<()> {
    let mut config = Config::new(64, 64);
    config.preset_overrides = [("lookahead_frames", "6"), ("mini_gop_size", "4")]
        .map(|(field, value)| (field.to_owned(), value.to_owned()))
        .into();
    let mut encoder = Encoder::with_fake_frames(config.clone(), None)?;
    for pts in 0..12 {
        encoder.send_frame(crate::lookahead::tests::frame(
            &config,
            pts,
            2 * pts as usize,
            0,
        ))?;
    }
    encoder.flush()?;
    drain(&mut encoder)?;
    let last = encoder
        .window
        .iter()
        .max_by_key(|info| info.display_index)
        .copied();
    let last = last.ok_or(Error::Failed)?;
    assert_eq!(
        (last.display_index, last.frame_type),
        (11, FrameType::Inter)
    );
    let intra = encoder.lookahead.intra(11).ok_or(Error::Failed)?;
    let intra: u64 = intra.iter().map(|&cost| u64::from(cost.max(128))).sum();
    assert!(
        last.complexity * 2 < intra,
        "{} vs intra {intra}",
        last.complexity
    );
    Ok(())
}

/// Encodes 48 panning frames `width` wide in `tiles` with a cut at 33, right
/// after the frames that a plan reads,
/// sending them `sends` at a time and then receiving up to `receives`
/// packets, until the input ends.
fn interleaved(
    (rate_control, width, tiles): (RateControlMode, u32, TileLayout),
    mut sends: impl FnMut() -> usize,
    mut receives: impl FnMut() -> usize,
) -> Result<Vec<u8>> {
    let mut config = Config::new(width, 16);
    config.rate_control = rate_control;
    config.tiles = tiles;
    config.preset = Preset::new(9).unwrap_or_default();
    let mut encoder = Encoder::new(config.clone())?;
    let mut bytes = Vec::new();
    let mut next = 0;
    while next < 48 {
        for _ in 0..sends() {
            if next < 48 {
                let scene = u32::from(next >= 33);
                let frame = crate::lookahead::tests::frame(&config, next, 2 * next as usize, scene);
                encoder.send_frame(frame)?;
                next += 1;
            }
        }
        for _ in 0..receives() {
            let Some(packet) = encoder.receive_packet()? else {
                break;
            };
            bytes.extend(packet.data);
        }
    }
    encoder.flush()?;
    for packet in drain(&mut encoder)? {
        bytes.extend(packet.data);
    }
    assert_eq!(encoder.progress().frames().to_bits(), 48f64.to_bits());
    Ok(bytes)
}

/// Pseudo-random counts in `0..6`.
fn xorshift(mut state: u32) -> impl FnMut() -> usize {
    move || {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        (state % 6) as usize
    }
}

/// One send and a full drain per frame, every send before the flush, and
/// random interleavings all give the same bytes; the VBR case codes two
/// tiles in parallel.
#[test]
fn output_does_not_depend_on_the_call_pattern() -> Result<()> {
    let one = TileLayout::default();
    let two = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 0,
    };
    let cbr = RateControlMode::Cbr {
        bitrate_kbps: 60,
        buffer_ms: 1000,
        initial_ms: 500,
    };
    for mode in [
        (RateControlMode::Crf { crf: 30 }, 48, one.clone()),
        (RateControlMode::Vbr { bitrate_kbps: 90 }, 72, two),
        (cbr, 48, one),
    ] {
        let per_frame = interleaved(mode.clone(), || 1, || usize::MAX)?;
        assert!(!per_frame.is_empty());
        assert!(
            per_frame == interleaved(mode.clone(), || 48, || 0)?,
            "{mode:?}"
        );
        for seed in [1, 7, 12_345] {
            let random = interleaved(mode.clone(), xorshift(seed), xorshift(seed + 99))?;
            assert!(per_frame == random, "{mode:?} seed {seed}");
        }
    }
    Ok(())
}

/// Asks for a qindex above `MaxQ` and records the show-existing bits.
struct Recorder(Arc<Mutex<Vec<u64>>>);

impl RateController for Recorder {
    fn frame_qp(&mut self, _info: &FramePlanInfo) -> u16 {
        u16::MAX
    }

    fn update(&mut self, _stats: &FrameStats) {}

    fn update_show_existing(&mut self, bits: u64) {
        if let Ok(mut seen) = self.0.lock() {
            seen.push(bits);
        }
    }
}

#[test]
fn weighted_screen_start_is_local_to_the_first_base_estimate() -> Result<()> {
    let mut config = Config::new(64, 64);
    config.bit_depth = BitDepth::Ten;
    config.rate_control = RateControlMode::Vbr { bitrate_kbps: 96 };
    config.first_pass = vec![48, 96];
    let mut encoder = Encoder::new(config)?;
    encoder.lookahead.is_screen = true;
    assert_eq!(encoder.base_qindex_estimate(), 151);
    encoder.screen_depth_start = true;
    assert_eq!(encoder.base_qindex_estimate(), 175);
    encoder.lookahead.is_screen = false;
    assert_eq!(encoder.base_qindex_estimate(), 151);
    encoder.lookahead.is_screen = true;
    encoder.last_qindex = Some(91);
    assert_eq!(encoder.base_qindex_estimate(), 91);
    Ok(())
}

/// A caller's rate controller gets every show-existing unit's bits, and
/// its qindex is clamped to `MaxQ`.
#[test]
fn custom_rate_controller_sees_show_existing_bits() -> Result<()> {
    let mut config = Config::new(16, 16);
    config.preset = Preset::new(6)?;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut encoder =
        Encoder::with_rate_controller(config.clone(), Box::new(Recorder(Arc::clone(&seen))))?;
    for pts in 0..5 {
        let planes = [vec![90; 256], vec![128; 64], vec![160; 64]];
        encoder.send_frame(SourceFrame::new(&config, pts, planes)?)?;
    }
    encoder.flush()?;
    let packets = drain(&mut encoder)?;
    let shown: Vec<u64> = packets
        .iter()
        .filter(|packet| packet.stats.is_empty())
        .map(|packet| packet.data.len() as u64 * 8)
        .collect();
    assert_eq!(shown.len(), 2);
    assert_eq!(seen.lock().map(|seen| seen.clone()).ok(), Some(shown));
    assert!(packets.iter().flat_map(|p| &p.stats).all(|s| s.qp == 255));
    assert_eq!(
        encoder.base_qindex_estimate(),
        255,
        "not that of the config"
    );
    Ok(())
}

/// Records each frame it gives a qindex, with the number of updates before.
#[derive(Default)]
struct Feedback {
    updates: usize,
    requests: Arc<Mutex<Vec<(u64, usize)>>>,
}

impl RateController for Feedback {
    fn frame_qp(&mut self, info: &FramePlanInfo) -> u16 {
        if let Ok(mut requests) = self.requests.lock() {
            requests.push((info.display_index, self.updates));
        }
        160
    }

    fn update(&mut self, _stats: &FrameStats) {
        self.updates += 1;
    }
}

/// A caller's rate controller gets the result of each reference frame before
/// it gives a qindex to a frame that reads it, at a preset that codes the
/// frames of two mini-GOPs at the same time with its own controllers.
#[test]
fn custom_rate_controller_gets_each_reference_before_the_next_wave() -> Result<()> {
    let mut config = Config::new(16, 16);
    config.preset = Preset::new(6)?;
    config.preset_overrides = vec![("reference_layers".into(), "1".into())];
    let control = Feedback::default();
    let requests = Arc::clone(&control.requests);
    let mut encoder = Encoder::with_rate_controller(config.clone(), Box::new(control))?;
    for pts in 0..17 {
        let planes = [vec![90; 256], vec![128; 64], vec![160; 64]];
        encoder.send_frame(SourceFrame::new(&config, pts, planes)?)?;
    }
    encoder.flush()?;
    drain(&mut encoder)?;
    let requests = requests.lock().map(|seen| seen.clone()).unwrap_or_default();
    let updates = |display| requests.iter().find(|(frame, _)| *frame == display);
    for expected in [(8, 1), (4, 2), (1, 3), (12, 10), (9, 11)] {
        assert_eq!(updates(expected.0), Some(&expected), "{requests:?}");
    }
    Ok(())
}

/// The lookahead sets the packet delay: two mini-GOPs of 32 or 8 frames and four
/// frames after them. With a bitrate every preset looks 58 frames ahead, past the
/// next key too.
#[test]
fn the_mini_gop_size_sets_the_packet_delay() -> Result<()> {
    for (preset, expected) in [(6, 67), (10, 19)] {
        let mut config = Config::new(16, 16);
        config.preset = Preset::new(preset)?;
        let delay = Encoder::new(config)?.packet_delay().frames;
        assert_eq!(delay, expected, "preset {preset}");
    }
    for (preset, keyint) in (0..=Preset::MAX).flat_map(|preset| [(preset, 119), (preset, 23)]) {
        let mut config = Config::new(16, 16);
        config.preset = Preset::new(preset)?;
        config.keyint = core::num::NonZeroU32::MIN.saturating_add(keyint);
        config.rate_control = RateControlMode::Vbr { bitrate_kbps: 200 };
        let delay = Encoder::new(config)?.packet_delay().frames;
        assert_eq!(delay, 57, "VBR, preset {preset}");
    }
    let mut config = Config::new(16, 16);
    config.rate_control = RateControlMode::Vbr { bitrate_kbps: 200 };
    config.preset_overrides = ["lookahead_frames", "mini_gop_size", "bitrate_mini_gop_size"]
        .map(|field| (field.to_owned(), "32".to_owned()))
        .to_vec();
    let delay = Encoder::new(config)?.packet_delay().frames;
    assert_eq!(delay, 105, "VBR, mini-GOPs of 32");
    Ok(())
}

/// A CBR mini-GOP has no more frames than the decoder buffer holds: the first base
/// frame after the key is as far ahead as the largest power of two that fits. The
/// lookahead keeps its 58 frames. p10 has slots for at most 8 frames.
#[test]
fn the_cbr_buffer_limits_the_mini_gop() -> Result<()> {
    for (buffer_ms, frame_rate, expected) in [
        (1000, (30, 1), 16),
        (500, (30, 1), 8),
        (250, (30, 1), 4),
        (250, (30000, 1001), 4),
        (250, (60, 1), 8),
        (100, (30, 1), 2),
        (40, (30, 1), 1),
    ] {
        let mut config = Config::new(16, 16);
        config.frame_rate = frame_rate;
        config.rate_control = RateControlMode::Cbr {
            bitrate_kbps: 200,
            buffer_ms,
            initial_ms: buffer_ms,
        };
        for preset in 0..Preset::MAX {
            config.preset = Preset::new(preset)?;
            let case = format!("{buffer_ms} ms at {frame_rate:?}, preset {preset}");
            let params = config.resolve()?.normal.params;
            let planner = gop_planner(&config, &params)?;
            assert_eq!(planner.mini_gop_size(), expected, "{case}");
            let delay = Encoder::new(config.clone())?.packet_delay().frames;
            assert_eq!(delay, 57, "{case}");
        }
    }
    Ok(())
}

/// With a target bitrate the rate controller sees each frame of the lookahead,
/// past two mini-GOPs and past key frames, with the end of its own key group.
#[test]
fn a_target_bitrate_plans_the_whole_lookahead() -> Result<()> {
    let bitrate_kbps = 200;
    let cbr = RateControlMode::Cbr {
        bitrate_kbps,
        buffer_ms: 1000,
        initial_ms: 500,
    };
    for (mode, preset) in [RateControlMode::Vbr { bitrate_kbps }, cbr]
        .into_iter()
        .flat_map(|mode| [5, 7, 9].map(|preset| (mode, preset)))
    {
        let mut config = Config::new(4, 4);
        config.rate_control = mode;
        config.preset = Preset::new(preset)?;
        config.keyint = core::num::NonZeroU32::MIN.saturating_add(39);
        let lookahead = ("lookahead_frames".to_owned(), "60".to_owned());
        config.preset_overrides.push(lookahead);
        let mut encoder = Encoder::new(config)?;
        for pts in 0..60 {
            let next = frame(&encoder, pts)?;
            encoder.send_frame(next)?;
        }
        assert!(encoder.receive_packet()?.is_some());
        let ends = |end| encoder.window.iter().filter(|f| f.group_end == end).count();
        assert_eq!((ends(40), ends(80)), (40, 20), "{mode}, preset {preset}");
    }
    Ok(())
}

#[test]
fn state_machine_rejects_invalid_operations() -> Result<()> {
    let mut encoder = encoder(Some(0), Preset::MAX)?;
    let mut other = Config::new(8, 4);
    other.rate_control = RateControlMode::ConstantQp { qp: 40 };
    let wrong = SourceFrame::new(&other, 0, [vec![0; 32], vec![0; 8], vec![0; 8]])?;
    assert!(matches!(
        encoder.send_frame(wrong),
        Err(Error::FrameConfigMismatch)
    ));
    let first = frame(&encoder, 0)?;
    encoder.send_frame(first)?;
    encoder.flush()?;
    let late = frame(&encoder, 1)?;
    assert!(matches!(
        encoder.send_frame(late),
        Err(Error::SendAfterFlush)
    ));
    assert!(matches!(
        encoder.receive_packet(),
        Err(Error::Unsupported { .. })
    ));
    assert!(matches!(encoder.receive_packet(), Err(Error::Failed)));
    assert!(matches!(encoder.flush(), Err(Error::Failed)));
    Ok(())
}

/// Under hidden-frame repacking, an unclosed key TU reports `crosses = true`
/// and reserves room for the hidden frames the next mini-GOP will append
/// before the deferred show-existing output closes the TU.
#[test]
fn repacked_tu_reserves_buffer_for_next_mini_gop_hidden_frames() -> Result<()> {
    let mut planner = GopPlanner::new(core::num::NonZeroU32::new(60).unwrap(), 8)
        .with_max_tlayer_id(2)
        .with_implicit_output(false);
    let key_steps = planner.plan(1)?;
    assert_eq!(frames_later_in_unit(&key_steps), ((0, 1), true));
    assert_eq!(planner.next_hidden_before_flush(8, false), 3);
    assert_eq!(planner.next_hidden_before_flush(4, true), 2);
    assert_eq!(planner.next_hidden_before_flush(1, true), 1);
    assert_eq!(planner.next_hidden_before_flush(0, true), 0);
    let next_steps = planner.plan(8)?;
    let hidden_before_sef = next_steps
        .iter()
        .take_while(|step| step.output().is_none())
        .count() as u64;
    assert_eq!(hidden_before_sef, 3);
    Ok(())
}
