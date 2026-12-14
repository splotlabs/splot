// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_recon::math::round2_signed_i32;

use super::{MotionVector, REFMVS_LIMIT, project_no_constraint};
#[cfg(test)]
use super::{allocate_temporal_grid, temporal_grid_index};

type Position = (usize, usize);
type PhasePositions = [u32; 3];
const MAX_TRAJECTORY_REFERENCES: usize = 7;

pub_structs! {
    /// Reusable scratch positions for trajectory construction.
    #[derive(Clone, Debug, Default, Eq, PartialEq)]
    pub struct OwnedTrajectoryScratch { pub(super) positions: Vec<TrajectoryPositions>, pub(super) epoch: u8 }
    /// Completed per-reference trajectory field for a frame or band.
    #[derive(Debug)]
    pub struct OwnedTrajectoryFields { cells: Vec<PackedTrajectoryMv>, rows: GridRows }
}

fms_structs! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[repr(C, align(4))]
    pub(super) struct PackedTrajectoryMv { row: i16, col: i16 }
    #[derive(Clone, Debug, Default, Eq, PartialEq)]
    pub(super) struct TrajectoryState {
        pub(super) cells: Vec<PackedTrajectoryMv>, pub(super) reference_count: usize,
        pub(super) scratch: OwnedTrajectoryScratch, step: usize, unit_size8: usize, width8: usize, height8: usize,
    }
    pub(super) struct TrajectoryBand['a] {
        fields: &'a mut [PackedTrajectoryMv], reference_count: usize, positions: &'a mut [TrajectoryPositions],
        cells: usize, epoch: u8, row_base: usize, step: usize, step_mask: usize,
        unit_size8: usize, unit_mask: usize, unit_shift: u32, width8: usize, width8_recip63: u64, height8: usize,
    }
    pub(super) struct TrajectoryGrids['a] {
        fields: core::slice::ChunksMut<'a, PackedTrajectoryMv>, reference_count: usize,
        band_rows: usize, next_row: usize, step: usize, unit_size8: usize, width8: usize, height8: usize,
    }
    pub(super) struct OwnedTrajectoryBand['s] {
        fields: Vec<PackedTrajectoryMv>, scratch: &'s mut OwnedTrajectoryScratch,
        cells_per_reference: usize, reference_count: usize, row_base: usize,
        step: usize, unit_size8: usize, width8: usize, height8: usize, row_count: usize,
    }
    #[derive(Clone, Copy, Debug)]
    struct GridRows { width8: usize, row_base: usize, row_end: usize, reference_count: usize, step: usize, unit_size8: usize }
    #[derive(Clone, Copy, Debug, Default)]
    pub(super) struct BandGeometry {
        pub(super) row_base: usize, pub(super) width8: usize, pub(super) height8: usize,
        pub(super) cells: usize, pub(super) unit_size8: usize, pub(super) col_offset8: usize, pub(super) reference_count: usize,
    }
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

    fms_fns! {
        #[inline]
        fn pack_mv(mv: MotionVector) -> Self => Self { row: mv.row.clamp(-REFMVS_LIMIT, REFMVS_LIMIT) as i16, col: mv.col.clamp(-REFMVS_LIMIT, REFMVS_LIMIT) as i16 };
        fn unpack(self) -> Option<MotionVector> => (self.row != Self::INVALID.row).then_some(MotionVector { row: i32::from(self.row), col: i32::from(self.col) });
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

    fms_fns! {
        #[cold]
        fn insert(&mut self, epoch: u8, phase: usize, index: u32) => {
            if let Self::Single { phase: old, index: prev, .. } = *self {
                let mut phases = [0; 3];
                phases[old as usize] = prev;
                *self = Self::Multiple { epoch, mask: 1 << old, phases };
            }
            if let Self::Multiple { mask, phases, .. } = self { phases[phase] = index; *mask |= 1 << phase; }
        };
        fn epoch(&self) -> u8 => match *self { Self::Single { epoch, .. } | Self::Multiple { epoch, .. } => epoch };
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
            *cell = PackedTrajectoryMv::pack_mv(mv);
        }
    }
}

impl TrajectoryState {
    fms_fns! {
        pub(super) fn new(mi_dims: (usize, usize), reference_count: usize, step: usize, unit_size8: usize) -> Option<Self> => {
            let mut s = Self::default();
            s.reset(mi_dims, reference_count, step, unit_size8)?;
            Some(s)
        };
        #[inline]
        pub(super) fn trajectory_cell(&self, reference: usize, y8: usize, x8: usize) -> Option<MotionVector> => {
            (reference < self.reference_count).then(|| self.rows().cell(&self.cells, reference, y8, x8)).flatten()
        };
        fn rows(&self) -> GridRows => GridRows { width8: self.width8, row_base: 0, row_end: self.height8, reference_count: self.reference_count, step: self.step, unit_size8: self.unit_size8 };
        pub(super) fn reset(&mut self, mi_dims: (usize, usize), reference_count: usize, step: usize, unit_size8: usize) -> Option<()> => {
            let (w8, h8) = (mi_dims.1.div_ceil(2), mi_dims.0.div_ceil(2));
            let total = w8.checked_mul(h8)?.checked_mul(reference_count)?;
            self.cells.clear();
            self.cells.resize(total, PackedTrajectoryMv::INVALID);
            (self.reference_count, self.step, self.unit_size8, self.width8, self.height8) = (reference_count, step.clamp(1, 2), unit_size8.max(1), w8, h8);
            Some(())
        };
        pub(super) fn grids(&mut self, band_rows: usize) -> Option<(TrajectoryGrids<'_>, &mut OwnedTrajectoryScratch)> => {
            let total = self.width8.checked_mul(self.height8)?;
            if band_rows == 0 || self.reference_count > MAX_TRAJECTORY_REFERENCES || self.cells.len() != total.checked_mul(self.reference_count)? { return None; }
            let stride = band_rows.checked_mul(self.width8)?;
            Some((TrajectoryGrids {
                fields: self.cells.chunks_mut(stride.checked_mul(self.reference_count)?.max(1)),
                reference_count: self.reference_count, band_rows, next_row: 0,
                step: self.step, unit_size8: self.unit_size8, width8: self.width8, height8: self.height8,
            }, &mut self.scratch))
        };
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
            *slot = PackedTrajectoryMv::pack_mv(mv);
        }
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

    fms_fns! {
        fn band['s](&self, fields: &'s mut [PackedTrajectoryMv], scratch: &'s mut OwnedTrajectoryScratch, row_base: usize, cells: usize) -> Option<TrajectoryBand<'s>> => {
            let positions = scratch.positions.get_mut(..cells.checked_mul(self.reference_count)?)?;
            Some(TrajectoryBand {
                fields, reference_count: self.reference_count, positions, cells, epoch: scratch.epoch,
                row_base, step: self.step, step_mask: self.step - 1, unit_size8: self.unit_size8,
                unit_mask: self.unit_size8 - 1, unit_shift: self.unit_size8.trailing_zeros(),
                width8: self.width8, width8_recip63: recip63(self.width8), height8: self.height8,
            })
        };
    }
}

impl OwnedTrajectoryScratch {
    fms_fns! {
        pub(super) fn reset(&mut self, cells: usize, reference_count: usize) -> Option<()> => {
            let total = cells.checked_mul(reference_count)?;
            self.epoch = self.epoch.wrapping_add(1);
            if self.epoch == 0 { self.positions.fill(TrajectoryPositions::EMPTY); self.epoch = 1; }
            if total > self.positions.len() {
                self.positions.try_reserve_exact(total - self.positions.len()).ok()?;
                self.positions.resize(total, TrajectoryPositions::EMPTY);
            }
            Some(())
        };
    }
}

impl OwnedTrajectoryFields {
    #[cfg(test)]
    pub(super) fn cells_ptr(&self) -> *const PackedTrajectoryMv {
        self.cells.as_ptr()
    }

    fms_fns! {
        pub(crate) fn clear(&mut self) => { self.cells.clear(); self.rows.reference_count = 0; };
        #[inline]
        pub(super) fn cell(&self, reference: usize, y8: usize, x8: usize) -> Option<MotionVector> => self.rows.cell(&self.cells, reference, y8, x8);
    }
}

impl GridRows {
    fms_fns! {
        fn stored(self, cells: &[PackedTrajectoryMv], reference: usize, y8: usize, x8: usize) -> Option<MotionVector> => {
            if reference >= self.reference_count || x8 >= self.width8 || y8 >= self.row_end { return None; }
            cells.get((y8.checked_sub(self.row_base)? * self.width8 + x8) * self.reference_count + reference).copied().and_then(PackedTrajectoryMv::unpack)
        };
        fn cell(self, cells: &[PackedTrajectoryMv], reference: usize, y8: usize, x8: usize) -> Option<MotionVector> => {
            let (dy, dx) = (y8.checked_sub(self.row_base)? & 1, x8 & 1);
            if self.step != 2 || dy | dx == 0 { return self.stored(cells, reference, y8, x8); }
            if y8 >= self.row_end || x8 >= self.width8 { return None; }
            let (shift, (y8, x8)) = (self.unit_size8.trailing_zeros(), (y8 - dy, x8 - dx));
            let (mut sum, mut count) = (self.stored(cells, reference, y8, x8)?, 1);
            for (sy, sx, en) in [(y8, x8 + 2, dx > 0), (y8 + 2, x8, dy > 0), (y8 + 2, x8 + 2, dy & dx > 0)] {
                if en && (sy >> shift) == (y8 >> shift) && (sx >> shift) == (x8 >> shift) && let Some(mv) = self.stored(cells, reference, sy, sx) {
                    (sum.row, sum.col, count) = (sum.row + mv.row, sum.col + mv.col, count + 1);
                }
            }
            PackedTrajectoryMv::pack_mv(MotionVector { row: average(sum.row, count), col: average(sum.col, count) }).unpack()
        };
    }
}

impl<'s> OwnedTrajectoryBand<'s> {
    fms_fns! {
        #[expect(clippy::too_many_arguments)]
        pub(super) fn new(width8: usize, height8: usize, row_base: usize, row_count: usize, reference_count: usize, step: usize, unit_size8: usize, fields: Option<OwnedTrajectoryFields>, scratch: &'s mut OwnedTrajectoryScratch) -> crate::Result<Self> => {
            let err = || crate::DecodeHeaderStateError::InvalidInterTemporalMotionState;
            if reference_count > MAX_TRAJECTORY_REFERENCES { return Err(err().into()); }
            let cell_count = width8.checked_mul(row_count).ok_or_else(err)?;
            let total = cell_count.checked_mul(reference_count).ok_or_else(err)?;
            let alloc = || crate::DecodeError::from(splot_recon::ReconError::WorkspaceAllocationFailed { plane: splot_recon::PlaneId::Y, context: "inter temporal trajectory band" });
            let mut fields = fields.map(|mut f| core::mem::take(&mut f.cells)).unwrap_or_default();
            fields.clear();
            fields.try_reserve_exact(total).map_err(|_| alloc())?;
            fields.resize(total, PackedTrajectoryMv::INVALID);
            scratch.reset(cell_count, reference_count).ok_or_else(alloc)?;
            Ok(Self { fields, scratch, cells_per_reference: cell_count, reference_count, row_base, step: step.clamp(1, 2), unit_size8: unit_size8.max(1), width8, height8, row_count })
        };
        pub(super) fn as_band(&mut self) -> TrajectoryBand<'_> => {
            let total = self.cells_per_reference.saturating_mul(self.reference_count).min(self.scratch.positions.len());
            TrajectoryBand {
                fields: &mut self.fields, reference_count: self.reference_count, positions: &mut self.scratch.positions[..total],
                cells: self.cells_per_reference, epoch: self.scratch.epoch, row_base: self.row_base,
                step: self.step, step_mask: self.step - 1, unit_size8: self.unit_size8, unit_mask: self.unit_size8 - 1,
                unit_shift: self.unit_size8.trailing_zeros(), width8: self.width8, width8_recip63: recip63(self.width8), height8: self.height8,
            }
        };
        pub(super) fn finish(mut self) -> OwnedTrajectoryFields => OwnedTrajectoryFields {
            cells: core::mem::take(&mut self.fields),
            rows: GridRows { width8: self.width8, row_base: self.row_base, row_end: self.row_base + self.row_count, reference_count: self.reference_count, step: self.step, unit_size8: self.unit_size8 },
        };
    }
}

impl TrajectoryBand<'_> {
    fms_fns! {
        fn band_index(&self, y8: usize, x8: usize) -> Option<usize> => y8.checked_sub(self.row_base).map(|r| r * self.width8 + x8);
        pub(super) fn geometry(&self) -> BandGeometry => BandGeometry {
            row_base: self.row_base, width8: self.width8, height8: self.height8, cells: self.cells,
            unit_size8: self.unit_size8, col_offset8: self.col_offset8(), reference_count: self.reference_count,
        };
        fn position_slot(&self, reference: usize, index: usize) -> Option<usize> => (index < self.cells).then(|| self.slot(reference, index));
        pub(super) fn slot(&self, reference: usize, index: usize) -> usize => reference * self.cells + index;
        pub(super) fn row_slot(&self, reference: usize, y8: usize, x8: usize) -> usize => match y8.checked_sub(self.row_base) {
            Some(row) if row * self.width8 < self.cells => self.slot(reference, row * self.width8 + x8),
            _ => usize::MAX / 2,
        };

        #[inline(always)]
        fn positions_at_slot(&self, slot: usize) -> Option<&TrajectoryPositions> => {
            let slots = self.positions.get(slot)?;
            (slots.epoch() == self.epoch).then_some(slots)
        };

        #[inline(always)]
        fn trajectory_mv(&self, reference: usize, index: usize) -> Option<MotionVector> => {
            debug_assert!(reference < self.reference_count);
            self.fields.get(index * self.reference_count + reference).copied().and_then(PackedTrajectoryMv::unpack)
        };

        #[inline(always)]
        fn set_position_slot(&mut self, slot: usize, phase: usize, index: u32) => {
            let epoch = self.epoch;
            if let Some(cell) = self.positions.get_mut(slot) {
                if cell.epoch() == epoch && !matches!(*cell, TrajectoryPositions::Single { phase: active, .. } if active as usize == phase) {
                    cell.insert(epoch, phase, index);
                } else {
                    *cell = TrajectoryPositions::Single { epoch, phase: phase as u8, index };
                }
            }
        };

        #[inline(always)]
        fn set_position(&mut self, reference: usize, at: Position, phase: usize, index: u32) => {
            if let Some(slot) = self.band_index(at.0, at.1).and_then(|i| self.position_slot(reference, i)) { self.set_position_slot(slot, phase, index); }
        };

        fn col_offset8(&self) -> usize => if self.step == 1 { self.unit_size8 / 2 } else { self.unit_size8 };
        fn position_bounds(&self, base: Position) -> (usize, usize, usize, usize) => {
            let (y, x, off) = (base.0 & !self.unit_mask, base.1 & !self.unit_mask, self.col_offset8());
            (y, y + self.unit_size8, x.saturating_sub(off), x + self.unit_size8 + off)
        };
        fn sampled_position(&self, y8: usize, x8: usize, mv: MotionVector) -> Option<(usize, usize)> => {
            Some((project_no_constraint(y8, mv.row, self.height8)? & !self.step_mask, project_no_constraint(x8, mv.col, self.width8)? & !self.step_mask))
        };
        fn set_field_at(&mut self, reference: usize, index: usize, mv: MotionVector) -> MotionVector => {
            debug_assert!(reference < self.reference_count);
            let packed = PackedTrajectoryMv::pack_mv(mv);
            if let Some(slot) = self.fields.get_mut(index * self.reference_count + reference) { *slot = packed; }
            MotionVector { row: i32::from(packed.row), col: i32::from(packed.col) }
        };

        #[inline(always)]
        pub(super) fn extend_trajectories(&mut self, from: usize, to: usize, slot: usize, column: Option<usize>, delta: MotionVector) => {
            let Some(slots) = self.positions_at_slot(slot) else { return; };
            match *slots {
                TrajectoryPositions::Single { phase, index, .. } => self.extend_phase(from, to, phase as usize, index, column, delta),
                TrajectoryPositions::Multiple { mask, phases, .. } => self.extend_multiple(from, to, mask, phases, column, delta),
            }
        };

        #[cold]
        fn extend_multiple(&mut self, from: usize, to: usize, mask: u8, phases: PhasePositions, column: Option<usize>, delta: MotionVector) => {
            for (phase, index) in phases.into_iter().enumerate() {
                if mask & (1 << phase) != 0 { self.extend_phase(from, to, phase, index, column, delta); }
            }
        };

        #[inline(always)]
        fn index_pos(&self, index: u32) -> Position => {
            let row = ((u128::from(index) * u128::from(self.width8_recip63)) >> 63) as usize;
            (self.row_base + row, index as usize - row * self.width8)
        };

        #[inline(always)]
        fn extend_phase(&mut self, from: usize, to: usize, phase: usize, index: u32, column: Option<usize>, delta: MotionVector) => {
            let ti = index as usize;
            if self.trajectory_mv(to, ti).is_some() { return; }
            let Some(fmv) = self.trajectory_mv(from, ti) else { return; };
            let to_mv = MotionVector { row: fmv.row + delta.row, col: fmv.col + delta.col };
            let stationary = to_mv.row.unsigned_abs().max(to_mv.col.unsigned_abs()) < 64;
            let mut cached = None;
            if let Some(x8) = column {
                let pos = self.index_pos(index);
                cached = Some(pos);
                let b = self.position_bounds(pos);
                if x8 < b.2 || x8 >= b.3 { return; }
            }
            let to_mv = self.set_field_at(to, ti, to_mv);
            if stationary {
                if let Some(slot) = self.position_slot(to, ti) { self.set_position_slot(slot, phase, index); }
                return;
            }
            let traj = cached.unwrap_or_else(|| self.index_pos(index));
            let b = self.position_bounds(traj);
            if let Some(p) = self.sampled_position(traj.0, traj.1, to_mv).filter(|&(py, px)| py >= b.0 && py < b.1 && px >= b.2 && px < b.3) {
                self.set_position(to, p, phase, index);
            }
        };

        #[expect(clippy::too_many_arguments)]
        #[inline(always)]
        pub(super) fn observe_projection_at(&mut self, source: usize, end: Option<usize>, source_slot: usize, index: usize, projected: MotionVector, end_mv: impl FnOnce() -> MotionVector, position: Position, end_slot: Option<usize>) => {
            if index >= self.cells { return; }
            let (phase, Ok(cell)) = ((position.1 >> self.unit_shift) % 3, u32::try_from(index)) else { return; };
            self.set_position_slot(source_slot, phase, cell);
            self.set_field_at(source, index, MotionVector { row: -projected.row, col: -projected.col });
            let Some(end) = end else { return; };
            self.set_field_at(end, index, end_mv());
            if let Some(es) = end_slot { self.set_position_slot(es, phase, cell); }
        };
    }

    #[cfg(test)]
    fms_fns! { pub(super) fn position_slots_len(&self) -> usize => self.positions.len(); }

    #[cfg(test)]
    fms_fns! { fn positions_at(&self, r: usize, at: Position) -> Option<&TrajectoryPositions> => self.positions_at_slot(self.position_slot(r, self.band_index(at.0, at.1)?)?); }

    #[cfg(test)]
    fms_fns! {
        pub(super) fn check_intersection(&mut self, source: usize, end: Option<usize>, y8: usize, x8: usize, mv: MotionVector) -> Option<Position> => {
            let end = end.filter(|&e| e < self.reference_count)?;
            if source >= self.reference_count || y8 >= self.height8 || x8 >= self.width8 { return None; }
            if let Some(slot) = self.band_index(y8, x8).and_then(|i| self.position_slot(source, i)) { self.extend_trajectories(source, end, slot, None, mv); }
            let end_pos = self.sampled_position(y8, x8, mv)?;
            if (end_pos.0 & !self.unit_mask) == (y8 & !self.unit_mask) && let Some(slot) = self.band_index(end_pos.0, end_pos.1).and_then(|i| self.position_slot(end, i)) {
                self.extend_trajectories(end, source, slot, Some(x8), MotionVector { row: -mv.row, col: -mv.col });
            }
            Some(end_pos)
        };
    }

    #[cfg(test)]
    fms_fns! {
        #[expect(clippy::too_many_arguments)]
        pub(super) fn observe_projection(&mut self, source: usize, end: Option<usize>, y8: usize, x8: usize, mv: MotionVector, source_to_current: i32, reference_offset: i32, backward: bool) => {
            let ro = reference_offset.abs();
            if ro > super::MAX_FRAME_DISTANCE || y8 >= self.height8 || x8 >= self.width8 { return; }
            let num = if backward { -source_to_current } else { source_to_current };
            let proj = super::project_tmvp_mv(mv, num, ro);
            let Some(pos) = self.sampled_position(y8, x8, proj) else { return; };
            let b = self.position_bounds(pos);
            let allowed = |(py, px): Position| py >= b.0 && py < b.1 && px >= b.2 && px < b.3;
            if !allowed((y8, x8)) { return; }
            let es = end.zip(self.sampled_position(y8, x8, mv)).filter(|&(_, t)| allowed(t)).and_then(|(e, t)| self.position_slot(e, self.band_index(t.0, t.1)?));
            self.observe_projection_at(source, end, self.row_slot(source, y8, x8), self.band_index(pos.0, pos.1).unwrap_or(usize::MAX), proj, || super::project_tmvp_mv(mv, ro - num, ro), pos, es);
        };
    }
}

fms_fns! {
    #[inline]
    fn recip63(d: usize) -> u64 => if d <= 1 { 1u64 << 63 } else { ((1u128 << 63) / d as u128 + 1) as u64 };
    fn average(value: i32, count: i32) -> i32 => match count {
        1 => value,
        2 => round2_signed_i32(value, 1),
        3 => round2_signed_i32(value * 85, 8),
        _ => round2_signed_i32(value, 2),
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    macro_rules! test_fns { ($(fn $n:ident() $b:block)*) => { $(#[test] fn $n() $b)* }; }

    test_fns! {
        fn trajectory_storage_projections_intersections_and_gap_fills() {
            const fn mv(row: i32, col: i32) -> MotionVector { MotionVector { row, col } }
            assert_eq!((size_of::<MotionVector>(), size_of::<PackedTrajectoryMv>(), size_of::<PhasePositions>(), size_of::<TrajectoryPositions>()), (8, 4, 12, 16));
            assert_eq!(TrajectoryPositions::Multiple { phases: [8192 * 8192 - 1, 0, 0], mask: 1, epoch: 1 }.phase_positions(1, 8192)[0], Some((8191, 8191)));
            assert!(OwnedTrajectoryBand::new(1, 1, 0, 1, 8, 1, 8, None, &mut super::OwnedTrajectoryScratch::default()).is_err());

            let mut s1 = TrajectoryState::new((8, 8), 2, 1, 8).unwrap();
            s1.whole_band().unwrap().observe_projection(1, Some(0), 1, 1, mv(16, 32), 2, 4, false);
            assert_eq!((s1.trajectory_cell(1, 1, 1), s1.trajectory_cell(0, 1, 1)), (Some(mv(-8, -16)), Some(mv(8, 16))));

            let mut s2 = TrajectoryState::new((8, 8), 1, 1, 8).unwrap();
            s2.whole_band().unwrap().observe_projection(0, None, 1, 1, MotionVector::ZERO, 2, 0, false);
            assert_eq!(s2.trajectory_cell(0, 1, 1), Some(MotionVector::ZERO));

            let mut s3 = TrajectoryState::new((4, 32), 2, 1, 8).unwrap();
            s3.whole_band().unwrap().observe_projection(0, Some(1), 1, 7, mv(0, 1120), 2, 5, false);
            assert_eq!((s3.trajectory_cell(0, 1, 14), s3.trajectory_cell(1, 1, 14)), (Some(mv(0, -448)), Some(mv(0, 672))));

            let mut s4 = TrajectoryState::new((8, 8), 3, 1, 8).unwrap();
            s4.whole_band().unwrap().observe_projection(0, Some(1), 1, 1, mv(0, 64), 2, 4, false);
            s4.whole_band().unwrap().check_intersection(1, Some(2), 1, 2, mv(0, 64));
            assert_eq!(s4.trajectory_cell(2, 1, 1), Some(mv(0, 96)));

            let mut s5 = TrajectoryState::new((2, 2), 1, 1, 8).unwrap();
            let mut b5 = s5.whole_band().unwrap();
            let cells = b5.cells;
            b5.observe_projection_at(0, None, 0, cells, MotionVector::ZERO, || MotionVector::ZERO, (0, 0), None);
            assert_eq!(b5.positions_at(0, (0, 0)), None);

            let mut s6 = TrajectoryState::new((2, 2), 1, 1, 8).unwrap();
            for round in 0..600 {
                let (mut grids, scratch) = s6.grids(1).unwrap();
                let mut band = grids.next_band(scratch).unwrap();
                assert_eq!(band.positions_at(0, (0, 0)), None, "round {round}");
                if round == 0 {
                    band.set_position(0, (0, 0), 1, 0);
                    assert_eq!(band.positions_at(0, (0, 0)).unwrap().phase_positions(band.epoch, 1), [None, Some((0, 0)), None]);
                }
            }

            let mut s7 = TrajectoryState::new((8, 8), 1, 1, 8).unwrap();
            let mut b7 = s7.whole_band().unwrap();
            for (phase, index) in [(2, 1), (2, 2), (1, 3), (0, 4), (2, 5)] { b7.set_position(0, (0, 0), phase, index); }
            assert_eq!(b7.positions_at(0, (0, 0)).unwrap().phase_positions(b7.epoch, 4), [Some((1, 0)), Some((0, 3)), Some((1, 1))]);

            let mut s8 = TrajectoryState::new((8, 8), 2, 1, 8).unwrap();
            let si = temporal_grid_index(s8.width8, s8.height8, 1, 2).unwrap();
            s8.whole_band().unwrap();
            s8.scratch.positions[si] = TrajectoryPositions::Multiple { phases: [si as u32 - 1, 0, si as u32 + 1], mask: 0b101, epoch: s8.scratch.epoch };
            for (r, c, v) in [(0, 0, mv(4, 8)), (1, 1, mv(8, 16)), (1, 3, mv(24, 32))] { s8.set_trajectory_cell(0, r, c, v); }
            s8.whole_band().unwrap().check_intersection(0, Some(1), 1, 2, MotionVector::ZERO);
            assert_eq!((s8.trajectory_cell(1, 0, 0), s8.trajectory_cell(1, 1, 1), s8.trajectory_cell(1, 1, 3)), (None, Some(mv(8, 16)), Some(mv(24, 32))));

            for (unit, c0, c1) in [(16, 14, 16), (8, 6, 8)] {
                let mut sg = TrajectoryState::new((2, 36), 1, 2, unit).unwrap();
                sg.set_trajectory_cell(0, 0, c0, mv(8, 16));
                sg.set_trajectory_cell(0, 0, c1, mv(24, 80));
                assert_eq!((sg.trajectory_cell(0, 0, c0 + 1), sg.trajectory_cell(0, 0, c1 + 1)), (sg.trajectory_cell(0, 0, c0), sg.trajectory_cell(0, 0, c1)));
            }
            let mut sa = TrajectoryState::new((8, 36), 1, 2, 16).unwrap();
            for (r, c, v) in [(0, 12, mv(8, 16)), (0, 14, mv(24, 80)), (2, 12, mv(40, 0))] { sa.set_trajectory_cell(0, r, c, v); }
            assert_eq!((sa.trajectory_cell(0, 0, 13), sa.trajectory_cell(0, 1, 12), sa.trajectory_cell(0, 1, 13), sa.trajectory_cell(0, 1, 11)), (Some(mv(16, 48)), Some(mv(24, 8)), Some(mv(24, 32)), None));
        }
    }
}

#[cfg(test)]
mod clamped_sampling_tests;
