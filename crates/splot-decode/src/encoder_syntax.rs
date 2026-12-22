// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Shared coding-block value types used by decoder block evidence, the encoder decision trace, and downstream inspection consumers.

#![expect(
    missing_docs,
    reason = "most items carry the name of their AV2 syntax element or constant; only the others have a description"
)]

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
        /// A mode other than `UV_CFL_PRED`; the angle delta follows the luma mode.
        Intra(IntraMode),
        /// Coded alphas, each at most [`MAX_CFL_ALPHA`] in magnitude and not both zero.
        Cfl { alpha_u: i8, alpha_v: i8 },
        /// Alphas that the decoder derives (`CFL_DERIVED_ALPHA`).
        CflDerived,
        /// Multi-hypothesis prediction (`CFL_MULTI`).
        Mhccp {
            /// `cfl_mh_dir`, 0 to 2.
            direction: u8,
        },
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
        Average {
            /// `cwp_idx` coding index, below [`MAX_CWP_NUM`]; 0 gives equal weights.
            cwp: u8,
        },
        Wedge {
            /// `WedgeIndex`.
            index: u8,
            /// `wedge_sign`.
            sign: bool,
        },
        DiffWeighted {
            /// `mask_type`.
            inverse: bool,
        },
    }
    /// How a warp leaf builds its model.
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
    pub enum WarpModel {
        /// `WARPMV`: the `RefWarpIdx` candidate supplies the model and the vector.
        Candidate,
        /// `LOCALWARP`: a least-squares fit over the neighbours.
        Local,
        /// `EXTENDWARP`: an extension of the model of a neighbour.
        Extend,
        /// `DELTAWARP`: the `RefWarpIdx` candidate plus coded differences.
        Delta {
            /// `warp_delta_precision`.
            high_precision: bool,
            /// Signed `warp_delta_param` of the model parameters 2 to 5.
            values: [i32; 4],
        },
    }
    /// The prediction of one inter leaf.
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
    pub enum InterPrediction {
        Single(InterModes), Compound(CompoundModes), Warp(WarpModes),
        /// `NEAR_NEARMV` over the reference pair of the skip mode.
        SkipMode {
            /// Index of the vector candidate pair in the skip-mode list.
            drl: usize,
        },
    }
}
pub_structs! {
    /// Identifies a node within one captured coded frame.
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    #[non_exhaustive]
    pub struct BlockEvidenceId {
        /// Zero-based tile index in raster order.
        pub tile: usize,
        pub tree: BlockEvidenceTree,
        /// Block rectangle in luma samples; it can extend past the visible picture.
        pub coded: PlaneRect,
    }
    /// Block adaptive weighted prediction of a single-reference block (§ 5.20.7.6).
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
    pub struct Bawp {
        /// `explicit_bawp_scale`; `None` codes `explicit_bawp` as 0.
        pub explicit_scale: Option<bool>,
        /// `use_bawp_chroma`.
        pub chroma: bool,
    }
    /// Inter-intra prediction of a single-reference block (§ 5.20.7.15).
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
    pub struct InterIntra {
        /// `interintra_mode`, below [`INTERINTRA_MODES`].
        pub mode: u8,
        /// `WedgeIndex`; `None` codes `wedge_interintra` as 0.
        pub wedge: Option<u8>,
    }
    /// Single-reference prediction of one leaf.
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
    pub struct InterModes {
        /// Reference list index.
        pub ref_frame: usize,
        pub mode: InterMode,
        /// `RefMvIdx`; not used for `GLOBALMV`.
        pub drl: usize,
        /// Block vector of `NEWMV`.
        pub mv: MotionVector,
        pub filter: InterpolationFilter,
        /// `MvPrecision` of a `NEWMV` block below the frame precision; `None` uses the frame precision.
        pub precision: Option<u8>,
        /// `use_amvd`.
        pub amvd: bool,
        pub interintra: Option<InterIntra>, pub bawp: Option<Bawp>,
    }
    /// Compound prediction of one leaf.
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
    pub struct CompoundModes {
        /// Reference list indices of the two predictors.
        pub refs: (usize, usize),
        pub mode: CompoundMode,
        /// `RefMvIdx` of each list.
        pub drl: [usize; 2],
        /// Block vectors of the lists that code a difference.
        pub mvs: [MotionVector; 2],
        /// `jmvd_scale_mode` of `JOINT_NEWMV`.
        pub jmvd_scale_mode: u8,
        /// `use_amvd`.
        pub amvd: bool,
        pub filter: InterpolationFilter, pub optflow: bool, pub refinemv: bool,
        pub local_warp: bool, pub blend: CompoundType,
    }
    /// Warp prediction of one leaf.
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
    pub struct WarpModes {
        /// Reference list index.
        pub ref_frame: usize,
        pub model: WarpModel,
        /// `RefWarpIdx` of [`WarpModel::Candidate`] and [`WarpModel::Delta`].
        pub warp_idx: usize,
        /// `RefMvIdx` of `WARP_NEWMV`.
        pub drl: usize,
        /// Block vector; `None` on a `WARPMV` block codes no difference.
        pub mv: Option<MotionVector>,
        /// `MvPrecision` of a `WARP_NEWMV` block.
        pub precision: Option<u8>,
        /// Inter-intra prediction of a `WARPMV` block.
        pub interintra: Option<InterIntra>,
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
