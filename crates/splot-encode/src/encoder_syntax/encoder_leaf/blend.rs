// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Compound type syntax of encoder leaves: `comp_group_idx`, `compound_type`,
//! the wedge, `wedge_sign` and `mask_type` (§ 5.20.7.16, § 5.20.7.18), and
//! `cwp_idx` (§ 5.20.7.6), gated by the decoder's own reads.

use super::*;
use crate::rd::row_costs;
use splot_decode::codec_shared::prediction::inter::block::compound_path::{
    CWP_WEIGHTING_FACTOR, CompoundBlendInput, CompoundBlendToolConfig, CompoundCwpInput,
    compound_cwp_same_side, compound_cwp_signal_allowed, compound_group_idx_context,
    compound_reads_group_idx, wedge_bits,
};
use splot_decode::codec_shared::prediction::inter::block::warp::WEDGE_ANGLE_DIST_TO_INDEX;
use splot_decode::codec_shared::tile_payload::TileCdfSubset;
use splot_recon::InterIntraMode;

pub use splot_decode::encoder_syntax::CompoundType;
pub(crate) use splot_decode::encoder_syntax::MAX_CWP_NUM;

/// Cached Q8 symbol bit deltas and costs for all inter-intra candidates of one block.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct InterIntraBlendBits {
    /// Q8 cost delta `cost(inter_intra = 1) - cost(inter_intra = 0)`.
    pub(crate) flag_delta: i32,
    /// Q8 symbol costs for `interintra_mode` in `0..4`.
    pub(crate) modes: [u32; 4],
    /// Q8 symbol cost of `wedge_interintra = 0` (`0` where block omits it).
    pub(crate) wedge_off: u32,
    /// Q8 symbol cost of `wedge_interintra = 1` (`0` where block omits it).
    pub(crate) wedge_on: u32,
    /// Q8 symbol costs of each `WedgeIndex` in `0..68`.
    pub(crate) wedge: [u32; 68],
}

impl Default for InterIntraBlendBits {
    fn default() -> Self {
        Self {
            flag_delta: 0,
            modes: [0; 4],
            wedge_off: 0,
            wedge_on: 0,
            wedge: [0; 68],
        }
    }
}

impl InterIntraBlendBits {
    /// Q8 bit delta relative to the plain single-reference / warp candidate.
    pub(crate) const fn smooth_delta(self, mode: usize, sign_penalty: u32) -> i32 {
        self.flag_delta + sign_penalty as i32 + self.modes[mode] as i32 + self.wedge_off as i32
    }

    /// Q8 bit delta for wedge `index` (`sign = 0`) under `mode`.
    pub(crate) const fn wedge_delta(self, mode: usize, index: u8, sign_penalty: u32) -> i32 {
        self.flag_delta
            + sign_penalty as i32
            + self.modes[mode] as i32
            + self.wedge_on as i32
            + self.wedge[index as usize] as i32
    }

    /// Minimum Q8 bit delta across all 68 wedges under `mode`.
    pub(crate) fn min_wedge_delta(self, mode: usize, sign_penalty: u32) -> i32 {
        let min_idx = self.wedge.iter().copied().min().unwrap_or(0);
        self.flag_delta
            + sign_penalty as i32
            + self.modes[mode] as i32
            + self.wedge_on as i32
            + min_idx as i32
    }
}

/// Cached Q8 symbol bit costs for all candidate blends of one compound block.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct CompoundBlendBits {
    /// Q8 bits for `COMPOUND_AVERAGE` with `cwp = 0`.
    pub(crate) average: u32,
    /// Q8 bits for `COMPOUND_AVERAGE` with `cwp` in `0..MAX_CWP_NUM`.
    pub(crate) cwp: [u32; MAX_CWP_NUM as usize],
    /// Q8 bits for `COMPOUND_DIFFWTD`.
    pub(crate) diff: u32,
    /// Q8 bits for each `WedgeIndex` in `0..68`.
    pub(crate) wedge: [u32; 68],
    /// Q8 bit delta `cost(use_optflow = 1) - cost(use_optflow = 0)` (`0` where omitted).
    pub(crate) optflow_delta: i32,
}

impl Default for CompoundBlendBits {
    fn default() -> Self {
        Self {
            average: 0,
            cwp: [0; MAX_CWP_NUM as usize],
            diff: 0,
            wedge: [0; 68],
            optflow_delta: 0,
        }
    }
}

impl CompoundBlendBits {
    /// Q8 symbol bit cost of `blend`.
    pub(crate) const fn cost(self, blend: CompoundType) -> u32 {
        match blend {
            CompoundType::Average { cwp } => {
                if (cwp as usize) < self.cwp.len() {
                    self.cwp[cwp as usize]
                } else {
                    self.average
                }
            }
            CompoundType::DiffWeighted { .. } => self.diff,
            CompoundType::Wedge { index, .. } => {
                if (index as usize) < self.wedge.len() {
                    self.wedge[index as usize]
                } else {
                    u32::MAX
                }
            }
        }
    }
}

fn wedge_index_costs(cdfs: &mut TileCdfSubset, prefix: u32) -> Result<[u32; 68]> {
    let quad_costs = cdf_row_costs::<4>(cdfs, TileCdfSelector::WedgeQuad)?;
    let mut angle_costs = [[0u32; QUAD_WEDGE_ANGLES as usize]; 4];
    for (quad, row) in angle_costs.iter_mut().enumerate() {
        *row = cdf_row_costs::<{ QUAD_WEDGE_ANGLES as usize }>(
            cdfs,
            TileCdfSelector::WedgeAngle { quad },
        )?;
    }
    let dist1_costs = cdf_row_costs::<4>(cdfs, TileCdfSelector::WedgeDist1)?;
    let dist2_costs = cdf_row_costs::<3>(cdfs, TileCdfSelector::WedgeDist2)?;
    let mut wedge = [0u32; 68];
    for (angle, row) in (0u8..).zip(WEDGE_ANGLE_DIST_TO_INDEX) {
        let quad = usize::from(angle / QUAD_WEDGE_ANGLES);
        let base =
            prefix + quad_costs[quad] + angle_costs[quad][usize::from(angle % QUAD_WEDGE_ANGLES)];
        let dist2 = angle >= H_WEDGE_ANGLES || matches!(angle, WEDGE_90 | WEDGE_0);
        for (dist, &entry) in row.iter().enumerate() {
            if let Ok(index) = usize::try_from(entry) {
                let dist_cost = if dist2 {
                    dist2_costs[dist - 1]
                } else {
                    dist1_costs[dist]
                };
                wedge[index] = base + dist_cost;
            }
        }
    }
    Ok(wedge)
}

fn cdf_row_costs<const N: usize>(
    cdfs: &mut TileCdfSubset,
    selector: TileCdfSelector,
) -> Result<[u32; N]> {
    let row = cdfs.row_mut(selector).map_err(|_| invalid_type())?;
    let mut out = [0u32; N];
    for (dst, bits) in out.iter_mut().zip(row_costs(row)) {
        *dst = bits.0.min(u64::from(u32::MAX)) as u32;
    }
    Ok(out)
}

/// The compound type syntax the decoder reads for one compound block.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct CompoundTypeReads {
    /// The `comp_group_idx` context, where the block reads it.
    pub(crate) group_idx_ctx: Option<usize>,
    /// Whether a masked block may code `COMPOUND_WEDGE` (`Wedge_Bits != 0`).
    pub(crate) wedge: bool,
    /// `is_same_side()`, where an average block reads `cwp_idx`.
    pub(crate) cwp_same_side: Option<bool>,
}

impl CompoundTypeReads {
    /// The `Cwp_Weighting_Factor` row of the `cwp` index, where the block
    /// reads `cwp_idx`.
    pub(crate) fn cwp_weights(self) -> Option<[i16; MAX_CWP_NUM as usize]> {
        self.cwp_same_side
            .map(|same_side| CWP_WEIGHTING_FACTOR[usize::from(same_side)])
    }
}

/// One coded element of the compound type: an `S()` symbol, or with no
/// selector an `L(1)` literal.
pub(crate) type TypeSymbol = (Option<TileCdfSelector>, u8);

/// The most elements one compound type codes: `comp_group_idx`,
/// `compound_type`, three wedge symbols and `wedge_sign`.
const MAX_TYPE_SYMBOLS: usize = 6;

/// The compound type elements of one block, in coding order, without a heap
/// allocation.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TypeSymbols {
    items: [TypeSymbol; MAX_TYPE_SYMBOLS],
    len: usize,
}

impl TypeSymbols {
    fn push(&mut self, item: TypeSymbol) {
        if let Some(slot) = self.items.get_mut(self.len) {
            *slot = item;
            self.len += 1;
        }
    }
}

impl IntoIterator for TypeSymbols {
    type Item = TypeSymbol;
    type IntoIter = core::iter::Take<core::array::IntoIter<TypeSymbol, MAX_TYPE_SYMBOLS>>;

    fn into_iter(self) -> Self::IntoIter {
        self.items.into_iter().take(self.len)
    }
}

impl EncoderInterTile {
    /// Whether the sequence enables `cwp_idx` or masked compound.
    pub(super) const fn codes_compound_types(&self) -> bool {
        self.blend_tools.0
    }

    /// Whether the sequence enables `enable_imp_msk_bld`.
    pub(crate) const fn implicit_mask(&self) -> bool {
        self.blend_tools.1
    }

    /// The `COMPOUND_AVERAGE` blend of the sequence (§ 7.13.3.14).
    pub(super) const fn average_blend(&self) -> mc::CompoundBlend {
        mc::CompoundBlend::average_with_implicit_mask(self.blend_tools.1)
    }

    /// The compound type syntax the decoder reads for `compound` at
    /// `frontier` whose refinement reads `use_refinemv` as `refinemv` with
    /// `switchable` (§ 5.20.7.16, § 5.20.7.6).
    pub(super) fn compound_type_reads(
        &self,
        frontier: &DecodeBlockFrontier,
        compound: EncoderCompoundMotion,
        (refinemv, switchable): (bool, bool),
    ) -> Result<CompoundTypeReads> {
        if !self.codes_compound_types() {
            return Ok(CompoundTypeReads::default());
        }
        let (n4w, n4h) = block_size4(frontier);
        let tools = CompoundBlendToolConfig::from_sequence(&self.sequence);
        let (ref0, ref1) = compound.ref_frames;
        let input = CompoundBlendInput {
            use_optflow: compound.use_optflow,
            joint_amvd: compound.y_mode == CompoundMode::JointNew && compound.use_amvd,
            switchable_refinemv_on: refinemv && switchable,
            n4w,
            n4h,
            block_size_index: frontier.b_size.index(),
            comp_group_idx_ctx: 0,
        };
        let group_idx_ctx = if compound_reads_group_idx(tools, input) {
            let neighbour =
                block_neighbour_ctx(&self.grid, &self.block(frontier, (SINGLE_REF_FRAME0, None)));
            Some(compound_group_idx_context(
                &neighbour,
                &self.ref_facts,
                ref0,
                ref1,
            )?)
        } else {
            None
        };
        let cwp_enabled = self.sequence.inter.enable_cwp;
        let cwp = CompoundCwpInput {
            y_mode: compound.y_mode,
            jmvd_scale_mode: compound.jmvd_scale_mode,
            use_optflow: compound.use_optflow,
            use_refinemv: refinemv,
            motion_simple: !compound.local_warp,
            ref_frame0: ref0,
            ref_frame1: ref1,
            blend: mc::CompoundBlend::default(),
        };
        let cwp_same_side = compound_cwp_signal_allowed(cwp_enabled, cwp)
            .then(|| compound_cwp_same_side(&self.ref_facts, ref0, ref1))
            .transpose()?;
        Ok(CompoundTypeReads {
            group_idx_ctx,
            wedge: wedge_bits(frontier.b_size.index()) != 0,
            cwp_same_side,
        })
    }

    /// The decoder's blend of `compound` under `reads`.
    ///
    /// # Errors
    /// Returns the decoder's diagnostic for a type the block does not read.
    pub(super) fn compound_type_blend(
        &self,
        compound: EncoderCompoundMotion,
        reads: CompoundTypeReads,
    ) -> Result<mc::CompoundBlend> {
        let average = self.average_blend();
        let masked = reads.group_idx_ctx.is_some();
        match compound.blend {
            CompoundType::Average { cwp: 0 } => Ok(average),
            CompoundType::Average { cwp } if cwp < MAX_CWP_NUM => {
                let same_side = reads.cwp_same_side.ok_or_else(invalid_type)?;
                Ok(average.average_with_cwp_weight(
                    CWP_WEIGHTING_FACTOR[usize::from(same_side)][usize::from(cwp)],
                ))
            }
            CompoundType::Wedge { index, sign } if masked && reads.wedge => {
                wedge_position(index)?;
                Ok(mc::CompoundBlend::Wedge { index, sign })
            }
            CompoundType::DiffWeighted { inverse } if masked => {
                Ok(mc::CompoundBlend::DiffWeighted { inverse })
            }
            _ => Err(invalid_type()),
        }
    }

    /// The compound elements after refinement has validated the blend and its reads.
    pub(crate) fn compound_type_symbols(
        &self,
        compound: EncoderCompoundMotion,
        reads: CompoundTypeReads,
    ) -> Result<TypeSymbols> {
        let mut out = TypeSymbols::default();
        if !self.codes_compound_types() {
            return Ok(out);
        }
        if let Some(ctx) = reads.group_idx_ctx {
            let masked = !matches!(compound.blend, CompoundType::Average { .. });
            out.push((
                Some(TileCdfSelector::CompGroupIdx { ctx }),
                u8::from(masked),
            ));
        }
        match compound.blend {
            CompoundType::Average { cwp } => {
                if reads.cwp_same_side.is_some() {
                    for idx in 0..usize::from(MAX_CWP_NUM - 1) {
                        let more = idx < usize::from(cwp);
                        out.push((Some(TileCdfSelector::CwpIdx { idx }), u8::from(more)));
                        if !more {
                            break;
                        }
                    }
                }
            }
            CompoundType::Wedge { index, sign } => {
                out.push((Some(TileCdfSelector::CompoundType), 0));
                wedge_symbols(&mut out, index)?;
                out.push((None, u8::from(sign)));
            }
            CompoundType::DiffWeighted { inverse } => {
                if reads.wedge {
                    out.push((Some(TileCdfSelector::CompoundType), 1));
                }
                out.push((None, u8::from(inverse)));
            }
        }
        Ok(out)
    }

    /// Q8 symbol bit cost of `compound`'s blend under `reads` without mutating `cdfs`.
    #[cfg(test)]
    pub(crate) fn compound_type_bits(
        &self,
        cdfs: &mut TileCdfSubset,
        compound: EncoderCompoundMotion,
        reads: CompoundTypeReads,
    ) -> Result<crate::rd::Bits> {
        let mut bits = crate::rd::Bits::default();
        for (selector, value) in self.compound_type_symbols(compound, reads)? {
            bits = match selector {
                Some(selector) => {
                    let row = cdfs.row_mut(selector).map_err(|_| invalid_type())?;
                    bits + crate::rd::symbol_cost(row, usize::from(value))
                }
                None => bits + crate::rd::Bits::whole(1),
            };
        }
        Ok(bits)
    }

    /// Cached Q8 symbol bit costs of all blend candidates under `reads` without
    /// heap allocation or mutating `cdfs`.
    pub(crate) fn compound_blend_bits(
        &self,
        cdfs: &mut TileCdfSubset,
        reads: CompoundTypeReads,
        optflow_ctx: Option<usize>,
    ) -> Result<CompoundBlendBits> {
        let optflow_delta = match optflow_ctx {
            Some(ctx) => {
                let [off, on] = cdf_row_costs::<2>(cdfs, TileCdfSelector::UseOptflow { ctx })?;
                on as i32 - off as i32
            }
            None => 0,
        };
        if !self.codes_compound_types() {
            return Ok(CompoundBlendBits {
                optflow_delta,
                ..CompoundBlendBits::default()
            });
        }
        let group = match reads.group_idx_ctx {
            Some(ctx) => cdf_row_costs::<2>(cdfs, TileCdfSelector::CompGroupIdx { ctx })?,
            None => [0, 0],
        };
        let mut cwp = [group[0]; MAX_CWP_NUM as usize];
        if reads.cwp_same_side.is_some() {
            let mut prefix = group[0];
            for idx in 0..usize::from(MAX_CWP_NUM - 1) {
                let [stop, cont] = cdf_row_costs::<2>(cdfs, TileCdfSelector::CwpIdx { idx })?;
                cwp[idx] = prefix + stop;
                prefix += cont;
            }
            cwp[usize::from(MAX_CWP_NUM) - 1] = prefix;
        }
        let mut diff = 0u32;
        let mut wedge = [0u32; 68];
        if reads.group_idx_ctx.is_some() {
            let type_costs = if reads.wedge {
                cdf_row_costs::<2>(cdfs, TileCdfSelector::CompoundType)?
            } else {
                [0, 0]
            };
            diff = group[1] + type_costs[1] + 256;
            if reads.wedge {
                wedge = wedge_index_costs(cdfs, group[1] + type_costs[0] + 256)?;
            }
        }
        Ok(CompoundBlendBits {
            average: cwp[0],
            cwp,
            diff,
            wedge,
            optflow_delta,
        })
    }
}

impl EncoderInterTile {
    /// Whether a single-reference block at `frontier` reads `inter_intra`,
    /// and whether it reads `wedge_interintra` (§ 5.20.7.14, § 5.20.7.15).
    pub(crate) fn interintra_reads(&self, frontier: &DecodeBlockFrontier) -> (bool, bool) {
        let (n4w, n4h) = block_size4(frontier);
        let b_size = frontier.b_size.index();
        let enabled = self
            .core
            .inter
            .as_ref()
            .and_then(|inter| inter.frame_enabled_motion_modes)
            .is_some_and(|modes| modes[splot_core::headers::frame::INTERINTRA]);
        let reads = enabled && b_size >= super::BLOCK_8X8 && n4w.max(n4h) <= super::CHUNK_64_N4;
        (reads, reads && super::WEDGE_USED_BY_BSIZE[b_size])
    }

    /// Whether a `WARPMV` candidate at `frontier` reads `warp_inter_intra`,
    /// and whether it reads `wedge_interintra` (§ 5.20.7.15).
    pub(crate) fn warp_interintra_reads(frontier: &DecodeBlockFrontier) -> (bool, bool) {
        let (n4w, n4h) = block_size4(frontier);
        let b_size = frontier.b_size.index();
        let reads = n4w >= 2 && n4h >= 2 && n4w.max(n4h) <= super::CHUNK_64_N4;
        (reads, reads && super::WEDGE_USED_BY_BSIZE[b_size])
    }

    /// Cached Q8 symbol bit costs of all inter-intra candidates at `frontier`
    /// without heap allocation or mutating `cdfs`.
    pub(crate) fn interintra_blend_bits(
        &self,
        cdfs: &mut TileCdfSubset,
        frontier: &DecodeBlockFrontier,
        is_warp: bool,
        search_wedge: bool,
    ) -> Result<Option<(InterIntraBlendBits, bool)>> {
        let (reads, reads_wedge) = if is_warp {
            Self::warp_interintra_reads(frontier)
        } else {
            self.interintra_reads(frontier)
        };
        if !reads {
            return Ok(None);
        }
        let bsize_group = usize::from(super::SIZE_GROUP_LOOKUP[frontier.b_size.index()]);
        let flag = cdf_row_costs::<2>(
            cdfs,
            if is_warp {
                TileCdfSelector::WarpInterIntra { bsize_group }
            } else {
                TileCdfSelector::InterIntra { bsize_group }
            },
        )?;
        let modes = cdf_row_costs::<4>(cdfs, TileCdfSelector::InterIntraMode { bsize_group })?;
        let (wedge_off, wedge_on, wedge) = if reads_wedge {
            let [off, on] = cdf_row_costs::<2>(cdfs, TileCdfSelector::WedgeInterIntra)?;
            let wedge = if search_wedge {
                wedge_index_costs(cdfs, 0)?
            } else {
                [0; 68]
            };
            (off, on, wedge)
        } else {
            (0, 0, [0; 68])
        };
        Ok(Some((
            InterIntraBlendBits {
                flag_delta: flag[1] as i32 - flag[0] as i32,
                modes,
                wedge_off,
                wedge_on,
                wedge,
            },
            reads_wedge,
        )))
    }

    /// Pushes the `inter_intra`, `interintra_mode`, `wedge_interintra` and
    /// wedge symbols of a single-reference block at `frontier` with
    /// `interintra` (§ 5.20.7.15).
    ///
    /// # Errors
    /// Returns the decoder's diagnostic for an inter-intra block the decoder
    /// does not read.
    pub(super) fn interintra_symbols(
        &self,
        out: &mut Vec<(TileCdfSelector, u8)>,
        frontier: &DecodeBlockFrontier,
        interintra: Option<InterIntraPrediction>,
    ) -> Result<()> {
        let (reads, reads_wedge) = self.interintra_reads(frontier);
        if !reads {
            return match interintra {
                Some(_) => Err(invalid_type()),
                None => Ok(()),
            };
        }
        let bsize_group = usize::from(super::SIZE_GROUP_LOOKUP[frontier.b_size.index()]);
        out.push((
            TileCdfSelector::InterIntra { bsize_group },
            u8::from(interintra.is_some()),
        ));
        match interintra {
            Some(prediction) => interintra_tail(out, bsize_group, reads_wedge, prediction),
            None => Ok(()),
        }
    }
}

/// Pushes the `interintra_mode`, `wedge_interintra` and wedge symbols of an
/// inter-intra block after its `inter_intra` or `warp_inter_intra` flag
/// (§ 5.20.7.15).
pub(super) fn interintra_tail(
    out: &mut Vec<(TileCdfSelector, u8)>,
    bsize_group: usize,
    reads_wedge: bool,
    prediction: InterIntraPrediction,
) -> Result<()> {
    let mode = match prediction.mode() {
        InterIntraMode::Dc => 0,
        InterIntraMode::Vertical => 1,
        InterIntraMode::Horizontal => 2,
        InterIntraMode::Smooth => 3,
    };
    out.push((TileCdfSelector::InterIntraMode { bsize_group }, mode));
    let wedge = match prediction {
        InterIntraPrediction::WedgeMask { wedge_index, .. } => Some(wedge_index),
        InterIntraPrediction::SmoothMask { .. } => None,
    };
    if reads_wedge {
        out.push((TileCdfSelector::WedgeInterIntra, u8::from(wedge.is_some())));
    }
    if let Some(index) = wedge {
        if !reads_wedge {
            return Err(invalid_type());
        }
        let mut symbols = TypeSymbols::default();
        wedge_symbols(&mut symbols, index)?;
        out.extend(
            symbols
                .into_iter()
                .filter_map(|(selector, value)| selector.map(|selector| (selector, value))),
        );
    }
    Ok(())
}

impl EncoderInterTile {
    /// The § 5.20.7.6 parse input of the BAWP syntax of `single` at
    /// `frontier`.
    fn bawp_input(
        &self,
        frontier: &DecodeBlockFrontier,
        single: EncoderSingleMotion,
    ) -> Result<super::BawpParseInput> {
        let (n4w, n4h) = block_size4(frontier);
        let (avail_up, avail_left) = super::tile_neighbour_availability(
            frontier.r,
            frontier.c,
            self.tile_start.0,
            self.tile_start.1,
        );
        Ok(super::BawpParseInput {
            allow_bawp: !single.tip && self.allow_bawp(),
            reference_scaled: !single.tip
                && self.ref_facts.scaled_or_restricted(single.ref_frame)?,
            frame_is_switch: self.core.frame_type == Some(FrameType::Switch),
            single_mode: single.mode,
            use_amvd: single.use_amvd,
            n4w,
            n4h,
            has_chroma: frontier.has_chroma,
            avail_up,
            avail_left,
        })
    }

    /// The frame header's `allow_bawp`.
    pub(crate) fn allow_bawp(&self) -> bool {
        let tail = self.core.inter_tail.as_ref();
        tail.is_some_and(|tail| tail.allow_bawp)
    }

    /// Whether the single-reference block `single` at `frontier` reads
    /// `use_bawp` (§ 5.20.7.6).
    pub(crate) fn bawp_reads(
        &self,
        frontier: &DecodeBlockFrontier,
        single: EncoderSingleMotion,
    ) -> Result<bool> {
        Ok(super::bawp_signal_allowed(
            self.bawp_input(frontier, single)?,
        ))
    }

    /// Pushes the `use_bawp`, `explicit_bawp`, `explicit_bawp_scale` and
    /// `use_bawp_chroma` symbols of `single` at `frontier` (§ 5.20.7.6).
    ///
    /// # Errors
    /// Returns the decoder's diagnostic for BAWP the decoder does not read.
    pub(super) fn bawp_symbols(
        &self,
        out: &mut Vec<(TileCdfSelector, u8)>,
        frontier: &DecodeBlockFrontier,
        single: EncoderSingleMotion,
    ) -> Result<()> {
        if !self.allow_bawp() || !self.bawp_reads(frontier, single)? {
            return match single.bawp {
                Some(_) => Err(invalid_type()),
                None => Ok(()),
            };
        }
        out.push((TileCdfSelector::UseBawp, u8::from(single.bawp.is_some())));
        let Some(bawp) = single.bawp else {
            return Ok(());
        };
        let ctx = super::explicit_bawp_context(single.mode, single.use_amvd);
        out.push((
            TileCdfSelector::ExplicitBawp { ctx },
            u8::from(bawp.explicit_scale.is_some()),
        ));
        if let Some(positive) = bawp.explicit_scale {
            out.push((TileCdfSelector::ExplicitBawpScale, u8::from(positive)));
        }
        if frontier.has_chroma {
            out.push((TileCdfSelector::UseBawpChroma, u8::from(bawp.chroma)));
        } else if bawp.chroma {
            return Err(invalid_type());
        }
        Ok(())
    }

    /// Whether the BAWP template of `single` at `frontier` lies inside the
    /// luma plane and, with `chroma` (`use_bawp_chroma`), the chroma planes,
    /// as § 7.13.3.25 requires of a conformant stream.
    pub(crate) fn bawp_conformant(
        &mut self,
        frontier: &DecodeBlockFrontier,
        single: EncoderSingleMotion,
        chroma: bool,
    ) -> Result<bool> {
        let mv = self.motion_vector(frontier, single)?;
        let (n4w, n4h) = block_size4(frontier);
        let chroma = chroma && frontier.has_chroma && self.chroma != ChromaFormatIdc::Monochrome;
        let planes = [(0, 0), super::block_chroma_subsampling(self.chroma)];
        let block = BawpBlock {
            mi: (frontier.r, frontier.c),
            n4: (n4w, n4h),
            mi_size: (self.mi_rows, self.mi_cols),
        };
        Ok(planes[..=usize::from(chroma)]
            .iter()
            .all(|&subsampling| block.template_inside(subsampling, mv)))
    }

    /// The decoder's BAWP record of `single` at `frontier`
    /// (§ 7.13.3.25).
    pub(super) fn bawp_syntax(
        &self,
        frontier: &DecodeBlockFrontier,
        single: EncoderSingleMotion,
    ) -> Result<BawpSyntax> {
        let Some(bawp) = single.bawp else {
            return Ok(BawpSyntax::default());
        };
        let input = self.bawp_input(frontier, single)?;
        let syntax = BawpSyntax {
            enabled: true,
            explicit: bawp.explicit_scale.is_some(),
            explicit_scale_positive: bawp.explicit_scale.unwrap_or(false),
            list_index: super::explicit_bawp_context(single.mode, single.use_amvd) as u8,
            ref_dist_gt4: false,
            chroma: bawp.chroma && frontier.has_chroma,
            avail_up: input.avail_up,
            avail_left: input.avail_left,
        };
        Ok(self
            .ref_facts
            .bawp_with_ref_distance(syntax, single.ref_frame))
    }
}

/// A block for the § 7.13.3.25 template requirement, in luma 4x4 units:
/// its position, its size and the frame's `MiRows` and `MiCols`.
#[derive(Clone, Copy, Debug)]
struct BawpBlock {
    mi: (usize, usize),
    n4: (usize, usize),
    mi_size: (usize, usize),
}

impl BawpBlock {
    /// Whether the template of the plane with `(subX, subY)` under `mv`
    /// lies inside the plane: `refX >= 1`, `refY >= 1`,
    /// `refX + bw <= planeWidth` and `refY + bh <= planeHeight`.
    fn template_inside(self, (sx, sy): (u32, u32), mv: MotionVector) -> bool {
        let to_fullmv = splot_decode::codec_shared::prediction::inter::bawp::to_fullmv;
        let ((row, col), (n4w, n4h), (mi_rows, mi_cols)) = (self.mi, self.n4, self.mi_size);
        let plane_width = (mi_cols * MI_SIZE) as i64 >> sx;
        let plane_height = (mi_rows * MI_SIZE) as i64 >> sy;
        let x = ((col * MI_SIZE) >> sx) as i64;
        let y = ((row * MI_SIZE) >> sy) as i64;
        let bw = (plane_width - x).min(((n4w * MI_SIZE) >> sx) as i64);
        let bh = (plane_height - y).min(((n4h * MI_SIZE) >> sy) as i64);
        let ref_y = ((row * MI_SIZE) as i64 + i64::from(to_fullmv(mv.row))) >> sy;
        let ref_x = ((col * MI_SIZE) as i64 + i64::from(to_fullmv(mv.col))) >> sx;
        ref_x >= 1 && ref_y >= 1 && ref_x + bw <= plane_width && ref_y + bh <= plane_height
    }
}

/// `(wedgeAngle, wedgeDist)` of `WedgeIndex` `index` (§ 5.20.7.18).
fn wedge_position(index: u8) -> Result<(u8, u8)> {
    (0u8..)
        .zip(WEDGE_ANGLE_DIST_TO_INDEX)
        .find_map(|(angle, row)| {
            (0u8..)
                .zip(row)
                .find(|&(_, entry)| i16::from(entry) == i16::from(index))
                .map(|(dist, _)| (angle, dist))
        })
        .ok_or_else(invalid_type)
}

/// `wedge_quad`, `wedge_angle` and `wedge_dist1` or `wedge_dist2` of
/// `WedgeIndex` `index` (§ 5.20.7.18).
fn wedge_symbols(out: &mut TypeSymbols, index: u8) -> Result<()> {
    let (angle, dist) = wedge_position(index)?;
    let quad = angle / QUAD_WEDGE_ANGLES;
    out.push((Some(TileCdfSelector::WedgeQuad), quad));
    out.push((
        Some(TileCdfSelector::WedgeAngle {
            quad: usize::from(quad),
        }),
        angle % QUAD_WEDGE_ANGLES,
    ));
    if angle >= H_WEDGE_ANGLES || matches!(angle, WEDGE_90 | WEDGE_0) {
        out.push((Some(TileCdfSelector::WedgeDist2), dist - 1));
    } else {
        out.push((Some(TileCdfSelector::WedgeDist1), dist));
    }
    Ok(())
}

fn invalid_type() -> DecodeError {
    DecodeHeaderStateError::InvalidInterBlockModeState.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every `WedgeIndex` codes the `wedge_quad`, `wedge_angle` and distance
    /// symbols whose § 5.20.7.18 lookup is that index; 68 and above are
    /// refused.
    #[test]
    fn wedge_symbols_read_back_to_their_index() -> Result<()> {
        for index in 0..68u8 {
            let mut out = TypeSymbols::default();
            wedge_symbols(&mut out, index)?;
            let out: Vec<_> = out.into_iter().collect();
            assert_eq!(out.len(), 3, "{index}: {out:?}");
            let (quad, angle, (selector, dist)) = (out[0].1, out[1].1, out[2]);
            let angle = quad * QUAD_WEDGE_ANGLES + angle;
            let dist2 = selector == Some(TileCdfSelector::WedgeDist2);
            let dist = dist + u8::from(dist2);
            assert_eq!(
                dist2,
                angle >= H_WEDGE_ANGLES || matches!(angle, WEDGE_90 | WEDGE_0)
            );
            assert_eq!(
                WEDGE_ANGLE_DIST_TO_INDEX[usize::from(angle)][usize::from(dist)],
                index as i8
            );
        }
        assert!(wedge_symbols(&mut TypeSymbols::default(), 68).is_err());
        Ok(())
    }

    /// The § 7.13.3.25 template requirement at its boundaries: a 16x16 block
    /// at luma (16, 16) of a 64x48 frame accepts `refX == 1` and
    /// `refX + bw == planeWidth` (and the same for Y), refuses `refX == 0`
    /// and `refX + bw == planeWidth + 1`, in luma, 4:2:0 and 4:2:2 chroma.
    #[test]
    fn bawp_templates_stay_inside_the_plane() {
        let block = BawpBlock {
            mi: (4, 4),
            n4: (4, 4),
            mi_size: (12, 16),
        };
        let fullpel = |row: i32, col: i32| MotionVector {
            row: row * 8,
            col: col * 8,
        };
        for (sx, sy) in [(0u32, 0u32), (1, 1), (1, 0)] {
            let (x, y) = (16 >> sx, 16 >> sy);
            let (width, height) = (64 >> sx, 48 >> sy);
            let (bw, bh) = (16 >> sx, 16 >> sy);
            let shift = |plane: i32, s: u32| plane << s;
            let accepts = |dx: i32, dy: i32| {
                block.template_inside((sx, sy), fullpel(shift(dy, sy), shift(dx, sx)))
            };
            assert!(accepts(1 - x, 0) && accepts(0, 1 - y), "{sx}{sy} low edge");
            assert!(accepts(width - bw - x, 0) && accepts(0, height - bh - y));
            assert!(!accepts(-x, 0) && !accepts(0, -y), "{sx}{sy} zero");
            assert!(!accepts(width - bw - x + 1, 0) && !accepts(0, height - bh - y + 1));
        }
    }
}
