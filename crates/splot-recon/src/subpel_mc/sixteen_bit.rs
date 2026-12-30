// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Unscaled § 7.13.3.18 interpolation of 16-bit storage in word lanes.

use super::block::{self, Block, Sink, Window, is_cell};
use super::cell::{Cell, Plane, Shape, Written};
use crate::PlaneSlice;
use crate::format::ReconSample;
use splot_core::simd::SimdBackend;

#[cfg(target_arch = "x86_64")]
mod avx2;
#[cfg(target_arch = "x86_64")]
pub(crate) mod avx512;
#[cfg(target_arch = "aarch64")]
mod neon;
#[cfg(test)]
mod tests;

macro_rules! dispatch {
    ($backend:expr, $f:ident($($arg:expr),* $(,)?), $fallback:expr) => {{
        #[cfg(target_arch = "x86_64")]
        if let Some(t) = $backend.avx2_token() { return avx2::$f(t, $($arg),*); }
        #[cfg(target_arch = "aarch64")]
        if let Some(t) = $backend.neon_token() { return neon::$f(t, $($arg),*); }
        $fallback
    }};
}

fn fits<T>(b: &Block<'_, T>) -> bool {
    (b.w == 4 && b.h.is_multiple_of(2)) || b.w >= 8
}

pub(super) fn predict<T: ReconSample>(be: SimdBackend, b: &Block<'_, T>, s: &mut Sink<'_>) -> bool {
    let Some(source) = T::u16_slice(b.source) else {
        return false;
    };
    let b = b.with_source(source);
    if b.horizontal.is_none() && b.vertical.is_none() {
        return match s {
            Sink::PutWide { output, stride, .. } => block::copy(be, &b, output, *stride),
            _ => false,
        };
    }
    let bad = matches!(
        s,
        Sink::Put { .. } | Sink::Average { .. } | Sink::AverageNarrow { .. }
    );
    if !fits(&b) || bad {
        return false;
    }
    predict_u16(be, &b, s);
    true
}

#[inline]
fn predict_u16(be: SimdBackend, b: &Block<'_, u16>, s: &mut Sink<'_>) {
    if b.w == 4 && b.horizontal.is_some_and(|taps| taps.count > 2) {
        block::portable(be, b, s, None);
        return;
    }
    #[cfg(target_arch = "x86_64")]
    if be.avx2_token().is_some() && matches!(s, Sink::Prep { .. } | Sink::AverageWide { .. }) {
        let narrow = matches!(
            s,
            Sink::Prep { stride, max, .. } if *max <= 1023 && *stride == b.w
        ) || matches!(s, Sink::AverageWide { max, .. } if *max <= 1023);
        if narrow {
            narrow_sink(be, b, s);
        } else {
            block::portable(be, b, s, None);
        }
        return;
    }
    #[cfg(target_arch = "x86_64")]
    if let Some(v4) = be.avx512_v4()
        && b.w >= 16
        && crate::avx512_v4::subpel_u16_predict(v4, b, s)
    {
        return;
    }
    dispatch!(be, predict(b, s), block::portable(be, b, s, None));
}

#[cfg(target_arch = "x86_64")]
#[inline(never)]
fn narrow_sink(be: SimdBackend, b: &Block<'_, u16>, s: &mut Sink<'_>) {
    use fearless_simd::{Simd, SimdBase, SimdNarrow, SimdSplit, i16x8, i32x8};
    fn map8<S, D>(dst: &mut [D], src: &[S], mut f: impl FnMut(&mut [D; 8], &[S; 8])) {
        if let (Some(d), Some(s)) = (dst.last_chunk_mut(), src.last_chunk()) {
            f(d, s);
        }
        dst.as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip(src.as_chunks::<8>().0)
            .for_each(|(d, s)| f(d, s));
    }
    super::with_compound_pred0_narrow(b.w * b.h, |narrow| match s {
        Sink::Prep { output, .. } => {
            predict_u16(
                be,
                b,
                &mut Sink::PrepNarrow {
                    output: &mut *narrow,
                    stride: b.w,
                },
            );
            let Some(out) = output.get_mut(..narrow.len()) else {
                return;
            };
            splot_core::with_simd!(be, simd => splot_core::in_scope!(simd, {
                let bias = i32x8::splat(simd, super::COMPOUND_BIAS_10BIT);
                map8(out, narrow, |d, s| {
                    let (lo, hi) = simd.widen_i16x8(i16x8::load_array_ref(simd, s));
                    (simd.combine_i32x4(lo, hi) + bias).store_array(d);
                });
            }));
        }
        Sink::AverageWide {
            pred0,
            forward,
            output,
            stride,
            max,
        } => {
            let Some(p0) = pred0.get(..narrow.len()) else {
                return;
            };
            splot_core::with_simd!(be, simd => splot_core::in_scope!(simd, {
                let bias = i32x8::splat(simd, super::COMPOUND_BIAS_10BIT);
                map8(narrow, p0, |d, s| {
                    let (lo, hi) = (i32x8::load_array_ref(simd, s) - bias).split();
                    lo.narrow(hi).store_array(d);
                });
            }));
            predict_u16(
                be,
                b,
                &mut Sink::AverageWideNarrow {
                    pred0: narrow,
                    forward: *forward,
                    output,
                    stride: *stride,
                    max: *max,
                },
            );
        }
        _ => {}
    });
}

pub(super) fn compound(
    be: SimdBackend,
    bs: [&Block<'_, u16>; 2],
    clip: (i32, u16),
    out: &mut [u16],
    st: usize,
) -> bool {
    let (w, h) = (bs[0].w, bs[0].h);
    let cell = |b: &Block<'_, u16>| b.w == w && b.h == h && is_cell(w, h, b.horizontal, b.vertical);
    if !(cell(bs[0]) && cell(bs[1])) {
        return false;
    }
    compound_cell(be, bs, clip, out, st);
    true
}

#[inline]
fn compound_cell(
    be: SimdBackend,
    bs: [&Block<'_, u16>; 2],
    clip: (i32, u16),
    out: &mut [u16],
    st: usize,
) {
    dispatch!(be, compound_cell(bs, clip, out, st), {
        let len = bs.map(block::stage_needed);
        block::with_stage(len[0].max(len[1]), None, |stage| {
            super::portable::compound_u16(be, bs, clip.0, clip.1, stage, out, st);
        });
    });
}

pub(super) fn compound_windows(
    be: SimdBackend,
    views: [&PlaneSlice<'_, u16>; 2],
    windows: &[Window; 2],
    bounds: [[i32; 4]; 2],
    clip: (i32, u16),
    out: &mut [u16],
    st: usize,
) -> bool {
    dispatch!(
        be,
        compound_windows(views, windows, bounds, clip, out, st),
        block::copied(be, views, windows, bounds, clip, out, st)
    )
}

pub(super) fn program(
    be: SimdBackend,
    ps: &mut [Option<Plane<'_, '_, u16>>; 2],
    sh: &Shape,
    cs: &[Cell],
    clip: (i32, u16),
) -> Written {
    dispatch!(be, program(ps, sh, cs, clip), {
        let _ = (be, ps, sh, cs, clip);
        [[0; 4]; 2]
    })
}
