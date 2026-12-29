// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::filters::wienerns_lr::intrabc_records::IntrabcInfo;
use crate::pipeline::{general_intra::GeneralIntraReconScratch, inflight::RefFrameSlot};
use crate::prediction::inter::{BawpSyntax, InterBlock, InterIntraPrediction, MotionVector};
use crate::prediction::intra_edge::IntraEdgeCtx;
use crate::residual::pipeline::{self, RectChromaPlan, RectLumaPlan, ResidualPlanInput};
use crate::test_support::{lcg_next, minimal_intra_sequence_and_core, test_backend};
use crate::tile::block_context::{BlockCtx, BlockRect, TxShape};
use inter::find_mv_stack::{TemporalMvContext, TipReferencePair};
use splot_core::headers::frame::{self, RefSlotFacts, RefSlotState};
use splot_core::headers::sequence::ChromaFormatIdc;
use splot_recon::{
    DecodedFrameInfo, InterIntraMode, InterpolationFilter, OutputIndex, PixelFormat, PlaneId,
    PlaneRect, PlaneSize, ReferenceSlot, SharedFrame,
};
use tile_payload::{CoeffBlock, LumaCoeffBlock, SupportedChromaMode, TransformTool};

/// Frame width and height; every coded block is the 16x16 luma block at `(32, 32)`.
const SIZE: usize = 64;
const PLANES: [PlaneId; 3] = [PlaneId::Y, PlaneId::U, PlaneId::V];

type Planes = [Vec<u16>; 3];

macro_rules! helpers { ($($item:item)*) => { $($item)* }; }

helpers! {
    fn plane_rect(format: PixelFormat, plane: PlaneId) -> PlaneRect {
        let (sub_x, sub_y) = if plane == PlaneId::Y { (0, 0) } else { (format.subsampling_x(), format.subsampling_y()) };
        PlaneRect::new(0, 0, SIZE >> sub_x, SIZE >> sub_y).unwrap()
    }

    /// Noise with many samples at both ends of the 8-bit range.
    fn textured<T: CodecSample>(format: PixelFormat, mut seed: u64) -> CurrentFrameWorkspace<T> {
        let size = PlaneSize::new(SIZE, SIZE).unwrap();
        let info = DecodedFrameInfo::new(OutputIndex::new(0), BitDepth::Eight, format, size, plane_rect(format, PlaneId::Y)).unwrap();
        let mut workspace = CurrentFrameWorkspace::new(info, T::default()).unwrap();
        for plane in PLANES {
            let rect = plane_rect(format, plane);
            let samples: Vec<T> = (0..rect.width() * rect.height()).map(|_| {
                let noise = lcg_next(&mut seed) >> 8;
                T::try_from_u16(match noise % 6 { 0 => 0, 1 => 255, _ => 96 + (noise >> 8 & 63) as u16 }).unwrap()
            }).collect();
            workspace.write_rect_with(test_backend(), plane, rect, &samples, rect.width()).unwrap();
        }
        workspace
    }

    fn samples<T: CodecSample>(format: PixelFormat, workspace: &CurrentFrameWorkspace<T>) -> Planes {
        PLANES.map(|plane| workspace.rect_rows(plane, plane_rect(format, plane)).unwrap().flatten().map(|s| s.to_u16()).collect())
    }

    fn coeff_block(quant: &[i32], tool: TransformTool) -> LumaCoeffBlock {
        let len = quant.len() as u16;
        LumaCoeffBlock { eob: len, quant_len: len, tool, ..LumaCoeffBlock::empty(0, false) }
    }

    /// The frame after each block operation of [`CodecSample`], every one from the same texture.
    fn operation_results<T: CodecSample>(chroma: ChromaFormatIdc, format: PixelFormat) -> Vec<(String, Planes)> {
        let (backend, mv) = (test_backend(), |row, col| MotionVector { row, col });
        let untouched = samples(format, &textured::<T>(format, 1));
        let mut results = Vec::new();
        let mut check = |name: String, operation: &mut dyn FnMut(&mut CurrentFrameWorkspace<T>)| {
            let mut workspace = textured::<T>(format, 1);
            operation(&mut workspace);
            let result = samples(format, &workspace);
            assert!(result != untouched, "{format:?} {name}: no sample changed");
            results.push((name, result));
        };
        let small: Vec<i32> = (0..256).map(|i| [3, 0, -1, 0, 0, 2, -2][i % 7]).collect();
        let extreme: Vec<i32> = (0..256).map(|i| [32767, -32767, 1, 0, -32767][i % 5]).collect();
        let coefficients = [("none", &[][..]), ("small", &small), ("extreme", &extreme)];

        let rect = BlockRect::new(8, 8, TxShape::from_luma_4x4(4, 4).unwrap());
        let context = BlockCtx::new(rect, 16, 16, BitDepth::Eight, chroma).with_chroma_ref(rect);
        let intra_edge = IntraEdgeCtx { enable_ibp: true, enable_intra_edge_filter: true, above_smooth: false, left_smooth: false, chroma_above_smooth: false, chroma_left_smooth: false };
        let block_decoded = tile_payload::TileBlockDecodedState::new(3, 1, 1, 16, 16, 16).unwrap();
        let mut scratch = GeneralIntraReconScratch::default();
        for (luma_plan, chroma_mode) in [
            (RectLumaPlan::Dc { use_tcq: false }, SupportedChromaMode::Dc),
            (RectLumaPlan::Paeth { use_tcq: false }, SupportedChromaMode::Smooth),
            (RectLumaPlan::Directional { p_angle: 113, mrl: None, use_tcq: false }, SupportedChromaMode::Paeth),
        ] {
            let chroma_plan = Some(RectChromaPlan::Mode(chroma_mode, None));
            let mut plans = Vec::new();
            ResidualPlanInput::Rect { luma_plan, chroma_plan, luma_fsc_mode: false, luma_lossless_tx_size: None, lossless: false }
                .for_each_plan(context, &mut |plan| { plans.push(plan); Ok::<_, pipeline::ResidualPlanError>(()) }).unwrap();
            for ((name, quant), (plan, tool)) in coefficients.into_iter().flat_map(|c| [(0, TransformTool::None), (1, TransformTool::None), (1, TransformTool::Cctx(3))].map(|(i, tool)| (c, (plans[i], tool)))) {
                if quant.is_empty() && tool != TransformTool::None { continue; }
                let quant = &quant[..quant.len().min(16 * plan.tx.width4() * plan.tx.height4())];
                let blocks = [coeff_block(quant, tool), coeff_block(quant, TransformTool::None)];
                let pair = blocks.each_ref().map(|block| CoeffBlock::new(block, quant).unwrap());
                check(format!("intra {luma_plan:?} {:?} {tool:?} {name}", plan.plane_id), &mut |workspace| {
                    let luma_context = tile_payload::LumaTransformTypeContext::new(tile_payload::IntraYMode::Dc, 0);
                    let mut step = ReconStep { backend, frame: context.frame(), scratch: &mut scratch, workspace, qindex: 255, intra_edge, luma_context };
                    let reconstruct = |step: &mut ReconStep<'_, T>, pair: [CoeffBlock<'_>; 2]| if plan.plane_id == PlaneId::Y { T::reconstruct_intra_block(&plan, step, &block_decoded, pair[0], None) }
                    else { T::reconstruct_intra_chroma_pair(&plan, step, &block_decoded, pair) }.unwrap();
                    reconstruct(&mut step, pair);
                    let whole = samples(format, step.workspace);
                    *step.workspace = textured::<T>(format, 1);
                    reconstruct(&mut step, [CoeffBlock::EMPTY; 2]);
                    match (plan.plane_id, tool) {
                        (PlaneId::Y, _) => T::add_intra_residual(&plan, &mut step, &pair[..1]).unwrap(),
                        (_, TransformTool::Cctx(_)) => T::add_intra_residual(&plan, &mut step, &pair).unwrap(),
                        _ => for (plane_id, block) in [PlaneId::U, PlaneId::V].into_iter().zip(pair) { let mut plan = plan; plan.plane_id = plane_id; T::add_intra_residual(&plan, &mut step, &[block]).unwrap(); },
                    }
                    assert!(samples(format, step.workspace) == whole, "the residual over the prediction differs from the reconstruction");
                });
            }
        }

        let (mut sequence, mut core) = minimal_intra_sequence_and_core();
        core.order_hint = Some(4);
        let mut reference = InterReferenceState::<T>::with_slot_count(2).unwrap();
        reference.header_state = frame::ReferenceHeaderState::empty(2);
        for (slot, order_hint) in [(0, 3), (1, 5)] {
            reference.header_state.slots[slot] = RefSlotState::Valid(RefSlotFacts::minimal(SIZE as u32, SIZE as u32, order_hint));
            let frame = SharedFrame::new(textured::<T>(format, 7 + slot as u64).freeze(backend).unwrap());
            reference.put(ReferenceSlot::new(slot).unwrap(), RefFrameSlot::completed(frame)).unwrap();
        }
        let slots = [0, 1];
        let facts = block::compound_path::FrameRefFacts::new(&core, &reference, &slots, 2);
        let held = inter::hold_row_references(&reference, (&slots, &facts), |_| true);
        let lists = (&slots[..], &held);
        let frontier = tile_payload::DecodeBlockFrontier::shared_leaf(8, 8, tile_payload::BlockSize::new(6).unwrap());
        let place = |block| block::prediction::placed_inter_block_at(&frontier, (0, 0), (4, 4), true, block);
        let single = InterBlock {
            ref_frame0: 0, ref_frame1: None, mv: mv(-13, 22), mv1: mv(9, -30), interp: InterpolationFilter::EightTap, warp_params: [None, None],
            bawp: BawpSyntax::default(), interintra: None, compound_blend: mc::CompoundBlend::default(), optflow_distances: None, residual: None,
        };
        let compound = InterBlock { ref_frame1: Some(1), ..single.clone() };
        let weighted = InterBlock { compound_blend: mc::CompoundBlend::DiffWeighted { inverse: false }, ..compound.clone() };
        for (name, block) in [("single", &single), ("compound", &compound), ("weighted by difference", &weighted)] {
            check(format!("inter {name}"), &mut |workspace| {
                T::predict_inter_block(backend, &mut CurrentFrameSurface::Frame(workspace), &place(block.clone()), lists, &reference).unwrap();
            });
        }
        let mut interintra = block::interintra::InterIntraScratch::default();
        let bawp = BawpSyntax { enabled: true, chroma: true, avail_up: true, avail_left: true, ..BawpSyntax::default() };
        for (name, block) in [
            ("inter-intra", InterBlock { interintra: Some(InterIntraPrediction::SmoothMask { mode: InterIntraMode::Smooth }), ..single.clone() }),
            ("BAWP", InterBlock { bawp, ..single }),
        ] {
            let mut placed = place(block);
            placed.interintra_chroma = placed.block.interintra.is_some();
            check(format!("inter {name}"), &mut |workspace| {
                T::predict_inter_block_with_neighbours(backend, workspace, &mut interintra, &placed, (&block_decoded, true), lists, &reference).unwrap();
            });
        }
        let mut units = mc::RefinedUnits::default();
        for (refinemv, optflow_distances) in [((true, true), None), ((false, false), Some([1, -1])), ((true, true), Some([1, -1]))] {
            let placed = place(InterBlock { optflow_distances, ..compound.clone() });
            check(format!("refined {refinemv:?} {optflow_distances:?}"), &mut |workspace| {
                T::predict_refined_inter_block(backend, &mut CurrentFrameSurface::Frame(workspace), &mut units, &placed, refinemv, lists, &reference, true).unwrap();
            });
        }

        (sequence.inter.enable_refinemv, sequence.inter.enable_tip_refinemv) = (true, true);
        let tip_pair = TipReferencePair { past_ref: 0, future_ref: 1, past_offset: 1, future_offset: -1, ref_offset: 2 };
        let temporal = TemporalMvContext::with_tip_sample(16, 16, tip_pair, 5, 5, mv(48, -70)).unwrap();
        for (name, weight) in [("compound", 0), ("single", 3)] {
            let mut control = frame::InterControl::default();
            (control.tip_frame_mode, control.tip_global_wtd_index, control.opfl_refine_type) = (Some(frame::TipFrameMode::AsRef), Some(weight), Some(1));
            core.inter = Some(control);
            let (mut scratch, mut records) = (block::tip::TipReconstructScratch::default(), Vec::new());
            check(format!("TIP {name}"), &mut |workspace| {
                let plan = block::tip::TipFramePlan::new(workspace.info(), &temporal, &sequence, &core, &slots, &reference).unwrap();
                let references = plan.row_references(lists, &reference).unwrap();
                T::predict_tip_block(backend, &mut CurrentFrameSurface::Frame(workspace), &mut scratch, &mut records, &place(compound.clone()), &plan, &temporal, references, true).unwrap();
            });
            assert!(!records.is_empty());
        }

        let subsampling = (u32::from(format.subsampling_x()), u32::from(format.subsampling_y()));
        for (name, block_mv) in [("whole samples", mv(-128, -160)), ("fractions", mv(-131, -163))] {
            let info = IntrabcInfo { morph_pred: false, block_mv };
            let prediction = block::intrabc::IntrabcReconPrediction::derive(&core, &frontier, (true, true), 4, 4, info, subsampling, ByteOffset::new(0)).unwrap();
            let command = block::intrabc::IntrabcReconCommand::new(prediction, None, 0, 255, false, BitDepth::Eight);
            check(format!("IntraBC {name}"), &mut |workspace| T::predict_intrabc_block(backend, workspace, &command).unwrap());
        }

        for (name, quant) in &coefficients[1..] {
            for (planes, tool, pair) in [(&PLANES[..1], TransformTool::None, 0), (&PLANES[1..], TransformTool::None, 0), (&PLANES[1..], TransformTool::Cctx(3), 1)] {
                let quant = &quant[..64];
                let blocks: Vec<_> = planes.iter().zip([(pair, tool), (-pair, TransformTool::None)])
                    .map(|(&plane, (cctx_pair_delta, tool))| inter::InterResidualBlock { plane, x: 16, y: 16, tx_size: 1, cctx_pair_delta, coeffs: coeff_block(quant, tool) }).collect();
                let residual = inter::InterResidual::new(0..blocks.len());
                check(format!("inter residual {planes:?} {tool:?} {name}"), &mut |workspace| {
                    T::add_inter_residual(backend, &mut CurrentFrameSurface::Frame(workspace), &residual, &blocks, quant, 255, true, false, BitDepth::Eight).unwrap();
                });
            }
        }
        results
    }
}

/// Every block operation gives the same 8-bit samples in `u8` and in `u16`.
#[test]
fn block_operations_agree_between_sample_types() {
    for (chroma, format) in [
        (ChromaFormatIdc::Yuv420, PixelFormat::Yuv420),
        (ChromaFormatIdc::Yuv444, PixelFormat::Yuv444),
    ] {
        let wide = operation_results::<u16>(chroma, format);
        let narrow = operation_results::<u8>(chroma, format);
        for (i, ((name, eight), (_, sixteen))) in narrow.iter().zip(&wide).enumerate() {
            assert!(eight == sixteen, "{format:?} {name}");
            let same = narrow[..i].iter().find(|(_, earlier)| earlier == eight);
            assert_eq!(same.map(|(other, _)| other), None, "{format:?} {name}");
        }
    }
}
