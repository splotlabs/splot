// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::hint::black_box;
use std::num::NonZeroUsize;

use super::{fixture, kernel_timing};
use kernel_timing::{checked_case, fingerprint, selected_case};
use splot_core::simd::{ResolvedBackend, SimdPolicy};
use splot_core::tables::conversion::{Q_FIRST, Q_THRESH_MULTS, W_MULT};
use splot_recon::{
    BitDepth, DeblockEdge, DeblockFilterChoice, DeblockSampleFilter, ReconSample,
    deblock_filter_choice_strided, deblock_horizontal_edges_with, deblock_sample_filter_strided_4,
    deblock_vertical_edge_band_with, deblock_vertical_edges_with,
};

const SIDE: usize = 32;
const LINES: usize = 4;

fn reference_edge(
    samples: &mut [u16],
    boundary: usize,
    across: usize,
    along: usize,
    edge: DeblockEdge,
    depth: BitDepth,
) {
    if edge.is_none() {
        return;
    }
    let across = NonZeroUsize::new(across).unwrap();
    let last = boundary + (LINES - 1) * along;
    let q_thr = i32::from(edge.q_thr());
    let width = deblock_filter_choice_strided(
        samples,
        last,
        across,
        &DeblockFilterChoice {
            boundary,
            q_thr,
            side_thr: i32::from(edge.side()),
            max_width_neg: edge.max_width_neg(),
            max_width_pos: edge.max_width_pos(),
            q_first: Q_FIRST,
        },
    )
    .unwrap();
    if width == 0 {
        return;
    }
    let neg = width.min(edge.max_width_neg());
    let pos = width.min(edge.max_width_pos());
    deblock_sample_filter_strided_4(
        samples,
        across,
        NonZeroUsize::new(along).unwrap(),
        &DeblockSampleFilter {
            boundary,
            q_thr,
            max_width_neg: neg,
            max_width_pos: pos,
            q_thresh_mult: Q_THRESH_MULTS[neg.max(pos) - 1],
            w_mult_neg: W_MULT[neg - 1],
            w_mult_pos: W_MULT[pos - 1],
            prev_lossless: edge.prev_lossless(),
            curr_lossless: edge.curr_lossless(),
            bit_depth: depth,
        },
    )
    .unwrap();
}

fn edge_bytes(edge: DeblockEdge) -> impl Iterator<Item = u8> {
    edge.q_thr()
        .to_le_bytes()
        .into_iter()
        .chain(edge.side().to_le_bytes())
        .chain([
            edge.max_width_neg() as u8,
            edge.max_width_pos() as u8,
            u8::from(edge.prev_lossless()),
            u8::from(edge.curr_lossless()),
        ])
}

struct Case<'a> {
    label: &'a str,
    edges: &'a [DeblockEdge],
    live: &'a [bool],
}

impl Case<'_> {
    fn time<T: ReconSample>(
        &self,
        host: (SimdPolicy, ResolvedBackend),
        depth: BitDepth,
        initial: &[T],
    ) {
        let Case { label, edges, live } = *self;
        if !selected_case(label) {
            return;
        }
        let vertical = !live.is_empty();
        let columns = live.len().max(1);
        let segments = edges.len() / columns;
        let before = if vertical { 8 } else { 8 * SIDE };
        let axis = if vertical { "vertical" } else { "horizontal" };
        let active = edges.iter().any(|edge| !edge.is_none());
        let reset = if active {
            "copy full initial plane"
        } else {
            "unchanged plane"
        };
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"operation":"deblock-edge-run","axis":"{axis}","bit_depth":{},"storage":"{}","shape":[{SIDE},{SIDE}],"stride_samples":{SIDE},"first_sample":{before},"segments":{segments},"edge_stride":{columns},"live_columns":{live:?},"mutable_state":"{reset}","pattern":"stepped ramp","cache_mode":"hot"}}"#,
            depth.bits(),
            T::TYPE_NAME,
        );
        let digest = fingerprint(
            initial
                .iter()
                .flat_map(|sample| sample.to_u16().to_le_bytes())
                .chain(edges.iter().copied().flat_map(edge_bytes))
                .chain(live.iter().copied().map(u8::from)),
        );
        let backend = host.1.backend();
        #[cfg(target_arch = "x86_64")]
        let specialized =
            backend.avx2_token().is_some() && (!vertical || T::u8_slice(initial).is_some());
        #[cfg(not(target_arch = "x86_64"))]
        let specialized = false;
        let route = if !active {
            "deblock.disabled".to_string()
        } else if specialized {
            format!("deblock.avx2.{axis}.{}", T::TYPE_NAME)
        } else {
            format!(
                "deblock.fearless.{}.{axis}.{}",
                backend.kind(),
                T::TYPE_NAME
            )
        };
        let contract = fixture(host, label, &descriptor, digest, &route);
        let mut output = initial.to_vec();
        let run = |plane: &mut [T]| {
            if active {
                plane.copy_from_slice(black_box(initial));
            }
            let edges = black_box(edges);
            if columns > 1 {
                deblock_vertical_edge_band_with(
                    backend,
                    plane,
                    SIDE,
                    before,
                    edges,
                    (segments, columns),
                    live,
                    depth,
                )
            } else if vertical {
                deblock_vertical_edges_with(backend, plane, SIDE, before, edges, depth)
            } else {
                deblock_horizontal_edges_with(backend, plane, SIDE, before, edges, depth)
            }
            .unwrap();
        };
        checked_case(
            label,
            &contract,
            output.as_mut_slice(),
            run,
            |output, ()| {
                let mut expected: Vec<_> = initial.iter().map(|sample| sample.to_u16()).collect();
                for row in 0..segments {
                    for col in 0..columns {
                        if vertical && !live[col] {
                            continue;
                        }
                        let (at, across, along) = if vertical {
                            (before + LINES * (row * SIDE + col), 1, SIDE)
                        } else {
                            (before + LINES * row, SIDE, 1)
                        };
                        reference_edge(
                            &mut expected,
                            at,
                            across,
                            along,
                            edges[row * columns + col],
                            depth,
                        );
                    }
                }
                if active {
                    assert!(
                        expected
                            .iter()
                            .zip(initial)
                            .any(|(&want, &pre)| want != pre.to_u16()),
                        "{label} must change samples"
                    );
                }
                for (index, (&got, want)) in output.iter().zip(expected).enumerate() {
                    assert_eq!(got.to_u16(), want, "{label}, sample {index}");
                }
            },
        );
    }
}

pub(super) fn run<T: ReconSample>(host: (SimdPolicy, ResolvedBackend), depth: BitDepth) {
    let edges = [DeblockEdge::new(192, 24, 8, 8, false, false).unwrap(); 8];
    let varied = [
        (1, 1),
        (2, 3),
        (3, 3),
        (1, 3),
        (3, 4),
        (4, 6),
        (6, 8),
        (8, 8),
    ]
    .map(|(neg, pos)| DeblockEdge::new(192, 24, neg, pos, false, false).unwrap());
    let lossless: [DeblockEdge; 8] =
        core::array::from_fn(|i| DeblockEdge::new(192, 24, 8, 8, i % 2 == 0, i % 2 == 1).unwrap());
    let initial: Vec<T> = (0..SIDE * SIDE)
        .map(|i| {
            let x = i % SIDE;
            let y = i / SIDE;
            let value = 64 + x / 8 + y / 8 + 4 * usize::from(x >= 8) + 4 * usize::from(y >= 8);
            T::try_from_u16((value as u16) << (depth.bits() - 8)).unwrap()
        })
        .collect();
    for (axis, live) in [("horizontal", &[][..]), ("vertical", &[true][..])] {
        for (name, edges) in [
            ("restore", &edges),
            ("disabled", &[DeblockEdge::NONE; 8]),
            ("mixed_restore", &varied),
            ("lossless_restore", &lossless),
        ] {
            let label = format!("recon/deblock_{axis}_{name}/32/{}bit", depth.bits());
            Case {
                label: &label,
                edges,
                live,
            }
            .time(host, depth, &initial);
        }
    }
    let label = format!(
        "recon/deblock_horizontal_tail_restore/28/{}bit",
        depth.bits()
    );
    Case {
        label: &label,
        edges: &varied[..7],
        live: &[],
    }
    .time(host, depth, &initial);
    let label = format!(
        "recon/deblock_vertical_band_live_gap/32/{}bit",
        depth.bits()
    );
    let band: [DeblockEdge; 24] = core::array::from_fn(|i| match i % 3 {
        0 => edges[i / 3],
        1 => varied[i / 3],
        _ => lossless[i / 3],
    });
    Case {
        label: &label,
        edges: &band,
        live: &[true, false, true],
    }
    .time(host, depth, &initial);
    let label = format!("recon/deblock_reset/32x32/{}bit", depth.bits());
    if selected_case(&label) {
        let descriptor = format!(
            r#"{{"version":1,"parity":true,"operation":"deblock-reset","bit_depth":{},"storage":"{}","shape":[{SIDE},{SIDE}],"stride_samples":{SIDE},"mutable_state":"copy full initial plane","pattern":"stepped ramp","cache_mode":"hot"}}"#,
            depth.bits(),
            T::TYPE_NAME,
        );
        let digest = fingerprint(
            initial
                .iter()
                .flat_map(|sample| sample.to_u16().to_le_bytes()),
        );
        let contract = fixture(host, &label, &descriptor, digest, "copy-only");
        let mut output = vec![T::default(); initial.len()];
        checked_case(
            &label,
            &contract,
            output.as_mut_slice(),
            |output| output.copy_from_slice(black_box(&initial)),
            |output, ()| {
                for (index, (&got, &want)) in output.iter().zip(&initial).enumerate() {
                    assert_eq!(got.to_u16(), want.to_u16(), "{label}, sample {index}");
                }
            },
        );
    }
}
