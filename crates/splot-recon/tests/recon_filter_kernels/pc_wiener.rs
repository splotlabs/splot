// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Public-entry PC-Wiener classification and filtering fixtures in a normal library consumer.

use super::common;
use super::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint, selected_case};
use crate::pc_wiener_oracle::{
    classify_params, scalar_classify_grid, scalar_filter_block, skip_run,
};
use crate::restoration_test_pattern::pattern_plane;
use splot_core::simd::ResolvedBackend;
use splot_recon::{
    BitDepth, CheckedRows, PC_WIENER_CLASSIFY_READ_RADIUS, PC_WIENER_FILTER_TAP_RADIUS,
    PC_WIENER_FULL_CLASSES, PcWienerClassifyScratch, PcWienerFilter, ReconSample,
    pc_wiener_classify_grid_padded_classes_into_with, pc_wiener_filter_block_padded_with,
    pc_wiener_subclass_table,
};

const BLOCK_SIZE: usize = 4;

pub(super) fn run<T: ReconSample + Eq + core::fmt::Debug>(host: ResolvedBackend, depth: BitDepth) {
    const RC: usize = PC_WIENER_CLASSIFY_READ_RADIUS;
    const RF: usize = PC_WIENER_FILTER_TAP_RADIUS;
    let (policy, _) = common::policy_and_backend();
    let backend = host.backend();
    let set = 0;
    let table = pc_wiener_subclass_table(PC_WIENER_FULL_CLASSES, set).unwrap();
    for w in [16usize, 32, 64] {
        let cells = w / BLOCK_SIZE;
        let dim = w + 2 * RC + 4;
        let input = pattern_plane::<T>(dim, dim, depth, 3, 0x517c_c1b7_2722_0a95);
        let rows: Vec<_> = input.chunks_exact(dim).collect();
        let checked = CheckedRows::new_with(backend, &rows, depth).unwrap();
        let sample_bytes = || input.iter().flat_map(|&s| s.to_u16().to_le_bytes());
        let desc = |work: &str, extra: &str| {
            format!(
                r#"{{"version":1,"parity":true,"bit_depth":{},"storage_bits":{},"width":{w},"height":{w},"source_stride":{dim},"timed_work":"{work}"{extra}}}"#,
                depth.bits(),
                8 * size_of::<T>(),
            )
        };
        let fixture = Fixture {
            workload_id: "",
            descriptor: "",
            input_fingerprint: 0,
            requested_policy: policy.as_str(),
            resolved_backend: host.name(),
            implementation: "",
            source: KernelSource::Composite,
            production_dispatch: true,
        };
        let q = 110;
        let params = classify_params(w, w, depth, q);
        let skip_stride = cells + 4;
        let skip: Vec<u8> = (0..skip_stride * skip_stride)
            .map(|i| (i & 1) as u8)
            .collect();
        let origin = -(RC as isize);
        let classify = |(classes, scratch): &mut (Vec<u8>, PcWienerClassifyScratch)| {
            pc_wiener_classify_grid_padded_classes_into_with(
                backend,
                &params,
                cells,
                cells,
                (checked, 0, origin, origin),
                |run| Ok(skip_run(&skip, skip_stride, run)),
                table,
                scratch,
                classes,
            )
            .unwrap();
        };
        let label = format!("recon/pc_wiener_classify/{}bit/{w}x{w}", depth.bits());
        if selected_case(&label) {
            let descriptor = desc(
                "warm-classify",
                &format!(
                    r#","quantizer":{q},"filter_set":{set},"source_origin":[{origin},{origin}],"skip_stride":{skip_stride}"#
                ),
            );
            let mut state = (Vec::new(), PcWienerClassifyScratch::default());
            if std::env::var_os("SPLOT_KERNEL_LIST").is_none() {
                classify(&mut state);
                state.0.clear();
            }
            checked_case(
                &label,
                &Fixture {
                    workload_id: &label,
                    descriptor: &descriptor,
                    input_fingerprint: fingerprint(sample_bytes().chain(skip.iter().copied())),
                    implementation: "pc-wiener.classify",
                    ..fixture
                },
                &mut state,
                classify,
                |(classes, _), ()| {
                    assert_eq!(
                        classes,
                        &scalar_classify_grid(&rows, &params, (cells, cells), &skip, table)
                    );
                },
            );
        }

        let stride = w + 5;
        let col = RC - RF;
        let flt_rows = &rows[col..col + w + 2 * RF];
        let checked = CheckedRows::new_with(backend, flt_rows, depth).unwrap();
        let patterns: &[(&str, u8)] = if w == 64 {
            &[("/fitting", 1), ("/one-wide-cell", 0)]
        } else {
            &[("", 0)]
        };
        for &(name, first) in patterns {
            let classes: Vec<u8> = (0..cells * cells)
                .map(|i| {
                    if i % cells == 0 {
                        first
                    } else {
                        1 + (i % 7) as u8
                    }
                })
                .collect();
            let params = PcWienerFilter {
                width: w,
                height: w,
                output_stride: stride,
                bit_depth: depth,
                filter_set_index: set,
                subclasses: &classes,
            };
            let label = format!("recon/pc_wiener_filter/{}bit/{w}x{w}{name}", depth.bits());
            let descriptor = desc(
                "filter",
                &format!(
                    r#","filter_set":{set},"source_offset":[{col},{col}],"output_stride":{stride},"guard":7,"pixels_per_call":{}"#,
                    w * w
                ),
            );
            let hash = fingerprint(sample_bytes().chain(classes.iter().copied()));
            let guard = T::try_from_u16(7).unwrap();
            checked_case(
                &label,
                &Fixture {
                    workload_id: &label,
                    descriptor: &descriptor,
                    input_fingerprint: hash,
                    implementation: "pc-wiener.filter",
                    ..fixture
                },
                &mut vec![guard; stride * w],
                |out| {
                    pc_wiener_filter_block_padded_with(backend, out, &params, (checked, col))
                        .unwrap();
                },
                |out, ()| {
                    let mut expected = vec![guard; stride * w];
                    scalar_filter_block(&mut expected, &params, flt_rows, col);
                    assert_eq!(out, &expected);
                },
            );
        }
    }
}
