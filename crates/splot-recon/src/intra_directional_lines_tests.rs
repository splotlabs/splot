// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{
    LineFilter, LineSample, OVER_READ, PaddedEdge, bilinear_lanes_u16, bilinear_weights_u16,
    directional_shift, line_lanes, line_lanes_u16,
};
#[cfg(target_arch = "x86_64")]
use super::{full_line_avx2, pack_avx2_taps, short_avx2_line, short_line_avx2};
use crate::intra_directional_angle::{
    DR_INTRA_DERIVATIVE, IntraDirectionalAngle, oracle::one_sided_oracle, tests::fill_edge,
};
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
use crate::{BitDepth, IntraRectBlockSize, ReconSample};
use splot_core::simd::{SimdBackend, SimdPolicy};

fn check<T: ReconSample>(out: &[T], exp: &[u16], guard: u16) {
    let len = exp.len();
    assert_eq!((out[0].to_u16(), out[len + 1].to_u16()), (guard, guard));
    assert!(
        out[1..=len]
            .iter()
            .map(|sv| sv.to_u16())
            .eq(exp.iter().copied())
    );
}

fn lines<T: ReconSample + LineSample>((pol, res): (SimdPolicy, SimdBackend), depth: BitDepth) {
    let (be, isa) = (res, res.without_avx512().kind().as_str());
    let (ang, size) = (
        IntraDirectionalAngle::D67,
        IntraRectBlockSize::new(5, 4).unwrap(),
    );
    let idx = i32::from(DR_INTRA_DERIVATIVE[usize::from(ang.p_angle())]);
    let (shift, base, bits, max, guard) = (
        directional_shift(idx),
        (idx >> 6) as usize,
        depth.bits(),
        depth.max_sample(),
        165,
    );
    for (name, flt) in [
        ("bilinear", LineFilter::Bilinear),
        ("idif", LineFilter::Idif),
    ] {
        let (idif, taps, mut seed) = (
            flt == LineFilter::Idif,
            flt.taps(shift).unwrap(),
            0x9e37_79b9_7f4a_7c15,
        );
        let edge: Vec<T> = fill_edge(
            size.width() + size.height() + 4 * usize::from(idif),
            max,
            3,
            &mut seed,
        )
        .into_iter()
        .map(|v| T::try_from_u16(v).unwrap())
        .collect();
        let padded = PaddedEdge::new(&edge, usize::from(!idif), max).unwrap();
        let (first, exp_blk) = (
            base + usize::from(idif),
            one_sided_oracle(depth, size, ang, &edge, idif, 0),
        );
        for len in [13, 16, 24, 32] {
            let (win, exp) = (
                &padded.samples[first..first + len + OVER_READ],
                &exp_blk[..len],
            );
            let mut out: Vec<T> = [guard]
                .into_iter()
                .chain(exp.iter().map(|&v| v ^ 1))
                .chain([guard])
                .map(|v| T::try_from_u16(v).unwrap())
                .collect();
            let wl = format!("recon/directional-line/{bits}bit/{name}/{len}");
            let desc = format!(
                r#"{{"version":1,"parity":true,"bit_depth":{bits},"sample_bytes":{},"angle":67,"filter":"{name}","phase":{shift},"taps":{taps:?},"window_samples":{},"output_samples":{len},"output_offset":1,"guard":{guard},"initial":"reference-xor-1","pixels_per_call":{len}}}"#,
                size_of::<T>(),
                win.len()
            );
            let fp = fingerprint(
                win.iter()
                    .chain(&out)
                    .flat_map(|sv| sv.to_u16().to_le_bytes())
                    .chain(taps.map(|tv| tv as u8)),
            );
            macro_rules! reg {
                ($var:literal, $imp:expr, $src:expr, $buf:expr, $run:expr) => {
                    checked_case(
                        &format!("{wl}/{}", $var),
                        &Fixture {
                            workload_id: &wl,
                            descriptor: &desc,
                            input_fingerprint: fp,
                            requested_policy: pol.as_str(),
                            resolved_backend: res.name(),
                            implementation: $imp,
                            source: $src,
                            production_dispatch: false,
                        },
                        &mut *$buf,
                        $run,
                        |buf, ()| check(buf, exp, guard),
                    )
                };
            }
            let gsrc = KernelSource::generic(isa);
            if let Some(win) = T::u8_slice(win) {
                let out = T::u8_slice_mut(&mut out).unwrap();
                splot_core::with_simd!(be, simd => reg!("generic", &format!("directional.line-lanes.u8.{isa}"), gsrc, out, |buf| line_lanes(simd, win, taps, &mut buf[1..=len])));
                #[cfg(target_arch = "x86_64")]
                if let Some(tok) = be.avx2_token() {
                    (out[0], out[len + 1]) = (guard as u8, guard as u8);
                    for (dst, &wv) in out[1..=len].iter_mut().zip(exp) {
                        *dst = (wv as u8) ^ 1;
                    }
                    let ([p01, p23], asrc) =
                        (pack_avx2_taps(taps), KernelSource::NativeSimd("avx2"));
                    if short_avx2_line(len) {
                        reg!("avx2", "directional.short-line.avx2", asrc, out, |buf| {
                            short_line_avx2(tok, win, p01, p23, &mut buf[1..=len]);
                        });
                    } else {
                        reg!("avx2", "directional.full-line.avx2", asrc, out, |buf| {
                            full_line_avx2(tok, win, p01, p23, &mut buf[1..=len]);
                        });
                    }
                }
                #[cfg(target_arch = "aarch64")]
                if let Some(tok) = be.neon_token() {
                    (out[0], out[len + 1]) = (guard as u8, guard as u8);
                    for (dst, &wv) in out[1..=len].iter_mut().zip(exp) {
                        *dst = (wv as u8) ^ 1;
                    }
                    let nsrc = KernelSource::NativeSimd("neon");
                    reg!("neon", "directional.line.neon", nsrc, out, |buf| {
                        super::neon::filter_u8_neon(tok, win, flt, taps, &mut buf[1..=len]);
                    });
                }
            } else {
                let (win, out) = (
                    T::u16_slice(win).unwrap(),
                    T::u16_slice_mut(&mut out).unwrap(),
                );
                splot_core::with_simd!(be, simd => if idif {
                    let source = if matches!(isa, "avx2" | "neon") { KernelSource::NativeSimd(isa) } else { gsrc };
                    reg!("generic", &format!("directional.line-lanes.u16.{isa}"), source, out, |buf| line_lanes_u16(simd, win, taps, max, &mut buf[1..=len]));
                } else {
                    let wts = bilinear_weights_u16(taps);
                    let source = if isa == "avx2" { KernelSource::NativeSimd(isa) } else { gsrc };
                    reg!("generic", &format!("directional.bilinear-lanes.u16.{isa}"), source, out, |buf| bilinear_lanes_u16(simd, win, wts, &mut buf[1..=len]));
                });
            }
        }
    }
}

#[test]
#[ignore = "isolated kernel timing"]
fn kernel_timing_directional_line() {
    let sel = crate::kernel_backend::policy_and_backend();
    lines::<u8>(sel, BitDepth::Eight);
    lines::<u16>(sel, BitDepth::Ten);
}
