// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! User-defined quantizer matrices (§ 5.13, § 5.4.11, § 7.14.4) for the
//! encoder facade.

use std::sync::Arc;

use splot_core::headers::quantizer_matrix::{
    FundamentalQmTransform, NUM_CUSTOM_QMS, QuantizerMatrixObu,
};
use splot_recon::QmUserPlane;

use super::super::general_intra_residual::{FrameUserQmLevel, FrameUserQmLevels, FrameUserQmScope};
use super::{EncoderSyntaxError, Result};

/// Frame-level § 5.13 / § 7.14.4 user-defined quantizer matrices for the
/// encoder facade, shareable across tile and wavefront threads.
#[derive(Clone, Debug)]
pub struct EncoderUserQm(FrameUserQmLevels);

impl EncoderUserQm {
    /// Builds user quantizer-matrix planes from a § 5.13 `QuantizerMatrixObu`,
    /// matching the decoder's `UserQm[level][t][plane]` layout (§ 5.4.11).
    ///
    /// Returns `Ok(None)` when the OBU carries no user-defined level (a reset
    /// OBU or default-only levels).
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Unsupported`] if a level index, transform
    /// layout, plane count, dimensions, or coefficient value is invalid.
    #[cold]
    #[inline(never)]
    pub fn from_obu(obu: &QuantizerMatrixObu) -> Result<Option<Self>> {
        let mut levels: [Option<FrameUserQmLevel>; NUM_CUSTOM_QMS] = core::array::from_fn(|_| None);
        let mut any = false;
        for level in &obu.levels {
            let slot = usize::from(level.level);
            if slot >= NUM_CUSTOM_QMS {
                return Err(EncoderSyntaxError::Unsupported(
                    "user quantizer matrix level",
                ));
            }
            if level.is_default {
                continue;
            }
            let Some(matrices) = level.matrices.as_ref() else {
                return Err(EncoderSyntaxError::Unsupported(
                    "missing user quantizer matrices",
                ));
            };
            if matrices.len() != FundamentalQmTransform::ALL.len() {
                return Err(EncoderSyntaxError::Unsupported(
                    "user quantizer matrix transform count",
                ));
            }
            let mut transforms: [[Option<QmUserPlane>; 3]; 3] =
                core::array::from_fn(|_| core::array::from_fn(|_| None));
            for matrix in matrices {
                let t = match matrix.transform {
                    FundamentalQmTransform::Tx8x8 => 0,
                    FundamentalQmTransform::Tx8x4 => 1,
                    FundamentalQmTransform::Tx4x8 => 2,
                };
                let (exp_w, exp_h) = matrix.transform.dimensions();
                if matrix.planes.is_empty() || matrix.planes.len() > 3 {
                    return Err(EncoderSyntaxError::Unsupported(
                        "user quantizer matrix plane count",
                    ));
                }
                for (plane, values) in matrix.planes.iter().enumerate() {
                    let (w, h) = (usize::from(exp_w), usize::from(exp_h));
                    if values.width != exp_w
                        || values.height != exp_h
                        || values.values.len() != w * h
                        || values.values.contains(&0)
                    {
                        return Err(EncoderSyntaxError::Unsupported(
                            "user quantizer matrix plane",
                        ));
                    }
                    transforms[t][plane] = Some(QmUserPlane {
                        width: w,
                        height: h,
                        values: Arc::from(values.values.as_slice()),
                    });
                }
            }
            levels[slot] = Some(FrameUserQmLevel { transforms });
            any = true;
        }
        Ok(any.then(|| Self(Arc::new(levels))))
    }

    pub(super) fn install_scope(user_qm: Option<&Self>) -> FrameUserQmScope {
        FrameUserQmScope::install(user_qm.map(|qm| Arc::clone(&qm.0)))
    }
}

#[cfg(test)]
mod tests {
    use splot_core::bitio::BitReader;
    use splot_core::headers::quantizer_matrix::parse_quantizer_matrix;
    use splot_core::span::ByteOffset;
    use splot_core::write::BitWriter;
    use splot_recon::{BitDepth, PlaneId, QmFrameLevels, QuantizerDeltas};

    use super::*;
    use crate::bitstream::tile_payload::encoder_syntax::{
        TxType, recon_params, recon_params_with_user_qm,
    };

    fn parse_qm_level(level: u8, chroma: bool, y_val: u8, uv_val: u8) -> QuantizerMatrixObu {
        let mut w = BitWriter::new();
        w.write_bits(1u32 << level, 15).unwrap();
        w.write_flag(chroma).unwrap();
        w.write_bit(0).unwrap(); // qm_is_default_flag = 0
        let planes = if chroma { 3 } else { 1 };
        for t in 0..3 {
            let (width, height) = FundamentalQmTransform::ALL[t].dimensions();
            let count = usize::from(width) * usize::from(height);
            for p in 0..planes {
                if p > 0 {
                    w.write_bit(0).unwrap(); // copy_from_previous_plane
                }
                if t == 0 || t == 2 {
                    w.write_bit(0).unwrap(); // symmetric / transpose
                }
                let target = if p == 0 { y_val } else { uv_val };
                w.write_svlc(i32::from(target) - 32).unwrap();
                for _ in 1..count {
                    w.write_svlc(0).unwrap();
                }
            }
        }
        let bytes = w.into_bytes();
        let mut reader = BitReader::new(&bytes, ByteOffset::new(0));
        parse_quantizer_matrix(&mut reader).unwrap()
    }

    #[test]
    fn from_obu_returns_none_for_reset_and_default_only() {
        let mut w = BitWriter::new();
        w.write_bits(0, 15).unwrap();
        w.write_flag(false).unwrap();
        let bytes = w.into_bytes();
        let mut reader = BitReader::new(&bytes, ByteOffset::new(0));
        let reset = parse_quantizer_matrix(&mut reader).unwrap();
        assert!(EncoderUserQm::from_obu(&reset).unwrap().is_none());

        let mut w = BitWriter::new();
        w.write_bits(1u32 << 4, 15).unwrap();
        w.write_flag(true).unwrap();
        w.write_bit(1).unwrap(); // is_default = 1
        let bytes = w.into_bytes();
        let mut reader = BitReader::new(&bytes, ByteOffset::new(0));
        let default_only = parse_quantizer_matrix(&mut reader).unwrap();
        assert!(EncoderUserQm::from_obu(&default_only).unwrap().is_none());
    }

    #[test]
    fn from_obu_rejects_invalid_level_shape_and_zero_weight() {
        let mut bad_level = parse_qm_level(3, false, 40, 40);
        bad_level.levels[0].level = 15;
        assert!(EncoderUserQm::from_obu(&bad_level).is_err());

        let mut missing_matrices = parse_qm_level(3, false, 40, 40);
        missing_matrices.levels[0].matrices = None;
        assert!(EncoderUserQm::from_obu(&missing_matrices).is_err());

        let mut bad_zero = parse_qm_level(3, false, 40, 40);
        bad_zero.levels[0].matrices.as_mut().unwrap()[0].planes[0].values[0] = 0;
        assert!(EncoderUserQm::from_obu(&bad_zero).is_err());

        let mut bad_dim = parse_qm_level(3, false, 40, 40);
        bad_dim.levels[0].matrices.as_mut().unwrap()[0].planes[0].width = 4;
        assert!(EncoderUserQm::from_obu(&bad_dim).is_err());
    }

    #[test]
    fn recon_params_with_user_qm_applies_only_up_to_8x8_and_is_thread_safe() {
        let obu = parse_qm_level(8, true, 52, 44);
        let user_qm = EncoderUserQm::from_obu(&obu).unwrap().unwrap();
        let qm_levels = QmFrameLevels {
            levels_gt8: [8; 3],
            levels_le8: [[8; 3]; 16],
        };
        let check = move |qm: &EncoderUserQm| {
            for (log2, exp_dims) in [
                ((2, 2), Some((8, 8))),
                ((3, 3), Some((8, 8))),
                ((3, 2), Some((8, 4))),
                ((2, 3), Some((4, 8))),
                ((4, 4), None),
                ((4, 3), None),
                ((3, 4), None),
                ((5, 5), None),
            ] {
                for (plane, exp_val) in [(PlaneId::Y, 52u8), (PlaneId::U, 44u8), (PlaneId::V, 44u8)]
                {
                    let (params, _) = recon_params_with_user_qm(
                        120,
                        plane,
                        log2,
                        (TxType::DctDct, false, false),
                        (BitDepth::Eight, Some(qm_levels), QuantizerDeltas::default()),
                        Some(qm),
                    )
                    .unwrap();
                    let block_qm = params.qm.unwrap();
                    match exp_dims {
                        Some((w, h)) => {
                            let user = block_qm.user.unwrap();
                            assert_eq!((user.width, user.height), (w, h));
                            assert!(user.values.iter().all(|&v| v == exp_val));
                        }
                        None => {
                            assert!(block_qm.user.is_none(), "block {log2:?} must use built-in");
                        }
                    }
                }
            }
            let (idtx, _) = recon_params_with_user_qm(
                120,
                PlaneId::Y,
                (3, 3),
                (TxType::Idtx, false, false),
                (BitDepth::Eight, Some(qm_levels), QuantizerDeltas::default()),
                Some(qm),
            )
            .unwrap();
            assert!(idtx.qm.is_none());

            let (plain, _) = recon_params(
                120,
                PlaneId::Y,
                (3, 3),
                (TxType::DctDct, false, false),
                (BitDepth::Eight, Some(qm_levels), QuantizerDeltas::default()),
            )
            .unwrap();
            assert!(plain.qm.unwrap().user.is_none());
        };

        check(&user_qm);
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let qm = user_qm.clone();
                std::thread::spawn(move || check(&qm))
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
    }
}
