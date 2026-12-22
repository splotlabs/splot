// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.13.3.25 block adaptive weighted prediction.

use fearless_simd::{prelude::*, u16x16};
use splot_core::simd::SimdBackend;
use splot_core::span::ByteOffset;
use splot_recon::{CurrentFramePlane, CurrentFrameWorkspace, PlaneId, PlaneRect, ReconSample};

use super::reference::ReferenceSamples;
use super::{BawpSyntax, MotionVector, PlacedInterGeometry};
use crate::{DecodeHeaderStateError, Result};

const SHIFT: u32 = 8;
const MAX_TEMPLATE_EXTENT: usize = 16;

macro_rules! bw {
    () => {};
    ($(#[$m:meta])* $vis:vis const fn $n:ident ($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => { $(#[$m])* $vis const fn $n ($($a)*) -> $t { $b } bw! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) -> $t:ty => $b:block; $($r:tt)*) => { $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) -> $t $b bw! { $($r)* } };
    ($(#[$m:meta])* $vis:vis fn $n:ident $([$($g:tt)*])? ($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => { $(#[$m])* $vis fn $n $(<$($g)*>)? ($($a)*) -> $t { $b } bw! { $($r)* } };
}

pub_structs! {
    #[derive(Default)]
    #[cfg_attr(test, derive(Debug, PartialEq))]
    struct TemplateStats { sum_x: i32, sum_y: i32, sum_xx: i32, sum_xy: i32, count: i32 }
    #[derive(Default)]
    struct TemplatePairs { above: [[u16; 16]; 2], left: [i32; 4], up: (usize, usize), count: i32 }
}

struct CurrentTemplate<'a, T> {
    above: &'a [T],
    left: &'a [T],
    stride: usize,
    last_col: usize,
    last_row: usize,
}

impl TemplateStats {
    bw! {
        fn implicit_alpha(&self) -> i16 => {
            let unity = 1i16 << SHIFT;
            if self.count <= 0 { return unity; }
            let (nor, der) = (self.sum_xy - self.per_sample(self.sum_x * self.sum_y), self.sum_xx - self.per_sample(self.sum_x * self.sum_x));
            if der == 0 || nor == 0 { return unity; }
            let alpha = splot_recon::math::resolve_division(nor, der, SHIFT as u8);
            if alpha == 0 { unity } else { alpha }
        };
        fn beta(&self, alpha: i16) -> i32 => if self.count > 0 { self.per_sample((self.sum_y << SHIFT) - self.sum_x * i32::from(alpha)) } else { -(1 << (SHIFT - 1)) };
        /// `value / count` truncated toward zero; every template count is a power of two.
        fn per_sample(&self, value: i32) -> i32 => { let s = self.count.trailing_zeros(); (value + ((value >> 31) & ((1 << s) - 1))) >> s };
    }
}

#[cfg(target_arch = "x86_64")]
fearless_simd::kernel!(
    /// Reduce x, y, x² and xy together. Each signed sample is at most 1023.
    #[inline]
    fn reduce_template(t: Avx2, lanes: [core::arch::x86_64::__m256i; 4]) -> [i32; 4] {
        use core::arch::x86_64::*;
        use fearless_simd::{SimdFrom, i32x4};

        let [x, y, xx, xy] = lanes;
        let sum = |v| _mm256_madd_epi16(v, _mm256_set1_epi16(1));
        let samples = _mm256_hadd_epi32(sum(x), sum(y));
        let products = _mm256_hadd_epi32(xx, xy);
        let halves = _mm256_hadd_epi32(samples, products);
        let total = _mm_add_epi32(
            _mm256_castsi256_si128(halves),
            _mm256_extracti128_si256::<1>(halves),
        );
        i32x4::simd_from(t, total).to_array()
    }
);

impl TemplatePairs {
    bw! {
        #[inline]
        fn add_above[T: ReconSample](&mut self, (len, num): (usize, usize), [reference, current]: [&[T]; 2]) -> Option<()> => {
            let step = len.checked_shr(num.trailing_zeros()).filter(|&s| s > 0 && len <= 16 && num.is_power_of_two())?;
            for (lanes, row) in self.above.iter_mut().zip([reference, current]) {
                if let Some(r) = T::u8_slice(row).and_then(<[u8]>::first_chunk::<16>) { *lanes = r.map(u16::from); }
                else if let Some(r) = T::u16_slice(row).and_then(<[u16]>::first_chunk::<16>) { *lanes = *r; }
                else { lanes.iter_mut().zip(row.get(..len)?).for_each(|(l, s)| *l = s.to_u16()); }
            }
            self.up = (len, step);
            self.count = self.count.checked_add(i32::try_from(num).ok()?)?;
            Some(())
        };
        fn add_left(&mut self, (len, num): (usize, usize), mut pair: impl FnMut(usize) -> Option<(u16, u16)>) -> Option<()> => {
            let step = len.checked_shr(num.trailing_zeros()).filter(|&s| s > 0 && num.is_power_of_two())?;
            for k in 0..num.min(16) {
                let (x, y) = pair((step >> 1) + k * step).map(|(x, y)| (i32::from(x), i32::from(y)))?;
                self.left = [self.left[0] + x, self.left[1] + y, self.left[2] + x * x, self.left[3] + x * y];
            }
            self.count = self.count.checked_add(i32::try_from(num).ok()?)?;
            Some(())
        };
        #[inline]
        fn stats(&self, backend: SimdBackend) -> TemplateStats => {
            const LANE: [u16; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
            let (len, step) = self.up;
            splot_core::with_simd!(backend, simd => {
                let lane = u16x16::load_array(simd, LANE);
                let keep = lane.simd_lt(u16x16::splat(simd, len as u16))
                    & (lane & u16x16::splat(simd, step.wrapping_sub(1) as u16)).simd_eq(u16x16::splat(simd, (step >> 1) as u16));
                let zero = u16x16::splat(simd, 0);
                let [x, y] = self.above.map(|row| keep.select(u16x16::load_array(simd, row), zero));
                let prod = |a: u16x16<_>, b: u16x16<_>| {
                    if cfg!(target_arch = "aarch64") {
                        let (lo, hi) = a.widening_mul(b);
                        return (lo + hi).bitcast::<fearless_simd::i32x8<_>>();
                    }
                    simd.pairwise_dot_product_i16x16(a.bitcast(), b.bitcast())
                };
                let (xx, xy, [lx, ly, lxx, lxy]) = (prod(x, x), prod(x, y), self.left);
                let stats = |[sum_x, sum_y, sum_xx, sum_xy]: [i32; 4]| TemplateStats { sum_x: sum_x + lx, sum_y: sum_y + ly, sum_xx: sum_xx + lxx, sum_xy: sum_xy + lxy, count: self.count };
                #[cfg(target_arch = "x86_64")]
                if let Some(t) = simd.level().as_avx2() {
                    return stats(reduce_template(t, [x.into(), y.into(), xx.into(), xy.into()]));
                }
                stats([i32::from(x.reduce_sum()), i32::from(y.reduce_sum()), xx.reduce_sum(), xy.reduce_sum()])
            })
        };
    }
}

impl<'a, T: ReconSample> CurrentTemplate<'a, T> {
    bw! {
        fn new(plane: &'a CurrentFramePlane<T>, (x, y): (usize, usize), (w, h, num_up, num_left): (usize, usize, usize, usize)) -> Result<Option<Self>> => {
            let (st, up) = (plane.storage_size(), usize::from(num_up > 0));
            let (Some(top), Some(sc), Some(sr)) = (y.checked_sub(up), st.width().checked_sub(x), st.height().checked_sub(y)) else { return Ok(None); };
            let (Some(last_col), Some(last_row)) = (w.min(sc).checked_sub(1), h.min(sr).checked_sub(1)) else { return Ok(None); };
            if num_left > 0 && x == 0 { return Ok(None); }
            let (stride, rows) = (plane.stride_samples(), plane.rows(top, y + last_row + 1)?);
            Ok(Some(Self { above: rows.get(x..).unwrap_or_default(), left: rows.get((up * stride + x).saturating_sub(1)..).unwrap_or_default(), stride, last_col, last_row }))
        };
        fn of_reference(view: &splot_recon::PlaneSlice<'a, T>, (x, y): (usize, usize), h: usize) -> Option<Self> => {
            let (stride, top) = (view.stride_samples(), view.samples().get(y.checked_sub(1)? * view.stride_samples()..)?);
            Some(Self { above: top.get(x..)?, left: top.get((stride + x).checked_sub(1)?..)?, stride, last_col: view.width().checked_sub(x + 1)?, last_row: h.min(view.readable_rows().checked_sub(y)?).checked_sub(1)? })
        };
        fn above_row['b](&'b self, len: usize, padded: &'b mut [T; 16]) -> Option<&'b [T]> => {
            if self.last_col + 1 >= len { return self.above.get(..len).map(|_| self.above); }
            let stored = self.above.get(..=self.last_col)?;
            let (head, tail) = padded.get_mut(..len)?.split_at_mut(stored.len());
            head.copy_from_slice(stored); // splot-copy-ok: template row padded past the frame edge
            tail.fill(*stored.last()?);
            Some(padded)
        };
        #[inline]
        fn left(&self, i: usize) -> Option<u16> => Some(self.left.get(i.min(self.last_row) * self.stride)?.to_u16());
    }
}

bw! {
    /// Rounds a 1/8-pel MV component to full-pel.
    pub const fn to_fullmv(mv: i32) -> i32 => (mv + 3 + if mv >= 0 { 1 } else { 0 }) >> 3;
    pub(super) fn bawp_reference_luma_rows(luma_y: usize, luma_h: usize, mv_row: i32) -> u32 => {
        ((luma_y as i64) + i64::from(to_fullmv(mv_row))).saturating_add(luma_h.min(MAX_TEMPLATE_EXTENT) as i64).clamp(0, i64::from(u32::MAX)) as u32
    };

    #[inline]
    fn collect_template_stats[T: ReconSample](backend: SimdBackend, [reference, current]: [&CurrentTemplate<'_, T>; 2], (w, h, num_up, num_left): (usize, usize, usize, usize)) -> Option<TemplateStats> => {
        let mut pairs = TemplatePairs::default();
        if num_up > 0 {
            let [mut above_ref, mut above] = [[T::default(); 16]; 2];
            pairs.add_above((w, num_up), [reference.above_row(w, &mut above_ref)?, current.above_row(w, &mut above)?])?;
        }
        if num_left > 0 { pairs.add_left((h, num_left), |i| Some((reference.left(i)?, current.left(i)?)))?; }
        Some(pairs.stats(backend))
    };

    pub(crate) fn apply_bawp[T: ReconSample](backend: SimdBackend, workspace: &mut CurrentFrameWorkspace<T>, reference: ReferenceSamples<'_, T>, placed: PlacedInterGeometry, bawp: BawpSyntax, mv: MotionVector, tile_offset: ByteOffset) -> Result<()> => {
        let mut luma_alpha = 1i16 << SHIFT;
        for (plane, sx, sy) in super::mc::mc_planes(workspace.info().pixel_format()) {
            if plane != PlaneId::Y && !bawp.chroma { break; }
            luma_alpha = apply_bawp_plane(backend, workspace, reference, placed, (bawp, mv, luma_alpha), (plane, sx, sy), tile_offset)?;
        }
        Ok(())
    };

    pub(crate) fn apply_intrabc_morph_pred[T: ReconSample](backend: SimdBackend, workspace: &mut CurrentFrameWorkspace<T>, target: PlaneRect, (avail_up, avail_left): (bool, bool), mv: MotionVector) -> Result<()> => {
        let plane = workspace.plane(PlaneId::Y)?;
        let (size, inv) = (plane.storage_size(), || DecodeHeaderStateError::InvalidInterBlockModeState);
        let (rx, bw) = template_span(target.x(), target.width(), size.width(), mv.col, 0).ok_or_else(inv)?;
        let (ry, bh) = template_span(target.y(), target.height(), size.height(), mv.row, 0).ok_or_else(inv)?;
        let dims = bawp_template_counts(bw, bh, true, avail_up, avail_left);
        let templates = CurrentTemplate::new(plane, (rx, ry), dims)?.zip(CurrentTemplate::new(plane, (target.x(), target.y()), dims)?);
        let stats = templates.and_then(|(reference, current)| collect_template_stats(backend, [&reference, &current], dims)).ok_or_else(inv)?;
        let alpha = stats.implicit_alpha();
        workspace.apply_bawp_rect_with(backend, PlaneId::Y, target, alpha, stats.beta(alpha))?;
        Ok(())
    };

    fn apply_bawp_plane[T: ReconSample](backend: SimdBackend, workspace: &mut CurrentFrameWorkspace<T>, reference: ReferenceSamples<'_, T>, placed: PlacedInterGeometry, (bawp, mv, luma_alpha): (BawpSyntax, MotionVector, i16), (plane, sx, sy): (PlaneId, u32, u32), tile_offset: ByteOffset) -> Result<i16> => {
        let (px, py, pw, ph) = (placed.luma_x() >> sx, placed.luma_y() >> sy, placed.luma_w() >> sx, placed.luma_h() >> sy);
        let last_row = (bawp_reference_luma_rows(placed.luma_y(), placed.luma_h(), mv.row) >> sy).saturating_sub(1) as i32;
        let ref_samples = reference.plane_view(plane, last_row, tile_offset)?;
        let outside = || crate::pipeline::malformed_tile_payload(tile_offset, "7.13.3.25", "the BAWP reference template is outside the frame");
        let (rx, bw) = template_span(placed.luma_x(), placed.luma_w(), ref_samples.width(), mv.col, sx).ok_or_else(outside)?;
        let (ry, bh) = template_span(placed.luma_y(), placed.luma_h(), ref_samples.height(), mv.row, sy).ok_or_else(outside)?;
        let dims @ (_, h, _, _) = bawp_template_counts(bw, bh, plane == PlaneId::Y, bawp.avail_up, bawp.avail_left);
        let templates = CurrentTemplate::of_reference(ref_samples, (rx, ry), h).zip(CurrentTemplate::new(workspace.plane(plane)?, (px, py), dims)?);
        let stats = templates.and_then(|(reference, current)| collect_template_stats(backend, [&reference, &current], dims)).ok_or(DecodeHeaderStateError::InvalidInterBlockModeState)?;
        let alpha = if plane != PlaneId::Y {
            if stats.count == 0 { 1 << SHIFT } else { luma_alpha }
        } else if bawp.explicit {
            let s = i16::from(bawp.list_index) + 1 + i16::from(bawp.ref_dist_gt4);
            256 + 16 * if bawp.explicit_scale_positive { s } else { -s }
        } else { stats.implicit_alpha() };
        workspace.apply_bawp_rect_with(backend, plane, PlaneRect::new(px, py, pw, ph)?, alpha, stats.beta(alpha))?;
        Ok(if plane == PlaneId::Y { alpha } else { luma_alpha })
    };

    /// The § 7.13.3.25 reference position and in-frame extent of a block on one axis, when its template lies inside the plane.
    fn template_span(origin: usize, len: usize, limit: usize, mv: i32, sub: u32) -> Option<(usize, usize)> => {
        let pos = usize::try_from(i32::try_from(origin).ok()?.checked_add(to_fullmv(mv))? >> sub).ok()?;
        let extent = limit.checked_sub(origin >> sub)?.min(len >> sub);
        (pos > 0 && extent > 0 && pos.checked_add(extent)? <= limit).then_some((pos, extent))
    };
    fn bawp_template_counts(bw: usize, bh: usize, luma: bool, avail_up: bool, avail_left: bool) -> (usize, usize, usize, usize) => {
        let cap = if luma { 16 } else { 8 };
        let (w, h) = (match cap.min(bw) { 12 => 8, v => v }, match cap.min(bh) { 12 => 8, v => v });
        let (nu, nl) = match (avail_up, avail_left) {
            (true, true) if w == 16 && h == 16 => (16, 16),
            (true, true) if w > 4 && h > 4 => (8, 8),
            (true, true) if w < 16 && h < 16 => (4, 4),
            (true, true) if w == 16 => (16, 0),
            (true, true) => (0, 16),
            (true, false) => (w, 0),
            (false, true) => (0, h),
            (false, false) => (0, 0),
        };
        (w, h, nu, nl)
    };
}

#[cfg(test)]
#[path = "bawp_tests.rs"]
mod tests;

#[cfg(test)]
#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_bawp() {
    use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
    use std::hint::black_box;

    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.without_avx512();
    let id = format!("bawp.template-stats.{}", backend.kind());
    for max in [255, 1023] {
        let samples = |bias: usize| core::array::from_fn(|i| ((bias + 73 * i) % (max + 1)) as u16);
        for (len, step, left, suffix) in [(16, 1, 16, ""), (8, 2, 4, "/short-step2")] {
            let count = len / step + left;
            let left_rows: [[u16; 16]; 2] = [samples(75), samples(112)];
            let mut pairs = TemplatePairs {
                above: [samples(0), samples(37)],
                up: (len, step),
                count: (len / step) as i32,
                ..TemplatePairs::default()
            };
            let pair = |i: usize| Some((left_rows[0][i], left_rows[1][i]));
            pairs.add_left((left, left), pair).unwrap();
            let label = format!("bawp/stats/{max}{suffix}");
            let descriptor = format!(
                r#"{{"version":1,"operation":"bawp.template-stats","max_sample":{max},"sample_type":"u16","above_len":{len},"above_step":{step},"left_count":{left},"samples_per_call":{count},"parity":true}}"#
            );
            let fixture = Fixture {
                workload_id: &label,
                descriptor: &descriptor,
                input_fingerprint: fingerprint(
                    pairs
                        .above
                        .iter()
                        .chain(&left_rows)
                        .flatten()
                        .flat_map(|x| x.to_le_bytes())
                        .chain(pairs.count.to_le_bytes()),
                ),
                implementation: &id,
                source: match backend.kind() {
                    splot_core::simd::SelectedBackend::Fallback => KernelSource::Scalar,
                    splot_core::simd::SelectedBackend::Avx2 => KernelSource::NativeSimd("avx2"),
                    isa => KernelSource::GenericSimd(isa.as_str()),
                },
                requested_policy: policy.as_str(),
                resolved_backend: resolved.name(),
                production_dispatch: true,
            };
            checked_case(
                &label,
                &fixture,
                &mut (),
                |()| black_box(&pairs).stats(backend),
                |(), got| {
                    let expected =
                        tests::oracle_stats([(len, len / step), (left, left)], |arm, i| {
                            let rows = if arm == 0 { &pairs.above } else { &left_rows };
                            (rows[0][i], rows[1][i])
                        });
                    assert_eq!(got, expected, "{label}");
                },
            );
        }
    }
}
