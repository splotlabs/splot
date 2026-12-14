// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! c10-transform-derivation. Fixture digests and AVM output are in
//! tests/conformance/decoder-oracle.toml. The integer examples use AV2
//! §§ 5.20.7.30, 7.14.4, 7.15.2.1, 7.15.4.1 and 9.6.

use super::*;
use splot_decode::block_evidence::{
    DctEvidence, DecodeStage, ResidualEvidence, StageEvidenceStatus,
};
use splot_recon::BitDepth;

const DCT: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-4frame-dct-adst-tools-off-200x104.ivf"
);
const MONO: &[u8] = include_bytes!(
    "../../../../tests/conformance/vectors/valid/syn-2frame-intra-only-mono-16x16-q255.ivf"
);

fn observe(
    data: &[u8],
    unit: u64,
    x: usize,
    y: usize,
    depth: BitDepth,
    value: i32,
) -> ResidualEvidence {
    let base = picture_hashes(&decode(&mut Decoder::new(settings(1)).unwrap(), data).unwrap());
    let mut observation = None;
    for threads in [1, 4] {
        let request =
            BlockEvidenceRequest::new(move |coded| coded.user_data == unit, None, 1, 9000)
                .with_residual_sample(PlaneId::Y, x, y)
                .unwrap();
        let (report, pictures) = capture(data, threads, request);
        assert_eq!(picture_hashes(&pictures), base);
        assert_eq!(report.status, BlockEvidenceStatus::Complete);
        assert_eq!(report.frame.unwrap().provenance.coded.user_data, unit);
        assert!(report.prediction.is_none());
        let stage = report
            .stages
            .iter()
            .find(|s| s.stage == DecodeStage::Residual)
            .unwrap();
        assert_eq!(
            (stage.bit_depth, stage.plane, stage.region),
            (depth, PlaneId::Y, Some(rect(x, y, 1, 1)))
        );
        assert_eq!(stage.samples, [value]);
        let evidence = report.residual.unwrap();
        if let ResidualEvidence::Dct(dct) = &evidence {
            assert_eq!(stage.status, StageEvidenceStatus::Applied);
            assert_eq!(dct.result, value);
            assert_eq!(dct.quantization.bit_depth, depth);
        } else {
            assert_eq!(stage.status, StageEvidenceStatus::Skipped);
        }
        if let Some(first) = &observation {
            assert_eq!(first, &evidence);
        }
        observation = Some(evidence);
    }
    observation.unwrap()
}

fn grid(
    dct: &DctEvidence,
    area: PlaneRect,
    qindex: u32,
    quantizer: u32,
    scan: &[u16],
    nonzero: &[(usize, i32, i32)],
) {
    assert_eq!(dct.block, area);
    let q = dct.quantization;
    assert_eq!(
        (q.qindex, q.dc_quant, q.ac_quant, q.denominator, q.matrix),
        (qindex, quantizer, quantizer, 1, None)
    );
    assert_eq!(dct.eob, scan.len());
    assert_eq!(&dct.scan[..dct.eob], scan);
    assert_eq!(dct.coefficients.len(), area.width() * area.height());
    let actual: Vec<_> = dct
        .coefficients
        .iter()
        .enumerate()
        .filter(|(_, c)| c.quantized != 0 || c.dequantized != 0)
        .map(|(i, c)| (i, c.quantized, c.dequantized))
        .collect();
    assert_eq!(actual, nonzero);
}

fn passes(
    dct: &DctEvidence,
    horizontal: &[i32],
    vertical: &[i32],
    rows: &[i32],
    col_shift: u8,
    rescale: bool,
) {
    assert_eq!(dct.horizontal, horizontal);
    assert_eq!(
        dct.vertical.iter().map(|r| r.weight).collect::<Vec<_>>(),
        vertical
    );
    assert_eq!(
        dct.vertical.iter().map(|r| r.value).collect::<Vec<_>>(),
        rows
    );
    assert_eq!(
        (dct.row_shift, dct.col_shift, dct.rescale),
        (7, col_shift, rescale)
    );
}

#[test]
fn skipped_luma_has_zero_residual_without_a_transform() {
    assert_eq!(
        observe(MONO, 17, 1, 2, BitDepth::Eight, 0),
        ResidualEvidence::Skipped(rect(0, 0, 16, 16))
    );
    assert_eq!(
        observe(FILTERS, 18, 133, 2, BitDepth::Ten, 0),
        ResidualEvidence::Skipped(rect(132, 0, 4, 8))
    );
}

const X1: [i32; 8] = [64, 75, 35, -18, -64, -89, -83, -50];
const Y2: [i32; 8] = [64, 50, -35, -89, -64, 18, 83, 75];

#[test]
fn eight_bit_dc_signed_ac_and_rectangular_rescale() {
    for (unit, value, scan, nonzero, row) in [
        (
            18,
            1,
            &[0, 8, 1, 16, 9, 2][..],
            &[(0, 1, 156), (1, -1, -156), (2, 1, 156)][..],
            29,
        ),
        (19, 12, &[0][..], &[(0, 5, 780)][..], 390),
    ] {
        let ResidualEvidence::Dct(dct) = observe(DCT, unit, 193, 98, BitDepth::Eight, value) else {
            panic!()
        };
        grid(&dct, rect(192, 96, 8, 8), 120, 1248, scan, nonzero);
        passes(&dct, &X1, &Y2, &[row, 0, 0, 0, 0, 0, 0, 0], 11, false);
    }
    let ResidualEvidence::Dct(dct) = observe(DCT, 18, 193, 2, BitDepth::Eight, 12) else {
        panic!()
    };
    grid(
        &dct,
        rect(192, 0, 8, 16),
        120,
        1248,
        &[0, 8],
        &[(0, 6, 936), (8, 1, 156)],
    );
    passes(
        &dct,
        &X1,
        &[
            64, 80, 50, 9, -35, -70, -89, -87, -64, -26, 18, 57, 83, 90, 75, 43,
        ],
        &[331, 55, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        11,
        true,
    );
}

#[test]
fn ten_bit_signed_rounding_across_rows() {
    for (y, value, scan, nonzero, first, second) in [
        (34, -14, &[0][..], &[(0, -1, -624)][..], -220, 0),
        (
            58,
            3,
            &[0, 4][..],
            &[(0, 1, 624), (4, -1, -624)][..],
            221,
            -220,
        ),
    ] {
        let ResidualEvidence::Dct(dct) = observe(MRL, 17, 65, y, BitDepth::Ten, value) else {
            panic!()
        };
        grid(&dct, rect(64, y - 2, 4, 8), 168, 4992, scan, nonzero);
        passes(
            &dct,
            &[64, 35, -64, -83],
            &Y2,
            &[first, second, 0, 0, 0, 0, 0, 0],
            10,
            true,
        );
    }
}

#[test]
fn incomplete_or_unsupported_requests_cannot_supply_residual_evidence() {
    use BlockEvidenceStatus::{Cancelled, Truncated, Unavailable};
    let base = picture_hashes(&decode(&mut Decoder::new(settings(1)).unwrap(), MRL).unwrap());
    for (plane, events, bytes, expected) in [
        (PlaneId::Y, 0, 9000, Truncated),
        (PlaneId::Y, 1, 336, Truncated),
        (PlaneId::Y, 1, 9000, Cancelled),
        (PlaneId::U, 1, 9000, Unavailable),
    ] {
        let request = BlockEvidenceRequest::new(|_| true, None, events, bytes)
            .with_residual_sample(plane, 65, 58)
            .unwrap()
            .with_cancellation(move || expected == Cancelled);
        let (report, pictures) = capture(MRL, 4, request);
        assert_eq!(report.status, expected);
        assert!(report.residual.is_none());
        assert_eq!(picture_hashes(&pictures), base);
    }
    let request = BlockEvidenceRequest::new(|_| true, None, 1, 9000)
        .with_residual_sample(PlaneId::Y, 1, 2)
        .unwrap();
    let (report, _) = capture(TILES, 1, request);
    assert_eq!(report.status, Unavailable);
    assert!(report.residual.is_none());
}
