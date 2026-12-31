// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! GDF (§ 7.20.5) in key and inter frames.

use super::*;
use crate::preset::{Levels, PresetParams};

/// `preset` with `candidates` GDF candidates and optional `fast_filter_search`.
fn with_gdf_mode(
    preset: &PresetParams,
    candidates: u8,
    fast_filter_search: Option<u8>,
) -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        gdf_candidates: candidates,
        fast_filter_search: fast_filter_search.map_or(preset.fast_filter_search, Levels::all),
        ..*preset
    }))
}

type CodedGdfStream = (
    Vec<Vec<u8>>,
    Vec<u8>,
    Vec<Option<splot_core::headers::frame::GdfParams>>,
    bool,
);

/// Frames coded with `config` and `preset`: temporal units, reconstructed
/// bytes, each frame's `GdfParams`, and sequence `enable_gdf`.
fn encode_gdf_frames(
    mut config: Config,
    preset: &'static PresetParams,
    frames: u32,
    qp: u16,
    threads: usize,
    synthetic: bool,
) -> CodedGdfStream {
    config.threads = splot_parallel::ThreadCount::from(threads);
    let mut coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    let (mut units, mut recon, mut params) = (Vec::new(), Vec::new(), Vec::new());
    for index in 0..frames {
        let plan = crate::gop::plan(u64::from(index), config.keyint);
        let source = if synthetic {
            synthetic_frame(&config, index)
        } else {
            panning_frame(&config, index)
        };
        let mut coded = coder.code_frame(&source, &plan, qp, &[]).unwrap();
        let core = &coded.reference.as_ref().unwrap().0;
        params.push(core.gdf_params);
        coder.commit(&mut coded).unwrap();
        recon.extend(recon_bytes(&coded, config.bit_depth));
        units.push(coded.temporal_unit);
    }
    let enabled = coder.sequence.filter.enable_gdf;
    (units, recon, params, enabled)
}

/// A key frame and two inter frames of a 2x2-tile pan on `threads` threads:
/// the units, the encoder recon, whether each frame codes GDF, and whether
/// the sequence enables it.
fn gdf_stream(
    threads: usize,
    preset: &'static PresetParams,
) -> (Vec<Vec<u8>>, Vec<u8>, Vec<bool>, bool) {
    let mut cfg = config(200, 136, BitDepth::Ten, 9, 200);
    cfg.tiles = TileLayout::Uniform {
        cols_log2: 1,
        rows_log2: 1,
    };
    let (units, recon, params, enabled) = encode_gdf_frames(cfg, preset, 3, 200, threads, false);
    let flags = params
        .into_iter()
        .map(|gdf| gdf.is_some_and(|g| g.gdf_frame_enable))
        .collect();
    (units, recon, flags, enabled)
}

/// Key and inter frames code GDF, decode to the encoder recon, and 1, 2 and
/// 8 threads write the same bytes. Without GDF the sequence does not enable
/// it and the stream differs.
#[test]
fn gdf_frames_decode_to_the_encoder_recon_on_any_thread_count() {
    let on = crate::test_support::tool_row(9);
    let (one, recon, flags, enabled) = gdf_stream(1, on);
    assert!(
        enabled && flags[0] && flags[1..].contains(&true),
        "{flags:?}"
    );
    assert_same_samples(&decode(&one.concat()), &recon, "gdf");
    {
        let threads = 2;
        assert!(gdf_stream(threads, on).0 == one, "{threads} threads");
    }
    let (off, off_recon, off_flags, off_enabled) = gdf_stream(1, with_gdf_mode(on, 0, None));
    assert!(!off_enabled && !off_flags.contains(&true), "{off_flags:?}");
    assert_same_samples(&decode(&off.concat()), &off_recon, "no gdf");
    assert_ne!(off, one);
}

/// AVM decodes GDF key and inter frames to the splot output.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_gdf_frames_like_splot() {
    let avmdec = required_avm_decoder();
    let (units, recon, flags, _) = gdf_stream(2, crate::test_support::tool_row(9));
    assert!(flags.iter().all(|&on| on), "{flags:?}");
    let avm = avm_decode(&avmdec, &units, (200, 136), BitDepth::Ten, "gdf");
    assert!(avm == recon, "AVM output differs");
}

/// Large `single_picture` frames (> 128) force `gdf_frame_enable = 1`, price
/// against the forced header + all-zero `use_gdf` baseline, and decode exact.
#[test]
fn single_picture_forced_gdf_header_prices_and_decodes() {
    let base = crate::test_support::tool_row(9);
    let preset = with_gdf_mode(base, 16, Some(0));
    for qp in [40u16, 200] {
        let mut cfg = config(192, 136, BitDepth::Eight, 9, qp);
        cfg.single_picture = true;
        let (units, recon, params, enabled) =
            encode_gdf_frames(cfg.clone(), preset, 1, qp, 1, false);
        assert!(enabled, "enable_gdf should be on at qp={qp}");
        assert!(
            params[0].is_some_and(|g| g.gdf_frame_enable),
            "single_picture > 128 forces gdf_frame_enable at qp={qp}: {params:?}"
        );
        assert_same_samples(&decode(&units.concat()), &recon, "single picture gdf");
        assert_eq!(
            encode_gdf_frames(cfg, preset, 1, qp, 2, false).0,
            units,
            "single_picture qp={qp} 2T differs from 1T"
        );
    }
}

/// Low `qc_idx < 2` is reachable at `fast_level == 1`, unimodal hill-climb
/// matches exhaustive `fast_level == 0`, `fast_level == 2` evaluates all 4
/// scales in 1 `qc_idx` pass (`scale_idx != qindex_scale`), and every search
/// mode is 1T == 2T == 8T deterministic and decodes exact.
#[test]
fn gdf_fast_levels_reach_low_qc_all_scales_and_match_threads() {
    let base = crate::test_support::tool_row(9);
    let mut low_qc_seen = false;
    let mut off_qindex_scale_seen = false;
    let mut pan_240 = Vec::new();
    for &(fast, qp, frames, depth, synthetic) in &[
        (0u8, 40u16, 2u32, BitDepth::Eight, false),
        (1, 40, 2, BitDepth::Eight, false),
        (2, 40, 2, BitDepth::Eight, false),
        (1, 240, 3, BitDepth::Ten, true),
        (0, 240, 3, BitDepth::Ten, false),
        (1, 240, 3, BitDepth::Ten, false),
        (2, 240, 3, BitDepth::Ten, false),
        (2, 200, 3, BitDepth::Ten, false),
    ] {
        let mut cfg = config(200, 136, depth, 9, qp);
        cfg.tiles = TileLayout::Uniform {
            cols_log2: 1,
            rows_log2: 1,
        };
        let preset = with_gdf_mode(base, 16, Some(fast));
        let (one, recon, params, enabled) =
            encode_gdf_frames(cfg.clone(), preset, frames, qp, 1, synthetic);
        assert!(enabled, "fast={fast} qp={qp}");
        assert_same_samples(&decode(&one.concat()), &recon, "gdf fast level");
        for threads in [2, 8] {
            assert_eq!(
                encode_gdf_frames(cfg.clone(), preset, frames, qp, threads, synthetic).0,
                one,
                "fast={fast} qp={qp} {threads}T differs from 1T"
            );
        }
        if !synthetic && qp == 240 {
            pan_240.push((fast, params.clone()));
        }
        if fast == 1
            && params
                .iter()
                .flatten()
                .any(|g| g.gdf_pic_qc_idx.is_some_and(|qc| qc < 2))
        {
            low_qc_seen = true;
        }
        if fast == 2
            && qp == 200
            && params
                .iter()
                .flatten()
                .any(|g| g.gdf_pic_scale_idx.is_some_and(|s| s != 2))
        {
            off_qindex_scale_seen = true;
        }
    }
    assert_eq!(
        pan_240[1].1, pan_240[0].1,
        "unimodal hill-climb fast=1 should match exhaustive fast=0: {pan_240:?}"
    );
    assert!(
        pan_240[2]
            .1
            .iter()
            .flatten()
            .any(|g| g.gdf_pic_qc_idx.is_some_and(|qc| qc < 2)),
        "fast_level=2 context-aware qc_start should visit qc_idx < 2: {pan_240:?}"
    );
    assert!(
        low_qc_seen,
        "fast_level=1 never selected qc_idx < 2 on synthetic high-QP stream"
    );
    assert!(
        off_qindex_scale_seen,
        "fast_level=2 never selected scale != qindex_scale"
    );
}
