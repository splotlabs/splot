// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Prediction and residual reconstruction handoffs for decoded frames.

mod directional;

#[cfg(feature = "block-evidence")]
use crate::block_evidence::{DecodeStage, stages};
use splot_core::simd::SimdBackend;
use splot_recon as sr;
use splot_recon::{
    BitDepth, CurrentFrameWorkspace, DpcmDirection, IntraBlockFrame, IntraDcEdges, IntraDipEdges,
    IntraPaethEdges, IntraPredictionScratchBuffer as ScratchBuf, IntraRectBlockSize,
    IntraSmoothEdges, IntraSmoothFrameRequest, IntraSmoothMode, PlaneId, PlaneRect, ReconError,
    ReconSample,
};

#[cfg(test)]
use crate::Result;
#[cfg(test)]
use crate::bitstream::tile_payload::LumaCoeffBlock;
use crate::bitstream::tile_payload::{
    CoeffBlock, GeneralIntraResidualError, LumaPalette, LumaTransformTypeContext, ResidualScratch,
    add_general_intra_coeff_block_residual_in_place_with as add_residual_in_place_with,
    reconstruct_general_intra_coeff_block_rect_into_frame_with as recon_into_frame_with,
    reconstruct_general_intra_coeff_block_rect_with_prediction_into_with as recon_with_pred_with,
};
pub(crate) use crate::prediction::chroma::cfl::reconstruct_general_intra_chroma_cfl_block_into;
pub(crate) use directional::*;

pub(super) type Res<T = ()> = core::result::Result<T, GeneralIntraResidualError>;
pub(super) type EdgePair<'a, T> = (Option<&'a [T]>, Option<&'a [T]>);

const MI_SIZE: usize = 4;
const MAX_DIP_EDGE_SAMPLES: usize = 80;
const SMOOTH_EDGE_CAPACITY: usize = 65;

pub_structs! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct IntraEdgeAvailability { pub(crate) above: bool, pub(crate) left: bool }
    #[derive(Clone, Copy)]
    pub(crate) struct IntraTarget {
        pub(crate) plane_id: PlaneId, pub(crate) x: usize, pub(crate) y: usize,
        pub(crate) size: IntraRectBlockSize, pub(crate) qindex: u32, pub(crate) use_tcq: bool,
        pub(crate) luma_context: Option<LumaTransformTypeContext>, pub(crate) dpcm: Option<DpcmDirection>,
        pub(crate) bit_depth: BitDepth,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub(crate) struct SmoothIntraPredictionRequest {
        pub(crate) plane_id: PlaneId, pub(crate) x: usize, pub(crate) y: usize,
        pub(crate) block_size: IntraRectBlockSize, pub(crate) mode: IntraSmoothMode,
        pub(crate) available_left_samples: Option<usize>, pub(crate) available_above_samples: Option<usize>,
        pub(crate) num4_above_right: usize, pub(crate) num4_below_left: usize, pub(crate) bit_depth: BitDepth,
    }
}

impl IntraEdgeAvailability {
    def_fns! {
        pub(crate) const fn new(above: bool, left: bool) -> Self => Self { above, left };
        pub(crate) const fn read_edge_available(self, above: bool) -> bool => if above { self.above } else { self.left };
        pub(crate) const fn available_sample_limits(self) -> (Option<usize>, Option<usize>) =>
            (if self.left { None } else { Some(0) }, if self.above { None } else { Some(0) });
    }
}

impl IntraTarget {
    def_fns! {
        #[inline]
        pub(crate) fn from_log2(plane_id: PlaneId, (x, y): (usize, usize), (log2_w, log2_h): (u32, u32), qindex: u32, bit_depth: BitDepth) -> Res<Self> => {
            let size = IntraRectBlockSize::new(u8::try_from(log2_w).unwrap_or(u8::MAX), u8::try_from(log2_h).unwrap_or(u8::MAX))?;
            Ok(Self { plane_id, x, y, size, qindex, use_tcq: false, luma_context: None, dpcm: None, bit_depth })
        };
        #[inline]
        pub(crate) const fn with_luma(mut self, use_tcq: bool, luma_context: Option<LumaTransformTypeContext>) -> Self => {
            self.use_tcq = use_tcq; self.luma_context = luma_context; self
        };
        #[inline]
        pub(crate) const fn with_dpcm(mut self, dpcm: Option<DpcmDirection>) -> Self => { self.dpcm = dpcm; self };
    }
}

#[cfg(test)]
pub(crate) fn new_general_intra_workspace<T: ReconSample>(
    w: usize,
    h: usize,
    bd: BitDepth,
    fmt: sr::PixelFormat,
) -> Result<CurrentFrameWorkspace<T>> {
    let info = sr::DecodedFrameInfo::new(
        sr::OutputIndex::new(0),
        bd,
        fmt,
        sr::PlaneSize::new(w, h)?,
        PlaneRect::new(0, 0, w, h)?,
    )?;
    Ok(CurrentFrameWorkspace::<T>::new(info, T::default())?)
}

#[cfg(test)]
#[expect(clippy::too_many_arguments)]
pub(crate) fn reconstruct_inter_block_residual_rect_into<T: ReconSample>(
    sink: &mut sr::CurrentFrameSurface<'_, '_, T>,
    block: CoeffBlock<'_>,
    plane_id: PlaneId,
    x: usize,
    y: usize,
    log2_w: u32,
    log2_h: u32,
    qindex: u32,
    use_tcq: bool,
    use_ddt: bool,
) -> Res {
    let bd = sink.info().bit_depth();
    let size = IntraRectBlockSize::new(
        u8::try_from(log2_w).unwrap_or(u8::MAX),
        u8::try_from(log2_h).unwrap_or(u8::MAX),
    )?;
    if block.eob == 0 {
        return Ok(());
    }
    crate::bitstream::tile_payload::with_residual_scratch(|scratch| {
        crate::test_support::with_auto_backend!(be => {
            crate::bitstream::tile_payload::reconstruct_inter_coeff_block_residual_rect_into_with(
                be, sink, scratch, block, plane_id, x, y, size, qindex, use_tcq, use_ddt, bd,
            )
        })
    })
}

def_fns! {
    const fn invalid_directional_edge_state() -> GeneralIntraResidualError => GeneralIntraResidualError::InvalidDirectionalEdgeState;
    #[inline] fn noneighbour_sample[T: ReconSample](val: u16) -> T => {
        debug_assert!(T::try_from_u16(val).is_ok(), "§7.13.2.1 fallback {val} out of range");
        T::try_from_u16(val).unwrap_or_default()
    };
    #[inline] fn noneighbour_above[T: ReconSample](bd: BitDepth) -> T => noneighbour_sample::<T>((1u16 << (bd.bits() - 1)) - 1);
    #[inline] pub(crate) fn noneighbour_left[T: ReconSample](bd: BitDepth) -> T => noneighbour_sample::<T>((1u16 << (bd.bits() - 1)) + 1);
    #[inline] fn noneighbour_corner[T: ReconSample](bd: BitDepth) -> T => noneighbour_sample::<T>(1u16 << (bd.bits() - 1));

    #[inline]
    fn fill_edge_from_neighbour[T: ReconSample](samples: &[T], edge: &mut [T], fallback: T) => {
        let copied = samples.len().min(edge.len());
        let (head, tail) = edge.split_at_mut(copied);
        head.copy_from_slice(&samples[..copied]); // splot-copy-ok: intra edge from its neighbour
        tail.fill(samples.last().copied().unwrap_or(fallback));
    };

    pub(crate) fn synth_edge['a, T: ReconSample](primary: Option<&'a [T]>, fallback: Option<&[T]>, default_fill: T, len: usize, synth: &'a mut [T; 128]) -> Res<&'a [T]> => {
        if let Some(edge) = primary { return edge.get(..len).ok_or_else(invalid_directional_edge_state); }
        let fill = fallback.and_then(|ev| ev.first().copied()).unwrap_or(default_fill);
        synth[..len.min(128)].fill(fill);
        synth.get(..len).ok_or_else(invalid_directional_edge_state)
    };

    #[inline]
    pub(super) fn load_edges['a, T: ReconSample](ws: &CurrentFrameWorkspace<T>, target: IntraTarget, avail: IntraEdgeAvailability, edges: &'a mut sr::CurrentFrameIntraEdges<T>) -> Res<EdgePair<'a, T>> => {
        ws.intra_dc_edges_for_rect_into(target.plane_id, target.x, target.y, target.size, edges)?;
        Ok((avail.left.then(|| edges.left_samples()).flatten(), avail.above.then(|| edges.above_samples()).flatten()))
    };

    fn stored_run[T: ReconSample](ws: &CurrentFrameWorkspace<T>, plane_id: PlaneId, (px, py): (usize, usize), (wid, hgt): (usize, usize)) -> Option<&[T]> => {
        let plane = ws.plane(plane_id).ok()?;
        let st = plane.storage_size();
        if px + wid > st.width() || py + hgt > st.height() { return None; }
        let stride = plane.stride_samples();
        let start = py.checked_sub(plane.origin_y())? * stride + px;
        plane.samples().get(start..start + (hgt - 1) * stride + wid)
    };

    fn gather_row_clamped[T: ReconSample](ws: &CurrentFrameWorkspace<T>, plane_id: PlaneId, (px, py): (usize, usize), limit: usize, out: &mut [T]) -> core::result::Result<(), ReconError> => {
        let Some(last) = out.len().checked_sub(1) else { return Ok(()); };
        let first = px.min(limit);
        let wid = px.saturating_add(last).min(limit) - first + 1;
        let fill = |row: &[T], out: &mut [T]| {
            let (copied, filled) = out.split_at_mut(wid.min(out.len()));
            copied.copy_from_slice(&row[..copied.len()]); // splot-copy-ok: gather a bounded intra edge run
            if let Some(&val) = row.get(wid - 1) { filled.fill(val); }
        };
        if let Some(row) = stored_run(ws, plane_id, (first, py), (wid, 1)) { fill(row, out); return Ok(()); }
        for row in ws.rect_rows(plane_id, PlaneRect::new(first, py, wid, 1)?)? { fill(row, out); }
        Ok(())
    };

    fn gather_column_clamped[T: ReconSample](ws: &CurrentFrameWorkspace<T>, plane_id: PlaneId, (px, py): (usize, usize), limit: usize, out: &mut [T]) -> core::result::Result<(), ReconError> => {
        let Some(last) = out.len().checked_sub(1) else { return Ok(()); };
        let first = py.min(limit);
        let hgt = py.saturating_add(last).min(limit) - first + 1;
        let (copied, filled) = out.split_at_mut(hgt.min(out.len()));
        if let Some(col) = stored_run(ws, plane_id, (px, first), (1, hgt)) {
            let stride = ws.plane(plane_id)?.stride_samples();
            for (row, slot) in copied.iter_mut().enumerate() { if let Some(&val) = col.get(row * stride) { *slot = val; } }
        } else {
            for (slot, row) in copied.iter_mut().zip(ws.rect_rows(plane_id, PlaneRect::new(px, first, 1, hgt)?)?) { *slot = row[0]; }
        }
        if let Some(&val) = copied.last() { filled.fill(val); }
        Ok(())
    };

    #[cfg(feature = "block-evidence")]
    #[inline]
    fn record_pred_evidence[T: ReconSample](target: IntraTarget, eob: u16, samples: &[T], stride: usize) => {
        if let Some(rect) = stages::block_rect(target.x, target.y, target.size) {
            stages::transform_samples(DecodeStage::Prediction, target.plane_id, Some(rect), true, |px, py| samples.get(py * stride + px).map(|val| i32::from(val.to_u16())));
            if eob == 0 { stages::skip_residual(target.plane_id, Some(rect)); }
        }
    };

    #[inline]
    pub(crate) fn add_residual_if_nonzero[T: ReconSample](be: SimdBackend, ws: &mut CurrentFrameWorkspace<T>, sc: &mut ResidualScratch, block: CoeffBlock<'_>, tg: IntraTarget) -> Res => {
        if block.eob != 0 {
            add_residual_in_place_with(be, ws, sc, block, tg.plane_id, tg.x, tg.y, tg.size, tg.qindex, tg.use_tcq, tg.luma_context, tg.dpcm, tg.bit_depth)?;
        }
        Ok(())
    };

    fn build_mrl_luma_prediction[T: ReconSample](be: SimdBackend, ws: &mut CurrentFrameWorkspace<T>, size: IntraRectBlockSize, blend_secondary: bool, mut predict: impl FnMut(&CurrentFrameWorkspace<T>, bool, &mut [T]) -> Res) -> Res<Vec<T>> => {
        let mut pred = ws.take_intra_prediction_buffer(ScratchBuf::Primary, PlaneId::Y, size.sample_count())?;
        predict(ws, false, &mut pred)?;
        if blend_secondary && (size.width() != 4 || size.height() != 4) {
            let mut sec = ws.take_intra_prediction_buffer(ScratchBuf::Secondary, PlaneId::Y, size.sample_count())?;
            let res = predict(ws, true, &mut sec).and_then(|()| sr::average_intra_predictions_with(be, &mut pred, &sec).map_err(Into::into));
            ws.recycle_intra_prediction_buffer(ScratchBuf::Secondary, sec);
            res?;
        }
        Ok(pred)
    };

    pub(crate) fn write_intra_prediction_block[T: ReconSample](be: SimdBackend, ws: &mut CurrentFrameWorkspace<T>, sc: &mut ResidualScratch, block: CoeffBlock<'_>, pred: Vec<T>, tg: IntraTarget) -> Res => {
        let res = commit_intra_prediction(be, ws, sc, block, &pred, tg);
        ws.recycle_intra_prediction_buffer(ScratchBuf::Primary, pred);
        res
    };

    #[inline]
    pub(crate) fn predict_intra_in_frame[T: ReconSample](be: SimdBackend, ws: &mut CurrentFrameWorkspace<T>, sc: &mut ResidualScratch, block: CoeffBlock<'_>, tg: IntraTarget, predict: impl FnOnce(&mut [T], usize) -> Res) -> Res<bool> => {
        let predicted = ws.with_rect_block_rows_mut(tg.plane_id, tg.x, tg.y, tg.size, |rows| {
            let (samples, stride) = rows.prediction_target();
            let res = predict(samples, stride);
            #[cfg(feature = "block-evidence")]
            if res.is_ok() { record_pred_evidence(tg, block.eob, samples, stride); }
            res
        })?;
        if predicted.is_none() { return Ok(false); }
        add_residual_if_nonzero(be, ws, sc, block, tg)?;
        Ok(true)
    };

    #[inline]
    pub(crate) fn predict_intra_block[T: ReconSample](be: SimdBackend, ws: &mut CurrentFrameWorkspace<T>, sc: &mut ResidualScratch, block: CoeffBlock<'_>, tg: IntraTarget, predict: impl Fn(&mut [T], usize) -> Res) -> Res => {
        if predict_intra_in_frame(be, ws, sc, block, tg, &predict)? { return Ok(()); }
        let mut pred = ws.take_intra_prediction_buffer(ScratchBuf::Primary, tg.plane_id, tg.size.sample_count())?;
        predict(&mut pred, tg.size.width())?;
        write_intra_prediction_block(be, ws, sc, block, pred, tg)
    };

    pub(crate) fn commit_intra_prediction[T: ReconSample](be: SimdBackend, ws: &mut CurrentFrameWorkspace<T>, sc: &mut ResidualScratch, block: CoeffBlock<'_>, pred: &[T], tg: IntraTarget) -> Res => {
        #[cfg(feature = "block-evidence")]
        record_pred_evidence(tg, block.eob, pred, tg.size.width());
        if block.eob == 0 { return ws.write_rect_block_with(be, tg.plane_id, tg.x, tg.y, tg.size, pred).map_err(Into::into); }
        if recon_into_frame_with(be, ws, sc, block, pred, tg.plane_id, tg.x, tg.y, tg.size, tg.qindex, tg.use_tcq, tg.luma_context, tg.dpcm, tg.bit_depth)? { return Ok(()); }
        let mut out = ws.take_intra_prediction_buffer(ScratchBuf::Secondary, tg.plane_id, tg.size.sample_count())?;
        let res = recon_with_pred_with(
            be, ws.kernels(), sc, block, pred, &mut out, tg.qindex, tg.plane_id,
            u32::from(tg.size.log2_width()), u32::from(tg.size.log2_height()), tg.use_tcq, tg.luma_context, tg.dpcm, tg.bit_depth,
            #[cfg(feature = "block-evidence")] Some((tg.x, tg.y)),
        ).and_then(|()| ws.write_rect_block_with(be, tg.plane_id, tg.x, tg.y, tg.size, &out).map_err(Into::into));
        ws.recycle_intra_prediction_buffer(ScratchBuf::Secondary, out);
        res
    };

    #[cfg(feature = "block-evidence")]
    #[inline]
    fn observe_dc[T: ReconSample](frame: &IntraBlockFrame<'_, T>, tg: IntraTarget, av: IntraEdgeAvailability) => {
        use crate::block_evidence::{PredictionOperand, PredictionOperation};
        stages::prediction(|sel| {
            let Some(blk) = stages::block_rect(tg.x, tg.y, tg.size) else { return; };
            if sel.plane != tg.plane_id || !sel.inside(blk) { return; }
            match (av.left, av.above) {
                (true, false) if tg.x > 0 => {
                    let mut col = [T::default(); 64];
                    let Some(edge) = col.get_mut(..blk.height()) else { return; };
                    if frame.left_column(edge) == edge.len() {
                        sel.record(blk, PredictionOperation::DcLeft { shift: tg.size.log2_height() }, edge.iter().enumerate().map(|(idx, val)| PredictionOperand { x: tg.x - 1, y: tg.y + idx, value: val.to_u16() }));
                    }
                }
                (false, true) if tg.y > 0 => if let Some(edge) = frame.above_row().get(..blk.width()) {
                    sel.record(blk, PredictionOperation::DcAbove { shift: tg.size.log2_width() }, edge.iter().enumerate().map(|(idx, val)| PredictionOperand { x: tg.x + idx, y: tg.y - 1, value: val.to_u16() }));
                },
                _ => {}
            }
        });
    };

    pub(crate) fn reconstruct_dc_block[T: ReconSample](be: SimdBackend, ws: &mut CurrentFrameWorkspace<T>, sc: &mut ResidualScratch, block: CoeffBlock<'_>, tg: IntraTarget, ibp_dc: bool, av: IntraEdgeAvailability) -> Res => {
        if ws.with_intra_block_frame(tg.plane_id, tg.x, tg.y, tg.size, |frame| {
            #[cfg(feature = "block-evidence")]
            if !ibp_dc { observe_dc(frame, tg, av); }
            frame.predict_dc_with(be, tg.size, tg.bit_depth, [av.left, av.above], ibp_dc)
        })?.is_some() {
            #[cfg(feature = "block-evidence")]
            if let Some(rect) = stages::block_rect(tg.x, tg.y, tg.size) {
                stages::surface_prediction(&sr::CurrentFrameSurface::Frame(ws), tg.plane_id, rect);
                if block.eob == 0 { stages::skip_residual(tg.plane_id, Some(rect)); }
            }
            return add_residual_if_nonzero(be, ws, sc, block, tg);
        }
        let mut edges = sr::CurrentFrameIntraEdges::default();
        let (left, above) = load_edges(ws, tg, av, &mut edges)?;
        let dc_edges = IntraDcEdges::new(left, above);
        let wid = tg.size.width();
        predict_intra_block(be, ws, sc, block, tg, |out, stride| {
            if ibp_dc { sr::predict_intra_ibp_dc_rect_into_with(be, tg.bit_depth, tg.size, dc_edges, out, stride)?; }
            else {
                let dc = sr::predict_intra_dc_rect_value(tg.bit_depth, tg.size, dc_edges)?;
                for row in out.chunks_mut(stride) { let len = wid.min(row.len()); row[..len].fill(dc); }
            }
            Ok(())
        })
    };

    pub(crate) fn reconstruct_luma_palette_block[T: ReconSample](be: SimdBackend, ws: &mut CurrentFrameWorkspace<T>, sc: &mut ResidualScratch, block: CoeffBlock<'_>, tg: IntraTarget, palette: LumaPalette, color_map: &[u8]) -> Res => {
        let expected = tg.size.sample_count();
        if color_map.len() != expected { return Err(GeneralIntraResidualError::PredictionLength { expected, actual: color_map.len() }); }
        let mut pred = ws.take_intra_prediction_buffer(ScratchBuf::Primary, PlaneId::Y, expected)?;
        let fill = sr::predict_intra_palette_into_with(be, ws.kernels(), &palette.colors(), color_map, &mut pred).map_err(GeneralIntraResidualError::from).and_then(|max_idx| {
            let idx = usize::from(max_idx);
            if idx < palette.size() { Ok(()) } else { Err(GeneralIntraResidualError::PaletteColorIndex { color_index: idx, palette_size: palette.size() }) }
        });
        if let Err(err) = fill { ws.recycle_intra_prediction_buffer(ScratchBuf::Primary, pred); return Err(err); }
        write_intra_prediction_block(be, ws, sc, block, pred, tg)
    };

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn reconstruct_smooth_block[T: ReconSample](be: SimdBackend, ws: &mut CurrentFrameWorkspace<T>, sc: &mut ResidualScratch, block: CoeffBlock<'_>, tg: IntraTarget, mode: IntraSmoothMode, (num4_above_right, num4_below_left): (usize, usize), av: IntraEdgeAvailability) -> Res => {
        let frame_req = IntraSmoothFrameRequest { size: tg.size, mode, above: av.above, left: av.left, above_right: num4_above_right > 0, below_left: num4_below_left > 0, bit_depth: tg.bit_depth };
        if ws.predict_intra_smooth_in_frame_with(be, tg.plane_id, tg.x, tg.y, frame_req)? { return add_residual_if_nonzero(be, ws, sc, block, tg); }
        let (available_left_samples, available_above_samples) = av.available_sample_limits();
        let req = SmoothIntraPredictionRequest { plane_id: tg.plane_id, x: tg.x, y: tg.y, block_size: tg.size, mode, available_left_samples, available_above_samples, num4_above_right, num4_below_left, bit_depth: tg.bit_depth };
        let edges = smooth_prediction_edges(ws, req)?;
        predict_intra_block(be, ws, sc, block, tg, |out, stride| predict_smooth_from_edges(be, req, &edges, out, stride))
    };

    pub(crate) fn predict_intra_smooth_over_available_edges_into[T: ReconSample](be: SimdBackend, ws: &CurrentFrameWorkspace<T>, req: SmoothIntraPredictionRequest, pred: &mut [T]) -> Res => {
        let edges = smooth_prediction_edges(ws, req)?;
        predict_smooth_from_edges(be, req, &edges, pred, req.block_size.width())
    };

    fn predict_smooth_from_edges[T: ReconSample](be: SimdBackend, req: SmoothIntraPredictionRequest, [left_edge, above_edge]: &[[T; SMOOTH_EDGE_CAPACITY]; 2], out: &mut [T], stride: usize) -> Res => {
        let sz = req.block_size;
        sr::predict_intra_smooth_rect_into_with(be, req.bit_depth, sz, req.mode, IntraSmoothEdges::new(&left_edge[..=sz.height()], &above_edge[..=sz.width()]), out, stride)?;
        Ok(())
    };

    fn smooth_prediction_edges[T: ReconSample](ws: &CurrentFrameWorkspace<T>, req: SmoothIntraPredictionRequest) -> Res<[[T; SMOOTH_EDGE_CAPACITY]; 2]> => {
        let (wid, hgt) = (req.block_size.width(), req.block_size.height());
        let mut edges = sr::CurrentFrameIntraEdges::default();
        ws.intra_dc_edges_for_rect_into(req.plane_id, req.x, req.y, req.block_size, &mut edges)?;
        let left_len = req.available_left_samples.unwrap_or_else(|| edges.left_samples().map_or(0, <[T]>::len));
        let above_len = req.available_above_samples.unwrap_or_else(|| edges.above_samples().map_or(0, <[T]>::len));
        let left = edges.left_samples().map(|sl| &sl[..left_len.min(sl.len())]);
        let above = edges.above_samples().map(|sl| &sl[..above_len.min(sl.len())]);
        let st = ws.plane(req.plane_id)?.storage_size();
        let corner_far = |cond: bool, (sx, sy): (usize, usize)| -> Res<Option<T>> {
            Ok(if cond && sx < st.width() && sy < st.height() { Some(ws.reconstructed_sample(req.plane_id, sx, sy)?) } else { None })
        };
        let above_right = req.y.checked_sub(1).map_or(Ok(None), |sy| corner_far(above_len >= wid && above.is_some_and(|sl| !sl.is_empty()) && req.num4_above_right > 0, (req.x.saturating_add(wid), sy)))?;
        let bottom_left = req.x.checked_sub(1).map_or(Ok(None), |sx| corner_far(left_len >= hgt && left.is_some_and(|sl| !sl.is_empty()) && req.num4_below_left > 0, (sx, req.y.saturating_add(hgt))))?;
        let mut out = [[T::default(); SMOOTH_EDGE_CAPACITY]; 2];
        let (fb_left, fb_above) = (noneighbour_left::<T>(req.bit_depth), noneighbour_above::<T>(req.bit_depth));
        let fill_side = |edge: &mut [T], prim: Option<&[T]>, other: Option<&[T]>, len: usize, copy_fb: T, empty_fb: T| {
            if let Some(sl) = prim.filter(|sl| !sl.is_empty()) { fill_edge_from_neighbour(sl, &mut edge[..(len + 1).min(SMOOTH_EDGE_CAPACITY)], copy_fb); }
            else { edge.fill(other.filter(|sl| !sl.is_empty()).and_then(|sl| sl.first().copied()).unwrap_or(empty_fb)); }
        };
        fill_side(&mut out[0], left, above, hgt, fb_left, fb_left);
        fill_side(&mut out[1], above, left, wid, fb_left, fb_above);
        if let Some(val) = above_right { out[1][wid] = val; }
        if let Some(val) = bottom_left { out[0][hgt] = val; }
        Ok(out)
    };

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn reconstruct_luma_dip_block[T: ReconSample](be: SimdBackend, ws: &mut CurrentFrameWorkspace<T>, sc: &mut ResidualScratch, block: CoeffBlock<'_>, tg: IntraTarget, dip_mode: u8, dip_transpose: bool, far: (usize, usize), av: IntraEdgeAvailability) -> Res => {
        let (wid, hgt) = (tg.size.width(), tg.size.height());
        let (mut above_buf, mut left_buf) = ([T::default(); MAX_DIP_EDGE_SAMPLES], [T::default(); MAX_DIP_EDGE_SAMPLES]);
        let (above_len, left_len) = (wid + (wid >> 2), hgt + (hgt >> 2));
        let readable = ((wid + far.0 * MI_SIZE).min(above_len), (hgt + far.1 * MI_SIZE).min(left_len));
        let in_frame = ws.with_intra_block_frame(PlaneId::Y, tg.x, tg.y, tg.size, |frame| {
            let Some((left, top_left)) = gather_dip_edges(frame, av, readable, tg.bit_depth, [&mut above_buf[..above_len], &mut left_buf[..left_len]]) else { return Ok(false); };
            let (row, out, stride) = frame.above_row_and_target();
            let above = match row.get(..readable.0.min(row.len())) { Some(row) if av.above => row, _ => &above_buf[..above_len] };
            sr::predict_intra_dip_rect_into_with(be, tg.bit_depth, tg.size, usize::from(dip_mode), dip_transpose, IntraDipEdges::new(&left_buf[..left], above, top_left), out, stride)?;
            Ok::<_, GeneralIntraResidualError>(true)
        })?;
        if in_frame == Some(true) { return add_residual_if_nonzero(be, ws, sc, block, tg); }
        let (left, above, top_left) = dip_reference_edges(ws, (tg.x, tg.y), (wid, hgt), far, av, tg.bit_depth, &mut above_buf, &mut left_buf)?;
        predict_intra_block(be, ws, sc, block, tg, |out, stride| sr::predict_intra_dip_rect_into_with(be, tg.bit_depth, tg.size, usize::from(dip_mode), dip_transpose, IntraDipEdges::new(left, above, top_left), out, stride).map_err(Into::into))
    };

    #[expect(clippy::too_many_arguments)]
    fn dip_reference_edges['a, T: ReconSample](ws: &CurrentFrameWorkspace<T>, (px, py): (usize, usize), (wid, hgt): (usize, usize), (num4_ar, num4_bl): (usize, usize), av: IntraEdgeAvailability, bd: BitDepth, above_buf: &'a mut [T; MAX_DIP_EDGE_SAMPLES], left_buf: &'a mut [T; MAX_DIP_EDGE_SAMPLES]) -> Res<(&'a [T], &'a [T], T)> => {
        let inv = invalid_directional_edge_state;
        let resolve = |flag: bool, coord: usize| if flag { coord.checked_sub(1).map(Some) } else { Some(None) };
        let (above_row, left_col) = resolve(av.above, py).zip(resolve(av.left, px)).ok_or_else(inv)?;
        let st = ws.plane(PlaneId::Y)?.storage_size();
        let collect = |above: bool, out: &mut [T]| -> Res {
            let (fixed, st_len, start, init_len, extra) = if above { (above_row, st.width(), px, wid, num4_ar) } else { (left_col, st.height(), py, hgt, num4_bl) };
            let fixed = fixed.ok_or_else(inv)?;
            let readable = init_len.saturating_add(extra * MI_SIZE).min(out.len());
            let limit = start.checked_add(readable).and_then(|end| end.min(st_len).checked_sub(1)).filter(|&lim| lim >= start).ok_or_else(inv)?;
            if above { gather_row_clamped(ws, PlaneId::Y, (start, fixed), limit, out)?; } else { gather_column_clamped(ws, PlaneId::Y, (fixed, start), limit, out)?; }
            Ok(())
        };
        let above_sl = above_buf.get_mut(..wid + (wid >> 2)).ok_or_else(inv)?;
        if av.above { collect(true, above_sl)?; } else if let Some(lc) = left_col { above_sl.fill(ws.reconstructed_sample(PlaneId::Y, lc, py)?); } else { above_sl.fill(noneighbour_above::<T>(bd)); }
        let left_sl = left_buf.get_mut(..hgt + (hgt >> 2)).ok_or_else(inv)?;
        if av.left { collect(false, left_sl)?; } else if let Some(ar) = above_row { left_sl.fill(ws.reconstructed_sample(PlaneId::Y, px, ar)?); } else { left_sl.fill(noneighbour_left::<T>(bd)); }
        let top_left = match (above_row, left_col) {
            (Some(ar), Some(lc)) => ws.reconstructed_sample(PlaneId::Y, lc, ar)?,
            (Some(ar), None) => ws.reconstructed_sample(PlaneId::Y, px, ar)?,
            (None, Some(lc)) => ws.reconstructed_sample(PlaneId::Y, lc, py)?,
            (None, None) => noneighbour_corner::<T>(bd),
        };
        Ok((left_sl, above_sl, top_left))
    };

    fn gather_dip_edges[T: ReconSample](frame: &IntraBlockFrame<'_, T>, av: IntraEdgeAvailability, (above_read, left_read): (usize, usize), bd: BitDepth, [above, left]: [&mut [T]; 2]) -> Option<(usize, T)> => {
        let row = frame.above_row();
        let first_above = if av.above { if above_read.min(row.len()) == 0 { return None; } row.first().copied() } else { None };
        let (left_len, first_left) = if av.left {
            let read = left_read.min(left.len());
            let copied = frame.left_column(&mut left[..read]);
            if copied < read.min(frame.left_extent()) || copied == 0 { return None; }
            (copied, Some(left[0]))
        } else { left.fill(first_above.unwrap_or_else(|| noneighbour_left::<T>(bd))); (left.len(), None) };
        if !av.above { above.fill(first_left.unwrap_or_else(|| noneighbour_above::<T>(bd))); }
        let top_left = match (first_above, first_left) {
            (Some(_), Some(_)) => frame.top_left()?,
            (Some(first), None) | (None, Some(first)) => first,
            (None, None) => noneighbour_corner::<T>(bd),
        };
        Some((left_len, top_left))
    };

    pub(crate) fn reconstruct_paeth_block[T: ReconSample](be: SimdBackend, ws: &mut CurrentFrameWorkspace<T>, sc: &mut ResidualScratch, block: CoeffBlock<'_>, tg: IntraTarget, av: IntraEdgeAvailability) -> Res => {
        let mut edges = sr::CurrentFrameIntraEdges::default();
        let (left_src, above_src) = load_edges(ws, tg, av, &mut edges)?;
        let (mut above_synth, mut left_synth) = ([T::default(); 128], [T::default(); 128]);
        let above = synth_edge(above_src, left_src, noneighbour_above(tg.bit_depth), tg.size.width(), &mut above_synth)?;
        let left = synth_edge(left_src, above_src, noneighbour_left(tg.bit_depth), tg.size.height(), &mut left_synth)?;
        let top_left = match (above_src, left_src) {
            (Some(_), Some(_)) => {
                let (Some(cx), Some(cy)) = (tg.x.checked_sub(1), tg.y.checked_sub(1)) else { return Err(invalid_directional_edge_state()); };
                ws.reconstructed_sample(tg.plane_id, cx, cy)?
            }
            (Some(edge), None) | (None, Some(edge)) => edge.first().copied().unwrap_or_else(|| noneighbour_corner(tg.bit_depth)),
            (None, None) => noneighbour_corner(tg.bit_depth),
        };
        let kernels = ws.kernels();
        predict_intra_block(be, ws, sc, block, tg, |out, stride| sr::predict_intra_paeth_rect_into_with(be, kernels, tg.bit_depth, tg.size, IntraPaethEdges::new(left, above, top_left), out, stride).map_err(Into::into))
    };
}

#[cfg(test)]
#[path = "reconstruct_tests.rs"]
mod tests;
