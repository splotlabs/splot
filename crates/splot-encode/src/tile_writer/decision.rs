// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Coding decisions of one superblock, the input of the key-frame tile writer.

pub(crate) use crate::encoder_syntax::{
    BruMode, CompoundMode, CompoundModes, CompoundType, InterMode, InterModes, InterPrediction,
    IntraMode, IntraModes, IntrabcModes, Ist, MotionVector, Partition, TxPartition, TxType,
};
use crate::encoder_syntax::{Dpcm, IntraTileSyntax, LeafBlock, Palette, TransformBlock};

use super::{Result, TileWriterError};

/// Every `YMode` and non-CFL `UVMode` value, in value order.
pub(crate) const INTRA_MODES: [IntraMode; 13] = [
    IntraMode::Dc,
    IntraMode::Vertical,
    IntraMode::Horizontal,
    IntraMode::D45,
    IntraMode::D135,
    IntraMode::D113,
    IntraMode::D157,
    IntraMode::D203,
    IntraMode::D67,
    IntraMode::Smooth,
    IntraMode::SmoothVertical,
    IntraMode::SmoothHorizontal,
    IntraMode::Paeth,
];

/// The partition tree of one superblock (§ 5.20.3.1).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SuperblockDecision {
    pub(crate) tree: PartitionTree,
    /// The segment its leaves code in a frame with segmentation.
    pub(crate) segment: Option<u8>,
    /// The § 5.20.2.1 `bru_mode` of a `use_bru == 1` frame; `None` without BRU.
    pub(crate) bru_mode: Option<BruMode>,
}

/// One `decode_partition` call: a coded leaf or a split into child calls.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum PartitionTree {
    /// `PARTITION_NONE` with its choices.
    Leaf(LeafChoice),
    /// Any other partition, with one entry per § 5.20.3.1 child call in syntax
    /// order. Entries of children that start outside the frame are not coded.
    Split {
        kind: Partition,
        children: Vec<PartitionTree>,
    },
    /// The 64x64 node of an intra frame with `enable_sdp`: its `LUMA_PART`
    /// tree, then its `CHROMA_PART` tree (§ 5.20.3.1).
    Sdp {
        luma: Box<PartitionTree>,
        chroma: Box<PartitionTree>,
    },
    /// A node of an inter frame with `enable_extended_sdp` that codes
    /// `region_type = INTRA_REGION` after `kind`: its `LUMA_PART` child trees,
    /// then its one `CHROMA_PART` block (§ 5.20.3.1).
    Region {
        kind: Partition,
        luma: Vec<PartitionTree>,
        chroma: Box<LeafChoice>,
    },
}

impl PartitionTree {
    /// The partition the root of the tree codes; `None` for an SDP root,
    /// which codes none.
    pub(crate) const fn root_partition(&self) -> Option<Partition> {
        match self {
            Self::Leaf(_) => Some(Partition::None),
            Self::Split { kind, .. } | Self::Region { kind, .. } => Some(*kind),
            Self::Sdp { .. } => None,
        }
    }

    /// The leaves of the tree that `keep` accepts.
    pub(crate) fn count_leaves(&self, keep: &impl Fn(&LeafChoice) -> bool) -> usize {
        match self {
            Self::Leaf(choice) => usize::from(keep(choice)),
            Self::Split { children, .. } => {
                children.iter().map(|child| child.count_leaves(keep)).sum()
            }
            Self::Sdp { luma, chroma } => luma.count_leaves(keep) + chroma.count_leaves(keep),
            Self::Region { luma, chroma, .. } => {
                luma.iter()
                    .map(|child| child.count_leaves(keep))
                    .sum::<usize>()
                    + usize::from(keep(chroma))
            }
        }
    }
}

/// The prediction payload of one coded leaf (mutually exclusive).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LeafPrediction {
    Intra(IntraModes, Dpcm),
    Inter(InterPrediction),
    Intrabc(IntrabcModes),
}

/// The modes and the luma transform partition of one leaf.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct LeafChoice {
    pub(crate) prediction: LeafPrediction,
    /// One of the leaf's `luma_tx_partitions`.
    pub(crate) tx_partition: TxPartition,
    /// `lossless_tx_size = 1` for an inter or FSC leaf of a lossless frame (§ 5.20.6.1).
    pub(crate) lossless_tx_size: bool,
    /// Optional block precision override (`FLEX_MVRES`) for a compound `NEWMV` leaf.
    pub(crate) compound_precision: Option<u8>,
}

impl LeafChoice {
    /// `DC_PRED` with the largest transform.
    pub(crate) const DC: Self = Self::largest(IntraModes::DC);

    /// `modes` with the largest transform.
    pub(crate) const fn largest(modes: IntraModes) -> Self {
        Self {
            prediction: LeafPrediction::Intra(modes, Dpcm::OFF),
            tx_partition: TxPartition::None,
            lossless_tx_size: false,
            compound_precision: None,
        }
    }

    /// The inter leaf of `prediction`.
    pub(crate) const fn inter(prediction: InterPrediction) -> Self {
        Self {
            prediction: LeafPrediction::Inter(prediction),
            tx_partition: TxPartition::None,
            lossless_tx_size: false,
            compound_precision: None,
        }
    }

    /// The compound inter leaf of `prediction` with an explicit block precision.
    pub(crate) const fn compound_with_prec(
        prediction: InterPrediction,
        compound_precision: Option<u8>,
    ) -> Self {
        Self {
            prediction: LeafPrediction::Inter(prediction),
            tx_partition: TxPartition::None,
            lossless_tx_size: false,
            compound_precision,
        }
    }

    /// The IntraBC leaf of `modes`.
    pub(crate) const fn intrabc(modes: IntrabcModes) -> Self {
        Self {
            prediction: LeafPrediction::Intrabc(modes),
            tx_partition: TxPartition::None,
            lossless_tx_size: false,
            compound_precision: None,
        }
    }

    #[inline]
    pub(crate) const fn inter_pred(&self) -> Option<InterPrediction> {
        match self.prediction {
            LeafPrediction::Inter(p) => Some(p),
            _ => None,
        }
    }

    #[inline]
    pub(crate) const fn intrabc_modes(&self) -> Option<IntrabcModes> {
        match self.prediction {
            LeafPrediction::Intrabc(m) => Some(m),
            _ => None,
        }
    }

    #[inline]
    pub(crate) const fn intra_modes(&self) -> IntraModes {
        match self.prediction {
            LeafPrediction::Intra(m, _) => m,
            _ => IntraModes::DC,
        }
    }

    #[inline]
    pub(crate) fn intra_modes_mut(&mut self) -> Option<&mut IntraModes> {
        match &mut self.prediction {
            LeafPrediction::Intra(m, _) => Some(m),
            _ => None,
        }
    }

    #[inline]
    pub(crate) const fn dpcm(&self) -> Dpcm {
        match self.prediction {
            LeafPrediction::Intra(_, d) => d,
            _ => Dpcm::OFF,
        }
    }

    #[inline]
    pub(crate) const fn with_modes(mut self, modes: IntraModes) -> Self {
        self.prediction = LeafPrediction::Intra(modes, self.dpcm());
        self
    }

    #[inline]
    pub(crate) const fn with_dpcm(mut self, dpcm: Dpcm) -> Self {
        if let LeafPrediction::Intra(modes, _) = self.prediction {
            self.prediction = LeafPrediction::Intra(modes, dpcm);
        }
        self
    }
}

/// The coded form of one transform block.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TransformDecision {
    /// The type the levels use: the block's `tx_type` from
    /// [`ResidualCoder::code`], or one of the offered types from
    /// [`ResidualCoder::code_luma`].
    pub(crate) tx_type: TxType,
    /// The secondary transform the levels use: the block's `ist`.
    pub(crate) ist: Ist,
    /// The `cctx_type` a U block codes; `0` for other blocks.
    pub(crate) cctx: u8,
    /// Quantized levels in the row-major adjusted (at most 32x32) layout.
    pub(crate) levels: Vec<i32>,
}

impl TransformDecision {
    pub(crate) fn from_into(
        fill: impl FnOnce(&mut Vec<i32>) -> Result<(TxType, Ist, u8)>,
    ) -> Result<Self> {
        let mut levels = Vec::new();
        let (tx_type, ist, cctx) = fill(&mut levels)?;
        Ok(Self {
            tx_type,
            ist,
            cctx,
            levels,
        })
    }
}

/// Codes each transform block once the writer knows its prediction, because
/// intra prediction reads the reconstruction of the blocks before it.
///
/// The decoder infers `DCT_DCT` for a luma block with one coded coefficient
/// (§ 5.20.8.2). When a [`Self::code_luma`] decision has `eob == 1` with
/// another type, the writer codes the block again through [`Self::code`] with
/// `DCT_DCT`; all-zero levels simply take `DCT_DCT`.
pub(crate) trait ResidualCoder {
    /// Prepares for the blocks of `leaf`, a leaf of the final tree.
    fn start_leaf(&mut self, _leaf: &LeafBlock) -> Result<()> {
        Ok(())
    }

    /// Whether an intra block must be predicted into the samples of the
    /// facade before this coder codes it; a replay reads none.
    fn needs_prediction(&self) -> bool {
        true
    }

    /// Whether this coder selects `DCT_DCT` directly without querying alternative
    /// luma transform types when allowed.
    fn prefers_dct_only(&self) -> bool {
        false
    }

    fn take_last_eob(&mut self) -> Option<usize> {
        None
    }

    /// Codes `tx` with `tx.tx_type`; `syntax` holds its prediction and the
    /// CDF rows its coefficients will use.
    fn code(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
    ) -> Result<TransformDecision>;

    /// Codes `tx` into `out`, returning `(tx_type, ist, cctx)`.
    fn code_into(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        out: &mut Vec<i32>,
    ) -> Result<(TxType, Ist, u8)> {
        let decision = self.code(syntax, tx)?;
        *out = decision.levels;
        Ok((decision.tx_type, decision.ist, decision.cctx))
    }

    /// Codes luma block `tx` with one of `tx_types`, the types the block may
    /// code (`DCT_DCT` first); the default codes `tx.tx_type` through [`Self::code`].
    fn code_luma(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        _tx_types: &[TxType],
    ) -> Result<TransformDecision> {
        self.code(syntax, tx)
    }

    /// Codes luma block `tx` with one of `tx_types` into `out`, returning `(tx_type, ist, cctx)`.
    fn code_luma_into(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        tx_types: &[TxType],
        out: &mut Vec<i32>,
    ) -> Result<(TxType, Ist, u8)> {
        let decision = self.code_luma(syntax, tx, tx_types)?;
        *out = decision.levels;
        Ok((decision.tx_type, decision.ist, decision.cctx))
    }

    /// Codes U block `u` and V block `v` of one position with their planned
    /// types, the U decision with a `cctx_type`; the default codes each
    /// through [`Self::code`] without CCTX.
    fn code_chroma_pair(
        &mut self,
        syntax: &mut IntraTileSyntax,
        [u, v]: [&TransformBlock; 2],
    ) -> Result<[TransformDecision; 2]> {
        Ok([self.code(syntax, u)?, self.code(syntax, v)?])
    }

    /// Checks if skipping the entire inter leaf saves RD cost over the coded blocks.
    fn check_inter_leaf_skip(
        &mut self,
        _syntax: &mut IntraTileSyntax,
        _leaf: &LeafBlock,
        _tx_partition: TxPartition,
        _blocks: (&[TransformBlock], &[Vec<i32>], &[usize]),
    ) -> Result<bool> {
        Ok(false)
    }

    /// Runs after the writer reconstructs intra block `tx`, before it predicts
    /// the next block of the leaf.
    fn reconstructed(&mut self, _syntax: &mut IntraTileSyntax, _tx: &TransformBlock) -> Result<()> {
        Ok(())
    }

    /// The row-major color map of `palette` over the luma of `leaf`, one
    /// index per sample; the default refuses palette leaves.
    fn palette_map(
        &mut self,
        _syntax: &mut IntraTileSyntax,
        _leaf: &LeafBlock,
        _palette: &Palette,
    ) -> Result<&[u8]> {
        Err(TileWriterError::Unsupported("palette leaves"))
    }
}
