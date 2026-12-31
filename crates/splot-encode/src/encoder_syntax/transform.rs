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

use super::{
    EncoderSyntaxError, IntraTileSyntax, LeafBlock, Result, TransformBlock, TxType, rule, tx_log2,
};
use splot_decode::codec_shared::pipeline::general_intra::luma_tx_partition_context;
use splot_decode::codec_shared::prediction::inter::FixedStack;
use splot_decode::codec_shared::tile_payload::CoeffBlock;
use splot_decode::codec_shared::tile_payload::general_intra_residual::reconstruct::resolve_secondary_inverse_transform;
use splot_decode::codec_shared::tile_payload::general_intra_residual::{
    GeneralIntraResidualError, IST_DIR_SIZE, IntraIstSyntax, LumaCoeffBlock,
    LumaTransformPartitionContext, TX_SET_HIGH_32, TX_SET_HIGH_64, TX_SET_INTRA_2, TX_SET_WIDE_32,
    TX_SET_WIDE_64, TransformTool, block_size_table_usize, dct_forced, inter_tx_type_symbols,
    ist_eob_limit, long_tx_set_shape, long_tx_type_from_index,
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
            let Some(symbol) =
                (0..=u8::MAX).find(|&s| TxPartition::from_partition_type_symbol(s) == partition)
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
