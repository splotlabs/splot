// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration, anti-starvation safeguard, and AVM parity tests for Item 8 SOTA
//! intra tools (IBP, WAIP, MRLS, DIP, FSC, Hadamard CfL, MHCCP, and DPCM).

use crate::cfl_filter::{cfl_ds_filter, sited_frame_of};
use crate::config::{ContentClass, RateControlMode, TileLayout};
use crate::encoder_syntax::{Direction, IntraMode};
use crate::intra_frame::IntraFrameCoder;
use crate::preset::Preset;
use crate::test_support::{
    assert_same_samples, avm_decode, decode, encode_units, raw_bytes, recon_bytes,
    required_avm_decoder, stripes,
};
use crate::trace::{
    CommittedData, DecisionEvent, DecisionKind, DecisionTraceRequest, LeafPrediction,
};
use crate::{BitDepth, Config, PixelFormat, SourceFrame};
use splot_parallel::ThreadCount;

fn sota_frame(config: &Config, seed: u32, striped: bool) -> SourceFrame {
    let max = i32::from(config.bit_depth.max_sample());
    let shift = 10 - config.bit_depth.bits();
    let sizes = config.plane_sizes().unwrap();
    let d45 = stripes(IntraMode::D45, 0);
    let planes = core::array::from_fn(|plane| {
        let Some(&size) = sizes.get(plane) else {
            return Vec::new();
        };
        let (w, h) = (size.width(), size.height());
        let mut out = Vec::with_capacity(w * h);
        for y in 0..h {
            for x in 0..w {
                let sample = if striped && plane == 0 {
                    let tile =
                        d45[(y % 64) * 64 + ((x + usize::try_from(seed).unwrap_or(0) * 7) % 64)];
                    (i32::from(tile) << 2) >> shift
                } else {
                    let dx = x as i32 - w as i32 / 2;
                    let dy = y as i32 - h as i32 / 2;
                    let curve =
                        (dx * dx + dy * dy * 2 + i32::from(seed as u16) * 43 + plane as i32 * 97)
                            .rem_euclid(max + 1);
                    let edge = if ((x + y) / 16 + usize::try_from(seed).unwrap_or(0)) % 2 == 0 {
                        120 >> shift
                    } else {
                        0
                    };
                    (curve / 2 + edge).clamp(0, max)
                };
                out.push(sample as u16);
            }
        }
        out
    });
    SourceFrame::new(config, u64::from(seed), planes).unwrap()
}

fn coded_stream(
    mut config: Config,
    frames: &[SourceFrame],
    threads: usize,
) -> (Vec<Vec<u8>>, Vec<u8>) {
    config.threads = ThreadCount::from(threads);
    let [natural, screen] = config.validated_presets(|_, _| {}).unwrap();
    let preset = if config.content_class == ContentClass::Screen {
        &screen
    } else {
        &natural
    };
    let qp = match config.rate_control {
        RateControlMode::ConstantQp { qp } => qp,
        _ => 110,
    };
    let mut coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    let (mut units, mut recon) = (Vec::new(), Vec::new());
    for (idx, frame) in frames.iter().enumerate() {
        let plan = crate::gop::plan(idx as u64, config.keyint);
        let coded = coder.encode_frame(frame, &plan, qp).unwrap();
        recon.extend(recon_bytes(&coded, config.bit_depth));
        units.push(coded.temporal_unit);
    }
    (units, recon)
}

fn base_cfg(w: u32, h: u32, chroma: PixelFormat, depth: BitDepth, preset: u8, qp: u16) -> Config {
    let mut cfg = Config::new(w, h);
    cfg.chroma = chroma;
    cfg.bit_depth = depth;
    cfg.preset = Preset::new(preset).unwrap();
    cfg.rate_control = RateControlMode::ConstantQp { qp };
    cfg.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 0,
    };
    cfg
}

/// WAIP direction wrapping activates only for rectangular aspect ratios, and
/// MRLS + DIP + FSC streams decode cleanly and deterministically across threads.
#[test]
fn waip_wraparound_and_dip_fsc_mrls_decode_deterministically() {
    let d45 = Direction::of(IntraMode::D45).unwrap();
    let edge_low = d45.next_wrapped(-3, false).unwrap();
    assert!(edge_low.next_wrapped(-1, false).is_none());
    let wrapped_high = edge_low.next_wrapped(-1, true).unwrap();
    assert_eq!(wrapped_high.index(), 55);
    assert_eq!(wrapped_high.next_wrapped(1, true).unwrap().index(), 0);

    for (chroma, depth, content, preset) in [
        (PixelFormat::Yuv420, BitDepth::Eight, ContentClass::Auto, 2),
        (PixelFormat::Yuv420, BitDepth::Ten, ContentClass::Auto, 4),
        (
            PixelFormat::Yuv444,
            BitDepth::Eight,
            ContentClass::Screen,
            2,
        ),
    ] {
        let mut cfg = base_cfg(136, 72, chroma, depth, preset, 110);
        cfg.content_class = content;
        cfg.preset_overrides = vec![
            ("dip".into(), "true".into()),
            ("dip_trials".into(), "2".into()),
            ("mrl_modes".into(), "4".into()),
            ("intra_rate_rank".into(), "true".into()),
        ];
        let frames: Vec<_> = (0..2).map(|i| sota_frame(&cfg, i, i == 0)).collect();
        let (u1, recon) = coded_stream(cfg.clone(), &frames, 1);
        assert_same_samples(
            &decode(&u1.concat()),
            &recon,
            &format!("{chroma:?} {depth:?}"),
        );
        let (u2, _) = coded_stream(cfg, &frames, 2);
        assert_eq!(u1, u2);
    }
}

/// Small 4x4 chroma crops recover `cfl_ds_filter_index`, and CfL RDO + MHCCP +
/// CCTX + SDP streams decode to the encoder recon across formats and depths.
#[test]
fn cfl_rdo_mhccp_cctx_sdp_and_small_filter_decode_cleanly() {
    for (w, h, chroma) in [(12, 12, PixelFormat::Yuv420), (12, 8, PixelFormat::Yuv422)] {
        for idx in 0..3 {
            let frame = sited_frame_of(w, h, chroma, idx, BitDepth::Ten);
            assert_eq!(
                usize::from(cfl_ds_filter(crate::test_simd_backend(), &frame)),
                idx,
                "{w}x{h} {chroma:?} filter {idx}"
            );
        }
    }
    for chroma in [
        PixelFormat::Yuv420,
        PixelFormat::Yuv422,
        PixelFormat::Yuv444,
    ] {
        for depth in [BitDepth::Eight, BitDepth::Ten] {
            let mut cfg = base_cfg(136, 72, chroma, depth, 2, 110);
            cfg.preset_overrides = vec![
                ("cfl_zero_alpha".into(), "true".into()),
                ("cfl_rdo".into(), "true".into()),
                ("mhccp".into(), "true".into()),
                ("cctx".into(), "true".into()),
                ("sdp".into(), "true".into()),
            ];
            let frames: Vec<_> = (0..2).map(|i| sota_frame(&cfg, i, false)).collect();
            let (u1, recon) = coded_stream(cfg.clone(), &frames, 1);
            assert_same_samples(
                &decode(&u1.concat()),
                &recon,
                &format!("{chroma:?} {depth:?}"),
            );
            let (u2, _) = coded_stream(cfg, &frames, 2);
            assert_eq!(u1, u2);
        }
    }
}

/// Lossless DPCM pre-screening with SDP round-trips bit-exact to source across
/// subsampling formats and bit depths.
#[test]
fn lossless_dpcm_prescreen_roundtrips_bit_exact() {
    for (chroma, depth) in [
        (PixelFormat::Yuv420, BitDepth::Eight),
        (PixelFormat::Yuv444, BitDepth::Ten),
    ] {
        let mut cfg = base_cfg(64, 64, chroma, depth, 6, 0);
        cfg.tiles = TileLayout::Uniform {
            cols_log2: 0,
            rows_log2: 0,
        };
        cfg.preset_overrides = vec![
            ("lossless_dpcm".into(), "true".into()),
            ("sdp".into(), "true".into()),
        ];
        let frame = sota_frame(&cfg, 1, false);
        let samples = frame.samples();
        let raw = raw_bytes(samples.iter().map(Vec::as_slice), depth);
        let units = encode_units(&cfg, [frame]);
        assert_same_samples(
            &decode(&units.concat()),
            &raw,
            &format!("lossless {chroma:?}"),
        );
    }
}

/// Cross-gate diagonal rescue keeps directional intra alive on diagonal inter
/// blocks, and `!leaf_coded()` checks chroma so chroma-only leaves never drop.
#[test]
fn anti_starvation_guards_diagonal_intra_and_chroma_breakout() {
    let mut cfg = base_cfg(128, 96, PixelFormat::Yuv420, BitDepth::Eight, 6, 90);
    cfg.tiles = TileLayout::Uniform {
        cols_log2: 0,
        rows_log2: 0,
    };
    cfg.threads = ThreadCount::from(1);
    cfg.preset_overrides = vec![
        ("intra_gate".into(), "0".into()),
        ("fast_md".into(), "1".into()),
        ("mds0_budgets".into(), "4,2,2".into()),
    ];
    let f0 = sota_frame(&cfg, 0, false);
    let f1 = sota_frame(&cfg, 3, true);
    let trace_req =
        DecisionTraceRequest::new(1..2, 16_384, 1 << 20).with_kind(DecisionKind::CommittedBlocks);
    let mut enc = crate::Encoder::new(cfg.clone()).unwrap();
    enc.start_decision_trace(trace_req);
    enc.send_frame(f0).unwrap();
    enc.send_frame(f1).unwrap();
    enc.flush().unwrap();
    while enc.receive_packet().unwrap().is_some() {}
    let trace = enc.take_decision_trace().unwrap();
    let has_diagonal_intra = trace.events.iter().any(|ev| {
        matches!(
            ev,
            DecisionEvent::Committed(node)
                if matches!(
                    node.data,
                    CommittedData::Block(cand)
                        if matches!(
                            cand.prediction,
                            LeafPrediction::Intra { modes, .. } if modes.y_mode == IntraMode::D45
                        )
                )
        )
    });
    assert!(
        has_diagonal_intra,
        "expected cross_gate/diag_pass rescue for D45 intra on frame 1"
    );

    let mut chroma_cfg = base_cfg(64, 64, PixelFormat::Yuv444, BitDepth::Eight, 6, 120);
    chroma_cfg.tiles = TileLayout::Uniform {
        cols_log2: 0,
        rows_log2: 0,
    };
    let y = vec![128u16; 64 * 64];
    let uv: Vec<u16> = (0..64 * 64)
        .map(|i| {
            if ((i % 64) / 8 + (i / 64) / 8) % 2 == 0 {
                48
            } else {
                208
            }
        })
        .collect();
    let frame = SourceFrame::new(&chroma_cfg, 0, [y, uv.clone(), uv]).unwrap();
    let units = encode_units(&chroma_cfg, [frame]);
    let dec = decode(&units.concat());
    let u_plane = &dec[64 * 64..2 * 64 * 64];
    let contrast = u_plane.iter().map(|&v| v.abs_diff(128)).max().unwrap_or(0);
    assert!(
        contrast >= 40,
        "chroma breakout erased textured chroma (contrast={contrast})"
    );
}

/// Bit-for-bit AVM oracle parity across SOTA intra configurations (natural
/// 10b 4:2:0, 8b 4:2:2, screen 4:4:4 DIP+FSC, monochrome 4:0:0, and lossless DPCM).
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_intra_sota_suite_bit_for_bit() {
    let avmdec = required_avm_decoder();
    for (chroma, depth, content, preset, qp) in [
        (
            PixelFormat::Yuv420,
            BitDepth::Ten,
            ContentClass::Auto,
            2,
            110,
        ),
        (
            PixelFormat::Yuv422,
            BitDepth::Eight,
            ContentClass::Auto,
            2,
            110,
        ),
        (
            PixelFormat::Yuv444,
            BitDepth::Eight,
            ContentClass::Screen,
            2,
            110,
        ),
        (
            PixelFormat::Monochrome,
            BitDepth::Eight,
            ContentClass::Auto,
            4,
            110,
        ),
        (
            PixelFormat::Yuv420,
            BitDepth::Eight,
            ContentClass::Auto,
            6,
            0,
        ),
    ] {
        let mut cfg = base_cfg(136, 72, chroma, depth, preset, qp);
        cfg.content_class = content;
        let frames: Vec<_> = (0..2).map(|i| sota_frame(&cfg, i, i == 0)).collect();
        let (units, recon) = coded_stream(cfg, &frames, 2);
        let avm = avm_decode(
            &avmdec,
            &units,
            (136, 72),
            depth,
            &format!("{chroma:?} p{preset}"),
        );
        assert!(
            avm == recon,
            "AVM mismatch on {chroma:?} {depth:?} p{preset} qp={qp}"
        );
    }
}
