// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{KernelSource, ResolvedBackend, black_box, qualify, sample_bytes, samples};
use splot_recon::*;

fn wedge_weight(
    (w, h): (usize, usize),
    (x, y): (usize, usize),
    (sx, sy): (u32, u32),
    index: usize,
    invert: bool,
) -> u16 {
    let (xc, yc, dx, dy) = if index == 1 {
        (6, 4, 32, 0)
    } else {
        assert_eq!(index, 7, "AV2 § 7.13.3.27 fixture codebook entry");
        (4, 4, 32, -16)
    };
    let coord =
        |value: usize, len: usize, offset| 2 * value as i32 + 1 - 2 * (len as i32 * offset / 8);
    let (xs, ys) = (1 << sx, 1 << sy);
    let mut sum = 0;
    for j in 0..ys {
        for i in 0..xs {
            let mut dist = coord(x * xs + i, w, xc) * dx + coord(y * ys + j, h, yc) * dy;
            if w.max(h) > 16 {
                dist /= 2;
            }
            let pos = 8 + [5, 13, 21, 31, 41, 54, 73, 110].partition_point(|&v| v <= dist.abs());
            sum += 4 * if (dist < 0) ^ invert { 16 - pos } else { pos };
        }
    }
    ((sum + xs * ys / 2) / (xs * ys)) as u16
}

fn wedge_masks(host: ResolvedBackend, depth: BitDepth) {
    for (name, w, (sx, sy), index, sign) in [
        ("wedge_subsample", 16, (1, 1), 1, false),
        ("wedge_subsample420_diagonal", 8, (1, 1), 7, false),
        ("wedge_subsample422", 16, (1, 0), 7, true),
        ("wedge_luma", 16, (0, 0), 1, false),
    ] {
        let luma = (w << sx, w << sy);
        let stride = w;
        let guard = 165u8;
        let mut mask = vec![guard; stride * w + 2];
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"output_shape":[{w},{w}],"source_shape":[{},{}],"stride":{stride},"offset":1,"guard":{guard},"subsampling":[{sx},{sy}],"index":{index},"sign":{sign}}}"#,
            luma.0, luma.1,
        );
        qualify(
            host,
            &format!("recon/{name}/{}bit/{w}x{w}", depth.bits()),
            &descriptor,
            descriptor.bytes(),
            ("wedge_mask_into_with", KernelSource::Composite, true),
            &mut mask,
            |mask| {
                wedge_mask_into_with(
                    host.backend(),
                    &mut mask[1..=stride * w],
                    (w, w),
                    luma,
                    (index, sign),
                    (sx, sy),
                )
                .unwrap();
            },
            |mask| {
                let mut expected = vec![u16::from(guard); mask.len()];
                for y in 0..w {
                    for x in 0..w {
                        expected[1 + y * stride + x] =
                            wedge_weight(luma, (x, y), (sx, sy), index, sign);
                    }
                }
                super::check_output(mask, &expected);
            },
        );
    }
}

fn clipped_wedge<T: ReconSample>(host: ResolvedBackend, depth: BitDepth) {
    let (x, y, w, h) = (12, 8, 16, 16);
    let extent = PlaneRect::new(0, 0, 40, 32).unwrap();
    let frame = DecodedFrameInfo::new(
        OutputIndex::new(0),
        depth,
        PixelFormat::Yuv420,
        PlaneSize::new(40, 32).unwrap(),
        extent,
    )
    .unwrap();
    let backend = host.backend();
    let plane = PlaneId::U;
    let guard = 165;
    let mut surface = CurrentFrameWorkspace::new(frame, T::try_from_u16(guard).unwrap()).unwrap();
    let size = IntraRectBlockSize::new(4, 4).unwrap();
    let requested = PlaneRect::new(x, y, w, h).unwrap();
    let target = surface.plane(plane).unwrap();
    let stride = target.stride_samples();
    let (active_w, active_h) = (
        target.storage_size().width() - x,
        target.storage_size().height() - y,
    );
    let words = samples::<u16>(w * h, depth);
    let intra: Vec<_> = words
        .iter()
        .rev()
        .map(|&word| T::try_from_u16(word).unwrap())
        .collect();
    let mut expected = vec![guard; target.samples().len()];
    for row in 0..active_h {
        for col in 0..active_w {
            let index = row * w + col;
            let weight = u32::from(wedge_weight((32, 32), (col, row), (1, 1), 7, false));
            let sum =
                weight * u32::from(intra[index].to_u16()) + (64 - weight) * u32::from(words[index]);
            expected[(y + row) * stride + x + col] = ((sum + 32) >> 6) as u16;
        }
    }
    let bits = depth.bits();
    let descriptor = format!(
        r#"{{"version":1,"parity":true,"bit_depth":{bits},"shape":[{w},{h}],"active_shape":[{active_w},{active_h}],"plane":"U","surface":[40,32],"stride":{stride},"origin":[{x},{y}],"wedge_index":7,"subsampling":[1,1],"guard":{guard},"reset":"write-u16"}}"#,
    );
    qualify(
        host,
        &format!("recon/interintra_wedge420_clipped/{bits}bit/{w}x{h}"),
        &descriptor,
        sample_bytes(&words).chain(sample_bytes(&intra)),
        (
            "CurrentFrameWorkspace::blend_wedge_interintra_rect_with",
            KernelSource::Composite,
            true,
        ),
        &mut surface,
        |surface| {
            CurrentFrameSurface::Frame(surface)
                .write_u16_rect_with(backend, plane, requested, &words, w)
                .unwrap();
            surface
                .blend_wedge_interintra_rect_with(
                    backend, plane, x, y, size, 32, 32, 7, 1, 1, &intra,
                )
                .unwrap();
        },
        |surface| {
            super::check_output(surface.samples(plane).unwrap(), &expected);
            for untouched in [PlaneId::Y, PlaneId::V] {
                assert!(
                    surface
                        .samples(untouched)
                        .unwrap()
                        .iter()
                        .all(|sample| sample.to_u16() == guard)
                );
            }
        },
    );
}

/// Interintra includes restoring the fixed inter predictor. The `write_u16`
/// case measures the identical write alone. Constant residual alternates between
/// two in-range blocks by applying equal and opposite deltas.
pub(super) fn run<T: ReconSample>(host: ResolvedBackend, depth: BitDepth) {
    let backend = host.backend();
    let w = 16;
    let size = IntraRectBlockSize::new(4, 4).unwrap();
    let rect = PlaneRect::new(0, 0, w, w).unwrap();
    let frame = DecodedFrameInfo::new(
        OutputIndex::new(0),
        depth,
        PixelFormat::Monochrome,
        PlaneSize::new(w, w).unwrap(),
        rect,
    )
    .unwrap();
    let input = samples::<T>(w * w, depth);
    let mut surface = CurrentFrameWorkspace::new(frame, input[0]).unwrap();
    let label = |name| format!("recon/{name}/{}bit/{w}x{w}", depth.bits());
    let plane = PlaneId::Y;
    wedge_masks(host, depth);
    clipped_wedge::<T>(host, depth);
    let intra: Vec<_> = input.iter().rev().copied().collect();
    let words: Vec<_> = input.iter().map(|x| x.to_u16()).collect();
    let restore = |surface: &mut CurrentFrameWorkspace<T>| {
        CurrentFrameSurface::Frame(black_box(surface))
            .write_u16_rect_with(backend, plane, rect, black_box(&words), w)
            .unwrap();
    };
    let storage = surface.plane(plane).unwrap().storage_size();
    let stride = surface.plane(plane).unwrap().stride_samples();
    let backing = surface.samples(plane).unwrap().to_vec();
    let max = depth.max_sample();
    let fill = input[0].to_u16();
    let expected = |values: &[u16], delta: u16| {
        let mut expected = backing.iter().map(|x| x.to_u16()).collect::<Vec<_>>();
        for (row, want) in values.chunks_exact(w).enumerate() {
            for (dst, src) in expected[row * stride..][..w].iter_mut().zip(want) {
                *dst = src + delta;
            }
        }
        expected
    };
    let check = |surface: &CurrentFrameWorkspace<T>, values: &[u16], delta| {
        super::check_output(surface.samples(plane).unwrap(), &expected(values, delta));
    };
    let descriptor = format!(
        r#"{{"version":1,"parity":true,"bit_depth":{},"width":{w},"height":{w},"source_stride":{w},"target_stride":{stride},"storage_width":{},"storage_height":{},"initial_sample":{fill},"samples":{}}}"#,
        depth.bits(),
        storage.width(),
        storage.height(),
        w * w
    );
    let interintra_inputs = || {
        sample_bytes(&words)
            .chain(sample_bytes(&intra))
            .chain(sample_bytes(&backing))
    };
    for (name, mode) in [
        ("interintra_smooth", Some(InterIntraMode::Smooth)),
        ("interintra_dc", Some(InterIntraMode::Dc)),
        ("interintra_h", Some(InterIntraMode::Horizontal)),
        ("interintra_v", Some(InterIntraMode::Vertical)),
        ("interintra_wedge", None),
    ] {
        const WEIGHTS: [u16; 16] = [60, 45, 34, 26, 19, 15, 11, 8, 6, 5, 4, 3, 2, 2, 1, 1];
        let values: Vec<_> = (0..w * w)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                let weight = match mode {
                    Some(InterIntraMode::Dc) => 32,
                    Some(InterIntraMode::Smooth) => WEIGHTS[x.min(y)],
                    Some(InterIntraMode::Horizontal) => WEIGHTS[x],
                    Some(InterIntraMode::Vertical) => WEIGHTS[y],
                    None => wedge_weight((w, w), (x, y), (0, 0), 1, false),
                };
                let sum = u32::from(weight) * u32::from(intra[i].to_u16())
                    + u32::from(64 - weight) * u32::from(words[i]);
                ((sum + 32) >> 6) as u16
            })
            .collect();
        let geometry = descriptor.trim_end_matches('}');
        let mut target = CurrentFrameWorkspace::new(frame, input[0]).unwrap();
        if let Some(mode) = mode {
            let descriptor = format!(r#"{geometry},"mode":"{mode:?}","reset":"write-u16"}}"#);
            qualify(
                host,
                &label(name),
                &descriptor,
                interintra_inputs(),
                (
                    "CurrentFrameWorkspace::blend_smooth_interintra_rect_with",
                    KernelSource::Composite,
                    true,
                ),
                &mut target,
                |target| {
                    restore(target);
                    target
                        .blend_smooth_interintra_rect_with(backend, plane, 0, 0, size, mode, &intra)
                        .unwrap();
                },
                |target| check(target, &values, 0),
            );
        } else {
            let descriptor =
                format!(r#"{geometry},"wedge_index":1,"subsampling":[0,0],"reset":"write-u16"}}"#);
            qualify(
                host,
                &label(name),
                &descriptor,
                interintra_inputs(),
                (
                    "CurrentFrameWorkspace::blend_wedge_interintra_rect_with",
                    KernelSource::Composite,
                    true,
                ),
                &mut target,
                |target| {
                    restore(target);
                    target
                        .blend_wedge_interintra_rect_with(
                            backend, plane, 0, 0, size, w, w, 1, 0, 0, &intra,
                        )
                        .unwrap();
                },
                |target| check(target, &values, 0),
            );
        }
    }
    qualify(
        host,
        &label("write_u16"),
        &descriptor,
        sample_bytes(&words).chain(sample_bytes(&backing)),
        (
            if depth == BitDepth::Eight {
                "surface.checked-word-to-byte"
            } else {
                "surface.checked-word-copy"
            },
            KernelSource::Composite,
            true,
        ),
        &mut surface,
        restore,
        |surface| check(surface, &words, 0),
    );
    let initial: Vec<_> = words.iter().map(|&v| v.min(max - 3)).collect();
    CurrentFrameSurface::Frame(&mut surface)
        .write_u16_rect_with(backend, plane, rect, &initial, w)
        .unwrap();
    let mut state = (surface, 3);
    let implementation = if depth == BitDepth::Eight {
        "surface.constant-residual.bytes"
    } else {
        "surface.constant-residual.words"
    };
    let run = |(target, residual): &mut (CurrentFrameWorkspace<T>, i32)| {
        CurrentFrameSurface::Frame(target)
            .add_constant_residual_rect_block_with(backend, plane, 0, 0, size, *residual)
            .unwrap();
        *residual = -*residual;
    };
    let descriptor = format!(
        r#"{{"version":1,"parity":true,"bit_depth":{},"width":{w},"height":{w},"target_stride":{stride},"storage_width":{},"storage_height":{},"initial_sample":{fill},"samples":{},"initial_delta":3,"alternates":true}}"#,
        depth.bits(),
        storage.width(),
        storage.height(),
        w * w
    );
    qualify(
        host,
        &label("constant_residual"),
        &descriptor,
        sample_bytes(&initial).chain(sample_bytes(&backing)),
        (
            implementation,
            KernelSource::generic(backend.kind().as_str()),
            true,
        ),
        &mut state,
        run,
        |state| {
            assert_eq!(state.1, -3);
            check(&state.0, &initial, 3);
            let above = initial.iter().map(|&v| v + 3).collect::<Vec<_>>();
            let mut reversed = (CurrentFrameWorkspace::new(frame, input[0]).unwrap(), -3);
            CurrentFrameSurface::Frame(&mut reversed.0)
                .write_u16_rect_with(backend, plane, rect, &above, w)
                .unwrap();
            run(&mut reversed);
            assert_eq!(reversed.1, 3);
            check(&reversed.0, &initial, 0);
        },
    );
    let block = IntraRectBlockSize::new(3, 3).unwrap();
    let (bw, bh) = (block.width(), block.height());
    for ibp in [false, true] {
        let family = if ibp { "frame_ibp_dc" } else { "frame_dc" };
        for (x, y, left, above, suffix) in [
            (4, 4, true, true, ""),
            (4, 0, true, false, "_left"),
            (0, 4, false, true, "_above"),
            (0, 0, false, false, "_no_edge"),
        ] {
            let mut surface = CurrentFrameWorkspace::new(frame, input[0]).unwrap();
            surface
                .write_rect_with(backend, plane, rect, &input, w)
                .unwrap();
            let top = above.then(|| &input[(y - 1) * w + x..][..bw]);
            let left_samples: Vec<_> = if left {
                (0..bh).map(|row| input[(y + row) * w + x - 1]).collect()
            } else {
                Vec::new()
            };
            let values = super::intra_fixture::dc_reference(
                depth,
                block,
                left.then_some(&left_samples),
                top,
                ibp,
            );
            let backing = surface.samples(plane).unwrap();
            let mut expected: Vec<_> = backing.iter().map(|sample| sample.to_u16()).collect();
            for (row, want) in values.chunks_exact(bw).enumerate() {
                let start = (y + row) * stride + x;
                expected[start..start + bw].copy_from_slice(want);
            }
            let initial: Vec<_> = sample_bytes(backing).collect();
            let descriptor = format!(
                r#"{{"version":1,"parity":true,"bit_depth":{},"shape":[{bw},{bh}],"surface":[{w},{w}],"stride":{stride},"origin":[{x},{y}],"left":{left},"above":{above},"ibp":{ibp}}}"#,
                depth.bits(),
            );
            qualify(
                host,
                &format!("recon/{family}{suffix}/{}bit/{bw}x{bh}", depth.bits()),
                &descriptor,
                initial,
                (
                    "IntraBlockFrame::predict_dc_with",
                    KernelSource::Composite,
                    true,
                ),
                &mut surface,
                |surface| {
                    surface
                        .with_intra_block_frame(plane, x, y, block, |frame| {
                            frame.predict_dc_with(backend, block, depth, [left, above], ibp)
                        })
                        .unwrap()
                        .unwrap();
                },
                |surface| super::check_output(surface.samples(plane).unwrap(), &expected),
            );
        }
    }
}

pub(super) fn clipped<T: ReconSample>(host: ResolvedBackend, depth: BitDepth) {
    let backend = host.backend();
    let visible = PlaneRect::new(0, 0, 39, 9).unwrap();
    let frame = DecodedFrameInfo::new(
        OutputIndex::new(0),
        depth,
        PixelFormat::Monochrome,
        PlaneSize::new(39, 9).unwrap(),
        visible,
    )
    .unwrap();
    let plane = PlaneId::Y;
    let fill = T::try_from_u16(17).unwrap();
    let mut surface = CurrentFrameWorkspace::new(frame, fill).unwrap();
    let backing = surface.samples(plane).unwrap().to_vec();
    let storage = surface.plane(plane).unwrap().storage_size();
    let target_stride = surface.plane(plane).unwrap().stride_samples();
    let (width, height) = (storage.width(), storage.height());
    let (x, y, stride) = (width - 5, 1, 11);
    let rect = PlaneRect::new(x, y, 8, 4).unwrap();
    let max = depth.max_sample();
    let valid: Vec<u16> = (0..4 * stride).map(|i| (i as u16 * 19) & max).collect();
    let label = |name| format!("recon/{name}/{}bit/8x4-clipped-to-5x4", depth.bits());
    let descriptor = |state: &str| {
        format!(
            r#"{{"version":1,"parity":true,"bit_depth":{},"width":8,"height":4,"store_width":5,"source_stride":{stride},"storage_width":{width},"storage_height":{height},"target_stride":{target_stride},"x":{x},"y":{y},"initial_sample":17,"state":"{state}"}}"#,
            depth.bits()
        )
    };
    let check = |target: &CurrentFrameWorkspace<T>, changes: Option<&[u16]>| {
        let mut expected = backing.iter().map(|x| x.to_u16()).collect::<Vec<_>>();
        if let Some(changes) = changes {
            for (row, src) in changes.chunks_exact(stride).enumerate() {
                let offset = (y + row) * target_stride + x;
                expected[offset..offset + 5].copy_from_slice(&src[..5]);
            }
        }
        super::check_output(target.samples(plane).unwrap(), &expected);
    };
    for invalid in [true, false] {
        let mut words = valid.clone();
        let name = if invalid {
            words[0] = max + 1;
            "write_u16_no_write"
        } else {
            "write_u16"
        };
        let implementation = if invalid {
            "surface.sample-reject"
        } else if depth == BitDepth::Eight {
            "surface.checked-word-to-byte"
        } else {
            "surface.checked-word-copy"
        };
        qualify(
            host,
            &label(name),
            &descriptor(if invalid { "invalid" } else { "valid" }),
            sample_bytes(&words).chain(sample_bytes(&backing)),
            (implementation, KernelSource::Composite, true),
            &mut surface,
            |target| {
                let result = CurrentFrameSurface::Frame(target).write_u16_rect_with(
                    backend,
                    plane,
                    rect,
                    black_box(&words),
                    stride,
                );
                if invalid {
                    assert!(result.is_err());
                } else {
                    result.unwrap();
                }
            },
            |target| check(target, (!invalid).then_some(&words)),
        );
    }

    let size = IntraRectBlockSize::new(3, 2).unwrap();
    let residual: Vec<_> = (0..32).map(|i| [-2048i32, 0, 2048][i % 3]).collect();
    let mut expected = valid.clone();
    for row in 0..4 {
        for column in 0..5 {
            let at = row * stride + column;
            expected[at] =
                (i32::from(valid[at]) + residual[row * 8 + column]).clamp(0, i32::from(max)) as u16;
        }
    }
    qualify(
        host,
        &label("add_residual_rows"),
        &descriptor("restore words then add"),
        sample_bytes(&valid)
            .chain(sample_bytes(&backing))
            .chain(residual.iter().flat_map(|sample| sample.to_le_bytes())),
        (
            if depth == BitDepth::Eight {
                "surface.residual-rows.bytes"
            } else {
                "surface.residual-rows.words"
            },
            KernelSource::Composite,
            true,
        ),
        &mut surface,
        |target| {
            let mut target = CurrentFrameSurface::Frame(target);
            target
                .write_u16_rect_with(backend, plane, rect, black_box(&valid), stride)
                .unwrap();
            target
                .add_residual_rect_block_with(backend, plane, x, y, size, black_box(&residual))
                .unwrap();
        },
        |target| check(target, Some(&expected)),
    );
}
