// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Shared coding-block value types used by decoder block evidence, the encoder decision trace, and downstream inspection consumers.

use splot_recon::{InterpolationFilter, PlaneRect};

use crate::bitstream::tile_payload::{PartitionTreeType, TilePartitionCall};

pub use crate::bitstream::tile_payload::{
    IntraYMode as IntraMode, LumaTxPartition as TxPartition, PartitionType as Partition,
};
pub use crate::prediction::inter::{CompoundMode, MotionVector};

/// `CFL_ALPHABET_SIZE` (§ 3): the largest `|CflAlphaU|` and `|CflAlphaV|`.
pub const MAX_CFL_ALPHA: i8 = 8;
/// `INTERINTRA_MODES` (§ 3): the `interintra_mode` values.
pub const INTERINTRA_MODES: u8 = 4;
/// `MAX_CWP_NUM` (§ 3): the `cwp_idx` values of a weighted compound block.
pub const MAX_CWP_NUM: u8 = 5;
/// `MAX_WARP_REF_CANDIDATES` (§ 3): the `RefWarpIdx` values.
pub const WARP_CANDIDATES: usize = 4;
/// The largest low-precision `warp_delta_param` magnitude (§ 5.20.7.7).
pub const WARP_DELTA_LOW_MAX: i32 = 7;
/// The largest high-precision `warp_delta_param` magnitude (§ 5.20.7.7).
pub const WARP_DELTA_HIGH_MAX: i32 = 14;

pub_enums! {
    /// The partition tree that owns a node.
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    #[non_exhaustive]
    pub enum BlockEvidenceTree { Shared, Luma, Chroma }
    /// The chroma prediction of a leaf (§ 5.20.5.6).
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum ChromaMode {
        Intra(IntraMode), Cfl { alpha_u: i8, alpha_v: i8 }, CflDerived, Mhccp { direction: u8 },
    }
    /// A § 3 transform type.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[repr(u8)]
    pub enum TxType {
        DctDct, AdstDct, DctAdst, AdstAdst, FlipadstDct, DctFlipadst, FlipadstFlipadst,
        AdstFlipadst, FlipadstAdst, Idtx, VDct, HDct, VAdst, HAdst, VFlipadst, HFlipadst,
    }
    /// A single-reference `YMode` (§ 5.20.7.11).
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
    pub enum InterMode { Near, Global, New }
    /// The compound type of a compound leaf (§ 5.20.7.16) with its weight (§ 5.20.7.6).
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
    pub enum CompoundType {
        Average { cwp: u8 }, Wedge { index: u8, sign: bool }, DiffWeighted { inverse: bool },
    }
    /// How a warp leaf builds its model.
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
    pub enum WarpModel {
        Candidate, Local, Extend, Delta { high_precision: bool, values: [i32; 4] },
    }
    /// The prediction of one inter leaf.
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
    pub enum InterPrediction {
        Single(InterModes), Compound(CompoundModes), Warp(WarpModes), SkipMode { drl: usize },
    }
}
pub_structs! {
    /// Identifies a node within one captured coded frame.
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    #[non_exhaustive]
    pub struct BlockEvidenceId { pub tile: usize, pub tree: BlockEvidenceTree, pub coded: PlaneRect }
    /// Block adaptive weighted prediction of a single-reference block (§ 5.20.7.6).
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
    pub struct Bawp { pub explicit_scale: Option<bool>, pub chroma: bool }
    /// Inter-intra prediction of a single-reference block (§ 5.20.7.15).
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
    pub struct InterIntra { pub mode: u8, pub wedge: Option<u8> }
    /// Single-reference prediction of one leaf.
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
    pub struct InterModes {
        pub ref_frame: usize, pub mode: InterMode, pub drl: usize, pub mv: MotionVector,
        pub filter: InterpolationFilter, pub precision: Option<u8>, pub amvd: bool,
        pub interintra: Option<InterIntra>, pub bawp: Option<Bawp>,
    }
    /// Compound prediction of one leaf.
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
    pub struct CompoundModes {
        pub refs: (usize, usize), pub mode: CompoundMode, pub drl: [usize; 2],
        pub mvs: [MotionVector; 2], pub jmvd_scale_mode: u8, pub amvd: bool,
        pub filter: InterpolationFilter, pub optflow: bool, pub refinemv: bool,
        pub local_warp: bool, pub blend: CompoundType,
    }
    /// Warp prediction of one leaf.
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
    pub struct WarpModes {
        pub ref_frame: usize, pub model: WarpModel, pub warp_idx: usize, pub drl: usize,
        pub mv: Option<MotionVector>, pub precision: Option<u8>, pub interintra: Option<InterIntra>,
    }
}
impl From<PartitionTreeType> for BlockEvidenceTree {
    fn from(tree: PartitionTreeType) -> Self {
        match tree {
            PartitionTreeType::Shared => Self::Shared,
            PartitionTreeType::LumaPart => Self::Luma,
            PartitionTreeType::ChromaPart => Self::Chroma,
        }
    }
}
impl BlockEvidenceId {
    pub_getters! {
        "Identifies a node by tile, tree and coded luma rectangle." #[must_use] const fn new(tile: usize, tree: BlockEvidenceTree, coded: PlaneRect) -> Self => Self { tile, tree, coded };
    }
    /// The identity of the `decode_partition` call `call` in tile `tile`.
    #[doc(hidden)]
    #[must_use]
    pub fn of_call(tile: usize, call: TilePartitionCall) -> Option<Self> {
        let [h, w] = call.b_size.num_4x4();
        let coded = PlaneRect::new(call.c() * 4, call.r() * 4, w * 4, h * 4).ok()?;
        Some(Self::new(tile, call.tree_type().into(), coded))
    }
}
impl TxType {
    const ALL: [(Self, &'static str); 16] = [
        (Self::DctDct, "DCT_DCT"),
        (Self::AdstDct, "ADST_DCT"),
        (Self::DctAdst, "DCT_ADST"),
        (Self::AdstAdst, "ADST_ADST"),
        (Self::FlipadstDct, "FLIPADST_DCT"),
        (Self::DctFlipadst, "DCT_FLIPADST"),
        (Self::FlipadstFlipadst, "FLIPADST_FLIPADST"),
        (Self::AdstFlipadst, "ADST_FLIPADST"),
        (Self::FlipadstAdst, "FLIPADST_ADST"),
        (Self::Idtx, "IDTX"),
        (Self::VDct, "V_DCT"),
        (Self::HDct, "H_DCT"),
        (Self::VAdst, "V_ADST"),
        (Self::HAdst, "H_ADST"),
        (Self::VFlipadst, "V_FLIPADST"),
        (Self::HFlipadst, "H_FLIPADST"),
    ];
    pub_getters! {
        "Looks up a transform type by its § 3 ordinal (`0..16`)." #[must_use] fn from_ordinal(value: usize) -> Option<Self> => Self::ALL.get(value).map(|&(tx, _)| tx);
        "The canonical AV2 name for this transform type." #[must_use] const fn av2_name(self) -> &'static str => Self::ALL[self as usize].1;
    }
}
impl Default for CompoundType {
    fn default() -> Self {
        Self::Average { cwp: 0 }
    }
}
