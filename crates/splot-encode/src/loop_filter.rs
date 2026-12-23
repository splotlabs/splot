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
    EncoderReferences, FilterRecorder, FrameStart, GdfFlags, IntraTileSyntax, LeafBlock, LrLayout,
    LrUnit, LrUnitType, Palette, RowReferences, TileEnd, TransformBlock, apply_loop_filters,
    cdef_unit_grid, merge_tiles,
};
use crate::headers::FrameFilterParams;
use splot_core::headers::frame::{
    CdefStrengthSet, CdefStrengthSets, FrameHeaderCore, FrameType, MAX_CDEF_STRENGTH_SETS,
    RESTRICTED_ORDER_HINT,
};
use splot_core::headers::sequence::{CdefOnSkipTxfm, SequenceHeader, SuperblockSize};
use splot_parallel::WorkerPool;
use splot_recon::{DecodedFrame, Plane, PlaneId, PlaneSize, PlaneSlice, ReconSample};

use crate::error::{Error, Result};
use crate::intra_frame::map_tiles;
use crate::kernels::kernels;
use crate::padded_source::PaddedSource;
use crate::preset::{CoeffLevel, FrameKind, PresetContext, PresetParams, ResolutionClass};
use crate::rd::{Bits, Lambda, RdCost, log2_q8};
use crate::tile_writer::filters::FilterSyntax;
use crate::tile_writer::{
    InterPrediction, KeyFrameTileWriter, LeafChoice, ResidualCoder, SuperblockDecision,
    TileWriterError, TransformDecision, TxType,
};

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
/// Coarse CDEF `(pri, sec)` subset probed first by `fast_filter_search`
/// levels 1 and 2; every entry appears in [`CDEF_LADDER`].
const CDEF_COARSE: [(u8, u8); 4] = [(0, 0), (2, 0), (4, 1), (8, 2)];
/// Maximum neighbor candidates evaluated in stage 2 of `fast_filter_search` level 1.
const CDEF_REFINE_NEIGHBORS: usize = 2;
/// Approximate frame-header bits of one CDEF strength set.
const CDEF_SET_HEADER_BITS: u32 = 12;

#[cfg(test)]
#[derive(Default)]
pub(super) struct TrialCounts {
    pub(super) deblock: core::sync::atomic::AtomicUsize,
    pub(super) cdef: core::sync::atomic::AtomicUsize,
    pub(super) deblock_total: core::sync::atomic::AtomicUsize,
    pub(super) cdef_total: core::sync::atomic::AtomicUsize,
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
    transforms: Vec<TransformDecision>,
    palette_maps: Vec<Vec<u8>>,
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
        if let Some(inter) = choice.inter {
            self.inter_leaves += 1;
            if matches!(inter, InterPrediction::Warp(_)) {
                self.warp_leaves += 1;
            }
        }
        #[cfg(test)]
        {
            let global = match choice.inter {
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
        }
    }

    /// Appends a superblock decision and optional qindex for replay.
    pub(crate) fn push_superblock(&mut self, entry: (SuperblockDecision, Option<u32>)) {
        self.superblocks.push(entry);
    }

    /// Writes `decision` through `writer`, which plans the superblock at
    /// `qindex`, reusing per-frame held reference planes.
    pub(crate) fn write_superblock_with_refs(
        &mut self,
        writer: &mut KeyFrameTileWriter,
        entry: DecidedSuperblock,
        coder: &mut impl ResidualCoder,
        row_refs: Option<&RowReferences<'_, u16>>,
    ) -> core::result::Result<(), TileWriterError> {
        self.record_superblock(writer, entry, coder, true, row_refs)
    }

    /// [`Self::write_superblock`] through [`KeyFrameTileWriter::commit_superblock`].
    pub(crate) fn commit_superblock(
        &mut self,
        writer: &mut KeyFrameTileWriter,
        entry: DecidedSuperblock,
        coder: &mut impl ResidualCoder,
    ) -> core::result::Result<(), TileWriterError> {
        self.record_superblock(writer, entry, coder, false, None)
    }

    fn record_superblock(
        &mut self,
        writer: &mut KeyFrameTileWriter,
        (decision, qindex, coded): DecidedSuperblock,
        coder: &mut impl ResidualCoder,
        write: bool,
        row_refs: Option<&RowReferences<'_, u16>>,
    ) -> core::result::Result<(), TileWriterError> {
        if let Some(coded) = coded {
            let mut replay = Replay::new(coded.transforms, coded.palette_maps);
            let entry = (decision, qindex, None);
            self.record_superblock(writer, entry, &mut replay, write, row_refs)?;
            return replay.finish();
        }
        if self.skip_recording && write {
            writer.write_superblock_with_refs(&decision, coder, row_refs)?;
            let warp = decision
                .tree
                .count_leaves(&|choice| matches!(choice.inter, Some(InterPrediction::Warp(_))));
            let inter = decision.tree.count_leaves(&|choice| choice.inter.is_some());
            self.warp_leaves += warp;
            self.inter_leaves += inter;
            #[cfg(test)]
            {
                self.global_leaves += decision.tree.count_leaves(&|choice| match choice.inter {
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
        };
        if write {
            writer.write_superblock_with_refs(&decision, &mut recording, row_refs)?;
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
            committed.transforms.clone(),
            committed.palette_maps.clone(),
            None,
        )?;
        self.extend(committed);
        Ok(())
    }

    /// Appends the decisions that `other` kept.
    pub(crate) fn extend(&mut self, other: Self) {
        self.superblocks.extend(other.superblocks);
        self.transforms.extend(other.transforms);
        self.palette_maps.extend(other.palette_maps);
    }

    /// Writes the kept decisions again through `writer`.
    fn replay(
        self,
        writer: &mut KeyFrameTileWriter,
        row_refs: Option<&RowReferences<'_, u16>>,
    ) -> core::result::Result<(), TileWriterError> {
        Self::write_kept(
            writer,
            &self.superblocks,
            self.transforms,
            self.palette_maps,
            row_refs,
        )
    }

    fn write_kept(
        writer: &mut KeyFrameTileWriter,
        superblocks: &[(SuperblockDecision, Option<u32>)],
        transforms: Vec<TransformDecision>,
        palette_maps: Vec<Vec<u8>>,
        row_refs: Option<&RowReferences<'_, u16>>,
    ) -> core::result::Result<(), TileWriterError> {
        let mut replay = Replay::new(transforms, palette_maps);
        for (decision, qindex) in superblocks {
            if let Some(qindex) = *qindex {
                writer.set_superblock_qindex(qindex)?;
            }
            writer.write_superblock_with_refs(decision, &mut replay, row_refs)?;
        }
        replay.finish()
    }
}

/// Forwards every transform and palette map to `coder` and keeps it for the
/// second pass.
pub(crate) struct Recording<'a, C> {
    coder: &'a mut C,
    transforms: &'a mut Vec<TransformDecision>,
    palette_maps: &'a mut Vec<Vec<u8>>,
}

impl<C: ResidualCoder> ResidualCoder for Recording<'_, C> {
    fn needs_prediction(&self) -> bool {
        self.coder.needs_prediction()
    }

    fn palette_map(
        &mut self,
        leaf: &LeafBlock,
        palette: &Palette,
    ) -> core::result::Result<&[u8], TileWriterError> {
        let map = self.coder.palette_map(leaf, palette)?.to_vec();
        self.palette_maps.push(map);
        Ok(self.palette_maps.last().map_or(&[], Vec::as_slice))
    }

    fn code_luma(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        prediction: &[u16],
        tx_types: &[TxType],
    ) -> core::result::Result<TransformDecision, TileWriterError> {
        let decision = self.coder.code_luma(syntax, tx, prediction, tx_types)?;
        self.transforms.push(decision.clone());
        Ok(decision)
    }

    fn code(
        &mut self,
        syntax: &mut IntraTileSyntax,
        tx: &TransformBlock,
        prediction: &[u16],
    ) -> core::result::Result<TransformDecision, TileWriterError> {
        let decision = self.coder.code(syntax, tx, prediction)?;
        self.transforms.push(decision.clone());
        Ok(decision)
    }

    fn code_chroma_pair(
        &mut self,
        syntax: &mut IntraTileSyntax,
        blocks: [&TransformBlock; 2],
        predictions: [&[u16]; 2],
    ) -> core::result::Result<[TransformDecision; 2], TileWriterError> {
        let decisions = self.coder.code_chroma_pair(syntax, blocks, predictions)?;
        #[cfg(test)]
        crate::mode_decision::CCTX_RECORDED
            .set(crate::mode_decision::CCTX_RECORDED.get() + usize::from(decisions[0].cctx != 0));
        self.transforms.extend(decisions.iter().cloned());
        Ok(decisions)
    }
}

/// Replays the kept transform decisions and palette maps in coding order.
struct Replay(
    std::vec::IntoIter<TransformDecision>,
    std::vec::IntoIter<Vec<u8>>,
    Vec<u8>,
);

impl Replay {
    fn new(transforms: Vec<TransformDecision>, palette_maps: Vec<Vec<u8>>) -> Self {
        Self(transforms.into_iter(), palette_maps.into_iter(), Vec::new())
    }

    /// Checks that the coding used every kept decision.
    fn finish(mut self) -> core::result::Result<(), TileWriterError> {
        if self.0.next().is_some() || self.1.next().is_some() {
            return Err(TileWriterError::Shape("replayed transform count"));
        }
        Ok(())
    }
}

impl ResidualCoder for Replay {
    fn needs_prediction(&self) -> bool {
        false
    }

    fn palette_map(
        &mut self,
        _leaf: &LeafBlock,
        _palette: &Palette,
    ) -> core::result::Result<&[u8], TileWriterError> {
        self.2 = self
            .1
            .next()
            .ok_or(TileWriterError::Shape("replayed palette map count"))?;
        Ok(&self.2)
    }

    fn code(
        &mut self,
        _syntax: &mut IntraTileSyntax,
        _tx: &TransformBlock,
        _prediction: &[u16],
    ) -> core::result::Result<TransformDecision, TileWriterError> {
        self.0
            .next()
            .ok_or(TileWriterError::Shape("replayed transform count"))
    }
}

/// One tile coded by its own writer.
pub(crate) struct CodedTile {
    bytes: Vec<u8>,
    recon: DecodedFrame<u16>,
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
                    choice.inter,
                    Some(crate::tile_writer::InterPrediction::Warp(_))
                )
            }),
            self.count_leaves(&|choice| choice.inter.is_some()),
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
/// the merged reconstruction, filter records and coded filter choices, and the
/// decisions of each tile.
struct MergedTiles {
    bytes: Vec<Vec<u8>>,
    cdfs: Vec<TileEnd>,
    recon: DecodedFrame<u16>,
    recorder: FilterRecorder,
    decisions: Vec<FrameDecisions>,
}

impl MergedTiles {
    /// `tiles` of the frame `core`, in tile order.
    fn new(core: &FrameHeaderCore, tiles: Vec<CodedTile>) -> Result<Self> {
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
        let recon = match <[_; 1]>::try_from(recons) {
            Ok([recon]) => recon,
            Err(recons) => merge_tiles(core, &recons).map_err(coding("tile merge"))?,
        };
        Ok(Self {
            bytes,
            cdfs,
            recon,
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
    pub(crate) recon: DecodedFrame<u16>,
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
    (source, refs, pool): (&PaddedSource, &EncoderReferences, Option<&WorkerPool>),
    cancel: &crate::cancel::CancelToken,
    pass: FirstPass,
) -> Result<FilteredFrame> {
    let MergedTiles {
        bytes,
        cdfs,
        recon,
        recorder,
        decisions,
        ..
    } = MergedTiles::new(&pass.core, pass.tiles)?;
    let qindex = pass
        .core
        .quantization_params
        .ok_or(Error::Unsupported {
            what: "a frame without quantization params",
        })?
        .base_q_idx;
    if qindex == 0 {
        return Ok(FilteredFrame {
            core: pass.core,
            filters: FrameFilterParams::default(),
            tiles: bytes,
            cdfs,
            recon,
            ccso_blocks: Vec::new(),
        });
    }
    let luma = recon.coded_luma_size();
    let (cdef_rows, cdef_cols) =
        cdef_unit_grid((luma.height().div_ceil(4), luma.width().div_ceil(4)));
    let context = frame_preset_context(&pass.core, refs, luma, qindex);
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
    let search = Search {
        seq,
        header,
        qindex,
        source,
        recorder: &recorder,
        recon: &recon,
        cdef_zeros: vec![Some(0); cdef_rows * cdef_cols],
        lambda: Lambda::from_qindex(qindex, recon.bit_depth())
            .map_err(coding("lambda"))?
            .with_scale_pct(u16::from(preset.lambda_pct)),
        first_pass: &pass.core,
        start: &pass.start,
        refs,
        pool,
        cancel,
        fast_level,
        fast_md,
        is_non_ref: context.frame == FrameKind::Leaf,
        #[cfg(test)]
        trial_counts,
    };
    let (params, syntax, cached_recon) = search.run(preset)?;
    cancel.check()?;
    if params == FrameFilterParams::default() {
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
    let (bytes, cdfs, recon, recorder, coded) = if !needs_tile_replay(&params) {
        let cdef_indices = if params.cdef_strengths.len() == 1 {
            if fast_md > 0 {
                recorder.single_set_cdef_indices(params.cdef_on_skip)
            } else {
                vec![Some(0); cdef_rows * cdef_cols]
            }
        } else {
            Vec::new()
        };
        (
            bytes,
            cdfs,
            recon,
            recorder,
            FilterSyntax {
                cdef_indices,
                ..FilterSyntax::default()
            },
        )
    } else {
        #[cfg(test)]
        record_trial(search.trial_counts.as_ref(), |c| &c.tile_replays);
        let writers = decisions
            .into_iter()
            .enumerate()
            .map(|(tile, decisions)| {
                let mut writer =
                    KeyFrameTileWriter::with_start(seq, &core, refs, &pass.start, tile)?;
                if let Some(ref actives) = pass.bru_tile_active {
                    writer.set_bru_tile_active(actives.get(tile).copied());
                }
                writer.set_filter_syntax(syntax.clone());
                writer.set_skip_pixel_recon(true);
                Ok((writer, decisions))
            })
            .collect::<core::result::Result<Vec<_>, TileWriterError>>()
            .map_err(coding("filter pass"))?;
        let mut ref_facts = None;
        let row_refs = refs.hold_row_references(&core, &mut ref_facts);
        let row_refs_ref = row_refs.as_ref();
        let tiles = map_tiles(pool, writers, |(mut writer, decisions)| {
            decisions
                .replay(&mut writer, row_refs_ref)
                .and_then(|()| writer.finish_replay())
                .map_err(coding("filter pass"))
        })?;
        let mut r_bytes = Vec::with_capacity(tiles.len());
        let mut r_cdfs = Vec::with_capacity(tiles.len());
        let mut coded = FilterSyntax::default();
        for (tile_bytes, tile_cdfs, (_, tile_syntax)) in tiles {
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
        (r_bytes, r_cdfs, recon, recorder, coded)
    };
    let recon = if let Some(cached) = cached_recon.filter(|_| !needs_tile_replay(&params)) {
        cached
    } else {
        let lr_on: Vec<(LrUnit, LrUnitType)> = coded.lr_on.into_iter().collect();
        apply_loop_filters(
            seq,
            &core,
            &recorder,
            &recon,
            (
                &coded.cdef_indices,
                &coded.ccso_blocks,
                Some(GdfFlags {
                    blocks: &coded.gdf_blocks,
                    refs,
                }),
            ),
            &lr_on,
        )
        .map_err(coding("loop filters"))?
    };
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
    source: &'a PaddedSource,
    recorder: &'a FilterRecorder,
    recon: &'a DecodedFrame<u16>,
    cdef_zeros: Vec<Option<usize>>,
    lambda: Lambda,
    first_pass: &'a FrameHeaderCore,
    start: &'a FrameStart,
    refs: &'a EncoderReferences,
    pool: Option<&'a WorkerPool>,
    cancel: &'a crate::cancel::CancelToken,
    fast_level: u8,
    fast_md: u8,
    is_non_ref: bool,
    #[cfg(test)]
    trial_counts: Option<std::sync::Arc<TrialCounts>>,
}

type CdefCandidateSse = (
    Vec<Vec<(u64, u64)>>,
    Option<(CdefStrengthSet, DecodedFrame<u16>)>,
);
type CdefResult = (
    u128,
    FrameFilterParams,
    Vec<Option<usize>>,
    Option<DecodedFrame<u16>>,
);

impl Search<'_> {
    fn run(
        &self,
        preset: &PresetParams,
    ) -> Result<(FrameFilterParams, FilterSyntax, Option<DecodedFrame<u16>>)> {
        let filter = self.seq.filter;
        let (mut params, mut deblocked_frame) = self.deblocking(preset)?;
        let mut syntax = FilterSyntax::default();
        let skip_post_cdef = self.fast_level >= 3 && (self.is_non_ref || self.fast_md >= 2);
        let ccso = filter.enable_ccso && preset.ccso_candidates > 0 && !skip_post_cdef;
        let cdef = filter.enable_cdef
            && preset.cdef_strengths > 0
            && !(self.fast_md > 0 && self.is_non_ref && self.fast_level >= 3);
        let will_lr = filter.enable_restoration
            && !skip_post_cdef
            && (!filter.lr_pc_wiener_disabled
                || (!filter.lr_wiener_nonsep_disabled && preset.wiener_ns > 0)
                || (!filter.lr_uv_wiener_nonsep_disabled && preset.wiener_ns > 0));
        let gdf_cap = match self.fast_level {
            0 => usize::from(preset.gdf_candidates),
            1 => usize::from(preset.gdf_candidates).min(4),
            _ if skip_post_cdef => 0,
            _ => usize::from(preset.gdf_candidates).min(2),
        };
        if self.fast_level >= 3
            && self.fast_md > 0
            && cdef
            && !ccso
            && !will_lr
            && (!filter.enable_gdf || gdf_cap == 0)
            && (self.qindex >= 64 || self.fast_md >= 2)
        {
            let (pri, sec) = cdef_strength_for_qindex(self.qindex, self.recon.bit_depth());
            let has_chroma = self.recon.plane(PlaneId::U).is_some();
            let (uv_pri, uv_sec) = if has_chroma { (pri, sec) } else { (0, 0) };
            let set = CdefStrengthSet {
                y_pri_strength: pri,
                y_sec_strength: sec,
                uv_pri_strength: uv_pri,
                uv_sec_strength: uv_sec,
            };
            params.cdef_damping = cdef_damping(self.qindex, self.recon.bit_depth());
            params.cdef_strengths = cdef_sets(&[set])?;
            params.cdef_on_skip = matches!(filter.cdef_on_skip_txfm, CdefOnSkipTxfm::AlwaysOn);
            syntax.cdef_indices = if params.cdef_on_skip {
                let (rows, cols) = self.cdef_grid();
                vec![Some(0); rows * cols]
            } else {
                self.recorder.single_set_cdef_indices(false)
            };
            let core = self.header(&params)?;
            let frame = apply_loop_filters(
                self.seq,
                &core,
                self.recorder,
                self.recon,
                (&syntax.cdef_indices, &[], None),
                &[],
            )
            .map_err(coding("loop filters"))?;
            return Ok((params, syntax, Some(frame)));
        }
        let need_deblocked = params.deblocking != [false; 4]
            && (cdef
                || ccso
                || (filter.enable_gdf && gdf_cap > 0)
                || (will_lr && preset.wiener_ns > 0));
        if deblocked_frame.is_none() && need_deblocked {
            deblocked_frame = Some(self.filtered(&params, self.recon, &[])?);
        }
        let deblocked = deblocked_frame.as_ref().unwrap_or(self.recon);
        let mut cached_cdef = None;
        let mut keep_deblocked = false;
        if cdef {
            let derived = cdef_damping(self.qindex, self.recon.bit_depth());
            let dampings = (3..=6)
                .filter(|&d| self.fast_level < 2 && preset.cdef_damping_search && d != derived);
            let skip_trials: &[bool] = match filter.cdef_on_skip_txfm {
                CdefOnSkipTxfm::Adaptive if self.fast_level < 2 && preset.cdef_on_skip => {
                    &[false, true]
                }
                CdefOnSkipTxfm::Adaptive | CdefOnSkipTxfm::Disabled => &[false],
                CdefOnSkipTxfm::AlwaysOn => &[true],
            };
            let mut best = self.cdef(preset, deblocked, skip_trials[0], derived)?;
            for damping in core::iter::once(derived).chain(dampings) {
                for &on_skip in skip_trials {
                    if (damping, on_skip) != (derived, skip_trials[0]) {
                        let trial = self.cdef(preset, deblocked, on_skip, damping)?;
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
            if params.cdef_strengths.is_empty() {
                keep_deblocked = true;
            } else {
                cached_cdef = cdef_frame;
            }
        }
        if ccso {
            (params.ccso, syntax.ccso_blocks) =
                self.ccso(&params, &syntax, deblocked, preset, &mut cached_cdef)?;
            if params.ccso.iter().any(|p| p.ccso_planes) {
                keep_deblocked = false;
                cached_cdef = None;
            } else if !params.cdef_strengths.is_empty() {
                keep_deblocked = false;
            }
        }
        let ccso_active = params.ccso.iter().any(|p| p.ccso_planes);
        let mut lr_modified = false;
        if filter.enable_restoration && !skip_post_cdef {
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
            let unit_sizes = if self.fast_level >= 2 {
                1
            } else {
                preset.lr_unit_sizes
            };
            let (chosen, lr_on) = if preset.wiener_ns > 0 {
                let cdef_applied = !params.cdef_strengths.is_empty();
                let pre_cdef = (cdef_applied || ccso_active).then_some(deblocked);
                if cached_cdef.is_none() && (cdef_applied || ccso_active) {
                    let off_core = self.header(&params)?;
                    cached_cdef = Some(
                        apply_loop_filters(
                            self.seq,
                            &off_core,
                            self.recorder,
                            self.recon,
                            (&syntax.cdef_indices, &syntax.ccso_blocks, None),
                            &[],
                        )
                        .map_err(coding("loop filters"))?,
                    );
                }
                let off = cached_cdef.as_ref().unwrap_or(deblocked);
                let mut pc_classes = None;
                let mut best = self.restoration_luma_rd(
                    &candidate(unit),
                    (preset, pre_cdef, off),
                    &mut pc_classes,
                )?;
                for size in (1..unit_sizes).map(|k| unit << k).filter(|&s| s <= 512) {
                    if wienerns::units_fit_tiles(self.first_pass, size) {
                        let trial = self.restoration_luma_rd(
                            &candidate(size),
                            (preset, pre_cdef, off),
                            &mut pc_classes,
                        )?;
                        if trial.cost < best.cost {
                            best = trial;
                        }
                    }
                }
                let best = self.restoration_chroma_rd(best, (preset, pre_cdef, off), unit)?;
                (best.params, best.lr_on)
            } else if filter.lr_pc_wiener_disabled {
                (candidate(unit), BTreeMap::new())
            } else {
                (
                    candidate(unit),
                    self.restoration(&candidate(unit), &syntax)?,
                )
            };
            if !lr_on.is_empty() {
                lr_modified = true;
                params = chosen;
                syntax.lr_on = lr_on;
            }
        }
        let gdf_cap = match self.fast_level {
            0 => usize::from(preset.gdf_candidates),
            1 => usize::from(preset.gdf_candidates).min(4),
            _ if skip_post_cdef => 0,
            _ => usize::from(preset.gdf_candidates).min(2),
        };
        let cdef_ccso_ref = cached_cdef
            .as_ref()
            .or_else(|| (params.cdef_strengths.is_empty() && !ccso_active).then_some(deblocked));
        if filter.enable_gdf
            && gdf_cap > 0
            && let Some((gdf, blocks)) =
                self.gdf(&params, &syntax, gdf_cap, deblocked, cdef_ccso_ref)?
        {
            keep_deblocked = false;
            cached_cdef = None;
            params.gdf = Some(gdf);
            syntax.gdf_blocks = blocks;
        }
        if lr_modified {
            keep_deblocked = false;
            cached_cdef = None;
        }
        let cached_recon = if keep_deblocked {
            deblocked_frame
        } else {
            cached_cdef
        };
        Ok((params, syntax, cached_recon))
    }

    fn header(&self, params: &FrameFilterParams) -> Result<FrameHeaderCore> {
        (self.header)(params)
    }

    /// `frame` filtered with `params`, every `cdef_idx` `0`, and `lr_on` units on.
    fn filtered(
        &self,
        params: &FrameFilterParams,
        frame: &DecodedFrame<u16>,
        lr_on: &[(LrUnit, LrUnitType)],
    ) -> Result<DecodedFrame<u16>> {
        self.cancel.check()?;
        let core = self.header(params)?;
        apply_loop_filters(
            self.seq,
            &core,
            self.recorder,
            frame,
            (&self.cdef_zeros, &[], None),
            lr_on,
        )
        .map_err(coding("loop filters"))
    }

    fn cdef_grid(&self) -> (usize, usize) {
        let luma = self.recon.coded_luma_size();
        cdef_unit_grid((luma.height().div_ceil(4), luma.width().div_ceil(4)))
    }

    /// Evaluates each deblocking trial on `self.recon` in parallel when a
    /// worker pool is present, preserving trial order.
    fn trial_sse(&self, trials: Vec<FrameFilterParams>, luma_only: bool) -> Result<Vec<[u64; 3]>> {
        map_tiles(self.pool, trials, |params| {
            #[cfg(test)]
            {
                record_worker_trial(self.trial_counts.as_ref(), |c| &c.deblock);
                record_trial(self.trial_counts.as_ref(), |c| &c.deblock_total);
            }
            let frame = self.filtered(&params, self.recon, &[])?;
            Ok(if luma_only {
                [self.sse(&frame, 0, (0, 0, usize::MAX, usize::MAX)), 0, 0]
            } else {
                frame_sse(self.source.views(), &frame)?
            })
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
    fn deblocking(
        &self,
        preset: &PresetParams,
    ) -> Result<(FrameFilterParams, Option<DecodedFrame<u16>>)> {
        let chroma = self.recon.plane(PlaneId::U).is_some();
        let on = FrameFilterParams {
            deblocking: [true, true, chroma, chroma],
            ..FrameFilterParams::default()
        };
        let sub_pu =
            self.seq.inter.enable_df_sub_pu && self.first_pass.frame_type == Some(FrameType::Inter);
        if self.fast_level >= 3 && self.fast_md >= 2 && self.is_non_ref {
            return Ok((FrameFilterParams::default(), None));
        }
        if preset.loop_filter_search == 0 || self.fast_level >= 3 {
            return Ok((
                FrameFilterParams {
                    deblocking_sub_pu: sub_pu,
                    ..on
                },
                None,
            ));
        }
        let bits = u32::from(self.seq.filter.df_par_bits_minus_2) + 2;
        let levels = [0, 3, 5, usize::MAX][usize::from(preset.loop_filter_search).min(3)];
        let ladder: Vec<i32> = deblock_ladder(bits).take(levels).collect();
        let off = frame_sse(self.source.views(), self.recon)?;
        let mut best: [(u64, Option<i32>); 3] = core::array::from_fn(|plane| (off[plane], None));
        let trials: Vec<FrameFilterParams> = ladder
            .iter()
            .map(|&delta| FrameFilterParams {
                deblocking_delta_q: on.deblocking.map(|on| if on { delta } else { 0 }),
                ..on
            })
            .collect();
        for (&delta, sse) in ladder.iter().zip(self.trial_sse(trials, false)?) {
            for (best, sse) in best.iter_mut().zip(sse) {
                if sse < best.0 {
                    *best = (sse, Some(delta));
                }
            }
        }
        let [luma, u, v] = best.map(|(_, delta)| delta);
        let chroma = |delta: Option<i32>| luma.and(delta);
        let mut planes = [luma, luma, chroma(u), chroma(v)];
        let params_of = |planes: [Option<i32>; 4]| FrameFilterParams {
            deblocking: planes.map(|delta| delta.is_some()),
            deblocking_delta_q: planes.map(|delta| delta.unwrap_or(0)),
            ..FrameFilterParams::default()
        };
        if preset.deblock_luma_split && luma.is_some() {
            let mut luma_sse = best[0].0;
            for direction in 0..2 {
                let candidates: Vec<[Option<i32>; 4]> = core::iter::once(None)
                    .chain(ladder.iter().copied().map(Some))
                    .filter_map(|delta| {
                        let mut trial = planes;
                        trial[direction] = delta;
                        (trial != planes && trial[..2] != [None, None]).then_some(trial)
                    })
                    .collect();
                let trials: Vec<FrameFilterParams> =
                    candidates.iter().map(|&trial| params_of(trial)).collect();
                for (trial, sse) in candidates.into_iter().zip(self.trial_sse(trials, true)?) {
                    if sse[0] < luma_sse {
                        (luma_sse, planes) = (sse[0], trial);
                    }
                }
            }
            best[0].0 = luma_sse;
        }
        let mut params = params_of(planes);
        let mut cached = None;
        if sub_pu && params.deblocking != [false; 4] {
            let on = FrameFilterParams {
                deblocking_sub_pu: true,
                ..params
            };
            let frame = self.filtered(&on, self.recon, &[])?;
            let sse: u64 = frame_sse(self.source.views(), &frame)?.iter().sum();
            params.deblocking_sub_pu = sse <= best.iter().map(|&(sse, _)| sse).sum();
            if params.deblocking_sub_pu {
                cached = Some(frame);
            }
        }
        Ok((params, cached))
    }

    /// Evaluates each CDEF `(pri, sec)` candidate on `deblocked` and returns
    /// per-unit `(luma, chroma)` SSE. With `reuse_zero`, `(0, 0)` measures
    /// `deblocked` directly without running `apply_loop_filters`.
    #[inline(never)]
    fn cdef_candidate_sse(
        &self,
        candidates: Vec<(u8, u8)>,
        deblocked: &DecodedFrame<u16>,
        cdef_indices: &[Option<usize>],
        (on_skip, damping, has_chroma, reuse_zero, keep_frame): (bool, u8, bool, bool, bool),
    ) -> Result<CdefCandidateSse> {
        let (rows, cols) = self.cdef_grid();
        let units = rows * cols;
        let sample_sse = |frame: &DecodedFrame<u16>| -> Vec<(u64, u64)> {
            if self.fast_md > 0 && self.fast_level >= 3 {
                (0..units)
                    .filter(|unit| ((unit / cols) + (unit % cols)).is_multiple_of(8))
                    .map(|unit| {
                        (
                            self.sse(frame, 0, ((unit % cols) * 64, (unit / cols) * 64, 64, 64)),
                            0,
                        )
                    })
                    .collect()
            } else {
                (0..units)
                    .map(|unit| self.cdef_unit_sse(frame, unit / cols, unit % cols))
                    .collect()
            }
        };
        let uv_strengths = |(pri, sec)| if has_chroma { (pri, sec) } else { (0, 0) };
        let keep_single = keep_frame && candidates.len() <= 2;
        let mut results = map_tiles(self.pool, candidates, |(pri, sec)| {
            if reuse_zero && pri == 0 && sec == 0 {
                return Ok((sample_sse(deblocked), None));
            }
            #[cfg(test)]
            {
                record_worker_trial(self.trial_counts.as_ref(), |c| &c.cdef);
                record_trial(self.trial_counts.as_ref(), |c| &c.cdef_total);
            }
            let (uv_pri, uv_sec) = uv_strengths((pri, sec));
            let set = CdefStrengthSet {
                y_pri_strength: pri,
                y_sec_strength: sec,
                uv_pri_strength: uv_pri,
                uv_sec_strength: uv_sec,
            };
            let params = FrameFilterParams {
                cdef_damping: damping,
                cdef_strengths: cdef_sets(&[set])?,
                cdef_on_skip: on_skip,
                ..FrameFilterParams::default()
            };
            let core = self.header(&params)?;
            let frame = apply_loop_filters(
                self.seq,
                &core,
                self.recorder,
                deblocked,
                (cdef_indices, &[], None),
                &[],
            )
            .map_err(coding("loop filters"))?;
            let sse = sample_sse(&frame);
            Ok((
                sse,
                (keep_single && (pri, sec) != (0, 0)).then_some((set, frame)),
            ))
        })?;
        let mut kept = None;
        let mut sse = Vec::with_capacity(results.len());
        for (unit_sse, frame) in results.drain(..) {
            sse.push(unit_sse);
            if frame.is_some() {
                kept = frame;
            }
        }
        Ok((sse, kept))
    }

    /// Selects up to `CDEF_REFINE_NEIGHBORS` closest unprobed pairs from
    /// `cdef_pairs(count)` around the lowest-SSE coarse candidate.
    #[cold]
    #[inline(never)]
    fn cdef_refine_neighbors(
        candidates: &[(u8, u8)],
        sse: &[Vec<(u64, u64)>],
        count: usize,
    ) -> Vec<(u8, u8)> {
        let best_coarse = (0..candidates.len())
            .min_by_key(|&i| sse[i].iter().map(|&(y, uv)| y + uv).sum::<u64>())
            .unwrap_or(0);
        let (best_pri, best_sec) = candidates[best_coarse];
        let pool = cdef_pairs(count);
        let mut refine = Vec::with_capacity(CDEF_REFINE_NEIGHBORS);
        for _ in 0..CDEF_REFINE_NEIGHBORS {
            let next = pool
                .iter()
                .copied()
                .enumerate()
                .filter(|(_, pair)| !candidates.contains(pair) && !refine.contains(pair))
                .min_by_key(|&(idx, (pri, sec))| {
                    (pri.abs_diff(best_pri) + sec.abs_diff(best_sec), idx)
                })
                .map(|(_, pair)| pair);
            if let Some(pair) = next {
                refine.push(pair);
            }
        }
        refine
    }

    /// The CDEF strength sets and per-unit indices at `damping` that minimize
    /// SSE plus the approximate index rate on the deblocked frame, with CDEF
    /// on skipped transform blocks when `on_skip`, and their RD cost.
    #[inline(never)]
    fn cdef(
        &self,
        preset: &PresetParams,
        deblocked: &DecodedFrame<u16>,
        on_skip: bool,
        damping: u8,
    ) -> Result<CdefResult> {
        let count = match preset.cdef_pairs {
            0 => [8, 12, 16][usize::from(preset.loop_filter_search).min(2)],
            pairs => usize::from(pairs),
        };
        let (rows, cols) = self.cdef_grid();
        let units = rows * cols;
        let has_chroma = deblocked.plane(PlaneId::U).is_some();
        let uv_strengths = |(pri, sec)| if has_chroma { (pri, sec) } else { (0, 0) };
        let preset_max = MAX_CDEF_STRENGTH_SETS.min(usize::from(preset.cdef_strengths));
        let (mut candidates, tie_chroma, max_sets, do_refine) = match self.fast_level {
            0 => (cdef_pairs(count), false, preset_max, false),
            1 if count <= CDEF_COARSE.len() => (cdef_pairs(count), false, preset_max.min(4), false),
            1 => (CDEF_COARSE.to_vec(), false, preset_max.min(4), true),
            2 if count < CDEF_COARSE.len() => (cdef_pairs(count), true, preset_max.min(2), false),
            2 => (CDEF_COARSE.to_vec(), true, preset_max.min(2), false),
            _ => (
                vec![
                    (0, 0),
                    cdef_strength_for_qindex(self.qindex, self.recon.bit_depth()),
                ],
                true,
                1,
                false,
            ),
        };
        let reuse_zero = self.fast_level > 0;
        let single_indices = (self.fast_md > 0 && max_sets == 1 && !on_skip && !do_refine)
            .then(|| self.recorder.single_set_cdef_indices(false));
        let cdef_indices = single_indices.as_deref().unwrap_or(&self.cdef_zeros);
        let (mut sse, kept_frame) = self.cdef_candidate_sse(
            candidates.clone(),
            deblocked,
            cdef_indices,
            (
                on_skip,
                damping,
                has_chroma,
                reuse_zero,
                max_sets == 1 && !do_refine,
            ),
        )?;
        if do_refine {
            let refine = Self::cdef_refine_neighbors(&candidates, &sse, count);
            if !refine.is_empty() {
                let (refine_sse, _) = self.cdef_candidate_sse(
                    refine.clone(),
                    deblocked,
                    &self.cdef_zeros,
                    (on_skip, damping, has_chroma, true, false),
                )?;
                candidates.extend(refine);
                sse.extend(refine_sse);
            }
        }
        self.cancel.check()?;
        let pairs: Vec<(usize, usize)> = if tie_chroma {
            (0..candidates.len())
                .map(|i| (i, if has_chroma { i } else { 0 }))
                .collect()
        } else {
            let chroma = if has_chroma { candidates.len() } else { 1 };
            (0..candidates.len())
                .flat_map(|y| (0..chroma).map(move |uv| (y, uv)))
                .collect()
        };
        let eval_units = sse.first().map_or(units, Vec::len);
        let cost = |unit: usize, (y, uv): (usize, usize)| sse[y][unit].0 + sse[uv][unit].1;
        let mut sets: Vec<(usize, usize)> = Vec::new();
        let mut unit_best = vec![u64::MAX; eval_units];
        let mut best_total = u128::MAX;
        while sets.len() < max_sets {
            let rate = cdef_rate(sets.len() + 1, eval_units);
            let pick = if sets.is_empty() && !tie_chroma {
                let best_y = (0..candidates.len())
                    .map(|y| (sse[y].iter().map(|&(y_sse, _)| y_sse).sum::<u64>(), y))
                    .min_by_key(|&(sum, _)| sum);
                let chroma_n = if has_chroma { candidates.len() } else { 1 };
                let best_uv = (0..chroma_n)
                    .map(|uv| (sse[uv].iter().map(|&(_, uv_sse)| uv_sse).sum::<u64>(), uv))
                    .min_by_key(|&(sum, _)| sum);
                best_y.zip(best_uv).map(|((dy, y), (duv, uv))| {
                    (
                        RdCost {
                            distortion: dy + duv,
                            rate,
                        }
                        .cost(self.lambda),
                        (y, uv),
                    )
                })
            } else {
                pairs
                    .iter()
                    .filter(|pair| !sets.contains(pair))
                    .map(|&pair| {
                        let distortion: u64 = unit_best
                            .iter()
                            .enumerate()
                            .map(|(unit, &cur)| cur.min(cost(unit, pair)))
                            .sum();
                        (RdCost { distortion, rate }.cost(self.lambda), pair)
                    })
                    .min_by_key(|&(value, _)| value)
            };
            match pick {
                Some((value, pair)) if value < best_total => {
                    best_total = value;
                    sets.push(pair);
                    for (unit, best) in unit_best.iter_mut().enumerate() {
                        *best = (*best).min(cost(unit, pair));
                    }
                }
                _ => break,
            }
        }
        if sets.iter().all(|&(y, uv)| y == 0 && uv == 0) {
            return Ok((best_total, FrameFilterParams::default(), Vec::new(), None));
        }
        let indices = if let Some(indices) = single_indices {
            indices
        } else if sets.len() == 1 {
            vec![Some(0); units]
        } else {
            assert_eq!(eval_units, units);
            (0..units)
                .map(|unit| {
                    let best = sets
                        .iter()
                        .enumerate()
                        .min_by_key(|&(_, &set)| cost(unit, set));
                    Some(best.map_or(0, |(index, _)| index))
                })
                .collect()
        };
        let strengths: Vec<CdefStrengthSet> = sets
            .iter()
            .map(|&(y, uv)| {
                let (uv_pri_strength, uv_sec_strength) = uv_strengths(candidates[uv]);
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
        Ok((best_total, choice, indices, matching_kept))
    }

    /// `(luma, chroma)` SSE of one 64x64 CDEF unit.
    fn cdef_unit_sse(&self, frame: &DecodedFrame<u16>, row: usize, col: usize) -> (u64, u64) {
        let luma = self.sse(frame, 0, (col * 64, row * 64, 64, 64));
        let format = frame.info().pixel_format();
        let (w, h) = (64 >> format.subsampling_x(), 64 >> format.subsampling_y());
        let chroma = (1..3)
            .map(|plane| self.sse(frame, plane, (col * w, row * h, w, h)))
            .sum();
        (luma, chroma)
    }

    /// The CCSO choice on top of the CDEF choice of `params` and `syntax`.
    /// Reuses `cached_cdef` when present, or caches the CDEF output inside
    /// `cached_cdef` when CDEF is active.
    #[inline(never)]
    fn ccso(
        &self,
        params: &FrameFilterParams,
        syntax: &FilterSyntax,
        deblocked: &DecodedFrame<u16>,
        preset: &PresetParams,
        cached_cdef: &mut Option<DecodedFrame<u16>>,
    ) -> Result<ccso::CcsoChoice> {
        let cdef = FrameFilterParams {
            cdef_damping: params.cdef_damping,
            cdef_strengths: params.cdef_strengths,
            cdef_on_skip: params.cdef_on_skip,
            ..FrameFilterParams::default()
        };
        if cached_cdef.is_none() && !cdef.cdef_strengths.is_empty() {
            let core = self.header(&cdef)?;
            *cached_cdef = Some(
                apply_loop_filters(
                    self.seq,
                    &core,
                    self.recorder,
                    deblocked,
                    (&syntax.cdef_indices, &[], None),
                    &[],
                )
                .map_err(coding("loop filters"))?,
            );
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
                deblocked,
                filtered: cached_cdef.as_ref().unwrap_or(deblocked),
                source: self.source,
                lambda: self.lambda,
                pool: self.pool,
                reuse: (!fast_ccso && preset.ccso_reuse > 0).then_some(self.refs),
                reuse_blocks: !fast_ccso && preset.ccso_reuse > 1,
                fast: fast_ccso,
                #[cfg(test)]
                trial_counts: self.trial_counts.as_ref(),
            },
            usize::from(preset.ccso_candidates),
            preset.ccso_bo_band_log2,
        )
    }

    /// The luma PC-Wiener units that lower the SSE of `params` (whose loop
    /// restoration is on) with the CDEF and CCSO choices of `syntax`.
    #[inline(never)]
    fn restoration(
        &self,
        params: &FrameFilterParams,
        syntax: &FilterSyntax,
    ) -> Result<BTreeMap<LrUnit, LrUnitType>> {
        let core = self.header(params)?;
        let layouts = LrLayout::tiles(self.seq, &core).map_err(coding("restoration layout"))?;
        let mut tile_units = Vec::new();
        for layout in &layouts {
            for unit in layout.all_units().map_err(coding("restoration layout"))? {
                tile_units.push((layout, unit));
            }
        }
        let units: Vec<_> = tile_units
            .iter()
            .map(|&(_, unit)| (unit, LrUnitType::PcWiener))
            .collect();
        let run = |lr_on: &[(LrUnit, LrUnitType)]| {
            apply_loop_filters(
                self.seq,
                &core,
                self.recorder,
                self.recon,
                (&syntax.cdef_indices, &syntax.ccso_blocks, None),
                lr_on,
            )
            .map_err(coding("loop filters"))
        };
        let off = run(&[])?;
        let on = run(&units)?;
        let mut chosen = BTreeMap::new();
        for (layout, unit) in tile_units {
            let (mut sse_on, mut sse_off) = (0, 0);
            for block in layout
                .unit_sources(unit, on.info())
                .map_err(coding("restoration unit"))?
            {
                let rect = block.rect;
                let rect = (rect.x(), rect.y(), rect.width(), rect.height());
                sse_on += self.sse(&on, unit.plane, rect);
                sse_off += self.sse(&off, unit.plane, rect);
            }
            if sse_on < sse_off {
                chosen.insert(unit, LrUnitType::PcWiener);
            }
        }
        Ok(chosen)
    }

    /// SSE of plane `plane` over the visible part of `(left, top, width, height)`.
    fn sse(
        &self,
        frame: &DecodedFrame<u16>,
        plane: usize,
        rect: (usize, usize, usize, usize),
    ) -> u64 {
        let id = [PlaneId::Y, PlaneId::U, PlaneId::V][plane];
        match (self.source.views()[plane], frame.plane(id)) {
            (Some(source), Some(plane)) => plane_sse(source, plane, rect),
            _ => 0,
        }
    }
}

/// SSE of each visible plane of `frame` against `source`, which must have the
/// same planes and sizes.
pub(crate) fn frame_sse<S: ReconSample, T: ReconSample>(
    source: [Option<PlaneSlice<'_, S>>; 3],
    frame: &DecodedFrame<T>,
) -> Result<[u64; 3]> {
    let mut sse = [0; 3];
    let planes = [PlaneId::Y, PlaneId::U, PlaneId::V].map(|id| frame.plane(id));
    for (sse, pair) in sse.iter_mut().zip(source.into_iter().zip(planes)) {
        match pair {
            (Some(source), Some(plane)) if source.visible_size() == plane.visible_size() => {
                *sse = plane_sse(source, plane, (0, 0, usize::MAX, usize::MAX));
            }
            (None, None) => {}
            _ => return Err(Error::ReconSizeMismatch),
        }
    }
    Ok(sse)
}

/// SSE of `plane` against `source` over the visible part of
/// `(left, top, width, height)`.
fn plane_sse<S: ReconSample, T: ReconSample>(
    source: PlaneSlice<'_, S>,
    plane: &Plane<T>,
    (left, top, width, height): (usize, usize, usize, usize),
) -> u64 {
    let right = left.saturating_add(width).min(source.width());
    let bottom = top.saturating_add(height).min(source.height());
    let stride = plane.stride_samples();
    let kernels = kernels();
    (top..bottom)
        .map(|row| {
            let coded = plane
                .samples()
                .get(row * stride + left..row * stride + right);
            let original = source.row(row).get(left..right);
            kernels.sse_row(coded.unwrap_or(&[]), original.unwrap_or(&[]))
        })
        .sum()
}

/// `DfDeltaQ` values of `f(bits)` (§ 5.18.5.2) in the order the search tries
/// them: `0`, then by |offset|, the positive one first.
fn deblock_ladder(bits: u32) -> impl Iterator<Item = i32> {
    let half = 1i32 << (bits - 1);
    core::iter::once(0)
        .chain((1..=half).flat_map(|k| [k, -k]))
        .filter(move |delta| (-half..half).contains(delta))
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
    let skip_post_cdef = fast_level >= 3 && (context.frame == FrameKind::Leaf || fast_md >= 2);
    let cdef = filter.enable_cdef
        && preset.cdef_strengths > 1
        && fast_level < 3
        && !(fast_md > 0 && skip_post_cdef);
    let ccso = filter.enable_ccso && preset.ccso_candidates > 0 && !skip_post_cdef;
    let lr_luma = !filter.lr_pc_wiener_disabled
        || (!filter.lr_wiener_nonsep_disabled && preset.wiener_ns > 0);
    let lr_chroma = !filter.lr_uv_wiener_nonsep_disabled && preset.wiener_ns > 0;
    let lr = filter.enable_restoration && !skip_post_cdef && (lr_luma || lr_chroma);
    let gdf = filter.enable_gdf && preset.gdf_candidates > 0 && !skip_post_cdef;
    cdef || ccso || lr || gdf
}

/// Qindex-derived CDEF `(pri, sec)` candidate for `fast_filter_search` level 3.
fn cdef_strength_for_qindex(qindex: u32, bit_depth: splot_recon::BitDepth) -> (u8, u8) {
    let q8 = qindex.saturating_sub(24 * u32::from(bit_depth.bits().saturating_sub(8)));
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

/// Approximate bits of `sets` strength sets: header bits plus the `cdef_idx`
/// symbols of every unit.
fn cdef_rate(sets: usize, units: usize) -> Bits {
    let per_unit = match sets {
        0 | 1 => 0,
        n => Bits::whole(1).0 + u64::from(log2_q8(n as u32 - 1)),
    };
    Bits(Bits::whole(CDEF_SET_HEADER_BITS).0 * sets as u64 + per_unit * units as u64)
}

#[path = "loop_filter_ccso.rs"]
pub(crate) mod ccso;
#[path = "loop_filter_gdf.rs"]
mod gdf;
#[path = "loop_filter_wienerns.rs"]
mod wienerns;

#[cfg(test)]
#[path = "loop_filter_tests.rs"]
mod tests;
