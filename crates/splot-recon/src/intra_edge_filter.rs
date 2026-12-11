// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! § 7.13.2.18 intra edge filter and § 7.13.2.14 corner filter.

use fearless_simd::{Bytes, Simd, SimdBase, u16x16};

use crate::intra_dc_math::IntraLaneSample;
use crate::{ReconError, ReconSample, Result};
use splot_core::simd::SimdBackend;

const INTRA_EDGE_KERNELS: usize = 3;
const INTRA_EDGE_TAPS: usize = 5;

pub(crate) const INTRA_EDGE_KERNEL: [[i32; INTRA_EDGE_TAPS]; INTRA_EDGE_KERNELS] =
    [[0, 4, 8, 4, 0], [0, 5, 6, 5, 0], [2, 4, 4, 4, 2]];

#[cfg(test)]
pub(crate) fn apply_intra_edge_filter<T: ReconSample>(
    edge: &mut [T],
    sz: usize,
    strength: u8,
) -> Result<()> {
    apply_intra_edge_filter_with(crate::test_backend(), edge, sz, strength)
}

/// AV2 §7.13.2.18 Intra edge filter process using caller-selected `backend`.
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn apply_intra_edge_filter_with<T: ReconSample>(
    backend: SimdBackend,
    edge: &mut [T],
    sz: usize,
    strength: u8,
) -> Result<()> {
    if strength == 0 || sz == 0 {
        return Ok(());
    }
    if sz > edge.len() {
        return Err(ReconError::ArithmeticOverflow {
            context: "intra edge filter size exceeds edge length",
        });
    }
    let Some(kernel) = INTRA_EDGE_KERNEL.get(usize::from(strength - 1)) else {
        return Err(ReconError::ArithmeticOverflow {
            context: "intra edge filter strength out of range",
        });
    };
    if sz < 2 {
        return Ok(());
    }
    let edge = &mut edge[..sz];
    if let Some(samples) = T::u8_slice_mut(edge) {
        splot_core::with_simd!(backend, simd => filter_rolling(simd, samples, kernel));
    } else if let Some(samples) = T::u16_slice_mut(edge) {
        splot_core::with_simd!(backend, simd => filter_rolling(simd, samples, kernel));
    }
    Ok(())
}

#[inline]
fn load_clamped<S: Simd, P: IntraLaneSample>(simd: S, samples: &[P], last: P) -> u16x16<S> {
    if let Some(full) = samples.first_chunk::<16>() {
        P::load16(simd, full)
    } else if samples.is_empty() {
        u16x16::splat(simd, last.to_u16())
    } else {
        let mut padded = [last; 16];
        padded[..samples.len()].copy_from_slice(samples); // splot-copy-ok: clamp the final SIMD input lanes
        P::load16(simd, &padded)
    }
}

#[inline]
fn filter_rolling<S: Simd, P: IntraLaneSample>(
    simd: S,
    samples: &mut [P],
    kernel: &[i32; INTRA_EDGE_TAPS],
) {
    let (Some(&first), Some(&last)) = (samples.first(), samples.last()) else {
        return;
    };
    let mut remaining = &mut samples[1..];
    let mut previous = u16x16::splat(simd, first.to_u16());
    let mut current = load_clamped(simd, remaining, last);
    let [outer, inner, center, _, _] = *kernel;
    loop {
        let next = load_clamped(simd, remaining.get(16..).unwrap_or_default(), last);
        let left1: u16x16<S> = simd
            .slide_i16x16::<15>(previous.bitcast(), current.bitcast())
            .bitcast();
        let right1: u16x16<S> = simd
            .slide_i16x16::<1>(current.bitcast(), next.bitcast())
            .bitcast();
        let left2: u16x16<S> = simd
            .slide_i16x16::<14>(previous.bitcast(), current.bitcast())
            .bitcast();
        let right2: u16x16<S> = simd
            .slide_i16x16::<2>(current.bitcast(), next.bitcast())
            .bitcast();
        let value = ((left2 + right2) * outer as u16
            + (left1 + right1) * inner as u16
            + current * center as u16
            + 8)
            >> 4;
        if remaining.len() < 16 {
            let mut tail = [last; 16];
            P::store16(simd, value, &mut tail);
            remaining.copy_from_slice(&tail[..remaining.len()]); // splot-copy-ok: store only the valid SIMD output lanes
            break;
        }
        let Some((out, rest)) = remaining.split_first_chunk_mut::<16>() else {
            break;
        };
        P::store16(simd, value, out);
        if rest.is_empty() {
            break;
        }
        remaining = rest;
        previous = current;
        current = next;
    }
}

/// AV2 §7.13.2.14 Filter corner process.
#[must_use]
pub fn filter_intra_edge_corner(left0: u16, above_neg1: u16, above0: u16) -> u16 {
    let s = i32::from(left0) * 5 + i32::from(above_neg1) * 6 + i32::from(above0) * 5;
    ((s + 8) >> 4) as u16
}
