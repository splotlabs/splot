// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::ops::Range;

use fearless_simd::{
    Simd, i16x8, i32x4, i32x16, mask32x16, prelude::*, u8x16, u32x4, u32x16, u64x2,
};

use super::trajectory::{BandGeometry, PackedTrajectoryMv, TrajectorySlot};
use super::{
    MotionVector, PROJECTED_VALID, ProjectedFieldBand, ProjectedTemporalMotionCell, REFMVS_LIMIT,
    StoredTemporalCell, TemporalMotionRows, TemporalProjectionSource, TrajectoryBand,
};

const LANES: usize = 16;
const GROUPS: usize = 4;
const CHUNK: usize = LANES * GROUPS;

type Lanes<S> = i32x16<S>;
type Grid<T> = [[T; LANES]; GROUPS];
type Window = Grid<[u8; 2 * size_of::<StoredTemporalCell>()]>;

/// One target for every value of a saved four-bit reference.
pub(super) const TARGETS: usize = 16;

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct ProjectionTarget {
    pub(super) end_ref: u8,
    pub(super) projected_head: i32,
    pub(super) end_numerator: i8,
    pub(super) end_is_target: bool,
    pub(super) projects: bool,
}

const REVERSE: u8 = 1;
const END_WRITE: u8 = 2;
const PROJECT: u8 = 4;
const INTERSECT: u8 = 8;
const OBSERVE: u8 = 16;

const MV: usize = 0;
const OUTPUT_MV: usize = 2;
const SOURCE_MV: usize = 3;
const END_MV: usize = 4;
const OUTPUT_CELL: usize = 5;
const TRAJECTORY: usize = 6;
const END_CELL: usize = 7;
const INT_ROWS: usize = 8;

#[repr(align(64))]
#[derive(Debug, Default)]
pub(super) struct ChunkLanes {
    window: Window,
    refs: Grid<u8>,
    ints: [Grid<i32>; INT_ROWS],
    bits: Grid<u8>,
    same_cell: bool,
}

struct RawTargetTables {
    allow: [u8; TARGETS],
    divisor: [[u8; TARGETS]; 2],
    end_numerator: [u8; TARGETS],
    source_to_current: i32,
    negate: i32,
}

impl RawTargetTables {
    fn new(prepared: &TemporalProjectionSource, trajectory_refs: usize) -> Self {
        let tracked = usize::from(prepared.source_ref) < trajectory_refs;
        let mut allow = [0u8; TARGETS];
        let mut end_numerator = [0u8; TARGETS];
        for (index, target) in prepared.targets.iter().enumerate() {
            let projects = u8::from(target.projects) * (PROJECT | OBSERVE);
            let intersects = tracked && usize::from(target.end_ref) < trajectory_refs;
            allow[index] = REVERSE | END_WRITE | projects | if intersects { INTERSECT } else { 0 };
            end_numerator[index] = target.end_numerator as u8;
        }
        Self {
            allow,
            divisor: prepared.divisor,
            end_numerator,
            source_to_current: prepared.source_to_current,
            negate: -i32::from(prepared.side),
        }
    }
}

struct TargetTables<S: Simd> {
    simd: S,
    allow: u8x16<S>,
    divisor: [u8x16<S>; 2],
    end_numerator: u8x16<S>,
    source_to_current: i32,
    negate: i32,
}

impl<S: Simd> TargetTables<S> {
    #[cfg(test)]
    fn new(simd: S, prepared: &TemporalProjectionSource, trajectory_refs: usize) -> Self {
        Self::from_raw(simd, &RawTargetTables::new(prepared, trajectory_refs))
    }

    #[inline]
    fn from_raw(simd: S, raw: &RawTargetTables) -> Self {
        Self {
            simd,
            allow: u8x16::simd_from(simd, raw.allow),
            divisor: [
                u8x16::simd_from(simd, raw.divisor[0]),
                u8x16::simd_from(simd, raw.divisor[1]),
            ],
            end_numerator: u8x16::simd_from(simd, raw.end_numerator),
            source_to_current: raw.source_to_current,
            negate: raw.negate,
        }
    }

    fn folded(&self, halves: [u8x16<S>; 2], refs: u8x16<S>) -> Lanes<S> {
        let low = halves[0].swizzle_dyn_precise(refs);
        let high = halves[1].swizzle_dyn_precise(refs);
        let widen = |b: u8x16<S>| {
            self.simd
                .widen_i16x16(self.simd.combine_i16x8(b.bitcast(), b.bitcast()))
                .0
        };
        self.simd
            .combine_i32x8(widen(low.zip_low(high)), widen(low.zip_high(high)))
    }
}

#[derive(Clone, Copy, Default)]
struct BandLanes {
    row_base: i32,
    width8: i32,
}

impl BandLanes {
    fn new(row_base: usize, width8: usize) -> Option<Self> {
        Some(Self {
            row_base: i32::try_from(row_base).ok()?,
            width8: i32::try_from(width8).ok()?,
        })
    }

    #[expect(
        clippy::inline_always,
        reason = "needs the target features of the caller"
    )]
    #[inline(always)]
    fn index<S: Simd>(self, [y8, x8]: [Lanes<S>; 2]) -> Lanes<S> {
        let row = y8 - self.row_base;
        (row * self.width8 + x8) | (row >> 31)
    }
}

#[derive(Clone, Copy, Default)]
struct TrackLanes {
    band: BandLanes,
    width8: u32,
    height8: u32,
    cells: u32,
    unit_mask: i32,
    unit8: u32,
    col_offset8: i32,
    window8: u32,
}

impl TrackLanes {
    fn new(geometry: BandGeometry) -> Option<Self> {
        let unit = i32::try_from(geometry.unit_size8).ok()?;
        let col_offset8 = i32::try_from(geometry.col_offset8).ok()?;
        Some(Self {
            band: BandLanes::new(geometry.row_base, geometry.width8)?,
            width8: u32::try_from(geometry.width8).ok()?,
            height8: u32::try_from(geometry.height8).ok()?,
            cells: u32::try_from(geometry.cells).ok()?,
            unit_mask: unit - 1,
            unit8: unit.cast_unsigned(),
            col_offset8,
            window8: u32::try_from(unit + 2 * col_offset8).ok()?,
        })
    }
}

#[derive(Clone, Copy)]
struct LaneGeometry {
    step: usize,
    step_mask: i32,
    unit_mask: i32,
    horizontal_offset8: i32,
    window8: u32,
    width8: u32,
    height8: u32,
    output: BandLanes,
    track: TrackLanes,
    track_history: bool,
}

impl LaneGeometry {
    fn new(
        step: usize,
        unit_size8: usize,
        output: &ProjectedFieldBand<'_>,
        band: Option<BandGeometry>,
        track_history: bool,
    ) -> Option<Self> {
        let step = step.clamp(1, 2);
        let unit_size8 = unit_size8.max(1);
        debug_assert!(unit_size8.is_power_of_two());
        let unit = i32::try_from(unit_size8).ok()?;
        let horizontal_offset8 = if step > 1 { unit } else { unit / 2 };
        let band = band.unwrap_or_default();
        let widest = output.width8.max(band.width8);
        let cells = output.height8.max(band.height8).checked_mul(widest)?;
        i32::try_from(cells.checked_add(output.width8)?).ok()?;
        Some(Self {
            step,
            step_mask: step as i32 - 1,
            unit_mask: unit - 1,
            horizontal_offset8,
            window8: u32::try_from(unit + 2 * horizontal_offset8).ok()?,
            width8: u32::try_from(i32::try_from(output.width8).ok()?).ok()?,
            height8: u32::try_from(i32::try_from(output.height8).ok()?).ok()?,
            output: BandLanes::new(output.row_base, output.width8)?,
            track: TrackLanes::new(band)?,
            track_history,
        })
    }
}

pub(super) fn project_temporal_motion_field(
    backend: splot_core::simd::SimdBackend,
    lanes: &mut ChunkLanes,
    prepared: &TemporalProjectionSource,
    source: &dyn TemporalMotionRows,
    rows: Range<usize>,
    (step, unit_size8): (usize, usize),
    trajectories: Option<(&mut TrajectoryBand<'_>, bool)>,
    output: &mut ProjectedFieldBand<'_>,
) {
    debug_assert_eq!(
        (prepared.layout.width8(), prepared.layout.height8()),
        source.dimensions8()
    );
    let (trajectories, track_history) =
        trajectories.map_or((None, false), |(band, history)| (Some(band), history));
    let band = trajectories.as_deref().map(|band| band.geometry);
    let Some(geometry) = LaneGeometry::new(step, unit_size8, output, band, track_history) else {
        return;
    };
    let refs = band.map_or(0, |band| band.reference_count);
    let rows = rows.start..rows.end.min(prepared.layout.height8());
    let raw = RawTargetTables::new(prepared, refs);
    #[cfg(target_arch = "x86_64")]
    let avx512 = backend.avx512_token();
    splot_core::with_simd!(backend, simd => {
        let tables = TargetTables::from_raw(simd, &raw);
        project_rows(
            (&tables, lanes),
            #[cfg(target_arch = "x86_64")]
            (avx512, &raw),
            prepared,
            source,
            rows,
            geometry,
            trajectories,
            output,
        );
    });
}

#[cfg(target_arch = "x86_64")]
#[inline(never)]
#[expect(
    clippy::too_many_arguments,
    reason = "out-of-line AVX-512 tracked chunk entry mirroring chunk_lanes"
)]
fn chunk_lanes_tracked_avx512(
    simd: fearless_simd::Avx512,
    lanes: &mut ChunkLanes,
    chunk: (&[StoredTemporalCell], &[ProjectedTemporalMotionCell]),
    side: usize,
    raw: &RawTargetTables,
    y8: usize,
    x_base: usize,
    geometry: LaneGeometry,
) -> Option<u64> {
    simd.vectorize(
        #[inline(always)]
        || {
            let tables = TargetTables::from_raw(simd, raw);
            chunk_lanes::<_, true>(lanes, chunk, side, &tables, y8, x_base, geometry)
        },
    )
}

#[cfg_attr(
    target_arch = "x86_64",
    expect(
        clippy::too_many_arguments,
        reason = "single row-scanning loop shared across tracked, untracked, and AVX-512 paths"
    )
)]
fn project_rows<S: Simd>(
    (tables, lanes): (&TargetTables<S>, &mut ChunkLanes),
    #[cfg(target_arch = "x86_64")] (avx512, raw): (Option<fearless_simd::Avx512>, &RawTargetTables),
    prepared: &TemporalProjectionSource,
    source: &dyn TemporalMotionRows,
    rows: Range<usize>,
    geometry: LaneGeometry,
    mut trajectories: Option<&mut TrajectoryBand<'_>>,
    output: &mut ProjectedFieldBand<'_>,
) {
    let step = geometry.step;
    let side = usize::from(prepared.side);
    let skips_held = geometry.track_history && step == 1 && !prepared.has_target;
    for y8 in rows.step_by(step) {
        let Some(row) = source.row(y8) else {
            continue;
        };
        let row_out = y8.checked_sub(output.row_base).map(|r| r * output.width8);
        for x_base in (0..row.len()).step_by(CHUNK * step) {
            let chunk = &row[x_base..];
            if let Some(traj) = trajectories.as_deref_mut() {
                let held: &[ProjectedTemporalMotionCell] =
                    if skips_held { &*output.cells } else { &[] };
                let chunk = (chunk, held);
                #[cfg(target_arch = "x86_64")]
                let walk = if let Some(simd) = avx512 {
                    chunk_lanes_tracked_avx512(simd, lanes, chunk, side, raw, y8, x_base, geometry)
                } else {
                    tables.simd.vectorize(
                        #[inline(always)]
                        || chunk_lanes::<S, true>(lanes, chunk, side, tables, y8, x_base, geometry),
                    )
                };
                #[cfg(not(target_arch = "x86_64"))]
                let walk = tables.simd.vectorize(
                    #[inline(always)]
                    || chunk_lanes::<S, true>(lanes, chunk, side, tables, y8, x_base, geometry),
                );
                let Some(walk) = walk else {
                    return;
                };
                if walk != 0 {
                    let same = row_out
                        .filter(|_| lanes.same_cell)
                        .map(|r| r + x_base)
                        .filter(|s| s + CHUNK <= output.cells.len());
                    let (same, out) = match same {
                        Some(s) => (true, &mut output.cells[s..s + CHUNK]),
                        None => (false, &mut *output.cells),
                    };
                    let (pos, s) = ((y8, x_base, step), prepared);
                    match (same, geometry.track_history) {
                        (true, true) => tracked::<true, true>(lanes, walk, pos, s, traj, out),
                        (true, false) => tracked::<false, true>(lanes, walk, pos, s, traj, out),
                        (false, true) => tracked::<true, false>(lanes, walk, pos, s, traj, out),
                        (false, false) => tracked::<false, false>(lanes, walk, pos, s, traj, out),
                    }
                }
            } else {
                let Some(walk) = tables.simd.vectorize(
                    #[inline(always)]
                    || {
                        chunk_lanes::<S, false>(
                            lanes,
                            (chunk, &[]),
                            side,
                            tables,
                            y8,
                            x_base,
                            geometry,
                        )
                    },
                ) else {
                    return;
                };
                if walk != 0 {
                    project_untracked(lanes, walk, prepared, output);
                }
            }
        }
    }
}

#[inline(never)]
fn tracked<const EXTEND: bool, const SAME_CELL: bool>(
    lanes: &ChunkLanes,
    mut walk: u64,
    (y8, x_base, step): (usize, usize, usize),
    prepared: &TemporalProjectionSource,
    trajectories: &mut TrajectoryBand<'_>,
    output_cells: &mut [ProjectedTemporalMotionCell],
) {
    if SAME_CELL && output_cells.len() < CHUNK {
        return;
    }
    let source = usize::from(prepared.source_ref);
    let scanned = trajectories.row_cell(y8, x_base);
    let int = |row: usize, lane: usize| lanes.ints[row].as_flattened()[lane];
    let lane_mv = |lane: usize, sign: i32| MotionVector {
        row: sign * int(MV, lane),
        col: sign * int(MV + 1, lane),
    };
    while walk != 0 {
        let lane = walk.trailing_zeros() as usize & (CHUNK - 1);
        walk &= walk - 1;
        let r = usize::from(lanes.refs.as_flattened()[lane]) & (TARGETS - 1);
        let target = prepared.targets[r];
        let bits = lanes.bits.as_flattened()[lane];
        let position = scanned + lane * step;
        let end = usize::from(target.end_ref);
        let end_at = || {
            if SAME_CELL {
                position
            } else {
                int(END_CELL, lane) as u32 as usize
            }
        };
        if EXTEND && bits & INTERSECT != 0 {
            let held = trajectories.slot(source, position);
            trajectories.extend_trajectories(source, end, held, None, || lane_mv(lane, 1));
            if bits & REVERSE != 0 {
                let end_cell = end_at();
                let reached = trajectories.slot(end, end_cell);
                if reached.is_live() && reached != held {
                    let x8 = (!SAME_CELL && end_cell != position).then_some(x_base + lane * step);
                    trajectories
                        .extend_trajectories(end, source, reached, x8, || lane_mv(lane, -1));
                }
            }
        }
        if bits & PROJECT == 0 {
            continue;
        }
        let out_idx = if SAME_CELL {
            lane
        } else {
            int(OUTPUT_CELL, lane) as u32 as usize
        };
        if write_cell(output_cells.get_mut(out_idx), target, int(OUTPUT_MV, lane))
            && bits & OBSERVE != 0
        {
            let slot = TrajectorySlot::from_lane(int(TRAJECTORY, lane));
            let mvs = [
                PackedTrajectoryMv::from_lane(int(SOURCE_MV, lane)),
                PackedTrajectoryMv::from_lane(int(END_MV, lane)),
            ];
            let end_pos = (bits & (INTERSECT | END_WRITE) == INTERSECT | END_WRITE).then(end_at);
            trajectories
                .observe_projection_at::<SAME_CELL>(source, end, position, slot, mvs, end_pos);
        }
    }
}

#[inline(never)]
fn project_untracked(
    lanes: &ChunkLanes,
    mut walk: u64,
    prepared: &TemporalProjectionSource,
    output: &mut ProjectedFieldBand<'_>,
) {
    while walk != 0 {
        let lane = (walk.trailing_zeros() as usize) & (CHUNK - 1);
        walk &= walk - 1;
        let (group, k) = (lane >> 4, lane & (LANES - 1));
        let target = prepared.targets[usize::from(lanes.refs[group][k]) & (TARGETS - 1)];
        write_cell(
            output
                .cells
                .get_mut(lanes.ints[OUTPUT_CELL][group][k] as u32 as usize),
            target,
            lanes.ints[OUTPUT_MV][group][k],
        );
    }
}

#[inline]
fn write_cell(
    output_cell: Option<&mut ProjectedTemporalMotionCell>,
    target: ProjectionTarget,
    output_mv: i32,
) -> bool {
    let Some(output_cell) = output_cell else {
        return false;
    };
    let held = output_cell[1];
    if held & PROJECTED_VALID != 0 && (!target.end_is_target || held == target.projected_head) {
        return false;
    }
    *output_cell = [output_mv, target.projected_head];
    true
}

#[expect(
    clippy::inline_always,
    reason = "needs the target features of the caller"
)]
#[inline(always)]
fn chunk_lanes<S: Simd, const TRACKED: bool>(
    lanes: &mut ChunkLanes,
    (chunk, held): (&[StoredTemporalCell], &[ProjectedTemporalMotionCell]),
    side: usize,
    tables: &TargetTables<S>,
    y8: usize,
    x_base: usize,
    geometry: LaneGeometry,
) -> Option<u64> {
    let simd = tables.simd;
    let count = chunk.len().div_ceil(geometry.step).min(CHUNK);
    let stored = chunk
        .as_flattened()
        .get(side * size_of::<StoredTemporalCell>() / 2..)
        .unwrap_or_default();
    let window = lanes.window.as_flattened_mut().as_flattened_mut();
    let copied = stored
        .len()
        .min(window.len())
        .min(count * geometry.step * size_of::<StoredTemporalCell>());
    window[..copied].copy_from_slice(&stored[..copied]);
    let stride = if geometry.step == 1 { 96 } else { 192 };
    let track = geometry.track;
    let lane_x = Lanes::from_fn(simd, |lane| (lane * geometry.step) as i32);
    let row = i32::try_from(y8).ok()?;
    let y = Lanes::splat(simd, row);
    let row_index = {
        #[inline(always)]
        |band: BandLanes| {
            let row = row.wrapping_sub(band.row_base);
            (row.wrapping_mul(band.width8), row >> 31)
        }
    };
    let (out_base, out_pad) = row_index(geometry.output);
    let (track_base, track_pad) = row_index(track.band);
    let frame_row = simd.splat_mask32x16((row as u32) < geometry.height8);
    let aligned = (x_base | y8) & geometry.step_mask as usize == 0;
    let y_unit = y & !geometry.unit_mask;
    let y_track_unit = y & !track.unit_mask;
    let row_inside = simd.splat_mask32x16(u32::try_from(y8).is_ok_and(|y8| y8 < track.height8));
    let walk_flags = PROJECT | if geometry.track_history { INTERSECT } else { 0 };
    let mut all_same = TRACKED && geometry.step == 1 && out_pad == 0 && track_pad == 0;
    let mut walk = 0;
    for group in 0..count.div_ceil(LANES) {
        let first = i32::try_from(x_base + group * LANES * geometry.step).ok()?;
        let x = lane_x + first;
        let [refs, saved_rows, saved_cols] = deinterleave_span(
            simd,
            lanes
                .window
                .as_flattened()
                .as_flattened()
                .get(stride * group..)?,
            geometry.step,
        )?;
        let allow = tables.allow.swizzle_dyn_precise(refs);
        if (allow & walk_flags).simd_ne(0).to_bitmask() == 0 {
            continue;
        }
        lanes.refs[group] = refs.into();
        let divisor = tables.folded(tables.divisor, refs);
        let factor = divisor * tables.source_to_current;
        let motion = [
            decompress(widen_i8(simd, saved_rows)),
            decompress(widen_i8(simd, saved_cols)),
        ];
        let projection = [project(motion[0], factor), project(motion[1], factor)];
        let sign = tables.negate;
        let output_mv = [(motion[0] ^ sign) - sign, (motion[1] ^ sign) - sign];
        lanes.ints[OUTPUT_MV][group] = packed(output_mv).into();
        if geometry.track_history {
            (lanes.ints[MV][group], lanes.ints[MV + 1][group]) =
                (motion[0].into(), motion[1].into());
        }
        let same_cell = TRACKED
            && aligned
            && ((motion[0].abs() | motion[1].abs()) | (projection[0].abs() | projection[1].abs()))
                .simd_lt(64)
                .to_bitmask()
                == u64::from(u16::MAX);
        all_same &= same_cell;
        let zero = Lanes::splat(simd, 0);
        let bit = {
            #[inline(always)]
            |mask: mask32x16<S>, bit: u8| mask.select(Lanes::splat(simd, bit.into()), zero)
        };
        let (bits, column, cell) = if same_cell {
            lanes.ints[OUTPUT_CELL][group] = ((x + out_base) | out_pad).into();
            let end = (x + track_base) | track_pad;
            lanes.ints[END_CELL][group] = end.into();

            let source_x = x.bitcast::<u32x16<S>>();
            let within = frame_row & source_x.simd_lt(geometry.width8);
            let mut projecting = within;
            let start = first.wrapping_add(out_base) as u32 as usize;
            if let Some(cells) = held.get(start..).and_then(<[_]>::first_chunk::<LANES>) {
                let (low, high) = cells.as_flattened().split_at(LANES);
                let heads = Lanes::from_slice(simd, low).unzip_high(Lanes::from_slice(simd, high));
                projecting &= (heads & PROJECTED_VALID).simd_eq(0);
            }
            let in_band = within & end.bitcast::<u32x16<S>>().simd_lt(track.cells);
            let track_source = row_inside & source_x.simd_lt(track.width8);
            let bits = bit(projecting, PROJECT)
                | bit(track_source, INTERSECT)
                | bit(in_band & track_source & projecting, OBSERVE)
                | bit(in_band, REVERSE | END_WRITE);
            (bits, x, end)
        } else {
            let (mut sampled, mut ended) = (simd.splat_mask32x16(true), simd.splat_mask32x16(true));
            let [mut base, mut position, mut end] = [[zero; 2]; 3];
            for (component, (mv, projected)) in motion.into_iter().zip(projection).enumerate() {
                let (origin, limit) = if component == 0 {
                    (y, geometry.height8)
                } else {
                    (x, geometry.width8)
                };
                let inside = {
                    #[inline(always)]
                    |position: Lanes<S>| position.bitcast::<u32x16<S>>().simd_lt(limit)
                };
                let unrounded = origin + divide_by_64(projected);
                sampled &= inside(unrounded);
                position[component] = unrounded & !geometry.step_mask;
                base[component] = position[component] & !geometry.unit_mask;
                if TRACKED {
                    let unrounded = origin + divide_by_64(mv);
                    ended &= inside(unrounded);
                    end[component] = unrounded & !geometry.step_mask;
                }
            }
            lanes.ints[OUTPUT_CELL][group] = geometry.output.index(position).into();
            let column = x - base[1] + geometry.horizontal_offset8;
            let near =
                base[0].simd_eq(y_unit) & column.bitcast::<u32x16<S>>().simd_lt(geometry.window8);
            let projecting = sampled & near;
            let mut bits = bit(projecting, PROJECT);
            let cell = track.band.index(position);
            if TRACKED {
                let inside = x.bitcast::<u32x16<S>>().simd_lt(track.width8) & row_inside;
                let observed =
                    projecting & inside & cell.bitcast::<u32x16<S>>().simd_lt(track.cells);
                let end_index = track.band.index(end);
                lanes.ints[END_CELL][group] = end_index.into();
                let in_band = ended & end_index.bitcast::<u32x16<S>>().simd_lt(track.cells);
                let reverse = (end[0] & !track.unit_mask).simd_eq(y_track_unit);
                let window = (end[0] - (position[0] & !track.unit_mask))
                    .bitcast::<u32x16<S>>()
                    .simd_lt(track.unit8)
                    & (end[1] - (position[1] & !track.unit_mask) + track.col_offset8)
                        .bitcast::<u32x16<S>>()
                        .simd_lt(track.window8);
                bits = bits
                    | bit(reverse & in_band, REVERSE)
                    | bit(window & in_band, END_WRITE)
                    | bit(inside, INTERSECT)
                    | bit(observed, OBSERVE);
            }
            (bits, position[1], cell)
        };
        let bits = narrow_bytes(simd, bits) & allow;
        if TRACKED {
            lanes.bits[group] = bits.into();
            if (bits & OBSERVE).simd_ne(0).to_bitmask() != 0 {
                let numerator = widen_i8(simd, tables.end_numerator.swizzle_dyn_precise(refs));
                let factor = divisor * numerator;
                let limited = {
                    #[inline(always)]
                    |mv: Lanes<S>| mv.max(-REFMVS_LIMIT).min(REFMVS_LIMIT)
                };
                let source_mv = [limited(-projection[0]), limited(-projection[1])];
                let end_mv = [project(motion[0], factor), project(motion[1], factor)];
                lanes.ints[SOURCE_MV][group] = packed(source_mv).into();
                lanes.ints[END_MV][group] = packed([limited(end_mv[0]), limited(end_mv[1])]).into();
                let unit_column = column >> track.unit8.trailing_zeros();
                let thirds = (unit_column * 0xaaab) >> 17;
                let phase = unit_column - thirds - (thirds << 1);
                let slot = (phase << TrajectorySlot::PHASE_SHIFT) | cell;
                lanes.ints[TRAJECTORY][group] = slot.into();
            }
        }
        walk |= (bits & walk_flags).simd_ne(0).to_bitmask() << (group * LANES);
    }
    lanes.same_cell = all_same;
    Some(walk & (u64::MAX >> (CHUNK - count.max(1))))
}

#[expect(
    clippy::inline_always,
    reason = "needs the target features of the caller"
)]
#[inline(always)]
fn deinterleave_span<S: Simd>(simd: S, span: &[u8], step: usize) -> Option<[u8x16<S>; 3]> {
    #[cfg(target_arch = "aarch64")]
    if let Some(neon) = simd.level().as_neon() {
        return neon_deinterleave(neon, span, step)
            .map(|rows| rows.map(|r| u8x16::load_array(simd, r)));
    }
    splot_core::in_scope!(simd, {
        if step == 1 {
            let span: &[u8; 112] = span.first_chunk()?;
            let [el, eh, ol, oh] = [
                compact::<_, 112, 0>(simd, span),
                compact::<_, 112, 48>(simd, span),
                compact::<_, 112, 6>(simd, span),
                compact::<_, 112, 54>(simd, span),
            ];
            Some(transpose(
                [el.zip_low(ol), eh.zip_low(oh)],
                [el.zip_high(ol), eh.zip_high(oh)],
            ))
        } else {
            let span: &[u8; 192] = span.first_chunk()?;
            let [a, b, c, d] = [
                compact::<_, 192, 0>(simd, span).bitcast::<u32x4<S>>(),
                compact::<_, 192, 48>(simd, span).bitcast(),
                compact::<_, 192, 96>(simd, span).bitcast(),
                compact::<_, 192, 144>(simd, span).bitcast(),
            ];
            Some(transpose(
                [a.zip_low(b).bitcast(), c.zip_low(d).bitcast()],
                [a.zip_high(b).bitcast(), c.zip_high(d).bitcast()],
            ))
        }
    })
}

#[cfg(target_arch = "aarch64")]
fearless_simd::kernel! {
    #[inline(always)]
    fn neon_deinterleave(t: Neon, span: &[u8], step: usize) -> Option<[[u8; 16]; 3]> {
        use core::arch::aarch64::*;
        const I1: [u8; 16] = [0, 6, 12, 18, 24, 30, 36, 42, 1, 7, 13, 19, 25, 31, 37, 43];
        const I2: [u8; 16] = [2, 8, 14, 20, 26, 32, 38, 44, 0, 0, 0, 0, 0, 0, 0, 0];
        const S2: [u8; 16] = [0, 12, 24, 36, 1, 13, 25, 37, 2, 14, 26, 38, 3, 15, 27, 39];
        let tbl3 = |src: &[u8; 48], idx| { let c = src.as_chunks::<16>().0; let b = [0, 1, 2].map(|i| u8x16::load_array_ref(t, &c[i]).into()); vqtbl3q_u8(uint8x16x3_t(b[0], b[1], b[2]), idx) };
        let arr = |v| u8x16::simd_from(t, v).to_array();
        if step == 1 {
            let s = span.first_chunk::<96>()?.as_chunks::<48>().0;
            let [i1, i2] = [I1, I2].map(|i| u8x16::load_array(t, i).into());
            let (l0, h0, l2, h2) = (tbl3(&s[0], i1), tbl3(&s[1], i1), tbl3(&s[0], i2), tbl3(&s[1], i2));
            return Some([vcombine_u8(vget_low_u8(l0), vget_low_u8(h0)), vcombine_u8(vget_high_u8(l0), vget_high_u8(h0)), vcombine_u8(vget_low_u8(l2), vget_low_u8(h2))].map(arr));
        }
        let s = span.first_chunk::<192>()?.as_chunks::<48>().0;
        let idx = u8x16::load_array(t, S2).into();
        let c = [0, 1, 2, 3].map(|k| vreinterpretq_u32_u8(tbl3(&s[k], idx)));
        let (f0, f1, h0, h1) = (vreinterpretq_u64_u32(vzip1q_u32(c[0], c[1])), vreinterpretq_u64_u32(vzip1q_u32(c[2], c[3])), vreinterpretq_u64_u32(vzip2q_u32(c[0], c[1])), vreinterpretq_u64_u32(vzip2q_u32(c[2], c[3])));
        Some([vzip1q_u64(f0, f1), vzip2q_u64(f0, f1), vzip1q_u64(h0, h1)].map(|v| arr(vreinterpretq_u8_u64(v))))
    }
}

#[inline]
fn compact<S: Simd, const N: usize, const START: usize>(simd: S, span: &[u8; N]) -> u8x16<S> {
    const ORDER: [u8; LANES] = [0, 12, 8, 4, 1, 13, 9, 5, 2, 14, 10, 6, 3, 7, 11, 15];
    let block = |offset: usize| {
        let mut bytes = [0u8; 16];
        bytes.copy_from_slice(&span[START + offset..START + offset + 16]);
        u8x16::simd_from(simd, bytes).bitcast::<u32x4<S>>()
    };
    let dwords = |lanes: [i32; 4]| simd.from_vector_mask32x4(i32x4::simd_from(simd, lanes));
    let run =
        dwords([0, -1, 0, 0]).select(block(32), dwords([0, 0, -1, 0]).select(block(16), block(0)));
    run.bitcast::<u8x16<S>>()
        .swizzle_dyn(u8x16::simd_from(simd, ORDER))
}

fn transpose<S: Simd>(low: [u8x16<S>; 2], high: [u8x16<S>; 2]) -> [u8x16<S>; 3] {
    let [first, second] = low.map(Bytes::bitcast::<u64x2<S>>);
    let [low_columns, high_columns] = high.map(Bytes::bitcast::<u64x2<S>>);
    let columns = low_columns.zip_low(high_columns);
    [first.zip_low(second), first.zip_high(second), columns].map(Bytes::bitcast)
}

#[expect(
    clippy::inline_always,
    reason = "needs the target features of the caller"
)]
#[inline(always)]
fn widen_i8<S: Simd>(simd: S, bytes: u8x16<S>) -> Lanes<S> {
    let bytes = bytes.bitcast();
    let words = simd.widen_i8x32(simd.combine_i8x16(bytes, bytes)).0;
    let (low, high) = simd.split_i16x16(words);
    let widen = |half: i16x8<S>| simd.widen_i16x16(simd.combine_i16x8(half, half)).0;
    simd.combine_i32x8(widen(low), widen(high))
}

fn narrow_bytes<S: Simd>(simd: S, lanes: Lanes<S>) -> u8x16<S> {
    let (low, high) = simd.split_i32x16(lanes);
    let (low, high) = simd.split_i16x16(low.saturating_narrow(high));
    low.saturating_narrow(high).bitcast()
}

#[expect(
    clippy::inline_always,
    reason = "needs the target features of the caller"
)]
#[inline(always)]
fn decompress<S: Simd>(value: Lanes<S>) -> Lanes<S> {
    let magnitude = value.abs();
    let step_log2 = ((magnitude >> 4) - 1).max(0);
    let decompressed = (magnitude - (step_log2 << 4)) << step_log2;
    let sign = value >> 31;
    (decompressed ^ sign) - sign
}

#[expect(
    clippy::inline_always,
    reason = "needs the target features of the caller"
)]
#[inline(always)]
fn project<S: Simd>(component: Lanes<S>, factor: Lanes<S>) -> Lanes<S> {
    let scaled = component * factor;
    (scaled + (scaled >> 31) + (1 << 13)) >> 14
}

pub(super) fn project_component(component: i32, factor: i32) -> i32 {
    let scaled = component * factor;
    (scaled + (scaled >> 31) + (1 << 13)) >> 14
}

#[expect(
    clippy::inline_always,
    reason = "needs the target features of the caller"
)]
#[inline(always)]
fn packed<S: Simd>([row, col]: [Lanes<S>; 2]) -> Lanes<S> {
    (row & 0xffff) | (col << 16)
}

fn divide_by_64<S: Simd>(value: Lanes<S>) -> Lanes<S> {
    (value + ((value >> 31) & 63)) >> 6
}

#[cfg(test)]
#[path = "scan_bench.rs"]
mod bench;

#[cfg(test)]
mod tests {
    use super::super::{
        CompressedTemporalMv, MAX_FRAME_DISTANCE, MAX_SORTED_REFS, MotionFieldLayout,
        RefOrderHints, TemporalMotionFieldMetadata, clamped_tmvp_factor, project_no_constraint,
        project_tmvp_mv, project_tmvp_mv_with_factor, sampled_temporal_position,
        tmvp_projection_factor, uncompress_tmvp_mv, unpack_projected,
    };
    use super::*;
    use crate::prediction::inter::get_relative_dist;
    #[cfg(target_arch = "x86_64")]
    use fearless_simd::Level;

    macro_rules! helpers { ($($item:item)*) => { $($item)* }; }
    macro_rules! test_fns { ($(fn $n:ident() $b:block)*) => { $(#[test] fn $n() $b)* }; }

    #[test]
    #[ignore = "isolated kernel timing in release mode"]
    fn kernel_timing_temporal_chunk() {
        super::bench::temporal_chunk();
    }

    test_fns! {
        fn lane_projection_matches_the_scalar_projection_for_every_saved_component() {
            #[cfg(target_arch = "x86_64")]
            if let Some(simd) = Level::baseline().as_sse4_2() { lane_projection_matches_scalar(simd); }
            baseline_simd!(simd => lane_projection_matches_scalar(simd));
        }

        fn chunk_lanes_match_the_scalar_cell_projection() {
            #[cfg(target_arch = "x86_64")]
            if let Some(simd) = Level::baseline().as_sse4_2() { chunk_lanes_match_scalar(simd); }
            baseline_simd!(simd => chunk_lanes_match_scalar(simd));
        }

        fn tracked_projection_matches_the_scalar_walk_over_fresh_and_held_cells() {
            use super::super::{ProjectedTemporalMotionField, TemporalMotionCell, TemporalMotionField, TrajectoryState, mapped_reference, pack_projected};
            let mut rng = 0x34ee_7854_734a_35b1u64;
            let mut next = |bound: u64| { rng ^= rng << 13; rng ^= rng >> 7; rng ^= rng << 17; (rng % bound) as usize };
            let (hints, source_hints) = ([Some(9), Some(3), Some(12), Some(6)], [Some(3), Some(6), Some(12), Some(9)]);
            let mut writes = [0; 2];
            for case in 0..240 {
                let (h8, w8, step, unit) = (1 + next(17), 1 + next(150), 1 + case % 2, 2 << next(4));
                let dims = (h8 * 2, w8 * 2);
                let mut got = (ProjectedTemporalMotionField::new(dims.0, dims.1).unwrap(), TrajectoryState::new(dims, 4, step, unit).unwrap());
                for cell in got.0.cells.iter_mut().filter(|_| case % 8 > 1 && next(2) == 0) { *cell = pack_projected(MotionVector { row: 9, col: -5 }, 3); }
                let mut expected = got.clone();
                for (source_ref, source_hint) in [(0, 9), (1, 3), (3, 6)] {
                    let (side, target_ref) = (usize::from((source_hint < 7) ^ (next(4) == 0)), (next(2) == 0).then_some(1));
                    let mut source = TemporalMotionField::new(dims.0, dims.1).unwrap();
                    source.set_reference_metadata(true, (w8 * 8, h8 * 8), &source_hints);
                    let mut span = 1;
                    for (y, x) in (0..h8).flat_map(|y| (0..w8).map(move |x| (y, x))) {
                        if x % (LANES * step) == 0 { span = [7, 41, 90, 256][next(4)]; }
                        let mvs = [(); 2].map(|()| { let [row, col] = [(); 2].map(|()| (next(span) as i32 - span as i32 / 2) as i8); CompressedTemporalMv { row, col } });
                        source.set_cell(y, x, TemporalMotionCell { ref_indices: [(); 2].map(|()| next(6) as u8), mvs });
                    }
                    let prepared = TemporalProjectionSource::new(&source.metadata(), source.layout(), source_hint, 7, source_ref, side, target_ref, &hints).unwrap();
                    let project = |(mut out, mut traj): (ProjectedTemporalMotionField, TrajectoryState), history| {
                        crate::test_support::with_auto_backend!(b => project_temporal_motion_field(b, &mut ChunkLanes::default(), &prepared, &source, 0..h8, (step, unit), Some((&mut traj.whole_band().unwrap(), history)), &mut out.bands(h8).next().unwrap()));
                        (out, traj)
                    };
                    let fresh = (source_ref == 0).then(|| project(got.clone(), false));
                    got = project(got, true);
                    assert!(fresh.is_none_or(|fresh| fresh == got), "case {case} without history");
                    let (mut band, distance) = (expected.1.whole_band().unwrap(), |hint: u32| get_relative_dist(source_hint as i32, hint as i32));
                    for (y, x) in (0..h8).step_by(step).flat_map(|y| (0..w8).step_by(step).map(move |x| (y, x))) {
                        let TemporalMotionCell { ref_indices, mvs } = source.cell(y, x).unwrap();
                        let Some(hint) = source_hints.get(usize::from(ref_indices[side])).copied().flatten() else { continue; };
                        let (mv, end, offset) = (uncompress_tmvp_mv(mvs[side]), mapped_reference(source_hint, hint, &hints), distance(hint));
                        band.check_intersection(source_ref, end, y, x, mv);
                        if tmvp_projection_factor(distance(7), offset, side).is_none() { continue; }
                        let sign = if side == 1 { -1 } else { 1 };
                        let projected = project_tmvp_mv(mv, sign * distance(7), offset.abs());
                        let Some(at) = sampled_temporal_position(y, x, projected, step, unit, (w8, h8)) else { continue; };
                        let cell = &mut expected.0.cells[at.0 * w8 + at.1];
                        let replaces = unpack_projected(*cell).is_none_or(|(_, held)| target_ref.is_some() && end == target_ref && held != offset.abs());
                        writes[usize::from(replaces)] += 1;
                        if !replaces { continue; }
                        *cell = pack_projected(MotionVector { row: sign * mv.row, col: sign * mv.col }, offset.abs());
                        band.observe_projection(source_ref, end, y, x, mv, distance(7), offset, side == 1);
                    }
                    assert_eq!((&got.0, &got.1.cells), (&expected.0, &expected.1.cells), "case {case} source {source_ref}");
                    for (cell, reference) in (0..h8 * w8).flat_map(|cell| (0..4).map(move |reference| (cell, reference))) {
                        let [lanes, scalar] = [&got, &expected].map(|(_, state)| state.scratch.trajectories_at(cell, reference, w8));
                        assert_eq!(lanes, scalar, "case {case} source {source_ref} cell {cell} reference {reference}");
                    }
                }
            }
            assert!(writes.iter().all(|&count| count > 10_000), "{writes:?}");
        }
    }

    helpers! {
        fn lane_projection_matches_scalar<S: Simd>(simd: S) {
            let saved: Vec<i32> = (-128..128).collect();
            for numerator in -MAX_FRAME_DISTANCE..=MAX_FRAME_DISTANCE {
                for ref_offset in -MAX_FRAME_DISTANCE..=MAX_FRAME_DISTANCE {
                    let side = usize::from(ref_offset < 0);
                    let factor = tmvp_projection_factor(numerator, ref_offset, side).unwrap();
                    let folded = if ref_offset < 0 { -factor } else { factor };
                    let observed = if side == 1 { -numerator } else { numerator };
                    let end_num = ref_offset.abs() - observed;
                    let end_factor = clamped_tmvp_factor(end_num, ref_offset.abs());
                    for chunk in saved.chunks_exact(LANES) {
                        let dec = decompress(widen_i8(simd, u8x16::from_fn(simd, |lane| chunk[lane] as u8)));
                        let (proj, end_proj) = (project(dec, Lanes::splat(simd, folded)), project(dec, Lanes::splat(simd, end_factor)));
                        for (lane, &value) in chunk.iter().enumerate() {
                            let c = value as i8;
                            let mv = uncompress_tmvp_mv(CompressedTemporalMv { row: c, col: c });
                            let end = project_tmvp_mv(mv, end_num, ref_offset.abs());
                            assert_eq!((project_component(mv.row, end_factor), end_proj[lane]), (end.row, end.row));
                            let mv = if ref_offset < 0 { MotionVector { row: -mv.row, col: -mv.col } } else { mv };
                            let expected = project_tmvp_mv_with_factor(mv, numerator, ref_offset.abs(), factor);
                            assert_eq!((dec[lane].abs(), proj[lane]), (mv.row.abs(), expected.row), "saved {value} num {numerator} off {ref_offset}");
                        }
                    }
                }
            }
        }

        pub(super) fn check_chunk<const TRACKED: bool>(
            (lanes, walk): (&ChunkLanes, u64), cells: impl Iterator<Item = super::super::TemporalMotionCell>, side: usize,
            [y, x_base]: [usize; 2], step: usize, (band, output_base): (BandGeometry, usize),
            project: impl Fn(usize, MotionVector) -> (Option<[MotionVector; 2]>, bool),
        ) {
            let (width, unit) = (band.width8, band.unit_size8);
            let cell_index = |(r, c): (usize, usize), base: usize| r.checked_sub(base).map_or(u32::MAX as usize, |row| row * width + c);
            let mut expected_walk = 0;
            for (i, cell) in cells.step_by(step).enumerate() {
                let (reference, mv, x) = (cell.ref_indices[side], uncompress_tmvp_mv(cell.mvs[side]), x_base + i * step);
                let (projections, intersects) = project(usize::from(reference), mv);
                let intersects = TRACKED && intersects && x < width;
                let position = projections.and_then(|[p, _]| sampled_temporal_position(y, x, p, step, unit, (width, band.height8)));
                if position.is_none() && !intersects { continue; }
                expected_walk |= 1u64 << i;
                let lane = |field: usize| lanes.ints[field].as_flattened()[i];
                let pack = |mv: MotionVector, sign: i32, limit: i32| { let [r, c] = [mv.row, mv.col].map(|v| sign * v.clamp(-limit, limit)); (r & 0xffff) | c << 16 };
                assert_eq!((lane(OUTPUT_MV), lanes.refs.as_flattened()[i]), (pack(mv, if side == 1 { -1 } else { 1 }, i32::MAX), reference), "lane {i}");
                if let Some(pos) = position { assert_eq!(lane(OUTPUT_CELL) as u32 as usize, cell_index(pos, output_base)); }
                if !TRACKED { continue; }
                let bits = lanes.bits.as_flattened()[i];
                let cell = position.map(|pos| cell_index(pos, band.row_base)).filter(|&cell| cell < band.cells && x < width);
                assert_eq!((lane(MV), lane(MV + 1), bits & PROJECT != 0, bits & OBSERVE != 0, bits & INTERSECT != 0), (mv.row, mv.col, position.is_some(), cell.is_some(), intersects));
                let end = project_no_constraint(y, mv.row, band.height8).zip(project_no_constraint(x, mv.col, width)).map(|(r, c)| (r & !(step - 1), c & !(step - 1)));
                let in_band = end.map(|pos| cell_index(pos, band.row_base)).filter(|&k| k < band.cells);
                if let Some(index) = in_band { assert_eq!(lane(END_CELL) as u32 as usize, index); }
                let ubase = |coord: usize| coord & !(unit - 1);
                assert_eq!(bits & REVERSE != 0, in_band.is_some() && end.is_some_and(|(r, _)| ubase(r) == ubase(y)));
                if let Some((([p, e], pos), cell)) = projections.zip(position).zip(cell) {
                    assert_eq!(([lane(SOURCE_MV), lane(END_MV)], lane(TRAJECTORY) as usize), ([pack(p, -1, REFMVS_LIMIT), pack(e, 1, REFMVS_LIMIT)], (pos.1 / unit % 3) << TrajectorySlot::PHASE_SHIFT | cell));
                    let (r, c, pad) = (ubase(pos.0), ubase(pos.1), band.col_offset8);
                    let inside = end.is_some_and(|(ey, ex)| (r..r + unit).contains(&ey) && (c.saturating_sub(pad)..c + unit + pad).contains(&ex));
                    assert_eq!(bits & END_WRITE != 0, in_band.is_some() && inside);
                }
            }
            assert_eq!(walk, expected_walk, "live lanes");
        }

        fn chunk_lanes_match_scalar<S: Simd>(simd: S) {
            let mut state = 0x2545_f491_4f6c_dd1d_u64;
            let mut next = |bound: usize| { state ^= state << 13; state ^= state >> 7; state ^= state << 17; (state % bound as u64) as usize };
            let mut lanes = ChunkLanes::default();
            for case in 0..3000 {
                let (step, unit, h8, w8) = (1 + case % 2, 1 << next(5), 1 + next(150), 1 + next(300));
                let hint = |next: &mut dyn FnMut(usize) -> usize| (next(5) != 0).then(|| next(64) as u32);
                let hints: Vec<Option<u32>> = (0..7).map(|_| hint(&mut next)).collect();
                let source_hints: Vec<Option<u32>> = (0..7 + next(MAX_SORTED_REFS - 6)).map(|_| hint(&mut next)).collect();
                let mut ref_order_hints = RefOrderHints::default();
                ref_order_hints.extend_within(source_hints.iter().copied());
                let metadata = TemporalMotionFieldMetadata { is_inter: true, is_switch: false, frame_size: None, ref_order_hints };
                let layout = MotionFieldLayout::new(h8 * 2, w8 * 2, 16).unwrap();
                let (src_hint, cur_hint, side) = (next(64) as u32, next(64) as u32, next(2));
                let src_to_cur = get_relative_dist(src_hint as i32, cur_hint as i32);
                let source = TemporalProjectionSource::new(&metadata, layout, src_hint, cur_hint, 0, side, None, &hints).unwrap();
                let (y8, x_base, wide) = (next(h8) & !(step - 1), next(w8.div_ceil(CHUNK * step)) * CHUNK * step, next(2) == 0);
                let cells: Vec<super::super::TemporalMotionCell> = (0..=next(CHUNK * step)).map(|_| {
                    let mut comp = || if wide { next(256) as i32 - 128 } else { next(41) as i32 - 20 };
                    let mvs = [(); 2].map(|()| CompressedTemporalMv { row: comp() as i8, col: comp() as i8 });
                    let reference = if next(8) == 0 { 255 } else { next(12) as u8 };
                    super::super::TemporalMotionCell { ref_indices: [reference; 2], mvs }
                }).collect();
                let (band_base, output_base) = (next(h8 + 1), next(h8 + 1));
                let band = BandGeometry::new((w8, h8), band_base..band_base + next(h8 - band_base + 1), hints.len(), step, unit).unwrap();
                let output = ProjectedFieldBand { cells: &mut [], width8: w8, height8: h8, row_base: output_base };
                let geometry = LaneGeometry::new(step, unit, &output, Some(band), true).unwrap();
                let stored: Vec<StoredTemporalCell> = cells.iter().map(|cell| cell.store()).collect();
                let walk = chunk_lanes::<S, true>(&mut lanes, (&stored, &[]), side, &TargetTables::new(simd, &source, hints.len()), y8, x_base, geometry).unwrap();
                check_chunk::<true>((&lanes, walk), cells.iter().copied(), side, [y8, x_base], step, (band, output_base), |raw, mv| {
                    let reference = raw.min(MAX_SORTED_REFS);
                    let offset = source_hints.get(reference).filter(|_| reference < MAX_SORTED_REFS).copied().flatten()
                        .map(|h| get_relative_dist(src_hint as i32, h as i32)).or((raw == MAX_SORTED_REFS).then_some(0));
                    let entry = offset.map(|o| (o, tmvp_projection_factor(src_to_cur, o, side)));
                    let end = source_hints.get(reference).copied().flatten().and_then(|h| super::super::mapped_reference(src_hint, h, &hints));
                    let intersects = end.is_some();
                    let projections = entry.and_then(|(o, f)| {
                        let folded = if o < 0 { MotionVector { row: -mv.row, col: -mv.col } } else { mv };
                        let end_num = o.abs() - if side == 1 { -src_to_cur } else { src_to_cur };
                        Some([project_tmvp_mv_with_factor(folded, src_to_cur, o.abs(), f?), project_tmvp_mv(mv, end_num, o.abs())])
                    });
                    (projections, intersects)
                });
            }
        }
    }
}

#[cfg(test)]
#[test]
#[ignore = "isolated kernel timing in release mode"]
fn kernel_timing_temporal() {
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    splot_core::with_simd!(resolved, simd => bench::components(simd, policy.as_str(), resolved));
}
