// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Luma transform partitions (§ 5.20.6.3) and luma transform types (§ 5.20.8.2)
//! of the encoder facade.
//!
//! Each choice maps to the symbols that select it by inverting the decoder's own
//! set, mapping, and geometry functions, so the facade writes exactly what the
//! decoder reads.

use splot_core::tables::conversion::{
    SIZE_TO_TX_PART_GROUP_LOOKUP, SIZE_TO_TX_TYPE_GROUP_VERT_AND_HORZ,
    SIZE_TO_TX_TYPE_GROUP_VERT_OR_HORZ, TX_SIZE_SQR,
};

use splot_decode::codec_shared::tile_payload::cdf::TileCdfSelector;
use splot_recon::SecondaryInverseTransform;

use crate::rd::coeff_rate::{EobPolicy, IstHeaderCosts, RowCaches, clamp_rate};
use crate::rd::{Bits, symbol_cost, symbol_cost_n};

use super::{
    EncoderSyntaxError, IntraTileSyntax, LeafBlock, Result, TransformBlock, TxType, rule, tx_log2,
};
use splot_decode::codec_shared::pipeline::general_intra::luma_tx_partition_context;
use splot_decode::codec_shared::prediction::inter::FixedStack;
use splot_decode::codec_shared::tile_payload::CoeffBlock;
use splot_decode::codec_shared::tile_payload::general_intra_residual::reconstruct::resolve_secondary_inverse_transform;
use splot_decode::codec_shared::tile_payload::general_intra_residual::{
    GeneralIntraResidualError, IST_DIR_SIZE, IntraIstSyntax, LumaCoeffBlock,
    LumaTransformPartitionContext, LumaTransformTypeContext, TX_SET_HIGH_32, TX_SET_HIGH_64,
    TX_SET_INTRA_2, TX_SET_WIDE_32, TX_SET_WIDE_64, TransformTool, block_size_table_usize,
    dct_forced, inter_tx_type_symbols, ist_eob_limit, long_tx_set_shape, long_tx_type_from_index,
    luma_transform_records_for_partition, luma_tx_partition_allows, md_idx_luma_tx_type,
    transform_set_from_flags,
};

pub use splot_decode::codec_shared::tile_payload::general_intra_residual::LumaTxPartition as TxPartition;

/// Every § 6.19.6.3 transform partition, in `txPartition` order.
pub const TX_PARTITIONS: [TxPartition; 8] = [
    TxPartition::None,
    TxPartition::Split,
    TxPartition::Horz,
    TxPartition::Vert,
    TxPartition::Horz4,
    TxPartition::Vert4,
    TxPartition::Horz5,
    TxPartition::Vert5,
];

/// `IST_DIR_SIZE` (§ 3): the `most_probable_stx_set` values.
pub const IST_SETS: u8 = IST_DIR_SIZE as u8;

/// `sec_tx_type` and `most_probable_stx_set` of an intra luma block (§ 5.20.8.2).
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct Ist {
    /// `sec_tx_type`, `0..=3`; `0` codes no secondary transform and ignores `set`.
    pub sec_tx_type: u8,
    /// `most_probable_stx_set`, below [`IST_SETS`].
    pub set: u8,
}

impl Ist {
    /// No secondary transform.
    pub const OFF: Self = Self {
        sec_tx_type: 0,
        set: 0,
    };

    /// The decoder's syntax of a coded `sec_tx_type`; an inter block codes no
    /// set (§ 5.20.8.2).
    pub(super) const fn syntax(self, is_inter: bool) -> Option<IntraIstSyntax> {
        if self.sec_tx_type == 0 {
            return None;
        }
        Some(IntraIstSyntax {
            sec_tx_type: self.sec_tx_type,
            most_probable_stx_set: if is_inter { None } else { Some(self.set) },
        })
    }
}

/// One symbol: its CDF and its value.
type Step = (TileCdfSelector, usize);
/// The symbols of one choice, in order; inline so trials do not allocate.
type Steps = [Option<Step>; MAX_STEPS];
/// The most symbols one transform partition or type takes.
const MAX_STEPS: usize = 3;
const NO_STEPS: Steps = [None; MAX_STEPS];
/// The distinct luma types a block can code, in symbol order.
pub(crate) type LumaTxTypes = FixedStack<TxType, 16>;

/// Adds the type of value `tx_type` when it is not in `types` yet.
fn push_new_type(types: &mut LumaTxTypes, tx_type: usize) -> Result<()> {
    let tx_type = super::intra::tx_type_from_value(tx_type)?;
    if types.contains(&tx_type) || types.try_push(tx_type) {
        Ok(())
    } else {
        Err(EncoderSyntaxError::Unsupported("transform type count"))
    }
}

/// [`LumaTxTypes`] of the single type `tx_type`.
pub(crate) fn only_type(tx_type: TxType) -> LumaTxTypes {
    let mut types = LumaTxTypes::filled(tx_type);
    types.try_push(tx_type);
    types
}

fn inline_steps(steps: &[Step]) -> Result<Steps> {
    let mut out = NO_STEPS;
    if steps.len() > MAX_STEPS {
        return Err(EncoderSyntaxError::Unsupported(
            "transform type symbol count",
        ));
    }
    for (slot, &step) in out.iter_mut().zip(steps) {
        *slot = Some(step);
    }
    Ok(out)
}

const PARTITION: &str = "transform partition";

impl IntraTileSyntax {
    /// The luma transform partitions `leaf` can code; only `None` when the frame
    /// is not `TX_MODE_SELECT` or the block codes no partition symbol.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for an invalid block size.
    pub fn luma_tx_partitions(&self, leaf: &LeafBlock) -> Result<Vec<TxPartition>> {
        let mut out = Vec::new();
        for partition in TX_PARTITIONS {
            if self.tx_partition_steps(leaf, partition)?.is_some() {
                out.push(partition);
            }
        }
        Ok(out)
    }

    /// Sends the § 5.20.6.3 symbols that select `partition` for `leaf` to `put`
    /// as `(CDF row, value)`, in the inter rows when the planned leaf is inter;
    /// an inter leaf wider or taller than 64 codes none.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Unsupported`] for a partition `leaf` cannot
    /// code, and the first error of `put`.
    pub fn code_luma_tx_partition<E: From<EncoderSyntaxError>>(
        &mut self,
        leaf: &LeafBlock,
        partition: TxPartition,
        mut put: impl FnMut(&mut [u16], usize) -> core::result::Result<(), E>,
    ) -> core::result::Result<(), E> {
        let steps =
            self.tx_partition_steps(leaf, partition)?
                .ok_or(EncoderSyntaxError::Unsupported(
                    "transform partition of this block",
                ))?;
        let fsc = self.planned_fsc();
        for (selector, value) in steps.into_iter().flatten() {
            put(
                self.tile_row(if fsc { fsc_rows(selector) } else { selector })?,
                value,
            )?;
        }
        Ok(())
    }

    /// The luma types of lossless block `tx` (§ 5.20.8.2): `DCT_DCT` when
    /// intra; when inter, `DCT_DCT` or IDTX as `lossless_inter_tx_type` 0 or 1
    /// for a 4x4 block, else an inferred IDTX. Kept out of line so the lossy
    /// type search keeps its code.
    #[cold]
    #[inline(never)]
    fn lossless_tx_types(&self, tx: &TransformBlock) -> LumaTxTypes {
        if !self.leaf_is_inter() {
            return only_type(TxType::DctDct);
        }
        if tx.tx_size != 0 {
            return only_type(TxType::Idtx);
        }
        let mut types = only_type(TxType::DctDct);
        types.try_push(TxType::Idtx);
        types
    }

    /// Whether `leaf` of a lossless frame may code `lossless_tx_size = 1`
    /// (§ 5.20.6.1): a block above `BLOCK_4X4`.
    #[must_use]
    #[inline]
    pub const fn lossless_tx_size_allowed(&self, leaf: &LeafBlock) -> bool {
        self.tools.lossless && leaf.frontier.b_size.index() > 0
    }

    /// Sets `lossless_tx_size` of the next inter or FSC leaf that a lossless
    /// frame plans; the plan takes it, so a later plan without a new call codes 0.
    pub const fn set_leaf_lossless_tx_size(&mut self, large: bool) {
        self.next_lossless_tx_size = large;
    }

    /// The [`Self::tx_partition_steps`] of a lossless `leaf`: a lossless inter
    /// or FSC leaf above `BLOCK_4X4` (index 0) codes only its planned
    /// `lossless_tx_size` (§ 5.20.6.1). Kept out of line so the lossy partition search keeps its
    /// code.
    #[cold]
    #[inline(never)]
    fn lossless_tx_partition_steps(
        &self,
        leaf: &LeafBlock,
        partition: TxPartition,
    ) -> Option<Steps> {
        let mut steps = NO_STEPS;
        let size = leaf.frontier.b_size;
        let is_inter = self.leaf_is_inter();
        if (is_inter || self.planned_fsc()) && size.index() > 0 && !leaf.is_chroma_part() {
            let selector = TileCdfSelector::LosslessTxSize {
                size_group: splot_decode::codec_shared::tile_payload::general_intra_block::lossless_tx_size_group(size),
                is_inter: usize::from(is_inter),
            };
            steps[0] = Some((selector, usize::from(self.lossless_tx_size_leaf)));
        }
        (partition == TxPartition::None).then_some(steps)
    }

    /// The luma types `tx` of the planned leaf can code when its `eob` is above
    /// one, in symbol order; only `DCT_DCT` when the type is inferred.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for a chroma block or without a planned leaf.
    pub(crate) fn allowed_luma_tx_types(&mut self, tx: &TransformBlock) -> Result<LumaTxTypes> {
        if self.planned_fsc() && !self.leaf_is_inter() {
            return Ok(only_type(TxType::Idtx));
        }
        if self.tools.lossless && tx.plane == 0 {
            return Ok(self.lossless_tx_types(tx));
        }
        self.lossy_luma_tx_types(tx, 2)
    }

    /// The type the decoder infers for luma block `tx` with `eob`, or `None`
    /// when it reads a coded type.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for a chroma block.
    pub fn inferred_luma_tx_type(
        &mut self,
        tx: &TransformBlock,
        eob: usize,
    ) -> Result<Option<TxType>> {
        if self.planned_fsc() && !self.leaf_is_inter() {
            return Ok(Some(TxType::Idtx));
        }
        if self.tools.lossless && tx.plane == 0 {
            let types = self.lossless_tx_types(tx);
            return Ok((types.len() == 1).then(|| types[0]));
        }
        let (_, forced) = self.lossy_tx_set(tx, eob)?;
        Ok(forced.then_some(TxType::DctDct))
    }

    /// The transform set of luma block `tx` with `eob` of a lossy segment, and
    /// whether the decoder infers `DCT_DCT` instead of reading a type of it.
    fn lossy_tx_set(&self, tx: &TransformBlock, eob: usize) -> Result<(usize, bool)> {
        if tx.plane != 0 {
            return Err(EncoderSyntaxError::Unsupported(
                "coded transform type of a chroma block",
            ));
        }
        let (reduced, is_inter) = (self.tools.reduced_tx_set, self.leaf_is_inter());
        let tx_set = transform_set_from_flags(reduced, false, 0, tx.tx_size, is_inter)
            .map_err(rule("transform set"))?;
        let forced = dct_forced(is_inter, 0, eob, false, reduced, tx_set);
        Ok((tx_set, forced))
    }

    pub fn code_luma_tx_type<E: From<EncoderSyntaxError>>(
        &mut self,
        tx: &TransformBlock,
        eob: usize,
        mut put: impl FnMut(&mut [u16], usize) -> core::result::Result<(), E>,
    ) -> core::result::Result<(), E> {
        let steps =
            self.luma_type_steps(tx, eob, tx.tx_type)?
                .ok_or(EncoderSyntaxError::Unsupported(
                    "luma transform type for this block and eob",
                ))?;
        for (selector, value) in steps.into_iter().flatten() {
            put(self.tile_row(selector)?, value)?;
        }
        if !self.ist_coded(tx, eob)? {
            if tx.ist.sec_tx_type != 0 {
                return Err(EncoderSyntaxError::Unsupported("IST for this block and eob").into());
            }
            return Ok(());
        }
        let ist = tx.ist;
        if ist.sec_tx_type > 3 || (ist.sec_tx_type > 0 && ist.set >= self.ist_sets(tx)?) {
            return Err(EncoderSyntaxError::Unsupported("IST type or set").into());
        }
        let is_inter = self.leaf_is_inter();
        let row = TileCdfSelector::SecTxType {
            is_inter: usize::from(is_inter),
            tx_size_sqr: tx_size_sqr(tx.tx_size)?,
        };
        put(self.tile_row(row)?, ist.sec_tx_type.into())?;
        if ist.sec_tx_type > 0 && !is_inter {
            put(self.tile_row(Self::ist_set_row(tx)?)?, ist.set.into())?;
        }
        Ok(())
    }

    /// Frozen transform-type and IST eligibility and symbol rates by `eob` for
    /// `tx`, matching [`Self::code_luma_tx_type`] bit-for-bit.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for an invalid transform size or
    /// unsupported transform type/IST state.
    #[cfg(test)]
    pub(crate) fn eob_policy(&mut self, tx: &TransformBlock) -> Result<EobPolicy> {
        if tx.plane > 0 || self.uses_fsc(tx) {
            return Ok(EobPolicy::UNCONSTRAINED);
        }
        self.without_cdf_journal(|syntax| syntax.luma_eob_policy(tx, true, None))
    }

    /// Quantizer-side EOB policy for `tx`: skips `SecTxType = 0` lookup when `tx.ist == Ist::OFF`.
    pub(crate) fn quant_eob_policy(
        &mut self,
        tx: &TransformBlock,
        cache: &mut RowCaches,
    ) -> Result<EobPolicy> {
        self.quant_eob_policy_inner::<false>(tx, cache)
    }

    /// Exact quantizer-side EOB policy for `tx`, pricing `SecTxType = 0` when IST is enabled.
    #[cold]
    #[inline(never)]
    pub(crate) fn quant_eob_policy_exact(
        &mut self,
        tx: &TransformBlock,
        cache: &mut RowCaches,
    ) -> Result<EobPolicy> {
        self.quant_eob_policy_inner::<true>(tx, cache)
    }

    #[inline]
    fn quant_eob_policy_inner<const EXACT: bool>(
        &mut self,
        tx: &TransformBlock,
        cache: &mut RowCaches,
    ) -> Result<EobPolicy> {
        if tx.plane > 0 || self.uses_fsc(tx) {
            return Ok(EobPolicy::UNCONSTRAINED);
        }
        let is_inter = self.leaf_is_inter();
        if !is_inter
            && self.tools.reduced_tx_set == 2
            && !self.tools.lossless
            && (!EXACT || !self.tools.enable_intra_ist)
            && tx.ist == Ist::OFF
            && tx.tx_type == TxType::DctDct
        {
            return Ok(EobPolicy::UNCONSTRAINED);
        }
        let compute_ist = EXACT || tx.ist != Ist::OFF;
        self.without_cdf_journal(|syntax| syntax.luma_eob_policy(tx, compute_ist, Some(cache)))
    }

    fn luma_eob_policy(
        &mut self,
        tx: &TransformBlock,
        compute_ist: bool,
        cache: Option<&mut RowCaches>,
    ) -> Result<EobPolicy> {
        let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
        let (adj_w, adj_h) = (log2_w.min(5), log2_h.min(5));
        let max_diag = (1usize << adj_w) + (1usize << adj_h) - 4;
        let is_inter_luma = self.leaf_is_inter();
        let lossy = !self.tools.lossless && !self.planned_fsc();

        let (eob_1_allowed, type_cost_eob1) = if lossy && !is_inter_luma {
            (tx.tx_type == TxType::DctDct, 0)
        } else if self
            .inferred_luma_tx_type(tx, 1)?
            .is_none_or(|t| t == tx.tx_type)
        {
            match self.luma_type_steps(tx, 1, tx.tx_type)? {
                Some(steps) => (true, self.tx_steps_cost(steps)?),
                None => (false, 0),
            }
        } else {
            (false, 0)
        };
        let type_cost_gt1 = if is_inter_luma {
            if lossy && tx.tx_type == TxType::DctDct && self.lossy_tx_set(tx, 3)?.1 {
                [0; 3]
            } else if lossy && let Some(cache) = cache {
                let costs = self.cached_inter_tx_type_costs(tx, cache)?;
                let idx = tx.tx_type as usize;
                if costs[0][idx] == u32::MAX {
                    return Err(EncoderSyntaxError::Unsupported(
                        "luma transform type for this block and eob",
                    ));
                }
                [costs[0][idx], costs[1][idx], costs[2][idx]]
            } else {
                [
                    self.primary_tx_type_cost(tx, 3)?,
                    self.primary_tx_type_cost(tx, 2)?,
                    self.primary_tx_type_cost(tx, 1usize << (adj_w + adj_h))?,
                ]
            }
        } else if lossy && tx.tx_type == TxType::DctDct && self.lossy_tx_set(tx, 2)?.1 {
            [0; 3]
        } else if lossy {
            let cost = if let Some(cache) = cache {
                self.cached_intra_tx_type_cost(tx, cache)?
            } else {
                self.primary_tx_type_cost(tx, 2)?
            };
            [cost; 3]
        } else {
            [self.primary_tx_type_cost(tx, 2)?; 3]
        };

        let ist_required = tx.ist != Ist::OFF;
        let ist_min = if is_inter_luma { 4 } else { 2 };
        let ist_enabled = if is_inter_luma {
            self.tools.enable_inter_ist
        } else {
            self.tools.enable_intra_ist
        };
        let (ist_cost, ist_min_eob, ist_max_eob) =
            if (compute_ist || ist_required) && ist_enabled && self.ist_coded(tx, ist_min)? {
                let ist = tx.ist;
                if ist.sec_tx_type > 3 || (ist.sec_tx_type > 0 && ist.set >= self.ist_sets(tx)?) {
                    return Err(EncoderSyntaxError::Unsupported("IST type or set"));
                }
                let row = TileCdfSelector::SecTxType {
                    is_inter: usize::from(is_inter_luma),
                    tx_size_sqr: tx_size_sqr(tx.tx_size)?,
                };
                let mut bits = symbol_cost_n::<4>(self.tile_row(row)?, ist.sec_tx_type.into());
                if ist.sec_tx_type > 0 && !is_inter_luma {
                    bits += symbol_cost(self.tile_row(Self::ist_set_row(tx)?)?, ist.set.into());
                }
                let max_eob =
                    ist_eob_limit(tx.tx_size, tx.tx_type as usize).map_err(rule("IST limit"))?;
                (clamp_rate(bits), ist_min, max_eob)
            } else {
                (0, usize::MAX, 0)
            };

        Ok(EobPolicy {
            eob_1_allowed,
            type_cost_eob1,
            type_cost_gt1,
            tx_width_log2: adj_w,
            max_diag,
            is_inter_luma,
            ist_cost,
            ist_min_eob,
            ist_max_eob,
            ist_required,
        })
    }

    /// Cached intra luma transform-type symbol costs for `tx` over all 16 `TxType` indices.
    pub(crate) fn cached_intra_tx_type_costs(
        &mut self,
        tx: &TransformBlock,
        cache: &mut RowCaches,
    ) -> Result<[u32; 16]> {
        let (tx_set, forced) = self.lossy_tx_set(tx, 2)?;
        if forced {
            let mut costs = [u32::MAX; 16];
            costs[TxType::DctDct as usize] = 0;
            return Ok(costs);
        }
        let context = self.planned_luma_context()?;
        let key = (tx.tx_size, tx_set, context);
        if let Some((cached_key, costs)) = cache.intra_tx_costs
            && cached_key == key
        {
            return Ok(costs);
        }
        let costs = self.intra_tx_type_costs(tx, tx_set, context)?;
        cache.intra_tx_costs = Some((key, costs));
        Ok(costs)
    }

    /// Cached inter luma transform-type symbol costs across `diag_ctx in 0..=2`.
    pub(crate) fn cached_inter_tx_type_costs(
        &mut self,
        tx: &TransformBlock,
        cache: &mut RowCaches,
    ) -> Result<[[u32; 16]; 3]> {
        let (tx_set, forced) = self.lossy_tx_set(tx, 3)?;
        if forced {
            let mut row = [u32::MAX; 16];
            row[TxType::DctDct as usize] = 0;
            return Ok([row; 3]);
        }
        let key = (tx_set, tx_size_sqr(tx.tx_size)?);
        if let Some((cached_key, costs)) = cache.inter_tx_costs
            && cached_key == key
        {
            return Ok(costs);
        }
        let costs = self.inter_tx_type_costs(tx, tx_set)?;
        cache.inter_tx_costs = Some((key, costs));
        Ok(costs)
    }

    fn cached_intra_tx_type_cost(
        &mut self,
        tx: &TransformBlock,
        cache: &mut RowCaches,
    ) -> Result<u32> {
        let costs = self.cached_intra_tx_type_costs(tx, cache)?;
        let cost = costs[tx.tx_type as usize];
        if cost == u32::MAX {
            return Err(EncoderSyntaxError::Unsupported(
                "luma transform type for this block and eob",
            ));
        }
        Ok(cost)
    }

    /// Inter luma transform-type symbol costs for `tx` across all 3 `diag_ctx` values (`[0, 1, 2]`).
    pub(crate) fn inter_tx_type_costs(
        &mut self,
        tx: &TransformBlock,
        tx_set: usize,
    ) -> Result<[[u32; 16]; 3]> {
        let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
        let (adj_w, adj_h) = (log2_w.min(5), log2_h.min(5));
        let probes = [3usize, 2, 1usize << (adj_w + adj_h)];
        let mut out = [[u32::MAX; 16]; 3];
        for (ctx, probe) in probes.into_iter().enumerate() {
            let mut row_error = None;
            let mut step_error = None;
            let mut entries = [(NO_STEPS, 0usize); 16];
            let mut count = 0usize;
            inter_tx_type_symbols(
                tx.tx_size,
                tx_set,
                probe,
                |row| {
                    self.arity(row).unwrap_or_else(|e| {
                        row_error.get_or_insert(e);
                        0
                    })
                },
                |tx_type, steps| {
                    if let Ok(kind) = super::intra::tx_type_from_value(tx_type)
                        && count < 16
                    {
                        match inline_steps(steps) {
                            Ok(s) => {
                                entries[count] = (s, kind as usize);
                                count += 1;
                            }
                            Err(e) => {
                                step_error.get_or_insert(e);
                            }
                        }
                    }
                },
            )
            .map_err(rule("transform type"))?;
            if let Some(e) = row_error.or(step_error) {
                return Err(e);
            }
            for &(steps, idx) in &entries[..count] {
                if out[ctx][idx] == u32::MAX {
                    out[ctx][idx] = self.tx_steps_cost(steps)?;
                }
            }
        }
        Ok(out)
    }

    pub(crate) fn intra_tx_type_costs(
        &mut self,
        tx: &TransformBlock,
        tx_set: usize,
        context: LumaTransformTypeContext,
    ) -> Result<[u32; 16]> {
        let mut costs = [u32::MAX; 16];
        let tx_size_sqr = tx_size_sqr(tx.tx_size)?;
        if matches!(
            tx_set,
            TX_SET_WIDE_64 | TX_SET_HIGH_64 | TX_SET_WIDE_32 | TX_SET_HIGH_32
        ) {
            let shape = long_tx_set_shape(tx_set);
            let long_side = if shape.long_side_dct_is_forced {
                [Bits::default(); 2]
            } else {
                let row = self.tile_row(TileCdfSelector::IsLongSideDct { is_inter: 0 })?;
                [symbol_cost(row, 0), symbol_cost(row, 1)]
            };
            let cdf = self.tile_row(TileCdfSelector::IntraTxTypeLong { tx_size_sqr })?;
            let arity = cdf.len().saturating_sub(1);
            for is_long_side_dct in [1, 0] {
                if shape.long_side_dct_is_forced && is_long_side_dct == 0 {
                    continue;
                }
                for index in 0..arity {
                    let kind = super::intra::tx_type_from_value(long_tx_type_from_index(
                        shape,
                        is_long_side_dct,
                        index,
                    ))?;
                    let slot = &mut costs[kind as usize];
                    if *slot == u32::MAX {
                        *slot = clamp_rate(long_side[is_long_side_dct] + symbol_cost(cdf, index));
                    }
                }
            }
        } else {
            let row = if tx_set == TX_SET_INTRA_2 {
                TileCdfSelector::IntraTxTypeSet2 { tx_size_sqr }
            } else {
                TileCdfSelector::IntraTxTypeSet1 { tx_size_sqr }
            };
            let cdf = self.tile_row(row)?;
            let arity = cdf.len().saturating_sub(1);
            for index in 0..arity {
                let tx_type = md_idx_luma_tx_type(tx.tx_size, context, index)
                    .map_err(rule("transform type"))?;
                let kind = super::intra::tx_type_from_value(tx_type)?;
                let slot = &mut costs[kind as usize];
                if *slot == u32::MAX {
                    *slot = clamp_rate(symbol_cost(cdf, index));
                }
            }
        }
        Ok(costs)
    }

    fn primary_tx_type_cost(&mut self, tx: &TransformBlock, eob: usize) -> Result<u32> {
        let steps =
            self.luma_type_steps(tx, eob, tx.tx_type)?
                .ok_or(EncoderSyntaxError::Unsupported(
                    "luma transform type for this block and eob",
                ))?;
        self.tx_steps_cost(steps)
    }

    fn tx_steps_cost(&mut self, steps: Steps) -> Result<u32> {
        let mut bits = Bits::default();
        for (selector, value) in steps.into_iter().flatten() {
            bits += symbol_cost(self.tile_row(selector)?, value);
        }
        Ok(clamp_rate(bits))
    }

    /// The `most_probable_stx_set` values luma block `tx` can code; one for
    /// an inter block, which codes none.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for an invalid transform size.
    pub fn ist_sets(&mut self, tx: &TransformBlock) -> Result<u8> {
        if self.leaf_is_inter() {
            return Ok(1);
        }
        let row = Self::ist_set_row(tx)?;
        u8::try_from(self.arity(row)?).map_err(|_| EncoderSyntaxError::Unsupported("IST sets"))
    }

    /// Frozen IST header costs (`sec_delta`, `mps`, and truncation `min_floor_bits`)
    /// matching [`Self::code_luma_tx_type`], cached per block in `cache`.
    pub(crate) fn ist_header_costs(
        &mut self,
        tx: &TransformBlock,
        ist_probe: usize,
        cache: &mut RowCaches,
    ) -> Result<IstHeaderCosts> {
        let is_inter = self.leaf_is_inter();
        if cache.sync_block(tx)
            && let Some((cached_gen, cached_type, cached_probe, cached_inter, costs)) =
                cache.ist_header
            && (cached_gen, cached_type, cached_probe, cached_inter)
                == (cache.generation(), tx.tx_type, ist_probe, is_inter)
        {
            return Ok(costs);
        }
        let costs = self.without_cdf_journal(|syntax| {
            let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
            let (adj_w, adj_h) = (log2_w.min(5), log2_h.min(5));
            let sqr = tx_size_sqr(tx.tx_size)?;
            let sec_row = syntax.tile_row(TileCdfSelector::SecTxType {
                is_inter: usize::from(is_inter),
                tx_size_sqr: sqr,
            })?;
            let sec_costs = [0, 1, 2, 3].map(|s| clamp_rate(symbol_cost(sec_row, s)));
            let sec_delta = [0, 1, 2, 3].map(|s| sec_costs[s] as i32 - sec_costs[0] as i32);
            let min_sec = sec_costs[1].min(sec_costs[2]).min(sec_costs[3]);
            let mut mps = [0u32; 7];
            let min_mps = if is_inter {
                0
            } else {
                let sets = usize::from(syntax.ist_sets(tx)?).min(7);
                let mps_row = syntax.tile_row(Self::ist_set_row(tx)?)?;
                for (sym, slot) in mps[..sets].iter_mut().enumerate() {
                    *slot = clamp_rate(symbol_cost(mps_row, sym));
                }
                mps[..sets].iter().copied().min().unwrap_or(0)
            };
            let txb_skip_nonzero = clamp_rate(symbol_cost(syntax.txb_skip_cdf(tx, false)?, 0));
            let ist_max_eob =
                ist_eob_limit(tx.tx_size, tx.tx_type as usize).map_err(rule("IST limit"))?;
            let min_tx_type = if is_inter {
                if !syntax.tools.lossless && syntax.lossy_tx_set(tx, ist_probe.max(3))?.1 {
                    0
                } else {
                    let type_costs = syntax.cached_inter_tx_type_costs(tx, cache)?;
                    let idx = tx.tx_type as usize;
                    let max_diag = (1usize << adj_w) + (1usize << adj_h) - 4;
                    let mask = (1usize << adj_w) - 1;
                    let mut reachable = [false; 3];
                    for cand_eob in ist_probe.max(2)..=ist_max_eob {
                        let p = cand_eob - 1;
                        let diag = (p & mask) + (p >> adj_w);
                        let ctx = if diag < 2 {
                            1
                        } else if diag > max_diag {
                            2
                        } else {
                            0
                        };
                        reachable[ctx] = true;
                    }
                    (0..3)
                        .filter(|&ctx| reachable[ctx] && type_costs[ctx][idx] < u32::MAX)
                        .map(|ctx| type_costs[ctx][idx])
                        .min()
                        .ok_or(EncoderSyntaxError::Unsupported(
                            "inter luma transform type for IST",
                        ))?
                }
            } else if !syntax.tools.lossless && syntax.lossy_tx_set(tx, 2)?.1 {
                0
            } else {
                syntax.cached_intra_tx_type_cost(tx, cache)?
            };
            let eob_pt_sym = |eob: usize| {
                let pt = if eob <= 2 {
                    eob
                } else {
                    (eob - 1).ilog2() as usize + 2
                };
                pt.saturating_sub(1)
            };
            let eob_pt_row = syntax.eob_pt_cdf(tx.plane, tx.tx_size)?;
            let max_sym = eob_pt_row.len().saturating_sub(2);
            let lo_sym = eob_pt_sym(ist_probe).min(max_sym);
            let hi_sym = eob_pt_sym(ist_max_eob.max(ist_probe)).min(max_sym);
            let min_eob_pt = (lo_sym..=hi_sym)
                .map(|sym| clamp_rate(symbol_cost(eob_pt_row, sym)))
                .min()
                .unwrap_or(0);
            Ok::<_, EncoderSyntaxError>(IstHeaderCosts {
                sec_delta,
                mps,
                min_floor_bits: txb_skip_nonzero + min_tx_type + min_sec + min_mps + min_eob_pt,
            })
        })?;
        cache.ist_header = Some((cache.generation(), tx.tx_type, ist_probe, is_inter, costs));
        Ok(costs)
    }

    fn ist_set_row(tx: &TransformBlock) -> Result<TileCdfSelector> {
        let (log2_w, log2_h) = tx_log2(tx.tx_size).map_err(|_| {
            rule("IST set row")(GeneralIntraResidualError::from(
                splot_decode::codec_shared::tile_payload::GeneralIntraResidualErrorKind::TransformPartitionGeometry {
                    table: "TX_WIDTH_LOG2",
                    index: tx.tx_size,
                },
            ))
        })?;
        Ok(
            if tx.tx_type == TxType::AdstAdst && log2_w >= 3 && log2_h >= 3 {
                TileCdfSelector::MostProbableStxSetAdst
            } else {
                TileCdfSelector::MostProbableStxSet
            },
        )
    }

    /// Whether luma block `tx` of the planned leaf with `eob` codes
    /// `sec_tx_type` (§ 5.20.8.2): an inter block needs `enable_inter_ist`,
    /// `DCT_DCT`, `eob > 3` and both sides at least 16.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] without a planned leaf.
    pub fn ist_coded(&self, tx: &TransformBlock, eob: usize) -> Result<bool> {
        if self.leaf_is_inter() {
            let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
            return Ok(self.tools.enable_inter_ist
                && tx.plane == 0
                && eob > 3
                && tx.tx_type == TxType::DctDct
                && log2_w.min(log2_h) >= 4
                && eob
                    <= ist_eob_limit(tx.tx_size, tx.tx_type as usize)
                        .map_err(rule("IST limit"))?);
        }
        if !self.tools.enable_intra_ist
            || tx.plane != 0
            || eob <= 1
            || !matches!(tx.tx_type, TxType::DctDct | TxType::AdstAdst)
            || self.planned_luma_context()?.y_mode().is_paeth()
        {
            return Ok(false);
        }
        Ok(eob <= ist_eob_limit(tx.tx_size, tx.tx_type as usize).map_err(rule("IST limit"))?)
    }

    /// The decoder's § 7.15.3 secondary transform of `tx` in the planned leaf;
    /// `None` without one.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] without a planned leaf or for an IST
    /// `tx` cannot code.
    pub fn secondary_transform(
        &self,
        tx: &TransformBlock,
    ) -> Result<Option<SecondaryInverseTransform>> {
        let is_inter = self.leaf_is_inter();
        let Some(ist) = tx.ist.syntax(is_inter) else {
            return Ok(None);
        };
        let block = LumaCoeffBlock {
            tool: TransformTool::Ist(ist),
            ..LumaCoeffBlock::empty(tx.tx_type as usize, false)
        };
        let (log2_w, log2_h) = tx_log2(tx.tx_size)?;
        resolve_secondary_inverse_transform(
            CoeffBlock::new(&block, &[]).map_err(rule("IST block"))?,
            log2_w,
            log2_h,
            self.tools.bit_depth,
            if is_inter {
                None
            } else {
                Some(self.planned_luma_context()?)
            },
        )
        .map_err(rule("IST parameters"))
    }

    /// The transform size a `partition` of `leaf` splits, or `None` when the plan
    /// keeps the luma plane whole.
    pub(super) fn partitioned_tx_size(
        &self,
        leaf: &LeafBlock,
        partition: TxPartition,
    ) -> Result<Option<usize>> {
        if self.tools.lossless {
            return Ok(None);
        }
        match self.tx_partition_steps(leaf, partition)? {
            None => Err(EncoderSyntaxError::Unsupported(
                "transform partition of this block",
            )),
            Some(steps) if steps.iter().all(Option::is_none) => Ok(None),
            Some(_) => Ok(self
                .partition_context(leaf)?
                .map(|(context, _)| context.max_tx_size())),
        }
    }

    /// The § 5.20.6.3 partition context of `leaf` and its `(allowHorz, allowVert)`
    /// when it reads `tx_do_partition`.
    fn partition_context(
        &self,
        leaf: &LeafBlock,
    ) -> Result<Option<(LumaTransformPartitionContext, (bool, bool))>> {
        if leaf.is_chroma_part() {
            return Ok(None);
        }
        let Some(context) =
            luma_tx_partition_context(self.tools.tx_mode, leaf.frontier.b_size, false)
        else {
            return Ok(None);
        };
        Ok(luma_tx_partition_allows(context)
            .map_err(rule(PARTITION))?
            .map(|allows| (context, allows)))
    }

    /// The symbols that select `partition` for `leaf`, inverting
    /// `read_luma_tx_partition_type`; `None` when `leaf` cannot code it.
    #[inline(never)]
    fn tx_partition_steps(
        &self,
        leaf: &LeafBlock,
        partition: TxPartition,
    ) -> Result<Option<Steps>> {
        if self.tools.lossless {
            return Ok(self.lossless_tx_partition_steps(leaf, partition));
        }
        let Some((context, (allow_horz, allow_vert))) = self.partition_context(leaf)? else {
            return Ok((partition == TxPartition::None).then_some(NO_STEPS));
        };
        if partition != TxPartition::None
            && luma_transform_records_for_partition(0, 0, context.max_tx_size(), partition).is_err()
        {
            return Ok(None);
        }
        let mi_size = context.block_size().index();
        let is_inter = usize::from(self.leaf_is_inter());
        let group = |table: &[i32], name| {
            block_size_table_usize(table, name, mi_size).map_err(rule(PARTITION))
        };
        let mut steps = NO_STEPS;
        steps[0] = Some((
            TileCdfSelector::TxDoPartition {
                fsc_mode: 0,
                is_inter,
                txfm_split_group: group(
                    &SIZE_TO_TX_PART_GROUP_LOOKUP,
                    "Size_To_Tx_Part_Group_Lookup",
                )?,
            },
            usize::from(partition != TxPartition::None),
        ));
        if partition == TxPartition::None {
            return Ok(Some(steps));
        }
        if allow_horz && allow_vert {
            let max_sym = if self.tools.reduced_tx_part_set {
                4
            } else {
                u8::MAX
            };
            let Some(symbol) =
                (0..=max_sym).find(|&s| TxPartition::from_partition_type_symbol(s) == partition)
            else {
                return Ok(None);
            };
            steps[1] = Some((
                TileCdfSelector::TxPartitionType {
                    fsc_mode: 0,
                    is_inter,
                    ctx: group(
                        &SIZE_TO_TX_TYPE_GROUP_VERT_AND_HORZ,
                        "Size_To_Tx_Type_Group_Vert_And_Horz",
                    )?,
                    reduced: self.tools.reduced_tx_part_set,
                },
                usize::from(symbol),
            ));
            return Ok(Some(steps));
        }
        let (two, four) = if allow_horz {
            (TxPartition::Horz, TxPartition::Horz4)
        } else {
            (TxPartition::Vert, TxPartition::Vert4)
        };
        let vert_or_horz = group(
            &SIZE_TO_TX_TYPE_GROUP_VERT_OR_HORZ,
            "Size_To_Tx_Type_Group_Vert_Or_Horz",
        )?;
        if vert_or_horz > 0 && !self.tools.reduced_tx_part_set {
            if partition != two && partition != four {
                return Ok(None);
            }
            steps[1] = Some((
                TileCdfSelector::Tx2Or3PartitionType {
                    fsc_mode: 0,
                    is_inter,
                    ctx: vert_or_horz - 1,
                },
                usize::from(partition == four),
            ));
        } else if partition != two {
            return Ok(None);
        }
        Ok(Some(steps))
    }

    fn luma_type_steps(
        &mut self,
        tx: &TransformBlock,
        eob: usize,
        target: TxType,
    ) -> Result<Option<Steps>> {
        if self.planned_fsc() && !self.leaf_is_inter() {
            return Ok((target == TxType::Idtx).then_some(NO_STEPS));
        }
        if self.tools.lossless && tx.plane == 0 {
            let types = self.lossless_tx_types(tx);
            let value = types.iter().position(|&kind| kind == target);
            return Ok(value.map(|value| {
                let step = (TileCdfSelector::LosslessInterTxType, value);
                [(types.len() > 1).then_some(step), None, None]
            }));
        }
        let (tx_set, forced) = self.lossy_tx_set(tx, eob)?;
        if forced {
            return Ok((target == TxType::DctDct).then_some(NO_STEPS));
        }
        if self.leaf_is_inter() {
            let mut found = None;
            let mut row_error = None;
            let mut type_error = None;
            inter_tx_type_symbols(
                tx.tx_size,
                tx_set,
                eob,
                |row| {
                    self.arity(row).unwrap_or_else(|e| {
                        row_error.get_or_insert(e);
                        0
                    })
                },
                |tx_type, steps| {
                    if found.is_none()
                        && let Ok(kind) = super::intra::tx_type_from_value(tx_type)
                        && kind == target
                    {
                        match inline_steps(steps) {
                            Ok(s) => found = Some(s),
                            Err(e) => {
                                type_error.get_or_insert(e);
                            }
                        }
                    }
                },
            )
            .map_err(rule("transform type"))?;
            if let Some(e) = row_error.or(type_error) {
                return Err(e);
            }
            return Ok(found);
        }
        let tx_size_sqr = tx_size_sqr(tx.tx_size)?;
        if matches!(
            tx_set,
            TX_SET_WIDE_64 | TX_SET_HIGH_64 | TX_SET_WIDE_32 | TX_SET_HIGH_32
        ) {
            let shape = long_tx_set_shape(tx_set);
            let row = TileCdfSelector::IntraTxTypeLong { tx_size_sqr };
            let arity = self.arity(row)?;
            for is_long_side_dct in [1, 0] {
                if shape.long_side_dct_is_forced && is_long_side_dct == 0 {
                    continue;
                }
                for index in 0..arity {
                    let kind = super::intra::tx_type_from_value(long_tx_type_from_index(
                        shape,
                        is_long_side_dct,
                        index,
                    ))?;
                    if kind == target {
                        let long_side = (
                            TileCdfSelector::IsLongSideDct { is_inter: 0 },
                            is_long_side_dct,
                        );
                        return Ok(Some(if shape.long_side_dct_is_forced {
                            [Some((row, index)), None, None]
                        } else {
                            [Some(long_side), Some((row, index)), None]
                        }));
                    }
                }
            }
        } else {
            let row = if tx_set == TX_SET_INTRA_2 {
                TileCdfSelector::IntraTxTypeSet2 { tx_size_sqr }
            } else {
                TileCdfSelector::IntraTxTypeSet1 { tx_size_sqr }
            };
            let context = self.planned_luma_context()?;
            for index in 0..self.arity(row)? {
                let tx_type = md_idx_luma_tx_type(tx.tx_size, context, index)
                    .map_err(rule("transform type"))?;
                if super::intra::tx_type_from_value(tx_type)? == target {
                    return Ok(Some([Some((row, index)), None, None]));
                }
            }
        }
        Ok(None)
    }

    /// Every type luma block `tx` with `eob` of a lossy segment can carry, in
    /// the order of the symbols that `read_active_luma_transform_type` reads.
    fn lossy_luma_tx_types(&mut self, tx: &TransformBlock, eob: usize) -> Result<LumaTxTypes> {
        let (tx_set, forced) = self.lossy_tx_set(tx, eob)?;
        if forced {
            return Ok(only_type(TxType::DctDct));
        }
        let mut out = LumaTxTypes::filled(TxType::DctDct);
        if self.leaf_is_inter() {
            let mut row_error = None;
            let mut type_error = None;
            inter_tx_type_symbols(
                tx.tx_size,
                tx_set,
                eob,
                |row| {
                    self.arity(row).unwrap_or_else(|error| {
                        row_error.get_or_insert(error);
                        0
                    })
                },
                |tx_type, _| {
                    if let Err(error) = push_new_type(&mut out, tx_type) {
                        type_error.get_or_insert(error);
                    }
                },
            )
            .map_err(rule("transform type"))?;
            if let Some(error) = row_error.or(type_error) {
                return Err(error);
            }
            if let Some(dct) = out.iter().position(|&kind| kind == TxType::DctDct) {
                out[..=dct].rotate_right(1);
            }
            return Ok(out);
        }
        let tx_size_sqr = tx_size_sqr(tx.tx_size)?;
        if matches!(
            tx_set,
            TX_SET_WIDE_64 | TX_SET_HIGH_64 | TX_SET_WIDE_32 | TX_SET_HIGH_32
        ) {
            let shape = long_tx_set_shape(tx_set);
            let arity = self.arity(TileCdfSelector::IntraTxTypeLong { tx_size_sqr })?;
            for is_long_side_dct in [1, 0] {
                if shape.long_side_dct_is_forced && is_long_side_dct == 0 {
                    continue;
                }
                for index in 0..arity {
                    let tx_type = long_tx_type_from_index(shape, is_long_side_dct, index);
                    push_new_type(&mut out, tx_type)?;
                }
            }
        } else {
            let row = if tx_set == TX_SET_INTRA_2 {
                TileCdfSelector::IntraTxTypeSet2 { tx_size_sqr }
            } else {
                TileCdfSelector::IntraTxTypeSet1 { tx_size_sqr }
            };
            let context = self.planned_luma_context()?;
            for index in 0..self.arity(row)? {
                let tx_type = md_idx_luma_tx_type(tx.tx_size, context, index)
                    .map_err(rule("transform type"))?;
                push_new_type(&mut out, tx_type)?;
            }
        }
        Ok(out)
    }

    /// Whether TCQ is enabled on the current frame.
    #[must_use]
    pub(crate) const fn tcq_enabled(&self) -> bool {
        self.tools.tcq
    }

    /// Whether intra secondary transforms (`enable_intra_ist`) are enabled on the sequence.
    #[must_use]
    pub(crate) const fn intra_ist_enabled(&self) -> bool {
        self.tools.enable_intra_ist
    }

    /// The number of symbols a CDF row codes.
    fn arity(&mut self, selector: TileCdfSelector) -> Result<usize> {
        let row = self.cdfs.row_mut(selector);
        Ok(row.map_err(rule("CDF row"))?.len().saturating_sub(1))
    }
}

/// `Tx_Size_Sqr[tx_size]`.
fn tx_size_sqr(tx_size: usize) -> Result<usize> {
    TX_SIZE_SQR
        .get(tx_size)
        .and_then(|&sqr| usize::try_from(sqr).ok())
        .ok_or(EncoderSyntaxError::Unsupported("transform size"))
}

/// `selector`, a transform-partition row of a leaf without FSC, as the row of
/// an FSC leaf.
const fn fsc_rows(selector: TileCdfSelector) -> TileCdfSelector {
    match selector {
        TileCdfSelector::TxDoPartition {
            is_inter,
            txfm_split_group,
            ..
        } => TileCdfSelector::TxDoPartition {
            fsc_mode: 1,
            is_inter,
            txfm_split_group,
        },
        TileCdfSelector::TxPartitionType {
            is_inter,
            ctx,
            reduced,
            ..
        } => TileCdfSelector::TxPartitionType {
            fsc_mode: 1,
            is_inter,
            ctx,
            reduced,
        },
        TileCdfSelector::Tx2Or3PartitionType { is_inter, ctx, .. } => {
            TileCdfSelector::Tx2Or3PartitionType {
                fsc_mode: 1,
                is_inter,
                ctx,
            }
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headers::{
        EncoderStreamParams, EncoderToolFlags, FrameTiles, KeyFrameTxParams,
        build_encoder_sequence_header, build_key_frame_header,
    };
    use crate::test_support::refs_for;
    use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc, SuperblockSize};

    #[test]
    fn reduced_tx_part_set_rejects_five_way_partitions() {
        for reduced in [false, true] {
            let seq = build_encoder_sequence_header(&EncoderStreamParams {
                width: 64,
                height: 64,
                bit_depth: BitDepthIdc::Eight,
                chroma: ChromaFormatIdc::Yuv420,
                sb_size: SuperblockSize::Block64x64,
                tools: EncoderToolFlags {
                    reduced_tx_part_set: reduced,
                    ..EncoderToolFlags::default()
                },
            })
            .unwrap();
            let refs = refs_for(&seq);
            let frame = build_key_frame_header(
                &seq,
                100,
                0,
                &crate::headers::FrameFilterParams::default(),
                KeyFrameTxParams {
                    tx_mode: splot_core::headers::frame::TxMode::Select,
                    ..KeyFrameTxParams::default()
                },
                &FrameTiles::default(),
            )
            .unwrap();
            let mut syntax = IntraTileSyntax::new(&seq, &frame, &refs, 0).unwrap();
            let root = syntax.superblock_root(0, 0);
            syntax.begin_superblock(root);
            let mut node = root;
            for part in [
                super::super::Partition::Horz,
                super::super::Partition::Vert,
                super::super::Partition::Horz,
                super::super::Partition::Vert,
            ] {
                node = syntax.children(node, part).unwrap()[0];
            }
            let leaf = syntax.leaf(node).unwrap();
            let _ = syntax
                .plan_leaf(&leaf, super::super::IntraModes::DC)
                .unwrap();
            for part in [
                TxPartition::Split,
                TxPartition::Horz,
                TxPartition::Vert,
                TxPartition::Horz4,
                TxPartition::Vert4,
            ] {
                assert!(
                    syntax.tx_partition_steps(&leaf, part).unwrap().is_some(),
                    "reduced={reduced} must allow {part:?}"
                );
            }
            for part in [TxPartition::Horz5, TxPartition::Vert5] {
                assert_eq!(
                    syntax.tx_partition_steps(&leaf, part).unwrap().is_some(),
                    !reduced,
                    "reduced={reduced} handling for {part:?}"
                );
            }
        }
    }

    #[test]
    fn ist_header_costs_match_frozen_code_luma_tx_type() {
        let seq = build_encoder_sequence_header(&EncoderStreamParams {
            width: 64,
            height: 64,
            bit_depth: BitDepthIdc::Eight,
            chroma: ChromaFormatIdc::Yuv420,
            sb_size: SuperblockSize::Block64x64,
            tools: EncoderToolFlags {
                intra_ist: true,
                ..EncoderToolFlags::default()
            },
        })
        .unwrap();
        let refs = refs_for(&seq);
        let frame = build_key_frame_header(
            &seq,
            100,
            0,
            &crate::headers::FrameFilterParams::default(),
            KeyFrameTxParams {
                tx_mode: splot_core::headers::frame::TxMode::Select,
                reduced_tx_set: 0,
                ..KeyFrameTxParams::default()
            },
            &FrameTiles::default(),
        )
        .unwrap();
        let mut syntax = IntraTileSyntax::new(&seq, &frame, &refs, 0).unwrap();
        let root = syntax.superblock_root(0, 0);
        syntax.begin_superblock(root);
        let mut node = root;
        for part in [
            super::super::Partition::Horz,
            super::super::Partition::Vert,
            super::super::Partition::Horz,
            super::super::Partition::Vert,
        ] {
            node = syntax.children(node, part).unwrap()[0];
        }
        let leaf = syntax.leaf(node).unwrap();
        let luma = syntax
            .plan_leaf(&leaf, super::super::IntraModes::DC)
            .unwrap()[0];
        let mut cache = RowCaches::default();
        for tx_type in [TxType::DctDct, TxType::AdstAdst] {
            let base = TransformBlock { tx_type, ..luma };
            let header = syntax.ist_header_costs(&base, 2, &mut cache).unwrap();
            let mut plain_bits = 0u64;
            syntax
                .without_cdf_journal(|s| {
                    s.code_luma_tx_type(&base, 4, |cdf, sym| {
                        plain_bits += symbol_cost(cdf, sym).0;
                        Ok::<_, EncoderSyntaxError>(())
                    })
                })
                .unwrap();
            let sets = usize::from(syntax.ist_sets(&base).unwrap());
            for sec_tx_type in 1..=3u8 {
                for set in 0..sets as u8 {
                    let tx = TransformBlock {
                        ist: Ist { sec_tx_type, set },
                        ..base
                    };
                    let mut ist_bits = 0u64;
                    syntax
                        .without_cdf_journal(|s| {
                            s.code_luma_tx_type(&tx, 4, |cdf, sym| {
                                ist_bits += symbol_cost(cdf, sym).0;
                                Ok::<_, EncoderSyntaxError>(())
                            })
                        })
                        .unwrap();
                    let expected_delta = ist_bits as i64 - plain_bits as i64;
                    let got_delta = i64::from(header.sec_delta[usize::from(sec_tx_type)])
                        + i64::from(header.mps[usize::from(set)]);
                    assert_eq!(
                        got_delta, expected_delta,
                        "{tx_type:?} sec={sec_tx_type} set={set}"
                    );
                }
            }
            let exact_policy = syntax.eob_policy(&base).unwrap();
            let quant_policy = syntax.quant_eob_policy_exact(&base, &mut cache).unwrap();
            assert_eq!(quant_policy, exact_policy, "{tx_type:?} Ist::OFF policy");
            assert!(
                quant_policy.ist_cost > 0,
                "{tx_type:?} must price SecTxType=0"
            );
        }
    }
}
