// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.20 loop-restoration source-sample coordinate and frame-selection helpers.
//!
//! Feature tracking: `RECON-LOOP-RESTORATION-SOURCE-SAMPLE`,
//! `RECON-LOOP-RESTORATION-SOURCE-READ`.

use crate::{PlaneId, ReconError, Result};

/// Source frame selected by AV2 § 7.20.2 for a loop-restoration sample.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoopRestorationSource {
    /// Read from `CurrFrame`, before CDEF and CCSO are applied.
    CurrFrame,
    /// Read from `CdefFrame`, after CDEF and CCSO are applied.
    CdefFrame,
}

/// Caller-resolved luma-coordinate bounds for AV2 § 7.20.2 source samples.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LoopRestorationSourceBounds {
    /// Inclusive minimum luma x coordinate available to loop restoration.
    pub luma_start_x: usize,
    /// Inclusive maximum luma x coordinate available to loop restoration.
    pub luma_end_x: usize,
    /// Inclusive minimum luma y coordinate available to loop restoration.
    pub luma_start_y: usize,
    /// Inclusive maximum luma y coordinate available to loop restoration.
    pub luma_end_y: usize,
    /// Inclusive luma y coordinate at the start of the current restoration stripe.
    pub luma_stripe_start_y: usize,
    /// Inclusive luma y coordinate at the end of the current restoration stripe.
    pub luma_stripe_end_y: usize,
    /// AV2 sequence `SubsamplingX` for chroma source-coordinate derivation.
    pub subsampling_x: u8,
    /// AV2 sequence `SubsamplingY` for chroma source-coordinate derivation.
    pub subsampling_y: u8,
}

/// Resolved AV2 § 7.20.2 source sample location.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LoopRestorationSourceSample {
    /// Clipped x coordinate in the selected plane.
    pub x: usize,
    /// Clipped y coordinate in the selected plane.
    pub y: usize,
    /// Frame array the caller must sample.
    pub source: LoopRestorationSource,
}

/// Resolves the AV2 § 7.20.2 loop-restoration source sample.
///
/// # Errors
/// Returns [`ReconError`] when bounds, subsampling, or coordinate ranges are invalid.
pub fn loop_restoration_source_sample(
    plane: PlaneId,
    x: isize,
    y: isize,
    bounds: &LoopRestorationSourceBounds,
) -> Result<LoopRestorationSourceSample> {
    Ok(LoopRestorationPlaneBounds::new(plane, bounds)?.sample(x, y))
}

/// [`LoopRestorationSourceBounds`] validated and shifted into one plane's coordinates.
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
    ///
    /// # Errors
    /// Returns [`ReconError`] when bounds or subsampling are invalid or overflow `isize`.
    pub fn new(plane: PlaneId, bounds: &LoopRestorationSourceBounds) -> Result<Self> {
        validate_source_bounds(bounds)?;
        let (sub_x, sub_y) = match plane {
            PlaneId::Y => (0, 0),
            PlaneId::U | PlaneId::V => (bounds.subsampling_x, bounds.subsampling_y),
        };
        Ok(Self {
            min_x: shifted_bound(bounds.luma_start_x, sub_x, "loop restoration min x")?,
            max_x: shifted_bound(bounds.luma_end_x, sub_x, "loop restoration max x")?,
            min_y: shifted_bound(bounds.luma_start_y, sub_y, "loop restoration min y")?,
            max_y: shifted_bound(bounds.luma_end_y, sub_y, "loop restoration max y")?,
            stripe_start: shifted_bound(
                bounds.luma_stripe_start_y,
                sub_y,
                "loop restoration stripe start y",
            )?,
            stripe_end: shifted_bound(
                bounds.luma_stripe_end_y,
                sub_y,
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

    /// The inclusive range of plane rows `y` that map to `CdefFrame`.
    #[must_use]
    pub fn cdef_rows(&self) -> (isize, isize) {
        (
            self.min_y.max(self.stripe_start),
            self.max_y.min(self.stripe_end),
        )
    }
}

/// Returns `width` samples starting at column `col` of `rows[index]`.
#[expect(clippy::inline_always, reason = "loop restoration inner row fetch")]
#[inline(always)]
pub(crate) fn row_slice<'a, T>(
    rows: &'a [&'a [T]],
    col: usize,
    index: usize,
    width: usize,
) -> Option<&'a [T]> {
    rows.get(index)?.get(col..col.checked_add(width)?)
}

/// Returns whether the first `height` rows each hold at least `width` samples past `col`.
#[inline]
pub(crate) fn rows_cover<T>(rows: &[&[T]], col: usize, height: usize, width: usize) -> bool {
    height == 0
        || (rows.len() >= height
            && rows[..height]
                .iter()
                .all(|row| row.len().saturating_sub(col) >= width))
}

fn validate_source_bounds(bounds: &LoopRestorationSourceBounds) -> Result<()> {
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
    Ok(())
}

fn shifted_bound(value: usize, shift: u8, context: &'static str) -> Result<isize> {
    isize::try_from(value >> usize::from(shift)).map_err(|_| ReconError::ArithmeticOverflow { context })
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
            let got = loop_restoration_source_sample(plane, x, y, &BOUNDS_420).unwrap();
            assert_eq!(got, LoopRestorationSourceSample { x: ex, y: ey, source: src });
        }
        assert_eq!(
            LoopRestorationPlaneBounds::new(PlaneId::Y, &BOUNDS_420).unwrap().cdef_rows(),
            (8, 55)
        );
    }

    #[test]
    fn rejects_invalid_bounds_and_subsampling() {
        let bad_sub = LoopRestorationSourceBounds { subsampling_x: 2, ..BOUNDS_420 };
        assert!(matches!(
            loop_restoration_source_sample(PlaneId::U, 0, 0, &bad_sub),
            Err(ReconError::InvalidParameter { .. })
        ));
        let bad_x = LoopRestorationSourceBounds { luma_start_x: 10, luma_end_x: 5, ..BOUNDS_420 };
        assert!(matches!(
            loop_restoration_source_sample(PlaneId::Y, 0, 0, &bad_x),
            Err(ReconError::InvalidBounds { .. })
        ));
        let bad_stripe = LoopRestorationSourceBounds { luma_stripe_end_y: 70, ..BOUNDS_420 };
        assert!(matches!(
            loop_restoration_source_sample(PlaneId::Y, 0, 0, &bad_stripe),
            Err(ReconError::InvalidBounds { .. })
        ));
    }
}
