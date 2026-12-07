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
    LrUnit, LrUnitType, Palette, TileEnd, TransformBlock, apply_loop_filters, cdef_unit_grid,
    merge_tiles,
};
use crate::headers::FrameFilterParams;
use splot_core::headers::frame::{
    CdefStrengthSet, CdefStrengthSets, FrameHeaderCore, MAX_CDEF_STRENGTH_SETS,
    RESTRICTED_ORDER_HINT,
};
use splot_core::headers::sequence::{CdefOnSkipTxfm, SequenceHeader, SuperblockSize};
use splot_parallel::WorkerPool;
use splot_recon::{DecodedFrame, PlaneId};

use crate::error::{Error, Result};
use crate::frame::SourceFrame;
use crate::intra_frame::map_tiles;
use crate::kernels::kernels;
use crate::preset::{CoeffLevel, FrameKind, PresetContext, PresetParams, ResolutionClass};
use crate::rd::{Bits, Lambda, RdCost, log2_q8};
use crate::tile_writer::filters::FilterSyntax;
use crate::tile_writer::{
    KeyFrameTileWriter, ResidualCoder, SuperblockDecision, TileWriterError, TransformDecision,
    TxType,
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

/// The coding decisions of one tile, kept for the second pass.
#[derive(Default)]
pub(crate) struct FrameDecisions {
    /// Each superblock's decision and its target qindex.
    superblocks: Vec<(SuperblockDecision, Option<u32>)>,
    transforms: Vec<TransformDecision>,
    palette_maps: Vec<Vec<u8>>,
}

impl FrameDecisions {
    /// Writes `decision` through `writer`, which plans the superblock at
    /// `qindex`, and keeps both with the transform decisions `coder` makes.
    pub(crate) fn write_superblock(
        &mut self,
        writer: &mut KeyFrameTileWriter,
        entry: (SuperblockDecision, Option<u32>),
        coder: &mut impl ResidualCoder,
    ) -> core::result::Result<(), TileWriterError> {
        self.record_superblock(writer, entry, coder, true)
    }

    /// [`Self::write_superblock`] through [`KeyFrameTileWriter::commit_superblock`].
    pub(crate) fn commit_superblock(
        &mut self,
        writer: &mut KeyFrameTileWriter,
        entry: (SuperblockDecision, Option<u32>),
        coder: &mut impl ResidualCoder,
    ) -> core::result::Result<(), TileWriterError> {
        self.record_superblock(writer, entry, coder, false)
    }

    fn record_superblock(
        &mut self,
        writer: &mut KeyFrameTileWriter,
        (decision, qindex): (SuperblockDecision, Option<u32>),
        coder: &mut impl ResidualCoder,
        write: bool,
    ) -> core::result::Result<(), TileWriterError> {
        let mut recording = Recording {
            coder,
            transforms: &mut self.transforms,
            palette_maps: &mut self.palette_maps,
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
            committed.transforms.clone(),
            committed.palette_maps.clone(),
        )?;
        self.superblocks.extend(committed.superblocks);
        self.transforms.extend(committed.transforms);
        self.palette_maps.extend(committed.palette_maps);
        Ok(())
    }

    /// Writes the kept decisions again through `writer`.
    fn replay(self, writer: &mut KeyFrameTileWriter) -> core::result::Result<(), TileWriterError> {
        Self::write_kept(
            writer,
            &self.superblocks,
            self.transforms,
            self.palette_maps,
        )
    }

    fn write_kept(
        writer: &mut KeyFrameTileWriter,
        superblocks: &[(SuperblockDecision, Option<u32>)],
        transforms: Vec<TransformDecision>,
        palette_maps: Vec<Vec<u8>>,
    ) -> core::result::Result<(), TileWriterError> {
        let mut replay = Replay(transforms.into_iter(), palette_maps.into_iter(), Vec::new());
        for (decision, qindex) in superblocks {
            if let Some(qindex) = *qindex {
                writer.set_superblock_qindex(qindex)?;
            }
            writer.write_superblock(decision, &mut replay)?;
        }
        if replay.0.next().is_some() || replay.1.next().is_some() {
            return Err(TileWriterError::Shape("replayed transform count"));
        }
        Ok(())
    }
}

/// Forwards every transform and palette map to `coder` and keeps it for the
/// second pass.
struct Recording<'a, C> {
    coder: &'a mut C,
    transforms: &'a mut Vec<TransformDecision>,
    palette_maps: &'a mut Vec<Vec<u8>>,
}

impl<C: ResidualCoder> ResidualCoder for Recording<'_, C> {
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

impl ResidualCoder for Replay {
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
    syntax: FilterSyntax,
    decisions: FrameDecisions,
}

impl CodedTile {
    /// The finished `writer` and the `decisions` it wrote.
    pub(crate) fn finish(
        writer: KeyFrameTileWriter,
        decisions: FrameDecisions,
    ) -> core::result::Result<Self, TileWriterError> {
        let (bytes, recon, cdfs, (recorder, syntax)) = writer.finish_with_filters()?;
        Ok(Self {
            bytes,
            recon,
            cdfs,
            recorder,
            syntax,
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
}

/// The tiles of a frame put together: the bytes and final CDFs of each tile,
/// the merged reconstruction, filter records and coded filter choices, and the
/// decisions of each tile.
struct MergedTiles {
    bytes: Vec<Vec<u8>>,
    cdfs: Vec<TileEnd>,
    recon: DecodedFrame<u16>,
    recorder: FilterRecorder,
    syntax: FilterSyntax,
    decisions: Vec<FrameDecisions>,
}

impl MergedTiles {
    /// `tiles` of the frame `core`, in tile order.
    fn new(core: &FrameHeaderCore, tiles: Vec<CodedTile>) -> Result<Self> {
        let mut bytes = Vec::with_capacity(tiles.len());
        let mut cdfs = Vec::with_capacity(tiles.len());
        let mut recons = Vec::with_capacity(tiles.len());
        let mut recorder: Option<FilterRecorder> = None;
        let mut syntax = FilterSyntax::default();
        let mut decisions = Vec::with_capacity(tiles.len());
        for tile in tiles {
            bytes.push(tile.bytes);
            cdfs.push(tile.cdfs);
            recons.push(tile.recon);
            match recorder.as_mut() {
                Some(recorder) => recorder.append(tile.recorder),
                None => recorder = Some(tile.recorder),
            }
            if syntax.cdef_indices.is_empty() {
                syntax.cdef_indices = tile.syntax.cdef_indices;
            } else {
                for (index, coded) in syntax.cdef_indices.iter_mut().zip(tile.syntax.cdef_indices) {
                    *index = index.or(coded);
                }
            }
            syntax.lr_on.extend(tile.syntax.lr_on);
            if syntax.ccso_blocks.is_empty() {
                syntax.ccso_blocks = tile.syntax.ccso_blocks;
            }
            if syntax.gdf_blocks.is_empty() {
                syntax.gdf_blocks = tile.syntax.gdf_blocks;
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
            syntax,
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
    (source, refs, pool): (&SourceFrame, &EncoderReferences, Option<&WorkerPool>),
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
    let context = frame_preset_context(&pass.core, source, qindex);
    let fast_level = preset.fast_filter_search.at(context);
    #[cfg(test)]
    let trial_counts = ACTIVE_TRIAL_COUNTS.with(|slot| slot.borrow().clone());
    #[cfg(test)]
    if let Some(counts) = trial_counts.as_ref()
        && let Ok(mut contexts) = counts.frame_contexts.lock()
    {
        contexts.push(context);
    }
    let search = Search {
        seq,
        header,
        qindex,
        source,
        recorder: &recorder,
        recon: &recon,
        cdef_zeros: vec![Some(0); cdef_rows * cdef_cols],
        lambda: Lambda::from_qindex(qindex, recon.bit_depth()).map_err(coding("lambda"))?,
        first_pass: &pass.core,
        start: &pass.start,
        refs,
        pool,
        cancel,
        fast_level,
        is_non_ref: context.frame == FrameKind::Leaf,
        #[cfg(test)]
        trial_counts,
    };
    let (params, syntax) = search.run(preset)?;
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
    if !needs_tile_replay(&params) {
        let recon = apply_loop_filters(seq, &core, &recorder, &recon, (&[], &[], None), &[])
            .map_err(coding("loop filters"))?;
        return Ok(FilteredFrame {
            core,
            filters: params,
            tiles: bytes,
            cdfs,
            recon,
            ccso_blocks: Vec::new(),
        });
    }
    #[cfg(test)]
    record_trial(search.trial_counts.as_ref(), |c| &c.tile_replays);
    let writers = decisions
        .into_iter()
        .enumerate()
        .map(|(tile, decisions)| {
            let mut writer = KeyFrameTileWriter::with_start(seq, &core, refs, &pass.start, tile)?;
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
            .and_then(|()| CodedTile::finish(writer, FrameDecisions::default()))
            .map_err(coding("filter pass"))
    })?;
    let MergedTiles {
        bytes,
        cdfs,
        recon,
        recorder,
        syntax: coded,
        ..
    } = MergedTiles::new(&core, tiles)?;
    let lr_on: Vec<(LrUnit, LrUnitType)> = coded.lr_on.into_iter().collect();
    let recon = apply_loop_filters(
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
    .map_err(coding("loop filters"))?;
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

struct Search<'a> {
    seq: &'a SequenceHeader,
    header: HeaderBuilder<'a>,
    qindex: u32,
    source: &'a SourceFrame,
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
    is_non_ref: bool,
    #[cfg(test)]
    trial_counts: Option<std::sync::Arc<TrialCounts>>,
}

/// Candidate strengths, per-unit SSE table, chroma-tying mode, and set limit
/// selected for a frame's CDEF search.
struct CdefSearchPlan {
    candidates: Vec<(u8, u8)>,
    sse: Vec<Vec<(u64, u64)>>,
    tie_chroma: bool,
    max_sets: usize,
}

impl Search<'_> {
    fn run(&self, preset: &PresetParams) -> Result<(FrameFilterParams, FilterSyntax)> {
        let filter = self.seq.filter.ok_or(Error::Unsupported {
            what: "a sequence header without filter config",
        })?;
        let mut params = self.deblocking(preset)?;
        let mut syntax = FilterSyntax::default();
        let skip_post_cdef = self.fast_level >= 3 && self.is_non_ref;
        let ccso = filter.enable_ccso && preset.ccso_candidates > 0 && !skip_post_cdef;
        let deblocked = if params.deblocking == [false; 4] || !(filter.enable_cdef || ccso) {
            None
        } else {
            Some(self.filtered(&params, self.recon, &[])?)
        };
        let deblocked = deblocked.as_ref().unwrap_or(self.recon);
        if filter.enable_cdef {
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
            let (_, cdef, indices) = best;
            params.cdef_damping = cdef.cdef_damping;
            params.cdef_strengths = cdef.cdef_strengths;
            params.cdef_on_skip = cdef.cdef_on_skip;
            syntax.cdef_indices = indices;
        }
        if ccso {
            (params.ccso, syntax.ccso_blocks) = self.ccso(&params, &syntax, deblocked, preset)?;
        }
        if filter.enable_restoration && !skip_post_cdef {
            let sb = self.seq.partition.map(|partition| partition.seq_sb_size());
            let unit = match (sb, self.first_pass.frame_is_intra == Some(true)) {
                (Some(SuperblockSize::Block256x256), false) => 256,
                (Some(SuperblockSize::Block64x64) | None, _) => 64,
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
                let pre_cdef = (filter.enable_cdef || ccso).then_some(deblocked);
                let mut best =
                    self.restoration_rd(&candidate(unit), &syntax, (preset, pre_cdef))?;
                for size in (1..unit_sizes).map(|k| unit << k).filter(|&s| s <= 512) {
                    if wienerns::units_fit_tiles(self.first_pass, size) {
                        let trial =
                            self.restoration_rd(&candidate(size), &syntax, (preset, pre_cdef))?;
                        if trial.2 < best.2 {
                            best = trial;
                        }
                    }
                }
                (best.0, best.1)
            } else if filter.lr_pc_wiener_disabled {
                (candidate(unit), BTreeMap::new())
            } else {
                (
                    candidate(unit),
                    self.restoration(&candidate(unit), &syntax)?,
                )
            };
            if !lr_on.is_empty() {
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
        if filter.enable_gdf
            && gdf_cap > 0
            && let Some((gdf, blocks)) = self.gdf(&params, &syntax, gdf_cap)?
        {
            params.gdf = Some(gdf);
            syntax.gdf_blocks = blocks;
        }
        Ok((params, syntax))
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
                self.plane_sse_all(&frame)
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
    fn deblocking(&self, preset: &PresetParams) -> Result<FrameFilterParams> {
        let chroma = self.recon.plane(PlaneId::U).is_some();
        let on = FrameFilterParams {
            deblocking: [true, true, chroma, chroma],
            ..FrameFilterParams::default()
        };
        let sub_pu = self.seq.inter.is_some_and(|i| i.enable_df_sub_pu)
            && self.first_pass.frame_is_intra != Some(true);
        if preset.loop_filter_search == 0 || self.fast_level >= 3 {
            return Ok(FrameFilterParams {
                deblocking_sub_pu: sub_pu,
                ..on
            });
        }
        let bits = self
            .seq
            .filter
            .map_or(3, |f| u32::from(f.df_par_bits_minus_2) + 2);
        let levels = [0, 3, 5, usize::MAX][usize::from(preset.loop_filter_search).min(3)];
        let ladder: Vec<i32> = deblock_ladder(bits).take(levels).collect();
        let off = self.plane_sse_all(self.recon);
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
        if sub_pu && params.deblocking != [false; 4] {
            let on = FrameFilterParams {
                deblocking_sub_pu: true,
                ..params
            };
            let sse: u64 = self
                .plane_sse_all(&self.filtered(&on, self.recon, &[])?)
                .iter()
                .sum();
            params.deblocking_sub_pu = sse <= best.iter().map(|&(sse, _)| sse).sum();
        }
        Ok(params)
    }

    /// Evaluates each CDEF `(pri, sec)` candidate on `deblocked` and returns
    /// per-unit `(luma, chroma)` SSE. With `reuse_zero`, `(0, 0)` measures
    /// `deblocked` directly without running `apply_loop_filters`.
    fn cdef_candidate_sse(
        &self,
        candidates: Vec<(u8, u8)>,
        deblocked: &DecodedFrame<u16>,
        (on_skip, damping, has_chroma, reuse_zero): (bool, u8, bool, bool),
    ) -> Result<Vec<Vec<(u64, u64)>>> {
        let (rows, cols) = self.cdef_grid();
        let units = rows * cols;
        let uv_strengths = |(pri, sec)| if has_chroma { (pri, sec) } else { (0, 0) };
        map_tiles(self.pool, candidates, |(pri, sec)| {
            if reuse_zero && pri == 0 && sec == 0 {
                return Ok((0..units)
                    .map(|unit| self.cdef_unit_sse(deblocked, unit / cols, unit % cols))
                    .collect::<Vec<_>>());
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
            let frame = self.filtered(&params, deblocked, &[])?;
            Ok((0..units)
                .map(|unit| self.cdef_unit_sse(&frame, unit / cols, unit % cols))
                .collect::<Vec<_>>())
        })
    }

    /// Evaluates the CDEF candidate list and SSE table according to
    /// `self.fast_level`.
    #[inline(never)]
    fn cdef_fast_candidates(
        &self,
        preset: &PresetParams,
        deblocked: &DecodedFrame<u16>,
        (count, on_skip, damping, has_chroma): (usize, bool, u8, bool),
    ) -> Result<CdefSearchPlan> {
        let preset_max = MAX_CDEF_STRENGTH_SETS.min(usize::from(preset.cdef_strengths));
        match self.fast_level {
            1 => {
                if count <= CDEF_COARSE.len() {
                    let candidates = cdef_pairs(count);
                    let sse = self.cdef_candidate_sse(
                        candidates.clone(),
                        deblocked,
                        (on_skip, damping, has_chroma, true),
                    )?;
                    return Ok(CdefSearchPlan {
                        candidates,
                        sse,
                        tie_chroma: false,
                        max_sets: preset_max.min(4),
                    });
                }
                let mut candidates = CDEF_COARSE.to_vec();
                let mut sse = self.cdef_candidate_sse(
                    candidates.clone(),
                    deblocked,
                    (on_skip, damping, has_chroma, true),
                )?;
                let best_coarse = (0..candidates.len())
                    .min_by_key(|&i| sse[i].iter().map(|&(y, uv)| y + uv).sum::<u64>())
                    .unwrap_or(0);
                let (best_pri, best_sec) = candidates[best_coarse];
                let mut extras: Vec<(usize, (u8, u8))> = cdef_pairs(count)
                    .into_iter()
                    .enumerate()
                    .filter(|(_, pair)| !candidates.contains(pair))
                    .collect();
                extras.sort_by_key(|&(idx, (pri, sec))| {
                    (pri.abs_diff(best_pri) + sec.abs_diff(best_sec), idx)
                });
                let refine: Vec<(u8, u8)> = extras
                    .into_iter()
                    .take(CDEF_REFINE_NEIGHBORS)
                    .map(|(_, pair)| pair)
                    .collect();
                if !refine.is_empty() {
                    let refine_sse = self.cdef_candidate_sse(
                        refine.clone(),
                        deblocked,
                        (on_skip, damping, has_chroma, true),
                    )?;
                    candidates.extend(refine);
                    sse.extend(refine_sse);
                }
                Ok(CdefSearchPlan {
                    candidates,
                    sse,
                    tie_chroma: false,
                    max_sets: preset_max.min(4),
                })
            }
            2 => {
                let candidates = if count < CDEF_COARSE.len() {
                    cdef_pairs(count)
                } else {
                    CDEF_COARSE.to_vec()
                };
                let sse = self.cdef_candidate_sse(
                    candidates.clone(),
                    deblocked,
                    (on_skip, damping, has_chroma, true),
                )?;
                Ok(CdefSearchPlan {
                    candidates,
                    sse,
                    tie_chroma: true,
                    max_sets: preset_max.min(2),
                })
            }
            _ => {
                let strength = cdef_strength_for_qindex(self.qindex, self.recon.bit_depth());
                let candidates = vec![(0, 0), strength];
                let sse = self.cdef_candidate_sse(
                    candidates.clone(),
                    deblocked,
                    (on_skip, damping, has_chroma, true),
                )?;
                Ok(CdefSearchPlan {
                    candidates,
                    sse,
                    tie_chroma: true,
                    max_sets: 1,
                })
            }
        }
    }

    /// The CDEF strength sets and per-unit indices at `damping` that minimize
    /// SSE plus the approximate index rate on the deblocked frame, with CDEF
    /// on skipped transform blocks when `on_skip`, and their RD cost.
    fn cdef(
        &self,
        preset: &PresetParams,
        deblocked: &DecodedFrame<u16>,
        on_skip: bool,
        damping: u8,
    ) -> Result<(u128, FrameFilterParams, Vec<Option<usize>>)> {
        let count = match preset.cdef_pairs {
            0 => [8, 12, 16][usize::from(preset.loop_filter_search).min(2)],
            pairs => usize::from(pairs),
        };
        let (rows, cols) = self.cdef_grid();
        let units = rows * cols;
        let has_chroma = deblocked.plane(PlaneId::U).is_some();
        let uv_strengths = |(pri, sec)| if has_chroma { (pri, sec) } else { (0, 0) };
        let CdefSearchPlan {
            candidates,
            sse,
            tie_chroma,
            max_sets,
        } = if self.fast_level == 0 {
            let candidates = cdef_pairs(count);
            let sse = self.cdef_candidate_sse(
                candidates.clone(),
                deblocked,
                (on_skip, damping, has_chroma, false),
            )?;
            CdefSearchPlan {
                candidates,
                sse,
                tie_chroma: false,
                max_sets: MAX_CDEF_STRENGTH_SETS.min(usize::from(preset.cdef_strengths)),
            }
        } else {
            self.cdef_fast_candidates(preset, deblocked, (count, on_skip, damping, has_chroma))?
        };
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
        let cost = |unit: usize, (y, uv): (usize, usize)| sse[y][unit].0 + sse[uv][unit].1;
        let mut sets: Vec<(usize, usize)> = Vec::new();
        let mut unit_best = vec![u64::MAX; units];
        let mut best_total = u128::MAX;
        while sets.len() < max_sets {
            let rate = cdef_rate(sets.len() + 1, units);
            let pick = pairs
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
                .min_by_key(|&(value, _)| value);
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
            return Ok((best_total, FrameFilterParams::default(), Vec::new()));
        }
        let indices = (0..units)
            .map(|unit| {
                let best = sets
                    .iter()
                    .enumerate()
                    .min_by_key(|&(_, &set)| cost(unit, set));
                Some(best.map_or(0, |(index, _)| index))
            })
            .collect();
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
        Ok((best_total, choice, indices))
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
    fn ccso(
        &self,
        params: &FrameFilterParams,
        syntax: &FilterSyntax,
        deblocked: &DecodedFrame<u16>,
        preset: &PresetParams,
    ) -> Result<ccso::CcsoChoice> {
        let cdef = FrameFilterParams {
            cdef_damping: params.cdef_damping,
            cdef_strengths: params.cdef_strengths,
            cdef_on_skip: params.cdef_on_skip,
            ..FrameFilterParams::default()
        };
        let filtered = if cdef.cdef_strengths.is_empty() {
            None
        } else {
            let core = self.header(&cdef)?;
            Some(
                apply_loop_filters(
                    self.seq,
                    &core,
                    self.recorder,
                    deblocked,
                    (&syntax.cdef_indices, &[], None),
                    &[],
                )
                .map_err(coding("loop filters"))?,
            )
        };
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
                filtered: filtered.as_ref().unwrap_or(deblocked),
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

    /// Per-plane SSE of `frame` against the source.
    fn plane_sse_all(&self, frame: &DecodedFrame<u16>) -> [u64; 3] {
        core::array::from_fn(|plane| self.sse(frame, plane, (0, 0, usize::MAX, usize::MAX)))
    }

    /// SSE of plane `plane` over the visible part of `(left, top, width, height)`.
    fn sse(
        &self,
        frame: &DecodedFrame<u16>,
        plane: usize,
        rect: (usize, usize, usize, usize),
    ) -> u64 {
        plane_sse(self.source, frame, plane, rect)
    }
}

/// SSE of plane `plane` of `frame` against `source` over the visible part of
/// `(left, top, width, height)`.
fn plane_sse(
    source: &SourceFrame,
    frame: &DecodedFrame<u16>,
    plane: usize,
    (left, top, width, height): (usize, usize, usize, usize),
) -> u64 {
    let sizes = source.plane_sizes();
    let (Some(id), Some(size), Some(source)) = (
        [PlaneId::Y, PlaneId::U, PlaneId::V].get(plane),
        sizes.get(plane),
        source.planes().get(plane),
    ) else {
        return 0;
    };
    let Some(recon) = frame.plane(*id) else {
        return 0;
    };
    let right = left.saturating_add(width).min(size.width());
    let bottom = top.saturating_add(height).min(size.height());
    let stride = recon.stride_samples();
    let kernels = kernels();
    (top..bottom)
        .map(|row| {
            let coded = recon
                .samples()
                .get(row * stride + left..row * stride + right);
            let original = source.get(row * size.width() + left..row * size.width() + right);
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
/// source dimensions, and base quantizer index.
pub(super) fn frame_preset_context(
    core: &FrameHeaderCore,
    source: &SourceFrame,
    qindex: u32,
) -> PresetContext {
    let size = source.plane_sizes()[0];
    let frame = if core.is_key_frame {
        FrameKind::Key
    } else if core.refresh_frame_flags == Some(0) {
        FrameKind::Leaf
    } else if core.order_hint.is_some_and(|oh| {
        core.inter.as_ref().is_some_and(|inter| {
            inter
                .order_hints
                .iter()
                .any(|&ref_oh| ref_oh != RESTRICTED_ORDER_HINT && ref_oh > oh)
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
    !params.cdef_strengths.is_empty()
        || params.ccso.iter().any(|plane| plane.ccso_planes)
        || params.lr_luma_unit_size.is_some()
        || params.lr_luma_wiener_ns.is_some()
        || params.lr_chroma_unit_size.is_some()
        || params.lr_chroma_wiener_ns.iter().any(Option::is_some)
        || params.gdf.is_some()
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
