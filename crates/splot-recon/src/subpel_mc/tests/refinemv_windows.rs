// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint, selected_case};
use std::hint::black_box;

const STRIDE: usize = 40;
const GUARD: u16 = 165;
type Variant<'a> = (&'a str, &'a str, KernelSource<'a>);

fn plane(seed: u32, [bw, bh, st]: [usize; 3], max: u16) -> Vec<u16> {
    let mut state = seed.wrapping_mul(2_654_435_761) | 1;
    (0..(bh - 1) * st + bw)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 16) as u16 & max
        })
        .collect()
}

fn wp(
    [bw, bh]: [usize; 2],
    [px, py]: [i32; 2],
    [hp, vp]: [i32; 2],
    [pw, ph]: [usize; 2],
    bd: BitDepth,
) -> SubpelPredictParams {
    let cl = |v: i32, sz: usize| v.clamp(0, sz as i32 - 1);
    SubpelPredictParams {
        start_x: (px << 10) + (hp << 6) + 32,
        start_y: (py << 10) + (vp << 6) + 32,
        first_x: cl(px + 1, pw),
        last_x: cl(px + bw as i32 - 1, pw),
        first_y: cl(py + 1, ph),
        last_y: cl(py + bh as i32 - 1, ph),
        bit_depth: bd,
        ..full_pel_params(InterpolationFilter::Bilinear, bw, bh, 0, 0, 1, 1)
    }
}

pub(super) fn scalar_search<T: Copy + Into<u16>>(
    wins: [&[T]; 2],
    [bw, bh]: [usize; 2],
    allow_center: bool,
    shift: u32,
) -> ((i32, i32), bool) {
    let sad = |dx: i32, dy: i32| -> u32 {
        (0..bh - 4)
            .step_by(2)
            .flat_map(|row| {
                (0..bw - 4).map(move |col| {
                    let s0 =
                        wins[0][((2 + dy) as usize + row) * bw + (2 + dx) as usize + col].into();
                    let s1 =
                        wins[1][((2 - dy) as usize + row) * bw + (2 - dx) as usize + col].into();
                    u32::from(s0.abs_diff(s1))
                })
            })
            .sum::<u32>()
            >> shift
    };
    let (mut best, mut best_sad) = ((0, 0), u32::MAX);
    if allow_center {
        let ctr = sad(0, 0);
        best_sad = ctr - (ctr >> 3);
        if best_sad < (2 * (bw - 4) * (bh - 4)) as u32 {
            return (best, true);
        }
    }
    for &(dy, dx) in &REFINEMV_NEIGHBORS {
        let cur = sad(dx, dy);
        if cur < best_sad {
            (best, best_sad) = ((dx, dy), cur);
        }
    }
    (best, false)
}

fn check<T: ReconSample, P: ReconSample + Into<u16>>(
    pls: [&[T]; 2],
    [bw, bh, st]: [usize; 3],
    ps: [SubpelPredictParams; 2],
    bd: BitDepth,
) {
    let (be, sz) = (crate::test_backend(), [ps[0].w, ps[0].h]);
    let vs = pls.map(|pl| PlaneSlice::from_strided(pl, st, bw, bh).unwrap());
    let exp: [Vec<u16>; 2] = [0, 1].map(|i| {
        let mut win = vec![0u16; sz[0] * sz[1]];
        subpel_predict_block_strided_into_with(be, &vs[i], &ps[i], &mut win, sz[0]).unwrap();
        win.truncate(sz[0] * (sz[1] - 1));
        win
    });
    let (shift, pair) = (u32::from(bd.bits() - 8), [&exp[0][..], &exp[1][..]]);
    for allow in [false, true] {
        let (off, hit) = scalar_search(pair, sz, allow, shift);
        let ctr = allow && P::u16_slice(&[]).is_some() && hit;
        let mut wins = [[P::default(); REFINEMV_SEARCH_AREA]; 2];
        assert_eq!(
            refinemv_search_windows_with(
                be,
                [&vs[0], &vs[1]],
                [&ps[0], &ps[1]],
                allow,
                bd,
                wins.each_mut()
            ),
            Some(off)
        );
        for (win, ev) in wins.iter().zip(&exp) {
            assert!(
                win[..ev.len()]
                    .iter()
                    .map(|&sv| sv.into())
                    .zip(ev)
                    .enumerate()
                    .all(|(i, (av, &bv))| {
                        (ctr && !((2..sz[1] - 2).contains(&(i / sz[0]))
                            && (2..sz[0] - 2).contains(&(i % sz[0]))))
                            || av == bv
                    })
            );
        }
    }
    let lanes = if T::u8_slice(&[]).is_some() { 16 } else { 8 };
    for (view, (prm, ev)) in vs.iter().zip(ps.iter().zip(&exp)) {
        let (plan, mut win) = (
            refinemv_window::plan(view, prm, lanes).unwrap(),
            [P::default(); REFINEMV_SEARCH_AREA],
        );
        refinemv_window::predict_window(be, view, &plan, sz, &mut win);
        assert!(
            win[..ev.len()]
                .iter()
                .map(|&sv| sv.into())
                .eq(ev.iter().copied())
        );
        baseline_simd!(s => refinemv_window::generic::window(s, view.samples(), &plan, sz, &mut win));
        assert!(
            win[..ev.len()]
                .iter()
                .map(|&sv| sv.into())
                .eq(ev.iter().copied())
        );
    }
}

#[test]
fn centre_sad_handles_maximum_contrast_and_ignores_unpredicted_lanes() {
    use search_window::generic::centre_sad;
    let mut inset = [u16::MAX; 256];
    for row in inset.chunks_exact_mut(16).skip(2).take(12) {
        row[2..14].fill(0);
    }
    splot_core::with_simd!(crate::test_backend(), simd => {
        let max = BitDepth::Ten.max_sample();
        assert_eq!(centre_sad::<_,24,20,576>(simd,[&[0;576],&[max;576]]),Some(20*10*u32::from(max)));
        assert_eq!(centre_sad::<_,16,12,256>(simd,[&inset,&[0;256]]),Some(0));
    });
}

#[test]
fn refinemv_windows_match_oracle_extremes_and_rejections() {
    let (be, geom) = (crate::test_backend(), [37, 29, 48]);
    for (bd, max) in [(BitDepth::Eight, 255u16), (BitDepth::Ten, 1023)] {
        let len = 28 * 48 + 37;
        let pats = [
            vec![0; len],
            vec![max; len],
            (0..len)
                .map(|i| max * u16::from(i.is_multiple_of(2)))
                .collect(),
            plane(3, geom, max),
        ];
        for (ki, p0) in pats.iter().enumerate() {
            let (p1, sz) = (
                &pats[(ki + 1) % 4],
                [[16, 16], [16, 24], [24, 16], [24, 24]][ki],
            );
            for at in [[-40, -5], [3, 5], [37 - sz[0] as i32, 29 - sz[1] as i32]] {
                let ps = [
                    wp(sz, at, [3, 9], [37, 29], bd),
                    wp(sz, [at[0] - 1, at[1] + 1], [9, 3], [37, 29], bd),
                ];
                check::<u16, u16>([p0, p1], geom, ps, bd);
                if bd == BitDepth::Eight {
                    let [b0, b1] =
                        [p0, p1].map(|pl| pl.iter().map(|&sv| sv as u8).collect::<Vec<_>>());
                    check::<u8, u8>([&b0, &b1], geom, ps, bd);
                    check::<u8, u16>([&b0, &b1], geom, ps, bd);
                }
            }
        }
    }
    let bytes: Vec<u8> = plane(7, [40; 3], 1023).iter().map(|&sv| sv as u8).collect();
    let bv = PlaneSlice::from_strided(&bytes, 40, 40, 40).unwrap();
    let part = PlaneSlice::from_published_strided(&bytes, 40, 40, 40, 30).unwrap();
    let prm = wp([24, 24], [6, 7], [3, 9], [40, 40], BitDepth::Eight);
    let mut bwin = [[0u8; REFINEMV_SEARCH_AREA]; 2];
    for bad in [
        SubpelPredictParams {
            step_x: 1100,
            ..prm
        },
        SubpelPredictParams { w: 12, ..prm },
        SubpelPredictParams {
            interp: InterpolationFilter::EightTap,
            ..prm
        },
        SubpelPredictParams { first_x: -1, ..prm },
        SubpelPredictParams {
            first_y: prm.last_y + 1,
            ..prm
        },
    ] {
        assert_eq!(
            refinemv_search_windows_with(
                be,
                [&bv; 2],
                [&prm, &bad],
                true,
                BitDepth::Eight,
                bwin.each_mut()
            ),
            None
        );
    }
    let low = wp([24, 24], [6, 10], [3, 9], [40, 40], BitDepth::Eight);
    assert_eq!(
        refinemv_search_windows_with(
            be,
            [&bv, &part],
            [&prm, &low],
            true,
            BitDepth::Eight,
            bwin.each_mut()
        ),
        None
    );
    assert_eq!(
        refinemv_search_windows_with(
            be,
            [&bv; 2],
            [&prm; 2],
            true,
            BitDepth::Ten,
            bwin.each_mut()
        ),
        None
    );
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_refinemv_bytes() {
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let (be, sel, isa) = (
        resolved.backend(),
        (policy.as_str(), resolved.name()),
        resolved.backend().kind().as_str(),
    );
    splot_core::with_simd!(be, simd => byte_cases(sel, ("generic", &format!("generic.{isa}"), KernelSource::generic(isa)), simd, search_window::generic::window, search_window::generic::search));
    #[cfg(target_arch = "aarch64")]
    if let Some(tok) = be.neon_token() {
        byte_cases(
            sel,
            ("neon", "neon", KernelSource::NativeSimd("neon")),
            tok,
            search_window::neon::window,
            search_window::neon::search,
        );
    }
    #[cfg(target_arch = "x86_64")]
    if let Some(tok) = be.avx2_token() {
        byte_cases(
            sel,
            ("avx2", "avx2", KernelSource::NativeSimd("avx2")),
            tok,
            search_window::avx2::window,
            search_window::avx2::search,
        );
    }
}

fn mk_fix<'a>(
    (pol, res): (&'a str, &'a str),
    (wl, desc, imp): (&'a str, &'a str, &'a str),
    fp: u64,
    src: KernelSource<'a>,
) -> Fixture<'a> {
    Fixture {
        workload_id: wl,
        descriptor: desc,
        input_fingerprint: fp,
        requested_policy: pol,
        resolved_backend: res,
        implementation: imp,
        source: src,
        production_dispatch: false,
    }
}

fn byte_cases<T: Copy>(
    sel: (&str, &str),
    (var, body, src): Variant<'_>,
    tok: T,
    window: impl Fn(T, &[u8], [usize; 2], [usize; 2], [u8; 2], &mut [u8]),
    search: impl Fn(T, [&[u8]; 2], [usize; 2], bool) -> (i32, i32),
) {
    let words = plane(3, [STRIDE; 3], 255);
    let bytes: Vec<_> = words.iter().map(|&sv| sv as u8).collect();
    for sz @ [bw, bh] in [[16, 16], [16, 24], [24, 16], [24, 24]] {
        let (wl, imp) = (
            format!("refinemv/8/window-{bw}x{bh}"),
            format!("refinemv.byte.window.{body}"),
        );
        let desc = format!(
            r#"{{"version":1,"parity":true,"bit_depth":8,"shape":[{bw},{bh}],"source_shape":[40,40],"stride":{STRIDE},"origin":[6,3],"phase":[3,9],"seed":3,"guard":{GUARD},"pixels_per_call":{}}}"#,
            bw * (bh - 1)
        );
        let fix = mk_fix(
            sel,
            (&wl, &desc, &imp),
            fingerprint(bytes.iter().copied()),
            src,
        );
        check_window(
            &fix,
            var,
            &words,
            &wp(sz, [5, 2], [3, 9], [STRIDE; 2], BitDepth::Eight),
            |out| {
                let (bs, at, gsz, phs) =
                    black_box((bytes.as_slice(), [3 * STRIDE + 6, STRIDE], sz, [3, 9]));
                window(tok, bs, at, gsz, phs, out);
            },
        );
        let wins = [3, 11].map(|sd| {
            plane(sd, [bw, bh, bw], 255)
                .into_iter()
                .map(|sv| sv as u8)
                .collect::<Vec<_>>()
        });
        for (case, sec, allow) in [("neighbors", 1, false), ("center", 0, true)] {
            let pair = [wins[0].as_slice(), wins[sec].as_slice()];
            let (wl, imp) = (
                format!("refinemv/8/prepared-{case}-{bw}x{bh}"),
                format!("refinemv.byte.search.{body}"),
            );
            let desc = format!(
                r#"{{"version":1,"parity":true,"bit_depth":8,"shape":[{bw},{bh}],"stride":{bw},"input":"prepared-byte-windows","row_step":2,"allow_center":{allow}}}"#
            );
            let fix = mk_fix(
                sel,
                (&wl, &desc, &imp),
                fingerprint(pair.into_iter().flatten().copied()),
                src,
            );
            checked_case(
                &format!("{wl}/{var}"),
                &fix,
                &mut (),
                |()| {
                    let (inp, geom, ac) = black_box((pair, [bw, bh - 4], allow));
                    search(tok, inp, geom, ac)
                },
                |(), off| assert_eq!(off, scalar_search(pair, sz, allow, 0).0),
            );
        }
    }
}

fn check_window<T: ReconSample>(
    fix: &Fixture<'_>,
    var: &str,
    words: &[u16],
    prm: &SubpelPredictParams,
    mut run: impl FnMut(&mut [T]),
) {
    let label = format!("{}/{var}", fix.workload_id);
    if !selected_case(&label) {
        return;
    }
    let (area, wr) = (prm.w * prm.h, prm.w * (prm.h - 1));
    let mut out = vec![T::try_from_u16(GUARD).unwrap(); area + 2];
    let ref_px = std::env::var_os("SPLOT_KERNEL_VERIFY")
        .is_some()
        .then(|| reference_subpel(words, STRIDE, STRIDE, prm));
    if let Some(ref rf) = ref_px {
        for (dst, &val) in out[1..=wr].iter_mut().zip(rf) {
            *dst = T::try_from_u16(val ^ 1).unwrap();
        }
    }
    checked_case(
        &label,
        fix,
        &mut out[..],
        |buf| run(&mut buf[1..=area]),
        |buf, ()| {
            let want = ref_px.unwrap_or_else(|| reference_subpel(words, STRIDE, STRIDE, prm));
            assert_eq!(buf[0].to_u16(), GUARD);
            assert!(buf[1..=wr].iter().map(|sv| sv.to_u16()).eq(want));
            assert!(buf[wr + 1..].iter().all(|sv| sv.to_u16() == GUARD));
        },
    );
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_refinemv_planned_windows() {
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let (be, sel, isa) = (
        resolved.backend(),
        (policy.as_str(), resolved.name()),
        resolved.backend().kind().as_str(),
    );
    let body = format!("generic.{isa}");
    splot_core::with_simd!(be, simd => {
        let gv = ("generic", body.as_str(), KernelSource::generic(isa));
        planned_cases::<u8, _>(sel, gv, simd, refinemv_window::generic::window);
        let src = if cfg!(target_arch = "aarch64") { KernelSource::Composite } else { gv.2 };
        planned_cases::<u16, _>(sel, ("generic", &body, src), simd, refinemv_window::generic::window);
    });
    #[cfg(target_arch = "x86_64")]
    if let Some(tok) = be.avx2_token() {
        let av = ("avx2", "avx2", KernelSource::NativeSimd("avx2"));
        planned_cases(sel, av, tok, refinemv_window::avx2::window_u8);
        planned_cases(sel, av, tok, refinemv_window::avx2::window_u16);
    }
}

fn planned_cases<P: ReconSample, T: Copy>(
    sel: (&str, &str),
    (var, body, src): Variant<'_>,
    tok: T,
    window: impl Fn(T, &[P], &refinemv_window::Plan, [usize; 2], &mut [P]),
) {
    let (depth, lanes) = if P::MAX_VALUE == 255 {
        (BitDepth::Eight, 16)
    } else {
        (BitDepth::Ten, 8)
    };
    let (bits, words) = (depth.bits(), plane(3, [STRIDE; 3], depth.max_sample()));
    let pixels: Vec<_> = words
        .iter()
        .map(|&sv| P::try_from_u16(sv).unwrap())
        .collect();
    let (view, imp) = (
        PlaneSlice::from_contiguous(&pixels, STRIDE, STRIDE).unwrap(),
        format!("refinemv.{}.planned-window.{body}", P::TYPE_NAME),
    );
    for sz @ [bw, bh] in [[16, 16], [16, 24], [24, 16], [24, 24]] {
        let prm = wp(sz, [-5, 2], [3, 9], [STRIDE; 2], depth);
        let plan = refinemv_window::plan(&view, &prm, lanes).unwrap();
        let fp = fingerprint(
            pixels
                .iter()
                .flat_map(|sv| sv.to_u16().to_le_bytes().into_iter().take(size_of::<P>()))
                .chain(plan.rows.into_iter().flat_map(i32::to_le_bytes))
                .chain(plan.stride.to_le_bytes())
                .chain(plan.loads.into_iter().flatten().flat_map(i32::to_le_bytes))
                .chain(plan.taps.into_iter().flatten().flatten().map(|tv| tv as u8))
                .chain(plan.phases),
        );
        let wl = format!("refinemv/{bits}/planned-window-{bw}x{bh}");
        let desc = format!(
            r#"{{"version":1,"parity":true,"bit_depth":{bits},"shape":[{bw},{bh}],"source_shape":[40,40],"stride":{STRIDE},"start":[-5,2],"phase":[3,9],"clip":[{},{},{},{}],"seed":3,"guard":{GUARD},"pixels_per_call":{}}}"#,
            prm.first_x,
            prm.first_y,
            prm.last_x,
            prm.last_y,
            bw * (bh - 1)
        );
        check_window(
            &mk_fix(sel, (&wl, &desc, &imp), fp, src),
            var,
            &words,
            &prm,
            |out| {
                let (px, pl, gsz) = black_box((pixels.as_slice(), &plan, sz));
                window(tok, px, pl, gsz, out);
            },
        );
    }
}
