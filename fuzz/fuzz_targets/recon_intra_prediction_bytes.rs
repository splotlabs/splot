// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
#![no_main]

use libfuzzer_sys::fuzz_target;
use splot_core::simd::{SimdBackend, SimdPolicy, resolve_backend};
use splot_fuzz::FuzzInput;
use splot_fuzz::recon::{bit_depth, pixel_format, sample, samples};
use splot_recon::*;

fuzz_target!(|data: &[u8]| {
    let Ok(resolved) = resolve_backend(SimdPolicy::Auto) else {
        return;
    };
    let (backend, mut input) = (resolved.backend(), FuzzInput::new(data));
    let sel = input.byte();
    let bd = bit_depth(sel);
    if bd == BitDepth::Eight && sel & 2 == 0 {
        run_case::<u8>(backend, &mut input, bd);
    } else {
        run_case::<u16>(backend, &mut input, bd);
    }
});

fn rect_size(input: &mut FuzzInput<'_>) -> Option<IntraRectBlockSize> {
    IntraRectBlockSize::new(2 + input.byte() % 5, 2 + input.byte() % 5).ok()
}
fn out_buf<T: ReconSample>(
    i: &mut FuzzInput<'_>,
    sz: IntraRectBlockSize,
    bd: BitDepth,
) -> Option<(Vec<T>, usize)> {
    let stride = sz.width() + i.bounded(8);
    let buf = samples::<T>(i, (sz.height() - 1) * stride + sz.width(), bd)?;
    let cs = if i.byte() & 1 == 0 {
        sz.width() + i.bounded(8)
    } else {
        sz.width().saturating_sub(1)
    };
    Some((buf, cs))
}
fn trim<T>(s: &[T], shorten: bool) -> &[T] {
    &s[..s.len().saturating_sub(usize::from(shorten))]
}

fn run_case<T: ReconSample>(be: SimdBackend, input: &mut FuzzInput<'_>, bd: BitDepth) {
    for _ in 0..input.range1(8) {
        let op = input.byte() % 9;
        if op >= 7 {
            run_workspace::<T>(be, input, bd, op == 7);
            continue;
        }
        let Some(sz) = rect_size(input) else { continue };
        let sel = input.byte();
        let (ll, al) = match op {
            2 | 6 => (sz.height() + 1, sz.width() + 1),
            5 => (sz.width() + sz.height(), sz.width() + sz.height()),
            _ => (sz.height(), sz.width()),
        };
        let (Some(mut l), Some(mut a), Some((mut out, s))) = (
            samples::<T>(input, ll, bd),
            samples::<T>(input, al, bd),
            out_buf::<T>(input, sz, bd),
        ) else {
            continue;
        };
        if op >= 5
            && sel & 0x40 != 0
            && let Some(bad) = bd
                .max_sample()
                .checked_add(1)
                .and_then(|v| T::try_from_u16(v).ok())
        {
            let idx = if op == 5 { ll - 1 } else { 0 };
            if sel & 1 == 0 {
                l[idx] = bad;
            } else {
                a[idx] = bad;
            }
        }
        let (ls, as_) = (trim(&l, sel & 2 != 0), trim(&a, sel & 4 != 0));
        let dc = IntraDcEdges::new((sel & 1 != 0).then_some(ls), (sel & 2 != 0).then_some(as_));
        let dir = IntraDirectionalAngleEdges::new(
            (sel & 8 != 0).then_some(ls),
            (sel & 16 != 0).then_some(as_),
        );
        match op {
            0 => {
                let _ = predict_intra_dc_rect_value(bd, sz, dc);
                let sum = |edge: Option<&[T]>| {
                    edge.map(|e| e.iter().map(|v| u32::from(v.to_u16())).sum::<u32>())
                };
                let (left, above) = (sum(dc.left_samples()), sum(dc.above_samples()));
                let _ = predict_intra_dc_value_from_edge_sums::<T>(bd, sz, left, above);
            }
            1 => {
                if let Some(tl) = sample::<T>(input, bd) {
                    let _ = predict_intra_paeth_rect_into_with(
                        be,
                        KernelSelection::default(),
                        bd,
                        sz,
                        IntraPaethEdges::new(ls, as_, tl),
                        &mut out,
                        s,
                    );
                }
            }
            2 => {
                let m = [
                    IntraSmoothMode::Smooth,
                    IntraSmoothMode::SmoothVertical,
                    IntraSmoothMode::SmoothHorizontal,
                ][usize::from(sel % 3)];
                let _ = predict_intra_smooth_rect_into_with(
                    be,
                    KernelSelection::default(),
                    bd,
                    sz,
                    m,
                    IntraSmoothEdges::new(ls, as_),
                    &mut out,
                    s,
                );
            }
            3 => {
                let d = if sel & 0x80 == 0 {
                    IntraCardinalDirection::Vertical
                } else {
                    IntraCardinalDirection::Horizontal
                };
                let _ = predict_intra_cardinal_directional_rect_into(bd, sz, d, dir, &mut out, s);
            }
            4 => {
                let _ = predict_intra_ibp_dc_rect_into_with(be, bd, sz, dc, &mut out, s);
            }
            5 => {
                let ang = [
                    IntraDirectionalAngle::D45,
                    IntraDirectionalAngle::D67,
                    IntraDirectionalAngle::D203,
                ][usize::from(sel % 3)];
                let _ = predict_intra_directional_angle_rect_into_with(
                    be,
                    KernelSelection::default(),
                    bd,
                    sz,
                    ang,
                    dir,
                    &mut out,
                    s,
                );
            }
            _ => {
                let ang = [
                    IntraMiddleDirectionalAngle::D113,
                    IntraMiddleDirectionalAngle::D135,
                    IntraMiddleDirectionalAngle::D157,
                ][usize::from(input.byte() % 3)];
                let e = IntraMiddleDirectionalAngleEdges::new(
                    (sel & 8 != 0).then_some(ls),
                    (sel & 16 != 0).then_some(as_),
                );
                let _ = predict_intra_middle_directional_angle_rect_into_with(
                    be,
                    KernelSelection::default(),
                    bd,
                    sz,
                    ang,
                    e,
                    &mut out,
                    s,
                );
            }
        }
    }
}

fn predict_ws_dc<T: ReconSample>(
    be: SimdBackend,
    ws: &mut CurrentFrameWorkspace<T>,
    p: PlaneId,
    (x, y): (usize, usize),
    sz: IntraRectBlockSize,
    bd: BitDepth,
) {
    let Ok(edges) = ws.intra_dc_edges_for_rect(p, x, y, sz) else {
        return;
    };
    let (mut out, dc, w) = (
        vec![T::default(); sz.sample_count()],
        IntraDcEdges::new(edges.left_samples(), edges.above_samples()),
        sz.width(),
    );
    if let Ok(value) = predict_intra_dc_rect_value(bd, sz, dc) {
        out.fill(value);
        let _ = ws.write_rect_block_with(be, p, x, y, sz, &out);
    }
    if predict_intra_ibp_dc_rect_into_with(be, bd, sz, dc, &mut out, w).is_ok() {
        let _ = ws.write_rect_block_with(be, p, x, y, sz, &out);
    }
}

fn run_workspace<T: ReconSample>(
    be: SimdBackend,
    input: &mut FuzzInput<'_>,
    bd: BitDepth,
    interior: bool,
) {
    let Some(sz) = rect_size(input) else { return };
    let (pf, w, h) = if interior {
        let s = sz.width() + sz.height() + 2;
        (PixelFormat::Yuv444, s, s)
    } else {
        (
            pixel_format(input.byte()),
            input.range1(80),
            input.range1(80),
        )
    };
    let Ok(info) = PlaneSize::new(w, h).and_then(|ps| {
        PlaneRect::new(0, 0, w, h).and_then(|pr| {
            DecodedFrameInfo::new(OutputIndex::new(u64::from(input.byte())), bd, pf, ps, pr)
        })
    }) else {
        return;
    };
    let Some(fill) = sample::<T>(input, bd) else {
        return;
    };
    let Ok(mut ws) = CurrentFrameWorkspace::new(info, fill) else {
        return;
    };
    if interior {
        if let (Ok(r), Some(src)) = (PlaneRect::new(0, 0, w, h), samples::<T>(input, w * h, bd)) {
            let _ = ws.write_rect_with(be, PlaneId::Y, r, &src, w);
        }
        predict_ws_dc(be, &mut ws, PlaneId::Y, (1, 1), sz, bd);
        predict_ws_dc(be, &mut ws, PlaneId::U, (1, 1), sz, bd);
    } else {
        let p = [PlaneId::Y, PlaneId::U, PlaneId::V][usize::from(input.byte() % 3)];
        let (x, y) = (
            usize::from(input.byte()) % (w + 4),
            usize::from(input.byte()) % (h + 4),
        );
        if let Ok(rect) = PlaneRect::new(x, y, sz.width(), sz.height()) {
            let _ = ws.fill_rect(p, rect, fill);
            if let Some((src, stride)) = out_buf::<T>(input, sz, bd) {
                let _ = ws.write_rect_with(be, p, rect, &src, stride);
            }
            predict_ws_dc(be, &mut ws, p, (x, y), sz, bd);
            let _ = ws
                .rect_rows(p, rect)
                .map(|r| r.map(<[T]>::len).sum::<usize>());
            let _ = ws.samples(p).map(<[T]>::len);
        }
    }
    let _ = ws.freeze();
}
