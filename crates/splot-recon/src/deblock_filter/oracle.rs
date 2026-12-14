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
    deblock_sample_filter_strided(line, NonZeroUsize::MIN, params)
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
    validate_span(samples.len(), params.boundary, params, stride.get())?;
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
    let (stride, lane) = (stride.get(), lane_stride.get());
    let last = lane
        .checked_mul(3)
        .and_then(|o| params.boundary.checked_add(o))
        .ok_or(ReconError::InvalidBounds {
            context: "DeblockFilterLineTooShort",
        })?;
    for boundary in [params.boundary, last] {
        validate_span(samples.len(), boundary, params, stride)?;
    }
    apply_lanes(samples, params, stride, lane, 4)
}

fn check_widths(neg: usize, pos: usize) -> Result<()> {
    if !(1..=MAX_DBL_FLT_LEN).contains(&neg) || !(1..=MAX_DBL_FLT_LEN).contains(&pos) {
        return Err(ReconError::InvalidParameter {
            context: "DeblockFilterInvalidWidth",
        });
    }
    Ok(())
}

fn check_strided_bounds(
    len: usize,
    boundary: usize,
    neg: usize,
    pos: usize,
    stride: usize,
) -> Result<()> {
    let ok = neg.checked_mul(stride).is_some_and(|s| boundary >= s)
        && pos
            .checked_sub(1)
            .and_then(|e| e.checked_mul(stride))
            .and_then(|s| boundary.checked_add(s))
            .is_some_and(|last| last < len);
    if !ok {
        return Err(ReconError::InvalidBounds {
            context: "DeblockFilterLineTooShort",
        });
    }
    Ok(())
}

fn validate_span(
    len: usize,
    boundary: usize,
    params: &DeblockSampleFilter,
    stride: usize,
) -> Result<()> {
    let (neg, pos) = (params.max_width_neg, params.max_width_pos);
    check_widths(neg, pos)?;
    check_strided_bounds(len, boundary, neg.max(2), neg.max(pos).max(2), stride)
}

fn apply_lanes<T: ReconSample>(
    line: &mut [T],
    params: &DeblockSampleFilter,
    stride: usize,
    lane_stride: usize,
    lanes: usize,
) -> Result<()> {
    let max_sample = i32::from(params.bit_depth.max_sample());
    let width = params.max_width_neg.max(params.max_width_pos);
    let clamp = params.q_thr.saturating_mul(params.q_thresh_mult).max(0);
    for lane in 0..lanes {
        let base = params.boundary + lane * lane_stride;
        let sample =
            |off: isize| i32::from(line[(base as isize + off * stride as isize) as usize].to_u16());
        let delta =
            ((sample(-2) - sample(1) + 3 * (sample(0) - sample(-1))) * 4).clamp(-clamp, clamp);
        let (d_neg, d_pos) = (
            delta.saturating_mul(params.w_mult_neg),
            delta.saturating_mul(params.w_mult_pos),
        );
        for step in 0..width {
            let mut apply = |idx: usize, diff: i32| -> Result<()> {
                let value = (i32::from(line[idx].to_u16()) + diff).clamp(0, max_sample);
                line[idx] = T::try_from_u16(value as u16)?;
                Ok(())
            };
            if !params.curr_lossless {
                let diff = round2_i32(
                    d_pos.saturating_mul((params.max_width_pos - step) as i32),
                    3 + DF_SHIFT,
                );
                apply(base + step * stride, -diff)?;
            }
            if step < params.max_width_neg && !params.prev_lossless {
                let diff = round2_i32(
                    d_neg.saturating_mul((params.max_width_neg - step) as i32),
                    3 + DF_SHIFT,
                );
                apply(base - (step + 1) * stride, diff)?;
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

fn validate_choice_widths(params: &DeblockFilterChoice) -> Result<(usize, usize)> {
    check_widths(params.max_width_neg, params.max_width_pos)?;
    let neg = (params.max_width_neg + 1).clamp(3, MAX_DBL_FLT_LEN);
    let pos_base = (params.max_width_pos + 1).clamp(3, MAX_DBL_FLT_LEN);
    Ok((
        neg,
        if params.max_width_pos == 1 {
            pos_base
        } else {
            pos_base.max(4)
        },
    ))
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
        check_strided_bounds(line.len(), params.boundary, neg, pos, 1)?;
    }
    Ok(choice_cascade(params, |offset| {
        let idx = (params.boundary as isize + offset) as usize;
        (i32::from(s[idx].to_u16()), i32::from(t[idx].to_u16()))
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
    for boundary in [params.boundary, last_boundary] {
        check_strided_bounds(samples.len(), boundary, neg, pos, stride)?;
    }
    Ok(choice_cascade(params, |offset| {
        let dist = offset.unsigned_abs() * stride;
        let idx = |boundary| {
            if offset < 0 {
                boundary - dist
            } else {
                boundary + dist
            }
        };
        (
            i32::from(samples[idx(params.boundary)].to_u16()),
            i32::from(samples[idx(last_boundary)].to_u16()),
        )
    }))
}

fn choice_cascade(
    params: &DeblockFilterChoice,
    mut load: impl FnMut(isize) -> (i32, i32),
) -> usize {
    let avg = |a: i32, b: i32| (a + b + 1) >> 1;
    let second = |l: (i32, i32), c: (i32, i32), r: (i32, i32)| {
        avg(
            (l.0 - (c.0 << 1) + r.0).abs(),
            (l.1 - (c.1 << 1) + r.1).abs(),
        )
    };
    let dir = |a: (i32, i32), b: (i32, i32), c: (i32, i32), n: i32| {
        avg(
            (a.0 - b.0 - n * (a.0 - c.0)).abs(),
            (a.1 - b.1 - n * (a.1 - c.1)).abs(),
        )
    };
    let (m3, m2, m1, z, p1, p2) = (load(-3), load(-2), load(-1), load(0), load(1), load(2));
    let outer = second(m3, m2, m1).max(second(z, p1, p2));
    let inner = second(m2, m1, z) + second(m1, z, p1);
    if outer > params.side_thr {
        return 0;
    }
    if params.max_width_pos == 1 || outer > (params.side_thr >> 2) || inner > params.q_thr * 4 {
        return 1;
    }
    let end3 = (params.side_thr * 3) >> 4;
    if outer > (params.side_thr >> 3)
        || inner > params.q_thr * 3
        || (params.max_width_neg > 2 && dir(m1, load(-4), m2, 3) > end3)
        || dir(z, load(3), p1, 3) > end3
    {
        return 2;
    }
    let (transition, mut prev) = (inner << 4, 3usize);
    for dist in [4usize, 6, 8] {
        if dist > params.max_width_pos {
            break;
        }
        let end_thr = params.side_thr.saturating_mul(dist as i32) >> 4;
        let d2 = dist.min(7);
        if transition > params.q_thr.saturating_mul(params.q_first[dist - 4])
            || (params.max_width_neg >= d2
                && dir(m1, load(-(d2 as isize) - 1), m2, d2 as i32) > end_thr)
            || dir(z, load(d2 as isize), p1, d2 as i32) > end_thr
        {
            return prev;
        }
        prev = dist;
    }
    params.max_width_pos
}
