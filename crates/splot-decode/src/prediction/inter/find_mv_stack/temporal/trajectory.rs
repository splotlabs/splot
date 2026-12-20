// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_recon::math::round2_signed_i32;

use super::{MotionVector, REFMVS_LIMIT, project_no_constraint};
#[cfg(test)]
use super::{allocate_temporal_grid, temporal_grid_index};

type Position = (usize, usize);
const MAX_TRAJECTORY_REFERENCES: usize = 7;
/// Takes the motion of a trajectory whose end is no reference of this frame.
pub(super) const SPARE_REFERENCE: usize = MAX_TRAJECTORY_REFERENCES;
const REFERENCE_SLOTS: usize = SPARE_REFERENCE + 1;
type PerReference<T> = [T; REFERENCE_SLOTS];

pub_structs! {
    /// Reusable scratch positions for trajectory construction.
    #[derive(Clone, Debug, Default, Eq, PartialEq)]
    pub struct OwnedTrajectoryScratch { pub(super) positions: Vec<PerReference<TrajectorySlot>>, crowded: Vec<[TrajectorySlot; 3]>, pub(super) epoch: u8 }
    /// Completed per-reference trajectory field for a frame or band.
    #[derive(Debug)]
    pub struct OwnedTrajectoryFields { cells: Vec<PerReference<PackedTrajectoryMv>>, geometry: BandGeometry }
}

fms_structs! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[repr(C, align(4))]
    pub(super) struct PackedTrajectoryMv { row: i16, col: i16 }
    #[derive(Clone, Debug, Default, Eq, PartialEq)]
    pub(super) struct TrajectoryState {
        pub(super) cells: Vec<PerReference<PackedTrajectoryMv>>,
        pub(super) scratch: OwnedTrajectoryScratch, geometry: BandGeometry,
    }
    pub(super) struct TrajectoryBand['a] {
        fields: &'a mut [PerReference<PackedTrajectoryMv>],
        positions: &'a mut [PerReference<TrajectorySlot>], crowded: &'a mut Vec<[TrajectorySlot; 3]>,
        epoch: u8, pub(super) geometry: BandGeometry,
    }
    pub(super) struct TrajectoryGrids['a] {
        fields: core::slice::ChunksMut<'a, PerReference<PackedTrajectoryMv>>,
        band_rows: usize, next_row: usize, frame: BandGeometry,
    }
    pub(super) struct OwnedTrajectoryBand['s] {
        fields: Vec<PerReference<PackedTrajectoryMv>>,
        scratch: &'s mut OwnedTrajectoryScratch, geometry: BandGeometry,
    }
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub(super) struct BandGeometry {
        pub(super) row_base: usize, pub(super) width8: usize, pub(super) height8: usize, pub(super) cells: usize, pub(super) step: usize,
        pub(super) unit_size8: usize, pub(super) col_offset8: usize, pub(super) reference_count: usize, width8_recip40: u64,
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
        pub(super) fn from_lane(lane: i32) -> Self => Self { row: lane as i16, col: (lane >> 16) as i16 };
        fn unpack(self) -> Option<MotionVector> => (self.row != Self::INVALID.row).then_some(MotionVector { row: i32::from(self.row), col: i32::from(self.col) });
    }
}

/// The trajectory through one position: an epoch, the trajectory's unit column modulo three and its band cell.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct TrajectorySlot(u32);

impl TrajectorySlot {
    pub(super) const PHASE_SHIFT: u32 = 22;
    /// The phase of a slot that several trajectories share; its cell indexes their own slots.
    const CROWDED: usize = 3;
    const STALE: Self = Self(u32::MAX);

    fms_fns! {
        pub(super) fn from_lane(lane: i32) -> Self => Self(lane as u32);
        fn new(phase: usize, cell: usize) -> Self => Self((phase << Self::PHASE_SHIFT | cell) as u32);
        /// Adds or removes the epoch. Without its own epoch a slot has a phase above `CROWDED`.
        pub(super) fn in_epoch(self, epoch: u8) -> Self => Self(self.0 ^ u32::from(epoch) << (Self::PHASE_SHIFT + 2));
        pub(super) fn phase(self) -> usize => (self.0 >> Self::PHASE_SHIFT) as usize;
        pub(super) fn is_live(self) -> bool => self.phase() <= Self::CROWDED;
        fn cell(self) -> usize => self.0 as usize & ((1 << Self::PHASE_SHIFT) - 1);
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
            allocate_temporal_grid(mi_rows, mi_cols, PackedTrajectoryMv::INVALID, |_| {
                Vec::new()
            })?;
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
        pub(super) fn trajectory_cell(&self, reference: usize, y8: usize, x8: usize) -> Option<MotionVector> => self.geometry.sample(&self.cells, reference, y8, x8);
        pub(super) fn reset(&mut self, mi_dims: (usize, usize), reference_count: usize, step: usize, unit_size8: usize) -> Option<()> => {
            let (width8, height8) = (mi_dims.1.div_ceil(2), mi_dims.0.div_ceil(2));
            self.geometry = BandGeometry::new((width8, height8), 0..height8, reference_count, step, unit_size8)?;
            reset_fields(&mut self.cells, self.geometry.cells)
        };
        pub(super) fn grids(&mut self, band_rows: usize) -> Option<(TrajectoryGrids<'_>, &mut OwnedTrajectoryScratch)> => {
            let stride = band_rows.checked_mul(self.geometry.width8)?.max(1);
            (band_rows != 0).then(|| (TrajectoryGrids { fields: self.cells[..self.geometry.cells].chunks_mut(stride), band_rows, next_row: 0, frame: self.geometry }, &mut self.scratch))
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
        let index = temporal_grid_index(self.geometry.width8, self.geometry.height8, y8, x8);
        if reference < self.geometry.reference_count
            && let Some(slots) = index.and_then(|idx| self.cells.get_mut(idx))
        {
            slots[reference] = PackedTrajectoryMv::pack_mv(mv);
        }
    }

    #[cfg(test)]
    pub(super) fn from_fields(fields: &[TrajectoryMotionField]) -> Self {
        let (w8, h8) = fields.first().map_or((0, 0), |f| (f.width8, f.height8));
        let mut s = Self::new((h8 * 2, w8 * 2), fields.len(), 1, 1).unwrap_or_default();
        for (r, f) in fields.iter().enumerate() {
            for (slots, &c) in s.cells.iter_mut().zip(&f.cells) {
                slots[r] = c;
            }
        }
        s
    }

    #[cfg(test)]
    pub(super) fn into_fields(self) -> Vec<TrajectoryMotionField> {
        (0..self.geometry.reference_count)
            .map(|r| TrajectoryMotionField {
                width8: self.geometry.width8,
                height8: self.geometry.height8,
                cells: self
                    .cells
                    .iter()
                    .take(self.geometry.cells)
                    .map(|s| s[r])
                    .collect(),
            })
            .collect()
    }

    #[cfg(test)]
    pub(super) fn whole_band(&mut self) -> Option<TrajectoryBand<'_>> {
        let (cells, fresh) = (self.geometry.cells, self.scratch.epoch == 0);
        let (mut grids, scratch) = self.grids(self.geometry.height8)?;
        if fresh {
            scratch.reset(cells)?;
        }
        Some(scratch.band(grids.fields.next().unwrap_or_default(), grids.frame))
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
        let rows = self
            .band_rows
            .min(self.frame.height8.checked_sub(row_base)?);
        self.next_row = row_base.checked_add(self.band_rows)?;
        let cells = rows.checked_mul(self.frame.width8)?;
        scratch.reset(cells)?;
        let geometry = BandGeometry {
            row_base,
            cells,
            ..self.frame
        };
        Some(scratch.band(self.fields.next().unwrap_or_default(), geometry))
    }
}

impl OwnedTrajectoryScratch {
    fms_fns! {
        pub(super) fn reset(&mut self, cells: usize) -> Option<()> => {
            if cells.checked_mul(REFERENCE_SLOTS)? >> TrajectorySlot::PHASE_SHIFT != 0 { return None; }
            self.crowded.clear();
            self.epoch = self.epoch.wrapping_add(1);
            if self.epoch == 0 { self.positions.fill(Default::default()); self.epoch = 1; }
            if cells > self.positions.len() {
                self.positions.try_reserve_exact(cells - self.positions.len()).ok()?;
                self.positions.resize(cells, Default::default());
            }
            Some(())
        };
        fn band['s](&'s mut self, fields: &'s mut [PerReference<PackedTrajectoryMv>], geometry: BandGeometry) -> TrajectoryBand<'s> => {
            let cells = geometry.cells.min(self.positions.len()).min(fields.len());
            TrajectoryBand { fields: &mut fields[..cells], positions: &mut self.positions[..cells], crowded: &mut self.crowded, epoch: self.epoch, geometry }
        };
    }

    #[cfg(test)]
    pub(super) fn trajectories_at(
        &self,
        cell: usize,
        reference: usize,
        width: usize,
    ) -> [Option<Position>; 3] {
        let held = self.positions[cell][reference].in_epoch(self.epoch);
        let slots = if held.phase() == TrajectorySlot::CROWDED {
            self.crowded[held.cell()]
        } else {
            [held; 3]
        };
        core::array::from_fn(|phase| {
            (slots[phase].phase() == phase)
                .then(|| (slots[phase].cell() / width, slots[phase].cell() % width))
        })
    }
}

impl OwnedTrajectoryFields {
    #[cfg(test)]
    pub(super) fn cells_ptr(&self) -> *const PerReference<PackedTrajectoryMv> {
        self.cells.as_ptr()
    }

    fms_fns! {
        pub(crate) fn clear(&mut self) => self.cells.clear();
        #[inline]
        pub(super) fn cell(&self, reference: usize, y8: usize, x8: usize) -> Option<MotionVector> => self.geometry.sample(&self.cells, reference, y8, x8);
    }
}

impl BandGeometry {
    fms_fns! {
        pub(super) fn new((width8, height8): (usize, usize), rows: core::ops::Range<usize>, reference_count: usize, step: usize, unit_size8: usize) -> Option<Self> => {
            let (step, unit_size8) = (step.clamp(1, 2), unit_size8.max(1));
            let cells = rows.len().checked_mul(width8)?;
            (reference_count <= MAX_TRAJECTORY_REFERENCES).then_some(Self {
                row_base: rows.start, width8, height8, cells, step, unit_size8, reference_count,
                col_offset8: if step == 1 { unit_size8 / 2 } else { unit_size8 }, width8_recip40: (1 << 40) / width8.max(1) as u64 + 1,
            })
        };
        fn stored(&self, cells: &[PerReference<PackedTrajectoryMv>], reference: usize, y8: usize, x8: usize) -> Option<MotionVector> => {
            cells.get(self.index(y8, x8)?)?.get(..self.reference_count)?.get(reference)?.unpack()
        };
        fn sample(&self, cells: &[PerReference<PackedTrajectoryMv>], reference: usize, y8: usize, x8: usize) -> Option<MotionVector> => {
            let (dy, dx) = (y8.checked_sub(self.row_base)? & 1, x8 & 1);
            if self.step != 2 || dy | dx == 0 { return self.stored(cells, reference, y8, x8); }
            self.index(y8, x8)?;
            let (shift, (y8, x8)) = (self.unit_size8.trailing_zeros(), (y8 - dy, x8 - dx));
            let (mut sum, mut count) = (self.stored(cells, reference, y8, x8)?, 1);
            for (sy, sx, en) in [(y8, x8 + 2, dx > 0), (y8 + 2, x8, dy > 0), (y8 + 2, x8 + 2, dy & dx > 0)] {
                if en && (sy >> shift) == (y8 >> shift) && (sx >> shift) == (x8 >> shift) && let Some(mv) = self.stored(cells, reference, sy, sx) {
                    (sum.row, sum.col, count) = (sum.row + mv.row, sum.col + mv.col, count + 1);
                }
            }
            PackedTrajectoryMv::pack_mv(MotionVector { row: average(sum.row, count), col: average(sum.col, count) }).unpack()
        };
        fn index(&self, y8: usize, x8: usize) -> Option<usize> => {
            let index = y8.checked_sub(self.row_base)? * self.width8 + x8;
            (x8 < self.width8 && index < self.cells).then_some(index)
        };
        #[inline]
        fn position(&self, index: usize) -> Position => {
            let row = ((index as u64 * self.width8_recip40) >> 40) as usize;
            (self.row_base + row, index - row * self.width8)
        };
        #[inline]
        fn near(&self, x8: usize, other: usize) -> bool => {
            (x8 + self.col_offset8).wrapping_sub(other & !(self.unit_size8 - 1)) < self.unit_size8 + 2 * self.col_offset8
        };
        fn sampled_position(&self, (y8, x8): Position, mv: MotionVector) -> Option<Position> => {
            Some((project_no_constraint(y8, mv.row, self.height8)? & !(self.step - 1), project_no_constraint(x8, mv.col, self.width8)? & !(self.step - 1)))
        };
        fn reached(&self, from: Position, mv: MotionVector) -> Option<usize> => {
            let (y8, x8) = self.sampled_position(from, mv)?;
            if (y8 ^ from.0) & !(self.unit_size8 - 1) != 0 || !self.near(x8, from.1) { return None; }
            self.index(y8, x8)
        };
    }
}

impl<'s> OwnedTrajectoryBand<'s> {
    fms_fns! {
        #[expect(clippy::too_many_arguments)]
        pub(super) fn new(width8: usize, height8: usize, row_base: usize, row_count: usize, reference_count: usize, step: usize, unit_size8: usize, fields: Option<OwnedTrajectoryFields>, scratch: &'s mut OwnedTrajectoryScratch) -> crate::Result<Self> => {
            let alloc = || crate::DecodeError::from(splot_recon::ReconError::WorkspaceAllocationFailed { plane: splot_recon::PlaneId::Y, context: "inter temporal trajectory band" });
            let geometry = BandGeometry::new((width8, height8), row_base..row_base + row_count, reference_count, step, unit_size8)
                .ok_or(crate::DecodeHeaderStateError::InvalidInterTemporalMotionState)?;
            let mut fields = fields.map(|f| f.cells).unwrap_or_default();
            reset_fields(&mut fields, geometry.cells).ok_or_else(alloc)?;
            scratch.reset(geometry.cells).ok_or_else(alloc)?;
            Ok(Self { fields, scratch, geometry })
        };
        pub(super) fn as_band(&mut self) -> TrajectoryBand<'_> => self.scratch.band(&mut self.fields, self.geometry);
        pub(super) fn finish(self) -> OwnedTrajectoryFields => OwnedTrajectoryFields { cells: self.fields, geometry: self.geometry };
    }
}

impl TrajectoryBand<'_> {
    fms_fns! {
        /// The band cell at a position, or one past every band when its row is outside this one.
        pub(super) fn row_cell(&self, y8: usize, x8: usize) -> usize => match y8.checked_sub(self.geometry.row_base) {
            Some(row) if row * self.geometry.width8 < self.geometry.cells => row * self.geometry.width8 + x8,
            _ => usize::MAX / 2,
        };

        #[inline(always)]
        fn record_slot(crowded: &mut Vec<[TrajectorySlot; 3]>, held: &mut TrajectorySlot, at: TrajectorySlot, epoch: u8) => {
            let target = at.in_epoch(epoch);
            if ((held.0 ^ target.0) >> TrajectorySlot::PHASE_SHIFT).wrapping_sub(1) >= TrajectorySlot::CROWDED as u32 { *held = target; } else { Self::crowd(crowded, held, at, epoch); }
        };

        #[inline(always)]
        fn record(&mut self, reference: usize, position: usize, at: TrajectorySlot) => {
            if let Some(slots) = self.positions.get_mut(position) { Self::record_slot(self.crowded, &mut slots[reference & 7], at, self.epoch); }
        };

        #[cold]
        #[inline(never)]
        fn crowd(crowded: &mut Vec<[TrajectorySlot; 3]>, held: &mut TrajectorySlot, at: TrajectorySlot, epoch: u8) => {
            let old = held.in_epoch(epoch);
            if old.phase() != TrajectorySlot::CROWDED {
                let mut slots = [TrajectorySlot::STALE; 3];
                slots[old.phase()] = old;
                *held = TrajectorySlot::new(TrajectorySlot::CROWDED, crowded.len()).in_epoch(epoch);
                crowded.push(slots);
            }
            if let Some(slots) = crowded.get_mut(held.cell()) { slots[at.phase()] = at; }
        };

        /// What `reference` holds at `position`.
        #[inline(always)]
        pub(super) fn slot(&self, reference: usize, position: usize) -> TrajectorySlot => self.positions.get(position).map_or(TrajectorySlot::STALE, |slots| slots[reference % REFERENCE_SLOTS].in_epoch(self.epoch));

        /// Continues the trajectories in `held`, which reach one position in `from`, along `delta` into `to`.
        #[inline(always)]
        pub(super) fn extend_trajectories(&mut self, from: usize, to: usize, held: TrajectorySlot, column: Option<usize>, delta: impl Fn() -> MotionVector) => {
            if held.phase() < TrajectorySlot::CROWDED {
                self.extend(from, to, held, column, delta);
            } else if held.phase() == TrajectorySlot::CROWDED {
                self.extend_crowded(from, to, held, column, delta());
            }
        };

        #[cold]
        #[inline(never)]
        fn extend_crowded(&mut self, from: usize, to: usize, held: TrajectorySlot, column: Option<usize>, delta: MotionVector) => {
            for at in self.crowded.get(held.cell()).copied().unwrap_or_default() {
                if at.phase() < TrajectorySlot::CROWDED { self.extend(from, to, at, column, || delta); }
            }
        };

        #[inline(always)]
        fn extend(&mut self, from: usize, to: usize, at: TrajectorySlot, column: Option<usize>, delta: impl Fn() -> MotionVector) => {
            let cell_idx = at.cell();
            let Some(fields) = self.fields.get_mut(cell_idx) else { return; };
            if fields[to & 7].unpack().is_some() { return; }
            let Some(mv) = fields[from & 7].unpack() else { return; };
            if column.is_some_and(|x8| !self.geometry.near(x8, self.geometry.position(cell_idx).1)) { return; }
            let delta = delta();
            let mv = MotionVector { row: mv.row + delta.row, col: mv.col + delta.col };
            if (mv.row + 63).cast_unsigned() < 127 && (mv.col + 63).cast_unsigned() < 127 {
                fields[to & 7] = PackedTrajectoryMv { row: mv.row as i16, col: mv.col as i16 };
                self.record(to, cell_idx, at);
            } else {
                let packed = PackedTrajectoryMv::pack_mv(mv);
                fields[to & 7] = packed;
                if let Some(position) = packed.unpack().and_then(|mv| self.geometry.reached(self.geometry.position(cell_idx), mv)) {
                    self.record(to, position, at);
                }
            }
        };

        /// Starts the trajectory `at` at `position` in `source`, and at `end_position` in `end`.
        #[inline(always)]
        pub(super) fn observe_projection_at[const SAME_CELL: bool](&mut self, source: usize, end: usize, position: usize, at: TrajectorySlot, [source_mv, end_mv]: [PackedTrajectoryMv; 2], end_position: Option<usize>) => {
            let Some(fields) = self.fields.get_mut(at.cell()) else { return; };
            (fields[source & 7], fields[end & 7]) = (source_mv, end_mv);
            if SAME_CELL {
                if let Some(slots) = self.positions.get_mut(position) {
                    Self::record_slot(self.crowded, &mut slots[source & 7], at, self.epoch);
                    if end_position.is_some() { Self::record_slot(self.crowded, &mut slots[end & 7], at, self.epoch); }
                }
            } else {
                self.record(source, position, at);
                if let Some(position) = end_position { self.record(end, position, at); }
            }
        };
    }

    #[cfg(test)]
    fms_fns! {
        pub(super) fn check_intersection(&mut self, source: usize, end: Option<usize>, y8: usize, x8: usize, mv: MotionVector) -> Option<Position> => {
            let geometry = self.geometry;
            let end = end.filter(|&e| e.max(source) < geometry.reference_count)?;
            let held = self.slot(source, geometry.index(y8, x8)?);
            self.extend_trajectories(source, end, held, None, || mv);
            let reached = geometry.sampled_position((y8, x8), mv)?;
            if (reached.0 ^ y8) & !(geometry.unit_size8 - 1) == 0 && let Some(position) = geometry.index(reached.0, reached.1) {
                let held = self.slot(end, position);
                self.extend_trajectories(end, source, held, Some(x8), || MotionVector { row: -mv.row, col: -mv.col });
            }
            Some(reached)
        };
        #[expect(clippy::too_many_arguments)]
        pub(super) fn observe_projection(&mut self, source: usize, end: Option<usize>, y8: usize, x8: usize, mv: MotionVector, source_to_current: i32, reference_offset: i32, backward: bool) => {
            let (geometry, ro) = (self.geometry, reference_offset.abs());
            if ro > super::MAX_FRAME_DISTANCE || y8 >= geometry.height8 || x8 >= geometry.width8 { return; }
            let num = if backward { -source_to_current } else { source_to_current };
            let proj = super::project_tmvp_mv(mv, num, ro);
            let Some(pos) = geometry.sampled_position((y8, x8), proj) else { return; };
            let allowed = |(py, px): Position| (py ^ pos.0) & !(geometry.unit_size8 - 1) == 0 && geometry.near(px, pos.1);
            if !allowed((y8, x8)) { return; }
            let reached = geometry.sampled_position((y8, x8), mv).filter(|&at| allowed(at)).and_then(|at| geometry.index(at.0, at.1));
            let at = geometry.index(pos.0, pos.1).map_or(TrajectorySlot::STALE, |cell| TrajectorySlot::new(pos.1 / geometry.unit_size8 % 3, cell));
            let mvs = [MotionVector { row: -proj.row, col: -proj.col }, super::project_tmvp_mv(mv, ro - num, ro)].map(PackedTrajectoryMv::pack_mv);
            self.observe_projection_at::<false>(source, end.unwrap_or(SPARE_REFERENCE), self.row_cell(y8, x8), at, mvs, reached);
        };
    }
}

fn reset_fields(cells: &mut Vec<PerReference<PackedTrajectoryMv>>, n: usize) -> Option<()> {
    cells.clear();
    cells.try_reserve_exact(n).ok()?;
    cells.resize(n, Default::default());
    Some(())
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

    macro_rules! test_fns { ($(fn $n:ident() $b:block)*) => { $(#[test] fn $n() $b)* }; }

    test_fns! {
        fn trajectory_storage_projections_intersections_and_gap_fills() {
            const fn mv(row: i32, col: i32) -> MotionVector { MotionVector { row, col } }
            assert_eq!((size_of::<MotionVector>(), size_of::<PackedTrajectoryMv>(), size_of::<PerReference<TrajectorySlot>>()), (8, 4, 32));
            assert!(super::OwnedTrajectoryScratch::default().reset(1 << 22).is_none());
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
            let cells = b5.geometry.cells;
            b5.observe_projection_at::<false>(0, SPARE_REFERENCE, 0, TrajectorySlot::new(0, cells), [PackedTrajectoryMv::INVALID; 2], None);
            assert_eq!(s5.scratch.trajectories_at(0, 0, 1), [None; 3]);

            let mut s6 = TrajectoryState::new((2, 2), 1, 1, 8).unwrap();
            for round in 0..600 {
                let (mut grids, scratch) = s6.grids(1).unwrap();
                let mut band = grids.next_band(scratch).unwrap();
                if round == 1 { band.record(0, 0, TrajectorySlot::new(1, 0)); }
                let expected = [None, (round == 1).then_some((0, 0)), None];
                assert_eq!(s6.scratch.trajectories_at(0, 0, 1), expected, "round {round}");
            }

            let mut s7 = TrajectoryState::new((8, 8), 1, 1, 8).unwrap();
            let mut b7 = s7.whole_band().unwrap();
            for (phase, index) in [(2, 1), (2, 2), (1, 3), (0, 4), (2, 5)] { b7.record(0, 0, TrajectorySlot::new(phase, index)); }
            assert_eq!(s7.scratch.trajectories_at(0, 0, 4), [Some((1, 0)), Some((0, 3)), Some((1, 1))]);

            let mut s8 = TrajectoryState::new((8, 8), 2, 1, 8).unwrap();
            let si = s8.geometry.index(1, 2).unwrap();
            let mut b8 = s8.whole_band().unwrap();
            for (phase, index) in [(0, si - 1), (2, si + 1)] { b8.record(0, si, TrajectorySlot::new(phase, index)); }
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
