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
    BitDepth, CurrentFrameSurface, CurrentFrameWorkspace, DecodedFrame, PixelFormat, PlaneId,
    PlaneRect, PlaneSize, ReconError, ReferenceSlot, SharedFrame,
};

mod bru_filters;
mod header_state;
mod segmentation;
mod zero_reference;

macro_rules! vec_bytes {
    ($file:literal) => {
        include_bytes!(concat!(
            "../../../../../tests/conformance/vectors/valid/",
            $file
        ))
        .as_slice()
    };
}
macro_rules! fixtures {
    ($($name:ident => $file:literal,)*) => { $(const $name: &[u8] = vec_bytes!($file);)* };
}
macro_rules! helpers { ($($item:item)*) => { $($item)* }; }
macro_rules! test_fns { ($(fn $n:ident() $b:block)*) => { $(#[test] fn $n() $b)* }; }

fixtures! {
    TWO_FRAME_INTER_FIXTURE => "syn-2frame-inter-64x64.ivf",
    SEF_FAMILIES_FIXTURE => "syn-frame-sef-families-64x64.ivf",
    SINGLE_PICTURE_BRIDGE_FIXTURE => "syn-bridge-single-picture-32x32.ivf",
    TWO_FRAME_SUBPEL_FIXTURE => "syn-2frame-subpel-inter-64x64.ivf",
    TWO_FRAME_RESIDUAL_FIXTURE => "syn-2frame-inter-residual-64x64.ivf",
    TWO_FRAME_Y_DC_DELTA_FIXTURE => "syn-2frame-flatstep-inter-y-dc-delta1-64x64-q80.ivf",
    TWO_FRAME_MVSTACK_FIXTURE => "syn-2frame-inter-mvstack-64x64.ivf",
    MULTI_SB_INTER_FIXTURE => "syn-2sb-inter-128x64-q80.ivf",
    MULTI_TILE_INTER_FIXTURE => "syn-2tile-inter-128x64-q80.ivf",
    MVORDER_INTER_FIXTURE => "syn-2frame-inter-mvorder-64x64.ivf",
    MULTI_TILE_LR_FIXTURE => "syn-2frame-lr-switchable-768x256-8bit.ivf",
    MULTIREF_FIXTURE => "syn-3frame-multiref-64x64.ivf",
    COMPOUND_AVERAGE_FIXTURE => "syn-3frame-compound-average-64x64.ivf",
    OPFL_REFINE_ALL_FIXTURE => "syn-8frame-opfl-refine-all-64x64-q120.ivf",
}

const FLAT_YUV: (u8, u8, u8) = (100, 120, 130);

helpers! {
    fn plan_fixture(bytes: &[u8], options: &DecodeOptions) -> DecodeStreamPlan { DecodeContext::plan_bytes(bytes, *options).expect("plan") }
    pub(super) fn decode_fixture(bytes: &[u8]) -> Vec<PipelineDecodedFrame> { decode_fixture_on_threads(bytes, 1) }
    fn decode_fixture_on_threads(bytes: &[u8], threads: usize) -> Vec<PipelineDecodedFrame> {
        decode_frames_from_plan_on_threads(bytes, &DecodeOptions::default(), threads).expect("decode")
    }
    fn assert_yuv420_8bit_frames(frames: &[PipelineDecodedFrame], w: usize, h: usize) {
        let vis = PlaneSize::new(w, h).unwrap();
        for (i, out) in frames.iter().enumerate() {
            let PipelineDecodedFrame::Eight(f) = out else { panic!("frame {i} is 10-bit"); };
            assert_eq!((f.bit_depth(), f.pixel_format(), f.y().visible_size()), (BitDepth::Eight, PixelFormat::Yuv420, vis));
        }
    }
    fn decode_yuv420(bytes: &[u8], n: usize, w: usize, h: usize) -> Vec<PipelineDecodedFrame> {
        let frames = decode_fixture(bytes);
        assert_eq!(frames.len(), n);
        assert_yuv420_8bit_frames(&frames, w, h);
        frames
    }
    pub(super) fn frame_hashes(frames: &[PipelineDecodedFrame]) -> Vec<String> {
        frames.iter().map(|o| match o {
            PipelineDecodedFrame::Eight(f) => crate::test_support::frame_digest(f),
            PipelineDecodedFrame::Ten(_) => panic!("frame decoded as 10-bit"),
        }).collect()
    }
    fn ten_bit_hashes(frames: &[PipelineDecodedFrame]) -> Vec<String> {
        frames.iter().map(|o| match o {
            PipelineDecodedFrame::Ten(f) => crate::test_support::frame_digest(f),
            PipelineDecodedFrame::Eight(_) => panic!("frame decoded as 8-bit"),
        }).collect()
    }
    fn assert_8bit_hashes(bytes: &[u8], expected: &[&str]) { assert_eq!(frame_hashes(&decode_fixture(bytes)), expected); }
    fn assert_mt_8bit(bytes: &[u8], w: usize, h: usize, expected: &[&str]) {
        for t in [1usize, 2, 3, 4, 8, 10] {
            let frames = decode_fixture_on_threads(bytes, t);
            assert_yuv420_8bit_frames(&frames, w, h);
            assert_eq!(frame_hashes(&frames), expected);
        }
    }
    fn packed_uv(f: &DecodedFrame<u8>) -> (Vec<u8>, Vec<u8>) {
        (crate::test_support::packed(f.u().unwrap()), crate::test_support::packed(f.v().unwrap()))
    }
    fn assert_flat_yuv(f: &DecodedFrame<u8>, (y, u, v): (u8, u8, u8)) {
        let (pu, pv) = packed_uv(f);
        assert!(f.y().samples().iter().all(|&s| s == y) && pu.iter().all(|&s| s == u) && pv.iter().all(|&s| s == v));
    }
    fn parse_ivf_fixture<'a>(bytes: &'a [u8], name: &str) -> ParsedIvfBitstream<'a> {
        let ParsedBitstream::Ivf(p) = parse_bitstream_partial(bytes) else { panic!("{name} is IVF"); };
        assert!(p.error.is_none() && p.warnings.is_empty());
        p
    }
    fn write_repacked_ivf_header(bytes: &mut Vec<u8>, header: &IvfHeader) { write_ivf_header(bytes, header).unwrap(); }
    fn write_repacked_ivf_frame(bytes: &mut Vec<u8>, pts: u64, payload: &[u8]) { write_ivf_frame(bytes, pts, payload).unwrap(); }
    fn decode_after_q(bytes: &[u8], f: impl FnOnce(&mut QuantizationParams)) -> Result<SharedFrame<u8>> {
        decode_inter_frame_after_core_mutation(bytes, move |c| f(c.quantization_params.as_mut().unwrap()))
    }
    struct InterFixture<'a> {
        sequence: SequenceHeader,
        core: FrameHeaderCore,
        candidate: &'a crate::DecodePlannedObu,
        envelope: splot_core::annexb::ObuEnvelope<'a>,
        state: super::InterReferenceState<u8>,
    }
    fn parse_inter_fixture<'a>(
        bytes: &[u8], options: &DecodeOptions, plan: &'a DecodeStreamPlan,
        parsed: &'a ParsedIvfBitstream<'a>, key_obus: &[splot_core::annexb::ObuEnvelope<'_>],
    ) -> Result<InterFixture<'a>> {
        use crate::pipeline as pl;
        let [_, seq_env, key_env] = pl::require_minimal_obu_order(key_obus)?;
        let sequence = pl::parse_sequence(seq_env)?;
        let mut cands = plan.frame_candidates_all();
        let key_cand = cands.next().unwrap();
        let rate = pl::PipelineFrameRate::from_ivf_header(parsed.header.unwrap());
        let key_frame = pl::decode_key_frame(bytes, options, key_cand, key_env, &sequence, rate, None)?;
        let key_core = pl::parse_frame_core(key_env, &sequence)?;
        let nrefs = usize::from(sequence.inter.as_ref().unwrap().num_ref_frames);
        let mut ref_buf = crate::reference::buffer::RuntimeReferenceBuffer::new(nrefs)?;
        let hdr = key_env.header;
        let upd = pl::frame_ref_update_from_core(&key_core, key_env.offset, hdr.embedded_layer_id, hdr.temporal_layer_id)?;
        ref_buf.update(0, &upd, pl::is_key_or_switch(&key_core));
        let inter_cand = cands.next().unwrap();
        let inter_frame = parsed.frames.iter().find(|f| f.obus.iter().any(|o| o.offset == inter_cand.offset())).unwrap();
        let pos = pl::frame_position(&inter_frame.obus, inter_cand)?;
        let prefix = pl::frame_prefix(&inter_frame.obus, pos)?;
        let envelope = inter_frame.obus[pos];
        let state = ref_buf.state::<u8>(&vec![Some(key_frame)].into())?;
        let first_tu = prefix.iter().any(|o| o.header.obu_type == splot_core::types::ObuType::TemporalDelimiter);
        let core = super::parse_inter_frame_core(envelope, &sequence, &state, first_tu, None, None)?;
        Ok(InterFixture { sequence, core, candidate: inter_cand, envelope, state })
    }
    fn decode_inter_frame_after_core_mutation(bytes: &[u8], mutate: impl FnOnce(&mut FrameHeaderCore)) -> Result<SharedFrame<u8>> {
        let opts = DecodeOptions::default();
        let (plan, parsed) = (plan_fixture(bytes, &opts), parse_ivf_fixture(bytes, "inter"));
        let mut fx = parse_inter_fixture(bytes, &opts, &plan, &parsed, &parsed.frames[0].obus)?;
        mutate(&mut fx.core);
        super::validate_inter_frame_core(&fx.core, &fx.sequence)?;
        let mut products = super::FrameProductWriters::fresh().unwrap();
        let walk = crate::test_support::with_auto_backend!(backend => {
            crate::pipeline::frame_engine::walk_frame(
                backend, &mut super::InterDecodeScratch::default(), fx.candidate, bytes.into(),
                fx.envelope, std::sync::Arc::new(fx.core), &fx.sequence, &opts,
                &crate::pipeline::frame_engine::FrameSetup::Inter(&fx.state), BitDepth::Eight, &mut products,
            )
        })?;
        let crate::pipeline::frame_engine::finish::WalkStage::Pending(walked) = walk.stage else {
            panic!("inter fixture completed without filter phase");
        };
        let (slot, writer) = crate::pipeline::inflight::RefFrameSlot::pending(walked.info())?;
        finish_walked_frame(walked, writer)?;
        slot.ready()
    }
    pub(super) fn parse_inter_core_for_validation(bytes: &[u8]) -> Result<(SequenceHeader, FrameHeaderCore, ByteOffset)> {
        let opts = DecodeOptions::default();
        let (plan, parsed) = (plan_fixture(bytes, &opts), parse_ivf_fixture(bytes, "inter"));
        let fx = parse_inter_fixture(bytes, &opts, &plan, &parsed, &parsed.frames[0].obus[..3])?;
        Ok((fx.sequence, fx.core, fx.envelope.offset))
    }
    fn unsupported_reason(err: &DecodeError) -> &'static str {
        let DecodeError::UnsupportedFeature { unsupported } = err else { panic!("expected unsupported-feature error, got {err}"); };
        unsupported.reason()
    }
    fn luma_coeff_block(quant: &[i32], eob: usize, cctx_type: Option<usize>) -> LumaCoeffBlock {
        LumaCoeffBlock {
            eob: eob as u16, scan_order: false,
            #[cfg(feature = "block-evidence")]
            coding: crate::bitstream::tile_payload::CoefficientCoding::Ordinary,
            quant_start: 0, quant_len: quant.len() as u16, zero_tail: 0, intra_ist: None,
            cctx_type: cctx_type.map(|c| c as u8), plane_tx_type: 0, use_tcq: false, lossless: false,
        }
    }
    fn all_zero_inter_coeff_block() -> LumaCoeffBlock { luma_coeff_block(&[], 0, None) }
    fn read_rect(ws: &CurrentFrameWorkspace<u8>, plane: PlaneId, rect: PlaneRect) -> Vec<u8> {
        ws.rect_rows(plane, rect).unwrap().flat_map(|r| r.iter().copied()).collect()
    }
    fn parse_multiref() -> (IvfHeader, [ParsedIvfFrame<'static>; 3]) {
        let parsed = parse_ivf_fixture(MULTIREF_FIXTURE, "multiref");
        (parsed.header.unwrap(), parsed.frames.try_into().unwrap())
    }
    fn repack_multiref(mut header: IvfHeader, records: &[(u64, &[u8])]) -> Vec<u8> {
        header.frame_count = u32::try_from(records.len()).unwrap();
        let mut bytes = Vec::new();
        write_repacked_ivf_header(&mut bytes, &header);
        for &(pts, payload) in records { write_repacked_ivf_frame(&mut bytes, pts, payload); }
        bytes
    }
    fn obu_end(frame: &ParsedIvfFrame<'_>, idx: usize) -> usize {
        let env = frame.obus[idx];
        usize::try_from((env.offset.get() + u64::from(env.size)).checked_sub(frame.frame.payload_offset.get()).unwrap()).unwrap()
    }
    fn multiref_seq<'a>(key: &ParsedIvfFrame<'a>) -> &'a [u8] {
        assert_eq!(key.obus.len(), 3);
        &key.frame.payload[obu_end(key, 0)..obu_end(key, 1)]
    }
    fn assert_state_obu_rejected(before: bool) {
        let (hdr, [key, first, last]) = parse_multiref();
        let seq = multiref_seq(&key);
        let p = if before { [seq, first.frame.payload] } else { [first.frame.payload, seq] }.concat();
        let recs = [(key.frame.pts, key.frame.payload), (first.frame.pts, &p), (last.frame.pts, last.frame.payload)];
        let repacked = repack_multiref(hdr, &recs);
        let opts = DecodeOptions::default();
        assert_eq!(plan_fixture(&repacked, &opts).frame_candidate_count(), 3);
        assert_eq!(unsupported_reason(&decode_frames_from_plan(&repacked, &opts).unwrap_err()), "unexpected_inter_obu_order");
    }
    fn assert_multiref_limit(limits: DecodeLimits, name: DecodeLimitName, actual: u64, max: u64) {
        let err = decode_frames_from_plan(MULTIREF_FIXTURE, &DecodeOptions::new(limits)).unwrap_err();
        let DecodeError::Limit { source } = err else { panic!("expected limit error"); };
        let chk = source.check().unwrap();
        assert_eq!((source.name(), chk.actual(), chk.threshold()), (name, actual, DecodeLimitThreshold::Max(max)));
    }
    fn cdf_ref_state(slots: &[(bool, u32, u32)]) -> ReferenceHeaderState {
        let mut st = ReferenceHeaderState::empty(slots.len());
        for (i, &(is_inter, base_q, oh)) in slots.iter().enumerate() {
            let mut f = RefSlotFacts::minimal(64, 64, oh);
            f.base_q_idx = base_q;
            f.frame_type = if is_inter { FrameType::Inter } else { FrameType::Key };
            (st.slots[i], st.counters[i]) = (RefSlotState::Valid(f), i as u32);
        }
        st
    }
}

test_fns! {
    fn two_frame_inter_fixture_decodes_both_frames_bit_exact() {
        for o in &decode_yuv420(TWO_FRAME_INTER_FIXTURE, 2, 64, 64) { assert_flat_yuv(o.frame(), FLAT_YUV); }
    }
    fn inter_frame_is_a_bit_exact_copy_of_the_key_frame() {
        let f = decode_fixture(TWO_FRAME_INTER_FIXTURE);
        assert_eq!((f[0].frame().y().samples(), packed_uv(f[0].frame())), (f[1].frame().y().samples(), packed_uv(f[1].frame())));
    }
    fn two_frame_inter_fixture_per_frame_hash_is_stable() {
        let h = frame_hashes(&decode_fixture(TWO_FRAME_INTER_FIXTURE));
        assert_eq!(h[0], h[1]);
    }
    fn multi_tile_inter_fixture_enforces_tile_count_limit() {
        let lim = DecodeLimits::default().with_max_tile_count(DecodeLimitThreshold::Max(1));
        let err = decode_frames_from_plan(MULTI_TILE_LR_FIXTURE, &DecodeOptions::new(lim)).unwrap_err();
        let DecodeError::Limit { source } = err else { panic!("expected limit error"); };
        assert_eq!((source.name(), source.actual()), (DecodeLimitName::MaxTileCount, Some(2)));
    }
    fn subpel_fixture_decodes_two_frames() { decode_yuv420(TWO_FRAME_SUBPEL_FIXTURE, 2, 64, 64); }
    fn subpel_inter_frame_differs_from_key_frame() {
        let f = decode_fixture(TWO_FRAME_SUBPEL_FIXTURE);
        assert_ne!(f[0].frame().y().samples(), f[1].frame().y().samples());
    }
    fn subpel_fixture_per_frame_hash_is_stable() { assert_8bit_hashes(TWO_FRAME_SUBPEL_FIXTURE, &[
        "8a6751d4517073bad0bbe71f4b5537df8e8b0bfee85fcd6af1ac2d5878dd59e8",
        "4c2443d95b38cee9a574ba1166a1fe15d6f2b5d20de070001d31db15a661896e",
    ]); }
    fn residual_fixture_decodes_two_frames() { decode_yuv420(TWO_FRAME_RESIDUAL_FIXTURE, 2, 64, 64); }
    fn residual_reconstruction_uses_nonzero_luma_dc_quantizer_delta() {
        let a = decode_after_q(TWO_FRAME_RESIDUAL_FIXTURE, |_| {}).unwrap();
        let b = decode_after_q(TWO_FRAME_RESIDUAL_FIXTURE, |q| q.delta_q_y_dc = 1).unwrap();
        assert_ne!(a.y().samples(), b.y().samples());
    }
    fn skip_one_inter_allows_nonzero_effective_quantizer_deltas() {
        decode_after_q(TWO_FRAME_INTER_FIXTURE, |q| q.delta_q_y_dc = 1).unwrap();
    }
    fn residual_inter_frame_differs_from_key_frame() {
        let f = decode_fixture(TWO_FRAME_RESIDUAL_FIXTURE);
        let (k, i) = (f[0].frame(), f[1].frame());
        assert!(k.y().samples().iter().all(|&s| s == FLAT_YUV.0) && k.y().samples() != i.y().samples());
        let (iu, iv) = packed_uv(i);
        assert_eq!(packed_uv(k), (iu.clone(), iv.clone()));
        assert!(iu.iter().all(|&s| s == FLAT_YUV.1) && iv.iter().all(|&s| s == FLAT_YUV.2));
    }
    fn residual_fixture_per_frame_hash_is_stable() { assert_8bit_hashes(TWO_FRAME_RESIDUAL_FIXTURE, &[
        "ce9c46b1078b9dd593254837ead7dcd6cee8b3ec6cc3c7d34f54fb08df703979",
        "6bc96c12710ebe225b994c8e70e253e7159cd3fe49da61de5ad2558c207e26d8",
    ]); }
    fn nonzero_y_dc_quantizer_delta_fixture_is_bit_exact() {
        let q = parse_inter_core_for_validation(TWO_FRAME_Y_DC_DELTA_FIXTURE).unwrap().1.quantization_params.unwrap();
        assert_eq!((q.delta_q_y_dc, q.delta_q_u_dc, q.delta_q_u_ac, q.delta_q_v_dc, q.delta_q_v_ac), (1, 0, 0, 0, 0));
        let f = decode_fixture(TWO_FRAME_Y_DC_DELTA_FIXTURE);
        assert_eq!(frame_hashes(&f), [
            "ebf2ba02fa61281e66533bc142260d49971a96101442d7df7d099b1d2be3bad5",
            "e73a3b0168597953992650452b153d6d316f649254b2493864fb6d320a3d8f53",
        ]);
        assert_ne!(f[0].frame().y().samples(), f[1].frame().y().samples());
        assert_eq!(packed_uv(f[0].frame()), packed_uv(f[1].frame()));
    }
    fn mvstack_fixture_decodes_two_frames() { decode_yuv420(TWO_FRAME_MVSTACK_FIXTURE, 2, 64, 64); }
    fn mvstack_fixture_per_frame_hash_is_stable() { assert_8bit_hashes(TWO_FRAME_MVSTACK_FIXTURE, &[
        "37d5a851609575dcceec47aa4b53043fa04f36cb483c40925913b8adfd91504f",
        "b39afe593c1046b080efea9c8bf76242dba2a4965a556d7ed31bcf0fca444fc1",
    ]); }
    fn multi_sb_fixture_decodes_two_frames() { decode_yuv420(MULTI_SB_INTER_FIXTURE, 2, 128, 64); }
    fn multi_sb_fixture_per_frame_hash_is_stable() { assert_8bit_hashes(MULTI_SB_INTER_FIXTURE, &[
        "2dc3b82d7f75dd5f400474fbf370a9acc2e631f65e2cc1263d0ec0684b14da15",
        "dc9b4c4aef4e6dc1afa43ed16a93c17dd2fab9c1e61b5ab97dbae863d62a7ebd",
    ]); }
    fn multi_tile_inter_fixture_decodes_bit_exact() { assert_mt_8bit(MULTI_TILE_INTER_FIXTURE, 128, 64, &[
        "2dc3b82d7f75dd5f400474fbf370a9acc2e631f65e2cc1263d0ec0684b14da15",
        "dc9b4c4aef4e6dc1afa43ed16a93c17dd2fab9c1e61b5ab97dbae863d62a7ebd",
    ]); }
    fn multi_tile_lr_fixture_decodes_bit_exact() { assert_mt_8bit(MULTI_TILE_LR_FIXTURE, 768, 256, &[
        "40567c0d82f8c0c50e4ce59fd4630ec6dd1049e4405321992e7c40f9047630b2",
        "5bdc64e0d79ebbfea730882ad0c6f678307c764d91e20fa1902fb8cc8738bffe",
    ]); }
    fn mvorder_fixture_decodes_two_frames() { decode_yuv420(MVORDER_INTER_FIXTURE, 2, 64, 64); }
    fn mvorder_fixture_per_frame_hash_is_stable() { assert_8bit_hashes(MVORDER_INTER_FIXTURE, &[
        "3ddad4a90c482c106f9389ef55bc87beeaf772f4bec2041da4555bbd8deb6142",
        "3c2a8c85c4ba4be4fa82aecbefe92baa1567f2a9c45ea88f8275c21414480ad9",
    ]); }
    fn multiref_fixture_decodes_three_frames_bit_exact() {
        let exp = [FLAT_YUV, (160, 90, 70), (160, 90, 70)];
        for (o, yuv) in decode_yuv420(MULTIREF_FIXTURE, 3, 64, 64).iter().zip(exp) { assert_flat_yuv(o.frame(), yuv); }
    }
    fn multiref_fixture_decodes_repacked_frame_units() {
        let orig = decode_fixture(MULTIREF_FIXTURE);
        let (hdr, [key, first, last]) = parse_multiref();
        assert_eq!(first.obus.len(), 2);
        let tile = &first.frame.payload[obu_end(&first, 0)..];
        let (gi, gk) = ([first.frame.payload, last.frame.payload].concat(), [key.frame.payload, tile].concat());
        let r0 = repack_multiref(hdr, &[(key.frame.pts, key.frame.payload), (first.frame.pts, &gi)]);
        let r1 = repack_multiref(hdr, &[(key.frame.pts, &gk), (last.frame.pts, last.frame.payload)]);
        for repacked in [r0, r1] {
            let got = decode_fixture(&repacked);
            assert_eq!(got.len(), orig.len());
            for (a, e) in got.iter().zip(&orig) {
                let (af, ef) = (a.frame(), e.frame());
                assert_eq!((af.y().samples(), af.u().unwrap().samples(), af.v().unwrap().samples()), (ef.y().samples(), ef.u().unwrap().samples(), ef.v().unwrap().samples()));
            }
        }
    }
    fn multiref_fixture_rejects_when_inter_tile_group_starts_ivf_record() {
        let (hdr, [key, first, last]) = parse_multiref();
        let (delim, tile) = first.frame.payload.split_at(obu_end(&first, 0));
        let tail = [tile, last.frame.payload].concat();
        let repacked = repack_multiref(hdr, &[(key.frame.pts, key.frame.payload), (first.frame.pts, delim), (last.frame.pts, &tail)]);
        assert_eq!(unsupported_reason(&decode_frames_from_plan(&repacked, &DecodeOptions::default()).unwrap_err()), "unexpected_inter_obu_order");
    }
    fn multiref_runtime_rejects_state_obu_before_following_inter_candidate() { assert_state_obu_rejected(true); }
    fn multiref_runtime_rejects_state_obu_after_inter_candidate_before_next_frame() { assert_state_obu_rejected(false); }
    fn multiref_runtime_enforces_cumulative_output_frame_limit() {
        assert_multiref_limit(DecodeLimits::default().with_max_output_frames(DecodeLimitThreshold::Max(2)), DecodeLimitName::MaxOutputFrames, 3, 2);
    }
    fn multiref_runtime_enforces_cumulative_reference_store_byte_limit() {
        assert_multiref_limit(DecodeLimits::default().with_max_reference_store_bytes(DecodeLimitThreshold::Max(12_288)), DecodeLimitName::MaxReferenceStoreBytes, 18_432, 12_288);
    }
    fn multiref_frame2_reads_retained_inter_frame_not_key() {
        let f = decode_fixture(MULTIREF_FIXTURE);
        let (k, i1, i2) = (f[0].frame(), f[1].frame(), f[2].frame());
        assert_eq!((i2.y().samples(), packed_uv(i2)), (i1.y().samples(), packed_uv(i1)));
        assert_ne!(i2.y().samples(), k.y().samples());
    }
    fn multiref_fixture_per_frame_hash_is_stable() { assert_8bit_hashes(MULTIREF_FIXTURE, &[
        "ce9c46b1078b9dd593254837ead7dcd6cee8b3ec6cc3c7d34f54fb08df703979",
        "7dad863f3e72b5785012a4e0497e9eb0eab98281bec147f7fb81240aa5116e1b",
        "7dad863f3e72b5785012a4e0497e9eb0eab98281bec147f7fb81240aa5116e1b",
    ]); }
    fn compound_average_fixture_decodes_three_frames_bit_exact() {
        let f = decode_yuv420(COMPOUND_AVERAGE_FIXTURE, 3, 64, 64);
        let (f0, f1, f2) = (f[0].frame(), f[1].frame(), f[2].frame());
        let chk = |a: &[u8], b: &[u8], c: &[u8]| {
            assert_eq!((a.len(), b.len()), (c.len(), c.len()));
            for ((&x, &y), &z) in a.iter().zip(b).zip(c) { assert_eq!(z, ((u16::from(x) + u16::from(y) + 1) >> 1) as u8); }
        };
        let ((u0, v0), (u1, v1), (u2, v2)) = (packed_uv(f0), packed_uv(f1), packed_uv(f2));
        chk(f0.y().samples(), f1.y().samples(), f2.y().samples());
        chk(&u0, &u1, &u2);
        chk(&v0, &v1, &v2);
        assert!(f2.y().samples() != f0.y().samples() && f2.y().samples() != f1.y().samples());
    }
    fn compound_average_fixture_per_frame_hash_is_stable() { assert_8bit_hashes(COMPOUND_AVERAGE_FIXTURE, &[
        "1a1ba40dd0e16691bef8752aa946e3a56a6c76730e08d9a662cd8844da5855d1",
        "0024c5dc9c6fdd85a3f231bc64f6d6668231dc963fb00d16e841a7f525d0b0d2",
        "c00f8963a73155a6c970e8a025332b0865a728c2b5915ab1ad75051f47a35d9e",
    ]); }
    fn opfl_refine_all_fixture_decodes_eight_frames_bit_exact() {
        let f = decode_yuv420(OPFL_REFINE_ALL_FIXTURE, 8, 64, 64);
        assert_eq!(frame_hashes(&f), [
            "ac6643e7adeb891d3474a24e94643a757f142e4f0a22e30b3c8d6a9d22b9fa1e",
            "c0331ed45cab6459a7cf12b8031782313bc00a23258fcbe56ff4f9b6a30345ea",
            "1ed7b6b97aa3432ad7c0c7038690d2ca3afad49d1f608a28c588039fb396ea68",
            "d04c1bb49fa6eeca21ec80ee80ecc35c21d7bccef31424c570411ad62ed58c5b",
            "ab4dd3757f74f9a9334ecaa80ce6767cee6511b802b10501b18852c4ff5e1bc9",
            "84552d55e0a7556120e4822fcb25e3fa0f10daa384c37749466bbd4716417381",
            "6b08ad26c8a8109a0ed5883aaef81c1a1e09922130c4cb775725322500d8661c",
            "eda392e6f6eff8edb7d11bc629463ef5e44bcfa52d3f6a825fd9c7133857aebc",
        ]);
    }
    fn opfl_refine_all_fixture_rejects_truncated_payload() {
        let t = &OPFL_REFINE_ALL_FIXTURE[..OPFL_REFINE_ALL_FIXTURE.len() - 1];
        assert!(matches!(DecodeContext::plan_bytes(t, DecodeOptions::default()), Err(DecodeError::MalformedSource { .. })));
    }
    fn choose_primary_ref_frame_skips_non_inter_slots() {
        for (is_i, exp) in [(false, 7), (true, 0)] {
            let st = cdf_ref_state(&[(is_i, 70, 0), (false, 0, 0)]);
            assert_eq!(choose_primary(Some(false), Some(8), &[0u32], &st, 70, 1).0, exp);
        }
    }
    fn choose_primary_ref_frame_ranks_two_inter_slots_by_qp_diff() {
        let st = cdf_ref_state(&[(true, 70, 1), (true, 109, 2)]);
        assert_eq!(choose_primary(Some(false), Some(8), &[0u32, 1], &st, 100, 3), (1, 0));
    }
    fn resolve_cdf_load_models_choose_resolution_and_load_decision() {
        use ResolvedCdfLoad as R;
        let load = |primary, blend| R::LoadSlot { primary, blend };
        let (r2, r1): (&[u32], &[u32]) = (&[0, 1], &[0]);
        let st = cdf_ref_state(&[(false, 70, 0), (true, 109, 1)]);
        let ko = cdf_ref_state(&[(false, 70, 0), (false, 109, 1)]);
        let k1 = cdf_ref_state(&[(false, 70, 0)]);
        let t2 = cdf_ref_state(&[(true, 70, 0), (true, 109, 1)]);
        let s1 = cdf_ref_state(&[(true, 70, 0)]);
        for (sig, pri, dis, refs, s, qp, avg, ty, exp) in [
            (false, 8, false, r2, &st, 130, false, 1, load(1, None)),
            (false, 8, false, r1, &ko, 130, false, 1, R::Default),
            (false, 8, true, r2, &st, 130, false, 1, R::Default),
            (true, 1, false, r2, &st, 130, false, 1, load(1, None)),
            (true, 7, false, r2, &st, 130, false, 1, R::Default),
            (true, 0, false, r1, &k1, 130, false, 1, load(0, None)),
            (false, 8, false, r2, &t2, 70, true, 0, load(0, Some(1))),
            (false, 8, false, r2, &st, 70, true, 0, load(1, None)),
            (true, 0, false, r1, &s1, 70, true, 0, load(0, None)),
        ] { assert_eq!(resolve_cdf_load(Some(sig), Some(pri), Some(dis), refs, s, qp, 2, avg, ty), exp); }
        let oor = R::OutOfRangePrimary { index: 6, reference_count: 1 };
        for (dis, is_i) in [(false, true), (true, true), (false, false)] {
            let s = cdf_ref_state(&[(is_i, 70, 0)]);
            assert_eq!(resolve_cdf_load(Some(true), Some(6), Some(dis), r1, &s, 70, 2, false, 1), oor);
        }
    }
    fn effective_quantizer_deltas_include_frame_and_sequence_offsets() {
        let (mut seq, key_core) = fixture_sequence_and_key_core(TWO_FRAME_RESIDUAL_FIXTURE);
        let mut q = key_core.quantization_params.unwrap();
        let deltas = |s: &SequenceHeader, q: &QuantizationParams| {
            let d = super::effective_quantizer_deltas(s, q).unwrap();
            (d.y_dc, d.u_dc, d.v_dc, d.u_ac, d.v_ac)
        };
        let tq = seq.transform_quant_entropy.as_mut().unwrap();
        (tq.equal_ac_dc_q, tq.base_y_dc_delta_q, tq.base_uv_dc_delta_q, tq.base_uv_ac_delta_q) = (false, 23, 23, 23);
        (q.delta_q_y_dc, q.delta_q_u_dc, q.delta_q_u_ac, q.delta_q_v_dc, q.delta_q_v_ac) = (0, 0, 0, 0, 0);
        assert_eq!(deltas(&seq, &q), (0, 0, 0, 0, 0));
        q.delta_q_y_dc = 1;
        assert_eq!(deltas(&seq, &q).0, 1);
        q.delta_q_y_dc = 0;
        seq.transform_quant_entropy.as_mut().unwrap().base_uv_ac_delta_q = 24;
        let d1 = deltas(&seq, &q);
        assert_eq!((d1.3, d1.4), (1, 1));
        (q.delta_q_u_ac, q.delta_q_v_ac) = (-1, -1);
        assert_eq!(deltas(&seq, &q), (0, 0, 0, 0, 0));
        seq.general.chroma_format_idc = ChromaFormatIdc::Monochrome;
        (q.delta_q_u_dc, q.delta_q_v_dc, q.delta_q_u_ac, q.delta_q_v_ac) = (5, -7, 11, -13);
        assert_eq!(deltas(&seq, &q), (0, 0, 0, 0, 0));
        seq.transform_quant_entropy = None;
        let err = super::frame_walk::required_inter_quantizer_deltas(&seq, &q).unwrap_err();
        assert!(matches!(err, DecodeError::HeaderState { source: DecodeHeaderStateError::MissingSequenceTransformQuantEntropy }));
    }
    fn ten_bit_and_avm_bit_exact_inter_fixtures() {
        let cases: &[(&[u8], &[&str])] = &[
            (vec_bytes!("syn-2frame-inter-64x64-10bit.ivf"), &["973eb3fc4b112c865f939dc1339824ca0b2a1522ca2b5ec70311afb459436e2d", "071c44ed4bf3bce19d530834f741bc852b9eff5163c1f3012ea94ad1f5a890c5"]),
            (vec_bytes!("syn-2frame-deblock-inter-32x32-10bit-q100.ivf"), &["9978e070c5ec6d67a4338ce86cfac42b4a5e833f9502a91da6bd3f3c3220239c", "6232ef9d0a3a82875a7d48341029b3cbc0ba03fe452f758851203bd00004208b"]),
            (vec_bytes!("syn-2frame-cdef-inter-64x32-10bit-q120.ivf"), &["a3b6f98ab490ab31d2febd7d238d543ff3826f2ff6ef53c167d17bfb66bfb254", "55f282e51d2df475fa845926b4328dbf0061e811ec283417be375a6d43860ec3"]),
            (vec_bytes!("syn-2frame-ccso-inter-32x32-10bit-q100.ivf"), &["95399be9043a0fd3fb501d4708303825d82c189ba5e0b8eed4f41f3f005b3137", "0ffefc28c772da1b372dafdeff9bce414449a20f36e170ec24fffbefd5780cd3"]),
            (vec_bytes!("syn-3frame-simple-interintra-64x32-10bit.ivf"), &["73df53de5404c338dd1318408350d0975316c28927bcdf7036d5efd442eb2d51", "2981a14f81c61f8cca02eceefd096fba83c406b5196224007cf8681620d9bab3", "8f0c833c194e738ab2b07654bc75fb38189bfc4b1e13e90ff6d266fcaf45e110"]),
            (vec_bytes!("syn-2frame-sameref-compound-64x32-10bit-q150.ivf"), &["0f86a97c44d252fe35ffff48a3604ab7a8fb6af6de9b53309b917c1192b39311", "9aed01f7117b8ca011ee4a3a5bd128c8ba23c00a575a344fd53cb6d324093b42"]),
            (vec_bytes!("syn-2frame-ccso-reuse-inter-64x64-10bit.ivf"), &["835ba046166243042ec013a41600f81468511237a3122a0bddaa9536f9b697da", "092e512e99679ab8238e4aad63635146d339bc63c9a59a17a26b2afb924a6dfc"]),
            (vec_bytes!("syn-2frame-txsplit-intra-inter-64x64-10bit-q100.ivf"), &["49dcc6ac122a807aa0412154b398485b5afb8b745af91871a69c66378700fae5", "708439b34b7954f9196fe7d26f87770d29492f49797ed65ffcb74bf937911856"]),
        ];
        for &(fixture, hashes) in cases { assert_eq!(ten_bit_hashes(&decode_fixture(fixture)), hashes); }
        assert_8bit_hashes(vec_bytes!("syn-grid-inter-128x128-q80.ivf"), &[
            "5619e639914803867ca0bdeb12bff97e808788607f992c661a7bcfc0bea4911a",
            "f23ded7e9197d7c9b0a2fdc5cdc649c079cd1fb8a1c79e913b72fb74f0c502db",
        ]);
        let intrabc = vec_bytes!("syn-mono-intrabc-morph-128x128-q100.ivf");
        assert_eq!(fixture_sequence_and_key_core(intrabc).1.intrabc.unwrap().allow_global_intrabc, Some(true));
        let ibc_hash = ["5e6a9eac61011e29f965e53a7fb8f2e8278bae53c1370772ea96344cf8e56dea"];
        for t in [1, 2, 3, 4, 8, 10] { assert_eq!(frame_hashes(&decode_fixture_on_threads(intrabc, t)), ibc_hash); }
        let (hdr, [key, first, last]) = parse_multiref();
        let opts = DecodeOptions::default();
        let base = [(key.frame.pts, key.frame.payload), (first.frame.pts, first.frame.payload), (last.frame.pts, last.frame.payload), (3, last.frame.payload)];
        let with_tail = [base[0], base[1], base[2], base[3], (4, multiref_seq(&key))];
        for recs in [base.as_slice(), with_tail.as_slice()] {
            let repacked = repack_multiref(hdr, recs);
            assert_eq!(plan_fixture(&repacked, &opts).frame_candidate_count(), 4);
            decode_frames_from_plan(&repacked, &opts).unwrap();
        }
    }
    fn inter_helpers_residuals_tools_tip_and_contexts() {
        let alloc_err = inter_allocation!("test inter allocation");
        assert!(matches!(alloc_err, DecodeError::Reconstruction { source: ReconError::WorkspaceAllocationFailed { plane: PlaneId::Y, context: "test inter allocation" } }));

        let handle = || MotionFieldHandle::settled(TemporalMotionField::new(2, 2).unwrap());
        let (zero, last) = (handle(), handle());
        let mut r = super::InterReferenceState::<u8>::empty().unwrap();
        r.ref_motion_fields = RefSlots::from_iter_checked(core::iter::repeat_n(None, ReferenceSlot::MAX_SLOTS)).unwrap();
        (r.ref_motion_fields[0], r.ref_motion_fields[15]) = (Some(zero.clone()), Some(last.clone()));
        let ptr = |item: &MotionFieldHandle| std::sync::Arc::as_ptr(item.field().unwrap());
        assert!(r.motion_dependencies(&[15, 15, 0, 15]).iter().flatten().map(ptr).eq([ptr(&last), ptr(&zero)]));
        assert!(r.motion_dependencies(&[1]).is_empty() && r.motion_dependencies(&[16, u32::MAX]).is_empty());
        for f in &mut r.ref_motion_fields { *f = Some(handle()); }
        let all = r.motion_dependencies(&(0..16).chain(0..16).collect::<Vec<_>>());
        assert_eq!(all.len(), ReferenceSlot::MAX_SLOTS);
        assert!(all.iter().flatten().map(ptr).eq(r.ref_motion_fields.iter().flatten().map(ptr)));
        r.ref_motion_fields.truncate(8);
        assert!(r.motion_dependencies(&[15]).is_empty());

        let rblk = |plane, tx_size, cctx_pair_delta, coeffs| super::InterResidualBlock { plane, x: 0, y: 0, tx_size, cctx_pair_delta, coeffs };
        let mut ws = crate::pipeline::reconstruct::new_general_intra_workspace::<u8>(16, 16, BitDepth::Eight, PixelFormat::Yuv420).unwrap();
        let (rect, pred) = (PlaneRect::new(0, 0, 8, 4).unwrap(), vec![128; 32]);
        for p in [PlaneId::U, PlaneId::V] { ws.write_rect_with(crate::test_support::test_backend(), p, rect, &pred, 8).unwrap(); }
        let mut uq = vec![0; 32];
        (uq[0], uq[1]) = (-1, 1);
        let mut uc = luma_coeff_block(&uq, 3, Some(5));
        uc.plane_tx_type = 6;
        let vc = all_zero_inter_coeff_block();
        let want = reconstruct_general_intra_chroma_cctx_pair_with_predictions(uc.view(&uq), &pred, vc.view(&[]), &pred, 101, 3, 2, 5, true, BitDepth::Eight).unwrap();
        let rblks = [rblk(PlaneId::U, 6, 2, uc), rblk(PlaneId::Y, 0, 0, all_zero_inter_coeff_block()), rblk(PlaneId::V, 6, -2, vc)];
        crate::test_support::with_auto_backend!(b => super::add_inter_residual_to_workspace(b, &mut CurrentFrameSurface::Frame(&mut ws), &super::InterResidual { block_range: 0..3 }, &rblks, &uq, 101, false, true, BitDepth::Eight)).unwrap();
        assert_eq!((read_rect(&ws, PlaneId::U, rect), read_rect(&ws, PlaneId::V, rect)), want);

        let mut ws10 = crate::pipeline::reconstruct::new_general_intra_workspace::<u16>(16, 16, BitDepth::Ten, PixelFormat::Yuv420).unwrap();
        let rect16 = PlaneRect::new(0, 0, 16, 16).unwrap();
        ws10.write_rect_with(crate::test_support::test_backend(), PlaneId::Y, rect16, &[84; 256], 16).unwrap();
        let mut q10 = vec![0; 256];
        for (i, v) in [(0, 63), (1, -2), (2, -16), (3, 2), (4, -1), (16, -23), (17, -1), (18, 1), (32, -2), (34, 1), (35, 1), (48, -4), (49, 1), (50, 1), (64, 1), (80, 1), (96, 1)] { q10[i] = v; }
        let mut c10 = luma_coeff_block(&q10, 22, None);
        c10.plane_tx_type = 1;
        let b10 = [rblk(PlaneId::Y, 2, 0, c10)];
        crate::test_support::with_auto_backend!(b => super::add_inter_residual_to_workspace(b, &mut CurrentFrameSurface::Frame(&mut ws10), &super::InterResidual { block_range: 0..1 }, &b10, &q10, 150, false, false, BitDepth::Ten)).unwrap();
        assert_eq!(ws10.rect_rows(PlaneId::Y, rect16).unwrap().next().unwrap(), [81, 80, 78, 77, 75, 75, 75, 76, 78, 80, 81, 81, 79, 76, 74, 72]);

        let (mut seq, mut core, off) = parse_inter_core_for_validation(TWO_FRAME_INTER_FIXTURE).unwrap();
        seq.inter.as_mut().unwrap().enable_tip = true;
        core.inter.as_mut().unwrap().tip_frame_mode = Some(TipFrameMode::AsRef);
        core.quantization_params.as_mut().unwrap().base_q_idx = 0;
        let ll = core.lossless_info.as_mut().unwrap();
        ll.lossless_array.fill(true);
        (ll.coded_lossless, ll.has_lossless_segment, ll.allow_tcq, ll.allow_parity_hiding) = (true, true, false, false);
        super::validate_inter_frame_core(&core, &seq).unwrap();
        let gdf = core.gdf_params.as_mut().unwrap();
        (gdf.gdf_frame_enable, gdf.gdf_per_block, gdf.gdf_pic_qc_idx, gdf.gdf_pic_scale_idx) = (true, Some(false), Some(0), Some(0));
        super::validate_inter_frame_core(&core, &seq).unwrap();
        let dq = core.delta_q_params.as_mut().unwrap();
        (dq.delta_q_present, dq.delta_q_res) = (true, 2);
        super::validate_inter_frame_core(&core, &seq).unwrap();
        core.delta_q_params = None;
        let err = super::validate_inter_frame_core(&core, &seq).unwrap_err();
        assert!(matches!(err, DecodeError::HeaderState { source: DecodeHeaderStateError::IncompleteInterFrameTools }));

        for (w, h, ok) in [(1, 1, false), (1, 2, false), (2, 1, false), (1, 4, true), (4, 1, true), (2, 2, true), (16, 16, true)] {
            assert_eq!(super::block::is_comp_ref_allowed(w, h), ok);
        }
        for (mode, dis, exp) in [(None, false, true), (Some(TipFrameMode::AsRef), false, true), (Some(TipFrameMode::AsOutput), false, false), (None, true, false), (Some(TipFrameMode::AsRef), true, false)] {
            assert_eq!(super::cdf_blending_enabled(true, mode, dis), exp);
        }

        let (_, mut tc, _) = parse_inter_core_for_validation(TWO_FRAME_INTER_FIXTURE).unwrap();
        (tc.status, tc.frame_is_intra) = (FrameHeaderParseStatus::InterHeaderComplete, Some(false));
        tc.inter.as_mut().unwrap().tip_frame_mode = Some(TipFrameMode::AsOutput);
        for ty in [splot_core::types::ObuType::LeadingTip, splot_core::types::ObuType::RegularTip] {
            tc.obu_type = ty;
            super::validate_tip_output_frame_core(&tc).unwrap();
        }
        seq.inter.as_mut().unwrap().enable_tip_explicit_qp = false;
        (tc.order_hint_lsb, tc.order_hint, tc.quantization_params) = (Some(10), Some(10), None);
        tc.inter.as_mut().unwrap().ref_frame_idx = [0, 1, 2, 3].into_iter().collect();
        let mut r_tip = super::InterReferenceState::<u8>::empty().unwrap();
        r_tip.header_state = ReferenceHeaderState::empty(4);
        for (i, (oh, q, d)) in [(6, 50, [20, 20]), (9, 101, [-3, -5]), (12, 104, [4, -2]), (15, 200, [40, 40])].into_iter().enumerate() {
            let mut f = RefSlotFacts::minimal(64, 64, oh);
            (f.frame_type, f.base_q_idx, f.delta_q_u_ac, f.delta_q_v_ac) = (FrameType::Inter, q, d[0], d[1]);
            r_tip.header_state.slots[i] = RefSlotState::Valid(f);
        }
        super::infer_tip_output_quantization(&mut tc, &seq, &r_tip, off, None).unwrap();
        assert_eq!(tc.quantization_params, Some(QuantizationParams::inferred_tip(103, 1, -3)));

        let (ord, cur) = (CompoundOrderHint::Value, i64::from(i32::MAX) + 100);
        for (a, b, c, exp) in [
            (ord(10), ord(10), ord(10), 0), (ord(9), ord(9), ord(10), 1), (ord(11), ord(11), ord(10), 1),
            (ord(9), ord(11), ord(10), 0), (ord(9), ord(12), ord(10), 1),
            (CompoundOrderHint::Restricted, ord(0), ord(127), 1), (ord(cur - 1), ord(cur - 2), ord(cur), 1),
        ] { assert_eq!(compound_is_joint_context_from_order_hints(a, b, c), exp); }
        assert_eq!((interp_filter_no_neighbour_ctx(false), interp_filter_no_neighbour_ctx(true)), (3, 7));
        assert!(tip_allowed_for_block_indices(false, false, false, BLOCK_8X8, BLOCK_8X8, 2, 2));
        for (s, m, i, cb, w) in [(true, false, false, BLOCK_8X8, 2), (false, true, false, BLOCK_8X8, 2), (false, false, true, BLOCK_8X8, 2), (false, false, false, BLOCK_8X8 + 1, 2), (false, false, false, BLOCK_8X8, 1)] {
            assert!(!tip_allowed_for_block_indices(s, m, i, BLOCK_8X8, cb, w, 2));
        }
        for (r, c, exp) in [(8, 16, (false, false)), (9, 16, (true, false)), (8, 17, (false, true)), (9, 17, (true, true))] {
            assert_eq!(tile_neighbour_availability(r, c, 8, 16), exp);
        }
    }
}
