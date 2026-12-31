// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Loop-filter decisions of a frame: deblocking, CDEF, CCSO, PC-Wiener and
//! Wiener-NS loop restoration, and GDF.
//!
//! A tile codes `use_gdf`, `cdef_idx`, `ccso_blk` and `use_pc_wiener` before the frame is
//! reconstructed, but the search needs the reconstruction. So a frame takes
//! two passes:
//!
//! 1. Each tile is coded with every filter off. [`FrameDecisions`] keeps each
//!    superblock decision and each transform decision of a tile.
//! 2. [`finish_frame`] merges the tiles and searches the filter parameters on
//!    the pass-1 reconstruction with the decoder's own filter chain. If any
//!    filter is on, it replays the kept decisions of each tile through a new
//!    tile writer whose header enables the filters, so the tile also codes the
//!    filter syntax. The unfiltered reconstruction does not change between
//!    the passes.

use std::collections::BTreeMap;

use crate::encoder_syntax::{
    CdefLayout, EncoderReferences, FilterRecorder, FrameStart, GdfFlags, IntraTileSyntax,
    LeafBlock, Palette, ReconFrame, Samples, TileEnd, TileRecon, TransformBlock, cdef_unit_grid,
    recycle, tile_count, tile_ranges,
};
use crate::headers::FrameFilterParams;
use splot_core::headers::frame::{
    CdefStrengthSet, CdefStrengthSets, FrameHeaderCore, FrameType, MAX_CDEF_STRENGTH_SETS,
    RESTRICTED_ORDER_HINT,
};
use splot_core::headers::sequence::{CdefOnSkipTxfm, SequenceHeader, SuperblockSize};
use splot_core::symbol::Symbol;
use splot_parallel::WorkerPool;
use splot_recon::{CDEF_UV_DIR, CdefStrengths, DecodedFrameInfo, PixelFormat, PlaneSize};

use crate::error::{Error, Result};
use crate::frame::by_depth;
use crate::intra_frame::map_tiles;
use crate::kernels::cdef::CdefSearch;
use crate::padded_source::Source;
use crate::preset::{CoeffLevel, FrameKind, PresetContext, PresetParams, ResolutionClass};
use crate::rd::{Bits, Lambda, RdCost, symbol_cost};
use crate::symbol_encoder::adapt_cdf_u16;
use crate::tile_writer::filters::FilterSyntax;
use crate::tile_writer::{
    InterPrediction, KeyFrameTileWriter, LeafChoice, ResidualCoder, SuperblockDecision,
    TileWriterError, TransformDecision, TxType,
};

pub(crate) use samples::frame_sse;
use samples::{CdefMeasure, FilterFrames, PLANES, Region, Stage};

/// `(pri, sec)` CDEF strengths in the order the search tries them.
pub(crate) const CDEF_LADDER: [(u8, u8); 16] = [
    (0, 0),
    (2, 0),
    (4, 1),
    (6, 2),
    (1, 0),
    (8, 2),
    (3, 1),
    (10, 4),
    (2, 1),
    (5, 2),
    (12, 4),
    (4, 0),
    (6, 1),
    (15, 4),
    (8, 4),
    (1, 1),
];
/// The CDEF `(pri, sec)` subset of `fast_filter_search` level 2; every entry
/// appears in [`CDEF_LADDER`].
const CDEF_COARSE: [(u8, u8); 4] = [(0, 0), (2, 0), (4, 1), (8, 2)];

#[cfg(test)]
#[derive(Default)]
pub(super) struct TrialCounts {
    pub(super) deblock: core::sync::atomic::AtomicUsize,
    pub(super) cdef: core::sync::atomic::AtomicUsize,
    pub(super) deblock_total: core::sync::atomic::AtomicUsize,
    pub(super) cdef_total: core::sync::atomic::AtomicUsize,
    pub(super) cdef_shared: core::sync::atomic::AtomicUsize,
    pub(super) cdef_changed: core::sync::atomic::AtomicUsize,
    pub(super) ccso_variants: core::sync::atomic::AtomicUsize,
    pub(super) wiener_fits: core::sync::atomic::AtomicUsize,
    pub(super) gdf_candidates: core::sync::atomic::AtomicUsize,
    pub(super) tile_replays: core::sync::atomic::AtomicUsize,
    pub(super) frame_contexts: std::sync::Mutex<Vec<PresetContext>>,
}

#[cfg(test)]
thread_local! {
    static ACTIVE_TRIAL_COUNTS: core::cell::RefCell<Option<std::sync::Arc<TrialCounts>>> =
        const { core::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(super) fn record_trial(
    counts: Option<&std::sync::Arc<TrialCounts>>,
    field: fn(&TrialCounts) -> &core::sync::atomic::AtomicUsize,
) {
    if let Some(counts) = counts {
        field(counts).fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
}

#[cfg(test)]
fn record_worker_trial(
    counts: Option<&std::sync::Arc<TrialCounts>>,
    field: fn(&TrialCounts) -> &core::sync::atomic::AtomicUsize,
) {
    if let Some(counts) = counts
        && std::thread::current()
            .name()
            .is_some_and(|name| name.starts_with("splot-worker-"))
    {
        field(counts).fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
}

/// The decision of a superblock, its target qindex, and the decisions of its
/// final coding when the search already made it.
pub(crate) type DecidedSuperblock = (SuperblockDecision, Option<u32>, Option<FrameDecisions>);

/// The coding decisions of one tile, kept for the second pass.
#[derive(Default)]
pub(crate) struct FrameDecisions {
    /// Each superblock's decision and its target qindex.
    superblocks: Vec<(SuperblockDecision, Option<u32>)>,
    transforms: Vec<(TransformDecision, Option<usize>)>,
    palette_maps: Vec<Vec<u8>>,
    inter_leaf_skips: Vec<bool>,
    skip_recording: bool,
    warp_leaves: usize,
    inter_leaves: usize,
    #[cfg(test)]
    global_leaves: usize,
}

impl FrameDecisions {
    /// Decisions collector that writes pass 1 directly without keeping
    /// superblock or transform decisions for a second-pass tile replay.
    pub(crate) fn without_replay() -> Self {
        Self {
            skip_recording: true,
            ..Self::default()
        }
    }

    /// Records a single coded leaf's counts and optional superblock-free stats.
    pub(crate) fn record_leaf(&mut self, choice: &LeafChoice) {
        if let Some(inter) = choice.inter_pred() {
            self.inter_leaves += 1;
            if matches!(inter, InterPrediction::Warp(_)) {
                self.warp_leaves += 1;
            }
        }
        #[cfg(test)]
        {
            let global = match choice.inter_pred() {
                Some(InterPrediction::Single(modes)) => {
                    modes.mode == crate::encoder_syntax::InterMode::Global
                }
                Some(InterPrediction::Compound(modes)) => {
                    modes.mode == crate::encoder_syntax::CompoundMode::GlobalGlobal
                }
                _ => false,
            };
            self.global_leaves += usize::from(global);
        }
    }

    /// Returns a recording wrapper around `coder` and pushes `entry` into
    /// `superblocks` when replay recording is enabled.
    pub(crate) fn recorder<'a, C: ResidualCoder>(
        &'a mut self,
        coder: &'a mut C,
    ) -> Recording<'a, C> {
        Recording {
            coder,
            transforms: &mut self.transforms,
            palette_maps: &mut self.palette_maps,
            inter_leaf_skips: &mut self.inter_leaf_skips,
            last_eob: None,
        }
    }

    /// Appends a superblock decision and optional qindex for replay.
    pub(crate) fn push_superblock(&mut self, entry: (SuperblockDecision, Option<u32>)) {
        self.superblocks.push(entry);
    }

    /// Writes `decision` through `writer`, which plans the superblock at
    /// `qindex`.
    pub(crate) fn write_superblock(
        &mut self,
        writer: &mut KeyFrameTileWriter,
        entry: DecidedSuperblock,
        coder: &mut impl ResidualCoder,
    ) -> core::result::Result<(), TileWriterError> {
        self.record_superblock(writer, entry, coder, true)
    }

    /// [`Self::write_superblock`] through [`KeyFrameTileWriter::commit_superblock`].
    pub(crate) fn commit_superblock(
        &mut self,
        writer: &mut KeyFrameTileWriter,
        entry: DecidedSuperblock,
        coder: &mut impl ResidualCoder,
    ) -> core::result::Result<(), TileWriterError> {
        self.record_superblock(writer, entry, coder, false)
    }

    fn record_superblock(
        &mut self,
        writer: &mut KeyFrameTileWriter,
        (decision, qindex, coded): DecidedSuperblock,
        coder: &mut impl ResidualCoder,
        write: bool,
    ) -> core::result::Result<(), TileWriterError> {
        if let Some(coded) = coded {
            let mut replay = Replay::new(
                &coded.transforms,
                &coded.palette_maps,
                &coded.inter_leaf_skips,
            );
            let entry = (decision, qindex, None);
            self.record_superblock(writer, entry, &mut replay, write)?;
            return replay.finish();
        }
        if self.skip_recording && write {
            writer.write_superblock(&decision, coder)?;
            let warp = decision.tree.count_leaves(&|choice| {
                matches!(choice.inter_pred(), Some(InterPrediction::Warp(_)))
            });
            let inter = decision
                .tree
                .count_leaves(&|choice| choice.inter_pred().is_some());
            self.warp_leaves += warp;
            self.inter_leaves += inter;
            #[cfg(test)]
            {
                self.global_leaves +=
                    decision
                        .tree
                        .count_leaves(&|choice| match choice.inter_pred() {
                            Some(InterPrediction::Single(modes)) => {
                                modes.mode == crate::encoder_syntax::InterMode::Global
                            }
                            Some(InterPrediction::Compound(modes)) => {
                                modes.mode == crate::encoder_syntax::CompoundMode::GlobalGlobal
                            }
                            _ => false,
                        });
            }
            return Ok(());
        }
        let mut recording = Recording {
            coder,
            transforms: &mut self.transforms,
            palette_maps: &mut self.palette_maps,
            inter_leaf_skips: &mut self.inter_leaf_skips,
            last_eob: None,
        };
        if write {
            writer.write_superblock(&decision, &mut recording)?;
        } else {
            writer.commit_superblock(&decision, &mut recording)?;
        }
        self.superblocks.push((decision, qindex));
        Ok(())
    }

    /// Writes the superblocks `committed` kept through `writer` with the
    /// transform decisions they kept, and keeps them all.
    pub(crate) fn write_committed(
        &mut self,
        writer: &mut KeyFrameTileWriter,
        committed: Self,
    ) -> core::result::Result<(), TileWriterError> {
        Self::write_kept(
            writer,
            &committed.superblocks,
            &committed.transforms,
            &committed.palette_maps,
            &committed.inter_leaf_skips,
        )?;
        self.extend(committed);
        Ok(())
    }

    /// Appends the decisions that `other` kept.
    pub(crate) fn extend(&mut self, other: Self) {
        self.superblocks.extend(other.superblocks);
        self.transforms.extend(other.transforms);
        self.palette_maps.extend(other.palette_maps);
        self.inter_leaf_skips.extend(other.inter_leaf_skips);
    }

    /// Writes the kept decisions again through `writer`.
    fn replay(self, writer: &mut KeyFrameTileWriter) -> core::result::Result<(), TileWriterError> {
        Self::write_kept(
            writer,
            &self.superblocks,
            &self.transforms,
            &self.palette_maps,
            &self.inter_leaf_skips,
        )
    }

    fn write_kept(
        writer: &mut KeyFrameTileWriter,
        superblocks: &[(SuperblockDecision, Option<u32>)],
        transforms: &[(TransformDecision, Option<usize>)],
        palette_maps: &[Vec<u8>],
        inter_leaf_skips: &[bool],
    ) -> core::result::Result<(), TileWriterError> {
        let mut replay = Replay::new(transforms, palette_maps, inter_leaf_skips);
        for (decision, qindex) in superblocks {
            if let Some(qindex) = *qindex {
                writer.set_superblock_qindex(qindex)?;
            }
            writer.write_superblock(decision, &mut replay)?;
        }
        replay.finish()
    }
}

/// Forwards every transform and palette map to `coder` and keeps it for the
/// second pass.
pub(crate) struct Recording<'a, C> {
    coder: &'a mut C,
    transforms: &'a mut Vec<(TransformDecision, Option<usize>)>,
    palette_maps: &'a mut Vec<Vec<u8>>,
    inter_leaf_skips: &'a mut Vec<bool>,
    last_eob: Option<usize>,
}

impl<C: ResidualCoder> ResidualCoder for Recording<'_, C> {
    fn start_leaf(&mut self, leaf: &LeafBlock) -> core::result::Result<(), TileWriterError> {
        self.coder.start_leaf(leaf)
    }

    fn needs_prediction(&self) -> bool {
        self.coder.needs_prediction()
    }

    fn prefers_dct_only(&self) -> bool {
        self.coder.prefers_dct_only()
    }

    fn take_last_eob(&mut self) -> Option<usize> {
        self.last_eob.take()
    }

    fn palette_map(
        &mut self,
        samples: &Samples,
        leaf: &LeafBlock,
        palette: &Palette,
    ) -> core::result::Result<&[u8], TileWriterError> {
        let map = self.coder.palette_map(samples, leaf, palette)?.to_vec();
        self.palette_maps.push(map);
        Ok(self.palette_maps.last().map_or(&[], Vec::as_slice))
    }

    fn code_luma(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        tx_types: &[TxType],
    ) -> core::result::Result<TransformDecision, TileWriterError> {
        let decision = self.coder.code_luma(syntax, tx, tx_types)?;
        let eob = self
            .coder
            .take_last_eob()
            .or_else(|| decision.levels.is_empty().then_some(0));
        self.transforms.push((decision.clone(), eob));
        self.last_eob = eob;
        Ok(decision)
    }

    fn code_luma_into(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        tx_types: &[TxType],
        out: &mut Vec<i32>,
    ) -> core::result::Result<(TxType, crate::encoder_syntax::Ist, u8), TileWriterError> {
        let (tx_type, ist, cctx) = self.coder.code_luma_into(syntax, tx, tx_types, out)?;
        let eob = self
            .coder
            .take_last_eob()
            .or_else(|| out.is_empty().then_some(0));
        self.transforms.push((
            TransformDecision {
                tx_type,
                ist,
                cctx,
                levels: out.clone(),
            },
            eob,
        ));
        self.last_eob = eob;
        Ok((tx_type, ist, cctx))
    }

    fn code(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
    ) -> core::result::Result<TransformDecision, TileWriterError> {
        let decision = self.coder.code(syntax, tx)?;
        let eob = self
            .coder
            .take_last_eob()
            .or_else(|| decision.levels.is_empty().then_some(0));
        self.transforms.push((decision.clone(), eob));
        self.last_eob = eob;
        Ok(decision)
    }

    fn code_into(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        out: &mut Vec<i32>,
    ) -> core::result::Result<(TxType, crate::encoder_syntax::Ist, u8), TileWriterError> {
        let (tx_type, ist, cctx) = self.coder.code_into(syntax, tx, out)?;
        let eob = self
            .coder
            .take_last_eob()
            .or_else(|| out.is_empty().then_some(0));
        self.transforms.push((
            TransformDecision {
                tx_type,
                ist,
                cctx,
                levels: out.clone(),
            },
            eob,
        ));
        self.last_eob = eob;
        Ok((tx_type, ist, cctx))
    }

    fn code_chroma_pair(
        &mut self,
        syntax: &mut IntraTileSyntax,
        blocks: [&TransformBlock; 2],
    ) -> core::result::Result<[TransformDecision; 2], TileWriterError> {
        let decisions = self.coder.code_chroma_pair(syntax, blocks)?;
        #[cfg(test)]
        crate::mode_decision::CCTX_RECORDED
            .set(crate::mode_decision::CCTX_RECORDED.get() + usize::from(decisions[0].cctx != 0));
        self.transforms.extend(
            decisions
                .iter()
                .map(|d| (d.clone(), d.levels.is_empty().then_some(0))),
        );
        Ok(decisions)
    }

    fn check_inter_leaf_skip(
        &mut self,
        syntax: &mut IntraTileSyntax,
        leaf: &LeafBlock,
        tx_partition: crate::encoder_syntax::TxPartition,
        blocks: (&[TransformBlock], &[Vec<i32>], &[usize]),
    ) -> core::result::Result<bool, TileWriterError> {
        let skip = self
            .coder
            .check_inter_leaf_skip(syntax, leaf, tx_partition, blocks)?;
        self.inter_leaf_skips.push(skip);
        Ok(skip)
    }
}

/// Replays the kept transform decisions and palette maps in coding order.
struct Replay<'a> {
    transforms: core::slice::Iter<'a, (TransformDecision, Option<usize>)>,
    palette_maps: core::slice::Iter<'a, Vec<u8>>,
    inter_leaf_skips: core::slice::Iter<'a, bool>,
    last_eob: Option<usize>,
}

impl<'a> Replay<'a> {
    fn new(
        transforms: &'a [(TransformDecision, Option<usize>)],
        palette_maps: &'a [Vec<u8>],
        inter_leaf_skips: &'a [bool],
    ) -> Self {
        Self {
            transforms: transforms.iter(),
            palette_maps: palette_maps.iter(),
            inter_leaf_skips: inter_leaf_skips.iter(),
            last_eob: None,
        }
    }

    /// Checks that the coding used every kept decision.
    fn finish(mut self) -> core::result::Result<(), TileWriterError> {
        if self.transforms.next().is_some()
            || self.palette_maps.next().is_some()
            || self.inter_leaf_skips.next().is_some()
        {
            return Err(TileWriterError::Shape("replayed transform count"));
        }
        Ok(())
    }
}

impl ResidualCoder for Replay<'_> {
    fn needs_prediction(&self) -> bool {
        false
    }

    fn take_last_eob(&mut self) -> Option<usize> {
        self.last_eob.take()
    }

    fn palette_map(
        &mut self,
        _samples: &Samples,
        _leaf: &LeafBlock,
        _palette: &Palette,
    ) -> core::result::Result<&[u8], TileWriterError> {
        self.palette_maps
            .next()
            .map(Vec::as_slice)
            .ok_or(TileWriterError::Shape("replayed palette map count"))
    }

    fn code(
        &mut self,
        _syntax: &mut IntraTileSyntax,
        _tx: &TransformBlock,
    ) -> core::result::Result<TransformDecision, TileWriterError> {
        let (decision, eob) = self
            .transforms
            .next()
            .ok_or(TileWriterError::Shape("replayed transform count"))?;
        self.last_eob = *eob;
        Ok(decision.clone())
    }

    fn code_into(
        &mut self,
        _syntax: &mut IntraTileSyntax,
        _tx: &TransformBlock,
        out: &mut Vec<i32>,
    ) -> core::result::Result<(TxType, crate::encoder_syntax::Ist, u8), TileWriterError> {
        let (decision, eob) = self
            .transforms
            .next()
            .ok_or(TileWriterError::Shape("replayed transform count"))?;
        out.clear();
        out.extend_from_slice(&decision.levels);
        self.last_eob = *eob;
        Ok((decision.tx_type, decision.ist, decision.cctx))
    }

    fn code_luma_into(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        _tx_types: &[TxType],
        out: &mut Vec<i32>,
    ) -> core::result::Result<(TxType, crate::encoder_syntax::Ist, u8), TileWriterError> {
        self.code_into(syntax, tx, out)
    }

    fn check_inter_leaf_skip(
        &mut self,
        _syntax: &mut IntraTileSyntax,
        _leaf: &LeafBlock,
        _tx_partition: crate::encoder_syntax::TxPartition,
        _blocks: (&[TransformBlock], &[Vec<i32>], &[usize]),
    ) -> core::result::Result<bool, TileWriterError> {
        self.inter_leaf_skips
            .next()
            .copied()
            .ok_or(TileWriterError::Shape("replayed inter leaf skip count"))
    }
}

/// One tile coded by its own writer.
pub(crate) struct CodedTile {
    bytes: Vec<u8>,
    recon: TileRecon,
    cdfs: TileEnd,
    recorder: FilterRecorder,
    decisions: FrameDecisions,
}

impl CodedTile {
    /// The finished `writer` and the `decisions` it wrote.
    pub(crate) fn finish(
        writer: KeyFrameTileWriter,
        decisions: FrameDecisions,
    ) -> core::result::Result<Self, TileWriterError> {
        let (bytes, recon, cdfs, (recorder, _)) = writer.finish_with_filters()?;
        Ok(Self {
            bytes,
            recon,
            cdfs,
            recorder,
            decisions,
        })
    }

    /// The leaves of the tile that `keep` accepts.
    pub(crate) fn count_leaves(
        &self,
        keep: &impl Fn(&crate::tile_writer::LeafChoice) -> bool,
    ) -> usize {
        self.decisions
            .superblocks
            .iter()
            .map(|(decision, _)| decision.tree.count_leaves(keep))
            .sum()
    }

    /// The warp leaves and the inter leaves of the tile.
    pub(crate) fn warp_leaves(&self) -> (usize, usize) {
        if self.decisions.skip_recording {
            return (self.decisions.warp_leaves, self.decisions.inter_leaves);
        }
        (
            self.count_leaves(&|choice| {
                matches!(
                    choice.inter_pred(),
                    Some(crate::tile_writer::InterPrediction::Warp(_))
                )
            }),
            self.count_leaves(&|choice| choice.inter_pred().is_some()),
        )
    }

    /// Number of global-MV leaves in this tile (tests only).
    #[cfg(test)]
    pub(crate) fn global_leaves_or(&self, keep: &impl Fn(&LeafChoice) -> bool) -> usize {
        if self.decisions.skip_recording {
            return self.decisions.global_leaves;
        }
        self.count_leaves(keep)
    }
}

/// The tiles of a frame put together: the bytes and final CDFs of each tile,
/// the merged filter records, and the reconstruction and decisions of each
/// tile.
struct MergedTiles {
    bytes: Vec<Vec<u8>>,
    cdfs: Vec<TileEnd>,
    recons: Vec<TileRecon>,
    recorder: FilterRecorder,
    decisions: Vec<FrameDecisions>,
}

impl MergedTiles {
    /// The `tiles` of a frame, in tile order.
    fn new(tiles: Vec<CodedTile>) -> Result<Self> {
        let mut bytes = Vec::with_capacity(tiles.len());
        let mut cdfs = Vec::with_capacity(tiles.len());
        let mut recons = Vec::with_capacity(tiles.len());
        let mut recorder: Option<FilterRecorder> = None;
        let mut decisions = Vec::with_capacity(tiles.len());
        for tile in tiles {
            bytes.push(tile.bytes);
            cdfs.push(tile.cdfs);
            recons.push(tile.recon);
            match recorder.as_mut() {
                Some(recorder) => recorder.append(tile.recorder),
                None => recorder = Some(tile.recorder),
            }
            decisions.push(tile.decisions);
        }
        Ok(Self {
            bytes,
            cdfs,
            recons,
            recorder: recorder.ok_or(Error::Unsupported {
                what: "a frame without tiles",
            })?,
            decisions,
        })
    }
}

/// The first pass of a frame: its header and its tiles in tile order.
pub(crate) struct FirstPass {
    pub(crate) core: FrameHeaderCore,
    pub(crate) lambda: Lambda,
    /// The state the frame starts from, which the filter pass starts from too.
    pub(crate) start: FrameStart,
    pub(crate) tiles: Vec<CodedTile>,
    /// Per-tile `bru_tile_active` flags of a `use_bru == 1` frame; `None` without BRU.
    pub(crate) bru_tile_active: Option<Vec<bool>>,
}

/// A coded frame: its header, its filters, its tiles and their final CDFs,
/// and its filtered reconstruction.
pub(crate) struct FilteredFrame {
    pub(crate) core: FrameHeaderCore,
    pub(crate) filters: FrameFilterParams,
    pub(crate) tiles: Vec<Vec<u8>>,
    pub(crate) cdfs: Vec<TileEnd>,
    pub(crate) recon: ReconFrame,
    /// `ccso_blk` per plane and CCSO unit, as the frame's references save it.
    pub(crate) ccso_blocks: Vec<Vec<u8>>,
}

/// Builds the frame header with the given loop filters.
pub(crate) type HeaderBuilder<'a> =
    &'a (dyn Fn(&FrameFilterParams) -> Result<FrameHeaderCore> + Sync);

/// Picks the frame's loop filters and, when any is on, codes the second pass
/// of every tile, on `pool` when there is one.
pub(crate) fn finish_frame(
    seq: &SequenceHeader,
    header: HeaderBuilder<'_>,
    preset: &PresetParams,
    (source, refs, pool): (&Source, &EncoderReferences, Option<&WorkerPool>),
    cancel: &crate::cancel::CancelToken,
    pass: FirstPass,
) -> Result<FilteredFrame> {
    let MergedTiles {
        bytes,
        cdfs,
        recons,
        mut recorder,
        decisions,
    } = MergedTiles::new(pass.tiles)?;
    recorder.pool = std::sync::Arc::clone(refs.pool(0));
    let frames = FilterFrames::new(seq, &recorder, source, pool, (&pass.core, recons))?;
    let qindex = pass
        .core
        .quantization_params
        .ok_or(Error::Unsupported {
            what: "a frame without quantization params",
        })?
        .base_q_idx;
    if qindex == 0 {
        let recon = frames.into_frame(Stage::Recon);
        return Ok(FilteredFrame {
            core: pass.core,
            filters: FrameFilterParams::default(),
            tiles: bytes,
            cdfs,
            recon,
            ccso_blocks: Vec::new(),
        });
    }
    let info = frames.info();
    let luma = info.coded_luma_size();
    let (cdef_rows, cdef_cols) =
        cdef_unit_grid((luma.height().div_ceil(4), luma.width().div_ceil(4)));
    let qindex_8bit = crate::rd::qindex_8bit(qindex, info.bit_depth());
    let context = frame_preset_context(&pass.core, refs, luma, qindex_8bit);
    let fast_level = preset.fast_filter_search.at(context);
    #[cfg(test)]
    let trial_counts = ACTIVE_TRIAL_COUNTS.with(|slot| slot.borrow().clone());
    #[cfg(test)]
    if let Some(counts) = trial_counts.as_ref()
        && let Ok(mut contexts) = counts.frame_contexts.lock()
    {
        contexts.push(context);
    }
    let fast_md = preset.fast_md.at(context);
    let mut search = Search {
        seq,
        header,
        qindex,
        recorder: &recorder,
        frames,
        info,
        cdef_zeros: vec![Some(0); cdef_rows * cdef_cols],
        lambda: pass.lambda,
        first_pass: &pass.core,
        start: &pass.start,
        refs,
        pool,
        cancel,
        fast_level,
        fast_md,
        kind: context.frame,
        #[cfg(test)]
        trial_counts,
    };
    let (params, syntax) = search.run(preset)?;
    cancel.check()?;
    if params == FrameFilterParams::default() {
        let recon = search.frames.into_frame(Stage::Recon);
        return Ok(FilteredFrame {
            core: pass.core,
            filters: params,
            tiles: bytes,
            cdfs,
            recon,
            ccso_blocks: Vec::new(),
        });
    }
    let core = search.header(&params)?;
    let (bytes, cdfs, coded) = if !needs_tile_replay(&params) {
        let coded = FilterSyntax {
            cdef_indices: syntax.cdef_indices.clone(),
            ..FilterSyntax::default()
        };
        (bytes, cdfs, coded)
    } else {
        #[cfg(test)]
        record_trial(search.trial_counts.as_ref(), |c| &c.tile_replays);
        let writers = decisions
            .into_iter()
            .enumerate()
            .map(|(tile, decisions)| {
                let mut writer =
                    KeyFrameTileWriter::for_replay(seq, &core, refs, &pass.start, tile)?;
                if let Some(ref actives) = pass.bru_tile_active {
                    writer.set_bru_tile_active(actives.get(tile).copied());
                }
                writer.set_filter_syntax(syntax.clone());
                Ok((writer, decisions))
            })
            .collect::<core::result::Result<Vec<_>, TileWriterError>>()
            .map_err(coding("filter pass"))?;
        let tiles = map_tiles(pool, writers, |(mut writer, decisions)| {
            decisions
                .replay(&mut writer)
                .and_then(|()| writer.finish_replay())
                .map_err(coding("filter pass"))
        })?;
        let mut r_bytes = Vec::with_capacity(tiles.len());
        let mut r_cdfs = Vec::with_capacity(tiles.len());
        let mut coded = FilterSyntax::default();
        for (tile_bytes, tile_cdfs, tile_syntax) in tiles {
            r_bytes.push(tile_bytes);
            r_cdfs.push(tile_cdfs);
            if coded.cdef_indices.is_empty() {
                coded.cdef_indices = tile_syntax.cdef_indices;
            } else {
                for (index, flag) in coded.cdef_indices.iter_mut().zip(tile_syntax.cdef_indices) {
                    *index = index.or(flag);
                }
            }
            coded.lr_on.extend(tile_syntax.lr_on);
            if coded.ccso_blocks.is_empty() {
                coded.ccso_blocks = tile_syntax.ccso_blocks;
            }
            if coded.gdf_blocks.is_empty() {
                coded.gdf_blocks = tile_syntax.gdf_blocks;
            }
        }
        (r_bytes, r_cdfs, coded)
    };
    let mut units = coded.cdef_indices.iter().zip(&syntax.cdef_indices);
    let searched = units.all(|(coded, unit)| coded == unit);
    #[cfg(test)]
    {
        let sets = core.cdef_params.and_then(|cdef| cdef.cdef_strengths);
        let units = &search.recorder.cdef_layout(params.cdef_on_skip).units;
        let mut units = units.iter().enumerate();
        if sets > Some(1) && units.any(|(at, first)| first.is_some_and(|first| first != at)) {
            record_trial(search.trial_counts.as_ref(), |c| &c.cdef_shared);
        }
        if !searched {
            record_trial(search.trial_counts.as_ref(), |c| &c.cdef_changed);
        }
    }
    #[cfg(test)]
    let chain = search.whole_chain(&core, &coded)?;
    let recon = if searched {
        search.frames.into_frame(Stage::Restored)
    } else {
        search.whole_chain(&core, &coded)?
    };
    #[cfg(test)]
    assert!(
        recon == chain,
        "the search left another frame than the filter chain"
    );
    Ok(FilteredFrame {
        core,
        filters: params,
        tiles: bytes,
        cdfs,
        recon,
        ccso_blocks: coded.ccso_blocks,
    })
}

pub(super) use crate::error::coding;

/// Search context for a frame's loop filters.
struct Search<'a> {
    seq: &'a SequenceHeader,
    header: HeaderBuilder<'a>,
    qindex: u32,
    recorder: &'a FilterRecorder,
    frames: FilterFrames<'a>,
    info: DecodedFrameInfo,
    cdef_zeros: Vec<Option<usize>>,
    lambda: Lambda,
    first_pass: &'a FrameHeaderCore,
    start: &'a FrameStart,
    refs: &'a EncoderReferences,
    pool: Option<&'a WorkerPool>,
    cancel: &'a crate::cancel::CancelToken,
    fast_level: u8,
    fast_md: u8,
    kind: FrameKind,
    #[cfg(test)]
    trial_counts: Option<std::sync::Arc<TrialCounts>>,
}

type CdefCandidateSse = (Vec<Vec<(u64, u64)>>, Option<(CdefStrengthSet, ReconFrame)>);
type CdefResult = (
    u128,
    FrameFilterParams,
    Vec<Option<usize>>,
    Option<ReconFrame>,
);

impl Search<'_> {
    /// The filters of the frame and the tile syntax they code. The last kept
    /// frame is their output.
    fn run(&mut self, preset: &PresetParams) -> Result<(FrameFilterParams, FilterSyntax)> {
        let filter = self.seq.filter;
        let mut params = self.deblocking(preset)?;
        let mut syntax = FilterSyntax::default();
        let (skip_offsets, skip_restoration) =
            skipped_tools(self.fast_level, self.fast_md, self.kind);
        let ccso = filter.enable_ccso && preset.ccso_candidates > 0 && !skip_offsets;
        let cdef = filter.enable_cdef && preset.cdef_strengths > 0 && self.fast_level < 4;
        let gdf_cap = match self.fast_level {
            0 | 1 => usize::from(preset.gdf_candidates),
            _ if skip_offsets => 0,
            _ => usize::from(preset.gdf_candidates).min(2),
        };
        if cdef && self.fast_level == 3 && self.fast_md >= 2 && self.kind == FrameKind::Base {
            let (pri, sec) = cdef_strength_for_qindex(self.qindex, self.info.bit_depth());
            let has_chroma = self.has_chroma();
            let (uv_pri, uv_sec) = if has_chroma { (pri, sec) } else { (0, 0) };
            let set = CdefStrengthSet {
                y_pri_strength: pri,
                y_sec_strength: sec,
                uv_pri_strength: uv_pri,
                uv_sec_strength: uv_sec,
            };
            params.cdef_damping = cdef_damping(self.qindex, self.info.bit_depth());
            params.cdef_strengths = cdef_sets(&[set])?;
            params.cdef_on_skip = matches!(filter.cdef_on_skip_txfm, CdefOnSkipTxfm::AlwaysOn);
            syntax.cdef_indices = self.recorder.single_set_cdef_indices(params.cdef_on_skip);
            self.filter(&params, &syntax)?;
            return Ok((params, syntax));
        }
        if params.deblocking != [false; 4] && !self.frames.has(Stage::Deblocked) {
            self.deblock(&params)?;
        }
        if cdef {
            let derived = cdef_damping(self.qindex, self.info.bit_depth());
            let dampings = (3..=6)
                .filter(|&d| self.fast_level < 2 && preset.cdef_damping_search && d != derived);
            let skip_trials: &[bool] = match filter.cdef_on_skip_txfm {
                CdefOnSkipTxfm::Adaptive
                    if self.fast_level < 2
                        && preset.cdef_on_skip
                        && self.recorder.has_blocks(true) =>
                {
                    &[false, true]
                }
                CdefOnSkipTxfm::Adaptive | CdefOnSkipTxfm::Disabled => &[false],
                CdefOnSkipTxfm::AlwaysOn => &[true],
            };
            let mut best = self.cdef(preset, skip_trials[0], derived)?;
            for damping in core::iter::once(derived).chain(dampings) {
                for &on_skip in skip_trials {
                    if (damping, on_skip) != (derived, skip_trials[0]) {
                        let trial = self.cdef(preset, on_skip, damping)?;
                        if trial.0 < best.0 {
                            best = trial;
                        }
                    }
                }
            }
            let (_, cdef, indices, cdef_frame) = best;
            params.cdef_damping = cdef.cdef_damping;
            params.cdef_strengths = cdef.cdef_strengths;
            params.cdef_on_skip = cdef.cdef_on_skip;
            syntax.cdef_indices = indices;
            if let Some(frame) = cdef_frame {
                self.frames.keep(Stage::Filtered, frame)?;
            }
        }
        if ccso {
            (params.ccso, syntax.ccso_blocks) = self.ccso(&params, &syntax, preset)?;
            if params.ccso.iter().any(|p| p.ccso_planes) {
                self.frames.drop_after(Stage::Deblocked);
            }
        }
        let active = !params.cdef_strengths.is_empty() || params.ccso.iter().any(|p| p.ccso_planes);
        if active && !self.frames.has(Stage::Filtered) {
            self.filter(&params, &syntax)?;
        }
        if filter.enable_restoration && !skip_restoration {
            let sb = self.seq.partition.seq_sb_size();
            let unit = match (sb, self.first_pass.frame_is_intra == Some(true)) {
                (SuperblockSize::Block256x256, false) => 256,
                (SuperblockSize::Block64x64, _) => 64,
                _ => 128,
            };
            let luma_probe = match (
                filter.lr_pc_wiener_disabled,
                filter.lr_wiener_nonsep_disabled,
            ) {
                (true, false) => Some(wienerns::luma_probe()?),
                _ => None,
            };
            let candidate = |size| FrameFilterParams {
                lr_luma_unit_size: Some(size),
                lr_luma_wiener_ns: luma_probe.or(params.lr_luma_wiener_ns),
                ..params
            };
            let mut restored = Vec::new();
            let (chosen, lr_on) = if preset.wiener_ns > 0 {
                let best = self.restoration_luma_rd(&candidate(unit), preset, &mut restored)?;
                let best = self.restoration_chroma_rd(best, preset, unit, &mut restored)?;
                (best.params, best.lr_on)
            } else if filter.lr_pc_wiener_disabled {
                (candidate(unit), BTreeMap::new())
            } else {
                let lr_on = self.restoration(&candidate(unit), &mut restored)?;
                (candidate(unit), lr_on)
            };
            if !lr_on.is_empty() {
                params = chosen;
                self.keep_restored(&params, &lr_on, &restored)?;
                syntax.lr_on = lr_on;
            }
            for (_, frame) in restored {
                self.recycle(frame);
            }
        }
        if filter.enable_gdf
            && gdf_cap > 0
            && let Some((gdf, blocks)) = self.gdf(&params, gdf_cap)?
        {
            params.gdf = Some(gdf);
            syntax.gdf_blocks = blocks;
        }
        Ok((params, syntax))
    }

    /// The reconstruction after every filter of the frame `core` with the coded
    /// `syntax`, as a decoder runs them. It is not the last kept frame when a
    /// block larger than 64x64 codes one `cdef_idx` for units whose search
    /// results differ.
    fn whole_chain(&self, core: &FrameHeaderCore, syntax: &FilterSyntax) -> Result<ReconFrame> {
        let gdf = GdfFlags {
            blocks: &syntax.gdf_blocks,
            refs: self.refs,
        };
        let choices = (&syntax.cdef_indices[..], &syntax.ccso_blocks[..], Some(gdf));
        let lr_on: Vec<_> = syntax
            .lr_on
            .iter()
            .map(|(&unit, &kind)| (unit, kind))
            .collect();
        let trial = self
            .frames
            .trial(Stage::Recon, core, choices, &lr_on, (&[], true))?;
        trial.1.ok_or(Error::Unsupported {
            what: "a filter trial without its frame",
        })
    }

    fn header(&self, params: &FrameFilterParams) -> Result<FrameHeaderCore> {
        (self.header)(params)
    }

    /// Gives the storage of `frame` back.
    fn recycle(&self, frame: ReconFrame) {
        by_depth!(frame, frame => recycle(frame, &self.recorder.pool));
    }

    fn has_chroma(&self) -> bool {
        self.info.pixel_format() != PixelFormat::Monochrome
    }

    /// Keeps the reconstruction deblocked with `params`.
    fn deblock(&mut self, params: &FrameFilterParams) -> Result<()> {
        self.cancel.check()?;
        let core = self.header(params)?;
        let (steps, choices) = (
            (Stage::Recon, Stage::Deblocked),
            (&self.cdef_zeros[..], &[][..], None),
        );
        self.frames.advance(steps, &core, choices, &[])
    }

    /// Keeps the reconstruction filtered up to CCSO with `params` and `syntax`,
    /// on top of the deblocked frame when the search has kept it.
    fn filter(&mut self, params: &FrameFilterParams, syntax: &FilterSyntax) -> Result<()> {
        let mut params = *params;
        if self.frames.has(Stage::Deblocked) {
            params.deblocking = [false; 4];
            params.deblocking_delta_q = [0; 4];
            params.deblocking_sub_pu = false;
        }
        let core = self.header(&params)?;
        let steps = (Stage::Deblocked, Stage::Filtered);
        let choices = (&syntax.cdef_indices[..], &syntax.ccso_blocks[..], None);
        self.frames.advance(steps, &core, choices, &[])
    }

    fn cdef_grid(&self) -> (usize, usize) {
        let luma = self.info.coded_luma_size();
        cdef_unit_grid((luma.height().div_ceil(4), luma.width().div_ceil(4)))
    }

    /// The squared error of the regions after each trial header on the frame
    /// `from` left, in trial order, and with `keep` its frame. The trials run in
    /// parallel when a worker pool is present.
    fn trial_sse(
        &self,
        (from, cdef_indices): (Stage, &[Option<usize>]),
        trials: Vec<FrameHeaderCore>,
        measure: (&[Region], bool),
    ) -> Result<Vec<(Vec<u64>, Option<ReconFrame>)>> {
        map_tiles(self.pool, trials, |core| {
            #[cfg(test)]
            if from == Stage::Recon {
                record_worker_trial(self.trial_counts.as_ref(), |c| &c.deblock);
                record_trial(self.trial_counts.as_ref(), |c| &c.deblock_total);
            }
            self.cancel.check()?;
            let choices = (cdef_indices, &[][..], None);
            self.frames.trial(from, &core, choices, &[], measure)
        })
    }

    /// Deblocking on every plane at the qindex-derived level, or with the
    /// per-plane `DfDeltaQ` of least SSE among the first 3 or 5 offsets of
    /// [`deblock_ladder`] at depth 1 or 2, or all that the sequence codes at
    /// depth 3; on equal SSE the earlier offset, so `0` and then the smallest
    /// |offset|. With `deblock_luma_split` the vertical and then the
    /// horizontal luma offset move alone (or turn off) when that lowers the
    /// luma SSE.
    /// An inter frame of a sequence with `enable_df_sub_pu` then also
    /// filters prediction sub-unit edges unless that raises the summed SSE
    /// (always without the search).
    #[inline(never)]
    fn deblocking(&mut self, preset: &PresetParams) -> Result<FrameFilterParams> {
        let chroma = self.has_chroma();
        let on = FrameFilterParams {
            deblocking: [true, true, chroma, chroma],
            ..FrameFilterParams::default()
        };
        let sub_pu =
            self.seq.inter.enable_df_sub_pu && self.first_pass.frame_type == Some(FrameType::Inter);
        if preset.loop_filter_search == 0 || self.fast_level >= 3 {
            return Ok(FrameFilterParams {
                deblocking_sub_pu: sub_pu,
                ..on
            });
        }
        let bits = u32::from(self.seq.filter.df_par_bits_minus_2) + 2;
        let levels = [0, 3, 5, usize::MAX][usize::from(preset.loop_filter_search).min(3)];
        let ladder: Vec<i32> = deblock_ladder(bits).take(levels).collect();
        let off_vec = self.frames.sse(Stage::Recon, &PLANES);
        let off: [u64; 3] = core::array::from_fn(|plane| off_vec[plane]);
        let trials = ladder.iter().map(|&delta| {
            self.header(&FrameFilterParams {
                deblocking_delta_q: on.deblocking.map(|on| if on { delta } else { 0 }),
                ..on
            })
        });
        let trials = trials.collect::<Result<_>>()?;
        let recon = (Stage::Recon, &self.cdef_zeros[..]);
        let ladder_sse = self.trial_sse(recon, trials, (&PLANES, false))?;
        let ladder_sse: Vec<_> = ladder_sse.into_iter().map(|(sse, _)| sse).collect();
        let (mut planes, mut plane_sse) = if preset.deblock_rd {
            choose_deblock_planes_rd(&off, &ladder, &ladder_sse, (chroma, bits), self.lambda)
        } else {
            let mut best: [(u64, Option<i32>); 3] =
                core::array::from_fn(|plane| (off[plane], None));
            for (&delta, sse) in ladder.iter().zip(ladder_sse) {
                for (best, sse) in best.iter_mut().zip(sse) {
                    if sse < best.0 {
                        *best = (sse, Some(delta));
                    }
                }
            }
            let [luma, u, v] = best.map(|(_, delta)| delta);
            let planes = [luma, luma, luma.and(u), luma.and(v)];
            let plane_sse = if luma.is_some() {
                best.map(|(sse, _)| sse)
            } else {
                off
            };
            (planes, plane_sse)
        };
        let params_of = |planes: [Option<i32>; 4]| FrameFilterParams {
            deblocking: planes.map(|delta| delta.is_some()),
            deblocking_delta_q: planes.map(|delta| delta.unwrap_or(0)),
            ..FrameFilterParams::default()
        };
        if preset.deblock_luma_split && (planes[0].is_some() || planes[1].is_some()) {
            let split_score = |sse: u64, p: [Option<i32>; 4]| {
                if preset.deblock_rd {
                    RdCost {
                        distortion: sse,
                        rate: Bits::whole(deblocking_header_bits(p, chroma, bits)),
                    }
                    .cost(self.lambda)
                } else {
                    u128::from(sse)
                }
            };
            let mut luma_sse = plane_sse[0];
            for direction in 0..2 {
                let candidates: Vec<[Option<i32>; 4]> = core::iter::once(None)
                    .chain(ladder.iter().copied().map(Some))
                    .filter_map(|delta| {
                        let mut trial = planes;
                        trial[direction] = delta;
                        (trial != planes && trial[..2] != [None, None]).then_some(trial)
                    })
                    .collect();
                let trials = candidates.iter();
                let trials = trials.map(|&trial| self.header(&params_of(trial)));
                let trials = trials.collect::<Result<_>>()?;
                let recon = (Stage::Recon, &self.cdef_zeros[..]);
                let errors = self.trial_sse(recon, trials, (&PLANES[..1], false))?;
                for (trial, (sse, _)) in candidates.into_iter().zip(errors) {
                    if split_score(sse[0], trial) < split_score(luma_sse, planes) {
                        (luma_sse, planes) = (sse[0], trial);
                    }
                }
            }
            plane_sse[0] = luma_sse;
        }
        let mut params = params_of(planes);
        if sub_pu && params.deblocking != [false; 4] {
            self.deblock(&FrameFilterParams {
                deblocking_sub_pu: true,
                ..params
            })?;
            let sse: u64 = self.frames.sse(Stage::Deblocked, &PLANES).iter().sum();
            params.deblocking_sub_pu = sse <= plane_sse.iter().sum();
            if !params.deblocking_sub_pu {
                self.frames.drop_after(Stage::Recon);
            }
        }
        Ok(params)
    }

    /// The regions of the 64x64 CDEF units that the search measures, plane by
    /// plane, and their number in each unit. The regions of a unit without a
    /// coded block are empty unless `every_unit`, since CDEF changes such a
    /// unit only `on_skip`. The fastest search measures the luma of a sample of
    /// the coded units: at least 8, or all, and up to every ninth. The step is
    /// odd so that it does not follow a column.
    fn cdef_regions(&self, every_unit: bool) -> (Vec<Region>, usize) {
        let (rows, cols) = self.cdef_grid();
        let units = self.recorder.single_set_cdef_indices(false);
        let measured = |at: usize| every_unit || units[at].is_some();
        if self.fast_md > 0 && self.fast_level >= 3 {
            let coded: Vec<usize> = (0..rows * cols).filter(|&at| measured(at)).collect();
            let region = |&at: &usize| (0, (at % cols * 64, at / cols * 64, 64, 64));
            let step = ((coded.len() / 8).clamp(1, 9) - 1) | 1;
            return (coded.iter().step_by(step).map(region).collect(), 1);
        }
        let format = self.info.pixel_format();
        let chroma = (64 >> format.subsampling_x(), 64 >> format.subsampling_y());
        let regions = (0..rows * cols)
            .map(|unit| (unit / cols, unit % cols, measured(unit)))
            .flat_map(|(row, col, measured)| {
                (0..3).map(move |plane| {
                    let (w, h) = if plane == 0 { (64, 64) } else { chroma };
                    (plane, (col * w, row * h, w, if measured { h } else { 0 }))
                })
            })
            .collect();
        (regions, 3)
    }

    /// Evaluates each CDEF `(pri, sec)` candidate on the deblocked frame and
    /// returns per-unit `(luma, chroma)` SSE over the [`Self::cdef_regions`]
    /// `regions`. More candidates than [`CDEF_COARSE`] has share one pass over
    /// the blocks, which writes no frame. It costs as much as three or four
    /// runs of the filter, so fewer candidates filter the frame.
    #[inline(never)]
    fn cdef_candidate_sse(
        &self,
        candidates: &[(u8, u8)],
        cdef_indices: &[Option<usize>],
        (regions, planes): (&[Region], usize),
        (on_skip, damping, has_chroma, keep_frame): (bool, u8, bool, bool),
    ) -> Result<CdefCandidateSse> {
        let core = self.first_pass;
        let special = core.lossless_info.as_ref();
        let special = special.is_some_and(|info| info.has_lossless_segment)
            || core
                .inter
                .as_ref()
                .is_some_and(|inter| inter.use_bru == Some(true));
        let args = (on_skip, damping, has_chroma, keep_frame);
        #[cfg(test)]
        for _ in candidates.iter().filter(|&&pair| pair != (0, 0)) {
            record_trial(self.trial_counts.as_ref(), |c| &c.cdef_total);
        }
        if candidates.len() <= CDEF_COARSE.len() || planes != PLANES.len() || special {
            return self.cdef_filtered_sse(candidates, cdef_indices, (regions, planes), args);
        }
        let format = self.info.pixel_format();
        let strengths: Vec<CdefStrengths> = candidates
            .iter()
            .map(|&(pri, sec)| CdefStrengths {
                y_pri: pri.into(),
                y_sec: sec.into(),
                uv_pri: pri.into(),
                uv_sec: sec.into(),
                damping: damping.into(),
                coeff_shift: u32::from(self.info.bit_depth().bits()) - 8,
                uv_dir: CDEF_UV_DIR[usize::from(format.subsampling_x())]
                    [usize::from(format.subsampling_y())],
            })
            .collect();
        let (rows, cols) = self.cdef_grid();
        let luma = self.info.storage_luma_size();
        let mi_size = (luma.height().div_ceil(4), luma.width().div_ceil(4));
        let measure = CdefMeasure {
            search: CdefSearch::new(&strengths),
            strengths: strengths.len(),
            blocks: self.recorder.cdef_blocks(on_skip, mi_size),
            regions,
            cols,
        };
        let rows = map_tiles(self.pool, (0..rows).collect(), |row| {
            #[cfg(test)]
            for _ in &strengths {
                record_worker_trial(self.trial_counts.as_ref(), |c| &c.cdef);
            }
            self.frames.cdef_errors(core, &measure, row)
        })?;
        let mut sse = vec![Vec::with_capacity(rows.len() * cols); strengths.len()];
        for row in &rows {
            for (sse, units) in sse.iter_mut().zip(row.chunks_exact(cols)) {
                sse.extend_from_slice(units);
            }
        }
        #[cfg(debug_assertions)]
        {
            let filtered =
                self.cdef_filtered_sse(candidates, cdef_indices, (regions, planes), args)?;
            assert_eq!(sse, filtered.0, "CDEF errors without a filtered frame");
        }
        Ok((sse, None))
    }

    /// [`Self::cdef_candidate_sse`] from a filtered frame of each candidate.
    /// `(0, 0)` measures the deblocked frame without a CDEF run. The others
    /// share one parsed header, which differs only in the strength set.
    fn cdef_filtered_sse(
        &self,
        candidates: &[(u8, u8)],
        cdef_indices: &[Option<usize>],
        (regions, planes): (&[Region], usize),
        (on_skip, damping, has_chroma, keep_frame): (bool, u8, bool, bool),
    ) -> Result<CdefCandidateSse> {
        let per_unit = |sse: Vec<u64>| -> Vec<(u64, u64)> {
            let units = sse.chunks_exact(planes);
            units
                .map(|unit| (unit[0], unit[1..].iter().sum()))
                .collect()
        };
        let set = |(pri, sec): (u8, u8)| {
            let (uv_pri, uv_sec) = if has_chroma { (pri, sec) } else { (0, 0) };
            CdefStrengthSet {
                y_pri_strength: pri,
                y_sec_strength: sec,
                uv_pri_strength: uv_pri,
                uv_sec_strength: uv_sec,
            }
        };
        let measure = (regions, keep_frame && candidates.len() <= 2);
        let sets = candidates.iter().filter(|&&pair| pair != (0, 0));
        let sets: Vec<_> = sets.map(|&pair| set(pair)).collect();
        let header = |set| {
            self.header(&FrameFilterParams {
                cdef_damping: damping,
                cdef_strengths: cdef_sets(&[set])?,
                cdef_on_skip: on_skip,
                ..FrameFilterParams::default()
            })
        };
        let mut trials: Vec<FrameHeaderCore> = Vec::with_capacity(sets.len());
        for &set in &sets {
            let mut core = match trials.first() {
                Some(first) => first.clone(),
                None => header(set)?,
            };
            if let Some(cdef) = core.cdef_params.as_mut().filter(|c| c.cdef_frame_enable) {
                cdef.strengths = cdef_sets(&[set])?;
            }
            #[cfg(debug_assertions)]
            {
                let mut coded = header(set)?;
                coded.consumed_bits = core.consumed_bits;
                assert_eq!(core, coded);
            }
            trials.push(core);
        }
        let trials = self.trial_sse((Stage::Deblocked, cdef_indices), trials, measure)?;
        let mut trials = sets.into_iter().zip(trials);
        let (mut kept, mut sse) = (None, Vec::with_capacity(candidates.len()));
        for &pair in candidates {
            if pair == (0, 0) {
                sse.push(per_unit(self.frames.sse(Stage::Deblocked, regions)));
            } else if let Some((set, (errors, frame))) = trials.next() {
                sse.push(per_unit(errors));
                kept = frame.map(|frame| (set, frame)).or(kept);
            }
        }
        Ok((sse, kept))
    }

    /// The CDEF strength sets and per-unit indices at `damping` that minimize
    /// SSE plus rate on the deblocked frame, with CDEF on skipped transform
    /// blocks when `on_skip`, and their RD cost. The sets grow greedily while
    /// the exact cost of [`cdef_indices`] falls, and CDEF off codes one
    /// header bit. Without `on_skip` no strength changes a frame that codes no
    /// block.
    #[inline(never)]
    fn cdef(&self, preset: &PresetParams, on_skip: bool, damping: u8) -> Result<CdefResult> {
        let count = match preset.cdef_pairs {
            0 => [8, 12, 16][usize::from(preset.loop_filter_search).min(2)],
            pairs => usize::from(pairs),
        };
        let has_chroma = self.has_chroma();
        let preset_max = MAX_CDEF_STRENGTH_SETS.min(usize::from(preset.cdef_strengths));
        let (mut candidates, tie_chroma, max_sets) = match self.fast_level {
            0 | 1 => (cdef_pairs(count), false, preset_max),
            2 if count < CDEF_COARSE.len() => (cdef_pairs(count), true, preset_max.min(2)),
            2 => (CDEF_COARSE.to_vec(), true, preset_max.min(2)),
            _ => (
                vec![
                    (0, 0),
                    cdef_strength_for_qindex(self.qindex, self.info.bit_depth()),
                ],
                true,
                1,
            ),
        };
        if !on_skip && !self.recorder.has_blocks(false) {
            candidates.truncate(1);
        }
        let layout = self.recorder.cdef_layout(on_skip);
        let coded = self.recorder.single_set_cdef_indices(on_skip);
        let (regions, planes) = self.cdef_regions(on_skip || preset.cdef_on_skip);
        if regions.is_empty() {
            return Ok((0, FrameFilterParams::default(), Vec::new(), None));
        }
        let (mut sse, kept_frame) = self.cdef_candidate_sse(
            &candidates,
            &coded,
            (&regions, planes),
            (on_skip, damping, has_chroma, max_sets == 1),
        )?;
        self.cancel.check()?;
        let chroma = if has_chroma { candidates.len() } else { 1 };
        let pairs: Vec<(usize, usize)> = (0..candidates.len() * chroma)
            .map(|at| (at / chroma, at % chroma))
            .filter(|&(y, uv)| !tie_chroma || uv == y.min(chroma - 1))
            .collect();
        let measured = sse.first().map_or(0, Vec::len);
        let sampled = measured != coded.len();
        let order = if sampled {
            let sample = |unit| CdefUnit {
                unit,
                neighbors: [None; 2],
            };
            vec![(0..measured).map(sample).collect()]
        } else {
            for (unit, &first) in layout.units.iter().enumerate() {
                if let Some(first) = first.filter(|&first| first != unit) {
                    for sse in &mut sse {
                        let (luma, chroma) = core::mem::take(&mut sse[unit]);
                        sse[first].0 += luma;
                        sse[first].1 += chroma;
                    }
                }
            }
            self.cdef_coding_order(layout)?
        };
        let units: Vec<usize> = order.iter().flatten().map(|unit| unit.unit).collect();
        let unit_sse = |unit: usize, (y, uv): (usize, usize)| sse[y][unit].0 + sse[uv][unit].1;
        let rd = |distortion, rate| RdCost { distortion, rate }.cost(self.lambda);
        let cdfs = self.start.cdef_index_cdfs();
        let cdfs = cdfs.map_err(coding("cdef_idx CDF"))?;
        let share = if sampled {
            let coded = coded.iter().flatten().count();
            (measured as u64, coded.max(1) as u64)
        } else {
            (1, 1)
        };
        let adaptive = self.seq.filter.cdef_on_skip_txfm == CdefOnSkipTxfm::Adaptive;
        let (enable, damping_code, set_count, on_skip_flag) = (1, 2, 3, u32::from(adaptive));
        let fixed = Bits::whole(enable + damping_code + set_count + on_skip_flag);
        let price = |sets: &[(usize, usize)]| -> Result<(u128, Vec<Option<usize>>)> {
            let header = match sets {
                [(0, 0)] => Bits::whole(1),
                _ => sets.iter().fold(fixed, |bits, &set| {
                    bits + cdef_set_header_bits(&candidates, set, has_chroma)
                }),
            };
            let (cost, indices) = cdef_indices(
                sets.len(),
                (&order, measured),
                (&cdfs, self.lambda),
                |unit, index| unit_sse(unit, sets[index]),
            )?;
            Ok((cost + rd(0, Bits(header.0 * share.0 / share.1)), indices))
        };
        let cheapest = |used: &[(usize, usize)], sse: &dyn Fn((usize, usize)) -> u64| {
            let unused = pairs.iter().copied().filter(|pair| !used.contains(pair));
            unused.min_by_key(|&pair| {
                let header = cdef_set_header_bits(&candidates, pair, has_chroma);
                rd(sse(pair), header)
            })
        };
        let off = vec![(0, 0)];
        let (mut cost, mut indices) = price(&off)?;
        let mut best = off.clone();
        let mut sets: Vec<(usize, usize)> = Vec::new();
        let mut unit_best = vec![u64::MAX; units.len()];
        while sets.len() < max_sets {
            let Some(set) = cheapest(&sets, &|pair| {
                let kept = units.iter().zip(&unit_best);
                kept.map(|(&unit, &kept)| kept.min(unit_sse(unit, pair)))
                    .sum()
            }) else {
                break;
            };
            sets.push(set);
            let mut votes: Vec<_> = sets.iter().map(|&set| (0usize, set)).collect();
            for (&unit, kept) in units.iter().zip(&mut unit_best) {
                *kept = (*kept).min(unit_sse(unit, set));
                let nearest = (0..sets.len()).min_by_key(|&at| unit_sse(unit, sets[at]));
                votes[nearest.unwrap_or(0)].0 += 1;
            }
            let mut ordered = Vec::with_capacity(sets.len());
            while let Some(most) = (0..votes.len()).rev().max_by_key(|&at| votes[at].0) {
                ordered.push(votes.remove(most).1);
            }
            let mut trial = price(&ordered)?;
            for _ in 0..if preset.cdef_refine { 4 } else { 0 } {
                let mut moved = Vec::with_capacity(ordered.len());
                for index in 0..ordered.len() {
                    let used = units.iter().filter(|&&unit| trial.1[unit] == Some(index));
                    if used.clone().next().is_some() {
                        let sse = |pair| used.clone().map(|&unit| unit_sse(unit, pair)).sum();
                        moved.extend(cheapest(&moved, &sse));
                    }
                }
                let next = price(&moved)?;
                if next.0 >= trial.0 {
                    break;
                }
                (trial, ordered) = (next, moved);
            }
            if trial.0 < cost {
                (cost, indices) = trial;
                best = ordered;
            } else if sets.len() > 1 {
                break;
            }
        }
        let skipped = |unit: &usize| !sampled && coded[*unit].is_none();
        let skipped = (0..measured).filter(skipped);
        cost += rd(skipped.map(|unit| unit_sse(unit, (0, 0))).sum(), Bits(0));
        if best == off {
            if let Some((_, frame)) = kept_frame {
                self.recycle(frame);
            }
            return Ok((cost, FrameFilterParams::default(), Vec::new(), None));
        }
        let strengths: Vec<CdefStrengthSet> = best
            .iter()
            .map(|&(y, uv)| {
                let (uv_pri_strength, uv_sec_strength) =
                    if has_chroma { candidates[uv] } else { (0, 0) };
                CdefStrengthSet {
                    y_pri_strength: candidates[y].0,
                    y_sec_strength: candidates[y].1,
                    uv_pri_strength,
                    uv_sec_strength,
                }
            })
            .collect();
        let choice = FrameFilterParams {
            cdef_damping: damping,
            cdef_strengths: cdef_sets(&strengths)?,
            cdef_on_skip: on_skip,
            ..FrameFilterParams::default()
        };
        let matching_kept = kept_frame
            .and_then(|(applied, frame)| (strengths.as_slice() == [applied]).then_some(frame));
        let indices = if sampled {
            coded
        } else {
            let units = layout.units.iter();
            units
                .map(|first| first.and_then(|at| indices[at]))
                .collect()
        };
        Ok((cost, choice, indices, matching_kept))
    }

    /// The units of `layout` that code `cdef_idx`, tile by tile.
    fn cdef_coding_order(&self, layout: &CdefLayout) -> Result<Vec<Vec<CdefUnit>>> {
        let cols = self.cdef_grid().1;
        let intra = self.first_pass.frame_is_intra == Some(true);
        let side = match self.seq.partition.frame_sb_size(intra) {
            SuperblockSize::Block64x64 => 1,
            SuperblockSize::Block128x128 => 2,
            SuperblockSize::Block256x256 => 4,
        };
        let first = |unit: usize| layout.units[unit].unwrap_or(unit);
        let mut tiles = Vec::new();
        for tile in 0..tile_count(self.first_pass) {
            let tile = tile_ranges(self.first_pass, tile).map_err(coding("cdef tile"))?;
            let (rows, columns) = (tile.0.start / 16, tile.1.start / 16);
            let (rows, columns) = (
                rows..tile.0.end.div_ceil(16),
                columns..tile.1.end.div_ceil(16),
            );
            let units = layout
                .order
                .iter()
                .map(|&unit| (unit, unit / cols, unit % cols));
            let units = units.filter(|(_, row, col)| rows.contains(row) && columns.contains(col));
            let units = units.map(|(unit, row, col)| CdefUnit {
                unit,
                neighbors: [
                    (col > columns.start).then(|| first(unit - 1)),
                    (row % side != 0).then(|| first(unit - cols)),
                ],
            });
            tiles.push(units.collect());
        }
        Ok(tiles)
    }

    /// The CCSO choice on top of the CDEF choice of `params` and `syntax`.
    /// Keeps the CDEF output when CDEF is active.
    #[inline(never)]
    fn ccso(
        &mut self,
        params: &FrameFilterParams,
        syntax: &FilterSyntax,
        preset: &PresetParams,
    ) -> Result<ccso::CcsoChoice> {
        let cdef = FrameFilterParams {
            cdef_damping: params.cdef_damping,
            cdef_strengths: params.cdef_strengths,
            cdef_on_skip: params.cdef_on_skip,
            ..FrameFilterParams::default()
        };
        if !self.frames.has(Stage::Filtered) && !cdef.cdef_strengths.is_empty() {
            self.filter(&cdef, syntax)?;
        }
        let core = self.header(&FrameFilterParams {
            ccso: [ccso::placeholder_plane(); 3],
            ..*params
        })?;
        let fast_ccso = self.fast_level >= 2;
        ccso::search(
            &ccso::CcsoInput {
                seq: self.seq,
                core: &core,
                start: self.start,
                frames: &self.frames,
                lambda: self.lambda,
                pool: self.pool,
                reuse: (!fast_ccso && preset.ccso_reuse > 0).then_some(self.refs),
                reuse_blocks: !fast_ccso && preset.ccso_reuse > 1,
                fast: fast_ccso,
                luma_only: self.fast_level == 1
                    && matches!(self.kind, FrameKind::Mid | FrameKind::Leaf),
                #[cfg(test)]
                trial_counts: self.trial_counts.as_ref(),
            },
            usize::from(preset.ccso_candidates),
            (preset.ccso_bo_band_log2, preset.ccso_bo_all_scales),
        )
    }
}

/// `DfDeltaQ` values of `f(bits)` (§ 5.18.5.2) in the order the search tries
/// them: `0`, then by |offset|, the positive one first.
fn deblock_ladder(bits: u32) -> impl Iterator<Item = i32> {
    let half = 1i32 << (bits - 1);
    core::iter::once(0)
        .chain((1..=half).flat_map(|k| [k, -k]))
        .filter(move |delta| (-half..half).contains(delta))
}

/// Exact § 5.18.5.2 header bits of `planes` (`[luma_v, luma_h, u, v]`),
/// excluding the frame-constant `allow_df_sub_pu` flag.
fn deblocking_header_bits(planes: [Option<i32>; 4], has_chroma: bool, bits: u32) -> u32 {
    let luma_on = planes[0].is_some() || planes[1].is_some();
    let mut total = 2 + if has_chroma && luma_on { 2 } else { 0 };
    let d0 = planes[0].unwrap_or(0);
    for (i, plane) in planes.into_iter().enumerate() {
        if let Some(d) = plane {
            let inferred = if i == 1 { d0 } else { 0 };
            total += 1 + if d != inferred { bits } else { 0 };
        }
    }
    total
}

/// Selects `[luma_v, luma_h, u, v]` minimizing 3-plane SSE plus exact
/// § 5.18.5.2 header bits at `lambda`.
#[inline(never)]
fn choose_deblock_planes_rd(
    off: &[u64; 3],
    ladder: &[i32],
    ladder_sse: &[Vec<u64>],
    (has_chroma, bits): (bool, u32),
    lambda: Lambda,
) -> ([Option<i32>; 4], [u64; 3]) {
    let rd_of = |distortion: u64, hbits: u32| {
        RdCost {
            distortion,
            rate: Bits::whole(hbits),
        }
        .cost(lambda)
    };
    let Some((luma_delta, luma_sse)) = ladder
        .iter()
        .zip(ladder_sse)
        .min_by_key(|&(&d, sse)| rd_of(sse[0], if d == 0 { 0 } else { bits }))
        .map(|(&d, sse)| (d, sse[0]))
    else {
        return ([None; 4], *off);
    };
    let pick_uv = |plane: usize| -> (Option<i32>, u64) {
        if !has_chroma {
            return (None, off[plane]);
        }
        let mut best = (rd_of(off[plane], 0), None, off[plane]);
        for (&d, sse) in ladder.iter().zip(ladder_sse) {
            let cost = rd_of(sse[plane], 1 + if d == 0 { 0 } else { bits });
            if cost < best.0 {
                best = (cost, Some(d), sse[plane]);
            }
        }
        (best.1, best.2)
    };
    let (u_opt, u_sse) = pick_uv(1);
    let (v_opt, v_sse) = pick_uv(2);
    let on_planes = [Some(luma_delta), Some(luma_delta), u_opt, v_opt];
    let on_sse = [luma_sse, u_sse, v_sse];
    let off_cost = rd_of(
        off[0] + off[1] + off[2],
        deblocking_header_bits([None; 4], has_chroma, bits),
    );
    let on_cost = rd_of(
        luma_sse + u_sse + v_sse,
        deblocking_header_bits(on_planes, has_chroma, bits),
    );
    if on_cost < off_cost {
        (on_planes, on_sse)
    } else {
        ([None; 4], *off)
    }
}

/// Derives the [`PresetContext`] of a frame from its first-pass header,
/// reference buffer, luma size, and base quantizer index.
#[inline(never)]
pub(super) fn frame_preset_context(
    core: &FrameHeaderCore,
    refs: &EncoderReferences,
    size: PlaneSize,
    qindex: u32,
) -> PresetContext {
    let frame = if core.is_key_frame {
        FrameKind::Key
    } else if core.refresh_frame_flags == Some(0) {
        FrameKind::Leaf
    } else if core.order_hint.is_some_and(|oh| {
        let view = refs.header_view();
        (0..16).any(|slot| {
            view.valid_facts(slot)
                .is_some_and(|f| f.order_hint != RESTRICTED_ORDER_HINT && f.order_hint > oh)
        })
    }) {
        FrameKind::Mid
    } else {
        FrameKind::Base
    };
    PresetContext {
        resolution: ResolutionClass::of(size.width() as u32, size.height() as u32),
        frame,
        coeff: CoeffLevel::of(qindex),
    }
}

/// Whether `params` enables a filter that writes tile-level syntax or relies
/// on per-unit skip masks collected during tile coding.
fn needs_tile_replay(params: &FrameFilterParams) -> bool {
    params.cdef_strengths.len() > 1
        || params.ccso.iter().any(|plane| plane.ccso_planes)
        || params.lr_luma_unit_size.is_some()
        || params.lr_luma_wiener_ns.is_some()
        || params.lr_chroma_unit_size.is_some()
        || params.lr_chroma_wiener_ns.iter().any(Option::is_some)
        || params.gdf.is_some()
}

/// Conservative pre-tile check of whether any post-deblock tile-coded filter
/// could be enabled by [`finish_frame`]. When `false`, pass 1 does not need
/// to record superblock or transform decisions for replay.
pub(crate) fn may_need_tile_replay(
    seq: &SequenceHeader,
    preset: &PresetParams,
    context: PresetContext,
    qindex: u32,
) -> bool {
    if qindex == 0 {
        return false;
    }
    let filter = &seq.filter;
    let fast_level = preset.fast_filter_search.at(context);
    let fast_md = preset.fast_md.at(context);
    let (skip_offsets, skip_restoration) = skipped_tools(fast_level, fast_md, context.frame);
    let cdef = filter.enable_cdef && preset.cdef_strengths > 1 && fast_level < 3;
    let ccso = filter.enable_ccso && preset.ccso_candidates > 0 && !skip_offsets;
    let lr_luma = !filter.lr_pc_wiener_disabled
        || (!filter.lr_wiener_nonsep_disabled && preset.wiener_ns > 0);
    let lr_chroma = !filter.lr_uv_wiener_nonsep_disabled && preset.wiener_ns > 0;
    let lr = filter.enable_restoration && !skip_restoration && (lr_luma || lr_chroma);
    let gdf = filter.enable_gdf && preset.gdf_candidates > 0 && !skip_offsets;
    cdef || ccso || lr || gdf
}

/// The tools after CDEF that `fast_filter_search` level `level` leaves out in a
/// frame of `kind`: CCSO with GDF, and loop restoration.
fn skipped_tools(level: u8, fast_md: u8, kind: FrameKind) -> (bool, bool) {
    let restoration = level >= 3 && (fast_md >= 2 || kind == FrameKind::Leaf);
    let offsets = restoration || (level >= 2 && fast_md >= 2 && kind == FrameKind::Mid);
    (offsets, restoration)
}

/// Qindex-derived CDEF `(pri, sec)` candidate for `fast_filter_search` level 3.
fn cdef_strength_for_qindex(qindex: u32, bit_depth: splot_recon::BitDepth) -> (u8, u8) {
    let q8 = crate::rd::qindex_8bit(qindex, bit_depth);
    match q8 {
        ..80 => (1, 0),
        80..128 => (2, 0),
        128..176 => (4, 1),
        _ => (8, 2),
    }
}

/// `CdefDamping` from the frame qindex: `3` at qindex `0` up to `6` at the
/// largest qindex of `bit_depth`.
pub(crate) fn cdef_damping(qindex: u32, bit_depth: splot_recon::BitDepth) -> u8 {
    let qmax = u32::from(crate::rate_control::max_qindex(bit_depth));
    3 + (3 * qindex / qmax).min(3) as u8
}

/// The first `count` `(pri, sec)` pairs of the 64 that § 5.18.7.10 codes
/// (`pri` `0..=15`, `sec` `0`, `1`, `2` or `4`): [`CDEF_LADDER`], then the
/// others by `pri` and `sec`.
fn cdef_pairs(count: usize) -> Vec<(u8, u8)> {
    let rest = (0..16u8)
        .flat_map(|pri| [0, 1, 2, 4].map(|sec| (pri, sec)))
        .filter(|pair| !CDEF_LADDER.contains(pair));
    CDEF_LADDER.into_iter().chain(rest).take(count).collect()
}

fn cdef_sets(sets: &[CdefStrengthSet]) -> Result<CdefStrengthSets> {
    CdefStrengthSets::from_slice(sets).ok_or(Error::Unsupported {
        what: "more CDEF strength sets than a frame header codes",
    })
}

/// Exact § 5.18.7.10 header bits for one plane of a CDEF strength set:
/// `cdef_*_pri_zero` (1b) + optional `pri_strength` (4b) + `sec_strength` (2b).
const fn cdef_plane_header_bits((pri, _): (u8, u8)) -> u32 {
    if pri == 0 { 3 } else { 7 }
}

/// Exact § 5.18.7.10 header bits for one CDEF strength set `(y, uv)`.
fn cdef_set_header_bits(
    candidates: &[(u8, u8)],
    (y, uv): (usize, usize),
    has_chroma: bool,
) -> Bits {
    let y_bits = cdef_plane_header_bits(candidates[y]);
    let uv_bits = if has_chroma {
        cdef_plane_header_bits(candidates[uv])
    } else {
        0
    };
    Bits::whole(y_bits + uv_bits)
}

/// A 64x64 unit at which a leaf codes `cdef_idx`, and the units whose indices
/// its left and above neighbors take, for the `cdef_index0` context (§ 5.20.10.1).
#[derive(Clone)]
struct CdefUnit {
    unit: usize,
    neighbors: [Option<usize>; 2],
}

/// The cheapest of the `sets` strength sets for each unit of `tiles` in a grid
/// of `units`, and the total RD cost, from the SSE `sse(unit, set)` and the
/// exact `cdef_idx` rate of the CDFs, which start each tile from the rows
/// `cdfs` of [`FrameStart::cdef_index_cdfs`] and adapt in coding order.
fn cdef_indices(
    sets: usize,
    (tiles, units): (&[Vec<CdefUnit>], usize),
    (cdfs, lambda): (&[Vec<u16>], Lambda),
    sse: impl Fn(usize, usize) -> u64,
) -> Result<(u128, Vec<Option<usize>>)> {
    let mut indices = vec![None; units];
    let mut total = 0;
    for tile in tiles {
        let mut rows = if sets > 1 { cdfs.to_vec() } else { Vec::new() };
        for &CdefUnit { unit, neighbors } in tile {
            let known = neighbors.iter().flatten();
            let zeros = known.clone().filter(|&&at| indices[at] == Some(0)).count();
            let ctx = zeros + usize::from(zeros > 0 && zeros == known.count());
            let symbols = |index: usize| {
                let first = (sets > 1).then_some((ctx, usize::from(index == 0)));
                let second = (sets > 2 && index > 0).then(|| (sets + 1, index - 1));
                first.into_iter().chain(second)
            };
            let cost = |index| {
                let bits = symbols(index).map(|(row, symbol)| symbol_cost(&rows[row], symbol));
                let rate = bits.fold(Bits(0), |rate, bits| rate + bits);
                let distortion = sse(unit, index);
                RdCost { distortion, rate }.cost(lambda)
            };
            let (cost, index) =
                (0..sets)
                    .map(|index| (cost(index), index))
                    .min()
                    .ok_or(Error::Unsupported {
                        what: "a CDEF choice without strength sets",
                    })?;
            for (row, symbol) in symbols(index) {
                adapt_cdf_u16(&mut rows[row], Symbol::new(symbol as u8))
                    .map_err(coding("cdef_idx CDF"))?;
            }
            total += cost;
            indices[unit] = Some(index);
        }
    }
    Ok((total, indices))
}

#[path = "loop_filter_ccso.rs"]
pub(crate) mod ccso;
#[path = "loop_filter_gdf.rs"]
mod gdf;
mod samples;
#[path = "loop_filter_wienerns.rs"]
mod wienerns;

#[cfg(test)]
#[path = "loop_filter_tests.rs"]
mod tests;
