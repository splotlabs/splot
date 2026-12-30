// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! § 7.13.3.18 unclipped source windows, sinks, and kernel dispatch.

use super::{
    INTER_ROUND1_COMPOUND, INTER_ROUND1_NON_COMPOUND, InterpolationFilter, NUM_FILTER_TYPES,
    NUM_PHASES, NUM_TAPS, SCALE_SUBPEL_BITS, SUBPEL_FILTERS, SUBPEL_MASK, SubpelPredictParams,
    plane_bounded, with_compound_pred0, with_compound_pred0_narrow, with_subpel_intermediate,
};
use crate::PlaneSlice;
use crate::format::ReconSample;
use fearless_simd::{Simd, SimdBase, i8x16, prelude::*, u8x16, u16x8};

pub(crate) enum Sink<'a> {
    Put {
        output: &'a mut [u8],
        stride: usize,
    },
    PutWide {
        output: &'a mut [u16],
        stride: usize,
        max: u16,
    },
    Prep {
        output: &'a mut [i32],
        stride: usize,
        max: u16,
    },
    PrepNarrow {
        output: &'a mut [i16],
        stride: usize,
    },
    Average {
        pred0: &'a [i32],
        forward: i32,
        output: &'a mut [u8],
        stride: usize,
    },
    AverageNarrow {
        pred0: &'a [i16],
        forward: i32,
        output: &'a mut [u8],
        stride: usize,
    },
    AverageWide {
        pred0: &'a [i32],
        forward: i32,
        output: &'a mut [u16],
        stride: usize,
        max: u16,
    },
    AverageWideNarrow {
        pred0: &'a [i16],
        forward: i32,
        output: &'a mut [u16],
        stride: usize,
        max: u16,
    },
}

#[cfg(test)]
pub(super) fn blend(pred0: i32, pred1: i32, forward: i32, max: i32) -> i32 {
    let post_round = 14 - (super::INTER_ROUND0 + INTER_ROUND1_COMPOUND);
    crate::math::round2_i32(forward * pred0 + (16 - forward) * pred1, 4 + post_round).clamp(0, max)
}

#[cfg(test)]
impl<'a> Sink<'a> {
    pub(super) const fn prep(output: &'a mut [i32], stride: usize, max: u16) -> Self {
        Self::Prep {
            output,
            stride,
            max,
        }
    }
}

impl Sink<'_> {
    pub(super) const fn is_put(&self) -> bool {
        matches!(self, Self::Put { .. } | Self::PutWide { .. })
    }

    pub(super) const fn inter_round1(&self) -> u32 {
        if self.is_put() {
            INTER_ROUND1_NON_COMPOUND
        } else {
            INTER_ROUND1_COMPOUND
        }
    }

    fn fits(&self, w: usize, h: usize) -> bool {
        let (out_len, stride, pred_ok) = match self {
            Self::Put { output, stride } => (output.len(), *stride, true),
            Self::PutWide { output, stride, .. } => (output.len(), *stride, true),
            Self::Prep { output, stride, .. } => (output.len(), *stride, true),
            Self::PrepNarrow { output, stride } => (output.len(), *stride, true),
            Self::AverageNarrow {
                pred0,
                output,
                stride,
                ..
            } => (output.len(), *stride, pred0.len() >= w * h),
            Self::Average {
                pred0,
                output,
                stride,
                ..
            } => (output.len(), *stride, pred0.len() >= w * h),
            Self::AverageWide { output, stride, .. }
            | Self::AverageWideNarrow { output, stride, .. } => {
                let pred_len = match self {
                    Self::AverageWide { pred0, .. } => pred0.len(),
                    Self::AverageWideNarrow { pred0, .. } => pred0.len(),
                    _ => 0,
                };
                (output.len(), *stride, pred_len >= w * h)
            }
        };
        pred_ok && out_len >= (h - 1) * stride + w
    }
}

#[derive(Clone, Copy)]
pub(super) struct Taps {
    pub(super) start: usize,
    pub(super) count: usize,
    #[cfg_attr(
        not(any(target_arch = "aarch64", target_arch = "x86_64")),
        allow(dead_code, reason = "read by the NEON and AVX2 kernels")
    )]
    pub(super) dot: [u8; NUM_TAPS],
    #[cfg_attr(
        not(any(target_arch = "aarch64", target_arch = "x86_64")),
        allow(dead_code, reason = "read by the NEON and AVX2 kernels")
    )]
    pub(super) words: [i32; NUM_TAPS / 2],
    pub(super) full: [i32; NUM_TAPS / 2],
}

pub(super) const fn even_tap_span(row: &[i32; NUM_TAPS]) -> (usize, usize) {
    let mut start = 0;
    while start < NUM_TAPS && row[start] == 0 {
        start += 1;
    }
    let mut end = NUM_TAPS;
    while end > start && row[end - 1] == 0 {
        end -= 1;
    }
    let count = match end - start {
        0..=2 => 2,
        3..=4 => 4,
        5..=6 => 6,
        _ => NUM_TAPS,
    };
    let start = if start < NUM_TAPS - count {
        start
    } else {
        NUM_TAPS - count
    };
    (start, count)
}

pub(super) static TAPS: [[Option<Taps>; NUM_PHASES]; NUM_FILTER_TYPES] = {
    let mut table = [[None; NUM_PHASES]; NUM_FILTER_TYPES];
    let mut filter = 0;
    while filter < NUM_FILTER_TYPES {
        let mut phase = 1;
        while phase < NUM_PHASES {
            let row = &SUBPEL_FILTERS[filter][phase];
            let (start, taps) = even_tap_span(row);
            let (mut words, mut full, mut dot) = ([0; 4], [0; 4], [0; NUM_TAPS]);
            let mut pair = 0;
            while pair < taps / 2 {
                let (a, b) = (row[start + 2 * pair], row[start + 2 * pair + 1]);
                dot[2 * pair] = (a / 2) as u8;
                dot[2 * pair + 1] = (b / 2) as u8;
                words[pair] = ((a / 2) & 0xffff) | ((b / 2) << 16);
                full[pair] = (a & 0xffff) | (b << 16);
                pair += 1;
            }
            table[filter][phase] = Some(Taps {
                start,
                count: taps / 2,
                dot,
                words,
                full,
            });
            phase += 1;
        }
        filter += 1;
    }
    table
};

impl Taps {
    pub(super) const fn span(&self) -> usize {
        2 * self.count
    }
}

/// The passes of one filter by phase, with the samples each reads before the first and past the last one it predicts.
#[derive(Clone, Copy)]
pub(super) struct Passes {
    pub(super) taps: [Option<&'static Taps>; NUM_PHASES],
    pub(super) reach: [[u8; NUM_PHASES]; 2],
}

pub(super) static PASSES: [Passes; NUM_FILTER_TYPES] = {
    let (taps, reach) = ([None; NUM_PHASES], [[0; NUM_PHASES]; 2]);
    let mut table = [Passes { taps, reach }; NUM_FILTER_TYPES];
    let mut at = 0;
    while at < NUM_FILTER_TYPES * NUM_PHASES {
        let (filter, phase) = (at / NUM_PHASES, at % NUM_PHASES);
        if let Some(taps) = &TAPS[filter][phase] {
            table[filter].taps[phase] = Some(taps);
            table[filter].reach[0][phase] = (3 - taps.start) as u8;
            table[filter].reach[1][phase] = (taps.start + taps.span() - 4) as u8;
        }
        at += 1;
    }
    table
};

pub(crate) struct Block<'a, T> {
    pub(super) source: &'a [T],
    pub(super) stride: usize,
    pub(super) origin: usize,
    pub(super) w: usize,
    pub(super) h: usize,
    pub(super) horizontal: Option<&'static Taps>,
    pub(super) vertical: Option<&'static Taps>,
}

impl<'a, T> Block<'a, T> {
    pub(super) fn with_source<U>(&self, source: &'a [U]) -> Block<'a, U> {
        Block {
            source,
            stride: self.stride,
            origin: self.origin,
            w: self.w,
            h: self.h,
            horizontal: self.horizontal,
            vertical: self.vertical,
        }
    }

    fn source_rows(&self) -> usize {
        self.h + self.vertical.map_or(0, |taps| taps.span() - 1)
    }

    #[inline(always)]
    pub(super) fn start(&self, row: usize) -> usize {
        self.origin + row * self.stride
    }
}

pub(super) const fn reach(w: usize) -> usize {
    w.next_multiple_of(16) + 16
}

pub(super) const fn stage_len(rows: usize, w: usize, vertical: Option<&Taps>) -> usize {
    match vertical {
        Some(_) => rows * w.next_multiple_of(8),
        None => 0,
    }
}

pub(super) fn stage_needed<T>(block: &Block<'_, T>) -> usize {
    stage_len(block.source_rows(), block.w, block.vertical)
}

pub(super) trait Sample: crate::ReconSample {
    fn with_storage<R>(slot: usize, len: usize, f: impl FnOnce(&mut [Self]) -> R) -> R;
    fn bytes<S: Simd, const PADDED: bool>(simd: S, samples: &[Self], at: usize)
    -> Option<u8x16<S>>;
    fn put_bytes<S: Simd>(samples: &mut [Self], at: usize, bytes: u8x16<S>);
}

std::thread_local! {
    static WINDOW_U8: [std::cell::Cell<Vec<u8>>; 2] =
        const { [std::cell::Cell::new(Vec::new()), std::cell::Cell::new(Vec::new())] };
    static WINDOW_U16: [std::cell::Cell<Vec<u16>>; 2] =
        const { [std::cell::Cell::new(Vec::new()), std::cell::Cell::new(Vec::new())] };
}

macro_rules! retained {
    ($ty:ty, $slot:ident, $lanes:ident, $n:literal) => {
        impl Sample for $ty {
            fn with_storage<R>(slot: usize, len: usize, f: impl FnOnce(&mut [Self]) -> R) -> R {
                $slot.with(|slots| super::with_scratch_slot(&slots[slot & 1], len, f))
            }

            #[inline(always)]
            fn bytes<S: Simd, const PADDED: bool>(
                simd: S,
                samples: &[Self],
                at: usize,
            ) -> Option<u8x16<S>> {
                let tail = samples.get(at..)?;
                if let Some(lanes) = tail.first_chunk::<$n>() {
                    return Some($lanes::load_array_ref(simd, lanes).bitcast());
                }
                let mut lanes = [0; $n];
                // splot-copy-ok: a zero-padded load of the last bytes of a narrow plane
                lanes.get_mut(..tail.len())?.copy_from_slice(tail);
                PADDED.then(|| $lanes::load_array(simd, lanes).bitcast())
            }

            #[inline(always)]
            fn put_bytes<S: Simd>(samples: &mut [Self], at: usize, bytes: u8x16<S>) {
                if let Some(slot) = samples
                    .get_mut(at..)
                    .and_then(<[Self]>::first_chunk_mut::<$n>)
                {
                    bytes.bitcast::<$lanes<S>>().store_array(slot);
                }
            }
        }
    };
}

retained!(u8, WINDOW_U8, u8x16, 16);
retained!(u16, WINDOW_U16, u16x8, 8);
#[derive(Clone, Copy)]
pub(crate) struct Window {
    pub(super) horizontal: Option<&'static Taps>,
    pub(super) vertical: Option<&'static Taps>,
    pub(super) column: i32,
    pub(super) row: i32,
    pub(super) columns: u16,
    pub(super) rows: u16,
    pub(super) w: u16,
    pub(super) h: u16,
}

pub(super) type Geometry = [usize; 4];

impl Window {
    #[inline(always)]
    pub(super) fn new(interp: InterpolationFilter, w: usize, h: usize, [x, y]: [i32; 2]) -> Self {
        let filters = [interp.pass_index(w as u32), interp.pass_index(h as u32)];
        Self::of_filters(filters.map(usize::from), w, h, [x, y])
    }

    #[inline(always)]
    pub(super) fn of_filters(filters: [usize; 2], w: usize, h: usize, [x, y]: [i32; 2]) -> Self {
        let pass = |filter: usize, size: usize, start: i32| {
            let passes = &PASSES[filter % NUM_FILTER_TYPES];
            let phase = ((start >> 6) & SUBPEL_MASK) as usize;
            let (lead, tail) = (passes.reach[0][phase], passes.reach[1][phase]);
            (
                passes.taps[phase],
                (start >> SCALE_SUBPEL_BITS) - i32::from(lead),
                size as u16 + u16::from(lead) + u16::from(tail),
            )
        };
        let (horizontal, column, columns) = pass(filters[0], w, x);
        let (vertical, row, rows) = pass(filters[1], h, y);
        Self {
            horizontal,
            vertical,
            column,
            row,
            columns,
            rows,
            w: w as u16,
            h: h as u16,
        }
    }

    #[inline(always)]
    pub(super) fn origin(&self, geometry: Geometry, bounds: [i32; 4]) -> Option<usize> {
        self.origin_with(geometry, reach(usize::from(self.w)), bounds)
    }

    #[inline(always)]
    pub(super) fn origin_with(
        &self,
        [stride, width, rows, len]: Geometry,
        end_width: usize,
        [first_x, first_y, last_x, last_y]: [i32; 4],
    ) -> Option<usize> {
        let inside = self.column >= first_x.max(0)
            && self.column + i32::from(self.columns) <= last_x.min(width as i32 - 1) + 1
            && self.row >= first_y.max(0)
            && self.row + i32::from(self.rows) <= last_y.min(rows as i32 - 1) + 1;
        if !inside {
            return None;
        }
        let origin = self.row as usize * stride + self.column as usize;
        let end = origin + usize::from(self.rows).checked_sub(1)? * stride + end_width;
        (end <= len).then_some(origin)
    }

    #[inline]
    pub(super) fn direct_padded_block<'a, T: ReconSample>(
        &self,
        view: &PlaneSlice<'a, T>,
        bounds: [i32; 4],
    ) -> Option<Block<'a, T>> {
        let (source, stride, origin) = view.direct_padded_border_window(
            self.column,
            self.row,
            usize::from(self.columns),
            usize::from(self.rows),
            reach(usize::from(self.w)),
            bounds,
        )?;
        Some(self.block(source, stride, origin))
    }

    #[inline(always)]
    pub(super) fn block<'a, T>(
        &self,
        source: &'a [T],
        stride: usize,
        origin: usize,
    ) -> Block<'a, T> {
        Block {
            source,
            stride,
            origin,
            w: usize::from(self.w),
            h: usize::from(self.h),
            horizontal: self.horizontal,
            vertical: self.vertical,
        }
    }

    fn emulate<'s, T: Sample>(
        &self,
        backend: splot_core::simd::SimdBackend,
        view: &PlaneSlice<'_, T>,
        bounds: [i32; 4],
        storage: &'s mut [T],
    ) -> Option<Block<'s, T>> {
        let bound = |value: i32, size: usize| value.max(0).min(size as i32 - 1);
        let (first_x, last_x) = (
            bound(bounds[0], view.width()),
            bound(bounds[2], view.width()),
        );
        let (first_y, last_y) = (
            bound(bounds[1], view.readable_rows()),
            bound(bounds[3], view.readable_rows()),
        );
        if first_x > last_x || first_y > last_y {
            return None;
        }
        let clip = [first_x, first_y, last_x, last_y];
        let stride = reach(usize::from(self.w));
        if view.width() * size_of::<T>() < 16 {
            splot_core::with_simd!(backend, simd => {
                self.emulate_chunks::<_, T, true>(simd, view, clip, stride, storage)
            })?;
        } else {
            splot_core::with_simd!(backend, simd => {
                self.emulate_chunks::<_, T, false>(simd, view, clip, stride, storage)
            })?;
        }
        Some(self.block(storage, stride, 0))
    }

    #[inline(always)]
    pub(super) fn emulate_chunks<S: Simd, T: Sample, const PADDED: bool>(
        &self,
        simd: S,
        view: &PlaneSlice<'_, T>,
        [first_x, first_y, last_x, last_y]: [i32; 4],
        stride: usize,
        storage: &mut [T],
    ) -> Option<()> {
        let size = size_of::<T>();
        let per = 16 / size;
        let lanes = u8x16::load_array(simd, core::array::from_fn(|lane| lane as u8));
        let within: i8x16<S> = (lanes >> (size as u32 - 1)).bitcast();
        let parity = lanes & u8x16::splat(simd, size as u8 - 1);
        let last = (size * view.width()).saturating_sub(16);
        let plan = |chunk: usize| {
            let x = self.column + (chunk * per) as i32;
            let first = x.clamp(first_x, last_x);
            let offset = (size * first as usize).min(last);
            let shift = i8x16::splat(simd, (x - first).clamp(-16, 16) as i8);
            let high = i8x16::splat(simd, (last_x - first).clamp(0, 16) as i8);
            let column =
                simd.min_i8x16(simd.max_i8x16(within + shift, i8x16::splat(simd, 0)), high);
            let column: u8x16<S> = column.bitcast();
            let column = if size == 2 { column + column } else { column };
            let indices =
                column + u8x16::splat(simd, (size * first as usize - offset) as u8) + parity;
            (offset / size, chunk * per, indices)
        };
        let rows = [first_y, last_y];
        match usize::from(self.columns).div_ceil(per) {
            1 => self.copy_rows::<S, T, 1, PADDED>(simd, view, rows, stride, storage, [plan(0)]),
            2 => {
                let plans = [plan(0), plan(1)];
                self.copy_rows::<S, T, 2, PADDED>(simd, view, rows, stride, storage, plans)
            }
            chunks => {
                self.copy_rows_wide::<S, T, PADDED>(simd, view, rows, stride, storage, chunks, plan)
            }
        }
    }

    #[inline(always)]
    fn copy_rows<S: Simd, T: Sample, const C: usize, const PADDED: bool>(
        &self,
        simd: S,
        view: &PlaneSlice<'_, T>,
        [first_y, last_y]: [i32; 2],
        stride: usize,
        storage: &mut [T],
        plans: [(usize, usize, u8x16<S>); C],
    ) -> Option<()> {
        let gather = |y: i32| -> Option<[u8x16<S>; C]> {
            let row = y as usize * view.stride_samples();
            let mut values = [u8x16::splat(simd, 0); C];
            for (value, &(offset, _, indices)) in values.iter_mut().zip(&plans) {
                let bytes = T::bytes::<S, PADDED>(simd, view.samples(), row + offset)?;
                *value = simd.swizzle_dyn_u8x16(bytes, indices);
            }
            Some(values)
        };
        let put = |line: &mut [T], values: [u8x16<S>; C]| {
            for (&(_, at, _), value) in plans.iter().zip(values) {
                T::put_bytes(line, at, value);
            }
        };
        let mut lines = storage
            .chunks_exact_mut(stride)
            .take(usize::from(self.rows));
        let above = (first_y - self.row).clamp(0, i32::from(self.rows));
        let inside = (last_y + 1 - self.row).clamp(above, i32::from(self.rows)) - above;
        let edge = gather(first_y)?;
        for line in lines.by_ref().take(above as usize) {
            put(line, edge);
        }
        for (y, line) in (self.row + above..).zip(lines.by_ref().take(inside as usize)) {
            put(line, gather(y)?);
        }
        let edge = gather(last_y)?;
        for line in lines {
            put(line, edge);
        }
        Some(())
    }

    #[cold]
    #[inline(never)]
    fn copy_rows_wide<S: Simd, T: Sample, const PADDED: bool>(
        &self,
        simd: S,
        view: &PlaneSlice<'_, T>,
        [first_y, last_y]: [i32; 2],
        stride: usize,
        storage: &mut [T],
        chunks: usize,
        plan: impl Fn(usize) -> (usize, usize, u8x16<S>),
    ) -> Option<()> {
        let mut plans = [(0usize, 0usize, u8x16::splat(simd, 0)); 8];
        for start in (0..chunks).step_by(plans.len()) {
            let count = (chunks - start).min(plans.len());
            for (i, slot) in plans[..count].iter_mut().enumerate() {
                *slot = plan(start + i);
            }
            let slice = &plans[..count];
            let copy_row = |y: i32, line: &mut [T]| -> Option<()> {
                let row = y as usize * view.stride_samples();
                for &(offset, at, indices) in slice {
                    let bytes = T::bytes::<S, PADDED>(simd, view.samples(), row + offset)?;
                    T::put_bytes(line, at, simd.swizzle_dyn_u8x16(bytes, indices));
                }
                Some(())
            };
            let mut lines = storage
                .chunks_exact_mut(stride)
                .take(usize::from(self.rows));
            let above = (first_y - self.row).clamp(0, i32::from(self.rows));
            let inside = (last_y + 1 - self.row).clamp(above, i32::from(self.rows)) - above;
            let row_width = slice
                .last()
                .map_or(0, |&(_, at, _)| at + 16 / size_of::<T>())
                .min(stride);
            if above > 0 {
                let first = lines.next()?;
                copy_row(first_y, first)?;
                for line in lines.by_ref().take(above as usize - 1) {
                    line[..row_width].copy_from_slice(&first[..row_width]); // splot-copy-ok: replicate top emulated border row
                }
            }
            for (y, line) in (self.row + above..).zip(lines.by_ref().take(inside as usize)) {
                copy_row(y, line)?;
            }
            if let Some(first) = lines.next() {
                copy_row(last_y, first)?;
                for line in lines {
                    line[..row_width].copy_from_slice(&first[..row_width]); // splot-copy-ok: replicate bottom emulated border row
                }
            }
        }
        Some(())
    }
}
#[inline(always)]
pub(super) fn with_block<T: Sample, Res>(
    backend: splot_core::simd::SimdBackend,
    window: &Window,
    view: &PlaneSlice<'_, T>,
    bounds: [i32; 4],
    slot: usize,
    f: impl FnOnce(&Block<'_, T>) -> Res,
) -> Option<Res> {
    if let Some(origin) = window.origin(view.geometry(), bounds) {
        return Some(f(&window.block(
            view.samples(),
            view.stride_samples(),
            origin,
        )));
    }
    emulated(backend, *window, view, bounds, slot, f)
}

#[cold]
#[inline(never)]
fn emulated<T: Sample, Res>(
    backend: splot_core::simd::SimdBackend,
    window: Window,
    view: &PlaneSlice<'_, T>,
    bounds: [i32; 4],
    slot: usize,
    f: impl FnOnce(&Block<'_, T>) -> Res,
) -> Option<Res> {
    if let Some(block) = window.direct_padded_block(view, bounds) {
        return Some(f(&block));
    }
    let len = usize::from(window.rows) * reach(usize::from(window.w));
    T::with_storage(slot, len, |storage| {
        Some(f(&window.emulate(backend, view, bounds, storage)?))
    })
}

pub(super) fn predict<T: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    reference: &PlaneSlice<'_, T>,
    params: &SubpelPredictParams,
    mut sink: Sink<'_>,
    scratch: Option<&mut [i16]>,
) {
    #[inline(always)]
    fn dispatch_scaled<S: Sample>(
        backend: splot_core::simd::SimdBackend,
        view: &PlaneSlice<'_, S>,
        params: &SubpelPredictParams,
        sink: &mut Sink<'_>,
    ) {
        let params = &plane_bounded(view, params);
        let rows = super::validate_subpel_params(params).unwrap_or(0);
        with_subpel_intermediate(super::portable::scaled_stage(rows, params.w), |stage| {
            super::portable::scaled(backend, view, params, sink, (stage, rows));
        });
    }
    if !sink.fits(params.w, params.h) {
        return;
    }
    if params.step_x == 1 << SCALE_SUBPEL_BITS && params.step_y == 1 << SCALE_SUBPEL_BITS {
        let window = Window::new(
            params.interp,
            params.w,
            params.h,
            [params.start_x, params.start_y],
        );
        let bounds = params.bounds();
        if let Some(origin) = window.origin(reference.geometry(), bounds) {
            if let Some(src) = T::u8_slice(reference.samples()) {
                let blk = window.block(src, reference.stride_samples(), origin);
                kernels(backend, &blk, &mut sink, scratch);
                return;
            }
            if let Some(src) = T::u16_slice(reference.samples()) {
                let blk = window.block(src, reference.stride_samples(), origin);
                kernels(backend, &blk, &mut sink, scratch);
                return;
            }
        }
        if let Some(view) = reference.as_u8() {
            emulated(backend, window, view, bounds, 0, |block| {
                kernels(backend, block, &mut sink, scratch);
            });
        } else if let Some(view) = reference.as_u16() {
            emulated(backend, window, view, bounds, 0, |block| {
                kernels(backend, block, &mut sink, scratch);
            });
        }
        return;
    }
    if let Some(view) = reference.as_u8() {
        dispatch_scaled(backend, view, params, &mut sink);
    } else if let Some(view) = reference.as_u16() {
        dispatch_scaled(backend, view, params, &mut sink);
    }
}

pub(super) fn with_stage<R>(
    len: usize,
    scratch: Option<&mut [i16]>,
    f: impl FnOnce(&mut [i16]) -> R,
) -> R {
    match scratch.and_then(|scratch| scratch.get_mut(..len)) {
        Some(stage) => f(stage),
        None if len == 0 => f(&mut []),
        None => with_subpel_intermediate(len, f),
    }
}

/// Copies the samples of a block without filters; `false` when a slice is too short.
/// The reference samples are inside the bit depth, so there is no clip.
#[inline(never)]
pub(super) fn copy<T: Copy>(
    backend: splot_core::simd::SimdBackend,
    block: &Block<'_, T>,
    output: &mut [T],
    stride: usize,
) -> bool {
    let (w, h) = (block.w, block.h);
    let fits_len = |len: usize, s: usize| {
        (h - 1)
            .checked_mul(s)
            .and_then(|end| end.checked_add(w))
            .is_some_and(|end| end <= len)
    };
    let Some(source) = block.source.get(block.origin..).filter(|source| {
        stride >= w && fits_len(source.len(), block.stride) && fits_len(output.len(), stride)
    }) else {
        return false;
    };
    macro_rules! copy_lines {
        ($n:expr) => {{
            for row in 0..h {
                let (s, d) = (row * block.stride, row * stride);
                let Some(src) = source.get(s..s + $n) else {
                    return false;
                };
                let Some(dst) = output.get_mut(d..d + $n) else {
                    return false;
                };
                // splot-copy-ok: a zero-phase prediction is its reference samples
                dst.copy_from_slice(src);
            }
            true
        }};
    }
    match w {
        2 => copy_lines!(2),
        4 => copy_lines!(4),
        8 => copy_lines!(8),
        12 => copy_lines!(12),
        16 => copy_lines!(16),
        24 => copy_lines!(24),
        32 if size_of::<T>() == 1 => copy_lines!(32),
        32 => splot_core::with_simd!(backend, simd => copy_lines!(32)),
        64 => splot_core::with_simd!(backend, simd => copy_lines!(64)),
        128 => splot_core::with_simd!(backend, simd => copy_lines!(128)),
        256 => splot_core::with_simd!(backend, simd => copy_lines!(256)),
        _ => copy_lines!(w),
    }
}

pub(super) fn kernels<T: Sample>(
    backend: splot_core::simd::SimdBackend,
    block: &Block<'_, T>,
    sink: &mut Sink<'_>,
    scratch: Option<&mut [i16]>,
) {
    let covered = block.stride >= reach(block.w);
    #[cfg(target_arch = "x86_64")]
    let covered = covered || {
        const STRIP_SAMPLES: usize = 16 + 8;
        block.w >= STRIP_SAMPLES
            && block.stride >= block.w
            && backend.avx2_token().is_some()
            && block.source.len()
                >= block.start(block.source_rows().saturating_sub(1)) + reach(block.w)
    };
    if covered
        && (super::eight_bit::predict(backend, block, sink)
            || super::sixteen_bit::predict(backend, block, sink)
            || (block.w == 2 && two_columns(backend, block, sink)))
    {
        return;
    }
    portable(backend, block, sink, scratch);
}

#[inline(never)]
fn two_columns<T: Sample>(
    backend: splot_core::simd::SimdBackend,
    block: &Block<'_, T>,
    sink: &mut Sink<'_>,
) -> bool {
    (0..block.h).step_by(16).all(|top| {
        let band = &Block {
            origin: block.start(top),
            w: 4,
            h: (block.h - top).min(16),
            ..*block
        };
        let rows = (top, band.h);
        match sink {
            Sink::Put { output, stride } => keep_two(output, *stride, rows, |output| {
                kernels(backend, band, &mut Sink::Put { output, stride: 4 }, None);
            }),
            Sink::PutWide {
                output,
                stride,
                max,
            } => keep_two(output, *stride, rows, |out| {
                kernels(
                    backend,
                    band,
                    &mut Sink::PutWide {
                        output: out,
                        stride: 4,
                        max: *max,
                    },
                    None,
                );
            }),
            _ => false,
        }
    })
}

fn keep_two<P: Copy + Default>(
    output: &mut [P],
    stride: usize,
    (top, h): (usize, usize),
    put: impl FnOnce(&mut [P]),
) -> bool {
    let mut staged = [P::default(); 64];
    put(&mut staged[..4 * h]);
    let Some((body, last)) = super::rows::rows_mut(output, top * stride, stride, 2, h) else {
        return false;
    };
    for (row, lanes) in body.chain([last]).zip(staged.as_chunks::<4>().0) {
        if let Some(slot) = row.first_chunk_mut::<2>() {
            *slot = [lanes[0], lanes[1]];
        }
    }
    true
}

#[cold]
#[inline(never)]
pub(super) fn portable<T: Sample>(
    backend: splot_core::simd::SimdBackend,
    block: &Block<'_, T>,
    sink: &mut Sink<'_>,
    scratch: Option<&mut [i16]>,
) {
    with_stage(stage_needed(block), scratch, |stage| {
        super::portable::predict(backend, block, sink, stage);
    });
}

#[inline(always)]
pub(super) fn is_cell(
    w: usize,
    h: usize,
    horizontal: Option<&Taps>,
    vertical: Option<&Taps>,
) -> bool {
    let small = |taps: Option<&Taps>| taps.is_none_or(|taps| taps.count <= 2);
    w == h && (w == 8 || (w == 4 && small(horizontal) && small(vertical)))
}

#[inline(always)]
pub(super) fn compound<T: Sample, O: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    references: [&PlaneSlice<'_, T>; 2],
    windows: [Window; 2],
    bounds: [[i32; 4]; 2],
    clip: (i32, u16),
    output: &mut [O],
    stride: usize,
) -> bool {
    let place = |window: &Window, view: &PlaneSlice<'_, T>, bounds: [i32; 4]| {
        window.origin(view.geometry(), bounds)
    };
    if let (Some(first), Some(second)) = (
        place(&windows[0], references[0], bounds[0]),
        place(&windows[1], references[1], bounds[1]),
    ) {
        let first = windows[0].block(
            references[0].samples(),
            references[0].stride_samples(),
            first,
        );
        let second = windows[1].block(
            references[1].samples(),
            references[1].stride_samples(),
            second,
        );
        return compound_blocks(backend, [&first, &second], clip, output, stride);
    }
    compound_emulated(backend, references, windows, bounds, clip, output, stride)
}

#[cold]
#[inline(never)]
pub(super) fn compound_emulated<T: Sample, O: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    references: [&PlaneSlice<'_, T>; 2],
    windows: [Window; 2],
    bounds: [[i32; 4]; 2],
    clip: (i32, u16),
    output: &mut [O],
    stride: usize,
) -> bool {
    if let (Some(a), Some(b)) = (
        windows[0].direct_padded_block(references[0], bounds[0]),
        windows[1].direct_padded_block(references[1], bounds[1]),
    ) {
        return compound_blocks(backend, [&a, &b], clip, output, stride);
    }
    let cell = windows.iter().all(|w| {
        w.w == windows[0].w && is_cell(usize::from(w.w), usize::from(w.h), w.horizontal, w.vertical)
    });
    if cell
        && clamped_cell(
            backend,
            references,
            &windows,
            bounds,
            clip,
            &mut *output,
            stride,
        )
    {
        return true;
    }
    copied(backend, references, &windows, bounds, clip, output, stride)
}

pub(super) fn copied<T: Sample, O: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    references: [&PlaneSlice<'_, T>; 2],
    windows: &[Window; 2],
    bounds: [[i32; 4]; 2],
    clip: (i32, u16),
    output: &mut [O],
    stride: usize,
) -> bool {
    with_block(backend, &windows[0], references[0], bounds[0], 0, |a| {
        with_block(backend, &windows[1], references[1], bounds[1], 1, |b| {
            compound_blocks(backend, [a, b], clip, output, stride)
        })
    })
    .flatten()
    .unwrap_or(false)
}

fn clamped_cell<T: Sample, O: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    references: [&PlaneSlice<'_, T>; 2],
    windows: &[Window; 2],
    bounds: [[i32; 4]; 2],
    clip: (i32, u16),
    output: &mut [O],
    stride: usize,
) -> bool {
    if let ([Some(first), Some(second)], Some(output)) = (
        references.map(PlaneSlice::as_u8),
        O::u8_slice_mut(&mut *output),
    ) {
        let views = [first, second];
        return super::eight_bit::compound_windows(
            backend, views, windows, bounds, clip.0, output, stride,
        );
    }
    if let ([Some(first), Some(second)], Some(output)) = (
        references.map(PlaneSlice::as_u16),
        O::u16_slice_mut(&mut *output),
    ) {
        let views = [first, second];
        return super::sixteen_bit::compound_windows(
            backend, views, windows, bounds, clip, output, stride,
        );
    }
    false
}

#[inline(always)]
pub(super) fn compound_blocks<T: Sample, O: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    blocks: [&Block<'_, T>; 2],
    (forward, max): (i32, u16),
    output: &mut [O],
    stride: usize,
) -> bool {
    let (w, h) = (blocks[0].w, blocks[0].h);
    let still = blocks
        .iter()
        .all(|block| block.horizontal.is_none() && block.vertical.is_none());
    let is_small_still = still && w == h && (w == 4 || w == 8);
    let origins = blocks.map(|b| b.origin);
    if let (Some(first), Some(second), Some(output)) = (
        T::u8_slice(blocks[0].source),
        T::u8_slice(blocks[1].source),
        O::u8_slice_mut(&mut *output),
    ) {
        if is_small_still
            && super::cell::fullpel(
                backend,
                [(first, blocks[0].stride), (second, blocks[1].stride)],
                origins,
                w,
                (forward, max),
                output,
                stride,
            )
        {
            return true;
        }
        let blocks = [blocks[0].with_source(first), blocks[1].with_source(second)];
        super::eight_bit::compound(backend, [&blocks[0], &blocks[1]], forward, output, stride);
        return true;
    }
    if let (Some(first), Some(second), Some(output)) = (
        T::u16_slice(blocks[0].source),
        T::u16_slice(blocks[1].source),
        O::u16_slice_mut(&mut *output),
    ) {
        if is_small_still
            && super::cell::fullpel(
                backend,
                [(first, blocks[0].stride), (second, blocks[1].stride)],
                origins,
                w,
                (forward, max),
                output,
                stride,
            )
        {
            return true;
        }
        if still || w * h <= 64 {
            let blocks = [blocks[0].with_source(first), blocks[1].with_source(second)];
            let blocks = [&blocks[0], &blocks[1]];
            if still {
                super::portable::compound_u16(
                    backend,
                    blocks,
                    forward,
                    max,
                    &mut [],
                    output,
                    stride,
                );
                return true;
            }
            if super::sixteen_bit::compound(backend, blocks, (forward, max), output, stride) {
                return true;
            }
        }
    }
    two_pass(backend, blocks, (forward, max), output, stride)
}

#[inline(never)]
pub(super) fn two_pass<T: Sample, O: ReconSample>(
    backend: splot_core::simd::SimdBackend,
    blocks: [&Block<'_, T>; 2],
    (forward, max): (i32, u16),
    output: &mut [O],
    stride: usize,
) -> bool {
    let (w, h) = (blocks[0].w, blocks[0].h);
    if (T::u8_slice(blocks[0].source).is_some() && O::u8_slice_mut(&mut *output).is_some())
        || (T::u16_slice(blocks[0].source).is_some()
            && O::u16_slice_mut(&mut *output).is_some()
            && max <= 1023)
    {
        return with_compound_pred0_narrow(w * h, |pred0| {
            kernels(
                backend,
                blocks[0],
                &mut Sink::PrepNarrow {
                    output: pred0,
                    stride: w,
                },
                None,
            );
            let mut sink = if let Some(output) = O::u8_slice_mut(&mut *output) {
                Sink::AverageNarrow {
                    pred0,
                    forward,
                    output,
                    stride,
                }
            } else if let Some(output) = O::u16_slice_mut(output) {
                Sink::AverageWideNarrow {
                    pred0,
                    forward,
                    output,
                    stride,
                    max,
                }
            } else {
                return false;
            };
            kernels(backend, blocks[1], &mut sink, None);
            true
        });
    }
    let two = |output: &mut [O], pred0: &[i32]| {
        let mut sink = if let Some(output) = O::u8_slice_mut(&mut *output) {
            Sink::Average {
                pred0,
                forward,
                output,
                stride,
            }
        } else if let Some(output) = O::u16_slice_mut(output) {
            Sink::AverageWide {
                pred0,
                forward,
                output,
                stride,
                max,
            }
        } else {
            return false;
        };
        kernels(backend, blocks[1], &mut sink, None);
        true
    };
    with_compound_pred0(w * h, |pred0| {
        kernels(
            backend,
            blocks[0],
            &mut Sink::Prep {
                output: pred0,
                stride: w,
                max,
            },
            None,
        );
        two(output, pred0)
    })
}
