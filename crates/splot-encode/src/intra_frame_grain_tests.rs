// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Film grain (§ 5.14, § 5.18.10, § 7.21.7) in key and inter frames.

use super::*;
use crate::encoder::{Encoder, Packet};
use crate::frame::visible_planes;
use crate::grain::apply_film_grain;
use crate::test_support::words;
use splot_core::types::ObuType;
use splot_decode::{DataProps, Decoder, DecoderSettings, Picture, PictureSamples, SendStatus};

/// [`synthetic_frame`] with seeded noise of about 4 8-bit samples on every
/// sample, so the grain model has points.
fn grainy_frame(config: &Config, seed: u32) -> SourceFrame {
    with_noise(config, &synthetic_frame(config, seed), seed)
}

/// `frame` with the noise of [`grainy_frame`] of `seed`.
pub(super) fn with_noise(config: &Config, frame: &SourceFrame, seed: u32) -> SourceFrame {
    let max = i32::from(config.bit_depth.max_sample());
    let scale = 1 << (config.bit_depth.bits() - 8);
    let mut state = seed.wrapping_mul(747_796_405) | 1;
    let planes = frame.samples().map(|plane| {
        plane
            .into_iter()
            .map(|sample| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                let noise = (state % 15) as i32 - 7;
                (i32::from(sample) + noise * scale).clamp(0, max) as u16
            })
            .collect()
    });
    SourceFrame::new(config, frame.pts(), planes).unwrap()
}

/// The units, the decoded output with grain and the recon of a stream.
type GrainStream = (Vec<Vec<u8>>, Vec<u8>, Vec<u8>);

/// Key, inter, key and inter source frames `frame(config, seed)` on
/// `threads` threads with grain `on`: the units, the decoded output that
/// § 7.21.7 adds to the encoder recon, and the recon itself.
fn grain_stream(
    mut config: Config,
    threads: usize,
    on: bool,
    frame: fn(&Config, u32) -> SourceFrame,
) -> GrainStream {
    config.keyint = core::num::NonZeroU32::new(2).unwrap();
    config.film_grain = on;
    config.threads = splot_parallel::ThreadCount::from(threads);
    let mut coder = IntraFrameCoder::new(&config).unwrap();
    let (mut units, mut grained, mut recon) = (Vec::new(), Vec::new(), Vec::new());
    let mut model = None;
    for index in 0..4u32 {
        let source = frame(&config, 11 + index);
        let plan = crate::gop::plan(u64::from(index), config.keyint);
        if plan.frame_type == FrameType::Key {
            model = grain::estimate(
                &source,
                config.chroma,
                grain::GrainModes::from_config(&config),
            )
            .unwrap();
        }
        let coded = coder.encode_frame(&source, &plan, 120).unwrap();
        let frame = &coded.recon;
        let planes = if on {
            let seed = crate::gop::coded_grain_seed(plan.frame_index);
            by_depth!(frame, frame => {
                let grained = apply_film_grain(frame, model.as_ref().unwrap(), seed);
                words(visible_planes(&grained.unwrap()))
            })
        } else {
            frame.samples()
        };
        grained.extend(raw_bytes(
            planes.iter().map(Vec::as_slice),
            config.bit_depth,
        ));
        recon.extend(recon_bytes(&coded, config.bit_depth));
        units.push(coded.temporal_unit);
    }
    (units, grained, recon)
}

/// With grain on, `splot decode` outputs the encoder recon plus the § 7.21.7
/// grain of the key frame's model in every chroma format and both bit depths,
/// with the same bytes on 1, 2 and 8 threads; the recon equals the recon of
/// the same stream without grain, which decodes to its recon.
#[test]
fn grain_streams_decode_to_the_recon_plus_grain() {
    each_case(
        [
            (PixelFormat::Yuv420, BitDepth::Eight),
            (PixelFormat::Yuv422, BitDepth::Eight),
            (PixelFormat::Yuv422, BitDepth::Ten),
            (PixelFormat::Yuv444, BitDepth::Eight),
            (PixelFormat::Monochrome, BitDepth::Ten),
        ],
        |(chroma, bit_depth)| {
            let mut config = config(72, 40, bit_depth, 9, 120);
            config.chroma = chroma;
            let name = format!("{chroma:?} {bit_depth:?}");
            let (units, grained, recon) = grain_stream(config.clone(), 1, true, grainy_frame);
            assert_ne!(grained, recon, "{name}: no grain");
            assert_same_samples(&decode(&units.concat()), &grained, &name);
            let (plain, plain_grained, plain_recon) =
                grain_stream(config.clone(), 1, false, grainy_frame);
            assert_eq!(plain_recon, recon, "{name}: grain changed the recon");
            assert_same_samples(&decode(&plain.concat()), &plain_grained, &name);
            each_case([2, 8], |threads| {
                assert!(
                    grain_stream(config.clone(), threads, true, grainy_frame).0 == units,
                    "{name}: {threads}"
                );
            });
        },
    );
}

/// A flat 8-bit frame with the noise of [`grainy_frame`] of `seed`, whose
/// chroma plane `3 - NOISY` is a clean block gradient over every intensity
/// bin, which gives that plane no scaling points.
fn one_chroma_frame<const NOISY: usize>(config: &Config, seed: u32) -> SourceFrame {
    let sizes = config.plane_sizes().unwrap();
    let planes = core::array::from_fn(|plane| {
        vec![
            128;
            sizes
                .get(plane)
                .map_or(0, |size| size.width() * size.height())
        ]
    });
    let flat = SourceFrame::new(config, u64::from(seed), planes).unwrap();
    let mut planes = with_noise(config, &flat, seed).samples();
    let width = sizes[1].width();
    for (i, sample) in planes[3 - NOISY].iter_mut().enumerate() {
        *sample = ((i / width / 8 * (width / 8) + i % width / 8) % 48 * 5) as u16;
    }
    SourceFrame::new(config, u64::from(seed), planes).unwrap()
}

/// The 4:2:0 [`one_chroma_frame`] streams with grain, for a noisy Cb and a
/// noisy Cr, with the index of the noisy plane.
fn one_chroma_streams() -> Vec<(usize, GrainStream)> {
    each_case([1, 2], |noisy| {
        let frame = if noisy == 1 {
            one_chroma_frame::<1>
        } else {
            one_chroma_frame::<2>
        };
        let config = config(128, 96, BitDepth::Eight, 9, 120);
        (noisy, grain_stream(config, 1, true, frame))
    })
}

/// A 4:2:0 chroma plane without scaling points of its own, next to a noisy
/// one, codes a single point of scaling 0 (§ 6.17.10.2 needs both counts
/// non-zero): `splot decode` outputs it equal to the recon, while luma and
/// the noisy plane carry grain.
#[test]
fn a_420_chroma_plane_without_points_gets_no_grain() {
    for (noisy, (units, grained, recon)) in one_chroma_streams() {
        let decoded = decode(&units.concat());
        assert_same_samples(&decoded, &grained, &format!("{noisy}"));
        let (luma, chroma) = (128 * 96, 64 * 48);
        let plane = |frame: &[u8], plane: usize| -> Vec<u8> {
            let start = if plane == 0 {
                0
            } else {
                luma + (plane - 1) * chroma
            };
            frame[start..start + if plane == 0 { luma } else { chroma }].to_vec()
        };
        let frames = decoded
            .chunks(luma + 2 * chroma)
            .zip(recon.chunks(luma + 2 * chroma));
        for (index, (frame, clean)) in frames.enumerate() {
            let name = format!("{noisy}: frame {index}");
            assert_ne!(plane(frame, 0), plane(clean, 0), "{name}");
            assert_ne!(plane(frame, noisy), plane(clean, noisy), "{name}");
            assert_eq!(plane(frame, 3 - noisy), plane(clean, 3 - noisy), "{name}");
        }
    }
}

pub(super) fn encode_packets(
    config: &Config,
    frames: impl IntoIterator<Item = SourceFrame>,
) -> Vec<Packet> {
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

pub(super) fn encode_units(
    config: &Config,
    frames: impl IntoIterator<Item = SourceFrame>,
) -> Vec<Vec<u8>> {
    encode_packets(config, frames)
        .into_iter()
        .map(|packet| packet.data)
        .collect()
}

pub(super) fn decode_pictures(units: &[Vec<u8>], skip_grain: bool) -> Vec<Picture> {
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

pub(super) fn grain_updates(
    units: &[Vec<u8>],
) -> Vec<(u8, splot_core::headers::film_grain::FilmGrainSlotUpdate)> {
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
                obu_updates.push((obu.header.temporal_layer_id.get(), update));
            }
        }
    }
    obu_updates
}

/// The visible samples of `pictures` as the decoder's raw output.
pub(super) fn picture_bytes(pictures: &[Picture]) -> Vec<u8> {
    let mut out = Vec::new();
    for plane in pictures.iter().flat_map(|picture| {
        [PlaneId::Y, PlaneId::U, PlaneId::V]
            .into_iter()
            .filter_map(|id| picture.plane(id))
    }) {
        match plane {
            PictureSamples::Eight(p) => p.visible_rows().for_each(|row| out.extend_from_slice(row)),
            PictureSamples::Ten(p) => {
                out.extend(p.visible_rows().flatten().flat_map(|s| s.to_le_bytes()));
            }
        }
    }
    out
}

pub(super) fn with_grain(pictures: &[Picture]) -> Vec<Picture> {
    pictures
        .iter()
        .map(|picture| picture.apply_film_grain().unwrap())
        .collect()
}

/// A decoder that skips grain outputs the recon, in frame-sized planes that
/// the plane pool takes back. The grain applied later, with the decoder gone,
/// gives the grained output. A picture that shares its samples keeps them
/// when the other owner is dropped and the pool hands out planes again.
#[test]
fn skipped_grain_decodes_to_the_recon_and_applies_later() {
    for (chroma, bit_depth) in [
        (PixelFormat::Yuv420, BitDepth::Eight),
        (PixelFormat::Yuv422, BitDepth::Ten),
    ] {
        let mut config = config(176, 96, bit_depth, 10, 120);
        config.chroma = chroma;
        let name = format!("{chroma:?} {bit_depth:?}");
        let (units, grained, recon) = grain_stream(config, 1, true, grainy_frame);
        let clean = decode_pictures(&units, true);
        assert!(clean.iter().all(Picture::has_film_grain), "{name}");
        assert_same_samples(&picture_bytes(&clean), &recon, &name);

        let first = with_grain(&clean);
        let shared = with_grain(&first);
        drop(first);
        let second = with_grain(&clean);
        assert_same_samples(&picture_bytes(&shared), &grained, &name);
        assert_same_samples(&picture_bytes(&second), &grained, &name);
    }
}

/// Frames through the [`Encoder`] at preset 6, whose mini-GOPs output
/// hidden alt-refs through show-existing frames, with grain `on`.
fn mini_gop_units(on: bool, noisy: bool) -> Vec<Vec<u8>> {
    let mut config = config(72, 40, BitDepth::Eight, 6, 120);
    config.film_grain = on;
    let frames = (0..9).map(|index| {
        if noisy {
            grainy_frame(&config, 31 + index)
        } else {
            let sizes = config.plane_sizes().unwrap();
            let planes = core::array::from_fn(|plane| {
                let width = sizes.get(plane).map_or(1, |size| size.width());
                let count = sizes
                    .get(plane)
                    .map_or(0, |size| size.width() * size.height());
                (0..count)
                    .map(|i| (40 + i % width + i / width + index as usize) as u16)
                    .collect()
            });
            SourceFrame::new(&config, u64::from(index), planes).unwrap()
        }
    });
    encode_units(&config, frames)
}

#[test]
fn ras_repeats_the_key_frame_grain_model() {
    let mut cfg = config(72, 40, BitDepth::Eight, 6, 120);
    cfg.film_grain = true;
    cfg.preset_overrides.extend([
        ("switch_frames".into(), "1".into()),
        ("switch_type".into(), "1".into()),
        ("long_term_id_bits".into(), "3".into()),
    ]);
    let units = encode_units(&cfg, (0..9).map(|i| grainy_frame(&cfg, 31 + i)));
    let mut access = Vec::new();
    for unit in &units {
        let parsed = splot_core::annexb::parse_annex_b_obus_partial(unit);
        assert!(parsed.error.is_none());
        for (index, obu) in parsed.obus.iter().enumerate() {
            let kind = obu.header.obu_type;
            if matches!(kind, ObuType::ClosedLoopKey | ObuType::RasFrame) {
                assert!(
                    parsed.obus[..index]
                        .iter()
                        .any(|o| o.header.obu_type == ObuType::FilmGrain)
                );
                access.push(kind);
            }
        }
    }
    assert_eq!(access, [ObuType::ClosedLoopKey, ObuType::RasFrame]);
    let updates = grain_updates(&units);
    assert_eq!(updates.len(), 2);
    assert_eq!(updates[0], updates[1]);
}

/// Every output frame of a mini-GOP stream, show-existing frames included,
/// gets grain with its own seed: no two frames carry the same noise. A clean
/// source codes no grain model, so its frames decode with `apply_grain = 0`.
#[test]
fn every_output_frame_gets_its_own_grain() {
    let frame_len = 72 * 40 * 3 / 2;
    let plain = decode(&mini_gop_units(false, true).concat());
    let units = mini_gop_units(true, true);
    let expected_cfg = config(72, 40, BitDepth::Eight, 6, 120);
    let expected_obu = grain::estimate_obu(
        grain::GrainInput::new(&grainy_frame(&expected_cfg, 31), None),
        expected_cfg.chroma,
        splot_core::headers::sequence::ChromaFormatIdc::Yuv420,
        grain::GrainModes::from_config(&expected_cfg),
        splot_core::types::ExtendedLayerId::BASE,
    )
    .unwrap();
    let emitted_obu = units
        .iter()
        .flat_map(|unit| splot_core::annexb::parse_annex_b_obus_partial(unit).obus)
        .find(|obu| obu.header.obu_type == ObuType::FilmGrain)
        .map(|obu| obu.payload.to_vec())
        .unwrap();
    let expected_payload = splot_core::annexb::parse_annex_b_obus_partial(&expected_obu).obus[0]
        .payload
        .to_vec();
    assert_eq!(emitted_obu, expected_payload);
    let grained = decode(&units.concat());
    assert_eq!((plain.len(), grained.len()), (9 * frame_len, 9 * frame_len));
    let noise: Vec<Vec<i16>> = plain
        .chunks(frame_len)
        .zip(grained.chunks(frame_len))
        .map(|(a, b)| {
            a.iter()
                .zip(b)
                .map(|(&a, &b)| i16::from(b) - i16::from(a))
                .collect()
        })
        .collect();
    for (index, frame) in noise.iter().enumerate() {
        assert!(frame.iter().any(|&d| d != 0), "frame {index} has no grain");
        assert!(
            !noise[..index].contains(frame),
            "frame {index} repeats a seed"
        );
    }
    for n in 0..1000 {
        assert_ne!(crate::gop::coded_grain_seed(n), 0);
        assert!(
            (0..1000).all(|m| crate::gop::coded_grain_seed(n) != crate::gop::shown_grain_seed(m))
        );
    }
    let clean = mini_gop_units(true, false);
    assert_eq!(decode(&clean.concat()).len(), 9 * frame_len);
    for unit in &clean {
        let obus = splot_core::annexb::parse_annex_b_obus_partial(unit).obus;
        assert!(
            obus.iter()
                .all(|obu| obu.header.obu_type != ObuType::FilmGrain)
        );
    }
}

/// A flat 128 (8-bit scale) frame whose planes carry the noise of the
/// causal filter `n = w + 0.5 * n[x - 1] + 0.3 * n[y - 1]` on the uniform
/// noise of [`with_noise`] when `CORRELATED`, else that white noise.
fn flat_noise_frame<const CORRELATED: bool>(config: &Config, seed: u32) -> SourceFrame {
    let sizes = config.plane_sizes().unwrap();
    let mid = 128u16 << (config.bit_depth.bits() - 8);
    let planes = core::array::from_fn(|plane| {
        vec![
            mid;
            sizes
                .get(plane)
                .map_or(0, |size| size.width() * size.height())
        ]
    });
    let flat = SourceFrame::new(config, u64::from(seed), planes).unwrap();
    let white = with_noise(config, &flat, seed);
    if !CORRELATED {
        return white;
    }
    let planes = core::array::from_fn(|plane| {
        let Some(width) = sizes.get(plane).map(|size| size.width()) else {
            return Vec::new();
        };
        let samples = &white.samples()[plane];
        let mut noise = vec![0.0f64; samples.len()];
        for i in 0..samples.len() {
            let left = if i % width > 0 { noise[i - 1] } else { 0.0 };
            let up = if i >= width { noise[i - width] } else { 0.0 };
            noise[i] = f64::from(samples[i]) - f64::from(mid) + 0.5 * left + 0.3 * up;
        }
        noise
            .iter()
            .map(|n| (f64::from(mid) + 0.7 * n).round() as u16)
            .collect()
    });
    SourceFrame::new(config, u64::from(seed), planes).unwrap()
}

/// Streams of white and of filtered noise (lag 0 and lag 1 or more, both
/// with points) in 4:2:0 8-bit, 4:2:2 10-bit and 4:4:4 8-bit, with the
/// `ar_coeff_lag` of their key frame model.
fn lag_streams() -> Vec<(String, u8, GrainStream)> {
    let cases = [
        (PixelFormat::Yuv420, BitDepth::Eight),
        (PixelFormat::Yuv422, BitDepth::Ten),
        (PixelFormat::Yuv444, BitDepth::Eight),
    ];
    each_case(cases, |(chroma, bit_depth)| {
        [false, true].map(|correlated| {
            let mut config = config(128, 96, bit_depth, 9, 120);
            config.chroma = chroma;
            let frame = if correlated {
                flat_noise_frame::<true>
            } else {
                flat_noise_frame::<false>
            };
            let stream = grain_stream(config, 1, true, frame);
            let lag = stream
                .0
                .iter()
                .flat_map(|unit| splot_core::annexb::parse_annex_b_obus_partial(unit).obus)
                .find(|obu| obu.header.obu_type == ObuType::FilmGrain)
                .map(|obu| {
                    let mut reader = splot_core::bitio::BitReader::new(
                        obu.payload,
                        splot_core::span::ByteOffset::new(0),
                    );
                    splot_core::headers::film_grain::parse_film_grain(&mut reader)
                        .unwrap()
                        .models[0]
                        .model
                        .ar_coeff_lag
                })
                .unwrap();
            (
                format!("{chroma:?} {bit_depth:?} {correlated}"),
                lag,
                stream,
            )
        })
    })
    .into_iter()
    .flatten()
    .collect()
}

/// White noise codes a lag-0 model and filtered noise a model of lag 1 or
/// more, both with points; `splot decode` outputs the recon plus their grain.
#[test]
fn fitted_lags_decode_to_the_recon_plus_grain() {
    for (name, lag, (units, grained, recon)) in lag_streams() {
        assert_eq!(lag == 0, name.ends_with("false"), "{name}: lag {lag}");
        assert_ne!(grained, recon, "{name}: no grain");
        assert_same_samples(&decode(&units.concat()), &grained, &name);
    }
}

/// AVM synthesizes the same grain as splot, also with a padded 4:2:0 chroma
/// plane and with fitted lag-0 and lag-1+ models in 4:2:0, 4:2:2 and 4:4:4.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_grain_streams_like_splot() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
        let (units, grained, _) =
            grain_stream(config(72, 40, bit_depth, 9, 120), 1, true, grainy_frame);
        let avm = avm_decode(&avmdec, &units, (72, 40), bit_depth, "grain");
        assert!(avm == grained, "{bit_depth:?}: AVM output differs");
    }
    for (noisy, (units, grained, _)) in one_chroma_streams() {
        let avm = avm_decode(&avmdec, &units, (128, 96), BitDepth::Eight, "grain-one");
        assert!(avm == grained, "{noisy}: AVM output differs");
    }
    for (name, _, (units, grained, _)) in lag_streams() {
        let bit_depth = if name.contains("Ten") {
            BitDepth::Ten
        } else {
            BitDepth::Eight
        };
        let avm = avm_decode(&avmdec, &units, (128, 96), bit_depth, "grain-lag");
        assert!(avm == grained, "{name}: AVM output differs");
    }
    let units = mini_gop_units(true, true);
    let avm = avm_decode(&avmdec, &units, (72, 40), BitDepth::Eight, "grain-sef");
    assert!(
        avm == decode(&units.concat()),
        "mini-GOP: AVM output differs"
    );
}

/// First parsed `FilmGrainModel` of `units`.
fn first_grain_model(units: &[Vec<u8>]) -> splot_core::headers::film_grain::FilmGrainModel {
    units
        .iter()
        .flat_map(|unit| splot_core::annexb::parse_annex_b_obus_partial(unit).obus)
        .find(|obu| obu.header.obu_type == ObuType::FilmGrain)
        .map(|obu| {
            let mut reader = splot_core::bitio::BitReader::new(
                obu.payload,
                splot_core::span::ByteOffset::new(0),
            );
            splot_core::headers::film_grain::parse_film_grain(&mut reader)
                .unwrap()
                .models[0]
                .model
                .clone()
        })
        .unwrap()
}

/// A frame whose top half sits near the upper restricted-range edge (luma 232,
/// chroma 237 on the 8-bit scale) and bottom half near the lower edge (18),
/// plus seeded noise, so `clip_to_restricted_range` and `fg_mc_identity` clip
/// samples on the 16 / 235 / 240 boundaries.
fn near_range_grainy_frame(config: &Config, seed: u32) -> SourceFrame {
    let sizes = config.plane_sizes().unwrap();
    let shift = config.bit_depth.bits() - 8;
    let planes = core::array::from_fn(|plane| {
        let Some(size) = sizes.get(plane) else {
            return Vec::new();
        };
        let (w, h) = (size.width(), size.height());
        let high = if plane == 0 { 232u16 } else { 237u16 } << shift;
        let low = 18u16 << shift;
        (0..w * h)
            .map(|i| if i / w < h / 2 { high } else { low })
            .collect()
    });
    let base = SourceFrame::new(config, u64::from(seed), planes).unwrap();
    with_noise(config, &base, seed)
}

/// Expected `(film_grain_block_size, overlap_flag, clip_to_restricted_range, mc_identity)`.
type ModeFlags = (bool, bool, bool, bool);

/// Mode test matrix: `(name, config, expected flags)`.
fn mode_configs() -> Vec<(&'static str, Config, ModeFlags)> {
    let build = |chroma, bit_depth, block_size, overlap, cp, mc, full_range| {
        let mut cfg = config(72, 40, bit_depth, 6, 120);
        cfg.chroma = chroma;
        cfg.film_grain_block_size = block_size;
        cfg.film_grain_overlap = overlap;
        cfg.content.color_primaries = cp;
        cfg.content.matrix_coefficients = mc;
        cfg.content.full_range = full_range;
        cfg
    };
    let u = crate::content::ContentDescription::UNSPECIFIED;
    let id = crate::content::ContentDescription::MATRIX_IDENTITY;
    vec![
        (
            "420-8-b32",
            build(
                PixelFormat::Yuv420,
                BitDepth::Eight,
                crate::FilmGrainBlockSize::Size32,
                false,
                u,
                u,
                false,
            ),
            (true, false, false, false),
        ),
        (
            "420-8-b16-ovl-clip",
            build(
                PixelFormat::Yuv420,
                BitDepth::Eight,
                crate::FilmGrainBlockSize::Size16,
                true,
                1,
                1,
                false,
            ),
            (false, true, true, false),
        ),
        (
            "422-10-b32-ovl-clip",
            build(
                PixelFormat::Yuv422,
                BitDepth::Ten,
                crate::FilmGrainBlockSize::Size32,
                true,
                1,
                1,
                false,
            ),
            (true, true, true, false),
        ),
        (
            "444-8-b16-mcid",
            build(
                PixelFormat::Yuv444,
                BitDepth::Eight,
                crate::FilmGrainBlockSize::Size16,
                false,
                u,
                id,
                false,
            ),
            (false, false, true, true),
        ),
        (
            "444-10-b32-ovl-mcid",
            build(
                PixelFormat::Yuv444,
                BitDepth::Ten,
                crate::FilmGrainBlockSize::Size32,
                true,
                u,
                id,
                false,
            ),
            (true, true, true, true),
        ),
        (
            "444-8-b32-mcid-full",
            build(
                PixelFormat::Yuv444,
                BitDepth::Eight,
                crate::FilmGrainBlockSize::Size32,
                false,
                u,
                id,
                true,
            ),
            (true, false, false, false),
        ),
    ]
}

/// Checks every sample of `decoded` against restricted-range bounds when
/// `clip_to_restricted_range` is active.
fn assert_restricted_bounds(decoded: &[u8], config: &Config, mc_identity: bool, name: &str) {
    let shift = config.bit_depth.bits() - 8;
    let min_val = 16u16 << shift;
    let max_y = 235u16 << shift;
    let max_c = if mc_identity { 235u16 } else { 240u16 } << shift;
    let sizes = config.plane_sizes().unwrap();
    let sample_bytes = if config.bit_depth == BitDepth::Eight {
        1
    } else {
        2
    };
    let plane_samples: Vec<usize> = sizes.iter().map(|s| s.width() * s.height()).collect();
    let frame_bytes: usize = plane_samples.iter().sum::<usize>() * sample_bytes;
    for frame in decoded.chunks_exact(frame_bytes) {
        let mut offset = 0;
        for (plane, &count) in plane_samples.iter().enumerate() {
            let max = if plane == 0 { max_y } else { max_c };
            let slice = &frame[offset..offset + count * sample_bytes];
            offset += count * sample_bytes;
            if sample_bytes == 1 {
                assert!(
                    slice
                        .iter()
                        .all(|&s| (min_val..=max).contains(&u16::from(s))),
                    "{name}: plane {plane} sample outside {min_val}..={max}"
                );
            } else {
                assert!(
                    slice.chunks_exact(2).all(|pair| {
                        let s = u16::from_le_bytes([pair[0], pair[1]]);
                        (min_val..=max).contains(&s)
                    }),
                    "{name}: plane {plane} sample outside {min_val}..={max}"
                );
            }
        }
    }
}

/// Film-grain block size (16/32), overlap, restricted-range clipping and
/// `fg_mc_identity` code into `OBU_FILM_GRAIN`, decode to recon plus § 7.21.7
/// grain across 4:2:0, 4:2:2 and 4:4:4 at 8 and 10 bits, enforce restricted
/// bounds, and give the same bytes on 1, 2 and 8 threads.
#[test]
fn grain_modes_decode_to_the_recon_plus_grain() {
    for (name, cfg, expected) in mode_configs() {
        let (units, grained, recon) = grain_stream(cfg.clone(), 1, true, near_range_grainy_frame);
        let model = first_grain_model(&units);
        assert_eq!(
            (
                model.film_grain_block_size,
                model.overlap_flag,
                model.clip_to_restricted_range,
                model.mc_identity,
            ),
            expected,
            "{name}"
        );
        assert_ne!(grained, recon, "{name}: no grain");
        let decoded = decode(&units.concat());
        assert_same_samples(&decoded, &grained, name);
        if expected.2 {
            assert_restricted_bounds(&decoded, &cfg, expected.3, name);
        }
        each_case([2, 8], |threads| {
            assert!(
                grain_stream(cfg.clone(), threads, true, near_range_grainy_frame).0 == units,
                "{name}: {threads}"
            );
        });
    }
}

/// AVM synthesizes the same grain as splot for 16x16 and 32x32 block sizes,
/// overlap blending, `clip_to_restricted_range`, `fg_mc_identity = 1`, and
/// 4:2:0 / 4:2:2 / 4:4:4 at 8 and 10 bits.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_grain_modes_like_splot() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    for (name, cfg, _) in mode_configs() {
        let (units, grained, _) = grain_stream(cfg.clone(), 1, true, near_range_grainy_frame);
        let avm = avm_decode(&avmdec, &units, (72, 40), cfg.bit_depth, name);
        assert!(avm == grained, "{name}: AVM output differs");
    }
}
