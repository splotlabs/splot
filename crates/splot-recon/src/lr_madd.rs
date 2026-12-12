// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! 16-lane § 7.20.3 and § 7.20.4 row kernels on `pmaddwd` tap pairs.

#[cfg(not(target_arch = "x86_64"))]
use fearless_simd::i32x4;
use fearless_simd::{Simd, SimdIntWiden, i16x16, i32x8, prelude::*, u16x16};
use splot_core::simd::SimdBackend;

use crate::wienerns_filter::{LumaSimdOutput, LumaSimdSource};

#[expect(
    clippy::inline_always,
    reason = "preserves constant propagation and avoids per-chunk LR dispatch calls"
)]
#[inline(always)]
pub(crate) fn in_lane(backend: SimdBackend) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        backend.avx2_token().is_some()
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = backend;
        false
    }
}

pub(crate) type MaddPattern = [i16; 8];

pub(crate) type MaddWeights = [[i16; 16]; 2];

#[inline]
pub(crate) fn arrange_into(in_lane: bool, weights: &mut MaddWeights, cells: [&MaddPattern; 4]) {
    let [a, b, c, d] = if in_lane {
        [cells[0], cells[2], cells[1], cells[3]]
    } else {
        cells
    };
    #[cfg(not(target_arch = "x86_64"))]
    {
        weights[0] = [
            a[0], a[0], a[0], a[0], b[0], b[0], b[0], b[0], c[0], c[0], c[0], c[0], d[0], d[0],
            d[0], d[0],
        ];
        weights[1] = [
            a[1], a[1], a[1], a[1], b[1], b[1], b[1], b[1], c[1], c[1], c[1], c[1], d[1], d[1],
            d[1], d[1],
        ];
    }
    #[cfg(target_arch = "x86_64")]
    for (half, [low, high]) in weights.iter_mut().zip([[a, b], [c, d]]) {
        let (first, second) = half.split_at_mut(8);
        first.copy_from_slice(low); // splot-copy-ok: one cell's weights into its vector half
        second.copy_from_slice(high); // splot-copy-ok: one cell's weights into its vector half
    }
}

pub(crate) type LaneClass = ([i16; 16], i16);

#[derive(Clone, Copy)]
pub(crate) enum Classes<'a> {
    Uniform(&'a LaneClass),
    Cells {
        cells: &'a [u8],
        table: &'a [LaneClass],
    },
}

impl<'a> Classes<'a> {
    #[inline]
    pub(crate) fn group(self, group: usize) -> Option<[&'a LaneClass; 4]> {
        match self {
            Self::Uniform(class) => Some([class; 4]),
            Self::Cells { cells, table } => {
                let ids = cells.get(4 * group..)?.first_chunk::<4>()?;
                let class = |id: u8| table.get(usize::from(id) % table.len().max(1));
                Some([
                    class(ids[0])?,
                    class(ids[1])?,
                    class(ids[2])?,
                    class(ids[3])?,
                ])
            }
        }
    }
}

#[inline]
pub(crate) fn pattern(class: &LaneClass, pairs: usize, pair: usize) -> MaddPattern {
    let [low, high] = match class.0.get(2 * pair..2 * pair + 2) {
        Some(&[low, high]) if pair < pairs => [low, high],
        _ => [class.1, 1 << 6],
    };
    [low, high, low, high, low, high, low, high]
}

#[inline]
pub(crate) fn run_weights<F: TapPairs>(
    backend: SimdBackend,
    classes: [&LaneClass; 4],
) -> [MaddWeights; 9] {
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = backend.avx2_token() {
        return in_lane_weights(t, classes, F::TAPS.len() / 2);
    }
    pattern_weights::<F>(in_lane(backend), classes)
}

#[inline]
fn pattern_weights<F: TapPairs>(in_lane: bool, classes: [&LaneClass; 4]) -> [MaddWeights; 9] {
    let pairs = F::TAPS.len() / 2;
    let mut weights = [[[0; 16]; 2]; 9];
    for (pair, weights) in weights.iter_mut().enumerate().take(pairs + 1) {
        let cells: [MaddPattern; 4] =
            core::array::from_fn(|cell| pattern(classes[cell], pairs, pair));
        arrange_into(in_lane, weights, cells.each_ref());
    }
    weights
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn in_lane_weights(
    t: fearless_simd::Avx2,
    classes: [&LaneClass; 4],
    pairs: usize,
) -> [MaddWeights; 9] {
    use core::arch::x86_64::*;
    use fearless_simd::{Avx2, SimdInto};

    fearless_simd::kernel!(
        #[inline(always)]
        fn kernel(t: Avx2, classes: [&LaneClass; 4], pairs: usize) -> [MaddWeights; 9] {
            let load =
                |class: &LaneClass| -> __m256i { i16x16::load_array_ref(t, &class.0).into() };
            let center = |class: &LaneClass| i32::from(class.1 as u16) | (1 << 22);
            let store = |weights: &mut [i16; 16], lanes: __m256i| {
                let lanes: i16x16<Avx2> = lanes.simd_into(t);
                lanes.store_array(weights);
            };
            let mut weights = [[[0; 16]; 2]; 9];
            for (half, (low, high)) in [(classes[0], classes[2]), (classes[1], classes[3])]
                .into_iter()
                .enumerate()
            {
                let (x, y) = (load(low), load(high));
                let first = _mm256_permute2x128_si256::<0x20>(x, y);
                let last = _mm256_permute2x128_si256::<0x31>(x, y);
                macro_rules! pair {
                    ($($pair:literal $lanes:ident $imm:literal),*) => {$(
                        if $pair < pairs {
                            store(&mut weights[$pair][half], _mm256_shuffle_epi32::<$imm>($lanes));
                        }
                    )*};
                }
                pair!(0 first 0x00, 1 first 0x55, 2 first 0xaa, 3 first 0xff);
                pair!(4 last 0x00, 5 last 0x55, 6 last 0xaa, 7 last 0xff);
                if let Some(weights) = weights.get_mut(pairs) {
                    let (a, b) = (center(low), center(high));
                    store(
                        &mut weights[half],
                        _mm256_setr_epi32(a, a, a, a, b, b, b, b),
                    );
                }
            }
            weights
        }
    );
    kernel(t, classes, pairs)
}

#[inline]
pub(crate) fn filter_run<
    F: TapPairs,
    T: LumaSimdSource,
    O: LumaSimdOutput,
    const ROWS: usize,
    const REACH: usize,
>(
    backend: SimdBackend,
    window: &[&[T]],
    rows: usize,
    span: (usize, usize),
    classes: Classes<'_>,
    (output, stride): (&mut [O], usize),
    max_sample: u16,
) -> bool {
    #[cfg(target_arch = "aarch64")]
    if let Some(t) = backend.neon_token() {
        let (window, out) = (T::lane_rows(window), O::lanes_mut(output));
        return F::by_lane(t, window, rows, span, classes, (out, stride), max_sample);
    }
    filter_run_groups::<F, T, O, ROWS, REACH>(
        backend,
        window,
        rows,
        span,
        classes,
        (output, stride),
        max_sample,
    )
}

#[inline]
fn filter_run_groups<
    F: TapPairs,
    T: LumaSimdSource,
    O: LumaSimdOutput,
    const ROWS: usize,
    const REACH: usize,
>(
    backend: SimdBackend,
    window: &[&[T]],
    rows: usize,
    (x, end): (usize, usize),
    classes: Classes<'_>,
    (output, stride): (&mut [O], usize),
    max_sample: u16,
) -> bool {
    splot_core::in_scope!(backend, {
        const MAX_ROWS: usize = 16;
        let pairs = F::TAPS.len() / 2;
        let span = end.saturating_sub(x) & !15;
        if span == 0 || rows == 0 {
            return true;
        }
        let need = rows + ROWS - 1;
        let reach = span + REACH - 16;
        let Some(first) = window.first().and_then(|row| row.get(x..x + reach)) else {
            return false;
        };
        if need > MAX_ROWS || window.len() < need {
            return false;
        }
        let mut source = [first; MAX_ROWS];
        for (slot, row) in source.iter_mut().zip(window).take(need) {
            match row.get(x..x + reach) {
                Some(row) => *slot = row,
                None => return false,
            }
        }
        let mut targets: [&mut [O]; MAX_ROWS] = Default::default();
        let mut rest = output;
        for (r, slot) in targets.iter_mut().enumerate().take(rows) {
            let skip = if r == 0 {
                Some(x)
            } else {
                stride.checked_sub(span)
            };
            let Some(after) = skip
                .and_then(|skip| rest.get_mut(skip..))
                .filter(|after| after.len() >= span)
            else {
                return false;
            };
            (*slot, rest) = after.split_at_mut(span);
        }
        let uniform = match classes {
            Classes::Uniform(class) => Some(run_weights::<F>(backend, [class; 4])),
            Classes::Cells { .. } => None,
        };
        for (index, col) in (0..span).step_by(16).enumerate() {
            let cell_weights;
            let weights = match &uniform {
                Some(weights) => weights,
                None => match classes.group(index) {
                    Some(cells) => {
                        cell_weights = run_weights::<F>(backend, cells);
                        &cell_weights
                    }
                    None => return false,
                },
            };
            let Some(head) = first.get(col..).and_then(<[T]>::first_chunk::<REACH>) else {
                return false;
            };
            let mut group = [head; MAX_ROWS];
            for (slot, row) in group.iter_mut().zip(&source).take(need) {
                match row.get(col..).and_then(<[T]>::first_chunk::<REACH>) {
                    Some(row) => *slot = row,
                    None => return false,
                }
            }
            let mut r = 0;
            while r < rows {
                #[cfg(target_arch = "x86_64")]
                if r + 1 < rows
                    && let Some(token) = backend.avx2_token()
                    && let Some(values) = group.get(r..need).and_then(|window| {
                        let weights = &weights[..=pairs];
                        if uniform.is_some() {
                            F::avx2::<T, 2, REACH, true>(token, window, weights, max_sample)
                        } else {
                            F::avx2::<T, 2, REACH, false>(token, window, weights, max_sample)
                        }
                    })
                {
                    let Ok(pair) = targets.get_disjoint_mut([r, r + 1]) else {
                        return false;
                    };
                    for (values, target) in values.into_iter().zip(pair) {
                        let Some(target) = target.get_mut(col..).and_then(<[O]>::first_chunk_mut)
                        else {
                            return false;
                        };
                        <O as LumaSimdOutput>::store16(token, values, target);
                    }
                    r += 2;
                    continue;
                }
                let (Some(rows_of), Some(target)) = (
                    group.get(r..).and_then(<[_]>::first_chunk::<ROWS>),
                    targets
                        .get_mut(r)
                        .and_then(|target| target.get_mut(col..))
                        .and_then(<[O]>::first_chunk_mut::<16>),
                ) else {
                    return false;
                };
                filter16_store::<F, T, O, ROWS, REACH>(
                    backend,
                    rows_of,
                    &weights[..=pairs],
                    max_sample,
                    target,
                );
                r += 1;
            }
        }
        true
    })
}

#[cfg(test)]
pub(crate) mod row_fixture {
    use super::*;
    use crate::kernel_timing::{Fixture, KernelSource, checked_case};

    pub(crate) struct Rows<'a> {
        pub window: &'a [&'a [u8]],
        pub classes: Classes<'a>,
        pub width: usize,
        pub height: usize,
        pub stride: usize,
        pub max_sample: u16,
    }

    pub(crate) fn checked_word_rows<
        'a,
        F: TapPairs,
        const WINDOW: usize,
        const REACH: usize,
        const N: usize,
    >(
        backend: SimdBackend,
        name: &str,
        word_rows: impl Fn() -> Rows<'a>,
        fixture: &Fixture<'_>,
        word_descriptor: &str,
        expected: &[u8; N],
        word_wrapper: impl FnMut(&mut [u8; N]) -> bool,
    ) {
        let isa = backend.kind().as_str();
        let (selector, route, source) = match isa {
            "neon" => ("word-neon", "by-lane.neon", KernelSource::NativeSimd(isa)),
            "avx2" => ("word-avx2", "groups.avx2", KernelSource::NativeSimd(isa)),
            _ => ("word-generic", isa, KernelSource::generic(isa)),
        };
        let work = fixture.workload_id;
        let mut output = [expected[0]; N];
        let check = |out: &[u8; N], wrote: bool| {
            assert!(wrote);
            assert_eq!(out, expected);
        };
        checked_case(
            &format!("{work}/word"),
            &Fixture {
                descriptor: word_descriptor,
                implementation: &format!("{name}.word.dispatch.{route}"),
                source,
                production_dispatch: false,
                ..*fixture
            },
            &mut output,
            word_wrapper,
            check,
        );

        let direct = Fixture {
            implementation: &format!("{name}.word.{route}"),
            source,
            production_dispatch: false,
            ..*fixture
        };
        let selector = format!("{work}/{selector}");
        output.fill(expected[0]);
        #[cfg(target_arch = "aarch64")]
        let run = {
            let token = backend.token();
            move |out: &mut [u8; N]| {
                let rows = word_rows();
                F::by_lane(
                    token,
                    by_lane::Rows::Bytes(rows.window),
                    rows.height,
                    (0, rows.width),
                    rows.classes,
                    (by_lane::Out::Bytes(&mut out[1..]), rows.stride),
                    rows.max_sample,
                )
            }
        };
        #[cfg(not(target_arch = "aarch64"))]
        let run = |out: &mut [u8; N]| {
            let rows = word_rows();
            filter_run_groups::<F, _, _, WINDOW, REACH>(
                backend,
                rows.window,
                rows.height,
                (0, rows.width),
                rows.classes,
                (&mut out[1..], rows.stride),
                rows.max_sample,
            )
        };
        checked_case(&selector, &direct, &mut output, run, check);
    }
}

pub(crate) trait TapPairs {
    const RADIUS: usize;
    const TAPS: &'static [(isize, isize)];
    #[cfg(target_arch = "x86_64")]
    fn avx2<T: LumaSimdSource, const N: usize, const REACH: usize, const SAME: bool>(
        t: fearless_simd::Avx2,
        window: &[&[T; REACH]],
        weights: &[MaddWeights],
        max_sample: u16,
    ) -> Option<[[u16; 16]; N]>;
    #[cfg(target_arch = "aarch64")]
    fn by_lane(
        t: fearless_simd::Neon,
        window: by_lane::Rows<'_>,
        rows: usize,
        span: (usize, usize),
        classes: Classes<'_>,
        output: (by_lane::Out<'_>, usize),
        max_sample: u16,
    ) -> bool;
}

#[cfg(target_arch = "aarch64")]
macro_rules! by_lane_kernel {
    ($taps:ty, $rows:literal, $reach:literal) => {
        fn by_lane(
            t: fearless_simd::Neon,
            window: $crate::lr_madd::by_lane::Rows<'_>,
            rows: usize,
            span: (usize, usize),
            classes: $crate::lr_madd::Classes<'_>,
            output: ($crate::lr_madd::by_lane::Out<'_>, usize),
            max_sample: u16,
        ) -> bool {
            use $crate::lr_madd::Classes;
            use $crate::lr_madd::by_lane::{Out, Rows, filter_run};

            fearless_simd::kernel!(
                #[inline]
                fn kernel(
                    t: Neon,
                    window: Rows<'_>,
                    rows: usize,
                    span: (usize, usize),
                    classes: Classes<'_>,
                    output: (Out<'_>, usize),
                    max_sample: u16,
                ) -> bool {
                    let (output, stride) = output;
                    macro_rules! run {
                        ($window:expr, $output:expr) => {
                            filter_run::<$taps, _, _, $rows, $reach>(
                                t,
                                $window,
                                rows,
                                span,
                                classes,
                                ($output, stride),
                                max_sample,
                            )
                        };
                    }
                    match (window, output) {
                        (Rows::Words(window), Out::Words(output)) => run!(window, output),
                        (Rows::Words(window), Out::Bytes(output)) => run!(window, output),
                        (Rows::Bytes(window), Out::Words(output)) => run!(window, output),
                        (Rows::Bytes(window), Out::Bytes(output)) => run!(window, output),
                    }
                }
            );
            kernel(t, window, rows, span, classes, output, max_sample)
        }
    };
}

#[cfg(target_arch = "aarch64")]
pub(crate) use by_lane_kernel;

#[expect(
    clippy::inline_always,
    reason = "measured: the row kernel must inline into its group loop"
)]
#[inline(always)]
pub(crate) fn filter16_store<
    F: TapPairs,
    T: LumaSimdSource,
    O: LumaSimdOutput,
    const ROWS: usize,
    const REACH: usize,
>(
    backend: SimdBackend,
    window: &[&[T; REACH]; ROWS],
    weights: &[MaddWeights],
    max_sample: u16,
    output: &mut [O; 16],
) {
    #[cfg(target_arch = "x86_64")]
    if let Some(token) = backend.avx2_token()
        && let Some([values]) = F::avx2::<T, 1, REACH, false>(token, window, weights, max_sample)
    {
        <O as LumaSimdOutput>::store16(token, values, output);
        return;
    }
    splot_core::with_simd!(backend, simd => {
        let values = portable::<_, F, T, ROWS, REACH>(simd, window, weights, max_sample);
        <O as LumaSimdOutput>::store16(simd, values, output);
    });
}

#[expect(
    clippy::inline_always,
    reason = "measured: the row kernel must inline into its group loop"
)]
#[inline(always)]
fn portable<S: Simd, F: TapPairs, T: LumaSimdSource, const ROWS: usize, const REACH: usize>(
    simd: S,
    window: &[&[T; REACH]; ROWS],
    weights: &[MaddWeights],
    max_sample: u16,
) -> [u16; 16] {
    let r = F::RADIUS;
    let load = |row: usize, col: usize| -> i16x16<S> {
        window
            .get(row)
            .and_then(|row| row.get(col..))
            .and_then(<[T]>::first_chunk::<16>)
            .map_or_else(
                || i16x16::splat(simd, 0),
                |lanes| T::widen16(simd, lanes).bitcast(),
            )
    };
    let term = |j: usize| {
        let (dy, dx) = F::TAPS[j];
        load(r.wrapping_add_signed(dy), r.wrapping_add_signed(dx))
            + load(r.wrapping_add_signed(-dy), r.wrapping_add_signed(-dx))
    };
    #[cfg(not(target_arch = "x86_64"))]
    let mut sums = [i32x4::splat(simd, 0); 4];
    #[cfg(not(target_arch = "x86_64"))]
    let mut add_term = |j: usize, w: &[i16; 16]| {
        let (a_lo, a_hi) = simd.split_i16x16(term(j));
        let w_lo = fearless_simd::i16x8::from_slice(simd, &w[..8]);
        let w_hi = fearless_simd::i16x8::from_slice(simd, &w[8..]);
        let (p0, p1) = a_lo.widening_mul(w_lo);
        let (p2, p3) = a_hi.widening_mul(w_hi);
        sums[0] += p0;
        sums[1] += p1;
        sums[2] += p2;
        sums[3] += p3;
    };
    #[cfg(target_arch = "x86_64")]
    let mut sums = [i32x8::splat(simd, 0); 2];
    #[cfg(target_arch = "x86_64")]
    let mut add = |(low, high): (i16x16<S>, i16x16<S>), weights: &MaddWeights| {
        sums[0] += low.pairwise_dot_product(i16x16::load_array_ref(simd, &weights[0]));
        sums[1] += high.pairwise_dot_product(i16x16::load_array_ref(simd, &weights[1]));
    };
    let pairs = F::TAPS.len() / 2;
    macro_rules! pair_step {
        ($pair:literal) => {
            if $pair < pairs
                && let Some(weights) = weights.get($pair)
            {
                #[cfg(not(target_arch = "x86_64"))]
                {
                    add_term(2 * $pair, &weights[0]);
                    add_term(2 * $pair + 1, &weights[1]);
                }
                #[cfg(target_arch = "x86_64")]
                add(term(2 * $pair).interleave(term(2 * $pair + 1)), weights);
            }
        };
    }
    pair_step!(0);
    pair_step!(1);
    pair_step!(2);
    pair_step!(3);
    pair_step!(4);
    pair_step!(5);
    pair_step!(6);
    pair_step!(7);
    if let Some(weights) = weights.get(pairs) {
        #[cfg(not(target_arch = "x86_64"))]
        {
            let (a_lo, a_hi) = simd.split_i16x16(load(r, r));
            let w_lo = fearless_simd::i16x8::from_slice(simd, &weights[0][..8]);
            let w_hi = fearless_simd::i16x8::from_slice(simd, &weights[0][8..]);
            let (p0, p1) = a_lo.widening_mul(w_lo);
            let (p2, p3) = a_hi.widening_mul(w_hi);
            let round = i32x4::splat(simd, i32::from(weights[1][0]));
            sums[0] += p0 + round;
            sums[1] += p1 + round;
            sums[2] += p2 + round;
            sums[3] += p3 + round;
        }
        #[cfg(target_arch = "x86_64")]
        add(load(r, r).interleave(i16x16::splat(simd, 1)), weights);
    }
    #[cfg(not(target_arch = "x86_64"))]
    let sums = [
        simd.combine_i32x4(sums[0], sums[1]),
        simd.combine_i32x4(sums[2], sums[3]),
    ];
    let [low, high] =
        sums.map(|sum| (sum >> 7).clamp(i32x8::splat(simd, 0), i32x8::splat(simd, 65535)));
    let values: u16x16<S> = low.narrow(high).bitcast();
    values.min(u16x16::splat(simd, max_sample)).into()
}

#[cfg(target_arch = "x86_64")]
macro_rules! madd_avx2 {
    ($taps:ty, $rows:literal, $reach:literal) => {
        #[inline(always)]
        fn avx2<
            T: $crate::wienerns_filter::LumaSimdSource,
            const N: usize,
            const REACH: usize,
            const SAME: bool,
        >(
            t: fearless_simd::Avx2,
            window: &[&[T; REACH]],
            weights: &[$crate::lr_madd::MaddWeights],
            max_sample: u16,
        ) -> Option<[[u16; 16]; N]> {
            use core::arch::x86_64::*;
            use fearless_simd::{Avx2, SimdBase, SimdInto, i16x16, u8x16, u16x16};
            use $crate::lr_madd::MaddWeights;

            $crate::lr_madd::madd_row_kernel!(words, u16, $taps, $rows, $reach, |t, lanes| {
                u16x16::load_array_ref(t, lanes).into()
            });
            $crate::lr_madd::madd_row_kernel!(bytes, u8, $taps, $rows, $reach, |t, lanes| {
                _mm256_cvtepu8_epi16(u8x16::load_array_ref(t, lanes).into())
            });

            #[inline(always)]
            fn cut<'a, S, const N: usize, const REACH: usize>(
                window: &[&'a [S; REACH]],
            ) -> Option<[&'a [S; $reach]; $rows + 1]> {
                let window = window.get(..$rows + N - 1)?;
                let first = window.first()?.first_chunk::<$reach>()?;
                let mut rows = [first; $rows + 1];
                for (slot, row) in rows.iter_mut().zip(window) {
                    *slot = row.first_chunk::<$reach>()?;
                }
                Some(rows)
            }

            if let Some(window) = T::u8_rows(window) {
                let window = cut::<_, N, REACH>(window)?;
                return Some(bytes::<N, SAME>(t, &window, weights, max_sample));
            }
            let window = cut::<_, N, REACH>(T::u16_rows(window)?)?;
            Some(words::<N, SAME>(t, &window, weights, max_sample))
        }
    };
}

#[cfg(target_arch = "x86_64")]
pub(crate) use madd_avx2;

#[cfg(target_arch = "x86_64")]
macro_rules! madd_row_kernel {
    ($name:ident, $sample:ty, $taps:ty, $rows:literal, $reach:literal, |$t:ident, $lanes:ident| $words:block) => {
        fearless_simd::kernel!(
            #[inline(always)]
            fn $name<const N: usize, const SAME: bool>(
                $t: Avx2,
                window: &[&[$sample; $reach]; $rows + 1],
                weights: &[MaddWeights],
                max_sample: u16,
            ) -> [[u16; 16]; N] {
                let r = <$taps as $crate::lr_madd::TapPairs>::RADIUS;
                let taps = <$taps as $crate::lr_madd::TapPairs>::TAPS;
                let load = |row: usize, col: usize| -> __m256i {
                    match window
                        .get(row)
                        .and_then(|row| row.get(col..))
                        .and_then(<[$sample]>::first_chunk::<16>)
                    {
                        Some($lanes) => $words,
                        None => _mm256_setzero_si256(),
                    }
                };
                let term = |n: usize, j: usize| {
                    let (dy, dx) = taps[j];
                    _mm256_add_epi16(
                        load(n + r.wrapping_add_signed(dy), r.wrapping_add_signed(dx)),
                        load(n + r.wrapping_add_signed(-dy), r.wrapping_add_signed(-dx)),
                    )
                };
                let halves = |weights: &MaddWeights| -> [__m256i; 2] {
                    debug_assert!(
                        !SAME || weights[0] == weights[1],
                        "SAME needs uniform weights"
                    );
                    let low = i16x16::load_array_ref($t, &weights[0]).into();
                    let high = if SAME {
                        low
                    } else {
                        i16x16::load_array_ref($t, &weights[1]).into()
                    };
                    [low, high]
                };
                let mut sums = [[_mm256_setzero_si256(); 2]; N];
                let mut add = |n: usize, a: __m256i, b: __m256i, [low, high]: [__m256i; 2]| {
                    let sums = &mut sums[n];
                    let low = _mm256_madd_epi16(_mm256_unpacklo_epi16(a, b), low);
                    let high = _mm256_madd_epi16(_mm256_unpackhi_epi16(a, b), high);
                    sums[0] = _mm256_add_epi32(sums[0], low);
                    sums[1] = _mm256_add_epi32(sums[1], high);
                };
                let pairs = taps.len() / 2;
                for (pair, weights) in weights.iter().enumerate().take(pairs) {
                    let weights = halves(weights);
                    for n in 0..N {
                        add(n, term(n, 2 * pair), term(n, 2 * pair + 1), weights);
                    }
                }
                if let Some(weights) = weights.get(pairs) {
                    let weights = halves(weights);
                    for n in 0..N {
                        add(n, load(n + r, r), _mm256_set1_epi16(1), weights);
                    }
                }
                sums.map(|[low, high]| {
                    let values = _mm256_min_epu16(
                        _mm256_packus_epi32(
                            _mm256_srai_epi32::<7>(low),
                            _mm256_srai_epi32::<7>(high),
                        ),
                        _mm256_set1_epi16(max_sample as i16),
                    );
                    let values: u16x16<Avx2> = values.simd_into($t);
                    values.into()
                })
            }
        );
    };
}

#[cfg(target_arch = "x86_64")]
pub(crate) use madd_row_kernel;

#[cfg(target_arch = "aarch64")]
pub(crate) mod by_lane {
    use core::arch::aarch64::*;
    use fearless_simd::{Neon, Simd, SimdBase, SimdFrom, i16x8, u16x8};

    use super::{Classes, LaneClass as Class, LumaSimdSource, TapPairs};

    #[inline]
    #[target_feature(enable = "neon")]
    pub(crate) fn filter_run<
        F: TapPairs,
        T: LumaSimdSource,
        O: Store,
        const ROWS: usize,
        const REACH: usize,
    >(
        t: Neon,
        window: &[&[T]],
        rows: usize,
        span: (usize, usize),
        classes: Classes<'_>,
        output: (&mut [O], usize),
        max_sample: u16,
    ) -> bool {
        let class = match classes {
            Classes::Uniform(class) => class,
            Classes::Cells { .. } => {
                return cells::<F, T, O, ROWS, REACH>(
                    t, window, rows, span, classes, output, max_sample,
                );
            }
        };
        let pairs = F::TAPS.len().min(16);
        let used = class.0[..pairs]
            .iter()
            .rposition(|&weight| weight != 0)
            .map_or(0, |last| last + 1);
        let narrow = size_of::<T>() == 1
            && (0..4).all(|group| {
                let (mut positive, mut negative) = (0, 0);
                for (j, &weight) in class.0[..pairs].iter().enumerate() {
                    if narrow_group(j) == group {
                        positive += i32::from(weight).max(0);
                        negative -= i32::from(weight).min(0);
                    }
                }
                positive.max(negative) * 2 * i32::from(u8::MAX) <= i32::from(i16::MAX)
            });
        macro_rules! variant {
            ($used:literal) => {
                if narrow {
                    run::<F, T, O, $used, true, ROWS, REACH>(
                        t, window, rows, span, class, output, max_sample,
                    )
                } else {
                    run::<F, T, O, $used, false, ROWS, REACH>(
                        t, window, rows, span, class, output, max_sample,
                    )
                }
            };
        }
        match used {
            0..=6 => variant!(6),
            7..=10 => variant!(10),
            11 | 12 => variant!(12),
            13 | 14 => variant!(14),
            _ => variant!(16),
        }
    }

    /// The i16 sum that byte tap pair `j` joins in a narrow group: the snake
    /// order puts the largest § 7.20.3 weights, the first taps, in different sums.
    const fn narrow_group(j: usize) -> usize {
        if (j / 4).is_multiple_of(2) {
            j % 4
        } else {
            3 - j % 4
        }
    }

    macro_rules! pair_term {
        ($F:ty, $used:expr, $narrow:expr, [$($j:literal)*], $load:ident, $hide:ident, $tap:ident, $low:ident, $high:ident, $acc:ident, $groups:ident) => {$(
            if $j < <$F>::TAPS.len() && $j < $used {
                const L: i32 = $j % 8;
                const G: usize = narrow_group($j);
                let (dy, dx) = <$F>::TAPS[$j];
                let (p, q) = (($tap(dy), $tap(dx)), ($tap(-dy), $tap(-dx)));
                let (a, b) = ($load(p.0, p.1), $load(q.0, q.1));
                let sums = [vaddq_s16(a[0], b[0]), vaddq_s16(a[1], b[1])];
                let [s0, s1] = if $narrow { sums } else { $hide(sums) };
                let w = if $j < 8 { $low } else { $high };
                if $narrow {
                    $groups[G][0] = vmlaq_laneq_s16::<L>($groups[G][0], s0, w[0]);
                    $groups[G][1] = vmlaq_laneq_s16::<L>($groups[G][1], s1, w[0]);
                } else {
                    $acc[0] = vmlal_laneq_s16::<L>($acc[0], vget_low_s16(s0), w[0]);
                    $acc[1] = vmlal_high_laneq_s16::<L>($acc[1], s0, w[1]);
                    $acc[2] = vmlal_laneq_s16::<L>($acc[2], vget_low_s16(s1), w[2]);
                    $acc[3] = vmlal_high_laneq_s16::<L>($acc[3], s1, w[3]);
                }
            }
        )*};
    }

    macro_rules! group16 {
        ($F:ty, $used:expr, $narrow:expr, ($load:expr, $hide:expr), $low:expr, $high:expr, $center:expr, $max:expr) => {{
            let (load, hide) = ($load, $hide);
            let (low, high, center): (&[int16x8_t; 4], &[int16x8_t; 4], int16x8_t) =
                ($low, $high, $center);
            let tap = |offset: isize| <$F>::RADIUS.wrapping_add_signed(offset);
            let [m0, m1] = hide(load(tap(0), tap(0)));
            let mut acc = [
                vmull_laneq_s16::<0>(vget_low_s16(m0), center),
                vmull_high_laneq_s16::<1>(m0, center),
                vmull_laneq_s16::<2>(vget_low_s16(m1), center),
                vmull_high_laneq_s16::<3>(m1, center),
            ];
            let mut groups = [[vdupq_n_s16(0); 2]; 4];
            pair_term!(
                $F, $used, $narrow, [0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15],
                load, hide, tap, low, high, acc, groups
            );
            if $narrow {
                for half in 0..2 {
                    let [g0, g1, g2, g3] = groups.map(|group| group[half]);
                    let pair = |a, b| vaddl_s16(vget_low_s16(a), vget_low_s16(b));
                    let low = vaddq_s32(pair(g0, g1), pair(g2, g3));
                    let high = vaddq_s32(vaddl_high_s16(g0, g1), vaddl_high_s16(g2, g3));
                    acc[2 * half] = vaddq_s32(acc[2 * half], low);
                    acc[2 * half + 1] = vaddq_s32(acc[2 * half + 1], high);
                }
            }
            let narrow =
                |a, b| vminq_u16(vqrshrun_high_n_s32::<7>(vqrshrun_n_s32::<7>(a), b), $max);
            [narrow(acc[0], acc[1]), narrow(acc[2], acc[3])]
        }};
    }

    #[inline]
    #[target_feature(enable = "neon")]
    fn weights(t: Neon, cells: [&Class; 4]) -> ([int16x8_t; 4], [int16x8_t; 4], int16x8_t) {
        let half = |class: &Class, at: usize| -> int16x8_t {
            match class.0.get(at..).and_then(<[i16]>::first_chunk::<8>) {
                Some(lanes) => i16x8::load_array_ref(t, lanes).into(),
                None => vdupq_n_s16(0),
            }
        };
        (
            cells.map(|class| half(class, 0)),
            cells.map(|class| half(class, 8)),
            i16x8::load_array(t, core::array::from_fn(|k| cells[k % 4].1)).into(),
        )
    }

    #[allow(clippy::inline_always, reason = "one load per tap")]
    #[inline(always)]
    fn lanes<T: LumaSimdSource, const ROWS: usize, const REACH: usize>(
        t: Neon,
        group: &[&[T; REACH]; ROWS],
        (row, col): (usize, usize),
    ) -> [int16x8_t; 2] {
        match group
            .get(row)
            .and_then(|row| row.get(col..))
            .and_then(<[T]>::first_chunk::<16>)
        {
            Some(lanes) => T::lanes16(t, lanes),
            None => [i16x8::splat(t, 0).into(); 2],
        }
    }

    #[inline]
    fn opaque_zero(t: Neon) -> i16x8<Neon> {
        i16x8::splat(t, core::hint::black_box(0))
    }

    #[inline]
    #[target_feature(enable = "neon")]
    fn run<
        F: TapPairs,
        T: LumaSimdSource,
        O: Store,
        const USED: usize,
        const NARROW: bool,
        const ROWS: usize,
        const REACH: usize,
    >(
        t: Neon,
        window: &[&[T]],
        rows: usize,
        (x, end): (usize, usize),
        class: &Class,
        (output, stride): (&mut [O], usize),
        max_sample: u16,
    ) -> bool {
        let Some(first) = window.first() else {
            return false;
        };
        let (low, high, center) = weights(t, [class; 4]);
        let (max, pad) = (vdupq_n_u16(max_sample), opaque_zero(t));
        let reach = (end - x + REACH).saturating_sub(16);
        for r in 0..rows {
            let (Some(window_rows), Some(target)) = (
                window.get(r..).and_then(<[_]>::first_chunk::<ROWS>),
                output.get_mut(r * stride + x..r * stride + end),
            ) else {
                return false;
            };
            let mut source = [*first; ROWS];
            for (slot, row) in source.iter_mut().zip(window_rows) {
                match row.get(x..x + reach) {
                    Some(row) => *slot = row,
                    None => return false,
                }
            }
            for target in target.chunks_exact_mut(16) {
                let Some(row) = source.first().and_then(|row| row.first_chunk::<REACH>()) else {
                    return false;
                };
                let mut group = [row; ROWS];
                for (slot, row) in group.iter_mut().zip(&mut source) {
                    match (row.first_chunk::<REACH>(), row.get(16..)) {
                        (Some(window), Some(rest)) => (*slot, *row) = (window, rest),
                        _ => return false,
                    }
                }
                let Some(target) = target.first_chunk_mut::<16>() else {
                    return false;
                };
                let load = |row: usize, col: usize| lanes(t, &group, (row, col));
                let hide = |lanes| T::hide(t, lanes, pad);
                let values = group16!(F, USED, NARROW, (load, hide), &low, &high, center, max);
                O::store16(t, values.map(|half| u16x8::simd_from(t, half)), target);
            }
        }
        true
    }

    #[inline]
    #[target_feature(enable = "neon")]
    fn cells<F: TapPairs, T: LumaSimdSource, O: Store, const ROWS: usize, const REACH: usize>(
        t: Neon,
        window: &[&[T]],
        rows: usize,
        (x, end): (usize, usize),
        classes: Classes<'_>,
        (output, stride): (&mut [O], usize),
        max_sample: u16,
    ) -> bool {
        let (max, pad) = (vdupq_n_u16(max_sample), opaque_zero(t));
        let reach = rows + ROWS - 1;
        let (mut col, mut index) = (x, 0);
        while col + 16 <= end {
            let (Some(cells), Some(first)) = (
                classes.group(index),
                window
                    .first()
                    .and_then(|row| row.get(col..))
                    .and_then(<[T]>::first_chunk::<REACH>),
            ) else {
                return false;
            };
            let (low, high, center) = weights(t, cells);
            let mut rows_of_group = [first; 16];
            if window.len() < reach || reach > rows_of_group.len() {
                return false;
            }
            for (slot, row) in rows_of_group.iter_mut().zip(window).take(reach) {
                match row.get(col..).and_then(<[T]>::first_chunk::<REACH>) {
                    Some(row) => *slot = row,
                    None => return false,
                }
            }
            for r in 0..rows {
                let (Some(group), Some(target)) = (
                    rows_of_group.get(r..).and_then(<[_]>::first_chunk::<ROWS>),
                    output
                        .get_mut(r * stride + col..)
                        .and_then(<[O]>::first_chunk_mut::<16>),
                ) else {
                    return false;
                };
                let load = |row: usize, at: usize| lanes(t, group, (row, at));
                let hide = |lanes| T::hide(t, lanes, pad);
                let values = group16!(F, 16, false, (load, hide), &low, &high, center, max);
                O::store16(t, values.map(|half| u16x8::simd_from(t, half)), target);
            }
            col += 16;
            index += 1;
        }
        true
    }

    pub(crate) trait Store: Copy {
        fn store16(t: Neon, values: [u16x8<Neon>; 2], output: &mut [Self; 16]);
    }

    impl Store for u16 {
        #[allow(clippy::inline_always, reason = "one store per kernel group")]
        #[inline(always)]
        fn store16(_t: Neon, [low, high]: [u16x8<Neon>; 2], output: &mut [Self; 16]) {
            let (first, second) = output.split_at_mut(8);
            if let (Some(first), Some(second)) =
                (first.first_chunk_mut::<8>(), second.first_chunk_mut::<8>())
            {
                low.store_array(first);
                high.store_array(second);
            }
        }
    }

    impl Store for u8 {
        #[allow(clippy::inline_always, reason = "one store per kernel group")]
        #[inline(always)]
        fn store16(t: Neon, [low, high]: [u16x8<Neon>; 2], output: &mut [Self; 16]) {
            t.narrow_u16x8(low, high).store_array(output);
        }
    }

    pub(crate) enum Out<'a> {
        Words(&'a mut [u16]),
        Bytes(&'a mut [u8]),
    }

    #[derive(Clone, Copy)]
    pub(crate) enum Rows<'a> {
        Words(&'a [&'a [u16]]),
        Bytes(&'a [&'a [u8]]),
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::{LaneClass, TapPairs, in_lane_weights, pattern_weights};

    struct Twelve;
    impl TapPairs for Twelve {
        super::madd_avx2!(Twelve, 7, 22);
        const RADIUS: usize = 3;
        const TAPS: &'static [(isize, isize)] = &[(0, 1); 12];
    }

    struct Sixteen;
    impl TapPairs for Sixteen {
        super::madd_avx2!(Sixteen, 9, 24);
        const RADIUS: usize = 4;
        const TAPS: &'static [(isize, isize)] = &[(0, 1); 16];
    }

    fn check<F: TapPairs>(next: &mut impl FnMut() -> i16) {
        let Some(t) = fearless_simd::Level::baseline().as_avx2() else {
            return;
        };
        let pairs = F::TAPS.len() / 2;
        for _ in 0..200 {
            let classes: [LaneClass; 4] =
                core::array::from_fn(|_| (core::array::from_fn(|_| next()), next()));
            let cells = classes.each_ref();
            let in_lane = in_lane_weights(t, cells, pairs);
            assert_eq!(in_lane, pattern_weights::<F>(true, cells));
            if cells[1] != cells[2] {
                assert_ne!(pattern_weights::<F>(false, cells), in_lane);
            }
        }
    }

    #[test]
    fn in_lane_weights_match_the_patterns() {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            match state % 4 {
                0 => i16::MIN,
                1 => i16::MAX,
                _ => (state >> 16) as i16,
            }
        };
        check::<Twelve>(&mut next);
        check::<Sixteen>(&mut next);
    }
}

#[cfg(test)]
mod backend_tests {
    use super::{
        Classes, LaneClass, TapPairs, filter_run, filter_run_groups, filter16_store,
        pattern_weights, portable, run_weights,
    };
    use crate::math::round2_i32;

    struct SmallTaps;

    impl TapPairs for SmallTaps {
        #[cfg(target_arch = "x86_64")]
        super::madd_avx2!(SmallTaps, 3, 18);
        #[cfg(target_arch = "aarch64")]
        super::by_lane_kernel!(SmallTaps, 3, 18);
        const RADIUS: usize = 1;
        const TAPS: &'static [(isize, isize)] = &[(0, 1), (1, 0), (1, 1), (-1, 1)];
    }

    #[test]
    fn cell_order_and_lane_layout_match_scalar_across_backends() {
        let backend = crate::test_backend();
        let classes: [LaneClass; 4] = [
            ([3, -2, 5, -1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], 118),
            ([-4, 7, -3, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], 124),
            ([6, 1, -5, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], 116),
            ([-2, -3, 8, -1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], 124),
        ];
        let mut state = 0x1357_9bdf_2468_ace0u64;
        let mut next = |limit: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % limit) as u16
        };
        for &(max_sample, use_u8) in &[(255u16, true), (255u16, false), (1023u16, false)] {
            let (width, rows, stride) = (32usize, 3usize, 34usize);
            let padded: Vec<Vec<u16>> = (0..rows + 2)
                .map(|_| {
                    (0..width + 2)
                        .map(|_| next(u64::from(max_sample) + 1))
                        .collect()
                })
                .collect();
            let win16: Vec<&[u16]> = padded.iter().map(Vec::as_slice).collect();
            let cell_map: [u8; 8] = [0, 1, 2, 3, 3, 0, 2, 1];
            let cls = Classes::Cells {
                cells: &cell_map,
                table: &classes,
            };
            let mut out16 = vec![0u16; rows * stride];
            assert!(filter_run::<SmallTaps, u16, u16, 3, 18>(
                backend,
                &win16,
                rows,
                (0, width),
                cls,
                (&mut out16, stride),
                max_sample,
            ));
            let mut grp_out16 = vec![0u16; rows * stride];
            assert!(filter_run_groups::<SmallTaps, u16, u16, 3, 18>(
                backend,
                &win16,
                rows,
                (0, width),
                cls,
                (&mut grp_out16, stride),
                max_sample,
            ));
            assert_eq!(out16, grp_out16);
            let group_w = run_weights::<SmallTaps>(
                backend,
                [&classes[3], &classes[0], &classes[2], &classes[1]],
            );
            let group_rows: [&[u16; 18]; 3] = [
                padded[0][16..34].first_chunk::<18>().unwrap(),
                padded[1][16..34].first_chunk::<18>().unwrap(),
                padded[2][16..34].first_chunk::<18>().unwrap(),
            ];
            let mut direct16 = [0u16; 16];
            filter16_store::<SmallTaps, u16, u16, 3, 18>(
                backend,
                &group_rows,
                &group_w[..=SmallTaps::TAPS.len() / 2],
                max_sample,
                &mut direct16,
            );
            assert_eq!(&out16[16..32], &direct16);
            let portable_w = pattern_weights::<SmallTaps>(
                false,
                [&classes[3], &classes[0], &classes[2], &classes[1]],
            );
            let port_vals = fearless_simd::dispatch!(fearless_simd::Level::baseline(), simd => {
                portable::<_, SmallTaps, u16, 3, 18>(
                    simd,
                    &group_rows,
                    &portable_w[..=SmallTaps::TAPS.len() / 2],
                    max_sample,
                )
            });
            assert_eq!(&port_vals, &direct16);
            if use_u8 {
                let bytes: Vec<Vec<u8>> = padded
                    .iter()
                    .map(|row| row.iter().map(|&v| v as u8).collect())
                    .collect();
                let bwin: Vec<&[u8]> = bytes.iter().map(Vec::as_slice).collect();
                let mut bout = vec![0u8; rows * stride];
                assert!(filter_run::<SmallTaps, u8, u8, 3, 18>(
                    backend,
                    &bwin,
                    rows,
                    (0, width),
                    cls,
                    (&mut bout, stride),
                    max_sample,
                ));
                for r in 0..rows {
                    for c in 0..width {
                        assert_eq!(u16::from(bout[r * stride + c]), out16[r * stride + c]);
                    }
                }
            }
            for r in 0..rows {
                for c in 0..width {
                    let cl = &classes[usize::from(cell_map[c / 4])];
                    let want = scalar(&padded, (r, c), cl, max_sample);
                    assert_eq!(out16[r * stride + c], want, "({c}, {r})");
                }
            }
        }
    }

    fn scalar(padded: &[Vec<u16>], (r, c): (usize, usize), cl: &LaneClass, max_sample: u16) -> u16 {
        let at = |dy: isize, dx: isize| {
            i32::from(padded[(r + 1).wrapping_add_signed(dy)][(c + 1).wrapping_add_signed(dx)])
        };
        let mut sum = at(0, 0) * i32::from(cl.1);
        for (j, &(dy, dx)) in SmallTaps::TAPS.iter().enumerate() {
            sum += (at(dy, dx) + at(-dy, -dx)) * i32::from(cl.0[j]);
        }
        round2_i32(sum, 7).clamp(0, i32::from(max_sample)) as u16
    }

    #[test]
    fn uniform_row_pairs_match_scalar_on_extreme_inputs() {
        let backend = crate::test_backend();
        let (width, rows, stride, max_sample) = (32usize, 3usize, 34usize, 1023u16);
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % 1024) as u16
        };
        let (max, min) = (i16::MAX, i16::MIN);
        let taps = [[3, -2, 5, -1], [max; 4], [min; 4], [max, min, min, max]];
        for (case, taps) in taps.into_iter().enumerate() {
            let lanes = core::array::from_fn(|j| taps.get(j).copied().unwrap_or(0));
            let class: LaneClass = (lanes, [118, max, min, 0][case]);
            for fill in [None, Some(0), Some(max_sample)] {
                let padded: Vec<Vec<u16>> = (0..rows + 2)
                    .map(|_| {
                        (0..width + 2)
                            .map(|_| fill.unwrap_or_else(&mut next))
                            .collect()
                    })
                    .collect();
                let window: Vec<&[u16]> = padded.iter().map(Vec::as_slice).collect();
                let mut out = vec![0u16; rows * stride];
                assert!(filter_run::<SmallTaps, u16, u16, 3, 18>(
                    backend,
                    &window,
                    rows,
                    (0, width),
                    Classes::Uniform(&class),
                    (&mut out, stride),
                    max_sample,
                ));
                for r in 0..rows {
                    for c in 0..width {
                        let want = scalar(&padded, (r, c), &class, max_sample);
                        assert_eq!(out[r * stride + c], want, "case {case} {fill:?} ({c}, {r})");
                    }
                }
            }
        }
    }

    #[test]
    fn byte_rows_match_scalar_at_the_narrow_sum_bound() {
        let backend = crate::test_backend();
        let (width, rows, stride) = (32usize, 3usize, 34usize);
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            [0, 255, (state >> 8) as u8][(state % 3) as usize]
        };
        for taps in [[64, -64, 64, -64], [-64, 64, -64, 64], [65, -65, 64, 64]] {
            for center in [i16::MAX, i16::MIN, 128] {
                let lanes = core::array::from_fn(|j| taps.get(j).copied().unwrap_or(0));
                let class: LaneClass = (lanes, center);
                let bytes: Vec<Vec<u8>> = (0..rows + 2)
                    .map(|_| (0..width + 2).map(|_| next()).collect())
                    .collect();
                let window: Vec<&[u8]> = bytes.iter().map(Vec::as_slice).collect();
                let mut out = vec![0u8; rows * stride];
                assert!(filter_run::<SmallTaps, u8, u8, 3, 18>(
                    backend,
                    &window,
                    rows,
                    (0, width),
                    Classes::Uniform(&class),
                    (&mut out, stride),
                    255,
                ));
                let padded: Vec<Vec<u16>> = bytes
                    .iter()
                    .map(|row| row.iter().map(|&v| u16::from(v)).collect())
                    .collect();
                for r in 0..rows {
                    for c in 0..width {
                        let want = scalar(&padded, (r, c), &class, 255);
                        assert_eq!(u16::from(out[r * stride + c]), want, "{taps:?} ({c}, {r})");
                    }
                }
            }
        }
    }
}
