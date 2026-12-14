// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::input::{
    EnvelopeField, FrameCandidateTileMalformed as M, FrameCandidateTileUnsupportedReason as U,
};
use super::*;
use crate::{DecodeContext, DecodeLimitThreshold, DecodeOptions, DecodeRuntimeConfig};
use FrameCandidateTileBoundaryError as E;
use splot_core::annexb::{ObuEnvelope, parse_annex_b_obus};
use splot_core::bitio::BitReader;
use splot_core::headers::frame::{FrameHeaderCore, FrameHeaderParseInput, parse_frame_header_core};
use splot_core::headers::sequence::{SequenceHeader, parse_sequence_header};
use splot_core::ivf::{IvfHeader, write_ivf_frame, write_ivf_header};
use splot_core::stream::{ParsedBitstream, parse_bitstream_partial};
use splot_core::types::{EmbeddedLayerId, ObuType, TemporalLayerId};
use splot_parallel::ThreadCount;

const COL1: &[u32] = &[0, 16];
const COL2: &[u32] = &[0, 16, 32];
const ROW1: &[u32] = &[0, 8];

macro_rules! eqs { ($($a:expr => $b:expr);* $(;)?) => { $(assert_eq!($a, $b);)* }; }
macro_rules! ok { ($($c:expr);* $(;)?) => { $(assert!($c);)* }; }

type Fixture = (
    &'static [u8],
    ObuEnvelope<'static>,
    SequenceHeader,
    FrameHeaderCore,
);
type PlanRes<'a> = Result<DecodeTilePayloadPlan<'a>, E>;

fn tg_obu(payload: &[u8]) -> Vec<u8> {
    let mut b = vec![u8::try_from(payload.len() + 1).unwrap(), 0x10];
    b.extend_from_slice(payload);
    b[2] |= 0x80;
    b
}
fn aenv(bytes: &[u8]) -> ObuEnvelope<'_> {
    parse_annex_b_obus(bytes)
        .unwrap()
        .into_iter()
        .next()
        .unwrap()
}
fn facts(
    obu: ObuType,
    (intra, bridge, no_cdf): (bool, bool, bool),
    cols: u32,
    cs: &'static [u32],
    tsz: Option<u32>,
) -> FrameCandidateTileFacts<'static> {
    FrameCandidateTileFacts::new_for_test(obu, intra, bridge, cols, 1, cs, ROW1, tsz, 0, 42, no_cdf)
}
fn derive<'a>(
    bytes: &'a [u8],
    env: ObuEnvelope<'a>,
    pos: TileGroupPositionFacts,
    f: FrameCandidateTileFacts<'_>,
    lim: DecodeLimits,
) -> PlanRes<'a> {
    let sp = DecodeContext::plan_bytes(bytes, DecodeOptions::default()).unwrap();
    let cand = sp.frame_candidates_all().next().unwrap();
    let cdf = FrameCandidateCdfFacts::new(false, false);
    let i = FrameCandidateTileBoundaryInput::new(cand, bytes.into(), env, pos, f, cdf, lim);
    plan_derived_tile_payload_boundary(&i)
}
fn der_u<'a>(b: &'a [u8], f: FrameCandidateTileFacts<'_>) -> PlanRes<'a> {
    let pos = TileGroupPositionFacts::new(true, true);
    derive(b, aenv(b), pos, f, DecodeLimits::unlimited())
}
fn fh_inp(first: bool, seq: Option<&SequenceHeader>) -> FrameHeaderParseInput<'_> {
    FrameHeaderParseInput {
        obu_type: ObuType::ClosedLoopKey,
        obu_mlayer_id: EmbeddedLayerId::BASE,
        obu_tlayer_id: TemporalLayerId::BASE,
        first_picture_in_tu: first,
        active_sequence: seq,
        mfh_record: None,
        reference_state: None,
    }
}
fn parsed_fixture() -> Fixture {
    const BYTES: &[u8] = include_bytes!("../../../../../tests/fixtures/frame-header-core.av2");
    let envs = parse_annex_b_obus(BYTES).unwrap();
    let mut sr = BitReader::new(envs[1].payload, envs[1].payload_offset());
    let seq = parse_sequence_header(&mut sr).unwrap();
    let mut fr = BitReader::new(envs[2].payload, envs[2].payload_offset());
    assert_eq!(fr.read_bit().unwrap(), 1);
    let core = parse_frame_header_core(&mut fr, &fh_inp(false, Some(&seq))).unwrap();
    (BYTES, envs[2], seq, core)
}

#[test]
fn derived_boundary_single_multi_ivf_parser_facts_and_determinism() {
    let base_f = |nc| facts(ObuType::ClosedLoopKey, (true, false, nc), 1, COL1, None);
    let (pos, bytes) = (
        TileGroupPositionFacts::new(true, true),
        tg_obu(&[0, 0x80, 0]),
    );
    let plan = der_u(&bytes, base_f(false)).unwrap();
    let u = &plan.work_units()[0];
    eqs! {
        (plan.work_units().len(), plan.resolved_tile_bytes(u), plan.reaches_last_tile_group()) => (1, Some(&[0x80, 0][..]), true);
        (u.tile_byte_span(), u.mi_row_range(), u.mi_col_range(), u.cdf().update_mode()) => (ByteSpan::new(ByteOffset::new(3), 2), 0..8, 0..16, CdfUpdateMode::Enabled);
        der_u(&bytes, base_f(true)).unwrap().work_units()[0].cdf().update_mode() => CdfUpdateMode::Disabled;
    }
    for obu in [ObuType::RegularTileGroup, ObuType::LeadingTileGroup] {
        let mut b = tg_obu(&[0, 0x80, 0]);
        b[1] = obu.raw() << 2;
        eqs! { der_u(&b, facts(obu, (true, false, false), 1, COL1, None)).unwrap().work_units().len() => 1; }
    }
    let mb = tg_obu(&[0, 0, 0, 0x80, 0]);
    let mf = facts(
        ObuType::ClosedLoopKey,
        (true, false, false),
        2,
        COL2,
        Some(1),
    );
    let mp = der_u(&mb, mf).unwrap();
    assert_eq!(mp.work_units().len(), 2);
    for (i, cols, off, b, copy) in [
        (0, 0..16, 5, &[0x80][..], true),
        (1, 16..32, 6, &[0], false),
    ] {
        let wu = &mp.work_units()[i];
        eqs! {
            (wu.tile_num(), wu.mi_col_range(), mp.resolved_tile_bytes(wu)) => (i as u32, cols, Some(b));
            (wu.tile_byte_span(), wu.cdf().save_policy().copy_cdf) => (ByteSpan::new(ByteOffset::new(off), 1), copy);
        }
    }
    let mut ivf = Vec::new();
    let hdr = IvfHeader::new(*b"AV02", 16, 16, 24, 1, 1);
    write_ivf_header(&mut ivf, &hdr).unwrap();
    write_ivf_frame(&mut ivf, 0, &bytes).unwrap();
    let ParsedBitstream::Ivf(parsed) = parse_bitstream_partial(&ivf) else {
        unreachable!("ivf")
    };
    let ip = derive(
        &ivf,
        parsed.frames[0].obus[0],
        pos,
        base_f(false),
        DecodeLimits::unlimited(),
    )
    .unwrap();
    eqs! { (ip.work_units()[0].tile_byte_span(), ip.resolved_tile_bytes(&ip.work_units()[0])) => (ByteSpan::new(ByteOffset::new(47), 2), Some(&[0x80, 0][..])); }
    let (fx_b, fx_e, seq, core) = parsed_fixture();
    let tq = seq.transform_quant_entropy.as_ref().unwrap();
    let fc = FrameCandidateTileFacts::from_frame_core(&core, tq, TileFactsKind::Intra).unwrap();
    let fp = derive(fx_b, fx_e, pos, fc, DecodeLimits::unlimited()).unwrap();
    let cf = fp.work_units()[0].coeff_frame_facts();
    let (ll, tail) = (core.lossless_info.unwrap(), core.intra_tail.unwrap());
    let q = core.quantization_params.unwrap();
    eqs! {
        (core.disable_cdf_update, fp.work_units().len(), fp.work_units()[0].cdf().update_mode()) => (Some(false), 1, CdfUpdateMode::Enabled);
        (cf.enable_fsc, cf.enable_intra_ist, cf.enable_inter_ist, cf.enable_chroma_dctonly, cf.enable_cctx, cf.reduced_tx_part_set()) => (tq.enable_fsc, tq.enable_intra_ist, tq.enable_inter_ist, tq.enable_chroma_dctonly, tq.enable_cctx, tq.reduced_tx_part_set);
        (cf.reduced_tx_set, cf.base_q_idx, cf.allow_tcq, cf.allow_parity_hiding, cf.lossless_for_segment(0)) => (usize::from(tail.reduced_tx_set), q.base_q_idx, ll.allow_tcq, ll.allow_parity_hiding, Some(ll.lossless_array[0]));
    }
    let rts = [
        DecodeRuntimeConfig::default(),
        DecodeRuntimeConfig::new(ThreadCount::from(1)),
        DecodeRuntimeConfig::new(ThreadCount::from(3)),
    ];
    let ps = rts.map(|_| der_u(&bytes, base_f(false)).unwrap());
    ok! { ps[0] == ps[1] && ps[1] == ps[2]; }
}

#[test]
fn derived_boundary_rejections_limits_and_bru_gating() {
    let base_f = facts(ObuType::ClosedLoopKey, (true, false, false), 1, COL1, None);
    let (pos, bytes) = (
        TileGroupPositionFacts::new(true, true),
        tg_obu(&[0, 0x80, 0]),
    );
    let (max, u) = (DecodeLimitThreshold::Max, DecodeLimits::unlimited);
    let mut bad_env = aenv(&bytes);
    bad_env.size = bad_env.size.saturating_add(1);
    let forged = tg_obu(&[0, 0x80, 0]);
    ok! {
        matches!(derive(&bytes, bad_env, pos, base_f, u()), Err(E::Malformed(M::CandidateEnvelopeMismatch { field: EnvelopeField::Size })));
        matches!(derive(&bytes, aenv(&forged), pos, base_f, u()), Err(E::Malformed(M::CandidateEnvelopeMismatch { field: EnvelopeField::PayloadSource })));
    }
    let (_, _, seq, mut core) = parsed_fixture();
    let tq = seq.transform_quant_entropy.unwrap();
    let mut r0 = BitReader::new(&[0xA0], ByteOffset::new(0));
    let act = parse_frame_header_core(&mut r0, &fh_inp(true, None)).unwrap();
    ok! { matches!(FrameCandidateTileFacts::from_frame_core(&act, &tq, TileFactsKind::Intra), Err(E::Unsupported { reason: U::IncompleteFrameHeader })); }
    core.status = splot_core::headers::frame::FrameHeaderParseStatus::InterHeaderComplete;
    core.frame_is_intra = Some(false);
    let mut inter = splot_core::headers::frame::InterControl::default();
    inter.use_bru = Some(true);
    let is_bru = |c: &FrameHeaderCore| {
        let r = FrameCandidateTileFacts::from_frame_core(c, &tq, TileFactsKind::Inter);
        matches!(
            r,
            Err(E::Unsupported {
                reason: U::BackwardReferenceUpdate
            })
        )
    };
    for inactive in [None, Some(true)] {
        inter.bru_inactive = inactive;
        core.inter = Some(inter.clone());
        assert!(is_bru(&core));
    }
    inter.bru_inactive = Some(false);
    core.inter = Some(inter);
    core.gdf_params.as_mut().unwrap().gdf_frame_enable = true;
    assert!(!is_bru(&core));
    core.gdf_params.as_mut().unwrap().gdf_frame_enable = false;
    core.allow_intrabc = Some(true);
    assert!(!is_bru(&core));
    core.allow_intrabc = Some(false);
    core.lr_params.as_mut().unwrap().uses_lr = true;
    assert!(!is_bru(&core));
    let bad_tg = tg_obu(&[0, 0x40, 0]);
    let mf = facts(
        ObuType::ClosedLoopKey,
        (true, false, false),
        2,
        COL2,
        Some(1),
    );
    ok! {
        matches!(der_u(&bytes, base_f.with_tile_group_structure_start_bits(25)), Err(E::Malformed(M::TileGroupStructureIncomplete)));
        matches!(der_u(&bad_tg, base_f.with_tile_group_structure_start_bits(9)), Err(E::Malformed(M::TileGroupStructureInvalid)));
        matches!(derive(&bytes, aenv(&bytes), pos, base_f, u().with_max_tile_count(max(0))), Err(E::Limit(l)) if l.name() == DecodeLimitName::MaxTileCount && l.actual() == Some(1));
        matches!(derive(&bytes, aenv(&bytes), pos, mf, u().with_max_tile_count(max(1))), Err(E::Limit(l)) if l.name() == DecodeLimitName::MaxTileCount && l.actual() == Some(2));
        matches!(derive(&bytes, aenv(&bytes), pos, base_f, u().with_max_tile_payload_bytes(max(1))), Err(E::Boundary(TilePayloadBoundaryError::Limit(l))) if l.name() == DecodeLimitName::MaxTilePayloadBytes && l.actual() == Some(2));
    }
    for (first, last) in [(false, true), (true, false)] {
        let p = TileGroupPositionFacts::new(first, last);
        let r = derive(&bytes, aenv(&bytes), p, base_f, u());
        ok! { matches!(r, Err(E::Malformed(M::TileGroupPositionMismatch { is_first, is_last, tg_start: 0, tg_end: 0, num_tiles: 1 })) if (is_first, is_last) == (first, last)); }
    }
    for flags in [(false, false, false), (true, true, false)] {
        let f = facts(ObuType::ClosedLoopKey, flags, 1, COL1, None);
        ok! { matches!(der_u(&bytes, f), Err(E::Unsupported { reason: U::CandidateNotFrame })); }
    }
}
