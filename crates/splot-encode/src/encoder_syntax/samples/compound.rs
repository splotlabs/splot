// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The compound types of a block in closed form (§ 5.20.7.16, § 5.20.7.6
//! `cwp_idx`): its two single-reference predictions are made once, and every
//! `cwp_idx` weight, wedge with both signs and difference-weighted mask with
//! both `mask_type` values is scored from their per-sample terms
//! ([`crate::kernels::compound`]).

use std::sync::OnceLock;

use splot_recon::{InterpolationFilter, ReconSample};

use super::super::compound::CompoundTypes;
use super::super::inter::INTRA_FRAME;
use super::super::{CompoundType, IntraTileSyntax, MotionVector};
use super::{Lists, NO_SOURCE, TileSamples, dims, kernels, rule, visible_sse};
use crate::tile_writer::Result;

/// `MAX_WEDGE_TYPES`: the `WedgeIndex` values of `Wedge_Angle_Dist_2_Index`
/// (§ 5.20.7.18).
const WEDGE_TYPES: usize = 68;
/// Luma block sides with wedge masks: 8, 16, 32 and 64.
const WEDGE_SIDES: usize = 4;

/// The § 7.13.3.27 wedge masks of each block size with `wedge_sign = 0`,
/// `WEDGE_TYPES` row-major masks per size, built on first use.
static WEDGE_MASKS: [OnceLock<Option<Box<[u8]>>>; WEDGE_SIDES * WEDGE_SIDES] =
    [const { OnceLock::new() }; WEDGE_SIDES * WEDGE_SIDES];

/// The wedge masks of a `width`x`height` luma block, `None` for a size
/// without them.
fn wedge_masks(width: usize, height: usize) -> Option<&'static [u8]> {
    let side = |n: usize| {
        (n.is_power_of_two() && (8..=64).contains(&n)).then(|| n.trailing_zeros() as usize - 3)
    };
    let slot = side(width)? * WEDGE_SIDES + side(height)?;
    WEDGE_MASKS[slot]
        .get_or_init(|| {
            let mut masks = Vec::with_capacity(WEDGE_TYPES * width * height);
            for index in 0..WEDGE_TYPES {
                let rows = splot_recon::wedge_mask_rows(width, height, index, false).ok()?;
                masks.extend(rows.flatten());
            }
            Some(masks.into_boxed_slice())
        })
        .as_deref()
}

/// `4096` times the squared error of the blend that gives `p0` the mask
/// `m / 64` and `p1` the rest, from `Σd²` and the mask moments
/// `[Σm·de, Σm²·ee]`.
const fn blend_cost(dd: i64, mde: i64, mmee: i64) -> i64 {
    4096 * dd - 128 * mde + mmee
}

/// [`blend_cost`] of the mask `64 - m`, from the totals `Σde`, `Σee` and
/// the moments `[Σm·de, Σm·ee, Σm²·ee]` of `m`.
const fn inverse_cost(dd: i64, (sde, see): (i64, i64), [mde, mee, mmee]: [i64; 3]) -> i64 {
    blend_cost(dd, 64 * sde - mde, 4096 * see - 128 * mee + mmee)
}

/// The reused buffers of [`IntraTileSyntax::compound_costs`]: the two
/// predictions of a block, their per-sample terms and a mask.
#[derive(Default)]
pub(super) struct CompoundScratch<T> {
    predictions: [Vec<T>; 2],
    de: Vec<i32>,
    ee: Vec<i32>,
    mask: Vec<u8>,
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
}

/// `4096` times the squared luma errors of a [`CompoundQuery`].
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
        self.samples.predict_compound(inter.tile.lists(), query)?;
        self.samples.compound_costs(query)
    }
}

impl<T: ReconSample> TileSamples<T> {
    /// Puts both predictions of `query` from the references of `lists` into
    /// the scratch.
    fn predict_compound(&mut self, lists: Lists<'_>, query: &CompoundQuery) -> Result<()> {
        let mut predictions = core::mem::take(&mut self.compound.predictions);
        for (&(ref_frame, mv), out) in query.lists.iter().zip(&mut predictions) {
            self.predict_luma_into(lists, ref_frame, query.rect, (mv, query.filter), out)
                .map_err(rule("luma prediction"))?;
        }
        self.compound.predictions = predictions;
        Ok(())
    }

    /// [`IntraTileSyntax::compound_costs`] of the two predictions in the
    /// scratch.
    fn compound_costs(&mut self, query: &CompoundQuery) -> Result<CompoundCosts> {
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
        } = &mut self.compound;
        if de.len() < len {
            de.resize(len, 0);
            ee.resize(len, 0);
            mask.resize(len, 0);
        }
        let (p0, p1, mask) = (&p0[..len], &p1[..len], &mut mask[..len]);
        let (de, ee) = (&mut de[..len], &mut ee[..len]);
        let [dd, sde, see, floor] =
            kernels().compound_terms((source, stride), (p0, p1), size, de, ee);
        let average = blend_cost(dd, 32 * sde, 1024 * see);
        let refined = |sse: u64| -> Result<i64> {
            let (width, height) = frame.visible_luma()?;
            let shown = (
                w.min(width.saturating_sub(left)),
                h.min(height.saturating_sub(top)),
            );
            let mut cost = 4096 * sse.cast_signed();
            if shown != (w, h) {
                let sse = |a, b| visible_sse(a, b, (w, h), shown).map(u64::cast_signed);
                let (s, p0, p1) = ((source, stride), (p0, w), (p1, w));
                cost += average - 1024 * (2 * (sse(s, p0)? + sse(s, p1)?) - sse(p0, p1)?);
            }
            Ok(cost)
        };
        let bound = match query.bound {
            CompoundBound::Average => average,
            CompoundBound::Refined(sse) => refined(sse)?,
            CompoundBound::Either(sse) => average.min(refined(sse)?),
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
            let cost = blend_cost(dd, m * sde, m * m * see);
            keep(weight, cost, CompoundType::Average { cwp });
        }
        if 4096 * floor < bound {
            let costs = |mask: &[u8]| {
                let moments = kernels().mask_moments(mask, de, ee);
                let [mde, _, mmee] = moments;
                let inverse = inverse_cost(dd, (sde, see), moments);
                [(false, blend_cost(dd, mde, mmee)), (true, inverse)]
            };
            if query.types.wedge
                && let Some(masks) = wedge_masks(w, h)
            {
                for (index, mask) in (0u8..).zip(masks.chunks_exact(len)) {
                    for (sign, cost) in costs(mask) {
                        keep(wedge, cost, CompoundType::Wedge { index, sign });
                    }
                }
            }
            if query.types.masked {
                let shift = u32::from(self.workspace.info().bit_depth().bits() - 8);
                kernels().diff_mask(p0, p1, shift, mask);
                for (inverse, cost) in costs(mask) {
                    keep(difference, cost, CompoundType::DiffWeighted { inverse });
                }
            }
        }
        Ok(CompoundCosts { bound, types })
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::{ChromaFormatIdc, MAX_CWP_NUM};
    use super::*;
    use crate::config::Config;
    use crate::frame::SourceFrame;
    use crate::padded_source::PaddedSource;
    use crate::test_support::Rng;
    use splot_recon::{BitDepth, PixelFormat};

    /// The first cheapest type of each family and every bound equal the
    /// squared error of the blend the decoder's mask or weight gives
    /// (§ 7.13.3.14, § 7.13.3.27, § 7.13.3.28), on blocks inside a 10-bit
    /// frame and across its edges.
    #[test]
    fn costs_equal_the_blend_error() {
        let (width, height) = (45, 30);
        let mut config = Config::new(width, height);
        (config.chroma, config.bit_depth) = (PixelFormat::Monochrome, BitDepth::Ten);
        let mut rng = Rng::new(3);
        let mut next =
            |from: u64, range: u64| -> u16 { u16::try_from(from + rng.below(range)).unwrap() };
        let (width, height) = (width as usize, height as usize);
        let luma: Vec<u16> = (0..width * height).map(|_| next(200, 600)).collect();
        let frame = SourceFrame::new(&config, 0, [luma.clone(), Vec::new(), Vec::new()]).unwrap();
        let idc = ChromaFormatIdc::Monochrome;
        let mut tile = super::super::tests::tile((width, height), idc);
        let padded = PaddedSource::new(&frame, config.chroma, width + 67, height + 66);
        tile.set_source(std::sync::Arc::new(padded));
        let weights: [i16; MAX_CWP_NUM as usize] = [8, 12, 4, 20, -4];
        for rect in [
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
            tile.compound.predictions.clone_from(&predictions);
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
                };
                tile.compound_costs(&query).unwrap()
            };
            let weighted = (1..MAX_CWP_NUM).map(|cwp| {
                let m = 4 * i64::from(weights[usize::from(cwp)]);
                (blend(&|_| m, &all), CompoundType::Average { cwp })
            });
            let signs = [false, true];
            let wedges = (0..WEDGE_TYPES).flat_map(|index| {
                signs.map(|sign| {
                    let rows = splot_recon::wedge_mask_rows(w, h, index, sign).unwrap();
                    let mask: Vec<u8> = rows.flatten().copied().collect();
                    let index = index as u8;
                    let cost = blend(&|i| i64::from(mask[i]), &all);
                    (cost, CompoundType::Wedge { index, sign })
                })
            });
            let differences = signs.map(|inverse| {
                let mask = |i: usize| {
                    let difference = predictions[0][i].abs_diff(predictions[1][i]);
                    let m = (38 + i64::from(difference >> 2) / 16).min(64);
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
                let best = best.map(|best| best.filter(|&(cost, _)| cost < expected));
                assert_eq!(costs.types, best, "{rect:?} {bound:?}");
            }
        }
    }
}
