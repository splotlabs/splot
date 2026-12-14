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
    #[expect(clippy::too_many_arguments)]
    pub(super) fn record_inter_leaf(
        &mut self,
        frontier: &DecodeBlockFrontier,
        residual: Option<&InterResidual>,
        sub_pu_size: Option<DeblockSubPuSize>,
        qindex: u32,
        lossless: bool,
        chroma_format: ChromaFormatIdc,
        residual_blocks: &[InterResidualBlock],
    ) -> Result<()> {
        if !self.needs.any() {
            return Ok(());
        }
        let before = [self.deblock_blocks.len(), self.chroma_deblock_blocks.len()];
        record_inter_deblock_leaf(
            frontier,
            residual,
            sub_pu_size,
            qindex,
            lossless,
            (
                &mut self.deblock_blocks,
                &mut self.chroma_deblock_blocks,
                &mut self.tx_skip_records,
            ),
            self.needs,
            chroma_format,
            residual_blocks,
        )?;
        if sub_pu_size.is_some() {
            self.has_sub_pu[0] |= self.deblock_blocks.len() > before[0];
            self.has_sub_pu[1] |= self.chroma_deblock_blocks.len() > before[1];
        }
        Ok(())
    }

    pub(super) fn publish_into(&mut self, frame: &mut FrameFilterRecords) {
        if let Some(direct) = frame.direct_deblock_facts {
            frame.deblock_grids.paint_direct_facts(
                (direct.mi_rows, direct.mi_cols),
                direct.luma_active,
                direct.chroma_sub,
                &self.deblock_blocks,
                &self.chroma_deblock_blocks,
            );
        } else {
            frame.deblock_blocks.extend_from_slice(&self.deblock_blocks);
            frame
                .chroma_deblock_blocks
                .extend_from_slice(&self.chroma_deblock_blocks);
            frame.has_deblock_sub_pu[0] |= self.has_sub_pu[0];
            frame.has_deblock_sub_pu[1] |= self.has_sub_pu[1];
        }
        frame
            .tx_skip_records
            .extend_from_slice(&self.tx_skip_records);
        self.deblock_blocks.clear();
        self.chroma_deblock_blocks.clear();
        self.tx_skip_records.clear();
        self.has_sub_pu = [false; 2];
    }
}

/// Records an inter leaf's deblocking and transform-skip records directly.
#[expect(clippy::too_many_arguments)]
pub fn record_inter_deblock_leaf(
    frontier: &DecodeBlockFrontier,
    residual: Option<&InterResidual>,
    sub_pu_size: Option<DeblockSubPuSize>,
    qindex: u32,
    lossless: bool,
    (deblock_blocks, chroma_deblock_blocks, tx_skip_records): (
        &mut Vec<DeblockBlock>,
        &mut ChromaDeblockRecords,
        &mut Vec<WienerNsLrTxSkipTransformRecord>,
    ),
    needs: FilterRecordNeeds,
    chroma_format: ChromaFormatIdc,
    residual_blocks: &[InterResidualBlock],
) -> Result<()> {
    let (row, col, size) = (frontier.r, frontier.c, frontier.b_size);
    let qindex = qindex as u16;
    if !needs.deblock && residual.is_none() {
        if needs.tx_skip {
            tx_skip_records.push(WienerNsLrTxSkipTransformRecord::skipped_block(
                row as u16, col as u16, size,
            ));
        }
        return Ok(());
    }
    let (sub_x, sub_y) = chroma_format.subsampling();
    let chroma_subsampling = (u32::from(sub_x), u32::from(sub_y));
    let chroma_ref = frontier.chroma_ref_geometry();
    let luma_prediction =
        DeblockPredictionUnit::new(row, col, super::residual::max_tx_size(size.index())?);
    let chroma_prediction = DeblockPredictionUnit::new(
        chroma_ref.row(),
        chroma_ref.col(),
        super::residual::max_tx_size(chroma_ref.size().index())?,
    );
    let chroma_size = || {
        get_plane_residual_size(chroma_ref.size(), 1, sub_x, sub_y)
            .ok_or_else(super::residual::residual_geometry_error)
    };
    let Some(residual) = residual else {
        if needs.tx_skip {
            tx_skip_records.push(WienerNsLrTxSkipTransformRecord::skipped_block(
                row as u16, col as u16, size,
            ));
        }
        if !needs.deblock {
            return Ok(());
        }
        record_skipped(
            deblock_blocks,
            luma_prediction,
            size,
            (false, false),
            (qindex, lossless, sub_pu_size),
        )?;
        if frontier.has_chroma {
            record_skipped(
                chroma_deblock_blocks,
                chroma_prediction,
                chroma_size()?,
                (sub_x, sub_y),
                (qindex, lossless, sub_pu_size),
            )?;
        }
        return Ok(());
    };
    let inherited_chroma =
        chroma_ref.row() != row || chroma_ref.col() != col || chroma_ref.size() != size;
    if needs.deblock && frontier.has_chroma && inherited_chroma {
        let chroma_tx =
            super::residual::fixed_inter_residual_tx_size(chroma_size()?.index(), lossless)?;
        let [chroma_n4h, chroma_n4w] = chroma_ref.size().num_4x4();
        chroma_deblock_blocks.push(DeblockBlock {
            r: chroma_ref.row() as u16,
            c: chroma_ref.col() as u16,
            n4w: chroma_n4w as u8,
            n4h: chroma_n4h as u8,
            tx: chroma_tx as u8,
            skip: false,
            lossless,
            qindex,
            prediction: chroma_prediction,
            sub_pu_size,
        });
    }
    let blocks = residual
        .blocks(residual_blocks)
        .ok_or(DecodeHeaderStateError::InvalidInterResidualReconstruction)?;
    for block in blocks {
        let tx = super::residual::tx_shape(usize::from(block.tx_size))?;
        match block.plane {
            ReconPlaneId::Y => {
                let luma = DeblockBlock {
                    r: block.y / MI_SIZE as u16,
                    c: block.x / MI_SIZE as u16,
                    n4w: tx.width4() as u8,
                    n4h: tx.height4() as u8,
                    tx: block.tx_size,
                    skip: false,
                    lossless,
                    qindex,
                    prediction: luma_prediction,
                    sub_pu_size,
                };
                needs.record_luma(deblock_blocks, tx_skip_records, luma, block.coeffs.eob());
            }
            ReconPlaneId::U if needs.deblock => {
                if let Some(mut record) =
                    crate::filters::wienerns_lr::chroma_transform_deblock_block(
                        usize::from(block.x),
                        usize::from(block.y),
                        usize::from(block.tx_size),
                        Some(tx),
                        chroma_subsampling,
                        qindex,
                        lossless,
                    )
                {
                    record.prediction = chroma_prediction;
                    record.sub_pu_size = sub_pu_size;
                    chroma_deblock_blocks.push(record);
                }
            }
            ReconPlaneId::V | ReconPlaneId::U => {}
        }
    }
    Ok(())
}

fn record_skipped(
    records: &mut Vec<DeblockBlock>,
    prediction: DeblockPredictionUnit,
    size: BlockSize,
    (sub_x, sub_y): (bool, bool),
    (qindex, lossless, sub_pu_size): (u16, bool, Option<DeblockSubPuSize>),
) -> Result<()> {
    let tx_size = super::residual::fixed_inter_residual_tx_size(size.index(), lossless)?;
    let tx = super::residual::tx_shape(tx_size)?;
    let (sx, sy) = (usize::from(sub_x), usize::from(sub_y));
    let row = usize::from(prediction.base_r) >> sy;
    let col = usize::from(prediction.base_c) >> sx;
    let [height, width] = size.num_4x4();
    for y in crate::support::step_range(0..height, tx.height4()) {
        for x in crate::support::step_range(0..width, tx.width4()) {
            records.push(DeblockBlock {
                r: ((row + y) << sy) as u16,
                c: ((col + x) << sx) as u16,
                n4w: (tx.width4() << sx) as u8,
                n4h: (tx.height4() << sy) as u8,
                tx: tx_size as u8,
                skip: true,
                lossless,
                qindex,
                prediction,
                sub_pu_size,
            });
        }
    }
    Ok(())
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
        assert_eq!(
            (
                r.r,
                r.c,
                r.n4h,
                r.n4w,
                r.skip,
                r.qindex,
                r.prediction.base_r,
                r.prediction.base_c,
                r.sub_pu_size
            ),
            (128, 96, 32, 16, true, 200, 128, 96, sub_pu)
        );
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
                        (
                            usize::from(skip.row),
                            skip.col,
                            skip.rows,
                            skip.cols,
                            skip.skip_flag,
                            skip.empty
                        ),
                        (r, 0, 4, 4, true, true)
                    );
                }
                let size_at = |records: &[DeblockBlock], r: usize| {
                    let rec = records
                        .iter()
                        .find(|b| usize::from(b.r) <= r && r < usize::from(b.r + u16::from(b.n4h)))
                        .unwrap();
                    (tx_height(rec.tx), rec.lossless)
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
    fn sub_pu_flags_and_skip_only_ordering() {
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
                    frame.has_deblock_sub_pu,
                    frame.deblock_blocks.len(),
                    frame.deblock_blocks[0].sub_pu_size,
                    frame.chroma_deblock_blocks.is_empty()
                ),
                ([true, chroma], 1, sub_pu, !chroma)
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
        assert!(frame.deblock_blocks.is_empty() && frame.has_deblock_sub_pu == [false; 2]);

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
        for (col, sz, res) in [
            (0, size, None),
            (2, BlockSize::new(0).unwrap(), Some(&coded)),
            (4, size, None),
        ] {
            skip_unit
                .record_inter_leaf(
                    &DecodeBlockFrontier::shared_leaf(0, col, sz),
                    res,
                    None,
                    40,
                    false,
                    ChromaFormatIdc::Yuv420,
                    &blocks,
                )
                .unwrap();
        }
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
    }
}
