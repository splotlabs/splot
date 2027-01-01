// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! User-defined quantizer matrices (§ 5.13, § 5.4.11, § 7.14.4) for
//! `PresetParams::quant_matrices == 4`.
//!
//! Matrices are emitted in `OBU_QUANTIZATION_MATRIX` before each key frame
//! (and before RAS / restricted SWITCH frames that execute `reset_qm()` per
//! § 5.18.2 / § 6.12). Blocks larger than 8x8 use the built-in AV2 matrix at
//! [`USER_QM_LEVEL`] (§ 7.14.4 `useUserQm`).

use crate::encoder_syntax::{EncoderUserQm, FrameStart};
use crate::headers::{ObuLayerScope, encode_quantizer_matrix_obu};
use splot_core::headers::quantizer_matrix::{
    FundamentalQmTransform, QuantizerMatrixLevel, QuantizerMatrixObu, UserDefinedQmPlane,
    UserDefinedQmTransform,
};
use splot_core::headers::sequence::ChromaFormatIdc;
use splot_core::types::ExtendedLayerId;
use splot_recon::{DequantBlockParams, QmDequant, QmUserPlane};

use crate::error::{Error, Result};
use crate::gop::{GopFrame, SwitchKind};
use crate::intra_frame::coding;
use crate::preset::PresetParams;
use crate::tile_writer::TileWriterError;

/// Default reference level inside [`USER_QM_LEVELS`] for `quant_matrices == 4`.
pub(crate) const USER_QM_LEVEL: u8 = 12;

/// Multi-level custom QM ladder (`10..=14`, matching `qm_bit_map = 0x7C00`)
/// emitted for `quant_matrices == 4`.
pub(crate) const USER_QM_LEVELS: [u8; 5] = [10, 11, 12, 13, 14];

/// Bitmask declaring [`USER_QM_LEVELS`] in `OBU_QUANTIZATION_MATRIX`.
pub(crate) const USER_QM_BIT_MAP: u16 = 0x7C00;

/// Minimum allowed weight preserving `Step::new` (`q2 >= 8 * dq_denom`) at
/// every lossy `qindex >= 1`, and maximum allowed weight preventing `IDTX`/1D
/// bias.
const MIN_USER_QM_WEIGHT: usize = 30;
const MAX_USER_QM_WEIGHT: usize = 128;
const BASE_WEIGHT: usize = 32;
const XPSNR_BETA_DIAG_PCT: usize = 35;
const PSNR_BETA_DIAG_PCT: usize = 15;
const XPSNR_LUMA_SLOPES: [usize; 5] = [24, 19, 14, 9, 4];
const XPSNR_CHROMA_SLOPES: [usize; 5] = [26, 21, 16, 11, 6];
const PSNR_LUMA_SLOPES: [usize; 5] = [6, 5, 3, 2, 0];
const PSNR_CHROMA_SLOPES: [usize; 5] = [14, 11, 8, 5, 2];

/// Active user quantizer-matrix definition and encoder-facade tables.
pub(crate) struct UserQmConfig {
    /// Default fallback QM level in `0..15` referenced when a single-level
    /// custom OBU is provided.
    pub(crate) level: u8,
    available_mask: u16,
    obu: QuantizerMatrixObu,
    pub(crate) facade: EncoderUserQm,
}

impl UserQmConfig {
    /// Bitmask of declared levels `0..15` present in this QM OBU.
    pub(crate) const fn available_mask(&self) -> u16 {
        self.available_mask
    }

    /// Builds the active user QM config when `preset.quant_matrices == 4` and
    /// screen-content tools (`palette || integer_mv`) are inactive.
    pub(crate) fn for_preset(
        preset: &PresetParams,
        chroma: ChromaFormatIdc,
    ) -> Result<Option<Self>> {
        (preset.quant_matrices == 4 && !preset.palette && !preset.integer_mv)
            .then(|| Self::default_for_tuning(chroma, preset.is_psnr_qm()))
            .transpose()
    }

    /// Builds the 5-level anisotropic CSF (`!psnr`) or PSNR (`psnr`) custom
    /// ladder across levels `10..=14` (`qm_bit_map = 0x7C00`).
    #[cold]
    #[inline(never)]
    pub(crate) fn default_for_tuning(chroma: ChromaFormatIdc, psnr: bool) -> Result<Self> {
        let chroma_present = !chroma.is_monochrome();
        let (beta_pct, luma_slopes, chroma_slopes) = if psnr {
            (PSNR_BETA_DIAG_PCT, PSNR_LUMA_SLOPES, PSNR_CHROMA_SLOPES)
        } else {
            (XPSNR_BETA_DIAG_PCT, XPSNR_LUMA_SLOPES, XPSNR_CHROMA_SLOPES)
        };
        let levels = USER_QM_LEVELS
            .into_iter()
            .enumerate()
            .map(|(idx, level)| {
                let luma_slope = luma_slopes[idx];
                let chroma_slope = chroma_slopes[idx];
                let transforms = FundamentalQmTransform::ALL
                    .into_iter()
                    .map(|transform| {
                        let (w, h) = transform.dimensions();
                        let y = anisotropic_plane(
                            usize::from(w),
                            usize::from(h),
                            luma_slope,
                            beta_pct,
                            psnr,
                        );
                        let planes = if chroma_present {
                            let uv = anisotropic_plane(
                                usize::from(w),
                                usize::from(h),
                                chroma_slope,
                                beta_pct,
                                psnr,
                            );
                            vec![y, uv.clone(), uv]
                        } else {
                            vec![y]
                        };
                        UserDefinedQmTransform::new(transform, planes)
                    })
                    .collect();
                QuantizerMatrixLevel::user_defined(level, transforms)
            })
            .collect();
        let obu = QuantizerMatrixObu::new(USER_QM_BIT_MAP, chroma_present, levels);
        Self::from_obu(USER_QM_LEVEL, obu)
    }

    /// Builds a [`UserQmConfig`] from an arbitrary `QuantizerMatrixObu`
    /// defining `level`.
    #[cold]
    #[inline(never)]
    pub(crate) fn from_obu(level: u8, obu: QuantizerMatrixObu) -> Result<Self> {
        let available_mask = obu.qm_bit_map;
        let facade = EncoderUserQm::from_obu(&obu)
            .map_err(coding("user quantizer matrix"))?
            .ok_or(Error::Unsupported {
                what: "user quantizer matrix without user data",
            })?;
        Ok(Self {
            level,
            available_mask,
            obu,
            facade,
        })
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

/// Resolves the frame-header `QmSetLevels` triple via
/// [`crate::tx_choice::frame_qm_levels`].
pub(crate) fn frame_qm_levels(
    user_qm: Option<&UserQmConfig>,
    preset: &PresetParams,
    qindex: u32,
    bit_depth: splot_recon::BitDepth,
    kind: crate::preset::FrameKind,
    chroma: ChromaFormatIdc,
) -> Option<splot_core::headers::frame::QmSetLevels> {
    crate::tx_choice::frame_qm_levels(preset, qindex, bit_depth, kind, chroma, user_qm)
}

/// Declares active matrices before a key frame, RAS frame or restricted
/// SWITCH resets the available levels (§ 5.13, § 7.3.8.9).
pub(crate) fn obu_for_frame(
    user_qm: Option<&UserQmConfig>,
    preset: &PresetParams,
    chroma: ChromaFormatIdc,
    xlayer: ExtendedLayerId,
    plan: &GopFrame,
) -> Result<Vec<u8>> {
    if preset.palette || preset.integer_mv {
        return Ok(Vec::new());
    }
    if !plan.is_random_access() && plan.switch != Some(SwitchKind::Restricted) {
        return Ok(Vec::new());
    }
    let scope = ObuLayerScope {
        xlayer,
        mlayer: plan.mlayer,
        tlayer: plan.tlayer,
    };
    if let Some(qm) = user_qm {
        qm.encode_obu(chroma, scope)
    } else if preset.quant_matrices > 0 {
        let obu = QuantizerMatrixObu::new(0, !chroma.is_monochrome(), Vec::new());
        encode_quantizer_matrix_obu(chroma, scope, &obu)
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

const fn r_eff_q8(fx: usize, fy: usize, beta_pct: usize) -> usize {
    let fx2 = fx * fx;
    let fy2 = fy * fy;
    let r2 = fx2 + fy2;
    let diag_q8 = (256 * 2 * fx2 * fy2 * beta_pct) / ((r2 + 1) * 100);
    r2 * 256 + diag_q8
}

#[cold]
#[inline(never)]
fn anisotropic_plane(
    w: usize,
    h: usize,
    slope: usize,
    beta_pct: usize,
    pin_inner_core: bool,
) -> UserDefinedQmPlane {
    let mut values = Vec::with_capacity(w * h);
    let sx = 8 / w;
    let sy = 8 / h;
    let max_r_eff = r_eff_q8(7, 7, beta_pct);
    for row in 0..h {
        let fy = row * sy;
        for col in 0..w {
            let fx = col * sx;
            let weight = if pin_inner_core && fx * fx + fy * fy <= 4 {
                BASE_WEIGHT
            } else {
                BASE_WEIGHT + (r_eff_q8(fx, fy, beta_pct) * slope + max_r_eff / 2) / max_r_eff
            };
            values.push(weight.clamp(MIN_USER_QM_WEIGHT, MAX_USER_QM_WEIGHT) as u8);
        }
    }
    UserDefinedQmPlane::new(w as u8, h as u8, values)
}

/// Returns the minimum § 7.14.4 quantization-matrix weight of `tx`, or `32`
/// when `using_qmatrix == 0` or the effective level disables QM (`15`).
pub(crate) fn min_block_weight(
    syntax: &crate::encoder_syntax::IntraTileSyntax,
    tx: &crate::encoder_syntax::TransformBlock,
) -> core::result::Result<u8, TileWriterError> {
    let Some(qm) = syntax.quant_matrices() else {
        return Ok(32);
    };
    let (log2_w, log2_h) = crate::encoder_syntax::tx_log2(tx.tx_size)?;
    let (params, _) = crate::encoder_syntax::recon_params_for_segment(
        120,
        crate::intra_frame::plane_id(tx.plane)?,
        (log2_w, log2_h),
        (crate::encoder_syntax::TxType::DctDct, false, false),
        (
            splot_recon::BitDepth::Eight,
            Some(qm),
            splot_recon::QuantizerDeltas::default(),
        ),
        syntax.user_quant_matrices(),
        syntax.leaf_segment_id(),
    )?;
    let mut buf_4x4 = [0u8; 16];
    Ok(resolve_block_weights(&params, &mut buf_4x4)?
        .and_then(|weights| weights.iter().copied().min())
        .unwrap_or(32))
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
/// `8x8`, `8x4`, and `4x8` matrices for every level in `levels` as
/// user-defined matrices.
#[cfg(test)]
pub(crate) fn builtin_as_user_obu(levels: &[u8], chroma: ChromaFormatIdc) -> QuantizerMatrixObu {
    use crate::encoder_syntax::{TxType, recon_params};
    use splot_recon::{BitDepth, PlaneId, QmFrameLevels, QuantizerDeltas};

    let planes: &[PlaneId] = if chroma.is_monochrome() {
        &[PlaneId::Y]
    } else {
        &[PlaneId::Y, PlaneId::U, PlaneId::V]
    };
    let mut bit_map = 0u16;
    let entries = levels
        .iter()
        .map(|&level| {
            bit_map |= 1u16 << level;
            let qm_levels = QmFrameLevels {
                levels_gt8: [level; 3],
                levels_le8: [[level; 3]; 16],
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
            QuantizerMatrixLevel::user_defined(level, transforms)
        })
        .collect();
    QuantizerMatrixObu::new(bit_map, !chroma.is_monochrome(), entries)
}
