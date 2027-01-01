// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Intra block copy of the encoder facade (§ 5.20.5.4): the block vectors
//! a leaf may code (§ 6.19.7.12 `is_mv_valid`), their syntax, the copy
//! prediction and the publication, through the decoder's intra-frame state.

use core::ops::Range;

use crate::symbol_encoder::SymbolSink;
use splot_decode::codec_shared::filters::wienerns_lr::intrabc_ref_mv_stack::IntrabcRefMvs;

use super::encoder_leaf::{EncoderInterTile, MvdCoding};
use super::{
    EncoderSyntaxError, IntraTileSyntax, LeafBlock, MotionVector, Partition, Result,
    TransformBlock, TxPartition, rule,
};
use splot_decode::codec_shared::prediction::inter::read_mv::{
    MV_PRECISION_ONE_PEL, MV_PRECISION_QUARTER_PEL, MvReadConfig,
};
use splot_decode::codec_shared::tile_payload::cdf::TileCdfSelector;
use splot_decode::codec_shared::tile_payload::partition_traversal::GeneralIntraLeafMode;

struct LocalRegions<'a> {
    regions: [(usize, usize); 4],
    len: usize,
    tile: &'a EncoderInterTile,
}

fn mv_precision_valid(mv: [i32; 2], quarter: bool) -> bool {
    (mv[0] | mv[1]).trailing_zeros() >= 3 || (quarter && (mv[0] | mv[1]) & 1 == 0)
}

fn check_bv_valid(
    frame: &BvFrame,
    mv: [i32; 2],
    quarter: bool,
    global: bool,
    local_ok: impl FnOnce(usize, usize, usize, usize) -> bool,
) -> bool {
    mv_precision_valid(mv, quarter)
        && (local_bv_bounds(frame, mv).is_some_and(|(r0, r1, c0, c1)| local_ok(r0, r1, c0, c1))
            || global && global_bv_valid(frame, mv))
}

/// On-demand block-vector validity checker without precomputing all 1,024 cells of [`LocalArea`].
pub(crate) struct IntrabcChecker<'a> {
    frame: BvFrame,
    local: Option<LocalRegions<'a>>,
    quarter: bool,
    global: bool,
}

impl IntrabcChecker<'_> {
    pub(crate) fn valid(&self, bv: MotionVector) -> bool {
        check_bv_valid(
            &self.frame,
            [bv.row, bv.col],
            self.quarter,
            self.global,
            |r0, r1, c0, c1| {
                self.local.as_ref().is_some_and(|local| {
                    (r0 / CHUNK4..=r1 / CHUNK4).all(|br| {
                        (c0 / CHUNK4..=c1 / CHUNK4)
                            .all(|bc| local.regions[..local.len].contains(&(br, bc)))
                    }) && (r0..=r1).all(|r| {
                        (c0..=c1).all(|c| local.tile.intrabc_coded_base_col(r, c).is_some())
                    })
                })
            },
        )
    }
}

/// The block vectors one leaf may code, see
/// [`IntraTileSyntax::intrabc_vectors`].
#[derive(Clone, Debug)]
pub struct IntrabcVectors(BvFrame, Option<LocalArea>, bool, bool);

impl IntrabcVectors {
    /// Whether the leaf may code the block vector `bv`.
    #[must_use]
    pub fn valid(&self, bv: MotionVector) -> bool {
        check_bv_valid(
            &self.0,
            [bv.row, bv.col],
            self.2,
            self.3,
            |r0, r1, c0, c1| {
                self.1
                    .as_ref()
                    .is_some_and(|area| area.all_coded(r0, r1, c0, c1))
            },
        )
    }

    /// Whether `bv` may code `morph_pred = 1`: § 6.19.5.4 requires
    /// `is_offset_mv_valid( -1, -1 )`, the vector one sample up and left,
    /// whose source holds the reference template.
    #[must_use]
    pub fn morph_valid(&self, bv: MotionVector) -> bool {
        self.valid(MotionVector {
            row: bv.row - 8,
            col: bv.col - 8,
        })
    }
}

/// An intra block copy of a leaf (§ 5.20.5.4).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IntrabcModes {
    /// The block vector in 1/8 samples: whole or quarter samples.
    pub bv: MotionVector,
    /// `RefMvIdx`, below the length of [`IntraTileSyntax::intrabc_ref_bvs`].
    pub drl: usize,
    /// `morph_pred`: the § 7.13.3.26 morphological luma prediction, only
    /// where [`IntraTileSyntax::intrabc_morph_coded`] says it is coded.
    pub morph: bool,
}

impl IntraTileSyntax {
    /// Whether `leaf` codes `use_intrabc` (§ 5.20.5.3, § 5.20.7.3): a frame
    /// with `allow_intrabc`, a leaf of at most 64x64 other than 64x64 that
    /// may code `is_inter = 0`, in a `MIXED_REGION` of an inter frame.
    #[must_use]
    pub fn intrabc_allowed(&self, leaf: &LeafBlock) -> bool {
        self.intra_allowed(leaf)
            && self
                .inter
                .as_ref()
                .is_some_and(|inter| inter.tile.intrabc_contexts(&leaf.frontier).is_some())
    }

    /// Whether the frame codes `allow_intrabc` with the local area, whose
    /// vectors depend on the leaves coded before.
    #[must_use]
    pub fn intrabc_local_area(&self) -> bool {
        self.inter
            .as_ref()
            .is_some_and(|inter| inter.tile.intrabc_local_area())
    }

    /// Whether an IntraBC leaf can copy from the global area.
    pub(crate) fn copies_globally(&self) -> bool {
        let inter = self.inter.as_ref();
        inter.is_some_and(|inter| inter.tile.intrabc_areas().0)
    }

    /// How many superblock columns to its right a superblock can copy from, two
    /// superblock rows up, then three, up to `rows - 1`; empty in a frame
    /// without the global area.
    pub(crate) fn copy_reach(&self, rows: usize) -> Vec<usize> {
        if !self.copies_globally() {
            return Vec::new();
        }
        (2..rows)
            .map(|above| global_reach(self.sb_size4 * 4, above))
            .collect()
    }

    /// The reference block vector of each `RefMvIdx` of `leaf` (§ 7.12).
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] when `leaf` codes no `use_intrabc`.
    pub fn intrabc_ref_bvs(&mut self, leaf: &LeafBlock) -> Result<Vec<MotionVector>> {
        Ok(self.intrabc_stack(leaf)?.to_vec())
    }

    pub(crate) fn intrabc_stack(&mut self, leaf: &LeafBlock) -> Result<IntrabcRefMvs> {
        if !self.intrabc_allowed(leaf) {
            return Err(NO_INTRABC);
        }
        self.inter_state()?
            .tile
            .intrabc_ref_mvs(&leaf.frontier)
            .map_err(rule("IntraBC vector stack"))
    }

    /// Whether IntraBC leaves code `morph_pred` (§ 5.20.5.4): an intra
    /// frame with `allow_screen_content_tools` and `enable_bawp`.
    #[must_use]
    pub fn intrabc_morph_coded(&self) -> bool {
        self.inter.as_ref().is_some_and(|inter| {
            inter.tile.is_intra_frame()
                && inter.tile.frame_header().allow_screen_content_tools == Some(true)
                && inter.tile.sequence_header().inter.enable_bawp
        })
    }

    pub(crate) fn intrabc_force_integer_mv(&self) -> bool {
        self.inter
            .as_ref()
            .is_some_and(|inter| inter.tile.force_integer_mv())
    }

    /// Whether an out-of-frame or right-of-tile region overwrote an older
    /// buffer before `row`, `col`: on `128x128` superblocks, a right-of-tile
    /// `64x64` region unless `Partition::Vert` is implied; on `256x256`
    /// superblocks in the top-right `128x128` quadrant when the bottom rows leave
    /// the tile and `Partition::Vert` is allowed, an out-of-frame bottom-left
    /// `64x64` chunk may overwrite its buffer index before `4..8`.
    fn outside_region_first(&self, (row, col): (usize, usize)) -> Result<bool> {
        let (top, left) = (row / self.sb_size4, col / self.sb_size4);
        let (top, left) = (top * self.sb_size4, left * self.sb_size4);
        if self.sb_size4 == 64 {
            let (dy, dx) = ((row - top) / CHUNK4, (col - left) / CHUNK4);
            if dx < 2 || (dy < 2 && top + self.sb_size4 <= self.tile.0.end) {
                return Ok(false);
            }
            let options = self.partition_options(self.superblock_root(top, left))?;
            return Ok(options.allows(Partition::Vert));
        }
        if self.sb_size4 != 32 {
            return Ok(false);
        }
        let options = self.partition_options(self.superblock_root(top, left))?;
        if row - top < CHUNK4 || left + CHUNK4 < self.tile.1.end {
            return Ok(false);
        }
        Ok(options.unread() != Some(Partition::Vert))
    }

    fn allow_extra_ibc_range(&self, (row, col): (usize, usize)) -> bool {
        if !self.allow_extra_ibc_range || self.sb_size4 != 32 {
            return false;
        }
        let (top, left) = (
            (row / self.sb_size4) * self.sb_size4,
            (col / self.sb_size4) * self.sb_size4,
        );
        row - top >= CHUNK4 && col - left < CHUNK4
    }

    fn bv_context(
        &self,
        leaf: &LeafBlock,
    ) -> Option<(BvFrame, &EncoderInterTile, bool, bool, bool)> {
        let size = leaf.dimensions().ok()?;
        if !self.intrabc_allowed(leaf) {
            return None;
        }
        let tile = &self.inter.as_ref()?.tile;
        let geometry = leaf.frontier.chroma_ref_geometry();
        let chroma = leaf.frontier.has_chroma.then(|| {
            let chroma_size = geometry.size();
            let sdp = tile.sequence_header().partition.enable_sdp;
            ChromaRef {
                mi: (geometry.row(), geometry.col()),
                size: (chroma_size.width_samples(), chroma_size.height_samples()),
                local: !(sdp && tile.is_intra_frame()),
            }
        });
        let mi = (leaf.row4(), leaf.col4());
        let (global, local) = tile.intrabc_areas();
        let outside_first = local && self.outside_region_first(mi).ok()?;
        let allow_extra_ibc_range = global && self.allow_extra_ibc_range(mi);
        let frame = BvFrame {
            mi,
            size,
            tile: self.tile.clone(),
            sb_size: self.sb_size4 * 4,
            chroma,
            allow_extra_ibc_range,
        };
        Some((frame, tile, outside_first, global, local))
    }

    pub(crate) fn intrabc_checker(&self, leaf: &LeafBlock) -> Option<IntrabcChecker<'_>> {
        let (frame, tile, outside_first, global, local) = self.bv_context(leaf)?;
        let local = local.then(|| {
            let coded = |row, col| tile.intrabc_coded_base_col(row, col);
            let (regions, len) =
                local_regions(frame.mi, frame.sb_size, outside_first, coded, |r, c| {
                    tile.is_bru_inactive(r, c)
                });
            LocalRegions { regions, len, tile }
        });
        Some(IntrabcChecker {
            frame,
            local,
            quarter: !tile.force_integer_mv(),
            global,
        })
    }

    pub(crate) fn intrabc_samples_and_checker(
        &mut self,
        leaf: &LeafBlock,
    ) -> Option<(&mut super::Samples, IntrabcChecker<'_>)> {
        let (frame, _, outside_first, global, local) = self.bv_context(leaf)?;
        let tile = &self.inter.as_ref()?.tile;
        let local = local.then(|| {
            let coded = |row, col| tile.intrabc_coded_base_col(row, col);
            let (regions, len) =
                local_regions(frame.mi, frame.sb_size, outside_first, coded, |r, c| {
                    tile.is_bru_inactive(r, c)
                });
            LocalRegions { regions, len, tile }
        });
        let checker = IntrabcChecker {
            frame,
            local,
            quarter: !tile.force_integer_mv(),
            global,
        };
        Some((&mut self.samples, checker))
    }

    /// Whether the luma block `(x, y, w, h)` of an intra frame can use the block
    /// vector `mv`, before the partition of its superblock is known: the cells
    /// of a 64x64 region are coded in Z-order, and the local area is that region
    /// and the three to its left.
    pub(crate) fn copy_in_reach(
        &self,
        (x, y, w, h): (usize, usize, usize, usize),
        mv: [i32; 2],
    ) -> bool {
        let frame = BvFrame {
            mi: (y / 4, x / 4),
            size: (w, h),
            tile: self.tile.clone(),
            sb_size: self.sb_size4 * 4,
            chroma: None,
            allow_extra_ibc_range: false,
        };
        let (Some(inter), Some(edges)) = (&self.inter, source_edges(&frame, mv)) else {
            return false;
        };
        let (global, local) = inter.tile.intrabc_areas();
        let [top, left, bottom, right] = edges.map(|edge| edge as usize);
        let order = |x: usize, y: usize| {
            let cell =
                |z: usize, bit: usize| z | ((x >> bit & 1) | (y >> bit & 1) << 1) << (2 * bit);
            (x / 64, (2..6).fold(0, cell))
        };
        let sb64_clear = frame.sb_size != 64
            || ((left / 64)..(x / 64)).all(|col| !inter.tile.is_bru_inactive(y / 64, col));
        let near = [top / 64, (bottom - 1) / 64] == [y / 64; 2]
            && left / 64 + 3 >= x / 64
            && order(right - 1, bottom - 1) < order(x, y)
            && sb64_clear;
        global && global_bv_valid(&frame, mv) || local && near
    }

    /// The block vectors `leaf` may code, `None` when it codes no
    /// `use_intrabc`: vectors that § 6.19.7.12 `is_mv_valid` accepts, with
    /// `allow_global_intrabc` for the global area, with `allow_local_intrabc`
    /// (the only area of an inter frame) for the local area in a strict
    /// subset of § 6.19.7.12 `check_valid_local_ibc`.
    #[must_use]
    pub fn intrabc_vectors(&self, leaf: &LeafBlock) -> Option<IntrabcVectors> {
        let (frame, tile, outside_first, global, local) = self.bv_context(leaf)?;
        let area = local.then(|| {
            let coded = |row, col| tile.intrabc_coded_base_col(row, col);
            LocalArea::new(frame.mi, frame.sb_size, outside_first, coded, |r, c| {
                tile.is_bru_inactive(r, c)
            })
        });
        Some(IntrabcVectors(
            frame,
            area,
            !tile.force_integer_mv(),
            global,
        ))
    }

    /// Plans the IntraBC leaf `leaf` of `modes` with the luma transform split
    /// by `partition`: predicts it by the copy and returns its transform
    /// blocks as [`Self::plan_inter_leaf_partitioned`] does.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for a vector or partition `leaf`
    /// cannot code.
    pub fn plan_intrabc_leaf(
        &mut self,
        leaf: &LeafBlock,
        modes: IntrabcModes,
        partition: TxPartition,
    ) -> Result<Vec<TransformBlock>> {
        let split = self.partitioned_tx_size(leaf, partition)?;
        let valid = self.intrabc_checker(leaf).is_some_and(|checker| {
            checker.valid(modes.bv)
                && (!modes.morph
                    || checker.valid(MotionVector {
                        row: modes.bv.row - 8,
                        col: modes.bv.col - 8,
                    }))
        });
        if !valid {
            return Err(EncoderSyntaxError::Unsupported("this IntraBC vector"));
        }
        let motion = self.inter_ref()?.tile.intrabc_motion(modes.drl);
        let intrabc = Some((modes.bv, modes.morph));
        let mut blocks = Vec::with_capacity(8);
        self.plan_motion_leaf(leaf, (motion, intrabc), (partition, split), &mut blocks)?;
        Ok(blocks)
    }

    /// Writes `use_intrabc` of `leaf` and, for an IntraBC leaf (`skip` is
    /// `Some`), its `skip_txfm` (§ 5.20.5.3); nothing for a leaf that codes
    /// no `use_intrabc`.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for an IntraBC leaf where `leaf` codes
    /// none, or for a write failure.
    pub fn write_use_intrabc(
        &mut self,
        leaf: &LeafBlock,
        skip: Option<bool>,
        symbols: &mut dyn SymbolSink,
    ) -> Result<()> {
        let contexts = self
            .inter
            .as_ref()
            .and_then(|inter| inter.tile.intrabc_contexts(&leaf.frontier));
        let Some(contexts) = contexts else {
            return match skip {
                Some(_) => Err(NO_INTRABC),
                None => Ok(()),
            };
        };
        if skip.is_some() && self.leaf_segment_forces_globalmv() {
            return Err(EncoderSyntaxError::Unsupported(
                "IntraBC in SEG_LVL_SKIP or SEG_LVL_GLOBALMV segment",
            ));
        }
        let ctx = contexts.use_intrabc;
        self.put(
            symbols,
            TileCdfSelector::Intrabc { ctx },
            usize::from(skip.is_some()),
        )?;
        match skip {
            Some(skip) => {
                let ctx = contexts.skip;
                self.put(symbols, TileCdfSelector::Skip { ctx }, usize::from(skip))
            }
            None => Ok(()),
        }
    }

    /// Writes the § 5.20.5.4 IntraBC syntax of `leaf` under `modes`:
    /// `intrabc_mode`, the `intrabc_drl_mode` bits, `intrabc_precision`
    /// (quarter samples for a fractional vector), the vector difference and
    /// `morph_pred`.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] for an index or vector `leaf` cannot
    /// code, or for a write failure.
    pub fn write_intrabc_modes(
        &mut self,
        leaf: &LeafBlock,
        modes: IntrabcModes,
        symbols: &mut dyn SymbolSink,
    ) -> Result<()> {
        let refs = self.intrabc_stack(leaf)?;
        self.write_intrabc_with_refs(leaf, modes, &refs, symbols)
    }

    pub(crate) fn write_intrabc_with_refs(
        &mut self,
        leaf: &LeafBlock,
        modes: IntrabcModes,
        refs: &IntrabcRefMvs,
        symbols: &mut dyn SymbolSink,
    ) -> Result<()> {
        let reference = *refs.get(modes.drl).ok_or(NO_INTRABC)?;
        let tile = &self.inter_ref()?.tile;
        let contexts = tile.intrabc_contexts(&leaf.frontier).ok_or(NO_INTRABC)?;
        let force_integer_mv = tile.force_integer_mv();
        let morph_coded = self.intrabc_morph_coded();
        if modes.morph && !morph_coded {
            return Err(EncoderSyntaxError::Unsupported("morph_pred in this frame"));
        }
        let mode = usize::from(modes.bv == reference);
        self.put(symbols, TileCdfSelector::IntrabcMode, mode)?;
        let max = refs.len() - 1;
        for idx in 0..max {
            literal(symbols, u32::from(modes.drl > idx), 1)?;
            if modes.drl <= idx {
                break;
            }
        }
        if mode == 0 {
            let (precision, mvd) = coded_difference(modes.bv, reference);
            let quarter = precision == MV_PRECISION_QUARTER_PEL;
            if quarter && (force_integer_mv || (modes.bv.row | modes.bv.col) & 1 != 0) {
                return Err(EncoderSyntaxError::Unsupported("this IntraBC vector"));
            }
            if !force_integer_mv {
                self.put(
                    symbols,
                    TileCdfSelector::IntrabcPrecision,
                    usize::from(quarter),
                )?;
            }
            let coding = MvdCoding {
                precision,
                use_amvd: false,
                derive_sign: false,
                derive_threshold: 1,
            };
            let config = MvReadConfig::intrabc(precision);
            super::mv::write_mvds_with(
                (&mut self.cdfs, &mut self.journal),
                (coding, config),
                &[mvd],
                symbols,
            )?;
        }
        if morph_coded {
            let ctx = contexts.morph_pred;
            self.put(
                symbols,
                TileCdfSelector::MorphPred { ctx },
                usize::from(modes.morph),
            )?;
        }
        Ok(())
    }

    /// Publishes the coded IntraBC leaf `leaf` with `skip_txfm = skip` into
    /// the neighbour, IntraBC, motion and `BlockDecoded` state.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError`] without a planned IntraBC leaf.
    pub fn publish_intrabc_leaf(&mut self, leaf: &LeafBlock, skip: bool) -> Result<()> {
        let (mv, morph) = self.take_planned_intrabc(leaf)?;
        let state = self.inter.as_mut().ok_or(NO_INTRABC)?;
        if skip {
            state
                .tile
                .reset_skip_contexts(&leaf.frontier, &mut self.coeff)
                .map_err(rule("coefficient contexts"))?;
        }
        let tile = &mut self.inter_state()?.tile;
        tile.publish_intrabc(&leaf.frontier, mv, (morph, skip));
        self.publish_leaf_modes(leaf, GeneralIntraLeafMode::no_luma_mode().mark_intrabc())?;
        self.end_leaf_segment();
        Ok(())
    }
}

/// The precision that codes `bv` and its difference from `reference`: quarter
/// samples for a fractional vector, else whole samples from `reference`
/// lowered to them.
pub(crate) fn coded_difference(bv: MotionVector, reference: MotionVector) -> (u8, MotionVector) {
    let (precision, base) = if (bv.row | bv.col) & 7 != 0 {
        (MV_PRECISION_QUARTER_PEL, reference)
    } else {
        (MV_PRECISION_ONE_PEL, lower_to_whole(reference))
    };
    let mvd = MotionVector {
        row: bv.row - base.row,
        col: bv.col - base.col,
    };
    (precision, mvd)
}

/// `pred` with each component rounded to whole samples as § 7.10.2.11
/// `lower_mv_precision` does for `MV_PRECISION_ONE_PEL`.
fn lower_to_whole(pred: MotionVector) -> MotionVector {
    splot_decode::codec_shared::prediction::inter::read_mv::lower_mv_precision(
        MV_PRECISION_ONE_PEL,
        pred,
    )
}

fn literal(symbols: &mut dyn SymbolSink, value: u32, bits: u32) -> Result<()> {
    symbols.literal(value, bits).map_err(rule("symbol write"))
}

const NO_INTRABC: EncoderSyntaxError = EncoderSyntaxError::Unsupported("IntraBC in this block");

/// `INTRABC_DELAY_SB64` (§ 3).
const INTRABC_DELAY_SB64: i64 = 4;
/// `MI_SIZE` (§ 3).
const MI_SIZE: i64 = 4;

/// A leaf and the tile it lies in, in luma 4x4 units.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct BvFrame {
    /// `MiRow`, `MiCol` of the leaf.
    pub(super) mi: (usize, usize),
    /// `Block_Width[MiSize]`, `Block_Height[MiSize]` in samples.
    pub(super) size: (usize, usize),
    /// `MiRowStart..MiRowEnd` and `MiColStart..MiColEnd`.
    pub(super) tile: (Range<usize>, Range<usize>),
    /// `Block_Width[SbSize]` (= `Block_Height[SbSize]`) in samples.
    pub(super) sb_size: usize,
    /// The chroma reference block of a leaf with `HasChroma`.
    pub(super) chroma: Option<ChromaRef>,
    /// § 5.20.3.2 `AllowExtraIBCRange`: `128x128` `PARTITION_HORZ | PARTITION_SPLIT`.
    pub(super) allow_extra_ibc_range: bool,
}

/// The block whose chroma a leaf with `HasChroma` codes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ChromaRef {
    /// `ChromaMiRow`, `ChromaMiCol`.
    pub(super) mi: (usize, usize),
    /// `Block_Width[ChromaMiSize]`, `Block_Height[ChromaMiSize]` in samples.
    pub(super) size: (usize, usize),
    /// `!enable_sdp || !FrameIsIntra`: the local area checks this block.
    pub(super) local: bool,
}

/// The 64x64 local IntraBC buffers (§ 6.19.7.12 `check_valid_local_ibc`)
/// a leaf copies from, each with the coded flags of its 16x16 4x4 cells.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct LocalArea {
    /// `(bufRow, bufCol)` and one bit per coded 4x4 cell, a `u16` per row.
    chunks: [((usize, usize), [u16; 16]); 4],
    len: usize,
}

/// 4x4 cells per side of an `IBC_BUFFER_SIZE` (§ 3) region.
const CHUNK4: usize = 16;

fn local_regions(
    mi: (usize, usize),
    sb_size: usize,
    outside_first: bool,
    base_col: impl Fn(usize, usize) -> Option<usize>,
    is_bru_inactive: impl Fn(usize, usize) -> bool,
) -> ([(usize, usize); 4], usize) {
    let cur = (mi.0 / CHUNK4, mi.1 / CHUNK4);
    let entered = |(r, c): (usize, usize)| base_col(r * CHUNK4, c * CHUNK4) == Some(c * CHUNK4);
    let untouched = |(r, c): (usize, usize)| {
        (0..CHUNK4 * CHUNK4)
            .all(|i| base_col(r * CHUNK4 + i / CHUNK4, c * CHUNK4 + i % CHUNK4).is_none())
    };
    let index = |(r, c): (usize, usize)| (c & 1) | ((r & 1) << 1);
    let mut regions = [(0usize, 0usize); 4];
    regions[0] = cur;
    let mut len = 1usize;
    match sb_size {
        64 => {
            for k in 1..=3 {
                let Some(col) = cur.1.checked_sub(k) else {
                    break;
                };
                if is_bru_inactive(cur.0, col) {
                    break;
                }
                regions[len] = (cur.0, col);
                len += 1;
            }
        }
        128 => {
            let (top, col0) = (cur.0 & !1, cur.1 & !1);
            let own = [col0, col0 + 1].map(|col| ((top, col), true));
            let previous = [2, 1].map(|k| {
                let newer = (top, col0 + (k & 1));
                let kept = col0 >= k && !(outside_first && k == 1) && untouched(newer);
                ((top, col0.wrapping_sub(k)), kept)
            });
            for (at, ok) in own.into_iter().chain(previous) {
                if ok && index(at) != index(cur) && entered(at) && len < regions.len() {
                    regions[len] = at;
                    len += 1;
                }
            }
        }
        256 => {
            const VERT_ORDER: [usize; 16] = [0, 1, 2, 3, 8, 9, 10, 11, 4, 5, 6, 7, 12, 13, 14, 15];
            let (top, col0) = (cur.0 & !3, cur.1 & !3);
            let z_at = |z: usize| {
                let dy = ((z >> 3) << 1) | ((z >> 1) & 1);
                let dx = (((z >> 2) & 1) << 1) | (z & 1);
                (top + dy, col0 + dx)
            };
            if let Some(cur_z) = (0..16).find(|&z| z_at(z) == cur) {
                let pos_cur = VERT_ORDER.iter().position(|&v| v == cur_z).unwrap_or(cur_z);
                for z in (0..cur_z).rev() {
                    let at = z_at(z);
                    let idx = index(at);
                    let pos_z = VERT_ORDER.iter().position(|&v| v == z).unwrap_or(z);
                    let vert_conflict = outside_first
                        && pos_z < pos_cur
                        && VERT_ORDER[pos_z + 1..=pos_cur]
                            .iter()
                            .any(|&m| index(z_at(m)) == idx);
                    let conflict = (z + 1..=cur_z).any(|m| index(z_at(m)) == idx)
                        || (z < 4
                            && (4..8).contains(&cur_z)
                            && (8..12).any(|l| index(z_at(l)) == idx && !untouched(z_at(l))))
                        || vert_conflict;
                    if !conflict && entered(at) && len < regions.len() {
                        regions[len] = at;
                        len += 1;
                    }
                }
            }
        }
        _ => {}
    }
    (regions, len)
}

impl LocalArea {
    /// The buffers of the leaf at `mi` in superblocks of `sb_size` samples:
    /// its own 64x64 region; with 64x64 superblocks the three to its left;
    /// with 128x128 superblocks the top regions of the current and the
    /// previous superblock that a leaf entered (`update_ibc_buffers`) and no
    /// later region of their `ibc_buffer_index` replaced; `outside_first`, a
    /// region right of the tile replaced the top-right one. `base_col` gives
    /// the base column of the coded block of a 4x4 cell, `None` uncoded.
    pub(super) fn new(
        mi: (usize, usize),
        sb_size: usize,
        outside_first: bool,
        base_col: impl Fn(usize, usize) -> Option<usize>,
        is_bru_inactive: impl Fn(usize, usize) -> bool,
    ) -> Self {
        let (regions, len) = local_regions(mi, sb_size, outside_first, &base_col, is_bru_inactive);
        let mut chunks = [((0usize, 0usize), [0u16; 16]); 4];
        for (slot, &(r, c)) in chunks[..len].iter_mut().zip(&regions[..len]) {
            let rows = core::array::from_fn(|y| {
                (0..CHUNK4).fold(0u16, |bits, x| {
                    let coded = base_col(r * CHUNK4 + y, c * CHUNK4 + x).is_some();
                    bits | (u16::from(coded) << x)
                })
            });
            *slot = ((r, c), rows);
        }
        Self { chunks, len }
    }

    fn all_coded(&self, row0: usize, row1: usize, col0: usize, col1: usize) -> bool {
        let mut r = row0;
        while r <= row1 {
            let br = r / CHUNK4;
            let ry_start = r % CHUNK4;
            let ry_end = (row1 - br * CHUNK4).min(CHUNK4 - 1);
            let mut c = col0;
            while c <= col1 {
                let bc = c / CHUNK4;
                let cx_start = c % CHUNK4;
                let cx_end = (col1 - bc * CHUNK4).min(CHUNK4 - 1);
                let Some((_, rows)) = self.chunks[..self.len]
                    .iter()
                    .find(|(at, _)| *at == (br, bc))
                else {
                    return false;
                };
                let span = cx_end - cx_start + 1;
                let mask = (((1u32 << span) - 1) << cx_start) as u16;
                if !rows[ry_start..=ry_end]
                    .iter()
                    .all(|&bits| (bits & mask) == mask)
                {
                    return false;
                }
                c = (bc + 1) * CHUNK4;
            }
            r = (br + 1) * CHUNK4;
        }
        true
    }
}

/// Whether the block vector `mv` passes § 6.19.7.12 `is_mv_valid`
/// through `check_valid_local_ibc` under a stricter rule: every 4x4 cell of
/// the checked block (the chroma reference block of a leaf with `HasChroma`
/// unless SDP codes the intra frame, else the leaf) moved by `mv`, with its
/// borders, is coded and lies in a buffer of `area`, and neither of
/// its corners lies at or right of and at or below that block's top-left
/// sample. Not used: the `coloY`/`coloX` case (a buffer that shares its
/// `ibc_buffer_index` with the current one), the lower 64x64 regions of a
/// previous 128x128 superblock, other superblock sizes' older regions, and
/// sources with an uncoded inner 4x4 cell.
fn local_bv_bounds(frame: &BvFrame, mv: [i32; 2]) -> Option<(usize, usize, usize, usize)> {
    source_edges(frame, mv)?;
    let (mi, (w, h)) = match frame.chroma {
        Some(chroma) if chroma.local => (chroma.mi, chroma.size),
        _ => (frame.mi, frame.size),
    };
    let (row0, col0) = (mi.0 as i64 * MI_SIZE, mi.1 as i64 * MI_SIZE);
    let (top, left) = (row0 + i64::from(mv[0] >> 3), col0 + i64::from(mv[1] >> 3));
    let [bottom, right] = borders(mv);
    let (bottom, right) = (top + h as i64 + bottom, left + w as i64 + right);
    if top < 0
        || left < 0
        || [(left, top), (right - 1, bottom - 1)]
            .iter()
            .any(|&(x, y)| x >= col0 && y >= row0)
    {
        return None;
    }
    Some((
        (top / MI_SIZE) as usize,
        ((bottom - 1) / MI_SIZE) as usize,
        (left / MI_SIZE) as usize,
        ((right - 1) / MI_SIZE) as usize,
    ))
}

#[cfg(test)]
pub(super) fn local_bv_valid(frame: &BvFrame, area: &LocalArea, mv: [i32; 2]) -> bool {
    let Some((r0, r1, c0, c1)) = local_bv_bounds(frame, mv) else {
        return false;
    };
    area.all_coded(r0, r1, c0, c1)
}

/// The § 6.19.7.12 `[bottomBorder, rightBorder]` of `mv`: one sample below
/// or right of the block for a fractional row or column.
fn borders(mv: [i32; 2]) -> [i64; 2] {
    mv.map(|c| i64::from(c & 7 != 0))
}

/// The § 6.19.7.12 `[srcTopEdge, srcLeftEdge, srcBottomEdge, srcRightEdge]`
/// of the block vector `mv`: the bottom and right edges of the moved leaf
/// plus their borders, the top and left edges of its moved chroma reference
/// block with `HasChroma`; `None` when they leave the tile.
fn source_edges(frame: &BvFrame, mv: [i32; 2]) -> Option<[i64; 4]> {
    let (delta_row, delta_col) = (i64::from(mv[0] >> 3), i64::from(mv[1] >> 3));
    let top = frame.mi.0 as i64 * MI_SIZE + delta_row;
    let left = frame.mi.1 as i64 * MI_SIZE + delta_col;
    let [bottom, right] = borders(mv);
    let (bottom, right) = (
        top + frame.size.1 as i64 + bottom,
        left + frame.size.0 as i64 + right,
    );
    let (top, left) = match frame.chroma {
        Some(chroma) => (
            chroma.mi.0 as i64 * MI_SIZE + delta_row,
            chroma.mi.1 as i64 * MI_SIZE + delta_col,
        ),
        None => (top, left),
    };
    let (rows, cols) = &frame.tile;
    let inside = top >= rows.start as i64 * MI_SIZE
        && left >= cols.start as i64 * MI_SIZE
        && bottom <= rows.end as i64 * MI_SIZE
        && right <= cols.end as i64 * MI_SIZE;
    inside.then_some([top, left, bottom, right])
}

/// Whether the block vector `mv` (`[row, col]` in 1/8 samples)
/// passes § 6.19.7.12 `is_mv_valid` for the global area (`allow_global_intrabc
/// = 1`), applying `sb64Residual = -1` when `AllowExtraIBCRange && isBottomLeft`.
pub(super) fn global_bv_valid(frame: &BvFrame, mv: [i32; 2]) -> bool {
    let Some([_, _, src_bottom, src_right]) = source_edges(frame, mv) else {
        return false;
    };
    let (mi_row, mi_col) = (frame.mi.0 as i64, frame.mi.1 as i64);
    let cols = &frame.tile.1;
    let sb_h = frame.sb_size as i64;
    let active_sb_row = mi_row * MI_SIZE / sb_h;
    let active_sb64_col = (mi_col * MI_SIZE) >> 6;
    let active_sb64_row = (mi_row * MI_SIZE) >> 6;
    let is_bottom_left = (active_sb64_col & 1) == 0 && (active_sb64_row & 1) == 1;
    let sb64_residual = i64::from(frame.allow_extra_ibc_range && is_bottom_left).wrapping_neg();
    let src_sb_row = (src_bottom - 1) / sb_h;
    let src_sb64_col = (src_right - 1) >> 6;
    let total_sb64_per_row = ((cols.len() as i64 - 1) >> 4) + 1;
    let active_sb64 = active_sb_row * total_sb64_per_row + active_sb64_col;
    let src_sb64 = src_sb_row * total_sb64_per_row + src_sb64_col;
    if src_sb64 >= active_sb64 - INTRABC_DELAY_SB64 - sb64_residual {
        return false;
    }
    let gradient = INTRABC_DELAY_SB64 + sb_h / 64;
    let wf_offset = gradient * (active_sb_row - src_sb_row);
    src_sb_row <= active_sb_row
        && src_sb64_col < active_sb64_col - INTRABC_DELAY_SB64 + wf_offset - sb64_residual
}

/// How many superblock columns to its right a superblock of `sb_size` samples
/// can copy from, `above` superblock rows up: the last column that
/// [`global_bv_valid`] takes for a leaf in its last 64x64 column.
const fn global_reach(sb_size: usize, above: usize) -> usize {
    let (sb64, delay) = (sb_size / 64, INTRABC_DELAY_SB64 as usize);
    ((delay + sb64) * above + sb64 - delay - 2) / sb64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(mi: (usize, usize), size: (usize, usize)) -> BvFrame {
        BvFrame {
            mi,
            size,
            tile: (0..64, 0..160),
            sb_size: 64,
            chroma: Some(ChromaRef {
                mi,
                size,
                local: true,
            }),
            allow_extra_ibc_range: false,
        }
    }

    /// A 4x4 leaf at `mi` that codes the chroma of the 8x8 block at `chroma`.
    fn offset_leaf(mi: (usize, usize), chroma: (usize, usize)) -> BvFrame {
        BvFrame {
            chroma: Some(ChromaRef {
                mi: chroma,
                size: (8, 8),
                local: true,
            }),
            ..frame(mi, (4, 4))
        }
    }

    /// § 6.19.7.12 for a 16x8 leaf at (64, 384) of a 640-wide tile of 64x64
    /// superblocks: in its own row the source must end four 64-wide columns
    /// before the current one; in the row above, before the wavefront. The
    /// right border of a fractional column counts. Each superblock row further
    /// up moves the wavefront right by `4 + sb_size / 64` columns.
    #[test]
    fn global_vectors_follow_the_superblock_delay() {
        let leaf = frame((16, 96), (16, 8));
        let sample = |dy: i32, dx: i32| [dy * 8, dx * 8];
        assert!(global_bv_valid(&leaf, sample(0, -272)));
        assert!(!global_bv_valid(&leaf, sample(0, -264)));
        assert!(global_bv_valid(&leaf, sample(-64, 0)));
        assert!(global_bv_valid(&leaf, sample(-64, 48)));
        assert!(!global_bv_valid(&leaf, sample(-64, 56)));
        assert!(!global_bv_valid(&leaf, sample(-128, 0)));
        assert!(!global_bv_valid(&leaf, sample(0, -400)));
        assert!(global_bv_valid(&leaf, [0, -272 * 8 - 6]));
        assert!(!global_bv_valid(&leaf, [0, -272 * 8 + 2]));
        for (sb_size, last) in [(64, 368), (128, 496), (256, 752)] {
            let left = BvFrame {
                sb_size,
                tile: (0..256, 0..256),
                ..frame((3 * sb_size / 4, 0), (16, 8))
            };
            let up = |rows: i32| -rows * sb_size as i32;
            assert!(global_bv_valid(&left, sample(up(2), last)), "{sb_size}");
            assert!(
                !global_bv_valid(&left, sample(up(2), last + 8)),
                "{sb_size}"
            );
            assert!(global_bv_valid(&left, sample(up(3), 0)), "{sb_size}");
        }
    }

    /// The columns that the wavefront search waits for hold every legal source:
    /// the last valid one in each row is in column [`global_reach`].
    #[test]
    fn the_reach_ends_at_the_last_legal_source_column() {
        for sb_size in [64, 128, 256] {
            for above in 1..=5 {
                let column = sb_size / 4;
                let leaf = BvFrame {
                    sb_size,
                    tile: (0..6 * column, 0..40 * column),
                    ..frame((5 * column, 2 * column - 2), (8, 8))
                };
                let copies = |col: usize| {
                    let to = (col * sb_size) as i32 - (leaf.mi.1 * 4) as i32;
                    global_bv_valid(&leaf, [-((above * sb_size) as i32) * 8, to * 8])
                };
                let last = (0..40).rfind(|&col| copies(col));
                assert_eq!(
                    last,
                    Some(1 + global_reach(sb_size, above)),
                    "{sb_size} {above}"
                );
            }
        }
    }

    /// A fractional vector needs `force_integer_mv = 0` and quarter samples.
    #[test]
    fn fractional_vectors_need_quarter_samples() {
        let vectors = |quarter| IntrabcVectors(frame((16, 96), (16, 8)), None, quarter, true);
        let col = |col| MotionVector { row: 0, col };
        assert!(vectors(true).valid(col(-272 * 8 - 6)));
        assert!(!vectors(false).valid(col(-272 * 8 - 6)));
        assert!(!vectors(true).valid(col(-272 * 8 - 5)));
        assert!(vectors(false).valid(col(-272 * 8)));
    }

    /// § 6.19.7.12 `HasChroma`: a chroma-offset leaf takes the top and left
    /// source edges from its chroma reference block, a leaf without chroma
    /// from itself.
    #[test]
    fn small_leaves_take_the_source_corner_of_their_chroma_block() {
        let sample = |dy: i32, dx: i32| [dy * 8, dx * 8];
        let no_chroma = BvFrame {
            chroma: None,
            ..frame((17, 97), (4, 4))
        };
        assert!(global_bv_valid(&no_chroma, sample(-68, -4)));
        assert!(!global_bv_valid(
            &offset_leaf((17, 97), (16, 96)),
            sample(-68, -4)
        ));
        assert!(global_bv_valid(
            &offset_leaf((17, 97), (16, 96)),
            sample(-64, -4)
        ));
    }

    /// The buffers of a [`LocalArea`] whose coded 4x4 cells `coded` gives,
    /// each cell in a block that starts at the left column of its 64x64
    /// region, or at `wide` for a cell of the 128x64 block there.
    fn regions(
        mi: (usize, usize),
        sb_size: usize,
        coded: impl Fn(usize, usize) -> bool,
        wide: Option<(usize, usize)>,
    ) -> (LocalArea, Vec<(usize, usize)>) {
        let area = LocalArea::new(
            mi,
            sb_size,
            false,
            |row, col| {
                let base = match wide {
                    Some((r, c)) if row / 16 == r && col / 32 == c / 2 => c * 16,
                    _ => col / 16 * 16,
                };
                coded(row, col).then_some(base)
            },
            |_, _| false,
        );
        let chunks = area.chunks[..area.len].iter().map(|&(at, _)| at).collect();
        (area, chunks)
    }

    /// § 6.19.7.12 with 64x64 superblocks: a 16x16 leaf in the lower half of
    /// the region at (64, 256) copies from its own coded top half and from
    /// the three regions to its left; the fourth region to the left shares
    /// the current `ibc_buffer_index` (the `coloY` case) and is refused, as
    /// is a source with an uncoded 4x4 cell, also in the bottom border of a
    /// fractional row.
    #[test]
    fn local_vectors_use_the_last_four_regions_of_the_row() {
        let leaf = frame((24, 64), (16, 16));
        let coded = |row: usize, col: usize| row < 16 || col < 64 || row < 24;
        let (area, chunks) = regions(leaf.mi, 64, coded, None);
        assert_eq!(chunks, [(1, 4), (1, 3), (1, 2), (1, 1)]);
        let sample = |dy: i32, dx: i32| [dy * 8, dx * 8];
        assert!(local_bv_valid(&leaf, &area, sample(-32, 0)));
        assert!(local_bv_valid(&leaf, &area, sample(-16, -64)));
        assert!(local_bv_valid(&leaf, &area, sample(0, -192)));
        assert!(!local_bv_valid(&leaf, &area, sample(0, -256)));
        assert!(!global_bv_valid(&leaf, sample(0, -256)));
        assert!(!local_bv_valid(&leaf, &area, sample(-8, 0)));
        assert!(local_bv_valid(&leaf, &area, sample(-32, 8)));
        assert!(local_bv_valid(&leaf, &area, [-32 * 8 + 4, 0]));
        assert!(local_bv_valid(&leaf, &area, sample(-16, 0)));
        assert!(!local_bv_valid(&leaf, &area, [-16 * 8 + 2, 0]));
    }

    /// The local area checks the moved chroma reference block of a
    /// chroma-offset leaf: its luma copy at (100, 252) is coded, but the
    /// 8x8 chroma block at (96, 248) is not.
    #[test]
    fn local_vectors_of_chroma_offset_leaves_check_the_chroma_block() {
        let coded = |row: usize, col: usize| row < 24 || (col < 64 && row != 24);
        let (area, _) = regions((25, 65), 64, coded, None);
        let sample = |dy: i32, dx: i32| [dy * 8, dx * 8];
        let luma_only = BvFrame {
            chroma: None,
            ..frame((25, 65), (4, 4))
        };
        assert!(local_bv_valid(&luma_only, &area, sample(0, -8)));
        assert!(!local_bv_valid(
            &offset_leaf((25, 65), (24, 64)),
            &area,
            sample(0, -8)
        ));
        assert!(local_bv_valid(
            &offset_leaf((25, 65), (24, 64)),
            &area,
            sample(-8, -8)
        ));
    }

    /// § 6.19.7.12 with 128x128 superblocks: a leaf in the top-left region of
    /// a superblock copies from the top-right region of the previous one,
    /// whose buffer no newer region replaced; in the lower-left region after
    /// a vertical split it also copies from its own top-left region, not
    /// from the previous top-left one that region replaced, nor from the
    /// top-right one if a region outside the tile replaced it. A region that a
    /// 128x64 block covers is not entered and stays out.
    #[test]
    fn local_regions_of_128_superblocks_follow_the_buffer_index() {
        let before = |row: usize, col: usize| row < 32 || col < 64;
        let (_, chunks) = regions((32, 64), 128, before, None);
        assert_eq!(chunks, [(2, 4), (2, 3)]);
        let vertical = |row: usize, col: usize| before(row, col) || (row < 64 && col < 80);
        let (_, chunks) = regions((48, 64), 128, vertical, None);
        assert_eq!(chunks, [(3, 4), (2, 4), (2, 3)]);
        let column = |row: usize, col: usize| vertical(row, col).then_some(col / 16 * 16);
        let (at, len) = local_regions((48, 64), 128, true, column, |_, _| false);
        assert_eq!(at[..len], [(3, 4), (2, 4)]);
        let wide = |row: usize, col: usize| before(row, col) || row < 48;
        let (_, chunks) = regions((48, 64), 128, wide, Some((2, 4)));
        assert_eq!(chunks, [(3, 4), (2, 4)]);
    }

    #[test]
    fn local_regions_of_256_superblocks_guard_z_order_and_out_of_frame_aliases() {
        let coded = |row: usize, col: usize| (row < 32 && col < 48).then_some(col / 16 * 16);
        let (at, len) = local_regions((16, 32), 256, false, coded, |_, _| false);
        assert_eq!(at[..len], [(1, 2), (0, 2), (1, 1)]);
        let (vert_at, vert_len) = local_regions((16, 32), 256, true, coded, |_, _| false);
        assert_eq!(vert_at[..vert_len], [(1, 2), (0, 2)]);
        let (at_split_miss, len_split_miss) =
            local_regions((32, 0), 256, false, coded, |_, _| false);
        assert_eq!(at_split_miss[..len_split_miss], [(2, 0), (1, 2)]);
        let full = |row: usize, col: usize| (row < 32 && col < 64).then_some(col / 16 * 16);
        let (all, all_len) = local_regions((32, 0), 256, false, full, |_, _| false);
        assert_eq!(all[..all_len], [(2, 0), (1, 3), (1, 2), (0, 3)]);
    }

    /// `morph_pred = 1` needs the vector one sample up and left to be valid
    /// too: a copy from the frame's top row cannot code it.
    #[test]
    fn morph_needs_the_template_source() {
        let vectors = IntrabcVectors(frame((0, 80), (8, 8)), None, true, true);
        let bv = |row, col| MotionVector { row, col };
        assert!(vectors.valid(bv(0, -64 * 8 * 5)));
        let local_only = IntrabcVectors(frame((0, 80), (8, 8)), None, true, false);
        assert!(!local_only.valid(bv(0, -64 * 8 * 5)));
        assert!(!vectors.morph_valid(bv(0, -64 * 8 * 5)));
        let lower = IntrabcVectors(frame((16, 96), (16, 8)), None, true, true);
        assert!(lower.morph_valid(bv(0, -272 * 8 - 8)));
    }

    #[test]
    fn vectors_leave_neither_the_tile_nor_the_frame_top() {
        let leaf = frame((0, 80), (8, 8));
        assert!(!global_bv_valid(&leaf, [-8, -64 * 8 * 5]));
        let mut tiled = frame((16, 96), (8, 8));
        tiled.tile.1 = 64..160;
        assert!(!global_bv_valid(&tiled, [0, -(96 - 60) * 4 * 8]));
        assert!(global_bv_valid(&tiled, [-64 * 8, -(96 - 64) * 4 * 8]));
    }

    #[test]
    fn bru_inactive_resets_sb64_local_regions_while_preserving_support() {
        let col_map = |_: usize, col: usize| Some(col / 16 * 16);
        let (support_only, len_support) = local_regions((0, 64), 64, false, col_map, |_, c| c == 2);
        assert_eq!(support_only[..len_support], [(0, 4), (0, 3)]);

        let (immediate_inactive, len_imm) =
            local_regions((0, 64), 64, false, col_map, |_, c| c == 3);
        assert_eq!(immediate_inactive[..len_imm], [(0, 4)]);

        let (all_open, len_open) = local_regions((0, 64), 64, false, col_map, |_, _| false);
        assert_eq!(all_open[..len_open], [(0, 4), (0, 3), (0, 2), (0, 1)]);
    }

    #[test]
    fn allow_extra_ibc_range_grants_one_sb64_in_bottom_left_of_128_sb() {
        let mut leaf = BvFrame {
            sb_size: 128,
            tile: (0..64, 0..256),
            allow_extra_ibc_range: false,
            ..frame((48, 32), (16, 16))
        };
        let extra_bv = [-80 * 8, 128 * 8];
        assert!(!global_bv_valid(&leaf, extra_bv));
        leaf.allow_extra_ibc_range = true;
        assert!(global_bv_valid(&leaf, extra_bv));
        leaf.mi = (48, 48);
        assert!(!global_bv_valid(&leaf, [-80 * 8, 192 * 8]));
    }

    #[test]
    fn allow_extra_ibc_range_follows_written_root_partition() {
        use crate::encoder_syntax::EncoderReferences;
        use crate::headers::{
            EncoderStreamParams, EncoderToolFlags, FrameFilterParams, FrameTiles, KeyFrameTxParams,
            build_encoder_sequence_header, build_key_frame_header,
        };
        use crate::rd::coeff_rate::RateSink;
        use splot_core::headers::frame::TxMode;
        use splot_core::headers::sequence::{BitDepthIdc, ChromaFormatIdc, SuperblockSize};

        let seq = build_encoder_sequence_header(&EncoderStreamParams {
            width: 1024,
            height: 256,
            bit_depth: BitDepthIdc::Eight,
            chroma: ChromaFormatIdc::Yuv420,
            sb_size: SuperblockSize::Block128x128,
            tools: EncoderToolFlags {
                screen_content: true,
                ext_partitions: true,
                uneven_4way_partitions: true,
                ..EncoderToolFlags::default()
            },
        })
        .unwrap();
        let tx = KeyFrameTxParams {
            tx_mode: TxMode::Select,
            allow_intrabc: true,
            allow_local_intrabc: false,
            allow_screen_content_tools: true,
            ..KeyFrameTxParams::default()
        };
        let core = build_key_frame_header(
            &seq,
            90,
            0,
            &FrameFilterParams::default(),
            tx,
            &FrameTiles::default(),
        )
        .unwrap();
        let refs = EncoderReferences::new(&seq).unwrap();
        let mut syntax = IntraTileSyntax::new(&seq, &core, &refs, 0).unwrap();
        let root = syntax.superblock_root(32, 32);
        syntax.begin_superblock(root);
        let start = syntax.snapshot(root).unwrap();
        let extra = MotionVector {
            row: -80 * 8,
            col: 128 * 8,
        };

        for (part, want_extra) in [
            (Partition::Vert, false),
            (Partition::Horz, true),
            (Partition::Split, true),
        ] {
            syntax.restore(&start).unwrap();
            let mut sink = RateSink::frozen();
            syntax.write_partition(root, part, &mut sink).unwrap();
            let children = syntax.children(root, part).unwrap();
            let bottom_left = match part {
                Partition::Horz => syntax.children(children[1], Partition::Vert).unwrap()[0],
                Partition::Split => children[2],
                Partition::Vert => syntax.children(children[0], Partition::Horz).unwrap()[1],
                _ => unreachable!(),
            };
            let r32 = syntax.children(bottom_left, Partition::Horz).unwrap()[0];
            let s32 = syntax.children(r32, Partition::Vert).unwrap()[0];
            let r16 = syntax.children(s32, Partition::Horz).unwrap()[0];
            let leaf_node = syntax.children(r16, Partition::Vert).unwrap()[0];
            let leaf = syntax.leaf(leaf_node).unwrap();
            let vecs = syntax.intrabc_vectors(&leaf).unwrap();
            assert_eq!(vecs.valid(extra), want_extra, "{part:?}");
            if want_extra {
                let after = syntax.snapshot_after_partition(&start).unwrap();
                syntax.restore(&start).unwrap();
                let mut sink2 = RateSink::frozen();
                syntax
                    .write_partition(root, Partition::Vert, &mut sink2)
                    .unwrap();
                assert!(!syntax.intrabc_vectors(&leaf).unwrap().valid(extra));
                syntax.restore(&after).unwrap();
                assert!(syntax.intrabc_vectors(&leaf).unwrap().valid(extra));
            }
        }
    }
}
