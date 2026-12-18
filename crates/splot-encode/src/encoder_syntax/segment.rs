// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Per-block `segment_id` of a segmentation map coded with
//! `segmentation_update_map = 1` (§ 5.20.5.7, § 5.20.5.8, § 5.20.7.2),
//! including `SEG_LVL_SKIP`, `SEG_LVL_GLOBALMV`, `segmentation_temporal_update`,
//! `enable_ext_seg`, and the § 7.12.2 `get_qindex` of each block.

use std::ops::Range;
use std::sync::Arc;

use crate::symbol_encoder::SymbolSink;
use splot_core::headers::frame::{FrameHeaderCore, SegmentationParams, get_qindex};
use splot_core::headers::sequence::SequenceHeader;
use splot_core::symbol::Symbol;

use super::{EncoderSyntaxError, IntraTileSyntax, LeafBlock, Result, rule};
use splot_decode::codec_shared::tile_payload::cdf::TileCdfSelector;
use splot_decode::codec_shared::tile_payload::{
    FrameSegmentIdMap, TileSegmentIdState, neg_deinterleave,
};

/// `SEG_LVL_SKIP` feature index (§ 3).
const SEG_LVL_SKIP: usize = 1;
/// `SEG_LVL_GLOBALMV` feature index (§ 3).
const SEG_LVL_GLOBALMV: usize = 2;

/// Snapshot of [`Segments`] counters and active leaf segment for rollback.
pub(super) type SegmentSnapshot = (u64, u64, u64, u64, u8);

/// The segment state of one tile of a frame with `segmentation_enabled`.
pub(super) struct Segments {
    params: SegmentationParams,
    seq: SequenceHeader,
    enable_ext_seg: bool,
    prev_ids: Option<Arc<FrameSegmentIdMap>>,
    pub(super) ids: TileSegmentIdState,
    /// The segment the blocks of the current superblock code.
    planned: u8,
    /// The segment of the current leaf: `planned`, or the § 5.20.5.8
    /// prediction that a post-skip skipped leaf takes.
    leaf: u8,
    /// `CurrentQIndex` of the current leaf.
    current_qindex: u32,
    /// The `segment_id` symbols coded so far.
    pub(super) coded: u64,
    /// The `seg_id_predicted` symbols coded so far.
    pub(super) predicted_coded: u64,
    /// The `seg_id_predicted = 1` hits coded so far.
    pub(super) predicted_hits: u64,
    /// The `seg_id_ext_flag = 1` symbols (`diff >= 8`) coded so far.
    pub(super) ext_coded: u64,
}

impl Segments {
    /// The state of a tile over `tile` of `core`; `None` without
    /// segmentation.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Unsupported`] for a map that is not
    /// updated (`segmentation_update_map = 0`).
    pub(super) fn new(
        seq: &SequenceHeader,
        core: &FrameHeaderCore,
        tile: (Range<usize>, Range<usize>),
        base_q_idx: u32,
        prev_ids: Option<Arc<FrameSegmentIdMap>>,
    ) -> Result<Option<Self>> {
        let Some(params) = core
            .segmentation_params
            .filter(|params| params.segmentation_enabled)
        else {
            return Ok(None);
        };
        if !params.segmentation_update_map {
            return Err(EncoderSyntaxError::Unsupported(
                "segmentation without segmentation_update_map",
            ));
        }
        if core
            .lossless_info
            .as_ref()
            .is_some_and(|info| info.has_lossless_segment)
        {
            return Err(EncoderSyntaxError::Unsupported(
                "segmentation with lossless segment",
            ));
        }
        let enable_ext_seg = seq.segment.as_ref().is_some_and(|s| s.enable_ext_seg);
        if seq.transform_quant_entropy.is_none() {
            return Err(EncoderSyntaxError::Unsupported("missing quantizer config"));
        }
        let prediction_rows = params.segmentation_temporal_update.then_some(tile.0.len());
        Ok(Some(Self {
            params,
            seq: seq.clone(),
            enable_ext_seg,
            prev_ids,
            ids: TileSegmentIdState::new_for_tile(tile.0, tile.1, prediction_rows)
                .map_err(rule("segment id state"))?,
            planned: 0,
            leaf: 0,
            current_qindex: base_q_idx,
            coded: 0,
            predicted_coded: 0,
            predicted_hits: 0,
            ext_coded: 0,
        }))
    }

    fn qindex(&self) -> u32 {
        get_qindex(
            &self.seq,
            self.current_qindex,
            &self.params,
            usize::from(self.leaf),
        )
    }

    fn feature_active(&self, feature: usize) -> bool {
        self.params
            .features
            .get(usize::from(self.leaf))
            .and_then(|features| features.get(feature))
            .is_some_and(|f| f.enabled)
    }

    /// Resets per-tile segment ids and counters for a reused wavefront row facade.
    pub(super) fn reset(
        &mut self,
        tile: (Range<usize>, Range<usize>),
        base_q_idx: u32,
    ) -> Result<()> {
        let prediction_rows = self
            .params
            .segmentation_temporal_update
            .then_some(tile.0.len());
        self.ids = TileSegmentIdState::new_for_tile(tile.0, tile.1, prediction_rows)
            .map_err(rule("segment id state"))?;
        self.planned = 0;
        self.leaf = 0;
        self.current_qindex = base_q_idx;
        self.coded = 0;
        self.predicted_coded = 0;
        self.predicted_hits = 0;
        self.ext_coded = 0;
        Ok(())
    }
}

impl IntraTileSyntax {
    /// Sets the segment that the leaves of the following superblocks code
    /// and returns their § 7.12.2 `get_qindex`: `CurrentQIndex` plus the
    /// segment's `SEG_LVL_ALT_Q` data, clipped to `0..=MaxQ`. A post-skip
    /// skipped leaf codes no `segment_id` and takes the predicted segment.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Unsupported`] when the frame has no
    /// segmentation or `segment` is past `LastActiveSegId`.
    pub fn set_superblock_segment(&mut self, segment: u8) -> Result<u32> {
        let segments = self
            .segments
            .as_mut()
            .ok_or(EncoderSyntaxError::Unsupported(
                "a segment without segmentation",
            ))?;
        if segment > segments.params.last_active_seg_id {
            return Err(EncoderSyntaxError::Unsupported(
                "a segment past LastActiveSegId",
            ));
        }
        segments.planned = segment;
        self.set_leaf_segment(segment);
        Ok(self.tools.qindex)
    }

    /// The `segment_id` symbols that this facade has coded.
    #[must_use]
    pub fn coded_segment_ids(&self) -> u64 {
        self.segments.as_ref().map_or(0, |segments| segments.coded)
    }

    /// `(coded, hits)` of `seg_id_predicted` symbols coded by this facade
    /// under `segmentation_temporal_update = 1` (§ 5.20.7.2).
    #[must_use]
    pub fn coded_segment_predictions(&self) -> (u64, u64) {
        self.segments.as_ref().map_or((0, 0), |segments| {
            (segments.predicted_coded, segments.predicted_hits)
        })
    }

    /// The `seg_id_ext_flag = 1` symbols (`diff >= 8`) coded by this facade
    /// under `enable_ext_seg = 1` (§ 5.20.5.8).
    #[must_use]
    pub fn coded_ext_segment_ids(&self) -> u64 {
        self.segments
            .as_ref()
            .map_or(0, |segments| segments.ext_coded)
    }

    /// Whether the frame codes `segment_id` before `skip_flag` (`SegIdPreSkip`,
    /// § 5.18.7.1).
    #[must_use]
    pub fn seg_id_pre_skip(&self) -> bool {
        self.segments
            .as_ref()
            .is_some_and(|segments| segments.params.seg_id_pre_skip)
    }

    /// The segment of the current leaf, `0` without segmentation.
    #[must_use]
    pub fn leaf_segment_id(&self) -> u8 {
        self.leaf_segment()
    }

    /// Whether the current leaf's segment enables `SEG_LVL_SKIP` (§ 5.20.5.10).
    #[must_use]
    pub fn leaf_segment_skip(&self) -> bool {
        self.segments
            .as_ref()
            .is_some_and(|segments| segments.feature_active(SEG_LVL_SKIP))
    }

    /// Whether the current leaf's segment enables `SEG_LVL_GLOBALMV`
    /// (§ 5.20.7.3).
    #[must_use]
    pub fn leaf_segment_globalmv(&self) -> bool {
        self.segments
            .as_ref()
            .is_some_and(|segments| segments.feature_active(SEG_LVL_GLOBALMV))
    }

    /// Whether the current leaf's segment forces `GLOBALMV` on `skip_segment_ref`
    /// (`SEG_LVL_SKIP || SEG_LVL_GLOBALMV`, § 5.20.7.6).
    #[must_use]
    pub fn leaf_segment_forces_globalmv(&self) -> bool {
        self.segments.as_ref().is_some_and(|segments| {
            segments.feature_active(SEG_LVL_SKIP) || segments.feature_active(SEG_LVL_GLOBALMV)
        })
    }

    /// Writes `segment_id` before `skip_mode` / `is_inter` / `skip_txfm` when
    /// `SegIdPreSkip` is set (§ 5.20.5.3, § 5.20.7.2). Without segmentation or
    /// when `SegIdPreSkip == 0`, writes nothing.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for a write failure.
    pub fn write_segment_id_pre_skip(
        &mut self,
        leaf: &LeafBlock,
        symbols: &mut impl SymbolSink,
    ) -> Result<()> {
        if self
            .segments
            .as_ref()
            .is_none_or(|segments| !segments.params.seg_id_pre_skip)
        {
            return Ok(());
        }
        self.write_segment_id_pre_skip_cold(leaf, symbols)
    }

    #[cold]
    #[inline(never)]
    fn write_segment_id_pre_skip_cold(
        &mut self,
        leaf: &LeafBlock,
        symbols: &mut impl SymbolSink,
    ) -> Result<()> {
        if leaf.is_chroma_part() {
            let segment = self
                .segments
                .as_ref()
                .and_then(|s| s.ids.cell(leaf.row4(), leaf.col4()))
                .unwrap_or(0);
            self.set_leaf_segment(segment);
            return Ok(());
        }
        self.write_coded_segment_id(leaf, symbols)
    }

    /// Writes `segment_id` of `leaf`, coded with `skip_txfm = skip`, after
    /// its skip syntax when `!SegIdPreSkip`: a skipped leaf takes the predicted
    /// segment and codes nothing, every other leaf codes the superblock's
    /// segment against the prediction (§ 5.20.5.8, § 5.20.7.2). When
    /// `SegIdPreSkip` is set, `segment_id` was already written by
    /// [`Self::write_segment_id_pre_skip`] and this call writes nothing. A
    /// `CHROMA_PART` leaf keeps the segment of its luma leaf. Without
    /// segmentation it writes nothing.
    ///
    /// # Errors
    /// Returns [`EncoderSyntaxError::Rule`] for a write failure.
    pub fn write_segment_id(
        &mut self,
        leaf: &LeafBlock,
        skip: bool,
        symbols: &mut impl SymbolSink,
    ) -> Result<()> {
        let Some(segments) = self.segments.as_mut() else {
            return Ok(());
        };
        if segments.params.seg_id_pre_skip {
            return Ok(());
        }
        let (r, c) = (leaf.row4(), leaf.col4());
        if leaf.is_chroma_part() {
            let segment = segments.ids.cell(r, c).unwrap_or(0);
            self.set_leaf_segment(segment);
            return Ok(());
        }
        if skip {
            let (rows, cols) = (self.tile.0.start, self.tile.1.start);
            let (pred, _) = segments.ids.predictor_and_ctx(r, c, r > rows, c > cols);
            let (w, h) = leaf.dimensions()?;
            if segments.params.segmentation_temporal_update {
                segments.ids.record_predicted(r, c, w / 4, h / 4, false);
            }
            segments.ids.record_block(r, c, w / 4, h / 4, pred);
            self.set_leaf_segment(pred);
            return Ok(());
        }
        self.write_coded_segment_id(leaf, symbols)
    }

    /// Codes `seg_id_predicted` (if `segmentation_temporal_update`) and
    /// `read_segment_id` (including `seg_id_ext_flag` if `enable_ext_seg`) for
    /// a luma leaf, recording the block in `segments.ids`.
    fn write_coded_segment_id(
        &mut self,
        leaf: &LeafBlock,
        symbols: &mut impl SymbolSink,
    ) -> Result<()> {
        let (rows, cols) = (self.tile.0.start, self.tile.1.start);
        let (r, c) = (leaf.row4(), leaf.col4());
        let (w, h) = leaf.dimensions()?;
        let (n4w, n4h) = (w / 4, h / 4);
        let (temporal, enable_ext, planned, last_active, pred, ctx, temporal_pred) = {
            let Some(segments) = self.segments.as_ref() else {
                return Ok(());
            };
            let (pred, ctx) = segments.ids.predictor_and_ctx(r, c, r > rows, c > cols);
            let temporal_pred = if segments.params.segmentation_temporal_update {
                let pred_seg = segments
                    .prev_ids
                    .as_deref()
                    .map_or(0, |map| map.block_min(r, c, n4w, n4h));
                let pred_ctx = segments.ids.predicted_context(r, c);
                Some((pred_seg, pred_ctx))
            } else {
                None
            };
            (
                segments.params.segmentation_temporal_update,
                segments.enable_ext_seg,
                segments.planned,
                segments.params.last_active_seg_id,
                pred,
                ctx,
                temporal_pred,
            )
        };
        if temporal && let Some((pred_seg, pred_ctx)) = temporal_pred {
            let use_pred = self.write_temporal_predicted(
                (r, c, n4w, n4h),
                (planned == pred_seg, pred_ctx),
                symbols,
            )?;
            if use_pred {
                if let Some(segments) = self.segments.as_mut() {
                    segments.ids.record_block(r, c, n4w, n4h, planned);
                }
                self.set_leaf_segment(planned);
                return Ok(());
            }
        }
        let max = i32::from(last_active) + 1;
        let diff = (0..max)
            .find(|&diff| neg_deinterleave(diff, i32::from(pred), max) == i32::from(planned))
            .ok_or(EncoderSyntaxError::Unsupported("an uncodable segment id"))?;
        if enable_ext {
            self.write_ext_segment_id(ctx, diff, symbols)?;
        } else {
            let cdf = self.tile_row(TileCdfSelector::SegmentId { ctx, ext: false })?;
            symbols
                .symbol(cdf, Symbol::new(diff as u8))
                .map_err(rule("segment_id"))?;
        }
        if let Some(segments) = self.segments.as_mut() {
            segments.coded += 1;
            segments.ids.record_block(r, c, n4w, n4h, planned);
        }
        self.set_leaf_segment(planned);
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn write_temporal_predicted(
        &mut self,
        (r, c, n4w, n4h): (usize, usize, usize, usize),
        (use_pred, pred_ctx): (bool, usize),
        symbols: &mut impl SymbolSink,
    ) -> Result<bool> {
        let cdf = self.tile_row(TileCdfSelector::SegmentIdPredicted { ctx: pred_ctx })?;
        symbols
            .symbol(cdf, Symbol::new(u8::from(use_pred)))
            .map_err(rule("seg_id_predicted"))?;
        if let Some(segments) = self.segments.as_mut() {
            segments.predicted_coded += 1;
            if use_pred {
                segments.predicted_hits += 1;
            }
            segments.ids.record_predicted(r, c, n4w, n4h, use_pred);
        }
        Ok(use_pred)
    }

    #[cold]
    #[inline(never)]
    fn write_ext_segment_id(
        &mut self,
        ctx: usize,
        diff: i32,
        symbols: &mut impl SymbolSink,
    ) -> Result<()> {
        let ext = diff >= 8;
        let ext_cdf = self.tile_row(TileCdfSelector::SegIdExtFlag { ctx })?;
        symbols
            .symbol(ext_cdf, Symbol::new(u8::from(ext)))
            .map_err(rule("seg_id_ext_flag"))?;
        let cdf = self.tile_row(TileCdfSelector::SegmentId { ctx, ext })?;
        symbols
            .symbol(cdf, Symbol::new((diff & 7) as u8))
            .map_err(rule("segment_id"))?;
        if ext && let Some(segments) = self.segments.as_mut() {
            segments.ext_coded += 1;
        }
        Ok(())
    }

    /// Syncs the active leaf segment of a `CHROMA_PART` leaf from its luma
    /// leaf's recorded segment before planning residual reconstruction.
    pub(super) fn sync_chroma_segment(&mut self, leaf: &LeafBlock) {
        if leaf.is_chroma_part()
            && let Some(segment) = self
                .segments
                .as_ref()
                .map(|s| s.ids.cell(leaf.row4(), leaf.col4()).unwrap_or(0))
        {
            self.set_leaf_segment(segment);
        }
    }

    /// Ends the current leaf: the next leaf starts on the superblock's
    /// segment.
    pub(super) fn end_leaf_segment(&mut self) {
        if let Some(segment) = self.segments.as_ref().map(|segments| segments.planned) {
            self.set_leaf_segment(segment);
        }
    }

    fn set_leaf_segment(&mut self, segment: u8) {
        if let Some(segments) = self.segments.as_mut() {
            segments.leaf = segment;
            let qindex = segments.current_qindex;
            self.apply_qindex(qindex as i32);
        }
    }

    /// The block qindex at `CurrentQIndex = current`: § 7.12.2 `get_qindex`
    /// of the current leaf's segment, `current` without segmentation.
    pub(super) fn block_qindex(&mut self, current: i32) -> u32 {
        let current = current as u32;
        self.segments.as_mut().map_or(current, |segments| {
            segments.current_qindex = current;
            segments.qindex()
        })
    }

    /// Captures the segment counters and active leaf segment for rollback.
    pub(super) fn segment_snapshot(&self) -> SegmentSnapshot {
        self.segments.as_ref().map_or((0, 0, 0, 0, 0), |s| {
            (
                s.coded,
                s.predicted_coded,
                s.predicted_hits,
                s.ext_coded,
                s.leaf,
            )
        })
    }

    /// Restores the segment counters and active leaf segment of a snapshot.
    pub(super) fn restore_segment(
        &mut self,
        (coded, predicted_coded, predicted_hits, ext_coded, leaf): SegmentSnapshot,
    ) {
        if let Some(segments) = self.segments.as_mut() {
            segments.coded = coded;
            segments.predicted_coded = predicted_coded;
            segments.predicted_hits = predicted_hits;
            segments.ext_coded = ext_coded;
            self.set_leaf_segment(leaf);
        }
    }

    /// The segment of the current leaf, `0` without segmentation.
    pub(super) fn leaf_segment(&self) -> u8 {
        self.segments.as_ref().map_or(0, |segments| segments.leaf)
    }

    /// § 5.20.5.2 `bru_mode_info()`: records `segment_id = 0` and clears
    /// left/above segment prediction contexts for `leaf`.
    #[cold]
    #[inline(never)]
    pub(super) fn record_bru_segment(&mut self, leaf: &LeafBlock) {
        if let Some(segments) = &mut self.segments {
            let n4w = leaf.frontier.b_size.num_4x4_wide();
            let n4h = leaf.frontier.b_size.num_4x4_high();
            segments
                .ids
                .record_block(leaf.row4(), leaf.col4(), n4w, n4h, 0);
            segments
                .ids
                .record_predicted(leaf.row4(), leaf.col4(), n4w, n4h, false);
            segments.leaf = 0;
        }
    }
}
