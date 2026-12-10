// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

#[path = "../src/restoration_test_pattern.rs"]
mod restoration_test_pattern;
use restoration_test_pattern::pattern_plane;
use splot_core::simd::{SimdPolicy, resolve_backend};
use splot_recon::{
    BitDepth, CheckedRows, PC_WIENER_FILTER_TAP_RADIUS, PcWienerFilter, ReconSample,
    pc_wiener_filter_block_padded_with,
};
use splot_tables::tables::loop_restoration::PC_WIENER_FILTERS;
use std::fmt::Debug;
use std::hint::black_box;
use std::time::Instant;

const PC_WIENER_PREC_BITS: u32 = 7;
const PC_WIENER_BLOCK_SIZE: usize = 4;
const PC_WIENER_CONFIG: [(isize, isize); 12] = [
    (1, 0),
    (0, 1),
    (2, 0),
    (0, 2),
    (1, 1),
    (-1, 1),
    (2, 1),
    (2, -1),
    (1, 2),
    (1, -2),
    (3, 0),
    (0, 3),
];

fn scalar_filter_block<T: ReconSample>(
    out: &mut [T],
    params: &PcWienerFilter<'_>,
    rows: &[&[T]],
    col_off: usize,
) {
    const R: isize = PC_WIENER_FILTER_TAP_RADIUS as isize;
    let filters = &PC_WIENER_FILTERS[params.filter_set_index];
    let sub_cols = params.width.div_ceil(PC_WIENER_BLOCK_SIZE);
    let max = i32::from(params.bit_depth.max_sample());
    let at = |x: isize, y: isize| -> i32 {
        i32::from(rows[(y + R) as usize][col_off + (x + R) as usize].to_u16())
    };
    for r in 0..params.height {
        for c in 0..params.width {
            let cls = usize::from(params.subclasses[(r / 4) * sub_cols + c / 4]);
            let coeffs = &filters[cls];
            let center = at(c as isize, r as isize);
            let mut sum = (center << PC_WIENER_PREC_BITS) + center * coeffs[12];
            for (&(dy, dx), &coeff) in PC_WIENER_CONFIG.iter().zip(coeffs) {
                sum += (at(c as isize + dx, r as isize + dy)
                    + at(c as isize - dx, r as isize - dy))
                    * coeff;
            }
            let sample = ((sum + (1 << (PC_WIENER_PREC_BITS - 1))) >> PC_WIENER_PREC_BITS)
                .clamp(0, max) as u16;
            out[r * params.output_stride + c] = T::try_from_u16(sample).unwrap();
        }
    }
}

// Run this probe with the requested depth and a positive call count.
fn main() {
    let mut args = std::env::args().skip(1);
    let depth = args.next().expect("Specify the bit depth");
    let calls: u32 = args
        .next()
        .expect("Specify the call count")
        .parse()
        .unwrap();
    assert!(calls > 0);
    assert!(args.next().is_none());
    match depth.as_str() {
        "8" => probe::<u8>(BitDepth::Eight, 0, calls),
        "10" => probe::<u16>(BitDepth::Ten, 1, calls),
        _ => panic!("Specify a bit depth of 8 or 10"),
    }
}

#[inline(never)]
fn probe<T: ReconSample + Eq + Debug>(depth: BitDepth, first: u8, calls: u32) {
    const W: usize = 64;
    const STRIDE: usize = W + 5;
    const COL: usize = 2;
    const CELLS: usize = W / PC_WIENER_BLOCK_SIZE;
    const DIM: usize = 78;
    let backend = resolve_backend(SimdPolicy::Avx2).unwrap().backend();
    let input = pattern_plane::<T>(DIM, DIM, depth, 3, 0x517c_c1b7_2722_0a95);
    let rows: Vec<_> = input.chunks_exact(DIM).collect();
    let rows = &rows[COL..COL + W + 2 * PC_WIENER_FILTER_TAP_RADIUS];
    let checked = CheckedRows::new_with(backend, rows, depth).unwrap();
    let classes: Vec<u8> = (0..CELLS * CELLS)
        .map(|i| {
            if i % CELLS == 0 {
                first
            } else {
                1 + (i % 7) as u8
            }
        })
        .collect();
    let params = PcWienerFilter {
        width: W,
        height: W,
        output_stride: STRIDE,
        bit_depth: depth,
        filter_set_index: 0,
        subclasses: &classes,
    };
    let guard = T::try_from_u16(7).unwrap();
    let mut output = vec![guard; STRIDE * W];
    let mut expected = output.clone();
    scalar_filter_block(&mut expected, &params, rows, COL);
    let run = |out: &mut Vec<T>| {
        pc_wiener_filter_block_padded_with(backend, out, &params, (checked, COL)).unwrap();
    };
    run(&mut output);
    assert_eq!(output, expected);
    let start = Instant::now();
    for _ in 0..calls {
        run(black_box(&mut output));
    }
    let elapsed = start.elapsed().as_nanos();
    assert_eq!(output, expected);
    let hash = input
        .iter()
        .flat_map(|sample| sample.to_u16().to_le_bytes())
        .chain(classes)
        .fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
        });
    println!(
        r#"{{"depth":{},"calls":{calls},"elapsed_ns":{elapsed},"input_fingerprint":"fnv1a64:{hash:016x}"}}"#,
        depth.bits()
    );
}
