// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use splot_recon::{DpcmDirection, InterIntraMode, InterpolationFilter, PlaneRect};

pub use crate::bitstream::tile_payload::SupportedChromaMode as ChromaIntraMode;
use crate::bitstream::tile_payload::{CflMultiDirection, CflParams, GeneralIntraBlockModes};
pub use crate::encoder_syntax::{InterMode, IntraMode};
pub use crate::prediction::inter::{CompoundMode, MotionVector};
use crate::residual::pipeline::{RectChromaPlan, RectLumaPlan};

pub_enums! {
    /// Prediction facts from the decoded block syntax and its prediction plan.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum BlockPrediction {
        Intra(BlockIntraPrediction), Inter(BlockInterPrediction), IntraBlockCopy,
        /// The decoder has no prediction facts for this block.
        Unavailable,
    }
    /// The luma intra prediction selected by the decoder.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum BlockLumaPrediction {
        Mode {
            mode: IntraMode,
            /// Angle and reference line; `None` for a mode without direction.
            direction: Option<BlockLumaDirection>,
            /// Direction of lossless DPCM; `None` when the block does not use it.
            dpcm: Option<DpcmDirection>,
        },
        Palette { color_count: u8 },
        Dip { mode: u8, transpose: bool },
    }
    /// The chroma intra prediction selected by the decoder.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum BlockChromaPrediction {
        Mode {
            mode: ChromaIntraMode, angle_delta: Option<BlockChromaAngleDelta>,
            dpcm: Option<DpcmDirection>,
        },
        Cfl(BlockChromaFromLuma),
    }
    /// How the decoder obtains the chroma angle delta.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum BlockChromaAngleDelta {
        /// Delta of the luma mode, in steps of three degrees.
        FromLuma(i8),
        /// Delta that the decoder derives for chroma, in steps of three degrees.
        Derived(i8),
    }
    /// The decoder's chroma-from-luma parameter selection.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum BlockChromaFromLuma {
        Explicit { alpha_u: i8, alpha_v: i8 },
        DerivedAlpha, MultiDirect, MultiAbove, MultiLeft,
    }
    /// The block's inter prediction mode.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum BlockInterMode {
        Single(InterMode), Compound(CompoundMode), Warp(BlockWarpSource),
        /// Zero motion that a block refresh unit infers.
        BlockRefresh,
    }
    /// Source of a warp model for a block in a warp mode.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum BlockWarpSource {
        /// A fit over local samples.
        Local,
        /// An extension of the model of a neighbour.
        Extended,
        /// A candidate model plus coded differences.
        Delta,
        /// A candidate model without a change.
        Candidate,
    }
    /// The motion-vector precision that applies to the block syntax.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum BlockMotionPrecision {
        /// Steps of eight luma samples.
        EightPel,
        FourPel, TwoPel, OnePel, HalfPel, QuarterPel,
        /// Steps of one eighth of a luma sample.
        EighthPel,
    }
    /// The identity of an inter predictor's reference within its coded frame.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum BlockReference {
        Frame {
            /// Index in the reference list of the frame.
            list_index: u8,
            /// Reference buffer slot when the decoder read the frame header.
            slot: u32,
            /// Whether prediction scales the reference; `None` when its size is unknown.
            scaled: Option<bool>,
        },
        /// The synthetic reference of temporal interpolated prediction.
        Tip,
    }
    /// Motion facts the decoder resolved for a block.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum BlockMotion { Inter(BlockInterMotion), IntraBlockCopy(BlockCopyMotion) }
    /// Subblock motion steps in the inter prediction plan.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum BlockMotionRefinement {
        None,
        /// Subblock motion of the synthetic TIP reference.
        Tip,
        Compound { refine_mv: bool, optical_flow: bool },
    }
    /// The compound blending operation and its resolved parameters.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum BlockCompoundBlend {
        Average {
            implicit_mask: bool,
            /// AV2 compound weight of the first predictor.
            weight: i16,
        },
        DifferenceWeighted { inverse: bool },
        Wedge { index: u8, sign: bool },
    }
}
pub_structs! {
    /// The intra prediction selected for each component of a block.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub struct BlockIntraPrediction {
        /// `None` in a chroma-only tree.
        pub luma: Option<BlockLumaPrediction>,
        /// `None` when the block has no chroma predictor.
        pub chroma: Option<BlockChromaPrediction>,
    }
    /// Directional luma prediction and multiple-reference-line facts.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub struct BlockLumaDirection {
        /// Delta of the luma mode, in steps of three degrees; zero with DPCM.
        pub angle_delta: i8,
        /// Prediction angle of the block; a prediction unit of another shape can use a different one.
        pub angle_degrees: u16,
        /// Selected reference line; 0 is the adjacent line.
        pub reference_line: u8,
        /// Reference line above the block, after the limit at a superblock boundary.
        pub above_reference_line: u8,
        /// The block blends a second reference line into the prediction.
        pub secondary_reference_line: bool,
    }
    /// Inter prediction facts available before motion resolution.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub struct BlockInterPrediction {
        pub mode: BlockInterMode,
        /// References in predictor order; the second is `None` for single-reference prediction.
        pub references: [Option<BlockReference>; 2],
        pub precision: Option<BlockMotionPrecision>,
        /// Coded differences in predictor order, in eighths of a luma sample; `None` when the block codes none.
        pub motion_differences: [Option<MotionVector>; 2],
        pub interpolation: InterpolationFilter, pub inter_intra: Option<InterIntraMode>,
        pub bawp: bool, pub skip_mode: bool, pub adaptive_mvd: bool,
    }
    /// The resolved motion of an inter block before subblock refinement.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub struct BlockInterMotion {
        /// Vectors in predictor order, in eighths of a luma sample.
        pub vectors: [Option<MotionVector>; 2],
        /// `WarpParams` of each predictor; `None` without a warp model.
        pub warp: [Option<[i32; 6]>; 2],
        pub refinement: BlockMotionRefinement,
        /// Blend of two predictors; `None` for single-reference prediction.
        pub blend: Option<BlockCompoundBlend>,
    }
    /// A same-picture block vector and its direct luma source, if present.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub struct BlockCopyMotion {
        /// Block vector in eighths of a luma sample.
        pub vector: MotionVector,
        /// Precision of `difference`; `None` when the block codes none.
        pub precision: Option<BlockMotionPrecision>,
        /// Coded difference; `None` when the block codes none.
        pub difference: Option<MotionVector>,
        /// `morph_pred`.
        pub morph: bool,
        /// Luma rectangle that the block copies; `None` when the vector is fractional.
        pub source: Option<PlaneRect>,
    }
}
impl BlockMotionPrecision {
    pub(crate) const fn from_decoder(value: u8) -> Option<Self> {
        use crate::prediction::inter::read_mv as mv;
        Some(match value {
            mv::MV_PRECISION_EIGHT_PEL => Self::EightPel,
            mv::MV_PRECISION_FOUR_PEL => Self::FourPel,
            mv::MV_PRECISION_TWO_PEL => Self::TwoPel,
            mv::MV_PRECISION_ONE_PEL => Self::OnePel,
            mv::MV_PRECISION_HALF_PEL => Self::HalfPel,
            mv::MV_PRECISION_QUARTER_PEL => Self::QuarterPel,
            mv::MV_PRECISION_EIGHTH_PEL => Self::EighthPel,
            _ => return None,
        })
    }
}
impl BlockLumaPrediction {
    #[cold]
    pub(crate) fn from_plan(plan: RectLumaPlan, modes: &GeneralIntraBlockModes) -> Self {
        let direction = match plan {
            RectLumaPlan::Palette { palette, .. } => {
                return Self::Palette {
                    color_count: palette.size() as u8,
                };
            }
            RectLumaPlan::Dip {
                mode, transpose, ..
            } => return Self::Dip { mode, transpose },
            RectLumaPlan::Directional { p_angle, mrl, .. } => {
                let (rl, arl, srl) = mrl.map_or((0, 0, false), |m| {
                    (m.mrl_index, m.above_mrl_index, m.secondary_mrl)
                });
                Some(BlockLumaDirection {
                    angle_delta: modes.angle_delta_y,
                    angle_degrees: p_angle,
                    reference_line: rl,
                    above_reference_line: arl,
                    secondary_reference_line: srl,
                })
            }
            RectLumaPlan::Dc { .. } | RectLumaPlan::Paeth { .. } | RectLumaPlan::Smooth { .. } => {
                None
            }
        };
        Self::Mode {
            mode: modes.y_mode,
            direction,
            dpcm: modes.luma_dpcm_direction(),
        }
    }
}
impl BlockChromaPrediction {
    #[cold]
    pub(crate) fn from_plan(plan: RectChromaPlan, uses_luma_delta: bool) -> Self {
        let (mode, angle_delta, dpcm) = match plan {
            RectChromaPlan::Mode(mode, dpcm) => (mode, None, dpcm),
            RectChromaPlan::Directional {
                mode,
                angle_delta_uv,
                dpcm,
            } => {
                let d = if uses_luma_delta {
                    BlockChromaAngleDelta::FromLuma(angle_delta_uv)
                } else {
                    BlockChromaAngleDelta::Derived(angle_delta_uv)
                };
                (mode, Some(d), dpcm)
            }
            RectChromaPlan::Cfl { params, .. } => {
                use BlockChromaFromLuma as C;
                return Self::Cfl(match params {
                    CflParams::Explicit { alpha_u, alpha_v } => C::Explicit { alpha_u, alpha_v },
                    CflParams::DerivedAlpha => C::DerivedAlpha,
                    CflParams::Multi { direction } => match direction {
                        CflMultiDirection::Direct => C::MultiDirect,
                        CflMultiDirection::Above => C::MultiAbove,
                        CflMultiDirection::Left => C::MultiLeft,
                    },
                });
            }
        };
        Self::Mode {
            mode,
            angle_delta,
            dpcm,
        }
    }
}
