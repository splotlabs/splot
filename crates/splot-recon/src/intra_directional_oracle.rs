// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::tables::{DR_INTERP_FILTER, DR_INTRA_DERIVATIVE};
use crate::{
    BitDepth, IntraDirectionalAngle, IntraMiddleDirectionalAngle, IntraRectBlockSize, ReconSample,
};

fn bilinear<T: ReconSample>(a: T, b: T, shift: u16) -> u16 {
    let w =
        u32::from(a.to_u16()) * u32::from(32 - shift) + u32::from(b.to_u16()) * u32::from(shift);
    ((w + 16) >> 5) as u16
}

fn idif_tap<T: ReconSample>(
    edge: &[T],
    base: i32,
    shift: u16,
    bit_depth: BitDepth,
    edge_shift: i32,
) -> u16 {
    if shift == 0 {
        let off = (base + edge_shift) as usize;
        return edge[off].to_u16();
    }
    let off = (base + edge_shift - 1) as usize;
    let sum: i32 = DR_INTERP_FILTER[usize::from(shift)]
        .iter()
        .zip(&edge[off..off + 4])
        .map(|(&t, s)| t * i32::from(s.to_u16()))
        .sum();
    ((sum + 64) >> 7).clamp(0, i32::from(bit_depth.max_sample())) as u16
}

pub(crate) fn one_sided_oracle<T: ReconSample>(
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    angle: IntraDirectionalAngle,
    edge: &[T],
    idif: bool,
    mrl: usize,
) -> Vec<u16> {
    let (w, h) = (size.width(), size.height());
    let max_base = if idif { w + h - 1 + 2 * mrl } else { w + h - 1 };
    let mut out = vec![0u16; w * h];
    for r in 0..h {
        for c in 0..w {
            let (delta, line, along) = if angle.uses_above_edge() {
                (angle.p_angle(), r, c)
            } else {
                (270 - angle.p_angle(), c, r)
            };
            let idx = (line + 1 + mrl) * usize::from(DR_INTRA_DERIVATIVE[usize::from(delta)]);
            let base = (idx >> 6) + along;
            let shift = ((idx >> 1) & 0x1f) as u16;
            out[r * w + c] = if idif {
                let b = (base.min(max_base)) as i32;
                let s = if base > max_base { 0 } else { shift };
                idif_tap(edge, b, s, bit_depth, 2)
            } else if base < max_base {
                bilinear(edge[base], edge[base + 1], shift)
            } else {
                edge[max_base].to_u16()
            };
        }
    }
    out
}

pub(crate) fn middle_oracle<T: ReconSample>(
    bit_depth: BitDepth,
    size: IntraRectBlockSize,
    angle: IntraMiddleDirectionalAngle,
    left: &[T],
    above: &[T],
    idif: bool,
    mrl: usize,
) -> Vec<u16> {
    let (w, h) = (size.width(), size.height());
    let dx = i32::from(DR_INTRA_DERIVATIVE[usize::from(180 - angle.p_angle())]);
    let dy = i32::from(DR_INTRA_DERIVATIVE[usize::from(angle.p_angle() - 90)]);
    let mrl_i = mrl as i32;
    let mut out = vec![0u16; w * h];
    for r in 0..h {
        for c in 0..w {
            let above_idx = (c as i32) * 64 - ((r as i32) + 1 + mrl_i) * dx;
            let above_base = above_idx >> 6;
            let (edge, base, shift) = if above_base >= -1 - mrl_i {
                (above, above_base, ((above_idx >> 1) & 31) as u16)
            } else {
                let left_idx = (r as i32) * 64 - ((c as i32) + 1 + mrl_i) * dy;
                (left, left_idx >> 6, ((left_idx >> 1) & 31) as u16)
            };
            out[r * w + c] = if idif {
                idif_tap(edge, base, shift, bit_depth, 2 + mrl_i)
            } else {
                let o0 = (base + 1) as usize;
                let o1 = (base + 2) as usize;
                bilinear(edge[o0], edge[o1], shift)
            };
        }
    }
    out
}
