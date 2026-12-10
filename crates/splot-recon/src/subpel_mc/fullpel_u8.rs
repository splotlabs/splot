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

impl UnscaledPut {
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
    put_frame_observed(backend, surface, interp, (view, luma), chroma, &mut ())
}

#[inline]
pub(super) fn put_frame_observed<T: ReconSample>(
    backend: SimdBackend,
    surface: &mut crate::CurrentFrameSurface<'_, '_, T>,
    interp: InterpolationFilter,
    (view, luma): (&PlaneSlice<'_, T>, UnscaledPut),
    chroma: Option<([&PlaneSlice<'_, T>; 2], UnscaledPut)>,
    observer: &mut impl ObserveRoute,
) -> [bool; 2] {
    let max = surface.info().bit_depth().max_sample();
    let luma_put = luma.window(interp).is_some_and(|(window, bounds)| {
        surface
            .rect_mut(crate::PlaneId::Y, luma.rect)
            .is_some_and(|(output, stride)| {
                put_window(
                    backend, &window, bounds, view, max, output, stride, observer,
                )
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
                    &window,
                    bounds,
                    [u, v],
                    max,
                    [u_out, v_out],
                    observer,
                )
            })
    });
    [luma_put, chroma_put]
}

pub(super) type Views<'a, 'b, T> = [&'a PlaneSlice<'b, T>; 2];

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
    compound_frame_observed(
        backend,
        surface,
        interp,
        cwp_weight,
        (views, luma),
        chroma,
        &mut (),
    )
}

#[inline]
pub(super) fn compound_frame_observed<T: ReconSample>(
    backend: SimdBackend,
    surface: &mut crate::CurrentFrameSurface<'_, '_, T>,
    interp: InterpolationFilter,
    cwp_weight: i16,
    (views, luma): (Views<'_, '_, T>, [UnscaledPut; 2]),
    chroma: Option<([Views<'_, '_, T>; 2], [UnscaledPut; 2])>,
    observer: &mut impl ObserveRoute,
) -> [bool; 2] {
    let clip = (
        i32::from(cwp_weight),
        surface.info().bit_depth().max_sample(),
    );
    let luma_put = windows(interp, luma).is_some_and(|(windows, bounds)| {
        surface
            .rect_mut(crate::PlaneId::Y, luma[0].rect)
            .is_some_and(|(output, stride)| {
                compound_windows(
                    backend, views, windows, bounds, clip, output, stride, observer,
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
                compound_pair(backend, [u, v], windows, bounds, clip, outputs, observer)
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
    [u, v]: [Views<'_, '_, T>; 2],
    windows: [block::Window; 2],
    bounds: [[i32; 4]; 2],
    clip: (i32, u16),
    [(u_out, u_stride), (v_out, v_stride)]: [(&mut [T], usize); 2],
    observer: &mut impl ObserveRoute,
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
            observer.window("direct");
            super::eight_bit::compound_pair_observed(
                backend,
                [[&bu0, &bu1], [&bv0, &bv1]],
                clip.0,
                outputs,
                observer,
            );
            return true;
        }
    }
    compound_windows(backend, u, windows, bounds, clip, u_out, u_stride, observer)
        && compound_windows(backend, v, windows, bounds, clip, v_out, v_stride, observer)
}

#[expect(clippy::inline_always)]
#[inline(always)]
fn put_pair<T: ReconSample>(
    backend: SimdBackend,
    window: &block::Window,
    bounds: [i32; 4],
    views: [&PlaneSlice<'_, T>; 2],
    max: u16,
    [(first, first_stride), (second, second_stride)]: [(&mut [T], usize); 2],
    observer: &mut impl ObserveRoute,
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
        observer.window("direct");
        super::eight_bit::put_pair(
            backend,
            [&blocks[0], &blocks[1]],
            [(first, first_stride), (second, second_stride)],
            observer,
        );
        return true;
    }
    put_window(
        backend,
        window,
        bounds,
        views[0],
        max,
        first,
        first_stride,
        observer,
    ) && put_window(
        backend,
        window,
        bounds,
        views[1],
        max,
        second,
        second_stride,
        observer,
    )
}

#[inline]
fn put_wide(
    backend: SimdBackend,
    block: &block::Block<'_, u16>,
    output: &mut [u16],
    stride: usize,
    max: u16,
    observer: &mut impl ObserveRoute,
) {
    let sink = &mut Sink::PutWide {
        output,
        stride,
        max,
    };
    block::kernels_observed(backend, block, sink, None, observer);
}

#[expect(clippy::inline_always)]
#[inline(always)]
#[expect(clippy::too_many_arguments)]
fn put_window<T: ReconSample>(
    backend: SimdBackend,
    window: &block::Window,
    bounds: [i32; 4],
    view: &PlaneSlice<'_, T>,
    max: u16,
    output: &mut [T],
    stride: usize,
    observer: &mut impl ObserveRoute,
) -> bool {
    let in_place = window.origin(view.geometry(), bounds);
    if let (Some(origin), Some(samples), Some(output)) = (
        in_place,
        T::u8_slice(view.samples()),
        T::u8_slice_mut(&mut *output),
    ) {
        let block = window.block(samples, view.stride_samples(), origin);
        observer.window("direct");
        super::eight_bit::put_observed(backend, &block, output, stride, observer);
        return true;
    }
    if let (Some(origin), Some(samples), Some(output)) = (
        in_place,
        T::u16_slice(view.samples()),
        T::u16_slice_mut(&mut *output),
    ) {
        let block = window.block(samples, view.stride_samples(), origin);
        observer.window("direct");
        put_wide(backend, &block, output, stride, max, observer);
        return true;
    }
    in_place.is_none()
        && put_emulated(
            backend, *window, bounds, view, max, output, stride, observer,
        )
}

#[cold]
#[inline(never)]
#[expect(clippy::too_many_arguments)]
fn put_emulated<T: ReconSample>(
    backend: SimdBackend,
    window: block::Window,
    bounds: [i32; 4],
    view: &PlaneSlice<'_, T>,
    max: u16,
    output: &mut [T],
    stride: usize,
    observer: &mut impl ObserveRoute,
) -> bool {
    if let (Some(view), Some(output)) = (view.as_u8(), T::u8_slice_mut(&mut *output)) {
        return block::with_block_route(backend, &window, &view, bounds, 0, |block, source| {
            observer.window(source);
            super::eight_bit::put_observed(backend, block, output, stride, observer);
        })
        .is_some();
    }
    let (Some(view), Some(output)) = (view.as_u16(), T::u16_slice_mut(output)) else {
        return false;
    };
    block::with_block_route(backend, &window, &view, bounds, 0, |block, source| {
        observer.window(source);
        put_wide(backend, block, output, stride, max, observer);
    })
    .is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(bit_depth: BitDepth) -> SubpelPredictParams {
        SubpelPredictParams {
            interp: InterpolationFilter::EightTap,
            w: 2,
            h: 2,
            start_x: 1024,
            start_y: 1024,
            step_x: 1024,
            step_y: 1024,
            first_x: 0,
            first_y: 0,
            last_x: 3,
            last_y: 3,
            bit_depth,
        }
    }

    #[test]
    fn single_u8_validation_and_negative_bounds_clamping() -> Result<()> {
        let ten_v = PlaneSlice::from_contiguous(&[512u16; 16], 4, 4)?;
        let mut out = [0xa5u8; 5];
        assert_eq!(
            subpel_predict_block_strided_into(&ten_v, &params(BitDepth::Ten), &mut out, 3),
            Err(ReconError::SampleTypeUnsupportedBitDepth {
                sample_type: "u8",
                bit_depth: BitDepth::Ten
            })
        );
        let samples: Vec<u8> = (0..16).map(|v| v * 13).collect();
        let view = PlaneSlice::from_contiguous(&samples, 4, 4)?;
        for bad in [
            SubpelPredictParams {
                first_x: 2,
                last_x: 1,
                ..params(BitDepth::Eight)
            },
            SubpelPredictParams {
                first_y: 2,
                last_y: 1,
                ..params(BitDepth::Eight)
            },
        ] {
            assert!(matches!(
                subpel_predict_block_strided_into(&view, &bad, &mut out, 3),
                Err(ReconError::InvalidBounds { .. })
            ));
        }
        assert_eq!(out, [0xa5u8; 5]);

        let neg_full = SubpelPredictParams {
            start_x: -2048,
            start_y: -2048,
            first_x: -2,
            first_y: -2,
            last_x: -1,
            last_y: -1,
            ..params(BitDepth::Eight)
        };
        let mut out4 = [u8::MAX; 4];
        subpel_predict_block_strided_into(&view, &neg_full, &mut out4, 2)?;
        assert_eq!(out4, [samples[0]; 4]);

        let neg_filt = SubpelPredictParams {
            interp: InterpolationFilter::EightTapSharp,
            start_x: -2048 + 320,
            start_y: -2048 + 448,
            step_x: 896,
            step_y: 1152,
            ..neg_full
        };
        let norm = SubpelPredictParams {
            first_x: 0,
            first_y: 0,
            last_x: 0,
            last_y: 0,
            ..neg_filt
        };
        let (mut exp, mut act) = ([u16::MAX; 4], [u8::MAX; 4]);
        subpel_predict_block_strided_into(&view, &norm, &mut exp, 2)?;
        subpel_predict_block_strided_into(&view, &neg_filt, &mut act, 2)?;
        assert_eq!(act.map(u16::from), exp);
        Ok(())
    }
}
