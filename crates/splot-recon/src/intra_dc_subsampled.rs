// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Scalar subsampled DC intra prediction primitive.

use crate::intra::{IntraDcEdges, IntraRectBlockSize};
use crate::intra_dc_math::{
    DcEdgeSum, approx_divide, clip1, dc_midpoint, fill_dc_rect_into, validate_dc_edge_sampled_sum,
    validate_sample_type,
};
use crate::{BitDepth, ReconError, ReconSample, Result};

/// Computes the constant sample value for AV2 §7.13.2.11 subsampled DC prediction.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn predict_intra_dc_subsampled_rect_value<T: ReconSample>(
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    edges: IntraDcEdges<'_, T>,
) -> Result<T> {
    validate_sample_type::<T>(bit_depth)?;
    let mut left = None;
    let mut above = None;
    for (slot, samples, dimension) in [
        (&mut left, edges.left_samples(), size.height()),
        (&mut above, edges.above_samples(), size.width()),
    ] {
        let step = subsampled_step(dimension);
        *slot = validate_dc_edge_sampled_sum(samples, dimension, step, bit_depth)?;
    }

    predict_intra_dc_subsampled_rect_value_from_sums(bit_depth, left, above)
}

/// The AV2 § 7.13.2.10 DC value of a block from the sums of its available edges, each edge summed over every `subsampled_step(len)`-th sample (§ 7.13.2.11 for an axis over 32).
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn predict_intra_dc_value_from_edge_sums<T: ReconSample>(
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    left: Option<u32>,
    above: Option<u32>,
) -> Result<T> {
    if size.width() <= 32 && size.height() <= 32 {
        return crate::intra_dc_math::predict_intra_dc_rect_value_from_sums(
            bit_depth, size, left, above,
        );
    }
    let sampled = |sum: Option<u32>, len: usize| {
        sum.map(|sum| DcEdgeSum {
            sum,
            count: (len / subsampled_step(len)) as u32,
        })
    };
    predict_intra_dc_subsampled_rect_value_from_sums(
        bit_depth,
        sampled(left, size.height()),
        sampled(above, size.width()),
    )
}

pub(crate) fn predict_intra_dc_subsampled_rect_value_from_sums<T: ReconSample>(
    bit_depth: BitDepth,
    left: Option<DcEdgeSum>,
    above: Option<DcEdgeSum>,
) -> Result<T> {
    validate_sample_type::<T>(bit_depth)?;
    let (sum, count) =
        [left, above]
            .into_iter()
            .flatten()
            .try_fold((0u32, 0u32), |(sum, count), edge| {
                let sum = sum
                    .checked_add(edge.sum)
                    .ok_or(ReconError::ArithmeticOverflow {
                        context: "subsampled intra DC sample sum",
                    })?;
                let count =
                    count
                        .checked_add(edge.count)
                        .ok_or(ReconError::ArithmeticOverflow {
                            context: "subsampled intra DC sample count",
                        })?;
                Ok::<_, ReconError>((sum, count))
            })?;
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
    output: &mut [T],
    stride_samples: usize,
) -> Result<()> {
    fill_dc_rect_into(size, output, stride_samples, || {
        predict_intra_dc_subsampled_rect_value(bit_depth, size, edges)
    })
}

pub(crate) const fn subsampled_step(dimension: usize) -> usize {
    if dimension > 32 { 2 } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use BitDepth::{Eight as B8, Ten as B10};
    use IntraDcEdges as E;
    use predict_intra_dc_subsampled_rect_into as into;
    use predict_intra_dc_subsampled_rect_value as val;

    fn rs(lw: u8, lh: u8) -> IntraRectBlockSize {
        IntraRectBlockSize::new(lw, lh).unwrap()
    }

    #[test]
    fn intra_dc_subsampled_no_edges_use_midpoint() {
        assert_eq!(val::<u8>(B8, rs(2, 3), E::none()).unwrap(), 128);
        assert_eq!(val::<u16>(B10, rs(2, 3), E::none()).unwrap(), 512);
    }
    #[test]
    fn intra_dc_subsampled_large_edges_use_every_second_sample() {
        let (mut lt, mut ab) = ([200u8; 64], [200u8; 64]);
        for i in (0..64).step_by(2) {
            (lt[i], ab[i]) = (10, 30);
        }
        assert_eq!(val(B8, rs(6, 6), E::both(&lt, &ab)).unwrap(), 20);
    }
    #[test]
    fn intra_dc_subsampled_validates_skipped_large_edge_samples() {
        let mut lt = [10u16; 64];
        lt[1] = 300;
        assert!(matches!(
            val(B8, rs(2, 6), E::left(&lt)),
            Err(ReconError::SampleOutOfRange { .. })
        ));
    }
    #[test]
    fn intra_dc_subsampled_uses_approximate_divide_for_nonzero_count() {
        assert_eq!(
            val(B8, rs(2, 3), E::both(&[1u8, 1, 1, 1, 1, 1, 1, 0], &[0; 4])).unwrap(),
            1
        );
    }
    #[test]
    fn intra_dc_subsampled_accepts_10_bit_edge_range() {
        assert_eq!(val(B10, rs(2, 2), E::left(&[1023u16; 4])).unwrap(), 1023);
    }
    #[test]
    fn intra_dc_subsampled_rejects_unsupported_sample_type() {
        assert!(matches!(
            val(B10, rs(2, 2), E::left(&[1u8; 4])),
            Err(ReconError::SampleTypeUnsupportedBitDepth { .. })
        ));
    }
    #[test]
    fn intra_dc_subsampled_rejects_edge_length_mismatch() {
        assert!(matches!(
            val(B8, rs(2, 2), E::left(&[1u8, 2, 3])),
            Err(ReconError::BufferLengthMismatch { .. })
        ));
    }
    #[test]
    fn intra_dc_subsampled_rejects_edge_samples_out_of_range() {
        assert!(matches!(
            val(B8, rs(2, 2), E::above(&[1u16, 2, 256, 4])),
            Err(ReconError::SampleOutOfRange { .. })
        ));
    }
    #[test]
    fn intra_dc_subsampled_into_fills_rectangle_with_stride() {
        let mut out = [99u8; 24];
        into(B8, rs(2, 2), E::left(&[10u8; 4]), &mut out, 6).unwrap();
        assert!(
            out.chunks_exact(6)
                .all(|row| row == [10, 10, 10, 10, 99, 99])
        );
    }
    #[test]
    fn intra_dc_subsampled_into_validates_output_stride_and_length() {
        let mut out = [0u8; 15];
        assert!(matches!(
            into(B8, rs(2, 2), E::left(&[1u8; 4]), &mut out, 3),
            Err(ReconError::StrideTooSmall { .. })
        ));
        assert!(matches!(
            into(B8, rs(2, 2), E::left(&[1u8; 4]), &mut out, 4),
            Err(ReconError::BufferLengthMismatch { .. })
        ));
    }
}
