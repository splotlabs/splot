// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.20 loop-restoration source-sample coordinate and frame-selection helpers.
#![allow(clippy::missing_errors_doc, reason = "contexts named at return sites")]

use crate::error::{bounds_err, ovf};
use crate::{PlaneId, ReconError, Result};

/// Source frame selected by AV2 § 7.20.2 for a loop-restoration sample.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoopRestorationSource {
    /// Input from the current frame (outside the CDEF stripe).
    CurrFrame,
    /// Input from the CDEF-filtered frame (inside the stripe).
    CdefFrame,
}

macro_rules! pub_struct {
    ($doc:literal struct $name:ident { $($f:ident: $t:ty => $fd:literal),+ $(,)? }) => {
        #[doc = $doc]
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub struct $name { $(#[doc = $fd] pub $f: $t),+ }
    };
}
pub_struct!("Caller-resolved luma-coordinate bounds for AV2 § 7.20.2 source samples." struct LoopRestorationSourceBounds {
    luma_start_x: usize => "First luma column.", luma_end_x: usize => "Last luma column (inclusive).",
    luma_start_y: usize => "First luma row.", luma_end_y: usize => "Last luma row (inclusive).",
    luma_stripe_start_y: usize => "First CDEF stripe row.", luma_stripe_end_y: usize => "Last CDEF stripe row (inclusive).",
    subsampling_x: u8 => "Horizontal chroma subsampling shift (0 or 1).", subsampling_y: u8 => "Vertical chroma subsampling shift (0 or 1).",
});
pub_struct!("Resolved AV2 § 7.20.2 source sample location." struct LoopRestorationSourceSample {
    x: usize => "Resolved sample x.", y: usize => "Resolved sample y.", source: LoopRestorationSource => "Source frame.",
});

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
    crate::pub_getters! {
        "Resolves `bounds` for `plane`."
        fn new(plane: PlaneId, b: &LoopRestorationSourceBounds) -> Result<Self> => {
            if b.subsampling_x > 1 || b.subsampling_y > 1 { return Err(ReconError::InvalidParameter { context: "loop restoration source subsampling" }); }
            if b.luma_start_x > b.luma_end_x || b.luma_start_y > b.luma_end_y || b.luma_stripe_start_y > b.luma_stripe_end_y || b.luma_stripe_start_y < b.luma_start_y || b.luma_stripe_end_y > b.luma_end_y { return Err(bounds_err("loop restoration source luma bounds")); }
            let (sx, sy) = match plane { PlaneId::Y => (0, 0), PlaneId::U | PlaneId::V => (b.subsampling_x, b.subsampling_y) };
            let sh = |val: usize, sub: u8, ctx| isize::try_from(val >> usize::from(sub)).map_err(|_| ovf(ctx));
            Ok(Self { min_x: sh(b.luma_start_x, sx, "loop restoration min x")?, max_x: sh(b.luma_end_x, sx, "loop restoration max x")?, min_y: sh(b.luma_start_y, sy, "loop restoration min y")?, max_y: sh(b.luma_end_y, sy, "loop restoration max y")?, stripe_start: sh(b.luma_stripe_start_y, sy, "loop restoration stripe start y")?, stripe_end: sh(b.luma_stripe_end_y, sy, "loop restoration stripe end y")? })
        };
        "Resolves the § 7.20.2 source sample for plane coordinates `(x, y)`."
        #[must_use] fn sample(&self, x: isize, y: isize) -> LoopRestorationSourceSample => {
            let (cx, cy) = (x.clamp(self.min_x, self.max_x), y.clamp(self.min_y, self.max_y));
            let (cy, source) = if cy < self.stripe_start { (cy.max(self.stripe_start.saturating_sub(2)), LoopRestorationSource::CurrFrame) } else if cy > self.stripe_end { (cy.min(self.stripe_end.saturating_add(2)), LoopRestorationSource::CurrFrame) } else { (cy, LoopRestorationSource::CdefFrame) };
            LoopRestorationSourceSample { x: cx as usize, y: cy as usize, source }
        };
        "Inclusive range of plane rows `y` that map to `CdefFrame`."
        #[must_use] fn cdef_rows(&self) -> (isize, isize) => (self.min_y.max(self.stripe_start), self.max_y.min(self.stripe_end));
    }
}

#[expect(clippy::inline_always)]
#[inline(always)]
pub(crate) fn row_slice<'a, T>(
    rows: &'a [&'a [T]],
    col: usize,
    idx: usize,
    wid: usize,
) -> Option<&'a [T]> {
    rows.get(idx)?.get(col..col.checked_add(wid)?)
}
#[derive(Clone, Copy)]
pub(crate) enum SampleRows<'a> {
    U8(&'a [&'a [u8]]),
    U16(&'a [&'a [u16]]),
}

fn collect_rows<'a, T, S, R>(
    rows: &'a [&'a [T]],
    cast: fn(&'a [T]) -> Option<&'a [S]>,
    f: impl FnOnce(&[&'a [S]]) -> R,
) -> Option<R> {
    const STACK: usize = 272;
    if rows.len() <= STACK {
        let mut buf: [&[S]; STACK] = [&[]; STACK];
        for (dst, &src) in buf.iter_mut().zip(rows) {
            *dst = cast(src)?;
        }
        return Some(f(&buf[..rows.len()]));
    }
    let buf: Vec<&[S]> = rows.iter().map(|&r| cast(r)).collect::<Option<_>>()?;
    Some(f(&buf))
}

pub(crate) fn with_sample_rows<T: crate::ReconSample, R>(
    rows: &[&[T]],
    f: impl FnOnce(SampleRows<'_>) -> R,
) -> Option<R> {
    if T::u8_slice(&[]).is_some() {
        collect_rows(rows, T::u8_slice, |r| f(SampleRows::U8(r)))
    } else {
        collect_rows(rows, T::u16_slice, |r| f(SampleRows::U16(r)))
    }
}

#[inline]
pub(crate) fn rows_cover<T>(rows: &[&[T]], col: usize, hgt: usize, wid: usize) -> bool {
    hgt == 0
        || (rows.len() >= hgt
            && rows[..hgt]
                .iter()
                .all(|r| r.len().saturating_sub(col) >= wid))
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
    fn resolves_luma_and_chroma_and_rejects_invalid_bounds() {
        for (plane, x, y, ex, ey, src) in [
            (PlaneId::Y, -5, 10, 0, 10, LoopRestorationSource::CdefFrame),
            (PlaneId::Y, 99, 7, 31, 7, LoopRestorationSource::CurrFrame),
            (PlaneId::Y, 5, 2, 5, 6, LoopRestorationSource::CurrFrame),
            (PlaneId::Y, 5, 62, 5, 57, LoopRestorationSource::CurrFrame),
            (PlaneId::U, -2, 4, 0, 4, LoopRestorationSource::CdefFrame),
            (PlaneId::V, 20, 0, 15, 2, LoopRestorationSource::CurrFrame),
            (PlaneId::U, 10, 31, 10, 29, LoopRestorationSource::CurrFrame),
        ] {
            assert_eq!(
                LoopRestorationPlaneBounds::new(plane, &BOUNDS_420)
                    .unwrap()
                    .sample(x, y),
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
        assert!(matches!(
            LoopRestorationPlaneBounds::new(
                PlaneId::U,
                &LoopRestorationSourceBounds {
                    subsampling_x: 2,
                    ..BOUNDS_420
                }
            ),
            Err(ReconError::InvalidParameter { .. })
        ));
        assert!(matches!(
            LoopRestorationPlaneBounds::new(
                PlaneId::Y,
                &LoopRestorationSourceBounds {
                    luma_start_x: 10,
                    luma_end_x: 5,
                    ..BOUNDS_420
                }
            ),
            Err(ReconError::InvalidBounds { .. })
        ));
        assert!(matches!(
            LoopRestorationPlaneBounds::new(
                PlaneId::Y,
                &LoopRestorationSourceBounds {
                    luma_stripe_end_y: 70,
                    ..BOUNDS_420
                }
            ),
            Err(ReconError::InvalidBounds { .. })
        ));
    }
}
