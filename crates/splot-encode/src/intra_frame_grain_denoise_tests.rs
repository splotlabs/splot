// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frequency-domain Wiener pre-denoiser (`--denoise-noise-level 0..50`) and
//! residual film grain coding stream tests.

use super::*;
use crate::config::FilmGrainBlockSize;
use crate::encoder::{Encoder, Packet};
use splot_core::types::ObuType;
use splot_decode::{DataProps, Decoder, DecoderSettings, Picture, SendStatus};
use splot_recon::apply_film_grain;

/// A textured scene with additive seeded noise of half-range `half_range` (on
/// the 8-bit scale) and optional causal AR spatial correlation.
fn noisy_scene_frame(config: &Config, seed: u32, half_range: i32, correlated: bool) -> SourceFrame {
    let sizes = config.plane_sizes().unwrap();
    let shift = config.bit_depth.bits() - 8;
    let scale = 1 << shift;
    let max = i32::from(config.bit_depth.max_sample());
    let mut state = seed.wrapping_mul(747_796_405) | 1;
    let planes = core::array::from_fn(|plane| {
        let Some(size) = sizes.get(plane) else {
            return Vec::new();
        };
        let (w, h) = (size.width(), size.height());
        let mut raw = vec![0.0f64; w * h];
        if half_range > 0 {
            let span = (2 * half_range + 1) as u32;
            for sample in &mut raw {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                *sample = ((state % span) as i32 - half_range) as f64 * f64::from(scale);
            }
            if correlated {
                let mut filt = vec![0.0f64; w * h];
                for i in 0..w * h {
                    let left = if i % w > 0 { filt[i - 1] } else { 0.0 };
                    let up = if i >= w { filt[i - w] } else { 0.0 };
                    filt[i] = raw[i] + 0.50 * left + 0.25 * up;
                }
                raw = filt.into_iter().map(|v| 0.7 * v).collect();
            }
        }
        let mut out = Vec::with_capacity(w * h);
        for y in 0..h {
            for x in 0..w {
                let base = if plane == 0 {
                    let band = if y < h / 2 { 88i32 } else { 164i32 };
                    let motion = ((seed as usize * 3 + x / 8) % 16) as i32;
                    (band + motion) << shift
                } else {
                    128i32 << shift
                };
                let n = raw[y * w + x].round() as i32;
                out.push((base + n).clamp(0, max) as u16);
            }
        }
        out
    });
    SourceFrame::new(config, u64::from(seed), planes).unwrap()
}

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

fn encode_units(config: &Config, frames: Vec<SourceFrame>) -> Vec<Vec<u8>> {
    encode_packets(config, frames)
        .into_iter()
        .map(|p| p.data)
        .collect()
}

fn grain_models(units: &[Vec<u8>]) -> Vec<(u8, splot_core::headers::film_grain::FilmGrainModel)> {
    use splot_core::bitio::BitReader;
    use splot_core::headers::film_grain::parse_film_grain;
    use splot_core::span::ByteOffset;

    let bytes = units.concat();
    let parsed = splot_core::annexb::parse_annex_b_obus_partial(&bytes);
    assert!(parsed.error.is_none());
    let mut models = Vec::new();
    for obu in &parsed.obus {
        if obu.header.obu_type == ObuType::FilmGrain {
            let mut reader = BitReader::new(obu.payload, ByteOffset::new(0));
            let fg = parse_film_grain(&mut reader).unwrap();
            for update in fg.models {
                models.push((update.slot, update.model));
            }
        }
    }
    models
}

fn decode_pictures(units: &[Vec<u8>], skip_grain: bool) -> Vec<Picture> {
    let mut decoder =
        Decoder::new(DecoderSettings::default().with_skip_film_grain(skip_grain)).unwrap();
    let mut pictures = Vec::new();
    for unit in units {
        while decoder.send_data(unit, DataProps::default()).unwrap() == SendStatus::Full {
            pictures.extend(core::iter::from_fn(|| decoder.get_picture().unwrap()));
        }
    }
    decoder.drain();
    pictures.extend(core::iter::from_fn(|| decoder.get_picture().unwrap()));
    pictures
}

fn apply_and_pack(pictures: &[Picture]) -> Vec<u8> {
    let applied: Vec<Picture> = pictures
        .iter()
        .map(|pic| pic.apply_film_grain().unwrap())
        .collect();
    grain_streams::picture_bytes(&applied)
}

/// Standalone `--denoise-noise-level 20` saves meaningful bits compared to
/// `--film-grain` alone, decodes identically to `recon + apply_film_grain`,
/// works across 4:0:0, 4:2:0, 4:2:2, and 4:4:4 (8-bit and 10-bit), and is
/// byte-identical on 1, 2, and 8 threads.
#[test]
fn denoise_streams_save_bits_decode_to_recon_plus_grain_and_stay_thread_deterministic() {
    let frame_count = 6usize;
    let mut base_cfg = config(128, 96, BitDepth::Eight, 6, 120);
    base_cfg.rate_control = crate::RateControlMode::Crf { crf: 32 };
    base_cfg.keyint = core::num::NonZeroU32::new(30).unwrap();

    let mut fg_only = base_cfg.clone();
    fg_only.film_grain = true;
    let mut denoise_only = base_cfg.clone();
    denoise_only.denoise_noise_level = 20;

    let frames = |cfg: &Config| {
        (0..frame_count)
            .map(|i| noisy_scene_frame(cfg, 10 + i as u32, 10, true))
            .collect::<Vec<_>>()
    };

    let fg_units = encode_units(&fg_only, frames(&fg_only));
    let dn_units = encode_units(&denoise_only, frames(&denoise_only));
    let fg_bytes: usize = fg_units.iter().map(Vec::len).sum();
    let dn_bytes: usize = dn_units.iter().map(Vec::len).sum();
    assert!(
        dn_bytes < fg_bytes,
        "denoised encode ({dn_bytes} B) should be smaller than non-denoised --film-grain ({fg_bytes} B)"
    );

    let models = grain_models(&dn_units);
    assert_eq!(models.len(), 1, "expected 1 key-frame OBU_FILM_GRAIN");
    let decoded = decode(&dn_units.concat());
    let skipped = decode_pictures(&dn_units, true);
    assert_eq!(skipped.len(), frame_count);
    assert!(skipped.iter().all(Picture::has_film_grain));
    let applied = apply_and_pack(&skipped);
    assert_same_samples(&decoded, &applied, "denoise recon + apply_film_grain");

    let recon_bytes = grain_streams::picture_bytes(&skipped[..1]);
    let luma_size = splot_recon::PlaneSize::new(128, 96).unwrap();
    let chroma_size = splot_recon::PlaneSize::new(64, 48).unwrap();
    let info = splot_recon::DecodedFrameInfo::new(
        splot_recon::OutputIndex::new(0),
        BitDepth::Eight,
        PixelFormat::Yuv420,
        luma_size,
        splot_recon::PlaneRect::new(0, 0, 128, 96).unwrap(),
    )
    .unwrap();
    let y_len = 128 * 96;
    let c_len = 64 * 48;
    let make_plane = |size: splot_recon::PlaneSize, data: &[u8]| {
        let rect = splot_recon::PlaneRect::new(0, 0, size.width(), size.height()).unwrap();
        splot_recon::Plane::from_vec(size, size.width(), rect, data.to_vec()).unwrap()
    };
    let recon_df = splot_recon::DecodedFrame::try_new(
        info,
        splot_recon::FramePlanes::new(
            make_plane(luma_size, &recon_bytes[..y_len]),
            Some(make_plane(chroma_size, &recon_bytes[y_len..y_len + c_len])),
            Some(make_plane(
                chroma_size,
                &recon_bytes[y_len + c_len..y_len + 2 * c_len],
            )),
        ),
    )
    .unwrap();
    let grained =
        apply_film_grain(&recon_df, &models[0].1, crate::gop::coded_grain_seed(0)).unwrap();
    let mut key_expected = Vec::with_capacity(recon_bytes.len());
    let view = grained.as_frame_ref();
    for id in [PlaneId::Y, PlaneId::U, PlaneId::V] {
        for row in view.plane(id).unwrap().visible_rows() {
            key_expected.extend_from_slice(row);
        }
    }
    let frame_bytes = 128 * 96 * 3 / 2;
    assert_same_samples(
        &decoded[..frame_bytes],
        &key_expected,
        "key frame direct apply_film_grain",
    );

    for threads in [2, 8] {
        let mut tcfg = denoise_only.clone();
        tcfg.threads = splot_parallel::ThreadCount::from(threads);
        assert_eq!(
            encode_units(&tcfg, frames(&tcfg)),
            dn_units,
            "threads={threads}"
        );
    }

    for (chroma, bit_depth) in [
        (PixelFormat::Monochrome, BitDepth::Eight),
        (PixelFormat::Yuv422, BitDepth::Ten),
        (PixelFormat::Yuv444, BitDepth::Ten),
    ] {
        let mut cfg = config(96, 64, bit_depth, 8, 120);
        cfg.chroma = chroma;
        cfg.keyint = core::num::NonZeroU32::new(30).unwrap();
        cfg.denoise_noise_level = 20;
        let units = encode_units(
            &cfg,
            (0..4)
                .map(|i| noisy_scene_frame(&cfg, 30 + i as u32, 9, false))
                .collect(),
        );
        assert!(
            !grain_models(&units).is_empty(),
            "{chroma:?} {bit_depth:?}: expected OBU_FILM_GRAIN"
        );
        let decoded = decode(&units.concat());
        let skipped = decode_pictures(&units, true);
        let applied = apply_and_pack(&skipped);
        assert_same_samples(&decoded, &applied, &format!("{chroma:?} {bit_depth:?}"));
    }
}

/// `--denoise-noise-level` combines cleanly with `--film-grain-overlap`,
/// `--film-grain-block-size 32`, `--film-grain-update`, and `--still`.
#[test]
fn denoise_combines_with_modes_slot_updates_and_single_picture() {
    let mut modes_cfg = config(128, 96, BitDepth::Eight, 8, 120);
    modes_cfg.denoise_noise_level = 20;
    modes_cfg.film_grain_block_size = FilmGrainBlockSize::Size32;
    modes_cfg.film_grain_overlap = true;
    let modes_units = encode_units(
        &modes_cfg,
        (0..4)
            .map(|i| noisy_scene_frame(&modes_cfg, 50 + i as u32, 8, false))
            .collect(),
    );
    let models = grain_models(&modes_units);
    assert_eq!(models.len(), 1);
    assert!(models[0].1.film_grain_block_size);
    assert!(models[0].1.overlap_flag);
    assert_eq!(decode(&modes_units.concat()).len(), 4 * (128 * 96 * 3 / 2));

    let mut upd_cfg = config(128, 96, BitDepth::Eight, 8, 120);
    upd_cfg.keyint = core::num::NonZeroU32::new(30).unwrap();
    upd_cfg.denoise_noise_level = 25;
    upd_cfg.film_grain_update = true;
    let regimes = [
        (5, false),
        (5, false),
        (0, false),
        (16, false),
        (14, true),
        (5, false),
    ];
    let make_varying = |cfg: &Config| {
        regimes
            .iter()
            .enumerate()
            .map(|(i, &(amp, corr))| noisy_scene_frame(cfg, 80 + i as u32, amp, corr))
            .collect::<Vec<_>>()
    };
    let upd_units = encode_units(&upd_cfg, make_varying(&upd_cfg));
    let upd_models = grain_models(&upd_units);
    let unique_slots: std::collections::BTreeSet<u8> =
        upd_models.iter().map(|&(slot, _)| slot).collect();
    assert!(
        unique_slots.len() >= 2,
        "expected multiple fgm_id slots under denoise + film_grain_update, got {unique_slots:?}"
    );
    let skipped = decode_pictures(&upd_units, true);
    assert_eq!(skipped.len(), regimes.len());
    assert!(
        !skipped[2].has_film_grain(),
        "clean frame must code apply_grain = 0"
    );
    assert_eq!(
        skipped.iter().filter(|p| p.has_film_grain()).count(),
        5,
        "expected 5 noisy frames with apply_grain = 1"
    );
    let decoded = decode(&upd_units.concat());
    let applied = apply_and_pack(&skipped);
    assert_same_samples(&decoded, &applied, "denoise + film_grain_update");
    for threads in [2, 8] {
        let mut tcfg = upd_cfg.clone();
        tcfg.threads = splot_parallel::ThreadCount::from(threads);
        assert_eq!(encode_units(&tcfg, make_varying(&tcfg)), upd_units);
    }

    let mut still_cfg = config(128, 96, BitDepth::Eight, 8, 120);
    still_cfg.single_picture = true;
    still_cfg.denoise_noise_level = 20;
    let noisy_still = encode_units(
        &still_cfg,
        vec![noisy_scene_frame(&still_cfg, 91, 9, false)],
    );
    assert_eq!(grain_models(&noisy_still).len(), 1);
    assert_eq!(decode(&noisy_still.concat()).len(), 128 * 96 * 3 / 2);

    let flat_planes = [
        vec![128u16; 128 * 96],
        vec![128u16; 64 * 48],
        vec![128u16; 64 * 48],
    ];
    let clean_frame = SourceFrame::new(&still_cfg, 0, flat_planes).unwrap();
    let clean_still = encode_units(&still_cfg, vec![clean_frame]);
    assert!(grain_models(&clean_still).is_empty());
    assert_eq!(decode(&clean_still.concat()).len(), 128 * 96 * 3 / 2);
}

/// AVM synthesizes the exact same output as splot for `--denoise-noise-level`
/// streams across 4:2:0 8-bit, 4:2:2 10-bit (with overlap & 32x32 blocks), and
/// 4:4:4 10-bit (with `--film-grain-update`).
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_grain_denoise_streams_like_splot() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    for (name, chroma, bit_depth, update, overlap_32) in [
        (
            "denoise-420-8",
            PixelFormat::Yuv420,
            BitDepth::Eight,
            false,
            false,
        ),
        (
            "denoise-422-10-modes",
            PixelFormat::Yuv422,
            BitDepth::Ten,
            false,
            true,
        ),
        (
            "denoise-444-10-update",
            PixelFormat::Yuv444,
            BitDepth::Ten,
            true,
            false,
        ),
        (
            "denoise-420-8-update",
            PixelFormat::Yuv420,
            BitDepth::Eight,
            true,
            false,
        ),
    ] {
        let mut cfg = config(128, 96, bit_depth, 8, 120);
        cfg.chroma = chroma;
        cfg.keyint = core::num::NonZeroU32::new(30).unwrap();
        cfg.denoise_noise_level = 20;
        cfg.film_grain_update = update;
        if overlap_32 {
            cfg.film_grain_overlap = true;
            cfg.film_grain_block_size = FilmGrainBlockSize::Size32;
        }
        let frames: Vec<SourceFrame> = if update {
            [(6, false), (0, false), (15, false), (12, true), (6, false)]
                .iter()
                .enumerate()
                .map(|(i, &(amp, corr))| noisy_scene_frame(&cfg, 120 + i as u32, amp, corr))
                .collect()
        } else {
            (0..4)
                .map(|i| noisy_scene_frame(&cfg, 110 + i as u32, 9, true))
                .collect()
        };
        let units = encode_units(&cfg, frames);
        let splot = decode(&units.concat());
        let avm = avm_decode(&avmdec, &units, (128, 96), bit_depth, name);
        assert!(avm == splot, "{name}: AVM output differs");
    }
}
