// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Chroma prediction evidence from independently encoded fixtures.

#![expect(clippy::unwrap_used, reason = "fails the test")]

mod common;

use common::stream_pictures;
use splot_decode::block_evidence::{
    BlockChromaAngleDelta as Delta, BlockChromaPrediction as CPred, BlockEvidenceData as Data,
    BlockEvidenceKind as Kind, BlockEvidenceRecord, BlockEvidenceRequest as Req,
    BlockEvidenceStatus as St, BlockEvidenceTree as Tree, BlockLumaPrediction as LPred,
    BlockPrediction as Pred, ChromaIntraMode as CMode, IntraMode,
};
use splot_decode::{Decoder, DecoderSettings, PlaneRect};

fn capture_blocks(input: &[u8]) -> Vec<BlockEvidenceRecord> {
    let req = Req::new(|_| true, None, 8, 4096).with_kind(Kind::Blocks);
    let (mut dec, cap) = Decoder::new_with_block_evidence(DecoderSettings::default(), req).unwrap();
    assert!(!stream_pictures(&mut dec, input).unwrap().is_empty());
    let rep = cap.take().unwrap();
    assert_eq!(rep.status, St::Complete);
    rep.records
}

#[test]
fn chroma_prediction_follow_and_independent_derived_delta() {
    let rect = PlaneRect::new(0, 0, 64, 64).unwrap();
    let follow = include_bytes!(
        "../../../tests/conformance/vectors/valid/syn-lossless-sdp-nondc-luma-d67-chroma-follow-intra-64x64.ivf"
    );
    let (mut saw_l, mut saw_c) = (false, false);
    for r in capture_blocks(follow) {
        let Data::Block(f) = r.data else { continue };
        let Pred::Intra(i) = f.prediction else {
            continue;
        };
        assert_eq!(r.id.coded, rect);
        match r.id.tree {
            Tree::Luma => {
                assert!(i.chroma.is_none());
                assert!(
                    matches!(i.luma, Some(LPred::Mode { mode: IntraMode::D67, direction: Some(d), dpcm: None, .. }) if (d.angle_delta, d.angle_degrees) == (0, 67))
                );
                saw_l = true;
            }
            Tree::Chroma => {
                assert!(i.luma.is_none());
                assert!(matches!(
                    i.chroma,
                    Some(CPred::Mode {
                        mode: CMode::D67Follow,
                        angle_delta: Some(Delta::FromLuma(0)),
                        dpcm: None,
                        ..
                    })
                ));
                saw_c = true;
            }
            _ => {}
        }
    }
    assert!(saw_l && saw_c);

    let explicit = include_bytes!(
        "../../../tests/conformance/vectors/valid/syn-lossless-nondc-chroma-d67-intra-64x64.ivf"
    );
    assert!(capture_blocks(explicit).iter().any(|r| {
        matches!(r.data, Data::Block(f) if matches!(f.prediction, Pred::Intra(i) if matches!(i.chroma, Some(CPred::Mode { mode: CMode::D67, angle_delta: Some(Delta::Derived(0)), dpcm: None, .. }))))
    }));
}
