// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::black_box;

const PLANE: PlaneId = PlaneId::Y;
const WEDGE: usize = 1;

fn workspace<T: ReconSample>(
    bench: Bench,
    w: usize,
    h: usize,
    format: PixelFormat,
    fill: T,
) -> CurrentFrameWorkspace<T> {
    let frame = DecodedFrameInfo::new(
        OutputIndex::new(0),
        bench.depth,
        format,
        PlaneSize::new(w, h).unwrap(),
        PlaneRect::new(0, 0, w, h).unwrap(),
    )
    .unwrap();
    CurrentFrameWorkspace::new(frame, fill).unwrap()
}

fn plane_layout<T: ReconSample>(
    surface: &CurrentFrameWorkspace<T>,
    plane: PlaneId,
    rect: PlaneRect,
    params: &str,
) -> String {
    let plane = surface.plane(plane).unwrap();
    let storage = plane.storage_size();
    format!(
        r#"{{"sample_bytes":{},"surface":[{},{}],"plane":"{:?}","stride":{},"target":[{},{},{},{}],"parameters":{params}}}"#,
        size_of::<T>(),
        storage.width(),
        storage.height(),
        plane.plane_id(),
        plane.stride_samples(),
        rect.x(),
        rect.y(),
        rect.width(),
        rect.height(),
    )
}

fn check_surface<T: ReconSample>(
    surface: &CurrentFrameWorkspace<T>,
    plane: PlaneId,
    rect: PlaneRect,
    expected: &[u16],
    outside: impl Fn(usize, usize) -> u16,
    fill: u16,
) {
    let plane = surface.plane(plane).unwrap();
    let storage = plane.storage_size();
    let (w, h) = (storage.width(), storage.height());
    let stride = plane.stride_samples();
    assert_eq!(rect.width() * rect.height(), expected.len());
    for (i, &sample) in plane.samples().iter().enumerate() {
        let (x, y) = (i % stride, i / stride);
        let want = if x >= w || y >= h {
            fill
        } else if (rect.x()..rect.x() + rect.width()).contains(&x)
            && (rect.y()..rect.y() + rect.height()).contains(&y)
        {
            expected[(y - rect.y()) * rect.width() + x - rect.x()]
        } else {
            outside(x, y)
        };
        assert_eq!(sample.to_u16(), want, "Check frame sample ({x}, {y})");
    }
}

fn wedge_sample((w, h): (usize, usize), (x, y): (usize, usize), index: usize, invert: bool) -> u16 {
    // AV2 § 7.13.3.27 codebook entries 1 and 7.
    let (xc, yc, dx, dy) = if index == WEDGE {
        (6, 4, 32, 0)
    } else {
        (4, 4, 32, -16)
    };
    let coord =
        |value: usize, len: usize, offset| 2 * value as i32 + 1 - 2 * (len as i32 * offset / 8);
    let mut dist = coord(x, w, xc) * dx + coord(y, h, yc) * dy;
    if w.max(h) > 16 {
        dist /= 2;
    }
    let pos = 8 + [5, 13, 21, 31, 41, 54, 73, 110].partition_point(|&v| v <= dist.abs()) as u16;
    4 * if (dist < 0) ^ invert { 16 - pos } else { pos }
}

fn wedge_chroma(
    luma: (usize, usize),
    (x, y): (usize, usize),
    (sx, sy): (u32, u32),
    index: usize,
    invert: bool,
) -> u16 {
    let (xs, ys) = (1 << sx, 1 << sy);
    let sum: u16 = (0..ys)
        .flat_map(|j| (0..xs).map(move |i| (x * xs + i, y * ys + j)))
        .map(|pos| wedge_sample(luma, pos, index, invert))
        .sum();
    let count = (xs * ys) as u16;
    (sum + count / 2) / count
}

fn wedge(bench: Bench) {
    let size = rect(4, 4);
    let w = size.width();
    for (name, log, sub, index, sign) in [
        ("wedge_subsample", 4, (1, 1), WEDGE, false),
        ("wedge_subsample420_diagonal", 4, (1, 1), 7, false),
        ("wedge_subsample422", 4, (1, 0), 7, true),
        ("wedge_subsample420_diagonal", 3, (1, 1), 7, false),
        ("wedge_luma", 4, (0, 0), WEDGE, false),
    ] {
        let size = rect(log, log);
        let w = size.width();
        let (sx, sy) = sub;
        let luma = (w << sx, w << sy);
        let params = format!(
            r#"{{"index":{index},"sign":{sign},"subsampling":[{sx},{sy}],"luma":[{},{}],"mask_storage":"u8"}}"#,
            luma.0, luma.1,
        );
        let route = if sx == 0 {
            "wedge.luma-row-copy".to_string()
        } else {
            bench.generic(if w >= 16 {
                "wedge.chroma-subsample16"
            } else {
                "wedge.chroma-subsample4"
            })
        };
        // The depth labels belong to the calling sample class. The mask stores bytes in both cases.
        bench.case(name, size).block(
            &route,
            w,
            &params,
            [],
            |out: &mut [u8]| {
                wedge_mask_into_with(bench.host.backend(), out, (w, w), luma, (index, sign), sub)
                    .unwrap();
            },
            || {
                (
                    raster(w, w, |x, y| wedge_chroma(luma, (x, y), sub, index, sign)),
                    (),
                )
            },
        );
    }
    let layout = r#"{"luma":[16,16],"index":1,"sign":false,"output":"row-view"}"#;
    bench.case("wedge_rows", size).run(
        "wedge.window-view.scalar",
        layout,
        [],
        (),
        |()| wedge_mask_rows(black_box(w), w, WEDGE, false).unwrap(),
        |(), rows| {
            let got: Vec<_> = rows.flatten().copied().map(u16::from).collect();
            assert_eq!(
                got,
                raster(w, w, |x, y| wedge_sample((w, w), (x, y), WEDGE, false))
            );
        },
    );
    let layout = r#"{"luma":[16,16],"index":1,"sign":false,"offset":[8,4],"output":"unit"}"#;
    bench.case("wedge_unit", rect(3, 3)).run(
        "wedge.unit-copy",
        layout,
        [],
        (),
        |()| wedge_mask_unit(black_box(w), w, (WEDGE, false), (8, 4)).unwrap(),
        |(), got| {
            let want: [u8; 64] = std::array::from_fn(|i| {
                wedge_sample((w, w), (8 + i % 8, 4 + i / 8), WEDGE, false) as u8
            });
            assert_eq!(got, want);
        },
    );
}

#[derive(Clone, Copy)]
enum Blend {
    Mode(InterIntraMode),
    Wedge(u32, u32),
    Bawp,
}

fn inter<T: ReconSample>(
    bench: Bench,
    (name, blend): (&str, Blend),
    size: IntraRectBlockSize,
    (fw, fh): (usize, usize),
    (x, y): (usize, usize),
) {
    let backend = bench.host.backend();
    let (w, h) = (size.width(), size.height());
    let input = samples::<T>(w * h, bench.depth);
    let intra: Vec<_> = input.iter().rev().copied().collect();
    let inter_samples: Vec<_> = words(&input).map(|p| p as u16).collect();
    let (plane, sx, sy, index) = match blend {
        Blend::Wedge(sx, sy) if sx != 0 => (PlaneId::U, sx, sy, 7),
        _ => (PLANE, 0, 0, WEDGE),
    };
    let format = match (sx, sy) {
        (1, 1) => PixelFormat::Yuv420,
        (1, 0) => PixelFormat::Yuv422,
        _ => PixelFormat::Monochrome,
    };
    let parameters = match blend {
        Blend::Bawp => r#"{"alpha":200,"beta":12800,"reset":"write-u16"}"#.to_owned(),
        Blend::Wedge(sx, sy) => {
            format!(r#"{{"index":{index},"subsampling":[{sx},{sy}],"reset":"write-u16"}}"#)
        }
        Blend::Mode(mode) => format!(r#"{{"mode":"{mode:?}","reset":"write-u16"}}"#),
    };
    let (alpha, beta) = (200, 12_800);
    let fill = input[0];
    let surface = workspace(bench, fw << sx, fh << sy, format, fill);
    let requested = PlaneRect::new(x, y, w, h).unwrap();
    let (active_w, active_h) = (w.min(fw - x), h.min(fh - y));
    let active = PlaneRect::new(x, y, active_w, active_h).unwrap();
    let impl_id = match blend {
        Blend::Bawp
            if T::MAX_VALUE == 255
                && bench.avx2()
                && (active_w.is_multiple_of(16)
                    || matches!(active_w, 4 | 8) && active_h.is_multiple_of(16 / active_w)) =>
        {
            if active_w.is_multiple_of(16) {
                "bawp.byte.avx2".to_string()
            } else {
                "bawp.byte-packed-rows.avx2".to_string()
            }
        }
        Blend::Bawp => bench.generic("bawp"),
        Blend::Wedge(0, _) => bench.generic("interintra.wedge-luma"),
        Blend::Wedge(..) => bench.generic("interintra.wedge-subsample"),
        Blend::Mode(_) => bench.generic("interintra.mode-mask"),
    };
    bench.case(name, size).run(
        &impl_id,
        &plane_layout(&surface, plane, requested, &parameters),
        words(&input).chain(words(if matches!(blend, Blend::Bawp) {
            &[]
        } else {
            &intra
        })),
        surface,
        |surface| {
            CurrentFrameSurface::Frame(surface)
                .write_u16_rect_with(backend, plane, requested, &inter_samples, w)
                .unwrap();
            match blend {
                Blend::Bawp => surface
                    .apply_bawp_rect_with(backend, plane, requested, alpha, beta)
                    .unwrap(),
                Blend::Mode(mode) => surface
                    .blend_smooth_interintra_rect_with(backend, plane, x, y, size, mode, &intra)
                    .unwrap(),
                Blend::Wedge(sx, sy) => surface
                    .blend_wedge_interintra_rect_with(
                        backend,
                        plane,
                        x,
                        y,
                        size,
                        w << sx,
                        h << sy,
                        index,
                        sx,
                        sy,
                        &intra,
                    )
                    .unwrap(),
            }
        },
        |surface, ()| {
            const WEIGHTS_16: [u16; 16] = [60, 45, 34, 26, 19, 15, 11, 8, 6, 5, 4, 3, 2, 2, 1, 1];
            let pred = raster(active_w, active_h, |x, y| {
                let index_in_block = y * w + x;
                let inter = i32::from(input[index_in_block].to_u16());
                let weight = match blend {
                    Blend::Bawp => {
                        return ((inter * i32::from(alpha) + beta) >> 8)
                            .clamp(0, i32::from(bench.depth.max_sample()))
                            as u16;
                    }
                    Blend::Mode(InterIntraMode::Dc) => 32,
                    Blend::Mode(InterIntraMode::Smooth) => WEIGHTS_16[x.min(y)],
                    Blend::Mode(InterIntraMode::Horizontal) => WEIGHTS_16[x],
                    Blend::Mode(InterIntraMode::Vertical) => WEIGHTS_16[y],
                    Blend::Wedge(sx, sy) => {
                        wedge_chroma((w << sx, h << sy), (x, y), (sx, sy), index, false)
                    }
                };
                let (intra, weight) =
                    (i32::from(intra[index_in_block].to_u16()), i32::from(weight));
                ((weight * intra + (64 - weight) * inter + 32) >> 6) as u16
            });
            check_surface(
                surface,
                plane,
                active,
                &pred,
                |_, _| fill.to_u16(),
                fill.to_u16(),
            );
            if plane == PlaneId::U {
                for untouched in [PlaneId::Y, PlaneId::V] {
                    assert!(
                        surface
                            .plane(untouched)
                            .unwrap()
                            .samples()
                            .iter()
                            .all(|sample| sample.to_u16() == fill.to_u16())
                    );
                }
            }
        },
    );
}

#[derive(Clone, Copy)]
enum FramePrediction {
    Smooth(IntraSmoothMode, bool),
    Dc(bool),
}

fn frame_prediction<T: ReconSample>(
    bench: Bench,
    name: &str,
    pred: FramePrediction,
    (x, y): (usize, usize),
    [left, above]: [bool; 2],
) {
    let (w, h) = (16, 16);
    let size = rect(3, 3);
    let backend = bench.host.backend();
    let fill = T::try_from_u16(GUARD).unwrap();
    let mut surface = workspace(bench, w, h, PixelFormat::Monochrome, fill);
    let input = samples::<T>(w * h, bench.depth);
    surface
        .write_rect_with(
            backend,
            PLANE,
            PlaneRect::new(0, 0, w, h).unwrap(),
            &input,
            w,
        )
        .unwrap();
    let block = PlaneRect::new(x, y, size.width(), size.height()).unwrap();
    let layout = |mode: &str, extension: bool| {
        plane_layout(
            &surface,
            PLANE,
            block,
            &format!(
                r#"{{"mode":"{mode}","left":{left},"above":{above},"extend_edges":{extension},"guard":{GUARD}}}"#
            ),
        )
    };
    let (route, layout) = match pred {
        FramePrediction::Smooth(mode, extension) => {
            let route = if above {
                "frame-edge"
            } else {
                "frame-fallback"
            };
            (
                format!("{}.{route}", super::intra::smooth_route::<T>(bench)),
                layout(&format!("{mode:?}"), extension),
            )
        }
        FramePrediction::Dc(ibp) => {
            let path = if ibp { "frame-ibp-dc" } else { "frame-dc" };
            (
                if left || above || ibp {
                    bench.generic(path)
                } else {
                    "frame-dc.midpoint-fill".to_string()
                },
                layout(path, false),
            )
        }
    };
    bench.case(name, size).run(
        &route,
        &layout,
        words(&input),
        surface,
        |surface| match pred {
            FramePrediction::Smooth(mode, extend) => {
                let request = IntraSmoothFrameRequest {
                    size,
                    mode,
                    above,
                    left,
                    above_right: extend,
                    below_left: extend,
                    bit_depth: bench.depth,
                };
                assert!(
                    surface
                        .predict_intra_smooth_in_frame_with(backend, PLANE, x, y, request)
                        .unwrap()
                );
            }
            FramePrediction::Dc(ibp) => surface
                .with_intra_block_frame(PLANE, x, y, size, |frame| {
                    frame.predict_dc_with(backend, size, bench.depth, [left, above], ibp)
                })
                .unwrap()
                .unwrap(),
        },
        |surface, ()| {
            let at = |x, y| input[y * w + x];
            let mut left_samples = Vec::new();
            if left {
                left_samples.extend((0..size.height()).map(|r| at(x - 1, y + r)));
            }
            let mut above_samples = Vec::new();
            if above {
                above_samples.extend((0..size.width()).map(|c| at(x + c, y - 1)));
            }
            let expected = match pred {
                FramePrediction::Dc(ibp) => super::intra::dc_reference(
                    bench,
                    size,
                    left.then_some(&left_samples),
                    above.then_some(&above_samples),
                    ibp,
                ),
                FramePrediction::Smooth(mode, extend) => {
                    let half = 1 << (bench.depth.bits() - 1);
                    let top = if above {
                        above_samples[0]
                    } else if left {
                        left_samples[0]
                    } else {
                        T::try_from_u16(half - 1).unwrap()
                    };
                    if !above {
                        above_samples.resize(size.width(), top);
                    }
                    if !left {
                        let value = if above {
                            top
                        } else {
                            T::try_from_u16(half + 1).unwrap()
                        };
                        left_samples.resize(size.height(), value);
                    }
                    let right = if above && extend && x + size.width() < w {
                        at(x + size.width(), y - 1)
                    } else {
                        *above_samples.last().unwrap()
                    };
                    let bottom = if left && extend && y + size.height() < h {
                        at(x - 1, y + size.height())
                    } else {
                        *left_samples.last().unwrap()
                    };
                    above_samples.push(right);
                    left_samples.push(bottom);
                    super::intra::smooth_reference(
                        bench.depth,
                        size,
                        mode,
                        &left_samples,
                        &above_samples,
                    )
                }
            };
            check_surface(
                surface,
                PLANE,
                block,
                &expected,
                |x, y| at(x, y).to_u16(),
                GUARD,
            );
        },
    );
}

pub(super) fn run<T: ReconSample>(bench: Bench) {
    use FramePrediction::{Dc, Smooth};

    wedge(bench);
    let size = rect(4, 4);
    for operation in [
        ("interintra_smooth", Blend::Mode(InterIntraMode::Smooth)),
        ("interintra_dc", Blend::Mode(InterIntraMode::Dc)),
        ("interintra_h", Blend::Mode(InterIntraMode::Horizontal)),
        ("interintra_v", Blend::Mode(InterIntraMode::Vertical)),
        ("interintra_wedge", Blend::Wedge(0, 0)),
        ("bawp", Blend::Bawp),
    ] {
        inter::<T>(bench, operation, size, (16, 16), (0, 0));
    }
    inter::<T>(
        bench,
        ("bawp_clipped", Blend::Bawp),
        size,
        (20, 15),
        (12, 8),
    );
    inter::<T>(
        bench,
        ("bawp_clipped_packed", Blend::Bawp),
        size,
        (20, 16),
        (12, 8),
    );
    inter::<T>(
        bench,
        ("interintra_wedge420_clipped", Blend::Wedge(1, 1)),
        size,
        (20, 16),
        (12, 8),
    );

    for (name, pred, pos, avail) in [
        ("frame_dc", Dc(false), (4, 4), [true, true]),
        ("frame_ibp_dc", Dc(true), (4, 4), [true, true]),
        ("frame_dc_left", Dc(false), (4, 0), [true, false]),
        ("frame_dc_above", Dc(false), (0, 4), [false, true]),
        ("frame_dc_no_edge", Dc(false), (0, 0), [false, false]),
        ("frame_ibp_dc_left", Dc(true), (4, 0), [true, false]),
        ("frame_ibp_dc_above", Dc(true), (0, 4), [false, true]),
        ("frame_ibp_dc_no_edge", Dc(true), (0, 0), [false, false]),
        (
            "frame_smooth",
            Smooth(IntraSmoothMode::Smooth, true),
            (4, 4),
            [true, true],
        ),
        (
            "frame_smooth_clipped_halo",
            Smooth(IntraSmoothMode::Smooth, true),
            (8, 8),
            [true, true],
        ),
        (
            "frame_smooth_fallback",
            Smooth(IntraSmoothMode::Smooth, false),
            (4, 0),
            [true, false],
        ),
    ] {
        frame_prediction::<T>(bench, name, pred, pos, avail);
    }
}
