// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::hint::black_box;

use super::{kernel_timing, samples};
use kernel_timing::{Fixture, checked_case, fingerprint, selected_case};
use splot_core::headers::frame::wiener_ns_coeff_range;
use splot_core::simd::{ResolvedBackend, SimdBackend, SimdPolicy};
use splot_recon::*;

const SEED: u32 = 0x9835_67ab;
const SOURCE_STRIDE: usize = 96;
const GUARD: u16 = 33;

type Host = (SimdPolicy, ResolvedBackend);

fn fixture<'a>(
    host: Host,
    label: &'a str,
    descriptor: &'a str,
    input_fingerprint: u64,
    implementation: &'a str,
) -> Fixture<'a> {
    Fixture {
        workload_id: label,
        descriptor,
        input_fingerprint,
        requested_policy: host.0.as_str(),
        resolved_backend: host.1.name(),
        implementation,
        production_dispatch: true,
    }
}

fn compare<T: ReconSample>(label: &str, observed: &[T], expected: &[T]) {
    assert_eq!(observed.len(), expected.len());
    for (i, (&got, &want)) in observed.iter().zip(expected).enumerate() {
        assert_eq!(got.to_u16(), want.to_u16(), "{label}, sample {i}");
    }
}

struct Inputs<T> {
    source: Vec<T>,
    depth: BitDepth,
    host: Host,
}

impl<T: ReconSample> Inputs<T> {
    fn backend(&self) -> SimdBackend {
        self.host.1.backend()
    }

    fn hash(&self, extra: impl IntoIterator<Item = u8>) -> u64 {
        fingerprint(
            self.source
                .iter()
                .flat_map(|x| x.to_u16().to_le_bytes())
                .chain(extra),
        )
    }

    fn output(&self, stride: usize, height: usize) -> Vec<T> {
        vec![T::try_from_u16(GUARD).unwrap(); stride * height + 2]
    }
}

fn pc_classify<T: ReconSample>(input: &Inputs<T>, width: usize) {
    let depth = input.depth;
    let (backend, n) = (input.backend(), width / 4);
    let (first, origin) = if width == 64 { (0, -8) } else { (8, 0) };
    let params = PcWienerClassifyParams {
        x: first,
        y: first,
        bit_depth: depth,
        base_q_idx: 110,
        block_start_x: 0,
        block_end_x: 63,
        luma_stripe_start_y: 0,
        luma_stripe_end_y: 63,
        tile_start_y: 0,
        tile_end_y: 63,
    };
    let rows: Vec<_> = input.source.chunks_exact(SOURCE_STRIDE).collect();
    let table = pc_wiener_subclass_table(PC_WIENER_FULL_CLASSES, 0).unwrap();
    let skips: [u8; 32] = std::array::from_fn(|i| (i % 2) as u8);
    let run_is_in_skip_table = |run: PcWienerTxSkipRun| Ok(&skips[run.col..run.col + run.len]);
    let label = format!(
        "recon/pc_wiener_classify/{}bit/{width}x{width}",
        depth.bits()
    );
    let data = input.hash(skips.into_iter().chain(*table));
    if selected_case(&label) {
        let source = (
            CheckedRows::new_with(backend, &rows, depth).unwrap(),
            0,
            origin,
            origin,
        );
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"operation":"pc-wiener-classify","bit_depth":{},"storage":"{}","shape":[{width},{width}],"class_grid":[{n},{n}],"source_stride":{SOURCE_STRIDE},"source_origin":[{origin},{origin}],"first_cell":[{first},{first}],"base_q_idx":110,"filter_set":0,"clip_bounds":[0,63,0,63],"skip_pattern":"alternating columns","mutable_state":"warm scratch, rewrite class grid","seed":{SEED},"cache_mode":"hot"}}"#,
            depth.bits(),
            T::TYPE_NAME
        );
        let route = format!("pc-wiener.classify.fearless.{}", backend.kind());
        let case = fixture(input.host, &label, &descriptor, data, &route);
        let mut state = (PcWienerClassifyScratch::default(), Vec::new());
        let run = |(scratch, out): &mut (PcWienerClassifyScratch, Vec<u8>)| {
            pc_wiener_classify_grid_padded_classes_into_with(
                backend,
                &params,
                n,
                n,
                source,
                run_is_in_skip_table,
                table,
                scratch,
                out,
            )
            .unwrap()
            .len()
        };
        run(&mut state);
        checked_case(&label, &case, &mut state, run, |(_, out), len| {
            assert_eq!(len, n * n, "{label}");
            let skip_rows = skips.repeat(16);
            for (i, &got) in out.iter().enumerate() {
                let (x, y) = (first + 4 * (i % n) as isize, first + 4 * (i / n) as isize);
                let want = pc_wiener_classify_cell_scalar(
                    &rows,
                    origin,
                    &params,
                    x,
                    y,
                    &skip_rows,
                    skips.len(),
                    table,
                )
                .unwrap();
                assert_eq!(got, want, "{label}, class {i}");
            }
        });
    }
    let label = format!(
        "recon/pc_wiener_skip_sums/{}bit/{width}x{width}",
        depth.bits()
    );
    if !selected_case(&label) {
        return;
    }
    let descriptor = format!(
        r#"{{"version":1,"parity":true,"operation":"pc-wiener-skip-sums","bit_depth":{},"class_grid":[{n},{n}],"first_cell":[{first},{first}],"clip_bounds":[0,63,0,63],"skip_pattern":"alternating columns","mutable_state":"warm scratch","cache_mode":"hot"}}"#,
        depth.bits()
    );
    let route = format!("pc-wiener.skip-sums.fearless.{}", backend.kind());
    let case = fixture(input.host, &label, &descriptor, fingerprint(skips), &route);
    let mut scratch = Vec::new();
    let mut run_skip = |scratch: &mut Vec<u8>| {
        let (sums, stride) =
            pc_wiener_skip_sums_with(backend, &params, (n, n), run_is_in_skip_table, scratch)
                .unwrap();
        let len = sums.len();
        (scratch.len() - len, stride)
    };
    run_skip(&mut scratch);
    checked_case(
        &label,
        &case,
        &mut scratch,
        &mut run_skip,
        |scratch, (start, stride)| {
            assert_eq!(scratch.len() - start, n * stride, "{label}");
            let skip_rows = skips.repeat(16);
            for (row, sums) in scratch[start..].chunks_exact(stride).enumerate() {
                for (col, &got) in sums[..n].iter().enumerate() {
                    let x = first + 4 * col as isize;
                    let y = first + 4 * row as isize;
                    let want = pc_wiener_skip_sum_scalar(&params, x, y, &skip_rows, skips.len());
                    assert_eq!(got, want, "{label}, cell {col},{row}");
                }
            }
        },
    );
}

fn pc_filter<T: ReconSample>(input: &Inputs<T>, width: usize, height: usize, special: &str) {
    let depth = input.depth;
    let label = format!(
        "recon/pc_wiener_filter/{}bit/{width}x{height}{special}",
        depth.bits()
    );
    if !selected_case(&label) {
        return;
    }
    let backend = input.backend();
    let cols = width.div_ceil(4);
    let classes: Vec<u8> = (0..cols * height.div_ceil(4))
        .map(|i| match special {
            "/fitting" => 1 + (i % 7) as u8,
            "/one-wide-cell" if i % cols == 0 => 0,
            "/one-wide-cell" => 1 + (i % 7) as u8,
            _ => (i % 8) as u8,
        })
        .collect();
    let stride = if width == height { width } else { width + 3 };
    let params = PcWienerFilter {
        width,
        height,
        output_stride: stride,
        bit_depth: depth,
        filter_set_index: 0,
        subclasses: &classes,
    };
    let rows: Vec<_> = input.source.chunks_exact(SOURCE_STRIDE).collect();
    let source = (CheckedRows::new_with(backend, &rows, depth).unwrap(), 0);
    let descriptor = format!(
        r#"{{"version":1,"parity":true,"operation":"pc-wiener-filter","bit_depth":{},"storage":"{}","shape":[{width},{height}],"source_stride":{SOURCE_STRIDE},"source_col":0,"output_stride":{stride},"output_offset":1,"filter_set":0,"subclasses":"{special}","initial_sample":{GUARD},"seed":{SEED},"pixels_per_call":{},"cache_mode":"hot"}}"#,
        depth.bits(),
        T::TYPE_NAME,
        width * height
    );
    let mut out = input.output(stride, height);
    let range = 1..out.len() - 1;
    let mut routes = Vec::new();
    pc_wiener_filter_trace_with(
        backend,
        &mut out[range.clone()],
        &params,
        source,
        &mut |route| routes.push(route),
    )
    .unwrap();
    routes.sort_unstable();
    routes.dedup();
    out.fill(T::try_from_u16(GUARD).unwrap());
    let route = format!("pc-wiener.filter.{}.{}", backend.kind(), routes.join("."));
    let case = fixture(
        input.host,
        &label,
        &descriptor,
        input.hash(classes.iter().copied()),
        &route,
    );
    checked_case(
        &label,
        &case,
        out.as_mut_slice(),
        |out| {
            pc_wiener_filter_block_padded_with(backend, &mut out[range.clone()], &params, source)
                .unwrap();
        },
        |out, ()| {
            let mut expected = input.output(stride, height);
            pc_wiener_filter_block_scalar(&mut expected[range.clone()], &params, &rows, 0).unwrap();
            compare(&label, out, &expected);
        },
    );
}

fn luma<T: ReconSample>(
    input: &Inputs<T>,
    size: (usize, usize),
    name: &str,
    decline: bool,
    cells: bool,
) {
    let (width, height) = size;
    let depth = input.depth;
    let label = format!("recon/{name}/{}bit/{width}x{height}", depth.bits());
    if !selected_case(&label) {
        return;
    }
    let backend = input.backend();
    let rows: Vec<_> = input.source.chunks_exact(SOURCE_STRIDE).collect();
    let checked = (CheckedRows::new_with(backend, &rows, depth).unwrap(), 0);
    let coeffs = [
        core::array::from_fn(|tap| {
            if decline {
                wiener_ns_coeff_range(false, tap).unwrap().1
            } else {
                1
            }
        }),
        [-2; WIENER_NS_LUMA_COEFFS],
    ];
    let coefficient_set = if decline {
        "syntax maxima"
    } else {
        "small signed"
    };
    let stride = if width == height { width } else { width + 3 };
    let params = WienerNsLumaFilter {
        width,
        height,
        output_stride: stride,
        bit_depth: depth,
        coeffs_by_class: &coeffs,
        subclasses: None,
    };
    let cols = width.div_ceil(4);
    let class_grid: Vec<u8> = (0..cols * height.div_ceil(4))
        .map(|i| (i % 2) as u8)
        .collect();
    let extra = coeffs.iter().flatten().flat_map(|c| c.to_le_bytes());
    let data = if cells {
        input.hash(extra.chain(class_grid.iter().copied()))
    } else {
        input.hash(extra)
    };
    let descriptor = format!(
        r#"{{"version":1,"parity":true,"operation":"{name}","bit_depth":{},"storage":"{}","shape":[{width},{height}],"source_stride":{SOURCE_STRIDE},"source_col":0,"output_stride":{stride},"output_offset":1,"coefficient_set":"{coefficient_set}","cell_classes":{cells},"initial_sample":{GUARD},"mutable_state":"warm scratch","seed":{SEED},"pixels_per_call":{},"cache_mode":"hot"}}"#,
        depth.bits(),
        T::TYPE_NAME,
        width * height
    );
    let mut out = input.output(stride, height);
    let range = 1..out.len() - 1;
    let mut scratch = WienerNsLumaScratch::default();
    let mut routes = Vec::new();
    wiener_ns_filter_luma_trace_with(
        backend,
        &mut out[range.clone()],
        &params,
        checked,
        cells.then_some(&class_grid),
        &mut scratch,
        &mut |route| routes.push(route),
    )
    .unwrap();
    routes.sort_unstable();
    routes.dedup();
    let mut run = |out: &mut [T]| {
        if cells {
            wiener_ns_filter_luma_block_padded_cells_into_with(
                backend,
                &mut out[range.clone()],
                &params,
                checked,
                &class_grid,
                &mut scratch,
            )
        } else {
            wiener_ns_filter_luma_block_padded_into_with(
                backend,
                &mut out[range.clone()],
                &params,
                checked,
                &mut scratch,
            )
        }
        .unwrap();
    };
    run(&mut out);
    out.fill(T::try_from_u16(GUARD).unwrap());
    let route = format!("wiener-ns.luma.{}.{}", backend.kind(), routes.join("."));
    let case = fixture(input.host, &label, &descriptor, data, &route);
    checked_case(&label, &case, out.as_mut_slice(), run, |out, ()| {
        let mut expected = input.output(stride, height);
        let classes: Vec<usize> = (0..width * height)
            .map(|i| usize::from(class_grid[(i / width / 4) * cols + (i % width) / 4]))
            .collect();
        let params = WienerNsLumaFilter {
            subclasses: cells.then_some(classes.as_slice()),
            ..params
        };
        let r = WIENER_NS_LUMA_TAP_RADIUS as isize;
        wiener_ns_filter_luma_block(&mut expected[range.clone()], &params, |x, y| {
            rows[(y + r) as usize][(x + r) as usize]
        })
        .unwrap();
        compare(&label, out, &expected);
    });
}

#[derive(Clone, Copy)]
enum ChromaWork {
    Combined,
    Prepare,
    Reuse,
    Pair { share_luma: bool },
    ChromaOnly,
}

struct ChromaCase<'a> {
    name: &'a str,
    width: usize,
    height: usize,
    sub: (u8, u8),
    origin: usize,
    ds: u8,
    work: ChromaWork,
}

impl ChromaCase<'_> {
    fn time<T: ReconSample>(self, input: &Inputs<T>) {
        let Self {
            name,
            width,
            height,
            sub,
            origin,
            ds,
            work,
        } = self;
        let depth = input.depth;
        let label = format!("recon/{name}/{}bit/{width}x{height}", depth.bits());
        if !selected_case(&label) {
            return;
        }
        let operation = if matches!(work, ChromaWork::Pair { .. }) {
            "wiener_ns_chroma_pair_420"
        } else {
            name
        };
        let workload = format!("recon/{operation}/{}bit/{width}x{height}", depth.bits());
        let backend = input.backend();
        let rows: Vec<_> = input.source.chunks_exact(SOURCE_STRIDE).collect();
        let mut coeffs = [1; WIENER_NS_CHROMA_COEFFS];
        if matches!(work, ChromaWork::ChromaOnly) {
            coeffs[WIENER_NS_CHROMA_COEFFS - WIENER_NS_CONFIG_UV.len()..].fill(0);
        }
        let stride = if width == height { width } else { width + 3 };
        let params = WienerNsChromaFilter {
            x: origin,
            y: origin,
            width,
            height,
            output_stride: stride,
            bit_depth: depth,
            coeffs: &coeffs,
            subsampling_x: sub.0,
            subsampling_y: sub.1,
            luma_start_x: 0,
            luma_end_x: SOURCE_STRIDE - 1,
            mi_rows: SOURCE_STRIDE / 4,
            cfl_ds_filter_index: ds,
        };
        let window = params.luma_window();
        let (stages, pixels, v_col) = match work {
            ChromaWork::Combined => (
                "prepare luma and filter one chroma plane",
                width * height,
                0,
            ),
            ChromaWork::Prepare => ("prepare padded luma window", 0, 0),
            ChromaWork::Reuse => (
                "filter two chroma planes with existing luma window",
                2 * width * height,
                7,
            ),
            ChromaWork::Pair { .. } => (
                "prepare luma and filter two chroma planes",
                2 * width * height,
                7,
            ),
            ChromaWork::ChromaOnly => ("filter one chroma plane without luma", width * height, 0),
        };
        let area = if pixels > 0 {
            format!(r#", "pixels_per_call":{pixels}"#)
        } else {
            String::new()
        };
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"operation":"{operation}","bit_depth":{},"storage":"{}","shape":[{width},{height}],"subsampling":[{},{}],"filter_index":{ds},"origin":[{origin},{origin}],"source_stride":{SOURCE_STRIDE},"source_col":0,"v_source_col":{v_col},"luma_clip":[0,{},{}],"output_stride":{stride},"output_offset":1,"initial_sample":{GUARD},"mutable_state":"warm scratch","stages":"{stages}","seed":{SEED},"cache_mode":"hot"{area}}}"#,
            depth.bits(),
            T::TYPE_NAME,
            sub.0,
            sub.1,
            params.luma_end_x,
            params.mi_rows
        );
        let data = input.hash(coeffs.iter().flat_map(|c| c.to_le_bytes()));
        let reach = WIENER_NS_CHROMA_TAP_RADIUS as isize;
        let origin = origin as isize - reach;
        let lx0 = origin << sub.0;
        let ly0 = origin << sub.1;
        let read_luma = |x: isize, y: isize| {
            let x = (x - lx0).clamp(0, SOURCE_STRIDE as isize - 1) as usize;
            let y = (y - ly0).clamp(0, SOURCE_STRIDE as isize - 1) as usize;
            rows[y][x]
        };
        let mut scratch = WienerNsChromaScratch::default();
        let downsample = wiener_ns_chroma_downsample_route(&window);
        if matches!(work, ChromaWork::Prepare) {
            let route = format!("wiener-ns.chroma.prepare.{}.{downsample}", backend.kind());
            let case = fixture(input.host, &label, &descriptor, data, &route);
            wiener_ns_chroma_luma_window_with(backend, &window, &rows, &mut scratch).unwrap();
            if !kernel_timing::verify_case(&label, &case, || {
                let expected = wiener_ns_chroma_luma_window_scalar(&window, read_luma).unwrap();
                let got = wiener_ns_chroma_luma_window_with(backend, &window, &rows, &mut scratch)
                    .unwrap();
                assert_eq!(got, expected, "{label}");
            }) {
                kernel_timing::measure_case(&label, Some(&case), || {
                    black_box(
                        wiener_ns_chroma_luma_window_with(backend, &window, &rows, &mut scratch)
                            .unwrap(),
                    );
                });
            }
            return;
        }
        if params.reads_luma() {
            wiener_ns_chroma_luma_window_with(backend, &window, &rows, &mut scratch).unwrap();
        }
        let count = if matches!(work, ChromaWork::Reuse | ChromaWork::Pair { .. }) {
            2
        } else {
            1
        };
        let range = 1..stride * height + 1;
        let mut output: Vec<_> = (0..count).map(|_| input.output(stride, height)).collect();
        let mut routes = Vec::new();
        for (plane, out) in output.iter_mut().enumerate() {
            wiener_ns_filter_chroma_trace_with(
                backend,
                &mut out[range.clone()],
                &params,
                (rows.as_slice(), plane * v_col),
                &scratch,
                &mut |route| routes.push(route),
            )
            .unwrap();
            out.fill(T::try_from_u16(GUARD).unwrap());
        }
        routes.sort_unstable();
        routes.dedup();
        let stage = match work {
            ChromaWork::Combined => downsample,
            ChromaWork::Reuse => "reuse",
            ChromaWork::Pair { share_luma: true } => "prepare-once",
            ChromaWork::Pair { share_luma: false } => "prepare-each-plane",
            ChromaWork::ChromaOnly => "chroma-only",
            ChromaWork::Prepare => unreachable!(),
        };
        let route = format!(
            "wiener-ns.chroma.{}.{stage}.{}",
            backend.kind(),
            routes.join("."),
        );
        let run = |out: &mut [Vec<T>]| {
            let share = matches!(work, ChromaWork::Pair { share_luma: true });
            if share {
                wiener_ns_chroma_luma_window_with(backend, &window, &rows, &mut scratch).unwrap();
            }
            for (plane, out) in out.iter_mut().enumerate() {
                let chroma = (rows.as_slice(), plane * v_col);
                if share || matches!(work, ChromaWork::Reuse) {
                    wiener_ns_filter_chroma_block_padded_with_luma_ds_into_with(
                        backend,
                        &mut out[range.clone()],
                        &params,
                        chroma,
                        &scratch,
                    )
                } else {
                    wiener_ns_filter_chroma_block_padded_into_with(
                        backend,
                        &mut out[range.clone()],
                        &params,
                        chroma,
                        params.reads_luma().then_some((rows.as_slice(), 0)),
                        &mut scratch,
                    )
                }
                .unwrap();
            }
        };
        let case = fixture(input.host, &workload, &descriptor, data, &route);
        checked_case(&label, &case, output.as_mut_slice(), run, |out, ()| {
            for (plane, out) in out.iter().enumerate() {
                let mut expected = input.output(stride, height);
                wiener_ns_filter_chroma_block(
                    &mut expected[range.clone()],
                    &params,
                    |x, y| {
                        let x = (x - origin).clamp(0, (SOURCE_STRIDE - plane * v_col - 1) as isize)
                            as usize;
                        let y = (y - origin).clamp(0, SOURCE_STRIDE as isize - 1) as usize;
                        rows[y][plane * v_col + x]
                    },
                    read_luma,
                )
                .unwrap();
                compare(&label, out, &expected);
            }
        });
    }
}

pub(super) fn run<T: ReconSample>(host: Host, depth: BitDepth, width: usize) {
    let input = Inputs {
        source: samples::<T>(SOURCE_STRIDE * SOURCE_STRIDE, depth),
        depth,
        host,
    };
    pc_filter(&input, width, width, "");
    pc_classify(&input, width);
    if width == 32 {
        pc_classify(&input, 64);
        for special in ["/fitting", "/one-wide-cell"] {
            pc_filter(&input, 64, 64, special);
        }
        pc_filter(&input, 21, 7, "/tail");
    }
    luma(&input, (width, width), "wiener_ns_luma", false, false);
    luma(&input, (width, width), "wiener_ns_luma_cells", false, true);
    for (name, sub, origin) in [
        ("wiener_ns_chroma", (1, 1), 4),
        ("wiener_ns_chroma_422", (1, 0), 4),
        ("wiener_ns_chroma_444", (0, 0), 4),
        ("wiener_ns_chroma_422_edge", (1, 0), 0),
        ("wiener_ns_chroma_444_edge", (0, 0), 0),
    ] {
        ChromaCase {
            name,
            width,
            height: width,
            sub,
            origin,
            ds: 0,
            work: ChromaWork::Combined,
        }
        .time(&input);
    }
    if width == 16 {
        for width in [4, 7, 8, 13] {
            ChromaCase {
                name: "wiener_ns_chroma_narrow",
                width,
                height: 7,
                sub: (1, 1),
                origin: 4,
                ds: 0,
                work: ChromaWork::Combined,
            }
            .time(&input);
        }
    } else {
        for (name, ds, sub, origin) in [
            ("wiener_ns_chroma_prepare_420_box", 0, (1, 1), 4),
            ("wiener_ns_chroma_prepare_420_vertical", 1, (1, 1), 0),
            ("wiener_ns_chroma_prepare_420_point", 2, (1, 1), 4),
            ("wiener_ns_chroma_prepare_422_point", 0, (1, 0), 4),
            ("wiener_ns_chroma_prepare_444_point", 0, (0, 0), 0),
        ] {
            ChromaCase {
                name,
                width: 21,
                height: 7,
                sub,
                origin,
                ds,
                work: ChromaWork::Prepare,
            }
            .time(&input);
        }
        ChromaCase {
            name: "wiener_ns_chroma_reuse_420",
            width: 21,
            height: 7,
            sub: (1, 1),
            origin: 4,
            ds: 1,
            work: ChromaWork::Reuse,
        }
        .time(&input);
        for (name, share_luma) in [
            ("wiener_ns_chroma_pair_420/separate", false),
            ("wiener_ns_chroma_pair_420/shared", true),
        ] {
            ChromaCase {
                name,
                width: 21,
                height: 7,
                sub: (1, 1),
                origin: 4,
                ds: 1,
                work: ChromaWork::Pair { share_luma },
            }
            .time(&input);
        }
        ChromaCase {
            name: "wiener_ns_chroma_only",
            width: 21,
            height: 7,
            sub: (1, 1),
            origin: 4,
            ds: 0,
            work: ChromaWork::ChromaOnly,
        }
        .time(&input);
        for (w, name, coeff) in [
            (7, "wiener_ns_luma_narrow", false),
            (35, "wiener_ns_luma_tail", false),
            (32, "wiener_ns_luma_coeff_decline", true),
        ] {
            luma(&input, (w, 7), name, coeff, true);
        }
        let flat = Inputs {
            source: vec![T::try_from_u16(73).unwrap(); SOURCE_STRIDE * SOURCE_STRIDE],
            depth,
            host,
        };
        luma(&flat, (33, 7), "wiener_ns_luma_flat", false, false);
        pc_filter(&flat, 33, 7, "/flat");
    }
}
