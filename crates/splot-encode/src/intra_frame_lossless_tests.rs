// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Lossless coding (§ 5.18.6.1 `CodedLossless`): `qp` 0 decodes to the source.

use super::*;
use crate::encoder::Encoder;
use crate::test_support::{avm_decode, avm_decoder};

/// The units and the source bytes of `frames` panning frames of `chroma` at
/// `bit_depth`, coded lossless at `preset` with the `intra_only` field and
/// `overrides` on `threads` threads with a key frame every 6 frames.
fn lossless_stream(
    case: (PixelFormat, BitDepth, u8, u8),
    threads: usize,
    frames: u32,
    overrides: &[(&str, &str)],
) -> (Vec<Vec<u8>>, Vec<u8>) {
    lossless_stream_of(panning_frame, case, threads, frames, overrides)
}

/// [`lossless_stream`] of the frames that `content` makes.
fn lossless_stream_of(
    content: fn(&Config, u32) -> SourceFrame,
    case: (PixelFormat, BitDepth, u8, u8),
    threads: usize,
    frames: u32,
    overrides: &[(&str, &str)],
) -> (Vec<Vec<u8>>, Vec<u8>) {
    let (units, source, _) =
        lossless_stream_traced(content, case, threads, frames, overrides, false);
    (units, source)
}

/// Like [`lossless_stream_of`], optionally capturing committed block decisions.
fn lossless_stream_traced(
    content: fn(&Config, u32) -> SourceFrame,
    (chroma, bit_depth, preset, intra_only): (PixelFormat, BitDepth, u8, u8),
    threads: usize,
    frames: u32,
    overrides: &[(&str, &str)],
    capture_trace: bool,
) -> (Vec<Vec<u8>>, Vec<u8>, Option<crate::trace::DecisionTrace>) {
    let mut config = config(96, 72, bit_depth, preset, 0);
    config.chroma = chroma;
    config.keyint = core::num::NonZeroU32::new(6).unwrap();
    config.threads = splot_parallel::ThreadCount::from(threads);
    config
        .preset_overrides
        .push(("intra_only".to_owned(), intra_only.to_string()));
    for &(name, value) in overrides {
        config
            .preset_overrides
            .push((name.to_owned(), value.to_owned()));
    }
    let mut encoder = Encoder::new(config.clone()).unwrap();
    if capture_trace {
        encoder.start_decision_trace(
            crate::trace::DecisionTraceRequest::new(0..u64::from(frames), usize::MAX, usize::MAX)
                .with_kind(crate::trace::DecisionKind::CommittedBlocks),
        );
    }
    let mut source = Vec::new();
    for index in 0..frames {
        let frame = content(&config, index);
        source.extend(raw_bytes(
            frame.planes().iter().map(Vec::as_slice),
            bit_depth,
        ));
        encoder.send_frame(frame).unwrap();
    }
    encoder.flush().unwrap();
    let units = core::iter::from_fn(|| encoder.receive_packet().unwrap())
        .map(|packet| packet.data)
        .collect();
    let trace = encoder.take_decision_trace();
    (units, source, trace)
}

const CASES: [(PixelFormat, BitDepth, u8, u8); 5] = [
    (PixelFormat::Yuv420, BitDepth::Eight, 6, 0),
    (PixelFormat::Yuv444, BitDepth::Ten, 6, 0),
    (PixelFormat::Yuv420, BitDepth::Ten, 10, 0),
    (PixelFormat::Yuv422, BitDepth::Eight, 0, 0),
    (PixelFormat::Yuv420, BitDepth::Eight, 10, 1),
];

/// Intra, intra-only and inter frames, with a later key frame and SDP trees,
/// decode to the source samples exactly, with the same bytes on 1, 2 and 8
/// threads.
#[test]
fn lossless_streams_decode_to_the_source_on_any_thread_count() {
    each_case(CASES, |case| {
        let name = format!("{case:?}");
        crate::tile_writer::SDP_CODED.set(0);
        let (units, source) = lossless_stream(case, 1, 8, &[]);
        assert!(
            crate::tile_writer::SDP_CODED.get() > 0,
            "{name}: no SDP tree"
        );
        assert_same_samples(&decode(&units.concat()), &source, &name);
        {
            let threads = 2;
            assert_eq!(
                lossless_stream(case, threads, 8, &[]).0,
                units,
                "{name} {threads}"
            );
        }
    });
}

const DPCM: &[(&str, &str)] = &[("lossless_dpcm", "1")];

/// With `lossless_dpcm`, DPCM luma and chroma leaves next to SDP trees decode
/// to the source samples exactly, with the same bytes on 1, 2 and 8 threads.
#[test]
fn lossless_dpcm_streams_decode_to_the_source_on_any_thread_count() {
    each_case(CASES, |case| {
        let name = format!("{case:?}");
        crate::tile_writer::SDP_CODED.set(0);
        crate::tile_writer::DPCM_CODED.set([0; 2]);
        let (units, source) = lossless_stream(case, 1, 8, DPCM);
        let [luma, chroma] = crate::tile_writer::DPCM_CODED.get();
        assert!(luma > 0 && chroma > 0, "{name}: DPCM {luma} {chroma}");
        assert!(
            crate::tile_writer::SDP_CODED.get() > 0,
            "{name}: no SDP tree"
        );
        assert_same_samples(&decode(&units.concat()), &source, &name);
        {
            let threads = 2;
            assert_eq!(
                lossless_stream(case, threads, 8, DPCM).0,
                units,
                "{name} {threads}"
            );
        }
    });
}

const INTER_TX: [&[(&str, &str)]; 2] = [
    &[("lossless_inter_tx", "1")],
    &[("lossless_inter_tx", "2"), ("lossless_dpcm", "1")],
];

/// With `lossless_inter_tx`, inter leaves code IDTX 4x4 luma units (1) and
/// `lossless_tx_size = 1` leaves (2, next to DPCM), whose chroma takes IDTX
/// by each § 5.20.7.29 rule; the streams decode to the source samples with
/// the same bytes on 1, 2 and 8 threads.
#[test]
fn lossless_inter_tx_streams_decode_to_the_source_on_any_thread_count() {
    each_case(CASES, |case| {
        for overrides in INTER_TX {
            let name = format!("{case:?} {overrides:?}");
            crate::tile_writer::LOSSLESS_IDTX_CODED.set([0; 5]);
            crate::tile_writer::SDP_CODED.set(0);
            let (units, source) = lossless_stream(case, 1, 8, overrides);
            let coded = crate::tile_writer::LOSSLESS_IDTX_CODED.get();
            if case.3 == 0 {
                assert!(coded[0] > 0, "{name}: no IDTX 4x4 unit {coded:?}");
                if overrides.len() > 1 {
                    assert!(coded[1] > 0 && coded[2] > 0, "{name}: {coded:?}");
                } else {
                    assert!(coded[3] > 0, "{name}: no collocated chroma {coded:?}");
                }
            }
            assert!(
                crate::tile_writer::SDP_CODED.get() > 0,
                "{name}: no SDP tree"
            );
            assert_same_samples(&decode(&units.concat()), &source, &name);
            for threads in [2, 8] {
                let other = lossless_stream(case, threads, 8, overrides).0;
                assert_eq!(other, units, "{name} {threads}");
            }
        }
    });
}

/// The three § 5.20.7.29 chroma rules of lossless inter leaves code IDTX
/// chroma that the decoder reconstructs: of a `lossless_tx_size = 1` leaf,
/// of the collocated luma unit, and in 4:2:0 of the leaf's first luma unit
/// when the chroma reference is another leaf (4xN and Nx4 leaves at p0).
#[test]
fn lossless_inter_chroma_follows_each_luma_rule() {
    let case = (PixelFormat::Yuv420, BitDepth::Eight, 0, 0);
    for (overrides, slot) in [(INTER_TX[0], 4), (INTER_TX[1], 2)] {
        crate::tile_writer::LOSSLESS_IDTX_CODED.set([0; 5]);
        let (units, source) = lossless_stream(case, 1, 4, overrides);
        let coded = crate::tile_writer::LOSSLESS_IDTX_CODED.get();
        assert!(coded[3] > 0 && coded[slot] > 0, "{overrides:?}: {coded:?}");
        assert_same_samples(&decode(&units.concat()), &source, &format!("{overrides:?}"));
    }
}

const TEXT: fn(&Config, u32) -> SourceFrame = super::intra_tools::screen_frame;

const FSC: [&[(&str, &str)]; 3] = [
    &[("screen_detect", "0"), ("lossless_fsc", "1")],
    &[
        ("screen_detect", "0"),
        ("lossless_fsc", "2"),
        ("lossless_dpcm", "1"),
    ],
    &[
        ("screen_detect", "0"),
        ("lossless_fsc", "2"),
        ("lossless_inter_tx", "2"),
    ],
];

/// With `lossless_fsc`, intra leaves of drawn text code `fsc_mode` at
/// `lossless_tx_size` 0 and 1, on the plain IDTX coefficients (1) or on the
/// FSC coefficient path (2, next to DPCM, and next to `lossless_inter_tx`,
/// whose inter IDTX luma takes that path too); the streams decode to the
/// source samples with the same bytes on 1, 2 and 8 threads.
#[test]
fn lossless_fsc_streams_decode_to_the_source_on_any_thread_count() {
    each_case(CASES, |case| {
        for overrides in FSC {
            let name = format!("{case:?} {overrides:?}");
            crate::tile_writer::LOSSLESS_FSC_CODED.set([0; 3]);
            let (units, source) = lossless_stream_of(TEXT, case, 1, 8, overrides);
            let [small, large, inter] = crate::tile_writer::LOSSLESS_FSC_CODED.get();
            if overrides[1..]
                .iter()
                .all(|&(field, _)| field != "lossless_inter_tx")
            {
                assert!(small + large > 0, "{name}: no FSC leaf");
            } else if case.3 == 0 {
                assert!(inter > 0, "{name}: no inter FSC coefficients");
            }
            assert_same_samples(&decode(&units.concat()), &source, &name);
            for threads in [2, 8] {
                let other = lossless_stream_of(TEXT, case, threads, 8, overrides).0;
                assert_eq!(other, units, "{name} {threads}");
            }
        }
    });
}

/// Lossless FSC leaves forced to `lossless_tx_size = 1` (one IDTX per
/// `find_tx_size(Min(32, W), Min(32, H))`, § 5.20.6.1) on both coefficient
/// paths decode to the source samples.
#[test]
fn lossless_fsc_large_transforms_decode_to_the_source() {
    for case in [CASES[0], CASES[1], CASES[3]] {
        for overrides in [FSC[0], FSC[2]] {
            let name = format!("{case:?} {overrides:?}");
            crate::tile_writer::LOSSLESS_FSC_CODED.set([0; 3]);
            crate::mode_decision::FORCE_LOSSLESS_FSC.set(true);
            let (units, source) = lossless_stream_of(TEXT, case, 1, 4, overrides);
            crate::mode_decision::FORCE_LOSSLESS_FSC.set(false);
            let [_, large, _] = crate::tile_writer::LOSSLESS_FSC_CODED.get();
            assert!(large > 0, "{name}: no lossless_tx_size = 1 FSC leaf");
            assert_same_samples(&decode(&units.concat()), &source, &name);
        }
    }
}

/// Resets `FORCE_LOSSLESS_FSC` on drop so an assertion failure cannot leak
/// thread-local state into another test.
struct ResetForceLosslessFsc;

impl Drop for ResetForceLosslessFsc {
    fn drop(&mut self) {
        crate::mode_decision::FORCE_LOSSLESS_FSC.set(false);
    }
}

/// Counts committed chroma-bearing intra leaves that keep
/// `lossless_tx_size = 1` with non-DPCM chroma.
fn count_chroma_lossless_tx_size(trace: &crate::trace::DecisionTrace) -> usize {
    trace
        .events
        .iter()
        .filter(|event| {
            matches!(
                event,
                crate::trace::DecisionEvent::Committed(crate::trace::CommittedNode {
                    block,
                    data: crate::trace::CommittedData::Block(crate::trace::LeafCandidate {
                        prediction: crate::trace::LeafPrediction::Intra { modes, dpcm },
                        lossless_tx_size: true,
                        ..
                    }),
                }) if block.tree == crate::trace::BlockEvidenceTree::Shared
                    && block.coded.width() >= 8
                    && block.coded.height() >= 8
                    && modes.fsc
                    && !dpcm.uv
            )
        })
        .count()
}

/// Chroma-bearing lossless intra leaves (`sdp = 0`, `lossless_fsc = 2`) keep
/// `lossless_tx_size = 1` across `intra_choice`'s non-DPCM chroma shortlist;
/// streams decode bit-exact to source and match on 1, 2 and 8 threads.
#[test]
fn lossless_fsc_chroma_shortlist_preserves_lossless_tx_size() {
    let overrides: &[(&str, &str)] = &[("screen_detect", "0"), ("lossless_fsc", "2"), ("sdp", "0")];
    for case in [CASES[0], CASES[1], CASES[3]] {
        let name = format!("{case:?} {overrides:?}");
        let (forced_units, forced_source, forced_trace) = {
            let _reset = ResetForceLosslessFsc;
            crate::mode_decision::FORCE_LOSSLESS_FSC.set(true);
            lossless_stream_traced(TEXT, case, 1, 2, overrides, true)
        };
        assert!(
            count_chroma_lossless_tx_size(forced_trace.as_ref().unwrap()) > 0,
            "{name}: chroma shortlist dropped lossless_tx_size under FORCE_LOSSLESS_FSC"
        );
        assert_same_samples(&decode(&forced_units.concat()), &forced_source, &name);

        let (units, source, trace) = lossless_stream_traced(TEXT, case, 1, 4, overrides, true);
        assert!(
            count_chroma_lossless_tx_size(trace.as_ref().unwrap()) > 0,
            "{name}: natural RD did not keep lossless_tx_size on chroma intra leaves"
        );
        assert_same_samples(&decode(&units.concat()), &source, &name);
        for threads in [2, 8] {
            let other = lossless_stream_of(TEXT, case, threads, 4, overrides).0;
            assert_eq!(other, units, "{name} {threads}");
        }
    }
}

const PALETTE: [&[(&str, &str)]; 2] = [
    &[("lossless_palette", "1")],
    &[
        ("lossless_palette", "1"),
        ("lossless_fsc", "2"),
        ("lossless_dpcm", "1"),
    ],
];

/// With `lossless_palette`, intra leaves of drawn text code palettes over
/// 4x4 Walsh-Hadamard residual units, alone and next to FSC on its
/// coefficient path and DPCM; the streams decode to the source samples with
/// the same bytes on 1, 2 and 8 threads.
#[test]
fn lossless_palette_streams_decode_to_the_source_on_any_thread_count() {
    each_case(CASES, |case| {
        for overrides in PALETTE {
            let name = format!("{case:?} {overrides:?}");
            crate::tile_writer::LOSSLESS_PALETTE_CODED.set(0);
            let (units, source) = lossless_stream_of(TEXT, case, 1, 8, overrides);
            let coded = crate::tile_writer::LOSSLESS_PALETTE_CODED.get();
            assert!(coded > 0, "{name}: no palette leaf");
            assert_same_samples(&decode(&units.concat()), &source, &name);
            for threads in [2, 8] {
                let other = lossless_stream_of(TEXT, case, threads, 8, overrides).0;
                assert_eq!(other, units, "{name} {threads}");
            }
        }
    });
}

/// The local area (§ 5.18.3.4 `allow_local_intrabc`) gives the IntraBC
/// search vectors in one superblock row of these small frames.
const INTRABC: [&[(&str, &str)]; 3] = [
    &[("lossless_intrabc", "1"), ("intrabc_local", "1")],
    &[
        ("lossless_intrabc", "1"),
        ("intrabc_local", "1"),
        ("lossless_inter_tx", "1"),
    ],
    &[
        ("lossless_intrabc", "1"),
        ("intrabc_local", "1"),
        ("lossless_inter_tx", "2"),
        ("lossless_fsc", "2"),
    ],
];

/// With `lossless_intrabc`, key and intra-only frames of drawn text code
/// IntraBC leaves, alone, with the 4x4 type choice of `lossless_inter_tx`
/// and with its `lossless_tx_size = 1` trial next to FSC; the streams decode
/// to the source samples with the same bytes on 1, 2 and 8 threads.
#[test]
fn lossless_intrabc_streams_decode_to_the_source_on_any_thread_count() {
    each_case(CASES, |case| {
        for overrides in INTRABC {
            let name = format!("{case:?} {overrides:?}");
            crate::tile_writer::CODED_INTRABC.set(0);
            let (units, source) = lossless_stream_of(TEXT, case, 1, 8, overrides);
            let coded = crate::tile_writer::CODED_INTRABC.get();
            assert!(coded > 0, "{name}: no IntraBC leaf");
            assert_same_samples(&decode(&units.concat()), &source, &name);
            for threads in [2, 8] {
                let other = lossless_stream_of(TEXT, case, threads, 8, overrides).0;
                assert_eq!(other, units, "{name} {threads}");
            }
        }
    });
}

/// One repeated 8x8 tile whose 16x16 blocks carry, outside their top-left
/// 8x8, sparse marks right of and below it and a flat step in the bottom
/// right quarter that depend on the block: an IntraBC copy of another block
/// (whose top-left 8x8 hash matches) leaves a residual that IDTX codes
/// cheaper in the marked 4x4 units and `DCT_DCT` in the flat ones.
fn marked_tiles(config: &Config, index: u32) -> SourceFrame {
    let max = u32::from(config.bit_depth.max_sample());
    let sizes = config.plane_sizes().unwrap();
    let planes = core::array::from_fn(|plane| {
        let Some(&size) = sizes.get(plane) else {
            return Vec::new();
        };
        let mut samples = Vec::with_capacity(size.width() * size.height());
        for y in 0..size.height() as u32 {
            for x in 0..size.width() as u32 {
                let block = x / 16 + 3 * (y / 16);
                let mark = match (x % 16 / 4, y % 16 / 4) {
                    (2, 0) | (0, 2) if (x + y + block) % 7 == 0 => max / 4,
                    (2..=3, 2..=3) => block % 5 * max / 32,
                    _ => 0,
                };
                samples.push(((x % 8 * 5 + y % 8 * 3) % 11 * max / 16 + mark) as u16);
            }
        }
        samples
    });
    SourceFrame::new(config, u64::from(index), planes).unwrap()
}

/// Key frames of lossless IntraBC leaves without SDP trees (an SDP luma
/// leaf codes no chroma): with `lossless_inter_tx`, U and V of a leaf of
/// 4x4 units take the type of the leaf's first luma unit, not of the
/// collocated one (`FrameIsIntra`, § 5.20.7.29), and with 2 a leaf codes
/// `lossless_tx_size = 1` (one IDTX per 32x32, § 5.20.6.1); both decode to
/// the source samples.
#[test]
fn lossless_intrabc_chroma_follows_the_leaf_start() {
    for case in [CASES[0], CASES[1]] {
        for (overrides, large) in [(INTRABC[1], false), (INTRABC[2], true)] {
            let overrides = &[overrides, &[("sdp", "0")]].concat();
            let name = format!("{case:?} {overrides:?}");
            crate::tile_writer::LOSSLESS_INTRABC_CHROMA.set(0);
            crate::tile_writer::LOSSLESS_IDTX_CODED.set([0; 5]);
            crate::mode_decision::FORCE_INTRABC.set(true);
            let (units, source) = lossless_stream_of(marked_tiles, case, 1, 1, overrides);
            crate::mode_decision::FORCE_INTRABC.set(false);
            let chroma = crate::tile_writer::LOSSLESS_INTRABC_CHROMA.get();
            let idtx = crate::tile_writer::LOSSLESS_IDTX_CODED.get();
            if large {
                assert!(
                    idtx[1] > 0,
                    "{name}: no lossless_tx_size = 1 leaf: {idtx:?}"
                );
            } else {
                assert!(chroma > 0, "{name}: no chroma of the leaf start");
            }
            assert_same_samples(&decode(&units.concat()), &source, &name);
        }
    }
}

fn check_lossless_with_avm(
    content: fn(&Config, u32) -> SourceFrame,
    overrides: &[&[(&str, &str)]],
    name: &str,
) {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    for case in CASES {
        for &settings in overrides {
            let (units, source) = lossless_stream_of(content, case, 1, 8, settings);
            let avm = avm_decode(&avmdec, &units, (96, 72), case.1, name);
            assert_same_samples(&avm, &source, &format!("{case:?} {settings:?}"));
        }
    }
}

#[test]
#[ignore = "needs SPLOT_AVM_DECODER"]
fn avm_decodes_lossless_streams_to_the_source() {
    check_lossless_with_avm(
        panning_frame,
        &[&[], DPCM, INTER_TX[0], INTER_TX[1]],
        "lossless",
    );
}

#[test]
#[ignore = "needs SPLOT_AVM_DECODER"]
fn avm_decodes_lossless_fsc_to_the_source() {
    check_lossless_with_avm(panning_frame, &FSC, "lossless-fsc");
}

#[test]
#[ignore = "needs SPLOT_AVM_DECODER"]
fn avm_decodes_lossless_palette_to_the_source() {
    check_lossless_with_avm(TEXT, &PALETTE, "lossless-palette");
}

#[test]
#[ignore = "needs SPLOT_AVM_DECODER"]
fn avm_decodes_lossless_intrabc_to_the_source() {
    check_lossless_with_avm(TEXT, &INTRABC, "lossless-intrabc");
}

#[test]
fn screen_lossless_row_decodes_to_the_source_on_any_thread_count() {
    each_case(CASES, |case| {
        let name = format!("{case:?}");
        crate::tile_writer::CODED_INTRABC.set(0);
        crate::tile_writer::LOSSLESS_PALETTE_CODED.set(0);
        let (units, source) = lossless_stream_of(TEXT, case, 1, 8, &[]);
        let intrabc = crate::tile_writer::CODED_INTRABC.get();
        let palette = crate::tile_writer::LOSSLESS_PALETTE_CODED.get();
        assert!(
            intrabc > 0 && palette > 0,
            "{name}: screen lossless row expected IntraBC and palette, got {intrabc} and {palette}"
        );
        assert_same_samples(&decode(&units.concat()), &source, &name);
        for threads in [2, 8] {
            let other = lossless_stream_of(TEXT, case, threads, 8, &[]).0;
            assert_eq!(other, units, "{name} {threads}");
        }
    });
}

#[test]
#[ignore = "needs SPLOT_AVM_DECODER"]
fn avm_decodes_screen_lossless_row_to_the_source() {
    check_lossless_with_avm(TEXT, &[&[]], "lossless-screen-row");
}

#[test]
#[ignore = "needs SPLOT_AVM_DECODER"]
fn avm_decodes_lossless_fsc_chroma_to_the_source() {
    let Some(avmdec) = avm_decoder() else {
        return;
    };
    let overrides: &[(&str, &str)] = &[("screen_detect", "0"), ("lossless_fsc", "2"), ("sdp", "0")];
    for case in [CASES[0], CASES[1], CASES[3]] {
        let name = format!("{case:?} {overrides:?}");
        let (forced_units, forced_source, forced_trace) = {
            let _reset = ResetForceLosslessFsc;
            crate::mode_decision::FORCE_LOSSLESS_FSC.set(true);
            lossless_stream_traced(TEXT, case, 1, 2, overrides, true)
        };
        assert!(
            count_chroma_lossless_tx_size(forced_trace.as_ref().unwrap()) > 0,
            "{name}"
        );
        let avm_forced = avm_decode(
            &avmdec,
            &forced_units,
            (96, 72),
            case.1,
            "fsc-chroma-forced",
        );
        assert_same_samples(&avm_forced, &forced_source, &name);

        let (units, source) = lossless_stream_of(TEXT, case, 1, 4, overrides);
        let avm = avm_decode(&avmdec, &units, (96, 72), case.1, "fsc-chroma");
        assert_same_samples(&avm, &source, &name);
    }
}
