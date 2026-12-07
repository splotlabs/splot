// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

/// One plane of an unscaled block from one reference.
#[derive(Clone, Copy, Debug)]
pub struct UnscaledPut {
    /// The output rectangle.
    pub rect: crate::PlaneRect,
    /// `[startX, startY]`.
    pub start: [i32; 2],
    /// `[lastX, lastY]`.
    pub last: [i32; 2],
}

impl UnscaledPut {
    /// The window of this plane and its clip bounds, or `None` for a side
    /// above 256 samples, a negative last sample or a start whose last
    /// column overflows.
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

/// Stores the single-reference prediction, clipped to the frame bit depth,
/// of a block's luma plane straight into `surface`, and with `chroma` that
/// of both chroma planes, using caller-selected `backend`.
#[inline]
pub fn subpel_put_block_with<T: ReconSample>(
    backend: SimdBackend,
    surface: &mut crate::CurrentFrameSurface<'_, '_, T>,
    interp: InterpolationFilter,
    (view, luma): (&PlaneSlice<'_, T>, UnscaledPut),
    chroma: Option<([&PlaneSlice<'_, T>; 2], UnscaledPut)>,
) -> [bool; 2] {
    let max = surface.info().bit_depth().max_sample();
    let luma_put = luma.window(interp).is_some_and(|(window, bounds)| {
        surface
            .rect_mut(crate::PlaneId::Y, luma.rect)
            .is_some_and(|(output, stride)| {
                put_window(backend, &window, bounds, view, max, output, stride)
            })
    });
    let chroma_put = chroma.is_some_and(|([u, v], put)| {
        let Some((window, bounds)) = put.window(interp) else {
            return false;
        };
        surface
            .chroma_rects_mut(put.rect)
            .is_some_and(|[u_out, v_out]| {
                put_pair(backend, &window, bounds, [u, v], max, [u_out, v_out])
            })
    });
    [luma_put, chroma_put]
}

/// Both references' views of one plane.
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
    let luma_put = windows(interp, luma).is_some_and(|(windows, bounds)| {
        surface
            .rect_mut(crate::PlaneId::Y, luma[0].rect)
            .is_some_and(|(output, stride)| {
                compound_windows(backend, views, windows, bounds, clip, output, stride)
            })
    });
    let chroma_put = chroma.is_some_and(|([u, v], puts)| {
        let Some((windows, bounds)) = windows(interp, puts) else {
            return false;
        };
        surface
            .chroma_rects_mut(puts[0].rect)
            .is_some_and(|outputs| compound_pair(backend, [u, v], windows, bounds, clip, outputs))
    });
    [luma_put, chroma_put]
}

/// The windows and clip bounds of both references of a compound part, which
/// share its rectangle, as [`UnscaledPut::window`].
#[expect(clippy::inline_always, reason = "measured compound hot path")]
#[inline(always)]
fn windows(
    interp: InterpolationFilter,
    [first, second]: [UnscaledPut; 2],
) -> Option<([block::Window; 2], [[i32; 4]; 2])> {
    let ((a, a_bounds), (b, b_bounds)) = (first.window(interp)?, second.window(interp)?);
    (first.rect == second.rect).then_some(([a, b], [a_bounds, b_bounds]))
}

/// [`compound_windows`] of the U and V views, which share `windows`, into
/// their outputs: filtered eight-bit pairs read in place in one pair call.
#[expect(clippy::inline_always, reason = "measured compound hot path")]
#[inline(always)]
fn compound_pair<T: ReconSample>(
    backend: SimdBackend,
    [u, v]: [Views<'_, '_, T>; 2],
    windows: [block::Window; 2],
    bounds: [[i32; 4]; 2],
    clip: (i32, u16),
    [(u_out, u_stride), (v_out, v_stride)]: [(&mut [T], usize); 2],
) -> bool {
    let filtered = windows
        .iter()
        .any(|window| window.horizontal.is_some() || window.vertical.is_some());
    if let (true, [Some(u0), Some(u1), Some(v0), Some(v1)], Some(u8_u), Some(u8_v)) = (
        filtered,
        [u[0], u[1], v[0], v[1]].map(PlaneSlice::as_u8),
        T::u8_slice_mut(&mut *u_out),
        T::u8_slice_mut(&mut *v_out),
    ) {
        #[inline]
        fn place<'a>(
            window: &block::Window,
            view: &PlaneSlice<'a, u8>,
            bounds: [i32; 4],
        ) -> Option<block::Block<'a, u8>> {
            let origin = window.origin(view.geometry(), bounds)?;
            Some(window.block(view.samples(), view.stride_samples(), origin))
        }
        let [first, second] = &windows;
        if let (Some(a), Some(b), Some(c), Some(d)) = (
            place(first, &u0, bounds[0]),
            place(second, &u1, bounds[1]),
            place(first, &v0, bounds[0]),
            place(second, &v1, bounds[1]),
        ) {
            let outputs = [(u8_u, u_stride), (u8_v, v_stride)];
            super::eight_bit::compound_pair(backend, [[&a, &b], [&c, &d]], clip.0, outputs);
            return true;
        }
    }
    compound_windows(backend, u, windows, bounds, clip, u_out, u_stride)
        && compound_windows(backend, v, windows, bounds, clip, v_out, v_stride)
}

/// [`put_window`] of two views of one geometry, U and V, into their
/// outputs: eight-bit planes read in place in one pair call.
#[expect(clippy::inline_always, reason = "measured put hot path")]
#[inline(always)]
fn put_pair<T: ReconSample>(
    backend: SimdBackend,
    window: &block::Window,
    bounds: [i32; 4],
    views: [&PlaneSlice<'_, T>; 2],
    max: u16,
    [(first, first_stride), (second, second_stride)]: [(&mut [T], usize); 2],
) -> bool {
    if let ([Some(u), Some(v)], Some(first), Some(second)) = (
        views.map(PlaneSlice::as_u8),
        T::u8_slice_mut(&mut *first),
        T::u8_slice_mut(&mut *second),
    ) && let (Some(u_origin), Some(v_origin)) = (
        window.origin(u.geometry(), bounds),
        window.origin(v.geometry(), bounds),
    ) {
        let blocks = [
            window.block(u.samples(), u.stride_samples(), u_origin),
            window.block(v.samples(), v.stride_samples(), v_origin),
        ];
        super::eight_bit::put_pair(
            backend,
            [&blocks[0], &blocks[1]],
            [(first, first_stride), (second, second_stride)],
        );
        return true;
    }
    put_window(backend, window, bounds, views[0], max, first, first_stride)
        && put_window(
            backend,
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
    if !super::sixteen_bit::predict(backend, block, sink) {
        block::kernels(backend, block, sink, None);
    }
}

#[expect(clippy::inline_always, reason = "measured put hot path")]
#[inline(always)]
fn put_window<T: ReconSample>(
    backend: SimdBackend,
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
        super::eight_bit::put(backend, &block, output, stride);
        return true;
    }
    if let (Some(origin), Some(samples), Some(output)) = (
        in_place,
        T::u16_slice(view.samples()),
        T::u16_slice_mut(&mut *output),
    ) {
        let block = window.block(samples, view.stride_samples(), origin);
        put_wide(backend, &block, output, stride, max);
        return true;
    }
    in_place.is_none() && put_emulated(backend, *window, bounds, view, max, output, stride)
}

#[cold]
#[inline(never)]
fn put_emulated<T: ReconSample>(
    backend: SimdBackend,
    window: block::Window,
    bounds: [i32; 4],
    view: &PlaneSlice<'_, T>,
    max: u16,
    output: &mut [T],
    stride: usize,
) -> bool {
    if let (Some(view), Some(output)) = (view.as_u8(), T::u8_slice_mut(&mut *output)) {
        return block::with_block(backend, &window, &view, bounds, 0, |block| {
            super::eight_bit::put(backend, block, output, stride);
        })
        .is_some();
    }
    let (Some(view), Some(output)) = (view.as_u16(), T::u16_slice_mut(output)) else {
        return false;
    };
    block::with_block(backend, &window, &view, bounds, 0, |block| {
        put_wide(backend, block, output, stride, max);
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
