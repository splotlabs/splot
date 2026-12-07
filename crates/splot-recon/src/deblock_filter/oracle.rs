// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Scalar AV2 § 7.17.7 deblocking reference oracles for tests.

use core::num::NonZeroUsize;

use crate::intra_dc_math::validate_sample_type;
use crate::math::round2_i32;
use crate::{BitDepth, ReconError, ReconSample, Result};

pub(super) const DF_SHIFT: u32 = 8;
const MAX_DBL_FLT_LEN: usize = 8;
pub(super) const DBL_REG_DECIS_LEN: usize = 9;

/// Caller-resolved parameters for the AV2 § 7.17.7.1 deblocking sample filter.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeblockSampleFilter {
    /// Index in `line` of the first current-side sample (`q0`).
    pub boundary: usize,
    /// § 7.17 filter threshold `qThr`.
    pub q_thr: i32,
    /// Maximum modified previous-side (`p`) samples (`1..=8`).
    pub max_width_neg: usize,
    /// Maximum modified current-side (`q`) samples (`1..=8`).
    pub max_width_pos: usize,
    /// `Q_Thresh_Mults[Max(max_width_neg, max_width_pos) - 1]`.
    pub q_thresh_mult: i32,
    /// `W_Mult[max_width_neg - 1]`.
    pub w_mult_neg: i32,
    /// `W_Mult[max_width_pos - 1]`.
    pub w_mult_pos: i32,
    /// Whether the previous-side samples are lossless.
    pub prev_lossless: bool,
    /// Whether the current-side samples are lossless.
    pub curr_lossless: bool,
    /// Active decoded bit depth.
    pub bit_depth: BitDepth,
}

/// Applies the AV2 § 7.17.7.1 deblocking sample filter to `line`.
///
/// # Errors
/// Returns [`ReconError`] for unsupported bit depth, invalid widths, or short lines.
pub fn deblock_sample_filter<T: ReconSample>(
    line: &mut [T],
    params: &DeblockSampleFilter,
) -> Result<()> {
    validate_sample_type::<T>(params.bit_depth)?;
    validate_span(line.len(), params, 1)?;
    apply_lanes(line, params, 1, 1, 1)
}

/// Applies `deblock_sample_filter` to samples separated by `stride`.
///
/// # Errors
/// Returns [`ReconError`] for unsupported bit depth, invalid widths, or short spans.
#[inline]
pub fn deblock_sample_filter_strided<T: ReconSample>(
    samples: &mut [T],
    stride: NonZeroUsize,
    params: &DeblockSampleFilter,
) -> Result<()> {
    validate_sample_type::<T>(params.bit_depth)?;
    validate_span(samples.len(), params, stride.get())?;
    apply_lanes(samples, params, stride.get(), 1, 1)
}

/// Applies `deblock_sample_filter_strided` to four adjacent lines of one edge.
///
/// # Errors
/// Returns [`ReconError`] for unsupported bit depth, invalid widths, or short spans.
#[inline]
pub fn deblock_sample_filter_strided_4<T: ReconSample>(
    samples: &mut [T],
    stride: NonZeroUsize,
    lane_stride: NonZeroUsize,
    params: &DeblockSampleFilter,
) -> Result<()> {
    validate_sample_type::<T>(params.bit_depth)?;
    let stride = stride.get();
    validate_span(samples.len(), params, stride)?;
    let last_boundary = lane_stride
        .get()
        .checked_mul(3)
        .and_then(|offset| params.boundary.checked_add(offset))
        .ok_or(ReconError::InvalidBounds {
            context: "DeblockFilterLineTooShort",
        })?;
    validate_span(
        samples.len(),
        &DeblockSampleFilter {
            boundary: last_boundary,
            ..*params
        },
        stride,
    )?;
    apply_lanes(samples, params, stride, lane_stride.get(), 4)
}

fn validate_span(len: usize, params: &DeblockSampleFilter, stride: usize) -> Result<()> {
    let (neg, pos) = (params.max_width_neg, params.max_width_pos);
    if !(1..=MAX_DBL_FLT_LEN).contains(&neg) || !(1..=MAX_DBL_FLT_LEN).contains(&pos) {
        return Err(ReconError::InvalidParameter {
            context: "DeblockFilterInvalidWidth",
        });
    }
    let low = neg.max(2).checked_mul(stride);
    let high = neg
        .max(pos)
        .max(2)
        .checked_sub(1)
        .and_then(|e| e.checked_mul(stride));
    let ok = low.is_some_and(|s| params.boundary >= s)
        && high
            .and_then(|s| params.boundary.checked_add(s))
            .is_some_and(|last| last < len);
    if !ok {
        return Err(ReconError::InvalidBounds {
            context: "DeblockFilterLineTooShort",
        });
    }
    Ok(())
}

fn apply_lanes<T: ReconSample>(
    line: &mut [T],
    p: &DeblockSampleFilter,
    stride: usize,
    lane_stride: usize,
    lanes: usize,
) -> Result<()> {
    let shift = 3 + DF_SHIFT;
    let max_sample = i32::from(p.bit_depth.max_sample());
    let width = p.max_width_neg.max(p.max_width_pos);
    for lane in 0..lanes {
        let b = p.boundary + lane * lane_stride;
        let (q0, q1) = (
            i32::from(line[b].to_u16()),
            i32::from(line[b + stride].to_u16()),
        );
        let (p0, p1) = (
            i32::from(line[b - stride].to_u16()),
            i32::from(line[b - 2 * stride].to_u16()),
        );
        let clamp = p.q_thr.saturating_mul(p.q_thresh_mult).max(0);
        let delta = ((p1 - q1 + 3 * (q0 - p0)) * 4).clamp(-clamp, clamp);
        let (d_neg, d_pos) = (
            delta.saturating_mul(p.w_mult_neg),
            delta.saturating_mul(p.w_mult_pos),
        );
        for i in 0..width {
            let si = i as i32;
            if !p.curr_lossless {
                let diff = round2_i32(d_pos.saturating_mul(p.max_width_pos as i32 - si), shift);
                let idx = b + i * stride;
                let v = (i32::from(line[idx].to_u16()) - diff).clamp(0, max_sample);
                line[idx] = T::try_from_u16(v as u16)?;
            }
            if i < p.max_width_neg && !p.prev_lossless {
                let diff = round2_i32(d_neg.saturating_mul(p.max_width_neg as i32 - si), shift);
                let idx = b - (i + 1) * stride;
                let v = (i32::from(line[idx].to_u16()) + diff).clamp(0, max_sample);
                line[idx] = T::try_from_u16(v as u16)?;
            }
        }
    }
    Ok(())
}

/// Caller-resolved parameters for the AV2 § 7.17.7.2 deblocking filter-choice process.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeblockFilterChoice {
    /// Index in `s` / `t` of the first current-side sample (`s[0]`).
    pub boundary: usize,
    /// § 7.17.5 filter threshold `qThr`.
    pub q_thr: i32,
    /// § 7.17.5 side threshold `sideThr`.
    pub side_thr: i32,
    /// Maximum current-side width (`1..=8`).
    pub max_width_pos: usize,
    /// Maximum previous-side width (`1..=8`).
    pub max_width_neg: usize,
    /// The § 9.2 `Q_First` array.
    pub q_first: [i32; DBL_REG_DECIS_LEN],
}

fn validate_choice_widths(p: &DeblockFilterChoice) -> Result<(usize, usize)> {
    if !(1..=MAX_DBL_FLT_LEN).contains(&p.max_width_neg)
        || !(1..=MAX_DBL_FLT_LEN).contains(&p.max_width_pos)
    {
        return Err(ReconError::InvalidParameter {
            context: "DeblockFilterInvalidWidth",
        });
    }
    let neg = (p.max_width_neg + 1).clamp(3, MAX_DBL_FLT_LEN);
    let pos_base = (p.max_width_pos + 1).clamp(3, MAX_DBL_FLT_LEN);
    let pos = if p.max_width_pos == 1 {
        pos_base
    } else {
        pos_base.max(4)
    };
    Ok((neg, pos))
}

/// Chooses the AV2 § 7.17.7.2 deblocking filter width from two perpendicular lines.
///
/// # Errors
/// Returns [`ReconError`] for invalid widths or short lines.
pub fn deblock_filter_choice<T: ReconSample>(
    s: &[T],
    t: &[T],
    params: &DeblockFilterChoice,
) -> Result<usize> {
    if params.q_thr == 0 || params.side_thr == 0 {
        return Ok(0);
    }
    let (neg, pos) = validate_choice_widths(params)?;
    for line in [s, t] {
        if params.boundary < neg || params.boundary + pos > line.len() {
            return Err(ReconError::InvalidBounds {
                context: "DeblockFilterLineTooShort",
            });
        }
    }
    Ok(choice_cascade(params, |offset| {
        let i = (params.boundary as isize + offset) as usize;
        (i32::from(s[i].to_u16()), i32::from(t[i].to_u16()))
    }))
}

/// Chooses the deblocking width from two lines inside one strided sample plane.
///
/// # Errors
/// Returns [`ReconError`] for invalid widths or short strided spans.
#[inline]
pub fn deblock_filter_choice_strided<T: ReconSample>(
    samples: &[T],
    last_boundary: usize,
    stride: NonZeroUsize,
    params: &DeblockFilterChoice,
) -> Result<usize> {
    if params.q_thr == 0 || params.side_thr == 0 {
        return Ok(0);
    }
    let (neg, pos) = validate_choice_widths(params)?;
    let stride = stride.get();
    let neg_span = neg.checked_mul(stride);
    let pos_span = pos.checked_sub(1).and_then(|s| s.checked_mul(stride));
    for b in [params.boundary, last_boundary] {
        let ok = neg_span.is_some_and(|s| b >= s)
            && pos_span
                .and_then(|s| b.checked_add(s))
                .is_some_and(|l| l < samples.len());
        if !ok {
            return Err(ReconError::InvalidBounds {
                context: "DeblockFilterLineTooShort",
            });
        }
    }
    Ok(choice_cascade(params, |offset| {
        let dist = offset.unsigned_abs() * stride;
        let idx = |b| if offset < 0 { b - dist } else { b + dist };
        (
            i32::from(samples[idx(params.boundary)].to_u16()),
            i32::from(samples[idx(last_boundary)].to_u16()),
        )
    }))
}

fn choice_cascade(p: &DeblockFilterChoice, mut load: impl FnMut(isize) -> (i32, i32)) -> usize {
    let second = |l: (i32, i32), c: (i32, i32), r: (i32, i32)| {
        ((l.0 - (c.0 << 1) + r.0).abs() + (l.1 - (c.1 << 1) + r.1).abs() + 1) >> 1
    };
    let dir = |i: (i32, i32), j: (i32, i32), g: (i32, i32), n: i32| {
        ((i.0 - j.0 - n * (i.0 - g.0)).abs() + (i.1 - j.1 - n * (i.1 - g.1)).abs() + 1) >> 1
    };
    let (m3, m2, m1) = (load(-3), load(-2), load(-1));
    let (z, p1, p2) = (load(0), load(1), load(2));
    let (sd_m2, sd_m1, sd_0, sd_1) = (
        second(m3, m2, m1),
        second(m2, m1, z),
        second(m1, z, p1),
        second(z, p1, p2),
    );
    let outer = sd_m2.max(sd_1);
    let inner = sd_m1 + sd_0;
    if outer > p.side_thr {
        return 0;
    }
    if p.max_width_pos == 1 || outer > (p.side_thr >> 2) || inner > p.q_thr * 4 {
        return 1;
    }
    if outer > (p.side_thr >> 3) || inner > p.q_thr * 3 {
        return 2;
    }
    let end3 = (p.side_thr * 3) >> 4;
    if (p.max_width_neg > 2 && dir(m1, load(-4), m2, 3) > end3) || dir(z, load(3), p1, 3) > end3 {
        return 2;
    }
    if p.max_width_pos == 3 {
        return 3;
    }
    let transition = inner << 4;
    let mut prev_dist = 3usize;
    for dist in [4usize, 6, 8] {
        if dist > p.max_width_pos {
            break;
        }
        let q_thr4 = p.q_thr.saturating_mul(p.q_first[dist - 4]);
        let end_thr4 = p.side_thr.saturating_mul(dist as i32) >> 4;
        let d2 = dist.min(7);
        let d2s = d2 as isize;
        if transition > q_thr4
            || (p.max_width_neg >= d2 && dir(m1, load(-d2s - 1), m2, d2 as i32) > end_thr4)
            || dir(z, load(d2s), p1, d2 as i32) > end_thr4
        {
            return prev_dist;
        }
        prev_dist = dist;
    }
    p.max_width_pos
}
