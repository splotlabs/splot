// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! c10-prediction-derivation. Edges and reference rows from AVM raw output.
//! Arithmetic from §§ 7.13.2.10 and 7.13.3.18 in docs/spec/av2/1.0.0/07-decoding-process.md.

use super::*;
use splot_decode::block_evidence::{
    PredictionEvidence, PredictionOperand, PredictionOperation as Op,
};
use splot_recon::{BitDepth, HorizontalFilter, InterpolationFilter};

macro_rules! pfx {
    ($n:literal) => {
        include_bytes!(concat!("../../../../tests/conformance/vectors/valid/", $n))
    };
}

helpers! {
    fn sample(unit: u64, pl: PlaneId, x: usize, y: usize) -> Req {
        Req::new(move |c| c.user_data == unit, None, 1, 2048).with_prediction_sample(pl, x, y).unwrap()
    }
    fn observe(data: &[u8], unit: u64, pl: PlaneId, (x, y): (usize, usize), depth: BitDepth, exp: i32) -> PredictionEvidence {
        let (base, mut obs) = (base_hashes(data), None);
        for threads in [1, 4] {
            let (rep, pics) = capture(data, threads, sample(unit, pl, x, y));
            assert!((rep.status, rep.frame.unwrap().provenance.coded.user_data) == (St::Complete, unit) && pic_hashes(&pics) == base);
            let st = rep.stages.iter().find(|s| s.stage == Stage::Prediction).unwrap();
            assert_eq!((st.status, st.bit_depth, st.plane, st.region, st.samples.as_slice()), (StEv::Applied, depth, pl, Some(rect(x, y, 1, 1)), &[exp][..]));
            let pred = rep.prediction.unwrap();
            if let Some(first) = &obs { assert_eq!(first, &pred); }
            obs = Some(pred);
        }
        obs.unwrap()
    }
    fn check_horiz(p: &PredictionEvidence, mv: Option<(i32, InterpolationFilter)>, row: usize, cols: &[usize], vals: &[u16], wts: &[i32], ar: [i32; 3]) -> HorizontalFilter {
        let Op::Horizontal { reference, vector, interpolation, filter } = p.operation else { unreachable!() };
        assert!(is_ref0(Some(reference), Some(false)));
        if let Some((col, interp)) = mv { assert_eq!((vector, interpolation), (MotionVector { row: 0, col }, interp)); }
        assert_eq!((filter.phase, filter.shifts, p.operands.len(), filter.weights), (8, [3, 11], vals.len(), wts));
        let mut dot = 0;
        for (i, inp) in p.operands.iter().enumerate() {
            assert_eq!((inp.x, inp.y, inp.value), (cols[i], row, vals[i]));
            dot += i32::from(inp.value) * wts[i];
        }
        let rnd = (dot + 4) >> 3;
        assert_eq!([dot, rnd, (128 * rnd + 1024) >> 11], ar);
        filter
    }
}

test_fns! {
    fn prediction_derivation_dc_horizontal_interrupted_and_missing_ref() {
        let (left, left10): (&[u8], &[u8]) = (pfx!("syn-2sb-intra-128x64-q80.ivf"), pfx!("syn-2sb-intra-128x64-10bit-q80.ivf"));
        for (data, pl, d, sh, val) in [(left, PlaneId::Y, BitDepth::Eight, 6, 80), (left10, PlaneId::Y, BitDepth::Ten, 6, 400), (left10, PlaneId::U, BitDepth::Ten, 5, 472)] {
            let sz = 1 << sh;
            let p = observe(data, 17, pl, (sz, 0), d, val);
            assert!((p.block, p.operands.len()) == (rect(sz, 0, sz, sz), sz) && matches!(p.operation, Op::DcLeft { shift } if shift == sh));
            assert!(p.operands.iter().enumerate().all(|(y, o)| (o.x, o.y, i32::from(o.value)) == (sz - 1, y, val)));
        }
        let p = observe(pfx!("syn-2sbcol-intra-64x128-q80.ivf"), 17, PlaneId::Y, (9, 67), BitDepth::Eight, 80);
        assert!(matches!(p.operation, Op::DcAbove { shift: 6 }) && p.operands.len() == 64 && p.operands.iter().enumerate().all(|(x, o)| (o.x, o.y, o.value) == (x, 63, 80)));

        let w8 = [-4, 12, -24, 80, 80, -24, 12, -4];
        let p = observe(SUBPEL, 18, PlaneId::Y, (1, 1), BitDepth::Eight, 167);
        let f = check_horiz(&p, Some((-4, InterpolationFilter::EightTapSharp)), 1, &[0, 0, 0, 0, 1, 2, 3, 4], &[167, 167, 167, 167, 167, 167, 167, 166], &w8, [21380, 2673, 167]);
        assert_eq!(f.origin, [-4, 0]);
        let intr = observe(SUBPEL, 18, PlaneId::Y, (16, 0), BitDepth::Eight, 155);
        assert_eq!(f, check_horiz(&intr, None, 0, &[12, 13, 14, 15, 16, 17, 18, 19], &[159, 159, 157, 157, 154, 154, 151, 151], &w8, [19896, 2487, 155]));

        let pc = observe(FILTERS, 18, PlaneId::U, (0, 64), BitDepth::Ten, 455);
        let fc = check_horiz(&pc, Some((40, InterpolationFilter::EightTapSmooth)), 64, &[0, 1, 2, 3, 4, 5], &[425, 438, 439, 465, 484, 399], &[-2, 14, 52, 52, 14, -2], [58268, 7284, 455]);
        assert_eq!(fc.origin, [0, 64]);

        let base = base_hashes(SUBPEL);
        let lim = |n, b| Req::new(|c| c.user_data == 18, None, n, b).with_prediction_sample(PlaneId::Y, 16, 0).unwrap();
        let b8 = 8 * size_of::<PredictionOperand>();
        for (req, st) in [
            (lim(0, 2048), St::Truncated), (lim(1, b8 - 1), St::Truncated), (lim(1, b8 + 4), St::Truncated),
            (lim(1, 2048).with_cancellation(|| true), St::Cancelled), (sample(18, PlaneId::U, usize::MAX, 0), St::Unavailable),
            (sample(17, PlaneId::Y, 0, 0), St::Unavailable), (lim(0, 2048).with_stage_samples(PlaneId::Y, rect(16, 0, 1, 1)), St::Complete),
        ] {
            let (rep, pics) = capture(SUBPEL, 4, req);
            assert!(rep.status == st && rep.prediction.is_none() && pic_hashes(&pics) == base);
        }

        let (mut dec, cap) = Decoder::new_with_block_evidence(settings(1), sample(18, PlaneId::Y, 16, 0)).unwrap();
        let u = common::temporal_units(SUBPEL);
        assert_eq!(dec.send_data(&[&u[0][..25], &u[1][2..]].concat(), DataProps::default().with_user_data(18)).unwrap(), SendStatus::Accepted);
        dec.drain();
        assert!(matches!(dec.get_picture(), Err(DecodeError::UnsupportedFeature { unsupported: u }) if u.reason() == "missing_random_access_frame"));
        let r = cap.take().unwrap();
        assert!(r.status == St::DecodeFailed && r.prediction.is_none());
    }
}
