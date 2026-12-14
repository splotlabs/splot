// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! c10-filter-derivation. AV2 §§ 7.14.3 and 7.19.1 in the decoding process.
//! AVM revision, input and raw digests are in tests/conformance/decoder-oracle.toml.

use super::*;
use splot_decode::block_evidence::{CcsoEvidence, DecodeStage, SampleCalculation};

const GDF: &[u8] =
    include_bytes!("../../../../tests/conformance/vectors/valid/syn-gdf-xtile-lr-512x256-q190.ivf");
const GRAIN: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-3frame-filmgrain-inter-64x64-10bit.ivf"
);
const EIGHT: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-3frame-inter-default-64x64.ivf"
);

use splot_recon::CcsoLuma;

const DCT: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-4frame-dct-adst-tools-off-200x104.ivf"
);
const MULTI: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-bru-multitile-256x128-q220.ivf"
);
const BRU: &[u8] =
    include_bytes!("../../../../tests/conformance/vectors/valid/syn-bru-444-256x128-q220.ivf");
const D45: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-d45-mono-intra-64x64-10bit-q128.ivf"
);

fn observe(
    data: &[u8],
    unit: u64,
    plane: PlaneId,
    x: usize,
    y: usize,
    stage: DecodeStage,
) -> SampleCalculation {
    let base = picture_hashes(&decode(&mut Decoder::new(settings(1)).unwrap(), data).unwrap());
    let mut observation = None;
    for threads in [1, 4] {
        let request = BlockEvidenceRequest::new(move |c| c.user_data == unit, None, 1, 36);
        let request = match stage {
            DecodeStage::Reconstruction => request.with_reconstruction_sample(plane, x, y),
            DecodeStage::Ccso => request.with_ccso_sample(plane, x, y),
            _ => unreachable!(),
        }
        .unwrap();
        let (report, pictures) = capture(data, threads, request);
        assert_eq!(picture_hashes(&pictures), base);
        assert_eq!(report.status, BlockEvidenceStatus::Complete);
        assert_eq!(report.frame.unwrap().provenance.coded.user_data, unit);
        let result = report.stages.iter().find(|s| s.stage == stage).unwrap();
        assert_eq!(
            (result.plane, result.region),
            (plane, Some(rect(x, y, 1, 1)))
        );
        let calculation = report.calculation.unwrap();
        if let Some(first) = observation {
            assert_eq!(calculation, first);
        }
        observation = Some(calculation);
    }
    observation.unwrap()
}

#[test]
fn signed_sums_straddle_both_clipping_limits_at_both_depths() {
    for (data, unit, x, y, prediction, delta, result) in [
        (DCT, 18, 95, 22, 48, -49, 0),
        (DCT, 18, 113, 51, 44, -44, 0),
        (DCT, 18, 103, 7, 100, -99, 1),
        (MULTI, 20, 17, 31, 232, 22, 254),
        (MULTI, 20, 27, 31, 233, 22, 255),
        (BRU, 20, 29, 24, 224, 32, 255),
        (FILTERS, 19, 63, 50, 439, -440, 0),
        (FILTERS, 19, 106, 22, 682, -682, 0),
        (FILTERS, 18, 65, 56, 659, -658, 1),
        (D45, 17, 30, 0, 511, 511, 1022),
        (D45, 17, 62, 2, 511, 512, 1023),
        (D45, 17, 28, 0, 511, 513, 1023),
    ] {
        assert_eq!(
            observe(data, unit, PlaneId::Y, x, y, DecodeStage::Reconstruction),
            SampleCalculation::Reconstruction {
                prediction,
                residual: Some(delta),
                result
            }
        );
    }
}

#[test]
fn ccso_observes_deblocked_luma_and_the_actual_lookup_lane() {
    let y = |x, y, value| CcsoLuma { x, y, value };
    for (
        data,
        unit,
        plane,
        x,
        row,
        before,
        after,
        center,
        taps,
        shift,
        classes,
        step,
        index,
        offset,
    ) in [
        (
            EIGHT,
            17,
            PlaneId::Y,
            0,
            63,
            162,
            163,
            y(0, 63, 162),
            [y(1, 62, 164), y(0, 63, 162)],
            8,
            3,
            0,
            7,
            1,
        ),
        (
            GDF,
            17,
            PlaneId::U,
            0,
            0,
            117,
            117,
            y(0, 0, 104),
            [y(1, 0, 106), y(0, 1, 104)],
            8,
            3,
            40,
            4,
            0,
        ),
        (
            FILTERS,
            18,
            PlaneId::Y,
            127,
            50,
            916,
            895,
            y(127, 50, 935),
            [y(127, 49, 827), y(127, 51, 939)],
            9,
            3,
            48,
            3,
            -21,
        ),
        (
            FILTERS,
            18,
            PlaneId::U,
            0,
            0,
            333,
            330,
            y(0, 0, 215),
            [y(0, 0, 215), y(0, 1, 179)],
            7,
            2,
            48,
            25,
            -3,
        ),
        (
            FILTERS,
            17,
            PlaneId::U,
            16,
            16,
            709,
            709,
            y(32, 16, 749),
            [y(32, 15, 731), y(32, 17, 779)],
            7,
            3,
            48,
            37,
            0,
        ),
    ] {
        let SampleCalculation::Ccso {
            input,
            operation: CcsoEvidence::Applied(sample),
            result,
        } = observe(data, unit, plane, x, row, DecodeStage::Ccso)
        else {
            panic!()
        };
        assert_eq!(
            (input, i32::from(sample.input), result),
            (before, before, after)
        );
        assert_eq!((sample.center, sample.taps), (center, Some(taps)));
        assert_eq!(
            (
                sample.band_shift,
                sample.intervals,
                sample.quant_step,
                sample.index,
                sample.offset
            ),
            (shift, classes, step, index, offset)
        );
        let score = |tap: CcsoLuma| {
            let diff = i32::from(tap.value) - i32::from(center.value);
            if diff > step && classes == 3 {
                2
            } else {
                usize::from(diff >= -step)
            }
        };
        let band = usize::from(center.value) >> shift;
        assert_eq!(
            usize::from(index),
            (score(taps[0]) * classes + score(taps[1])) * sample.bands + band
        );
        assert_eq!(before + i32::from(offset), after);
    }
}

#[test]
fn ccso_distinguishes_plane_and_unit_bypass_from_zero_offset() {
    for (data, plane, x, value, operation) in [
        (GDF, PlaneId::Y, 0, 104, CcsoEvidence::PlaneDisabled),
        (GDF, PlaneId::V, 128, 130, CcsoEvidence::UnitDisabled),
        (GRAIN, PlaneId::U, 17, 961, CcsoEvidence::PlaneDisabled),
    ] {
        assert_eq!(
            observe(data, 17, plane, x, 0, DecodeStage::Ccso),
            SampleCalculation::Ccso {
                input: value,
                operation,
                result: value
            }
        );
    }
}

#[test]
fn missing_dependencies_and_interruption_suppress_calculations() {
    use BlockEvidenceStatus::{Cancelled, Truncated, Unavailable};
    let base = picture_hashes(&decode(&mut Decoder::new(settings(1)).unwrap(), FILTERS).unwrap());
    for (request, status) in [
        (
            BlockEvidenceRequest::new(|_| true, None, 0, 36).with_ccso_sample(PlaneId::Y, 0, 0),
            Truncated,
        ),
        (
            BlockEvidenceRequest::new(|_| true, None, 1, 12).with_reconstruction_sample(
                PlaneId::Y,
                0,
                0,
            ),
            Truncated,
        ),
        (
            BlockEvidenceRequest::new(|_| true, None, 1, 36).with_reconstruction_sample(
                PlaneId::U,
                0,
                0,
            ),
            Unavailable,
        ),
        (
            BlockEvidenceRequest::new(|_| true, None, 1, 36).with_ccso_sample(PlaneId::Y, 0, 0),
            Cancelled,
        ),
    ] {
        let polls = AtomicUsize::new(0);
        let (report, pictures) = capture(
            FILTERS,
            4,
            request.unwrap().with_cancellation(move || {
                status == Cancelled && polls.fetch_add(1, Ordering::Relaxed) >= 3
            }),
        );
        assert_eq!(report.status, status);
        assert!(report.calculation.is_none());
        assert_eq!(picture_hashes(&pictures), base);
    }
}

#[test]
fn lossless_and_inactive_points_cannot_claim_ccso_bypass() {
    const MIX: &[u8] = include_bytes!(
        "../../../../tests/conformance/vectors/valid/syn-partial-lossless-lr-384x256-q180.ivf"
    );
    const INACTIVE: &[u8] = include_bytes!(
        "../../../../tests/conformance/vectors/valid/syn-bru-inactive-frame-128x64-q220.ivf"
    );
    for (data, unit, x, y) in [(MIX, 17, 128, 64), (INACTIVE, 20, 100, 0)] {
        let request = BlockEvidenceRequest::new(move |c| c.user_data == unit, None, 1, 36)
            .with_ccso_sample(PlaneId::Y, x, y)
            .unwrap();
        let base = picture_hashes(&decode(&mut Decoder::new(settings(1)).unwrap(), data).unwrap());
        let (report, pictures) = capture(data, 4, request);
        assert!(report.frame.is_some());
        assert_eq!(report.status, BlockEvidenceStatus::Unavailable);
        assert!(report.calculation.is_none());
        assert_eq!(picture_hashes(&pictures), base);
    }
}
