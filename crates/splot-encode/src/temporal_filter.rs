// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! 2D DCT/Wiener frequency-domain motion-compensated temporal filtering of key
//! frames and hidden mini-GOP base frames before coding.
//!
//! Each 32x32 block aligns its 16x16 quadrants (with HME-seeded 8x8 sub-block
//! refinement when residual error exceeds the noise floor) to 1/8-pel accuracy.
//! Coherent in-bounds 32x32 blocks filter in the 32x32 2D DCT domain; split,
//! occluded, or boundary blocks filter per 16x16 quadrant. Chroma planes reuse
//! the matched luma (and sub-block) motion vectors with luma-gated 2D DCT
//! Wiener shrinkage. Arithmetic is integer and per block, so output is
//! invariant to thread count.

use std::sync::Arc;

use fearless_simd::Simd;
use splot_core::simd::SimdBackend;
use splot_parallel::WorkerPool;
use splot_recon::{
    BitDepth, InterpolationFilter, InverseTransform1dType, InverseTransform2d,
    InverseTransform2dDim, PlaneSlice, ReconSample, SubpelPredictParams, inverse_transform_2d_with,
    subpel_predict_block_strided_into_with, transform_shift,
};

use crate::frame::{PlaneStorage, SourceFrame, SourcePlanes};
use crate::gop::GopFrame;
use crate::hme::{FrameMotion, SB};
use crate::kernels::motion::Motion;
use crate::kernels::temporal_filter::{MAX_WEIGHT, accumulate, initialize, normalize};
use crate::kernels::{BlockDims, ForwardTransform2d, kernels, sse_block};
use crate::lookahead::{Lookahead, Sources};

const HALF: usize = 32;
const QUAD: usize = 16;
const GRID: usize = SB / QUAD;
const SPLIT_EIGHTHS: u64 = 7;
const NOISE_DIVISOR: u32 = 4;

struct Neighbour<'a> {
    frame: &'a SourceFrame,
    motion: Arc<FrameMotion>,
    distance: u32,
}

#[derive(Clone, Copy)]
struct Weighting {
    noise: u32,
    source_noise: u32,
    full: u32,
    bit_depth: BitDepth,
    grain_boost: bool,
}

impl Weighting {
    fn dist_full(self, distance: u32) -> u32 {
        let den = 14 + 2 * distance.max(1);
        (u64::from(self.full) * 16 / u64::from(den)) as u32
    }

    fn block_noise_q4(self) -> u32 {
        let d = u64::from(self.noise.max(1));
        if self.noise < 16 || self.source_noise <= 16 {
            return self.noise.max(1);
        }
        let sn = u64::from(self.source_noise);
        let cap = if self.grain_boost { d * 2 } else { d * 3 / 2 };
        u32::try_from((d + sn.min(d) / 2).min(cap).max(d)).unwrap_or(u32::MAX)
    }

    fn block_weight(self, sse: u64, samples: usize, distance: u32) -> u32 {
        if samples == 0 {
            return 0;
        }
        let shift = 2 * u32::from(self.bit_depth.bits() - 8);
        let mse_q4 = (sse >> shift) * 16 / samples as u64;
        let h = u64::from(self.block_noise_q4()) * 3;
        let wf = wiener_q10(mse_q4, h);
        ((u64::from(self.dist_full(distance)) * u64::from(wf)) / u64::from(MAX_WEIGHT)) as u32
    }

    fn freq_noise_q4(self, block_hf_q4: u64) -> u64 {
        let base = u64::from(self.block_noise_q4());
        let min_h = base * 2;
        if self.noise < 16 {
            return min_h;
        }
        let hf_est = (block_hf_q4 / 2).min(u64::from(self.source_noise).max(base / 2));
        let max_h = if self.grain_boost { base * 4 } else { base * 3 };
        (min_h + hf_est).min(max_h)
    }
}

/// Rational 2nd-order Wiener weight `h^2 / (h^2 + energy^2)` scaled to `MAX_WEIGHT`.
fn wiener_q10(mut energy: u64, mut h: u64) -> u32 {
    if h == 0 || energy >= h.saturating_mul(32) {
        return 0;
    }
    if energy == 0 {
        return MAX_WEIGHT;
    }
    while h > (1 << 22) {
        h >>= 1;
        energy >>= 1;
    }
    let (h2, e2) = (h * h, energy * energy);
    ((h2 * u64::from(MAX_WEIGHT)) / (h2 + e2)) as u32
}

#[derive(Clone, Copy)]
enum QuadMotion {
    None,
    Single([i32; 2]),
    Split([[i32; 2]; 4]),
}

#[derive(Clone, Copy)]
struct QuadRecord {
    mv: QuadMotion,
    luma_w: u32,
}

impl QuadRecord {
    const EMPTY: Self = Self {
        mv: QuadMotion::None,
        luma_w: 0,
    };
}

/// Non-generic scratch buffers for 2D DCT/Wiener frequency-domain accumulation.
struct WienerScratch {
    diff: [i32; HALF * HALF],
    coeffs: [i32; HALF * HALF],
    delta: [i32; HALF * HALF],
    num: [i64; HALF * HALF],
    den: [u64; HALF * HALF],
    any_nonzero: bool,
}

impl WienerScratch {
    fn new_boxed() -> Box<Self> {
        Box::new(Self {
            diff: [0; HALF * HALF],
            coeffs: [0; HALF * HALF],
            delta: [0; HALF * HALF],
            num: [0; HALF * HALF],
            den: [u64::from(MAX_WEIGHT); HALF * HALF],
            any_nonzero: false,
        })
    }

    fn reset(&mut self, len: usize) {
        self.num[..len].fill(0);
        self.den[..len].fill(u64::from(MAX_WEIGHT));
        self.any_nonzero = false;
    }

    fn accumulate(
        &mut self,
        backend: SimdBackend,
        (w, h): (usize, usize),
        w_block: u32,
        weighting: Weighting,
    ) {
        if w_block == 0 {
            return;
        }
        let Some((fwd, _, energy_shift)) = dct_params(w, h, weighting.bit_depth) else {
            return;
        };
        let len = w * h;
        if kernels()
            .forward_transform_2d(backend, &fwd, &self.diff[..len], &mut self.coeffs[..len])
            .is_err()
        {
            return;
        }
        let hf_q4 = hf_energy_q4(&self.coeffs[..len], (w, h), energy_shift);
        let h_freq = weighting.freq_noise_q4(hf_q4);
        let wb = u64::from(w_block);
        for i in 0..len {
            let c = i64::from(self.coeffs[i]);
            let e = ((c * c) as u64) >> energy_shift;
            let w_bin = (wb * u64::from(wiener_q10(e, h_freq))) >> 10;
            if w_bin > 0 {
                if c != 0 {
                    self.num[i] += (w_bin as i64) * c;
                    self.any_nonzero = true;
                }
                self.den[i] += w_bin;
            }
        }
    }

    fn finish(
        &mut self,
        backend: SimdBackend,
        (w, h): (usize, usize),
        bit_depth: BitDepth,
    ) -> Option<&[i32]> {
        if !self.any_nonzero {
            return None;
        }
        let (_, inv, _) = dct_params(w, h, bit_depth)?;
        let len = w * h;
        for i in 0..len {
            let (n, d) = (self.num[i], self.den[i] as i64);
            let half = d / 2;
            self.coeffs[i] = if n >= 0 {
                (n + half) / d
            } else {
                (n - half) / d
            } as i32;
        }
        inverse_transform_2d_with(backend, &inv, &self.coeffs[..len], &mut self.delta[..len])
            .ok()
            .map(|()| &self.delta[..len])
    }
}

fn dct_params(
    w: usize,
    h: usize,
    bit_depth: BitDepth,
) -> Option<(ForwardTransform2d, InverseTransform2d, u32)> {
    if !w.is_power_of_two()
        || !h.is_power_of_two()
        || !(4..=32).contains(&w)
        || !(4..=32).contains(&h)
    {
        return None;
    }
    let (lw, lh) = (w.trailing_zeros(), h.trailing_zeros());
    let dct = InverseTransform2dDim::Kernel(InverseTransform1dType::Dct);
    let fwd = ForwardTransform2d::new(lw, lh, dct, dct, bit_depth).ok()?;
    let (row_shift, col_shift) = transform_shift(lw, lh).ok()?;
    let inv = InverseTransform2d {
        log2_width: lw,
        log2_height: lh,
        lossless: false,
        row_type: dct,
        col_type: dct,
        row_shift,
        col_shift,
        bit_depth,
    };
    let bd_shift = 2 * u32::from(bit_depth.bits() - 8);
    let energy_shift = bd_shift + if w <= 16 && h <= 16 { 2 } else { 0 };
    Some((fwd, inv, energy_shift))
}

fn hf_energy_q4(coeffs: &[i32], (w, h): (usize, usize), energy_shift: u32) -> u64 {
    let (mut sum, mut count) = (0u64, 0u64);
    for y in h / 2..h {
        for &val in &coeffs[y * w + w / 2..y * w + w] {
            let c = i64::from(val);
            sum = sum.saturating_add(((c * c) as u64) >> energy_shift);
            count += 1;
        }
    }
    sum / count.max(1)
}

#[cfg(test)]
pub(crate) fn filter_frame(
    lookahead: &Lookahead,
    sources: Sources<'_>,
    plan: &GopFrame,
    noise: u32,
    settings: [(u8, u8); 2],
    subsampling: [u8; 2],
    pool: Option<&WorkerPool>,
) -> Option<SourceFrame> {
    filter_frame_boosted(
        lookahead,
        sources,
        plan,
        noise,
        settings,
        subsampling,
        pool,
        false,
    )
}

/// Filters `plan` from the lookahead window `sources`, optionally boosting the
/// adaptive noise ceiling when `grain_boost` is active.
#[expect(
    clippy::too_many_arguments,
    reason = "matches filter_frame plus grain_boost flag"
)]
pub(crate) fn filter_frame_boosted(
    lookahead: &Lookahead,
    sources: Sources<'_>,
    plan: &GopFrame,
    noise: u32,
    settings: [(u8, u8); 2],
    subsampling: [u8; 2],
    pool: Option<&WorkerPool>,
    grain_boost: bool,
) -> Option<SourceFrame> {
    let key = plan.is_intra();
    let (frames, strength) = settings[usize::from(!key)];
    let hidden_base = !plan.show_frame && plan.layer == 0;
    if frames == 0 || strength == 0 || noise == 0 || !(key || hidden_base) {
        return None;
    }
    let display = plan.display_index;
    let centre = sources(display)?;
    let mut open = [true, !key];
    let mut neighbours = Vec::new();
    for distance in 1..=u64::from(frames) {
        for (side, open) in open.iter_mut().enumerate() {
            let other = if side == 0 {
                display.checked_add(distance)
            } else {
                display.checked_sub(distance)
            };
            let found = other
                .filter(|other| *open && plan.scene.contains(other))
                .and_then(|o| {
                    Some(Neighbour {
                        frame: sources(o)?,
                        motion: lookahead.pair_motion((display, o))?,
                        distance: distance as u32,
                    })
                });
            match found {
                Some(n) => neighbours.push(n),
                None => *open = false,
            }
        }
    }
    let filtered: Vec<_> = neighbours
        .iter()
        .filter(|n| !dc_flash_or_cut(centre, n.frame))
        .collect();
    if filtered.is_empty() {
        return None;
    }
    let bit_depth = centre.bit_depth();
    let d_q4 = (noise / NOISE_DIVISOR).max(1);
    let full = MAX_WEIGHT * u32::from(strength) / 100;
    let weightings_of = |sn: [u32; 3]| {
        sn.map(|source_noise| Weighting {
            noise: d_q4,
            source_noise,
            full,
            bit_depth,
            grain_boost,
        })
    };
    let planes = match centre.planes() {
        SourcePlanes::Eight(p) => {
            let views = centre.views(p);
            let w = weightings_of(estimate_source_noise_q4(views, bit_depth));
            PlaneStorage::Eight(filter(
                lookahead.backend,
                views,
                &filtered,
                w,
                subsampling,
                pool,
            )?)
        }
        SourcePlanes::Ten(p) => {
            let views = centre.views(p);
            let w = weightings_of(estimate_source_noise_q4(views, bit_depth));
            PlaneStorage::Ten(filter(
                lookahead.backend,
                views,
                &filtered,
                w,
                subsampling,
                pool,
            )?)
        }
    };
    Some(centre.with_planes(centre.plane_sizes(), planes))
}

type Views<'a, T> = [Option<PlaneSlice<'a, T>>; 3];

fn filter<T: ReconSample>(
    backend: Option<SimdBackend>,
    centre: Views<'_, T>,
    neighbours: &[&Neighbour<'_>],
    weightings: [Weighting; 3],
    subsampling: [u8; 2],
    pool: Option<&WorkerPool>,
) -> Option<[Vec<T>; 3]> {
    let neighbours: Vec<(Views<'_, T>, &FrameMotion, u32)> = neighbours
        .iter()
        .map(|n| Some((n.frame.views(n.frame.planes_of()?), &*n.motion, n.distance)))
        .collect::<Option<_>>()?;
    let height = centre[0]?.height();
    let mut planes: [Vec<T>; 3] = centre.map(|view| {
        view.map_or(Vec::new(), |plane| {
            vec![T::default(); plane.width() * plane.height()]
        })
    });
    let mut rests: [&mut [T]; 3] = planes.each_mut().map(Vec::as_mut_slice);
    let mut strips = Vec::new();
    for by in 0..height.div_ceil(SB) {
        let strip: [&mut [T]; 3] = core::array::from_fn(|p| {
            let rest = core::mem::take(&mut rests[p]);
            let Some(plane) = centre[p] else {
                return rest;
            };
            let sy = if p == 0 { 0 } else { subsampling[1] };
            let rows = (((by + 1) * SB) >> sy).min(plane.height()) - ((by * SB) >> sy);
            let (strip, after) = rest.split_at_mut(rows * plane.width());
            rests[p] = after;
            strip
        });
        strips.push((by, strip));
    }
    crate::kernels::encode_simd!(backend, simd => {
        let row = |(by, mut out): (usize, [&mut [T]; 3])| {
            splot_core::in_scope!(simd, filter_row(
                (simd, backend),
                centre,
                &neighbours,
                weightings,
                subsampling,
                by,
                &mut out,
            ));
        };
        match pool {
            Some(pool) => drop(pool.map(strips, row)),
            None => strips.into_iter().for_each(row),
        }
    });
    Some(planes)
}

fn dc_flash_or_cut(centre: &SourceFrame, other: &SourceFrame) -> bool {
    let bit_depth = centre.bit_depth();
    if other.bit_depth() != bit_depth || centre.plane_sizes() != other.plane_sizes() {
        return true;
    }
    match (centre.planes(), other.planes()) {
        (SourcePlanes::Eight(a), SourcePlanes::Eight(b)) => {
            dc_flash_luma(centre.views(a)[0], other.views(b)[0], bit_depth)
        }
        (SourcePlanes::Ten(a), SourcePlanes::Ten(b)) => {
            dc_flash_luma(centre.views(a)[0], other.views(b)[0], bit_depth)
        }
        _ => true,
    }
}

fn dc_flash_luma<T: ReconSample>(
    a: Option<PlaneSlice<'_, T>>,
    b: Option<PlaneSlice<'_, T>>,
    bit_depth: BitDepth,
) -> bool {
    let (Some(a), Some(b)) = (a, b) else {
        return false;
    };
    let (w, h) = (a.width().min(b.width()), a.height().min(b.height()));
    if w == 0 || h == 0 {
        return false;
    }
    let (sa, sb, pa, pb) = (
        a.stride_samples(),
        b.stride_samples(),
        a.samples(),
        b.samples(),
    );
    let (mut sum_a, mut sum_b, mut sum_abs, mut count) = (0u64, 0u64, 0u64, 0u64);
    for y in (0..h).step_by(4) {
        let (ra, rb) = (&pa[y * sa..y * sa + w], &pb[y * sb..y * sb + w]);
        for x in (0..w).step_by(4) {
            let (va, vb) = (u64::from(ra[x].to_u16()), u64::from(rb[x].to_u16()));
            sum_a += va;
            sum_b += vb;
            sum_abs += va.abs_diff(vb);
            count += 1;
        }
    }
    if count == 0 {
        return false;
    }
    let shift = u32::from(bit_depth.bits().saturating_sub(8));
    let (mean_a, mean_b, mad) = (
        (sum_a / count) >> shift,
        (sum_b / count) >> shift,
        (sum_abs / count) >> shift,
    );
    mean_a.abs_diff(mean_b) > 28 || mad > 112
}

fn estimate_source_noise_q4<T: ReconSample>(views: Views<'_, T>, bit_depth: BitDepth) -> [u32; 3] {
    core::array::from_fn(|p| views[p].map_or(0, |plane| plane_noise_q4(plane, bit_depth)))
}

fn plane_noise_q4<T: ReconSample>(plane: PlaneSlice<'_, T>, bit_depth: BitDepth) -> u32 {
    let (w, h) = (plane.width(), plane.height());
    let bs = if w >= 16 && h >= 16 {
        16usize
    } else if w >= 8 && h >= 8 {
        8usize
    } else {
        return 0;
    };
    let (stride, samples) = (plane.stride_samples(), plane.samples());
    let shift = u32::from(bit_depth.bits().saturating_sub(8));
    let blocks_total = (w / bs) * (h / bs);
    let step = if blocks_total > 256 { bs * 2 } else { bs };
    let interior = ((bs - 2) * (bs - 2)) as u64;
    let mut vars = Vec::with_capacity(blocks_total.min(256));
    for y0 in (0..=h - bs).step_by(step) {
        for x0 in (0..=w - bs).step_by(step) {
            let mut lap_sum = 0u64;
            for y in y0 + 1..y0 + bs - 1 {
                let (top, mid, bot) = (
                    &samples[(y - 1) * stride..],
                    &samples[y * stride..],
                    &samples[(y + 1) * stride..],
                );
                for x in x0 + 1..x0 + bs - 1 {
                    let s = |v: T| i32::from(v.to_u16());
                    let lap = s(top[x - 1]) - 2 * s(top[x]) + s(top[x + 1]) - 2 * s(mid[x - 1])
                        + 4 * s(mid[x])
                        - 2 * s(mid[x + 1])
                        + s(bot[x - 1])
                        - 2 * s(bot[x])
                        + s(bot[x + 1]);
                    lap_sum += u64::from(lap.unsigned_abs());
                }
            }
            let sigma_q8 = (((lap_sum >> shift) << 8) / (6 * interior)) * 160 / 128;
            vars.push(u32::try_from((sigma_q8 * sigma_q8) >> 12).unwrap_or(u32::MAX));
        }
    }
    if vars.is_empty() {
        return 0;
    }
    vars.sort_unstable();
    vars[vars.len() / 4]
}

fn fill_diff<T: ReconSample>(
    (own, own_stride): (&[T], usize),
    (pred, pred_stride): (&[T], usize),
    (w, h): (usize, usize),
    diff: &mut [i32],
) {
    for y in 0..h {
        let (own_row, pred_row, diff_row) = (
            &own[y * own_stride..y * own_stride + w],
            &pred[y * pred_stride..y * pred_stride + w],
            &mut diff[y * w..y * w + w],
        );
        for x in 0..w {
            diff_row[x] = i32::from(pred_row[x].to_u16()) - i32::from(own_row[x].to_u16());
        }
    }
}

fn copy_tile<T: Copy>(
    src: &[T],
    src_w: usize,
    dst: &mut [T],
    dst_w: usize,
    (ox, oy, w, h): (usize, usize, usize, usize),
) {
    for r in 0..h {
        dst[(oy + r) * dst_w + ox..][..w].copy_from_slice(&src[r * src_w..r * src_w + w]);
    }
}

fn write_block<T: ReconSample>(
    (own, own_stride): (&[T], usize),
    delta: Option<&[i32]>,
    (w, h): (usize, usize),
    (frame_x, frame_y, local_y): (usize, usize, usize),
    (plane_w, plane_h, max_sample): (usize, usize, i32),
    out: &mut [T],
) {
    let (valid_w, valid_h) = (
        w.min(plane_w.saturating_sub(frame_x)),
        h.min(plane_h.saturating_sub(frame_y)),
    );
    for y in 0..valid_h {
        let dst = &mut out[(local_y + y) * plane_w + frame_x..][..valid_w];
        let src = &own[y * own_stride..y * own_stride + valid_w];
        if let Some(delta) = delta {
            let d_row = &delta[y * w..y * w + valid_w];
            for x in 0..valid_w {
                let v = (i32::from(src[x].to_u16()) + d_row[x]).clamp(0, max_sample) as u16;
                dst[x] = T::try_from_u16(v).unwrap_or(src[x]);
            }
        } else {
            dst.copy_from_slice(src);
        }
    }
}

#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn filter_row<S: Simd, T: ReconSample>(
    (simd, backend): (S, Option<SimdBackend>),
    centre: Views<'_, T>,
    neighbours: &[(Views<'_, T>, &FrameMotion, u32)],
    weightings: [Weighting; 3],
    subsampling: [u8; 2],
    by: usize,
    out: &mut [&mut [T]; 3],
) {
    let Some(luma) = centre[0] else {
        return;
    };
    let Some(backend) = backend else {
        filter_row_spatial_fallback(simd, centre, neighbours, weightings, subsampling, by, out);
        return;
    };
    let cols = luma.width().div_ceil(SB);
    let n_count = neighbours.len();
    let mut own_luma_buf = vec![T::default(); SB * SB];
    let mut own_chroma_buf = vec![T::default(); HALF * HALF];
    let mut luma_preds = vec![[T::default(); HALF * HALF]; n_count];
    let mut chroma_pred = [T::default(); HALF * HALF];
    let mut quad_buf = [T::default(); QUAD * QUAD];
    let mut sub_buf = [T::default(); 64];
    let mut records = vec![[QuadRecord::EMPTY; 4]; n_count];
    let mut wiener = WienerScratch::new_boxed();
    let max_sample = i32::from(weightings[0].bit_depth.max_sample());
    let bd_shift = 2 * u32::from(weightings[0].bit_depth.bits() - 8);
    let sse_split_thresh = (8 * u64::from(weightings[0].block_noise_q4())).max(256) << bd_shift;

    for bx in 0..cols {
        let (x0, y0) = (bx * SB, by * SB);
        let (luma_own, luma_stride) =
            rows_at(luma, [x0 as i32, y0 as i32], (SB, SB), &mut own_luma_buf);

        for half in 0..4 {
            let (hx, hy) = (half % 2, half / 2);
            let (hx_off, hy_off) = (hx * HALF, hy * HALF);
            if x0 + hx_off >= luma.width() || y0 + hy_off >= luma.height() {
                continue;
            }
            let full_32 = x0 + hx_off + HALF <= luma.width() && y0 + hy_off + HALF <= luma.height();
            let mut any_split = false;
            let mut coherent_32 = full_32;

            for (k, &(planes, field, dist)) in neighbours.iter().enumerate() {
                let Some(reference) = planes[0] else {
                    records[k] = [QuadRecord::EMPTY; 4];
                    continue;
                };
                let whole = half_quadrant_vectors(field, (bx, by), (hx, hy));
                let (cols8, small8) = field.blocks(0);
                let (mut min_w, mut max_w) = (u32::MAX, 0u32);
                for q in 0..4 {
                    let (lx, ly) = ((q % 2) * QUAD, (q / 2) * QUAD);
                    let (qx, qy) = (hx_off + lx, hy_off + ly);
                    if x0 + qx >= luma.width() || y0 + qy >= luma.height() {
                        records[k][q] = QuadRecord::EMPTY;
                        continue;
                    }
                    let Some(mv16) = whole[q] else {
                        records[k][q] = QuadRecord::EMPTY;
                        min_w = 0;
                        continue;
                    };
                    let block = Block {
                        simd,
                        backend,
                        own: &luma_own[qy * luma_stride + qx..],
                        stride: luma_stride,
                        at: [(x0 + qx) as i32, (y0 + qy) as i32],
                        size: (QUAD, QUAD),
                        reference,
                        bit_depth: weightings[0].bit_depth,
                    };
                    let (mv_aligned, sse_16) = block.align(mv16, &mut quad_buf);
                    let (mut chosen_mv, mut chosen_sse) = (QuadMotion::Single(mv_aligned), sse_16);
                    if sse_16 > sse_split_thresh {
                        let base_mv = [round_div8(mv_aligned[0]), round_div8(mv_aligned[1])];
                        let mut sub_mvs = [[0i32; 2]; 4];
                        let mut sub_patches = [[T::default(); 64]; 4];
                        let mut sub_sse_total = 0u64;
                        for sub in 0..4 {
                            let (ox, oy) = ((sub % 2) * 8, (sub / 2) * 8);
                            let sub_block = Block {
                                own: &luma_own[(qy + oy) * luma_stride + qx + ox..],
                                at: [(x0 + qx + ox) as i32, (y0 + qy + oy) as i32],
                                size: (8, 8),
                                ..block
                            };
                            let idx8 = (by * 8 + (qy + oy) / 8) * cols8 + bx * 8 + (qx + ox) / 8;
                            let seed =
                                best_sub_seed(&sub_block, base_mv, small8.get(idx8).copied());
                            let (smv, ssse) = sub_block.align(seed, &mut sub_buf);
                            sub_mvs[sub] = smv;
                            sub_patches[sub].copy_from_slice(&sub_buf);
                            sub_sse_total += ssse;
                        }
                        if sub_sse_total * 8 <= sse_16 * SPLIT_EIGHTHS {
                            any_split = true;
                            chosen_mv = QuadMotion::Split(sub_mvs);
                            chosen_sse = sub_sse_total;
                            for (sub, patch) in sub_patches.iter().enumerate() {
                                copy_tile(
                                    patch,
                                    8,
                                    &mut quad_buf,
                                    QUAD,
                                    ((sub % 2) * 8, (sub / 2) * 8, 8, 8),
                                );
                            }
                        }
                    }
                    copy_tile(
                        &quad_buf,
                        QUAD,
                        &mut luma_preds[k],
                        HALF,
                        (lx, ly, QUAD, QUAD),
                    );
                    let w_q = weightings[0].block_weight(chosen_sse, QUAD * QUAD, dist);
                    records[k][q] = QuadRecord {
                        mv: chosen_mv,
                        luma_w: w_q,
                    };
                    min_w = min_w.min(w_q);
                    max_w = max_w.max(w_q);
                }
                if max_w > 0 && min_w * 2 < max_w {
                    coherent_32 = false;
                }
            }

            let use_32 = coherent_32 && !any_split;
            let luma_own_32 = &luma_own[hy_off * luma_stride + hx_off..];
            if use_32 {
                wiener.reset(HALF * HALF);
                for (k, &(_, _, dist)) in neighbours.iter().enumerate() {
                    if records[k].iter().map(|r| r.luma_w).sum::<u32>() < 4 {
                        continue;
                    }
                    let sse32 = splot_core::in_scope!(
                        simd,
                        sse_block(
                            simd,
                            (luma_own_32, luma_stride),
                            (&luma_preds[k], HALF),
                            BlockDims::new(HALF, HALF).unwrap_or(BlockDims::SQUARE_8),
                        )
                    );
                    let w32 = weightings[0].block_weight(sse32, HALF * HALF, dist);
                    if w32 > 0 {
                        fill_diff(
                            (luma_own_32, luma_stride),
                            (&luma_preds[k], HALF),
                            (HALF, HALF),
                            &mut wiener.diff,
                        );
                        wiener.accumulate(backend, (HALF, HALF), w32, weightings[0]);
                    }
                }
                let delta = wiener.finish(backend, (HALF, HALF), weightings[0].bit_depth);
                write_block(
                    (luma_own_32, luma_stride),
                    delta,
                    (HALF, HALF),
                    (x0 + hx_off, y0 + hy_off, hy_off),
                    (luma.width(), luma.height(), max_sample),
                    out[0],
                );
            } else {
                for q in 0..4 {
                    let (lx, ly) = ((q % 2) * QUAD, (q / 2) * QUAD);
                    let (qx, qy) = (hx_off + lx, hy_off + ly);
                    if x0 + qx >= luma.width() || y0 + qy >= luma.height() {
                        continue;
                    }
                    let own_q = &luma_own[qy * luma_stride + qx..];
                    wiener.reset(QUAD * QUAD);
                    for k in 0..n_count {
                        let w_q = records[k][q].luma_w;
                        if w_q > 0 {
                            fill_diff(
                                (own_q, luma_stride),
                                (&luma_preds[k][ly * HALF + lx..], HALF),
                                (QUAD, QUAD),
                                &mut wiener.diff,
                            );
                            wiener.accumulate(backend, (QUAD, QUAD), w_q, weightings[0]);
                        }
                    }
                    let delta = wiener.finish(backend, (QUAD, QUAD), weightings[0].bit_depth);
                    write_block(
                        (own_q, luma_stride),
                        delta,
                        (QUAD, QUAD),
                        (x0 + qx, y0 + qy, qy),
                        (luma.width(), luma.height(), max_sample),
                        out[0],
                    );
                }
            }

            let [sx, sy] = subsampling;
            let (cw32, ch32, cw16, ch16) = (HALF >> sx, HALF >> sy, QUAD >> sx, QUAD >> sy);
            for p in 1..3 {
                let Some(plane) = centre[p] else {
                    continue;
                };
                let (cx0, cy0) = ((x0 + hx_off) >> sx, (y0 + hy_off) >> sy);
                if cx0 >= plane.width() || cy0 >= plane.height() {
                    continue;
                }
                let (c_own, c_stride) = rows_at(
                    plane,
                    [cx0 as i32, cy0 as i32],
                    (cw32, ch32),
                    &mut own_chroma_buf,
                );
                let (blocks, bw_c, bh_c) = if use_32 {
                    (1, cw32, ch32)
                } else {
                    (4, cw16, ch16)
                };
                for q in 0..blocks {
                    let (lx, ly) = if use_32 {
                        (0, 0)
                    } else {
                        ((q % 2) * cw16, (q / 2) * ch16)
                    };
                    if cx0 + lx >= plane.width() || cy0 + ly >= plane.height() {
                        continue;
                    }
                    let own_c = &c_own[ly * c_stride + lx..];
                    wiener.reset(bw_c * bh_c);
                    for (k, &(planes, _, dist)) in neighbours.iter().enumerate() {
                        let Some(reference) = planes[p] else {
                            continue;
                        };
                        let luma_w = if use_32 {
                            records[k].iter().map(|r| r.luma_w).sum::<u32>() / 4
                        } else {
                            records[k][q].luma_w
                        };
                        if luma_w == 0 {
                            continue;
                        }
                        let ok = if use_32 {
                            predict_chroma_32(
                                backend,
                                reference,
                                [cx0 as i32, cy0 as i32],
                                (bw_c, bh_c),
                                subsampling,
                                weightings[p].bit_depth,
                                &records[k],
                                &mut chroma_pred[..bw_c * bh_c],
                                &mut quad_buf,
                            )
                        } else {
                            predict_chroma_quad(
                                backend,
                                reference,
                                [(cx0 + lx) as i32, (cy0 + ly) as i32],
                                (bw_c, bh_c),
                                subsampling,
                                weightings[p].bit_depth,
                                records[k][q].mv,
                                &mut chroma_pred[..bw_c * bh_c],
                                &mut sub_buf,
                            )
                        };
                        if !ok {
                            continue;
                        }
                        let sse_c = splot_core::in_scope!(
                            simd,
                            sse_block(
                                simd,
                                (own_c, c_stride),
                                (&chroma_pred[..bw_c * bh_c], bw_c),
                                BlockDims::new(bw_c, bh_c).unwrap_or(BlockDims::SQUARE_8),
                            )
                        );
                        let luma_cap = luma_w.saturating_mul(4).min(weightings[p].dist_full(dist));
                        let w_c = weightings[p]
                            .block_weight(sse_c, bw_c * bh_c, dist)
                            .min(luma_cap);
                        if w_c > 0 {
                            fill_diff(
                                (own_c, c_stride),
                                (&chroma_pred[..bw_c * bh_c], bw_c),
                                (bw_c, bh_c),
                                &mut wiener.diff,
                            );
                            wiener.accumulate(backend, (bw_c, bh_c), w_c, weightings[p]);
                        }
                    }
                    let delta = wiener.finish(backend, (bw_c, bh_c), weightings[p].bit_depth);
                    write_block(
                        (own_c, c_stride),
                        delta,
                        (bw_c, bh_c),
                        (cx0 + lx, cy0 + ly, (hy_off >> sy) + ly),
                        (plane.width(), plane.height(), max_sample),
                        out[p],
                    );
                }
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "chroma 32x32 predictor avoids extra wrapper struct"
)]
fn predict_chroma_32<T: ReconSample>(
    backend: SimdBackend,
    reference: PlaneSlice<'_, T>,
    at: [i32; 2],
    (w, h): (usize, usize),
    subsampling: [u8; 2],
    bit_depth: BitDepth,
    records: &[QuadRecord; 4],
    out: &mut [T],
    quad_buf: &mut [T],
) -> bool {
    if let QuadMotion::Single(mv0) = records[0].mv
        && records
            .iter()
            .all(|r| matches!(r.mv, QuadMotion::Single(mv) if mv == mv0))
    {
        return predict_patch(
            backend,
            reference,
            at,
            (w, h),
            subsampling,
            bit_depth,
            mv0,
            out,
        );
    }
    let (qw, qh) = (w / 2, h / 2);
    for (q, rec) in records.iter().enumerate() {
        let QuadMotion::Single(mv) = rec.mv else {
            return false;
        };
        let (lx, ly) = ((q % 2) * qw, (q / 2) * qh);
        if !predict_patch(
            backend,
            reference,
            [at[0] + lx as i32, at[1] + ly as i32],
            (qw, qh),
            subsampling,
            bit_depth,
            mv,
            &mut quad_buf[..qw * qh],
        ) {
            return false;
        }
        copy_tile(&quad_buf[..qw * qh], qw, out, w, (lx, ly, qw, qh));
    }
    true
}

#[expect(
    clippy::too_many_arguments,
    reason = "chroma quadrant predictor avoids extra wrapper struct"
)]
fn predict_chroma_quad<T: ReconSample>(
    backend: SimdBackend,
    reference: PlaneSlice<'_, T>,
    at: [i32; 2],
    (w, h): (usize, usize),
    subsampling: [u8; 2],
    bit_depth: BitDepth,
    mv: QuadMotion,
    out: &mut [T],
    sub_buf: &mut [T],
) -> bool {
    match mv {
        QuadMotion::None => false,
        QuadMotion::Single(mv) => predict_patch(
            backend,
            reference,
            at,
            (w, h),
            subsampling,
            bit_depth,
            mv,
            out,
        ),
        QuadMotion::Split(sub_mvs) => {
            let (sw, sh) = (w / 2, h / 2);
            for (sub, smv) in sub_mvs.into_iter().enumerate() {
                let (ox, oy) = ((sub % 2) * sw, (sub / 2) * sh);
                if !predict_patch(
                    backend,
                    reference,
                    [at[0] + ox as i32, at[1] + oy as i32],
                    (sw, sh),
                    subsampling,
                    bit_depth,
                    smv,
                    &mut sub_buf[..sw * sh],
                ) {
                    return false;
                }
                copy_tile(&sub_buf[..sw * sh], sw, out, w, (ox, oy, sw, sh));
            }
            true
        }
    }
}

#[expect(clippy::too_many_arguments, reason = "thin subpel predictor wrapper")]
#[inline(never)]
fn predict_patch<T: ReconSample>(
    backend: SimdBackend,
    reference: PlaneSlice<'_, T>,
    at: [i32; 2],
    (w, h): (usize, usize),
    subsampling: [u8; 2],
    bit_depth: BitDepth,
    mv: [i32; 2],
    out: &mut [T],
) -> bool {
    let [start_x, start_y] = [0, 1].map(|i| (at[i] << 10) + ((mv[i] << 7) >> subsampling[i]));
    let params = SubpelPredictParams {
        interp: InterpolationFilter::EightTapSharp,
        w,
        h,
        start_x,
        start_y,
        step_x: 1 << 10,
        step_y: 1 << 10,
        first_x: 0,
        first_y: 0,
        last_x: reference.width() as i32 - 1,
        last_y: reference.height() as i32 - 1,
        bit_depth,
    };
    subpel_predict_block_strided_into_with(backend, &reference, &params, out, w).is_ok()
}

/// Scalar fallback when no `SimdBackend` is available for DCT/subpel kernels.
#[expect(clippy::inline_always, reason = "retain SIMD target features")]
#[inline(always)]
fn filter_row_spatial_fallback<S: Simd, T: ReconSample>(
    simd: S,
    centre: Views<'_, T>,
    neighbours: &[(Views<'_, T>, &FrameMotion, u32)],
    weightings: [Weighting; 3],
    subsampling: [u8; 2],
    by: usize,
    out: &mut [&mut [T]; 3],
) {
    let cols = centre[0].map_or(0, |luma| luma.width().div_ceil(SB));
    let (mut own, mut accum, mut ref_buf) = (
        vec![T::default(); SB * SB],
        vec![0u32; SB * SB],
        [T::default(); QUAD * QUAD],
    );
    for bx in 0..cols {
        for (p, plane) in centre.into_iter().flatten().enumerate() {
            let [sx, sy] = if p == 0 { [0, 0] } else { subsampling };
            let (bw, bh, qw, qh) = (SB >> sx, SB >> sy, QUAD >> sx, QUAD >> sy);
            let (x0, y0) = ((bx * SB) >> sx, (by * SB) >> sy);
            let (own, stride) = rows_at(plane, [x0 as i32, y0 as i32], (bw, bh), &mut own);
            for (acc, row) in accum.chunks_exact_mut(bw).zip(own.chunks(stride)).take(bh) {
                initialize(simd, &row[..bw], acc);
            }
            let mut counts = [MAX_WEIGHT; GRID * GRID];
            for &(planes, field, dist) in neighbours {
                let Some(reference) = planes[p] else {
                    continue;
                };
                for half in 0..4 {
                    let (hx, hy) = (half % 2, half / 2);
                    for (sub_q, mv) in half_quadrant_vectors(field, (bx, by), (hx, hy))
                        .into_iter()
                        .enumerate()
                    {
                        let Some(mv) = mv else { continue };
                        let q = (2 * hy + sub_q / 2) * GRID + 2 * hx + sub_q % 2;
                        let (qx, qy) = (q % GRID * qw, q / GRID * qh);
                        if x0 + qx >= plane.width() || y0 + qy >= plane.height() {
                            continue;
                        }
                        let from = [
                            (x0 + qx) as i32 + (i32::from(mv[0]) >> sx),
                            (y0 + qy) as i32 + (i32::from(mv[1]) >> sy),
                        ];
                        let (pred, ps) = rows_at(reference, from, (qw, qh), &mut ref_buf);
                        let sse = splot_core::in_scope!(
                            simd,
                            sse_block(
                                simd,
                                (&own[qy * stride + qx..], stride),
                                (pred, ps),
                                BlockDims::new(qw, qh).unwrap_or(BlockDims::SQUARE_8)
                            )
                        );
                        let w = weightings[p].block_weight(sse, qw * qh, dist);
                        if w == 0 {
                            continue;
                        }
                        counts[q] += w;
                        for (acc, pr) in accum[qy * bw + qx..]
                            .chunks_mut(bw)
                            .zip(pred.chunks(ps))
                            .take(qh)
                        {
                            accumulate(simd, &pr[..qw], w, &mut acc[..qw]);
                        }
                    }
                }
            }
            let width = plane.width();
            for (row, line) in out[p].chunks_exact_mut(width).enumerate() {
                for qcol in 0..GRID {
                    let x = x0 + qcol * qw;
                    if x >= width {
                        break;
                    }
                    let (len, offset, count) = (
                        qw.min(width - x),
                        qcol * qw,
                        counts[(row / qh) * GRID + qcol],
                    );
                    if count == MAX_WEIGHT {
                        line[x..x + len].copy_from_slice(&own[row * stride + offset..][..len]);
                    } else {
                        normalize(
                            simd,
                            &accum[row * bw + offset..][..len],
                            count,
                            &mut line[x..x + len],
                        );
                    }
                }
            }
        }
    }
}

fn round_div8(v: i32) -> i16 {
    ((v + if v >= 0 { 4 } else { -4 }) / 8) as i16
}

fn best_sub_seed<S: Simd, T: ReconSample>(
    block: &Block<'_, S, T>,
    base_mv: [i16; 2],
    hme8: Option<Motion>,
) -> [i16; 2] {
    let Some(hme) = hme8.filter(|m| m.sad != Motion::NONE.sad && m.mv != base_mv) else {
        return base_mv;
    };
    let mut buf = [T::default(); 64];
    let mut sse_of = |mv: [i16; 2]| {
        let from = [
            block.at[0] + i32::from(mv[0]),
            block.at[1] + i32::from(mv[1]),
        ];
        let (p, s) = rows_at(block.reference, from, block.size, &mut buf);
        block.sse(p, s)
    };
    if sse_of(hme.mv) < sse_of(base_mv) {
        hme.mv
    } else {
        base_mv
    }
}

fn half_quadrant_vectors(
    motion: &FrameMotion,
    (bx, by): (usize, usize),
    (hx, hy): (usize, usize),
) -> [Option<[i16; 2]>; 4] {
    let ((cols16, small), (cols32, large)) = (motion.blocks(1), motion.blocks(2));
    let big = large[(by * 2 + hy) * cols32 + bx * 2 + hx];
    let parts: [Motion; 4] = core::array::from_fn(|i| {
        small[(by * GRID + 2 * hy + i / 2) * cols16 + bx * GRID + 2 * hx + i % 2]
    });
    let sum: u64 = parts.iter().map(|m| u64::from(m.sad)).sum();
    let split = sum * 8 <= u64::from(big.sad) * SPLIT_EIGHTHS;
    parts.map(|part| {
        let chosen = if split { part } else { big };
        (chosen.sad != Motion::NONE.sad).then_some(chosen.mv)
    })
}

#[derive(Clone, Copy)]
struct Block<'a, S: Simd, T: ReconSample> {
    simd: S,
    backend: SimdBackend,
    own: &'a [T],
    stride: usize,
    at: [i32; 2],
    size: (usize, usize),
    reference: PlaneSlice<'a, T>,
    bit_depth: BitDepth,
}

impl<S: Simd, T: ReconSample> Block<'_, S, T> {
    fn sse(&self, pred: &[T], stride: usize) -> u64 {
        let dims = BlockDims::new(self.size.0, self.size.1).unwrap_or(BlockDims::SQUARE_8);
        splot_core::in_scope!(
            self.simd,
            sse_block(self.simd, (self.own, self.stride), (pred, stride), dims)
        )
    }

    /// Aligns a luma block with 1-pel integer SSE descent followed by 1/8-pel
    /// cross and diagonal parabolic refinement.
    #[inline(never)]
    fn align(&self, mv: [i16; 2], out: &mut [T]) -> ([i32; 2], u64) {
        const AREA: usize = QUAD + 2;
        let (w, h) = self.size;
        let mut area = [T::default(); AREA * AREA];
        let mut center = mv;
        let mut errs = [[0u64; 3]; 3];
        let mut whole = 0u64;
        for step in 0..2 {
            let from = [0, 1].map(|i| self.at[i] + i32::from(center[i]) - 1);
            let (area_ref, stride) = rows_at(self.reference, from, (w + 2, h + 2), &mut area);
            whole = self.sse(&area_ref[stride + 1..], stride);
            let mut best = (1usize, 1usize, whole);
            if whole > 0 {
                for dy in 0..3 {
                    for dx in 0..3 {
                        let e = if (dx, dy) == (1, 1) {
                            whole
                        } else {
                            self.sse(&area_ref[dy * stride + dx..], stride)
                        };
                        errs[dy][dx] = e;
                        if e < best.2 {
                            best = (dx, dy, e);
                        }
                    }
                }
            }
            if step == 0 && whole > 0 && (best.0, best.1) != (1, 1) {
                center = [
                    center[0].saturating_add(best.0 as i16 - 1),
                    center[1].saturating_add(best.1 as i16 - 1),
                ];
                continue;
            }
            for (out_row, row) in out[..w * h]
                .chunks_exact_mut(w)
                .zip(area_ref[stride..].chunks(stride))
            {
                out_row.copy_from_slice(&row[1..=w]);
            }
            if whole == 0 {
                return (center.map(|v| 8 * i32::from(v)), 0);
            }
            break;
        }
        let base_mv = center.map(|v| 8 * i32::from(v));
        let (mut best_mv, mut best_sse) = (base_mv, whole);
        let mut sub_buf = [T::default(); QUAD * QUAD];
        let cross = [
            vertex(errs[1][0], whole, errs[1][2]),
            vertex(errs[0][1], whole, errs[2][1]),
        ];
        let (d1, d2) = (
            vertex(errs[0][0], whole, errs[2][2]),
            vertex(errs[0][2], whole, errs[2][0]),
        );
        let diag = [(d1 - d2) / 2, (d1 + d2) / 2];
        for delta in [cross, diag] {
            if delta == [0, 0] {
                continue;
            }
            let cand = [base_mv[0] + delta[0], base_mv[1] + delta[1]];
            if predict_patch(
                self.backend,
                self.reference,
                self.at,
                (w, h),
                [0, 0],
                self.bit_depth,
                cand,
                &mut sub_buf[..w * h],
            ) {
                let sse = self.sse(&sub_buf[..w * h], w);
                if sse < best_sse {
                    best_sse = sse;
                    best_mv = cand;
                    out[..w * h].copy_from_slice(&sub_buf[..w * h]);
                }
            }
        }
        (best_mv, best_sse)
    }
}

fn vertex(before: u64, at: u64, after: u64) -> i32 {
    let [before, at, after] = [before, at, after].map(|error| error as i64);
    let curve = before + after - 2 * at;
    if curve <= 0 {
        return 0;
    }
    (8 * (before - after) + curve)
        .div_euclid(2 * curve)
        .clamp(-7, 7) as i32
}

fn rows_at<'a, T: ReconSample>(
    plane: PlaneSlice<'a, T>,
    [x, y]: [i32; 2],
    (w, h): (usize, usize),
    copy: &'a mut [T],
) -> (&'a [T], usize) {
    let (width, height) = (plane.width(), plane.height());
    if let (Ok(x), Ok(y)) = (usize::try_from(x), usize::try_from(y))
        && x + w <= width
        && y + h <= height
    {
        let stride = plane.stride_samples();
        return (&plane.samples()[y * stride + x..], stride);
    }
    let before = (-x).clamp(0, w as i32) as usize;
    let after = (width as i32 - x).clamp(before as i32, w as i32) as usize;
    let from = x.clamp(0, width as i32) as usize;
    for (row, out) in copy.chunks_exact_mut(w).take(h).enumerate() {
        let line = plane.row((y + row as i32).max(0) as usize);
        out[..before].fill(line[0]);
        out[before..after].copy_from_slice(&line[from..from + after - before]);
        out[after..].fill(line[width - 1]);
    }
    (copy, w)
}

#[cfg(test)]
#[path = "temporal_filter_tests.rs"]
mod tests;
