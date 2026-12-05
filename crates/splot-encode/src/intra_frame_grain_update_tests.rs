// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Per-frame film grain model slot updates (`--film-grain-update`, `fgm_id`
//! `0..=7`, § 5.14, § 5.18.10.1, § 7.3.8.8).

use super::*;
use crate::encoder::{Encoder, Packet};
use splot_core::types::ObuType;
use splot_decode::{DataProps, Decoder, DecoderSettings, SendStatus};

/// A flat mid-gray frame with seeded noise of half-range `half_range` (on the
/// 8-bit scale) and optional causal AR filter (`0.55 * left + 0.30 * up`).
fn scaled_noise_frame(
    config: &Config,
    seed: u32,
    half_range: i32,
    correlated: bool,
) -> SourceFrame {
    let sizes = config.plane_sizes().unwrap();
    let shift = config.bit_depth.bits() - 8;
    let scale = 1 << shift;
    let max = i32::from(config.bit_depth.max_sample());
    let mid = 128i32 << shift;
    let mut state = seed.wrapping_mul(747_796_405) | 1;
    let planes = core::array::from_fn(|plane| {
        let Some(size) = sizes.get(plane) else {
            return Vec::new();
        };
        let (w, h) = (size.width(), size.height());
        if half_range <= 0 {
            return vec![mid as u16; w * h];
        }
        let span = (2 * half_range + 1) as u32;
        let mut raw = vec![0.0f64; w * h];
        for sample in &mut raw {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            *sample = ((state % span) as i32 - half_range) as f64 * f64::from(scale);
        }
        if correlated {
            let mut filtered = vec![0.0f64; w * h];
            for i in 0..w * h {
                let left = if i % w > 0 { filtered[i - 1] } else { 0.0 };
                let up = if i >= w { filtered[i - w] } else { 0.0 };
                filtered[i] = raw[i] + 0.55 * left + 0.30 * up;
            }
            raw = filtered.into_iter().map(|v| 0.7 * v).collect();
        }
        raw.into_iter()
            .map(|n| (mid + n.round() as i32).clamp(0, max) as u16)
            .collect()
    });
    SourceFrame::new(config, u64::from(seed), planes).unwrap()
}

/// Encodes `frames` through [`Encoder`] with `config` and returns packets.
fn encode_packets(config: &Config, frames: Vec<SourceFrame>) -> Vec<Packet> {
    let mut encoder = Encoder::new(config.clone()).unwrap();
    for frame in frames {
        encoder.send_frame(frame).unwrap();
    }
    encoder.flush().unwrap();
    let mut packets = Vec::new();
    while let Some(packet) = encoder.receive_packet().unwrap() {
        packets.push(packet);
    }
    packets
}

/// Encodes `frames` through [`Encoder`] with `config` and returns packet units.
fn encode_frames(config: &Config, frames: Vec<SourceFrame>) -> Vec<Vec<u8>> {
    encode_packets(config, frames)
        .into_iter()
        .map(|packet| packet.data)
        .collect()
}

/// Collects `(tlayer, updated_slot)` for every `OBU_FILM_GRAIN` in `units`.
fn grain_obu_updates(units: &[Vec<u8>]) -> Vec<(u8, u8)> {
    use splot_core::bitio::BitReader;
    use splot_core::headers::film_grain::parse_film_grain;
    use splot_core::span::ByteOffset;

    let bytes = units.concat();
    let parsed = splot_core::annexb::parse_annex_b_obus_partial(&bytes);
    assert!(parsed.error.is_none());
    let mut obu_updates = Vec::new();
    for obu in &parsed.obus {
        if obu.header.obu_type == ObuType::FilmGrain {
            let mut reader = BitReader::new(obu.payload, ByteOffset::new(0));
            let fg = parse_film_grain(&mut reader).unwrap();
            for update in fg.models {
                obu_updates.push((obu.header.temporal_layer_id.get(), update.slot));
            }
        }
    }
    obu_updates
}

/// Temporal layer of each output frame in display order, from the last frame
/// OBU of each packet.
fn output_tlayers(packets: &[Packet]) -> Vec<u8> {
    let mut by_pts: Vec<(u64, u8)> = packets
        .iter()
        .map(|packet| {
            let parsed = splot_core::annexb::parse_annex_b_obus_partial(&packet.data);
            let last = parsed
                .obus
                .iter()
                .rev()
                .find(|obu| {
                    let t = obu.header.obu_type;
                    t.is_tile_group() || t.is_tip_frame() || t.is_sef()
                })
                .unwrap();
            (packet.pts, last.header.temporal_layer_id.get())
        })
        .collect();
    by_pts.sort_unstable();
    by_pts.into_iter().map(|(_, tlayer)| tlayer).collect()
}

/// Time-varying noise sequence: low -> low -> clean -> high -> high ->
/// correlated -> low (reuses slot!) -> high (reuses slot!) -> clean -> low.
fn varying_noise_frames(cfg: &Config) -> Vec<SourceFrame> {
    let regimes = [
        (4, false),
        (4, false),
        (0, false),
        (16, false),
        (16, false),
        (14, true),
        (4, false),
        (16, false),
        (0, false),
        (4, false),
    ];
    regimes
        .iter()
        .enumerate()
        .map(|(i, &(amp, corr))| scaled_noise_frame(cfg, 101 + i as u32, amp, corr))
        .collect()
}

/// 10 distinct noise regimes exercising all 8 slots (`0..=7`) plus LRU
/// eviction across a single GOP.
fn ten_regime_frames(cfg: &Config) -> Vec<SourceFrame> {
    let regimes = [
        (3, false),
        (5, false),
        (8, false),
        (12, false),
        (18, false),
        (26, false),
        (38, false),
        (54, false),
        (76, false),
        (16, true),
    ];
    regimes
        .iter()
        .enumerate()
        .map(|(i, &(amp, corr))| scaled_noise_frame(cfg, 201 + i as u32, amp, corr))
        .collect()
}

/// `--film-grain-update` populates multiple `fgm_id` slots on time-varying
/// noise, reuses earlier slots when a regime returns, codes `apply_grain = 0`
/// on clean frames, evicts LRU slots past 8 distinct regimes, decodes cleanly
/// across 4:2:0 / 4:4:4 and 8 / 10 bits, and is byte-identical on 1, 2 and 8
/// threads.
#[test]
fn grain_slot_update_populates_reuses_skips_clean_and_evicts_lru() {
    let mut cfg = config(128, 96, BitDepth::Eight, 6, 120);
    cfg.keyint = core::num::NonZeroU32::new(30).unwrap();
    cfg.film_grain = true;
    cfg.film_grain_update = true;
    let frame_count = 10usize;
    let units = encode_frames(&cfg, varying_noise_frames(&cfg));
    let obu_updates = grain_obu_updates(&units);
    let unique_slots: std::collections::BTreeSet<u8> =
        obu_updates.iter().map(|&(_, slot)| slot).collect();
    assert!(
        unique_slots.len() >= 2,
        "expected multiple fgm_id slots updated, got {obu_updates:?}"
    );
    let mut skip_decoder =
        Decoder::new(DecoderSettings::default().with_skip_film_grain(true)).unwrap();
    let mut skipped = Vec::new();
    for unit in &units {
        while skip_decoder.send_data(unit, DataProps::default()).unwrap() == SendStatus::Full {
            skipped.extend(core::iter::from_fn(|| skip_decoder.get_picture().unwrap()));
        }
    }
    skip_decoder.drain();
    skipped.extend(core::iter::from_fn(|| skip_decoder.get_picture().unwrap()));
    assert_eq!(skipped.len(), frame_count);
    let noisy_frames = skipped.iter().filter(|pic| pic.has_film_grain()).count();
    let clean_frames = skipped.iter().filter(|pic| !pic.has_film_grain()).count();
    assert_eq!(
        clean_frames, 2,
        "expected 2 clean frames with apply_grain = 0"
    );
    assert_eq!(
        noisy_frames, 8,
        "expected 8 noisy frames with apply_grain = 1"
    );
    assert!(
        obu_updates.len() < noisy_frames,
        "expected slot reuse (updates {} < noisy frames {}, updates={obu_updates:?})",
        obu_updates.len(),
        noisy_frames
    );
    let decoded = decode(&units.concat());
    assert_eq!(decoded.len(), frame_count * (128 * 96 * 3 / 2));
    for threads in [2, 8] {
        let mut tcfg = cfg.clone();
        tcfg.threads = splot_parallel::ThreadCount::from(threads);
        assert_eq!(
            encode_frames(&tcfg, varying_noise_frames(&tcfg)),
            units,
            "threads={threads}"
        );
    }

    for (chroma, bit_depth) in [
        (PixelFormat::Yuv420, BitDepth::Eight),
        (PixelFormat::Yuv444, BitDepth::Eight),
        (PixelFormat::Yuv420, BitDepth::Ten),
    ] {
        let mut lru_cfg = config(128, 96, bit_depth, 8, 120);
        lru_cfg.chroma = chroma;
        lru_cfg.keyint = core::num::NonZeroU32::new(30).unwrap();
        lru_cfg.film_grain = true;
        lru_cfg.film_grain_update = true;
        let lru_units = encode_frames(&lru_cfg, ten_regime_frames(&lru_cfg));
        let lru_updates = grain_obu_updates(&lru_units);
        let slots_seen: std::collections::BTreeSet<u8> =
            lru_updates.iter().map(|&(_, slot)| slot).collect();
        assert_eq!(
            slots_seen.len(),
            8,
            "{chroma:?} {bit_depth:?}: expected all 8 slots populated, got {lru_updates:?}"
        );
        assert!(
            lru_updates.len() >= 9,
            "{chroma:?} {bit_depth:?}: expected LRU eviction past 8 slots, got {lru_updates:?}"
        );
        let decoded = decode(&lru_units.concat());
        let sizes = lru_cfg.plane_sizes().unwrap();
        let bps = if bit_depth == BitDepth::Eight { 1 } else { 2 };
        let frame_bytes: usize = sizes.iter().map(|s| s.width() * s.height()).sum::<usize>() * bps;
        assert_eq!(decoded.len(), frame_count * frame_bytes);
        let mut tcfg = lru_cfg.clone();
        tcfg.threads = splot_parallel::ThreadCount::from(2);
        assert_eq!(encode_frames(&tcfg, ten_regime_frames(&tcfg)), lru_units);
    }
}

/// `--film-grain-update` with temporal layers (`max_tlayer_id = 2`) tags every
/// `OBU_FILM_GRAIN` with its frame's temporal layer, outputs the exact frames
/// of layers `0..=target` at every operating point, works with open-loop keys
/// and leading frames, and is byte-identical across threads.
#[test]
fn grain_slot_update_respects_temporal_layers_and_open_loop_keys() {
    let mut cfg = config(128, 96, BitDepth::Eight, 6, 120);
    cfg.keyint = core::num::NonZeroU32::new(16).unwrap();
    cfg.film_grain = true;
    cfg.film_grain_update = true;
    cfg.preset_overrides = vec![
        ("max_tlayer_id".to_owned(), "2".to_owned()),
        ("implicit_output".to_owned(), "true".to_owned()),
    ];
    let frame_count = 10usize;
    let frame_bytes = 128 * 96 * 3 / 2;
    let packets = encode_packets(&cfg, varying_noise_frames(&cfg));
    let tlayers = output_tlayers(&packets);
    assert_eq!(tlayers.len(), frame_count);
    let units: Vec<Vec<u8>> = packets.into_iter().map(|packet| packet.data).collect();
    let obu_updates = grain_obu_updates(&units);
    assert!(
        obu_updates.iter().any(|&(tlayer, _)| tlayer > 0),
        "expected an OBU_FILM_GRAIN on tlayer > 0, got {obu_updates:?}"
    );
    let stream = units.concat();
    let full = decode(&stream);
    assert_eq!(full.len(), frame_count * frame_bytes);
    let mut counts = Vec::new();
    for max_layer in 0..=2u8 {
        let selection = splot_decode::TemporalLayerSelection::Target(
            splot_core::types::TemporalLayerId::from_bits(max_layer),
        );
        let ctx = splot_decode::DecodeContext::new(splot_decode::DecodeRuntimeConfig::new(
            splot_parallel::ThreadCount::from(1),
        ))
        .unwrap();
        let options =
            splot_decode::DecodeOptions::default().with_temporal_layer_selection(selection);
        let mut out = Vec::new();
        ctx.decode_raw_bytes(&stream, options, &mut out).unwrap();
        let expected: Vec<u8> = full
            .chunks_exact(frame_bytes)
            .zip(&tlayers)
            .filter(|&(_, &tlayer)| tlayer <= max_layer)
            .flat_map(|(frame, _)| frame.iter().copied())
            .collect();
        assert_eq!(
            out.len(),
            expected.len(),
            "max_layer={max_layer}: frame count mismatch"
        );
        assert_same_samples(&out, &expected, &format!("tlayer<={max_layer}"));
        counts.push(out.len() / frame_bytes);
    }
    assert!(
        counts[0] < counts[1] && counts[1] < counts[2] && counts[2] == frame_count,
        "expected strictly increasing temporal-layer frame counts, got {counts:?}"
    );
    let mut tcfg = cfg.clone();
    tcfg.threads = splot_parallel::ThreadCount::from(2);
    assert_eq!(encode_frames(&tcfg, varying_noise_frames(&tcfg)), units);

    let mut olk_cfg = config(128, 96, BitDepth::Eight, 6, 120);
    olk_cfg.keyint = core::num::NonZeroU32::new(4).unwrap();
    olk_cfg.film_grain = true;
    olk_cfg.film_grain_update = true;
    olk_cfg.preset_overrides = vec![("open_loop_key".to_owned(), "1".to_owned())];
    let olk_units = encode_frames(&olk_cfg, varying_noise_frames(&olk_cfg));
    assert_eq!(decode(&olk_units.concat()).len(), frame_count * frame_bytes);
    let mut olk_t2 = olk_cfg.clone();
    olk_t2.threads = splot_parallel::ThreadCount::from(2);
    assert_eq!(
        encode_frames(&olk_t2, varying_noise_frames(&olk_t2)),
        olk_units
    );
}

/// AVM synthesizes the same grain as splot for multi-slot `--film-grain-update`
/// streams: time-varying noise with reuse and clean frames (4:2:0 8-bit and
/// 4:4:4 10-bit), LRU eviction past 8 slots, and temporal layers.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_grain_slot_update_like_splot() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    for (name, chroma, bit_depth, preset, tlayers, ten_regimes) in [
        (
            "update-420-8-reuse",
            PixelFormat::Yuv420,
            BitDepth::Eight,
            6,
            false,
            false,
        ),
        (
            "update-444-10-reuse",
            PixelFormat::Yuv444,
            BitDepth::Ten,
            6,
            false,
            false,
        ),
        (
            "update-420-8-lru10",
            PixelFormat::Yuv420,
            BitDepth::Eight,
            8,
            false,
            true,
        ),
        (
            "update-420-8-tlayer2",
            PixelFormat::Yuv420,
            BitDepth::Eight,
            6,
            true,
            false,
        ),
    ] {
        let mut cfg = config(128, 96, bit_depth, preset, 120);
        cfg.chroma = chroma;
        cfg.keyint = core::num::NonZeroU32::new(30).unwrap();
        cfg.film_grain = true;
        cfg.film_grain_update = true;
        if tlayers {
            cfg.preset_overrides = vec![
                ("max_tlayer_id".to_owned(), "2".to_owned()),
                ("implicit_output".to_owned(), "true".to_owned()),
            ];
        }
        let frames = if ten_regimes {
            ten_regime_frames(&cfg)
        } else {
            varying_noise_frames(&cfg)
        };
        let units = encode_frames(&cfg, frames);
        let splot = decode(&units.concat());
        let avm = avm_decode(&avmdec, &units, (128, 96), bit_depth, name);
        assert!(avm == splot, "{name}: AVM output differs");
    }
}
