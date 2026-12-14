// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::block::{
    BLOCK_8X8, interp_filter_no_neighbour_ctx, tile_neighbour_availability,
    tip_allowed_for_block_indices,
};
use super::cross_frame::{
    ResolvedCdfLoad, choose_primary_secondary_ref_frame as choose_primary, resolve_cdf_load,
};
use super::test_support::fixture_sequence_and_key_core;
use super::{
    CompoundOrderHint, MotionFieldHandle, TemporalMotionField, ccso_reference_slot,
    compound_is_joint_context_from_order_hints,
};
use crate::bitstream::tile_payload::{
    LumaCoeffBlock, reconstruct_general_intra_chroma_cctx_pair_with_predictions,
};
use crate::error::{DecodeError, DecodeHeaderStateError, Result};
use crate::pipeline::frame_engine::finish::finish_walked_frame;
use crate::pipeline::{
    PipelineDecodedFrame, decode_frames_from_plan, decode_frames_from_plan_on_threads,
};
use crate::reference::buffer::RefSlots;
use crate::{
    DecodeContext, DecodeLimitName, DecodeLimitThreshold, DecodeLimits, DecodeOptions,
    DecodeStreamPlan,
};
use splot_core::headers::frame::{
    FrameHeaderCore, FrameHeaderParseStatus, FrameType, QuantizationParams, RefIdxBuf,
    RefSlotFacts, RefSlotState, ReferenceHeaderState, TipFrameMode,
};
use splot_core::headers::sequence::{ChromaFormatIdc, SequenceHeader};
use splot_core::ivf::{IvfHeader, write_ivf_frame, write_ivf_header};
use splot_core::span::ByteOffset;
use splot_core::stream::{
    ParsedBitstream, ParsedIvfBitstream, ParsedIvfFrame, parse_bitstream_partial,
};
use splot_recon::{
    BitDepth, CurrentFrameSurface, CurrentFrameWorkspace, PixelFormat, PlaneId, PlaneRect,
    PlaneSize, ReconError, ReferenceSlot, SharedFrame,
};

mod bru_filters;
mod header_state;
mod segmentation;
mod zero_reference;

macro_rules! fixture {
    ($name:ident, $file:literal) => {
        const $name: &[u8] = include_bytes!(concat!(
            "../../../../../tests/conformance/vectors/valid/",
            $file
        ));
    };
}

fixture!(TWO_FRAME_INTER_FIXTURE, "syn-2frame-inter-64x64.ivf");
fixture!(SEF_FAMILIES_FIXTURE, "syn-frame-sef-families-64x64.ivf");
fixture!(
    SINGLE_PICTURE_BRIDGE_FIXTURE,
    "syn-bridge-single-picture-32x32.ivf"
);
fixture!(
    TWO_FRAME_INTER_10BIT_FIXTURE,
    "syn-2frame-inter-64x64-10bit.ivf"
);
fixture!(
    DEBLOCK_INTER_10BIT_FIXTURE,
    "syn-2frame-deblock-inter-32x32-10bit-q100.ivf"
);
fixture!(
    CDEF_INTER_10BIT_FIXTURE,
    "syn-2frame-cdef-inter-64x32-10bit-q120.ivf"
);
fixture!(
    CCSO_INTER_10BIT_FIXTURE,
    "syn-2frame-ccso-inter-32x32-10bit-q100.ivf"
);
fixture!(
    CCSO_REUSE_INTER_10BIT_FIXTURE,
    "syn-2frame-ccso-reuse-inter-64x64-10bit.ivf"
);
fixture!(
    TXSPLIT_INTRA_INTER_10BIT_FIXTURE,
    "syn-2frame-txsplit-intra-inter-64x64-10bit-q100.ivf"
);
fixture!(
    SAMEREF_COMPOUND_10BIT_FIXTURE,
    "syn-2frame-sameref-compound-64x32-10bit-q150.ivf"
);
fixture!(
    SIMPLE_INTERINTRA_10BIT_FIXTURE,
    "syn-3frame-simple-interintra-64x32-10bit.ivf"
);
fixture!(
    FRACTIONAL_INTRABC_FIXTURE,
    "syn-mono-intrabc-morph-128x128-q100.ivf"
);
fixture!(
    TWO_FRAME_SUBPEL_FIXTURE,
    "syn-2frame-subpel-inter-64x64.ivf"
);
fixture!(
    TWO_FRAME_RESIDUAL_FIXTURE,
    "syn-2frame-inter-residual-64x64.ivf"
);
fixture!(
    TWO_FRAME_Y_DC_DELTA_FIXTURE,
    "syn-2frame-flatstep-inter-y-dc-delta1-64x64-q80.ivf"
);
fixture!(
    TWO_FRAME_MVSTACK_FIXTURE,
    "syn-2frame-inter-mvstack-64x64.ivf"
);
fixture!(MULTI_SB_INTER_FIXTURE, "syn-2sb-inter-128x64-q80.ivf");
fixture!(MULTI_TILE_INTER_FIXTURE, "syn-2tile-inter-128x64-q80.ivf");
fixture!(GRID_INTER_FIXTURE, "syn-grid-inter-128x128-q80.ivf");
fixture!(MVORDER_INTER_FIXTURE, "syn-2frame-inter-mvorder-64x64.ivf");
fixture!(
    MULTI_TILE_LR_FIXTURE,
    "syn-2frame-lr-switchable-768x256-8bit.ivf"
);
fixture!(MULTIREF_FIXTURE, "syn-3frame-multiref-64x64.ivf");
fixture!(
    COMPOUND_AVERAGE_FIXTURE,
    "syn-3frame-compound-average-64x64.ivf"
);
fixture!(
    OPFL_REFINE_ALL_FIXTURE,
    "syn-8frame-opfl-refine-all-64x64-q120.ivf"
);

const FLAT_LUMA: u8 = 100;
const FLAT_CHROMA_U: u8 = 120;
const FLAT_CHROMA_V: u8 = 130;

fn plan_fixture(bytes: &[u8], options: &DecodeOptions) -> DecodeStreamPlan {
    DecodeContext::plan_bytes(bytes, *options).expect("plan")
}

pub(super) fn decode_fixture(bytes: &[u8]) -> Vec<PipelineDecodedFrame> {
    decode_fixture_on_threads(bytes, 1)
}

fn decode_fixture_on_threads(bytes: &[u8], threads: usize) -> Vec<PipelineDecodedFrame> {
    decode_frames_from_plan_on_threads(bytes, &DecodeOptions::default(), threads).expect("decode")
}

fn assert_yuv420_8bit_frames(frames: &[PipelineDecodedFrame], width: usize, height: usize) {
    let visible = PlaneSize::new(width, height).unwrap();
    for (i, output) in frames.iter().enumerate() {
        let PipelineDecodedFrame::Eight(f) = output else {
            panic!("frame {i} is 10-bit")
        };
        assert_eq!(
            (f.bit_depth(), f.pixel_format(), f.y().visible_size()),
            (BitDepth::Eight, PixelFormat::Yuv420, visible)
        );
    }
}

pub(super) fn frame_hashes(frames: &[PipelineDecodedFrame]) -> Vec<String> {
    frames
        .iter()
        .map(|o| match o {
            PipelineDecodedFrame::Eight(f) => crate::test_support::frame_digest(f),
            PipelineDecodedFrame::Ten(_) => panic!("frame decoded as 10-bit"),
        })
        .collect()
}

fn ten_bit_frame_hashes(frames: &[PipelineDecodedFrame]) -> Vec<String> {
    frames
        .iter()
        .map(|o| match o {
            PipelineDecodedFrame::Ten(f) => crate::test_support::frame_digest(f),
            PipelineDecodedFrame::Eight(_) => panic!("frame decoded as 8-bit"),
        })
        .collect()
}

fn parse_ivf_fixture<'a>(bytes: &'a [u8], name: &str) -> ParsedIvfBitstream<'a> {
    let ParsedBitstream::Ivf(parsed) = parse_bitstream_partial(bytes) else {
        panic!("{name} is IVF")
    };
    assert!(parsed.error.is_none() && parsed.warnings.is_empty());
    parsed
}

fn write_repacked_ivf_header(bytes: &mut Vec<u8>, header: &IvfHeader) {
    write_ivf_header(bytes, header).unwrap();
}

fn write_repacked_ivf_frame(bytes: &mut Vec<u8>, pts: u64, payload: &[u8]) {
    write_ivf_frame(bytes, pts, payload).unwrap();
}

fn decode_inter_frame_after_quantization_mutation(
    bytes: &[u8],
    mutate: impl FnOnce(&mut QuantizationParams),
) -> Result<SharedFrame<u8>> {
    decode_inter_frame_after_core_mutation(bytes, move |c| {
        mutate(c.quantization_params.as_mut().unwrap());
    })
}

struct InterFixture<'a> {
    sequence: SequenceHeader,
    core: FrameHeaderCore,
    candidate: &'a crate::DecodePlannedObu,
    envelope: splot_core::annexb::ObuEnvelope<'a>,
    state: super::InterReferenceState<u8>,
}

fn parse_inter_fixture<'a>(
    bytes: &[u8],
    options: &DecodeOptions,
    plan: &'a DecodeStreamPlan,
    parsed: &'a ParsedIvfBitstream<'a>,
    key_obus: &[splot_core::annexb::ObuEnvelope<'_>],
) -> Result<InterFixture<'a>> {
    let header = parsed.header.unwrap();
    let [_, seq_env, key_env] = crate::pipeline::require_minimal_obu_order(key_obus)?;
    let sequence = crate::pipeline::parse_sequence(seq_env)?;
    let mut candidates = plan.frame_candidates_all();
    let key_cand = candidates.next().unwrap();
    let key_frame = crate::pipeline::decode_key_frame(
        bytes,
        options,
        key_cand,
        key_env,
        &sequence,
        crate::pipeline::PipelineFrameRate::from_ivf_header(header),
        None,
    )?;
    let key_core = crate::pipeline::parse_frame_core(key_env, &sequence)?;
    let num_refs = usize::from(sequence.inter.as_ref().unwrap().num_ref_frames);
    let mut reference = crate::reference::buffer::RuntimeReferenceBuffer::new(num_refs)?;
    let update = crate::pipeline::frame_ref_update_from_core(
        &key_core,
        key_env.offset,
        key_env.header.embedded_layer_id,
        key_env.header.temporal_layer_id,
    )?;
    reference.update(0, &update, crate::pipeline::is_key_or_switch(&key_core));
    let frames = vec![Some(key_frame)];

    let inter_cand = candidates.next().unwrap();
    let inter_frame = parsed
        .frames
        .iter()
        .find(|f| f.obus.iter().any(|o| o.offset == inter_cand.offset()))
        .unwrap();
    let pos = crate::pipeline::frame_position(&inter_frame.obus, inter_cand)?;
    let prefix = crate::pipeline::frame_prefix(&inter_frame.obus, pos)?;
    let inter_env = inter_frame.obus[pos];
    let inter_state = reference.state::<u8>(&frames.into())?;
    let first_tu = prefix
        .iter()
        .any(|o| o.header.obu_type == splot_core::types::ObuType::TemporalDelimiter);
    let core =
        super::parse_inter_frame_core(inter_env, &sequence, &inter_state, first_tu, None, None)?;
    Ok(InterFixture {
        sequence,
        core,
        candidate: inter_cand,
        envelope: inter_env,
        state: inter_state,
    })
}

fn decode_inter_frame_after_core_mutation(
    bytes: &[u8],
    mutate: impl FnOnce(&mut FrameHeaderCore),
) -> Result<SharedFrame<u8>> {
    let options = DecodeOptions::default();
    let plan = plan_fixture(bytes, &options);
    let parsed = parse_ivf_fixture(bytes, "inter");
    let mut fixture = parse_inter_fixture(bytes, &options, &plan, &parsed, &parsed.frames[0].obus)?;
    mutate(&mut fixture.core);
    super::validate_inter_frame_core(&fixture.core, &fixture.sequence)?;
    let mut products = super::FrameProductWriters::fresh().unwrap();
    let walk = crate::test_support::with_auto_backend!(backend => {
        crate::pipeline::frame_engine::walk_frame(
            backend, &mut super::InterDecodeScratch::default(), fixture.candidate, bytes.into(),
            fixture.envelope, std::sync::Arc::new(fixture.core), &fixture.sequence, &options,
            &crate::pipeline::frame_engine::FrameSetup::Inter(&fixture.state), BitDepth::Eight, &mut products,
        )
    })?;
    let crate::pipeline::frame_engine::finish::WalkStage::Pending(walked) = walk.stage else {
        panic!("inter fixture completed without filter phase");
    };
    let (slot, writer) = crate::pipeline::inflight::RefFrameSlot::pending(walked.info())?;
    finish_walked_frame(walked, writer)?;
    slot.ready()
}

pub(super) fn parse_inter_core_for_validation(
    bytes: &[u8],
) -> Result<(SequenceHeader, FrameHeaderCore, ByteOffset)> {
    let options = DecodeOptions::default();
    let plan = plan_fixture(bytes, &options);
    let parsed = parse_ivf_fixture(bytes, "inter");
    let fixture =
        parse_inter_fixture(bytes, &options, &plan, &parsed, &parsed.frames[0].obus[..3])?;
    Ok((fixture.sequence, fixture.core, fixture.envelope.offset))
}

fn unsupported_reason(error: DecodeError) -> &'static str {
    match error {
        DecodeError::UnsupportedFeature { unsupported } => unsupported.reason(),
        other => panic!("expected unsupported-feature error, got {other}"),
    }
}

fn luma_coeff_block(quant: &[i32], eob: usize, cctx_type: Option<usize>) -> LumaCoeffBlock {
    LumaCoeffBlock {
        eob: eob as u16,
        scan_order: false,
        #[cfg(feature = "block-evidence")]
        coding: crate::bitstream::tile_payload::CoefficientCoding::Ordinary,
        quant_start: 0,
        quant_len: quant.len() as u16,
        zero_tail: 0,
        intra_ist: None,
        cctx_type: cctx_type.map(|c| c as u8),
        plane_tx_type: 0,
        use_tcq: false,
        lossless: false,
    }
}

fn all_zero_inter_coeff_block() -> LumaCoeffBlock {
    luma_coeff_block(&[], 0, None)
}

fn read_rect_samples(ws: &CurrentFrameWorkspace<u8>, plane: PlaneId, rect: PlaneRect) -> Vec<u8> {
    ws.rect_rows(plane, rect)
        .unwrap()
        .flat_map(|r| r.iter().copied())
        .collect()
}

fn parse_multiref_fixture() -> (IvfHeader, [ParsedIvfFrame<'static>; 3]) {
    let parsed = parse_ivf_fixture(MULTIREF_FIXTURE, "multiref");
    (parsed.header.unwrap(), parsed.frames.try_into().unwrap())
}

fn repack_multiref(mut header: IvfHeader, records: &[(u64, &[u8])]) -> Vec<u8> {
    header.frame_count = u32::try_from(records.len()).unwrap();
    let mut bytes = Vec::new();
    write_repacked_ivf_header(&mut bytes, &header);
    for &(pts, payload) in records {
        write_repacked_ivf_frame(&mut bytes, pts, payload);
    }
    bytes
}

fn obu_end_in_ivf_payload(frame: &ParsedIvfFrame<'_>, obu_index: usize) -> usize {
    let env = frame.obus[obu_index];
    usize::try_from(
        (env.offset.get() + u64::from(env.size))
            .checked_sub(frame.frame.payload_offset.get())
            .unwrap(),
    )
    .unwrap()
}

fn multiref_sequence_obu<'a>(key: &ParsedIvfFrame<'a>) -> &'a [u8] {
    assert_eq!(key.obus.len(), 3);
    &key.frame.payload[obu_end_in_ivf_payload(key, 0)..obu_end_in_ivf_payload(key, 1)]
}

fn cdf_ref_state(slots: &[(bool, u32, u32)]) -> ReferenceHeaderState {
    let mut state = ReferenceHeaderState::empty(slots.len());
    for (i, &(is_inter, base_q, oh)) in slots.iter().enumerate() {
        let mut facts = RefSlotFacts::minimal(64, 64, oh);
        facts.base_q_idx = base_q;
        facts.frame_type = if is_inter {
            FrameType::Inter
        } else {
            FrameType::Key
        };
        state.slots[i] = RefSlotState::Valid(facts);
        state.counters[i] = i as u32;
    }
    state
}

fn assert_flat_yuv(frame: &splot_recon::DecodedFrame<u8>, y: u8, u: u8, v: u8) {
    assert!(frame.y().samples().iter().all(|&s| s == y));
    assert!(
        crate::test_support::packed(frame.u().unwrap())
            .iter()
            .all(|&s| s == u)
    );
    assert!(
        crate::test_support::packed(frame.v().unwrap())
            .iter()
            .all(|&s| s == v)
    );
}

#[test]
fn two_frame_inter_fixture_decodes_both_frames_bit_exact() {
    let frames = decode_fixture(TWO_FRAME_INTER_FIXTURE);
    assert_eq!(frames.len(), 2);
    assert_yuv420_8bit_frames(&frames, 64, 64);
    for o in &frames {
        assert_flat_yuv(o.frame(), FLAT_LUMA, FLAT_CHROMA_U, FLAT_CHROMA_V);
    }
}

#[test]
fn inter_frame_is_a_bit_exact_copy_of_the_key_frame() {
    let frames = decode_fixture(TWO_FRAME_INTER_FIXTURE);
    let (k, i) = (frames[0].frame(), frames[1].frame());
    assert_eq!(k.y().samples(), i.y().samples());
    assert_eq!(
        crate::test_support::packed(k.u().unwrap()),
        crate::test_support::packed(i.u().unwrap())
    );
    assert_eq!(
        crate::test_support::packed(k.v().unwrap()),
        crate::test_support::packed(i.v().unwrap())
    );
}

#[test]
fn two_frame_inter_fixture_per_frame_hash_is_stable() {
    let hashes = frame_hashes(&decode_fixture(TWO_FRAME_INTER_FIXTURE));
    assert_eq!(hashes[0], hashes[1]);
}

#[test]
fn multi_tile_inter_fixture_enforces_tile_count_limit() {
    let opts = DecodeOptions::new(
        DecodeLimits::default().with_max_tile_count(DecodeLimitThreshold::Max(1)),
    );
    let DecodeError::Limit { source } =
        decode_frames_from_plan(MULTI_TILE_LR_FIXTURE, &opts).unwrap_err()
    else {
        panic!()
    };
    assert_eq!(
        (source.name(), source.actual()),
        (DecodeLimitName::MaxTileCount, Some(2))
    );
}

#[test]
fn subpel_fixture_decodes_two_frames() {
    let frames = decode_fixture(TWO_FRAME_SUBPEL_FIXTURE);
    assert_eq!(frames.len(), 2);
    assert_yuv420_8bit_frames(&frames, 64, 64);
}

#[test]
fn subpel_inter_frame_differs_from_key_frame() {
    let frames = decode_fixture(TWO_FRAME_SUBPEL_FIXTURE);
    assert_ne!(
        frames[0].frame().y().samples(),
        frames[1].frame().y().samples()
    );
}

#[test]
fn subpel_fixture_per_frame_hash_is_stable() {
    let h = frame_hashes(&decode_fixture(TWO_FRAME_SUBPEL_FIXTURE));
    assert_eq!(
        h,
        [
            "8a6751d4517073bad0bbe71f4b5537df8e8b0bfee85fcd6af1ac2d5878dd59e8",
            "4c2443d95b38cee9a574ba1166a1fe15d6f2b5d20de070001d31db15a661896e"
        ]
    );
}

#[test]
fn residual_fixture_decodes_two_frames() {
    let frames = decode_fixture(TWO_FRAME_RESIDUAL_FIXTURE);
    assert_eq!(frames.len(), 2);
    assert_yuv420_8bit_frames(&frames, 64, 64);
}

#[test]
fn residual_reconstruction_uses_nonzero_luma_dc_quantizer_delta() {
    let base =
        decode_inter_frame_after_quantization_mutation(TWO_FRAME_RESIDUAL_FIXTURE, |_| {}).unwrap();
    let nz = decode_inter_frame_after_quantization_mutation(TWO_FRAME_RESIDUAL_FIXTURE, |q| {
        q.delta_q_y_dc = 1;
    })
    .unwrap();
    assert_ne!(base.y().samples(), nz.y().samples());
}

#[test]
fn skip_one_inter_allows_nonzero_effective_quantizer_deltas() {
    decode_inter_frame_after_quantization_mutation(TWO_FRAME_INTER_FIXTURE, |q| q.delta_q_y_dc = 1)
        .unwrap();
}

#[test]
fn residual_inter_frame_differs_from_key_frame() {
    let frames = decode_fixture(TWO_FRAME_RESIDUAL_FIXTURE);
    let (k, i) = (frames[0].frame(), frames[1].frame());
    assert!(k.y().samples().iter().all(|&s| s == FLAT_LUMA));
    assert_ne!(k.y().samples(), i.y().samples());
    assert_eq!(
        crate::test_support::packed(k.u().unwrap()),
        crate::test_support::packed(i.u().unwrap())
    );
    assert_eq!(
        crate::test_support::packed(k.v().unwrap()),
        crate::test_support::packed(i.v().unwrap())
    );
    assert!(
        crate::test_support::packed(i.u().unwrap())
            .iter()
            .all(|&s| s == FLAT_CHROMA_U)
    );
    assert!(
        crate::test_support::packed(i.v().unwrap())
            .iter()
            .all(|&s| s == FLAT_CHROMA_V)
    );
}

#[test]
fn residual_fixture_per_frame_hash_is_stable() {
    let h = frame_hashes(&decode_fixture(TWO_FRAME_RESIDUAL_FIXTURE));
    assert_eq!(
        h,
        [
            "ce9c46b1078b9dd593254837ead7dcd6cee8b3ec6cc3c7d34f54fb08df703979",
            "6bc96c12710ebe225b994c8e70e253e7159cd3fe49da61de5ad2558c207e26d8"
        ]
    );
}

#[test]
fn nonzero_y_dc_quantizer_delta_fixture_is_bit_exact() {
    let (_, core, _) = parse_inter_core_for_validation(TWO_FRAME_Y_DC_DELTA_FIXTURE).unwrap();
    let q = core.quantization_params.unwrap();
    assert_eq!(
        (
            q.delta_q_y_dc,
            q.delta_q_u_dc,
            q.delta_q_u_ac,
            q.delta_q_v_dc,
            q.delta_q_v_ac
        ),
        (1, 0, 0, 0, 0)
    );
    let frames = decode_fixture(TWO_FRAME_Y_DC_DELTA_FIXTURE);
    assert_eq!(
        frame_hashes(&frames),
        [
            "ebf2ba02fa61281e66533bc142260d49971a96101442d7df7d099b1d2be3bad5",
            "e73a3b0168597953992650452b153d6d316f649254b2493864fb6d320a3d8f53"
        ]
    );
    let (k, i) = (frames[0].frame(), frames[1].frame());
    assert_ne!(k.y().samples(), i.y().samples());
    assert_eq!(
        crate::test_support::packed(k.u().unwrap()),
        crate::test_support::packed(i.u().unwrap())
    );
    assert_eq!(
        crate::test_support::packed(k.v().unwrap()),
        crate::test_support::packed(i.v().unwrap())
    );
}

#[test]
fn mvstack_fixture_decodes_two_frames() {
    let frames = decode_fixture(TWO_FRAME_MVSTACK_FIXTURE);
    assert_eq!(frames.len(), 2);
    assert_yuv420_8bit_frames(&frames, 64, 64);
}

#[test]
fn mvstack_fixture_per_frame_hash_is_stable() {
    let h = frame_hashes(&decode_fixture(TWO_FRAME_MVSTACK_FIXTURE));
    assert_eq!(
        h,
        [
            "37d5a851609575dcceec47aa4b53043fa04f36cb483c40925913b8adfd91504f",
            "b39afe593c1046b080efea9c8bf76242dba2a4965a556d7ed31bcf0fca444fc1"
        ]
    );
}

#[test]
fn multi_sb_fixture_decodes_two_frames() {
    let frames = decode_fixture(MULTI_SB_INTER_FIXTURE);
    assert_eq!(frames.len(), 2);
    assert_yuv420_8bit_frames(&frames, 128, 64);
}

#[test]
fn multi_sb_fixture_per_frame_hash_is_stable() {
    let h = frame_hashes(&decode_fixture(MULTI_SB_INTER_FIXTURE));
    assert_eq!(
        h,
        [
            "2dc3b82d7f75dd5f400474fbf370a9acc2e631f65e2cc1263d0ec0684b14da15",
            "dc9b4c4aef4e6dc1afa43ed16a93c17dd2fab9c1e61b5ab97dbae863d62a7ebd"
        ]
    );
}

#[test]
fn multi_tile_inter_fixture_decodes_bit_exact() {
    let exp = [
        "2dc3b82d7f75dd5f400474fbf370a9acc2e631f65e2cc1263d0ec0684b14da15",
        "dc9b4c4aef4e6dc1afa43ed16a93c17dd2fab9c1e61b5ab97dbae863d62a7ebd",
    ];
    for t in [1usize, 2, 3, 4, 8, 10] {
        let frames = decode_fixture_on_threads(MULTI_TILE_INTER_FIXTURE, t);
        assert_yuv420_8bit_frames(&frames, 128, 64);
        assert_eq!(frame_hashes(&frames), exp);
    }
}

#[test]
fn multi_tile_lr_fixture_decodes_bit_exact() {
    let exp = [
        "40567c0d82f8c0c50e4ce59fd4630ec6dd1049e4405321992e7c40f9047630b2",
        "5bdc64e0d79ebbfea730882ad0c6f678307c764d91e20fa1902fb8cc8738bffe",
    ];
    for t in [1usize, 2, 3, 4, 8, 10] {
        let frames = decode_fixture_on_threads(MULTI_TILE_LR_FIXTURE, t);
        assert_yuv420_8bit_frames(&frames, 768, 256);
        assert_eq!(frame_hashes(&frames), exp);
    }
}

#[test]
fn mvorder_fixture_decodes_two_frames() {
    let frames = decode_fixture(MVORDER_INTER_FIXTURE);
    assert_eq!(frames.len(), 2);
    assert_yuv420_8bit_frames(&frames, 64, 64);
}

#[test]
fn mvorder_fixture_per_frame_hash_is_stable() {
    let h = frame_hashes(&decode_fixture(MVORDER_INTER_FIXTURE));
    assert_eq!(
        h,
        [
            "3ddad4a90c482c106f9389ef55bc87beeaf772f4bec2041da4555bbd8deb6142",
            "3c2a8c85c4ba4be4fa82aecbefe92baa1567f2a9c45ea88f8275c21414480ad9"
        ]
    );
}

#[test]
fn multiref_fixture_decodes_three_frames_bit_exact() {
    let frames = decode_fixture(MULTIREF_FIXTURE);
    assert_eq!(frames.len(), 3);
    assert_yuv420_8bit_frames(&frames, 64, 64);
    for (o, (y, u, v)) in frames
        .iter()
        .zip([(100, 120, 130), (160, 90, 70), (160, 90, 70)])
    {
        assert_flat_yuv(o.frame(), y, u, v);
    }
}

#[test]
fn multiref_fixture_decodes_repacked_frame_units() {
    let original = decode_fixture(MULTIREF_FIXTURE);
    let (header, [key, first, last]) = parse_multiref_fixture();
    assert_eq!(first.obus.len(), 2);
    let tile = &first.frame.payload[obu_end_in_ivf_payload(&first, 0)..];
    let grouped_inter = [first.frame.payload, last.frame.payload].concat();
    let grouped_key = [key.frame.payload, tile].concat();
    for repacked in [
        repack_multiref(
            header,
            &[
                (key.frame.pts, key.frame.payload),
                (first.frame.pts, &grouped_inter),
            ],
        ),
        repack_multiref(
            header,
            &[
                (key.frame.pts, &grouped_key),
                (last.frame.pts, last.frame.payload),
            ],
        ),
    ] {
        let grouped = decode_fixture(&repacked);
        assert_eq!(grouped.len(), original.len());
        for (a, e) in grouped.iter().zip(&original) {
            assert_eq!(a.frame().y().samples(), e.frame().y().samples());
            assert_eq!(
                a.frame().u().unwrap().samples(),
                e.frame().u().unwrap().samples()
            );
            assert_eq!(
                a.frame().v().unwrap().samples(),
                e.frame().v().unwrap().samples()
            );
        }
    }
}

#[test]
fn multiref_fixture_rejects_when_inter_tile_group_starts_ivf_record() {
    let (header, [key, first, last]) = parse_multiref_fixture();
    let (delim, tile) = first
        .frame
        .payload
        .split_at(obu_end_in_ivf_payload(&first, 0));
    let repacked = repack_multiref(
        header,
        &[
            (key.frame.pts, key.frame.payload),
            (first.frame.pts, delim),
            (last.frame.pts, &[tile, last.frame.payload].concat()),
        ],
    );
    assert_eq!(
        unsupported_reason(
            decode_frames_from_plan(&repacked, &DecodeOptions::default()).unwrap_err()
        ),
        "unexpected_inter_obu_order"
    );
}

#[test]
fn multiref_runtime_rejects_state_obu_before_following_inter_candidate() {
    let (header, [key, first, last]) = parse_multiref_fixture();
    let payload = [multiref_sequence_obu(&key), first.frame.payload].concat();
    let repacked = repack_multiref(
        header,
        &[
            (key.frame.pts, key.frame.payload),
            (first.frame.pts, &payload),
            (last.frame.pts, last.frame.payload),
        ],
    );
    let opts = DecodeOptions::default();
    assert_eq!(plan_fixture(&repacked, &opts).frame_candidate_count(), 3);
    assert_eq!(
        unsupported_reason(decode_frames_from_plan(&repacked, &opts).unwrap_err()),
        "unexpected_inter_obu_order"
    );
}

#[test]
fn multiref_runtime_rejects_state_obu_after_inter_candidate_before_next_frame() {
    let (header, [key, first, last]) = parse_multiref_fixture();
    let payload = [first.frame.payload, multiref_sequence_obu(&key)].concat();
    let repacked = repack_multiref(
        header,
        &[
            (key.frame.pts, key.frame.payload),
            (first.frame.pts, &payload),
            (last.frame.pts, last.frame.payload),
        ],
    );
    let opts = DecodeOptions::default();
    assert_eq!(plan_fixture(&repacked, &opts).frame_candidate_count(), 3);
    assert_eq!(
        unsupported_reason(decode_frames_from_plan(&repacked, &opts).unwrap_err()),
        "unexpected_inter_obu_order"
    );
}

#[test]
fn multiref_runtime_enforces_cumulative_output_frame_limit() {
    let opts = DecodeOptions::new(
        DecodeOptions::default()
            .limits()
            .with_max_output_frames(DecodeLimitThreshold::Max(2)),
    );
    let DecodeError::Limit { source } =
        decode_frames_from_plan(MULTIREF_FIXTURE, &opts).unwrap_err()
    else {
        panic!()
    };
    let check = source.check().unwrap();
    assert_eq!(
        (source.name(), check.actual(), check.threshold()),
        (
            DecodeLimitName::MaxOutputFrames,
            3,
            DecodeLimitThreshold::Max(2)
        )
    );
}

#[test]
fn multiref_runtime_enforces_cumulative_reference_store_byte_limit() {
    let opts = DecodeOptions::new(
        DecodeOptions::default()
            .limits()
            .with_max_reference_store_bytes(DecodeLimitThreshold::Max(12_288)),
    );
    let DecodeError::Limit { source } =
        decode_frames_from_plan(MULTIREF_FIXTURE, &opts).unwrap_err()
    else {
        panic!()
    };
    let check = source.check().unwrap();
    assert_eq!(
        (source.name(), check.actual(), check.threshold()),
        (
            DecodeLimitName::MaxReferenceStoreBytes,
            18_432,
            DecodeLimitThreshold::Max(12_288)
        )
    );
}

#[test]
fn multiref_frame2_reads_retained_inter_frame_not_key() {
    let frames = decode_fixture(MULTIREF_FIXTURE);
    let (k, i1, i2) = (frames[0].frame(), frames[1].frame(), frames[2].frame());
    assert_eq!(i2.y().samples(), i1.y().samples());
    assert_eq!(
        crate::test_support::packed(i2.u().unwrap()),
        crate::test_support::packed(i1.u().unwrap())
    );
    assert_eq!(
        crate::test_support::packed(i2.v().unwrap()),
        crate::test_support::packed(i1.v().unwrap())
    );
    assert_ne!(i2.y().samples(), k.y().samples());
}

#[test]
fn multiref_fixture_per_frame_hash_is_stable() {
    let h = frame_hashes(&decode_fixture(MULTIREF_FIXTURE));
    assert_eq!(
        h,
        [
            "ce9c46b1078b9dd593254837ead7dcd6cee8b3ec6cc3c7d34f54fb08df703979",
            "7dad863f3e72b5785012a4e0497e9eb0eab98281bec147f7fb81240aa5116e1b",
            "7dad863f3e72b5785012a4e0497e9eb0eab98281bec147f7fb81240aa5116e1b",
        ]
    );
}

#[test]
fn compound_average_fixture_decodes_three_frames_bit_exact() {
    let frames = decode_fixture(COMPOUND_AVERAGE_FIXTURE);
    assert_eq!(frames.len(), 3);
    assert_yuv420_8bit_frames(&frames, 64, 64);
    let (f0, f1, f2) = (frames[0].frame(), frames[1].frame(), frames[2].frame());
    let assert_avg = |a: &[u8], b: &[u8], c: &[u8]| {
        assert_eq!((a.len(), b.len()), (c.len(), c.len()));
        for ((&x, &y), &z) in a.iter().zip(b).zip(c) {
            assert_eq!(z, ((u16::from(x) + u16::from(y) + 1) >> 1) as u8);
        }
    };
    assert_avg(f0.y().samples(), f1.y().samples(), f2.y().samples());
    assert_avg(
        &crate::test_support::packed(f0.u().unwrap()),
        &crate::test_support::packed(f1.u().unwrap()),
        &crate::test_support::packed(f2.u().unwrap()),
    );
    assert_avg(
        &crate::test_support::packed(f0.v().unwrap()),
        &crate::test_support::packed(f1.v().unwrap()),
        &crate::test_support::packed(f2.v().unwrap()),
    );
    assert!(f2.y().samples() != f0.y().samples() && f2.y().samples() != f1.y().samples());
}

#[test]
fn compound_average_fixture_per_frame_hash_is_stable() {
    assert_eq!(
        frame_hashes(&decode_fixture(COMPOUND_AVERAGE_FIXTURE)),
        [
            "1a1ba40dd0e16691bef8752aa946e3a56a6c76730e08d9a662cd8844da5855d1",
            "0024c5dc9c6fdd85a3f231bc64f6d6668231dc963fb00d16e841a7f525d0b0d2",
            "c00f8963a73155a6c970e8a025332b0865a728c2b5915ab1ad75051f47a35d9e",
        ]
    );
}

#[test]
fn opfl_refine_all_fixture_decodes_eight_frames_bit_exact() {
    let frames = decode_fixture(OPFL_REFINE_ALL_FIXTURE);
    assert_eq!(frames.len(), 8);
    assert_yuv420_8bit_frames(&frames, 64, 64);
    assert_eq!(
        frame_hashes(&frames),
        [
            "ac6643e7adeb891d3474a24e94643a757f142e4f0a22e30b3c8d6a9d22b9fa1e",
            "c0331ed45cab6459a7cf12b8031782313bc00a23258fcbe56ff4f9b6a30345ea",
            "1ed7b6b97aa3432ad7c0c7038690d2ca3afad49d1f608a28c588039fb396ea68",
            "d04c1bb49fa6eeca21ec80ee80ecc35c21d7bccef31424c570411ad62ed58c5b",
            "ab4dd3757f74f9a9334ecaa80ce6767cee6511b802b10501b18852c4ff5e1bc9",
            "84552d55e0a7556120e4822fcb25e3fa0f10daa384c37749466bbd4716417381",
            "6b08ad26c8a8109a0ed5883aaef81c1a1e09922130c4cb775725322500d8661c",
            "eda392e6f6eff8edb7d11bc629463ef5e44bcfa52d3f6a825fd9c7133857aebc",
        ]
    );
}

#[test]
fn opfl_refine_all_fixture_rejects_truncated_payload() {
    let truncated = &OPFL_REFINE_ALL_FIXTURE[..OPFL_REFINE_ALL_FIXTURE.len() - 1];
    assert!(matches!(
        DecodeContext::plan_bytes(truncated, DecodeOptions::default()),
        Err(DecodeError::MalformedSource { .. })
    ));
}

#[test]
fn choose_primary_ref_frame_skips_non_inter_slots() {
    let key_state = cdf_ref_state(&[(false, 70, 0), (false, 0, 0)]);
    assert_eq!(
        choose_primary(Some(false), Some(8), &[0u32], &key_state, 70, 1).0,
        7
    );
    let inter_state = cdf_ref_state(&[(true, 70, 0), (false, 0, 0)]);
    assert_eq!(
        choose_primary(Some(false), Some(8), &[0u32], &inter_state, 70, 1).0,
        0
    );
}

#[test]
fn choose_primary_ref_frame_ranks_two_inter_slots_by_qp_diff() {
    let state = cdf_ref_state(&[(true, 70, 1), (true, 109, 2)]);
    assert_eq!(
        choose_primary(Some(false), Some(8), &[0u32, 1], &state, 100, 3),
        (1, 0)
    );
}

#[test]
fn resolve_cdf_load_models_choose_resolution_and_load_decision() {
    let r2 = [0u32, 1];
    let state = cdf_ref_state(&[(false, 70, 0), (true, 109, 1)]);
    assert!(matches!(
        resolve_cdf_load(
            Some(false),
            Some(8),
            Some(false),
            &r2,
            &state,
            130,
            2,
            false,
            1
        ),
        ResolvedCdfLoad::LoadSlot {
            primary: 1,
            blend: None
        }
    ));
    let key_only = cdf_ref_state(&[(false, 70, 0), (false, 109, 1)]);
    assert!(matches!(
        resolve_cdf_load(
            Some(false),
            Some(8),
            Some(false),
            &[0],
            &key_only,
            130,
            2,
            false,
            1
        ),
        ResolvedCdfLoad::Default
    ));
    assert!(matches!(
        resolve_cdf_load(
            Some(false),
            Some(8),
            Some(true),
            &r2,
            &state,
            130,
            2,
            false,
            1
        ),
        ResolvedCdfLoad::Default
    ));
    assert!(matches!(
        resolve_cdf_load(
            Some(true),
            Some(1),
            Some(false),
            &r2,
            &state,
            130,
            2,
            false,
            1
        ),
        ResolvedCdfLoad::LoadSlot { primary: 1, .. }
    ));
    assert!(matches!(
        resolve_cdf_load(
            Some(true),
            Some(7),
            Some(false),
            &r2,
            &state,
            130,
            2,
            false,
            1
        ),
        ResolvedCdfLoad::Default
    ));

    let k1 = cdf_ref_state(&[(false, 70, 0)]);
    assert!(matches!(
        resolve_cdf_load(
            Some(true),
            Some(0),
            Some(false),
            &[0],
            &k1,
            130,
            2,
            false,
            1
        ),
        ResolvedCdfLoad::LoadSlot { primary: 0, .. }
    ));
    let two_i = cdf_ref_state(&[(true, 70, 0), (true, 109, 1)]);
    assert!(matches!(
        resolve_cdf_load(
            Some(false),
            Some(8),
            Some(false),
            &r2,
            &two_i,
            70,
            2,
            true,
            0
        ),
        ResolvedCdfLoad::LoadSlot {
            primary: 0,
            blend: Some(1)
        }
    ));
    assert!(matches!(
        resolve_cdf_load(
            Some(false),
            Some(8),
            Some(false),
            &r2,
            &state,
            70,
            2,
            true,
            0
        ),
        ResolvedCdfLoad::LoadSlot {
            primary: 1,
            blend: None
        }
    ));
    let s1 = cdf_ref_state(&[(true, 70, 0)]);
    assert!(matches!(
        resolve_cdf_load(Some(true), Some(0), Some(false), &[0], &s1, 70, 2, true, 0),
        ResolvedCdfLoad::LoadSlot {
            primary: 0,
            blend: None
        }
    ));
    for (dis, is_i) in [
        (Some(false), true),
        (Some(true), true),
        (Some(false), false),
    ] {
        let st = cdf_ref_state(&[(is_i, 70, 0)]);
        assert!(matches!(
            resolve_cdf_load(Some(true), Some(6), dis, &[0], &st, 70, 2, false, 1),
            ResolvedCdfLoad::OutOfRangePrimary {
                index: 6,
                reference_count: 1
            }
        ));
    }
}

#[test]
fn effective_quantizer_deltas_include_frame_and_sequence_offsets() {
    let (mut seq, key_core) = fixture_sequence_and_key_core(TWO_FRAME_RESIDUAL_FIXTURE);
    let mut q = key_core.quantization_params.unwrap();
    let tq = seq.transform_quant_entropy.as_mut().unwrap();
    (
        tq.equal_ac_dc_q,
        tq.base_y_dc_delta_q,
        tq.base_uv_dc_delta_q,
        tq.base_uv_ac_delta_q,
    ) = (false, 23, 23, 23);
    (
        q.delta_q_y_dc,
        q.delta_q_u_dc,
        q.delta_q_u_ac,
        q.delta_q_v_dc,
        q.delta_q_v_ac,
    ) = (0, 0, 0, 0, 0);
    let d0 = super::effective_quantizer_deltas(&seq, &q).unwrap();
    assert_eq!(
        (d0.y_dc, d0.u_dc, d0.v_dc, d0.u_ac, d0.v_ac),
        (0, 0, 0, 0, 0)
    );
    q.delta_q_y_dc = 1;
    assert_eq!(super::effective_quantizer_deltas(&seq, &q).unwrap().y_dc, 1);
    q.delta_q_y_dc = 0;
    seq.transform_quant_entropy
        .as_mut()
        .unwrap()
        .base_uv_ac_delta_q = 24;
    let d1 = super::effective_quantizer_deltas(&seq, &q).unwrap();
    assert_eq!((d1.u_ac, d1.v_ac), (1, 1));
    (q.delta_q_u_ac, q.delta_q_v_ac) = (-1, -1);
    let d2 = super::effective_quantizer_deltas(&seq, &q).unwrap();
    assert_eq!(
        (d2.y_dc, d2.u_dc, d2.v_dc, d2.u_ac, d2.v_ac),
        (0, 0, 0, 0, 0)
    );
    seq.general.chroma_format_idc = ChromaFormatIdc::Monochrome;
    (
        q.delta_q_u_dc,
        q.delta_q_v_dc,
        q.delta_q_u_ac,
        q.delta_q_v_ac,
    ) = (5, -7, 11, -13);
    let d3 = super::effective_quantizer_deltas(&seq, &q).unwrap();
    assert_eq!(
        (d3.y_dc, d3.u_dc, d3.v_dc, d3.u_ac, d3.v_ac),
        (0, 0, 0, 0, 0)
    );
    seq.transform_quant_entropy = None;
    assert!(matches!(
        super::frame_walk::required_inter_quantizer_deltas(&seq, &q),
        Err(DecodeError::HeaderState {
            source: DecodeHeaderStateError::MissingSequenceTransformQuantEntropy
        })
    ));
}

#[test]
fn ten_bit_and_avm_bit_exact_inter_fixtures() {
    for (fixture, hashes) in [
        (
            TWO_FRAME_INTER_10BIT_FIXTURE,
            &[
                "973eb3fc4b112c865f939dc1339824ca0b2a1522ca2b5ec70311afb459436e2d",
                "071c44ed4bf3bce19d530834f741bc852b9eff5163c1f3012ea94ad1f5a890c5",
            ][..],
        ),
        (
            DEBLOCK_INTER_10BIT_FIXTURE,
            &[
                "9978e070c5ec6d67a4338ce86cfac42b4a5e833f9502a91da6bd3f3c3220239c",
                "6232ef9d0a3a82875a7d48341029b3cbc0ba03fe452f758851203bd00004208b",
            ],
        ),
        (
            CDEF_INTER_10BIT_FIXTURE,
            &[
                "a3b6f98ab490ab31d2febd7d238d543ff3826f2ff6ef53c167d17bfb66bfb254",
                "55f282e51d2df475fa845926b4328dbf0061e811ec283417be375a6d43860ec3",
            ],
        ),
        (
            CCSO_INTER_10BIT_FIXTURE,
            &[
                "95399be9043a0fd3fb501d4708303825d82c189ba5e0b8eed4f41f3f005b3137",
                "0ffefc28c772da1b372dafdeff9bce414449a20f36e170ec24fffbefd5780cd3",
            ],
        ),
        (
            SIMPLE_INTERINTRA_10BIT_FIXTURE,
            &[
                "73df53de5404c338dd1318408350d0975316c28927bcdf7036d5efd442eb2d51",
                "2981a14f81c61f8cca02eceefd096fba83c406b5196224007cf8681620d9bab3",
                "8f0c833c194e738ab2b07654bc75fb38189bfc4b1e13e90ff6d266fcaf45e110",
            ],
        ),
        (
            SAMEREF_COMPOUND_10BIT_FIXTURE,
            &[
                "0f86a97c44d252fe35ffff48a3604ab7a8fb6af6de9b53309b917c1192b39311",
                "9aed01f7117b8ca011ee4a3a5bd128c8ba23c00a575a344fd53cb6d324093b42",
            ],
        ),
        (
            CCSO_REUSE_INTER_10BIT_FIXTURE,
            &[
                "835ba046166243042ec013a41600f81468511237a3122a0bddaa9536f9b697da",
                "092e512e99679ab8238e4aad63635146d339bc63c9a59a17a26b2afb924a6dfc",
            ],
        ),
        (
            TXSPLIT_INTRA_INTER_10BIT_FIXTURE,
            &[
                "49dcc6ac122a807aa0412154b398485b5afb8b745af91871a69c66378700fae5",
                "708439b34b7954f9196fe7d26f87770d29492f49797ed65ffcb74bf937911856",
            ],
        ),
    ] {
        let frames = decode_fixture(fixture);
        assert_eq!(ten_bit_frame_hashes(&frames), hashes);
    }

    assert_eq!(
        frame_hashes(&decode_fixture(GRID_INTER_FIXTURE)),
        [
            "5619e639914803867ca0bdeb12bff97e808788607f992c661a7bcfc0bea4911a",
            "f23ded7e9197d7c9b0a2fdc5cdc649c079cd1fb8a1c79e913b72fb74f0c502db"
        ]
    );

    let (_, key_core) = fixture_sequence_and_key_core(FRACTIONAL_INTRABC_FIXTURE);
    assert_eq!(key_core.intrabc.unwrap().allow_global_intrabc, Some(true));
    for t in [1, 2, 3, 4, 8, 10] {
        assert_eq!(
            frame_hashes(&decode_fixture_on_threads(FRACTIONAL_INTRABC_FIXTURE, t)),
            ["5e6a9eac61011e29f965e53a7fb8f2e8278bae53c1370772ea96344cf8e56dea"]
        );
    }

    let (header, [key, first, last]) = parse_multiref_fixture();
    let opts = DecodeOptions::default();
    for records in [
        &[
            (key.frame.pts, key.frame.payload),
            (first.frame.pts, first.frame.payload),
            (last.frame.pts, last.frame.payload),
            (3, last.frame.payload),
        ][..],
        &[
            (key.frame.pts, key.frame.payload),
            (first.frame.pts, first.frame.payload),
            (last.frame.pts, last.frame.payload),
            (3, last.frame.payload),
            (4, multiref_sequence_obu(&key)),
        ],
    ] {
        let repacked = repack_multiref(header, records);
        assert_eq!(plan_fixture(&repacked, &opts).frame_candidate_count(), 4);
        decode_frames_from_plan(&repacked, &opts).unwrap();
    }
}

#[test]
fn inter_helpers_residuals_tools_tip_and_contexts() {
    assert!(matches!(
        inter_allocation!("test inter allocation"),
        DecodeError::Reconstruction {
            source: ReconError::WorkspaceAllocationFailed {
                plane: PlaneId::Y,
                context: "test inter allocation"
            }
        }
    ));

    let handle = || MotionFieldHandle::settled(TemporalMotionField::new(2, 2).unwrap());
    let (zero, last) = (handle(), handle());
    let mut reference = super::InterReferenceState::<u8>::empty().unwrap();
    reference.ref_motion_fields =
        RefSlots::from_iter_checked(core::iter::repeat_n(None, ReferenceSlot::MAX_SLOTS)).unwrap();
    reference.ref_motion_fields[0] = Some(zero.clone());
    reference.ref_motion_fields[15] = Some(last.clone());
    let ptr = |item: &MotionFieldHandle| std::sync::Arc::as_ptr(item.field().unwrap());
    assert!(
        reference
            .motion_dependencies(&[15, 15, 0, 15])
            .iter()
            .flatten()
            .map(ptr)
            .eq([ptr(&last), ptr(&zero)])
    );
    assert!(
        reference.motion_dependencies(&[1]).is_empty()
            && reference.motion_dependencies(&[16, u32::MAX]).is_empty()
    );
    for f in &mut reference.ref_motion_fields {
        *f = Some(handle());
    }
    let all = reference.motion_dependencies(&(0..16).chain(0..16).collect::<Vec<_>>());
    assert_eq!(all.len(), ReferenceSlot::MAX_SLOTS);
    assert!(
        all.iter()
            .flatten()
            .map(ptr)
            .eq(reference.ref_motion_fields.iter().flatten().map(ptr))
    );
    reference.ref_motion_fields.truncate(8);
    assert!(reference.motion_dependencies(&[15]).is_empty());

    let mut ws = crate::pipeline::reconstruct::new_general_intra_workspace::<u8>(
        16,
        16,
        BitDepth::Eight,
        PixelFormat::Yuv420,
    )
    .unwrap();
    let rect = PlaneRect::new(0, 0, 8, 4).unwrap();
    let pred = vec![128; 32];
    for p in [PlaneId::U, PlaneId::V] {
        ws.write_rect_with(crate::test_support::test_backend(), p, rect, &pred, 8)
            .unwrap();
    }
    let mut u_quant = vec![0; 32];
    (u_quant[0], u_quant[1]) = (-1, 1);
    let mut u_c = luma_coeff_block(&u_quant, 3, Some(5));
    u_c.plane_tx_type = 6;
    let v_c = all_zero_inter_coeff_block();
    let (want_u, want_v) = reconstruct_general_intra_chroma_cctx_pair_with_predictions(
        u_c.view(&u_quant),
        &pred,
        v_c.view(&[]),
        &pred,
        101,
        3,
        2,
        5,
        true,
        BitDepth::Eight,
    )
    .unwrap();
    let rblks = [
        super::InterResidualBlock {
            plane: PlaneId::U,
            x: 0,
            y: 0,
            tx_size: 6,
            cctx_pair_delta: 2,
            coeffs: u_c,
        },
        super::InterResidualBlock {
            plane: PlaneId::Y,
            x: 0,
            y: 0,
            tx_size: 0,
            cctx_pair_delta: 0,
            coeffs: all_zero_inter_coeff_block(),
        },
        super::InterResidualBlock {
            plane: PlaneId::V,
            x: 0,
            y: 0,
            tx_size: 6,
            cctx_pair_delta: -2,
            coeffs: v_c,
        },
    ];
    crate::test_support::with_auto_backend!(backend => {
        super::add_inter_residual_to_workspace(backend, &mut CurrentFrameSurface::Frame(&mut ws), &super::InterResidual { block_range: 0..3 }, &rblks, &u_quant, 101, false, true, BitDepth::Eight)
    }).unwrap();
    assert_eq!(
        (
            read_rect_samples(&ws, PlaneId::U, rect),
            read_rect_samples(&ws, PlaneId::V, rect)
        ),
        (want_u, want_v)
    );

    let mut ws10 = crate::pipeline::reconstruct::new_general_intra_workspace::<u16>(
        16,
        16,
        BitDepth::Ten,
        PixelFormat::Yuv420,
    )
    .unwrap();
    let rect16 = PlaneRect::new(0, 0, 16, 16).unwrap();
    ws10.write_rect_with(
        crate::test_support::test_backend(),
        PlaneId::Y,
        rect16,
        &[84; 256],
        16,
    )
    .unwrap();
    let mut q10 = vec![0; 256];
    for (i, v) in [
        (0, 63),
        (1, -2),
        (2, -16),
        (3, 2),
        (4, -1),
        (16, -23),
        (17, -1),
        (18, 1),
        (32, -2),
        (34, 1),
        (35, 1),
        (48, -4),
        (49, 1),
        (50, 1),
        (64, 1),
        (80, 1),
        (96, 1),
    ] {
        q10[i] = v;
    }
    let mut c10 = luma_coeff_block(&q10, 22, None);
    c10.plane_tx_type = 1;
    let b10 = [super::InterResidualBlock {
        plane: PlaneId::Y,
        x: 0,
        y: 0,
        tx_size: 2,
        cctx_pair_delta: 0,
        coeffs: c10,
    }];
    crate::test_support::with_auto_backend!(backend => {
        super::add_inter_residual_to_workspace(backend, &mut CurrentFrameSurface::Frame(&mut ws10), &super::InterResidual { block_range: 0..1 }, &b10, &q10, 150, false, false, BitDepth::Ten)
    }).unwrap();
    assert_eq!(
        ws10.rect_rows(PlaneId::Y, rect16).unwrap().next().unwrap(),
        [
            81, 80, 78, 77, 75, 75, 75, 76, 78, 80, 81, 81, 79, 76, 74, 72
        ]
    );

    let (mut seq, mut core, off) =
        parse_inter_core_for_validation(TWO_FRAME_INTER_FIXTURE).unwrap();
    seq.inter.as_mut().unwrap().enable_tip = true;
    core.inter.as_mut().unwrap().tip_frame_mode = Some(TipFrameMode::AsRef);
    core.quantization_params.as_mut().unwrap().base_q_idx = 0;
    let ll = core.lossless_info.as_mut().unwrap();
    ll.lossless_array.fill(true);
    (
        ll.coded_lossless,
        ll.has_lossless_segment,
        ll.allow_tcq,
        ll.allow_parity_hiding,
    ) = (true, true, false, false);
    super::validate_inter_frame_core(&core, &seq).unwrap();

    let gdf = core.gdf_params.as_mut().unwrap();
    (
        gdf.gdf_frame_enable,
        gdf.gdf_per_block,
        gdf.gdf_pic_qc_idx,
        gdf.gdf_pic_scale_idx,
    ) = (true, Some(false), Some(0), Some(0));
    super::validate_inter_frame_core(&core, &seq).unwrap();

    let dq = core.delta_q_params.as_mut().unwrap();
    (dq.delta_q_present, dq.delta_q_res) = (true, 2);
    super::validate_inter_frame_core(&core, &seq).unwrap();
    core.delta_q_params = None;
    assert!(matches!(
        super::validate_inter_frame_core(&core, &seq),
        Err(DecodeError::HeaderState {
            source: DecodeHeaderStateError::IncompleteInterFrameTools
        })
    ));

    for (w, h, ok) in [
        (1, 1, false),
        (1, 2, false),
        (2, 1, false),
        (1, 4, true),
        (4, 1, true),
        (2, 2, true),
        (16, 16, true),
    ] {
        assert_eq!(super::block::is_comp_ref_allowed(w, h), ok);
    }

    assert!(super::cdf_blending_enabled(true, None, false));
    assert!(super::cdf_blending_enabled(
        true,
        Some(TipFrameMode::AsRef),
        false
    ));
    assert!(!super::cdf_blending_enabled(
        true,
        Some(TipFrameMode::AsOutput),
        false
    ));
    assert!(!super::cdf_blending_enabled(true, None, true));
    assert!(!super::cdf_blending_enabled(
        true,
        Some(TipFrameMode::AsRef),
        true
    ));

    let (_, mut tip_c, _) = parse_inter_core_for_validation(TWO_FRAME_INTER_FIXTURE).unwrap();
    (tip_c.status, tip_c.frame_is_intra) =
        (FrameHeaderParseStatus::InterHeaderComplete, Some(false));
    tip_c.inter.as_mut().unwrap().tip_frame_mode = Some(TipFrameMode::AsOutput);
    for obu_type in [
        splot_core::types::ObuType::LeadingTip,
        splot_core::types::ObuType::RegularTip,
    ] {
        tip_c.obu_type = obu_type;
        super::validate_tip_output_frame_core(&tip_c).unwrap();
    }

    seq.inter.as_mut().unwrap().enable_tip_explicit_qp = false;
    (
        tip_c.order_hint_lsb,
        tip_c.order_hint,
        tip_c.quantization_params,
    ) = (Some(10), Some(10), None);
    tip_c.inter.as_mut().unwrap().ref_frame_idx = [0, 1, 2, 3].into_iter().collect();
    let mut r_tip = super::InterReferenceState::<u8>::empty().unwrap();
    r_tip.header_state = ReferenceHeaderState::empty(4);
    for (i, (oh, q, d)) in [
        (6, 50, [20, 20]),
        (9, 101, [-3, -5]),
        (12, 104, [4, -2]),
        (15, 200, [40, 40]),
    ]
    .into_iter()
    .enumerate()
    {
        let mut f = RefSlotFacts::minimal(64, 64, oh);
        (f.frame_type, f.base_q_idx, f.delta_q_u_ac, f.delta_q_v_ac) =
            (FrameType::Inter, q, d[0], d[1]);
        r_tip.header_state.slots[i] = RefSlotState::Valid(f);
    }
    super::infer_tip_output_quantization(&mut tip_c, &seq, &r_tip, off, None).unwrap();
    assert_eq!(
        tip_c.quantization_params,
        Some(QuantizationParams::inferred_tip(103, 1, -3))
    );

    let ord = CompoundOrderHint::Value;
    let cur = i64::from(i32::MAX) + 100;
    for (a, b, c, exp) in [
        (ord(10), ord(10), ord(10), 0),
        (ord(9), ord(9), ord(10), 1),
        (ord(11), ord(11), ord(10), 1),
        (ord(9), ord(11), ord(10), 0),
        (ord(9), ord(12), ord(10), 1),
        (CompoundOrderHint::Restricted, ord(0), ord(127), 1),
        (ord(cur - 1), ord(cur - 2), ord(cur), 1),
    ] {
        assert_eq!(compound_is_joint_context_from_order_hints(a, b, c), exp);
    }
    assert_eq!(
        (
            interp_filter_no_neighbour_ctx(false),
            interp_filter_no_neighbour_ctx(true)
        ),
        (3, 7)
    );
    assert!(tip_allowed_for_block_indices(
        false, false, false, BLOCK_8X8, BLOCK_8X8, 2, 2
    ));
    for (s, m, i, cb, w) in [
        (true, false, false, BLOCK_8X8, 2),
        (false, true, false, BLOCK_8X8, 2),
        (false, false, true, BLOCK_8X8, 2),
        (false, false, false, BLOCK_8X8 + 1, 2),
        (false, false, false, BLOCK_8X8, 1),
    ] {
        assert!(!tip_allowed_for_block_indices(s, m, i, BLOCK_8X8, cb, w, 2));
    }
    assert_eq!(tile_neighbour_availability(8, 16, 8, 16), (false, false));
    assert_eq!(tile_neighbour_availability(9, 16, 8, 16), (true, false));
    assert_eq!(tile_neighbour_availability(8, 17, 8, 16), (false, true));
    assert_eq!(tile_neighbour_availability(9, 17, 8, 16), (true, true));
}
