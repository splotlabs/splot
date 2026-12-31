// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_recon::PlaneId;

use super::{BlockDecodeContext, DecodeBlockFrontier, EntryState, LeafSlot};
use crate::block_evidence::{
    BlockEvidenceTile, BlockPrediction, DecodedTransformUnit, TransformCoefficientContext,
};
use crate::prediction::inter::{InterResidual, InterResidualBlock};

inter_fns! {
    #[cold]
    pub(super) fn observe_leaf(evidence: BlockEvidenceTile<'_>, context: &BlockDecodeContext<'_>, frontier: &DecodeBlockFrontier) => {
        let Some(entry) = context.sink.entries.last() else { return; };
        let coeff_ctx = |qindex, segment_id| TransformCoefficientContext {
            arena: context.sink.residual_arena, qindex, segment_id, bit_depth: context.sink.params.bit_depth,
        };
        if let EntryState::Intra(cmd) = &entry.state && evidence.wants_transforms() {
            cmd.record_transforms(context.arena, evidence, frontier, &coeff_ctx(cmd.qindex(), cmd.segment_id()));
        }
        let residual = match entry.slot(context.sink.slots) {
            Some(LeafSlot::PendingInter(cmd)) => {
                let qindex = u32::from(cmd.qindex);
                if evidence.wants_blocks() {
                    evidence.record_block(frontier, context.evidence_parent, cmd.segment_id, qindex, cmd.prediction(context.sink.core, &context.sink.params.ref_facts));
                }
                cmd.residual.as_ref().map(|r| (r, qindex, cmd.segment_id))
            }
            Some(LeafSlot::PendingIntrabc(idx)) => context.sink.intrabc_pending.get(*idx as usize).and_then(|cmd| {
                if evidence.wants_blocks() {
                    evidence.record_block(frontier, context.evidence_parent, cmd.segment_id, cmd.qindex, BlockPrediction::IntraBlockCopy);
                }
                cmd.residual.as_ref().map(|r| (r, cmd.qindex, cmd.segment_id))
            }),
            _ => None,
        };
        if evidence.wants_transforms() && let Some((residual, qindex, segment_id)) = residual {
            residual.record_transforms(context.sink.residual_blocks, evidence, frontier, &coeff_ctx(qindex, segment_id));
        }
    };
}

impl InterResidual {
    inter_fns! {
        fn record_transforms(&self, arena: &[InterResidualBlock], evidence: BlockEvidenceTile<'_>, frontier: &DecodeBlockFrontier, context: &TransformCoefficientContext<'_>) => {
            let blocks = &arena[self.block_range.start as usize..self.block_range.end as usize];
            for (index, unit) in blocks.iter().enumerate() {
                let cctx_u = if unit.cctx_pair_delta < 0 {
                    index.checked_add_signed(isize::from(unit.cctx_pair_delta)).and_then(|u| blocks.get(u)).map(|u| &u.coeffs)
                } else { (unit.plane == PlaneId::U).then_some(&unit.coeffs) };
                evidence.record_transform(frontier, &DecodedTransformUnit {
                    plane: unit.plane, x: usize::from(unit.x), y: usize::from(unit.y),
                    tx_size: unit.tx_size, coeffs: &unit.coeffs, cctx_u,
                }, context);
            }
        };
    }
}
