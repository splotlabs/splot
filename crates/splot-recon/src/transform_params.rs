// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.15.4 inverse-transform parameter derivations.

use crate::inverse_transform::InverseTransform1dType;
use crate::inverse_transform_2d::InverseTransform2dDim;
use crate::inverse_transform_2d_outer::DpcmDirection;
use crate::{ReconError, Result};

const TRANSFORM_SHIFT: [(u8, u8); 25] = [
    (7, 10), // 0  TX_4X4
    (7, 11), // 1  TX_8X8
    (6, 13), // 2  TX_16X16
    (6, 13), // 3  TX_32X32
    (6, 13), // 4  TX_64X64
    (7, 10), // 5  TX_4X8
    (7, 10), // 6  TX_8X4
    (7, 11), // 7  TX_8X16
    (7, 11), // 8  TX_16X8
    (6, 12), // 9  TX_16X32
    (6, 12), // 10 TX_32X16
    (6, 12), // 11 TX_32X64
    (6, 12), // 12 TX_64X32
    (6, 12), // 13 TX_4X16
    (6, 12), // 14 TX_16X4
    (6, 13), // 15 TX_8X32
    (6, 13), // 16 TX_32X8
    (6, 13), // 17 TX_16X64
    (6, 13), // 18 TX_64X16
    (7, 11), // 19 TX_4X32
    (7, 11), // 20 TX_32X4
    (6, 12), // 21 TX_8X64
    (6, 12), // 22 TX_64X8
    (6, 13), // 23 TX_4X64
    (6, 13), // 24 TX_64X4
];

const TX_SIZE_LOG2_DIMS: [(u32, u32); 25] = [
    (2, 2), // 0  TX_4X4
    (3, 3), // 1  TX_8X8
    (4, 4), // 2  TX_16X16
    (5, 5), // 3  TX_32X32
    (6, 6), // 4  TX_64X64
    (2, 3), // 5  TX_4X8
    (3, 2), // 6  TX_8X4
    (3, 4), // 7  TX_8X16
    (4, 3), // 8  TX_16X8
    (4, 5), // 9  TX_16X32
    (5, 4), // 10 TX_32X16
    (5, 6), // 11 TX_32X64
    (6, 5), // 12 TX_64X32
    (2, 4), // 13 TX_4X16
    (4, 2), // 14 TX_16X4
    (3, 5), // 15 TX_8X32
    (5, 3), // 16 TX_32X8
    (4, 6), // 17 TX_16X64
    (6, 4), // 18 TX_64X16
    (2, 5), // 19 TX_4X32
    (5, 2), // 20 TX_32X4
    (3, 6), // 21 TX_8X64
    (6, 3), // 22 TX_64X8
    (2, 6), // 23 TX_4X64
    (6, 2), // 24 TX_64X4
];

/// Returns the AV2 § 7.15.4 `(rowShift, colShift)` down-shifts for a transform block of original (unadjusted) base-2 log dimensions `(log2_width, log2_height)` — i.e. `(Transform_ShifttxSz, Transform_ShifttxSz)` for the `txSz` whose `(Tx_Width_Log2, Tx_Height_Log2)` equals the requested shape (`07-decoding-process.md#s-7-15-4`).
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub const fn transform_shift(log2_width: u32, log2_height: u32) -> Result<(u8, u8)> {
    match tx_size_index(log2_width, log2_height) {
        Ok(index) => Ok(TRANSFORM_SHIFT[index]),
        Err(error) => Err(error),
    }
}

/// The `TX_SIZES_ALL` ordinal `txSz` whose `(Tx_Width_Log2, Tx_Height_Log2)` equals `(log2_width, log2_height)`, for indexing per-`txSz` § 9 tables such as `Qm_Offset`txSz`.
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

const TX_SIZE_BY_LOG2: [[u8; 5]; 5] = {
    let mut out = [[u8::MAX; 5]; 5];
    let mut i = 0;
    while i < TX_SIZE_LOG2_DIMS.len() {
        let (w, h) = TX_SIZE_LOG2_DIMS[i];
        out[w as usize - 2][h as usize - 2] = i as u8;
        i += 1;
    }
    let mut j = 0;
    while j < 25 {
        assert!(out[j / 5][j % 5] != u8::MAX);
        j += 1;
    }
    out
};

/// Which § 7.15.4.1 transform pass a `get_transform_1d_type` query is for: the row pass (`get_transform_1d_type(0, w)`) or the column pass (`get_transform_1d_type(1, h)`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransformPass {
    /// The first (row) pass — spec `dir = 0`, sized by the transform width.
    Row,
    /// The second (column) pass — spec `dir = 1`, sized by the transform height.
    Col,
}

impl TransformPass {
    const fn dir_index(self) -> usize {
        match self {
            Self::Row => 0,
            Self::Col => 1,
        }
    }
}

const DCT: InverseTransform2dDim = InverseTransform2dDim::Kernel(InverseTransform1dType::Dct);
const ADST: InverseTransform2dDim = InverseTransform2dDim::Kernel(InverseTransform1dType::Adst);
const FDST: InverseTransform2dDim = InverseTransform2dDim::Kernel(InverseTransform1dType::Fdst);
const IDT: InverseTransform2dDim = InverseTransform2dDim::Identity;

const TRANSFORM_1D_TYPE: [[InverseTransform2dDim; 2]; 16] = [
    [DCT, DCT],   // 0  DCT_DCT
    [DCT, ADST],  // 1  ADST_DCT
    [ADST, DCT],  // 2  DCT_ADST
    [ADST, ADST], // 3  ADST_ADST
    [DCT, FDST],  // 4  FDST_DCT
    [FDST, DCT],  // 5  DCT_FDST
    [FDST, FDST], // 6  FDST_FDST
    [FDST, ADST], // 7  ADST_FDST
    [ADST, FDST], // 8  FDST_ADST
    [IDT, IDT],   // 9  IDTX
    [IDT, DCT],   // 10 V_DCT
    [DCT, IDT],   // 11 H_DCT
    [IDT, ADST],  // 12 V_ADST
    [ADST, IDT],  // 13 H_ADST
    [IDT, FDST],  // 14 V_FDST
    [FDST, IDT],  // 15 H_FDST
];

/// Returns the AV2 § 7.15.4 1D transform type for the `pass` pass of a transform block, i.e. `get_transform_1d_type(dir, sz)` = `Transform_1d_TypePlaneTxType` with the `useDdt` substitution (`07-decoding-process.md#s-7-15-4`).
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
    let base = TRANSFORM_1D_TYPE[plane_tx_type][pass.dir_index()];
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

/// Selects the AV2 § 7.15.4 DPCM cumulative-sum direction for a transform block, or `None` when DPCM is not applied (`docs/spec/av2/1.0.0/07-decoding-process.md#s-7-15-4`).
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

    const _DPCM_NONE: () = assert!(dpcm_direction(false, true).is_none());
    const _DPCM_VERTICAL: () = assert!(matches!(
        dpcm_direction(true, true),
        Some(DpcmDirection::Vertical)
    ));
    const _DPCM_HORIZONTAL: () = assert!(matches!(
        dpcm_direction(true, false),
        Some(DpcmDirection::Horizontal)
    ));

    const _CONST_EVAL_CHECK: () = assert!(matches!(transform_shift(2, 2), Ok((7, 10))));

    #[test]
    fn transform_shift_returns_the_parallel_table_entry_for_every_shape() {
        for (i, &(w, h)) in TX_SIZE_LOG2_DIMS.iter().enumerate() {
            assert_eq!(
                transform_shift(w, h).unwrap(),
                TRANSFORM_SHIFT[i],
                "shape ({w},{h}) at txSz {i}"
            );
        }
    }

    #[test]
    fn tx_size_log2_dims_keys_are_distinct() {
        for (i, &a) in TX_SIZE_LOG2_DIMS.iter().enumerate() {
            for (j, &b) in TX_SIZE_LOG2_DIMS.iter().enumerate().skip(i + 1) {
                assert_ne!(a, b, "duplicate key at txSz {i} and {j}");
            }
        }
    }

    #[test]
    fn transform_shift_matches_independently_transcribed_spec_values() {
        assert_eq!(transform_shift(2, 2).unwrap(), (7, 10)); // TX_4X4
        assert_eq!(transform_shift(3, 3).unwrap(), (7, 11)); // TX_8X8
        assert_eq!(transform_shift(4, 4).unwrap(), (6, 13)); // TX_16X16
        assert_eq!(transform_shift(6, 6).unwrap(), (6, 13)); // TX_64X64
        assert_eq!(transform_shift(4, 5).unwrap(), (6, 12)); // TX_16X32
        assert_eq!(transform_shift(2, 5).unwrap(), (7, 11)); // TX_4X32
        assert_eq!(transform_shift(6, 2).unwrap(), (6, 13)); // TX_64X4
    }

    #[test]
    fn transform_shift_is_symmetric_under_transpose() {
        for &(w, h) in &TX_SIZE_LOG2_DIMS {
            if w != h {
                assert_eq!(
                    transform_shift(w, h).unwrap(),
                    transform_shift(h, w).unwrap(),
                    "({w},{h}) vs transpose"
                );
            }
        }
    }

    #[test]
    fn transform_shift_rejects_non_av2_shapes() {
        assert!(matches!(
            transform_shift(1, 1),
            Err(ReconError::InvalidParameter {
                context: "tx_size_index"
            })
        ));
        assert!(matches!(
            transform_shift(7, 7),
            Err(ReconError::InvalidParameter {
                context: "tx_size_index"
            })
        ));
        assert!(matches!(
            transform_shift(3, 7),
            Err(ReconError::InvalidParameter {
                context: "tx_size_index"
            })
        ));
    }

    use InverseTransform1dType::{Adst, Dct, Ddtx, Fddt, Fdst};
    use InverseTransform2dDim::{Identity, Kernel};

    const _CONST_TYPE_CHECK: () = assert!(matches!(
        get_transform_1d_type(1, TransformPass::Row, 8, false),
        Ok(Kernel(Dct))
    ));

    #[test]
    fn get_transform_1d_type_matches_the_spec_table_without_ddt() {
        let expected: [(InverseTransform2dDim, InverseTransform2dDim); 16] = [
            (Kernel(Dct), Kernel(Dct)),
            (Kernel(Dct), Kernel(Adst)),
            (Kernel(Adst), Kernel(Dct)),
            (Kernel(Adst), Kernel(Adst)),
            (Kernel(Dct), Kernel(Fdst)),
            (Kernel(Fdst), Kernel(Dct)),
            (Kernel(Fdst), Kernel(Fdst)),
            (Kernel(Fdst), Kernel(Adst)),
            (Kernel(Adst), Kernel(Fdst)),
            (Identity, Identity),
            (Identity, Kernel(Dct)),
            (Kernel(Dct), Identity),
            (Identity, Kernel(Adst)),
            (Kernel(Adst), Identity),
            (Identity, Kernel(Fdst)),
            (Kernel(Fdst), Identity),
        ];
        for (ptt, &(row, col)) in expected.iter().enumerate() {
            assert_eq!(
                get_transform_1d_type(ptt, TransformPass::Row, 8, false).unwrap(),
                row,
                "PlaneTxType {ptt} rowType"
            );
            assert_eq!(
                get_transform_1d_type(ptt, TransformPass::Col, 8, false).unwrap(),
                col,
                "PlaneTxType {ptt} colType"
            );
        }
    }

    #[test]
    fn get_transform_1d_type_applies_ddt_substitution_only_when_eligible() {
        assert_eq!(
            get_transform_1d_type(3, TransformPass::Row, 8, true).unwrap(),
            Kernel(Ddtx)
        );
        assert_eq!(
            get_transform_1d_type(6, TransformPass::Col, 16, true).unwrap(),
            Kernel(Fddt)
        );
        assert_eq!(
            get_transform_1d_type(3, TransformPass::Row, 4, true).unwrap(),
            Kernel(Adst)
        );
        assert_eq!(
            get_transform_1d_type(6, TransformPass::Row, 16, false).unwrap(),
            Kernel(Fdst)
        );
        assert_eq!(
            get_transform_1d_type(0, TransformPass::Row, 16, true).unwrap(),
            Kernel(Dct)
        );
        assert_eq!(
            get_transform_1d_type(9, TransformPass::Col, 16, true).unwrap(),
            Identity
        );
    }

    #[test]
    fn get_transform_1d_type_rejects_out_of_range_plane_tx_type() {
        assert!(matches!(
            get_transform_1d_type(16, TransformPass::Row, 8, false),
            Err(ReconError::InvalidParameter { .. })
        ));
        assert!(matches!(
            get_transform_1d_type(usize::MAX, TransformPass::Col, 8, true),
            Err(ReconError::InvalidParameter { .. })
        ));
    }

    #[test]
    fn dpcm_direction_maps_the_four_spec_cases() {
        assert_eq!(dpcm_direction(false, false), None);
        assert_eq!(dpcm_direction(false, true), None);
        assert_eq!(dpcm_direction(true, true), Some(DpcmDirection::Vertical));
        assert_eq!(dpcm_direction(true, false), Some(DpcmDirection::Horizontal));
    }

    #[test]
    fn selected_direction_drives_the_outer_cumulative_sum() {
        use crate::{BitDepth, InverseTransform2dOuter};

        let dequant = [8i32; 16];
        let resolve = |dpcm| {
            InverseTransform2dOuter::resolve(9, 2, 2, false, true, BitDepth::Eight, dpcm).unwrap()
        };

        let mut vertical = [0i32; 16];
        crate::inverse_transform_2d_outer::inverse_transform_2d_outer(
            &resolve(dpcm_direction(true, true)),
            &dequant,
            &mut vertical,
        )
        .unwrap();
        assert_eq!(
            vertical,
            [1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4],
            "Vertical DPCM accumulates down each column"
        );

        let mut none = [0i32; 16];
        crate::inverse_transform_2d_outer::inverse_transform_2d_outer(
            &resolve(dpcm_direction(false, true)),
            &dequant,
            &mut none,
        )
        .unwrap();
        assert_eq!(none, [1i32; 16], "no DPCM leaves the residual unchanged");
    }
}
