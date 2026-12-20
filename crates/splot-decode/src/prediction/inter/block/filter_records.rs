// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Inter block filter-record handoff.

use splot_core::headers::sequence::ChromaFormatIdc;

use super::tile::TileFilterRecords;
use super::*;
use crate::filters::deblock::{
    ChromaDeblockRecords, DeblockBlock, DeblockPredictionUnit, DeblockSubPuSize,
};
use crate::filters::wienerns_lr::{
    FilterRecordNeeds, FrameFilterRecords, WienerNsLrTxSkipTransformRecord,
};

impl TileFilterRecords {
    inter_fns! {
        pub(super) fn is_empty(&self) -> bool => self.deblock_blocks.is_empty() && self.chroma_deblock_blocks.is_empty() && self.tx_skip_records.is_empty();
        pub(super) fn clear(&mut self) => { self.deblock_blocks.clear(); self.chroma_deblock_blocks.clear(); self.tx_skip_records.clear(); };
        #[expect(clippy::too_many_arguments)]
        pub(super) fn record_inter_leaf(&mut self, frontier: &DecodeBlockFrontier, residual: Option<&InterResidual>, sub_pu_size: Option<DeblockSubPuSize>, qindex: u32, lossless: bool, chroma_format: ChromaFormatIdc, residual_blocks: &[InterResidualBlock]) -> Result<()> => {
            if !self.needs.any() { return Ok(()); }
            record_inter_deblock_leaf(frontier, residual, sub_pu_size, qindex, lossless, (&mut self.deblock_blocks, &mut self.chroma_deblock_blocks, &mut self.tx_skip_records), self.needs, chroma_format, residual_blocks)
        };
        pub(super) fn publish_into(&mut self, frame: &mut FrameFilterRecords) => {
            frame.tx_skip_records.append(&mut self.tx_skip_records);
            if self.needs.tx_skip && !self.needs.record_coded_skip {
                frame.tx_skip_records.extend(self.deblock_blocks.iter().filter(|b| !b.skipped()).map(DeblockBlock::coded_skip));
            }
            if let Some(lossless) = frame.lossless_grid.as_mut() { lossless.paint(&self.deblock_blocks, &self.chroma_deblock_blocks); }
            if let Some(d) = frame.direct_deblock_facts {
                d.paint_facts(&mut frame.deblock_grids.facts, &self.deblock_blocks, &self.chroma_deblock_blocks, false);
            } else if !frame.skip_deblock_blocks {
                frame.deblock_blocks.extend_from_slice(&self.deblock_blocks);
                frame.chroma_deblock_blocks.extend_from_slice(&self.chroma_deblock_blocks);
            }
            self.deblock_blocks.clear();
            self.chroma_deblock_blocks.clear();
        };
    }
}

inter_fns! {
    /// Records an inter leaf's deblocking and transform-skip records directly.
    #[expect(clippy::too_many_arguments)]
    pub fn record_inter_deblock_leaf(
        frontier: &DecodeBlockFrontier, residual: Option<&InterResidual>, sub_pu_size: Option<DeblockSubPuSize>,
        qindex: u32, lossless: bool,
        (deblock_blocks, chroma_deblock_blocks, tx_skip_records): (&mut Vec<DeblockBlock>, &mut ChromaDeblockRecords, &mut Vec<WienerNsLrTxSkipTransformRecord>),
        needs: FilterRecordNeeds, chroma_format: ChromaFormatIdc, residual_blocks: &[InterResidualBlock],
    ) -> Result<()> => {
        let ((row, col, size), qindex) = ((frontier.r, frontier.c, frontier.b_size), qindex as u16);
        let (sub_x, sub_y) = chroma_format.subsampling();
        let chroma_ref = frontier.chroma_ref_geometry();
        let luma_prediction = DeblockPredictionUnit::new(row, col);
        let chroma_prediction = DeblockPredictionUnit::new(chroma_ref.row(), chroma_ref.col());
        let chroma_size = || get_plane_residual_size(chroma_ref.size(), 1, sub_x, sub_y).ok_or_else(super::residual::residual_geometry_error);
        let Some(residual) = residual else {
            if needs.tx_skip {
                let [rows, cols] = size.num_4x4();
                tx_skip_records.push(WienerNsLrTxSkipTransformRecord { row: row as u16, col: col as u16, rows: rows as u8, cols: cols as u8, skip_flag: true, empty: true });
            }
            if !needs.deblock { return Ok(()); }
            record_skipped(deblock_blocks, luma_prediction, size, (false, false), (qindex, lossless, sub_pu_size))?;
            if frontier.has_chroma { record_skipped(chroma_deblock_blocks, chroma_prediction, chroma_size()?, (sub_x, sub_y), (qindex, lossless, sub_pu_size))?; }
            return Ok(());
        };
        if needs.deblock && frontier.has_chroma && (chroma_ref.row() != row || chroma_ref.col() != col || chroma_ref.size() != size) {
            let chroma_tx = super::residual::fixed_inter_residual_tx_size(chroma_size()?.index(), lossless)?;
            let [n4h, n4w] = chroma_ref.size().num_4x4();
            chroma_deblock_blocks.push(DeblockBlock { r: chroma_ref.row() as u16, c: chroma_ref.col() as u16, n4w: n4w as u8, n4h: n4h as u8, tx: chroma_tx as u8, flags: DeblockBlock::flags(Some(false), lossless), qindex, prediction: chroma_prediction, sub_pu_size });
        }
        for block in residual.blocks(residual_blocks).ok_or(DecodeHeaderStateError::InvalidInterResidualReconstruction)? {
            let tx = super::residual::tx_shape(usize::from(block.tx_size))?;
            if block.plane == ReconPlaneId::Y {
                let luma = DeblockBlock { r: block.y / MI_SIZE as u16, c: block.x / MI_SIZE as u16, n4w: tx.width4() as u8, n4h: tx.height4() as u8, tx: block.tx_size, flags: DeblockBlock::flags(Some(block.coeffs.eob() == 0), lossless), qindex, prediction: luma_prediction, sub_pu_size };
                needs.record_luma(deblock_blocks, tx_skip_records, luma);
            } else if needs.deblock && block.plane == ReconPlaneId::U
                && let Some(record) = crate::filters::wienerns_lr::chroma_transform_deblock_block(usize::from(block.x), usize::from(block.y), usize::from(block.tx_size), Some(tx), (u32::from(sub_x), u32::from(sub_y)), qindex, lossless)
            {
                chroma_deblock_blocks.push(DeblockBlock { prediction: chroma_prediction, sub_pu_size, ..record });
            }
        }
        Ok(())
    };

    fn record_skipped(records: &mut Vec<DeblockBlock>, prediction: DeblockPredictionUnit, size: BlockSize, (sub_x, sub_y): (bool, bool), (qindex, lossless, sub_pu_size): (u16, bool, Option<DeblockSubPuSize>)) -> Result<()> => {
        let tx_size = super::residual::fixed_inter_residual_tx_size(size.index(), lossless)?;
        let (tx, sx, sy) = (super::residual::tx_shape(tx_size)?, usize::from(sub_x), usize::from(sub_y));
        let (row, col, [height, width]) = (usize::from(prediction.base_r) >> sy, usize::from(prediction.base_c) >> sx, size.num_4x4());
        for y in crate::support::step_range(0..height, tx.height4()) {
            for x in crate::support::step_range(0..width, tx.width4()) {
                records.push(DeblockBlock { r: ((row + y) << sy) as u16, c: ((col + x) << sx) as u16, n4w: (tx.width4() << sx) as u8, n4h: (tx.height4() << sy) as u8, tx: tx_size as u8, flags: DeblockBlock::flags(None, lossless), qindex, prediction, sub_pu_size });
            }
        }
        Ok(())
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use splot_core::tables::conversion::TX_HEIGHT;

    #[test]
    fn skipped_64x128_420_chroma_keeps_one_transform_across_luma_chunks() {
        let mut records = ChromaDeblockRecords::default();
        let sub_pu = Some(DeblockSubPuSize::square(4));
        record_inter_deblock_leaf(
            &DecodeBlockFrontier::shared_leaf(128, 96, BlockSize::new(13).unwrap()),
            None,
            sub_pu,
            200,
            false,
            (&mut Vec::new(), &mut records, &mut Vec::new()),
            FilterRecordNeeds::ALL,
            ChromaFormatIdc::Yuv420,
            &[],
        )
        .unwrap();
        assert_eq!(records.len(), 1);
        let r = records[0];
        assert_eq!((r.r, r.c, r.n4h, r.n4w), (128, 96, 32, 16));
        assert_eq!((r.skipped(), r.qindex, r.sub_pu_size), (true, 200, sub_pu));
        assert_eq!(r.prediction, DeblockPredictionUnit::new(128, 96));
    }

    #[test]
    fn skipped_lossless_inter_blocks_record_4x4_transforms_for_deblocking() {
        let size = BlockSize::new(6).unwrap();
        let tx_height = |tx: u8| TX_HEIGHT[usize::from(tx)] as usize;
        for row in [4, 16] {
            for (above, below, luma, chroma) in [
                (true, false, 4, 4),
                (false, true, 4, 4),
                (true, true, 4, 4),
                (false, false, 16, 8),
            ] {
                let (mut luma_records, mut chroma_records) =
                    (Vec::new(), ChromaDeblockRecords::new());
                for (r, lossless) in [(row - 4, above), (row, below)] {
                    let mut skips = Vec::new();
                    record_inter_deblock_leaf(
                        &DecodeBlockFrontier::shared_leaf(r, 0, size),
                        None,
                        None,
                        100,
                        lossless,
                        (&mut luma_records, &mut chroma_records, &mut skips),
                        FilterRecordNeeds::ALL,
                        ChromaFormatIdc::Yuv420,
                        &[],
                    )
                    .unwrap();
                    assert_eq!(skips.len(), 1);
                    let skip = skips[0];
                    assert_eq!(
                        (usize::from(skip.row), skip.col, skip.rows, skip.cols),
                        (r, 0, 4, 4)
                    );
                    assert!(skip.skip_flag && skip.empty);
                }
                let size_at = |records: &[DeblockBlock], r: usize| {
                    let rec = records
                        .iter()
                        .find(|b| usize::from(b.r) <= r && r < usize::from(b.r + u16::from(b.n4h)))
                        .unwrap();
                    (tx_height(rec.tx), rec.lossless())
                };
                for (records, exp) in [(&luma_records, luma), (&chroma_records, chroma)] {
                    let ((prev, pl), (curr, cl)) =
                        (size_at(records, row - 1), size_at(records, row));
                    assert_eq!((pl, cl, prev.min(curr)), (above, below, exp));
                }
            }
        }
    }

    #[test]
    fn sub_pu_records_and_skip_only_ordering() {
        let mut unit = TileFilterRecords::default();
        let size = BlockSize::new(BLOCK_8X8).unwrap();
        let mut leaf = DecodeBlockFrontier::shared_leaf(0, 0, size);
        let mut frame = FrameFilterRecords::default();
        let sub_pu = Some(DeblockSubPuSize::square(4));
        for chroma in [false, true] {
            frame.clear();
            leaf.has_chroma = chroma;
            unit.record_inter_leaf(&leaf, None, sub_pu, 40, false, ChromaFormatIdc::Yuv420, &[])
                .unwrap();
            unit.publish_into(&mut frame);
            assert_eq!(
                (
                    frame.deblock_blocks.len(),
                    frame.deblock_blocks[0].sub_pu_size,
                    frame.chroma_deblock_blocks.first().map(|b| b.sub_pu_size)
                ),
                (1, sub_pu, chroma.then_some(sub_pu))
            );
        }
        frame.clear();
        unit.record_inter_leaf(
            &leaf,
            Some(&InterResidual::new(0..0)),
            sub_pu,
            40,
            false,
            ChromaFormatIdc::Yuv420,
            &[],
        )
        .unwrap();
        unit.publish_into(&mut frame);
        assert!(frame.deblock_blocks.is_empty() && frame.chroma_deblock_blocks.is_empty());

        let mut skip_unit = TileFilterRecords::default();
        skip_unit.needs.deblock = false;
        let blocks = [InterResidualBlock {
            plane: ReconPlaneId::Y,
            x: 8,
            y: 0,
            tx_size: 0,
            cctx_pair_delta: 0,
            coeffs: crate::bitstream::tile_payload::LumaCoeffBlock::empty(0, false),
        }];
        let coded = InterResidual::new(0..1);
        unit.needs.record_coded_skip = false;
        for tile in [&mut unit, &mut skip_unit] {
            for (col, sz, res) in [
                (0, size, None),
                (2, BlockSize::new(0).unwrap(), Some(&coded)),
                (4, size, None),
            ] {
                let leaf = DecodeBlockFrontier::shared_leaf(0, col, sz);
                tile.record_inter_leaf(
                    &leaf,
                    res,
                    None,
                    40,
                    false,
                    ChromaFormatIdc::Yuv420,
                    &blocks,
                )
                .unwrap();
            }
        }
        assert_eq!(unit.tx_skip_records.len(), 2);
        frame.clear();
        skip_unit.publish_into(&mut frame);
        let records: Vec<_> = frame
            .tx_skip_records
            .iter()
            .map(|r| (r.col, r.cols, r.skip_flag, r.empty))
            .collect();
        assert_eq!(
            records,
            [(0, 2, true, true), (2, 1, false, true), (4, 2, true, true)]
        );
        assert!(frame.deblock_blocks.is_empty() && frame.chroma_deblock_blocks.is_empty());
        let mut shared = FrameFilterRecords::default();
        unit.publish_into(&mut shared);
        shared.tx_skip_records.sort_by_key(|r| r.col);
        assert_eq!(shared.tx_skip_records, frame.tx_skip_records);
    }
}
