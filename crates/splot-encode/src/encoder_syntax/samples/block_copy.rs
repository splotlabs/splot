// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The block copy search over the luma source. A vector is `[row, col]` in
//! 1/8 samples; a copy is a vector and its squared error.

use splot_recon::{
    BitDepth, InterpolationFilter, PlaneId, PlaneSlice, ReconSample, SubpelPredictParams,
    subpel_predict_block_strided_into_with,
};

use super::source::{LumaRect, luma};
use super::{NO_SOURCE, Result, Samples, Strided, TileSamples, dims, front, rule};
use crate::encoder_syntax::MotionVector;
use crate::frame::by_depth;
use crate::intrabc::morph::{MorphCandidate, morph_template_fit};
use crate::intrabc::{BvSearch, IntrabcSample, approx_bvd_bits, copy_cost, step_search};
use crate::kernels::kernels;
use crate::rd::{Bits, Lambda, RdCost};

/// A vector and the squared error of its copy.
pub(crate) type BlockCopy = ([i32; 2], u64);

/// The half-sample and quarter-sample steps of [`TileSamples::bv_refine`].
const SUBPEL_STEPS: [i32; 2] = [4, 2];
/// The 8 neighbours of a vector.
const NEIGHBOURS: [[i32; 2]; 8] = [
    [-1, -1],
    [-1, 0],
    [-1, 1],
    [0, -1],
    [0, 1],
    [1, -1],
    [1, 0],
    [1, 1],
];

impl<T: ReconSample + IntrabcSample> TileSamples<T> {
    /// [`BvSearch::search`] for the luma `rect`, by the squared error alone or
    /// with the rate against the reference vectors of `price`.
    pub(crate) fn bv_search(
        &self,
        search: &BvSearch,
        rect: LumaRect,
        valid: &dyn Fn([i32; 2]) -> bool,
        small: bool,
        price: Option<(&[MotionVector], Lambda)>,
    ) -> Result<Option<BlockCopy>> {
        let shift = u32::from(self.workspace.info().bit_depth().bits()).saturating_sub(4);
        let price = price.map(|(refs, lambda)| (refs, lambda, shift));
        Ok(search.search(self.luma_plane()?, rect, valid, small, price))
    }

    /// [`BvSearch::search_morph`] for the luma `rect`, scoring gradient-hash
    /// matches by DC-invariant squared error for § 7.13.3.26 `morph_pred`.
    pub(crate) fn bv_search_morph(
        &self,
        search: &BvSearch,
        rect: LumaRect,
        valid: &dyn Fn([i32; 2]) -> bool,
        small: bool,
        price: Option<(&[MotionVector], Lambda)>,
    ) -> Result<Option<BlockCopy>> {
        self.bv_search_morph_candidates(search, rect, valid, small, price)
            .map(|cands| cands.into_iter().next())
    }

    pub(crate) fn bv_search_morph_candidates(
        &self,
        search: &BvSearch,
        rect: LumaRect,
        valid: &dyn Fn([i32; 2]) -> bool,
        small: bool,
        price: Option<(&[MotionVector], Lambda)>,
    ) -> Result<Vec<BlockCopy>> {
        let shift = u32::from(self.workspace.info().bit_depth().bits()).saturating_sub(4);
        Ok(search.search_morph_candidates(self.luma_plane()?, rect, valid, small, shift, price))
    }

    /// [`step_search`] for the luma `rect`; `None` when `search` knows that
    /// the block is uniform.
    pub(crate) fn bv_step_search(
        &self,
        search: &BvSearch,
        rect: LumaRect,
        valid: &dyn Fn([i32; 2]) -> bool,
        price: (&[MotionVector], Lambda),
        seed: Option<[i32; 2]>,
    ) -> Result<Option<BlockCopy>> {
        let plane = self.luma_plane()?;
        if !search.any_non_uniform(plane, rect) {
            return Ok(None);
        }
        Ok(step_search(
            Some(self.backend),
            plane,
            rect,
            valid,
            price,
            seed,
        ))
    }

    /// [`BvSearch::has_exact_copy`] of the luma `rect`.
    pub(crate) fn bv_has_exact_copy(
        &self,
        search: &BvSearch,
        rect: LumaRect,
        valid: &dyn Fn([i32; 2]) -> bool,
    ) -> Result<bool> {
        Ok(search.has_exact_copy(self.luma_plane()?, rect, valid))
    }

    /// Multi-seed whole-pel IntraBC candidate search over exact, shifted-coarse,
    /// gradient, and spatial BVP seeds.
    pub(crate) fn bv_candidates(
        &self,
        search: &BvSearch,
        rect: LumaRect,
        valid: &dyn Fn([i32; 2]) -> bool,
        opts: (bool, usize, bool),
        (refs, lambda): (&[MotionVector], Lambda),
        tol_bd: u64,
    ) -> Result<Vec<BlockCopy>> {
        let shift = u32::from(self.workspace.info().bit_depth().bits()).saturating_sub(4);
        Ok(search.search_candidates(
            self.luma_plane()?,
            rect,
            valid,
            opts,
            (refs, lambda, shift),
            tol_bd,
        ))
    }

    /// `best` or the vector with the lowest RD cost (or raw SSE when `price` is
    /// `None`) across up to `max_step_depth` subpel refinement stages.
    pub(crate) fn bv_refine_rd(
        &mut self,
        rect: LumaRect,
        valid: &dyn Fn([i32; 2]) -> bool,
        best: BlockCopy,
        price: Option<(&[MotionVector], Lambda, Bits)>,
        max_step_depth: u8,
    ) -> Result<BlockCopy> {
        refine_rd_loop(valid, best, price, max_step_depth, &mut |mv| {
            self.subpel_sse(rect, mv)
        })
    }

    /// `best` or the vector with the lowest squared error of a half-sample and
    /// then a quarter-sample step to the 8 neighbours of the best that `valid`
    /// accepts.
    pub(crate) fn bv_refine(
        &mut self,
        rect: LumaRect,
        valid: &dyn Fn([i32; 2]) -> bool,
        best: BlockCopy,
    ) -> Result<BlockCopy> {
        self.bv_refine_rd(rect, valid, best, None, 2)
    }

    /// Evaluates AV2 § 7.13.3.25 causal `CurrFrame` template OLS `(alpha, beta)`
    /// and morphed interior SSE for `mv` on `rect`.
    pub(crate) fn bv_morph_eval(
        &mut self,
        rect: LumaRect,
        mv: [i32; 2],
        avail: (bool, bool),
    ) -> Result<Option<MorphCandidate>> {
        let info = self.workspace.info();
        let bit_depth = info.bit_depth();
        let (src, src_stride, ..) = self.source.as_deref().ok_or(NO_SOURCE)?.luma();
        let plane = self
            .workspace
            .plane(PlaneId::Y)
            .map_err(rule("morph workspace"))?;
        let recon = plane.samples();
        let recon_stride = plane.stride_samples();
        let storage = plane.storage_size();
        let (pw, ph) = (storage.width(), storage.height());
        let pred = if (mv[0] | mv[1]) & 7 != 0 {
            Some(subpel_predict(
                self.backend,
                bit_depth,
                &mut self.trial,
                (recon, recon_stride, pw, ph),
                rect,
                mv,
            )?)
        } else {
            None
        };
        Ok(morph_template_fit(
            Some(self.backend),
            (recon, recon_stride, pw, ph),
            (src, src_stride),
            rect,
            mv,
            (avail.0, avail.1, bit_depth),
            pred,
        ))
    }

    /// The squared error of the copy of the luma `rect` at `mv`; `None` when a
    /// whole-sample copy leaves the source.
    pub(crate) fn bv_sse(&mut self, rect: LumaRect, mv: [i32; 2]) -> Result<Option<u64>> {
        if (mv[0] | mv[1]).trailing_zeros() < 3 {
            return self.subpel_sse(rect, mv).map(Some);
        }
        let step = (i64::from(mv[0] / 8), i64::from(mv[1] / 8));
        let copy = copy_cost(
            Some(self.backend),
            self.luma_plane()?,
            rect,
            &|_| true,
            step,
        );
        Ok(copy.map(|(_, sse)| sse))
    }

    /// The squared error of the luma `rect` against its § 7.13.3.18 `BILINEAR`
    /// prediction from the source at `mv`, the filter that § 5.20.5.4 gives
    /// every IntraBC leaf.
    fn subpel_sse(&mut self, rect: LumaRect, mv: [i32; 2]) -> Result<u64> {
        let (_, _, w, h) = rect;
        let (block, _) = luma(self.source.as_deref(), rect)?;
        let (plane, stride, width, height) = self.source.as_deref().ok_or(NO_SOURCE)?.luma();
        let bit_depth = self.workspace.info().bit_depth();
        let size = dims((w, h))?;
        let copy = subpel_predict(
            self.backend,
            bit_depth,
            &mut self.trial,
            (plane, stride, width, height),
            rect,
            mv,
        )?;
        Ok(kernels().sse(Some(self.backend), (block, stride), (copy, w), size))
    }

    /// The padded luma source and its stride.
    fn luma_plane(&self) -> Result<Strided<'_, T>> {
        let (luma, stride, ..) = self.source.as_deref().ok_or(NO_SOURCE)?.luma();
        Ok((luma, stride))
    }
}

fn refine_rd_loop(
    valid: &dyn Fn([i32; 2]) -> bool,
    mut best: BlockCopy,
    price: Option<(&[MotionVector], Lambda, Bits)>,
    max_step_depth: u8,
    sse_at: &mut dyn FnMut([i32; 2]) -> Result<u64>,
) -> Result<BlockCopy> {
    let score = |mv: [i32; 2], sse: u64| match price {
        Some((refs, lambda, precision_overhead)) => {
            let bvd = refs
                .iter()
                .enumerate()
                .map(|(i, &r)| {
                    approx_bvd_bits(
                        MotionVector {
                            row: mv[0],
                            col: mv[1],
                        },
                        r,
                    ) + (i as u32) * 2
                })
                .min()
                .unwrap_or(8);
            let frac = if (mv[0] | mv[1]) & 7 != 0 {
                precision_overhead
            } else {
                Bits::default()
            };
            RdCost {
                distortion: sse,
                rate: Bits::whole(bvd) + frac,
            }
            .cost(lambda)
        }
        None => u128::from(sse),
    };
    let mut best_j = score(best.0, best.1);
    let depth = usize::from(max_step_depth).min(SUBPEL_STEPS.len());
    for &step in &SUBPEL_STEPS[..depth] {
        let center = best.0;
        for [dy, dx] in NEIGHBOURS {
            let mv = [center[0] + dy * step, center[1] + dx * step];
            if valid(mv) {
                let sse = sse_at(mv)?;
                let j = score(mv, sse);
                if j < best_j {
                    best_j = j;
                    best = (mv, sse);
                }
            }
        }
    }
    Ok(best)
}

fn subpel_predict<'a, T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    bit_depth: BitDepth,
    trial: &'a mut Vec<T>,
    (plane, stride, width, height): (&[T], usize, usize, usize),
    (x, y, w, h): LumaRect,
    mv: [i32; 2],
) -> Result<&'a [T]> {
    let view = PlaneSlice::from_strided(plane, stride, width, height)
        .map_err(rule("block copy source"))?;
    let whole = |at: usize| i32::try_from(at).map_err(rule("block copy position"));
    let params = SubpelPredictParams {
        interp: InterpolationFilter::Bilinear,
        w,
        h,
        start_x: (whole(x)? * 8 + mv[1]) << 7,
        start_y: (whole(y)? * 8 + mv[0]) << 7,
        step_x: 1 << 10,
        step_y: 1 << 10,
        first_x: 0,
        first_y: 0,
        last_x: whole(width)? - 1,
        last_y: whole(height)? - 1,
        bit_depth,
    };
    let copy = front(trial, w * h);
    subpel_predict_block_strided_into_with(backend, &view, &params, copy, w)
        .map_err(rule("block copy"))?;
    Ok(copy)
}

impl Samples {
    /// Multi-seed whole-pel IntraBC search on [`TileSamples::bv_candidates`].
    pub(crate) fn bv_candidates(
        &self,
        search: &BvSearch,
        rect: LumaRect,
        valid: &dyn Fn([i32; 2]) -> bool,
        opts: (bool, usize, bool),
        price: (&[MotionVector], Lambda),
        tol_bd: u64,
    ) -> Result<Vec<BlockCopy>> {
        by_depth!(self, tile => tile.bv_candidates(search, rect, valid, opts, price, tol_bd))
    }

    /// Multi-candidate DC-invariant gradient search on [`TileSamples::bv_search_morph_candidates`].
    pub(crate) fn bv_search_morph_candidates(
        &self,
        search: &BvSearch,
        rect: LumaRect,
        valid: &dyn Fn([i32; 2]) -> bool,
        small: bool,
        price: Option<(&[MotionVector], Lambda)>,
    ) -> Result<Vec<BlockCopy>> {
        by_depth!(self, tile => tile.bv_search_morph_candidates(search, rect, valid, small, price))
    }

    /// RD-priced subpel refinement on [`TileSamples::bv_refine_rd`].
    pub(crate) fn bv_refine_rd(
        &mut self,
        rect: LumaRect,
        valid: &dyn Fn([i32; 2]) -> bool,
        best: BlockCopy,
        price: Option<(&[MotionVector], Lambda, Bits)>,
        max_step_depth: u8,
    ) -> Result<BlockCopy> {
        by_depth!(self, tile => tile.bv_refine_rd(rect, valid, best, price, max_step_depth))
    }

    /// Causal `CurrFrame` template OLS evaluation on [`TileSamples::bv_morph_eval`].
    pub(crate) fn bv_morph_eval(
        &mut self,
        rect: LumaRect,
        mv: [i32; 2],
        avail: (bool, bool),
    ) -> Result<Option<MorphCandidate>> {
        by_depth!(self, tile => tile.bv_morph_eval(rect, mv, avail))
    }
}

#[cfg(test)]
mod tests {
    use super::{Bits, Lambda, MotionVector};
    use crate::encoder_syntax::Samples;
    use splot_recon::BitDepth;

    /// A block between two columns of an earlier one: the half-sample step
    /// finds it from the whole-sample copy.
    #[test]
    fn refines_to_the_copy_between_two_samples() {
        for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
            check_refinement(bit_depth);
        }
    }

    fn check_refinement(bit_depth: BitDepth) {
        let values = usize::from(bit_depth.max_sample() / 2);
        let mut plane: Vec<u16> = (0..64 * 32).map(|i| (i * i % values) as u16 * 2).collect();
        for at in (0..8).flat_map(|y| (0..16).map(move |x| y * 64 + x)) {
            let copied = 4 * 64 + 8 + at;
            plane[20 * 64 + 40 + at] = u16::midpoint(plane[copied], plane[copied + 1]);
        }
        let mut tile = Samples::with_luma(&plane, 64, bit_depth);
        let rect = (40, 20, 16, 8);
        let (whole, half) = ([-16 * 8, -32 * 8], [-16 * 8, -32 * 8 + 4]);
        let sse = tile.bv_sse(rect, whole).unwrap().unwrap();
        assert_eq!(tile.bv_sse(rect, half).unwrap(), Some(0));
        assert_eq!(tile.bv_sse(rect, [-21 * 8, 0]).unwrap(), None);

        let start = (whole, sse);
        assert_eq!(tile.bv_refine(rect, &|_| true, start).unwrap(), (half, 0));
        assert_eq!(tile.bv_refine(rect, &|_| false, start).unwrap(), start);

        let refs = [MotionVector {
            row: whole[0],
            col: whole[1],
        }];
        let mut flat = vec![100u16; 64 * 32];
        flat[20 * 64 + 40] = 101;
        let mut flat_tile = Samples::with_luma(&flat, 64, bit_depth);
        let flat_sse = flat_tile.bv_sse(rect, whole).unwrap().unwrap();
        let flat_start = (whole, flat_sse);
        let high_lambda = Lambda::from_qindex(160, bit_depth).unwrap();
        let kept_whole = flat_tile
            .bv_refine_rd(
                rect,
                &|_| true,
                flat_start,
                Some((&refs, high_lambda, Bits::whole(16))),
                2,
            )
            .unwrap();
        assert_eq!(kept_whole, flat_start);
    }
}
