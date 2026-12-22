// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Scalar subsampled DC intra prediction primitive.

use crate::error::ovf;
use crate::intra::IntraRectBlockSize;
use crate::intra_dc_math::{
    approx_divide, clip1, dc_midpoint, predict_intra_dc_rect_value_from_sums, validate_sample_type,
};
use crate::{BitDepth, ReconSample, Result};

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
    validate_sample_type::<T>(bit_depth)?;
    let (mut sum, mut count) = (0u32, 0u32);
    for (edge, len) in [(left, size.height()), (above, size.width())] {
        if let Some(edge) = edge {
            sum = sum
                .checked_add(edge)
                .ok_or(ovf("subsampled intra DC sample sum"))?;
            count += if len > 32 { len / 2 } else { len } as u32;
        }
    }
    let predicted = if count == 0 {
        dc_midpoint(bit_depth)
    } else {
        clip1(approx_divide(sum, count)?, bit_depth)
    };
    T::try_from_u16(predicted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ReconError;
    use BitDepth::{Eight as B8, Ten as B10};

    #[test]
    fn dc_values_from_edge_sums_match_golden_cases_and_reject_errors() {
        let value = |bd, (lw, lh), left, above| {
            let size = IntraRectBlockSize::new(lw, lh).unwrap();
            predict_intra_dc_value_from_edge_sums::<u16>(bd, size, left, above)
        };
        for (bd, size, left, above, want) in [
            (B8, (2, 3), None, None, 128),
            (B10, (6, 6), None, None, 512),
            (B8, (2, 3), Some(7), Some(0), 1),
            (B8, (6, 6), Some(32 * 10), Some(32 * 30), 20),
            (B8, (6, 5), Some(32 * 50), Some(32 * 100), 75),
            (B8, (6, 2), Some(4 * 20), Some(32 * 200), 180),
            (B10, (2, 2), Some(4 * 1023), None, 1023),
            (B10, (6, 6), None, Some(32 * 1023), 1023),
        ] {
            assert_eq!(value(bd, size, left, above).unwrap(), want, "{size:?}");
        }
        assert!(matches!(
            value(B10, (6, 6), Some(u32::MAX), Some(1)),
            Err(ReconError::ArithmeticOverflow { .. })
        ));
        assert!(matches!(
            predict_intra_dc_value_from_edge_sums::<u8>(
                B10,
                IntraRectBlockSize::new(6, 6).unwrap(),
                None,
                None
            ),
            Err(ReconError::SampleTypeUnsupportedBitDepth { .. })
        ));
    }
}
