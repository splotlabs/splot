// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 quantizer matrix OBU syntax model (AV2 v1.0.0 § 5.13, § 5.4.11).

use crate::error::{Error, Result};
use crate::syntax::{SyntaxObserver, SyntaxReader};
/// `NUM_CUSTOM_QMS`: number of custom quantizer-matrix levels (AV2 § 3).
pub const NUM_CUSTOM_QMS: usize = 15;
const QUANT_DELTA_MIN: i32 = -128;
const QUANT_DELTA_MAX: i32 = 127;
const INITIAL_QM_QUANT: u8 = 32;
pub_enums! {
    /// Fundamental quantizer-matrix transform shapes `Fundamental_Tx_Size[3]` (AV2 § 5.4.11).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum FundamentalQmTransform {
        /// `TX_8X8`: 8 columns and 8 rows.
        Tx8x8,
        /// `TX_8X4`: 8 columns and 4 rows.
        Tx8x4,
        /// `TX_4X8`: 4 columns and 8 rows.
        Tx4x8,
    }
}
impl FundamentalQmTransform {
    /// The three fundamental transforms in `Fundamental_Tx_Size` order.
    pub const ALL: [Self; 3] = [Self::Tx8x8, Self::Tx8x4, Self::Tx4x8];
    /// Returns `(width, height)` in samples (§ 9).
    pub const fn dimensions(self) -> (u8, u8) {
        match self {
            Self::Tx8x8 => (8, 8),
            Self::Tx8x4 => (8, 4),
            Self::Tx4x8 => (4, 8),
        }
    }
    /// Returns a stable `"WxH"` shape label.
    pub const fn shape_label(self) -> &'static str {
        match self {
            Self::Tx8x8 => "8x8",
            Self::Tx8x4 => "8x4",
            Self::Tx4x8 => "4x8",
        }
    }
}
pub_structs! {
    /// Parsed `quantizer_matrix_obu()` syntax (AV2 § 5.13).
    #[derive(Debug, Clone, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct QuantizerMatrixObu {
        /// Bit `1 << level` is set for each entry in `levels`; 0 resets all levels.
        pub qm_bit_map: u16,
        /// `qm_chroma_info_present_flag`.
        pub chroma_info_present: bool,
        /// Planes with a matrix: 3 with chroma, 1 without.
        pub num_planes: u8,
        /// New matrices in the order of their levels.
        pub levels: Vec<QuantizerMatrixLevel>,
    }
    /// One quantizer-matrix level selected by a set bit of `qm_bit_map` (AV2 § 5.13).
    #[derive(Debug, Clone, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct QuantizerMatrixLevel {
        /// Level that the matrices replace, 0 to 14.
        pub level: u8,
        /// `qm_is_default_flag`: the level goes back to the default matrices.
        pub is_default: bool,
        /// Matrices for each fundamental transform; `None` with `is_default`.
        pub matrices: Option<Vec<UserDefinedQmTransform>>,
    }
    /// One fundamental-transform matrix set within a user-defined QM level (AV2 § 5.4.11).
    #[derive(Debug, Clone, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct UserDefinedQmTransform {
        /// Transform shape of the matrices.
        pub transform: FundamentalQmTransform,
        /// Matrices for Y, U and V, or only for Y.
        pub planes: Vec<UserDefinedQmPlane>,
    }
    /// Single user-defined quantizer matrix plane (AV2 § 5.4.11).
    #[derive(Debug, Clone, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct UserDefinedQmPlane {
        /// Columns, 4 or 8.
        pub width: u8,
        /// Rows, 4 or 8.
        pub height: u8,
        /// Weights row by row.
        pub values: Vec<u8>,
    }
}
impl QuantizerMatrixObu {
    /// Builds a `QuantizerMatrixObu`, deriving `num_planes` from `chroma_info_present` (§ 5.13).
    pub const fn new(
        qm_bit_map: u16,
        chroma_info_present: bool,
        levels: Vec<QuantizerMatrixLevel>,
    ) -> Self {
        Self {
            qm_bit_map,
            chroma_info_present,
            num_planes: if chroma_info_present { 3 } else { 1 },
            levels,
        }
    }
    /// Returns `true` for the reset/default OBU (`qm_bit_map == 0`, § 6.12).
    pub const fn is_reset(&self) -> bool {
        self.qm_bit_map == 0
    }
}
impl QuantizerMatrixLevel {
    /// Builds a default-matrix level (`qm_is_default_flag = 1`, § 5.13).
    pub const fn default_level(level: u8) -> Self {
        Self {
            level,
            is_default: true,
            matrices: None,
        }
    }
    /// Builds a user-defined level (`qm_is_default_flag = 0`, § 5.13).
    pub const fn user_defined(level: u8, matrices: Vec<UserDefinedQmTransform>) -> Self {
        Self {
            level,
            is_default: false,
            matrices: Some(matrices),
        }
    }
}
impl UserDefinedQmTransform {
    /// Builds a fundamental-transform matrix set for `transform` and `planes`.
    pub const fn new(transform: FundamentalQmTransform, planes: Vec<UserDefinedQmPlane>) -> Self {
        Self { transform, planes }
    }
}
impl UserDefinedQmPlane {
    /// Builds a user-defined quantizer matrix plane with row-major `values`.
    pub const fn new(width: u8, height: u8, values: Vec<u8>) -> Self {
        Self {
            width,
            height,
            values,
        }
    }
}
noop_parsers! {
    /// Parses a `quantizer_matrix_obu()` (AV2 § 5.13).
    parse_quantizer_matrix() -> QuantizerMatrixObu => parse_quantizer_matrix_with_reader;
}
pub(crate) fn parse_quantizer_matrix_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<QuantizerMatrixObu> {
    sr.in_struct("quantizer_matrix_obu", Some("5.13"), |sr| {
        let qm_bit_map = sr.read_bits("qm_bit_map", NUM_CUSTOM_QMS as u32)? as u16;
        let chroma_info_present = sr.read_flag("qm_chroma_info_present_flag")?;
        let num_planes: u8 = if chroma_info_present { 3 } else { 1 };
        let levels = sr.read_mask_vec(
            "level",
            u32::from(qm_bit_map),
            NUM_CUSTOM_QMS as u8,
            |sr, level| {
                let is_default = sr.read_flag("qm_is_default_flag")?;
                let matrices = sr.read_if(!is_default, |sr| {
                    parse_user_defined_qm_level(sr, num_planes)
                })?;
                Ok(QuantizerMatrixLevel {
                    level,
                    is_default,
                    matrices,
                })
            },
        )?;
        Ok(QuantizerMatrixObu {
            qm_bit_map,
            chroma_info_present,
            num_planes,
            levels,
        })
    })
}
fn parse_user_defined_qm_level<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    num_planes: u8,
) -> Result<Vec<UserDefinedQmTransform>> {
    let mut transforms = Vec::with_capacity(FundamentalQmTransform::ALL.len());
    for (t, &transform) in FundamentalQmTransform::ALL.iter().enumerate() {
        transforms.push(UserDefinedQmTransform {
            transform,
            planes: Vec::with_capacity(num_planes as usize),
        });
        sr.in_loop_item("t", t, |sr| {
            for plane in 0..num_planes as usize {
                sr.in_loop_item("plane", plane, |sr| {
                    user_defined_qm(sr, &mut transforms, t, plane)
                })?;
            }
            Ok(())
        })?;
    }
    Ok(transforms)
}
fn user_defined_qm<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    transforms: &mut [UserDefinedQmTransform],
    t: usize,
    plane: usize,
) -> Result<()> {
    sr.in_struct("user_defined_qm", Some("5.4.11"), |sr| {
        let (width, height) = FundamentalQmTransform::ALL[t].dimensions();
        let (w, h) = (width as usize, height as usize);
        let values = if plane > 0 && sr.read_flag("qm_copy_from_previous_plane")? {
            transforms[t].planes[plane - 1].values.clone()
        } else {
            if plane == 0 {
                sr.inferred_bool("qm_copy_from_previous_plane", "plane == 0", false);
            }
            if t == 2 && sr.read_flag("qm_4x8_is_transpose_of_8x4")? {
                let src = &transforms[1].planes[plane];
                let sw = src.width as usize;
                let mut v = vec![0u8; w * h];
                for i in 0..h {
                    for j in 0..w {
                        v[i * w + j] = src.values[j * sw + i];
                    }
                }
                v
            } else {
                let symmetric = t == 0 && sr.read_flag("qm_8x8_is_symmetric")?;
                let mut vals = vec![0u8; w * h];
                let (mut quant, mut repeat) = (INITIAL_QM_QUANT, false);
                for &pos in diagonal_scan_2d(w, h) {
                    let (row, col) = (pos / w, pos % w);
                    if symmetric && col > row {
                        quant = vals[col * w + row];
                    } else if !repeat {
                        let start_pos = sr.pos();
                        let quant_delta = sr.read_svlc("quant_delta")?;
                        if !(QUANT_DELTA_MIN..=QUANT_DELTA_MAX).contains(&quant_delta) {
                            return sr.fail_at(
                                start_pos,
                                Some("quant_delta"),
                                |offset, bit_offset| Error::InvalidQuantizerMatrix {
                                    offset,
                                    bit_offset,
                                    quant_delta,
                                },
                            );
                        }
                        let q2 = (i32::from(quant) + quant_delta) & 0xFF;
                        if q2 == 0 {
                            repeat = true;
                        } else {
                            quant = q2 as u8;
                        }
                    }
                    vals[pos] = quant;
                }
                vals
            }
        };
        transforms[t].planes.push(UserDefinedQmPlane {
            width,
            height,
            values,
        });
        Ok(())
    })
}
const fn build_diagonal_scan_2d<const N: usize>(width: usize, height: usize) -> [usize; N] {
    let mut out = [0usize; N];
    let (width_i, height_i) = (width as i32, height as i32);
    let (mut x, mut y, mut idx) = (0i32, 0i32, 0);
    while idx < N {
        out[idx] = (y as usize) * width + (x as usize);
        x += 1;
        y -= 1;
        if y < 0 || x >= width_i {
            x += 1;
            let limit = height_i - 1 - y;
            let step = if x < limit { x } else { limit };
            x -= step;
            y += step;
        }
        idx += 1;
    }
    out
}
const DIAGONAL_SCAN_8X8: [usize; 64] = build_diagonal_scan_2d(8, 8);
const DIAGONAL_SCAN_8X4: [usize; 32] = build_diagonal_scan_2d(8, 4);
const DIAGONAL_SCAN_4X8: [usize; 32] = build_diagonal_scan_2d(4, 8);
#[doc(hidden)]
pub const fn diagonal_scan_2d(width: usize, height: usize) -> &'static [usize] {
    match (width, height) {
        (8, 8) => &DIAGONAL_SCAN_8X8,
        (8, 4) => &DIAGONAL_SCAN_8X4,
        (4, 8) => &DIAGONAL_SCAN_4X8,
        _ => &[],
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_bits::{Bits, bits_bytes, parse_bits, reader_at_zero, tbits};
    fn flat_plane(b: &mut Bits, n: usize) {
        for _ in 0..n {
            b.svlc(0);
        }
    }
    #[test]
    fn qm_scan_levels_symmetry_repeat_and_errors() {
        for v in [-4i32, -1, 0, 1, 2, 5] {
            assert_eq!(
                reader_at_zero(&bits_bytes(|b| b.svlc(v)))
                    .read_svlc()
                    .unwrap(),
                v
            );
        }
        for (w, h) in [(8usize, 8), (8, 4), (4, 8)] {
            let scan = diagonal_scan_2d(w, h);
            assert_eq!((scan.len(), scan[0]), (w * h, 0));
            let mut seen = vec![false; w * h];
            for &pos in scan {
                assert!(pos < w * h && !seen[pos]);
                seen[pos] = true;
            }
        }
        assert_eq!(
            diagonal_scan_2d(8, 8)[..10],
            [0, 8, 1, 16, 9, 2, 24, 17, 10, 3]
        );
        assert_eq!(diagonal_scan_2d(8, 4)[..6], [0, 8, 1, 16, 9, 2]);
        assert_eq!(
            diagonal_scan_2d(4, 8)[..10],
            [0, 4, 1, 8, 5, 2, 12, 9, 6, 3]
        );
        let q0 = parse_bits(|b| tbits! { b; f(0, 15), bit(0) }, parse_quantizer_matrix).unwrap();
        assert!(q0.is_reset() && q0.num_planes == 1 && q0.levels.is_empty());
        let q1 = parse_bits(
            |b| tbits! { b; f(1, 15), raw("11") },
            parse_quantizer_matrix,
        )
        .unwrap();
        assert_eq!(
            (
                q1.is_reset(),
                q1.num_planes,
                q1.levels.len(),
                q1.levels[0].level,
                q1.levels[0].is_default,
                q1.levels[0].matrices.is_none()
            ),
            (false, 3, 1, 0, true, true)
        );
        let q_sym = parse_bits(
            |b| {
                tbits! { b; f(1, 15), raw("001") }
                flat_plane(b, 36);
                flat_plane(b, 32);
                b.bit(1);
            },
            parse_quantizer_matrix,
        )
        .unwrap();
        let mats = q_sym.levels[0].matrices.as_ref().unwrap();
        assert_eq!(
            (
                mats.len(),
                mats[0].transform,
                mats[0].planes.len(),
                mats[0].planes[0].values.len(),
                mats[2].transform,
                mats[2].planes[0].width,
                mats[2].planes[0].height
            ),
            (
                3,
                FundamentalQmTransform::Tx8x8,
                1,
                64,
                FundamentalQmTransform::Tx4x8,
                4,
                8
            )
        );
        assert!(
            mats[0].planes[0].values.iter().all(|&v| v == 32)
                && mats[2].planes[0].values.iter().all(|&v| v == 32)
        );
        let q_rep = parse_bits(
            |b| {
                tbits! { b; f(1, 15), raw("100"), svlc(8), svlc(-40), raw("11") }
                flat_plane(b, 32);
                b.raw("11111");
            },
            parse_quantizer_matrix,
        )
        .unwrap();
        let tx = &q_rep.levels[0].matrices.as_ref().unwrap()[0];
        assert!(
            tx.planes.len() == 3
                && tx.planes[0].values.iter().all(|&v| v == 40)
                && tx.planes[1].values == tx.planes[0].values
                && tx.planes[2].values == tx.planes[0].values
        );
        assert!(matches!(
            parse_bits(
                |b| tbits! { b; f(1, 15), raw("000"), svlc(128) },
                parse_quantizer_matrix
            ),
            Err(Error::InvalidQuantizerMatrix { .. })
        ));
        assert!(
            parse_bits(
                |b| tbits! { b; f(1, 15), raw("000"), svlc(1) },
                parse_quantizer_matrix
            )
            .is_err()
        );
    }
}
#[cfg(test)]
mod proptests {
    use super::*;
    use crate::test_bits::reader_at_zero;
    use proptest::prelude::*;
    proptest! {
        #[test]
        fn quantizer_matrix_parser_never_panics(data in proptest::collection::vec(any::<u8>(), 0..256)) {
            let _ = parse_quantizer_matrix(&mut reader_at_zero(&data));
        }
    }
}
