// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Decode-side coefficient scan traversal helpers.
//!
//! Feature tracking: `DECODE-COEFF-SCAN-WALK`.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CoeffScanEntry {
    scan_index: u16,
    pos: u16,
    row: u8,
    col: u8,
}

impl CoeffScanEntry {
    pub(crate) const fn new(scan_index: usize, pos: usize, row: usize, col: usize) -> Self {
        Self {
            scan_index: scan_index as u16,
            pos: pos as u16,
            row: row as u8,
            col: col as u8,
        }
    }

    #[must_use]
    pub(crate) const fn scan_index(self) -> usize {
        self.scan_index as usize
    }

    #[must_use]
    pub(crate) const fn pos(self) -> usize {
        self.pos as usize
    }

    #[must_use]
    pub(crate) const fn row(self) -> usize {
        self.row as usize
    }

    #[must_use]
    pub(crate) const fn col(self) -> usize {
        self.col as usize
    }
}
