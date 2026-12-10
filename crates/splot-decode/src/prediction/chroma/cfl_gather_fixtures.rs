// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint};
use splot_core::simd::{ResolvedBackend, SimdPolicy};

const GUARD: i16 = -12345;

pub(super) fn gather_cases<T: ReconSample + CflLaneSample>(depth: BitDepth) {
    let selection = crate::kernel_backend::policy_and_backend();
    for format in [
        PixelFormat::Yuv420,
        PixelFormat::Yuv422,
        PixelFormat::Yuv444,
    ] {
        let mut frame = workspace_of::<T>(format, depth, 96, 96);
        randomise(&mut frame, &mut 1_234_567, usize::from(depth.max_sample()));
        for (x, y, width, height, suffix) in [
            (8, 8, 16, 16, ""),
            (8, 8, 4, 8, "/4x8-interior"),
            (8, 8, 8, 8, "/8x8-interior"),
            (0, 0, 4, 4, "/4x4-no-edges"),
            (8, 0, 8, 8, "/8x8-left"),
            (0, 8, 8, 8, "/8x8-above"),
            (28, 28, 8, 8, "/8x8-periodic-clamp"),
            (44, 44, 8, 8, "/8x8-frame-clamp"),
        ] {
            if format != PixelFormat::Yuv420 && !suffix.is_empty() {
                continue;
            }
            let block = cfl_block(x, y, width, height, 16, depth);
            for filter in 0..3 {
                match (format, filter) {
                    (PixelFormat::Yuv420, 0) => {
                        gather::<T, 0>(selection, &frame, block, filter, suffix)
                    }
                    (PixelFormat::Yuv420, 1) => {
                        gather::<T, 1>(selection, &frame, block, filter, suffix)
                    }
                    (PixelFormat::Yuv420, 2) => {
                        gather::<T, 2>(selection, &frame, block, filter, suffix)
                    }
                    _ => gather::<T, RUNTIME_WEIGHTS>(selection, &frame, block, filter, suffix),
                }
            }
        }
    }
}

fn gather<T: ReconSample + CflLaneSample, const F: usize>(
    (policy, resolved): (SimdPolicy, ResolvedBackend),
    frame: &CurrentFrameWorkspace<T>,
    block: CflBlock,
    filter: usize,
    suffix: &str,
) {
    let CflBlock {
        x,
        y,
        width,
        height,
        bit_depth,
        ..
    } = block;
    let format = frame.info().pixel_format();
    let label = format!("cfl/luma/{bit_depth:?}/{format:?}/filter{filter}{suffix}");
    if !crate::kernel_timing::selected_case(&label) {
        return;
    }
    let plane = frame.plane(PlaneId::Y).unwrap();
    let input = plane.samples();
    let luma = CflLuma::<T, F>::new(frame, input, filter).unwrap();
    let above = y > 0;
    let left = x > 0;
    let neighbours = NeighbourAvailability::new(above, left, 0, 0);
    let coeffs = zero_block();
    let planes = [(PlaneId::U, coeffs.view(&[]), neighbours)];
    let len = width * (height + 1) + 8;
    let descriptor = format!(
        r#"{{"version":1,"parity":true,"operation":"cfl-luma-gather","pixel_format":"{format:?}","filter":{filter},"bit_depth":{},"sample_bytes":{},"source_shape":[{},{}],"source_stride":{},"coordinates":[{x},{y}],"shape":[{width},{height}],"above":{above},"left":{left},"scratch_len":{len},"guard":{GUARD},"sb_mib":{}}}"#,
        bit_depth.bits(),
        size_of::<T>(),
        plane.storage_size().width(),
        plane.storage_size().height(),
        plane.stride_samples(),
        block.sb_mib,
    );
    let backend = resolved.backend();
    let fixture = Fixture {
        workload_id: &label,
        descriptor: &descriptor,
        input_fingerprint: fingerprint(
            descriptor
                .bytes()
                .chain(input.iter().flat_map(|x| x.to_u16().to_le_bytes())),
        ),
        requested_policy: policy.as_str(),
        resolved_backend: resolved.name(),
        implementation: "cfl.gather-pipeline",
        source: KernelSource::Composite,
        production_dispatch: true,
    };
    let mut state = (
        CflLumaEdges {
            above: [GUARD; MAX_CFL_AXIS],
            left: [GUARD; MAX_CFL_AXIS],
        },
        vec![GUARD; len],
    );
    splot_core::with_simd!(backend, simd => {
        checked_case(
            &label, &fixture, &mut state,
            |(edges, scratch)| edges.gather(backend, simd, &luma, &planes, block, scratch).unwrap(),
            |(edges, scratch), start| check_gather(&label, &luma, block, edges, scratch, start),
        );
    });
}

fn check_gather<P: CflLaneSample, const F: usize>(
    label: &str,
    luma: &CflLuma<'_, P, F>,
    block: CflBlock,
    edges: &CflLumaEdges,
    ac: &[i16],
    start: usize,
) {
    let CflBlock {
        x,
        y,
        width,
        height,
        sb_mib,
        ..
    } = block;
    let max_x = luma.plane.width - 1;
    let max_y = luma.plane.height - 1;
    assert!(
        start == 0 || (start == width && y > 0),
        "{label} offset {start}"
    );
    let mut above = [GUARD; MAX_CFL_AXIS];
    let mut left = [GUARD; MAX_CFL_AXIS];
    if y > 0 {
        let min_y = cfl_above_min_luma_ref_y(y, sb_mib, luma.pixel_format);
        let rows = luma.row(y - 1, false, min_y).unwrap();
        for (col, value) in above[..width].iter_mut().enumerate() {
            *value = luma.q3(&rows, x + col, col == 0) as i16;
        }
    }
    for (row, actual) in ac[start..][..width * height]
        .chunks_exact(width)
        .enumerate()
    {
        let ly = clamped_cfl_luma_coordinate(y + row, luma.sub_y, max_y);
        let rows = luma
            .row(y + row, row == 0 || ly.is_multiple_of(64), None)
            .unwrap();
        for (col, &value) in actual.iter().enumerate() {
            let lx = clamped_cfl_luma_coordinate(x + col, luma.sub_x, max_x);
            let expected = luma.q3(&rows, x + col, col == 0 || lx.is_multiple_of(64));
            assert_eq!(i32::from(value), expected, "{label} luma ({col}, {row})");
        }
        if x > 0 {
            let rows = luma.row(y + row, row == 0, None).unwrap();
            left[row] = luma.q3(&rows, x - 1, false) as i16;
        }
    }
    assert_eq!(edges.above, above, "{label} above edge");
    assert_eq!(edges.left, left, "{label} left edge");
    assert_eq!(ac[..start], above[..start], "{label} folded above");
    assert!(
        ac[start + width * height..]
            .iter()
            .all(|&sample| sample == GUARD),
        "{label} scratch guard"
    );
}

pub(super) fn model_case<T: ReconSample>(depth: BitDepth) {
    let (policy, resolved) = crate::kernel_backend::policy_and_backend();
    let backend = resolved.backend();
    let mask = depth.max_sample();
    let line = |seed: u16| -> [T; 16] {
        core::array::from_fn(|i| T::try_from_u16((seed + 37 * i as u16) & mask).unwrap())
    };
    let (u, v) = (line(7), line(173));
    let mut edges = CflLumaEdges::default();
    for (i, dst) in edges.above.iter_mut().chain(&mut edges.left).enumerate() {
        *dst = (8 * ((53 * i as u16 + 17) & mask)) as i16;
    }
    let block = cfl_block(8, 8, 16, 16, 16, depth);
    let neighbours = interior();
    let planes = [u.as_slice(), v.as_slice()];
    let label = format!("cfl/implicit-alpha/{}/16x16", depth.bits());
    let descriptor = format!(
        r#"{{"version":1,"parity":true,"operation":"cfl-implicit-alpha","bit_depth":{},"shape":[16,16],"coordinates":[8,8],"chroma_edges_per_plane":[16,16],"luma_fractional_bits":3,"planes":2,"sample_bytes":{}}}"#,
        depth.bits(),
        size_of::<T>(),
    );
    let input_fingerprint = fingerprint(
        descriptor
            .bytes()
            .chain(
                edges
                    .above
                    .iter()
                    .chain(&edges.left)
                    .flat_map(|x| x.to_le_bytes()),
            )
            .chain(u.iter().chain(&v).flat_map(|x| x.to_u16().to_le_bytes())),
    );
    let fixture = Fixture {
        workload_id: &label,
        descriptor: &descriptor,
        input_fingerprint,
        requested_policy: policy.as_str(),
        resolved_backend: resolved.name(),
        implementation: "cfl.models.dc-and-alpha",
        source: KernelSource::Composite,
        production_dispatch: true,
    };
    let expected = planes
        .map(|plane| scalar_models(&edges, Some(plane), Some(plane), block, neighbours, true).1);
    let initial = (edges.above, edges.left);
    checked_case(
        &label,
        &fixture,
        &mut edges,
        |edges| {
            edges
                .chroma_models(backend, Some(planes), Some(planes), block, neighbours, true)
                .unwrap()
        },
        |edges, models| {
            assert_eq!(models, expected, "Check CfL DC and implicit alpha");
            assert_eq!((edges.above, edges.left), initial, "Check CfL source edges");
        },
    );
}
