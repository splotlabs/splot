// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 5.20.3.1 partition-tree syntax walk.

use splot_core::symbol::SymbolDecoderState;

use super::lr_records::{WienerNsLrSourceBlock, WienerNsLrUnitActivity, WienerNsLrUnitFilter};
use super::lr_syntax::read_loop_restoration_for_call;
use super::state_publication::{DecodedLeafPublication, publish_intra_leaf_state};
use super::{
    BLOCK_8X32, BLOCK_64X64, BLOCK_128X128, BlockSize, CALL_CFL_ALLOWED_IN_SDP, CALL_HAS_PARENT,
    CALL_PARENT_64X64, ChildCallSink, ChromaRefGeometry, DecodeBlockFrontier, DecodeBlockPart,
    DecodeLimitName, DecodeLimits, DecodeTileWorkUnit, GeneralIntraLeafMode, PartitionAllowedInput,
    PartitionContextInput, PartitionDecisionMemo, PartitionTreeType as T, PartitionType as P,
    ROOT_HAS_CHROMA, SquareSplitContextInput, SymbolDecoder, TileIntraFactsState, TileMiSizeState,
    TileMiSizeStateError, TilePartitionBounds, TilePartitionCall, TilePartitionFrameFacts,
    TilePartitionTraversalError as E, call_in_frame, checked_mul, child_calls, child_calls_into,
    derive_memo_facts, ensure_supported_traversal_frame, h_partition_midsize, partition_subsize,
    symbol_decoder_for_work_unit,
};

const INTER_SDP_MAX_BLOCK_SIZE: usize = 64;
pub const INTRA_REGION: u8 = 0;
pub const MIXED_REGION: u8 = 1;
/// § 6.19.2.1 Table 6.21 `bru_mode` values.
pub const BRU_INACTIVE: u8 = 0;
pub const BRU_ACTIVE: u8 = 2;

type Res<V> = Result<V, E>;

impl From<super::cdf::block_read::BlockSymbolTraceReadError> for E {
    fn from(error: super::cdf::block_read::BlockSymbolTraceReadError) -> Self {
        use super::cdf::block_read::BlockSymbolTraceReadError as B;
        match error {
            B::Cdf(e) => Self::Cdf(e),
            B::Symbol(e) => Self::Symbol(e),
        }
    }
}

crate_getters! {
    fn superblock_bru_mode(wu: &mut DecodeTileWorkUnit, symbols: &mut SymbolDecoder<'_>) -> Res<u8> => match wu.bru_tile_active() {
        None => Ok(BRU_ACTIVE),
        Some(false) => Ok(BRU_INACTIVE),
        Some(true) => Ok(wu.cdf_mut().tile_cdfs_mut().read_block_symbol(super::cdf::TileCdfSelector::BruMode, symbols)?),
    };
    pub fn decode_block_frontier(call: TilePartitionCall, chroma_ref: ChromaRefGeometry, frame: &TilePartitionFrameFacts, b_size: BlockSize, chroma_offset: bool, part: DecodeBlockPart) -> DecodeBlockFrontier => DecodeBlockFrontier {
        r: call.r(), c: call.c(), b_size, has_chroma: call.has_chroma() && frame.num_planes > 1 && !matches!(part, DecodeBlockPart::LumaPart),
        chroma_offset, chroma_ref, part, intra_region: call.intra_region(), cfl_allowed_in_sdp: call.cfl_allowed_in_sdp(), bru_active: true,
    };
}

pub_structs! {
    /// Neighbour state read by leaf mode syntax.
    #[derive(Clone, Copy)]
    pub struct LeafNeighbours<'a> { pub(crate) edges: &'a TileMiSizeState, pub(crate) collocated: &'a TileIntraFactsState }
    pub struct GeneralIntraPartitionTreeOutput<'payload> {
        pub(crate) symbols: SymbolDecoder<'payload>, pub(crate) storage: TileTraversalStorage,
    }
    /// Tile-slot storage lent to partition traversal and returned after record merging.
    #[derive(Default)]
    pub struct TileTraversalStorage {
        pub(crate) active_source_blocks: Vec<WienerNsLrSourceBlock>,
        pub(crate) unit_filters: Vec<WienerNsLrUnitFilter>,
        /// Partition facts and the frame-level inputs that they hold for.
        pub(crate) partition_memo: Option<(PartitionAllowedInput, Box<PartitionDecisionMemo>)>,
    }
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub struct SdpPartitionState {
        top_luma_horz: bool, top_luma_vert: bool, top_luma_uneven_horz: bool,
        top_luma_uneven_vert: bool, chroma_follows_luma: bool, luma_64x64_partition: Option<P>,
    }
}

#[expect(clippy::inline_always, reason = "measured: once per leaf")]
#[inline(always)]
pub fn decode_block_part(
    call: TilePartitionCall,
    intra_facts: &TileIntraFactsState,
) -> Res<DecodeBlockPart> {
    match call.tree_type {
        T::Shared => Ok(DecodeBlockPart::Shared),
        T::LumaPart => Ok(DecodeBlockPart::LumaPart),
        T::ChromaPart => {
            let Some(f) = intra_facts.y_mode_facts_at(call.r(), call.c()) else {
                return Err(E::MissingSdpLumaModeState {
                    r: call.r(),
                    c: call.c(),
                });
            };
            Ok(DecodeBlockPart::ChromaPart {
                y_mode: f.y_mode,
                angle_delta_y: f.angle_delta_y,
            })
        }
    }
}

/// Parser-owned superblock-row boundary for `INFRA-DECODE-PARALLEL-STAGES`.
pub struct GeneralIntraPartitionTreeCursor<S> {
    frame: TilePartitionFrameFacts,
    walker: TreeWalker<S>,
    sb_size4: usize,
    next_sb_row: usize,
    next_sb_col: usize,
}

struct TreeWalker<S> {
    symbols: S,
    lr_activity: WienerNsLrUnitActivity,
    tile_bounds: TilePartitionBounds,
    intra_facts: TileIntraFactsState,
    sb_mask: usize,
    sb_inside_frame: bool,
    limits: DecodeLimits,
    step_count: u64,
    step_max: u64,
    sdp_state: SdpPartitionState,
    partition_memo: (PartitionAllowedInput, Box<PartitionDecisionMemo>),
    chroma_ref: ChromaRefGeometry,
    bru_mode: u8,
    allow_extra_ibc_range: bool,
}

pub(crate) trait LeafDecoder<'payload> {
    type Command;
    type Error;
    fn decode_leaf(
        &mut self,
        work_unit: &mut DecodeTileWorkUnit,
        symbols: &mut SymbolDecoder<'payload>,
        frontier: &DecodeBlockFrontier,
        neighbours: LeafNeighbours<'_>,
        leaf_mode: &mut GeneralIntraLeafMode,
    ) -> Result<Self::Command, Self::Error>;
    #[inline]
    fn wants_out_of_frame_partitions(&self) -> bool {
        false
    }
    fn on_out_of_frame_partition(&mut self, _publication: DecodedLeafPublication) {}
    #[cfg(feature = "block-evidence")]
    fn evidence(&self, _tile: usize) -> Option<crate::block_evidence::BlockEvidenceTile<'_>> {
        None
    }
    #[cfg(feature = "block-evidence")]
    fn set_evidence_parent(&mut self, _parent: Option<TilePartitionCall>) {}
}

#[cfg(test)]
impl<'p, Err, C, F> LeafDecoder<'p> for F
where
    F: FnMut(
        &mut DecodeTileWorkUnit,
        &mut SymbolDecoder<'p>,
        &DecodeBlockFrontier,
        LeafNeighbours<'_>,
    ) -> Result<(GeneralIntraLeafMode, C), Err>,
{
    type Command = C;
    type Error = Err;
    fn decode_leaf(
        &mut self,
        w: &mut DecodeTileWorkUnit,
        s: &mut SymbolDecoder<'p>,
        f: &DecodeBlockFrontier,
        n: LeafNeighbours<'_>,
        leaf_mode: &mut GeneralIntraLeafMode,
    ) -> Result<C, Err> {
        let (mode, command) = self(w, s, f, n)?;
        *leaf_mode = mode;
        Ok(command)
    }
}

#[cfg(test)]
pub(crate) fn leaf_fn<'p, Err, C, F>(leaf: F) -> F
where
    F: FnMut(
        &mut DecodeTileWorkUnit,
        &mut SymbolDecoder<'p>,
        &DecodeBlockFrontier,
        LeafNeighbours<'_>,
    ) -> Result<(GeneralIntraLeafMode, C), Err>,
{
    leaf
}

struct LeafHooks<'h, L, P> {
    work_unit: &'h mut DecodeTileWorkUnit,
    mi_size_state: &'h mut TileMiSizeState,
    on_leaf: &'h mut L,
    on_published: &'h mut P,
    #[cfg(feature = "block-evidence")]
    evidence_parent: Option<TilePartitionCall>,
}

impl<S> TreeWalker<S> {
    fn map_symbols<U, Err>(
        self,
        f: impl FnOnce(S) -> Result<U, Err>,
    ) -> Result<TreeWalker<U>, Err> {
        Ok(TreeWalker {
            symbols: f(self.symbols)?,
            lr_activity: self.lr_activity,
            tile_bounds: self.tile_bounds,
            intra_facts: self.intra_facts,
            sb_mask: self.sb_mask,
            sb_inside_frame: self.sb_inside_frame,
            limits: self.limits,
            step_count: self.step_count,
            step_max: self.step_max,
            sdp_state: self.sdp_state,
            partition_memo: self.partition_memo,
            chroma_ref: self.chroma_ref,
            bru_mode: self.bru_mode,
            allow_extra_ibc_range: self.allow_extra_ibc_range,
        })
    }
}

impl<S> GeneralIntraPartitionTreeCursor<S> {
    fn map_symbols<U, Err>(
        self,
        f: impl FnOnce(S) -> Result<U, Err>,
    ) -> Result<GeneralIntraPartitionTreeCursor<U>, Err> {
        Ok(GeneralIntraPartitionTreeCursor {
            frame: self.frame,
            walker: self.walker.map_symbols(f)?,
            sb_size4: self.sb_size4,
            next_sb_row: self.next_sb_row,
            next_sb_col: self.next_sb_col,
        })
    }
}

impl GeneralIntraPartitionTreeCursor<SymbolDecoderState> {
    crate_getters! { pub(crate) fn resume(self, tile_bytes: &[u8]) -> Res<GeneralIntraPartitionTreeCursor<SymbolDecoder<'_>>> => self.map_symbols(|s| s.into_decoder(tile_bytes)).map_err(E::from); }
}

impl<'payload> GeneralIntraPartitionTreeCursor<SymbolDecoder<'payload>> {
    crate_getters! {
        pub(crate) fn is_exhausted(&self) -> bool => self.next_sb_row >= self.walker.tile_bounds.mi_row_end.min(self.frame.mi_rows);
        pub(crate) fn suspend(self) -> GeneralIntraPartitionTreeCursor<SymbolDecoderState> {
            let Ok(s) = self.map_symbols::<_, core::convert::Infallible>(|s| Ok(s.into_state())); s
        }
        pub(crate) fn window_violated(&self) -> bool => self.walker.intra_facts.window_violated();
        pub(crate) const fn at_row_start(&self) -> bool => self.next_sb_col == self.walker.tile_bounds.mi_col_start;
        pub(crate) const fn bru_mode(&self) -> u8 => self.walker.bru_mode;
        pub(crate) const fn allow_extra_ibc_range(&self) -> bool => self.walker.allow_extra_ibc_range;
        pub(crate) const fn sb_mask(&self) -> usize => self.walker.sb_mask;
        pub(crate) const fn next_sb_row(&self) -> usize => self.next_sb_row;
        pub(crate) fn drain_lr_records(&mut self, blocks: &mut Vec<super::WienerNsLrSourceBlock>, filters: &mut Vec<super::WienerNsLrUnitFilter>) => {
            blocks.append(&mut self.walker.lr_activity.active_source_blocks);
            filters.append(&mut self.walker.lr_activity.unit_filters);
        };
        pub(crate) fn into_output(self) -> GeneralIntraPartitionTreeOutput<'payload> {
            let TreeWalker { symbols, lr_activity, intra_facts, partition_memo, .. } = self.walker;
            intra_facts.recycle();
            GeneralIntraPartitionTreeOutput { symbols, storage: TileTraversalStorage { active_source_blocks: lr_activity.active_source_blocks, unit_filters: lr_activity.unit_filters, partition_memo: Some(partition_memo) } }
        }
    }

    pub(crate) fn new_with_bytes(
        wu: &DecodeTileWorkUnit,
        tile_bytes: &'payload [u8],
        frame: TilePartitionFrameFacts,
        limits: DecodeLimits,
        mut storage: TileTraversalStorage,
    ) -> Res<Self> {
        ensure_supported_traversal_frame(frame)?;
        let symbols = symbol_decoder_for_work_unit(wu, tile_bytes)?;
        storage.active_source_blocks.clear();
        storage.unit_filters.clear();
        let root = TilePartitionCall::root(0, 0, frame.sb_size, ROOT_HAS_CHROMA);
        let key = partition_allowed_input(root, &frame, None)?;
        let kept = storage.partition_memo.filter(|(facts, _)| *facts == key);
        let lr_activity = WienerNsLrUnitActivity {
            active_source_blocks: storage.active_source_blocks,
            unit_filters: storage.unit_filters,
            ..Default::default()
        };
        let tile_bounds = TilePartitionBounds::from_work_unit(wu);
        let tile_rows =
            wu.mi_row_range().start as usize..(wu.mi_row_range().end as usize).min(frame.mi_rows);
        let tile_cols =
            wu.mi_col_range().start as usize..(wu.mi_col_range().end as usize).min(frame.mi_cols);
        let sb_size4 = frame.sb_size.num_4x4_wide().max(1);
        let intra_facts = frame.intra_facts(tile_rows, tile_cols)?;
        let step_max = limits
            .threshold(DecodeLimitName::MaxTilePartitionSteps)
            .max_value()
            .unwrap_or(u64::MAX);
        Ok(Self {
            frame,
            walker: TreeWalker {
                symbols,
                lr_activity,
                tile_bounds,
                intra_facts,
                sb_mask: sb_size4.saturating_sub(1),
                sb_inside_frame: false,
                limits,
                step_count: 0,
                step_max,
                sdp_state: SdpPartitionState::default(),
                partition_memo: kept.unwrap_or_else(|| (key, Box::default())),
                chroma_ref: ChromaRefGeometry::new(0, 0, frame.sb_size),
                bru_mode: BRU_ACTIVE,
                allow_extra_ibc_range: false,
            },
            sb_size4,
            next_sb_row: wu.mi_row_range().start as usize,
            next_sb_col: tile_bounds.mi_col_start,
        })
    }

    pub(crate) fn decode_next_superblock_with_publication<L, Cb>(
        &mut self,
        work_unit: &mut DecodeTileWorkUnit,
        mi_size_state: &mut TileMiSizeState,
        on_leaf: &mut L,
        on_published: &mut Cb,
    ) -> Result<Option<[usize; 2]>, GeneralIntraTreeWalkError<L::Error>>
    where
        L: LeafDecoder<'payload>,
        Cb: FnMut(DecodedLeafPublication, L::Command),
    {
        let tb = self.walker.tile_bounds;
        if self.next_sb_row >= tb.mi_row_end.min(self.frame.mi_rows) {
            return Ok(None);
        }
        let (sb_row, sb_col) = (self.next_sb_row, self.next_sb_col);
        if sb_col == tb.mi_col_start {
            mi_size_state.enter_sb_row();
        }
        mi_size_state
            .check_extent(sb_row, sb_col, self.sb_size4, self.sb_size4)
            .map_err(GeneralIntraTreeWalkError::MiSize)?;
        let mut hooks = LeafHooks {
            work_unit,
            mi_size_state,
            on_leaf,
            on_published,
            #[cfg(feature = "block-evidence")]
            evidence_parent: None,
        };
        if hooks.work_unit.bru_tile_active().is_some() {
            self.walker.bru_mode = superblock_bru_mode(hooks.work_unit, &mut self.walker.symbols)
                .map_err(GeneralIntraTreeWalkError::Traversal)?;
        }
        let [sb_h, sb_w] = self.frame.sb_size.num_4x4();
        self.walker.sb_inside_frame = sb_h <= self.frame.mi_rows.saturating_sub(sb_row)
            && sb_w <= self.frame.mi_cols.saturating_sub(sb_col);
        let root = TilePartitionCall::root(sb_row, sb_col, self.frame.sb_size, ROOT_HAS_CHROMA);
        walk_call(&self.frame, &mut self.walker, &mut hooks, root).map_err(|e| *e)?;
        self.next_sb_col = self.next_sb_col.saturating_add(self.sb_size4);
        if self.next_sb_col >= tb.mi_col_end.min(self.frame.mi_cols) {
            self.next_sb_col = tb.mi_col_start;
            self.next_sb_row = self.next_sb_row.saturating_add(self.sb_size4);
        }
        Ok(Some([sb_row, sb_col]))
    }
}

type WalkError<Err> = Box<GeneralIntraTreeWalkError<Err>>;
impl<Err> From<E> for WalkError<Err> {
    #[cold]
    #[inline(never)]
    fn from(error: E) -> Self {
        Box::new(GeneralIntraTreeWalkError::Traversal(error))
    }
}

fn walk_call<'payload, L, Cb>(
    frame: &TilePartitionFrameFacts,
    walker: &mut TreeWalker<SymbolDecoder<'payload>>,
    hooks: &mut LeafHooks<'_, L, Cb>,
    call: TilePartitionCall,
) -> Result<(), WalkError<L::Error>>
where
    L: LeafDecoder<'payload>,
    Cb: FnMut(DecodedLeafPublication, L::Command),
{
    walker.step_count += 1;
    if walker.step_count > walker.step_max {
        walker
            .limits
            .ensure(DecodeLimitName::MaxTilePartitionSteps, walker.step_count)
            .map_err(E::from)?;
    }
    if !walker.sb_inside_frame && !call_in_frame(frame, call) {
        if hooks.on_leaf.wants_out_of_frame_partitions() {
            hooks
                .on_leaf
                .on_out_of_frame_partition(DecodedLeafPublication::new(
                    call,
                    call.b_size,
                    walker.sb_mask,
                ));
        }
        return Ok(());
    }
    let chroma_ref = call.chroma_ref(walker.chroma_ref);
    let (call, chroma_offset) = if call.is_extended_sdp_chroma_block() {
        (call, false)
    } else {
        if is_intra_sdp_shared_root(frame, call) {
            walk_detached(
                frame,
                walker,
                hooks,
                call.with_tree_type(T::LumaPart),
                chroma_ref,
            )?;
            return walk_detached(
                frame,
                walker,
                hooks,
                call.with_tree_type(T::ChromaPart),
                chroma_ref,
            );
        }
        let cdfs = hooks.work_unit.cdf_mut().tile_cdfs_mut();
        let (part, mut call) = if call.b_size == frame.sb_size {
            walker.read_root_partition_step(frame, call, hooks.mi_size_state, cdfs)?
        } else {
            walker.read_partition_step(frame, call, hooks.mi_size_state, cdfs)?
        };
        if part != P::None {
            let sub = valid_subsize(part, call.b_size)?;
            let co = updated_chroma_offset(call, part, sub, frame);
            let using_ext = read_extended_sdp_region_type(
                frame,
                &mut call,
                part,
                walker.bru_mode == BRU_ACTIVE,
                hooks.work_unit.cdf_mut().tile_cdfs_mut(),
                &mut walker.symbols,
            )?;
            #[cfg(feature = "block-evidence")]
            let prev_parent = hooks.evidence_parent;
            #[cfg(feature = "block-evidence")]
            let tracing =
                if let Some(ev) = hooks.on_leaf.evidence(hooks.work_unit.tile_num() as usize) {
                    ev.record_partition(call, prev_parent, part);
                    hooks.evidence_parent = Some(call);
                    true
                } else {
                    false
                };
            let ext_c = visit_partition_children(
                &mut |child, cref| {
                    walker.chroma_ref = cref;
                    walk_call(frame, walker, hooks, child)
                },
                call,
                chroma_ref,
                part,
                sub,
                frame,
                co,
                using_ext,
            )?;
            let detached = match ext_c {
                Some(ch) => walk_detached(frame, walker, hooks, ch, ch.own_chroma_ref()),
                None => Ok(()),
            };
            #[cfg(feature = "block-evidence")]
            if tracing {
                hooks.evidence_parent = prev_parent;
            }
            return detached;
        }
        (
            call,
            updated_chroma_offset(call, P::None, call.b_size, frame),
        )
    };
    let sub = call.b_size;
    let part = decode_block_part(call, &walker.intra_facts)?;
    let frontier = decode_block_frontier(call, chroma_ref, frame, sub, chroma_offset, part)
        .with_bru_active(walker.bru_mode == BRU_ACTIVE);
    let decoded_leaf = DecodedLeafPublication::new(call, sub, walker.sb_mask);
    #[cfg(feature = "block-evidence")]
    if let Some(ev) = hooks.on_leaf.evidence(hooks.work_unit.tile_num() as usize) {
        ev.record_terminal_partition(call, hooks.evidence_parent);
        hooks.on_leaf.set_evidence_parent(hooks.evidence_parent);
    }
    let mut leaf_mode = GeneralIntraLeafMode::no_luma_mode();
    let cmd = hooks
        .on_leaf
        .decode_leaf(
            hooks.work_unit,
            &mut walker.symbols,
            &frontier,
            LeafNeighbours {
                edges: hooks.mi_size_state,
                collocated: &walker.intra_facts,
            },
            &mut leaf_mode,
        )
        .map_err(|e| Box::new(GeneralIntraTreeWalkError::Leaf(e)))?;
    publish_intra_leaf_state(
        frame,
        &call,
        &frontier,
        leaf_mode,
        sub,
        &mut walker.intra_facts,
        hooks.mi_size_state,
    )
    .map_err(Box::new)?;
    (hooks.on_published)(decoded_leaf, cmd);
    Ok(())
}

#[inline(never)]
fn walk_detached<'payload, L, Cb>(
    frame: &TilePartitionFrameFacts,
    walker: &mut TreeWalker<SymbolDecoder<'payload>>,
    hooks: &mut LeafHooks<'_, L, Cb>,
    call: TilePartitionCall,
    chroma_ref: ChromaRefGeometry,
) -> Result<(), WalkError<L::Error>>
where
    L: LeafDecoder<'payload>,
    Cb: FnMut(DecodedLeafPublication, L::Command),
{
    walker.chroma_ref = chroma_ref;
    walk_call(frame, walker, hooks, call)
}

#[expect(
    clippy::inline_always,
    clippy::too_many_arguments,
    reason = "measured: the decoder walk recurses through each push"
)]
#[inline(always)]
fn visit_partition_children<S: ChildCallSink>(
    sink: &mut S,
    call: TilePartitionCall,
    chroma_ref: ChromaRefGeometry,
    part: P,
    sub: BlockSize,
    frame: &TilePartitionFrameFacts,
    co: bool,
    using_ext: bool,
) -> Result<Option<TilePartitionCall>, S::Error> {
    child_calls_into(sink, call, chroma_ref, part, sub, frame, co)?;
    Ok(using_ext.then(|| extended_sdp_chroma_call(call)))
}

impl TreeWalker<SymbolDecoder<'_>> {
    #[inline(never)]
    fn read_root_partition_step(
        &mut self,
        frame: &TilePartitionFrameFacts,
        node: TilePartitionCall,
        mi_size_state: &TileMiSizeState,
        cdfs: &mut super::cdf::TileCdfSubset,
    ) -> Res<(P, TilePartitionCall)> {
        if matches!(
            frame.loop_restoration,
            super::TilePartitionLoopRestorationState::Frame(_)
        ) {
            read_loop_restoration_for_call(
                *frame,
                node,
                self.tile_bounds,
                cdfs,
                &mut self.symbols,
                &mut self.lr_activity,
                self.limits,
            )?;
        }
        let step = self.read_partition_step(frame, node, mi_size_state, cdfs)?;
        self.allow_extra_ibc_range =
            frame.sb_size.index() == BLOCK_128X128 && matches!(step.0, P::Horz | P::Split);
        Ok(step)
    }

    #[expect(
        clippy::inline_always,
        reason = "measured: keeps the call in registers"
    )]
    #[inline(always)]
    fn read_partition_step(
        &mut self,
        frame: &TilePartitionFrameFacts,
        node: TilePartitionCall,
        mi_size_state: &TileMiSizeState,
        cdfs: &mut super::cdf::TileCdfSubset,
    ) -> Res<(P, TilePartitionCall)> {
        let facts = match self.sdp_state.forced_chroma_partition(frame, node) {
            None => self.partition_memo.1.facts_at(
                node.b_size,
                node.tree_type,
                usize::from(node.flags),
                (!self.sb_inside_frame)
                    .then(|| [frame.mi_rows - node.r(), frame.mi_cols - node.c()]),
                || partition_allowed_input(node, frame, None),
            )?,
            forced => {
                derive_memo_facts(None, move || partition_allowed_input(node, frame, forced))?
            }
        };
        let part = if let Some(p) = facts.unread_partition() {
            p
        } else if self.bru_mode != BRU_ACTIVE {
            P::None
        } else {
            let Some((pc, sc)) = partition_context_inputs(node, self.tile_bounds, mi_size_state)
            else {
                return Err(partition_context_error(node));
            };
            super::partition::read_partition_symbols(
                facts.read_partition_decision_input(pc, sc),
                cdfs,
                &mut self.symbols,
            )?
        };
        let cfl = self.sdp_state.record_partition(frame, node, part);
        Ok((part, node.with_cfl_allowed_in_sdp(cfl)))
    }
}

/// Visits every leaf block `(r, c, b_size)` of an all-`BRU_INACTIVE` bridge frame.
#[cold]
#[inline(never)]
pub fn visit_bridge_partition_leaves(
    frame: &TilePartitionFrameFacts,
    on_leaf: &mut dyn FnMut(usize, usize, BlockSize) -> crate::error::Result<()>,
) -> crate::error::Result<()> {
    let (sb_size, sb4) = (frame.sb_size, frame.sb_size.num_4x4_wide());
    let mut memo = PartitionDecisionMemo::default();
    for sb_r in (0..frame.mi_rows).step_by(sb4) {
        for sb_c in (0..frame.mi_cols).step_by(sb4) {
            if sb_r + sb4 <= frame.mi_rows && sb_c + sb4 <= frame.mi_cols {
                on_leaf(sb_r, sb_c, sb_size)?;
            } else {
                let root = TilePartitionCall::root(sb_r, sb_c, sb_size, ROOT_HAS_CHROMA);
                visit_bridge_partition_node(
                    frame,
                    &mut memo,
                    root,
                    root.own_chroma_ref(),
                    on_leaf,
                )?;
            }
        }
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn visit_bridge_partition_node(
    frame: &TilePartitionFrameFacts,
    memo: &mut PartitionDecisionMemo,
    call: TilePartitionCall,
    chroma_ref: ChromaRefGeometry,
    on_leaf: &mut dyn FnMut(usize, usize, BlockSize) -> crate::error::Result<()>,
) -> crate::error::Result<()> {
    if !call_in_frame(frame, call) {
        return Ok(());
    }
    let bad = |_| crate::error::DecodeHeaderStateError::InvalidInterPartitionState;
    let facts = memo
        .facts_at(
            call.b_size,
            call.tree_type,
            usize::from(call.flags),
            Some([frame.mi_rows - call.r(), frame.mi_cols - call.c()]),
            || partition_allowed_input(call, frame, None),
        )
        .map_err(bad)?;
    let part = facts.unread_partition().unwrap_or(P::None);
    if part == P::None {
        return on_leaf(call.r(), call.c(), call.b_size);
    }
    let sub = valid_subsize(part, call.b_size).map_err(bad)?;
    let co = updated_chroma_offset(call, part, sub, frame);
    let children = child_calls(call, chroma_ref, part, sub, frame, co).map_err(bad)?;
    for (&child, &cref) in children.as_slice().iter().zip(children.chroma_refs()) {
        visit_bridge_partition_node(frame, memo, child, cref, on_leaf)?;
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum GeneralIntraTreeWalkError<Err = !> {
    #[error("partition tree walk traversal failed: {0}")]
    Traversal(#[from] E),
    #[error("partition tree walk MI-size update failed: {0}")]
    MiSize(TileMiSizeStateError),
    #[error("partition tree walk leaf-block decode failed")]
    Leaf(Err),
}

#[cfg(test)]
pub(super) fn read_frontier_partition_decision(
    call: TilePartitionCall,
    frame: TilePartitionFrameFacts,
    tb: TilePartitionBounds,
    ctx: &TileMiSizeState,
    forced: Option<P>,
    cdfs: &mut super::cdf::TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
) -> Res<P> {
    let facts =
        PartitionDecisionMemo::default().facts(partition_allowed_input(call, &frame, forced)?)?;
    let (pc, sc) =
        partition_context_inputs(call, tb, ctx).ok_or_else(|| partition_context_error(call))?;
    Ok(super::partition::read_partition_decision(
        facts.read_partition_decision_input(pc, sc),
        cdfs,
        symbols,
    )?)
}

crate_getters! {
    pub fn partition_allowed_input(call: TilePartitionCall, f: &TilePartitionFrameFacts, forced: Option<P>) -> Res<PartitionAllowedInput> {
        let mixed = !f.frame_is_intra && call.flag(CALL_HAS_PARENT) && !call.intra_region();
        Ok(PartitionAllowedInput::new(
            call.r(), call.c(), f.mi_rows, f.mi_cols, call.b_size.index(), call.tree_type,
            f.subsampling_x, f.subsampling_y, f.features, f.frame_is_intra, mixed,
            f.max_pb_aspect_ratio, call.has_chroma(), call.chroma_offset(), f.num_planes, forced,
        )?)
    }
    pub fn partition_context_inputs(call: TilePartitionCall, tb: TilePartitionBounds, mi: &TileMiSizeState) -> Option<(PartitionContextInput, SquareSplitContextInput)> {
        let plane = partition_cdf_plane(call.tree_type);
        let n = mi.partition_neighbours(plane, call.r(), call.c(), call.b_size.num_4x4_high() >> 1, call.b_size.num_4x4_wide() >> 1)?;
        Some((
            PartitionContextInput::from_neighbours(call.b_size, plane, n.left, n.above),
            SquareSplitContextInput::from_neighbours(call.b_size, tb.avail_u(call).then_some(n.luma_above), tb.avail_l(call).then_some(n.luma_left)),
        ))
    }
    pub fn partition_context_error(call: TilePartitionCall) -> E => E::CoordinateOverflow { coordinate: "partition context line", base: call.r(), offset: call.c() };
    pub(super) const fn partition_cdf_plane(tree_type: T) -> usize => matches!(tree_type, T::ChromaPart) as usize;
    pub fn is_intra_sdp_shared_root(frame: &TilePartitionFrameFacts, call: TilePartitionCall) -> bool => frame.enable_sdp && frame.frame_is_intra && call.tree_type == T::Shared && call.b_size.index() == BLOCK_64X64;
    pub(crate) fn extended_sdp_allowed_for_child(frame: &TilePartitionFrameFacts, call: TilePartitionCall, part: P, sub: BlockSize) -> bool =>
        frame.enable_extended_sdp && call.extended_sdp_allowed() && sub.width_samples() > 4 && sub.height_samples() > 4
            && (!matches!(part, P::Horz3 | P::Vert3) || h_partition_midsize(call.b_size).is_some_and(|m| m.width_samples() > 4 && m.height_samples() > 4));
    pub fn intra_region_context(b_size: BlockSize) -> Res<usize> => Ok(match checked_mul("region_type_area", b_size.width_samples(), b_size.height_samples())? { 0..=128 => 0, 129..=512 => 1, 513..=1024 => 2, _ => 3 });
    pub const fn extended_sdp_chroma_call(call: TilePartitionCall) -> TilePartitionCall => TilePartitionCall {
        tree_type: T::ChromaPart,
        flags: call.flags & (CALL_HAS_PARENT | CALL_PARENT_64X64) | super::call_flag(ROOT_HAS_CHROMA, super::CALL_HAS_CHROMA) | CALL_CFL_ALLOWED_IN_SDP | super::CALL_INTRA_REGION | super::CALL_EXTENDED_SDP_CHROMA_BLOCK,
        ..call
    };
    fn is_chroma_offset_for_subsize(sub: BlockSize, frame: &TilePartitionFrameFacts) -> bool { let [h, w] = sub.num_4x4(); (frame.subsampling_y && h == 1) || (frame.subsampling_x && w == 1) }
    pub fn valid_subsize(partition: P, b_size: BlockSize) -> Res<BlockSize> => partition_subsize(partition, b_size).ok_or(E::InvalidPartitionSubsize { partition, b_size: b_size.index() });
}

#[expect(clippy::inline_always, reason = "measured: once per partition node")]
#[inline(always)]
pub(super) fn read_extended_sdp_region_type(
    frame: &TilePartitionFrameFacts,
    call: &mut TilePartitionCall,
    part: P,
    bru_active: bool,
    cdfs: &mut super::cdf::TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
) -> Res<bool> {
    if !should_read_extended_sdp_region_type(frame, *call, part, bru_active) {
        return Ok(false);
    }
    let intra = read_region_type(call.b_size, cdfs, symbols)?;
    *call = if intra {
        call.with_tree_type(T::LumaPart).with_intra_region(true)
    } else {
        call.with_intra_region(false)
    };
    Ok(intra)
}

#[inline(never)]
fn read_region_type(
    b_size: BlockSize,
    cdfs: &mut super::cdf::TileCdfSubset,
    symbols: &mut SymbolDecoder<'_>,
) -> Res<bool> {
    let ctx = intra_region_context(b_size)?;
    match cdfs.read_block_symbol(super::cdf::TileCdfSelector::RegionType { ctx }, symbols)? {
        INTRA_REGION => Ok(true),
        MIXED_REGION => Ok(false),
        value => Err(E::InvalidRegionType { value }),
    }
}

#[expect(clippy::inline_always, reason = "measured: once per partition node")]
#[inline(always)]
pub fn should_read_extended_sdp_region_type(
    frame: &TilePartitionFrameFacts,
    call: TilePartitionCall,
    part: P,
    bru_active: bool,
) -> bool {
    if part == P::None
        || !bru_active
        || frame.frame_is_intra
        || !frame.enable_extended_sdp
        || call.tree_type != T::Shared
        || call.intra_region()
        || !call.extended_sdp_allowed()
        || call.b_size == frame.sb_size
    {
        return false;
    }
    let (w, h) = (call.b_size.width_samples(), call.b_size.height_samples());
    (8..=INTER_SDP_MAX_BLOCK_SIZE).contains(&w)
        && (8..=INTER_SDP_MAX_BLOCK_SIZE).contains(&h)
        && matches!(part, P::Horz | P::Vert | P::Horz3 | P::Vert3)
}

impl SdpPartitionState {
    #[expect(clippy::inline_always, reason = "measured: once per partition node")]
    #[inline(always)]
    pub fn record_partition(
        &mut self,
        frame: &TilePartitionFrameFacts,
        call: TilePartitionCall,
        part: P,
    ) -> bool {
        if !frame.frame_is_intra {
            return call.cfl_allowed_in_sdp();
        }
        self.record_intra_partition(call, part)
    }
    fn record_intra_partition(&mut self, call: TilePartitionCall, part: P) -> bool {
        if call.tree_type == T::LumaPart && call.b_size.index() == BLOCK_64X64 {
            self.top_luma_horz = matches!(part, P::Horz | P::Horz3);
            self.top_luma_vert = matches!(part, P::Vert | P::Vert3);
            self.top_luma_uneven_horz = matches!(part, P::Horz4A | P::Horz4B);
            self.top_luma_uneven_vert = matches!(part, P::Vert4A | P::Vert4B);
            self.chroma_follows_luma = part == P::None || self.top_luma_horz || self.top_luma_vert;
            self.luma_64x64_partition = Some(part);
        }
        let this_horz = matches!(part, P::Horz | P::Horz3 | P::Horz4A | P::Horz4B);
        let this_vert = matches!(part, P::Vert | P::Vert3 | P::Vert4A | P::Vert4B);
        let mut cfl = call.cfl_allowed_in_sdp();
        if call.tree_type == T::ChromaPart && call.b_size.index() == BLOCK_64X64 {
            cfl = self.chroma_follows_luma
                || part == P::None
                || ((self.top_luma_horz || self.top_luma_uneven_horz) && this_horz)
                || ((self.top_luma_vert || self.top_luma_uneven_vert) && this_vert);
        }
        if call.tree_type == T::LumaPart
            && call.flag(CALL_PARENT_64X64)
            && (part == P::None
                || (self.top_luma_horz && this_horz)
                || (self.top_luma_vert && this_vert))
        {
            self.chroma_follows_luma = false;
        }
        cfl
    }
    crate_getters! {
        pub fn forced_chroma_partition(self, frame: &TilePartitionFrameFacts, call: TilePartitionCall) -> Option<P> =>
            (frame.frame_is_intra && call.tree_type == T::ChromaPart && call.b_size.index() == BLOCK_64X64 && self.chroma_follows_luma).then_some(self.luma_64x64_partition).flatten();
    }
}

#[expect(
    clippy::inline_always,
    reason = "measured: the decoder walk recurses through each push"
)]
#[inline(always)]
pub fn updated_chroma_offset(
    call: TilePartitionCall,
    part: P,
    sub: BlockSize,
    frame: &TilePartitionFrameFacts,
) -> bool {
    if call.chroma_offset() || !call.has_chroma() {
        return call.chroma_offset();
    }
    if is_chroma_offset_for_subsize(sub, frame) {
        return true;
    }
    part == P::Horz3
        && !(call.b_size.index() == BLOCK_8X32 && frame.subsampling_x)
        && h_partition_midsize(call.b_size).is_some_and(|m| is_chroma_offset_for_subsize(m, frame))
}

#[cfg(test)]
mod row_cursor_tests {
    use super::super::{
        IntraJointMode, IntraYMode, MrlSelection, PartitionFeatureFlags,
        TilePartitionLoopRestorationState,
    };
    use super::*;
    use crate::bitstream::tile_payload::{
        make_test_work_unit, partition_allowed::partition_decision_facts,
    };
    use splot_core::symbol::CdfUpdateMode;

    const WHOLE_TILE: usize = crate::tile::SbRowWindow::WHOLE_TILE_SB_H4;

    macro_rules! eqs { ($($a:expr => $b:expr);* $(;)?) => { $(assert_eq!($a, $b);)* }; }
    macro_rules! ok { ($($c:expr);* $(;)?) => { $(assert!($c);)* }; }

    fn mk_frame(sb_size: usize, sdp: bool) -> TilePartitionFrameFacts {
        let (lr, ff) = (
            TilePartitionLoopRestorationState::NoSyntax,
            PartitionFeatureFlags::new(true, true),
        );
        TilePartitionFrameFacts::new(
            64, 64, sb_size, 3, true, true, true, sdp, false, false, lr, ff, 4,
        )
        .unwrap()
    }
    fn parser_states(f: TilePartitionFrameFacts) -> TileMiSizeState {
        TileMiSizeState::new_for_tile(0..f.mi_rows, 0..f.mi_cols, f.sb_size).unwrap()
    }
    fn leaf_mode() -> GeneralIntraLeafMode {
        let m = MrlSelection::Disabled;
        GeneralIntraLeafMode::luma(IntraJointMode::DC, IntraYMode::Dc, 0, 0, m).with_uv(0)
    }
    fn mk_cur<'p>(
        w: &DecodeTileWorkUnit,
        p: &'p [u8],
        f: TilePartitionFrameFacts,
        s: TileTraversalStorage,
    ) -> GeneralIntraPartitionTreeCursor<SymbolDecoder<'p>> {
        GeneralIntraPartitionTreeCursor::new_with_bytes(w, p, f, DecodeLimits::DEFAULT, s).unwrap()
    }
    fn run_sdp_sb(luma_leaf: GeneralIntraLeafMode) -> (Vec<DecodeBlockPart>, usize) {
        let (p, f) = ([0_u8; 32], mk_frame(BLOCK_64X64, true));
        let mut w = make_test_work_unit(&p, CdfUpdateMode::Enabled);
        let (mut st, mut cur) = (
            parser_states(f),
            mk_cur(&w, &p, f, TileTraversalStorage::default()),
        );
        let (mut parts, mut pub_n) = (Vec::new(), 0);
        let mut cb = leaf_fn(|_, _, fr, _| {
            parts.push(fr.part());
            let l = if fr.is_chroma_part() {
                GeneralIntraLeafMode::chroma(0)
            } else {
                luma_leaf
            };
            Ok::<_, !>((l, ()))
        });
        cur.decode_next_superblock_with_publication(&mut w, &mut st, &mut cb, &mut |_, ()| {
            pub_n += 1;
        })
        .unwrap();
        (parts, pub_n)
    }

    #[test]
    fn ordinary_sdp_publishes_luma_mode_before_chroma_frontier() {
        let m = MrlSelection::Disabled;
        let leaf = GeneralIntraLeafMode::luma(IntraJointMode::DC, IntraYMode::D67, 2, 0, m);
        let (parts, pub_n) = run_sdp_sb(leaf);
        eqs! { parts => [DecodeBlockPart::LumaPart, DecodeBlockPart::ChromaPart { y_mode: IntraYMode::D67, angle_delta_y: 2 }]; pub_n => 2; }
    }

    #[test]
    fn sdp_intrabc_publishes_dc_mode_before_chroma_frontier() {
        let (parts, _) = run_sdp_sb(GeneralIntraLeafMode::no_luma_mode().mark_intrabc());
        eqs! { parts => [DecodeBlockPart::LumaPart, DecodeBlockPart::ChromaPart { y_mode: IntraYMode::Dc, angle_delta_y: 0 }]; }
    }

    #[test]
    fn failed_sdp_luma_leaf_neither_publishes_mode_nor_reaches_chroma() {
        let (p, f) = ([0_u8; 32], mk_frame(BLOCK_64X64, true));
        let mut w = make_test_work_unit(&p, CdfUpdateMode::Enabled);
        let (mut st, mut cur) = (
            parser_states(f),
            mk_cur(&w, &p, f, TileTraversalStorage::default()),
        );
        let (mut calls, mut pub_n) = (0, 0);
        let mut cb = leaf_fn(|_, _, fr, _| {
            calls += 1;
            assert!(fr.is_luma_part());
            Err::<(GeneralIntraLeafMode, ()), _>("luma decode failed")
        });
        let r =
            cur.decode_next_superblock_with_publication(&mut w, &mut st, &mut cb, &mut |_, ()| {
                pub_n += 1;
            });
        ok! { matches!(r, Err(GeneralIntraTreeWalkError::Leaf(_))); }
        eqs! { (calls, pub_n, cur.walker.intra_facts.y_mode_facts_at(0, 0)) => (1, 0, None); }
    }

    #[test]
    fn cursor_order_errors_and_child_bounds() {
        let (pay, facts) = ([0_u8; 4096], mk_frame(9, false));
        let mut stor = TileTraversalStorage::default();
        for tile in 0..32 {
            let mut facts = facts;
            facts.features = PartitionFeatureFlags::new(tile & 2 == 0, true);
            let mut wu = make_test_work_unit(&pay, CdfUpdateMode::Enabled);
            let (mut st, mut sbs, mut cur) = (
                parser_states(facts),
                Vec::new(),
                mk_cur(&wu, &pay, facts, stor),
            );
            assert!(cur.walker.intra_facts.grid_mut().cell(0, 0).is_none());
            let mut ok_leaf = leaf_fn(|_, _, _, _| Ok::<_, !>((leaf_mode(), ())));
            while let Some(sb) = cur
                .decode_next_superblock_with_publication(
                    &mut wu,
                    &mut st,
                    &mut ok_leaf,
                    &mut |_, ()| {},
                )
                .unwrap()
            {
                sbs.push(sb);
            }
            eqs! { (sbs.len(), sbs[0], sbs[7], sbs[8], sbs[63]) => (64, [0, 0], [0, 56], [8, 0], [56, 56]); }
            for size in (0..29).map(|size| BlockSize::new(size).unwrap()) {
                let call = TilePartitionCall::root(0, 0, size, ROOT_HAS_CHROMA);
                let input = partition_allowed_input(call, &facts, None).unwrap();
                eqs! { cur.walker.partition_memo.1.facts(input).unwrap() => partition_decision_facts(input).unwrap().0; }
            }
            stor = cur.into_output().storage;
        }

        let mut wu = make_test_work_unit(&pay, CdfUpdateMode::Enabled);
        let (mut st, mut cur) = (
            parser_states(facts),
            mk_cur(&wu, &pay, facts, TileTraversalStorage::default()),
        );
        let (mut calls, mut pubd) = (0, Vec::new());
        let res = loop {
            let mut cb = leaf_fn(|_, _, _, _| {
                calls += 1;
                if calls == 2 {
                    Err("malformed second leaf")
                } else {
                    Ok((leaf_mode(), calls))
                }
            });
            let step = cur.decode_next_superblock_with_publication(
                &mut wu,
                &mut st,
                &mut cb,
                &mut |_, cmd| pubd.push(cmd),
            );
            if !matches!(step, Ok(Some(_))) {
                break step;
            }
        };
        ok! { res.is_err() && (calls, pubd) == (2, vec![1]); }

        let ifs = TileIntraFactsState::new_for_tile(0..16, 0..16, WHOLE_TILE).unwrap();
        let b64 = BlockSize::new(BLOCK_64X64).unwrap();
        let bad =
            TilePartitionCall::root(7, 11, b64, ROOT_HAS_CHROMA).with_tree_type(T::ChromaPart);
        ok! { matches!(decode_block_part(bad, &ifs), Err(E::MissingSdpLumaModeState { r: 7, c: 11 })); }

        let sdp = mk_frame(BLOCK_64X64, true);
        for [sx, sy] in [[false, false], [false, true], [true, false], [true, true]] {
            let mut sf = sdp;
            (sf.subsampling_x, sf.subsampling_y, sf.enable_extended_sdp) = (sx, sy, true);
            for idx in 0..splot_core::tables::conversion::NUM_4X4_BLOCKS_WIDE.len() {
                let sz = BlockSize::new(idx).unwrap();
                let ([mh, mw], call) = (
                    sz.num_4x4(),
                    TilePartitionCall::root(0, 0, sz, ROOT_HAS_CHROMA),
                );
                for part in P::ALL {
                    let Ok(sub) = valid_subsize(part, sz) else {
                        continue;
                    };
                    let mut sink = |ch: TilePartitionCall, _| {
                        let [ht, wd] = ch.b_size.num_4x4();
                        assert!(ch.r() + ht <= mh && ch.c() + wd <= mw);
                        Ok::<_, E>(())
                    };
                    let cref = call.own_chroma_ref();
                    let _ = child_calls_into(&mut sink, call, cref, part, sub, &sf, false);
                }
            }
        }

        let lc = TilePartitionCall::root(0, 0, b64, ROOT_HAS_CHROMA)
            .with_tree_type(T::LumaPart)
            .with_intra_region(true);
        let sub = valid_subsize(P::Horz, lc.b_size).unwrap();
        let cref = lc.own_chroma_ref();
        let chs = super::super::child_calls(lc, cref, P::Horz, sub, &sdp, false).unwrap();
        let (cc, mut vis) = (extended_sdp_chroma_call(lc), Vec::new());
        let mut sink = |call, _| {
            vis.push(call);
            Ok::<_, E>(())
        };
        let ext =
            visit_partition_children(&mut sink, lc, cref, P::Horz, sub, &sdp, false, true).unwrap();
        vis.extend(ext);
        assert!(cc.is_extended_sdp_chroma_block());
        eqs! { vis => [chs.as_slice()[0], chs.as_slice()[1], cc]; }
    }
}
