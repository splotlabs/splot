// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

/// One plane of an unscaled block from one reference.
#[derive(Clone, Copy, Debug)]
pub struct UnscaledPut {
    /// The output rectangle.
    pub rect: crate::PlaneRect,
    /// `startX, startY`.
    pub start: [i32; 2],
    /// `lastX, lastY`.
    pub last: [i32; 2],
}

/// Horizontal-only single-reference filter in AV2 § 7.13.3.18 units.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct HorizontalFilter {
    /// Unclipped reference coordinates of the first tap for the top left output.
    pub origin: [i32; 2],
    /// Fractional horizontal position in sixteenths of a plane sample.
    pub phase: u8,
    /// Q7 coefficients in increasing column order, excluding unused outer pairs.
    pub weights: &'static [i32],
    /// Round2 shifts for the horizontal pass and vertical identity pass.
    pub shifts: [u32; 2],
}

impl UnscaledPut {
    /// Returns the active horizontal filter when no vertical interpolation is needed.
    #[must_use]
    pub fn horizontal_filter(&self, interp: InterpolationFilter) -> Option<HorizontalFilter> {
        let (window, _) = self.window(interp)?;
        if window.vertical.is_some() {
            return None;
        }
        let taps = window.horizontal?;
        let phase = ((self.start[0] >> 6) & SUBPEL_MASK) as u8;
        let index = interp.pass_index(self.rect.width() as u32);
        let row = &SUBPEL_FILTERS[usize::from(index)][usize::from(phase)];
        Some(HorizontalFilter {
            origin: [window.column, window.row],
            phase,
            weights: &row[taps.start..taps.start + taps.span()],
            shifts: [INTER_ROUND0, INTER_ROUND1_NON_COMPOUND],
        })
    }

    #[inline]
    fn window(&self, interp: InterpolationFilter) -> Option<(block::Window, [i32; 4])> {
        let (w, h) = (self.rect.width(), self.rect.height());
        let [last_x, last_y] = self.last;
        (w <= MAX_BLOCK_DIM
            && h <= MAX_BLOCK_DIM
            && last_x >= 0
            && last_y >= 0
            && self.start[0]
                .checked_add((w as i32 - 1) << SCALE_SUBPEL_BITS)
                .is_some())
        .then(|| {
            let window = block::Window::new(interp, w, h, self.start);
            (window, [0, 0, last_x, last_y])
        })
    }
}

/// Stores the single-reference prediction, clipped to the frame bit depth, of a block's luma plane straight into `surface`, and with `chroma` that of both chroma planes, using caller-selected `backend`.
#[inline]
pub fn subpel_put_block_with<T: ReconSample>(
    backend: SimdBackend,
    surface: &mut crate::CurrentFrameSurface<'_, '_, T>,
    interp: InterpolationFilter,
    (view, luma): (&PlaneSlice<'_, T>, UnscaledPut),
    chroma: Option<([&PlaneSlice<'_, T>; 2], UnscaledPut)>,
) -> [bool; 2] {
    let max = surface.info().bit_depth().max_sample();
    let kernels = surface.kernels();
    let luma_put = luma.window(interp).is_some_and(|(window, bounds)| {
        surface
            .rect_mut(crate::PlaneId::Y, luma.rect)
            .is_some_and(|(output, stride)| {
                put_window(backend, kernels, &window, bounds, view, max, output, stride)
            })
    });
    let chroma_put = chroma.is_some_and(|([u, v], put)| {
        let Some((window, bounds)) = put.window(interp) else {
            return false;
        };
        surface
            .chroma_rects_mut(put.rect)
            .is_some_and(|[u_out, v_out]| {
                put_pair(
                    backend,
                    kernels,
                    &window,
                    bounds,
                    [u, v],
                    max,
                    [u_out, v_out],
                )
            })
    });
    [luma_put, chroma_put]
}

type Views<'a, 'b, T> = [&'a PlaneSlice<'b, T>; 2];

/// The COMPOUND_AVERAGE of an unscaled block from two references using `backend`.
#[inline]
pub fn subpel_compound_block_with<T: ReconSample>(
    backend: SimdBackend,
    surface: &mut crate::CurrentFrameSurface<'_, '_, T>,
    interp: InterpolationFilter,
    cwp_weight: i16,
    (views, luma): (Views<'_, '_, T>, [UnscaledPut; 2]),
    chroma: Option<([Views<'_, '_, T>; 2], [UnscaledPut; 2])>,
) -> [bool; 2] {
    let clip = (
        i32::from(cwp_weight),
        surface.info().bit_depth().max_sample(),
    );
    let kernels = surface.kernels();
    let luma_put = windows(interp, luma).is_some_and(|(windows, bounds)| {
        surface
            .rect_mut(crate::PlaneId::Y, luma[0].rect)
            .is_some_and(|(output, stride)| {
                compound_windows(
                    backend, kernels, views, windows, bounds, clip, output, stride,
                )
            })
    });
    let chroma_put = chroma.is_some_and(|([u, v], puts)| {
        let Some((windows, bounds)) = windows(interp, puts) else {
            return false;
        };
        surface
            .chroma_rects_mut(puts[0].rect)
            .is_some_and(|outputs| {
                compound_pair(backend, kernels, [u, v], windows, bounds, clip, outputs)
            })
    });
    [luma_put, chroma_put]
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn windows(
    interp: InterpolationFilter,
    [first, second]: [UnscaledPut; 2],
) -> Option<([block::Window; 2], [[i32; 4]; 2])> {
    let ((a, a_bounds), (b, b_bounds)) = (first.window(interp)?, second.window(interp)?);
    (first.rect == second.rect).then_some(([a, b], [a_bounds, b_bounds]))
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn compound_pair<T: ReconSample>(
    backend: SimdBackend,
    kernels: crate::wide_kernels::KernelSelection,
    [u, v]: [Views<'_, '_, T>; 2],
    windows: [block::Window; 2],
    bounds: [[i32; 4]; 2],
    clip: (i32, u16),
    [(u_out, u_stride), (v_out, v_stride)]: [(&mut [T], usize); 2],
) -> bool {
    let filtered = windows
        .iter()
        .any(|window| window.horizontal.is_some() || window.vertical.is_some());
    if filtered
        && let (Some(u0), Some(u1), Some(v0), Some(v1), Some(u8_u), Some(u8_v)) = (
            T::u8_slice(u[0].samples()),
            T::u8_slice(u[1].samples()),
            T::u8_slice(v[0].samples()),
            T::u8_slice(v[1].samples()),
            T::u8_slice_mut(&mut *u_out),
            T::u8_slice_mut(&mut *v_out),
        )
    {
        let [first, second] = &windows;
        if let (Some(oa), Some(ob), Some(oc), Some(od)) = (
            first.origin(u[0].geometry(), bounds[0]),
            second.origin(u[1].geometry(), bounds[1]),
            first.origin(v[0].geometry(), bounds[0]),
            second.origin(v[1].geometry(), bounds[1]),
        ) {
            let bu0 = first.block(u0, u[0].stride_samples(), oa);
            let bu1 = second.block(u1, u[1].stride_samples(), ob);
            let bv0 = first.block(v0, v[0].stride_samples(), oc);
            let bv1 = second.block(v1, v[1].stride_samples(), od);
            let outputs = [(u8_u, u_stride), (u8_v, v_stride)];
            super::eight_bit::compound_pair(
                backend,
                kernels,
                [[&bu0, &bu1], [&bv0, &bv1]],
                clip.0,
                outputs,
            );
            return true;
        }
    }
    compound_windows(backend, kernels, u, windows, bounds, clip, u_out, u_stride)
        && compound_windows(backend, kernels, v, windows, bounds, clip, v_out, v_stride)
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn put_pair<T: ReconSample>(
    backend: SimdBackend,
    kernels: crate::wide_kernels::KernelSelection,
    window: &block::Window,
    bounds: [i32; 4],
    views: [&PlaneSlice<'_, T>; 2],
    max: u16,
    [(first, first_stride), (second, second_stride)]: [(&mut [T], usize); 2],
) -> bool {
    if let (Some(u_s), Some(v_s), Some(first), Some(second)) = (
        T::u8_slice(views[0].samples()),
        T::u8_slice(views[1].samples()),
        T::u8_slice_mut(&mut *first),
        T::u8_slice_mut(&mut *second),
    ) && let (Some(u_origin), Some(v_origin)) = (
        window.origin(views[0].geometry(), bounds),
        window.origin(views[1].geometry(), bounds),
    ) {
        let blocks = [
            window.block(u_s, views[0].stride_samples(), u_origin),
            window.block(v_s, views[1].stride_samples(), v_origin),
        ];
        super::eight_bit::put_pair(
            backend,
            kernels,
            [&blocks[0], &blocks[1]],
            [(first, first_stride), (second, second_stride)],
        );
        return true;
    }
    put_window(
        backend,
        kernels,
        window,
        bounds,
        views[0],
        max,
        first,
        first_stride,
    ) && put_window(
        backend,
        kernels,
        window,
        bounds,
        views[1],
        max,
        second,
        second_stride,
    )
}

#[inline]
fn put_wide(
    backend: SimdBackend,
    kernels: crate::wide_kernels::KernelSelection,
    block: &block::Block<'_, u16>,
    output: &mut [u16],
    stride: usize,
    max: u16,
) {
    let sink = &mut Sink::PutWide {
        output,
        stride,
        max,
    };
    block::kernels(backend, kernels, block, sink, None);
}

#[expect(clippy::inline_always)]
#[inline(always)]
#[expect(clippy::too_many_arguments)]
fn put_window<T: ReconSample>(
    backend: SimdBackend,
    kernels: crate::wide_kernels::KernelSelection,
    window: &block::Window,
    bounds: [i32; 4],
    view: &PlaneSlice<'_, T>,
    max: u16,
    output: &mut [T],
    stride: usize,
) -> bool {
    let in_place = window.origin(view.geometry(), bounds);
    if let (Some(origin), Some(samples), Some(output)) = (
        in_place,
        T::u8_slice(view.samples()),
        T::u8_slice_mut(&mut *output),
    ) {
        let block = window.block(samples, view.stride_samples(), origin);
        super::eight_bit::put(backend, kernels, &block, output, stride);
        return true;
    }
    if let (Some(origin), Some(samples), Some(output)) = (
        in_place,
        T::u16_slice(view.samples()),
        T::u16_slice_mut(&mut *output),
    ) {
        let block = window.block(samples, view.stride_samples(), origin);
        put_wide(backend, kernels, &block, output, stride, max);
        return true;
    }
    in_place.is_none() && put_emulated(backend, kernels, *window, bounds, view, max, output, stride)
}

#[cold]
#[inline(never)]
#[expect(clippy::too_many_arguments)]
fn put_emulated<T: ReconSample>(
    backend: SimdBackend,
    kernels: crate::wide_kernels::KernelSelection,
    window: block::Window,
    bounds: [i32; 4],
    view: &PlaneSlice<'_, T>,
    max: u16,
    output: &mut [T],
    stride: usize,
) -> bool {
    if let (Some(view), Some(output)) = (view.as_u8(), T::u8_slice_mut(&mut *output)) {
        return block::with_block(backend, &window, view, bounds, 0, |block| {
            super::eight_bit::put(backend, kernels, block, output, stride);
        })
        .is_some();
    }
    let (Some(view), Some(output)) = (view.as_u16(), T::u16_slice_mut(output)) else {
        return false;
    };
    block::with_block(backend, &window, view, bounds, 0, |block| {
        put_wide(backend, kernels, block, output, stride, max);
    })
    .is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use subpel_predict_block_strided_into_with as put_strided;

    #[test]
    fn single_u8_validation_and_negative_bounds_clamping() -> Result<()> {
        let be = crate::test_backend();
        let base =
            super::super::tests::full_pel_params(InterpolationFilter::EightTap, 2, 2, 1, 1, 4, 4);
        let ten = PlaneSlice::from_contiguous(&[512u16; 16], 4, 4)?;
        let (mut out, mut p10) = ([0xa5u8; 5], base);
        p10.bit_depth = BitDepth::Ten;
        assert!(put_strided(be, &ten, &p10, &mut out, 3).is_err());
        let samples: Vec<u8> = (0..16).map(|v| v * 13).collect();
        let view = PlaneSlice::from_contiguous(&samples, 4, 4)?;
        for (fx, fy, lx, ly) in [(2, 0, 1, 3), (0, 2, 3, 1)] {
            let mut bad = base;
            (bad.first_x, bad.first_y, bad.last_x, bad.last_y) = (fx, fy, lx, ly);
            assert!(put_strided(be, &view, &bad, &mut out, 3).is_err());
        }
        assert_eq!(out, [0xa5u8; 5]);
        let mut neg = base;
        (
            neg.start_x,
            neg.start_y,
            neg.first_x,
            neg.first_y,
            neg.last_x,
            neg.last_y,
        ) = (-2048, -2048, -2, -2, -1, -1);
        let mut o4 = [u8::MAX; 4];
        put_strided(be, &view, &neg, &mut o4, 2)?;
        assert_eq!(o4, [samples[0]; 4]);
        let mut nf = neg;
        nf.interp = InterpolationFilter::EightTapSharp;
        (nf.start_x, nf.start_y, nf.step_x, nf.step_y) = (-1728, -1600, 896, 1152);
        let mut nm = nf;
        (nm.first_x, nm.first_y, nm.last_x, nm.last_y) = (0, 0, 0, 0);
        let (mut exp, mut act) = ([u16::MAX; 4], [u8::MAX; 4]);
        put_strided(be, &view, &nm, &mut exp, 2)?;
        put_strided(be, &view, &nf, &mut act, 2)?;
        assert_eq!(act.map(u16::from), exp);
        Ok(())
    }
}
