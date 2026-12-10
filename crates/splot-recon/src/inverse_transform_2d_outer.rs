// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.15.4 2D inverse transform process (outer orchestration).

use fearless_simd::{Simd, SimdBase as _, SimdInt, i32x4, i32x8};
use splot_core::simd::SimdBackend;

#[cfg(test)]
use crate::inverse_transform_2d::inverse_transform_2d;
use crate::inverse_transform_2d::{
    InverseTransform2d, InverseTransform2dDim, inverse_transform_2d_observed,
};
use crate::transform_params::{TransformPass, get_transform_1d_type, transform_shift};
use crate::{BitDepth, ReconError, Result};

const MAX_ADJ_DIM: usize = 32;

const MIN_LOG2_DIM: u32 = 2;

const MAX_LOG2_DIM: u32 = 6;

const MAX_ADJ_LOG2_DIM: u32 = 5;

const IDTX_TX_TYPE: usize = 9;

/// AV2 § 7.15.4 DPCM cumulative-sum direction.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DpcmDirection {
    /// `V_PRED`: cumulative sum down each column (`Residuali += Residuali-1`).
    Vertical,
    /// Any other DPCM mode: cumulative sum across each row (`Residuali += Residuali`).
    Horizontal,
}

/// Caller-resolved parameters for the AV2 § 7.15.4 outer 2D inverse transform.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InverseTransform2dOuter {
    /// Original (unadjusted) transform width base-2 logarithm (`log2W`), 2..=6.
    pub log2_width: u32,
    /// Original (unadjusted) transform height base-2 logarithm (`log2H`), 2..=6.
    pub log2_height: u32,
    /// Whether the block is lossless.
    pub lossless: bool,
    /// Whether `PlaneTxType` is `IDTX` (selects the lossless bit-shift shortcut).
    pub plane_tx_type_is_idtx: bool,
    /// Row (first pass) transform selection when not lossless.
    pub row_type: InverseTransform2dDim,
    /// Column (second pass) transform selection when not lossless.
    pub col_type: InverseTransform2dDim,
    /// Row-pass down-shift (`rowShift`).
    pub row_shift: u8,
    /// Column-pass down-shift (`colShift`).
    pub col_shift: u8,
    /// Active decoded bit depth.
    pub bit_depth: BitDepth,
    /// DPCM cumulative-sum direction, or `None` when `useDpcm` is 0.
    pub dpcm: Option<DpcmDirection>,
}

impl InverseTransform2dOuter {
    /// Resolves the AV2 § 7.15.4 outer parameters from a single transform-block fact set, so the per-pass transform selections, the per-pass shifts, the `PlaneTxType == IDTX` flag, and the stored log2 dimensions are mutually consistent by construction (`docs/spec/av2/1.0.0/07-decoding-process.md#s-7-15-4`).
    /// # Errors
    /// Returns an error on invalid parameters, geometry, or storage.
    pub const fn resolve(
        plane_tx_type: usize,
        log2_width: u32,
        log2_height: u32,
        use_ddt: bool,
        lossless: bool,
        bit_depth: BitDepth,
        dpcm: Option<DpcmDirection>,
    ) -> Result<Self> {
        let (row_shift, col_shift) = match transform_shift(log2_width, log2_height) {
            Ok(shifts) => shifts,
            Err(error) => return Err(error),
        };
        let adj_w = 1usize
            << if log2_width < MAX_ADJ_LOG2_DIM {
                log2_width
            } else {
                MAX_ADJ_LOG2_DIM
            };
        let adj_h = 1usize
            << if log2_height < MAX_ADJ_LOG2_DIM {
                log2_height
            } else {
                MAX_ADJ_LOG2_DIM
            };
        let row_type =
            match get_transform_1d_type(plane_tx_type, TransformPass::Row, adj_w, use_ddt) {
                Ok(kind) => kind,
                Err(error) => return Err(error),
            };
        let col_type =
            match get_transform_1d_type(plane_tx_type, TransformPass::Col, adj_h, use_ddt) {
                Ok(kind) => kind,
                Err(error) => return Err(error),
            };
        Ok(Self {
            log2_width,
            log2_height,
            lossless,
            plane_tx_type_is_idtx: plane_tx_type == IDTX_TX_TYPE,
            row_type,
            col_type,
            row_shift,
            col_shift,
            bit_depth,
            dpcm,
        })
    }
}

#[cfg(test)]
const _RESOLVE_CONST_EVAL_CHECK: () = assert!(matches!(
    InverseTransform2dOuter::resolve(0, 2, 2, false, false, BitDepth::Eight, None),
    Ok(InverseTransform2dOuter {
        row_shift: 7,
        col_shift: 10,
        plane_tx_type_is_idtx: false,
        row_type: InverseTransform2dDim::Kernel(_),
        col_type: InverseTransform2dDim::Kernel(_),
        ..
    })
));

#[cfg(test)]
pub(crate) fn inverse_transform_2d_outer(
    params: &InverseTransform2dOuter,
    dequant: &[i32],
    residual: &mut [i32],
) -> Result<()> {
    inverse_transform_2d_outer_with(crate::test_backend(), params, dequant, residual)
}

/// Applies the AV2 § 7.15.4 outer 2D inverse transform using `backend`.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
#[inline]
pub fn inverse_transform_2d_outer_with(
    backend: SimdBackend,
    params: &InverseTransform2dOuter,
    dequant: &[i32],
    residual: &mut [i32],
) -> Result<()> {
    inverse_transform_2d_outer_with_scratch_and_backend(
        backend,
        params,
        dequant,
        residual,
        &mut [0i32; MAX_ADJ_DIM * MAX_ADJ_DIM],
    )
}

/// `inverse_transform_2d_outer_with` with a caller-supplied 32x32 matrix-transform scratch block, whose contents need not be initialised.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
#[inline(never)]
pub fn inverse_transform_2d_outer_with_scratch_and_backend(
    backend: SimdBackend,
    params: &InverseTransform2dOuter,
    dequant: &[i32],
    residual: &mut [i32],
    transform_scratch: &mut [i32; MAX_ADJ_DIM * MAX_ADJ_DIM],
) -> Result<()> {
    outer_observed(
        backend,
        params,
        dequant,
        residual,
        transform_scratch,
        |_| {},
    )
}

#[cfg(feature = "test-oracle")]
#[doc(hidden)]
/// Applies the outer transform and reports the route selected by the real dispatch.
///
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
pub fn inverse_transform_2d_outer_route(
    backend: SimdBackend,
    params: &InverseTransform2dOuter,
    dequant: &[i32],
    residual: &mut [i32],
    transform_scratch: &mut [i32; MAX_ADJ_DIM * MAX_ADJ_DIM],
) -> Result<&'static str> {
    let mut route = "unknown";
    outer_observed(
        backend,
        params,
        dequant,
        residual,
        transform_scratch,
        |id| route = id,
    )?;
    Ok(route)
}

#[inline]
fn outer_observed(
    backend: SimdBackend,
    params: &InverseTransform2dOuter,
    dequant: &[i32],
    residual: &mut [i32],
    transform_scratch: &mut [i32; MAX_ADJ_DIM * MAX_ADJ_DIM],
    observe: impl FnMut(&'static str),
) -> Result<()> {
    let (adj_w, adj_h, orig_w, orig_h) = transform_dimensions(params)?;
    let adj_pels = adj_w * adj_h;
    let orig_pels = orig_w * orig_h;
    if dequant.len() > adj_pels
        || !dequant.len().is_multiple_of(adj_w)
        || residual.len() != orig_pels
    {
        return Err(ReconError::BufferLengthMismatch {
            expected: 0,
            actual: 0,
        });
    }

    if orig_pels == adj_pels {
        return inverse_transform_2d_outer_adjusted_inner(
            backend,
            params,
            dequant,
            residual,
            transform_scratch,
            (adj_w, adj_h),
            observe,
        );
    }

    let mut adjusted = [0i32; MAX_ADJ_DIM * MAX_ADJ_DIM];
    let adj = &mut adjusted[..adj_pels];
    inverse_transform_2d_outer_adjusted_inner(
        backend,
        params,
        dequant,
        adj,
        transform_scratch,
        (adj_w, adj_h),
        observe,
    )?;

    let h_shift = (orig_h / adj_h).trailing_zeros();
    if orig_w == adj_w {
        for (oi, dst) in residual.chunks_exact_mut(orig_w).enumerate() {
            let src = &adj[(oi >> h_shift) * adj_w..][..adj_w];
            dst.copy_from_slice(src); // splot-copy-ok: § 7.15.4 sample duplication row
        }
    } else {
        splot_core::with_simd!(backend, simd => {
            for (oi, dst) in residual.chunks_exact_mut(orig_w).enumerate() {
                let src = &adj[(oi >> h_shift) * adj_w..][..adj_w];
                duplicate_columns_lanes(simd, src, dst);
            }
        });
    }
    Ok(())
}

/// Applies AV2 § 7.15.4 through the adjusted-size residual using `backend`, before the final sample-duplication expansion for a 64-sample transform side.
/// # Errors
/// Returns an error on invalid parameters, geometry, or storage.
#[inline]
pub fn inverse_transform_2d_outer_adjusted_with(
    backend: SimdBackend,
    params: &InverseTransform2dOuter,
    dequant: &[i32],
    residual: &mut [i32],
    transform_scratch: &mut [i32; 32 * 32],
) -> Result<()> {
    let (adj_w, adj_h, _, _) = transform_dimensions(params)?;
    let adj_pels = adj_w * adj_h;
    if dequant.len() > adj_pels
        || !dequant.len().is_multiple_of(adj_w)
        || residual.len() != adj_pels
    {
        return Err(ReconError::BufferLengthMismatch {
            expected: 0,
            actual: 0,
        });
    }
    inverse_transform_2d_outer_adjusted_inner(
        backend,
        params,
        dequant,
        residual,
        transform_scratch,
        (adj_w, adj_h),
        |_| {},
    )
}

fn inverse_transform_2d_outer_adjusted_inner(
    backend: SimdBackend,
    params: &InverseTransform2dOuter,
    dequant: &[i32],
    residual: &mut [i32],
    transform_scratch: &mut [i32; MAX_ADJ_DIM * MAX_ADJ_DIM],
    (adj_w, adj_h): (usize, usize),
    mut observe: impl FnMut(&'static str),
) -> Result<()> {
    let (log2_w, log2_h) = (params.log2_width, params.log2_height);
    let adj_pels = adj_w * adj_h;

    if params.lossless && params.plane_tx_type_is_idtx {
        let shift = u32::from(adj_pels > 256) + u32::from(adj_pels > 1024);
        let down = 3 - shift;
        splot_core::with_simd!(backend, simd => {
            idtx_lanes(simd, dequant, residual, adj_w, down, params.dpcm);
        });
        observe(match params.dpcm {
            Some(DpcmDirection::Horizontal) => "shared-idtx-dpcm-h",
            Some(DpcmDirection::Vertical) => "shared-idtx-dpcm-v",
            None => "shared-idtx-shift",
        });
        return Ok(());
    }

    let inner = InverseTransform2d {
        log2_width: log2_w,
        log2_height: log2_h,
        lossless: params.lossless,
        row_type: params.row_type,
        col_type: params.col_type,
        row_shift: params.row_shift,
        col_shift: params.col_shift,
        bit_depth: params.bit_depth,
    };
    inverse_transform_2d_observed(
        backend,
        &inner,
        dequant,
        residual,
        transform_scratch,
        observe,
    )?;

    if let Some(direction) = params.dpcm {
        splot_core::with_simd!(backend, simd => {
            apply_dpcm_lanes(simd, residual, adj_w, adj_h, direction);
        });
    }
    Ok(())
}

#[inline]
fn transform_dimensions(params: &InverseTransform2dOuter) -> Result<(usize, usize, usize, usize)> {
    let (log2_w, log2_h) = (params.log2_width, params.log2_height);
    if !(MIN_LOG2_DIM..=MAX_LOG2_DIM).contains(&log2_w)
        || !(MIN_LOG2_DIM..=MAX_LOG2_DIM).contains(&log2_h)
        || (params.lossless
            && !params.plane_tx_type_is_idtx
            && (log2_w != MIN_LOG2_DIM || log2_h != MIN_LOG2_DIM))
    {
        return Err(ReconError::InvalidParameter {
            context: "InvalidInverseTransform2dShape",
        });
    }
    Ok((
        1usize << log2_w.min(MAX_ADJ_LOG2_DIM),
        1usize << log2_h.min(MAX_ADJ_LOG2_DIM),
        1usize << log2_w,
        1usize << log2_h,
    ))
}

#[inline]
fn idtx_shift_lanes<S: Simd>(simd: S, dequant: &[i32], coded: &mut [i32], down: u32) {
    let (out, _) = coded.as_chunks_mut::<4>();
    for (out, &coeff) in out.iter_mut().zip(dequant.as_chunks::<4>().0) {
        *out = (i32x4::load_array(simd, coeff) >> down).into();
    }
}

#[inline]
fn idtx_lanes<S: Simd>(
    simd: S,
    dequant: &[i32],
    residual: &mut [i32],
    width: usize,
    down: u32,
    direction: Option<DpcmDirection>,
) {
    if let Some(direction) = direction {
        match width {
            4 => idtx_dpcm::<_, i32x4<_>, 4>(simd, dequant, residual, down, direction),
            8 => idtx_dpcm::<_, i32x8<_>, 8>(simd, dequant, residual, down, direction),
            16 => idtx_dpcm::<_, i32x8<_>, 16>(simd, dequant, residual, down, direction),
            _ => idtx_dpcm::<_, i32x8<_>, 32>(simd, dequant, residual, down, direction),
        }
    } else {
        let (coded, zero) = residual.split_at_mut(dequant.len());
        idtx_shift_lanes(simd, dequant, coded, down);
        zero.fill(0);
    }
}

#[inline]
fn idtx_dpcm<S: Simd, V: SimdInt<S, Element = i32>, const W: usize>(
    simd: S,
    coded: &[i32],
    dst: &mut [i32],
    down: u32,
    direction: DpcmDirection,
) {
    if direction == DpcmDirection::Vertical {
        idtx_vertical::<_, V, W>(simd, coded, dst, down);
        return;
    }
    let (active, rest) = dst.split_at_mut(coded.len());
    for (src, dst) in coded
        .as_chunks::<W>()
        .0
        .iter()
        .zip(active.as_chunks_mut::<W>().0)
    {
        let mut carry = i32x4::splat(simd, 0);
        for (&coeff, out) in src
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst.as_chunks_mut::<4>().0)
        {
            let group = i32x4::load_array(simd, coeff) >> down;
            *out = horizontal_sum(simd, group, &mut carry).into();
        }
    }
    rest.fill(0);
}

#[inline]
fn idtx_vertical<S: Simd, V: SimdInt<S, Element = i32>, const W: usize>(
    simd: S,
    coded: &[i32],
    dst: &mut [i32],
    down: u32,
) {
    let (active, rest) = dst.split_at_mut(coded.len());
    for x in (0..W).step_by(V::LEN) {
        let mut sum = V::splat(simd, 0);
        for (src, dst) in coded
            .as_chunks::<W>()
            .0
            .iter()
            .zip(active.as_chunks_mut::<W>().0)
        {
            sum += V::from_slice(simd, &src[x..x + V::LEN]) >> down;
            sum.store_slice(&mut dst[x..x + V::LEN]);
        }
        for dst in rest.as_chunks_mut::<W>().0 {
            sum.store_slice(&mut dst[x..x + V::LEN]);
        }
    }
}

#[inline]
fn apply_dpcm_lanes<S: Simd>(
    simd: S,
    res: &mut [i32],
    w: usize,
    h: usize,
    direction: DpcmDirection,
) {
    let zero = i32x4::splat(simd, 0);
    let rows = res.chunks_exact_mut(w).take(h);
    let mut above = None::<&mut [i32]>;
    for row in rows {
        let groups = row.as_chunks_mut::<4>().0;
        match direction {
            DpcmDirection::Vertical => {
                if let Some(above) = &above {
                    for (group, up) in groups.iter_mut().zip(above.as_chunks::<4>().0) {
                        *group =
                            (i32x4::load_array(simd, *group) + i32x4::load_array(simd, *up)).into();
                    }
                }
            }
            DpcmDirection::Horizontal => {
                let mut carry = zero;
                for group in groups {
                    let v = i32x4::load_array(simd, *group);
                    *group = horizontal_sum(simd, v, &mut carry).into();
                }
            }
        }
        above = Some(row);
    }
}

#[inline]
fn horizontal_sum<S: Simd>(simd: S, v: i32x4<S>, carry: &mut i32x4<S>) -> i32x4<S> {
    let zero = i32x4::splat(simd, 0);
    let v = v + simd.slide_i32x4::<3>(zero, v);
    let v = v + simd.slide_i32x4::<2>(zero, v) + *carry;
    *carry = i32x4::splat(simd, v.as_array()[3]);
    v
}

#[inline]
pub(crate) fn duplicate_columns_lanes<S: Simd>(simd: S, src: &[i32], dst: &mut [i32]) {
    let dst = dst.as_chunks_mut::<8>().0;
    for (pair, &src) in dst.iter_mut().zip(src.as_chunks::<4>().0) {
        let v = i32x4::load_array(simd, src);
        let low: [i32; 4] = simd.zip_low_i32x4(v, v).into();
        let high: [i32; 4] = simd.zip_high_i32x4(v, v).into();
        let (first, second) = pair.split_at_mut(4);
        first.copy_from_slice(&low); // splot-copy-ok: one duplicated lane group
        second.copy_from_slice(&high); // splot-copy-ok: one duplicated lane group
    }
}

#[inline]
#[cfg(test)]
pub(crate) fn duplicate_columns_with(backend: SimdBackend, src: &[i32], dst: &mut [i32]) {
    splot_core::with_simd!(backend, simd => duplicate_columns_lanes(simd, src, dst));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inverse_transform::InverseTransform1dType;

    fn dct() -> InverseTransform2dDim {
        InverseTransform2dDim::Kernel(InverseTransform1dType::Dct)
    }

    #[expect(clippy::too_many_arguments)]
    fn mk(
        log2_width: u32,
        log2_height: u32,
        lossless: bool,
        plane_tx_type_is_idtx: bool,
        row_type: InverseTransform2dDim,
        col_type: InverseTransform2dDim,
        row_shift: u8,
        col_shift: u8,
        dpcm: Option<DpcmDirection>,
    ) -> InverseTransform2dOuter {
        InverseTransform2dOuter {
            log2_width,
            log2_height,
            lossless,
            plane_tx_type_is_idtx,
            row_type,
            col_type,
            row_shift,
            col_shift,
            bit_depth: BitDepth::Eight,
            dpcm,
        }
    }

    #[test]
    fn outer_core_lossless_dpcm_and_duplication_match_oracle() {
        let mut dq16 = [0i32; 16];
        (dq16[0], dq16[5]) = (128, 20);
        let (mut got16, mut exp16) = ([0; 16], [0; 16]);
        inverse_transform_2d_outer(
            &mk(2, 2, false, false, dct(), dct(), 7, 10, None),
            &dq16,
            &mut got16,
        )
        .unwrap();
        inverse_transform_2d(
            &InverseTransform2d {
                log2_width: 2,
                log2_height: 2,
                lossless: false,
                row_type: dct(),
                col_type: dct(),
                row_shift: 7,
                col_shift: 10,
                bit_depth: BitDepth::Eight,
            },
            &dq16,
            &mut exp16,
        )
        .unwrap();
        assert_eq!(got16, exp16);

        let mut state = 0x0dd_ba11_u64;
        for (w, h) in [4usize, 8, 16, 32]
            .into_iter()
            .flat_map(|w| [4, 8, 16, 32].map(|h| (w, h)))
        {
            let block: Vec<i32> = (0..w * h)
                .map(|i| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    if i % 5 == 0 {
                        [i32::MAX, i32::MIN][i % 2]
                    } else {
                        state as i32 >> 8
                    }
                })
                .collect();
            for dir in [DpcmDirection::Vertical, DpcmDirection::Horizontal] {
                let mut exp = block.clone();
                for i in 0..h {
                    for j in 0..w {
                        let prev = match dir {
                            DpcmDirection::Vertical if i > 0 => exp[(i - 1) * w + j],
                            DpcmDirection::Horizontal if j > 0 => exp[i * w + j - 1],
                            _ => 0,
                        };
                        exp[i * w + j] = exp[i * w + j].wrapping_add(prev);
                    }
                }
                let mut got = block.clone();
                baseline_simd!(simd => apply_dpcm_lanes(simd, &mut got, w, h, dir));
                assert_eq!(got, exp);

                let p = mk(
                    w.ilog2(),
                    h.ilog2(),
                    true,
                    true,
                    dct(),
                    dct(),
                    0,
                    0,
                    Some(dir),
                );
                let shift = 3 - u32::from(w * h > 256);
                for rows in [0, 1, h - 1, h] {
                    let coded: Vec<_> = (0..rows * w)
                        .map(|i| {
                            if i % 3 == 0 {
                                i32::MIN
                            } else {
                                i32::MAX - i as i32
                            }
                        })
                        .collect();
                    let mut exp = vec![0i32; w * h];
                    for i in 0..exp.len() {
                        let prev = match dir {
                            DpcmDirection::Vertical if i >= w => exp[i - w],
                            DpcmDirection::Horizontal if i % w != 0 => exp[i - 1],
                            _ => 0,
                        };
                        exp[i] = prev.wrapping_add(coded.get(i).copied().unwrap_or(0) >> shift);
                    }
                    let mut out = vec![i32::MIN; w * h];
                    inverse_transform_2d_outer(&p, &coded, &mut out).unwrap();
                    assert_eq!(out, exp);
                }
            }
            let mut wide = vec![0; 2 * w];
            duplicate_columns_with(crate::test_backend(), &block[..w], &mut wide);
            assert_eq!(
                wide,
                block[..w].iter().flat_map(|&v| [v, v]).collect::<Vec<_>>()
            );
        }

        for (lw, lh, col_shift, dpcm) in [
            (6u32, 3u32, 12u8, None),
            (6, 3, 12, Some(DpcmDirection::Vertical)),
            (3, 6, 12, None),
            (6, 6, 13, None),
        ] {
            let (aw, ah, ow, oh) = (
                1usize << lw.min(5),
                1usize << lh.min(5),
                1usize << lw,
                1usize << lh,
            );
            let mut dq = vec![0i32; aw * ah];
            (dq[0], dq[aw + 1]) = (256, -40);
            let mut adj = vec![0i32; aw * ah];
            inverse_transform_2d(
                &InverseTransform2d {
                    log2_width: lw,
                    log2_height: lh,
                    lossless: false,
                    row_type: dct(),
                    col_type: dct(),
                    row_shift: 6,
                    col_shift,
                    bit_depth: BitDepth::Eight,
                },
                &dq,
                &mut adj,
            )
            .unwrap();
            if dpcm == Some(DpcmDirection::Vertical) {
                for j in 0..aw {
                    for i in 1..ah {
                        adj[i * aw + j] += adj[(i - 1) * aw + j];
                    }
                }
            }
            let mut res = vec![0i32; ow * oh];
            inverse_transform_2d_outer(
                &mk(lw, lh, false, false, dct(), dct(), 6, col_shift, dpcm),
                &dq,
                &mut res,
            )
            .unwrap();
            let (sx, sy) = (ow / aw, oh / ah);
            for i in 0..oh {
                for j in 0..ow {
                    assert_eq!(res[i * ow + j], adj[(i / sy) * aw + (j / sx)]);
                }
            }
        }
    }

    #[test]
    fn resolve_and_validation_cover_shapes_ddt_and_errors() {
        for (lw, lh) in [
            (2, 2),
            (3, 3),
            (4, 4),
            (5, 5),
            (6, 6),
            (2, 3),
            (3, 2),
            (6, 5),
        ] {
            for tx in [0usize, 3, 9, 13, 15] {
                for use_ddt in [false, true] {
                    let r = InverseTransform2dOuter::resolve(
                        tx,
                        lw,
                        lh,
                        use_ddt,
                        false,
                        BitDepth::Eight,
                        Some(DpcmDirection::Vertical),
                    )
                    .unwrap();
                    let (rs, cs) = transform_shift(lw, lh).unwrap();
                    assert_eq!(
                        r,
                        mk(
                            lw,
                            lh,
                            false,
                            tx == 9,
                            get_transform_1d_type(tx, TransformPass::Row, 1 << lw.min(5), use_ddt)
                                .unwrap(),
                            get_transform_1d_type(tx, TransformPass::Col, 1 << lh.min(5), use_ddt)
                                .unwrap(),
                            rs,
                            cs,
                            Some(DpcmDirection::Vertical),
                        )
                    );
                }
            }
        }
        let ddt =
            InverseTransform2dOuter::resolve(3, 3, 2, true, false, BitDepth::Eight, None).unwrap();
        let noddt =
            InverseTransform2dOuter::resolve(3, 3, 2, false, false, BitDepth::Eight, None).unwrap();
        assert_eq!(
            (ddt.row_type, ddt.col_type, noddt.row_type, noddt.col_type),
            (
                InverseTransform2dDim::Kernel(InverseTransform1dType::Ddtx),
                InverseTransform2dDim::Kernel(InverseTransform1dType::Adst),
                InverseTransform2dDim::Kernel(InverseTransform1dType::Adst),
                InverseTransform2dDim::Kernel(InverseTransform1dType::Adst),
            )
        );
        for lw in 0..=8u32 {
            for lh in 0..=8u32 {
                for tx in 0..18usize {
                    for use_ddt in [false, true] {
                        match InverseTransform2dOuter::resolve(
                            tx,
                            lw,
                            lh,
                            use_ddt,
                            false,
                            BitDepth::Eight,
                            None,
                        ) {
                            Ok(r) => assert_eq!(
                                (r.log2_width, r.log2_height, r.plane_tx_type_is_idtx),
                                (lw, lh, tx == 9)
                            ),
                            Err(e) => assert!(matches!(e, ReconError::InvalidParameter { .. })),
                        }
                    }
                }
            }
        }
        assert!(matches!(
            inverse_transform_2d_outer(
                &mk(7, 2, false, false, dct(), dct(), 0, 0, None),
                &[0; 16],
                &mut [0; 16]
            ),
            Err(ReconError::InvalidParameter { .. })
        ));
        assert!(matches!(
            inverse_transform_2d_outer(
                &mk(3, 2, true, false, dct(), dct(), 0, 0, None),
                &[0; 32],
                &mut [0; 32]
            ),
            Err(ReconError::InvalidParameter { .. })
        ));
        assert!(matches!(
            inverse_transform_2d_outer(
                &mk(6, 3, false, false, dct(), dct(), 6, 12, None),
                &[0; 255],
                &mut [0; 512]
            ),
            Err(ReconError::BufferLengthMismatch { .. })
        ));
    }
}

#[cfg(test)]
#[path = "inverse_transform_2d_outer_add_tests.rs"]
mod add_tests;
