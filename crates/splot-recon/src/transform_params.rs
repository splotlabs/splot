// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.15.4 inverse-transform parameter derivations.

use crate::inverse_transform::InverseTransform1dType;
use crate::inverse_transform_2d::InverseTransform2dDim;
use crate::inverse_transform_2d_outer::DpcmDirection;
use crate::{ReconError, Result};

#[rustfmt::skip]
const TRANSFORM_SHIFT: [(u8, u8); 25] = [
    (7, 10), (7, 11), (6, 13), (6, 13), (6, 13), (7, 10), (7, 10), (7, 11), (7, 11), (6, 12),
    (6, 12), (6, 12), (6, 12), (6, 12), (6, 12), (6, 13), (6, 13), (6, 13), (6, 13), (7, 11),
    (7, 11), (6, 12), (6, 12), (6, 13), (6, 13),
];

#[rustfmt::skip]
const TX_SIZE_BY_LOG2: [[u8; 5]; 5] = [
    [0, 5, 13, 19, 23],
    [6, 1, 7, 15, 21],
    [14, 8, 2, 9, 17],
    [20, 16, 10, 3, 11],
    [24, 22, 18, 12, 4],
];

/// Returns AV2 § 7.15.4 `(rowShift, colShift)` for `(log2_width, log2_height)`.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub const fn transform_shift(log2_width: u32, log2_height: u32) -> Result<(u8, u8)> {
    match tx_size_index(log2_width, log2_height) {
        Ok(index) => Ok(TRANSFORM_SHIFT[index]),
        Err(error) => Err(error),
    }
}

/// Returns the `TX_SIZES_ALL` ordinal `txSz` for `(log2_width, log2_height)`.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub const fn tx_size_index(log2_width: u32, log2_height: u32) -> Result<usize> {
    let (w, h) = (
        log2_width.wrapping_sub(2) as usize,
        log2_height.wrapping_sub(2) as usize,
    );
    if w < 5 && h < 5 {
        return Ok(TX_SIZE_BY_LOG2[w][h] as usize);
    }
    Err(ReconError::InvalidParameter {
        context: "tx_size_index",
    })
}

/// Selects the § 7.15.4.1 row or column 1D transform pass.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransformPass {
    /// Row pass (`dir = 0`).
    Row,
    /// Column pass (`dir = 1`).
    Col,
}

const DCT: InverseTransform2dDim = InverseTransform2dDim::Kernel(InverseTransform1dType::Dct);
const ADST: InverseTransform2dDim = InverseTransform2dDim::Kernel(InverseTransform1dType::Adst);
const FDST: InverseTransform2dDim = InverseTransform2dDim::Kernel(InverseTransform1dType::Fdst);
const IDT: InverseTransform2dDim = InverseTransform2dDim::Identity;

#[rustfmt::skip]
const TRANSFORM_1D_TYPE: [[InverseTransform2dDim; 2]; 16] = [
    [DCT, DCT], [DCT, ADST], [ADST, DCT], [ADST, ADST],
    [DCT, FDST], [FDST, DCT], [FDST, FDST], [FDST, ADST],
    [ADST, FDST], [IDT, IDT], [IDT, DCT], [DCT, IDT],
    [IDT, ADST], [ADST, IDT], [IDT, FDST], [FDST, IDT],
];

/// Returns the AV2 § 7.15.4 1D transform type for `plane_tx_type` and `pass`, with `use_ddt` substitution.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub const fn get_transform_1d_type(
    plane_tx_type: usize,
    pass: TransformPass,
    size: usize,
    use_ddt: bool,
) -> Result<InverseTransform2dDim> {
    if plane_tx_type >= TRANSFORM_1D_TYPE.len() {
        return Err(ReconError::InvalidParameter {
            context: "InvalidPlaneTxType",
        });
    }
    let dir = matches!(pass, TransformPass::Col) as usize;
    let base = TRANSFORM_1D_TYPE[plane_tx_type][dir];
    if use_ddt && size != 4 {
        match base {
            InverseTransform2dDim::Kernel(InverseTransform1dType::Adst) => {
                return Ok(InverseTransform2dDim::Kernel(InverseTransform1dType::Ddtx));
            }
            InverseTransform2dDim::Kernel(InverseTransform1dType::Fdst) => {
                return Ok(InverseTransform2dDim::Kernel(InverseTransform1dType::Fddt));
            }
            _ => {}
        }
    }
    Ok(base)
}

/// Selects the AV2 § 7.15.4 DPCM cumulative-sum direction, or `None` when disabled.
pub const fn dpcm_direction(use_dpcm: bool, mode_is_v_pred: bool) -> Option<DpcmDirection> {
    if !use_dpcm {
        None
    } else if mode_is_v_pred {
        Some(DpcmDirection::Vertical)
    } else {
        Some(DpcmDirection::Horizontal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use InverseTransform1dType::{Adst, Dct, Ddtx, Fddt, Fdst};
    use InverseTransform2dDim::{Identity, Kernel};

    const _CONST_CHECKS: () = {
        assert!(dpcm_direction(false, true).is_none());
        assert!(matches!(
            dpcm_direction(true, true),
            Some(DpcmDirection::Vertical)
        ));
        assert!(matches!(
            dpcm_direction(true, false),
            Some(DpcmDirection::Horizontal)
        ));
        assert!(matches!(transform_shift(2, 2), Ok((7, 10))));
        assert!(matches!(
            get_transform_1d_type(1, TransformPass::Row, 8, false),
            Ok(Kernel(Dct))
        ));
    };

    #[test]
    fn transform_shifts_types_ddt_dpcm_and_errors() {
        let mut seen = [false; 25];
        for lw in 2..=6 {
            for lh in 2..=6 {
                let idx = tx_size_index(lw, lh).unwrap();
                assert!(!seen[idx]);
                seen[idx] = true;
                assert_eq!(transform_shift(lw, lh).unwrap(), TRANSFORM_SHIFT[idx]);
                assert_eq!(
                    transform_shift(lw, lh).unwrap(),
                    transform_shift(lh, lw).unwrap()
                );
            }
        }
        for (lw, lh, want) in [
            (2, 2, (7, 10)),
            (3, 3, (7, 11)),
            (4, 4, (6, 13)),
            (6, 6, (6, 13)),
            (4, 5, (6, 12)),
            (2, 5, (7, 11)),
            (6, 2, (6, 13)),
        ] {
            assert_eq!(transform_shift(lw, lh).unwrap(), want);
        }
        for (lw, lh) in [(1, 1), (7, 7), (3, 7)] {
            assert!(matches!(
                transform_shift(lw, lh),
                Err(ReconError::InvalidParameter {
                    context: "tx_size_index"
                })
            ));
        }
        for (ptt, &[row, col]) in TRANSFORM_1D_TYPE.iter().enumerate() {
            assert_eq!(
                get_transform_1d_type(ptt, TransformPass::Row, 8, false).unwrap(),
                row
            );
            assert_eq!(
                get_transform_1d_type(ptt, TransformPass::Col, 8, false).unwrap(),
                col
            );
        }
        for (ptt, pass, sz, ddt, want) in [
            (3, TransformPass::Row, 8, true, Kernel(Ddtx)),
            (6, TransformPass::Col, 16, true, Kernel(Fddt)),
            (3, TransformPass::Row, 4, true, Kernel(Adst)),
            (6, TransformPass::Row, 16, false, Kernel(Fdst)),
            (0, TransformPass::Row, 16, true, Kernel(Dct)),
            (9, TransformPass::Col, 16, true, Identity),
        ] {
            assert_eq!(get_transform_1d_type(ptt, pass, sz, ddt).unwrap(), want);
        }
        for (ptt, pass, ddt) in [
            (16, TransformPass::Row, false),
            (usize::MAX, TransformPass::Col, true),
        ] {
            assert!(matches!(
                get_transform_1d_type(ptt, pass, 8, ddt),
                Err(ReconError::InvalidParameter { .. })
            ));
        }
        assert_eq!(
            [
                dpcm_direction(false, false),
                dpcm_direction(false, true),
                dpcm_direction(true, true),
                dpcm_direction(true, false)
            ],
            [
                None,
                None,
                Some(DpcmDirection::Vertical),
                Some(DpcmDirection::Horizontal)
            ]
        );
        for (use_dpcm, want) in [
            (true, [1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4]),
            (false, [1; 16]),
        ] {
            let p = crate::InverseTransform2dOuter::resolve(
                9,
                2,
                2,
                false,
                true,
                crate::BitDepth::Eight,
                dpcm_direction(use_dpcm, true),
            )
            .unwrap();
            let mut out = [0i32; 16];
            crate::inverse_transform_2d_outer::inverse_transform_2d_outer(&p, &[8; 16], &mut out)
                .unwrap();
            assert_eq!(out, want);
        }
    }
}
