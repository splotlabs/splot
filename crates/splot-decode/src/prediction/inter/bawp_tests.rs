// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{
    ReferenceSamples, TemplatePairs, TemplateStats, apply_bawp, apply_intrabc_morph_pred,
    bawp_reference_luma_rows, bawp_template_counts,
};
use crate::pipeline::frame_progress::PublishedFrame;
use crate::pipeline::inflight::{FrameSlotWriter, RefFrameSlot};
use crate::prediction::inter::reference::{HeldFrameSamples, ReferencePlanes};
use crate::prediction::inter::{
    BawpSyntax, InterBlock, MotionVector, PlacedInterBlock, mc::CompoundBlend,
};
use splot_recon::{
    BitDepth, CurrentFrameWorkspace, DecodedFrame, DecodedFrameInfo, FramePlanes,
    InterpolationFilter, OutputIndex, PixelFormat, Plane, PlaneId, PlaneRect, PlaneSize,
};

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

macro_rules! helpers { ($($item:item)*) => { $($item)* }; }
macro_rules! test_fns { ($(fn $n:ident() $(-> $r:ty)? $b:block)*) => { $(#[test] fn $n() $(-> $r)? $b)* }; }

helpers! {
    pub(super) fn oracle_stats(arms: [(usize, usize); 2], pair: impl Fn(usize, usize) -> (u16, u16)) -> TemplateStats {
        let mut stats = TemplateStats::default();
        for (arm, (len, num)) in arms.into_iter().enumerate() {
            if num == 0 { continue; }
            let step = len / num;
            for i in (step >> 1..len).step_by(step) {
                let (x, y) = pair(arm, i);
                let (x, y) = (i32::from(x), i32::from(y));
                (stats.sum_x, stats.sum_y, stats.sum_xy, stats.sum_xx) = (stats.sum_x + x, stats.sum_y + y, stats.sum_xy + x * y, stats.sum_xx + x * x);
            }
            stats.count += num as i32;
        }
        stats
    }

    fn bawp_syntax(chroma: bool, avail_up: bool, avail_left: bool) -> BawpSyntax {
        BawpSyntax { enabled: true, chroma, avail_up, avail_left, ..BawpSyntax::default() }
    }

    fn run_bawp(ws: &mut CurrentFrameWorkspace<u8>, reference: ReferenceSamples<'_, u8>, (x, y, w, h): (usize, usize, usize, usize), mv: MotionVector, syntax: BawpSyntax) -> crate::Result<()> {
        let placed = PlacedInterBlock {
            luma: [x, y, w, h].map(|v| v as u32), chroma_luma: [x, y, w, h].map(|v| v as u32),
            predict_chroma: false, sub8x8_chroma: false, interintra_chroma: false,
            interintra_edges: [crate::pipeline::reconstruct::IntraEdgeAvailability::new(true, true); 2],
            block: InterBlock {
                ref_frame0: 0, ref_frame1: None, mv: MotionVector::ZERO, mv1: MotionVector::ZERO,
                interp: InterpolationFilter::EightTap, bawp: BawpSyntax::default(),
                interintra: None, compound_blend: CompoundBlend::default(), optflow_distances: None, residual: None,
            },
            warp_params: [None, None],
        };
        crate::test_support::with_auto_backend!(b => apply_bawp(b, ws, reference, placed.geom(), syntax, mv, splot_core::span::ByteOffset::new(0)))
    }

    fn frame_info(fmt: PixelFormat, w: usize, h: usize) -> TestResult<DecodedFrameInfo> {
        Ok(DecodedFrameInfo::new(OutputIndex::new(0), BitDepth::Eight, fmt, PlaneSize::new(w, h)?, PlaneRect::new(0, 0, w, h)?)?)
    }

    fn workspace(fmt: PixelFormat, w: usize, h: usize, fill: u8) -> TestResult<CurrentFrameWorkspace<u8>> {
        Ok(CurrentFrameWorkspace::new(frame_info(fmt, w, h)?, fill)?)
    }

    fn flat_frame(fmt: PixelFormat, w: usize, h: usize, fills: [u8; 3]) -> TestResult<DecodedFrame<u8>> {
        let mk = |pw, ph, fill| -> TestResult<Plane<u8>> { Ok(Plane::from_vec(PlaneSize::new(pw, ph)?, pw, PlaneRect::new(0, 0, pw, ph)?, vec![fill; pw * ph])?) };
        let (cw, ch) = (w.div_ceil(1 << fmt.subsampling_x()), h.div_ceil(1 << fmt.subsampling_y()));
        Ok(DecodedFrame::try_new(crate::test_support::test_backend(), frame_info(fmt, w, h)?, FramePlanes::new(mk(w, h, fills[0])?, Some(mk(cw, ch, fills[1])?), Some(mk(cw, ch, fills[2])?)))?)
    }

    fn published_reference(w: usize, h: usize, rows: usize, fill: u8) -> TestResult<(RefFrameSlot<u8>, FrameSlotWriter<u8>)> {
        let (slot, writer) = RefFrameSlot::<u8>::pending(frame_info(PixelFormat::Yuv444, w, h)?)?;
        let progress = writer.progress_handle();
        progress.begin(&[(0, rows), (rows, h)])?;
        let mut lease = progress.direct_stripe(0).ok_or_else(|| format!("published {rows}-row stripe lease"))?;
        let mut target = lease.take_target().ok_or("published stripe target")?;
        for plane in [PlaneId::Y, PlaneId::U, PlaneId::V] {
            target.take(plane).ok_or("published plane target")?.u8_samples_mut().ok_or("published eight-bit plane")?.fill(fill);
        }
        assert!(lease.submit());
        Ok((slot, writer))
    }
}

test_fns! {
    fn template_counts_and_lane_sums_match_oracle() {
        for ((bw, bh, luma, up, left), exp) in [
            ((16, 16, true, true, true), (16, 16, 16, 16)), ((12, 16, true, true, true), (8, 16, 8, 8)),
            ((16, 12, true, true, true), (16, 8, 8, 8)), ((4, 4, true, true, true), (4, 4, 4, 4)),
            ((16, 4, true, true, true), (16, 4, 16, 0)), ((4, 16, true, true, true), (4, 16, 0, 16)),
            ((32, 8, true, true, false), (16, 8, 16, 0)), ((8, 32, true, false, true), (8, 16, 0, 16)),
            ((32, 32, false, true, true), (8, 8, 8, 8)), ((12, 12, false, true, true), (8, 8, 8, 8)),
            ((64, 64, true, false, false), (16, 16, 0, 0)),
        ] {
            assert_eq!(bawp_template_counts(bw, bh, luma, up, left), exp);
        }
        for bw in [4, 8, 12, 16, 32, 64] {
            for bh in [4, 8, 12, 16, 32, 64] {
                for (luma, up, left) in [(true, true, true), (false, true, true), (true, true, false), (true, false, true), (true, false, false)] {
                    let (w, h, num_up, num_left) = bawp_template_counts(bw, bh, luma, up, left);
                    for (max, seed) in [(255u16, 3usize), (1023, 7), (1023, 0)] {
                        let pair = |arm: usize, i: usize| {
                            let k = (arm * 16 + i) * 2_654_435_761 + seed;
                            let val = |n: usize| match n % 5 { 0 => max, 1 => 0, _ => (n >> 9) as u16 % (max + 1) };
                            (val(k), val(k / 3 + 1))
                        };
                        let want = oracle_stats([(w, num_up), (h, num_left)], pair);
                        for row_len in [w, 16, 24] {
                            let rows: [Vec<u16>; 2] = core::array::from_fn(|s| (0..row_len).map(|i| if i < w { [pair(0, i).0, pair(0, i).1][s] } else { max - 1 }).collect());
                            let bytes: [Vec<u8>; 2] = rows.clone().map(|r| r.into_iter().map(|v| v as u8).collect());
                            let (mut pairs, mut byte_pairs) = (TemplatePairs::default(), TemplatePairs::default());
                            if num_up > 0 {
                                assert!(pairs.add_above((w, num_up), [&rows[0][..], &rows[1]]).is_some() && byte_pairs.add_above((w, num_up), [&bytes[0][..], &bytes[1]]).is_some());
                            }
                            if num_left > 0 {
                                assert!(pairs.add_left((h, num_left), |i| Some(pair(1, i))).is_some() && byte_pairs.add_left((h, num_left), |i| Some(pair(1, i))).is_some());
                            }
                            assert_eq!(crate::test_support::with_auto_backend!(b => pairs.stats(b)), want);
                            if max == 255 { assert_eq!(crate::test_support::with_auto_backend!(b => byte_pairs.stats(b)), want); }
                        }
                    }
                }
            }
        }
        let mut pairs = TemplatePairs::default();
        assert!(pairs.add_above((16, 16), [&[1023u16; 16][..], &[1023; 16]]).is_some() && pairs.add_left((16, 16), |_| Some((1023, 1023))).is_some());
        let full = oracle_stats([(16, 16); 2], |_, _| (1023, 1023));
        assert_eq!((crate::test_support::with_auto_backend!(b => pairs.stats(b)), full.sum_xx), (full, 32 * 1023 * 1023));
        assert!(TemplatePairs::default().add_above((8, 8), [&[0u16; 7][..], &[0; 8]]).is_none());
    }

    fn template_reduction_masks_unused_columns_and_keeps_both_halves() {
        use splot_core::simd::{SimdPolicy, resolve_backend};
        let mut seed = 0xff12_83d7u32;
        for max in [255u16, 1023] {
            for (len, num) in (1..=16usize).map(|len| (len, 1 << len.ilog2())) {
                let rows: [[u16; 16]; 4] = core::array::from_fn(|_| core::array::from_fn(|_| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    (seed >> 16) as u16 & max
                }));
                let pair = |arm: usize, i: usize| (rows[2 * arm][i], rows[2 * arm + 1][i]);
                let mut pairs = TemplatePairs::default();
                pairs.add_above((len, num), [&rows[0], &rows[1]]).unwrap();
                pairs.add_left((num, num), |i| Some(pair(1, i))).unwrap();
                let expected = oracle_stats([(len, num), (num, num)], pair);
                assert_eq!(pairs.stats(crate::test_support::test_backend()), expected);
                if let Ok(floor) = resolve_backend(SimdPolicy::Sse2) {
                    assert_eq!(pairs.stats(floor), expected);
                }
            }
        }
    }

    fn intrabc_morph_pred_adapts_available_and_edge_clipped_blocks() -> TestResult {
        for (dims, fill, edge, rect, avail, mv, checks) in [
            ((160, 160), 40u8, Some((24..40, 23)), (16, 16, 128, 128), (true, true), MotionVector { row: 64, col: 64 }, &[(16, 16, 60u8), (143, 143, 60)][..]),
            ((48, 36), 40, Some((16..32, 15)), (16, 16, 16, 20), (true, true), MotionVector { row: -64, col: -64 }, &[(16, 16, 20), (31, 35, 20), (32, 16, 40)]),
        ] {
            let mut ws = workspace(PixelFormat::Yuv420, dims.0, dims.1, fill)?;
            if let Some((span, border)) = edge {
                for i in span {
                    ws.set_reconstructed_sample(PlaneId::Y, i, border, 20)?;
                    ws.set_reconstructed_sample(PlaneId::Y, border, i, 20)?;
                }
            }
            let target = PlaneRect::new(rect.0, rect.1, rect.2, rect.3)?;
            crate::test_support::with_auto_backend!(b => apply_intrabc_morph_pred(b, &mut ws, target, avail, mv))?;
            for &(x, y, expected) in checks { assert_eq!(ws.reconstructed_sample(PlaneId::Y, x, y)?, expected); }
        }
        let mut ws = workspace(PixelFormat::Yuv420, 8, 8, 77)?;
        let outside = crate::test_support::with_auto_backend!(b => apply_intrabc_morph_pred(b, &mut ws, PlaneRect::new(0, 0, 4, 4)?, (false, false), MotionVector::ZERO));
        assert!(matches!(outside, Err(crate::DecodeError::HeaderState { .. })), "{outside:?}");
        Ok(())
    }

    fn inter_bawp_adapts_luma_and_enforces_published_row_bound() -> TestResult {
        let (mut ws, reference) = (workspace(PixelFormat::Yuv420, 160, 160, 40)?, flat_frame(PixelFormat::Yuv420, 160, 160, [20; 3])?);
        run_bawp(&mut ws, ReferencePlanes::settled(&reference), (16, 16, 128, 128), MotionVector::ZERO, bawp_syntax(false, true, true))?;
        for (x, y, expected) in [(16, 16, 60), (143, 143, 60), (15, 15, 40)] { assert_eq!(ws.reconstructed_sample(PlaneId::Y, x, y)?, expected); }
        for (least, chroma) in [(-56, false), (-48, true)] {
            for (row, col, inside) in [
                (0, 0, true), (least, least, true), (128, 128, true),
                (least - 8, 0, false), (0, least - 8, false), (136, 0, false), (0, 136, false),
            ] {
                let (mut ws, reference) = (workspace(PixelFormat::Yuv420, 32, 32, 40)?, flat_frame(PixelFormat::Yuv420, 32, 32, [20; 3])?);
                let res = run_bawp(&mut ws, ReferencePlanes::settled(&reference), (8, 8, 8, 8), MotionVector { row, col }, bawp_syntax(chroma, true, true));
                match res {
                    Ok(()) => assert!(inside, "({row}, {col})"),
                    Err(crate::DecodeError::MalformedSource { issue }) => assert!(!inside && issue.spec_section() == Some("7.13.3.25"), "({row}, {col}): {issue}"),
                    Err(err) => return Err(err.into()),
                }
            }
        }
        let needed = bawp_reference_luma_rows(16, 128, 0) as usize;
        assert_eq!(needed, 32);
        let run_with_rows = |rows| -> TestResult<(CurrentFrameWorkspace<u8>, crate::Result<()>)> {
            let (slot, _writer) = published_reference(160, 160, rows, 20)?;
            let frame = PublishedFrame::of_slot(&slot).ok_or("published frame")?;
            let mut ws = workspace(PixelFormat::Yuv420, 160, 160, 40)?;
            let res = run_bawp(&mut ws, ReferencePlanes::leaked(HeldFrameSamples::Filtering(frame)), (16, 16, 128, 128), MotionVector::ZERO, bawp_syntax(false, true, true));
            Ok((ws, res))
        };
        let (ws_ok, ok_res) = run_with_rows(needed)?;
        ok_res?;
        assert_eq!(ws_ok.reconstructed_sample(PlaneId::Y, 16, 16)?, 60);
        let refused = format!("{}", run_with_rows(needed - 1)?.1.unwrap_err());
        assert!(refused.contains("published"), "got {refused:?}");
        Ok(())
    }

    fn inter_bawp_uses_full_resolution_444_chroma_geometry() -> TestResult {
        let (mut ws, reference) = (workspace(PixelFormat::Yuv444, 16, 16, 40)?, flat_frame(PixelFormat::Yuv444, 16, 16, [20; 3])?);
        run_bawp(&mut ws, ReferencePlanes::settled(&reference), (4, 4, 8, 8), MotionVector::ZERO, bawp_syntax(true, true, true))?;
        assert_eq!((ws.reconstructed_sample(PlaneId::U, 4, 4)?, ws.reconstructed_sample(PlaneId::V, 4, 4)?, ws.reconstructed_sample(PlaneId::U, 2, 2)?), (60, 60, 40));
        Ok(())
    }
}
