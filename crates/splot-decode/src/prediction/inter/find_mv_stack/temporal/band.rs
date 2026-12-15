// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! One full-width source superblock row of an AV2 § 7.9 motion field.

use std::ops::Range;
use std::sync::Arc;

use super::{
    MotionFieldLayout, StoredTemporalCell, TemporalMotionBlock, TemporalMotionCell,
    TemporalMotionField, TemporalMotionFieldMetadata, TemporalMotionRows, record_motion_cells,
};

pub_structs! {
    /// One full-width source superblock row of temporal motion.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct TemporalMotionBand {
        pub(super) layout: MotionFieldLayout, pub(super) metadata: TemporalMotionFieldMetadata,
        pub(super) row_base8: usize, pub(super) cells: BandCells,
    }
}

#[derive(Clone)]
pub(super) enum BandCells {
    Owned(Vec<StoredTemporalCell>),
    Published(Arc<Vec<StoredTemporalCell>>),
    Shared(Arc<TemporalMotionField>, Range<usize>),
}

impl BandCells {
    fms_fns! {
        pub(super) fn cells(&self) -> &[StoredTemporalCell] => match self {
            Self::Owned(c) => c,
            Self::Published(c) => c,
            Self::Shared(f, r) => f.contiguous_cells().get(r.clone()).unwrap_or_default(),
        };
        fn owned_mut(&mut self) -> Option<&mut Vec<StoredTemporalCell>> => match self {
            Self::Owned(c) => Some(c),
            Self::Published(c) => Arc::get_mut(c),
            Self::Shared(_, _) => None,
        };
    }
}

impl core::fmt::Debug for BandCells {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.cells().fmt(f)
    }
}
impl PartialEq for BandCells {
    fn eq(&self, other: &Self) -> bool {
        self.cells() == other.cells()
    }
}
impl Eq for BandCells {}

impl TemporalMotionBand {
    #[cfg(test)]
    pub(crate) fn storage_ptr(&self) -> *const () {
        self.cells.cells().as_ptr().cast()
    }

    fms_fns! {
        pub(crate) fn is_field_view(&self) -> bool => matches!(self.cells, BandCells::Shared(_, _));
        pub(crate) fn is_exclusive(&mut self) -> bool => self.cells.owned_mut().is_some();

        pub(crate) fn reset(&mut self, layout: MotionFieldLayout, metadata: &TemporalMotionFieldMetadata, index: usize) -> crate::Result<()> => {
            let err = || crate::DecodeHeaderStateError::InvalidInterTemporalMotionState;
            let cells = self.cells.owned_mut().ok_or_else(err)?;
            let count = layout.width8().checked_mul(layout.rows8(index).len()).ok_or_else(err)?;
            cells.clear();
            cells.try_reserve_exact(count).map_err(|_| splot_recon::ReconError::WorkspaceAllocationFailed { plane: splot_recon::PlaneId::Y, context: "inter reference motion band" })?;
            cells.resize(count, TemporalMotionCell::STORED_EMPTY);
            (self.layout, self.metadata, self.row_base8) = (layout, metadata.clone(), layout.rows8(index).start);
            Ok(())
        };

        pub(crate) fn vacant(layout: MotionFieldLayout, metadata: &TemporalMotionFieldMetadata) -> Self => Self {
            layout, metadata: metadata.clone(), row_base8: 0, cells: BandCells::Owned(Vec::new()),
        };

        pub(crate) fn into_shared(mut self) -> Self => {
            if let BandCells::Owned(c) = &mut self.cells { self.cells = BandCells::Published(Arc::new(core::mem::take(c))); }
            self
        };

        pub(crate) fn row_end8(&self) -> usize => self.row_base8.saturating_add(self.cells.cells().len().div_ceil(self.layout.width8.max(1))).min(self.layout.height8);

        #[inline(always)]
        pub(super) fn row(&self, y8: usize) -> Option<&[StoredTemporalCell]> => {
            let start = y8.checked_sub(self.row_base8)?.checked_mul(self.layout.width8)?;
            self.cells.cells().get(start..start.checked_add(self.layout.width8)?)
        };

        #[inline(always)]
        pub(crate) fn record_blocks(&mut self, blocks: &[TemporalMotionBlock]) -> crate::Result<()> => {
            if blocks.is_empty() { return Ok(()); }
            let (rb, re, w8) = (self.row_base8, self.row_end8(), self.layout.width8);
            let cells = self.cells.owned_mut().ok_or(crate::DecodeHeaderStateError::InvalidInterTemporalMotionState)?;
            record_motion_cells(cells, w8, rb..re, &self.metadata.ref_order_hints, blocks);
            Ok(())
        };
    }
}

impl TemporalMotionRows for TemporalMotionBand {
    fn dimensions8(&self) -> (usize, usize) {
        (self.layout.width8(), self.layout.height8())
    }
    fn row(&self, y8: usize) -> Option<&[StoredTemporalCell]> {
        TemporalMotionBand::row(self, y8)
    }
}
