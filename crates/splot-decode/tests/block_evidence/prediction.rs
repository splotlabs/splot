// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! c10-prediction-derivation. Edges and reference rows from AVM raw output.
//! Arithmetic from §§ 7.13.2.10 and 7.13.3.18 in docs/spec/av2/1.0.0/07-decoding-process.md.

use super::*;
use splot_decode::block_evidence::{
    DecodeStage, PredictionOperand, PredictionOperation, StageEvidenceStatus,
};
use splot_recon::{BitDepth, InterpolationFilter};

const LEFT: &[u8] =
    include_bytes!("../../../../tests/conformance/vectors/valid/syn-2sb-intra-128x64-q80.ivf");
const ABOVE: &[u8] =
    include_bytes!("../../../../tests/conformance/vectors/valid/syn-2sbcol-intra-64x128-q80.ivf");
const LEFT_TEN: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-2sb-intra-128x64-10bit-q80.ivf"
);

fn sample(unit: u64, plane: PlaneId, x: usize, y: usize) -> BlockEvidenceRequest {
    BlockEvidenceRequest::new(move |coded| coded.user_data == unit, None, 1, 2048)
        .with_prediction_sample(plane, x, y)
        .unwrap()
}

fn observe(
    data: &[u8],
    unit: u64,
    plane: PlaneId,
    x: usize,
    y: usize,
    depth: BitDepth,
    expected: i32,
) -> splot_decode::block_evidence::PredictionEvidence {
    let base = picture_hashes(&decode(&mut Decoder::new(settings(1)).unwrap(), data).unwrap());
    let mut observation = None;
    for threads in [1, 4] {
        let (report, pictures) = capture(data, threads, sample(unit, plane, x, y));
        assert_eq!(picture_hashes(&pictures), base);
        assert_eq!(report.status, BlockEvidenceStatus::Complete);
        assert_eq!(report.frame.unwrap().provenance.coded.user_data, unit);
        let stage = report
            .stages
            .iter()
            .find(|s| s.stage == DecodeStage::Prediction)
            .unwrap();
        assert_eq!(stage.status, StageEvidenceStatus::Applied);
        assert_eq!(
            (stage.bit_depth, stage.plane, stage.region),
            (depth, plane, Some(rect(x, y, 1, 1)))
        );
        assert_eq!(stage.samples, [expected]);
        let p = report.prediction.unwrap();
        if let Some(first) = &observation {
            assert_eq!(first, &p);
        }
        observation = Some(p);
    }
    observation.unwrap()
}

#[test]
fn single_edge_dc_preserves_native_coordinates_and_precision() {
    for (data, plane, depth, shift, value) in [
        (LEFT, PlaneId::Y, BitDepth::Eight, 6, 80),
        (LEFT_TEN, PlaneId::Y, BitDepth::Ten, 6, 400),
        (LEFT_TEN, PlaneId::U, BitDepth::Ten, 5, 472),
    ] {
        let size = 1 << shift;
        let p = observe(data, 17, plane, size, 0, depth, value);
        assert_eq!(p.block, rect(size, 0, size, size));
        assert!(matches!(p.operation, PredictionOperation::DcLeft { shift: log } if log == shift));
        assert_eq!(p.operands.len(), size);
        for (y, input) in p.operands.iter().enumerate() {
            assert_eq!(
                (input.x, input.y, i32::from(input.value)),
                (size - 1, y, value)
            );
        }
    }
    let p = observe(ABOVE, 17, PlaneId::Y, 9, 67, BitDepth::Eight, 80);
    assert!(matches!(
        p.operation,
        PredictionOperation::DcAbove { shift: 6 }
    ));
    assert_eq!(p.operands.len(), 64);
    for (x, input) in p.operands.iter().enumerate() {
        assert_eq!((input.x, input.y, input.value), (x, 63, 80));
    }
}

fn check_taps(
    p: &splot_decode::block_evidence::PredictionEvidence,
    row: usize,
    columns: &[usize],
    values: &[u16],
    weights: &[i32],
    arithmetic: [i32; 3],
) -> Option<splot_recon::HorizontalFilter> {
    let PredictionOperation::Horizontal {
        reference, filter, ..
    } = p.operation
    else {
        return None;
    };
    assert!(matches!(
        reference,
        BlockReference::Frame {
            list_index: 0,
            slot: 0,
            scaled: Some(false)
        }
    ));
    assert_eq!((filter.phase, filter.shifts), (8, [3, 11]));
    assert_eq!(filter.weights, weights);
    assert_eq!(p.operands.len(), values.len());
    let mut dot = 0;
    for (i, input) in p.operands.iter().enumerate() {
        assert_eq!(
            (input.x, input.y, input.value),
            (columns[i], row, values[i])
        );
        dot += i32::from(input.value) * weights[i];
    }
    let rounded = (dot + 4) >> 3;
    assert_eq!([dot, rounded, (128 * rounded + 1024) >> 11], arithmetic);
    Some(filter)
}

#[test]
fn horizontal_translation_extends_the_left_edge_before_rounding() {
    let p = observe(SUBPEL, 18, PlaneId::Y, 1, 1, BitDepth::Eight, 167);
    assert!(matches!(
        p.operation,
        PredictionOperation::Horizontal {
            vector: MotionVector { row: 0, col: -4 },
            interpolation: InterpolationFilter::EightTapSharp,
            ..
        }
    ));
    let weights = [-4, 12, -24, 80, 80, -24, 12, -4];
    let filter = check_taps(
        &p,
        1,
        &[0, 0, 0, 0, 1, 2, 3, 4],
        &[167, 167, 167, 167, 167, 167, 167, 166],
        &weights,
        [21380, 2673, 167],
    );
    assert_eq!(filter.unwrap().origin, [-4, 0]);
    let interior = observe(SUBPEL, 18, PlaneId::Y, 16, 0, BitDepth::Eight, 155);
    assert_eq!(
        filter,
        check_taps(
            &interior,
            0,
            &[12, 13, 14, 15, 16, 17, 18, 19],
            &[159, 159, 157, 157, 154, 154, 151, 151],
            &weights,
            [19896, 2487, 155]
        )
    );
}

#[test]
fn horizontal_translation_uses_the_native_422_chroma_grid() {
    let p = observe(FILTERS, 18, PlaneId::U, 0, 64, BitDepth::Ten, 455);
    assert!(matches!(
        p.operation,
        PredictionOperation::Horizontal {
            vector: MotionVector { row: 0, col: 40 },
            interpolation: InterpolationFilter::EightTapSmooth,
            ..
        }
    ));
    let filter = check_taps(
        &p,
        64,
        &[0, 1, 2, 3, 4, 5],
        &[425, 438, 439, 465, 484, 399],
        &[-2, 14, 52, 52, 14, -2],
        [58268, 7284, 455],
    );
    assert_eq!(filter.unwrap().origin, [0, 64]);
}

#[test]
fn interrupted_and_unsupported_predictions_never_supply_operands() {
    let base = picture_hashes(&decode(&mut Decoder::new(settings(1)).unwrap(), SUBPEL).unwrap());
    let limited = |n, bytes| {
        BlockEvidenceRequest::new(|c| c.user_data == 18, None, n, bytes)
            .with_prediction_sample(PlaneId::Y, 16, 0)
            .unwrap()
    };
    let bytes = 8 * size_of::<PredictionOperand>();
    for (request, status) in [
        (limited(0, 2048), BlockEvidenceStatus::Truncated),
        (limited(1, bytes - 1), BlockEvidenceStatus::Truncated),
        (limited(1, bytes + 4), BlockEvidenceStatus::Truncated),
        (
            limited(1, 2048).with_cancellation(|| true),
            BlockEvidenceStatus::Cancelled,
        ),
        (
            sample(18, PlaneId::U, usize::MAX, 0),
            BlockEvidenceStatus::Unavailable,
        ),
        (
            sample(17, PlaneId::Y, 0, 0),
            BlockEvidenceStatus::Unavailable,
        ),
        (
            limited(0, 2048).with_stage_samples(PlaneId::Y, rect(16, 0, 1, 1)),
            BlockEvidenceStatus::Complete,
        ),
    ] {
        let (report, pictures) = capture(SUBPEL, 4, request);
        assert_eq!(report.status, status);
        assert!(report.prediction.is_none());
        assert_eq!(picture_hashes(&pictures), base);
    }
}

#[test]
fn inter_without_reference_has_no_derivation() {
    let (mut decoder, capture) =
        Decoder::new_with_block_evidence(settings(1), sample(18, PlaneId::Y, 16, 0)).unwrap();
    let units = common::temporal_units(SUBPEL);
    let (delimiter, sequence_header) = (2, 23);
    let mut missing = units[0][..delimiter + sequence_header].to_vec();
    missing.extend_from_slice(&units[1][delimiter..]);
    assert_eq!(
        decoder
            .send_data(&missing, DataProps::default().with_user_data(18))
            .unwrap(),
        SendStatus::Accepted
    );
    decoder.drain();
    assert!(
        matches!(decoder.get_picture(),Err(DecodeError::UnsupportedFeature { unsupported })
        if unsupported.reason() == "missing_random_access_frame")
    );
    let report = capture.take().unwrap();
    assert_eq!(report.status, BlockEvidenceStatus::DecodeFailed);
    assert!(report.prediction.is_none());
}
