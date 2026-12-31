// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! CDEF on skipped transform blocks and the full CDEF strength and damping
//! search (§ 5.18.7.10), the luma loop-restoration unit size search
//! (§ 5.18.7.11), and deblocking of prediction sub-units, split luma offsets
//! and wide offsets (§ 5.18.5.2) in key and inter frames.

use super::*;
use crate::preset::PresetParams;

/// `preset` with the CDEF-on-skip search `on`.
fn with_cdef_on_skip(preset: &PresetParams, on: bool) -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        cdef_on_skip: on,
        ..*preset
    }))
}

/// A key frame and three inter frames of a two-tile pan on `threads`
/// threads: the units, the encoder recon and `flag` of each frame header.
fn filter_stream(
    threads: usize,
    preset: &'static PresetParams,
    flag: fn(&FrameHeaderCore) -> bool,
) -> (Vec<Vec<u8>>, Vec<u8>, Vec<bool>) {
    tiled_filter_stream(threads, preset, flag, 1)
}

/// [`filter_stream`] in `1 << cols_log2` tile columns.
fn tiled_filter_stream(
    threads: usize,
    preset: &'static PresetParams,
    flag: fn(&FrameHeaderCore) -> bool,
    cols_log2: u8,
) -> (Vec<Vec<u8>>, Vec<u8>, Vec<bool>) {
    let mut config = config(200, 136, BitDepth::Eight, 9, 160);
    config.tiles = TileLayout::Uniform {
        cols_log2,
        rows_log2: 0,
    };
    config.threads = splot_parallel::ThreadCount::from(threads);
    let mut coder = IntraFrameCoder::with_preset(&config, preset).unwrap();
    let (mut units, mut recon, mut flags) = (Vec::new(), Vec::new(), Vec::new());
    for index in 0..4 {
        let plan = crate::gop::plan(u64::from(index), config.keyint);
        let mut coded = coder
            .code_frame(&panning_frame(&config, index), &plan, 160, &[])
            .unwrap();
        let core = &coded.reference.as_ref().unwrap().0;
        flags.push(flag(core));
        coder.commit(&mut coded).unwrap();
        recon.extend(recon_bytes(&coded, config.bit_depth));
        units.push(coded.temporal_unit);
    }
    (units, recon, flags)
}

/// `cdef_on_skip_txfm_frame_enable` of `core`.
fn on_skip(core: &FrameHeaderCore) -> bool {
    core.cdef_params
        .as_ref()
        .is_some_and(|cdef| cdef.cdef_on_skip_txfm_frame_enable == Some(true))
}

/// Some frame codes CDEF on skipped blocks; the stream decodes to the encoder
/// recon and 1, 2 and 8 threads write the same bytes. Off, no frame codes it.
#[test]
fn cdef_on_skip_frames_decode_to_the_encoder_recon_on_any_thread_count() {
    let base = crate::test_support::tool_row(9);
    let on = with_cdef_on_skip(base, true);
    let (one, recon, flags) = filter_stream(1, on, on_skip);
    assert!(flags.contains(&true), "{flags:?}");
    assert_same_samples(&decode(&one.concat()), &recon, "cdef on skip");
    {
        let threads = 2;
        assert!(
            filter_stream(threads, on, on_skip).0 == one,
            "{threads} threads"
        );
    }
    let (_, _, off_flags) = filter_stream(1, with_cdef_on_skip(base, false), on_skip);
    assert!(!off_flags.contains(&true), "{off_flags:?}");
}

/// AVM decodes frames with CDEF on skipped blocks to the splot output.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_cdef_on_skip_frames_like_splot() {
    let avmdec = required_avm_decoder();
    let on = with_cdef_on_skip(crate::test_support::tool_row(9), true);
    let (units, recon, flags) = filter_stream(2, on, on_skip);
    assert!(flags.contains(&true), "{flags:?}");
    let avm = avm_decode(&avmdec, &units, (200, 136), BitDepth::Eight, "cdef-skip");
    assert!(avm == recon, "AVM output differs");
}

/// Whether `core` codes CDEF with `cdef_on_skip_txfm_frame_enable = 0`.
fn off_skip(core: &FrameHeaderCore) -> bool {
    core.cdef_params
        .as_ref()
        .is_some_and(|cdef| cdef.cdef_on_skip_txfm_frame_enable == Some(false))
}

/// `cdef_on_skip_mode` 1 and 2 reach the parsed sequence header; every CDEF
/// frame parses the value its mode infers (§ 5.18.7.10); the streams decode
/// to the encoder recon, and 1, 2 and 8 threads write the same bytes.
#[test]
fn cdef_on_skip_modes_decode_to_the_encoder_recon() {
    use splot_core::headers::sequence::CdefOnSkipTxfm;
    let base = crate::test_support::tool_row(9);
    for (mode, expected) in [(1, CdefOnSkipTxfm::AlwaysOn), (2, CdefOnSkipTxfm::Disabled)] {
        let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
            cdef_on_skip_mode: mode,
            cdef_on_skip: mode == 1,
            ..*base
        }));
        let coder =
            IntraFrameCoder::with_preset(&config(200, 136, BitDepth::Eight, 9, 200), preset);
        let filter = coder.unwrap().sequence.filter;
        assert_eq!(filter.cdef_on_skip_txfm, expected);
        let (one, recon, on) = filter_stream(1, preset, on_skip);
        let (_, _, off) = filter_stream(1, preset, off_skip);
        let (coded, inferred_off) = if mode == 1 { (&on, &off) } else { (&off, &on) };
        assert!(
            coded.contains(&true) && !inferred_off.contains(&true),
            "mode {mode}"
        );
        assert_same_samples(&decode(&one.concat()), &recon, &format!("mode {mode}"));
        for threads in [2, 8] {
            assert!(
                filter_stream(threads, preset, on_skip).0 == one,
                "mode {mode}: {threads} threads"
            );
        }
    }
    let mut refused = *base;
    refused.cdef_on_skip = true;
    refused.cdef_on_skip_mode = 2;
    let error = refused.validate().unwrap_err().to_string();
    assert!(
        error.contains("cdef_on_skip_mode") && error.contains("§ 5.4.10"),
        "{error}"
    );
}

/// AVM decodes the streams of both restricted `cdef_on_skip_mode` values.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_cdef_on_skip_modes_like_splot() {
    let avmdec = required_avm_decoder();
    for mode in [1, 2] {
        let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
            cdef_on_skip_mode: mode,
            cdef_on_skip: mode == 1,
            ..*crate::test_support::tool_row(9)
        }));
        let (units, recon, _) = filter_stream(2, preset, on_skip);
        let name = format!("cdef-skip-mode{mode}");
        let avm = avm_decode(&avmdec, &units, (200, 136), BitDepth::Eight, &name);
        assert!(avm == recon, "{name}: AVM output differs");
    }
}

/// Preset 6 with `df_sub_pu` and decoder-side MV refinement.
fn with_df_sub_pu() -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        df_sub_pu: true,
        refinemv: true,
        tip_refinemv: true,
        ..fast_p6()
    }))
}

/// `allow_df_sub_pu` of `core`.
fn sub_pu(core: &FrameHeaderCore) -> bool {
    core.deblocking_filter_params
        .as_ref()
        .is_some_and(|params| params.allow_df_sub_pu)
}

fn planned_df_sub_pu_stream(
    threads: usize,
    preset: &'static PresetParams,
) -> (Vec<u8>, Vec<u8>, Vec<bool>) {
    let mut cfg = config(200, 136, BitDepth::Eight, 9, 160);
    cfg.threads = splot_parallel::ThreadCount::from(threads);
    let coder = IntraFrameCoder::with_preset(&cfg, preset).unwrap();
    let (units, recon, cores, _) = super::carry::planned_stream_of(&cfg, coder, panning_frame, 160);
    let flags = cores.iter().map(sub_pu).collect();
    (units, recon, flags)
}

fn assert_filter_stream_decodes(
    on: &'static PresetParams,
    off_preset: u8,
    check: fn(&FrameHeaderCore) -> bool,
    label: &str,
) {
    let (one, recon, flags) = filter_stream(1, on, check);
    assert!(flags.contains(&true), "{flags:?}");
    assert_same_samples(&decode(&one.concat()), &recon, label);
    assert!(filter_stream(2, on, check).0 == one, "2 threads");
    let (_, _, off) = filter_stream(1, crate::test_support::tool_row(off_preset), check);
    assert!(!off.contains(&true), "{off:?}");
}

fn assert_avm_filter_stream(
    preset: &'static PresetParams,
    check: fn(&FrameHeaderCore) -> bool,
    name: &str,
) {
    let avmdec = required_avm_decoder();
    let (units, recon, flags) = filter_stream(2, preset, check);
    assert!(flags.contains(&true), "{flags:?}");
    let avm = avm_decode(&avmdec, &units, (200, 136), BitDepth::Eight, name);
    assert!(avm == recon, "AVM output differs");
}

/// With `df_sub_pu`, bidirectional inter frames that carry prediction sub-unit
/// edges enable `allow_df_sub_pu`, decode to the encoder recon identically
/// across thread counts, and keep `allow_df_sub_pu = 0` when disabled or absent.
#[test]
fn df_sub_pu_frames_decode_to_the_encoder_recon_on_any_thread_count() {
    let on = with_df_sub_pu();
    let (one, recon, flags) = planned_df_sub_pu_stream(1, on);
    assert!(flags.contains(&true), "{flags:?}");
    assert_same_samples(&decode(&one), &recon, "df sub-pu");
    for threads in [2, 8] {
        assert!(
            planned_df_sub_pu_stream(threads, on).0 == one,
            "{threads} threads"
        );
    }
    let (_, _, off) = planned_df_sub_pu_stream(1, crate::test_support::tool_row(6));
    assert!(!off.contains(&true), "{off:?}");
    let (_, _, no_edges) = filter_stream(1, on, sub_pu);
    assert!(
        !no_edges.contains(&true),
        "expected zero-sub-pu gate: {no_edges:?}"
    );
}

/// AVM decodes frames that deblock prediction sub-units to the splot output.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_df_sub_pu_frames_like_splot() {
    let avmdec = required_avm_decoder();
    let (units, recon, flags) = planned_df_sub_pu_stream(2, with_df_sub_pu());
    assert!(flags.contains(&true), "{flags:?}");
    let avm = avm_decode(&avmdec, &[units], (200, 136), BitDepth::Eight, "df-sub-pu");
    assert!(avm == recon, "AVM output differs");
}

/// Preset 6 with the whole deblocking ladder of `f(5)` and split luma offsets.
fn with_split_deblock() -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        loop_filter_search: 3,
        deblock_luma_split: true,
        deblock_offset_bits: 5,
        ..fast_p6()
    }))
}

/// Whether `core` deblocks luma with different vertical and horizontal
/// offsets, in one direction only, or with an offset outside `-4..=3`.
fn new_deblock_choice(core: &FrameHeaderCore) -> bool {
    core.deblocking_filter_params
        .as_ref()
        .is_some_and(|params| {
            let [v, h, ..] = params.df_delta_q;
            let [v_on, h_on, ..] = params.apply_deblocking_filter;
            v != h || v_on != h_on || !(-4..=3).contains(&v) || !(-4..=3).contains(&h)
        })
}

/// With split luma offsets and `f(5)` offsets some frame codes a new luma
/// deblocking choice; the stream decodes to the encoder recon and 1, 2 and 8
/// threads write the same bytes. With the search of preset 6, no frame does.
#[test]
fn split_deblock_frames_decode_to_the_encoder_recon_on_any_thread_count() {
    assert_filter_stream_decodes(with_split_deblock(), 6, new_deblock_choice, "split deblock");
}

/// AVM decodes frames with split and wide luma deblocking offsets to the
/// splot output.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_split_deblock_frames_like_splot() {
    assert_avm_filter_stream(with_split_deblock(), new_deblock_choice, "split-deblock");
}

/// Preset 9 with the full CDEF search: all 64 strength pairs and every damping.
fn with_full_cdef() -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        cdef_pairs: 64,
        cdef_damping_search: true,
        ..*crate::test_support::tool_row(9)
    }))
}

/// Whether `core` codes CDEF with a strength pair outside the 16-pair ladder
/// or with a damping other than the one its qindex derives.
fn new_cdef_choice(core: &FrameHeaderCore) -> bool {
    let Some(cdef) = core
        .cdef_params
        .as_ref()
        .filter(|cdef| cdef.cdef_frame_enable)
    else {
        return false;
    };
    let qindex = core.quantization_params.map_or(0, |q| q.base_q_idx);
    let derived = crate::loop_filter::cdef_damping(qindex, BitDepth::Eight);
    let ladder = |pair| crate::loop_filter::CDEF_LADDER.contains(&pair);
    cdef.cdef_damping != Some(derived)
        || cdef.strengths.as_slice().iter().any(|set| {
            !ladder((set.y_pri_strength, set.y_sec_strength))
                || !ladder((set.uv_pri_strength, set.uv_sec_strength))
        })
}

/// With `cdef_pairs` 64 and `cdef_damping_search` some frame codes a pair
/// outside the 16-pair ladder or a non-derived damping; the stream decodes to
/// the encoder recon and 1, 2 and 8 threads write the same bytes. Off, no
/// frame does.
#[test]
fn full_cdef_search_frames_decode_to_the_encoder_recon_on_any_thread_count() {
    assert_filter_stream_decodes(with_full_cdef(), 9, new_cdef_choice, "full cdef");
}

/// AVM decodes frames of the full CDEF search to the splot output.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_full_cdef_search_frames_like_splot() {
    assert_avm_filter_stream(with_full_cdef(), new_cdef_choice, "full-cdef");
}

/// Preset 6 with `lr_unit_sizes` luma restoration unit sizes.
fn with_lr_sizes(lr_unit_sizes: u8) -> &'static PresetParams {
    Box::leak(Box::new(PresetParams {
        lr_unit_sizes,
        ..*crate::test_support::tool_row(6)
    }))
}

/// Whether `core` codes luma restoration with units of 256 or 512, larger
/// than every superblock of this stream (at most 128x128).
fn large_lr_units(core: &FrameHeaderCore) -> bool {
    core.lr_params
        .as_ref()
        .is_some_and(|lr| lr.uses_lr && lr.loop_restoration_size[0] >= 256)
}

/// With `lr_unit_sizes` 4 some frame of a one-tile pan codes luma
/// restoration units larger than its superblock; the stream decodes to the encoder recon and 1, 2 and 8
/// threads write the same bytes. With 1, no frame does.
#[test]
fn lr_unit_size_frames_decode_to_the_encoder_recon_on_any_thread_count() {
    let (one, recon, flags) = tiled_filter_stream(1, with_lr_sizes(4), large_lr_units, 0);
    assert!(flags.contains(&true), "{flags:?}");
    assert_same_samples(&decode(&one.concat()), &recon, "lr unit sizes");
    {
        let threads = 2;
        assert!(
            tiled_filter_stream(threads, with_lr_sizes(4), large_lr_units, 0).0 == one,
            "{threads} threads"
        );
    }
    let (_, _, off) = tiled_filter_stream(1, with_lr_sizes(1), large_lr_units, 0);
    assert!(!off.contains(&true), "{off:?}");
}

/// AVM decodes frames with large luma restoration units to the splot output.
#[test]
#[ignore = "needs an AVM decoder build at SPLOT_AVM_DECODER"]
fn avm_decodes_lr_unit_size_frames_like_splot() {
    let avmdec = required_avm_decoder();
    let (units, recon, flags) = tiled_filter_stream(2, with_lr_sizes(4), large_lr_units, 0);
    assert!(flags.contains(&true), "{flags:?}");
    let avm = avm_decode(&avmdec, &units, (200, 136), BitDepth::Eight, "lr-sizes");
    assert!(avm == recon, "AVM output differs");
}

/// `single_picture` defensively forces `cdef_on_skip_txfm = Adaptive` even
/// when the preset sets `cdef_on_skip_mode` to `1` or `2` (§ 5.4.10).
#[test]
fn single_picture_forces_cdef_on_skip_adaptive_and_decodes() {
    use splot_core::headers::sequence::CdefOnSkipTxfm;
    let base = crate::test_support::tool_row(9);
    let mut cfg = config(72, 48, BitDepth::Eight, 9, 160);
    cfg.single_picture = true;
    for mode in [1u8, 2] {
        let preset: &'static PresetParams = Box::leak(Box::new(PresetParams {
            cdef_on_skip_mode: mode,
            cdef_on_skip: mode == 1,
            ..*base
        }));
        let mut coder = IntraFrameCoder::with_preset(&cfg, preset).unwrap();
        assert_eq!(
            coder.sequence.filter.cdef_on_skip_txfm,
            CdefOnSkipTxfm::Adaptive
        );
        let plan = crate::gop::plan(0, cfg.keyint);
        let mut coded = coder
            .code_frame(&panning_frame(&cfg, 0), &plan, 160, &[])
            .unwrap();
        coder.commit(&mut coded).unwrap();
        assert_same_samples(
            &decode(&coded.temporal_unit),
            &recon_bytes(&coded, cfg.bit_depth),
            "single_picture cdef_on_skip",
        );
    }
}
