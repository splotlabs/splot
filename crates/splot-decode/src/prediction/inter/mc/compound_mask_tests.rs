// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::super::blend::blend_compound_average;
use super::super::{CWP_EQUAL, CompoundBlend};
use super::*;
use crate::prediction::inter::mv_scaling::derive_plane_scaling;

const SIDES: [usize; 6] = [8, 16, 32, 64, 128, 256];
const SUBSAMPLINGS: [(u32, u32); 3] = [(0, 0), (1, 0), (1, 1)];
const DEPTHS: [Depth; 4] = [
    Depth::Narrow,
    Depth::NarrowTen,
    Depth::WideEight,
    Depth::WideTen,
];

macro_rules! helpers { ($($item:item)*) => { $($item)* }; }
macro_rules! test_fns { ($(fn $n:ident() $b:block)*) => { $(#[test] fn $n() $b)* }; }

helpers! {
    #[derive(Clone, Copy, Debug)]
    enum Depth { Narrow, NarrowTen, WideEight, WideTen }
    impl Depth { fn bit_depth(self) -> BitDepth { if matches!(self, Self::NarrowTen | Self::WideTen) { BitDepth::Ten } else { BitDepth::Eight } } }

    fn predictors(len: usize, seed: u32, depth: Depth) -> [Vec<i32>; 2] {
        let (low, high) = if matches!(depth, Depth::NarrowTen | Depth::WideTen) { (-20588, 36956) } else { (-5132, 9212) };
        let mut state = seed.wrapping_mul(2_654_435_761) | 1;
        let mut next = move || { state ^= state << 13; state ^= state >> 17; state ^= state << 5; state };
        let span = |v: u32| low + (v % (high - low + 1) as u32) as i32;
        let mut preds = [Vec::with_capacity(len), Vec::with_capacity(len)];
        for i in 0..len {
            let (a, b) = match next() % 8 {
                0 => (low, high),
                1 => (high, low),
                2 => { let v = span(next()); (v, v) }
                3 => { let v = span(next()).min(high - 1200); (v, v + (i as i32 % 1200)) }
                _ => (span(next()), span(next())),
            };
            preds[0].push(a);
            preds[1].push(b);
        }
        preds
    }

    #[expect(clippy::many_single_char_names, reason = "the names of the formula")]
    fn scalar_mask_blend(preds: &[Vec<i32>; 2], (w, h): (usize, usize), masks: &[i32], bd: BitDepth) -> Vec<u16> {
        let (stride, max, shift) = (w + 3, i32::from(bd.max_sample()), 10);
        let mut out = vec![0u16; (h - 1) * stride + w];
        for y in 0..h {
            for x in 0..w {
                let (i, m) = (y * w + x, masks[y * w + x]);
                let v = (m * preds[0][i] + (64 - m) * preds[1][i] + (1 << (shift - 1))) >> shift;
                out[y * stride + x] = v.clamp(0, max) as u16;
            }
        }
        out
    }

    fn kernel_mask(depth: Depth, preds: &[Vec<i32>; 2], (w, h): (usize, usize), mask: &[u8]) -> Vec<u16> {
        let (stride, len, refs) = (w + 3, (h - 1) * (w + 3) + w, [preds[0].as_slice(), preds[1].as_slice()]);
        crate::test_support::with_auto_backend!(b => match depth {
            Depth::Narrow => {
                let n = preds.each_ref().map(|p| p.iter().map(|&v| v as i16).collect::<Vec<_>>());
                let mut out = vec![0u8; len];
                splot_recon::blend_mask_u8_with(b, splot_recon::KernelSelection::default(), &mut out, stride, [&n[0], &n[1]], mask, (w, h));
                out.into_iter().map(u16::from).collect()
            }
            Depth::NarrowTen => {
                let n = preds.each_ref().map(|p| p.iter().map(|&v| (v - splot_recon::COMPOUND_BIAS_10BIT) as i16).collect::<Vec<_>>());
                let mut out = vec![0u16; len];
                splot_recon::blend_mask_strided_i16_with(b, &mut out, stride, [&n[0], &n[1]], (mask, w), (w, h), BitDepth::Ten);
                out
            }
            Depth::WideEight => {
                let mut out = vec![0u8; len];
                splot_recon::blend_mask_wide_with(b, splot_recon::KernelSelection::default(), &mut out, stride, refs, mask, (w, h), BitDepth::Eight);
                out.into_iter().map(u16::from).collect()
            }
            Depth::WideTen => {
                let mut out = vec![0u16; len];
                splot_recon::blend_mask_wide_with(b, splot_recon::KernelSelection::default(), &mut out, stride, refs, mask, (w, h), BitDepth::Ten);
                out
            }
        })
    }

    fn kernel_diff(depth: Depth, preds: &[Vec<i32>; 2], (w, h): (usize, usize), inverse: bool, chroma: (&mut [u8], usize, (u32, u32))) -> Vec<u16> {
        let (stride, len, refs, shape) = (w + 3, (h - 1) * (w + 3) + w, [preds[0].as_slice(), preds[1].as_slice()], (inverse, depth.bit_depth()));
        crate::test_support::with_auto_backend!(b => match depth {
            Depth::Narrow => {
                let n = preds.each_ref().map(|p| p.iter().map(|&v| v as i16).collect::<Vec<_>>());
                let mut out = vec![0u8; len];
                splot_recon::blend_diff_weighted_i16_with(b, &mut out, stride, [&n[0], &n[1]], (w, h), (inverse, BitDepth::Eight), Some(chroma));
                out.into_iter().map(u16::from).collect()
            }
            Depth::NarrowTen => {
                let n = preds.each_ref().map(|p| p.iter().map(|&v| (v - splot_recon::COMPOUND_BIAS_10BIT) as i16).collect::<Vec<_>>());
                let mut out = vec![0u16; len];
                splot_recon::blend_diff_weighted_i16_with(b, &mut out, stride, [&n[0], &n[1]], (w, h), (inverse, BitDepth::Ten), Some(chroma));
                out
            }
            Depth::WideEight => {
                let mut out = vec![0u8; len];
                blend_diff_weighted_wide_with(b, splot_recon::KernelSelection::default(), &mut out, stride, refs, (w, h), shape, Some(chroma));
                out.into_iter().map(u16::from).collect()
            }
            Depth::WideTen => {
                let mut out = vec![0u16; len];
                blend_diff_weighted_wide_with(b, splot_recon::KernelSelection::default(), &mut out, stride, refs, (w, h), shape, Some(chroma));
                out
            }
        })
    }
}

test_fns! {
    fn diff_weighted_kernels_match_the_scalar_blend() {
        for (seed, (w, h)) in SIDES.iter().flat_map(|&w| SIDES.iter().map(move |&h| (w, h))).enumerate() {
            for depth in DEPTHS {
                let (preds, bd) = (predictors(w * h, seed as u32, depth), depth.bit_depth());
                let diff_round = u32::from(bd.bits().saturating_sub(8)) + 4;
                for inverse in [false, true] {
                    let luma_mask: Vec<i32> = preds[0].iter().zip(&preds[1]).map(|(&left, &right)| {
                        let base = (38 + ((((left.abs_diff(right) >> (diff_round - 1)) + 1) >> 1) >> 4)).min(64) as i32;
                        if inverse { 64 - base } else { base }
                    }).collect();
                    let lm = luma_mask.as_slice();
                    let want = scalar_mask_blend(&preds, (w, h), lm, bd);
                    for sub @ (sx, sy) in SUBSAMPLINGS {
                        let (cw, ch, sh) = (w >> sx, h >> sy, sx + sy);
                        let mut cm = vec![0u8; cw * ch];
                        assert_eq!(kernel_diff(depth, &preds, (w, h), inverse, (&mut cm, cw, sub)), want);
                        let sub_mask: Vec<i32> = (0..ch).flat_map(|row| (0..cw).map(move |col| {
                            let sum: i32 = (0..1 << sy).flat_map(|dy| (0..1 << sx).map(move |dx| lm[((row << sy) + dy) * w + (col << sx) + dx])).sum();
                            (sum + ((1 << sh) >> 1)) >> sh
                        })).collect();
                        let cp = predictors(cw * ch, !(seed as u32), depth);
                        assert_eq!(kernel_mask(depth, &cp, (cw, ch), &cm), scalar_mask_blend(&cp, (cw, ch), &sub_mask, bd));
                    }
                }
            }
        }
    }

    fn wedge_and_implicit_mask_blends_match_scalar() {
        for (seed, (w, h)) in [(8, 8), (8, 16), (16, 8), (16, 16), (8, 32), (32, 8), (16, 32), (32, 16), (32, 32)].into_iter().enumerate() {
            for index in 0u8..68 {
                for sign in [false, true] {
                    for sub @ (sx, sy) in SUBSAMPLINGS {
                        let (depth, pw, ph) = (DEPTHS[usize::from(index) % DEPTHS.len()], w >> sx, h >> sy);
                        let preds = predictors(pw * ph, seed as u32 * 131 + u32::from(index), depth);
                        let mut mask = vec![0u8; pw * ph];
                        crate::test_support::with_auto_backend!(b => wedge_mask_into_with(b, &mut mask, (pw, ph), (w, h), (usize::from(index), sign), sub)).unwrap();
                        assert!(mask.iter().any(|&m| m != mask[0]));
                        let m_i32: Vec<i32> = mask.iter().map(|&m| i32::from(m)).collect();
                        assert_eq!(kernel_mask(depth, &preds, (pw, ph), &mask), scalar_mask_blend(&preds, (pw, ph), &m_i32, depth.bit_depth()));
                    }
                }
            }
        }
        let ((fw, fh), mvs, (mut seed, mut edge_masks)) = ((160usize, 144usize), [-1200, -700, -130, -9, 0, 7, 300, 900], (0, 0));
        for (w, h) in [(2, 8), (4, 16), (16, 4), (8, 8), (12, 6), (16, 16), (64, 32), (128, 128)] {
            let edges = [0, 8, fw - w, fw.saturating_sub(w / 2)];
            for (&px, &py) in edges.iter().zip(edges.iter().rev()) {
                let py = py.min(fh - h / 2);
                for (&mv0, &mv1) in mvs.iter().zip(mvs.iter().rev().cycle().skip(seed % 3)) {
                    seed += 1;
                    let depth = DEPTHS[seed % DEPTHS.len()];
                    let sc = |r, c| derive_plane_scaling(px as i32, py as i32, r, c, 0, 0, fw as i32, fh as i32, fw as i32, fh as i32);
                    let (scalings, preds) = ([sc(mv0, mv1), sc(mv1 / 3, mv0)], predictors(w * h, seed as u32, depth));
                    let blend = CompoundBlend::Average { implicit_mask: true, cwp_weight: CWP_EQUAL };
                    let mut want = vec![0u16; (h - 1) * (w + 3) + w];
                    let ks = splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Auto).map_or_else(|_| splot_recon::KernelSelection::default(), splot_recon::KernelSelection::of);
                    crate::test_support::with_auto_backend!(b => blend_compound_average::<u16>(b, ks, &preds[0], &preds[1], depth.bit_depth(), w, h, blend, scalings[0], scalings[1], fw, fh, &mut want, w + 3)).unwrap();
                    let mut mask = vec![0; w * h];
                    implicit_mask_map(&mut mask, w, scalings, (fw, fh));
                    edge_masks += usize::from(mask.iter().any(|&m| m != 32));
                    assert_eq!(kernel_mask(depth, &preds, (w, h), &mask), want);
                }
            }
        }
        assert!(edge_masks > seed / 2);

        let (fw, fh) = (40usize, 24usize);
        for (bw, bh) in [(1, 4), (4, 4), (8, 4), (16, 8), (8, 32), (64, 64)] {
            let near = |sz: usize, fr: usize| { let (side, frame) = (sz as i32, fr as i32); [-side - 1, -side, 1 - side, -3, -1, 0, 1, frame - side - 1, frame - side, frame - side + 1, frame - 3, frame - 1, frame, frame + 1] };
            let starts: Vec<(i32, i32)> = near(bw, fw).into_iter().flat_map(|sx| near(bh, fh).into_iter().map(move |sy| (sx, sy))).collect();
            for (idx, &s0) in starts.iter().enumerate() {
                for &s1 in starts.iter().skip(idx % 7).step_by(7) {
                    let sc = |(sx, sy): (i32, i32)| PlaneScaling { start_x: (sx << 10) + 300, start_y: (sy << 10) + 700, step_x: 1024, step_y: 1024, scale_x: 0, scale_y: 0, last_x: 0, last_y: 0 };
                    let mut mask = vec![0; bw * bh];
                    implicit_mask_map(&mut mask, bw, [sc(s0), sc(s1)], (fw, fh));
                    let inside = |(px, py): (i32, i32)| (0..fw as i32).contains(&px) && (0..fh as i32).contains(&py);
                    let want: Vec<u8> = (0..bw * bh).map(|pos| { let [in0, in1] = [s0, s1].map(|(sx, sy)| inside((sx + (pos % bw) as i32, sy + (pos / bw) as i32))); (32 + 32 * i32::from(in0) - 32 * i32::from(in1)) as u8 }).collect();
                    assert_eq!(mask, want);
                }
            }
        }
    }
}
