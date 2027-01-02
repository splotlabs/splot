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
use crate::frame::{SourceFrame, by_depth};
use crate::headers::{ObuLayerScope, encode_quantizer_matrix_obu};
use splot_core::headers::quantizer_matrix::{
    FundamentalQmTransform, QuantizerMatrixLevel, QuantizerMatrixObu, UserDefinedQmPlane,
    UserDefinedQmTransform,
};
use splot_core::headers::sequence::ChromaFormatIdc;
use splot_core::types::ExtendedLayerId;
use splot_recon::{BitDepth, DequantBlockParams, PlaneSlice, QmDequant, QmUserPlane, ReconSample};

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
    adaptive: bool,
    obu: QuantizerMatrixObu,
    pub(crate) facade: EncoderUserQm,
}

/// Content frequency-spectrum summary of a source frame (8-bit normalized Q4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FrameQmSpectrum {
    /// Mean 2D Laplacian high-frequency energy in Q4 (`256` ≈ `16.0` on 8-bit).
    hf_q4: u32,
    /// Diagonal-to-cardinal gradient ratio in Q8 (`320` ≈ isotropic).
    oblique_q8: u32,
}

impl Default for FrameQmSpectrum {
    fn default() -> Self {
        Self {
            hf_q4: 256,
            oblique_q8: 320,
        }
    }
}

impl FrameQmSpectrum {
    /// Analyzes the visible luma frequency spectrum of `source` (8-bit or 10-bit).
    #[cold]
    #[inline(never)]
    pub(crate) fn from_source(source: &SourceFrame) -> Self {
        let bit_depth = source.bit_depth();
        by_depth!(source.depth_views(), views => {
            views[0].map_or_else(Self::default, |luma| analyze_luma_spectrum(luma, bit_depth))
        })
    }

    #[cold]
    #[inline(never)]
    fn adapt_params(self, psnr: bool) -> (usize, usize) {
        let (base_beta, min_beta, max_beta, min_scale, max_scale) = if psnr {
            (PSNR_BETA_DIAG_PCT, 8usize, 25usize, 224u32, 288u32)
        } else {
            (XPSNR_BETA_DIAG_PCT, 20usize, 50usize, 192u32, 336u32)
        };
        let hf = self.hf_q4.clamp(64, 640);
        let scale_q8 = if hf <= 256 {
            min_scale + ((hf - 64) * (256 - min_scale) + 96) / 192
        } else {
            256 + ((hf - 256) * (max_scale - 256) + 192) / 384
        };
        let oblique_delta = ((i64::from(self.oblique_q8) - 320) * 10 / 128).clamp(-10, 12);
        let beta_pct =
            (base_beta as i64 + oblique_delta).clamp(min_beta as i64, max_beta as i64) as usize;
        (scale_q8 as usize, beta_pct)
    }
}

#[cold]
#[inline(never)]
fn analyze_luma_spectrum<T: ReconSample>(
    luma: PlaneSlice<'_, T>,
    bit_depth: BitDepth,
) -> FrameQmSpectrum {
    let (width, height) = (luma.width(), luma.height());
    if width < 3 || height < 3 {
        return FrameQmSpectrum::default();
    }
    let step = if width * height > 1280 * 720 { 2 } else { 1 };
    let (mut sum_h, mut sum_v, mut sum_d, mut sum_hf, mut count) = (0u64, 0u64, 0u64, 0u64, 0u64);
    for y in (1..height - 1).step_by(step) {
        let up = &luma.row(y - 1)[..width];
        let mid = &luma.row(y)[..width];
        let down = &luma.row(y + 1)[..width];
        for ((w_up, w_mid), w_dn) in up
            .windows(3)
            .zip(mid.windows(3))
            .zip(down.windows(3))
            .step_by(step)
        {
            let center = i32::from(w_mid[1].to_u16());
            let left = i32::from(w_mid[0].to_u16());
            let right = i32::from(w_mid[2].to_u16());
            let above = i32::from(w_up[1].to_u16());
            let below = i32::from(w_dn[1].to_u16());
            sum_h += u64::from(right.abs_diff(center));
            sum_v += u64::from(below.abs_diff(center));
            sum_d += u64::from(i32::from(w_dn[2].to_u16()).abs_diff(center))
                + u64::from(i32::from(w_dn[0].to_u16()).abs_diff(center));
            sum_hf += u64::from((4 * center - left - right - above - below).unsigned_abs());
            count += 1;
        }
    }
    spectrum_from_sums((sum_h + sum_v, sum_d, sum_hf, count), bit_depth)
}

#[cold]
#[inline(never)]
fn spectrum_from_sums(
    (hv, sum_d, sum_hf, count): (u64, u64, u64, u64),
    bit_depth: BitDepth,
) -> FrameQmSpectrum {
    if count == 0 {
        return FrameQmSpectrum::default();
    }
    let denom = count << u32::from(bit_depth.bits().saturating_sub(8));
    let hf_q4 = ((sum_hf * 16 + (denom >> 1)) / denom).min(u64::from(u32::MAX)) as u32;
    let oblique_q8 = (sum_d * 256 + (hv >> 1))
        .checked_div(hv)
        .map_or(320, |v| v.clamp(128, 640) as u32);
    FrameQmSpectrum { hf_q4, oblique_q8 }
}

impl UserQmConfig {
    /// Bitmask of declared levels `0..15` present in this QM OBU.
    pub(crate) const fn available_mask(&self) -> u16 {
        self.available_mask
    }

    /// Whether this config adapts to key/RAS frame frequency content.
    pub(crate) const fn is_adaptive(&self) -> bool {
        self.adaptive
    }

    /// Builds the active user QM config when `preset.quant_matrices == 4` and
    /// screen-content tools (`palette || integer_mv`) are inactive.
    pub(crate) fn for_preset(
        preset: &PresetParams,
        chroma: ChromaFormatIdc,
    ) -> Result<Option<Self>> {
        (preset.quant_matrices == 4 && !preset.palette && !preset.integer_mv)
            .then(|| {
                let mut qm = Self::default_for_tuning(chroma, preset.is_psnr_qm())?;
                qm.adaptive = true;
                Ok(qm)
            })
            .transpose()
    }

    /// Adapts this user QM ladder smoothly to `source`'s frequency spectrum.
    #[cold]
    #[inline(never)]
    pub(crate) fn adapt_for_source(
        &self,
        source: &SourceFrame,
        chroma: ChromaFormatIdc,
        psnr: bool,
    ) -> Result<Self> {
        let mut qm = Self::for_spectrum(chroma, psnr, FrameQmSpectrum::from_source(source))?;
        qm.adaptive = self.adaptive;
        Ok(qm)
    }

    /// Returns a newly adapted [`UserQmConfig`] on random-access / restricted
    /// switch frames when `base` is adaptive; `None` otherwise.
    #[cold]
    #[inline(never)]
    pub(crate) fn adapt_for_frame(
        base: Option<&Self>,
        source: &SourceFrame,
        chroma: ChromaFormatIdc,
        psnr: bool,
        plan: &GopFrame,
    ) -> Result<Option<std::sync::Arc<Self>>> {
        if !plan.is_random_access() && plan.switch != Some(SwitchKind::Restricted) {
            return Ok(None);
        }
        let Some(base) = base.filter(|qm| qm.is_adaptive()) else {
            return Ok(None);
        };
        Ok(Some(std::sync::Arc::new(
            base.adapt_for_source(source, chroma, psnr)?,
        )))
    }

    /// Builds the 5-level anisotropic CSF (`!psnr`) or PSNR (`psnr`) custom
    /// ladder across levels `10..=14` (`qm_bit_map = 0x7C00`).
    #[cold]
    #[inline(never)]
    pub(crate) fn default_for_tuning(chroma: ChromaFormatIdc, psnr: bool) -> Result<Self> {
        Self::for_spectrum(chroma, psnr, FrameQmSpectrum::default())
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn for_spectrum(
        chroma: ChromaFormatIdc,
        psnr: bool,
        spectrum: FrameQmSpectrum,
    ) -> Result<Self> {
        let chroma_present = !chroma.is_monochrome();
        let (scale_q8, beta_pct) = spectrum.adapt_params(psnr);
        let (base_luma, base_chroma) = if psnr {
            (PSNR_LUMA_SLOPES, PSNR_CHROMA_SLOPES)
        } else {
            (XPSNR_LUMA_SLOPES, XPSNR_CHROMA_SLOPES)
        };
        let scale_slope = |s: usize| (s * scale_q8 + 128) >> 8;
        let levels = USER_QM_LEVELS
            .into_iter()
            .enumerate()
            .map(|(idx, level)| {
                let luma_slope = scale_slope(base_luma[idx]);
                let chroma_slope = scale_slope(base_chroma[idx]);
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
            adaptive: false,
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
            let r2 = fx * fx + fy * fy;
            let weight = if r2 == 0 || (pin_inner_core && r2 <= 4) {
                BASE_WEIGHT
            } else {
                let eff = r_eff_q8(fx, fy, beta_pct);
                let eff = if !pin_inner_core && r2 <= 2 {
                    eff / 2
                } else {
                    eff
                };
                BASE_WEIGHT + (eff * slope + max_r_eff / 2) / max_r_eff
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn synthetic_frame(bit_depth: BitDepth, textured: bool) -> SourceFrame {
        let mut cfg = Config::new(64, 64);
        cfg.bit_depth = bit_depth;
        let shift = u32::from(bit_depth.bits() - 8);
        let sizes = cfg.plane_sizes().unwrap();
        let planes = core::array::from_fn(|p| {
            let sz = sizes[p];
            (0..sz.height())
                .flat_map(|y| {
                    (0..sz.width()).map(move |x| {
                        let v = if p > 0 {
                            128u16
                        } else if textured {
                            if (x + y) % 2 == 0 { 210 } else { 50 }
                        } else {
                            (100 + ((x + y) / 4) as u16).min(240)
                        };
                        v << shift
                    })
                })
                .collect()
        });
        SourceFrame::new(&cfg, 0, planes).unwrap()
    }

    #[test]
    fn content_adaptive_user_qm_responds_to_spectrum_and_preserves_invariants() {
        let smooth8 = synthetic_frame(BitDepth::Eight, false);
        let smooth10 = synthetic_frame(BitDepth::Ten, false);
        let tex8 = synthetic_frame(BitDepth::Eight, true);
        let tex10 = synthetic_frame(BitDepth::Ten, true);
        assert_eq!(
            FrameQmSpectrum::from_source(&smooth8),
            FrameQmSpectrum::from_source(&smooth10)
        );
        assert_eq!(
            FrameQmSpectrum::from_source(&tex8),
            FrameQmSpectrum::from_source(&tex10)
        );
        let sp_smooth = FrameQmSpectrum::from_source(&smooth8);
        let sp_tex = FrameQmSpectrum::from_source(&tex8);
        assert!(sp_tex.hf_q4 > sp_smooth.hf_q4 * 4);
        for psnr in [false, true] {
            let qm_smooth =
                UserQmConfig::for_spectrum(ChromaFormatIdc::Yuv420, psnr, sp_smooth).unwrap();
            let qm_tex = UserQmConfig::for_spectrum(ChromaFormatIdc::Yuv420, psnr, sp_tex).unwrap();
            let corner = |qm: &UserQmConfig, lvl_idx: usize| {
                qm.obu.levels[lvl_idx].matrices.as_ref().unwrap()[0].planes[0].values[63]
            };
            assert!(
                corner(&qm_tex, 0) > corner(&qm_smooth, 0),
                "psnr={psnr}: textured corner {} should exceed smooth {}",
                corner(&qm_tex, 0),
                corner(&qm_smooth, 0)
            );
            for qm in [&qm_smooth, &qm_tex] {
                assert!(corner(qm, 0) >= corner(qm, 4));
                for lvl in &qm.obu.levels {
                    let mats = lvl.matrices.as_ref().unwrap();
                    let y8 = &mats[0].planes[0].values;
                    assert_eq!(y8[0], BASE_WEIGHT as u8);
                    assert!(y8.iter().all(|&w| (30..=128).contains(&w)));
                    for r in 0..8 {
                        for c in 0..8 {
                            assert_eq!(y8[r * 8 + c], y8[c * 8 + r]);
                        }
                    }
                    let uv84 = &mats[1].planes[1].values;
                    let uv48 = &mats[2].planes[1].values;
                    for r in 0..4 {
                        for c in 0..8 {
                            assert_eq!(uv84[r * 8 + c], uv48[c * 4 + r]);
                        }
                    }
                }
            }
        }
        let mut preset = *crate::test_support::tool_row(6);
        preset.quant_matrices = 4;
        let auto = UserQmConfig::for_preset(&preset, ChromaFormatIdc::Yuv420)
            .unwrap()
            .unwrap();
        assert!(auto.is_adaptive());
        let fixed = UserQmConfig::from_obu(
            USER_QM_LEVEL,
            builtin_as_user_obu(&USER_QM_LEVELS, ChromaFormatIdc::Yuv420),
        )
        .unwrap();
        assert!(!fixed.is_adaptive());
    }
}
