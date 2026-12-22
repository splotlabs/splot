// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use crate::{
    BitDepth, InverseTransform2d, InverseTransform2dDim, ReconError, Result, inverse_transform_1d,
    math::round2_i32,
};
const MAX_DIM: usize = 32;

#[expect(
    clippy::many_single_char_names,
    reason = "the variables of AV2 § 7.15.2.2"
)]
#[must_use]
pub(crate) fn inverse_walsh_hadamard(src: [i32; 4], shift: u8) -> [i32; 4] {
    let shift = u32::from(shift).min(i32::BITS - 1);
    let bound = 1 << 17;
    let mut a = src[0].clamp(-bound, bound - 1) >> shift;
    let mut c = src[1].clamp(-bound, bound - 1) >> shift;
    let mut d = src[2].clamp(-bound, bound - 1) >> shift;
    let mut b = src[3].clamp(-bound, bound - 1) >> shift;
    a += c;
    d -= b;
    let e = (a - d) >> 1;
    b = e - b;
    c = e - c;
    a -= b;
    d += c;
    [a, b, c, d]
}

pub(crate) fn inverse_identity_transform(
    src: &[i32],
    scale: i32,
    shift: u8,
    col_tx: bool,
    bit_depth: BitDepth,
    out: &mut [i32],
) -> Result<()> {
    if out.len() != src.len() {
        return Err(ReconError::BufferLengthMismatch {
            expected: 0,
            actual: 0,
        });
    }
    let input_bound = 1 << (7 + bit_depth.bits());
    let bound = if col_tx {
        1 << bit_depth.bits()
    } else {
        input_bound
    };
    let (lo, hi) = (-bound, bound - 1);
    let scale = scale.clamp(0, 362);
    for (slot, &coeff) in out.iter_mut().zip(src) {
        let scaled = coeff.clamp(-input_bound, input_bound - 1) * scale;
        *slot = round2_i32(scaled, u32::from(shift)).clamp(lo, hi);
    }
    Ok(())
}

fn pass(params: &InverseTransform2d, src: &[i32], out: &mut [i32], column: bool) {
    if params.lossless {
        let values = inverse_walsh_hadamard(src.try_into().unwrap(), if column { 0 } else { 3 });
        out.copy_from_slice(&values); // splot-copy-ok: test oracle output row
        return;
    }
    let (dim, shift) = if column {
        (params.col_type, params.col_shift)
    } else {
        (params.row_type, params.row_shift)
    };
    match dim {
        InverseTransform2dDim::Identity => {
            let scale = [128, 181, 256, 362][src.len().ilog2() as usize - 2];
            inverse_identity_transform(src, scale, shift, column, params.bit_depth, out).unwrap();
        }
        InverseTransform2dDim::Kernel(kind) => {
            inverse_transform_1d(src, kind, shift, column, params.bit_depth, out).unwrap();
        }
    }
}

pub(crate) fn round2_2896(x: i32) -> i32 {
    ((i64::from(x) * 2896 + (1 << 11)) >> 12) as i32
}

pub(crate) fn reference_transform_2d(
    params: &InverseTransform2d,
    coefs: &[i32],
    residual: &mut [i32],
) {
    let (w, h) = (
        1usize << params.log2_width.min(5),
        1usize << params.log2_height.min(5),
    );
    assert!(coefs.len() <= w * h);
    assert_eq!(residual.len(), w * h);
    let rescale = params.log2_width.abs_diff(params.log2_height) % 2 == 1;
    let mut intermediate = vec![0; w * h];
    let (mut input, mut out) = ([0; MAX_DIM], [0; MAX_DIM]);
    for (row, dst) in coefs.chunks(w).zip(intermediate.chunks_exact_mut(w)) {
        input[..w].fill(0);
        for (slot, &value) in input.iter_mut().zip(row) {
            *slot = if rescale { round2_2896(value) } else { value };
        }
        pass(params, &input[..w], dst, false);
    }
    for x in 0..w {
        for (slot, row) in input.iter_mut().zip(intermediate.chunks_exact(w)) {
            *slot = row[x];
        }
        pass(params, &input[..h], &mut out[..h], true);
        for (row, &value) in residual.chunks_exact_mut(w).zip(&out) {
            row[x] = value;
        }
    }
}

pub(crate) fn add_samples<T: Copy + Into<i32>>(
    dst: &mut [u16],
    (offset, width, stride): (usize, usize, usize),
    max: u16,
    residual: &[T],
) {
    for (i, &sample) in residual.iter().enumerate() {
        let pos = offset + i / width * stride + i % width;
        dst[pos] = (i32::from(dst[pos]) + sample.into()).clamp(0, i32::from(max)) as u16;
    }
}
