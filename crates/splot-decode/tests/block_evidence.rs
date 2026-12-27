// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Public decoder checks with expectations from [AVM].

#![expect(clippy::unwrap_used, reason = "fails the test")]

mod common;

use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use splot_core::stream_reader::TemporalUnitReader;
use splot_decode::block_evidence::{
    BlockEntropyEvidence, BlockEntropyScope as EntScope, BlockEvidenceData as Data,
    BlockEvidenceFacts as BlockFacts, BlockEvidenceId as BlkId, BlockEvidenceKind as Kind,
    BlockEvidenceRecord, BlockEvidenceReport, BlockEvidenceRequest, BlockEvidenceRequest as Req,
    BlockEvidenceStatus, BlockEvidenceStatus as St, BlockEvidenceTree as Tree, BlockInterMode,
    BlockInterPrediction, BlockIntraPrediction, BlockLumaPrediction, BlockMotion,
    BlockMotionPrecision, BlockPartition, BlockPrediction as Pred, BlockReference,
    BlockTransformId, CompoundMode, DecodeStage as Stage, EntropyCoding, EntropyState,
    EntropySymbol, InterMode, IntraMode, MotionVector, StageEvidenceStatus as StEv,
};
use splot_decode::{
    DataProps, DecodeError, Decoder, DecoderSettings, FrameDelay, Picture, PictureSamples,
    SendStatus, ThreadCount,
};
use splot_recon::{PixelFormat, PlaneId, PlaneRect};

macro_rules! fx {
    ($n:literal) => {
        include_bytes!(concat!("../../../tests/conformance/vectors/valid/", $n))
    };
}
macro_rules! helpers { ($($item:item)*) => { $($item)* }; }
macro_rules! test_fns { ($(fn $n:ident() $b:block)*) => { $(#[test] fn $n() $b)* }; }

const TILES: &[u8] = fx!("syn-2tile-zone1-edge-128x64-q192.ivf");
const MRL: &[u8] = fx!("syn-mrl-padded-444-67x67-10bit-q120.ivf");
const SDP: &[u8] = fx!("syn-lossless-sdp-nondc-luma-d67-chroma-follow-intra-64x64.ivf");
const SUBPEL: &[u8] = fx!("syn-2frame-subpel-inter-64x64.ivf");
const SAME_REF: &[u8] = fx!("syn-2frame-sameref-compound-64x32-10bit-q150.ivf");
const COPY: &[u8] = fx!("syn-intrabc-bottom-edge-320x180-q180.ivf");
const BRIDGE: &[u8] = fx!("syn-bridge-celu-64x64.ivf");
const FILTERS: &[u8] = fx!("syn-3frame-padded-filters-422-134x69-10bit-q150.ivf");

helpers! {
    fn rect(x: usize, y: usize, w: usize, h: usize) -> PlaneRect { PlaneRect::new(x, y, w, h).unwrap() }
    fn settings(t: usize) -> DecoderSettings { DecoderSettings::default().with_threads(ThreadCount::from(t)).with_frame_delay(FrameDelay::from(t)) }
    fn decode(dec: &mut Decoder, fixture: &[u8]) -> Result<Vec<Picture>, DecodeError> {
        let (mut rd, mut pics) = (TemporalUnitReader::new(fixture), Vec::new());
        while let Some(u) = rd.next_temporal_unit().unwrap() {
            let props = DataProps::default().with_user_data(17 + u.index as u64);
            while dec.send_data(u.bytes, props)? == SendStatus::Full { pics.extend(dec.get_picture()?); }
        }
        dec.drain();
        while let Some(p) = dec.get_picture()? { pics.push(p); }
        Ok(pics)
    }
    fn capture(fx: &[u8], t: usize, req: Req) -> (BlockEvidenceReport, Vec<Picture>) {
        let (mut dec, cap) = Decoder::new_with_block_evidence(settings(t), req).unwrap();
        assert!(!cap.is_finished() && cap.take().is_none());
        let pics = decode(&mut dec, fx).unwrap();
        assert!(cap.is_finished());
        let rep = cap.take().unwrap();
        assert!(cap.take().is_none());
        (rep, pics)
    }
    fn pic_hashes(pics: &[Picture]) -> Vec<String> { pics.iter().map(|p| common::picture_digest(p.decoded_frame().unwrap())).collect() }
    use pic_hashes as picture_hashes;
    fn base_hashes(fx: &[u8]) -> Vec<String> { pic_hashes(&decode(&mut Decoder::new(settings(1)).unwrap(), fx).unwrap()) }
    fn req_all(roi: Option<PlaneRect>, n: usize, b: usize, k: Kind) -> Req { Req::new(|_| true, roi, n, b).with_kind(k) }
    fn as_blk(d: Data) -> BlockFacts { let Data::Block(f) = d else { unreachable!() }; f }
    fn as_intra(d: Data) -> (BlockFacts, BlockIntraPrediction) { let f = as_blk(d); let Pred::Intra(p) = f.prediction else { unreachable!() }; (f, p) }
    fn as_inter(d: Data) -> (BlockFacts, BlockInterPrediction) { let f = as_blk(d); let Pred::Inter(p) = f.prediction else { unreachable!() }; (f, p) }
    fn sel_tx(fx: &[u8], tile: usize, pl: PlaneId, coded: PlaneRect) -> BlockTransformId {
        let (rep, _) = capture(fx, 1, req_all(None, 100_000, usize::MAX, Kind::Transforms));
        rep.records.iter().find_map(|r| match r.data {
            Data::Transform(t) if t.id.block.tile == tile && t.id.plane == pl && t.id.coded == coded => Some(t.id),
            _ => None,
        }).unwrap()
    }
    fn is_ref0(r: Option<BlockReference>, scaled: Option<bool>) -> bool {
        matches!(r, Some(BlockReference::Frame { list_index: 0, slot: 0, scaled: s, .. }) if scaled.is_none() || s == scaled)
    }
}

test_fns! {
    fn partition_region_budgets_and_geometry_evidence() {
        for t in [1, 4] {
            let (rep, _) = capture(TILES, t, req_all(None, 4, usize::MAX, Kind::Partitions));
            assert_eq!(rep.status, St::Complete);
            let mut recs = rep.records;
            recs.sort_by_key(|r| (r.id.tile, r.id.coded.y(), core::cmp::Reverse(r.id.coded.height())));
            assert_eq!(recs.len(), 4);
            let p1 = Some(recs[1].id);
            let exp = [
                (0, rect(0, 0, 64, 64), None, BlockPartition::None), (1, rect(64, 0, 64, 64), None, BlockPartition::Horz),
                (1, rect(64, 0, 64, 32), p1, BlockPartition::None), (1, rect(64, 32, 64, 32), p1, BlockPartition::None),
            ];
            for (r, (tile, coded, par, part)) in recs.iter().zip(exp) {
                assert_eq!((r.id.tile, r.id.tree, r.id.coded, r.visible, r.parent, r.data), (tile, Tree::Shared, coded, Some(coded), par, Data::Partition(part)));
            }
        }

        let (expected, sz, roi) = (base_hashes(TILES), size_of::<BlockEvidenceRecord>(), rect(64, 31, 1, 2));
        for (region, evs, bytes, st, cnt) in [
            (roi, 2, 2 * sz, St::Complete, 2), (roi, 1, 2 * sz, St::Truncated, 1), (roi, 2, 2 * sz - 1, St::Truncated, 1),
            (roi, 2, 0, St::Truncated, 0), (roi, 0, 2 * sz, St::Truncated, 0), (rect(128, 0, 1, 1), 0, 0, St::Complete, 0),
        ] {
            let (rep, pics) = capture(TILES, 1, req_all(Some(region), evs, bytes, Kind::Blocks));
            assert_eq!((rep.status, rep.records.len()), (st, cnt));
            assert!(rep.records.capacity() <= bytes / sz && pic_hashes(&pics) == expected);
            for (r, y) in rep.records.iter().zip([0, 32]) {
                assert_eq!((r.id.tile, r.id.coded, r.visible, r.parent.unwrap().coded), (1, rect(64, y, 64, 32), Some(r.id.coded), rect(64, 0, 64, 64)));
                assert!(matches!(r.data, Data::Block(f) if f.qindex == 192 && f.segment_id == 0));
            }
        }

        let (rep, _) = capture(SDP, 1, req_all(None, 2, usize::MAX, Kind::Blocks));
        assert_eq!((rep.status, rep.records.len()), (St::Complete, 2));
        let (luma, ch) = (&rep.records[0], &rep.records[1]);
        assert_eq!((luma.id.coded, ch.id.coded, luma.id.tree, ch.id.tree), (rect(0, 0, 64, 64), rect(0, 0, 64, 64), Tree::Luma, Tree::Chroma));
        assert_ne!(ch.id, luma.id);
        let ((lf, lp), (cf, cp)) = (as_intra(luma.data), as_intra(ch.data));
        assert!(lf.qindex == 0 && lp.chroma.is_none() && matches!(lp.luma, Some(BlockLumaPrediction::Mode { mode: IntraMode::D67, .. })));
        assert!(cf.qindex == 0 && cp.chroma.is_some() && cp.luma.is_none());

        let (rep, pics) = capture(MRL, 1, req_all(Some(rect(32, 66, 1, 1)), 1, usize::MAX, Kind::Blocks));
        assert_eq!((rep.status, rep.records.len(), pics[0].pixel_format(), pics[0].width(), pics[0].height()), (St::Complete, 1, PixelFormat::Yuv444, 67, 67));
        let r = rep.records[0];
        assert_eq!((r.id.coded, r.visible, r.parent.unwrap().coded), (rect(32, 64, 16, 8), Some(rect(32, 64, 16, 3)), rect(32, 64, 16, 16)));
        let (f, p) = as_intra(r.data);
        assert!(f.qindex == 168 && f.segment_id == 0 && f.has_chroma);
        assert!(matches!(p.luma, Some(BlockLumaPrediction::Mode { mode: IntraMode::D203, direction: Some(d), dpcm: None, .. }) if d.angle_delta == 2 && d.reference_line == 1));
    }

    fn stage_timing_tracks_coded_frames_across_workers_and_reports_limits() {
        use splot_decode::block_evidence::DecoderStage;
        for fixture in [SUBPEL, SAME_REF, fx!("syn-frame-tip-families-64x64.ivf")] {
            let expected = base_hashes(fixture);
            for threads in [1, 4] {
                let (mut decoder, capture) = Decoder::new_with_stage_timing(settings(threads), 4096).unwrap();
                let pictures = decode(&mut decoder, fixture).unwrap();
                assert_eq!(pic_hashes(&pictures), expected);
                let report = capture.finish();
                assert!(report.drained && report.dropped == 0 && !report.events.is_empty());
                for picture in &pictures {
                    assert!(report.events.iter().any(|e| e.coded == picture.provenance().coded));
                }
                if fixture == SUBPEL {
                    let stages = report.events.iter().filter(|e| e.coded.user_data == 18 && e.coded.offset.get() == 3)
                        .map(|e| e.stage).collect::<HashSet<_>>();
                    for stage in if threads == 1 { [DecoderStage::Walk, DecoderStage::InlineFinish] }
                        else { [DecoderStage::Parse, DecoderStage::Commit] } {
                        assert!(stages.contains(&stage), "{stages:?}");
                    }
                }
            }
        }
        let (mut decoder, capture) = Decoder::new_with_stage_timing(settings(1), 1).unwrap();
        assert_eq!(pic_hashes(&decode(&mut decoder, SUBPEL).unwrap()), base_hashes(SUBPEL));
        decoder.flush();
        decode(&mut decoder, SAME_REF).unwrap();
        let report = capture.finish();
        assert!(report.drained);
        assert_eq!((report.events.len(), report.dropped), (1, 3));
        let (mut decoder, capture) = Decoder::new_with_stage_timing(settings(1), 0).unwrap();
        decoder.flush();
        decode(&mut decoder, SUBPEL).unwrap();
        let report = capture.finish();
        assert!(!report.drained && report.events.is_empty() && report.dropped == 0);
        assert!(Decoder::new_with_stage_timing(settings(1), usize::MAX).is_err());
    }
    fn motion_ranges_cancellation_flush_and_failure_evidence() {
        for t in [1, 4] {
            let (rep, pics) = capture(SUBPEL, t, Req::new(|c| c.user_data == 18 && c.offset.get() == 3, None, 2, usize::MAX).with_kind(Kind::Blocks));
            assert_eq!((rep.status, pics.len(), rep.records.len()), (St::Complete, 2, 2));
            let (fr, pic) = (rep.frame.unwrap(), &pics[1]);
            assert_eq!((fr.provenance, fr.extended_layer_id, fr.embedded_layer_id, fr.temporal_layer_id), (pic.provenance(), pic.extended_layer_id(), pic.embedded_layer_id(), pic.temporal_layer_id()));
            assert_eq!((fr.provenance.sequence_header.user_data, fr.provenance.sequence_header.offset.get()), (17, 3));
            let (blk, mot) = (rep.records[0], rep.records[1]);
            assert_eq!((blk.id.coded, mot.id), (rect(0, 0, 64, 64), blk.id));
            let (f, p) = as_inter(blk.data);
            assert_eq!((f.qindex, p.mode, p.precision), (119, BlockInterMode::Single(InterMode::New), Some(BlockMotionPrecision::EighthPel)));
            assert!(is_ref0(p.references[0], Some(false)) && p.references[1].is_none());
            let Data::Motion(BlockMotion::Inter(m)) = mot.data else { unreachable!() };
            assert_eq!(m.vectors, [Some(MotionVector { row: 0, col: -4 }), None]);
        }

        let sz = size_of::<BlockEvidenceRecord>();
        for (evs, bytes, fcnt, fst) in [(3, 3 * sz, 2, St::Complete), (2, 3 * sz, 1, St::Truncated), (3, 3 * sz - 1, 1, St::Truncated)] {
            let req = req_all(None, evs, bytes, Kind::Blocks).with_frame_limit(NonZeroUsize::new(2).unwrap());
            let (mut dec, cap) = Decoder::new_with_block_evidence(settings(4), req).unwrap();
            let pics = decode(&mut dec, SUBPEL).unwrap();
            assert!(cap.is_finished() && pics.len() == 2);
            let (r0, r1) = (cap.take().unwrap(), cap.take().unwrap());
            assert!(cap.take().is_none() && (r0.status, r1.status, r0.records.len(), r1.records.len()) == (St::Complete, fst, 1, fcnt));
            let (p0, p1) = (r0.frame.unwrap().provenance, r1.frame.unwrap().provenance);
            assert_eq!((p0, p1, p0.coded.user_data, p0.coded.offset.get(), p1.coded.user_data, p1.coded.offset.get()), (pics[0].provenance(), pics[1].provenance(), 17, 26, 18, 3));
            assert!(r0.records.capacity() + r1.records.capacity() <= bytes / sz);
        }

        let (rep, _) = capture(SAME_REF, 1, Req::new(|c| c.user_data == 18, Some(rect(0, 0, 1, 1)), 2, usize::MAX).with_kind(Kind::Blocks));
        assert_eq!((rep.status, rep.records.len()), (St::Complete, 2));
        let (blk, mot) = (rep.records[0], rep.records[1]);
        assert_eq!((blk.id.coded, mot.id), (rect(0, 0, 64, 16), blk.id));
        let (facts, pred) = as_inter(blk.data);
        assert_eq!((facts.qindex, pred.mode, pred.precision), (198, BlockInterMode::Compound(CompoundMode::NewNew), Some(BlockMotionPrecision::QuarterPel)));
        assert!(pred.references.iter().all(|&r| is_ref0(r, None)));
        let Data::Motion(BlockMotion::Inter(mot_inter)) = mot.data else { unreachable!() };
        assert_eq!(mot_inter.vectors, [Some(MotionVector { row: 0, col: 32 }), Some(MotionVector { row: 0, col: -128 })]);

        let (rep, _) = capture(COPY, 1, req_all(Some(rect(0, 179, 1, 1)), 8, usize::MAX, Kind::Blocks));
        assert_eq!(rep.status, St::Complete);
        let rec = rep.records.iter().find(|r| r.id.coded == rect(0, 160, 32, 32) && matches!(r.data, Data::Motion(BlockMotion::IntraBlockCopy(_)))).unwrap();
        let Data::Motion(BlockMotion::IntraBlockCopy(ibc)) = rec.data else { unreachable!() };
        assert_eq!((rec.visible, ibc.vector, ibc.source), (Some(rect(0, 160, 32, 20)), MotionVector { row: -512, col: 0 }, Some(rect(0, 96, 32, 24))));
        assert!(rep.records.iter().any(|b| b.id == rec.id && matches!(b.data, Data::Block(f) if f.qindex == 51 && f.prediction == Pred::IntraBlockCopy)));

        let (sub_exp, stop) = (base_hashes(SUBPEL), Arc::new(AtomicBool::new(false)));
        let cf = Arc::clone(&stop);
        let req = req_all(None, 3, usize::MAX, Kind::Blocks).with_frame_limit(NonZeroUsize::new(2).unwrap()).with_cancellation(move || cf.load(Ordering::Relaxed));
        let (mut dec, cap) = Decoder::new_with_block_evidence(settings(1), req).unwrap();
        let mut rd = TemporalUnitReader::new(SUBPEL);
        let key_bytes = rd.next_temporal_unit().unwrap().unwrap().bytes.to_vec();
        let inter_bytes = rd.next_temporal_unit().unwrap().unwrap().bytes.to_vec();
        assert_eq!(dec.send_data(&key_bytes, DataProps::default().with_user_data(17)).unwrap(), SendStatus::Accepted);
        let f0 = dec.wait_picture().unwrap().unwrap();
        assert!(dec.wait_picture().unwrap().is_none() && !cap.is_finished());
        stop.store(true, Ordering::Relaxed);
        assert_eq!(dec.send_data(&inter_bytes, DataProps::default().with_user_data(18)).unwrap(), SendStatus::Accepted);
        dec.drain();
        let f1 = dec.get_picture().unwrap().unwrap();
        assert!(dec.get_picture().unwrap().is_none() && cap.is_finished() && pic_hashes(&[f0, f1]) == sub_exp);
        let (r0, r1) = (cap.take().unwrap(), cap.take().unwrap());
        assert!(r0.status == St::Complete && r0.records.len() == 1 && r1.status == St::Cancelled && r1.records.is_empty() && cap.take().is_none());

        let (mut dec, cap) = Decoder::new_with_block_evidence(settings(4), Req::new(|c| c.user_data == 18, None, 8, usize::MAX)).unwrap();
        assert_eq!(dec.send_data(&key_bytes, DataProps::default().with_user_data(17)).unwrap(), SendStatus::Accepted);
        assert!(!cap.is_finished());
        dec.flush();
        assert!(cap.is_finished());
        let rep = cap.take().unwrap();
        assert!(rep.status == St::FrameNotFound && rep.frame.is_none() && rep.records.is_empty() && decode(&mut dec, SUBPEL).unwrap().len() == 2 && cap.take().is_none());

        for (off, st) in [(40, St::FrameNotFound), (41, St::Unavailable)] {
            let (rep, pics) = capture(BRIDGE, 4, Req::new(move |c| c.offset.get() == off, None, 8, usize::MAX));
            assert_eq!((pics.len(), rep.status, rep.records.is_empty()), (2, st, true));
            assert_eq!(rep.frame.map(|f| f.provenance.coded.offset.get()), (st == St::Unavailable).then_some(41));
        }

        let (rep, pics) = capture(fx!("syn-hidden-clk-ras-initial-tu-64x64.ivf"), 4, Req::new(|c| c.offset.get() == 27, None, 32, usize::MAX));
        let coded = rep.frame.unwrap().provenance.coded;
        assert!((rep.status, coded.user_data, coded.offset.get(), pics.len()) == (St::Complete, 17, 27, 1) && !rep.records.is_empty() && pics[0].provenance().coded != coded);
        let (rep, _) = capture(fx!("syn-frame-sef-families-64x64.ivf"), 4, Req::new(|c| c.user_data == 18 && c.offset.get() == 54, None, 32, usize::MAX));
        assert!(rep.status == St::FrameNotFound && rep.records.is_empty());

        let (mut dec, cap) = Decoder::new_with_block_evidence(settings(1), Req::new(|_| true, None, 8, usize::MAX)).unwrap();
        assert_eq!(dec.send_data(&[1, 8, 5, 0x10], DataProps::default()).unwrap(), SendStatus::Accepted);
        dec.drain();
        assert!(dec.get_picture().is_err() && cap.is_finished());
        let rep = cap.take().unwrap();
        assert!(rep.status == St::DecodeFailed && rep.frame.is_none() && rep.records.is_empty());

        let mut tile_rd = TemporalUnitReader::new(TILES);
        let tile_tu = tile_rd.next_temporal_unit().unwrap().unwrap();
        let mut dmg = tile_tu.bytes[..28].to_vec();
        dmg[15] = 12;
        let (mut dec, cap) = Decoder::new_with_block_evidence(settings(1), Req::new(|c| c.offset.get() == 16, None, 8, usize::MAX)).unwrap();
        assert_eq!(dec.send_data(&dmg, DataProps::default().with_user_data(17)).unwrap(), SendStatus::Accepted);
        dec.drain();
        assert!(matches!(dec.get_picture(), Err(DecodeError::MalformedSource { .. })));
        let r = cap.take().unwrap();
        let c = r.frame.unwrap().provenance.coded;
        assert_eq!((r.status, c.user_data, c.offset.get()), (St::DecodeFailed, 17, 16));
    }

    fn stage_samples_budgets_film_grain_and_monochrome() {
        use Stage::{Ccso, Cdef, Deblock, Gdf, Prediction, Reconstruction, Reference, Residual, Restoration};
        const EIGHT: &[u8] = fx!("syn-2sb-deblock-intra-128x64-q100.ivf");
        const GDF: &[u8] = fx!("syn-gdf-xtile-lr-512x256-q190.ivf");
        let chk = |fx: &[u8], idx: usize, reg: PlaneRect, golden: &[(Stage, i32)], skip: &[Stage]| {
            for t in [1, 4] {
                let orig = decode(&mut Decoder::new(settings(t)).unwrap(), fx).unwrap();
                let coded = orig[idx].provenance().coded;
                let (rep, insp) = capture(fx, t, Req::new(move |l| l == coded, None, 0, 4096).with_stage_samples(PlaneId::Y, reg));
                assert!(rep.status == St::Complete && pic_hashes(&orig) == pic_hashes(&insp));
                for &(st, sample) in golden {
                    let a = rep.stages.iter().find(|r| r.stage == st).unwrap();
                    let exp = if skip.contains(&st) { StEv::Skipped } else { StEv::Applied };
                    assert_eq!((a.status, a.region, a.samples.as_slice()), (exp, Some(reg), &[sample][..]));
                }
            }
        };
        macro_rules! st { ($fx:expr, $i:expr, $x:expr, $y:expr => [$($s:ident:$v:expr),+], [$($sk:ident),*]) => { chk($fx, $i, rect($x, $y, 1, 1), &[$(($s, $v)),+], &[$($sk),*]); }; }
        st!(EIGHT, 0, 4, 31 => [Prediction:128, Residual:-54, Reconstruction:74, Deblock:73, Reference:73], []);
        st!(FILTERS, 1, 127, 50 => [Prediction:375, Residual:622, Reconstruction:997, Deblock:935, Cdef:916, Ccso:895, Restoration:901, Reference:901], []);
        st!(GDF, 0, 145, 42 => [Prediction:225, Residual:33, Reconstruction:255], []);
        st!(GDF, 0, 503, 42 => [Deblock:248, Cdef:248, Ccso:248, Restoration:248, Gdf:249, Reference:249], [Ccso, Restoration]);
        st!(FILTERS, 1, 31, 20 => [Prediction:882, Residual:156, Reconstruction:1023], []);

        let base = base_hashes(TILES);
        for st in [St::Truncated, St::Cancelled] {
            let req = Req::new(|_| true, None, 0, 0).with_stage_samples(PlaneId::Y, rect(0, 0, 12, 12)).with_cancellation(move || st == St::Cancelled);
            let (rep, pics) = capture(TILES, 4, req);
            assert!(rep.status == st && pic_hashes(&pics) == base && rep.stages.iter().all(|s| s.status == StEv::Uncaptured && s.samples.is_empty() && s.region.is_none()));
        }

        let req = Req::new(|_| true, None, 0, 4096).with_stage_samples(PlaneId::U, rect(17, 0, 1, 1));
        let (mut dec, cap) = Decoder::new_with_block_evidence(settings(4).with_skip_film_grain(true), req).unwrap();
        let decoded = decode(&mut dec, fx!("syn-3frame-filmgrain-inter-64x64-10bit.ivf")).unwrap();
        let (r, rep) = (&decoded[0], cap.take().unwrap());
        assert!(r.has_film_grain() && rep.frame.unwrap().provenance == r.provenance() && rep.stages.iter().find(|s| s.stage == Reference).unwrap().samples == [961]);
        let u17 = |p: &Picture| match p.plane(PlaneId::U).unwrap() { PictureSamples::Ten(pl) => pl.visible_rows().next().unwrap()[17], PictureSamples::Eight(_) => unreachable!() };
        let pres = r.apply_film_grain().unwrap();
        assert_eq!((r.provenance(), u17(&pres), u17(r)), (pres.provenance(), 940, 961));

        let (rep, _) = capture(fx!("syn-4frame-mono-inter-256x128.ivf"), 1, Req::new(|_| true, None, 0, 4096).with_stage_samples(PlaneId::V, rect(0, 0, 1, 1)));
        assert!(rep.status == St::Unavailable && rep.frame.is_some() && rep.stages.is_empty());
    }

    fn full_plane_stage_samples_cover_each_block_within_the_budget() {
        use Stage::{Prediction, Reconstruction, Residual};
        let area = rect(0, 0, 1 << 14, 1 << 14);
        for (name, fx) in [
            ("smooth", &fx!("syn-smooth-intra-64x64-10bit-q80.ivf")[..]), ("DIP and CfL", fx!("syn-cfl-deferred-422-256x192-q220.ivf")),
            ("CfL 4:4:4", fx!("syn-cfl-444-intra-64x64-q255.ivf")), ("MHCCP", fx!("syn-mhccp-intra-128x128.ivf")),
            ("IntraBC", COPY), ("TIP", fx!("syn-tip-420-optflow-132x100-q230.ivf")),
            ("chroma without units", fx!("syn-4frame-inter-skip-chroma-256x128.ivf")),
        ] {
            for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
                let req = Req::new(|_| true, None, 0, usize::MAX).with_stage_samples(plane, area).with_frame_limit(NonZeroUsize::MAX);
                let (mut dec, cap) = Decoder::new_with_block_evidence(settings(4), req).unwrap();
                assert_eq!(pic_hashes(&decode(&mut dec, fx).unwrap()), base_hashes(fx));
                let mut walked = 0;
                while let Some(rep) = cap.take() {
                    let of = |stage| rep.stages.iter().find(|s| s.stage == stage).unwrap();
                    let (pred, res, recon) = (of(Prediction), of(Residual), of(Reconstruction));
                    if recon.status == StEv::Unsupported { continue; }
                    walked += 1;
                    assert_eq!((pred.region, res.region), (Some(pred.plane_extent), Some(pred.plane_extent)), "{name} {plane:?}");
                    let max = (1 << pred.bit_depth.bits()) - 1;
                    assert!(pred.samples.iter().zip(&res.samples).map(|(p, r)| (p + r).clamp(0, max)).eq(recon.samples.iter().copied()), "{name} {plane:?}");
                }
                assert!(walked > 0, "{name} {plane:?}");
            }
        }
        for (budget, status) in [(9 * 4 * 128 * 64, St::Complete), (9 * 4 * 128 * 64 - 1, St::Truncated)] {
            let (rep, _) = capture(TILES, 1, Req::new(|_| true, None, 0, budget).with_stage_samples(PlaneId::Y, area));
            assert_eq!(rep.status, status);
        }
    }

    fn entropy_prefix_attribution_budgets_paging_range_and_cctx() {
        let chk_ent = |fx: &[u8], tile, coded, skip_ctx, cdfs: &[(usize, u32, &[u16])], byp: &[(usize, u32, u8)], states: &[(u16, u16, i64)]| {
            let tx = sel_tx(fx, tile, PlaneId::Y, coded);
            let sc = EntScope::Transform(tx);
            let (rep, pics) = capture(fx, 4, Req::new(|_| true, None, 100_000, usize::MAX).with_entropy(sc));
            assert!(rep.status == St::Complete && rep.records.is_empty() && pic_hashes(&pics) == base_hashes(fx));
            let ev = rep.entropy.unwrap();
            assert!(ev.scope == sc && ev.tile_payload_bytes > 0);
            let regs = |s: EntropyState| {
                assert_eq!(s.consumed_bits, 8 * ev.tile_payload_bytes - s.max_bits.max(0) as u64);
                (s.range, s.value, s.max_bits)
            };
            for (i, pair) in states.windows(2).enumerate() {
                assert_eq!((regs(ev.symbols[i].before), regs(ev.symbols[i].after)), (pair[0], pair[1]));
            }
            if fx == TILES && tile == 0 {
                for (i, val, bits) in [(5, 5, 5), (6, 2, 3)] {
                    assert_eq!((ev.symbols[i].coding, ev.symbols[i].value, ev.symbols[i].bypass_bits), (EntropyCoding::Unary, val, bits));
                }
            }
            let mut ord = 0;
            for (i, s) in ev.symbols.iter().enumerate() {
                if i != 0 { assert_eq!(ev.symbols[i - 1].after, s.before); }
                if s.coding == EntropyCoding::Cdf {
                    assert_eq!((s.range, s.interval << s.normalization_bits, s.before.max_bits - s.after.max_bits), (s.before.range, s.after.range, i64::from(s.normalization_bits)));
                    assert!(s.cdf_after.is_some());
                }
                assert!(ev.transform_for(i) == Some(tx) && s.ordinal == ord && s.estimated_bits().unwrap().is_finite());
                ord += u64::from(s.bypass_bits.max(1));
            }
            assert_eq!(ord, ev.end_ordinal);
            let (sk, eob) = (ev.symbols[0].syntax.unwrap(), ev.symbols[1].syntax.unwrap());
            assert_eq!((sk.key, sk.values[2], sk.context), ("all_zero", skip_ctx, "plane_type,tx_size_ctx,txb_skip_ctx"));
            assert_eq!((eob.key, eob.context, &eob.values[..2]), ("eob_pt", "eob_multi_size,eob_ctx", &[6, 0][..]));
            for &(i, val, cut) in cdfs {
                let (s, cdf) = (ev.symbols[i], ev.symbols[i].cdf.unwrap());
                assert_eq!((s.coding, s.value, usize::from(cdf.arity)), (EntropyCoding::Cdf, val, cut.len() + 1));
                assert!(cdf.adaptation_count == 0 && cdf.cutoffs.iter().zip(cut).all(|(&a, &e)| a == 32768 - e));
            }
            for &(i, val, bits) in byp {
                let s = ev.symbols[i];
                assert_eq!((s.coding, s.value, s.bypass_bits, s.estimated_bits()), (EntropyCoding::Bypass, val, bits, Some(f64::from(bits))));
            }
        };
        let c1: &[u16] = &[26930, 23847, 18314, 11606, 4880, 493, 344];
        chk_ent(TILES, 0, rect(0, 0, 64, 64), 0, &[(0, 0, &[85]), (1, 0, c1), (2, 4, &[4545, 1120, 457, 241]), (3, 3, &[18803, 11789, 6250]), (4, 0, &[12660])], &[], &[(59488, 48833, 18), (59376, 48721, 18), (42656, 36, 16), (49152, 9229, 8), (37056, 36917, 6), (45744, 45467, 5), (45744, 36911, 0), (45744, 20831, -3), (45744, 13103, -7)]);
        chk_ent(TILES, 1, rect(64, 0, 64, 32), 0, &[(0, 0, &[85]), (1, 4, c1), (2, 0, &[12404]), (4, 0, &[584, 73, 24, 20])], &[(3, 1, 2)], &[(52432, 16693, 56), (52336, 16597, 56), (42528, 35094, 54), (53024, 38156, 53), (53024, 46576, 51), (52048, 45600, 51)]);
        chk_ent(FILTERS, 0, rect(0, 0, 32, 32), 1, &[(0, 0, &[32164]), (1, 7, &[32134, 30991, 28895, 26475, 20115, 8943, 8056]), (3, 1, &[14442]), (5, 0, &[477, 20]), (9, 1, &[4677, 126, 20])], &[(2, 3, 2), (4, 255, 8)], &[(45888, 45016, 61102), (55808, 2, 61096), (54144, 9, 61094), (54144, 36, 61092), (47472, 73, 61091), (47472, 18798, 61083)]);

        let blk = BlkId::new(1, Tree::Shared, rect(64, 0, 64, 32));
        let (rep, _) = capture(TILES, 4, Req::new(|_| true, None, 1000, usize::MAX).with_entropy(EntScope::Block(blk)));
        let ent = rep.entropy.unwrap();
        assert_eq!((rep.status, ent.transform_for(0), ent.transform_for(ent.symbols.len())), (St::Complete, None, None));
        let owners: HashSet<_> = (0..ent.symbols.len()).filter_map(|i| ent.transform_for(i)).collect();
        assert_eq!(owners, HashSet::from([BlockTransformId::new(blk, PlaneId::Y, rect(64, 0, 64, 32)), BlockTransformId::new(blk, PlaneId::U, rect(32, 0, 32, 16)), BlockTransformId::new(blk, PlaneId::V, rect(32, 0, 32, 16))]));
        assert!(ent.symbols.iter().enumerate().all(|(i, s)| s.syntax.is_none_or(|x| x.key != "all_zero") || ent.transform_for(i).is_some()));

        let (sc0, tiles_exp) = (EntScope::Block(BlkId::new(0, Tree::Shared, rect(0, 0, 64, 64))), base_hashes(TILES));
        for (evs, bytes) in [(2, usize::MAX), (usize::MAX, 3 * size_of::<EntropySymbol>() - 1)] {
            let (rep, pics) = capture(TILES, 1, Req::new(|_| true, None, evs, bytes).with_entropy(sc0));
            let ev = rep.entropy.unwrap();
            assert!(rep.status == St::Truncated && ev.symbols.len() == 2 && ev.symbols.capacity() <= 2 && ev.end_ordinal > ev.symbols[1].ordinal && pic_hashes(&pics) == tiles_exp);
        }
        let polls = AtomicUsize::new(0);
        let (rep, pics) = capture(TILES, 1, Req::new(|_| true, None, 100, usize::MAX).with_entropy(sc0).with_cancellation(move || polls.fetch_add(1, Ordering::Relaxed) >= 2));
        let ev = rep.entropy.unwrap();
        assert!(rep.status == St::Cancelled && ev.symbols.len() == 2 && ev.end_ordinal > ev.symbols[1].ordinal && pic_hashes(&pics) == tiles_exp);

        let owners_of = |e: &BlockEntropyEvidence| -> Vec<_> { (0..e.symbols.len()).map(|i| e.transform_for(i)).collect() };
        let mut split_reads = 0;
        for (fx, coded) in [(TILES, rect(0, 0, 64, 64)), (FILTERS, rect(0, 0, 32, 32))] {
            let (tx, exp) = (sel_tx(fx, 0, PlaneId::Y, coded), base_hashes(fx));
            for sc in [EntScope::Block(tx.block), EntScope::Transform(tx)] {
                let part = |start: u64, evs: usize| {
                    let (rep, pics) = capture(fx, 4, Req::new(|_| true, None, evs, usize::MAX).with_entropy(sc).with_entropy_start(start));
                    assert_eq!(pic_hashes(&pics), exp);
                    (rep.status, rep.entropy.unwrap())
                };
                let (st, full) = part(0, 100_000);
                let page_len = full.symbols.len().div_ceil(3);
                assert!(st == St::Complete && page_len > 1);
                let (full_o, mid, split) = (owners_of(&full), full.symbols.len() / 2, full.symbols.iter().position(|r| r.bypass_bits > 1));
                split_reads += usize::from(split.is_some());
                for (start, first) in [(full.symbols[mid].ordinal, mid)].into_iter().chain(split.map(|i| (full.symbols[i].ordinal + 1, i + 1))) {
                    let (s, tail) = part(start, 100_000);
                    assert!(s == St::Complete && tail.end_ordinal == full.end_ordinal && tail.symbols == full.symbols[first..] && owners_of(&tail) == full_o[first..]);
                }
                let (mut start, mut idx, mut trunc_mid) = (0, 0, false);
                loop {
                    let (s, page) = part(start, page_len);
                    let end = idx + page.symbols.len();
                    assert!(page.symbols == full.symbols[idx..end] && owners_of(&page) == full_o[idx..end] && page.end_ordinal == full.end_ordinal);
                    idx = end;
                    if s == St::Complete { break; }
                    assert_eq!(s, St::Truncated);
                    trunc_mid |= start > 0;
                    let last = page.symbols[page_len - 1];
                    start = last.ordinal + u64::from(last.bypass_bits.max(1));
                }
                assert!(idx == full.symbols.len() && trunc_mid);
                for start in [full.end_ordinal, u64::MAX] {
                    let (s, empty) = part(start, page_len);
                    assert!(s == St::Complete && empty.symbols.is_empty() && empty.end_ordinal == full.end_ordinal);
                }
            }
        }
        assert!(split_reads > 0);

        let req = Req::new(|_| true, None, 100_000, usize::MAX).with_entropy(sc0).with_frame_limit(NonZeroUsize::new(2).unwrap());
        let (mut dec, cap) = Decoder::new_with_block_evidence(settings(4), req).unwrap();
        let pics = decode(&mut dec, SUBPEL).unwrap();
        let (r0, r1) = (cap.take().unwrap(), cap.take().unwrap());
        let (e0, e1) = (r0.entropy.unwrap(), r1.entropy.unwrap());
        assert_eq!((r0.status, r1.status, r0.frame.unwrap().provenance, r1.frame.unwrap().provenance), (St::Complete, St::Complete, pics[0].provenance(), pics[1].provenance()));
        assert!(e0.scope == sc0 && e1.scope == sc0 && e0.symbols[0].ordinal == 0 && e1.symbols[0].ordinal == 0 && e0.symbols != e1.symbols && cap.is_finished());

        let cctx = fx!("syn-cctx-444-intra-128x128.ivf");
        let tx = sel_tx(cctx, 0, PlaneId::U, rect(12, 4, 4, 4));
        for sc in [EntScope::Block(tx.block), EntScope::Transform(tx)] {
            let (rep, _) = capture(cctx, 1, Req::new(|_| true, None, 100_000, usize::MAX).with_entropy(sc));
            let ev = rep.entropy.unwrap();
            assert!(rep.status == St::Complete && ev.symbols.iter().enumerate().any(|(i, s)| s.value == 5 && s.syntax.is_some_and(|x| x.key == "cctx_type") && ev.transform_for(i).is_none()));
            assert!((0..ev.symbols.len()).any(|i| ev.transform_for(i) == Some(tx)));
        }
    }

    fn one_pass_entropy_costs_match_single_block_captures() {
        let costs_of = |r: &BlockEvidenceRecord| if let Data::EntropyCosts(c) = r.data { Some((r.id, [c.block, c.shared_uv, c.y, c.u, c.v].map(|g| (g.reads, g.unpriced_reads, g.bypass_bits, g.bits)))) } else { None };
        let req = |evs| Req::new(|_| true, None, evs, usize::MAX).with_kind(Kind::Blocks).with_entropy_costs();
        let (mut shared, mut chroma_tree) = (0, false);
        for fx in [TILES, FILTERS, SDP, fx!("syn-cctx-444-intra-128x128.ivf")] {
            let (rep, pics) = capture(fx, 4, req(100_000));
            assert!(rep.status == St::Complete && rep.entropy.is_none() && pic_hashes(&pics) == base_hashes(fx));
            let blocks: HashSet<_> = rep.records.iter().filter(|r| matches!(r.data, Data::Block(_))).map(|r| r.id).collect();
            let costs: Vec<_> = rep.records.iter().filter_map(costs_of).collect();
            assert!(costs.len() == blocks.len() && costs.iter().all(|(id, _)| blocks.contains(id)));
            for (id, got) in costs {
                let (rep, _) = capture(fx, 1, Req::new(|_| true, None, usize::MAX, usize::MAX).with_entropy(EntScope::Block(id)));
                let ev = rep.entropy.unwrap();
                let mut exp = [(0, 0, 0, 0.0); 5];
                for (i, s) in ev.symbols.iter().enumerate() {
                    let group = match ev.transform_for(i).map(|t| t.plane) {
                        None => usize::from(s.syntax.is_some_and(|x| x.key == "cctx_type")),
                        Some(plane) => 2 + plane.index(),
                    };
                    exp[group].0 += 1;
                    exp[group].2 += u32::from(s.bypass_bits);
                    exp[group].3 += s.estimated_bits().unwrap();
                }
                assert_eq!((rep.status, got), (St::Complete, exp), "{id:?}");
                shared += got[1].0;
                chroma_tree |= id.tree == Tree::Chroma && got[3].0 > 0;
            }
        }
        assert!(shared > 0 && chroma_tree);

        let (rep, pics) = capture(TILES, 4, req(3));
        assert!(rep.status == St::Truncated && rep.records.len() == 3 && pic_hashes(&pics) == base_hashes(TILES));
        let (rep, _) = capture(TILES, 1, req(100).with_kind(Kind::Blocks));
        assert!(rep.records.iter().all(|r| costs_of(r).is_none()));
    }
}

#[path = "block_evidence/filtering.rs"]
mod filtering;
#[path = "block_evidence/prediction.rs"]
mod prediction;
#[path = "block_evidence/residual.rs"]
mod residual;
