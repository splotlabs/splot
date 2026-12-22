// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 7.15.4 2D inverse transform process (outer orchestration).

use fearless_simd::{Simd, SimdBase as _, SimdInt, i32x4, i32x8};
use splot_core::simd::SimdBackend;

use crate::error::len_err;
#[cfg(test)]
use crate::inverse_transform_2d::inverse_transform_2d;
use crate::inverse_transform_2d::{
    InverseTransform2d, InverseTransform2dDim,
    inverse_transform_2d_with_scratch_and_backend_kernels,
};
use crate::transform_params::{TransformPass, get_transform_1d_type, transform_shift};
use crate::{BitDepth, KernelSelection, ReconError, Result};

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
    pub(super) const fn inner(self) -> InverseTransform2d {
        InverseTransform2d {
            log2_width: self.log2_width,
            log2_height: self.log2_height,
            lossless: self.lossless,
            row_type: self.row_type,
            col_type: self.col_type,
            row_shift: self.row_shift,
            col_shift: self.col_shift,
            bit_depth: self.bit_depth,
        }
    }

    /// Resolves the AV2 § 7.15.4 outer parameters from a single transform-block fact set.
    #[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
    pub const fn resolve(
        plane_tx_type: usize,
        log2_width: u32,
        log2_height: u32,
        use_ddt: bool,
        lossless: bool,
        bit_depth: BitDepth,
        dpcm: Option<DpcmDirection>,
    ) -> Result<Self> {
        const fn adj(log2: u32) -> usize {
            1usize
                << if log2 < MAX_ADJ_LOG2_DIM {
                    log2
                } else {
                    MAX_ADJ_LOG2_DIM
                }
        }
        let (row_shift, col_shift) = match transform_shift(log2_width, log2_height) {
            Ok(shifts) => shifts,
            Err(error) => return Err(error),
        };
        let row_type = match get_transform_1d_type(
            plane_tx_type,
            TransformPass::Row,
            adj(log2_width),
            use_ddt,
        ) {
            Ok(kind) => kind,
            Err(error) => return Err(error),
        };
        let col_type = match get_transform_1d_type(
            plane_tx_type,
            TransformPass::Col,
            adj(log2_height),
            use_ddt,
        ) {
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
#[inline]
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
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
#[inline(never)]
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn inverse_transform_2d_outer_with_scratch_and_backend(
    backend: SimdBackend,
    params: &InverseTransform2dOuter,
    dequant: &[i32],
    residual: &mut [i32],
    transform_scratch: &mut [i32; MAX_ADJ_DIM * MAX_ADJ_DIM],
) -> Result<()> {
    let (adj_w, adj_h, orig_w, orig_h) =
        validated_outer(params, dequant.len(), residual.len(), false)?;
    let adj_pels = adj_w * adj_h;
    inverse_transform_2d_outer_adjusted_inner(
        backend,
        KernelSelection::default(),
        params,
        dequant,
        &mut residual[..adj_pels],
        transform_scratch,
        adj_w,
        adj_h,
    )?;
    if orig_w * orig_h == adj_pels {
        return Ok(());
    }
    let h_shift = (orig_h / adj_h).trailing_zeros();
    if orig_w == adj_w {
        for oi in (1..orig_h).rev() {
            let (src, dst) = residual.split_at_mut(oi * orig_w);
            dst[..orig_w].copy_from_slice(&src[(oi >> h_shift) * adj_w..][..adj_w]); // splot-copy-ok: § 7.15.4 sample duplication row
        }
    } else {
        splot_core::with_simd!(backend, simd => {
            for oi in (1..orig_h).rev() {
                let (src, dst) = residual.split_at_mut(oi * orig_w);
                duplicate_columns_lanes(simd, &src[(oi >> h_shift) * adj_w..][..adj_w], &mut dst[..orig_w]);
            }
            if let Some(&row0) = residual.first_chunk::<MAX_ADJ_DIM>() {
                duplicate_columns_lanes(simd, &row0[..adj_w], &mut residual[..orig_w]);
            }
        });
    }
    Ok(())
}

/// Applies AV2 § 7.15.4 through the adjusted-size residual using `backend`, before the final sample-duplication expansion for a 64-sample transform side.
#[inline]
#[expect(clippy::missing_errors_doc, reason = "contexts named at return sites")]
pub fn inverse_transform_2d_outer_adjusted_with(
    backend: SimdBackend,
    params: &InverseTransform2dOuter,
    dequant: &[i32],
    residual: &mut [i32],
    transform_scratch: &mut [i32; 32 * 32],
) -> Result<()> {
    inverse_transform_2d_outer_adjusted_with_kernels(
        backend,
        KernelSelection::default(),
        params,
        dequant,
        residual,
        transform_scratch,
    )
}

/// Applies AV2 § 7.15.4 through the adjusted-size residual using `backend` and `kernels`.
#[doc(hidden)]
#[inline]
pub fn inverse_transform_2d_outer_adjusted_with_kernels(
    backend: SimdBackend,
    kernels: KernelSelection,
    params: &InverseTransform2dOuter,
    dequant: &[i32],
    residual: &mut [i32],
    transform_scratch: &mut [i32; 32 * 32],
) -> Result<()> {
    let (adj_w, adj_h, _, _) = validated_outer(params, dequant.len(), residual.len(), true)?;
    inverse_transform_2d_outer_adjusted_inner(
        backend,
        kernels,
        params,
        dequant,
        residual,
        transform_scratch,
        adj_w,
        adj_h,
    )
}

fn validated_outer(
    params: &InverseTransform2dOuter,
    dequant_len: usize,
    residual_len: usize,
    adjusted_only: bool,
) -> Result<(usize, usize, usize, usize)> {
    let (adj_w, adj_h, orig_w, orig_h) = transform_dimensions(params)?;
    let adj_pels = adj_w * adj_h;
    let want_res = if adjusted_only {
        adj_pels
    } else {
        orig_w * orig_h
    };
    if dequant_len > adj_pels || !dequant_len.is_multiple_of(adj_w) || residual_len != want_res {
        return Err(len_err(0, 0));
    }
    Ok((adj_w, adj_h, orig_w, orig_h))
}

#[expect(clippy::too_many_arguments)]
fn inverse_transform_2d_outer_adjusted_inner(
    backend: SimdBackend,
    kernels: KernelSelection,
    params: &InverseTransform2dOuter,
    dequant: &[i32],
    residual: &mut [i32],
    transform_scratch: &mut [i32; MAX_ADJ_DIM * MAX_ADJ_DIM],
    adj_w: usize,
    adj_h: usize,
) -> Result<()> {
    let adj_pels = adj_w * adj_h;

    if params.lossless && params.plane_tx_type_is_idtx {
        let shift = u32::from(adj_pels > 256) + u32::from(adj_pels > 1024);
        let down = 3 - shift;
        splot_core::with_simd!(backend, simd => {
            idtx_lanes(simd, dequant, residual, adj_w, down, params.dpcm);
        });
        return Ok(());
    }

    inverse_transform_2d_with_scratch_and_backend_kernels(
        backend,
        kernels,
        &params.inner(),
        dequant,
        residual,
        transform_scratch,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inverse_transform::InverseTransform1dType;

    fn dct() -> InverseTransform2dDim {
        InverseTransform2dDim::Kernel(InverseTransform1dType::Dct)
    }

    fn mk(
        lw: u32,
        lh: u32,
        ll: bool,
        idtx: bool,
        cs: u8,
        dpcm: Option<DpcmDirection>,
    ) -> InverseTransform2dOuter {
        InverseTransform2dOuter {
            log2_width: lw,
            log2_height: lh,
            lossless: ll,
            plane_tx_type_is_idtx: idtx,
            row_type: dct(),
            col_type: dct(),
            row_shift: if ll { 0 } else { 6 },
            col_shift: cs,
            bit_depth: BitDepth::Eight,
            dpcm,
        }
    }

    fn dpcm_ref(src: &[i32], bw: usize, bh: usize, dir: DpcmDirection, sh: u32) -> Vec<i32> {
        let mut exp = vec![0i32; bw * bh];
        for i in 0..bw * bh {
            let prev = match dir {
                DpcmDirection::Vertical if i >= bw => exp[i - bw],
                DpcmDirection::Horizontal if i % bw != 0 => exp[i - 1],
                _ => 0,
            };
            exp[i] = prev.wrapping_add(src.get(i).copied().unwrap_or(0) >> sh);
        }
        exp
    }

    #[test]
    fn outer_core_lossless_dpcm_duplication_resolve_and_validation() {
        let mut st = 0x0dd_ba11_u64;
        for (bw, bh) in [(4usize, 4usize), (8, 8), (16, 8), (32, 16), (32, 32)] {
            let block: Vec<i32> = (0..bw * bh)
                .map(|idx| {
                    let r = crate::lcg_next(&mut st);
                    if idx % 5 == 0 {
                        [i32::MAX, i32::MIN][idx % 2]
                    } else {
                        r as i32 >> 8
                    }
                })
                .collect();
            for dir in [DpcmDirection::Vertical, DpcmDirection::Horizontal] {
                let mut got = block.clone();
                baseline_simd!(s => apply_dpcm_lanes(s, &mut got, bw, bh, dir));
                assert_eq!(got, dpcm_ref(&block, bw, bh, dir, 0));
                let prm = mk(bw.ilog2(), bh.ilog2(), true, true, 0, Some(dir));
                let sh = 3 - u32::from(bw * bh > 256);
                for rows in [0, 1, bh] {
                    let coded: Vec<_> = (0..rows * bw)
                        .map(|idx| {
                            if idx % 3 == 0 {
                                i32::MIN
                            } else {
                                i32::MAX - idx as i32
                            }
                        })
                        .collect();
                    let mut out = vec![i32::MIN; bw * bh];
                    inverse_transform_2d_outer(&prm, &coded, &mut out).unwrap();
                    assert_eq!(out, dpcm_ref(&coded, bw, bh, dir, sh));
                }
            }
            let mut wide = vec![0; 2 * bw];
            baseline_simd!(simd => duplicate_columns_lanes(simd, &block[..bw], &mut wide));
            assert_eq!(
                wide,
                block[..bw].iter().flat_map(|&v| [v, v]).collect::<Vec<_>>()
            );
        }
        for (lw, lh, cs, dpcm) in [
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
            let (mut dq, mut adj, mut res) = (
                vec![0i32; aw * ah],
                vec![0i32; aw * ah],
                vec![0i32; ow * oh],
            );
            (dq[0], dq[aw + 1]) = (256, -40);
            let core_p = InverseTransform2d {
                log2_width: lw,
                log2_height: lh,
                lossless: false,
                row_type: dct(),
                col_type: dct(),
                row_shift: 6,
                col_shift: cs,
                bit_depth: BitDepth::Eight,
            };
            inverse_transform_2d(&core_p, &dq, &mut adj).unwrap();
            if dpcm.is_some() {
                for idx in aw..aw * ah {
                    adj[idx] += adj[idx - aw];
                }
            }
            inverse_transform_2d_outer(&mk(lw, lh, false, false, cs, dpcm), &dq, &mut res).unwrap();
            let (sx, sy) = (ow / aw, oh / ah);
            assert!(
                (0..oh * ow).all(|idx| res[idx] == adj[(idx / ow / sy) * aw + (idx % ow / sx)])
            );
        }
        let ddt =
            InverseTransform2dOuter::resolve(3, 3, 2, true, false, BitDepth::Eight, None).unwrap();
        let noddt =
            InverseTransform2dOuter::resolve(3, 3, 2, false, false, BitDepth::Eight, None).unwrap();
        let (k_ddtx, k_adst) = (
            InverseTransform2dDim::Kernel(InverseTransform1dType::Ddtx),
            InverseTransform2dDim::Kernel(InverseTransform1dType::Adst),
        );
        assert_eq!(
            (ddt.row_type, ddt.col_type, noddt.row_type, noddt.col_type),
            (k_ddtx, k_adst, k_adst, k_adst)
        );
        for lw in 1..=7u32 {
            for lh in 1..=7u32 {
                for tx in [0usize, 3, 9, 15, 17] {
                    match InverseTransform2dOuter::resolve(
                        tx,
                        lw,
                        lh,
                        tx == 3,
                        false,
                        BitDepth::Eight,
                        None,
                    ) {
                        Ok(res) => assert_eq!(
                            (res.log2_width, res.log2_height, res.plane_tx_type_is_idtx),
                            (lw, lh, tx == 9)
                        ),
                        Err(err) => assert!(matches!(err, ReconError::InvalidParameter { .. })),
                    }
                }
            }
        }
        assert!(
            inverse_transform_2d_outer(&mk(7, 2, false, false, 0, None), &[0; 16], &mut [0; 16])
                .is_err()
        );
        assert!(
            inverse_transform_2d_outer(&mk(3, 2, true, false, 0, None), &[0; 32], &mut [0; 32])
                .is_err()
        );
        assert!(
            inverse_transform_2d_outer(&mk(6, 3, false, false, 12, None), &[0; 255], &mut [0; 512])
                .is_err()
        );
    }
}

#[cfg(test)]
#[path = "inverse_transform_2d_outer_add_tests.rs"]
mod add_tests;

#[cfg(test)]
#[path = "inverse_transform_2d_outer_kernel_tests.rs"]
mod kernel_tests;
