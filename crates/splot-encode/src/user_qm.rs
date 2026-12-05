// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! User-defined quantizer matrices (§ 5.13, § 5.4.11, § 7.14.4) for
//! `PresetParams::quant_matrices == 4`.
//!
//! Matrices are emitted in `OBU_QUANTIZATION_MATRIX` before each key frame
//! (and before RAS / restricted SWITCH frames that execute `reset_qm()` per
//! § 5.18.2 / § 6.12). Blocks larger than 8x8 use the built-in AV2 matrix at
//! [`USER_QM_LEVEL`] (§ 7.14.4 `useUserQm`).

use splot_core::headers::frame::{ObuLayerScope, encode_quantizer_matrix_obu};
use splot_core::headers::quantizer_matrix::{
    FundamentalQmTransform, QuantizerMatrixLevel, QuantizerMatrixObu, UserDefinedQmPlane,
    UserDefinedQmTransform,
};
use splot_core::headers::sequence::ChromaFormatIdc;
use splot_core::types::ExtendedLayerId;
use splot_decode::encoder_syntax::{EncoderUserQm, FrameStart};
use splot_recon::{DequantBlockParams, QmDequant, QmUserPlane};

use crate::error::{Error, Result};
use crate::gop::{GopFrame, SwitchKind};
use crate::intra_frame::coding;
use crate::preset::PresetParams;
use crate::rate_control::FrameType;
use crate::tile_writer::TileWriterError;

/// Custom quantizer-matrix level used by `PresetParams::quant_matrices == 4`.
///
/// Sits in the middle of `0..15` so blocks larger than 8x8 (which fall back to
/// the built-in `Quantizer_Matrix[8]` table per § 7.14.4) share a gentle tilt
/// with the user-defined `<= 8x8` matrices.
pub(crate) const USER_QM_LEVEL: u8 = 8;

/// Radial frequency-tilt slopes at `(fx, fy) = (7, 7)` (`r^2 = 98`):
/// `w(row, col) = 32 + round(r^2 * slope / 98)`, where `fx = col * (8 / w)`
/// and `fy = row * (8 / h)`.
///
/// Luma tilts from `32` (DC identity) to `72`; chroma tilts more gently from
/// `32` to `56`. Every weight stays `>= 32`, preserving `q2 >= 8 * dqDenom` at
/// every lossy `qindex`.
const LUMA_RADIAL_SLOPE: usize = 40;
const CHROMA_RADIAL_SLOPE: usize = 24;
const MAX_RADIAL_R2: usize = 7 * 7 + 7 * 7;
const BASE_WEIGHT: usize = 32;

/// Active user quantizer-matrix definition and encoder-facade tables.
pub(crate) struct UserQmConfig {
    /// Custom QM level in `0..15` referenced by frame headers.
    pub(crate) level: u8,
    obu: QuantizerMatrixObu,
    pub(crate) facade: EncoderUserQm,
}

impl UserQmConfig {
    /// Builds the active user QM config when `preset.quant_matrices == 4`.
    pub(crate) fn for_preset(
        preset: &PresetParams,
        chroma: ChromaFormatIdc,
    ) -> Result<Option<Self>> {
        (preset.quant_matrices == 4)
            .then(|| {
                if preset.segmentation == 2 {
                    let levels = crate::segmentation::segment_qm_levels(USER_QM_LEVEL);
                    Self::default_for_with_defaults(
                        chroma,
                        &levels.levels[1..usize::from(levels.count)],
                    )
                } else {
                    Self::default_for(chroma)
                }
            })
            .transpose()
    }

    /// Builds the default smooth radial frequency-tilted user matrices at
    /// [`USER_QM_LEVEL`] for `chroma`.
    ///
    /// The 8x8 matrices are symmetric (`qm_8x8_is_symmetric = 1`), the 4x8
    /// matrices are the exact transpose of 8x4 (`qm_4x8_is_transpose_of_8x4 = 1`),
    /// and V matches U (`qm_copy_from_previous_plane = 1`).
    #[cold]
    #[inline(never)]
    pub(crate) fn default_for(chroma: ChromaFormatIdc) -> Result<Self> {
        Self::default_for_with_defaults(chroma, &[])
    }

    /// Like [`Self::default_for`], additionally declaring `extra_defaults`
    /// (`qm_is_default_flag = 1`, § 5.13) so per-segment QM headers satisfy
    /// § 7.3.8.9 availability.
    #[cold]
    #[inline(never)]
    fn default_for_with_defaults(chroma: ChromaFormatIdc, extra_defaults: &[u8]) -> Result<Self> {
        let chroma_present = !chroma.is_monochrome();
        let transforms = FundamentalQmTransform::ALL
            .into_iter()
            .map(|transform| {
                let (w, h) = transform.dimensions();
                let y = radial_plane(usize::from(w), usize::from(h), LUMA_RADIAL_SLOPE);
                let planes = if chroma_present {
                    let uv = radial_plane(usize::from(w), usize::from(h), CHROMA_RADIAL_SLOPE);
                    vec![y, uv.clone(), uv]
                } else {
                    vec![y]
                };
                UserDefinedQmTransform::new(transform, planes)
            })
            .collect();
        let mut bit_map = 1u16 << USER_QM_LEVEL;
        let mut levels = vec![QuantizerMatrixLevel::user_defined(
            USER_QM_LEVEL,
            transforms,
        )];
        for &level in extra_defaults {
            if level != USER_QM_LEVEL && bit_map & (1u16 << level) == 0 {
                bit_map |= 1u16 << level;
                levels.push(QuantizerMatrixLevel::default_level(level));
            }
        }
        levels.sort_by_key(|entry| entry.level);
        let obu = QuantizerMatrixObu::new(bit_map, chroma_present, levels);
        Self::from_obu(USER_QM_LEVEL, obu)
    }

    /// Builds a [`UserQmConfig`] from an arbitrary `QuantizerMatrixObu`
    /// defining `level`.
    #[cold]
    #[inline(never)]
    pub(crate) fn from_obu(level: u8, obu: QuantizerMatrixObu) -> Result<Self> {
        let facade = EncoderUserQm::from_obu(&obu)
            .map_err(coding("user quantizer matrix"))?
            .ok_or(Error::Unsupported {
                what: "user quantizer matrix without user data",
            })?;
        Ok(Self { level, obu, facade })
    }

    /// Encodes the `OBU_QUANTIZATION_MATRIX` when `plan` triggers `reset_qm()`
    /// (key frame, RAS frame, or restricted SWITCH frame per § 5.18.2 / § 6.12).
    #[cold]
    #[inline(never)]
    pub(crate) fn obu_for_frame(
        &self,
        chroma: ChromaFormatIdc,
        xlayer: ExtendedLayerId,
        plan: &GopFrame,
    ) -> Result<Vec<u8>> {
        if plan.frame_type == FrameType::Key
            || matches!(plan.switch, Some(SwitchKind::Ras | SwitchKind::Restricted))
        {
            self.encode_obu(
                chroma,
                ObuLayerScope {
                    xlayer,
                    mlayer: plan.mlayer,
                    tlayer: plan.tlayer,
                },
            )
        } else {
            Ok(Vec::new())
        }
    }

    /// Encodes the `OBU_QUANTIZATION_MATRIX` for `chroma` in `scope`.
    #[cold]
    #[inline(never)]
    pub(crate) fn encode_obu(
        &self,
        chroma: ChromaFormatIdc,
        scope: ObuLayerScope,
    ) -> Result<Vec<u8>> {
        encode_quantizer_matrix_obu(chroma, scope, &self.obu)
            .map_err(coding("user quantizer matrix OBU"))
    }
}

/// Resolves the frame-header `qm_level`, preferring active user QM over
/// `tx_choice::qm_level`.
pub(crate) fn frame_qm_level(
    user_qm: Option<&UserQmConfig>,
    preset: &PresetParams,
    qindex: u32,
    bit_depth: splot_recon::BitDepth,
) -> Option<u8> {
    user_qm.map_or_else(
        || crate::tx_choice::qm_level(preset, qindex, bit_depth),
        |qm| Some(qm.level),
    )
}

/// Encodes the QM OBU for `plan` when user QM or extended per-segment QM is
/// active (§ 5.13, § 7.3.8.9).
pub(crate) fn obu_for_frame(
    user_qm: Option<&UserQmConfig>,
    preset: &PresetParams,
    chroma: ChromaFormatIdc,
    xlayer: ExtendedLayerId,
    plan: &GopFrame,
) -> Result<Vec<u8>> {
    if let Some(qm) = user_qm {
        qm.obu_for_frame(chroma, xlayer, plan)
    } else if preset.segmentation == 2 && preset.quant_matrices > 0 {
        default_reset_obu_for_frame(chroma, xlayer, plan)
    } else {
        Ok(Vec::new())
    }
}

/// Emits the 2-byte reset-to-defaults `OBU_QUANTIZATION_MATRIX`
/// (`qm_bit_map = 0`, § 5.13) before key / RAS / restricted SWITCH frames so
/// built-in per-segment QM levels satisfy § 7.3.8.9 availability.
#[cold]
#[inline(never)]
fn default_reset_obu_for_frame(
    chroma: ChromaFormatIdc,
    xlayer: ExtendedLayerId,
    plan: &GopFrame,
) -> Result<Vec<u8>> {
    if plan.frame_type == FrameType::Key
        || matches!(plan.switch, Some(SwitchKind::Ras | SwitchKind::Restricted))
    {
        let obu = QuantizerMatrixObu::new(0, !chroma.is_monochrome(), Vec::new());
        encode_quantizer_matrix_obu(
            chroma,
            ObuLayerScope {
                xlayer,
                mlayer: plan.mlayer,
                tlayer: plan.tlayer,
            },
            &obu,
        )
        .map_err(coding("default quantizer matrix OBU"))
    } else {
        Ok(Vec::new())
    }
}

/// Attaches active user QM planes to `initial`, or returns `initial` untouched.
pub(crate) fn attach_frame_start(
    user_qm: Option<&UserQmConfig>,
    initial: FrameStart,
) -> FrameStart {
    match user_qm {
        Some(qm) => initial.with_user_qm(Some(qm.facade.clone())),
        None => initial,
    }
}

#[cold]
#[inline(never)]
fn radial_plane(w: usize, h: usize, slope: usize) -> UserDefinedQmPlane {
    let mut values = Vec::with_capacity(w * h);
    let sx = 8 / w;
    let sy = 8 / h;
    for row in 0..h {
        let fy = row * sy;
        for col in 0..w {
            let fx = col * sx;
            let r2 = fx * fx + fy * fy;
            let weight = BASE_WEIGHT + (r2 * slope + MAX_RADIAL_R2 / 2) / MAX_RADIAL_R2;
            values.push(weight as u8);
        }
    }
    UserDefinedQmPlane::new(w as u8, h as u8, values)
}

/// Resolves the row-major raster quantization-matrix weights of `params`
/// (built-in or user-defined), using `buf_4x4` when subsampling an 8x8 user
/// matrix for a 4x4 block (§ 7.14.4).
#[inline]
pub(crate) fn resolve_block_weights<'a>(
    params: &'a DequantBlockParams,
    buf_4x4: &'a mut [u8; 16],
) -> core::result::Result<Option<&'a [u8]>, TileWriterError> {
    match &params.qm {
        Some(qm) => Ok(Some(resolve_qm_weights(
            qm,
            (params.tx_width, params.tx_height),
            buf_4x4,
        )?)),
        None => Ok(None),
    }
}

#[cold]
#[inline(never)]
fn resolve_qm_weights<'a>(
    qm: &'a QmDequant,
    (tx_width, tx_height): (usize, usize),
    buf_4x4: &'a mut [u8; 16],
) -> core::result::Result<&'a [u8], TileWriterError> {
    match &qm.user {
        Some(user) => block_user_weights(user, tx_width, tx_height, buf_4x4),
        None => qm
            .built_in_weights(tx_width * tx_height)
            .ok_or(TileWriterError::Unsupported("quantizer matrix bounds")),
    }
}

/// Resolves the row-major raster weights of a § 7.14.4 `useUserQm` block
/// (`tw <= 8 && th <= 8`).
///
/// For `4x4` blocks, subsamples the `8x8` fundamental user plane at
/// `(row * 2, col * 2)` into `buf_4x4` per § 7.14.4 (`qi = i * 8 / th`,
/// `qj = j * 8 / tw`). For `8x8`, `8x4`, and `4x8`, borrows `user.values`
/// directly.
#[cold]
#[inline(never)]
pub(crate) fn block_user_weights<'a>(
    user: &'a QmUserPlane,
    tx_width: usize,
    tx_height: usize,
    buf_4x4: &'a mut [u8; 16],
) -> core::result::Result<&'a [u8], TileWriterError> {
    if tx_width == 4 && tx_height == 4 {
        if user.width != 8 || user.height != 8 || user.values.len() != 64 {
            return Err(TileWriterError::Unsupported("user quantizer matrix shape"));
        }
        for row in 0..4 {
            for col in 0..4 {
                buf_4x4[row * 4 + col] = user.values[row * 16 + col * 2];
            }
        }
        return Ok(&buf_4x4[..]);
    }
    if user.width == tx_width
        && user.height == tx_height
        && user.values.len() == tx_width * tx_height
    {
        return Ok(&user.values[..]);
    }
    Err(TileWriterError::Unsupported("user quantizer matrix shape"))
}

/// Builds a `QuantizerMatrixObu` carrying the AV2 § 9.4 built-in default
/// `8x8`, `8x4`, and `4x8` matrices of `level` as user-defined matrices.
#[cfg(test)]
pub(crate) fn builtin_as_user_obu(level: u8, chroma: ChromaFormatIdc) -> QuantizerMatrixObu {
    use splot_decode::encoder_syntax::{TxType, recon_params};
    use splot_recon::{BitDepth, PlaneId, QmFrameLevels, QuantizerDeltas};

    let qm_levels = QmFrameLevels {
        levels_gt8: [level; 3],
        levels_le8: [[level; 3]; 16],
    };
    let planes: &[PlaneId] = if chroma.is_monochrome() {
        &[PlaneId::Y]
    } else {
        &[PlaneId::Y, PlaneId::U, PlaneId::V]
    };
    let transforms = FundamentalQmTransform::ALL
        .into_iter()
        .map(|transform| {
            let (w, h) = transform.dimensions();
            let log2 = (u32::from(w).ilog2(), u32::from(h).ilog2());
            let plane_entries = planes
                .iter()
                .map(|&plane| {
                    let (params, _) = recon_params(
                        120,
                        plane,
                        log2,
                        (TxType::DctDct, false, false),
                        (BitDepth::Eight, Some(qm_levels), QuantizerDeltas::default()),
                    )
                    .unwrap();
                    let weights = params
                        .qm
                        .unwrap()
                        .built_in_weights(usize::from(w) * usize::from(h))
                        .unwrap()
                        .to_vec();
                    UserDefinedQmPlane::new(w, h, weights)
                })
                .collect();
            UserDefinedQmTransform::new(transform, plane_entries)
        })
        .collect();
    QuantizerMatrixObu::new(
        1u16 << level,
        !chroma.is_monochrome(),
        vec![QuantizerMatrixLevel::user_defined(level, transforms)],
    )
}
