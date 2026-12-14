// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_core::obu::{ParsedObu, PayloadStatus};
use splot_core::stream::{ParsedBitstream, parse_bitstream_partial};
use splot_core::types::ObuType;
use splot_recon::SharedFrame;

use super::*;
use crate::DecodeContext;
use crate::bitstream::tile_payload::FrameCdfSubset;
use crate::error::DecodeError;
use crate::pipeline::frame_engine::finish::{WalkStage, finish_walked_frame};
use crate::pipeline::parse_frame_core;

const Q80_FIXTURE: &[u8] =
    include_bytes!("../../../../../tests/conformance/vectors/valid/syn-flat-intra-64x64-q80.ivf");

type IntraFixtureOutput = (
    SharedFrame<u8>,
    std::sync::Arc<FrameCdfSubset>,
    Option<std::sync::Arc<crate::filters::ccso::CcsoUnitGrid>>,
);

macro_rules! t_items { ($($i:item)*) => { $($i)* }; }

t_items! {
fn decode_intra_fixture_with_core(mutate: impl FnOnce(&mut FrameHeaderCore)) -> crate::Result<IntraFixtureOutput> {
    let options = DecodeOptions::default();
    let candidate = DecodeContext::plan_bytes(Q80_FIXTURE, options).expect("plan").frame_candidates_all().next().expect("candidate").clone();
    let ParsedBitstream::Ivf(parsed) = parse_bitstream_partial(Q80_FIXTURE) else { panic!("fixture is IVF"); };
    let obus = || parsed.frames.iter().flat_map(|frame| frame.obus.iter());
    let sequence = obus().find_map(|env| match env.payload_status().expect("payload status") {
        PayloadStatus::Parsed(ParsedObu::SequenceHeader(seq)) => Some((*seq).clone()),
        _ => None,
    }).expect("sequence");
    let key = obus().find(|env| env.header.obu_type == ObuType::ClosedLoopKey).copied().expect("key");
    let mut core = parse_frame_core(key, &sequence).expect("core");
    mutate(&mut core);
    let mut products = crate::prediction::inter::FrameProductWriters::fresh().expect("fresh product writers");
    let walk = crate::test_support::with_auto_backend!(backend => {
        crate::pipeline::frame_engine::walk_frame::<u8>(
            backend, &mut crate::prediction::inter::InterDecodeScratch::default(), &candidate, Q80_FIXTURE.into(),
            key, std::sync::Arc::new(core), &sequence, &options, &crate::pipeline::frame_engine::FrameSetup::Intra, BitDepth::Eight, &mut products,
        )
    })?;
    let WalkStage::Pending(walked) = walk.stage else { panic!("an intra frame always owes its filter phase"); };
    let (slot, writer) = crate::pipeline::inflight::RefFrameSlot::pending(walked.info())?;
    finish_walked_frame(walked, writer)?;
    Ok((slot.ready()?, walk.frame_cdfs, walk.ccso_grid))
}

#[test]
fn intra_fixture_handle_gdf_gate_and_quantizer_deltas() {
    let (frame, _, _) = decode_intra_fixture_with_core(|_| {}).expect("intra frame");
    assert_eq!(frame.handle_count(), 1);

    let error = decode_intra_fixture_with_core(|core| {
        let gdf = core.gdf_params.as_mut().expect("gdf params");
        (gdf.gdf_frame_enable, gdf.gdf_per_block) = (true, Some(true));
    }).expect_err("fixture without a use_gdf symbol must fail closed");
    assert!(matches!(
        error,
        DecodeError::MalformedSource { issue } if issue.kind() == crate::DecodeSourceIssueKind::TilePayloadParseError && issue.spec_section() == Some("8.2.4") && issue.offset().is_some()
    ));

    decode_intra_fixture_with_core(|core| {
        core.quantization_params.as_mut().expect("quantization params").delta_q_y_dc = 1;
    }).expect("nonzero effective quantizer deltas are installed for dequant");
}
}
