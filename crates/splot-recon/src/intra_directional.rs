// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Cardinal directional intra prediction over the directional edge model.

use crate::intra_dc_math::{
    validate_intra_edge_samples, validate_output_shape, validate_sample_type,
};
use crate::intra_directional_angle::IntraDirectionalAngleEdges;
use crate::{BitDepth, IntraRectBlockSize, ReconSample, Result};
use splot_core::simd::SimdBackend;

/// Cardinal AV2 directional intra prediction mode.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum IntraCardinalDirection {
    /// AV2 `V_PRED`, `Mode_To_Angle == 90`.
    Vertical,
    /// AV2 `H_PRED`, `Mode_To_Angle == 180`.
    Horizontal,
}

impl IntraCardinalDirection {
    crate::pub_getters! {
        "Returns the AV2 pAngle value."
        const fn p_angle(self) -> u16 => match self { Self::Vertical => 90, Self::Horizontal => 180 };
    }
}

/// Writes AV2 §7.13.2.8 pAngle 90/180 prediction into caller storage using `backend`.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn predict_intra_cardinal_directional_rect_into<T: ReconSample>(
    backend: SimdBackend,
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    direction: IntraCardinalDirection,
    edges: IntraDirectionalAngleEdges<'_, T>,
    output: &mut [T],
    stride_samples: usize,
) -> Result<()> {
    validate_sample_type::<T>(bit_depth)?;
    validate_output_shape(
        size,
        output.len(),
        stride_samples,
        "cardinal directional intra prediction output buffer length",
    )?;
    let vertical = matches!(direction, IntraCardinalDirection::Vertical);
    let edge = if vertical {
        edges.above_samples()
    } else {
        edges.left_samples()
    }
    .ok_or(crate::error::param_err(
        "missing cardinal directional intra edge",
    ))?;
    let edge_len = if vertical {
        size.width()
    } else {
        size.height()
    };
    validate_intra_edge_samples(backend, edge, edge_len, bit_depth)?;
    let height = size.height();
    match size.width() {
        4 => write_cardinal_rows::<T, 4>(vertical, edge, output, stride_samples, height),
        8 => write_cardinal_rows::<T, 8>(vertical, edge, output, stride_samples, height),
        16 => write_cardinal_rows::<T, 16>(vertical, edge, output, stride_samples, height),
        32 => write_cardinal_rows::<T, 32>(vertical, edge, output, stride_samples, height),
        _ => write_cardinal_rows::<T, 64>(vertical, edge, output, stride_samples, height),
    }
    Ok(())
}

fn write_cardinal_rows<T: Copy, const N: usize>(
    vertical: bool,
    edge: &[T],
    output: &mut [T],
    stride: usize,
    height: usize,
) {
    let rows = output.chunks_mut(stride).take(height);
    if vertical {
        if let Some(above) = edge.first_chunk::<N>() {
            rows.filter_map(<[T]>::first_chunk_mut::<N>)
                .for_each(|row| *row = *above);
        }
    } else {
        for (row, &left) in rows.zip(edge) {
            if let Some(row) = row.first_chunk_mut::<N>() {
                *row = [left; N];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ReconError;
    use BitDepth::{Eight as B8, Ten as B10};
    use IntraCardinalDirection::{Horizontal as H, Vertical as V};
    use IntraDirectionalAngleEdges as E;
    use predict_intra_cardinal_directional_rect_into as run;

    fn rs(lw: u8, lh: u8) -> IntraRectBlockSize {
        IntraRectBlockSize::new(lw, lh).unwrap()
    }

    #[test]
    fn cardinal_prediction_copies_edges_with_stride_and_validates() {
        let be = crate::test_backend();
        let (ab, lt) = ([10u8, 20, 30, 40], [1u8, 3, 5, 7, 9, 11, 13, 15]);
        let mut out = [0u8; 32];
        run(be, B8, rs(2, 3), V, E::above(&ab), &mut out, 4).unwrap();
        assert!(out.chunks_exact(4).all(|row| row == ab));
        run(be, B8, rs(2, 3), H, E::left(&lt), &mut out, 4).unwrap();
        assert!(out.chunks_exact(4).zip(lt).all(|(r, v)| r == [v; 4]));
        let mut strided = [99u8; 48];
        run(be, B8, rs(2, 3), V, E::above(&ab), &mut strided, 6).unwrap();
        assert!(
            strided
                .chunks_exact(6)
                .all(|r| r == [10, 20, 30, 40, 99, 99])
        );
        assert!(matches!(
            run(be, B8, rs(2, 2), V, E::left(&[1; 4]), &mut out[..16], 4),
            Err(ReconError::InvalidParameter { .. })
        ));
        assert!(matches!(
            run(be, B8, rs(2, 2), H, E::above(&[1; 4]), &mut out[..16], 4),
            Err(ReconError::InvalidParameter { .. })
        ));
        assert!(matches!(
            run(be, B8, rs(2, 3), V, E::above(&[1; 3]), &mut out, 4),
            Err(ReconError::BufferLengthMismatch { .. })
        ));
        assert!(matches!(
            run(be, B8, rs(2, 3), H, E::left(&[1; 7]), &mut out, 4),
            Err(ReconError::BufferLengthMismatch { .. })
        ));
        let mut o16 = [7u16; 32];
        assert!(
            matches!(
                run(be, B8, rs(2, 3), V, E::above(&[1, 2, 256, 4]), &mut o16, 4),
                Err(ReconError::SampleOutOfRange { .. })
            ) && o16 == [7; 32]
        );
        assert!(matches!(
            run(
                be,
                B8,
                rs(2, 3),
                H,
                E::left(&[1, 2, 256, 4, 5, 6, 7, 8]),
                &mut o16,
                4
            ),
            Err(ReconError::SampleOutOfRange { .. })
        ));
        assert!(matches!(
            run(be, B10, rs(2, 3), H, E::left(&[1u8; 8]), &mut out, 4),
            Err(ReconError::SampleTypeUnsupportedBitDepth { .. })
        ));
        assert!(matches!(
            run(be, B8, rs(2, 3), V, E::above(&[1; 4]), &mut out[..31], 3),
            Err(ReconError::StrideTooSmall { .. })
        ));
        assert!(matches!(
            run(be, B8, rs(2, 3), V, E::above(&[1; 4]), &mut out[..31], 4),
            Err(ReconError::BufferLengthMismatch { .. })
        ));
        assert!(matches!(
            run(be, B8, rs(2, 3), V, E::above(&ab), &mut [], usize::MAX),
            Err(ReconError::ArithmeticOverflow { .. })
        ));
    }
}
