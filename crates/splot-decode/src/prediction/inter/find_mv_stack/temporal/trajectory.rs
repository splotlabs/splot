// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_recon::math::round2_signed_i32;

use super::{MotionVector, REFMVS_LIMIT, project_no_constraint};
#[cfg(test)]
use super::{allocate_temporal_grid, temporal_grid_index};

type Position = (usize, usize);
type PhasePositions = [u32; 3];

const MAX_TRAJECTORY_REFERENCES: usize = 7;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(C, align(4))]
pub(super) struct PackedTrajectoryMv {
    row: i16,
    col: i16,
}

impl Default for PackedTrajectoryMv {
    fn default() -> Self {
        Self::INVALID
    }
}

impl PackedTrajectoryMv {
    const INVALID: Self = Self {
        row: i16::MIN,
        col: 0,
    };

    fn new(mv: MotionVector) -> Self {
        let mv = clamp_mv(mv);
        Self {
            row: mv.row as i16,
            col: mv.col as i16,
        }
    }

    fn unpack(self) -> Option<MotionVector> {
        (self.row != Self::INVALID.row).then_some(MotionVector {
            row: i32::from(self.row),
            col: i32::from(self.col),
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(align(16))]
pub(super) enum TrajectoryPositions {
    Single {
        epoch: u8,
        phase: u8,
        index: u32,
    },
    Multiple {
        epoch: u8,
        mask: u8,
        phases: PhasePositions,
    },
}

impl TrajectoryPositions {
    const EMPTY: Self = Self::Single {
        epoch: 0,
        phase: 0,
        index: 0,
    };

    #[cold]
    fn insert(&mut self, epoch: u8, phase: usize, index: u32) {
        if let Self::Single {
            phase: old,
            index: previous,
            ..
        } = *self
        {
            let mut phases = [0; 3];
            phases[old as usize] = previous;
            *self = Self::Multiple {
                epoch,
                mask: 1 << old,
                phases,
            };
        }
        if let Self::Multiple { mask, phases, .. } = self {
            phases[phase] = index;
            *mask |= 1 << phase;
        }
    }

    fn epoch(&self) -> u8 {
        match *self {
            Self::Single { epoch, .. } | Self::Multiple { epoch, .. } => epoch,
        }
    }

    #[cfg(test)]
    pub(super) fn phase_positions(self, epoch: u8, width: usize) -> [Option<Position>; 3] {
        core::array::from_fn(|i| {
            if self.epoch() != epoch {
                return None;
            }
            let index = match self {
                Self::Single { phase, index, .. } if i == phase as usize => index,
                Self::Multiple { mask, phases, .. } if mask & (1 << i) != 0 => phases[i],
                _ => return None,
            } as usize;
            Some((index / width, index % width))
        })
    }
}

#[cfg(test)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct TrajectoryMotionField {
    width8: usize,
    height8: usize,
    pub(super) cells: Vec<PackedTrajectoryMv>,
}

#[cfg(test)]
impl TrajectoryMotionField {
    pub(super) fn new(mi_rows: usize, mi_cols: usize) -> Option<Self> {
        let (width8, height8, cells) =
            allocate_temporal_grid(mi_rows, mi_cols, PackedTrajectoryMv::INVALID, None)?;
        Some(Self {
            width8,
            height8,
            cells,
        })
    }

    #[cfg(test)]
    pub(super) fn cell(&self, y8: usize, x8: usize) -> Option<MotionVector> {
        let index = temporal_grid_index(self.width8, self.height8, y8, x8)?;
        self.cells
            .get(index)
            .copied()
            .and_then(PackedTrajectoryMv::unpack)
    }

    #[cfg(test)]
    pub(super) fn set(&mut self, y8: usize, x8: usize, mv: MotionVector) {
        if let Some(index) = temporal_grid_index(self.width8, self.height8, y8, x8)
            && let Some(cell) = self.cells.get_mut(index)
        {
            *cell = PackedTrajectoryMv::new(mv);
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct TrajectoryState {
    pub(super) cells: Vec<PackedTrajectoryMv>,
    pub(super) reference_count: usize,
    pub(super) scratch: OwnedTrajectoryScratch,
    step: usize,
    unit_size8: usize,
    width8: usize,
    height8: usize,
}

impl TrajectoryState {
    pub(super) fn new(
        mi_dimensions: (usize, usize),
        reference_count: usize,
        step: usize,
        unit_size8: usize,
    ) -> Option<Self> {
        let mut state = Self {
            cells: Vec::new(),
            reference_count,
            scratch: OwnedTrajectoryScratch::default(),
            step,
            unit_size8,
            width8: 0,
            height8: 0,
        };
        state.reset(mi_dimensions, reference_count, step, unit_size8)?;
        Some(state)
    }

    #[cfg(test)]
    pub(super) fn set_trajectory_cell(
        &mut self,
        reference: usize,
        y8: usize,
        x8: usize,
        mv: MotionVector,
    ) {
        if reference >= self.reference_count {
            return;
        }
        if let Some(index) = temporal_grid_index(self.width8, self.height8, y8, x8)
            && let Some(slot) = self.cells.get_mut(index * self.reference_count + reference)
        {
            *slot = PackedTrajectoryMv::new(mv);
        }
    }

    #[inline]
    pub(super) fn trajectory_cell(
        &self,
        reference: usize,
        y8: usize,
        x8: usize,
    ) -> Option<MotionVector> {
        if reference >= self.reference_count {
            return None;
        }
        self.rows().cell(&self.cells, reference, y8, x8)
    }

    fn rows(&self) -> GridRows {
        GridRows {
            width8: self.width8,
            row_base: 0,
            row_end: self.height8,
            reference_count: self.reference_count,
            step: self.step,
            unit_size8: self.unit_size8,
        }
    }

    pub(super) fn reset(
        &mut self,
        mi_dimensions: (usize, usize),
        reference_count: usize,
        step: usize,
        unit_size8: usize,
    ) -> Option<()> {
        let width8 = mi_dimensions.1.div_ceil(2);
        let height8 = mi_dimensions.0.div_ceil(2);
        let cell_count = width8.checked_mul(height8)?;
        let total = cell_count.checked_mul(reference_count)?;
        self.reference_count = reference_count;
        self.cells.clear();
        self.cells.resize(total, PackedTrajectoryMv::INVALID);
        self.step = step.clamp(1, 2);
        self.unit_size8 = unit_size8.max(1);
        (self.width8, self.height8) = (width8, height8);
        Some(())
    }

    #[cfg(test)]
    pub(super) fn from_fields(fields: &[TrajectoryMotionField]) -> Self {
        let (width8, height8) = fields
            .first()
            .map_or((0, 0), |field| (field.width8, field.height8));
        let reference_count = fields.len();
        let cell_count = fields.first().map_or(0, |field| field.cells.len());
        let mut cells = vec![PackedTrajectoryMv::INVALID; cell_count * reference_count];
        for (reference, field) in fields.iter().enumerate() {
            for (index, &cell) in field.cells.iter().enumerate() {
                cells[index * reference_count + reference] = cell;
            }
        }
        Self {
            cells,
            reference_count,
            scratch: OwnedTrajectoryScratch::default(),
            step: 1,
            unit_size8: 1,
            width8,
            height8,
        }
    }

    #[cfg(test)]
    pub(super) fn into_fields(self) -> Vec<TrajectoryMotionField> {
        (0..self.reference_count)
            .map(|reference| TrajectoryMotionField {
                width8: self.width8,
                height8: self.height8,
                cells: self
                    .cells
                    .iter()
                    .skip(reference)
                    .step_by(self.reference_count)
                    .copied()
                    .collect(),
            })
            .collect()
    }

    pub(super) fn grids(
        &mut self,
        band_rows: usize,
    ) -> Option<(TrajectoryGrids<'_>, &mut OwnedTrajectoryScratch)> {
        let total = self.width8.checked_mul(self.height8)?;
        if band_rows == 0
            || self.reference_count > MAX_TRAJECTORY_REFERENCES
            || self.cells.len() != total.checked_mul(self.reference_count)?
        {
            return None;
        }
        let stride = band_rows.checked_mul(self.width8)?;
        let grids = TrajectoryGrids {
            fields: self
                .cells
                .chunks_mut(stride.checked_mul(self.reference_count)?.max(1)),
            reference_count: self.reference_count,
            band_rows,
            next_row: 0,
            step: self.step,
            unit_size8: self.unit_size8,
            width8: self.width8,
            height8: self.height8,
        };
        Some((grids, &mut self.scratch))
    }

    #[cfg(test)]
    pub(super) fn whole_band(&mut self) -> Option<TrajectoryBand<'_>> {
        let cells = self.width8.checked_mul(self.height8)?;
        let reference_count = self.reference_count;
        let height8 = self.height8;
        let fresh = self.scratch.epoch == 0;
        let (mut grids, scratch) = self.grids(height8)?;
        if fresh {
            scratch.reset(cells, reference_count)?;
        }
        let fields = grids.fields.next().unwrap_or_default();
        grids.band(fields, scratch, 0, cells)
    }
}

pub(super) struct TrajectoryBand<'a> {
    fields: &'a mut [PackedTrajectoryMv],
    reference_count: usize,
    positions: &'a mut [TrajectoryPositions],
    cells: usize,
    epoch: u8,
    row_base: usize,
    step: usize,
    step_mask: usize,
    unit_size8: usize,
    unit_mask: usize,
    unit_shift: u32,
    width8: usize,
    height8: usize,
}

pub(super) struct TrajectoryGrids<'a> {
    fields: core::slice::ChunksMut<'a, PackedTrajectoryMv>,
    reference_count: usize,
    band_rows: usize,
    next_row: usize,
    step: usize,
    unit_size8: usize,
    width8: usize,
    height8: usize,
}

impl<'a> TrajectoryGrids<'a> {
    pub(super) fn next_band<'s>(
        &mut self,
        scratch: &'s mut OwnedTrajectoryScratch,
    ) -> Option<TrajectoryBand<'s>>
    where
        'a: 's,
    {
        let row_base = self.next_row;
        let rows = self.band_rows.min(self.height8.checked_sub(row_base)?);
        self.next_row = row_base.checked_add(self.band_rows)?;
        let cells = rows.checked_mul(self.width8)?;
        scratch.reset(cells, self.reference_count)?;
        let fields = self.fields.next().unwrap_or_default();
        self.band(fields, scratch, row_base, cells)
    }

    fn band<'s>(
        &self,
        fields: &'s mut [PackedTrajectoryMv],
        scratch: &'s mut OwnedTrajectoryScratch,
        row_base: usize,
        cells: usize,
    ) -> Option<TrajectoryBand<'s>> {
        let total = cells.checked_mul(self.reference_count)?;
        let positions = scratch.positions.get_mut(..total)?;
        Some(TrajectoryBand {
            fields,
            reference_count: self.reference_count,
            positions,
            cells,
            epoch: scratch.epoch,
            row_base,
            step: self.step,
            step_mask: self.step - 1,
            unit_size8: self.unit_size8,
            unit_mask: self.unit_size8 - 1,
            unit_shift: self.unit_size8.trailing_zeros(),
            width8: self.width8,
            height8: self.height8,
        })
    }
}

pub(super) struct OwnedTrajectoryBand<'s> {
    fields: Vec<PackedTrajectoryMv>,
    scratch: &'s mut OwnedTrajectoryScratch,
    cells_per_reference: usize,
    reference_count: usize,
    row_base: usize,
    step: usize,
    unit_size8: usize,
    width8: usize,
    height8: usize,
    row_count: usize,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct OwnedTrajectoryScratch {
    pub(super) positions: Vec<TrajectoryPositions>,
    pub(super) epoch: u8,
}

impl OwnedTrajectoryScratch {
    pub(crate) fn capacity_bytes(&self) -> usize {
        self.positions
            .capacity()
            .saturating_mul(core::mem::size_of::<TrajectoryPositions>())
    }

    pub(super) fn reset(&mut self, cells: usize, reference_count: usize) -> Option<()> {
        let total = cells.checked_mul(reference_count)?;
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.positions.fill(TrajectoryPositions::EMPTY);
            self.epoch = 1;
        }
        if total > self.positions.len() {
            self.positions
                .try_reserve_exact(total - self.positions.len())
                .ok()?;
            self.positions.resize(total, TrajectoryPositions::EMPTY);
        }
        Some(())
    }
}

#[derive(Debug)]
pub struct OwnedTrajectoryFields {
    cells: Vec<PackedTrajectoryMv>,
    rows: GridRows,
}

impl OwnedTrajectoryFields {
    pub(crate) fn capacity_bytes(&self) -> usize {
        self.cells
            .capacity()
            .saturating_mul(core::mem::size_of::<PackedTrajectoryMv>())
    }

    pub(crate) fn clear(&mut self) {
        self.cells.clear();
        self.rows.reference_count = 0;
    }

    #[cfg(test)]
    pub(super) fn cells_ptr(&self) -> *const PackedTrajectoryMv {
        self.cells.as_ptr()
    }

    #[inline]
    pub(super) fn cell(&self, reference: usize, y8: usize, x8: usize) -> Option<MotionVector> {
        self.rows.cell(&self.cells, reference, y8, x8)
    }
}

#[derive(Clone, Copy, Debug)]
struct GridRows {
    width8: usize,
    row_base: usize,
    row_end: usize,
    reference_count: usize,
    step: usize,
    unit_size8: usize,
}

impl GridRows {
    fn stored(
        self,
        cells: &[PackedTrajectoryMv],
        reference: usize,
        y8: usize,
        x8: usize,
    ) -> Option<MotionVector> {
        if reference >= self.reference_count || x8 >= self.width8 || y8 >= self.row_end {
            return None;
        }
        let row = y8.checked_sub(self.row_base)?;
        cells
            .get((row * self.width8 + x8) * self.reference_count + reference)
            .copied()
            .and_then(PackedTrajectoryMv::unpack)
    }

    fn same_unit(self, a: usize, b: usize) -> bool {
        let unit = self.unit_size8;
        debug_assert!(unit.is_power_of_two());
        let shift = unit.trailing_zeros();
        (a >> shift) == (b >> shift)
    }

    fn cell(
        self,
        cells: &[PackedTrajectoryMv],
        reference: usize,
        y8: usize,
        x8: usize,
    ) -> Option<MotionVector> {
        let dy = y8.checked_sub(self.row_base)? & 1;
        let dx = x8 & 1;
        if self.step != 2 || dy | dx == 0 {
            return self.stored(cells, reference, y8, x8);
        }
        if y8 >= self.row_end || x8 >= self.width8 {
            return None;
        }
        let (y8, x8) = (y8 - dy, x8 - dx);
        let mut sum = self.stored(cells, reference, y8, x8)?;
        let mut count = 1;
        for (source_y, source_x, enabled) in [
            (y8, x8 + 2, dx > 0),
            (y8 + 2, x8, dy > 0),
            (y8 + 2, x8 + 2, dy & dx > 0),
        ] {
            if enabled
                && self.same_unit(source_y, y8)
                && self.same_unit(source_x, x8)
                && let Some(mv) = self.stored(cells, reference, source_y, source_x)
            {
                sum = add_mv(sum, mv);
                count += 1;
            }
        }
        PackedTrajectoryMv::new(MotionVector {
            row: average(sum.row, count),
            col: average(sum.col, count),
        })
        .unpack()
    }
}

impl<'s> OwnedTrajectoryBand<'s> {
    #[expect(clippy::too_many_arguments)]
    pub(super) fn new(
        width8: usize,
        height8: usize,
        row_base: usize,
        row_count: usize,
        reference_count: usize,
        step: usize,
        unit_size8: usize,
        fields: Option<OwnedTrajectoryFields>,
        scratch: &'s mut OwnedTrajectoryScratch,
    ) -> crate::Result<Self> {
        if reference_count > MAX_TRAJECTORY_REFERENCES {
            return Err(crate::DecodeHeaderStateError::InvalidInterTemporalMotionState.into());
        }
        let cell_count = width8
            .checked_mul(row_count)
            .ok_or(crate::DecodeHeaderStateError::InvalidInterTemporalMotionState)?;
        let total_cells = cell_count
            .checked_mul(reference_count)
            .ok_or(crate::DecodeHeaderStateError::InvalidInterTemporalMotionState)?;
        let allocation = || {
            crate::DecodeError::from(splot_recon::ReconError::WorkspaceAllocationFailed {
                plane: splot_recon::PlaneId::Y,
                context: "inter temporal trajectory band",
            })
        };
        let mut fields = fields
            .map(|mut fields| core::mem::take(&mut fields.cells))
            .unwrap_or_default();
        fields.clear();
        fields
            .try_reserve_exact(total_cells)
            .map_err(|_| allocation())?;
        fields.resize(total_cells, PackedTrajectoryMv::INVALID);
        scratch
            .reset(cell_count, reference_count)
            .ok_or_else(allocation)?;
        Ok(Self {
            fields,
            scratch,
            cells_per_reference: cell_count,
            reference_count,
            row_base,
            step: step.clamp(1, 2),
            unit_size8: unit_size8.max(1),
            width8,
            height8,
            row_count,
        })
    }

    pub(super) fn as_band(&mut self) -> TrajectoryBand<'_> {
        let unit_mask = self.unit_size8 - 1;
        let total = self
            .cells_per_reference
            .saturating_mul(self.reference_count)
            .min(self.scratch.positions.len());
        TrajectoryBand {
            fields: &mut self.fields,
            reference_count: self.reference_count,
            positions: &mut self.scratch.positions[..total],
            cells: self.cells_per_reference,
            epoch: self.scratch.epoch,
            row_base: self.row_base,
            step: self.step,
            step_mask: self.step - 1,
            unit_size8: self.unit_size8,
            unit_mask,
            unit_shift: self.unit_size8.trailing_zeros(),
            width8: self.width8,
            height8: self.height8,
        }
    }

    pub(super) fn finish(mut self) -> OwnedTrajectoryFields {
        OwnedTrajectoryFields {
            cells: core::mem::take(&mut self.fields),
            rows: GridRows {
                width8: self.width8,
                row_base: self.row_base,
                row_end: self.row_base + self.row_count,
                reference_count: self.reference_count,
                step: self.step,
                unit_size8: self.unit_size8,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct BandGeometry {
    pub(super) row_base: usize,
    pub(super) width8: usize,
    pub(super) height8: usize,
    pub(super) cells: usize,
    pub(super) unit_size8: usize,
    pub(super) col_offset8: usize,
    pub(super) reference_count: usize,
}

impl TrajectoryBand<'_> {
    fn band_index(&self, y8: usize, x8: usize) -> Option<usize> {
        y8.checked_sub(self.row_base)
            .map(|row| row * self.width8 + x8)
    }

    pub(super) fn geometry(&self) -> BandGeometry {
        BandGeometry {
            row_base: self.row_base,
            width8: self.width8,
            height8: self.height8,
            cells: self.cells,
            unit_size8: self.unit_size8,
            col_offset8: self.col_offset8(),
            reference_count: self.reference_count,
        }
    }

    fn position_slot(&self, reference: usize, index: usize) -> Option<usize> {
        (index < self.cells).then(|| self.slot(reference, index))
    }

    pub(super) fn slot(&self, reference: usize, index: usize) -> usize {
        reference * self.cells + index
    }

    pub(super) fn row_slot(&self, reference: usize, y8: usize, x8: usize) -> usize {
        match y8.checked_sub(self.row_base) {
            Some(row) if row * self.width8 < self.cells => {
                self.slot(reference, row * self.width8 + x8)
            }
            _ => usize::MAX / 2,
        }
    }

    fn positions_at_slot(&self, slot: usize) -> Option<&TrajectoryPositions> {
        let slots = self.positions.get(slot)?;
        (slots.epoch() == self.epoch).then_some(slots)
    }

    #[cfg(test)]
    pub(super) fn position_slots_len(&self) -> usize {
        self.positions.len()
    }

    #[cfg(test)]
    fn positions_at(&self, reference: usize, at: Position) -> Option<&TrajectoryPositions> {
        self.positions_at_slot(self.position_slot(reference, self.band_index(at.0, at.1)?)?)
    }

    fn trajectory_mv(&self, reference: usize, index: usize) -> Option<MotionVector> {
        debug_assert!(reference < self.reference_count);
        self.fields
            .get(index * self.reference_count + reference)
            .copied()
            .and_then(PackedTrajectoryMv::unpack)
    }

    fn set_position_slot(&mut self, slot: usize, phase: usize, index: u32) {
        let epoch = self.epoch;
        if let Some(cell) = self.positions.get_mut(slot) {
            if cell.epoch() == epoch
                && !matches!(*cell, TrajectoryPositions::Single { phase: active, .. } if active as usize == phase)
            {
                cell.insert(epoch, phase, index);
            } else {
                *cell = TrajectoryPositions::Single {
                    epoch,
                    phase: phase as u8,
                    index,
                };
            }
        }
    }

    #[expect(clippy::inline_always)]
    #[inline(always)]
    fn set_position(&mut self, reference: usize, at: Position, phase: usize, index: u32) {
        if let Some(slot) = self
            .band_index(at.0, at.1)
            .and_then(|index| self.position_slot(reference, index))
        {
            self.set_position_slot(slot, phase, index);
        }
    }

    fn phase(&self, x8: usize) -> usize {
        (x8 >> self.unit_shift) % 3
    }

    fn unit_base(&self, value: usize) -> usize {
        value & !self.unit_mask
    }

    fn round_step(&self, value: usize) -> usize {
        value & !self.step_mask
    }

    fn col_offset8(&self) -> usize {
        if self.step == 1 {
            self.unit_size8 / 2
        } else {
            self.unit_size8
        }
    }

    fn position_bounds(&self, base: Position) -> (usize, usize, usize, usize) {
        let base_y = self.unit_base(base.0);
        let base_x = self.unit_base(base.1);
        let col_offset = self.col_offset8();
        (
            base_y,
            base_y + self.unit_size8,
            base_x.saturating_sub(col_offset),
            base_x + self.unit_size8 + col_offset,
        )
    }

    fn position_allowed(
        candidate: Position,
        (min_y, max_y, min_x, max_x): (usize, usize, usize, usize),
    ) -> bool {
        candidate.0 >= min_y && candidate.0 < max_y && candidate.1 >= min_x && candidate.1 < max_x
    }

    fn sampled_position(&self, y8: usize, x8: usize, mv: MotionVector) -> Option<(usize, usize)> {
        let y8 = project_no_constraint(y8, mv.row, self.height8)?;
        let x8 = project_no_constraint(x8, mv.col, self.width8)?;
        Some((self.round_step(y8), self.round_step(x8)))
    }

    fn set_field_at(&mut self, reference: usize, index: usize, mv: MotionVector) -> MotionVector {
        debug_assert!(reference < self.reference_count);
        let mv = clamp_mv(mv);
        if let Some(slot) = self
            .fields
            .get_mut(index * self.reference_count + reference)
        {
            *slot = PackedTrajectoryMv {
                row: mv.row as i16,
                col: mv.col as i16,
            };
        }
        mv
    }

    #[cfg(test)]
    pub(super) fn check_intersection(
        &mut self,
        source: usize,
        end: Option<usize>,
        y8: usize,
        x8: usize,
        mv: MotionVector,
    ) -> Option<Position> {
        let end = end.filter(|&end| end < self.reference_count)?;
        if source >= self.reference_count || y8 >= self.height8 || x8 >= self.width8 {
            return None;
        }
        if let Some(slot) = self
            .band_index(y8, x8)
            .and_then(|index| self.position_slot(source, index))
        {
            self.extend_trajectories(source, end, slot, None, mv);
        }
        let end_position = self.sampled_position(y8, x8, mv)?;
        if self.unit_base(end_position.0) == self.unit_base(y8)
            && let Some(slot) = self
                .band_index(end_position.0, end_position.1)
                .and_then(|index| self.position_slot(end, index))
        {
            let back = MotionVector {
                row: -mv.row,
                col: -mv.col,
            };
            self.extend_trajectories(end, source, slot, Some(x8), back);
        }
        Some(end_position)
    }

    #[expect(clippy::inline_always)]
    #[inline(always)]
    pub(super) fn extend_trajectories(
        &mut self,
        from: usize,
        to: usize,
        slot: usize,
        column: Option<usize>,
        delta: MotionVector,
    ) {
        let Some(slots) = self.positions_at_slot(slot) else {
            return;
        };
        match *slots {
            TrajectoryPositions::Single { phase, index, .. } => {
                self.extend_phase(from, to, phase as usize, index, column, delta);
            }
            TrajectoryPositions::Multiple { mask, phases, .. } => {
                self.extend_multiple(from, to, mask, phases, column, delta);
            }
        }
    }

    #[cold]
    fn extend_multiple(
        &mut self,
        from: usize,
        to: usize,
        mask: u8,
        phases: PhasePositions,
        column: Option<usize>,
        delta: MotionVector,
    ) {
        for (phase, index) in phases.into_iter().enumerate() {
            if mask & (1 << phase) != 0 {
                self.extend_phase(from, to, phase, index, column, delta);
            }
        }
    }

    #[expect(
        clippy::inline_always,
        reason = "keep single-phase extension in the projection loop"
    )]
    #[inline(always)]
    fn extend_phase(
        &mut self,
        from: usize,
        to: usize,
        phase: usize,
        index: u32,
        column: Option<usize>,
        delta: MotionVector,
    ) {
        let traj_index = index as usize;
        if self.trajectory_mv(to, traj_index).is_some() {
            return;
        }
        let Some(from_mv) = self.trajectory_mv(from, traj_index) else {
            return;
        };
        let to_mv = add_mv(from_mv, delta);
        let stationary = to_mv.row.unsigned_abs().max(to_mv.col.unsigned_abs()) < 64;
        let (base, width) = (self.row_base, self.width8);
        let position = || (base + traj_index / width, traj_index % width);
        if let Some(x8) = column {
            let bounds = self.position_bounds(position());
            if x8 < bounds.2 || x8 >= bounds.3 {
                return;
            }
        }
        let to_mv = self.set_field_at(to, traj_index, to_mv);
        if stationary {
            if let Some(slot) = self.position_slot(to, traj_index) {
                self.set_position_slot(slot, phase, index);
            }
            return;
        }
        let trajectory = position();
        let bounds = self.position_bounds(trajectory);
        if let Some(position) = self
            .sampled_position(trajectory.0, trajectory.1, to_mv)
            .filter(|&position| Self::position_allowed(position, bounds))
        {
            self.set_position(to, position, phase, index);
        }
    }

    #[cfg(test)]
    #[expect(clippy::too_many_arguments)]
    pub(super) fn observe_projection(
        &mut self,
        source: usize,
        end: Option<usize>,
        y8: usize,
        x8: usize,
        mv: MotionVector,
        source_to_current: i32,
        reference_offset: i32,
        backward: bool,
    ) {
        let reference_offset = reference_offset.abs();
        if reference_offset > super::MAX_FRAME_DISTANCE || y8 >= self.height8 || x8 >= self.width8 {
            return;
        }
        let numerator = if backward {
            -source_to_current
        } else {
            source_to_current
        };
        let projected = super::project_tmvp_mv(mv, numerator, reference_offset);
        let Some(position) = self.sampled_position(y8, x8, projected) else {
            return;
        };
        let bounds = self.position_bounds(position);
        if !Self::position_allowed((y8, x8), bounds) {
            return;
        }
        let target_position = self.sampled_position(y8, x8, mv);
        let end_slot = end
            .zip(target_position)
            .filter(|&(_, target)| Self::position_allowed(target, bounds))
            .and_then(|(end, target)| {
                self.position_slot(end, self.band_index(target.0, target.1)?)
            });
        self.observe_projection_at(
            source,
            end,
            self.row_slot(source, y8, x8),
            self.band_index(position.0, position.1)
                .unwrap_or(usize::MAX),
            projected,
            || super::project_tmvp_mv(mv, reference_offset - numerator, reference_offset),
            position,
            end_slot,
        );
    }

    #[expect(clippy::too_many_arguments, clippy::inline_always)]
    #[inline(always)]
    pub(super) fn observe_projection_at(
        &mut self,
        source: usize,
        end: Option<usize>,
        source_slot: usize,
        index: usize,
        projected: MotionVector,
        end_mv: impl FnOnce() -> MotionVector,
        position: Position,
        end_slot: Option<usize>,
    ) {
        if index >= self.cells {
            return;
        }
        let phase = self.phase(position.1);
        let Ok(cell) = u32::try_from(index) else {
            return;
        };
        self.set_position_slot(source_slot, phase, cell);
        self.set_field_at(
            source,
            index,
            MotionVector {
                row: -projected.row,
                col: -projected.col,
            },
        );
        let Some(end) = end else {
            return;
        };
        self.set_field_at(end, index, end_mv());
        if let Some(end_slot) = end_slot {
            self.set_position_slot(end_slot, phase, cell);
        }
    }
}

fn add_mv(a: MotionVector, b: MotionVector) -> MotionVector {
    MotionVector {
        row: a.row + b.row,
        col: a.col + b.col,
    }
}

fn clamp_mv(mv: MotionVector) -> MotionVector {
    MotionVector {
        row: mv.row.clamp(-REFMVS_LIMIT, REFMVS_LIMIT),
        col: mv.col.clamp(-REFMVS_LIMIT, REFMVS_LIMIT),
    }
}

fn average(value: i32, count: i32) -> i32 {
    match count {
        1 => value,
        2 => round2_signed_i32(value, 1),
        3 => round2_signed_i32(value * 85, 8),
        _ => round2_signed_i32(value, 2),
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn trajectory_storage_stays_compact() {
        assert_eq!(std::mem::size_of::<MotionVector>(), 8);
        assert_eq!(std::mem::size_of::<PackedTrajectoryMv>(), 4);
        assert_eq!(std::mem::size_of::<PhasePositions>(), 12);
        assert_eq!(std::mem::size_of::<TrajectoryPositions>(), 16);
        assert_eq!(
            TrajectoryPositions::Multiple {
                phases: [8192 * 8192 - 1, 0, 0],
                mask: 1,
                epoch: 1
            }
            .phase_positions(1, 8192)[0],
            Some((8191, 8191))
        );
    }

    #[test]
    fn owned_band_rejects_more_than_seven_references() {
        assert!(
            OwnedTrajectoryBand::new(
                1,
                1,
                0,
                1,
                8,
                1,
                8,
                None,
                &mut super::OwnedTrajectoryScratch::default()
            )
            .is_err()
        );
    }

    #[test]
    fn direct_projection_records_reference_specific_trajectories() {
        let mut state = TrajectoryState::new((8, 8), 2, 1, 8).unwrap();
        state.whole_band().unwrap().observe_projection(
            1,
            Some(0),
            1,
            1,
            MotionVector { row: 16, col: 32 },
            2,
            4,
            false,
        );

        assert_eq!(
            state.trajectory_cell(1, 1, 1),
            Some(MotionVector { row: -8, col: -16 })
        );
        assert_eq!(
            state.trajectory_cell(0, 1, 1),
            Some(MotionVector { row: 8, col: 16 })
        );
    }

    #[test]
    fn zero_offset_projection_records_the_source_trajectory() {
        let mut state = TrajectoryState::new((8, 8), 1, 1, 8).unwrap();

        state.whole_band().unwrap().observe_projection(
            0,
            None,
            1,
            1,
            MotionVector::ZERO,
            2,
            0,
            false,
        );

        assert_eq!(state.trajectory_cell(0, 1, 1), Some(MotionVector::ZERO));
    }

    #[test]
    fn direct_projection_checks_source_against_destination_unit() {
        let mut state = TrajectoryState::new((4, 32), 2, 1, 8).unwrap();
        state.whole_band().unwrap().observe_projection(
            0,
            Some(1),
            1,
            7,
            MotionVector { row: 0, col: 1120 },
            2,
            5,
            false,
        );

        assert_eq!(
            state.trajectory_cell(0, 1, 14),
            Some(MotionVector { row: 0, col: -448 })
        );
        assert_eq!(
            state.trajectory_cell(1, 1, 14),
            Some(MotionVector { row: 0, col: 672 })
        );
    }

    #[test]
    fn intersecting_projection_extends_the_reference_path() {
        let mut state = TrajectoryState::new((8, 8), 3, 1, 8).unwrap();
        state.whole_band().unwrap().observe_projection(
            0,
            Some(1),
            1,
            1,
            MotionVector { row: 0, col: 64 },
            2,
            4,
            false,
        );
        state.whole_band().unwrap().check_intersection(
            1,
            Some(2),
            1,
            2,
            MotionVector { row: 0, col: 64 },
        );

        assert_eq!(
            state.trajectory_cell(2, 1, 1),
            Some(MotionVector { row: 0, col: 96 })
        );
    }

    #[test]
    fn observation_past_the_band_records_nothing() {
        let mut state = TrajectoryState::new((2, 2), 1, 1, 8).unwrap();
        let mut band = state.whole_band().unwrap();
        let cells = band.cells;
        band.observe_projection_at(
            0,
            None,
            0,
            cells,
            MotionVector::ZERO,
            || MotionVector::ZERO,
            (0, 0),
            None,
        );
        assert_eq!(band.positions_at(0, (0, 0)), None);
    }

    #[test]
    fn band_reset_hides_positions_from_every_earlier_band() {
        let mut state = TrajectoryState::new((2, 2), 1, 1, 8).unwrap();
        for round in 0..600 {
            let (mut grids, scratch) = state.grids(1).unwrap();
            let mut band = grids.next_band(scratch).unwrap();
            assert_eq!(band.positions_at(0, (0, 0)), None, "round {round}");
            if round == 0 {
                band.set_position(0, (0, 0), 1, 0);
                assert_eq!(
                    band.positions_at(0, (0, 0))
                        .unwrap()
                        .phase_positions(band.epoch, 1),
                    [None, Some((0, 0)), None]
                );
            }
        }
    }

    #[test]
    fn colliding_phases_keep_the_latest_position_per_phase() {
        let mut state = TrajectoryState::new((8, 8), 1, 1, 8).unwrap();
        let mut band = state.whole_band().unwrap();
        for (phase, index) in [(2, 1), (2, 2), (1, 3), (0, 4), (2, 5)] {
            band.set_position(0, (0, 0), phase, index);
        }
        let positions = band.positions_at(0, (0, 0)).unwrap();
        assert_eq!(
            positions.phase_positions(band.epoch, 4),
            [Some((1, 0)), Some((0, 3)), Some((1, 1))]
        );
    }

    #[test]
    fn intersection_visits_only_the_recorded_sparse_phases() {
        let mut state = TrajectoryState::new((8, 8), 2, 1, 8).unwrap();
        let source_index = temporal_grid_index(state.width8, state.height8, 1, 2).unwrap();
        state.whole_band().unwrap();
        state.scratch.positions[source_index] = TrajectoryPositions::Multiple {
            phases: [source_index as u32 - 1, 0, source_index as u32 + 1],
            mask: 0b101,
            epoch: state.scratch.epoch,
        };
        state.set_trajectory_cell(0, 0, 0, MotionVector { row: 4, col: 8 });
        state.set_trajectory_cell(0, 1, 1, MotionVector { row: 8, col: 16 });
        state.set_trajectory_cell(0, 1, 3, MotionVector { row: 24, col: 32 });

        state
            .whole_band()
            .unwrap()
            .check_intersection(0, Some(1), 1, 2, MotionVector::ZERO);

        assert_eq!(state.trajectory_cell(1, 0, 0), None);
        assert_eq!(
            state.trajectory_cell(1, 1, 1),
            Some(MotionVector { row: 8, col: 16 })
        );
        assert_eq!(
            state.trajectory_cell(1, 1, 3),
            Some(MotionVector { row: 24, col: 32 })
        );
    }

    #[test]
    fn trajectory_gap_fill_stays_within_tmvp_units() {
        let mut state = TrajectoryState::new((2, 36), 1, 2, 16).unwrap();
        state.set_trajectory_cell(0, 0, 14, MotionVector { row: 8, col: 16 });
        state.set_trajectory_cell(0, 0, 16, MotionVector { row: 24, col: 80 });

        assert_eq!(
            state.trajectory_cell(0, 0, 15),
            state.trajectory_cell(0, 0, 14)
        );
        assert_eq!(
            state.trajectory_cell(0, 0, 17),
            state.trajectory_cell(0, 0, 16)
        );
    }

    #[test]
    fn step_two_trajectory_uses_64_pixel_superblock_units() {
        let mut state = TrajectoryState::new((2, 36), 1, 2, 8).unwrap();
        state.set_trajectory_cell(0, 0, 6, MotionVector { row: 8, col: 16 });
        state.set_trajectory_cell(0, 0, 8, MotionVector { row: 24, col: 80 });

        assert_eq!(
            state.trajectory_cell(0, 0, 7),
            state.trajectory_cell(0, 0, 6)
        );
        assert_eq!(
            state.trajectory_cell(0, 0, 9),
            state.trajectory_cell(0, 0, 8)
        );
    }

    #[test]
    fn gap_cells_average_their_anchor_with_written_unit_neighbours() {
        let mut state = TrajectoryState::new((8, 36), 1, 2, 16).unwrap();
        state.set_trajectory_cell(0, 0, 12, MotionVector { row: 8, col: 16 });
        state.set_trajectory_cell(0, 0, 14, MotionVector { row: 24, col: 80 });
        state.set_trajectory_cell(0, 2, 12, MotionVector { row: 40, col: 0 });

        assert_eq!(
            state.trajectory_cell(0, 0, 13),
            Some(MotionVector { row: 16, col: 48 })
        );
        assert_eq!(
            state.trajectory_cell(0, 1, 12),
            Some(MotionVector { row: 24, col: 8 })
        );
        assert_eq!(
            state.trajectory_cell(0, 1, 13),
            Some(MotionVector { row: 24, col: 32 })
        );
        assert_eq!(state.trajectory_cell(0, 1, 11), None);
    }
}

#[cfg(test)]
mod clamped_sampling_tests;
