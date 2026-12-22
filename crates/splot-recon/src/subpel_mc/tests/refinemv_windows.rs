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

fn search_plane<'a, T: ReconSample>(view: &'a PlaneSlice<'a, T>) -> SearchPlane<'a, T> {
    SearchPlane::new(view, [view.width() as i32 - 1, view.height() as i32 - 1])
}

const fn start([px, py]: [i32; 2], [hp, vp]: [i32; 2]) -> [i32; 2] {
    [(px << 4) + hp, (py << 4) + vp]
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
    (sz, at): ([usize; 2], [i32; 2]),
    bd: BitDepth,
) {
    let be = crate::test_backend();
    let vs = pls.map(|pl| PlaneSlice::from_strided(pl, st, bw, bh).unwrap());
    let planes = [search_plane(&vs[0]), search_plane(&vs[1])];
    let starts = [start(at, [3, 9]), start([at[0] - 1, at[1] + 1], [9, 3])];
    let ps = [0, 1].map(|r| planes[r].params(starts[r], sz, bd).unwrap());
    let exp: [Vec<u16>; 2] = [0, 1].map(|i| {
        let mut win = vec![0u16; sz[0] * sz[1]];
        subpel_predict_block_strided_into_with(be, &vs[i], &ps[i], &mut win, sz[0]).unwrap();
        win.truncate(sz[0] * (sz[1] - 1));
        win
    });
    let (shift, pair) = (u32::from(bd.bits() - 8), [&exp[0][..], &exp[1][..]]);
    let mut selections = vec![crate::wide_kernels::KernelSelection::default()];
    #[cfg(target_arch = "x86_64")]
    if let Some(_v4) = crate::wide_kernels::test_support::native_avx512()
        && let Ok(res) = splot_core::simd::resolve_backend(splot_core::simd::SimdPolicy::Avx512)
    {
        selections.push(crate::wide_kernels::KernelSelection::of(res));
    }
    for kernels in selections {
        for allow in [false, true] {
            let (off, hit) = scalar_search(pair, sz, allow, shift);
            let ctr = allow && P::u16_slice(&[]).is_some() && hit;
            let centre = |i: usize| {
                (2..sz[1] - 2).contains(&(i / sz[0])) && (2..sz[0] - 2).contains(&(i % sz[0]))
            };
            let mut wins = [[P::default(); REFINEMV_SEARCH_AREA]; 2];
            for (win, ev) in wins.iter_mut().zip(&exp) {
                for (i, &sample) in ev.iter().enumerate().filter(|&(i, _)| centre(i)) {
                    win[i] = P::try_from_u16(sample).unwrap();
                }
            }
            assert_eq!(
                refinemv_search_windows_with_kernels(
                    be,
                    kernels,
                    planes.each_ref(),
                    starts,
                    sz,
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
                        .all(|(i, (av, &bv))| (ctr && !centre(i)) || av == bv)
                );
            }
        }
    }
    for (view, (prm, ev)) in vs.iter().zip(ps.iter().zip(&exp)) {
        let (plan, mut win) = (
            refinemv_window::plan(view, prm).unwrap(),
            [P::default(); REFINEMV_SEARCH_AREA],
        );
        refinemv_window::predict_window(be, view, prm, &mut win).unwrap();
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
                let place = (sz, at);
                check::<u16, u16>([p0, p1], geom, place, bd);
                if bd == BitDepth::Eight {
                    let [b0, b1] =
                        [p0, p1].map(|pl| pl.iter().map(|&sv| sv as u8).collect::<Vec<_>>());
                    check::<u8, u8>([&b0, &b1], geom, place, bd);
                    check::<u8, u16>([&b0, &b1], geom, place, bd);
                }
            }
        }
    }
    let bytes: Vec<u8> = plane(7, [40; 3], 1023).iter().map(|&sv| sv as u8).collect();
    let bv = PlaneSlice::from_strided(&bytes, 40, 40, 40).unwrap();
    let part = PlaneSlice::from_published_strided(&bytes, 40, 40, 40, 30).unwrap();
    let (full, part) = (search_plane(&bv), search_plane(&part));
    let at = start([6, 10], [3, 9]);
    let mut bwin = [[0u8; REFINEMV_SEARCH_AREA]; 2];
    for (planes, sz, bd) in [
        ([&full; 2], [12, 24], BitDepth::Eight),
        ([&full, &part], [24, 24], BitDepth::Eight),
        ([&full; 2], [24, 24], BitDepth::Ten),
    ] {
        assert_eq!(
            refinemv_search_windows_with(be, planes, [at; 2], sz, true, bd, bwin.each_mut()),
            None
        );
    }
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
    #[cfg(target_arch = "x86_64")]
    if let (Some(v4), Some(tok)) = (resolved.avx512_v4_token(), be.avx2_token()) {
        byte_cases(
            sel,
            ("avx512", "avx512", KernelSource::NativeSimd("avx512")),
            v4,
            |v4, src, at, sz, ph, out| {
                if sz[0] == 16 {
                    let _ = crate::avx512_v4::refinemv_window_u8(v4, src, at, sz, ph, out);
                } else {
                    search_window::avx2::window(tok, src, at, sz, ph, out);
                }
            },
            |v4, windows, geom, allow_center| {
                if geom[0] == 16 {
                    crate::avx512_v4::refinemv_search_bytes(v4, windows, geom, allow_center)
                } else {
                    search_window::avx2::search(tok, windows, geom, allow_center)
                }
            },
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
    let view = PlaneSlice::from_contiguous(&words, STRIDE, STRIDE).unwrap();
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
            &search_plane(&view)
                .params(start([5, 2], [3, 9]), sz, BitDepth::Eight)
                .unwrap(),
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
    let verify = std::env::var_os("SPLOT_KERNEL_VERIFY").is_some();
    let ref_px = verify.then(|| reference_subpel(words, STRIDE, STRIDE, prm));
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
            let mut want = ref_px.unwrap_or_else(|| reference_subpel(words, STRIDE, STRIDE, prm));
            want[wr..].fill(GUARD);
            assert_eq!(buf[0].to_u16(), GUARD);
            assert!(buf[1..=area].iter().map(|sv| sv.to_u16()).eq(want));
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
        let generic = KernelSource::generic(isa);
        let bytes = if isa == "avx2" { KernelSource::NativeSimd(isa) } else { generic };
        planned_cases::<u8, _>(sel, ("generic", &body, bytes), simd, refinemv_window::generic::window);
        let src = if cfg!(target_arch = "aarch64") { KernelSource::Composite } else { generic };
        planned_cases::<u16, _>(sel, ("generic", &body, src), simd, refinemv_window::generic::window);
    });
}

fn planned_cases<P: ReconSample, T: Copy>(
    sel: (&str, &str),
    (var, body, src): Variant<'_>,
    tok: T,
    window: impl Fn(T, &[P], &refinemv_window::Plan, [usize; 2], &mut [P]),
) {
    let depth = if P::MAX_VALUE == 255 {
        BitDepth::Eight
    } else {
        BitDepth::Ten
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
        let prm = search_plane(&view)
            .params(start([-5, 2], [3, 9]), sz, depth)
            .unwrap();
        let plan = refinemv_window::plan(&view, &prm).unwrap();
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
