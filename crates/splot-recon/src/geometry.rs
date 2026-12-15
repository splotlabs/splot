// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Geometry primitives for decoded output planes.
#![allow(clippy::missing_errors_doc, reason = "contexts named at return sites")]

use crate::{ReconError, Result};

const fn check_dims(
    w: usize,
    h: usize,
    wf: &'static str,
    hf: &'static str,
) -> Result<(usize, usize)> {
    if w == 0 {
        Err(ReconError::ZeroDimension { field: wf })
    } else if h == 0 {
        Err(ReconError::ZeroDimension { field: hf })
    } else {
        Ok((w, h))
    }
}

/// Positive two-dimensional plane size in samples.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct PlaneSize {
    width: usize,
    height: usize,
}
impl PlaneSize {
    pub(crate) const EMPTY: Self = Self::new_unchecked(0, 0);
    #[inline]
    pub(crate) const fn new_unchecked(width: usize, height: usize) -> Self {
        Self { width, height }
    }
    crate::pub_getters! {
        "Creates a positive plane size." const fn new(w: usize, h: usize) -> Result<Self> => match check_dims(w, h, "plane width", "plane height") { Ok((width, height)) => Ok(Self { width, height }), Err(e) => Err(e) };
        "Returns width in samples." const fn width(self) -> usize => self.width;
        "Returns height in samples." const fn height(self) -> usize => self.height;
    }
}

/// Positive visible rectangle within a plane storage rectangle.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct PlaneRect {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
}
impl PlaneRect {
    pub(crate) const EMPTY: Self = Self::new_unchecked(0, 0, 0, 0);
    #[inline]
    pub(crate) const fn new_unchecked(x: usize, y: usize, width: usize, height: usize) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
    crate::pub_getters! {
        "Creates a positive visible rectangle." const fn new(x: usize, y: usize, wid: usize, hgt: usize) -> Result<Self> => match check_dims(wid, hgt, "visible width", "visible height") { Ok((width, height)) => Ok(Self { x, y, width, height }), Err(err) => Err(err) };
        "Returns the x origin in samples." const fn x(self) -> usize => self.x;
        "Returns the y origin in samples." const fn y(self) -> usize => self.y;
        "Returns the visible width in samples." const fn width(self) -> usize => self.width;
        "Returns the visible height in samples." const fn height(self) -> usize => self.height;
        "Returns the visible rectangle size." const fn size(self) -> PlaneSize => PlaneSize::new_unchecked(self.width, self.height);
        "Returns whether this rectangle is fully inside `storage`." fn is_within(self, s: PlaneSize) -> bool => self.x.checked_add(self.width).is_some_and(|r| r <= s.width()) && self.y.checked_add(self.height).is_some_and(|b| b <= s.height());
        "Validates that this rectangle is fully inside `storage`." fn ensure_within(self, s: PlaneSize) -> Result<()> => if self.is_within(s) { Ok(()) } else { Err(ReconError::VisibleRectOutOfBounds { storage: s.into(), rect: self.into() }) };
    }
}

/// Repository-owned zero-based decoded output emission index.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct OutputIndex(u64);
impl OutputIndex {
    crate::pub_getters! {
        "Creates an output emission index." const fn new(index: u64) -> Self => Self(index);
        "Returns the zero-based output emission index." const fn get(self) -> u64 => self.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_rects_and_output_index_validate() {
        assert!(matches!(
            PlaneSize::new(0, 1),
            Err(ReconError::ZeroDimension {
                field: "plane width"
            })
        ));
        assert!(matches!(
            PlaneSize::new(1, 0),
            Err(ReconError::ZeroDimension {
                field: "plane height"
            })
        ));
        assert!(matches!(
            PlaneRect::new(0, 0, 0, 1),
            Err(ReconError::ZeroDimension {
                field: "visible width"
            })
        ));
        assert!(matches!(
            PlaneRect::new(0, 0, 1, 0),
            Err(ReconError::ZeroDimension {
                field: "visible height"
            })
        ));
        let st = PlaneSize::new(4, 3).unwrap();
        assert!(PlaneRect::new(1, 1, 3, 2).unwrap().is_within(st));
        assert!(matches!(
            PlaneRect::new(2, 1, 3, 2).unwrap().ensure_within(st),
            Err(ReconError::VisibleRectOutOfBounds { .. })
        ));
        assert!(matches!(
            PlaneRect::new(usize::MAX, 0, 1, 1)
                .unwrap()
                .ensure_within(st),
            Err(ReconError::VisibleRectOutOfBounds { .. })
        ));
        assert_eq!(
            (OutputIndex::new(0).get(), OutputIndex::new(17).get()),
            (0, 17)
        );
    }
}
