// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Transform observations from independently encoded AV2 fixtures.

#![expect(clippy::unwrap_used, reason = "fails the test")]

mod common;

use std::collections::HashSet;

use common::{pictures_to_raw, stream_pictures};
use splot_decode::block_evidence::{
    BlockCoefficientDomain as Dom, BlockEvidenceData, BlockEvidenceId, BlockEvidenceKind,
    BlockEvidenceRecord, BlockEvidenceReport, BlockEvidenceRequest as Req,
    BlockEvidenceStatus as St, BlockEvidenceTree as Tree, BlockTransformCoefficients as Coeffs,
    BlockTransformEvidence, BlockTransformId,
};
use splot_decode::encoder_syntax::TxType;
use splot_decode::{
    BitDepth, Decoder, DecoderSettings, FrameDelay, PlaneId, PlaneRect, ThreadCount,
};

macro_rules! fx {
    ($n:literal) => {
        include_bytes!(concat!("../../../tests/conformance/vectors/valid/", $n))
    };
}
macro_rules! helpers { ($($item:item)*) => { $($item)* }; }
macro_rules! test_fns { ($(fn $n:ident() $b:block)*) => { $(#[test] fn $n() $b)* }; }

const TWO_TILES: &[u8] = fx!("syn-2tile-zone1-edge-128x64-q192.ivf");
const INTER_422: &[u8] = fx!("syn-3frame-padded-filters-422-134x69-10bit-q150.ivf");
const SEP_422: &[u8] = fx!("syn-resid-lossless-offframe-unit-422-10bit-66x50.ivf");

helpers! {
    fn r(x: usize, y: usize, w: usize, h: usize) -> PlaneRect { PlaneRect::new(x, y, w, h).unwrap() }
    fn req(tok: u64, roi: Option<PlaneRect>, lim: usize) -> Req { Req::new(move |o| o.user_data == tok, roi, lim, usize::MAX).with_kind(BlockEvidenceKind::Transforms) }
    fn dec_raw(input: &[u8], t: usize, ev: Option<Req>) -> (Vec<u8>, Option<BlockEvidenceReport>) {
        let set = DecoderSettings::default().with_threads(ThreadCount::from(t)).with_frame_delay(FrameDelay::from(2usize));
        let (mut dec, cap) = match ev {
            Some(ev) => { let (d, c) = Decoder::new_with_block_evidence(set, ev).unwrap(); (d, Some(c)) }
            None => (Decoder::new(set).unwrap(), None),
        };
        (pictures_to_raw(&stream_pictures(&mut dec, input).unwrap()), cap.map(|c| c.take().unwrap()))
    }
    fn cap(input: &[u8], t: usize, ev: Req) -> BlockEvidenceReport { dec_raw(input, t, Some(ev)).1.unwrap() }
    fn txs(rep: &BlockEvidenceReport) -> Vec<(&BlockEvidenceRecord, BlockTransformEvidence)> {
        rep.records.iter().map(|rec| {
            let BlockEvidenceData::Transform(t) = rec.data else { unreachable!() };
            assert_eq!(rec.id, t.id.block);
            (rec, t)
        }).collect()
    }
    fn nz(vals: &[i32]) -> Vec<(usize, i32)> { vals.iter().copied().enumerate().filter(|&(_, v)| v != 0).collect() }
    fn check_q(c: &Coeffs, bd: BitDepth, qi: u32, q: u32, den: u32) {
        let qt = c.quantization.unwrap();
        assert_eq!((qt.bit_depth, qt.qindex, qt.dc_quant, qt.ac_quant, qt.denominator, qt.matrix, c.secondary, c.domain), (bd, qi, q, q, den, None, None, Dom::Plane));
        assert!(!c.use_tcq && !c.forward_scan);
    }
    fn check_nz(c: &Coeffs, eob: usize, q: &[(usize, i32)], dq: &[(usize, i32)]) { assert_eq!((c.eob, nz(&c.quantized).as_slice(), nz(&c.dequantized).as_slice()), (eob, q, dq)); }
    fn cap_tx(input: &[u8], pl: PlaneId, coded: PlaneRect) -> BlockEvidenceReport {
        let roi = Some(r(coded.x(), coded.y(), 1, 1));
        let id = txs(&cap(input, 2, req(0, roi, 128))).into_iter().find(|(_, u)| u.id.plane == pl && u.id.coded == coded).unwrap().1.id;
        let rep = cap(input, 2, req(0, roi, 1).with_transform_coefficients(id));
        assert_eq!((rep.status, rep.records.len(), rep.coefficients.as_ref().unwrap().id), (St::Complete, 1, id));
        rep
    }
}

test_fns! {
    fn transform_geometry_regions_and_separate_trees() {
        let (raw, rep) = dec_raw(TWO_TILES, 2, Some(req(0, None, 128)));
        assert_eq!(raw, dec_raw(TWO_TILES, 2, None).0);
        let rep = rep.unwrap();
        let list = txs(&rep);
        let all: HashSet<_> = list.iter().map(|(_, ev)| ev.id).collect();
        assert!((rep.status, all.len()) == (St::Complete, rep.records.len()) && all.iter().any(|id| id.block.tile == 0));
        let blk = r(64, 0, 64, 32);
        let tr: Vec<_> = list.into_iter().filter(|(_, ev)| ev.id.block.tile == 1 && ev.id.block.coded == blk).collect();
        let ((yr, ty), (_, tu), (_, tv)) = (tr[0], tr[1], tr[2]);
        assert!((tr.len(), ty.id.plane, ty.id.coded, yr.visible) == (3, PlaneId::Y, blk, Some(blk)) && ty.details.is_none());
        assert_eq!(([tu.id.plane, tv.id.plane], [tu.luma_coded, tv.luma_coded], tu.id.coded, tv.id.coded), ([PlaneId::U, PlaneId::V], [blk, blk], r(32, 0, 32, 16), r(32, 0, 32, 16)));
        for (id, kind) in [(ty.id, Some(TxType::DctDct)), (tu.id, None)] {
            let rep = cap(TWO_TILES, 1, req(0, None, 1).with_transform_details(id));
            let (unit, det) = (txs(&rep)[0].1, txs(&rep)[0].1.details.unwrap());
            assert_eq!((rep.status, rep.records.len(), unit.id, det.has_coefficients, det.plane_tx_type, det.lossless), (St::Complete, 1, id, kind.is_some(), kind, false));
        }

        let roi = r(133, 0, 1, 1);
        let (raw, rep) = dec_raw(INTER_422, 2, Some(req(1, Some(roi), 3)));
        let rep = rep.unwrap();
        assert!(raw == dec_raw(INTER_422, 2, None).0 && (rep.status, rep.records.len()) == (St::Complete, 3));
        for (rec, ev) in txs(&rep) {
            let (nat, cod, vis) = if ev.id.plane == PlaneId::Y { (r(132, 0, 4, 8), r(132, 0, 4, 8), r(132, 0, 2, 8)) } else { (r(64, 0, 4, 16), r(128, 0, 8, 16), r(128, 0, 6, 16)) };
            assert_eq!((ev.id.coded, ev.luma_coded, rec.visible), (nat, cod, Some(vis)));
        }
        for (reg, lim, st, cnt) in [(roi, 2, St::Truncated, 2), (r(134, 0, 2, 1), 3, St::Complete, 3), (r(1024, 0, 1, 1), 0, St::Complete, 0)] {
            let rep = cap(INTER_422, 2, req(1, Some(reg), lim));
            assert!((rep.status, rep.records.len()) == (st, cnt) && rep.records.iter().all(|rec| rec.visible.is_some()));
        }

        let roi = r(0, 0, 1, 8);
        let rep = cap(SEP_422, 2, req(0, Some(roi), 6));
        assert_eq!((rep.status, rep.records.len()), (St::Complete, 6));
        let mut sel_u = None;
        for (_, ev) in txs(&rep) {
            let (tr, blk) = if ev.id.plane == PlaneId::Y { (Tree::Luma, r(0, 0, 4, 8)) } else { (Tree::Chroma, r(0, 0, 8, 8)) };
            assert!((ev.id.block.tree, ev.id.block.coded, ev.id.coded.x(), ev.id.coded.width(), ev.id.coded.height()) == (tr, blk, 0, 4, 4) && [0, 4].contains(&ev.id.coded.y()));
            if ev.id.plane == PlaneId::U && ev.id.coded.y() == 0 { sel_u = Some(ev.id); }
        }
        let rep = cap(SEP_422, 1, req(0, Some(roi), 1).with_transform_details(sel_u.unwrap()));
        let (unit, det) = (txs(&rep)[0].1, txs(&rep)[0].1.details.unwrap());
        assert!((rep.status, rep.records.len(), unit.id.plane) == (St::Complete, 1, PlaneId::U) && det.has_coefficients && det.lossless && det.plane_tx_type.map(TxType::av2_name) == Some("IDTX"));
    }

    fn transform_coefficients_budgets_secondary_cctx_fsc_tcq_and_qm() {
        let coded = r(64, 0, 64, 32);
        let blk = BlockEvidenceId::new(1, Tree::Shared, coded);
        let id = BlockTransformId::new(blk, PlaneId::Y, coded);
        let bud = size_of::<BlockEvidenceRecord>() + 8192;
        let sel = |lim| Req::new(|loc| loc.user_data == 0, None, 1, lim).with_transform_coefficients(id);
        let (raw, rep) = dec_raw(TWO_TILES, 2, Some(sel(bud)));
        let rep = rep.unwrap();
        assert!(raw == dec_raw(TWO_TILES, 1, None).0 && (rep.status, txs(&rep)[0].1.id) == (St::Complete, id));
        let cf = rep.coefficients.unwrap();
        assert_eq!((cf.id, cf.width, cf.height, cf.quantized.len(), cf.dequantized.len()), (id, 32, 32, 1024, 1024));
        assert_eq!(&cf.scan.unwrap()[..10], &[0, 32, 1, 64, 33, 2, 96, 65, 34, 3]);
        check_nz(&cf, 10, &[(0, -1), (1, -11), (3, -1)], &[(0, -312), (1, -3432), (3, -312)]);
        check_q(&cf, BitDepth::Eight, 192, 9984, 4);
        for (ev, st) in [(sel(bud - 1), St::Truncated), (sel(bud).with_cancellation(|| true), St::Cancelled)] {
            let rep = cap(TWO_TILES, 2, ev);
            assert!(rep.status == st && rep.records.is_empty() && rep.coefficients.is_none());
        }

        let id10 = BlockTransformId::new(BlockEvidenceId::new(0, Tree::Shared, r(128, 0, 8, 16)), PlaneId::U, r(64, 0, 4, 16));
        let (raw, rep) = dec_raw(INTER_422, 2, Some(req(1, Some(r(133, 0, 1, 1)), 1).with_transform_coefficients(id10)));
        let rep = rep.unwrap();
        assert!(raw == dec_raw(INTER_422, 2, None).0 && (rep.status, txs(&rep)[0].1.id) == (St::Complete, id10));
        let cf = rep.coefficients.unwrap();
        assert_eq!((cf.id, cf.width, cf.height, cf.quantized.len(), cf.dequantized.len()), (id10, 4, 16, 64, 64));
        assert_eq!(&cf.scan.unwrap()[..17], &[0, 4, 1, 8, 5, 2, 12, 9, 6, 3, 16, 13, 10, 7, 20, 17, 14]);
        check_nz(&cf, 17, &[(0, -18), (4, 1), (5, 1), (10, 1), (13, -1), (14, -1)], &[(0, -27072), (4, 1504), (5, 1504), (10, 1504), (13, -1504), (14, -1504)]);
        check_q(&cf, BitDepth::Ten, 198, 12032, 1);

        let uid = BlockTransformId::new(blk, PlaneId::U, r(32, 0, 32, 16));
        let rep = cap(TWO_TILES, 1, req(0, None, 1).with_transform_coefficients(uid));
        let cf = rep.coefficients.unwrap();
        assert!((rep.status, cf.id, cf.eob) == (St::Complete, uid, 0) && cf.scan.is_none() && cf.quantization.is_none() && cf.quantized == vec![0; 512] && cf.dequantized == vec![0; 512]);
        let rep = cap(TWO_TILES, 1, req(0, None, 1).with_transform_details(uid));
        assert!(rep.status == St::Complete && rep.records.len() == 1 && rep.coefficients.is_none());
        let rep = cap(TWO_TILES, 1, req(0, Some(r(0, 0, 1, 1)), 1).with_transform_coefficients(uid));
        assert!(rep.status == St::Complete && rep.records.is_empty() && rep.coefficients.is_none());

        let dc_id = BlockTransformId::new(BlockEvidenceId::new(0, Tree::Shared, r(0, 0, 64, 64)), PlaneId::Y, r(0, 0, 64, 64));
        let cf = cap(TWO_TILES, 1, req(0, None, 1).with_transform_coefficients(dc_id)).coefficients.unwrap();
        check_nz(&cf, 1, &[(0, 38)], &[(0, 11856)]);
        check_q(&cf, BitDepth::Eight, 192, 9984, 4);

        let rep = cap_tx(fx!("syn-ist-intra-128x128.ivf"), PlaneId::Y, r(32, 32, 8, 8));
        assert_eq!(txs(&rep)[0].1.details.unwrap().plane_tx_type, Some(TxType::DctDct));
        let cf = rep.coefficients.unwrap();
        assert_eq!((cf.secondary.unwrap().sec_tx_type, &cf.scan.unwrap()[..6]), (3, &[0, 8, 1, 16, 9, 2][..]));
        check_nz(&cf, 6, &[(1, -2), (2, -1), (8, 1)], &[(1, -132), (2, -66), (8, 66)]);

        let (cctx, rc) = (fx!("syn-cctx-444-intra-128x128.ivf"), r(12, 4, 4, 4));
        let rep = cap_tx(cctx, PlaneId::U, rc);
        assert_eq!(txs(&rep)[0].1.details.unwrap().plane_tx_type, Some(TxType::AdstDct));
        let cu = rep.coefficients.unwrap();
        assert_eq!((cu.domain, &cu.scan.unwrap()[..6]), (Dom::CrossComponent { mode: 5 }, &[0, 4, 1, 8, 5, 2][..]));
        check_nz(&cu, 6, &[(0, 2), (1, -2), (2, 1), (4, -1), (5, 1)], &[(0, 55), (1, -55), (2, 28), (4, -28), (5, 28)]);
        let cv = cap_tx(cctx, PlaneId::V, rc).coefficients.unwrap();
        assert!((cv.id.block, cv.domain, cv.eob) == (cu.id.block, cu.domain, 0) && cv.quantization.is_none() && cv.quantized == vec![0; 16] && cv.dequantized == vec![0; 16]);

        let rep = cap_tx(fx!("syn-fsc-intra-128x128.ivf"), PlaneId::Y, r(24, 0, 8, 8));
        assert_eq!(txs(&rep)[0].1.details.unwrap().plane_tx_type.map(TxType::av2_name), Some("IDTX"));
        let cf = rep.coefficients.unwrap();
        assert!(cf.forward_scan && cf.scan.unwrap()[58..64] == [61, 54, 47, 62, 55, 63]);
        check_nz(&cf, 6, &[(54, 12), (55, 12), (61, 12), (62, 12)], &[(54, 792), (55, 792), (61, 792), (62, 792)]);

        let par = cap_tx(fx!("syn-parity-intra-128x128.ivf"), PlaneId::Y, r(84, 80, 4, 16)).coefficients.unwrap();
        assert!(par.dc_parity_hidden && !par.use_tcq && (par.quantized[0], par.dequantized[0]) == (3, 198));
        let tcq = cap_tx(fx!("syn-2sb-deblock-intra-128x64-q100.ivf"), PlaneId::Y, r(0, 0, 32, 32)).coefficients.unwrap();
        assert!(tcq.use_tcq && !tcq.dc_parity_hidden && tcq.quantization.unwrap().denominator == 4);
        check_nz(&tcq, 5, &[(0, -223), (1, 2), (32, 2), (33, 52)], &[(0, -4906), (1, 44), (32, 44), (33, 1144)]);

        for (inp, cr, qi, qv_s, lvl, qv, dqv) in [(fx!("syn-qm-intra-64x64.ivf").as_slice(), r(0, 0, 64, 64), 200, 12544, 8, -1, -392), (fx!("syn-output-user-qm-64x64.ivf"), r(0, 0, 32, 64), 80, 392, 6, -59, -722)] {
            let cf = cap_tx(inp, PlaneId::Y, cr).coefficients.unwrap();
            let (qt, mat) = (cf.quantization.unwrap(), cf.quantization.unwrap().matrix.unwrap());
            assert_eq!((nz(&cf.quantized), nz(&cf.dequantized), qt.qindex, qt.dc_quant, qt.ac_quant, qt.denominator, mat.level, mat.user_defined), (vec![(0, qv)], vec![(0, dqv)], qi, qv_s, qv_s, 4, lvl, false));
        }

        let rep = cap_tx(include_bytes!("data/block-evidence-user-qm.ivf"), PlaneId::U, r(0, 0, 4, 4));
        assert_eq!(txs(&rep)[0].1.details.unwrap().plane_tx_type, Some(TxType::DctAdst));
        let cf = rep.coefficients.unwrap();
        let (qt, mat) = (cf.quantization.unwrap(), cf.quantization.unwrap().matrix.unwrap());
        assert_eq!((cf.eob, cf.scan.unwrap()), (16, &[0, 4, 1, 8, 5, 2, 12, 9, 6, 3, 13, 10, 7, 14, 11, 15][..]));
        assert_eq!(cf.quantized, [57, -33, -41, -24, -4, -63, 18, -30, -51, 25, -18, 7, 15, -20, 13, -7]);
        assert_eq!(cf.dequantized, [577, -569, -641, -336, -58, -811, 203, -289, -516, 431, -281, 98, 218, -258, 146, -67]);
        assert_eq!((qt.qindex, qt.dc_quant, qt.ac_quant, qt.denominator, mat.level, mat.user_defined), (20, 70, 70, 1, 2, true));
    }
}
