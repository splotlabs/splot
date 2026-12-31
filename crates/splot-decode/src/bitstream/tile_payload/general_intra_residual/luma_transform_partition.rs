// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Bounded luma transform-partition units.

use splot_core::tables::conversion::{MAX_TX_SIZE_RECT, TX_HEIGHT, TX_WIDTH};

use super::{
    BlockSize, GeneralIntraResidualError, LumaTransformPartitionRecord, LumaTxPartition,
    invalid_reconstruction_state_error,
};

pub(super) const MAX_LUMA_TRANSFORM_PARTITION_UNITS: usize = 5;

pub_structs! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct LumaTransformPartitionContext { block_size: BlockSize }
    #[derive(Clone, Copy, Debug)]
    struct Unit { x: u8, y: u8, tx_size: u8, middle: bool }
    #[derive(Clone, Debug)]
    pub struct LumaTransformPartitionUnits { x: usize, y: usize, units: &'static [Unit] }
}
impl LumaTransformPartitionContext {
    crate_getters! {
        #[must_use] pub(crate) const fn new(block_size: BlockSize) -> Self => Self { block_size };
        pub const fn block_size(self) -> BlockSize => self.block_size;
        pub fn max_tx_size(self) -> usize => MAX_TX_SIZE_RECT[self.block_size.index()] as usize;
    }
}
type Layout = Result<([Unit; MAX_LUMA_TRANSFORM_PARTITION_UNITS], u8), [u8; 2]>;

#[rustfmt::skip]
const PARTITIONS: [&[[u8; 4]]; 8] = [
    &[[0, 0, 4, 4]],
    &[[0, 0, 2, 2], [2, 0, 2, 2], [0, 2, 2, 2], [2, 2, 2, 2]],
    &[[0, 0, 4, 2], [0, 2, 4, 2]],
    &[[0, 0, 2, 4], [2, 0, 2, 4]],
    &[[0, 0, 4, 1], [0, 1, 4, 1], [0, 2, 4, 1], [0, 3, 4, 1]],
    &[[0, 0, 1, 4], [1, 0, 1, 4], [2, 0, 1, 4], [3, 0, 1, 4]],
    &[[0, 0, 2, 1], [2, 0, 2, 1], [0, 1, 4, 2], [0, 3, 2, 1], [2, 3, 2, 1]],
    &[[0, 0, 1, 2], [0, 2, 1, 2], [1, 0, 2, 4], [3, 0, 1, 2], [3, 2, 1, 2]],
];

const fn layout(tx: usize, partition: usize) -> Layout {
    let shapes = PARTITIONS[partition];
    let mut units = [Unit {
        x: 0,
        y: 0,
        tx_size: 0,
        middle: false,
    }; MAX_LUMA_TRANSFORM_PARTITION_UNITS];
    let (w4, h4, mut idx) = (TX_WIDTH[tx] as u8 / 4, TX_HEIGHT[tx] as u8 / 4, 0);
    while idx < shapes.len() {
        let [px, py, wq, hq] = shapes[idx];
        let (pw, ph) = ((w4 * wq) & !3, (h4 * hq) & !3);
        if pw == 0 || ph == 0 {
            return Err([pw, ph]);
        }
        let Ok(tx_size) = splot_recon::tx_size_index(pw.trailing_zeros(), ph.trailing_zeros())
        else {
            return Err([pw, ph]);
        };
        units[idx] = Unit {
            x: w4 * px,
            y: h4 * py,
            tx_size: tx_size as u8,
            middle: shapes.len() == 5 && idx > 0,
        };
        idx += 1;
    }
    Ok((units, shapes.len() as u8))
}

static LAYOUTS: [[Layout; PARTITIONS.len()]; TX_WIDTH.len()] = {
    let (mut table, mut tx) = ([[Err([0, 0]); PARTITIONS.len()]; TX_WIDTH.len()], 0);
    while tx < table.len() {
        let mut part = 0;
        while part < PARTITIONS.len() {
            table[tx][part] = layout(tx, part);
            part += 1;
        }
        tx += 1;
    }
    table
};

impl LumaTransformPartitionUnits {
    #[inline]
    pub(super) fn new(
        x: usize,
        y: usize,
        tx: usize,
        part: LumaTxPartition,
    ) -> Result<Self, GeneralIntraResidualError> {
        let layouts = LAYOUTS
            .get(tx)
            .ok_or_else(|| invalid_reconstruction_state_error("transform size"))?;
        match &layouts[part as usize] {
            Ok((units, len)) => Ok(Self {
                x,
                y,
                units: &units[..usize::from(*len)],
            }),
            Err([w, h]) => Err(
                super::GeneralIntraResidualErrorKind::InvalidTransformPartitionDimensions {
                    width: usize::from(*w),
                    height: usize::from(*h),
                }
                .into(),
            ),
        }
    }
}
impl Iterator for LumaTransformPartitionUnits {
    type Item = LumaTransformPartitionRecord;
    fn next(&mut self) -> Option<Self::Item> {
        let (unit, rest) = self.units.split_first()?;
        self.units = rest;
        Some(LumaTransformPartitionRecord {
            x: self.x + usize::from(unit.x),
            y: self.y + usize::from(unit.y),
            tx_size: usize::from(unit.tx_size),
            middle: unit.middle,
        })
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.units.iter().size_hint()
    }
}
impl ExactSizeIterator for LumaTransformPartitionUnits {}
