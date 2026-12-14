// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::input::{
    EnvelopeField, FrameCandidateTileMalformed, FrameCandidateTileUnsupportedReason,
};
use super::*;
use crate::{DecodeContext, DecodeLimitThreshold, DecodeOptions, DecodeRuntimeConfig};
use splot_core::annexb::{ObuEnvelope, parse_annex_b_obus};
use splot_core::bitio::BitReader;
use splot_core::headers::frame::{FrameHeaderCore, FrameHeaderParseInput, parse_frame_header_core};
use splot_core::headers::sequence::{SequenceHeader, parse_sequence_header};
use splot_core::ivf::{IvfHeader, write_ivf_frame, write_ivf_header};
use splot_core::stream::{ParsedBitstream, parse_bitstream_partial};
use splot_core::types::ObuType;
use splot_parallel::ThreadCount;

const COL1: &[u32] = &[0, 16];
const COL2: &[u32] = &[0, 16, 32];
const ROW1: &[u32] = &[0, 8];

fn tg_obu(payload: &[u8]) -> Vec<u8> {
    let mut b = vec![u8::try_from(payload.len() + 1).unwrap(), 0x10];
    let mut p = payload.to_vec();
    p[0] |= 0x80;
    b.extend_from_slice(&p);
    b
}

fn annex_env(bytes: &[u8]) -> ObuEnvelope<'_> {
    parse_annex_b_obus(bytes)
        .unwrap()
        .into_iter()
        .next()
        .unwrap()
}

fn facts(
    obu: ObuType,
    intra: bool,
    bridge: bool,
    cols: u32,
    cs: &'static [u32],
    tsz: Option<u32>,
    no_cdf: bool,
) -> FrameCandidateTileFacts<'static> {
    FrameCandidateTileFacts::new_for_test(obu, intra, bridge, cols, 1, cs, ROW1, tsz, 0, 42, no_cdf)
}

fn derive<'a>(
    bytes: &'a [u8],
    env: ObuEnvelope<'a>,
    pos: TileGroupPositionFacts,
    f: FrameCandidateTileFacts<'_>,
    lim: DecodeLimits,
) -> Result<DecodeTilePayloadPlan<'a>, FrameCandidateTileBoundaryError> {
    let sp = DecodeContext::plan_bytes(bytes, DecodeOptions::default()).unwrap();
    plan_derived_tile_payload_boundary(&FrameCandidateTileBoundaryInput::new(
        sp.frame_candidates_all().next().unwrap(),
        bytes.into(),
        env,
        pos,
        f,
        FrameCandidateCdfFacts::new(false, false),
        lim,
    ))
}

fn parsed_fixture() -> (
    &'static [u8],
    ObuEnvelope<'static>,
    SequenceHeader,
    FrameHeaderCore,
) {
    let bytes: &'static [u8] =
        include_bytes!("../../../../../tests/fixtures/frame-header-core.av2");
    let envs = parse_annex_b_obus(bytes).unwrap();
    let seq = parse_sequence_header(&mut BitReader::new(
        envs[1].payload,
        envs[1].payload_offset(),
    ))
    .unwrap();
    let mut fr = BitReader::new(envs[2].payload, envs[2].payload_offset());
    assert_eq!(fr.read_bit().unwrap(), 1);
    let core = parse_frame_header_core(
        &mut fr,
        &FrameHeaderParseInput {
            obu_type: ObuType::ClosedLoopKey,
            obu_mlayer_id: splot_core::types::EmbeddedLayerId::BASE,
            obu_tlayer_id: splot_core::types::TemporalLayerId::BASE,
            first_picture_in_tu: false,
            active_sequence: Some(&seq),
            mfh_record: None,
            reference_state: None,
        },
    )
    .unwrap();
    (bytes, envs[2], seq, core)
}

#[test]
fn derived_boundary_single_multi_ivf_parser_facts_and_determinism() {
    let base_f = |no_cdf| facts(ObuType::ClosedLoopKey, true, false, 1, COL1, None, no_cdf);
    let pos = TileGroupPositionFacts::new(true, true);
    let bytes = tg_obu(&[0x00, 0x80, 0x00]);
    let plan = derive(
        &bytes,
        annex_env(&bytes),
        pos,
        base_f(false),
        DecodeLimits::unlimited(),
    )
    .unwrap();
    let u = &plan.work_units()[0];
    assert_eq!(
        (
            plan.work_units().len(),
            plan.resolved_tile_bytes(u),
            u.tile_byte_span(),
            u.mi_row_range(),
            u.mi_col_range(),
            u.cdf().update_mode(),
            plan.reaches_last_tile_group()
        ),
        (
            1,
            Some(&[0x80, 0x00][..]),
            ByteSpan::new(ByteOffset::new(3), 2),
            0..8,
            0..16,
            CdfUpdateMode::Enabled,
            true
        )
    );
    assert_eq!(
        derive(
            &bytes,
            annex_env(&bytes),
            pos,
            base_f(true),
            DecodeLimits::unlimited()
        )
        .unwrap()
        .work_units()[0]
            .cdf()
            .update_mode(),
        CdfUpdateMode::Disabled
    );

    for obu in [ObuType::RegularTileGroup, ObuType::LeadingTileGroup] {
        let mut b = tg_obu(&[0x00, 0x80, 0x00]);
        b[1] = obu.raw() << 2;
        assert_eq!(
            derive(
                &b,
                annex_env(&b),
                pos,
                facts(obu, true, false, 1, COL1, None, false),
                DecodeLimits::unlimited()
            )
            .unwrap()
            .work_units()
            .len(),
            1
        );
    }

    let mb = tg_obu(&[0x00, 0x00, 0x00, 0x80, 0x00]);
    let mp = derive(
        &mb,
        annex_env(&mb),
        pos,
        facts(ObuType::ClosedLoopKey, true, false, 2, COL2, Some(1), false),
        DecodeLimits::unlimited(),
    )
    .unwrap();
    let (u0, u1) = (&mp.work_units()[0], &mp.work_units()[1]);
    assert_eq!(
        (
            mp.work_units().len(),
            u0.mi_col_range(),
            u0.tile_byte_span(),
            mp.resolved_tile_bytes(u0),
            u0.cdf().save_policy().copy_cdf
        ),
        (
            2,
            0..16,
            ByteSpan::new(ByteOffset::new(5), 1),
            Some(&[0x80][..]),
            true
        )
    );
    assert_eq!(
        (
            u1.tile_num(),
            u1.mi_col_range(),
            u1.tile_byte_span(),
            mp.resolved_tile_bytes(u1),
            u1.cdf().save_policy().copy_cdf
        ),
        (
            1,
            16..32,
            ByteSpan::new(ByteOffset::new(6), 1),
            Some(&[0x00][..]),
            false
        )
    );

    let mut ivf = Vec::new();
    write_ivf_header(&mut ivf, &IvfHeader::new(*b"AV02", 16, 16, 24, 1, 1)).unwrap();
    write_ivf_frame(&mut ivf, 0, &bytes).unwrap();
    let ParsedBitstream::Ivf(parsed) = parse_bitstream_partial(&ivf) else {
        panic!("ivf");
    };
    let ip = derive(
        &ivf,
        parsed.frames[0].obus[0],
        pos,
        base_f(false),
        DecodeLimits::unlimited(),
    )
    .unwrap();
    assert_eq!(
        (
            ip.work_units()[0].tile_byte_span(),
            ip.resolved_tile_bytes(&ip.work_units()[0])
        ),
        (
            ByteSpan::new(ByteOffset::new(47), 2),
            Some(&[0x80, 0x00][..])
        )
    );

    let (fx_bytes, fx_env, seq, core) = parsed_fixture();
    let tq = seq.transform_quant_entropy.as_ref().unwrap();
    assert_eq!(core.disable_cdf_update, Some(false));
    let fp = derive(
        fx_bytes,
        fx_env,
        pos,
        FrameCandidateTileFacts::from_frame_core(&core, tq, TileFactsKind::Intra).unwrap(),
        DecodeLimits::unlimited(),
    )
    .unwrap();
    assert_eq!(
        (
            fp.work_units().len(),
            fp.work_units()[0].cdf().update_mode()
        ),
        (1, CdfUpdateMode::Enabled)
    );
    let cf = fp.work_units()[0].coeff_frame_facts();
    let (ll, tail, q) = (
        core.lossless_info.unwrap(),
        core.intra_tail.unwrap(),
        core.quantization_params.unwrap(),
    );
    assert_eq!(
        (
            cf.enable_fsc,
            cf.enable_intra_ist,
            cf.enable_inter_ist,
            cf.enable_chroma_dctonly,
            cf.enable_cctx,
            cf.reduced_tx_part_set()
        ),
        (
            tq.enable_fsc,
            tq.enable_intra_ist,
            tq.enable_inter_ist,
            tq.enable_chroma_dctonly,
            tq.enable_cctx,
            tq.reduced_tx_part_set
        )
    );
    assert_eq!(
        (
            cf.reduced_tx_set,
            cf.base_q_idx,
            cf.allow_tcq,
            cf.allow_parity_hiding,
            cf.lossless_for_segment(0)
        ),
        (
            usize::from(tail.reduced_tx_set),
            q.base_q_idx,
            ll.allow_tcq,
            ll.allow_parity_hiding,
            Some(ll.lossless_array[0])
        )
    );

    let runtimes = [
        DecodeRuntimeConfig::default(),
        DecodeRuntimeConfig::new(ThreadCount::from(1usize)),
        DecodeRuntimeConfig::new(ThreadCount::from(3usize)),
    ];
    let plans = runtimes.map(|_| {
        derive(
            &bytes,
            annex_env(&bytes),
            pos,
            base_f(false),
            DecodeLimits::unlimited(),
        )
        .unwrap()
    });
    assert_eq!((&plans[0], &plans[1]), (&plans[1], &plans[2]));
}

#[test]
fn derived_boundary_rejections_limits_and_bru_gating() {
    let base_f = facts(ObuType::ClosedLoopKey, true, false, 1, COL1, None, false);
    let pos = TileGroupPositionFacts::new(true, true);
    let bytes = tg_obu(&[0x00, 0x80, 0x00]);

    let mut bad_env = annex_env(&bytes);
    bad_env.size = bad_env.size.saturating_add(1);
    assert!(matches!(
        derive(&bytes, bad_env, pos, base_f, DecodeLimits::unlimited()),
        Err(FrameCandidateTileBoundaryError::Malformed(
            FrameCandidateTileMalformed::CandidateEnvelopeMismatch {
                field: EnvelopeField::Size
            }
        ))
    ));

    let forged = tg_obu(&[0x00, 0x80, 0x00]);
    assert!(matches!(
        derive(
            &bytes,
            annex_env(&forged),
            pos,
            base_f,
            DecodeLimits::unlimited()
        ),
        Err(FrameCandidateTileBoundaryError::Malformed(
            FrameCandidateTileMalformed::CandidateEnvelopeMismatch {
                field: EnvelopeField::PayloadSource
            }
        ))
    ));

    let (_, _, seq, mut core) = parsed_fixture();
    let tq = seq.transform_quant_entropy.unwrap();
    let act = parse_frame_header_core(
        &mut BitReader::new(&[0xA0], ByteOffset::new(0)),
        &FrameHeaderParseInput {
            obu_type: ObuType::ClosedLoopKey,
            obu_mlayer_id: splot_core::types::EmbeddedLayerId::BASE,
            obu_tlayer_id: splot_core::types::TemporalLayerId::BASE,
            first_picture_in_tu: true,
            active_sequence: None,
            mfh_record: None,
            reference_state: None,
        },
    )
    .unwrap();
    assert!(matches!(
        FrameCandidateTileFacts::from_frame_core(&act, &tq, TileFactsKind::Intra),
        Err(FrameCandidateTileBoundaryError::Unsupported {
            reason: FrameCandidateTileUnsupportedReason::IncompleteFrameHeader
        })
    ));

    core.status = splot_core::headers::frame::FrameHeaderParseStatus::InterHeaderComplete;
    core.frame_is_intra = Some(false);
    let mut inter = splot_core::headers::frame::InterControl::default();
    inter.use_bru = Some(true);
    for inactive in [None, Some(true)] {
        inter.bru_inactive = inactive;
        core.inter = Some(inter.clone());
        assert!(matches!(
            FrameCandidateTileFacts::from_frame_core(&core, &tq, TileFactsKind::Inter),
            Err(FrameCandidateTileBoundaryError::Unsupported {
                reason: FrameCandidateTileUnsupportedReason::BackwardReferenceUpdate
            })
        ));
    }
    inter.bru_inactive = Some(false);
    core.inter = Some(inter);
    let is_bru_err = |c: &FrameHeaderCore| {
        matches!(
            FrameCandidateTileFacts::from_frame_core(c, &tq, TileFactsKind::Inter),
            Err(FrameCandidateTileBoundaryError::Unsupported {
                reason: FrameCandidateTileUnsupportedReason::BackwardReferenceUpdate
            })
        )
    };
    core.gdf_params.as_mut().unwrap().gdf_frame_enable = true;
    assert!(!is_bru_err(&core));
    core.gdf_params.as_mut().unwrap().gdf_frame_enable = false;
    core.allow_intrabc = Some(true);
    assert!(!is_bru_err(&core));
    core.allow_intrabc = Some(false);
    core.lr_params.as_mut().unwrap().uses_lr = true;
    assert!(!is_bru_err(&core));

    assert!(matches!(
        derive(
            &bytes,
            annex_env(&bytes),
            pos,
            base_f.with_tile_group_structure_start_bits(25),
            DecodeLimits::unlimited()
        ),
        Err(FrameCandidateTileBoundaryError::Malformed(
            FrameCandidateTileMalformed::TileGroupStructureIncomplete
        ))
    ));
    let bad_tg = tg_obu(&[0x00, 0x40, 0x00]);
    assert!(matches!(
        derive(
            &bad_tg,
            annex_env(&bad_tg),
            pos,
            base_f.with_tile_group_structure_start_bits(9),
            DecodeLimits::unlimited()
        ),
        Err(FrameCandidateTileBoundaryError::Malformed(
            FrameCandidateTileMalformed::TileGroupStructureInvalid
        ))
    ));

    assert!(
        matches!(derive(&bytes, annex_env(&bytes), pos, base_f, DecodeLimits::unlimited().with_max_tile_count(DecodeLimitThreshold::Max(0))), Err(FrameCandidateTileBoundaryError::Limit(l)) if l.name() == DecodeLimitName::MaxTileCount && l.actual() == Some(1))
    );
    let mf = facts(ObuType::ClosedLoopKey, true, false, 2, COL2, Some(1), false);
    assert!(
        matches!(derive(&bytes, annex_env(&bytes), pos, mf, DecodeLimits::unlimited().with_max_tile_count(DecodeLimitThreshold::Max(1))), Err(FrameCandidateTileBoundaryError::Limit(l)) if l.name() == DecodeLimitName::MaxTileCount && l.actual() == Some(2))
    );
    assert!(
        matches!(derive(&bytes, annex_env(&bytes), pos, base_f, DecodeLimits::unlimited().with_max_tile_payload_bytes(DecodeLimitThreshold::Max(1))), Err(FrameCandidateTileBoundaryError::Boundary(TilePayloadBoundaryError::Limit(l))) if l.name() == DecodeLimitName::MaxTilePayloadBytes && l.actual() == Some(2))
    );

    for (is_first, is_last) in [(false, true), (true, false)] {
        assert!(
            matches!(derive(&bytes, annex_env(&bytes), TileGroupPositionFacts::new(is_first, is_last), base_f, DecodeLimits::unlimited()), Err(FrameCandidateTileBoundaryError::Malformed(FrameCandidateTileMalformed::TileGroupPositionMismatch { is_first: f, is_last: l, tg_start: 0, tg_end: 0, num_tiles: 1 })) if (f, l) == (is_first, is_last))
        );
    }
    for f in [
        facts(ObuType::ClosedLoopKey, false, false, 1, COL1, None, false),
        facts(ObuType::ClosedLoopKey, true, true, 1, COL1, None, false),
    ] {
        assert!(matches!(
            derive(&bytes, annex_env(&bytes), pos, f, DecodeLimits::unlimited()),
            Err(FrameCandidateTileBoundaryError::Unsupported {
                reason: FrameCandidateTileUnsupportedReason::CandidateNotFrame
            })
        ));
    }
}
