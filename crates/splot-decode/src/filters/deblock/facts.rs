// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use core::ops::Range;

use splot_core::tables::conversion::{TX_HEIGHT_LOG2, TX_WIDTH_LOG2};

use super::grid::{block_cells, reset, resize};
use super::{DeblockBlock, DeblockError, DeblockSubPuSize, MI_SIZE};
use crate::support::fill_mi_run;

pub(super) const SKIP: u16 = 1 << 6;
pub(super) const LOSSLESS: u16 = 1 << 7;
pub(super) const EDGE_V: u16 = 1 << 8;
pub(super) const EDGE_H: u16 = 1 << 9;
pub(super) const COVERED: u16 = 1 << 10;
pub(super) const SUB_V: u16 = 1 << 11;
pub(super) const SUB_H: u16 = 1 << 12;
pub(super) const TX_V: u16 = 1 << 13;
pub(super) const TX_H: u16 = 1 << 14;

const TX_FACTS: [u16; 256] = {
    let (mut codes, mut tx) = ([COVERED; 256], 0);
    while tx < TX_WIDTH_LOG2.len() {
        codes[tx] |= (TX_WIDTH_LOG2[tx] - 1) as u16 | ((TX_HEIGHT_LOG2[tx] - 1) as u16) << 3;
        tx += 1;
    }
    codes
};

gen_structs! {
    #[derive(Default)]
    pub(crate) struct PlaneFacts { pub(super) stride: usize, pub(super) info: Vec<u16>, pub(super) qindex: Vec<u16> }
    #[derive(Clone, Copy)]
    struct Rect { at: usize, rows: usize, values: [u16; 2], edges: [u16; 2] }
}

def_fns! {
    pub(super) const fn padded_stride(cols: usize) -> usize => cols.next_multiple_of(16) + 16;
    const fn edge(origin: usize, first: usize, bit: u16) -> u16 => if origin == first * MI_SIZE { bit } else { 0 };
}

impl PlaneFacts {
    def_fns! {
        pub(super) fn has_storage(&self) -> bool =>
            self.info.capacity() != 0 || self.qindex.capacity() != 0;
        pub(super) fn reset(&mut self, (rows, cols): (usize, usize), plane: splot_recon::PlaneId) -> Result<(), DeblockError> => {
            self.stride = padded_stride(cols);
            let len = rows.checked_mul(self.stride).ok_or(DeblockError::Workspace)?;
            reset(&mut self.info, len, 0, plane)?;
            resize(&mut self.qindex, len, 0, plane)
        };
        #[inline(always)]
        pub(super) fn row(&self, row: usize, from: usize, len: usize) -> Option<[&[u16]; 2]> => {
            let start = row.checked_mul(self.stride)?.checked_add(from)?;
            let cells = start..start.checked_add(len)?;
            Some([self.info.get(cells.clone())?, self.qindex.get(cells)?])
        };
        pub(super) fn paint_records(&mut self, records: &[DeblockBlock], extent: (usize, usize), sub: (usize, usize), sub_pu: bool) => {
            if records.is_empty() { return; }
            match sub {
                (0, 0) => self.paint_subsampled(records, extent, (0, 0), sub_pu),
                (1, 1) => self.paint_subsampled(records, extent, (1, 1), sub_pu),
                (1, 0) => self.paint_subsampled(records, extent, (1, 0), sub_pu),
                sub => self.paint_subsampled(records, extent, sub, sub_pu),
            }
        };
        #[inline(always)]
        fn paint_subsampled(&mut self, records: &[DeblockBlock], extent: (usize, usize), (sub_x, sub_y): (usize, usize), sub_pu: bool) => {
            let stride = self.stride;
            for block in records {
                let [rows, cols] = block_cells(block, extent, (sub_x, sub_y));
                if rows.is_empty() || cols.is_empty() { continue; }
                let (x, y) = (usize::from(((block.prediction.base_c as usize * MI_SIZE) >> sub_x) as u16), usize::from(((block.prediction.base_r as usize * MI_SIZE) >> sub_y) as u16));
                let flags = u16::from(block.flags) & (SKIP | LOSSLESS);
                let info = flags | TX_FACTS[usize::from(block.tx)];
                let rect = Rect {
                    at: rows.start * stride + cols.start, rows: rows.len(),
                    values: [info, block.qindex],
                    edges: [TX_V | edge(x, cols.start, EDGE_V), TX_H | edge(y, rows.start, EDGE_H)],
                };
                self.paint(rect, cols.len());
                if sub_pu && let Some(size) = block.sub_pu_size { self.mark_sub_pus(info & 0x3f, size, [&rows, &cols], (x, y), (sub_x, sub_y)); }
            }
        };
        /// Marks the sub-prediction-unit edges inside one painted record and lowers its size codes to the unit.
        fn mark_sub_pus(&mut self, codes: u16, size: DeblockSubPuSize, [rows, cols]: [&Range<usize>; 2], (x, y): (usize, usize), (sub_x, sub_y): (usize, usize)) => {
            let axis = |code: u16, unit: usize, base: usize, first: usize, bit: u16| {
                let tx = 2usize << code;
                let reach = if (first * MI_SIZE).saturating_sub(base) & (tx - 1) == 0 { tx } else { tx / 2 };
                let mark = move |cell: usize| if tx >= unit && cell * MI_SIZE > base && (cell * MI_SIZE - base) & (unit - 1) == 0 { bit } else { 0 };
                (reach.min(unit.max(MI_SIZE)).ilog2() as u16 - 1, mark)
            };
            let (width, mark_col) = axis(codes & 7, (size.width() >> sub_x).max(1), x, cols.start, SUB_V);
            let (height, mark_row) = axis(codes >> 3, (size.height() >> sub_y).max(1), y, rows.start, SUB_H);
            let mut set = [0u16; 16];
            for (set, col) in set.iter_mut().zip(cols.clone()) { *set = width | height << 3 | mark_col(col); }
            match cols.len() {
                1 => self.mark_sub_pus_rows::<1>(rows, cols.start, &set, mark_row), 2 => self.mark_sub_pus_rows::<2>(rows, cols.start, &set, mark_row),
                4 => self.mark_sub_pus_rows::<4>(rows, cols.start, &set, mark_row), 8 => self.mark_sub_pus_rows::<8>(rows, cols.start, &set, mark_row),
                16 => self.mark_sub_pus_rows::<16>(rows, cols.start, &set, mark_row),
                len => for row in rows.clone() {
                    let Some(cells) = self.info.get_mut(row * self.stride + cols.start..row * self.stride + cols.start + len) else { return; };
                    let edge = mark_row(row);
                    for (cell, &s) in cells.iter_mut().zip(&set) { *cell = (*cell & !0x3f) | s | edge; }
                },
            }
        };
        #[inline(always)]
        fn mark_sub_pus_rows[const N: usize](&mut self, rows: &Range<usize>, col_start: usize, set: &[u16; 16], mark_row: impl Fn(usize) -> u16) => {
            let (Some(last), set_n) = (self.info.len().checked_sub(N), core::array::from_fn::<_, N, _>(|i| set[i])) else { return; };
            for row in rows.clone() {
                let at = row * self.stride + col_start;
                if at > last { return; }
                let (mask, dst) = (set_n.map(|s| s | mark_row(row)), &mut self.info[at..at + N]);
                for i in 0..N { dst[i] = (dst[i] & !0x3f) | mask[i]; }
            }
        };
        #[inline(always)]
        fn paint(&mut self, rect: Rect, width: usize) => {
            match width {
                1 => self.fill_rect::<1>(rect), 2 => self.fill_rect::<2>(rect), 4 => self.fill_rect::<4>(rect),
                8 => self.fill_rect::<8>(rect), 16 => self.fill_rect::<16>(rect), width => self.fill_rect_any(rect, width),
            }
        };
        #[inline(always)]
        fn fill_rect[const N: usize](&mut self, rect: Rect) => {
            let ([info, qindex], [left, top]) = (rect.values, rect.edges);
            let (infos, qindexes) = (&mut self.info[..], &mut self.qindex[..]);
            let Some(last) = infos.len().min(qindexes.len()).checked_sub(N) else { return; };
            let (mut at, mut cell) = (rect.at, info | top);
            for _ in 0..rect.rows {
                if at > last { break; }
                infos[at..at + N].copy_from_slice(&[cell; N]);
                infos[at] = cell | left;
                qindexes[at..at + N].copy_from_slice(&[qindex; N]);
                (at, cell) = (at + self.stride, info);
            }
        };
        fn fill_rect_any(&mut self, rect: Rect, width: usize) => {
            let ([info, qindex], [left, top], mut at) = (rect.values, rect.edges, rect.at);
            for row in 0..rect.rows {
                let (Some(infos), Some(qindexes)) = (self.info.get_mut(at..at + width), self.qindex.get_mut(at..at + width)) else { return; };
                fill_mi_run(infos, info | if row == 0 { top } else { 0 });
                fill_mi_run(qindexes, qindex);
                if let Some(cell) = infos.first_mut() { *cell |= left; }
                at += self.stride;
            }
        };
    }
}
