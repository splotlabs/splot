// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Tile and block-local decoder state.

use core::ops::Range;
use core::sync::atomic::{AtomicBool, Ordering};

pub mod block_context;

/// Mode-info rows above the current superblock row that [`SbRowWindow`] keeps.
pub const SB_ROW_WINDOW_ABOVE_ROWS: usize = 4;

/// The frame `SbSize` in 4x4 units (§ 5.18.2): intra frames cap 256x256 at 128x128.
#[inline]
pub const fn frame_superblock_h4(
    seq_sb_size: splot_core::headers::sequence::SuperblockSize,
    frame_is_intra: bool,
) -> usize {
    use splot_core::headers::sequence::SuperblockSize as S;
    match (seq_sb_size, frame_is_intra) {
        (S::Block64x64, _) => 16,
        (S::Block128x128, _) | (S::Block256x256, true) => 32,
        (S::Block256x256, false) => 64,
    }
}
#[inline]
pub(crate) const fn superblock_of(mi_row: usize, mi_col: usize, sb_size4: usize) -> (usize, usize) {
    let shift = sb_size4.trailing_zeros();
    (mi_row.wrapping_shr(shift), mi_col.wrapping_shr(shift))
}
#[inline]
pub(crate) const fn same_superblock_row(a: usize, b: usize, sb_h4: usize) -> bool {
    (a ^ b).wrapping_shr(sb_h4.trailing_zeros()) == 0
}
#[inline]
pub(crate) fn local_grid_index(
    row: usize,
    col: usize,
    origin_row: usize,
    origin_col: usize,
    rows: usize,
    cols: usize,
) -> Option<usize> {
    let (row, col) = (row.checked_sub(origin_row)?, col.checked_sub(origin_col)?);
    (row < rows && col < cols)
        .then(|| row.checked_mul(cols)?.checked_add(col))
        .flatten()
}
pub_structs! {
    /// Window of one superblock row and the [`SB_ROW_WINDOW_ABOVE_ROWS`] mode-info rows above it.
    #[derive(Debug, Default)]
    pub struct SbRowWindow {
        rows: usize, sb_h4_log2: u32, windowed: bool, current: Option<usize>, violated: AtomicBool,
    }
    /// The plane rows one [`SbRowWindow::enter`] keeps and clears.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub(crate) struct SbRowSlide { keep: Range<usize>, clear: Range<usize> }
}
/// An access to a row the window has already reused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OutsideSbRowWindow;

impl SbRowSlide {
    #[inline]
    pub(crate) const fn keep_rows(&self) -> usize {
        self.keep.end.saturating_sub(self.keep.start)
    }
    pub(crate) fn apply<T: Copy>(&self, plane: &mut [T], cols: usize, default: T) {
        let keep = self.keep.start * cols..self.keep.end * cols;
        if plane.get(keep.clone()).is_some() {
            plane.copy_within(keep, 0);
        }
        if let Some(clear) = plane.get_mut(self.clear.start * cols..self.clear.end * cols) {
            clear.fill(default);
        }
    }
}
impl Clone for SbRowWindow {
    fn clone(&self) -> Self {
        Self {
            violated: AtomicBool::new(self.violated()),
            ..*self
        }
    }
}
impl PartialEq for SbRowWindow {
    fn eq(&self, other: &Self) -> bool {
        (
            self.rows,
            self.sb_h4_log2,
            self.windowed,
            self.current,
            self.violated(),
        ) == (
            other.rows,
            other.sb_h4_log2,
            other.windowed,
            other.current,
            other.violated(),
        )
    }
}
impl Eq for SbRowWindow {}
impl SbRowWindow {
    /// A superblock height that spans any tile, so no row is ever reused.
    pub const WHOLE_TILE_SB_H4: usize = 1 << (usize::BITS - 2);
    pub(crate) fn new(rows: usize, sb_h4: usize) -> Self {
        let sb_h4 = sb_h4.max(1).next_power_of_two();
        Self {
            rows,
            sb_h4_log2: sb_h4.trailing_zeros(),
            windowed: sb_h4 < Self::WHOLE_TILE_SB_H4 && rows > sb_h4.saturating_mul(2),
            current: None,
            violated: AtomicBool::new(false),
        }
    }
    #[inline]
    pub(crate) const fn sb_h4(&self) -> usize {
        1 << self.sb_h4_log2
    }
    #[inline]
    pub(crate) const fn is_windowed(&self) -> bool {
        self.windowed
    }
    #[inline]
    pub(crate) const fn plane_rows(&self) -> usize {
        if self.windowed {
            (1 << self.sb_h4_log2) + SB_ROW_WINDOW_ABOVE_ROWS
        } else {
            self.rows
        }
    }
    pub(crate) fn enter(&mut self, row: usize) -> Option<SbRowSlide> {
        let sb_row = row >> self.sb_h4_log2;
        let previous = self.current;
        if previous.is_some_and(|current| current >= sb_row) {
            return None;
        }
        self.current = Some(sb_row);
        let sb_h4 = 1 << self.sb_h4_log2;
        match previous {
            Some(_) if !self.windowed => None,
            Some(current) if current + 1 == sb_row => Some(SbRowSlide {
                keep: sb_h4..sb_h4 + SB_ROW_WINDOW_ABOVE_ROWS,
                clear: SB_ROW_WINDOW_ABOVE_ROWS..self.plane_rows(),
            }),
            Some(_) => Some(SbRowSlide {
                keep: 0..0,
                clear: 0..self.plane_rows(),
            }),
            None => None,
        }
    }
    #[inline]
    pub(crate) fn checked_plane_row(
        &self,
        row: usize,
    ) -> Result<Option<usize>, OutsideSbRowWindow> {
        let Some(current) = self.current else {
            return Ok(None);
        };
        if row >= self.rows || (row >> self.sb_h4_log2) > current {
            return Ok(None);
        }
        if !self.windowed {
            return Ok(Some(row));
        }
        (row + SB_ROW_WINDOW_ABOVE_ROWS)
            .checked_sub(current << self.sb_h4_log2)
            .map(Some)
            .ok_or(OutsideSbRowWindow)
    }
    #[inline]
    pub(crate) fn readable_rows(&self) -> (usize, usize, usize) {
        let Some(current) = self.current else {
            return (0, 0, 0);
        };
        let top = current << self.sb_h4_log2;
        let hi = self.rows.min(top.saturating_add(1 << self.sb_h4_log2));
        if !self.windowed {
            return (0, hi, 0);
        }
        (
            top.saturating_sub(SB_ROW_WINDOW_ABOVE_ROWS),
            hi,
            SB_ROW_WINDOW_ABOVE_ROWS.wrapping_sub(top),
        )
    }
    #[inline]
    pub(crate) fn plane_row(&self, row: usize) -> Option<usize> {
        self.checked_plane_row(row)
            .unwrap_or_else(|OutsideSbRowWindow| {
                self.violated.store(true, Ordering::Relaxed);
                None
            })
    }
    #[inline]
    pub(crate) fn violated(&self) -> bool {
        self.violated.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    pub use super::{OutsideSbRowWindow, SbRowWindow};

    #[test]
    fn a_row_the_window_reused_is_an_error_not_an_absent_cell() {
        let mut window = SbRowWindow::new(24, 8);
        assert_eq!(window.plane_rows(), 12);
        assert_eq!(window.checked_plane_row(0), Ok(None));
        assert_eq!(window.enter(0), None);
        assert_eq!(window.checked_plane_row(7), Ok(Some(11)));
        let mut plane: Vec<usize> = (0..12).collect();
        if let Some(slide) = window.enter(8) {
            slide.apply(&mut plane, 1, 0);
        }
        assert_eq!(plane, [8, 9, 10, 11, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(window.checked_plane_row(4), Ok(Some(0)));
        assert_eq!(window.checked_plane_row(9), Ok(Some(5)));
        assert_eq!(window.checked_plane_row(16), Ok(None));
        assert_eq!(window.checked_plane_row(3), Err(OutsideSbRowWindow));
        assert!(!window.violated());
        assert_eq!(window.plane_row(3), None);
        assert!(window.violated());
        if let Some(jump) = window.enter(23) {
            jump.apply(&mut plane, 1, 0);
        }
        assert_eq!(plane, [0; 12]);
    }
}
