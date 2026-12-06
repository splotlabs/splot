// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Shared coding-block value types used by decoder block evidence, the encoder
//! decision trace, and downstream inspection consumers.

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

/// The partition tree that owns a node.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum BlockEvidenceTree {
    /// The shared tree.
    Shared,
    /// The separate luma tree.
    Luma,
    /// The separate chroma tree.
    Chroma,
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

/// Identifies a node within one captured coded frame.
/// Keep its report's frame and input source identity to compare it across captures.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub struct BlockEvidenceId {
    /// Zero-based tile index in raster order.
    pub tile: usize,
    /// The partition tree.
    pub tree: BlockEvidenceTree,
    /// The partition rectangle in coded luma samples, including edge padding.
    pub coded: PlaneRect,
}

impl BlockEvidenceId {
    /// Identifies a node by tile, tree and coded luma rectangle.
    #[must_use]
    pub const fn new(tile: usize, tree: BlockEvidenceTree, coded: PlaneRect) -> Self {
        Self { tile, tree, coded }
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

/// The chroma prediction of a leaf (§ 5.20.5.6).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChromaMode {
    /// A `UVMode` other than `UV_CFL_PRED`; `AngleDeltaUV` follows the luma mode.
    Intra(IntraMode),
    /// `UV_CFL_PRED` with explicit alphas, each in `-MAX_CFL_ALPHA..=MAX_CFL_ALPHA`
    /// and not both zero.
    Cfl {
        /// `CflAlphaU`.
        alpha_u: i8,
        /// `CflAlphaV`.
        alpha_v: i8,
    },
    /// `UV_CFL_PRED` with `CFL_DERIVED_ALPHA`.
    CflDerived,
    /// `UV_CFL_PRED` with `CFL_MULTI` (MHCCP) and `cfl_mh_dir`, `0..3`.
    Mhccp {
        /// `cfl_mh_dir`.
        direction: u8,
    },
}

/// A § 3 transform type.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum TxType {
    /// `DCT_DCT`.
    DctDct,
    /// `ADST_DCT`.
    AdstDct,
    /// `DCT_ADST`.
    DctAdst,
    /// `ADST_ADST`.
    AdstAdst,
    /// `FLIPADST_DCT`.
    FlipadstDct,
    /// `DCT_FLIPADST`.
    DctFlipadst,
    /// `FLIPADST_FLIPADST`.
    FlipadstFlipadst,
    /// `ADST_FLIPADST`.
    AdstFlipadst,
    /// `FLIPADST_ADST`.
    FlipadstAdst,
    /// `IDTX`.
    Idtx,
    /// `V_DCT`.
    VDct,
    /// `H_DCT`.
    HDct,
    /// `V_ADST`.
    VAdst,
    /// `H_ADST`.
    HAdst,
    /// `V_FLIPADST`.
    VFlipadst,
    /// `H_FLIPADST`.
    HFlipadst,
}

impl TxType {
    const ALL: [Self; 16] = [
        Self::DctDct,
        Self::AdstDct,
        Self::DctAdst,
        Self::AdstAdst,
        Self::FlipadstDct,
        Self::DctFlipadst,
        Self::FlipadstFlipadst,
        Self::AdstFlipadst,
        Self::FlipadstAdst,
        Self::Idtx,
        Self::VDct,
        Self::HDct,
        Self::VAdst,
        Self::HAdst,
        Self::VFlipadst,
        Self::HFlipadst,
    ];

    /// Looks up a transform type by its § 3 ordinal (`0..16`).
    #[must_use]
    pub fn from_ordinal(value: usize) -> Option<Self> {
        Self::ALL.get(value).copied()
    }

    /// The canonical AV2 name for this transform type.
    #[must_use]
    pub const fn av2_name(self) -> &'static str {
        match self {
            Self::DctDct => "DCT_DCT",
            Self::AdstDct => "ADST_DCT",
            Self::DctAdst => "DCT_ADST",
            Self::AdstAdst => "ADST_ADST",
            Self::FlipadstDct => "FLIPADST_DCT",
            Self::DctFlipadst => "DCT_FLIPADST",
            Self::FlipadstFlipadst => "FLIPADST_FLIPADST",
            Self::AdstFlipadst => "ADST_FLIPADST",
            Self::FlipadstAdst => "FLIPADST_ADST",
            Self::Idtx => "IDTX",
            Self::VDct => "V_DCT",
            Self::HDct => "H_DCT",
            Self::VAdst => "V_ADST",
            Self::HAdst => "H_ADST",
            Self::VFlipadst => "V_FLIPADST",
            Self::HFlipadst => "H_FLIPADST",
        }
    }
}

/// The block adaptive weighted prediction of a single-reference block
/// (§ 5.20.7.6, § 7.13.3.25).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct Bawp {
    /// `explicit_bawp_scale` of a block that codes `explicit_bawp = 1`;
    /// `None` codes `explicit_bawp = 0`.
    pub explicit_scale: Option<bool>,
    /// `use_bawp_chroma`, where the block has chroma.
    pub chroma: bool,
}

/// The inter-intra prediction of a single-reference block (§ 5.20.7.15).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct InterIntra {
    /// `interintra_mode`, below [`INTERINTRA_MODES`]: `II_DC_PRED`,
    /// `II_V_PRED`, `II_H_PRED` or `II_SMOOTH_PRED`.
    pub mode: u8,
    /// `WedgeIndex` of a block that codes `wedge_interintra = 1`.
    pub wedge: Option<u8>,
}

/// A single-reference `YMode` (§ 5.20.7.11).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum InterMode {
    /// `NEARMV`: the DRL candidate.
    Near,
    /// `GLOBALMV`: the global motion vector.
    Global,
    /// `NEWMV`: the DRL candidate plus a coded difference.
    New,
}

/// The single-reference prediction of one leaf.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct InterModes {
    /// The reference list index.
    pub ref_frame: usize,
    /// `YMode`.
    pub mode: InterMode,
    /// `RefMvIdx`; `GLOBALMV` ignores it.
    pub drl: usize,
    /// The block motion vector of `NEWMV`.
    pub mv: MotionVector,
    /// `interp_filter`.
    pub filter: InterpolationFilter,
    /// The block `MvPrecision` of a `NEWMV` below the frame precision.
    pub precision: Option<u8>,
    /// `use_amvd` of a `NEWMV`.
    pub amvd: bool,
    /// The inter-intra prediction, where read.
    pub interintra: Option<InterIntra>,
    /// The block adaptive weighted prediction, where read.
    pub bawp: Option<Bawp>,
}

/// The compound type of a compound leaf (§ 5.20.7.16) with its weight
/// (§ 5.20.7.6).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum CompoundType {
    /// `COMPOUND_AVERAGE` with `cwp_idx` coding index `cwp`, below
    /// [`MAX_CWP_NUM`]; `0` is `CWP_EQUAL`.
    Average {
        /// The `Cwp_Weighting_Factor` column.
        cwp: u8,
    },
    /// `COMPOUND_WEDGE` with `WedgeIndex` `index` and `wedge_sign` `sign`.
    Wedge {
        /// `WedgeIndex`, an entry of `Wedge_Angle_Dist_2_Index`.
        index: u8,
        /// `wedge_sign`.
        sign: bool,
    },
    /// `COMPOUND_DIFFWTD` with `mask_type` `inverse`.
    DiffWeighted {
        /// `mask_type`.
        inverse: bool,
    },
}

impl Default for CompoundType {
    fn default() -> Self {
        Self::Average { cwp: 0 }
    }
}

/// The compound prediction of one leaf.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct CompoundModes {
    /// The reference list indices.
    pub refs: (usize, usize),
    /// `YMode`.
    pub mode: CompoundMode,
    /// `RefMvIdx` per list.
    pub drl: [usize; 2],
    /// The block vectors of the lists that code a difference.
    pub mvs: [MotionVector; 2],
    /// `jmvd_scale_mode` for `JOINT_NEWMV`.
    pub jmvd_scale_mode: u8,
    /// `use_amvd` (§ 5.20.7.6 `allow_amvd_mode`).
    pub amvd: bool,
    /// `interp_filter`.
    pub filter: InterpolationFilter,
    /// `use_optflow`.
    pub optflow: bool,
    /// `use_refinemv`.
    pub refinemv: bool,
    /// `use_local_warp` (§ 5.20.7.14).
    pub local_warp: bool,
    /// The compound type.
    pub blend: CompoundType,
}

/// How a warp leaf builds its model.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum WarpModel {
    /// `WARPMV`: the `RefWarpIdx` candidate supplies model and vector.
    Candidate,
    /// `WARP_NEWMV` with `LOCALWARP`: least squares over the neighbours.
    Local,
    /// `WARP_NEWMV` with `EXTENDWARP`: the neighbour model extended.
    Extend,
    /// `WARP_NEWMV` with `DELTAWARP`: the `RefWarpIdx` candidate plus the
    /// coded `warp_delta_param` values of model indices 2 to 5.
    Delta {
        /// `warp_delta_precision`.
        high_precision: bool,
        /// The signed coded values.
        values: [i32; 4],
    },
}

/// The warp prediction of one leaf.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct WarpModes {
    /// The reference list index.
    pub ref_frame: usize,
    /// The model.
    pub model: WarpModel,
    /// `RefWarpIdx` of [`WarpModel::Candidate`] and [`WarpModel::Delta`].
    pub warp_idx: usize,
    /// `RefMvIdx` of a `WARP_NEWMV`.
    pub drl: usize,
    /// The block vector.
    pub mv: Option<MotionVector>,
    /// The block `MvPrecision` of a `WARP_NEWMV`.
    pub precision: Option<u8>,
    /// The inter-intra prediction of a `WARPMV` block.
    pub interintra: Option<InterIntra>,
}

/// The prediction of one inter leaf.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum InterPrediction {
    /// A single-reference block.
    Single(InterModes),
    /// A compound block.
    Compound(CompoundModes),
    /// A `WARPMV` or `WARP_NEWMV` block.
    Warp(WarpModes),
    /// A skip-mode block: `NEAR_NEARMV` over the `skip_mode_frames` pair with
    /// skip-DRL index `drl`.
    SkipMode {
        /// The skip-DRL index.
        drl: usize,
    },
}
