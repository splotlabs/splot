// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Parity hiding coverage across bit depths, chroma formats, content classes,
//! TCQ mutual exclusion, and AVM decoder roundtrip.

use super::*;
use crate::ContentClass;
use crate::preset::{Levels, PresetParams};

#[test]
fn parity_hiding_excludes_single_picture_when_tcq_active() {
    let params: &'static PresetParams = Box::leak(Box::new(PresetParams {
        parity_hiding: true,
        tcq: Levels::all(true),
        ..*crate::test_support::tool_row(6)
    }));
    let mut cfg = config(64, 48, BitDepth::Eight, 6, 80);
    cfg.single_picture = true;
    let coder = IntraFrameCoder::with_preset(&cfg, params).unwrap();
    assert!(!coder.sequence.transform_quant_entropy.enable_parity_hiding);

    let intra_only_tcq: &'static PresetParams = Box::leak(Box::new(PresetParams {
        parity_hiding: true,
        tcq: Levels::by_frame([true, false, false, false]),
        ..*crate::test_support::tool_row(6)
    }));
    let coder_sp = IntraFrameCoder::with_preset(&cfg, intra_only_tcq).unwrap();
    assert!(
        !coder_sp
            .sequence
            .transform_quant_entropy
            .enable_parity_hiding
    );
}

#[test]
fn parity_hiding_decodes_across_depths_chroma_and_screen() {
    let cases = [
        (
            BitDepth::Eight,
            PixelFormat::Yuv420,
            ContentClass::Natural,
            6u8,
        ),
        (BitDepth::Ten, PixelFormat::Yuv422, ContentClass::Natural, 6),
        (
            BitDepth::Eight,
            PixelFormat::Yuv444,
            ContentClass::Natural,
            8,
        ),
        (
            BitDepth::Ten,
            PixelFormat::Monochrome,
            ContentClass::Screen,
            6,
        ),
    ];
    for (bit_depth, chroma, content, preset) in cases {
        let params: &'static PresetParams = Box::leak(Box::new(PresetParams {
            parity_hiding: true,
            tcq: Levels::all(false),
            ..*crate::test_support::tool_row(preset)
        }));
        let mut cfg = config(64, 40, bit_depth, preset, 80);
        cfg.chroma = chroma;
        cfg.content_class = content;
        cfg.keyint = core::num::NonZeroU32::new(3).unwrap();
        let mut coder = IntraFrameCoder::with_preset(&cfg, params).unwrap();
        assert!(coder.sequence.transform_quant_entropy.enable_parity_hiding);
        let (mut units, mut recon) = (Vec::new(), Vec::new());
        for index in 0..3u32 {
            let plan = crate::gop::plan(u64::from(index), cfg.keyint);
            let source = synthetic_frame(&cfg, 30 + index);
            let coded = coder.encode_frame(&source, &plan, 80).unwrap();
            recon.extend_from_slice(&recon_bytes(&coded, bit_depth));
            units.push(coded.temporal_unit);
        }
        assert_same_samples(
            &decode(&units.concat()),
            &recon,
            &format!("{bit_depth:?}/{chroma:?}/{content:?}"),
        );
    }
}

/// AVM decodes parity-hiding key, inter, and screen streams across bit depths and chroma formats.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_parity_hiding_across_depths_and_chroma() {
    let avmdec = required_avm_decoder();
    let cases = [
        (BitDepth::Eight, PixelFormat::Yuv420, ContentClass::Natural),
        (BitDepth::Ten, PixelFormat::Yuv422, ContentClass::Natural),
        (BitDepth::Eight, PixelFormat::Yuv444, ContentClass::Screen),
        (BitDepth::Ten, PixelFormat::Monochrome, ContentClass::Screen),
    ];
    for (bit_depth, chroma, content) in cases {
        let params: &'static PresetParams = Box::leak(Box::new(PresetParams {
            parity_hiding: true,
            tcq: Levels::all(false),
            ..*crate::test_support::tool_row(6)
        }));
        let mut cfg = config(72, 40, bit_depth, 6, 80);
        cfg.chroma = chroma;
        cfg.content_class = content;
        cfg.keyint = core::num::NonZeroU32::new(3).unwrap();
        let mut coder = IntraFrameCoder::with_preset(&cfg, params).unwrap();
        let (mut units, mut recon) = (Vec::new(), Vec::new());
        for index in 0..3u32 {
            let plan = crate::gop::plan(u64::from(index), cfg.keyint);
            let source = synthetic_frame(&cfg, 50 + index);
            let coded = coder.encode_frame(&source, &plan, 80).unwrap();
            recon.extend_from_slice(&recon_bytes(&coded, bit_depth));
            units.push(coded.temporal_unit);
        }
        let avm = avm_decode(&avmdec, &units, (72, 40), bit_depth, "parity-hiding");
        assert!(
            avm == recon,
            "AVM mismatch for {bit_depth:?}/{chroma:?}/{content:?}"
        );
    }
}

#[test]
fn parity_hiding_is_deterministic_across_8_threads() {
    let params: &'static PresetParams = Box::leak(Box::new(PresetParams {
        parity_hiding: true,
        tcq: Levels::all(false),
        ..*crate::test_support::tool_row(6)
    }));
    let encode_with = |threads: usize| {
        let mut cfg = config(128, 96, BitDepth::Eight, 6, 80);
        cfg.tiles = crate::config::TileLayout::Uniform {
            cols_log2: 1,
            rows_log2: 1,
        };
        cfg.threads = splot_parallel::ThreadCount::from(threads);
        cfg.keyint = core::num::NonZeroU32::new(3).unwrap();
        let mut coder = IntraFrameCoder::with_preset(&cfg, params).unwrap();
        let (mut units, mut recon) = (Vec::new(), Vec::new());
        for index in 0..3u32 {
            let plan = crate::gop::plan(u64::from(index), cfg.keyint);
            let source = synthetic_frame(&cfg, 70 + index);
            let coded = coder.encode_frame(&source, &plan, 80).unwrap();
            recon.extend_from_slice(&recon_bytes(&coded, BitDepth::Eight));
            units.push(coded.temporal_unit);
        }
        (units, recon)
    };
    let (u1, r1) = encode_with(1);
    let (u8, r8) = encode_with(8);
    assert_eq!(u1, u8);
    assert_eq!(r1, r8);
    assert_same_samples(&decode(&u8.concat()), &r8, "8T parity hiding");
}

#[test]
fn hybrid_tcq_ph_gop_ph_ist_and_natural_fsc_tcq_streams_decode() {
    let hybrid: &'static PresetParams = Box::leak(Box::new(PresetParams {
        parity_hiding: true,
        tcq: Levels::by_frame([true, true, false, false]),
        ..crate::preset::SCREEN_PRESETS[6]
    }));
    assert!(hybrid.parity_hiding);
    let mut cfg_hyb = config(72, 48, BitDepth::Eight, 6, 80);
    cfg_hyb.content_class = ContentClass::Screen;
    cfg_hyb.keyint = core::num::NonZeroU32::new(5).unwrap();
    let mut coder_hyb = IntraFrameCoder::with_preset(&cfg_hyb, hybrid).unwrap();
    assert!(
        coder_hyb
            .sequence
            .transform_quant_entropy
            .enable_parity_hiding
    );
    let (mut u_hyb, mut r_hyb) = (Vec::new(), Vec::new());
    for index in 0..5u32 {
        let plan = crate::gop::plan(u64::from(index), cfg_hyb.keyint);
        let coded = coder_hyb
            .encode_frame(&synthetic_frame(&cfg_hyb, 90 + index), &plan, 80)
            .unwrap();
        r_hyb.extend_from_slice(&recon_bytes(&coded, BitDepth::Eight));
        u_hyb.push(coded.temporal_unit);
    }
    assert_same_samples(&decode(&u_hyb.concat()), &r_hyb, "hybrid PH+TCQ GOP");

    let ph_ist: &'static PresetParams = Box::leak(Box::new(PresetParams {
        parity_hiding: true,
        tcq: Levels::all(false),
        intra_ist_trials: 8,
        ..*crate::test_support::tool_row(6)
    }));
    let mut cfg_ist = config(64, 48, BitDepth::Eight, 6, 80);
    cfg_ist.keyint = core::num::NonZeroU32::new(3).unwrap();
    let mut coder_ist = IntraFrameCoder::with_preset(&cfg_ist, ph_ist).unwrap();
    let (mut u_ist, mut r_ist) = (Vec::new(), Vec::new());
    for index in 0..3u32 {
        let plan = crate::gop::plan(u64::from(index), cfg_ist.keyint);
        let coded = coder_ist
            .encode_frame(&synthetic_frame(&cfg_ist, 110 + index), &plan, 80)
            .unwrap();
        r_ist.extend_from_slice(&recon_bytes(&coded, BitDepth::Eight));
        u_ist.push(coded.temporal_unit);
    }
    assert_same_samples(&decode(&u_ist.concat()), &r_ist, "PH+IST");

    let nat_fsc: &'static PresetParams = Box::leak(Box::new(PresetParams {
        fsc: true,
        idtx_intra: true,
        tcq: Levels::all(true),
        parity_hiding: true,
        ..*crate::test_support::tool_row(4)
    }));
    let mut cfg_fsc = config(64, 48, BitDepth::Eight, 4, 80);
    cfg_fsc.keyint = core::num::NonZeroU32::new(3).unwrap();
    let mut coder_fsc = IntraFrameCoder::with_preset(&cfg_fsc, nat_fsc).unwrap();
    let (mut u_fsc, mut r_fsc) = (Vec::new(), Vec::new());
    for index in 0..3u32 {
        let plan = crate::gop::plan(u64::from(index), cfg_fsc.keyint);
        let coded = coder_fsc
            .encode_frame(&synthetic_frame(&cfg_fsc, 130 + index), &plan, 80)
            .unwrap();
        r_fsc.extend_from_slice(&recon_bytes(&coded, BitDepth::Eight));
        u_fsc.push(coded.temporal_unit);
    }
    assert_same_samples(
        &decode(&u_fsc.concat()),
        &r_fsc,
        "natural FSC+idtx_intra+TCQ",
    );
}

/// AVM decodes hybrid PH+TCQ GOP, PH+IST, and natural FSC+idtx_intra+TCQ streams.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_hybrid_ph_tcq_ph_ist_and_fsc_tcq() {
    let avmdec = required_avm_decoder();
    let cases: [(&'static PresetParams, ContentClass, u32, &str); 3] = [
        (
            Box::leak(Box::new(PresetParams {
                parity_hiding: true,
                tcq: Levels::by_frame([true, true, false, false]),
                ..crate::preset::SCREEN_PRESETS[6]
            })),
            ContentClass::Screen,
            5,
            "hybrid-ph-tcq-gop",
        ),
        (
            Box::leak(Box::new(PresetParams {
                parity_hiding: true,
                tcq: Levels::all(false),
                intra_ist_trials: 8,
                ..*crate::test_support::tool_row(6)
            })),
            ContentClass::Natural,
            3,
            "ph-ist",
        ),
        (
            Box::leak(Box::new(PresetParams {
                fsc: true,
                idtx_intra: true,
                tcq: Levels::all(true),
                parity_hiding: true,
                ..*crate::test_support::tool_row(4)
            })),
            ContentClass::Natural,
            3,
            "natural-fsc-idtx-tcq",
        ),
    ];
    for (params, content, frames, label) in cases {
        let mut cfg = config(72, 48, BitDepth::Eight, 6, 80);
        cfg.content_class = content;
        cfg.keyint = core::num::NonZeroU32::new(frames).unwrap();
        let mut coder = IntraFrameCoder::with_preset(&cfg, params).unwrap();
        let (mut units, mut recon) = (Vec::new(), Vec::new());
        for index in 0..frames {
            let plan = crate::gop::plan(u64::from(index), cfg.keyint);
            let coded = coder
                .encode_frame(&synthetic_frame(&cfg, 150 + index), &plan, 80)
                .unwrap();
            recon.extend_from_slice(&recon_bytes(&coded, BitDepth::Eight));
            units.push(coded.temporal_unit);
        }
        let avm = avm_decode(&avmdec, &units, (72, 48), BitDepth::Eight, label);
        assert!(avm == recon, "AVM mismatch for {label}");
    }
}
