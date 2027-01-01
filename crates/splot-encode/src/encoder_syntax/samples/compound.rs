// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The compound types of a block in closed form (§ 5.20.7.16, § 5.20.7.6
//! `cwp_idx`): its two single-reference predictions are made once, and every
//! `cwp_idx` weight, wedge with both signs and difference-weighted mask with
//! both `mask_type` values is scored from their per-sample terms
//! ([`crate::kernels::compound`]), the wedges first from sums of these terms in
//! 8x8 cells of the block ([`best_wedge`]).

use std::sync::OnceLock;

use splot_core::simd::SimdBackend;
use splot_recon::{
    CurrentFrameIntraEdges, InterpolationFilter, IntraCardinalDirection, IntraDcEdges,
    IntraDirectionalAngleEdges, IntraRectBlockSize, IntraSmoothEdges, IntraSmoothMode,
    OptflowScratch, PlaneId, ReconSample, predict_intra_cardinal_directional_rect_into,
    predict_intra_dc_rect_value, predict_intra_ibp_dc_rect_into_with,
    predict_intra_smooth_rect_into_with,
};

use super::super::compound::CompoundTypes;
use super::super::encoder_leaf::InterIntraBlendBits;
use super::super::inter::INTRA_FRAME;
use super::super::{CompoundBlendBits, CompoundType, IntraTileSyntax, MotionVector};
use super::{
    Lists, NO_SOURCE, ReferenceLuma, TileSamples, dims, front, kernels, rule, visible_sse,
};
use crate::kernels::compound::{CELLS, mask_cells};
use crate::rd::Lambda;
use crate::tile_writer::{Result, TileWriterError};

/// `MAX_WEDGE_TYPES`: the `WedgeIndex` values of `Wedge_Angle_Dist_2_Index`
/// (§ 5.20.7.18).
const WEDGE_TYPES: usize = 68;
/// Luma block sides with wedge masks: 8, 16, 32 and 64.
const WEDGE_SIDES: usize = 4;

/// AV2 § 7.13.3.29 `Ii_Weights_1d`.
const II_WEIGHTS_1D: [u8; 128] = [
    60, 58, 56, 54, 52, 50, 48, 47, 45, 44, 42, 41, 39, 38, 37, 35, 34, 33, 32, 31, 30, 29, 28, 27,
    26, 25, 24, 23, 22, 22, 21, 20, 19, 19, 18, 18, 17, 16, 16, 15, 15, 14, 14, 13, 13, 12, 12, 12,
    11, 11, 10, 10, 10, 9, 9, 9, 8, 8, 8, 8, 7, 7, 7, 7, 6, 6, 6, 6, 6, 5, 5, 5, 5, 5, 4, 4, 4, 4,
    4, 4, 4, 4, 3, 3, 3, 3, 3, 3, 3, 3, 3, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1,
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1,
];

/// Cached row-major § 7.13.3.29 smooth inter-intra masks (`Vertical`,
/// `Horizontal`, `Smooth`) for one block size `(8..=64) x (8..=64)`.
struct SmoothIiMasks {
    len: usize,
    masks: Box<[u8]>,
}

impl SmoothIiMasks {
    fn mode(&self, mode: usize) -> &[u8] {
        let idx = mode - 1;
        &self.masks[idx * self.len..(idx + 1) * self.len]
    }
}

static SMOOTH_II_MASKS: [OnceLock<Option<SmoothIiMasks>>; WEDGE_SIDES * WEDGE_SIDES] =
    [const { OnceLock::new() }; WEDGE_SIDES * WEDGE_SIDES];

fn wedge_side_slot((width, height): (usize, usize)) -> Option<usize> {
    let side = |n: usize| {
        (n.is_power_of_two() && (8..=64).contains(&n)).then(|| n.trailing_zeros() as usize - 3)
    };
    Some(side(width)? * WEDGE_SIDES + side(height)?)
}

fn smooth_ii_masks((width, height): (usize, usize)) -> Option<&'static SmoothIiMasks> {
    let slot = wedge_side_slot((width, height))?;
    SMOOTH_II_MASKS[slot]
        .get_or_init(|| {
            let max_log2 = width.ilog2().max(height.ilog2()) as usize;
            let scale = 1usize << (7usize.saturating_sub(max_log2));
            let len = width * height;
            let mut masks = Vec::with_capacity(3 * len);
            for mode in 1..=3usize {
                for y in 0..height {
                    for x in 0..width {
                        let d = match mode {
                            1 => y,
                            2 => x,
                            _ => x.min(y),
                        };
                        masks.push(II_WEIGHTS_1D[(d * scale).min(II_WEIGHTS_1D.len() - 1)]);
                    }
                }
            }
            Some(SmoothIiMasks {
                len,
                masks: masks.into_boxed_slice(),
            })
        })
        .as_ref()
}

/// The § 7.13.3.27 wedge masks of one block size with `wedge_sign = 0`,
/// `WEDGE_TYPES` row-major masks in each field.
struct WedgeMasks {
    samples: Box<[u8]>,
    /// The mean weight of `samples` in each cell of the block.
    cells: Box<[u8]>,
}

static WEDGE_MASKS: [OnceLock<Option<WedgeMasks>>; WEDGE_SIDES * WEDGE_SIDES] =
    [const { OnceLock::new() }; WEDGE_SIDES * WEDGE_SIDES];

/// The wedge masks of a `width`x`height` luma block, built on first use;
/// `None` for a size without them.
fn wedge_masks(
    backend: SimdBackend,
    (width, height): (usize, usize),
) -> Option<&'static WedgeMasks> {
    let slot = wedge_side_slot((width, height))?;
    WEDGE_MASKS[slot]
        .get_or_init(|| {
            crate::kernels::encode_simd!(Some(backend),simd => {
                let mut samples = Vec::with_capacity(WEDGE_TYPES * width * height);
                let mut cells = Vec::with_capacity(WEDGE_TYPES * CELLS);
                for index in 0..WEDGE_TYPES {
                    let rows = splot_recon::wedge_mask_rows(width, height, index, false).ok()?;
                    let start = samples.len();
                    for row in rows {
                        samples.extend_from_slice(row);
                    }
                    cells.extend(mask_cells(simd, (width, height), &samples[start..]));
                }
                Some(WedgeMasks {
                    samples: samples.into_boxed_slice(),
                    cells: cells.into_boxed_slice(),
                })
            })
        })
        .as_ref()
}

fn rd_ii_score(sse_q12: i64, lambda: Lambda, delta_bits: i32) -> i64 {
    let total =
        (i128::from(sse_q12) << 12) + i128::from(lambda.sse_per_bit_q16()) * i128::from(delta_bits);
    total.min(i128::from(i64::MAX)) as i64
}

fn rd_optflow_score(sse_q12: i64, rate: Option<&(Lambda, CompoundBlendBits)>) -> i64 {
    let Some((lambda, bits)) = rate else {
        return sse_q12;
    };
    let total = (i128::from(sse_q12) << 12)
        + i128::from(lambda.sse_per_bit_q16()) * i128::from(bits.optflow_delta);
    total.min(i128::from(i64::MAX)) as i64
}

fn rd_blend_score(
    sse_q12: i64,
    rate: Option<&(Lambda, CompoundBlendBits)>,
    blend: CompoundType,
) -> i64 {
    let Some((lambda, bits)) = rate else {
        return sse_q12;
    };
    let total = (i128::from(sse_q12) << 12)
        + i128::from(lambda.sse_per_bit_q16()) * i128::from(bits.cost(blend));
    total.min(i128::from(i64::MAX)) as i64
}

fn is_compound_onscreen(
    (left, top, w, h): (usize, usize, usize, usize),
    lists: [(usize, MotionVector); 2],
    (fw, fh): (usize, usize),
) -> bool {
    lists.into_iter().all(|(_, mv)| {
        let x = ((left as i32) * 8 + mv.col) >> 3;
        let y = ((top as i32) * 8 + mv.row) >> 3;
        x >= 0 && y >= 0 && x + w as i32 <= fw as i32 && y + h as i32 <= fh as i32
    })
}

fn fill_implicit_mask(
    mask: &mut [u8],
    (left, top, w, h): (usize, usize, usize, usize),
    lists: [(usize, MotionVector); 2],
    (fw, fh): (usize, usize),
) {
    let starts = lists.map(|(_, mv)| {
        (
            ((left as i32) * 8 + mv.col) >> 3,
            ((top as i32) * 8 + mv.row) >> 3,
        )
    });
    let inside = |row: usize| starts.map(|(_, y)| (0..fh as i32).contains(&(y + row as i32)));
    let mut row = 0usize;
    while row < h {
        let band = inside(row);
        let end = (row + 1..h).find(|&next| inside(next) != band).unwrap_or(h);
        let [run0, run1] = [0, 1].map(|r| {
            let x = starts[r].0;
            (-x).clamp(0, w as i32) as usize
                ..(fw as i32 - x).clamp(0, w as i32) as usize * usize::from(band[r])
        });
        let both = run0.start.max(run1.start)..run0.end.min(run1.end);
        let weights = &mut mask[row * w..(row + 1) * w];
        weights.fill(32);
        for (run, weight) in [(run0, 64), (run1, 0), (both, 32)] {
            if let Some(slice) = weights.get_mut(run) {
                slice.fill(weight);
            }
        }
        let mut filled = row + 1;
        while filled < end {
            let count = (filled - row).min(end - filled);
            mask.copy_within(row * w..(row + count) * w, filled * w);
            filled += count;
        }
        row = end;
    }
}

/// The wedge with its sign that costs least by the cell sums of the compound
/// terms `[Σd², Σde, Σee]` and `(de, ee)` of a block, evaluating exact
/// `mask_moments` over the top-4 cell winners for blocks larger than `8x8`.
/// `None` for a block size without wedges.
fn best_wedge(
    backend: SimdBackend,
    size: (usize, usize),
    totals: [i64; 3],
    (de, ee): (&[i32], &[i32]),
    rate: Option<&(Lambda, CompoundBlendBits)>,
) -> Option<(i64, CompoundType)> {
    let masks = wedge_masks(backend, size)?;
    let mut moments = [[0; 3]; WEDGE_TYPES];
    kernels().wedge_moments(
        backend,
        masks.cells.as_chunks().0,
        size,
        (de, ee),
        &mut moments,
    );
    let top_k = if size == (8, 8) { 1 } else { 4 };
    let mut top = [(i64::MAX, 0usize, false); 4];
    for (index, moments) in moments.into_iter().enumerate() {
        for (sse_q12, sign) in mask_costs(totals, moments).into_iter().zip([false, true]) {
            let score = rd_blend_score(
                sse_q12,
                rate,
                CompoundType::Wedge {
                    index: index as u8,
                    sign,
                },
            );
            if score < top[top_k - 1].0 {
                top[top_k - 1] = (score, index, sign);
                let mut i = top_k - 1;
                while i > 0 && top[i].0 < top[i - 1].0 {
                    top.swap(i, i - 1);
                    i -= 1;
                }
            }
        }
    }
    let mut best = (i64::MAX, 0u8, false);
    for &(approx, index, sign) in &top[..top_k] {
        if approx == i64::MAX {
            break;
        }
        let Some(mask) = masks.samples.chunks_exact(size.0 * size.1).nth(index) else {
            continue;
        };
        let sse_q12 =
            mask_costs(totals, kernels().mask_moments(backend, mask, de, ee))[usize::from(sign)];
        let idx = index as u8;
        let score = rd_blend_score(sse_q12, rate, CompoundType::Wedge { index: idx, sign });
        if score < best.0 {
            best = (score, idx, sign);
        }
    }
    (best.0 < i64::MAX).then_some((
        best.0,
        CompoundType::Wedge {
            index: best.1,
            sign: best.2,
        },
    ))
}

/// `4096` times the squared error of the blend that gives `p0` the mask
/// `m / 64` and `p1` the rest, from `Σd²` and the mask moments
/// `[Σm·de, Σm²·ee]`.
const fn blend_cost(dd: i64, mde: i64, mmee: i64) -> i64 {
    4096 * dd - 128 * mde + mmee
}

/// [`blend_cost`] of a mask `m` and of the mask `64 - m`, from the totals
/// `[Σd², Σde, Σee]` and the moments `[Σm·de, Σm·ee, Σm²·ee]` of `m`.
const fn mask_costs([dd, sde, see]: [i64; 3], [mde, mee, mmee]: [i64; 3]) -> [i64; 2] {
    let inverse = (64 * sde - mde, 4096 * see - 128 * mee + mmee);
    [
        blend_cost(dd, mde, mmee),
        blend_cost(dd, inverse.0, inverse.1),
    ]
}

/// The reused buffers of [`IntraTileSyntax::compound_costs`]: the two
/// predictions of a block, their per-sample terms and a mask.
#[derive(Default)]
pub(super) struct CompoundScratch<T> {
    predictions: [Vec<T>; 2],
    de: Vec<i32>,
    ee: Vec<i32>,
    mask: Vec<u8>,
    optflow: OptflowScratch,
}

/// The prediction that a compound type must beat.
#[derive(Clone, Copy, Debug)]
pub(crate) enum CompoundBound {
    /// The average of the two predictions.
    Average,
    /// The decoder's refined average, by its squared error over the visible
    /// luma; the plain average counts outside it, where the decoder predicts
    /// nothing to compare.
    Refined(u64),
    /// The better of both.
    Either(u64),
}

/// A compound block whose types [`IntraTileSyntax::compound_costs`] compares.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CompoundQuery {
    /// The left, top, width and height in luma samples.
    pub(crate) rect: (usize, usize, usize, usize),
    /// The list reference and the vector of each prediction.
    pub(crate) lists: [(usize, MotionVector); 2],
    pub(crate) filter: InterpolationFilter,
    /// The types to compare.
    pub(crate) types: CompoundTypes,
    pub(crate) bound: CompoundBound,
    /// Optional `(lambda, blend_bits)` for rate-aware blend scoring (`Q24`).
    pub(crate) rate: Option<(Lambda, CompoundBlendBits)>,
    /// Whether `enable_imp_msk_bld` boundary weighting applies to `COMPOUND_AVERAGE`.
    pub(crate) allow_imp_msk: bool,
    /// Whether each reference list uses frame scaling (suppressing implicit mask).
    pub(crate) scaled: [bool; 2],
}

/// Parameters for closed-form `interintra` scoring in [`TileSamples`].
#[derive(Clone, Copy)]
pub(crate) struct InterIntraQuery {
    pub(crate) rect: (usize, usize, usize, usize),
    pub(crate) avail_up: bool,
    pub(crate) avail_left: bool,
    pub(crate) has_above_right: bool,
    pub(crate) has_below_left: bool,
    pub(crate) enable_ibp: bool,
    pub(crate) search_wedge: bool,
    pub(crate) reads_wedge: bool,
    pub(crate) sign_penalty: u32,
    pub(crate) lambda: Lambda,
    pub(crate) bits: InterIntraBlendBits,
}

/// Closed-form `interintra` smooth and wedge winners strictly beating plain
/// inter (or unconstrained when forced).
#[derive(Clone, Copy, Debug)]
pub(crate) struct InterIntraCosts {
    pub(crate) best_smooth: Option<(i64, u8)>,
    pub(crate) best_wedge: Option<(i64, u8, u8)>,
}

/// The `4096`x luma errors of a [`CompoundQuery`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct CompoundCosts {
    pub(crate) bound: i64,
    /// The first cheapest `cwp_idx` weight, wedge with its sign, and
    /// difference-weighted mask below `bound`.
    pub(crate) types: [Option<(i64, CompoundType)>; 3],
}

impl IntraTileSyntax {
    /// The costs of the compound types of `query`, each without optical flow
    /// or vector refinement.
    ///
    /// # Errors
    /// Returns an error for a block without its references or the source.
    pub(crate) fn compound_costs(&mut self, query: &CompoundQuery) -> Result<CompoundCosts> {
        let inter = self.inter.as_ref().ok_or(INTRA_FRAME)?;
        self.samples.compound_costs(inter.tile.lists(), query)
    }
}

impl<T: ReconSample> TileSamples<T> {
    /// Puts both predictions of `query` from the references of `lists` into
    /// the scratch.
    fn predict_compound(&mut self, lists: Lists<'_>, query: &CompoundQuery) -> Result<()> {
        let mut predictions = core::mem::take(&mut self.compound.predictions);
        let res = (|| {
            let luma = ReferenceLuma::new(self, lists);
            for (&(ref_frame, mv), out) in query.lists.iter().zip(&mut predictions) {
                luma.predict_into(ref_frame, query.rect, (mv, query.filter), out)?;
            }
            Ok(())
        })();
        self.compound.predictions = predictions;
        res
    }

    /// [`IntraTileSyntax::compound_costs`] of `query` from the references of
    /// `lists`.
    pub(super) fn compound_costs(
        &mut self,
        lists: Lists<'_>,
        query: &CompoundQuery,
    ) -> Result<CompoundCosts> {
        self.predict_compound(lists, query)?;
        self.scratch_costs(query)
    }

    /// Bilinear SAD `(p0, p1)` and § 7.13.3.8 non-zero OPFL delta check over
    /// reusable compound scratch buffers without allocating temporary planes.
    pub(super) fn bilinear_opfl_active(
        &mut self,
        lists: Lists<'_>,
        rect: super::LumaRect,
        refs: (usize, usize),
        mvs: [MotionVector; 2],
        distances: [i32; 2],
        min_sad_quarter: bool,
    ) -> Result<bool> {
        let luma = ReferenceLuma::new(self, lists);
        if luma.is_scaled(refs.0)? || luma.is_scaled(refs.1)? {
            return Ok(false);
        }
        let mut predictions = core::mem::take(&mut self.compound.predictions);
        let res = (|| -> Result<bool> {
            let luma = ReferenceLuma::new(self, lists);
            luma.predict_into(
                refs.0,
                rect,
                (mvs[0], InterpolationFilter::Bilinear),
                &mut predictions[0],
            )?;
            luma.predict_into(
                refs.1,
                rect,
                (mvs[1], InterpolationFilter::Bilinear),
                &mut predictions[1],
            )?;
            let (w, h) = (rect.2, rect.3);
            let len = w * h;
            let [p0, p1] = [&predictions[0][..len], &predictions[1][..len]];
            let sad = u64::from(crate::kernels::sad_with(
                Some(self.backend),
                (p0, w),
                (p1, w),
                dims((w, h))?,
            ));
            let shift = u32::from(self.workspace.info().bit_depth().bits() - 8);
            let min_sad = if min_sad_quarter {
                ((len as u64) << shift) / 4
            } else {
                1
            };
            if sad < min_sad {
                return Ok(false);
            }
            let unit_size = if w <= 8 && h <= 8 { 4 } else { 8 };
            let deltas = splot_recon::derive_optflow_mv_deltas_into_with(
                self.backend,
                [p0, p1],
                [0; 2],
                w,
                [w, h],
                unit_size,
                self.workspace.info().bit_depth(),
                distances,
                &mut self.compound.optflow,
            )
            .map_err(|_| TileWriterError::Unsupported("invalid optflow block"))?;
            let all_zero = deltas.iter().all(|&d| d == [[0, 0]; 2]);
            let full_pel =
                (mvs[0].row | mvs[0].col | mvs[1].row | mvs[1].col).trailing_zeros() >= 3;
            Ok(!(all_zero && full_pel))
        })();
        self.compound.predictions = predictions;
        res
    }

    /// [`Self::compound_costs`] of the two predictions in the scratch.
    fn scratch_costs(&mut self, query: &CompoundQuery) -> Result<CompoundCosts> {
        let (left, top, w, h) = query.rect;
        let (size, len) = (dims((w, h))?, w * h);
        let frame = self.source.as_deref().ok_or(NO_SOURCE)?;
        let (luma, stride, ..) = frame.luma();
        let source = &luma[top * stride + left..];
        let CompoundScratch {
            predictions: [p0, p1],
            de,
            ee,
            mask,
            ..
        } = &mut self.compound;
        if de.len() < len {
            de.resize(len, 0);
        }
        if ee.len() < len {
            ee.resize(len, 0);
        }
        if mask.len() < len {
            mask.resize(len, 0);
        }
        if p0.len() < len {
            p0.resize(len, T::default());
        }
        if p1.len() < len {
            p1.resize(len, T::default());
        }
        let (p0, p1, mask) = (&p0[..len], &p1[..len], &mut mask[..len]);
        let (de, ee) = (&mut de[..len], &mut ee[..len]);
        let backend = self.backend;
        let storage = self.workspace.info().storage_luma_size();
        let [dd, sde, see, floor] =
            kernels().compound_terms(backend, (source, stride), (p0, p1), size, de, ee);
        let plain_avg = blend_cost(dd, 32 * sde, 1024 * see);
        let imp_active = query.allow_imp_msk
            && !query.scaled.iter().any(|&s| s)
            && !is_compound_onscreen(query.rect, query.lists, (storage.width(), storage.height()));
        let avg_sse_q12 = if imp_active && see != 0 {
            fill_implicit_mask(
                mask,
                query.rect,
                query.lists,
                (storage.width(), storage.height()),
            );
            let [mde, _, mmee] = kernels().mask_moments(backend, mask, de, ee);
            blend_cost(dd, mde, mmee)
        } else {
            plain_avg
        };
        let average = rd_blend_score(avg_sse_q12, query.rate.as_ref(), CompoundType::default());
        let refined = |sse: u64, optflow: bool| -> Result<i64> {
            let (width, height) = frame.visible_luma()?;
            let shown = (
                w.min(width.saturating_sub(left)),
                h.min(height.saturating_sub(top)),
            );
            let mut cost = 4096 * sse.cast_signed();
            if shown != (w, h) {
                let sse = |a, b| visible_sse(backend, a, b, (w, h), shown).map(u64::cast_signed);
                let (s, p0, p1) = ((source, stride), (p0, w), (p1, w));
                cost += plain_avg - 1024 * (2 * (sse(s, p0)? + sse(s, p1)?) - sse(p0, p1)?);
            }
            if optflow {
                Ok(rd_optflow_score(cost, query.rate.as_ref()))
            } else {
                Ok(rd_blend_score(
                    cost,
                    query.rate.as_ref(),
                    CompoundType::default(),
                ))
            }
        };
        let bound = match query.bound {
            CompoundBound::Average => average,
            CompoundBound::Refined(sse) => refined(sse, false)?,
            CompoundBound::Either(sse) => average.min(refined(sse, true)?),
        };
        let mut types = [None; 3];
        if see == 0 {
            return Ok(CompoundCosts { bound, types });
        }
        let [weight, wedge, difference] = &mut types;
        let keep = |best: &mut Option<(i64, CompoundType)>, cost: i64, blend: CompoundType| {
            if cost < bound && best.is_none_or(|(least, _)| cost < least) {
                *best = Some((cost, blend));
            }
        };
        for (cwp, &sixteenths) in (0u8..).zip(query.types.cwp.iter().flatten()).skip(1) {
            let m = 4 * i64::from(sixteenths);
            let sse_q12 = blend_cost(dd, m * sde, m * m * see);
            let blend = CompoundType::Average { cwp };
            keep(
                weight,
                rd_blend_score(sse_q12, query.rate.as_ref(), blend),
                blend,
            );
        }
        let floor_bound = match query.rate {
            Some((lambda, bits)) => {
                let min_bits = [
                    query.types.masked.then_some(bits.diff),
                    query
                        .types
                        .wedge
                        .then(|| bits.wedge.iter().copied().min().unwrap_or(u32::MAX)),
                ]
                .into_iter()
                .flatten()
                .min()
                .unwrap_or(0);
                let j = (i128::from(4096 * floor) << 12)
                    + i128::from(lambda.sse_per_bit_q16()) * i128::from(min_bits);
                j.min(i128::from(i64::MAX)) as i64
            }
            None => 4096 * floor,
        };
        if floor_bound < bound {
            if query.types.wedge
                && let Some((cost, blend)) = best_wedge(
                    backend,
                    (w, h),
                    [dd, sde, see],
                    (de, ee),
                    query.rate.as_ref(),
                )
            {
                keep(wedge, cost, blend);
            }
            if query.types.masked {
                let shift = u32::from(self.workspace.info().bit_depth().bits() - 8);
                kernels().diff_mask(backend, p0, p1, shift, mask);
                let costs = mask_costs(
                    [dd, sde, see],
                    kernels().mask_moments(backend, mask, de, ee),
                );
                for (sse_q12, inverse) in costs.into_iter().zip([false, true]) {
                    let blend = CompoundType::DiffWeighted { inverse };
                    keep(
                        difference,
                        rd_blend_score(sse_q12, query.rate.as_ref(), blend),
                        blend,
                    );
                }
            }
        }
        Ok(CompoundCosts { bound, types })
    }

    /// Closed-form inter-intra smooth and wedge winners for a single-reference
    /// block (`ref_frame`, `mv`, `filter`), predicting `P_inter` once.
    pub(super) fn single_interintra_costs(
        &mut self,
        lists: Lists<'_>,
        single: (usize, MotionVector, InterpolationFilter),
        query: &InterIntraQuery,
        forced: bool,
    ) -> Result<InterIntraCosts> {
        let mut predictions = core::mem::take(&mut self.compound.predictions);
        let res = ReferenceLuma::new(self, lists).predict_into(
            single.0,
            query.rect,
            (single.1, single.2),
            &mut predictions[1],
        );
        self.compound.predictions = predictions;
        res?;
        self.interintra_costs_from_p1(query, forced)
    }

    /// Closed-form inter-intra smooth and wedge winners using `P_inter`
    /// already rendered into the reconstruction workspace (for `WARPMV`).
    pub(super) fn warp_interintra_from_workspace(
        &mut self,
        query: &InterIntraQuery,
        forced: bool,
    ) -> Result<InterIntraCosts> {
        let (x, y, w, h) = query.rect;
        let plane = self
            .workspace
            .plane(PlaneId::Y)
            .map_err(rule("warp interintra plane"))?;
        let (st, stride) = (plane.storage_size(), plane.stride_samples());
        let shown_w = w.min(st.width().saturating_sub(x));
        let shown_h = h.min(st.height().saturating_sub(y));
        if shown_w == 0 || shown_h == 0 {
            return Ok(InterIntraCosts {
                best_smooth: None,
                best_wedge: None,
            });
        }
        let mut predictions = core::mem::take(&mut self.compound.predictions);
        let p1 = front(&mut predictions[1], w * h);
        for row in 0..h {
            let src_y = y + row.min(shown_h - 1);
            let src = &plane.samples()[src_y * stride + x..][..shown_w];
            let dst = &mut p1[row * w..(row + 1) * w];
            dst[..shown_w].copy_from_slice(src);
            if shown_w < w {
                dst[shown_w..].fill(src[shown_w - 1]);
            }
        }
        self.compound.predictions = predictions;
        self.interintra_costs_from_p1(query, forced)
    }

    fn interintra_costs_from_p1(
        &mut self,
        query: &InterIntraQuery,
        forced: bool,
    ) -> Result<InterIntraCosts> {
        let (left, top, w, h) = query.rect;
        let size = dims((w, h))?;
        let rect_size = IntraRectBlockSize::new(w.ilog2() as u8, h.ilog2() as u8)
            .map_err(rule("interintra block size"))?;
        let Some(smooth_masks) = smooth_ii_masks((w, h)) else {
            return Ok(InterIntraCosts {
                best_smooth: None,
                best_wedge: None,
            });
        };
        let backend = self.backend;
        let bit_depth = self.workspace.info().bit_depth();
        let st_size = self
            .workspace
            .plane(PlaneId::Y)
            .map_err(rule("interintra plane"))?
            .storage_size();
        let mut edges_buf = CurrentFrameIntraEdges::<T>::default();
        self.workspace
            .intra_dc_edges_for_rect_into(PlaneId::Y, left, top, rect_size, &mut edges_buf)
            .map_err(rule("interintra dc edges"))?;
        let left_edge = query.avail_left.then(|| edges_buf.left_samples()).flatten();
        let above_edge = query.avail_up.then(|| edges_buf.above_samples()).flatten();
        let dc_edges = IntraDcEdges::new(left_edge, above_edge);
        let mid = 1u16 << (u32::from(bit_depth.bits()) - 1);
        let fb_left = T::try_from_u16(mid + 1).unwrap_or_default();
        let fb_above = T::try_from_u16(mid - 1).unwrap_or_default();
        let ar_corner = if let (Some(ab), Some(sy)) =
            (above_edge.filter(|s| s.len() >= w), top.checked_sub(1))
            && query.has_above_right
            && left + w < st_size.width()
            && sy < st_size.height()
        {
            let _ = ab;
            Some(
                self.workspace
                    .reconstructed_sample(PlaneId::Y, left + w, sy)
                    .map_err(rule("interintra above right"))?,
            )
        } else {
            None
        };
        let bl_corner = if let (Some(le), Some(sx)) =
            (left_edge.filter(|s| s.len() >= h), left.checked_sub(1))
            && query.has_below_left
            && sx < st_size.width()
            && top + h < st_size.height()
        {
            let _ = le;
            Some(
                self.workspace
                    .reconstructed_sample(PlaneId::Y, sx, top + h)
                    .map_err(rule("interintra below left"))?,
            )
        } else {
            None
        };
        let mut smooth_left = [T::default(); 65];
        if let Some(le) = left_edge.filter(|s| !s.is_empty()) {
            let copy_len = le.len().min(h);
            smooth_left[..copy_len].copy_from_slice(&le[..copy_len]);
            let tail = le.last().copied().unwrap_or(fb_left);
            smooth_left[copy_len..=h].fill(tail);
            if let Some(c) = bl_corner {
                smooth_left[h] = c;
            }
        } else {
            let fill = above_edge
                .and_then(|s| s.first().copied())
                .unwrap_or(fb_left);
            smooth_left[..=h].fill(fill);
        }
        let mut smooth_above = [T::default(); 65];
        if let Some(ab) = above_edge.filter(|s| !s.is_empty()) {
            let copy_len = ab.len().min(w);
            smooth_above[..copy_len].copy_from_slice(&ab[..copy_len]);
            let tail = ab.last().copied().unwrap_or(fb_above);
            smooth_above[copy_len..=w].fill(tail);
            if let Some(c) = ar_corner {
                smooth_above[w] = c;
            }
        } else {
            let fill = left_edge
                .and_then(|s| s.first().copied())
                .unwrap_or(fb_above);
            smooth_above[..=w].fill(fill);
        }
        let mut vert_fb = [T::default(); 64];
        let vert_edge = if let Some(ab) = above_edge {
            ab
        } else {
            let fill = left_edge
                .and_then(|e| e.first().copied())
                .unwrap_or(fb_above);
            vert_fb[..w].fill(fill);
            &vert_fb[..w]
        };
        let mut horiz_fb = [T::default(); 64];
        let horiz_edge = if let Some(le) = left_edge {
            le
        } else {
            let fill = above_edge
                .and_then(|e| e.first().copied())
                .unwrap_or(fb_left);
            horiz_fb[..h].fill(fill);
            &horiz_fb[..h]
        };

        let len = w * h;
        let frame = self.source.as_deref().ok_or(NO_SOURCE)?;
        let (luma, stride, ..) = frame.luma();
        let source = &luma[top * stride + left..];
        let CompoundScratch {
            predictions: [p0, p1],
            de,
            ee,
            ..
        } = &mut self.compound;
        if p0.len() < len {
            p0.resize(len, T::default());
        }
        if p1.len() < len {
            p1.resize(len, T::default());
        }
        if de.len() < len {
            de.resize(len, 0);
        }
        if ee.len() < len {
            ee.resize(len, 0);
        }
        let (p0, p1) = (&mut p0[..len], &p1[..len]);
        let (de, ee) = (&mut de[..len], &mut ee[..len]);
        let w_masks = if query.reads_wedge && query.search_wedge {
            wedge_masks(backend, (w, h))
        } else {
            None
        };
        let mut moments = [[0i64; 3]; WEDGE_TYPES];
        let mut plain_limit = i64::MAX;
        let mut best_smooth: Option<(i64, u8)> = None;
        let mut best_wedge: Option<(i64, u8, u8)> = None;
        for mode in 0..4usize {
            match mode {
                0 => {
                    if query.enable_ibp && !(w == 4 && h == 4) {
                        predict_intra_ibp_dc_rect_into_with(
                            backend, bit_depth, rect_size, dc_edges, p0, w,
                        )
                        .map_err(rule("interintra ibp dc"))?;
                    } else {
                        let dc =
                            predict_intra_dc_rect_value(backend, bit_depth, rect_size, dc_edges)
                                .map_err(rule("interintra dc"))?;
                        p0.fill(dc);
                    }
                }
                1 => {
                    predict_intra_cardinal_directional_rect_into(
                        backend,
                        bit_depth,
                        rect_size,
                        IntraCardinalDirection::Vertical,
                        IntraDirectionalAngleEdges::above(vert_edge),
                        p0,
                        w,
                    )
                    .map_err(rule("interintra vertical"))?;
                }
                2 => {
                    predict_intra_cardinal_directional_rect_into(
                        backend,
                        bit_depth,
                        rect_size,
                        IntraCardinalDirection::Horizontal,
                        IntraDirectionalAngleEdges::left(horiz_edge),
                        p0,
                        w,
                    )
                    .map_err(rule("interintra horizontal"))?;
                }
                _ => {
                    predict_intra_smooth_rect_into_with(
                        backend,
                        bit_depth,
                        rect_size,
                        IntraSmoothMode::Smooth,
                        IntraSmoothEdges::new(&smooth_left[..=h], &smooth_above[..=w]),
                        p0,
                        w,
                    )
                    .map_err(rule("interintra smooth"))?;
                }
            }
            let [dd, sde, see, floor] =
                kernels().compound_terms(backend, (source, stride), (p0, p1), size, de, ee);
            if mode == 0 && !forced {
                plain_limit = (i128::from(4096 * dd) << 12).min(i128::from(i64::MAX)) as i64;
            }
            let smooth_sse_q12 = if mode == 0 {
                blend_cost(dd, 32 * sde, 1024 * see)
            } else {
                let [mde, _, mmee] =
                    kernels().mask_moments(backend, smooth_masks.mode(mode), de, ee);
                blend_cost(dd, mde, mmee)
            };
            let smooth_score = rd_ii_score(
                smooth_sse_q12,
                query.lambda,
                query.bits.smooth_delta(mode, query.sign_penalty),
            );
            let smooth_cap = best_smooth.map_or(plain_limit, |(b, _)| b);
            if smooth_score < smooth_cap {
                best_smooth = Some((smooth_score, mode as u8));
            }
            if let Some(masks) = w_masks
                && see != 0
            {
                let wedge_cap = best_wedge.map_or(plain_limit, |(b, ..)| b);
                let floor_score = rd_ii_score(
                    4096 * floor,
                    query.lambda,
                    query.bits.min_wedge_delta(mode, query.sign_penalty),
                );
                if floor_score < wedge_cap {
                    kernels().wedge_moments(
                        backend,
                        masks.cells.as_chunks().0,
                        (w, h),
                        (de, ee),
                        &mut moments,
                    );
                    let top_k = if (w, h) == (8, 8) { 1 } else { 4 };
                    let mut top = [(i64::MAX, 0usize); 4];
                    for (index, mom) in moments.iter().enumerate() {
                        let sse_q12 = blend_cost(dd, mom[0], mom[2]);
                        let score = rd_ii_score(
                            sse_q12,
                            query.lambda,
                            query
                                .bits
                                .wedge_delta(mode, index as u8, query.sign_penalty),
                        );
                        if score < top[top_k - 1].0 {
                            top[top_k - 1] = (score, index);
                            let mut i = top_k - 1;
                            while i > 0 && top[i].0 < top[i - 1].0 {
                                top.swap(i, i - 1);
                                i -= 1;
                            }
                        }
                    }
                    for &(approx, index) in &top[..top_k] {
                        if approx == i64::MAX {
                            break;
                        }
                        let Some(mask) = masks.samples.chunks_exact(len).nth(index) else {
                            continue;
                        };
                        let [mde, _, mmee] = kernels().mask_moments(backend, mask, de, ee);
                        let sse_q12 = blend_cost(dd, mde, mmee);
                        let idx = index as u8;
                        let score = rd_ii_score(
                            sse_q12,
                            query.lambda,
                            query.bits.wedge_delta(mode, idx, query.sign_penalty),
                        );
                        let cap = best_wedge.map_or(plain_limit, |(b, ..)| b);
                        if score < cap {
                            best_wedge = Some((score, mode as u8, idx));
                        }
                    }
                }
            }
        }
        Ok(InterIntraCosts {
            best_smooth,
            best_wedge,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::{ChromaFormatIdc, MAX_CWP_NUM};
    use super::*;
    use crate::config::Config;
    use crate::frame::{SourceFrame, by_depth};
    use crate::padded_source::Source;
    use crate::test_support::Rng;
    use splot_recon::{BitDepth, PixelFormat};

    /// The first cheapest type of each family and every bound equal the
    /// squared error of the blend the decoder's mask or weight gives
    /// (§ 7.13.3.14, § 7.13.3.27, § 7.13.3.28), on blocks inside a frame and
    /// across its edges. The wedge is the cheapest only in the 8x8 block, where
    /// its ranking is exact.
    #[test]
    fn costs_equal_the_blend_error() {
        for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
            check_costs(bit_depth);
        }
    }

    fn check_costs(bit_depth: BitDepth) {
        let (width, height) = (45, 30);
        let mut config = Config::new(width, height);
        (config.chroma, config.bit_depth) = (PixelFormat::Monochrome, bit_depth);
        let shift = u32::from(bit_depth.bits()) - 8;
        let mut rng = Rng::new(3);
        let mut next = |from: u64, range: u64| ((from + rng.below(range)) >> (2 - shift)) as u16;
        let (width, height) = (width as usize, height as usize);
        let luma: Vec<u16> = (0..width * height).map(|_| next(200, 600)).collect();
        let frame = SourceFrame::new(&config, 0, [luma.clone(), Vec::new(), Vec::new()]).unwrap();
        let idc = ChromaFormatIdc::Monochrome;
        let mut tile = super::super::tests::tile((width, height), idc, config.bit_depth);
        let padded = Source::new(&frame, config.chroma, width + 67, height + 66);
        tile.set_source(&padded).unwrap();
        let weights: [i16; MAX_CWP_NUM as usize] = [8, 12, 4, 20, -4];
        for rect in [
            (16, 8, 8, 8),
            (8, 4, 16, 8),
            (32, 8, 8, 16),
            (40, 16, 16, 32),
            (0, 24, 32, 8),
        ] {
            let (left, top, w, h) = rect;
            let predictions = [(0, 1024), (300, 500)]
                .map(|(from, range)| (0..w * h).map(|_| next(from, range)).collect::<Vec<_>>());
            let blend = |weight: &dyn Fn(usize) -> i64, counts: &dyn Fn(bool) -> bool| -> i64 {
                let error = |i: usize| {
                    let (col, row) = (left + i % w, top + i / w);
                    let source = luma[row.min(height - 1) * width + col.min(width - 1)];
                    let [p0, p1] = [0, 1].map(|list: usize| i64::from(predictions[list][i]));
                    let blend = weight(i) * p0 + (64 - weight(i)) * p1;
                    let counted = counts(col < width && row < height);
                    i64::from(counted) * (64 * i64::from(source) - blend).pow(2)
                };
                (0..w * h).map(error).sum()
            };
            let all = |_| true;
            let (average, hidden) = (blend(&|_| 32, &all), blend(&|_| 32, &|shown| !shown));
            by_depth!(&mut tile, tile => {
                let typed = |&sample: &u16| ReconSample::try_from_u16(sample).unwrap();
                tile.compound.predictions =
                    predictions.each_ref().map(|list| list.iter().map(typed).collect());
            });
            let types = CompoundTypes {
                masked: true,
                wedge: true,
                cwp: Some(weights),
            };
            let mut costs = |bound| {
                let query = CompoundQuery {
                    rect,
                    lists: [(0, MotionVector::default()); 2],
                    filter: InterpolationFilter::EightTap,
                    types,
                    bound,
                    rate: None,
                    allow_imp_msk: false,
                    scaled: [false; 2],
                };
                by_depth!(&mut tile, tile => tile.scratch_costs(&query).unwrap())
            };
            let weighted = (1..MAX_CWP_NUM).map(|cwp| {
                let m = 4 * i64::from(weights[usize::from(cwp)]);
                (blend(&|_| m, &all), CompoundType::Average { cwp })
            });
            let signs = [false, true];
            let wedge = |index: u8, sign: bool| {
                let rows = splot_recon::wedge_mask_rows(w, h, usize::from(index), sign).unwrap();
                let mask: Vec<u8> = rows.flatten().copied().collect();
                let cost = blend(&|i| i64::from(mask[i]), &all);
                (cost, CompoundType::Wedge { index, sign })
            };
            let wedges =
                (0..WEDGE_TYPES as u8).flat_map(|index| signs.map(|sign| wedge(index, sign)));
            let differences = signs.map(|inverse| {
                let mask = |i: usize| {
                    let difference = predictions[0][i].abs_diff(predictions[1][i]);
                    let m = (38 + i64::from(difference >> shift) / 16).min(64);
                    if inverse { 64 - m } else { m }
                };
                (blend(&mask, &all), CompoundType::DiffWeighted { inverse })
            });
            let best = [
                weighted.min_by_key(|&(cost, _)| cost),
                wedges.min_by_key(|&(cost, _)| cost),
                differences.into_iter().min_by_key(|&(cost, _)| cost),
            ];
            for (bound, expected) in [
                (CompoundBound::Average, average),
                (CompoundBound::Refined(1 << 30), (4096 << 30) + hidden),
                (CompoundBound::Refined(900), 4096 * 900 + hidden),
                (CompoundBound::Either(1 << 30), average),
                (CompoundBound::Either(900), 4096 * 900 + hidden),
            ] {
                let costs = costs(bound);
                assert_eq!(costs.bound, expected, "{rect:?} {bound:?}");
                let mut best = best.map(|best| best.filter(|&(cost, _)| cost < expected));
                if (w, h) != (8, 8) {
                    best[1] = costs.types[1].map(|(_, blend)| match blend {
                        CompoundType::Wedge { index, sign } => wedge(index, sign),
                        other => panic!("{other:?} is not a wedge"),
                    });
                }
                assert_eq!(costs.types, best, "{rect:?} {bound:?}");
            }
        }
    }

    /// A 10-bit edge between two flat predictions is the blend of one wedge,
    /// which the ranking by cells finds.
    #[test]
    fn cell_ranking_finds_the_wedge_of_an_edge() {
        let backend = crate::test_simd_backend();
        for size in [(16, 16), (32, 16), (16, 64), (64, 64)] {
            let len = size.0 * size.1;
            let (p0, p1) = (vec![1023u16; len], vec![0; len]);
            let (mut de, mut ee) = (vec![0; len], vec![0; len]);
            for index in 0..WEDGE_TYPES as u8 {
                for sign in [false, true] {
                    let rows =
                        splot_recon::wedge_mask_rows(size.0, size.1, usize::from(index), sign);
                    let edge = rows.unwrap().flatten();
                    let s: Vec<u16> = edge.map(|&m| (u32::from(m) * 1023 / 64) as u16).collect();
                    let (source, dims) = ((&s[..], size.0), dims(size).unwrap());
                    let [dd, sde, see, _] = kernels().compound_terms(
                        backend,
                        source,
                        (&p0, &p1),
                        dims,
                        &mut de,
                        &mut ee,
                    );
                    let totals = [dd, sde, see];
                    let masks = wedge_masks(backend, size)
                        .unwrap()
                        .samples
                        .chunks_exact(len);
                    let exact = masks
                        .flat_map(|mask| {
                            mask_costs(totals, kernels().mask_moments(backend, mask, &de, &ee))
                        })
                        .min();
                    let (cost, wedge) =
                        best_wedge(backend, size, totals, (&de, &ee), None).unwrap();
                    assert_eq!(wedge, CompoundType::Wedge { index, sign }, "{size:?}");
                    assert_eq!(Some(cost), exact);
                }
            }
        }
    }

    #[test]
    fn rate_aware_compound_costs_prefers_lower_rd_blend() {
        let mut config = Config::new(16, 16);
        (config.chroma, config.bit_depth) = (PixelFormat::Monochrome, BitDepth::Eight);
        let luma: Vec<u16> = vec![128; 256];
        let frame = SourceFrame::new(&config, 0, [luma, Vec::new(), Vec::new()]).unwrap();
        let mut tile =
            super::super::tests::tile((16, 16), ChromaFormatIdc::Monochrome, BitDepth::Eight);
        let padded = Source::new(&frame, config.chroma, 16, 16);
        tile.set_source(&padded).unwrap();
        let p0 = vec![127u16; 256];
        let p1 = vec![129u16; 256];
        by_depth!(&mut tile, tile => {
            let typed = |&s: &u16| ReconSample::try_from_u16(s).unwrap();
            tile.compound.predictions = [&p0, &p1].map(|v| v.iter().map(typed).collect());
        });
        let mut bits = CompoundBlendBits {
            average: 256,
            cwp: [256, 2560, 2560, 2560, 2560],
            diff: 2560,
            wedge: [2560; 68],
            optflow_delta: 0,
        };
        let lambda = Lambda::from_qindex(180, BitDepth::Eight).unwrap();
        let query = CompoundQuery {
            rect: (0, 0, 16, 16),
            lists: [(0, MotionVector::default()); 2],
            filter: InterpolationFilter::EightTap,
            types: CompoundTypes {
                masked: true,
                wedge: true,
                cwp: Some([8, 12, 4, 20, -4]),
            },
            bound: CompoundBound::Average,
            rate: Some((lambda, bits)),
            allow_imp_msk: false,
            scaled: [false; 2],
        };
        let high_rate = by_depth!(&mut tile, tile => tile.scratch_costs(&query).unwrap());
        assert_eq!(high_rate.types[0].map(|x| x.1), None);
        bits.cwp[1] = 0;
        let zero_cwp_rate = CompoundQuery {
            rate: Some((lambda, bits)),
            ..query
        };
        let priced = by_depth!(&mut tile, tile => tile.scratch_costs(&zero_cwp_rate).unwrap());
        assert!(priced.types[0].is_some());
    }

    #[test]
    fn implicit_mask_border_bound_matches_decoded_mask() {
        let mut config = Config::new(32, 32);
        (config.chroma, config.bit_depth) = (PixelFormat::Monochrome, BitDepth::Eight);
        let luma: Vec<u16> = (0..1024).map(|i| 40 + (i % 150) as u16).collect();
        let frame = SourceFrame::new(&config, 0, [luma.clone(), Vec::new(), Vec::new()]).unwrap();
        let mut tile =
            super::super::tests::tile((32, 32), ChromaFormatIdc::Monochrome, BitDepth::Eight);
        let padded = Source::new(&frame, config.chroma, 32, 32);
        tile.set_source(&padded).unwrap();
        let (p0, p1) = (vec![50u16; 64], vec![200u16; 64]);
        by_depth!(&mut tile, tile => {
            let typed = |&s: &u16| ReconSample::try_from_u16(s).unwrap();
            tile.compound.predictions = [&p0, &p1].map(|v| v.iter().map(typed).collect());
        });
        let query = CompoundQuery {
            rect: (0, 0, 8, 8),
            lists: [
                (0, MotionVector { row: 0, col: -32 }),
                (1, MotionVector { row: 0, col: 0 }),
            ],
            filter: InterpolationFilter::EightTap,
            types: CompoundTypes::default(),
            bound: CompoundBound::Average,
            rate: None,
            allow_imp_msk: true,
            scaled: [false; 2],
        };
        let costs = by_depth!(&mut tile, tile => tile.scratch_costs(&query).unwrap());
        let expected: i64 = (0..64)
            .map(|i| {
                let (c, r) = (i % 8, i / 8);
                let m = if c < 4 { 0 } else { 32 };
                let s = i64::from(luma[r * 32 + c]);
                (64 * s - (m * i64::from(p0[i]) + (64 - m) * i64::from(p1[i]))).pow(2)
            })
            .sum();
        assert_eq!(costs.bound, expected);
    }

    #[test]
    fn interintra_costs_match_decoder_blend_and_margins() {
        for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
            check_interintra_parity(bit_depth);
        }
    }

    fn check_interintra_parity(bit_depth: BitDepth) {
        let (w_us, h_us) = (48usize, 32usize);
        let shift = u32::from(bit_depth.bits()) - 8;
        let mut rng = Rng::new(7);
        let mut next = |from: u64, range: u64| ((from + rng.below(range)) << shift) as u16;
        let luma: Vec<u16> = (0..w_us * h_us).map(|_| next(30, 180)).collect();
        let mut tile = crate::encoder_syntax::Samples::with_luma(&luma, w_us, bit_depth);
        let lambda = Lambda::from_qindex(140, bit_depth).unwrap();
        let mut bits = InterIntraBlendBits {
            flag_delta: 400,
            modes: [128, 320, 480, 640],
            wedge_off: 160,
            wedge_on: 700,
            wedge: [1536; 68],
        };
        bits.wedge[17] = 256;
        let recon: Vec<u16> = (0..w_us * h_us)
            .map(|i| (((i / w_us) * 13 + (i % w_us) * 7 + 40) % 190) as u16)
            .map(|v| v << shift)
            .collect();
        tile.write_plane(PlaneId::Y, &recon);
        for (rect, avail_up, avail_left, enable_ibp) in [
            ((16usize, 8usize, 8usize, 8usize), true, true, false),
            ((16, 8, 16, 8), true, false, true),
            ((8, 8, 8, 16), false, true, true),
            ((8, 8, 16, 16), true, true, true),
        ] {
            let (left, top, w, h) = rect;
            let p1: Vec<u16> = (0..w * h).map(|_| next(40, 160)).collect();
            let rect_size = IntraRectBlockSize::new(w.ilog2() as u8, h.ilog2() as u8).unwrap();
            let ii_weights = |mode: usize, index: u8| -> Vec<i64> {
                if let Some(masks) = wedge_masks(crate::test_simd_backend(), (w, h))
                    && mode >= 4
                {
                    let len = w * h;
                    return masks.samples[usize::from(index) * len..(usize::from(index) + 1) * len]
                        .iter()
                        .map(|&m| i64::from(m))
                        .collect();
                }
                if mode == 0 {
                    return vec![32; w * h];
                }
                let masks = smooth_ii_masks((w, h)).unwrap();
                masks.mode(mode).iter().map(|&m| i64::from(m)).collect()
            };
            let mut intra_bufs = Vec::new();
            by_depth!(&mut tile, tile => {
                let typed = |&s: &u16| ReconSample::try_from_u16(s).unwrap();
                tile.compound.predictions[1] = p1.iter().map(typed).collect();
                let mut edges_buf = CurrentFrameIntraEdges::default();
                tile.workspace
                    .intra_dc_edges_for_rect_into(PlaneId::Y, left, top, rect_size, &mut edges_buf)
                    .unwrap();
                let le = avail_left.then(|| edges_buf.left_samples()).flatten();
                let ab = avail_up.then(|| edges_buf.above_samples()).flatten();
                let dc_edges = IntraDcEdges::new(le, ab);
                for mode in 0..4usize {
                    let mut p0 = vec![Default::default(); w * h];
                    match mode {
                        0 if enable_ibp => predict_intra_ibp_dc_rect_into_with(
                            tile.backend,
                            bit_depth,
                            rect_size,
                            dc_edges,
                            &mut p0,
                            w,
                        )
                        .unwrap(),
                        0 => p0.fill(
                            predict_intra_dc_rect_value(
                                tile.backend,
                                bit_depth,
                                rect_size,
                                dc_edges,
                            )
                            .unwrap(),
                        ),
                        1 => {
                            let mut fb = [Default::default(); 64];
                            let edge = ab.unwrap_or_else(|| {
                                fb[..w].fill(le.and_then(|s| s.first().copied()).unwrap());
                                &fb[..w]
                            });
                            predict_intra_cardinal_directional_rect_into(
                                tile.backend,
                                bit_depth,
                                rect_size,
                                IntraCardinalDirection::Vertical,
                                IntraDirectionalAngleEdges::above(edge),
                                &mut p0,
                                w,
                            )
                            .unwrap();
                        }
                        2 => {
                            let mut fb = [Default::default(); 64];
                            let edge = le.unwrap_or_else(|| {
                                fb[..h].fill(ab.and_then(|s| s.first().copied()).unwrap());
                                &fb[..h]
                            });
                            predict_intra_cardinal_directional_rect_into(
                                tile.backend,
                                bit_depth,
                                rect_size,
                                IntraCardinalDirection::Horizontal,
                                IntraDirectionalAngleEdges::left(edge),
                                &mut p0,
                                w,
                            )
                            .unwrap();
                        }
                        _ => {
                            let mut sl = [Default::default(); 65];
                            let mut sa = [Default::default(); 65];
                            if let Some(s) = le {
                                sl[..h].copy_from_slice(&s[..h]);
                                sl[h] = s[h - 1];
                            } else {
                                sl[..=h].fill(ab.unwrap()[0]);
                            }
                            if let Some(s) = ab {
                                sa[..w].copy_from_slice(&s[..w]);
                                sa[w] = s[w - 1];
                            } else {
                                sa[..=w].fill(le.unwrap()[0]);
                            }
                            predict_intra_smooth_rect_into_with(
                                tile.backend,
                                bit_depth,
                                rect_size,
                                IntraSmoothMode::Smooth,
                                IntraSmoothEdges::new(&sl[..=h], &sa[..=w]),
                                &mut p0,
                                w,
                            )
                            .unwrap();
                        }
                    }
                    intra_bufs.push(p0.iter().map(|s| s.to_u16()).collect::<Vec<_>>());
                }
            });
            let query = InterIntraQuery {
                rect,
                avail_up,
                avail_left,
                has_above_right: false,
                has_below_left: false,
                enable_ibp,
                search_wedge: true,
                reads_wedge: true,
                sign_penalty: 128,
                lambda,
                bits,
            };
            let forced_costs = by_depth!(&mut tile, tile => {
                tile.interintra_costs_from_p1(&query, true).unwrap()
            });
            let exact_score = |mode: usize, index: Option<u8>| -> i64 {
                let mask = ii_weights(mode + usize::from(index.is_some()) * 4, index.unwrap_or(0));
                let sse_q12: i64 = (0..w * h)
                    .map(|i| {
                        let (row, col) = (top + i / w, left + i % w);
                        let src = i64::from(luma[row * w_us + col]);
                        let blend = mask[i] * i64::from(intra_bufs[mode][i])
                            + (64 - mask[i]) * i64::from(p1[i]);
                        (64 * src - blend).pow(2)
                    })
                    .sum();
                let delta = match index {
                    None => bits.smooth_delta(mode, 128),
                    Some(idx) => bits.wedge_delta(mode, idx, 128),
                };
                rd_ii_score(sse_q12, lambda, delta)
            };
            let best_smooth = (0..4usize)
                .map(|m| (exact_score(m, None), m as u8))
                .min()
                .unwrap();
            assert_eq!(forced_costs.best_smooth, Some(best_smooth), "{rect:?}");
            if (w, h) == (8, 8) {
                let best_wedge = (0..4usize)
                    .flat_map(|m| (0..68u8).map(move |i| (exact_score(m, Some(i)), m as u8, i)))
                    .min()
                    .unwrap();
                assert_eq!(forced_costs.best_wedge, Some(best_wedge), "{rect:?}");
            } else if let Some((sc, m, idx)) = forced_costs.best_wedge {
                assert_eq!(sc, exact_score(usize::from(m), Some(idx)), "{rect:?}");
            }
            let unforced_costs = by_depth!(&mut tile, tile => {
                tile.interintra_costs_from_p1(&query, false).unwrap()
            });
            let dd: i64 = (0..w * h)
                .map(|i| {
                    let (row, col) = (top + i / w, left + i % w);
                    (i64::from(luma[row * w_us + col]) - i64::from(p1[i])).pow(2)
                })
                .sum();
            let plain_limit = (i128::from(4096 * dd) << 12).min(i128::from(i64::MAX)) as i64;
            assert_eq!(
                unforced_costs.best_smooth,
                (best_smooth.0 < plain_limit).then_some(best_smooth)
            );
            if let Some((sc, m, idx)) = unforced_costs.best_wedge {
                assert!(sc < plain_limit, "{rect:?} {sc} >= {plain_limit}");
                assert_eq!(sc, exact_score(usize::from(m), Some(idx)), "{rect:?}");
            }
        }
    }

    /// Implicit boundary blending (`allow_imp = true`) masks only samples
    /// outside `[0, storage_w) x [0, storage_h)` (`MiCols * 4 x MiRows * 4`),
    /// keeping padded alignment columns `[frame_w, storage_w)` unmasked.
    #[test]
    fn implicit_mask_border_blend_matches_storage_luma_bounds() {
        for bit_depth in [BitDepth::Eight, BitDepth::Ten] {
            let shift = usize::from(bit_depth.bits() - 8);
            let (width, height) = (34usize, 26usize);
            let mut config = Config::new(width as u32, height as u32);
            config.chroma = PixelFormat::Monochrome;
            config.bit_depth = bit_depth;
            let mut rng = Rng::new(7);
            let mut next =
                |from: u64, range: u64| ((from + rng.below(range)) >> (2 - shift)) as u16;
            let luma: Vec<u16> = (0..width * height).map(|_| next(200, 600)).collect();
            let frame =
                SourceFrame::new(&config, 0, [luma.clone(), Vec::new(), Vec::new()]).unwrap();
            let mut tile = super::super::tests::tile(
                (width, height),
                ChromaFormatIdc::Monochrome,
                config.bit_depth,
            );
            let padded = Source::new(&frame, config.chroma, width + 67, height + 66);
            tile.set_source(&padded).unwrap();
            let storage = by_depth!(&tile, tile => tile.workspace.info().storage_luma_size());
            let (sw, sh) = (storage.width(), storage.height());
            assert!(
                (sw, sh) == (40, 32),
                "expected 8x8 storage alignment, got {sw}x{sh}"
            );

            let rect = (16, 8, 16, 16);
            let (left, top, w, h) = rect;
            let len = w * h;
            let predictions = [(0, 1024), (300, 500)]
                .map(|(from, range)| (0..len).map(|_| next(from, range)).collect::<Vec<_>>());
            by_depth!(&mut tile, tile => {
                let typed = |&sample: &u16| ReconSample::try_from_u16(sample).unwrap();
                tile.compound.predictions =
                    predictions.each_ref().map(|list| list.iter().map(typed).collect());
            });
            let mv0 = MotionVector::default();
            let mv1 = MotionVector {
                row: 0,
                col: 20 << 3,
            };
            let query = CompoundQuery {
                rect,
                lists: [(0, mv0), (1, mv1)],
                filter: InterpolationFilter::EightTap,
                types: CompoundTypes::default(),
                bound: CompoundBound::Average,
                rate: None,
                allow_imp_msk: true,
                scaled: [false; 2],
            };
            let got = by_depth!(&mut tile, tile => tile.scratch_costs(&query).unwrap());
            let mut expected = 0i64;
            for idx in 0..len {
                let (col, row) = (left + idx % w, top + idx / w);
                let src = luma[row.min(height - 1) * width + col.min(width - 1)];
                let in1 = row < sh && (col + 20) < sw;
                let weight = if in1 { 32 } else { 64 };
                let [p0, p1] = [0, 1].map(|k| i64::from(predictions[k][idx]));
                let pred = weight * p0 + (64 - weight) * p1;
                expected += (64 * i64::from(src) - pred).pow(2);
            }
            assert_eq!(got.bound, expected, "{bit_depth:?}");
        }
    }
}
