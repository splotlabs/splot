// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Directional, MRL, IBP, cardinal, and chroma-mode intra reconstruction entries.

use core::ops::{Deref, DerefMut};

use splot_core::simd::SimdBackend;
use splot_recon as sr;
use splot_recon::{
    BitDepth, CurrentFrameWorkspace, IntraCardinalDirection, IntraDirectionalAngle,
    IntraDirectionalAngleEdges, IntraDirectionalAngleIdifEdges, IntraMiddleDirectionalAngle,
    IntraMiddleDirectionalAngleEdges, IntraMiddleDirectionalAngleIdifEdges, IntraRectBlockSize,
    IntraSmoothMode, PlaneId, ReconError, ReconSample,
};

use super::{
    IntraEdgeAvailability, Res, add_residual_if_nonzero, commit_mrl_luma_block,
    fill_edge_from_neighbour, gather_column_clamped, gather_row_clamped,
    invalid_directional_edge_state as inv_edge, load_edges, noneighbour_above, noneighbour_corner,
    noneighbour_left, predict_blended_block, predict_intra_block, reconstruct_dc_block,
    reconstruct_paeth_block, reconstruct_smooth_block, resize_intra_scratch, synth_edge,
};
use crate::bitstream::tile_payload::{BlockTarget, CoeffBlock, SupportedChromaMode as Cm};
use crate::pipeline::general_intra::GeneralIntraReconScratch;

const ONE_SIDED_IDIF_EDGE_CAPACITY: usize = 138;
const TWO_SIDED_MIDDLE_IDIF_EDGE_CAPACITY: usize = 135;

gen_structs! { pub(crate) struct IdifEdge[T: ReconSample, const N: usize] { samples: [T; N], len: usize } }

pub(crate) type OneSidedIdifEdge<T> = IdifEdge<T, ONE_SIDED_IDIF_EDGE_CAPACITY>;
type TwoSidedMiddleIdifEdge<T> = IdifEdge<T, TWO_SIDED_MIDDLE_IDIF_EDGE_CAPACITY>;
type MiddleEdge<T> = IdifEdge<T, 65>;

impl<T: ReconSample, const N: usize> IdifEdge<T, N> {
    def_fns! {
        fn empty() -> Self => Self { samples: [T::default(); N], len: 0 };
        fn resize(&mut self, len: usize) -> Res => if len > N { Err(inv_edge()) } else { self.len = len; Ok(()) };
    }
}

impl<T: ReconSample, const N: usize> Deref for IdifEdge<T, N> {
    type Target = [T];
    def_fns! { fn deref(&self) -> &Self::Target => &self.samples[..self.len]; }
}

impl<T: ReconSample, const N: usize> DerefMut for IdifEdge<T, N> {
    def_fns! { fn deref_mut(&mut self) -> &mut Self::Target => &mut self.samples[..self.len]; }
}

pub_structs! {
    #[derive(Clone, Copy, Debug, Default)]
    pub(crate) struct OneSidedEdgeFilter { pub strength: u8, pub num_px: usize, pub corner_opposite: Option<u16> }
    #[derive(Clone, Copy, Debug, Default)]
    pub(crate) struct OneSidedMrl { pub(crate) mrl_index: usize, pub(crate) above_mrl_index: usize, pub(crate) secondary_mrl: bool }
    #[derive(Clone, Copy, Debug)]
    pub(crate) struct IbpSecondary { pub second_angle: u16, pub edge_filter: OneSidedEdgeFilter, pub num4_far: usize }
    #[derive(Clone, Copy, Debug, Default)]
    pub(crate) struct TwoSidedMiddleEdgeFilters { pub above: OneSidedEdgeFilter, pub left: OneSidedEdgeFilter }
}

def_fns! {
    #[inline] fn sub_or_inv(val: usize, delta: usize) -> Res<usize> => val.checked_sub(delta).ok_or_else(inv_edge);
    #[inline] fn idif_edges[T: ReconSample](above: bool, idif: &OneSidedIdifEdge<T>) -> IntraDirectionalAngleIdifEdges<'_, T> =>
        if above { IntraDirectionalAngleIdifEdges::above(idif) } else { IntraDirectionalAngleIdifEdges::left(idif) };

    pub(crate) fn reconstruct_one_sided_block[T: ReconSample](be: SimdBackend, ws: &mut CurrentFrameWorkspace<T>, scratch: &mut GeneralIntraReconScratch<T>, block: CoeffBlock<'_>, tg: BlockTarget, p_angle: u16, above: bool, num4_far: usize, mrl: OneSidedMrl, av: IntraEdgeAvailability, edge_filter: OneSidedEdgeFilter) -> Res => {
        let is_luma = matches!(tg.plane_id, PlaneId::Y);
        if !is_luma && mrl.mrl_index != 0 { return Err(inv_edge()); }
        let angle = IntraDirectionalAngle::try_from_p_angle(p_angle)?;
        let (wid, hgt) = (tg.size.width(), tg.size.height());
        let build_edge = |cur: &CurrentFrameWorkspace<T>, cur_mrl: OneSidedMrl, flt: OneSidedEdgeFilter, idif: &mut OneSidedIdifEdge<T>| {
            build_one_sided_idif_edge_for_side(be, cur, tg.plane_id, (tg.x, tg.y), (wid, hgt), above, num4_far, (cur_mrl.mrl_index, if is_luma { cur_mrl.above_mrl_index } else { 0 }), av, tg.bit_depth, flt, idif)
        };
        let blend = is_luma && mrl.secondary_mrl && (wid != 4 || hgt != 4);
        if blend {
            let sec = resize_intra_scratch(&mut scratch.intra_prediction, PlaneId::Y, tg.size.sample_count())?;
            let mut idif = IdifEdge::empty();
            build_edge(ws, OneSidedMrl::default(), OneSidedEdgeFilter::default(), &mut idif)?;
            sr::predict_intra_directional_angle_rect_one_sided_idif_into_with(be, tg.bit_depth, tg.size, angle, idif_edges(above, &idif), 0, sec, wid)?;
        }
        let mut idif = IdifEdge::empty();
        build_edge(ws, mrl, if blend { OneSidedEdgeFilter::default() } else { edge_filter }, &mut idif)?;
        commit_mrl_luma_block(be, ws, scratch, block, tg, blend, |out, stride| {
            if is_luma {
                sr::predict_intra_directional_angle_rect_one_sided_idif_into_with(be, tg.bit_depth, tg.size, angle, idif_edges(above, &idif), mrl.mrl_index, out, stride)?;
            } else {
                let run = &idif[2..2 + wid + hgt];
                let edges = if above { IntraDirectionalAngleEdges::above(run) } else { IntraDirectionalAngleEdges::left(run) };
                sr::predict_intra_directional_angle_rect_into_with(be, tg.bit_depth, tg.size, angle, edges, out, stride)?;
            }
            Ok(())
        })
    };

    #[inline(never)]
    pub(crate) fn reconstruct_one_sided_ibp_luma_block[T: ReconSample](be: SimdBackend, ws: &mut CurrentFrameWorkspace<T>, scratch: &mut GeneralIntraReconScratch<T>, block: CoeffBlock<'_>, tg: BlockTarget, p_angle: u16, primary_far: usize, primary_filter: OneSidedEdgeFilter, secondary: IbpSecondary, av: IntraEdgeAvailability) -> Res => {
        let (wid, hgt) = (tg.size.width(), tg.size.height());
        let zone1 = p_angle < 90;
        let ((above_far, above_flt), (left_far, left_flt)) = if zone1 { ((primary_far, primary_filter), (secondary.num4_far, secondary.edge_filter)) } else { ((secondary.num4_far, secondary.edge_filter), (primary_far, primary_filter)) };
        let build_side = |above: bool, far: usize, flt: OneSidedEdgeFilter, idif: &mut OneSidedIdifEdge<T>| build_one_sided_idif_edge_for_side(be, ws, PlaneId::Y, (tg.x, tg.y), (wid, hgt), above, far, (0, 0), av, tg.bit_depth, flt, idif);
        let (mut above_idif, mut left_idif) = (IdifEdge::empty(), IdifEdge::empty());
        build_side(true, above_far, above_flt, &mut above_idif)?;
        build_side(false, left_far, left_flt, &mut left_idif)?;
        let (above, left) = (IntraDirectionalAngleIdifEdges::above(&above_idif), IntraDirectionalAngleIdifEdges::left(&left_idif));
        let (prim_edges, sec_edges) = if zone1 { (above, left) } else { (left, above) };
        let sec = resize_intra_scratch(&mut scratch.intra_prediction, PlaneId::Y, wid * hgt)?;
        sr::predict_intra_directional_angle_rect_one_sided_idif_into_with(be, tg.bit_depth, tg.size, IntraDirectionalAngle::try_from_p_angle(secondary.second_angle)?, sec_edges, 0, sec, wid)?;
        let prim_angle = IntraDirectionalAngle::try_from_p_angle(p_angle)?;
        predict_blended_block(be, ws, scratch, block, tg, |out, stride, sec| {
            sr::predict_intra_directional_angle_rect_one_sided_idif_into_with(be, tg.bit_depth, tg.size, prim_angle, prim_edges, 0, out, stride)?;
            sr::apply_ibp_dr_blend_rect_strided_with(be, tg.size, p_angle, out, stride, sec).map_err(Into::into)
        })
    };

    pub(crate) fn reconstruct_cardinal_block[T: ReconSample](be: SimdBackend, ws: &mut CurrentFrameWorkspace<T>, scratch: &mut GeneralIntraReconScratch<T>, block: CoeffBlock<'_>, tg: BlockTarget, dir: IntraCardinalDirection, av: IntraEdgeAvailability) -> Res => {
        if av.read_edge_available(matches!(dir, IntraCardinalDirection::Vertical)) && ws.with_intra_block_frame(tg.plane_id, tg.x, tg.y, tg.size, |frame| {
            match dir {
                IntraCardinalDirection::Vertical => {
                    let (row, out, stride) = frame.above_row_and_target();
                    let Some(above) = row.get(..tg.size.width()) else { return Ok::<_, crate::bitstream::tile_payload::GeneralIntraResidualError>(false); };
                    sr::predict_intra_cardinal_directional_rect_into(be, tg.bit_depth, tg.size, dir, IntraDirectionalAngleEdges::above(above), out, stride)?;
                }
                IntraCardinalDirection::Horizontal => {
                    let mut lb = [T::default(); 64];
                    let Some(left) = lb.get_mut(..tg.size.height()) else { return Ok(false); };
                    if frame.left_column(left) != left.len() { return Ok(false); }
                    let (out, stride) = frame.target();
                    sr::predict_intra_cardinal_directional_rect_into(be, tg.bit_depth, tg.size, dir, IntraDirectionalAngleEdges::left(left), out, stride)?;
                }
            }
            Ok(true)
        })? == Some(true) { return add_residual_if_nonzero(be, ws, &mut scratch.residual, block, tg); }
        reconstruct_cardinal_block_fallback(be, ws, scratch, block, tg, dir, av)
    };
    #[cold] #[inline(never)]
    fn reconstruct_cardinal_block_fallback[T: ReconSample](be: SimdBackend, ws: &mut CurrentFrameWorkspace<T>, scratch: &mut GeneralIntraReconScratch<T>, block: CoeffBlock<'_>, tg: BlockTarget, dir: IntraCardinalDirection, av: IntraEdgeAvailability) -> Res => {
        let mut edges = sr::CurrentFrameIntraEdges::default();
        let (left, above) = load_edges(ws, tg, av, &mut edges)?;
        let mut synth = [T::default(); 128];
        let card_edges = match dir {
            IntraCardinalDirection::Vertical => IntraDirectionalAngleEdges::above(synth_edge(above, left, noneighbour_above(tg.bit_depth), tg.size.width(), &mut synth)?),
            IntraCardinalDirection::Horizontal => IntraDirectionalAngleEdges::left(synth_edge(left, above, noneighbour_left(tg.bit_depth), tg.size.height(), &mut synth)?),
        };
        predict_intra_block(be, ws, scratch, block, tg, |out, stride| sr::predict_intra_cardinal_directional_rect_into(be, tg.bit_depth, tg.size, dir, card_edges, out, stride).map_err(Into::into))
    };

    fn build_cardinal_luma_mrl_edge['a, T: ReconSample](ws: &CurrentFrameWorkspace<T>, tg: BlockTarget, dir: IntraCardinalDirection, (mrl_idx, above_idx): (usize, usize), av: IntraEdgeAvailability, buf: &'a mut [T; 64]) -> Res<IntraDirectionalAngleEdges<'a, T>> => {
        let st = ws.plane(PlaneId::Y)?.storage_size();
        let vert = matches!(dir, IntraCardinalDirection::Vertical);
        let edge = &mut buf[..if vert { tg.size.width() } else { tg.size.height() }];
        let row = || sub_or_inv(tg.y, 1 + above_idx);
        let col = || sub_or_inv(tg.x, 1 + mrl_idx);
        match (vert, av.above, av.left) {
            (true, true, _) => gather_row_clamped(ws, PlaneId::Y, (tg.x, row()?), st.width().saturating_sub(1), edge)?,
            (false, _, true) => gather_column_clamped(ws, PlaneId::Y, (col()?, tg.y), st.height().saturating_sub(1), edge)?,
            (true, false, true) => edge.fill(ws.reconstructed_sample(PlaneId::Y, col()?, tg.y)?),
            (false, true, false) => edge.fill(ws.reconstructed_sample(PlaneId::Y, tg.x, row()?)?),
            (true, false, false) => edge.fill(noneighbour_above::<T>(tg.bit_depth)),
            (false, false, false) => edge.fill(noneighbour_left::<T>(tg.bit_depth)),
        }
        Ok(if vert { IntraDirectionalAngleEdges::above(edge) } else { IntraDirectionalAngleEdges::left(edge) })
    };

    #[inline(never)]
    pub(crate) fn reconstruct_cardinal_mrl_luma_block[T: ReconSample](be: SimdBackend, ws: &mut CurrentFrameWorkspace<T>, scratch: &mut GeneralIntraReconScratch<T>, block: CoeffBlock<'_>, tg: BlockTarget, dir: IntraCardinalDirection, mrl: OneSidedMrl, av: IntraEdgeAvailability) -> Res => {
        let blend = mrl.secondary_mrl && (tg.size.width() != 4 || tg.size.height() != 4);
        if blend {
            let sec = resize_intra_scratch(&mut scratch.intra_prediction, PlaneId::Y, tg.size.sample_count())?;
            let mut edge = [T::default(); 64];
            let edges = build_cardinal_luma_mrl_edge(ws, tg, dir, (0, 0), av, &mut edge)?;
            sr::predict_intra_cardinal_directional_rect_into(be, tg.bit_depth, tg.size, dir, edges, sec, tg.size.width())?;
        }
        let mut edge = [T::default(); 64];
        let edges = build_cardinal_luma_mrl_edge(ws, tg, dir, (mrl.mrl_index, mrl.above_mrl_index), av, &mut edge)?;
        commit_mrl_luma_block(be, ws, scratch, block, tg, blend, |out, stride| sr::predict_intra_cardinal_directional_rect_into(be, tg.bit_depth, tg.size, dir, edges, out, stride).map_err(Into::into))
    };

    pub(crate) fn build_one_sided_idif_edge_for_side[T: ReconSample](be: SimdBackend, ws: &CurrentFrameWorkspace<T>, plane_id: PlaneId, (px, py): (usize, usize), (wid, hgt): (usize, usize), above: bool, num4_far: usize, (mrl_idx, above_mrl_idx): (usize, usize), av: IntraEdgeAvailability, bd: BitDepth, flt: OneSidedEdgeFilter, edge: &mut OneSidedIdifEdge<T>) -> Res => {
        let (has_prim, has_opp) = if above { (av.above, av.left) } else { (av.left, av.above) };
        if !has_prim {
            let (corner_val, fill_val) = if !has_opp {
                (noneighbour_corner::<T>(bd), if above { noneighbour_above::<T>(bd) } else { noneighbour_left::<T>(bd) })
            } else {
                let (fx, fy) = if above { (sub_or_inv(px, mrl_idx + 1)?, py) } else { (px, sub_or_inv(py, 1).and_then(|row| sub_or_inv(row, above_mrl_idx))?) };
                let fb = ws.reconstructed_sample(plane_id, fx, fy)?;
                (fb, fb)
            };
            return build_one_sided_idif_edge(be, (wid, hgt), mrl_idx, flt, 1, edge, |buf| { buf.fill(fill_val); buf[0] = corner_val; Ok(()) });
        }
        let st = ws.plane(plane_id)?.storage_size();
        let (max_axis, start, prim_len) = if above { (sub_or_inv(st.width(), 1)?, px, wid) } else { (sub_or_inv(st.height(), 1)?, py, hgt) };
        let lim = prim_len.checked_add(num4_far.saturating_mul(4)).and_then(|val| val.checked_sub(1)).and_then(|val| start.checked_add(val)).map_or(max_axis, |val| val.min(max_axis));
        if above {
            let ar = sub_or_inv(py, 1).and_then(|row| sub_or_inv(row, above_mrl_idx))?;
            let lead = usize::from(has_opp && px > 0);
            build_one_sided_idif_edge(be, (wid, hgt), mrl_idx, flt, lead, edge, |buf| gather_row_clamped(ws, plane_id, (px - lead, ar), lim, buf))
        } else {
            let lc = sub_or_inv(px, 1).and_then(|col| sub_or_inv(col, mrl_idx))?;
            let lead = usize::from(has_opp);
            let top = sub_or_inv(py, lead)?;
            build_one_sided_idif_edge(be, (wid, hgt), mrl_idx, flt, lead, edge, |buf| gather_column_clamped(ws, plane_id, (lc, top), lim, buf))
        }
    };

    /// Builds the edge from `in_edge`, which also fills `lead` (0 or 1) corner samples before it.
    fn build_one_sided_idif_edge[T: ReconSample](be: SimdBackend, (wid, hgt): (usize, usize), mrl_idx: usize, flt: OneSidedEdgeFilter, lead: usize, edge: &mut OneSidedIdifEdge<T>, in_edge: impl FnOnce(&mut [T]) -> core::result::Result<(), ReconError>) -> Res => {
        let (max_base, edge_len) = wid.checked_add(hgt).and_then(|val| val.checked_sub(1)).and_then(|val| val.checked_add(mrl_idx.checked_mul(2)?)).and_then(|mb| Some((mb, mb.checked_add(5)?))).ok_or_else(inv_edge)?;
        edge.resize(edge_len)?;
        in_edge(&mut edge.samples[2 - lead..max_base + 3])?;
        if lead == 0 { edge.samples[1] = edge.samples[2]; }
        finalize_idif_edge(be, edge, max_base, flt)
    };

    fn finalize_idif_edge[T: ReconSample](be: SimdBackend, edge: &mut [T], max_base: usize, flt: OneSidedEdgeFilter) -> Res => {
        if let Some(opp) = flt.corner_opposite {
            let (corner, own0) = (edge.get(1).ok_or_else(inv_edge)?.to_u16(), edge.get(2).ok_or_else(inv_edge)?.to_u16());
            edge[1] = T::try_from_u16(sr::filter_intra_edge_corner(opp, corner, own0))?;
        }
        if flt.num_px > 0 && let Some(win) = edge.get_mut(1..) { sr::apply_intra_edge_filter_with(be, win, flt.num_px, flt.strength)?; }
        edge[0] = edge[1];
        let last = edge[max_base + 2];
        if let Some(slot) = edge.get_mut(max_base + 3) { *slot = last; }
        if let Some(slot) = edge.get_mut(max_base + 4) { *slot = last; }
        Ok(())
    };

    pub(crate) fn reconstruct_middle_block[T: ReconSample](be: SimdBackend, ws: &mut CurrentFrameWorkspace<T>, scratch: &mut GeneralIntraReconScratch<T>, block: CoeffBlock<'_>, tg: BlockTarget, p_angle: u16, av: IntraEdgeAvailability, flts: TwoSidedMiddleEdgeFilters) -> Res => {
        let (wid, hgt) = (tg.size.width(), tg.size.height());
        let angle = IntraMiddleDirectionalAngle::try_from_p_angle(p_angle)?;
        let (mut left_idif, mut above_idif) = (IdifEdge::empty(), IdifEdge::empty());
        if av.left && av.above && tg.x > 0 && tg.y > 0 {
            let (lc, ar) = (tg.x - 1, tg.y - 1);
            let st = ws.plane(tg.plane_id)?.storage_size();
            let (max_x, max_y) = (st.width().saturating_sub(1), sub_or_inv(st.height(), 1)?);
            let corner = ws.reconstructed_sample(tg.plane_id, lc, ar)?;
            build_two_sided_middle_idif_edge(be, wid, flts.above, corner, &mut above_idif, |buf| gather_row_clamped(ws, tg.plane_id, (tg.x, ar), max_x, buf))?;
            build_two_sided_middle_idif_edge(be, hgt, flts.left, corner, &mut left_idif, |buf| gather_column_clamped(ws, tg.plane_id, (lc, tg.y), max_y, buf))?;
        } else {
            let mut edges = sr::CurrentFrameIntraEdges::default();
            let (left_src, above_src) = load_edges(ws, tg, av, &mut edges)?;
            if (av.left && left_src.is_none()) || (av.above && above_src.is_none()) { return Err(inv_edge()); }
            let (left, above) = build_directional_middle_rect_edges(left_src, above_src, av, wid, hgt, tg.bit_depth)?;
            let make = |present: bool, src: &MiddleEdge<T>, len: usize, flt: OneSidedEdgeFilter, out: &mut TwoSidedMiddleIdifEdge<T>| {
                if present {
                    build_two_sided_middle_idif_edge(be, len, flt, src[0], out, |edge| {
                        edge.copy_from_slice(&src[1..=len]); // splot-copy-ok: seed a bounded IDIF edge from prepared samples
                        Ok(())
                    })
                } else { extend_one_middle_idif_edge(src, tg.bit_depth, out) }
            };
            make(av.left, &left, hgt, flts.left, &mut left_idif)?;
            make(av.above, &above, wid, flts.above, &mut above_idif)?;
        }
        predict_intra_block(be, ws, scratch, block, tg, |out, stride| {
            if matches!(tg.plane_id, PlaneId::Y) {
                sr::predict_intra_middle_directional_angle_rect_idif_into_with(be, tg.bit_depth, tg.size, angle, IntraMiddleDirectionalAngleIdifEdges::both(&left_idif, &above_idif), 0, out, stride)?;
            } else {
                sr::predict_intra_middle_directional_angle_rect_into_with(be, tg.bit_depth, tg.size, angle, IntraMiddleDirectionalAngleEdges::both(&left_idif[1..hgt + 2], &above_idif[1..wid + 2]), out, stride)?;
            }
            Ok(())
        })
    };

    #[inline(never)]
    pub(crate) fn reconstruct_middle_luma_mrl_block[T: ReconSample](be: SimdBackend, ws: &mut CurrentFrameWorkspace<T>, scratch: &mut GeneralIntraReconScratch<T>, block: CoeffBlock<'_>, tg: BlockTarget, p_angle: u16, mrl: OneSidedMrl, is_sb_boundary: bool, av: IntraEdgeAvailability) -> Res => {
        let blend = mrl.secondary_mrl && (tg.size.width() != 4 || tg.size.height() != 4);
        if blend {
            let sec = resize_intra_scratch(&mut scratch.intra_prediction, PlaneId::Y, tg.size.sample_count())?;
            let (mut left_idif, mut above_idif) = (IdifEdge::empty(), IdifEdge::empty());
            let angle = build_middle_luma_mrl_edges(ws, p_angle, (tg.x, tg.y), tg.size, (0, 0), false, av, tg.bit_depth, &mut left_idif, &mut above_idif)?;
            sr::predict_intra_middle_directional_angle_rect_idif_into_with(be, tg.bit_depth, tg.size, angle, IntraMiddleDirectionalAngleIdifEdges::both(&left_idif, &above_idif), 0, sec, tg.size.width())?;
        }
        let (mut left_idif, mut above_idif) = (IdifEdge::empty(), IdifEdge::empty());
        let angle = build_middle_luma_mrl_edges(ws, p_angle, (tg.x, tg.y), tg.size, (mrl.mrl_index, mrl.above_mrl_index), is_sb_boundary, av, tg.bit_depth, &mut left_idif, &mut above_idif)?;
        commit_mrl_luma_block(be, ws, scratch, block, tg, blend, |out, stride| sr::predict_intra_middle_directional_angle_rect_idif_into_with(be, tg.bit_depth, tg.size, angle, IntraMiddleDirectionalAngleIdifEdges::both(&left_idif, &above_idif), mrl.mrl_index, out, stride).map_err(Into::into))
    };

    fn build_middle_luma_mrl_edges[T: ReconSample](ws: &CurrentFrameWorkspace<T>, p_angle: u16, (px, py): (usize, usize), size: IntraRectBlockSize, (mrl_idx, above_mrl_idx): (usize, usize), is_sb_boundary: bool, av: IntraEdgeAvailability, bd: BitDepth, left_idif: &mut TwoSidedMiddleIdifEdge<T>, above_idif: &mut TwoSidedMiddleIdifEdge<T>) -> Res<IntraMiddleDirectionalAngle> => {
        let (wid, hgt) = (size.width(), size.height());
        let angle = IntraMiddleDirectionalAngle::try_from_p_angle(p_angle)?;
        let st = ws.plane(PlaneId::Y)?.storage_size();
        let (max_x, max_y) = (sub_or_inv(st.width(), 1)?, sub_or_inv(st.height(), 1)?);
        match (av.above, av.left) {
            (true, have_left) => {
                let ar = sub_or_inv(py, 1 + above_mrl_idx)?;
                let lim_x = px.saturating_add(wid.saturating_sub(1)).min(max_x);
                build_middle_mrl_idif(
                    wid, mrl_idx, above_idif,
                    &mut |neg| { if have_left { gather_row_clamped(ws, PlaneId::Y, (sub_or_inv(px, neg.len())?, ar), px - 1, neg)?; } else { neg.fill(ws.reconstructed_sample(PlaneId::Y, px, ar)?); } Ok(()) },
                    &mut |pos| Ok(gather_row_clamped(ws, PlaneId::Y, (px, ar), lim_x, pos)?),
                )?;
                if have_left {
                    let lc = sub_or_inv(px, 1 + mrl_idx)?;
                    let lim_y = py.saturating_add(hgt.saturating_sub(1)).min(max_y);
                    build_middle_mrl_idif(
                        hgt, mrl_idx, left_idif,
                        &mut |neg| {
                            let prev_y = sub_or_inv(py, 1)?;
                            if is_sb_boundary { neg.fill(ws.reconstructed_sample(PlaneId::Y, lc, prev_y)?); }
                            else { gather_column_clamped(ws, PlaneId::Y, (lc, sub_or_inv(py, neg.len())?), prev_y, neg)?; }
                            Ok(())
                        },
                        &mut |pos| Ok(gather_column_clamped(ws, PlaneId::Y, (lc, py), lim_y, pos)?),
                    )?;
                } else { let seed = ws.reconstructed_sample(PlaneId::Y, px, ar)?; filled_middle_mrl_idif(hgt, mrl_idx, seed, seed, left_idif)?; }
            }
            (false, true) => {
                let lc = sub_or_inv(px, 1 + mrl_idx)?;
                let seed = ws.reconstructed_sample(PlaneId::Y, lc, py)?;
                let lim_y = py.saturating_add(hgt.saturating_sub(1)).min(max_y);
                filled_middle_mrl_idif(wid, mrl_idx, seed, seed, above_idif)?;
                build_middle_mrl_idif(hgt, mrl_idx, left_idif, &mut |neg| { neg.fill(seed); Ok(()) }, &mut |pos| Ok(gather_column_clamped(ws, PlaneId::Y, (lc, py), lim_y, pos)?))?;
            }
            (false, false) => {
                let corner = noneighbour_corner::<T>(bd);
                filled_middle_mrl_idif(wid, mrl_idx, corner, noneighbour_above::<T>(bd), above_idif)?;
                filled_middle_mrl_idif(hgt, mrl_idx, corner, noneighbour_left::<T>(bd), left_idif)?;
            }
        }
        Ok(angle)
    };

    fn filled_middle_mrl_idif[T: ReconSample](side: usize, mrl_idx: usize, neg: T, pos: T, edge: &mut TwoSidedMiddleIdifEdge<T>) -> Res =>
        build_middle_mrl_idif(side, mrl_idx, edge, &mut |run| { run.fill(neg); Ok(()) }, &mut |run| { run.fill(pos); Ok(()) });

    fn build_middle_mrl_idif[T: ReconSample](side: usize, mrl_idx: usize, edge: &mut TwoSidedMiddleIdifEdge<T>, neg: &mut dyn FnMut(&mut [T]) -> Res, pos: &mut dyn FnMut(&mut [T]) -> Res) -> Res => {
        let len = side.checked_add(mrl_idx).and_then(|val| val.checked_add(4)).ok_or_else(inv_edge)?;
        edge.resize(len)?;
        let (head, rest) = edge.split_at_mut(2 + mrl_idx);
        neg(&mut head[1..])?;
        pos(rest)?;
        edge[0] = edge[1];
        Ok(())
    };

    fn build_two_sided_middle_idif_edge[T: ReconSample](be: SimdBackend, side: usize, flt: OneSidedEdgeFilter, corner: T, edge: &mut TwoSidedMiddleIdifEdge<T>, in_edge: impl FnOnce(&mut [T]) -> core::result::Result<(), ReconError>) -> Res => {
        let max_base = sub_or_inv(side, 1)?;
        edge.resize(side.checked_add(4).ok_or_else(inv_edge)?)?;
        edge[1] = corner;
        in_edge(&mut edge[2..side + 2])?;
        finalize_idif_edge(be, edge, max_base, flt)
    };

    fn build_directional_middle_rect_edges[T: ReconSample](left_nb: Option<&[T]>, above_nb: Option<&[T]>, av: IntraEdgeAvailability, wid: usize, hgt: usize, bd: BitDepth) -> Res<(MiddleEdge<T>, MiddleEdge<T>)> => {
        let (mut left, mut above) = (MiddleEdge::empty(), MiddleEdge::empty());
        left.resize(hgt + 1)?;
        above.resize(wid + 1)?;
        let (fb_above, fb_left) = (noneighbour_above::<T>(bd), noneighbour_left::<T>(bd));
        let (left_src, above_src) = (left_nb.unwrap_or(&[]), above_nb.unwrap_or(&[]));
        match (av.left, av.above) {
            (true, true) => return Err(inv_edge()),
            (false, true) => { left.fill(above_src.first().copied().unwrap_or(fb_above)); above[0] = left[0]; fill_edge_from_neighbour(above_src, &mut above[1..], fb_above); }
            (true, false) => { above.fill(left_src.first().copied().unwrap_or(fb_left)); left[0] = above[0]; fill_edge_from_neighbour(left_src, &mut left[1..], fb_left); }
            (false, false) => { left.fill(fb_left); above.fill(fb_above); left[0] = noneighbour_corner::<T>(bd); above[0] = left[0]; }
        }
        Ok((left, above))
    };

    fn extend_one_middle_idif_edge[T: ReconSample](edge: &[T], bd: BitDepth, out: &mut TwoSidedMiddleIdifEdge<T>) -> Res => {
        let corner = edge.first().copied().unwrap_or_else(|| noneighbour_corner::<T>(bd));
        let last = edge.last().copied().unwrap_or(corner);
        let len = edge.len().checked_add(3).ok_or_else(inv_edge)?;
        out.resize(len)?;
        out[0] = corner;
        out[1..=edge.len()].copy_from_slice(edge);
        out[len - 2] = last;
        out[len - 1] = last;
        Ok(())
    };

    pub(crate) fn reconstruct_general_intra_chroma_block_into[T: ReconSample](be: SimdBackend, ws: &mut CurrentFrameWorkspace<T>, scratch: &mut GeneralIntraReconScratch<T>, block: CoeffBlock<'_>, base: BlockTarget, mode: Cm, (num4_ar, num4_bl): (usize, usize), ibp_dc: bool, av: IntraEdgeAvailability) -> Res => {
        match mode {
            Cm::Dc => reconstruct_dc_block(be, ws, scratch, block, base, ibp_dc, av),
            Cm::Smooth | Cm::SmoothVertical | Cm::SmoothHorizontal => reconstruct_smooth_block(
                be, ws, scratch, block, base,
                match mode { Cm::SmoothVertical => IntraSmoothMode::SmoothVertical, Cm::SmoothHorizontal => IntraSmoothMode::SmoothHorizontal, _ => IntraSmoothMode::Smooth },
                (num4_ar, num4_bl), av,
            ),
            Cm::Paeth => reconstruct_paeth_block(be, ws, scratch, block, base, av),
            Cm::D135Follow | Cm::D135 | Cm::D113Follow | Cm::D113 | Cm::D157Follow | Cm::D157 => {
                let side = base.size.log2_width();
                let sq = BlockTarget { size: IntraRectBlockSize::new(side, side)?, ..base };
                let angle = match mode { Cm::D113Follow | Cm::D113 => 113, Cm::D157Follow | Cm::D157 => 157, _ => 135 };
                reconstruct_middle_block(be, ws, scratch, block, sq, angle, av, TwoSidedMiddleEdgeFilters::default())
            }
            Cm::VerticalFollow | Cm::Vertical | Cm::HorizontalFollow | Cm::Horizontal => {
                let dir = if matches!(mode, Cm::VerticalFollow | Cm::Vertical) { IntraCardinalDirection::Vertical } else { IntraCardinalDirection::Horizontal };
                reconstruct_cardinal_block(be, ws, scratch, block, base, dir, av)
            }
            Cm::D45Follow | Cm::D45 | Cm::D67Follow | Cm::D67 | Cm::D203Follow | Cm::D203 => {
                let (angle, from_above, far, eff_av) = match mode {
                    Cm::D45Follow | Cm::D45 => (45, true, num4_ar, av),
                    Cm::D67Follow | Cm::D67 => (67, true, num4_ar, av),
                    _ => (203, false, num4_bl, IntraEdgeAvailability::new(false, av.left)),
                };
                reconstruct_one_sided_block(be, ws, scratch, block, base, angle, from_above, far, OneSidedMrl::default(), eff_av, OneSidedEdgeFilter::default())
            }
        }
    };
}
