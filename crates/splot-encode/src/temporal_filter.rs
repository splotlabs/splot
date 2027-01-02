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

#[derive(Clone, Copy)]
enum PlaneRef<'a> {
    Eight(PlaneSlice<'a, u8>),
    Ten(PlaneSlice<'a, u16>),
}

impl<'a> PlaneRef<'a> {
    fn from_frame(frame: &'a SourceFrame) -> [Option<Self>; 3] {
        match frame.planes() {
            SourcePlanes::Eight(p) => frame.views(p).map(|v| v.map(Self::Eight)),
            SourcePlanes::Ten(p) => frame.views(p).map(|v| v.map(Self::Ten)),
        }
    }

    fn width(self) -> usize {
        match self {
            Self::Eight(p) => p.width(),
            Self::Ten(p) => p.width(),
        }
    }

    fn height(self) -> usize {
        match self {
            Self::Eight(p) => p.height(),
            Self::Ten(p) => p.height(),
        }
    }

    fn row_u16(self, y: usize, out: &mut [u16]) {
        match self {
            Self::Eight(p) => {
                for (dst, &src) in out.iter_mut().zip(p.row(y)) {
                    *dst = u16::from(src);
                }
            }
            Self::Ten(p) => out.copy_from_slice(&p.row(y)[..out.len()]),
        }
    }

    fn copy_rect(self, at: [i32; 2], size: (usize, usize), dst: &mut [u16]) {
        match self {
            Self::Eight(plane) => copy_rect_samples(plane, at, size, dst),
            Self::Ten(plane) => copy_rect_samples(plane, at, size, dst),
        }
    }

    #[inline(never)]
    fn predict_u16(
        self,
        backend: SimdBackend,
        params: &SubpelPredictParams,
        out: &mut [u16],
    ) -> bool {
        let len = params.w * params.h;
        match self {
            Self::Eight(p) => {
                let mut tmp = [0u8; HALF * HALF];
                if subpel_predict_block_strided_into_with(
                    backend,
                    &p,
                    params,
                    &mut tmp[..len],
                    params.w,
                )
                .is_err()
                {
                    return false;
                }
                for (d, &s) in out[..len].iter_mut().zip(&tmp[..len]) {
                    *d = u16::from(s);
                }
                true
            }
            Self::Ten(p) => subpel_predict_block_strided_into_with(
                backend,
                &p,
                params,
                &mut out[..len],
                params.w,
            )
            .is_ok(),
        }
    }
}

fn copy_rect_samples<T: ReconSample>(
    plane: PlaneSlice<'_, T>,
    [x, y]: [i32; 2],
    (w, h): (usize, usize),
    dst: &mut [u16],
) {
    let width = plane.width();
    let before = (-x).clamp(0, w as i32) as usize;
    let after = (width as i32 - x).clamp(before as i32, w as i32) as usize;
    let from = x.clamp(0, width as i32) as usize;
    for (row, out) in dst.chunks_exact_mut(w).take(h).enumerate() {
        let line = plane.row((y + row as i32).max(0) as usize);
        out[..before].fill(line[0].to_u16());
        for (d, &s) in out[before..after]
            .iter_mut()
            .zip(&line[from..from + after - before])
        {
            *d = s.to_u16();
        }
        out[after..].fill(line[width - 1].to_u16());
    }
}

enum PlaneOut<'a> {
    Eight(&'a mut [u8]),
    Ten(&'a mut [u16]),
}

impl PlaneOut<'_> {
    fn write_row(&mut self, offset: usize, src: &[u16], delta: Option<&[i32]>, max_sample: i32) {
        let len = src.len();
        match self {
            Self::Eight(buf) => {
                let dst = &mut buf[offset..offset + len];
                if let Some(delta) = delta {
                    for x in 0..len {
                        dst[x] = (i32::from(src[x]) + delta[x]).clamp(0, max_sample) as u8;
                    }
                } else {
                    for x in 0..len {
                        dst[x] = src[x] as u8;
                    }
                }
            }
            Self::Ten(buf) => {
                let dst = &mut buf[offset..offset + len];
                if let Some(delta) = delta {
                    for x in 0..len {
                        dst[x] = (i32::from(src[x]) + delta[x]).clamp(0, max_sample) as u16;
                    }
                } else {
                    dst.copy_from_slice(src);
                }
            }
        }
    }
}

type Views<'a> = [Option<PlaneRef<'a>>; 3];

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
    fn effective_spatial_noise_q4(self) -> u32 {
        let d_base = u64::from(self.noise.max(1));
        if !self.grain_boost || self.source_noise <= 16 {
            return u32::try_from(d_base).unwrap_or(u32::MAX);
        }
        let sigma_n = u64::from(self.source_noise);
        let r_q8 = (sigma_n << 8) / d_base;
        let raw = (256 * d_base + 128 * sigma_n.min(d_base) + r_q8) >> 8;
        let d_cap = d_base.saturating_mul(5) / 4;
        u32::try_from(raw.min(d_cap).max(d_base)).unwrap_or(u32::MAX)
    }

    fn spatial_weight(self, sse: u64, samples: usize) -> u32 {
        if samples == 0 {
            return 0;
        }
        let sse = sse >> (2 * (self.bit_depth.bits() - 8));
        let (error, noise) = (
            sse * 16 / samples as u64,
            u64::from(self.effective_spatial_noise_q4()),
        );
        let share = noise * u64::from(MAX_WEIGHT) / (error + noise);
        ((share * share * u64::from(self.full)) / u64::from(MAX_WEIGHT * MAX_WEIGHT)) as u32
    }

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

/// Scratch buffers for 2D DCT/Wiener frequency-domain accumulation.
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

#[inline(never)]
fn sse_u16(
    backend: Option<SimdBackend>,
    a: (&[u16], usize),
    b: (&[u16], usize),
    (w, h): (usize, usize),
) -> u64 {
    let dims = BlockDims::new(w, h).unwrap_or(BlockDims::SQUARE_8);
    crate::kernels::encode_simd!(backend, simd => splot_core::in_scope!(simd, sse_block(simd, a, b, dims)))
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
        true,
    )
}

/// Filters `plan` from the lookahead window `sources`, optionally boosting the
/// adaptive noise ceiling when `grain_boost` is active and selecting 2D
/// DCT/Wiener (`wiener = true`) or fast spatial filtering (`wiener = false`).
#[expect(
    clippy::too_many_arguments,
    reason = "matches filter_frame plus grain_boost and wiener flags"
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
    wiener: bool,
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
    let views = PlaneRef::from_frame(centre);
    let d_q4 = (noise / NOISE_DIVISOR).max(1);
    let full = MAX_WEIGHT * u32::from(strength) / 100;
    let source_noise = if wiener || grain_boost {
        estimate_source_noise_q4(views, bit_depth)
    } else {
        [0; 3]
    };
    let weightings = source_noise.map(|source_noise| Weighting {
        noise: d_q4,
        source_noise,
        full,
        bit_depth,
        grain_boost,
    });
    let planes = filter_planes(
        lookahead.backend,
        views,
        &filtered,
        weightings,
        subsampling,
        pool,
        bit_depth == BitDepth::Eight,
        wiener,
    )?;
    Some(centre.with_planes(centre.plane_sizes(), planes))
}

#[expect(clippy::too_many_arguments, reason = "internal plane-strip dispatcher")]
fn filter_planes(
    backend: Option<SimdBackend>,
    centre: Views<'_>,
    neighbours: &[&Neighbour<'_>],
    weightings: [Weighting; 3],
    subsampling: [u8; 2],
    pool: Option<&WorkerPool>,
    eight_bit: bool,
    wiener: bool,
) -> Option<PlaneStorage> {
    let neighbours: Vec<(Views<'_>, &FrameMotion, u32)> = neighbours
        .iter()
        .map(|n| (PlaneRef::from_frame(n.frame), &*n.motion, n.distance))
        .collect();
    let height = centre[0]?.height();
    let strip_rows = |p: usize, by: usize, plane: PlaneRef<'_>| {
        let sy = if p == 0 { 0 } else { subsampling[1] };
        let rows = (((by + 1) * SB) >> sy).min(plane.height()) - ((by * SB) >> sy);
        rows * plane.width()
    };
    let run_strips = |strips: Vec<(usize, [PlaneOut<'_>; 3])>| {
        let row = |(by, mut out): (usize, [PlaneOut<'_>; 3])| {
            if wiener && let Some(backend) = backend {
                filter_row_wiener(
                    backend,
                    centre,
                    &neighbours,
                    weightings,
                    subsampling,
                    by,
                    &mut out,
                );
            } else {
                filter_row_spatial(
                    backend,
                    centre,
                    &neighbours,
                    weightings,
                    subsampling,
                    by,
                    &mut out,
                );
            }
        };
        match pool {
            Some(pool) => drop(pool.map(strips, row)),
            None => strips.into_iter().for_each(row),
        }
    };
    if eight_bit {
        let mut planes: [Vec<u8>; 3] =
            centre.map(|v| v.map_or(Vec::new(), |p| vec![0; p.width() * p.height()]));
        let mut rests = planes.each_mut().map(Vec::as_mut_slice);
        let mut strips = Vec::new();
        for by in 0..height.div_ceil(SB) {
            let strip = core::array::from_fn(|p| {
                let rest = core::mem::take(&mut rests[p]);
                let Some(plane) = centre[p] else {
                    return PlaneOut::Eight(rest);
                };
                let (head, tail) = rest.split_at_mut(strip_rows(p, by, plane));
                rests[p] = tail;
                PlaneOut::Eight(head)
            });
            strips.push((by, strip));
        }
        run_strips(strips);
        Some(PlaneStorage::Eight(planes))
    } else {
        let mut planes: [Vec<u16>; 3] =
            centre.map(|v| v.map_or(Vec::new(), |p| vec![0; p.width() * p.height()]));
        let mut rests = planes.each_mut().map(Vec::as_mut_slice);
        let mut strips = Vec::new();
        for by in 0..height.div_ceil(SB) {
            let strip = core::array::from_fn(|p| {
                let rest = core::mem::take(&mut rests[p]);
                let Some(plane) = centre[p] else {
                    return PlaneOut::Ten(rest);
                };
                let (head, tail) = rest.split_at_mut(strip_rows(p, by, plane));
                rests[p] = tail;
                PlaneOut::Ten(head)
            });
            strips.push((by, strip));
        }
        run_strips(strips);
        Some(PlaneStorage::Ten(planes))
    }
}

fn dc_flash_or_cut(centre: &SourceFrame, other: &SourceFrame) -> bool {
    let bit_depth = centre.bit_depth();
    if other.bit_depth() != bit_depth || centre.plane_sizes() != other.plane_sizes() {
        return true;
    }
    let (Some(a), Some(b)) = (
        PlaneRef::from_frame(centre)[0],
        PlaneRef::from_frame(other)[0],
    ) else {
        return false;
    };
    let (w, h) = (a.width().min(b.width()), a.height().min(b.height()));
    if w == 0 || h == 0 {
        return false;
    }
    let (mut ra, mut rb) = (vec![0u16; w], vec![0u16; w]);
    let (mut sum_a, mut sum_b, mut sum_abs, mut count) = (0u64, 0u64, 0u64, 0u64);
    for y in (0..h).step_by(4) {
        a.row_u16(y, &mut ra);
        b.row_u16(y, &mut rb);
        for x in (0..w).step_by(4) {
            let (va, vb) = (u64::from(ra[x]), u64::from(rb[x]));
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

fn estimate_source_noise_q4(views: Views<'_>, bit_depth: BitDepth) -> [u32; 3] {
    core::array::from_fn(|p| views[p].map_or(0, |plane| plane_noise_q4(plane, bit_depth)))
}

fn plane_noise_q4(plane: PlaneRef<'_>, bit_depth: BitDepth) -> u32 {
    let (w, h) = (plane.width(), plane.height());
    let bs = if w >= 16 && h >= 16 {
        16usize
    } else if w >= 8 && h >= 8 {
        8usize
    } else {
        return 0;
    };
    let shift = u32::from(bit_depth.bits().saturating_sub(8));
    let blocks_total = (w / bs) * (h / bs);
    let step = if blocks_total > 256 { bs * 2 } else { bs };
    let interior = ((bs - 2) * (bs - 2)) as u64;
    let mut vars = Vec::with_capacity(blocks_total.min(256));
    let mut patch = [0u16; 16 * 16];
    for y0 in (0..=h - bs).step_by(step) {
        for x0 in (0..=w - bs).step_by(step) {
            plane.copy_rect([x0 as i32, y0 as i32], (bs, bs), &mut patch[..bs * bs]);
            let mut lap_sum = 0u64;
            for y in 1..bs - 1 {
                let (top, mid, bot) = (
                    &patch[(y - 1) * bs..],
                    &patch[y * bs..],
                    &patch[(y + 1) * bs..],
                );
                for x in 1..bs - 1 {
                    let s = |v: u16| i32::from(v);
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

fn fill_diff(
    (own, own_stride): (&[u16], usize),
    (pred, pred_stride): (&[u16], usize),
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
            diff_row[x] = i32::from(pred_row[x]) - i32::from(own_row[x]);
        }
    }
}

fn copy_tile(
    src: &[u16],
    src_w: usize,
    dst: &mut [u16],
    dst_w: usize,
    (ox, oy, w, h): (usize, usize, usize, usize),
) {
    for r in 0..h {
        dst[(oy + r) * dst_w + ox..][..w].copy_from_slice(&src[r * src_w..r * src_w + w]);
    }
}

fn write_block(
    (own, own_stride): (&[u16], usize),
    delta: Option<&[i32]>,
    (w, h): (usize, usize),
    (frame_x, frame_y, local_y): (usize, usize, usize),
    (plane_w, plane_h, max_sample): (usize, usize, i32),
    out: &mut PlaneOut<'_>,
) {
    let (valid_w, valid_h) = (
        w.min(plane_w.saturating_sub(frame_x)),
        h.min(plane_h.saturating_sub(frame_y)),
    );
    for y in 0..valid_h {
        let src = &own[y * own_stride..y * own_stride + valid_w];
        let d_row = delta.map(|d| &d[y * w..y * w + valid_w]);
        out.write_row((local_y + y) * plane_w + frame_x, src, d_row, max_sample);
    }
}

fn filter_row_wiener(
    backend: SimdBackend,
    centre: Views<'_>,
    neighbours: &[(Views<'_>, &FrameMotion, u32)],
    weightings: [Weighting; 3],
    subsampling: [u8; 2],
    by: usize,
    out: &mut [PlaneOut<'_>; 3],
) {
    let Some(luma) = centre[0] else {
        return;
    };
    let cols = luma.width().div_ceil(SB);
    let n_count = neighbours.len();
    let mut own_luma = vec![0u16; SB * SB];
    let mut own_chroma = vec![0u16; HALF * HALF];
    let mut luma_preds = vec![[0u16; HALF * HALF]; n_count];
    let mut chroma_pred = [0u16; HALF * HALF];
    let mut quad_buf = [0u16; QUAD * QUAD];
    let mut sub_buf = [0u16; 64];
    let mut records = vec![[QuadRecord::EMPTY; 4]; n_count];
    let mut wiener = WienerScratch::new_boxed();
    let max_sample = i32::from(weightings[0].bit_depth.max_sample());
    let bd_shift = 2 * u32::from(weightings[0].bit_depth.bits() - 8);
    let sse_split_thresh = (8 * u64::from(weightings[0].block_noise_q4())).max(256) << bd_shift;

    for bx in 0..cols {
        let (x0, y0) = (bx * SB, by * SB);
        luma.copy_rect([x0 as i32, y0 as i32], (SB, SB), &mut own_luma);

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
                        backend,
                        own: &own_luma[qy * SB + qx..],
                        stride: SB,
                        at: [(x0 + qx) as i32, (y0 + qy) as i32],
                        size: (QUAD, QUAD),
                        reference,
                        bit_depth: weightings[0].bit_depth,
                    };
                    let (mv_aligned, sse_16) = block.align(mv16, &mut quad_buf, true);
                    let (mut chosen_mv, mut chosen_sse) = (QuadMotion::Single(mv_aligned), sse_16);
                    if sse_16 > sse_split_thresh {
                        let base_mv = [round_div8(mv_aligned[0]), round_div8(mv_aligned[1])];
                        let mut sub_mvs = [[0i32; 2]; 4];
                        let mut sub_patches = [[0u16; 64]; 4];
                        let mut sub_sse_total = 0u64;
                        for sub in 0..4 {
                            let (ox, oy) = ((sub % 2) * 8, (sub / 2) * 8);
                            let sub_block = Block {
                                own: &own_luma[(qy + oy) * SB + qx + ox..],
                                at: [(x0 + qx + ox) as i32, (y0 + qy + oy) as i32],
                                size: (8, 8),
                                ..block
                            };
                            let idx8 = (by * 8 + (qy + oy) / 8) * cols8 + bx * 8 + (qx + ox) / 8;
                            let seed =
                                best_sub_seed(&sub_block, base_mv, small8.get(idx8).copied());
                            let (smv, ssse) = sub_block.align(seed, &mut sub_buf, true);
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
            let (blocks_y, bw_y) = if use_32 { (1, HALF) } else { (4, QUAD) };
            for q in 0..blocks_y {
                let (lx, ly) = if use_32 {
                    (0, 0)
                } else {
                    ((q % 2) * QUAD, (q / 2) * QUAD)
                };
                let (qx, qy) = (hx_off + lx, hy_off + ly);
                if x0 + qx >= luma.width() || y0 + qy >= luma.height() {
                    continue;
                }
                let own_y = &own_luma[qy * SB + qx..];
                wiener.reset(bw_y * bw_y);
                for (k, &(_, _, dist)) in neighbours.iter().enumerate() {
                    let w_y = if use_32 {
                        if records[k].iter().map(|r| r.luma_w).sum::<u32>() < 4 {
                            0
                        } else {
                            let sse32 = sse_u16(
                                Some(backend),
                                (own_y, SB),
                                (&luma_preds[k], HALF),
                                (HALF, HALF),
                            );
                            weightings[0].block_weight(sse32, HALF * HALF, dist)
                        }
                    } else {
                        records[k][q].luma_w
                    };
                    if w_y > 0 {
                        fill_diff(
                            (own_y, SB),
                            (&luma_preds[k][ly * HALF + lx..], HALF),
                            (bw_y, bw_y),
                            &mut wiener.diff,
                        );
                        wiener.accumulate(backend, (bw_y, bw_y), w_y, weightings[0]);
                    }
                }
                let delta = wiener.finish(backend, (bw_y, bw_y), weightings[0].bit_depth);
                write_block(
                    (own_y, SB),
                    delta,
                    (bw_y, bw_y),
                    (x0 + qx, y0 + qy, qy),
                    (luma.width(), luma.height(), max_sample),
                    &mut out[0],
                );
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
                plane.copy_rect(
                    [cx0 as i32, cy0 as i32],
                    (cw32, ch32),
                    &mut own_chroma[..cw32 * ch32],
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
                    let own_c = &own_chroma[ly * cw32 + lx..];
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
                        let sse_c = sse_u16(
                            Some(backend),
                            (own_c, cw32),
                            (&chroma_pred[..bw_c * bh_c], bw_c),
                            (bw_c, bh_c),
                        );
                        let luma_cap = luma_w.saturating_mul(4).min(weightings[p].dist_full(dist));
                        let w_c = weightings[p]
                            .block_weight(sse_c, bw_c * bh_c, dist)
                            .min(luma_cap);
                        if w_c > 0 {
                            fill_diff(
                                (own_c, cw32),
                                (&chroma_pred[..bw_c * bh_c], bw_c),
                                (bw_c, bh_c),
                                &mut wiener.diff,
                            );
                            wiener.accumulate(backend, (bw_c, bh_c), w_c, weightings[p]);
                        }
                    }
                    let delta = wiener.finish(backend, (bw_c, bh_c), weightings[p].bit_depth);
                    write_block(
                        (own_c, cw32),
                        delta,
                        (bw_c, bh_c),
                        (cx0 + lx, cy0 + ly, (hy_off >> sy) + ly),
                        (plane.width(), plane.height(), max_sample),
                        &mut out[p],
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
fn predict_chroma_32(
    backend: SimdBackend,
    reference: PlaneRef<'_>,
    at: [i32; 2],
    (w, h): (usize, usize),
    subsampling: [u8; 2],
    bit_depth: BitDepth,
    records: &[QuadRecord; 4],
    out: &mut [u16],
    quad_buf: &mut [u16],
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
fn predict_chroma_quad(
    backend: SimdBackend,
    reference: PlaneRef<'_>,
    at: [i32; 2],
    (w, h): (usize, usize),
    subsampling: [u8; 2],
    bit_depth: BitDepth,
    mv: QuadMotion,
    out: &mut [u16],
    sub_buf: &mut [u16],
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
fn predict_patch(
    backend: SimdBackend,
    reference: PlaneRef<'_>,
    at: [i32; 2],
    (w, h): (usize, usize),
    subsampling: [u8; 2],
    bit_depth: BitDepth,
    mv: [i32; 2],
    out: &mut [u16],
) -> bool {
    let [start_x, start_y] = [0, 1].map(|i| (at[i] << 10) + ((mv[i] << 7) >> subsampling[i]));
    if start_x.trailing_zeros() >= 10 && start_y.trailing_zeros() >= 10 {
        reference.copy_rect([start_x >> 10, start_y >> 10], (w, h), &mut out[..w * h]);
        return true;
    }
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
    reference.predict_u16(backend, &params, out)
}

/// Spatial temporal filter path used on fast presets (`p6..=p10`) and scalar
/// fallback, matching baseline weighting and alignment behavior.
#[inline(never)]
fn filter_row_spatial(
    backend: Option<SimdBackend>,
    centre: Views<'_>,
    neighbours: &[(Views<'_>, &FrameMotion, u32)],
    weightings: [Weighting; 3],
    subsampling: [u8; 2],
    by: usize,
    out: &mut [PlaneOut<'_>; 3],
) {
    let cols = centre[0].map_or(0, PlaneRef::width).div_ceil(SB);
    let (mut own, mut accum, mut ref_buf, mut sub_buf, mut norm_buf) = (
        vec![0u16; SB * SB],
        vec![0u32; SB * SB],
        [0u16; QUAD * QUAD],
        [0u16; 64],
        [0u16; QUAD],
    );
    let mut found = vec![[None; GRID * GRID]; neighbours.len()];
    let max_sample = i32::from(weightings[0].bit_depth.max_sample());
    let sub_cols = GRID * 2;
    for bx in 0..cols {
        for p in 0..3 {
            let Some(plane) = centre[p] else {
                continue;
            };
            let weighting = weightings[p];
            let [sx, sy] = if p == 0 { [0, 0] } else { subsampling };
            let (bw, bh, qw, qh) = (SB >> sx, SB >> sy, QUAD >> sx, QUAD >> sy);
            let (x0, y0) = ((bx * SB) >> sx, (by * SB) >> sy);
            plane.copy_rect([x0 as i32, y0 as i32], (bw, bh), &mut own[..bw * bh]);
            crate::kernels::encode_simd!(backend, simd => {
                for (acc, row) in accum.chunks_exact_mut(bw).zip(own.chunks_exact(bw)).take(bh) {
                    initialize(simd, row, acc);
                }
            });
            let mut counts = [MAX_WEIGHT; GRID * GRID * 4];
            let sse_split_thresh = (128 * u64::from(weighting.effective_spatial_noise_q4()))
                << (2 * (weighting.bit_depth.bits() - 8));
            for (&(planes, field, _), found) in neighbours.iter().zip(&mut found) {
                let Some(reference) = planes[p] else {
                    if p == 0 {
                        *found = [None; GRID * GRID];
                    }
                    continue;
                };
                for half in 0..4 {
                    let (hx, hy) = (half % 2, half / 2);
                    let mvs = (p == 0).then(|| half_quadrant_vectors(field, (bx, by), (hx, hy)));
                    for sub_q in 0..4 {
                        let q = (2 * hy + sub_q / 2) * GRID + 2 * hx + sub_q % 2;
                        let (qx, qy) = (q % GRID * qw, q / GRID * qh);
                        if x0 + qx >= plane.width() || y0 + qy >= plane.height() {
                            if p == 0 {
                                found[q] = None;
                            }
                            continue;
                        }
                        let sub_idx = |sub: usize| {
                            ((q / GRID) * 2 + sub / 2) * sub_cols + (q % GRID) * 2 + sub % 2
                        };
                        let weight = if let Some(mvs) = mvs {
                            let Some(mv) = mvs[sub_q] else {
                                found[q] = None;
                                continue;
                            };
                            let (mv_aligned, sse_16) = if let Some(b) = backend {
                                let block = Block {
                                    backend: b,
                                    own: &own[qy * bw + qx..],
                                    stride: bw,
                                    at: [(x0 + qx) as i32, (y0 + qy) as i32],
                                    size: (qw, qh),
                                    reference,
                                    bit_depth: weighting.bit_depth,
                                };
                                block.align(mv, &mut ref_buf[..qw * qh], false)
                            } else {
                                let from = [
                                    (x0 + qx) as i32 + i32::from(mv[0]),
                                    (y0 + qy) as i32 + i32::from(mv[1]),
                                ];
                                reference.copy_rect(from, (qw, qh), &mut ref_buf[..qw * qh]);
                                let sse = sse_u16(
                                    None,
                                    (&own[qy * bw + qx..], bw),
                                    (&ref_buf[..qw * qh], qw),
                                    (qw, qh),
                                );
                                (mv.map(|v| 8 * i32::from(v)), sse)
                            };
                            let w16 = weighting.spatial_weight(sse_16, qw * qh);
                            found[q] = Some((mv_aligned, w16));
                            if let Some(b) = backend
                                && qw == QUAD
                                && qh == QUAD
                                && sse_16 > sse_split_thresh
                            {
                                let base_mv = [
                                    mv_aligned[0].div_euclid(8) as i16,
                                    mv_aligned[1].div_euclid(8) as i16,
                                ];
                                let mut sub_blocks = [(0u64, [0u16; 64]); 4];
                                let mut sub_sse_total = 0u64;
                                for (sub, entry) in sub_blocks.iter_mut().enumerate() {
                                    let (ox, oy) = ((sub % 2) * 8, (sub / 2) * 8);
                                    let sb = Block {
                                        backend: b,
                                        own: &own[(qy + oy) * bw + qx + ox..],
                                        stride: bw,
                                        at: [(x0 + qx + ox) as i32, (y0 + qy + oy) as i32],
                                        size: (8, 8),
                                        reference,
                                        bit_depth: weighting.bit_depth,
                                    };
                                    let (_, ssse) = sb.align(base_mv, &mut sub_buf, false);
                                    entry.0 = ssse;
                                    entry.1.copy_from_slice(&sub_buf);
                                    sub_sse_total += ssse;
                                }
                                if sub_sse_total * 2 <= sse_16 {
                                    let mut sub_w_sum = 0u32;
                                    for (sub, (ssse, sp)) in sub_blocks.iter().enumerate() {
                                        let w8 = weighting.spatial_weight(*ssse, 64);
                                        sub_w_sum += w8;
                                        if w8 == 0 {
                                            continue;
                                        }
                                        counts[sub_idx(sub)] += w8;
                                        let (ox, oy) = ((sub % 2) * 8, (sub / 2) * 8);
                                        crate::kernels::encode_simd!(Some(b), simd => {
                                            for (acc, pr) in accum[(qy + oy) * bw + qx + ox..]
                                                .chunks_mut(bw)
                                                .zip(sp.chunks_exact(8))
                                                .take(8)
                                            {
                                                accumulate(simd, pr, w8, &mut acc[..8]);
                                            }
                                        });
                                    }
                                    found[q] = Some((mv_aligned, sub_w_sum / 4));
                                    continue;
                                }
                            }
                            w16
                        } else if let Some((mv_aligned, luma_w)) = found[q].filter(|&(_, w)| w > 0)
                        {
                            let ok = if let Some(b) = backend {
                                predict_patch(
                                    b,
                                    reference,
                                    [(x0 + qx) as i32, (y0 + qy) as i32],
                                    (qw, qh),
                                    subsampling,
                                    weighting.bit_depth,
                                    mv_aligned,
                                    &mut ref_buf[..qw * qh],
                                )
                            } else {
                                let from = [
                                    (x0 + qx) as i32 + (mv_aligned[0] >> (3 + sx)),
                                    (y0 + qy) as i32 + (mv_aligned[1] >> (3 + sy)),
                                ];
                                reference.copy_rect(from, (qw, qh), &mut ref_buf[..qw * qh]);
                                true
                            };
                            if !ok {
                                continue;
                            }
                            let sse = sse_u16(
                                backend,
                                (&own[qy * bw + qx..], bw),
                                (&ref_buf[..qw * qh], qw),
                                (qw, qh),
                            );
                            weighting.spatial_weight(sse, qw * qh).min(luma_w)
                        } else {
                            continue;
                        };
                        if weight == 0 {
                            continue;
                        }
                        for sub in 0..4 {
                            counts[sub_idx(sub)] += weight;
                        }
                        crate::kernels::encode_simd!(backend, simd => {
                            for (acc, pr) in accum[qy * bw + qx..]
                                .chunks_mut(bw)
                                .zip(ref_buf.chunks_exact(qw))
                                .take(qh)
                            {
                                accumulate(simd, pr, weight, &mut acc[..qw]);
                            }
                        });
                    }
                }
            }
            let width = plane.width();
            let valid_h = bh.min(plane.height().saturating_sub(y0));
            let (sw, sh) = ((qw / 2).max(1), (qh / 2).max(1));
            for row in 0..valid_h {
                let srow = row / sh;
                for scol in 0..sub_cols {
                    let x = x0 + scol * sw;
                    if x >= width {
                        break;
                    }
                    let (len, offset, count) =
                        (sw.min(width - x), scol * sw, counts[srow * sub_cols + scol]);
                    if count == MAX_WEIGHT {
                        out[p].write_row(
                            row * width + x,
                            &own[row * bw + offset..][..len],
                            None,
                            max_sample,
                        );
                    } else {
                        crate::kernels::encode_simd!(backend, simd => {
                            normalize(simd, &accum[row * bw + offset..][..len], count, &mut norm_buf[..len]);
                        });
                        out[p].write_row(row * width + x, &norm_buf[..len], None, max_sample);
                    }
                }
            }
        }
    }
}

fn round_div8(v: i32) -> i16 {
    ((v + if v >= 0 { 4 } else { -4 }) / 8) as i16
}

fn best_sub_seed(block: &Block<'_>, base_mv: [i16; 2], hme8: Option<Motion>) -> [i16; 2] {
    let Some(hme) = hme8.filter(|m| m.sad != Motion::NONE.sad && m.mv != base_mv) else {
        return base_mv;
    };
    let mut buf = [0u16; 64];
    let mut sse_of = |mv: [i16; 2]| {
        let from = [
            block.at[0] + i32::from(mv[0]),
            block.at[1] + i32::from(mv[1]),
        ];
        block
            .reference
            .copy_rect(from, block.size, &mut buf[..block.size.0 * block.size.1]);
        block.sse(&buf, block.size.0)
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
struct Block<'a> {
    backend: SimdBackend,
    own: &'a [u16],
    stride: usize,
    at: [i32; 2],
    size: (usize, usize),
    reference: PlaneRef<'a>,
    bit_depth: BitDepth,
}

impl Block<'_> {
    fn sse(&self, pred: &[u16], stride: usize) -> u64 {
        sse_u16(
            Some(self.backend),
            (self.own, self.stride),
            (pred, stride),
            self.size,
        )
    }

    /// Aligns a luma block with optional 1-pel integer SSE descent followed by
    /// 1/8-pel cross and diagonal parabolic refinement.
    #[inline(never)]
    fn align(&self, mv: [i16; 2], out: &mut [u16], refine_int: bool) -> ([i32; 2], u64) {
        const AREA: usize = QUAD + 2;
        let (w, h) = self.size;
        let stride = w + 2;
        let mut area = [0u16; AREA * AREA];
        let mut center = mv;
        let mut errs = [[0u64; 3]; 3];
        let mut whole = 0u64;
        let steps = if refine_int { 2 } else { 1 };
        for step in 0..steps {
            let from = [0, 1].map(|i| self.at[i] + i32::from(center[i]) - 1);
            self.reference
                .copy_rect(from, (w + 2, h + 2), &mut area[..stride * (h + 2)]);
            whole = self.sse(&area[stride + 1..], stride);
            let mut best = (1usize, 1usize, whole);
            if whole > 0 {
                for dy in 0..3 {
                    for dx in 0..3 {
                        let e = if (dx, dy) == (1, 1) {
                            whole
                        } else {
                            self.sse(&area[dy * stride + dx..], stride)
                        };
                        errs[dy][dx] = e;
                        if e < best.2 {
                            best = (dx, dy, e);
                        }
                    }
                }
            }
            if step + 1 < steps && whole > 0 && (best.0, best.1) != (1, 1) {
                center = [
                    center[0].saturating_add(best.0 as i16 - 1),
                    center[1].saturating_add(best.1 as i16 - 1),
                ];
                continue;
            }
            for (out_row, row) in out[..w * h]
                .chunks_exact_mut(w)
                .zip(area[stride..].chunks(stride))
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
        let mut sub_buf = [0u16; QUAD * QUAD];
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

#[cfg(test)]
#[path = "temporal_filter_tests.rs"]
mod tests;
