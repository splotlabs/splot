// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Fixed-ratio resize of source frames before coding. The resampler is the
//! § 7.13.3.18 stepped `EIGHTTAP_SMOOTH` convolution of scaled references.

use std::collections::BTreeMap;
use std::sync::Arc;

use splot_core::headers::frame::{FrameSize, InterControl, ReferenceHeaderState};
use splot_core::simd::SimdBackend;
use splot_recon::{
    BitDepth, InterpolationFilter, PlaneSize, PlaneSlice, ReconSample, SubpelPredictParams,
    subpel_predict_block_strided_into_with,
};

use crate::config::Config;
use crate::error::{Error, Result};
use crate::frame::{PlaneStorage, SourceFrame, SourcePlanes};
use crate::global_motion::GlobalModels;
use crate::gop::{GopFrame, GopStep};
use crate::hme::FrameMotion;
use crate::intra_frame::reference_pairs;
use crate::lookahead::OpenLoopMotion;

/// Output tile side of one convolution call; at most the 256-sample block limit.
const TILE: usize = 64;
/// `1 << SCALE_SUBPEL_BITS`: one sample in § 7.13.3.18 position units.
const ONE: i64 = 1 << 10;

impl SourceFrame {
    /// Returns the frame resampled to the plane sizes of `config`, using the
    /// SIMD-backed § 7.13.3.18 `EIGHTTAP_SMOOTH` resampler (in multi-step
    /// stages when a side scales by more than 2x down or 16x up).
    ///
    /// # Errors
    /// Returns [`Error::BitDepthMismatch`] when `config.bit_depth` differs
    /// from the frame's bit depth, [`Error::FrameConfigMismatch`] when the
    /// chroma plane count differs, a configuration error from
    /// [`Config::plane_sizes`], or a coding error if resampling or buffer
    /// allocation fails.
    pub fn resized(&self, config: &Config) -> Result<Self> {
        self.resized_with(crate::simd_backend(), config)
    }

    pub(crate) fn resized_with(
        &self,
        backend: Option<SimdBackend>,
        config: &Config,
    ) -> Result<Self> {
        if config.bit_depth != self.bit_depth() {
            return Err(Error::BitDepthMismatch {
                expected: config.bit_depth,
                actual: self.bit_depth(),
            });
        }
        config.with_plane_sizes(|sizes| {
            if sizes.len() != self.plane_sizes().len() {
                return Err(Error::FrameConfigMismatch);
            }
            let backend = backend.ok_or(Error::Unsupported {
                what: "SIMD backend",
            })?;
            let planes = match self.planes() {
                SourcePlanes::Eight(src) => {
                    PlaneStorage::Eight(self.resampled(backend, src, sizes)?)
                }
                SourcePlanes::Ten(src) => PlaneStorage::Ten(self.resampled(backend, src, sizes)?),
            };
            Ok(self.with_planes(sizes, planes))
        })?
    }

    /// The `planes` of this frame resampled to `sizes`.
    fn resampled<T: ReconSample>(
        &self,
        backend: SimdBackend,
        planes: [(&[T], usize); 3],
        sizes: &[PlaneSize],
    ) -> Result<[Vec<T>; 3]> {
        let mut resampled: [Vec<T>; 3] = Default::default();
        let from = planes.iter().zip(self.plane_sizes());
        for ((out, (&(samples, _), &from)), &to) in resampled.iter_mut().zip(from).zip(sizes) {
            *out = resample(backend, samples, from, to, self.bit_depth())?;
        }
        Ok(resampled)
    }

    /// Resamples the frame to coded luma size `(width, height)` for per-frame
    /// resize, preserving its format, bit depth, and pts.
    #[cold]
    #[inline(never)]
    pub(crate) fn resized_to(
        &self,
        backend: Option<SimdBackend>,
        (width, height): (u32, u32),
        config: &Config,
    ) -> Result<Self> {
        let mut target = Config::new(width, height);
        target.bit_depth = config.bit_depth;
        target.chroma = config.chroma;
        self.resized_with(backend, &target)
    }
}

/// Returns `Some(FrameSize)` when `source` differs from the sequence maximum
/// `(max_width, max_height)`, else `None`.
pub(crate) fn frame_size_override(
    source: &SourceFrame,
    (max_width, max_height): (u32, u32),
) -> Option<FrameSize> {
    let luma = source.plane_sizes()[0];
    let (w, h) = (luma.width() as u32, luma.height() as u32);
    (w != max_width || h != max_height).then_some(FrameSize::new(w, h))
}

/// Whether reference `slot` in `refs` has stored dimensions equal to `(width, height)`.
pub(crate) fn ref_slot_matches_size(
    refs: &ReferenceHeaderState,
    slot: u32,
    (width, height): (u32, u32),
) -> bool {
    refs.slot_facts_or_default(slot as usize)
        .is_some_and(|f| f.width == width && f.height == height)
}

/// Whether any reference of `core` has stored dimensions different from
/// `core.frame_size`.
pub(crate) fn any_ref_scaled(
    core: &splot_core::headers::frame::FrameHeaderCore,
    refs: &ReferenceHeaderState,
) -> bool {
    let (Some(size), Some(inter)) = (core.frame_size, core.inter.as_ref()) else {
        return false;
    };
    let count = (inter.num_total_refs.unwrap_or(0) as usize).min(inter.ref_frame_idx.len());
    inter.ref_frame_idx[..count]
        .iter()
        .any(|&slot| !ref_slot_matches_size(refs, slot, (size.width, size.height)))
}

/// Fills `dst` with lookahead global motion models for references whose stored
/// dimensions match the sequence maximum `max_size`.
pub(crate) fn fill_unscaled_global_models(
    dst: &mut [Option<[i32; 6]>],
    plan: &GopFrame,
    inter: Option<&InterControl>,
    refs: &ReferenceHeaderState,
    models: &GlobalModels,
    max_size: (u32, u32),
) {
    let Some(inter) = inter else {
        return;
    };
    for ((model, pair), &slot) in dst
        .iter_mut()
        .zip(reference_pairs(plan, &inter.order_hints))
        .zip(&inter.ref_frame_idx)
    {
        *model = pair
            .filter(|_| ref_slot_matches_size(refs, slot, max_size))
            .and_then(|pair| models.get(&pair)?.model);
    }
}

/// Collects lookahead open-loop motion fields for references whose stored
/// dimensions match the sequence maximum `max_size`.
pub(crate) fn collect_unscaled_open_loop(
    plan: &GopFrame,
    inter: &InterControl,
    refs: &ReferenceHeaderState,
    open_loop: &OpenLoopMotion,
    max_size: (u32, u32),
) -> Vec<Option<Arc<FrameMotion>>> {
    reference_pairs(plan, &inter.order_hints)
        .zip(&inter.ref_frame_idx)
        .map(|(pair, &slot)| {
            pair.filter(|_| ref_slot_matches_size(refs, slot, max_size))
                .and_then(|pair| open_loop.get(&pair).cloned())
        })
        .collect()
}

/// Per-wave resized source frames for [`Config::resize_schedule`]. Empty when
/// per-frame resize is disabled.
#[derive(Default)]
pub(crate) struct WaveResized {
    raw: BTreeMap<u64, Arc<SourceFrame>>,
    originals: BTreeMap<u64, SourceFrame>,
}

impl WaveResized {
    /// Resamples frames in `wave` (and their temporally filtered / original
    /// counterparts) whose scheduled size differs from `(config.width, config.height)`.
    #[cold]
    #[inline(never)]
    pub(crate) fn build<'a>(
        backend: Option<SimdBackend>,
        config: &Config,
        wave: &[GopStep],
        planned: &[(GopFrame, u16)],
        filtered: &mut [Option<SourceFrame>],
        source: impl Fn(u64) -> Result<&'a SourceFrame>,
        original: impl Fn(u64) -> Option<&'a SourceFrame>,
    ) -> Result<Self> {
        let mut out = Self::default();
        let max_size = (config.width, config.height);
        for step in wave {
            let display_index = match *step {
                GopStep::Code(plan) => plan.display_index,
                GopStep::ShowExisting { display_index, .. } => display_index,
            };
            let Some((w, h)) = config.scheduled_dimensions(display_index) else {
                continue;
            };
            if (w, h) == max_size || out.raw.contains_key(&display_index) {
                continue;
            }
            if let Ok(frame) = source(display_index) {
                let frame = frame.resized_to(backend, (w, h), config)?;
                out.raw.insert(display_index, Arc::new(frame));
            }
            if let Some(orig) = original(display_index) {
                out.originals
                    .insert(display_index, orig.resized_to(backend, (w, h), config)?);
            }
        }
        for ((plan, _), slot) in planned.iter().zip(filtered.iter_mut()) {
            let Some(frame) = slot.as_ref() else {
                continue;
            };
            if let Some((w, h)) = config.scheduled_dimensions(plan.display_index)
                && (w, h) != max_size
            {
                *slot = Some(frame.resized_to(backend, (w, h), config)?);
            }
        }
        Ok(out)
    }

    pub(crate) fn raw(&self, display_index: u64) -> Option<&Arc<SourceFrame>> {
        self.raw.get(&display_index)
    }

    pub(crate) fn original(&self, display_index: u64) -> Option<&SourceFrame> {
        self.originals.get(&display_index)
    }
}

/// The § 7.13.3.18 step for scaling `from` samples to `to` samples.
const fn scale_step(from: usize, to: usize) -> i64 {
    ((from as i64 * ONE) + to as i64 / 2) / to as i64
}

/// The `from`-sized `samples` resampled to `to`, sample centres aligned.
/// Runs multiple SIMD stages when an axis exceeds the single-pass 2x downscale
/// or 16x upscale step limit.
fn resample<T: ReconSample>(
    backend: SimdBackend,
    samples: &[T],
    mut from: PlaneSize,
    to: PlaneSize,
    bit_depth: BitDepth,
) -> Result<Vec<T>> {
    let next_axis = |cur: usize, dst: usize| -> usize {
        let step = scale_step(cur, dst);
        if step > 2 * ONE {
            cur.div_ceil(2).max(dst)
        } else if step < ONE / 16 {
            cur.saturating_mul(15).min(dst)
        } else {
            dst
        }
    };
    let mut owned;
    let mut cur = samples;
    loop {
        let w = next_axis(from.width(), to.width());
        let h = next_axis(from.height(), to.height());
        if (w, h) == (to.width(), to.height()) {
            return resample_step(backend, cur, from, to, bit_depth);
        }
        let next = PlaneSize::new(w, h).map_err(|source| Error::Coding {
            stage: "resize",
            source: Box::new(source),
        })?;
        owned = resample_step(backend, cur, from, next, bit_depth)?;
        cur = &owned;
        from = next;
    }
}

/// Single-stage SIMD resample of `from`-sized `samples` to `to`.
fn resample_step<T: ReconSample>(
    backend: SimdBackend,
    samples: &[T],
    from: PlaneSize,
    to: PlaneSize,
    bit_depth: BitDepth,
) -> Result<Vec<T>> {
    let failed = |source: splot_recon::ReconError| Error::Coding {
        stage: "resize",
        source: Box::new(source),
    };
    let reference =
        PlaneSlice::from_contiguous(samples, from.width(), from.height()).map_err(failed)?;
    let axis = |from: usize, to: usize| {
        let step = scale_step(from, to);
        (step, (step - ONE) / 2)
    };
    let (width, height) = (to.width(), to.height());
    let (step_x, offset_x) = axis(from.width(), width);
    let (step_y, offset_y) = axis(from.height(), height);
    let narrow = |value: i64| {
        i32::try_from(value).map_err(|source| Error::Coding {
            stage: "resize position",
            source: Box::new(source),
        })
    };
    let len = width.checked_mul(height).ok_or(Error::Unsupported {
        what: "resize buffer size",
    })?;
    let mut out = Vec::new();
    out.try_reserve_exact(len).map_err(|source| Error::Coding {
        stage: "resize allocation",
        source: Box::new(source),
    })?;
    out.resize(len, T::default());
    for y in (0..height).step_by(TILE) {
        for x in (0..width).step_by(TILE) {
            let params = SubpelPredictParams {
                interp: InterpolationFilter::EightTapSmooth,
                w: TILE.min(width - x),
                h: TILE.min(height - y),
                start_x: narrow(x as i64 * step_x + offset_x)?,
                start_y: narrow(y as i64 * step_y + offset_y)?,
                step_x: narrow(step_x)?,
                step_y: narrow(step_y)?,
                first_x: 0,
                first_y: 0,
                last_x: narrow(from.width() as i64 - 1)?,
                last_y: narrow(from.height() as i64 - 1)?,
                bit_depth,
            };
            let dst = &mut out[y * width + x..];
            subpel_predict_block_strided_into_with(backend, &reference, &params, dst, width)
                .map_err(failed)?;
        }
    }
    Ok(out)
}

#[cfg(test)]
#[path = "intra_frame_resize_tests.rs"]
mod intra_frame_resize_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_simd_backend as simd;

    fn size(width: usize, height: usize) -> PlaneSize {
        PlaneSize::new(width, height).unwrap_or_else(|_| unreachable!("positive size"))
    }

    #[test]
    fn same_size_is_a_copy() -> Result<()> {
        let samples: Vec<u16> = (0..35u16).map(|i| i * 29 % 251).collect();
        let out = resample(simd(), &samples, size(7, 5), size(7, 5), BitDepth::Eight)?;
        assert_eq!(out, samples);
        Ok(())
    }

    /// `u8` samples give the values of the same `u16` samples, overshoot at
    /// the edges between extremes included.
    #[test]
    fn bytes_resample_like_words() -> Result<()> {
        let words: Vec<u16> = (0..131 * 70)
            .map(|i| if i / 9 % 2 == 0 { 255 } else { i % 7 })
            .collect();
        let bytes: Vec<u8> = words.iter().map(|&v| v as u8).collect();
        for to in [size(131, 70), size(66, 35), size(90, 48), size(200, 101)] {
            let wide = resample(simd(), &words, size(131, 70), to, BitDepth::Eight)?;
            let narrow = resample(simd(), &bytes, size(131, 70), to, BitDepth::Eight)?;
            assert!(narrow.iter().map(|&v| u16::from(v)).eq(wide), "{to:?}");
        }
        Ok(())
    }

    #[test]
    fn flat_planes_stay_flat_at_every_ratio() -> Result<()> {
        for (sample, bit_depth) in [(37u16, BitDepth::Eight), (1023, BitDepth::Ten)] {
            let samples = vec![sample; 131 * 70];
            for denominator in 9..=16 {
                let scale = |value: usize| (value * 8 + denominator / 2) / denominator;
                let to = size(scale(131), scale(70));
                let out = resample(simd(), &samples, size(131, 70), to, bit_depth)?;
                assert!(out.iter().all(|&s| s == sample), "{denominator}");
            }
        }
        Ok(())
    }

    /// A half-size ramp follows the source ramp at the mapped sample centres,
    /// including the edges, where the source is clamped.
    #[test]
    fn ramps_land_on_the_mapped_centres() -> Result<()> {
        let (width, height) = (200, 6);
        let samples: Vec<u16> = (0..height)
            .flat_map(|_| (0..width).map(|x| 3 * x as u16 + 17))
            .collect();
        let from = size(width, height);
        let out = resample(simd(), &samples, from, size(100, 3), BitDepth::Ten)?;
        for (x, &sample) in out[..100].iter().enumerate() {
            let centre = 2.0 * x as f64 + 0.5;
            let expected = 3.0 * centre + 17.0;
            assert!(
                (f64::from(sample) - expected).abs() <= 2.0,
                "{x}: {sample} vs {expected}"
            );
        }
        Ok(())
    }

    #[test]
    fn multi_step_downscale_and_upscale_preserve_flat_planes() -> Result<()> {
        let flat = vec![142u16; 352 * 288];
        let from = size(352, 288);
        let small = resample(simd(), &flat, from, size(48, 32), BitDepth::Eight)?;
        assert_eq!(small.len(), 48 * 32);
        assert!(small.iter().all(|&s| s == 142));

        let tiny = vec![512u16; 4 * 4];
        let big = resample(simd(), &tiny, size(4, 4), size(80, 72), BitDepth::Ten)?;
        assert_eq!(big.len(), 80 * 72);
        assert!(big.iter().all(|&s| s == 512));

        let src_cfg = Config::new(64, 64);
        let src = SourceFrame::new(
            &src_cfg,
            7,
            [vec![80; 64 * 64], vec![128; 32 * 32], vec![128; 32 * 32]],
        )?;
        let mut bad_bd = Config::new(32, 32);
        bad_bd.bit_depth = BitDepth::Ten;
        assert!(matches!(
            src.resized(&bad_bd),
            Err(Error::BitDepthMismatch { .. })
        ));
        let mut bad_chroma = Config::new(32, 32);
        bad_chroma.chroma = splot_recon::PixelFormat::Monochrome;
        assert!(matches!(
            src.resized(&bad_chroma),
            Err(Error::FrameConfigMismatch)
        ));
        Ok(())
    }
}
