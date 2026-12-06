// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! User-defined quantizer matrices (§ 5.13, § 5.4.11, § 7.14.4) for the
//! encoder facade.

use std::sync::Arc;

use splot_core::headers::quantizer_matrix::{
    FundamentalQmTransform, NUM_CUSTOM_QMS, QuantizerMatrixObu,
};
use splot_recon::QmUserPlane;

use super::{EncoderSyntaxError, Result};
use splot_decode::codec_shared::tile_payload::general_intra_residual::{
    FrameUserQmLevel, FrameUserQmLevels, FrameUserQmScope,
};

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
        let expected_planes: u8 = if obu.chroma_info_present { 3 } else { 1 };
        if obu.num_planes != expected_planes {
            return Err(EncoderSyntaxError::Unsupported(
                "user quantizer matrix plane count",
            ));
        }
        if usize::from(obu.qm_bit_map) >= (1usize << NUM_CUSTOM_QMS) {
            return Err(EncoderSyntaxError::Unsupported(
                "user quantizer matrix bitmap",
            ));
        }
        let expected_bits: Vec<u8> = (0..NUM_CUSTOM_QMS as u8)
            .filter(|&bit| obu.qm_bit_map & (1u16 << bit) != 0)
            .collect();
        if obu.levels.len() != expected_bits.len() {
            return Err(EncoderSyntaxError::Unsupported(
                "user quantizer matrix level count",
            ));
        }
        let mut levels: [Option<FrameUserQmLevel>; NUM_CUSTOM_QMS] = core::array::from_fn(|_| None);
        let mut any = false;
        for (level, expected_level) in obu.levels.iter().zip(expected_bits) {
            if level.level != expected_level {
                return Err(EncoderSyntaxError::Unsupported(
                    "user quantizer matrix level",
                ));
            }
            let matrices = match (level.is_default, level.matrices.as_ref()) {
                (true, None) => continue,
                (false, Some(matrices)) => matrices,
                _ => {
                    return Err(EncoderSyntaxError::Unsupported(
                        "user quantizer matrix default flag",
                    ));
                }
            };
            if matrices.len() != FundamentalQmTransform::ALL.len() {
                return Err(EncoderSyntaxError::Unsupported(
                    "user quantizer matrix transform count",
                ));
            }
            let mut transforms: [[Option<QmUserPlane>; 3]; 3] =
                core::array::from_fn(|_| core::array::from_fn(|_| None));
            for (t, matrix) in matrices.iter().enumerate() {
                if matrix.transform != FundamentalQmTransform::ALL[t] {
                    return Err(EncoderSyntaxError::Unsupported(
                        "user quantizer matrix transform order",
                    ));
                }
                let (exp_w, exp_h) = matrix.transform.dimensions();
                if matrix.planes.len() != usize::from(obu.num_planes) {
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
            levels[usize::from(level.level)] = Some(FrameUserQmLevel { transforms });
            any = true;
        }
        Ok(any.then(|| Self(Arc::new(levels))))
    }

    #[inline]
    pub(super) fn install_scope(user_qm: Option<&Self>) -> Option<FrameUserQmScope> {
        user_qm.map(install_scope_cold)
    }
}

#[cold]
#[inline(never)]
fn install_scope_cold(user_qm: &EncoderUserQm) -> FrameUserQmScope {
    FrameUserQmScope::install(Some(Arc::clone(&user_qm.0)))
}

#[cfg(test)]
mod tests {
    use splot_core::bitio::BitReader;
    use splot_core::headers::quantizer_matrix::parse_quantizer_matrix;
    use splot_core::span::ByteOffset;
    use splot_core::write::BitWriter;
    use splot_recon::{BitDepth, PlaneId, QmFrameLevels, QuantizerDeltas};

    use super::*;
    use crate::encoder_syntax::{TxType, recon_params, recon_params_with_user_qm};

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

        let mut dup_transform = parse_qm_level(3, false, 40, 40);
        let first = dup_transform.levels[0].matrices.as_ref().unwrap()[0].clone();
        dup_transform.levels[0].matrices.as_mut().unwrap()[1] = first;
        assert!(EncoderUserQm::from_obu(&dup_transform).is_err());

        let mut reordered_transform = parse_qm_level(3, false, 40, 40);
        reordered_transform.levels[0]
            .matrices
            .as_mut()
            .unwrap()
            .swap(0, 1);
        assert!(EncoderUserQm::from_obu(&reordered_transform).is_err());

        let mut bad_bitmap = parse_qm_level(3, false, 40, 40);
        bad_bitmap.qm_bit_map = (1u16 << 3) | (1u16 << 4);
        assert!(EncoderUserQm::from_obu(&bad_bitmap).is_err());

        let mut dup_level = parse_qm_level(3, false, 40, 40);
        dup_level.qm_bit_map = (1u16 << 3) | (1u16 << 4);
        let copy = dup_level.levels[0].clone();
        dup_level.levels.push(copy);
        assert!(EncoderUserQm::from_obu(&dup_level).is_err());

        let mut bad_chroma_planes = parse_qm_level(3, true, 40, 40);
        bad_chroma_planes.levels[0].matrices.as_mut().unwrap()[0]
            .planes
            .truncate(1);
        assert!(EncoderUserQm::from_obu(&bad_chroma_planes).is_err());

        let mut bad_num_planes = parse_qm_level(3, true, 40, 40);
        bad_num_planes.num_planes = 1;
        assert!(EncoderUserQm::from_obu(&bad_num_planes).is_err());

        let mut bad_default_with_data = parse_qm_level(3, false, 40, 40);
        bad_default_with_data.levels[0].is_default = true;
        assert!(EncoderUserQm::from_obu(&bad_default_with_data).is_err());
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

    #[test]
    fn recon_params_for_segment_resolves_per_segment_levels() {
        let mut levels_le8 = [[0u8; 3]; 16];
        levels_le8[0] = [8, 8, 8];
        levels_le8[3] = [6, 7, 9];
        levels_le8[14] = [11, 12, 13];
        let qm_levels = QmFrameLevels {
            levels_gt8: [4, 5, 6],
            levels_le8,
        };
        let level_for = |seg: u8, plane: PlaneId, log2: (u32, u32)| {
            crate::encoder_syntax::recon_params_for_segment(
                120,
                plane,
                log2,
                (TxType::DctDct, false, false),
                (BitDepth::Eight, Some(qm_levels), QuantizerDeltas::default()),
                None,
                seg,
            )
            .unwrap()
            .0
            .qm
            .map(|q| q.seg_level)
        };
        assert_eq!(level_for(0, PlaneId::Y, (3, 3)), Some(8));
        assert_eq!(level_for(3, PlaneId::Y, (3, 3)), Some(6));
        assert_eq!(level_for(3, PlaneId::U, (2, 2)), Some(7));
        assert_eq!(level_for(3, PlaneId::V, (2, 3)), Some(9));
        assert_eq!(level_for(14, PlaneId::Y, (3, 3)), Some(11));
        assert_eq!(level_for(14, PlaneId::V, (3, 2)), Some(13));
        assert_eq!(level_for(14, PlaneId::Y, (4, 4)), Some(4));
        assert_eq!(level_for(3, PlaneId::U, (4, 3)), Some(5));
        assert!(
            crate::encoder_syntax::recon_params_for_segment(
                120,
                PlaneId::Y,
                (3, 3),
                (TxType::DctDct, false, false),
                (BitDepth::Eight, Some(qm_levels), QuantizerDeltas::default()),
                None,
                16,
            )
            .is_err()
        );
    }
}
