// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Scalar subsampled DC intra prediction primitive.

use crate::error::ovf;
use crate::intra::{IntraDcEdges, IntraRectBlockSize};
use crate::intra_dc_math::{
    DcEdgeSum, approx_divide, clip1, dc_midpoint, fill_dc_rect_into,
    predict_intra_dc_rect_value_from_sums, validate_dc_edge_sampled_sum, validate_sample_type,
};
use crate::{BitDepth, PlaneMut, ReconSample, Result};

/// Computes the constant sample value for AV2 §7.13.2.11 subsampled DC prediction.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn predict_intra_dc_subsampled_rect_value<T: ReconSample>(
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    edges: IntraDcEdges<'_, T>,
) -> Result<T> {
    validate_sample_type::<T>(bit_depth)?;
    let (h, w) = (size.height(), size.width());
    let left =
        validate_dc_edge_sampled_sum(edges.left_samples(), h, subsampled_step(h), bit_depth)?;
    let above =
        validate_dc_edge_sampled_sum(edges.above_samples(), w, subsampled_step(w), bit_depth)?;
    predict_intra_dc_subsampled_rect_value_from_sums(bit_depth, left, above)
}

/// Computes the AV2 §7.13.2.10/§7.13.2.11 DC value from pre-summed available edges.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn predict_intra_dc_value_from_edge_sums<T: ReconSample>(
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    left: Option<u32>,
    above: Option<u32>,
) -> Result<T> {
    if size.width() <= 32 && size.height() <= 32 {
        return predict_intra_dc_rect_value_from_sums(bit_depth, size, left, above);
    }
    let edge = |sum: Option<u32>, len: usize| {
        sum.map(|sum| DcEdgeSum {
            sum,
            count: (len / subsampled_step(len)) as u32,
        })
    };
    predict_intra_dc_subsampled_rect_value_from_sums(
        bit_depth,
        edge(left, size.height()),
        edge(above, size.width()),
    )
}

pub(crate) fn predict_intra_dc_subsampled_rect_value_from_sums<T: ReconSample>(
    bit_depth: BitDepth,
    left: Option<DcEdgeSum>,
    above: Option<DcEdgeSum>,
) -> Result<T> {
    validate_sample_type::<T>(bit_depth)?;
    let (sum, count) = [left, above].into_iter().flatten().try_fold(
        (0u32, 0u32),
        |(sum, count), edge| -> Result<_> {
            Ok((
                sum.checked_add(edge.sum)
                    .ok_or(ovf("subsampled intra DC sample sum"))?,
                count
                    .checked_add(edge.count)
                    .ok_or(ovf("subsampled intra DC sample count"))?,
            ))
        },
    )?;
    let predicted = if count == 0 {
        dc_midpoint(bit_depth)
    } else {
        clip1(approx_divide(sum, count)?, bit_depth)
    };
    T::try_from_u16(predicted)
}

/// Writes AV2 §7.13.2.11 subsampled DC prediction into caller-owned storage.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn predict_intra_dc_subsampled_rect_into<T: ReconSample>(
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    edges: IntraDcEdges<'_, T>,
    output: PlaneMut<'_, T>,
) -> Result<()> {
    fill_dc_rect_into(size, output, || {
        predict_intra_dc_subsampled_rect_value(bit_depth, size, edges)
    })
}

pub(crate) const fn subsampled_step(dimension: usize) -> usize {
    if dimension > 32 { 2 } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ReconError;
    use BitDepth::{Eight as B8, Ten as B10};
    use IntraDcEdges as E;
    use predict_intra_dc_subsampled_rect_into as into;
    use predict_intra_dc_subsampled_rect_value as val;

    fn rs(lw: u8, lh: u8) -> IntraRectBlockSize {
        IntraRectBlockSize::new(lw, lh).unwrap()
    }

    #[test]
    fn subsampled_dc_values_stride_and_validation() {
        assert_eq!(val::<u8>(B8, rs(2, 3), E::none()).unwrap(), 128);
        assert_eq!(val::<u16>(B10, rs(2, 3), E::none()).unwrap(), 512);
        let (mut lt, mut ab) = ([200u8; 64], [200u8; 64]);
        for i in (0..64).step_by(2) {
            (lt[i], ab[i]) = (10, 30);
        }
        assert_eq!(val(B8, rs(6, 6), E::both(&lt, &ab)).unwrap(), 20);
        assert_eq!(
            val(B8, rs(2, 3), E::both(&[1u8, 1, 1, 1, 1, 1, 1, 0], &[0; 4])).unwrap(),
            1
        );
        assert_eq!(val(B10, rs(2, 2), E::left(&[1023u16; 4])).unwrap(), 1023);
        let mut bad = [10u16; 64];
        bad[1] = 300;
        assert!(matches!(
            val(B8, rs(2, 6), E::left(&bad)),
            Err(ReconError::SampleOutOfRange { .. })
        ));
        assert!(matches!(
            val(B10, rs(2, 2), E::left(&[1u8; 4])),
            Err(ReconError::SampleTypeUnsupportedBitDepth { .. })
        ));
        assert!(matches!(
            val(B8, rs(2, 2), E::left(&[1u8, 2, 3])),
            Err(ReconError::BufferLengthMismatch { .. })
        ));
        assert!(matches!(
            val(B8, rs(2, 2), E::above(&[1u16, 2, 256, 4])),
            Err(ReconError::SampleOutOfRange { .. })
        ));
        let mut out = [99u8; 24];
        into(
            B8,
            rs(2, 2),
            E::left(&[10u8; 4]),
            PlaneMut::new(&mut out, 6, 6, 4).unwrap(),
        )
        .unwrap();
        assert!(out.chunks_exact(6).all(|r| r == [10, 10, 10, 10, 99, 99]));
        for (width, height) in [(3, 5), (4, 3)] {
            let rows = PlaneMut::new(&mut out[..15], width, width, height).unwrap();
            assert!(matches!(
                into(B8, rs(2, 2), E::left(&[1u8; 4]), rows),
                Err(ReconError::BufferLengthMismatch { .. })
            ));
        }
    }
}
