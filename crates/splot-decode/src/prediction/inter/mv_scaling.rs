// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_recon::math::{round2_signed, round2_signed_i32};
use splot_recon::{
    BitDepth, DecodedFrameInfo, InterpolationFilter, PlaneSize, SubpelPredictParams,
};

const REF_SCALE_SHIFT: u32 = 14;
const SUBPEL_BITS: u32 = 4;
const SCALE_SUBPEL_BITS: u32 = 10;

macro_rules! mvs_fn {
    ($( $(#[$a:meta])* $v:vis fn $n:ident($($p:tt)*) -> $r:ty $b:block )*) => { $($( #[$a] )* $v fn $n($($p)*) -> $r $b)* };
    ($( $(#[$a:meta])* $v:vis const fn $n:ident($($p:tt)*) -> $r:ty $b:block )*) => { $($( #[$a] )* $v const fn $n($($p)*) -> $r $b)* };
}

pub_structs! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct PlaneScaling { pub(crate) start_x: i32, pub(crate) start_y: i32, pub(crate) step_x: i32, pub(crate) step_y: i32, pub(crate) scale_x: i32, pub(crate) scale_y: i32, pub(crate) last_x: i32, pub(crate) last_y: i32, }
}

impl PlaneScaling {
    mvs_fn! {
        pub(crate) const fn subpel_params(self, interp: InterpolationFilter, w: usize, h: usize, bit_depth: BitDepth) -> SubpelPredictParams {
            SubpelPredictParams { interp, w, h, start_x: self.start_x, start_y: self.start_y, step_x: self.step_x, step_y: self.step_y, first_x: 0, first_y: 0, last_x: self.last_x, last_y: self.last_y, bit_depth }
        }
        pub(crate) const fn is_scaled(self) -> bool { self.scale_x != 1 << REF_SCALE_SHIFT || self.scale_y != 1 << REF_SCALE_SHIFT }
    }
    mvs_fn! {
        #[inline(always)]
        fn of_reference_scaled(r: DecodedFrameInfo, sx: u32, sy: u32, scx: i32, scy: i32) -> Self {
            derive_plane_scaling_from_scale(0, 0, 0, 0, sx, sy, scx, scy, 0, 0, false).with_reference_storage(r.storage_luma_size(), sx, sy)
        }
        pub(crate) fn of_reference_planes(r: DecodedFrameInfo, frame: PlaneSize) -> [Self; 2] {
            let (fmt, c) = (r.pixel_format(), r.coded_luma_size());
            let (scx, scy) = (scale_dimension(c.width() as i32, frame.width() as i32), scale_dimension(c.height() as i32, frame.height() as i32));
            [Self::of_reference_scaled(r, 0, 0, scx, scy), Self::of_reference_scaled(r, fmt.subsampling_x() as u32, fmt.subsampling_y() as u32, scx, scy)]
        }
        pub(crate) fn with_reference_storage(mut self, sz: PlaneSize, sx: u32, sy: u32) -> Self {
            self.last_x = (sz.width().div_ceil(1 << sx) - 1) as i32; self.last_y = (sz.height().div_ceil(1 << sy) - 1) as i32; self
        }
        #[inline]
        pub(crate) fn with_prescaled_mv(self, px: i32, py: i32, mr: i32, mc: i32, sx: u32, sy: u32) -> Self { self.with_mv_precision(px, py, mr, mc, sx, sy, true) }
        #[inline(always)]
        pub(crate) fn with_mv(self, px: i32, py: i32, mr: i32, mc: i32, sx: u32, sy: u32) -> Self { self.with_mv_precision(px, py, mr, mc, sx, sy, false) }
        #[expect(clippy::too_many_arguments)] #[inline(always)]
        fn with_mv_precision(self, px: i32, py: i32, mr: i32, mc: i32, sx: u32, sy: u32, pre: bool) -> Self {
            derive_plane_scaling_from_scale(px, py, mr, mc, sx, sy, self.scale_x, self.scale_y, self.last_x, self.last_y, pre)
        }
    }
}

mvs_fn! {
    pub(crate) fn reference_is_scaled(rw: i32, rh: i32, fw: i32, fh: i32) -> bool {
        scale_dimension(rw, fw) != 1 << REF_SCALE_SHIFT || scale_dimension(rh, fh) != 1 << REF_SCALE_SHIFT
    }
    #[expect(clippy::too_many_arguments)] #[inline]
    pub(crate) fn derive_plane_scaling(px: i32, py: i32, mr: i32, mc: i32, sx: u32, sy: u32, rw: i32, rh: i32, fw: i32, fh: i32) -> PlaneScaling {
        let pb = |d: i32, s: u32| (((d + (1 << s) - 1) >> s) - 1).max(0);
        derive_plane_scaling_from_scale(px, py, mr, mc, sx, sy, scale_dimension(rw, fw), scale_dimension(rh, fh), pb(rw, sx), pb(rh, sy), false)
    }
    #[expect(clippy::too_many_arguments)] #[inline(always)]
    fn derive_plane_scaling_from_scale(px: i32, py: i32, mr: i32, mc: i32, sx: u32, sy: u32, scx: i32, scy: i32, last_x: i32, last_y: i32, pre: bool) -> PlaneScaling {
        let unit = 1 << REF_SCALE_SHIFT;
        let mv_off = |c: i32, s: u32| if pre { round2_signed_i32(c, s) } else { (2 * c) >> s };
        if scx == unit && scy == unit {
            let st = |p: i32, c: i32, s: u32| (((p << SUBPEL_BITS) + mv_off(c, s)) << (SCALE_SUBPEL_BITS - SUBPEL_BITS)) + 32;
            return PlaneScaling { start_x: st(px, mc, sx), start_y: st(py, mr, sy), step_x: 1 << SCALE_SUBPEL_BITS, step_y: 1 << SCALE_SUBPEL_BITS, scale_x: scx, scale_y: scy, last_x, last_y };
        }
        let (half, off, rsh) = (1i32 << (SUBPEL_BITS - 1), (1i32 << (SCALE_SUBPEL_BITS - SUBPEL_BITS)) / 2, REF_SCALE_SHIFT + SUBPEL_BITS - SCALE_SUBPEL_BITS);
        let sst = |p: i32, c: i32, s: u32, sc: i32| {
            let base = i64::from((p << SUBPEL_BITS) + mv_off(c, s) + half) * i64::from(sc) - i64::from(half << REF_SCALE_SHIFT);
            scaling_value(round2_signed(base, rsh) + i64::from(off))
        };
        PlaneScaling { start_x: sst(px, mc, sx, scx), start_y: sst(py, mr, sy, scy), step_x: round2_signed_i32(scx, REF_SCALE_SHIFT - SCALE_SUBPEL_BITS), step_y: round2_signed_i32(scy, REF_SCALE_SHIFT - SCALE_SUBPEL_BITS), scale_x: scx, scale_y: scy, last_x, last_y }
    }
    #[inline]
    fn scale_dimension(r: i32, cur: i32) -> i32 {
        if r == cur { 1 << REF_SCALE_SHIFT } else { scaling_value(((i64::from(r) << REF_SCALE_SHIFT) + i64::from(cur) / 2) / i64::from(cur)) }
    }
    #[inline]
    fn scaling_value(v: i64) -> i32 { v.clamp(i32::MIN as i64, i32::MAX as i64) as i32 }
}

#[cfg(test)]
#[path = "mv_scaling_tests.rs"]
mod tests;
