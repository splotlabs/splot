// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.20 loop-restoration source-sample coordinate and frame-selection helpers.

use crate::{PlaneId, ReconError, Result};

/// Source frame selected by AV2 § 7.20.2 for a loop-restoration sample.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoopRestorationSource {
    /// Loop-restoration input from the current frame (outside the CDEF stripe).
    CurrFrame,
    /// Loop-restoration input from the CDEF-filtered frame (inside the stripe).
    CdefFrame,
}

/// Caller-resolved luma-coordinate bounds for AV2 § 7.20.2 source samples.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LoopRestorationSourceBounds {
    /// First luma column of the source area.
    pub luma_start_x: usize,
    /// Last luma column of the source area (inclusive).
    pub luma_end_x: usize,
    /// First luma row of the source area.
    pub luma_start_y: usize,
    /// Last luma row of the source area (inclusive).
    pub luma_end_y: usize,
    /// First luma row mapped to the CDEF frame.
    pub luma_stripe_start_y: usize,
    /// Last luma row mapped to the CDEF frame (inclusive).
    pub luma_stripe_end_y: usize,
    /// Horizontal chroma subsampling shift (0 or 1).
    pub subsampling_x: u8,
    /// Vertical chroma subsampling shift (0 or 1).
    pub subsampling_y: u8,
}

/// Resolved AV2 § 7.20.2 source sample location.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LoopRestorationSourceSample {
    /// Resolved sample x in plane coordinates.
    pub x: usize,
    /// Resolved sample y in plane coordinates.
    pub y: usize,
    /// Frame the sample is read from.
    pub source: LoopRestorationSource,
}

/// `LoopRestorationSourceBounds` validated and shifted into one plane's coordinates.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LoopRestorationPlaneBounds {
    min_x: isize,
    max_x: isize,
    min_y: isize,
    max_y: isize,
    stripe_start: isize,
    stripe_end: isize,
}

impl LoopRestorationPlaneBounds {
    /// Resolves `bounds` for `plane`.
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    #[inline]
    pub fn new(plane: PlaneId, bounds: &LoopRestorationSourceBounds) -> Result<Self> {
        if bounds.subsampling_x > 1 || bounds.subsampling_y > 1 {
            return Err(ReconError::InvalidParameter {
                context: "loop restoration source subsampling",
            });
        }
        if bounds.luma_start_x > bounds.luma_end_x
            || bounds.luma_start_y > bounds.luma_end_y
            || bounds.luma_stripe_start_y > bounds.luma_stripe_end_y
            || bounds.luma_stripe_start_y < bounds.luma_start_y
            || bounds.luma_stripe_end_y > bounds.luma_end_y
        {
            return Err(ReconError::InvalidBounds {
                context: "loop restoration source luma bounds",
            });
        }
        let (sx, sy) = match plane {
            PlaneId::Y => (0, 0),
            PlaneId::U | PlaneId::V => (bounds.subsampling_x, bounds.subsampling_y),
        };
        let shift = |v: usize, s: u8, context: &'static str| {
            isize::try_from(v >> usize::from(s))
                .map_err(|_| ReconError::ArithmeticOverflow { context })
        };
        Ok(Self {
            min_x: shift(bounds.luma_start_x, sx, "loop restoration min x")?,
            max_x: shift(bounds.luma_end_x, sx, "loop restoration max x")?,
            min_y: shift(bounds.luma_start_y, sy, "loop restoration min y")?,
            max_y: shift(bounds.luma_end_y, sy, "loop restoration max y")?,
            stripe_start: shift(
                bounds.luma_stripe_start_y,
                sy,
                "loop restoration stripe start y",
            )?,
            stripe_end: shift(
                bounds.luma_stripe_end_y,
                sy,
                "loop restoration stripe end y",
            )?,
        })
    }

    /// Resolves the § 7.20.2 source sample for plane coordinates `(x, y)`.
    #[must_use]
    #[inline]
    pub fn sample(&self, x: isize, y: isize) -> LoopRestorationSourceSample {
        let clipped_x = x.clamp(self.min_x, self.max_x);
        let mut clipped_y = y.clamp(self.min_y, self.max_y);
        let source = if clipped_y < self.stripe_start {
            clipped_y = clipped_y.max(self.stripe_start.saturating_sub(2));
            LoopRestorationSource::CurrFrame
        } else if clipped_y > self.stripe_end {
            clipped_y = clipped_y.min(self.stripe_end.saturating_add(2));
            LoopRestorationSource::CurrFrame
        } else {
            LoopRestorationSource::CdefFrame
        };
        LoopRestorationSourceSample {
            x: clipped_x as usize,
            y: clipped_y as usize,
            source,
        }
    }

    /// Inclusive range of plane rows `y` that map to `CdefFrame`.
    #[must_use]
    #[inline]
    pub fn cdef_rows(&self) -> (isize, isize) {
        (
            self.min_y.max(self.stripe_start),
            self.max_y.min(self.stripe_end),
        )
    }
}

#[expect(clippy::inline_always)]
#[inline(always)]
pub(crate) fn row_slice<'a, T>(
    rows: &'a [&'a [T]],
    col: usize,
    index: usize,
    width: usize,
) -> Option<&'a [T]> {
    rows.get(index)?.get(col..col.checked_add(width)?)
}

#[inline]
pub(crate) fn rows_cover<T>(rows: &[&[T]], col: usize, height: usize, width: usize) -> bool {
    height == 0
        || (rows.len() >= height
            && rows[..height]
                .iter()
                .all(|row| row.len().saturating_sub(col) >= width))
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOUNDS_420: LoopRestorationSourceBounds = LoopRestorationSourceBounds {
        luma_start_x: 0,
        luma_end_x: 31,
        luma_start_y: 0,
        luma_end_y: 63,
        luma_stripe_start_y: 8,
        luma_stripe_end_y: 55,
        subsampling_x: 1,
        subsampling_y: 1,
    };

    #[test]
    fn resolves_luma_and_chroma_stripe_and_edge_clamping() {
        let cases = [
            (PlaneId::Y, -5, 10, 0, 10, LoopRestorationSource::CdefFrame),
            (PlaneId::Y, 99, 7, 31, 7, LoopRestorationSource::CurrFrame),
            (PlaneId::Y, 5, 2, 5, 6, LoopRestorationSource::CurrFrame),
            (PlaneId::Y, 5, 62, 5, 57, LoopRestorationSource::CurrFrame),
            (PlaneId::U, -2, 4, 0, 4, LoopRestorationSource::CdefFrame),
            (PlaneId::V, 20, 0, 15, 2, LoopRestorationSource::CurrFrame),
            (PlaneId::U, 10, 31, 10, 29, LoopRestorationSource::CurrFrame),
        ];
        for (plane, x, y, ex, ey, src) in cases {
            let got = LoopRestorationPlaneBounds::new(plane, &BOUNDS_420)
                .unwrap()
                .sample(x, y);
            assert_eq!(
                got,
                LoopRestorationSourceSample {
                    x: ex,
                    y: ey,
                    source: src
                }
            );
        }
        assert_eq!(
            LoopRestorationPlaneBounds::new(PlaneId::Y, &BOUNDS_420)
                .unwrap()
                .cdef_rows(),
            (8, 55)
        );
    }

    #[test]
    fn rejects_invalid_bounds_and_subsampling() {
        let bad_sub = LoopRestorationSourceBounds {
            subsampling_x: 2,
            ..BOUNDS_420
        };
        assert!(matches!(
            LoopRestorationPlaneBounds::new(PlaneId::U, &bad_sub).map(|b| b.sample(0, 0)),
            Err(ReconError::InvalidParameter { .. })
        ));
        let bad_x = LoopRestorationSourceBounds {
            luma_start_x: 10,
            luma_end_x: 5,
            ..BOUNDS_420
        };
        assert!(matches!(
            LoopRestorationPlaneBounds::new(PlaneId::Y, &bad_x).map(|b| b.sample(0, 0)),
            Err(ReconError::InvalidBounds { .. })
        ));
        let bad_stripe = LoopRestorationSourceBounds {
            luma_stripe_end_y: 70,
            ..BOUNDS_420
        };
        assert!(matches!(
            LoopRestorationPlaneBounds::new(PlaneId::Y, &bad_stripe).map(|b| b.sample(0, 0)),
            Err(ReconError::InvalidBounds { .. })
        ));
    }
}
