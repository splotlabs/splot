// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The compound types of a block in closed form (§ 5.20.7.16, § 5.20.7.6
//! `cwp_idx`): its two single-reference predictions are made once, and every
//! `cwp_idx` weight, wedge with both signs and difference-weighted mask with
//! both `mask_type` values is scored from their per-sample terms
//! ([`crate::kernels::compound`]), the wedges first from sums of these terms in
//! 8x8 cells of the block ([`best_wedge`]).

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

/// Cells on each side of a block in which the wedge search ranks the masks.
const CELL_SIDE: usize = 8;
const CELLS: usize = CELL_SIDE * CELL_SIDE;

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
fn wedge_masks((width, height): (usize, usize)) -> Option<&'static WedgeMasks> {
    let side = |n: usize| {
        (n.is_power_of_two() && (8..=64).contains(&n)).then(|| n.trailing_zeros() as usize - 3)
    };
    let slot = side(width)? * WEDGE_SIDES + side(height)?;
    WEDGE_MASKS[slot]
        .get_or_init(|| {
            let area = (width * height / CELLS) as i32;
            let mut samples = Vec::with_capacity(WEDGE_TYPES * width * height);
            let mut cells = Vec::with_capacity(WEDGE_TYPES * CELLS);
            for index in 0..WEDGE_TYPES {
                let rows = splot_recon::wedge_mask_rows(width, height, index, false).ok()?;
                let start = samples.len();
                samples.extend(rows.flatten());
                let mask: Vec<i32> = samples[start..].iter().map(|&m| i32::from(m)).collect();
                let sums = cell_sums((width, height), &mask);
                cells.extend(sums.map(|sum| ((sum + area / 2) / area) as u8));
            }
            Some(WedgeMasks {
                samples: samples.into_boxed_slice(),
                cells: cells.into_boxed_slice(),
            })
        })
        .as_ref()
}

/// The sum of the `width`x`height` samples of `terms` in each cell, at most
/// 64 samples: compound terms fit in `i32`.
fn cell_sums((width, height): (usize, usize), terms: &[i32]) -> [i32; CELLS] {
    let mut sums = [0; CELLS];
    let bands = terms.chunks_exact(width * (height / CELL_SIDE));
    for (cells, band) in sums.chunks_exact_mut(CELL_SIDE).zip(bands) {
        for row in band.chunks_exact(width) {
            for (cell, samples) in cells.iter_mut().zip(row.chunks_exact(width / CELL_SIDE)) {
                *cell += samples.iter().sum::<i32>();
            }
        }
    }
    sums
}

/// The wedge with its sign that costs least by the cell sums of the compound
/// terms `[Σd², Σde, Σee]` and `(de, ee)` of a block, and its exact
/// [`blend_cost`]. In an 8x8 block a cell is a sample, so the choice is exact;
/// in larger ones it keeps about 98% of the squared error that the best of all
/// masks saves. `None` for a block size without wedges.
fn best_wedge(
    size: (usize, usize),
    totals: [i64; 3],
    (de, ee): (&[i32], &[i32]),
) -> Option<(i64, CompoundType)> {
    let masks = wedge_masks(size)?;
    let (cell_de, cell_ee) = (cell_sums(size, de), cell_sums(size, ee));
    let mut best = (i64::MAX, 0, false);
    for (index, cells) in masks.cells.chunks_exact(CELLS).enumerate() {
        let ranked = mask_costs(totals, kernels().mask_moments(cells, &cell_de, &cell_ee));
        for (cost, sign) in ranked.into_iter().zip([false, true]) {
            if cost < best.0 {
                best = (cost, index, sign);
            }
        }
    }
    let (_, index, sign) = best;
    let mask = masks.samples.chunks_exact(size.0 * size.1).nth(index)?;
    let exact = mask_costs(totals, kernels().mask_moments(mask, de, ee))[usize::from(sign)];
    let index = index as u8;
    Some((exact, CompoundType::Wedge { index, sign }))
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
        self.samples.compound_costs(inter.tile.lists(), query)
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
            if query.types.wedge
                && let Some((cost, blend)) = best_wedge((w, h), [dd, sde, see], (de, ee))
            {
                keep(wedge, cost, blend);
            }
            if query.types.masked {
                let shift = u32::from(self.workspace.info().bit_depth().bits() - 8);
                kernels().diff_mask(p0, p1, shift, mask);
                let costs = mask_costs([dd, sde, see], kernels().mask_moments(mask, de, ee));
                for (cost, inverse) in costs.into_iter().zip([false, true]) {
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
                    let [dd, sde, see, _] =
                        kernels().compound_terms(source, (&p0, &p1), dims, &mut de, &mut ee);
                    let totals = [dd, sde, see];
                    let masks = wedge_masks(size).unwrap().samples.chunks_exact(len);
                    let exact = masks
                        .flat_map(|mask| mask_costs(totals, kernels().mask_moments(mask, &de, &ee)))
                        .min();
                    let (cost, wedge) = best_wedge(size, totals, (&de, &ee)).unwrap();
                    assert_eq!(wedge, CompoundType::Wedge { index, sign }, "{size:?}");
                    assert_eq!(Some(cost), exact);
                }
            }
        }
    }
}
