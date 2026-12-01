// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The frame-level parse/reconstruct seam of the inter walk.
//!
//! [`derive_inter_walk_prologue`] settles everything one inter frame's walk
//! reads from its header before any tile syntax: the tile plan, the
//! reconstruction workspace, the § 7.2 filter-sink facts and the frame's
//! quantizer state. The fused walk goes straight on to its tile phase from
//! there; [`PendingInterWalk`] instead runs only the entropy pass and returns
//! a [`DeferredInterWalk`], which owns everything the reconstruction still
//! needs so the driver can run it after it has moved on.

use std::sync::Arc;

use splot_core::headers::frame::{FrameHeaderCore, FrameSize, FrameType};
use splot_core::headers::sequence::SequenceHeader;
use splot_recon::{
    BitDepth, CurrentFrameWorkspace, DecodedFrameInfo, OutputIndex, PixelFormat, PlaneSize,
    QuantizerDeltas, ReconSample,
};

use super::*;
use crate::bitstream::byte_stream::{SourceBytes, UnitBytes};
use crate::bitstream::tile_payload::{
    DecodeTilePayloadPlan, DecodeTileWorkUnit, FrameQuantizerSnapshot,
};
use crate::filters::wienerns_lr::FrameFilterRecords;
use parking_lot::{Mutex, RwLock};

/// One inter frame's header-derived walk state, shared by the fused walk and
/// the split parse pass so both enter their tile phase identically.
pub(super) struct InterWalkPrologue<'payload> {
    pub(super) tile_plan: DecodeTilePayloadPlan<'payload>,
    pub(super) setup: FilterSinkSetup,
    pub(super) facts: InterBlockFacts,
    pub(super) ref_frame_idx: RefIdxBuf,
    pub(super) quantizer_deltas: splot_recon::QuantizerDeltas,
}

/// Validated geometry shared by every stage of one frame decode.
#[derive(Clone, Copy)]
pub(crate) struct FrameDecodeGeometry {
    frame_size: FrameSize,
    info: DecodedFrameInfo,
    mi_rows: usize,
    mi_cols: usize,
    sb_h4: usize,
    motion_layout: MotionFieldLayout,
    frame_is_intra: bool,
    is_switch: bool,
}

impl FrameDecodeGeometry {
    /// Derives all frame geometry before pending state or decode storage is created.
    pub(crate) fn new(
        core: &FrameHeaderCore,
        sequence: &SequenceHeader,
        bit_depth: BitDepth,
        frame_is_intra: bool,
    ) -> Result<Self> {
        if core.frame_is_intra != Some(frame_is_intra) {
            return Err(DecodeHeaderStateError::IncompleteInterFrame.into());
        }
        let frame_size = core
            .frame_size
            .ok_or(DecodeHeaderStateError::MissingFrameSize)?;
        if frame_size.width == 0 || frame_size.height == 0 {
            return Err(DecodeHeaderStateError::ZeroFrameSize.into());
        }
        let partition = sequence
            .partition
            .ok_or(DecodeHeaderStateError::IncompleteInterFrameTools)?;
        let mi_dimension = |samples: u32| {
            usize::try_from(samples)
                .ok()
                .and_then(|samples| samples.checked_add(7))
                .and_then(|samples| (samples >> 3).checked_mul(2))
                .ok_or(DecodeHeaderStateError::InvalidInterTileConstructionState)
        };
        let mi_cols = mi_dimension(frame_size.width)?;
        let mi_rows = mi_dimension(frame_size.height)?;
        let pixel_format =
            PixelFormat::from_av2_chroma_format_idc(sequence.general.chroma_format_idc.get())?;
        let visible = derive_visible_luma_rect(sequence, frame_size.width, frame_size.height)?;
        let info = DecodedFrameInfo::new(
            OutputIndex::new(0),
            bit_depth,
            pixel_format,
            PlaneSize::new(frame_size.width as usize, frame_size.height as usize)?,
            visible,
        )?
        .with_storage_luma_size(PlaneSize::new(mi_cols * 4, mi_rows * 4)?)?;
        let sb_h4 = block::frame_superblock_h4(partition.seq_sb_size(), frame_is_intra);
        let motion_layout = MotionFieldLayout::new(mi_rows, mi_cols, sb_h4)
            .ok_or(DecodeHeaderStateError::InvalidInterTileConstructionState)?;
        Ok(Self {
            frame_size,
            info,
            mi_rows,
            mi_cols,
            sb_h4,
            motion_layout,
            frame_is_intra,
            is_switch: core.frame_type == Some(FrameType::Switch),
        })
    }

    pub(crate) const fn frame_size(self) -> FrameSize {
        self.frame_size
    }

    pub(crate) const fn info(self) -> DecodedFrameInfo {
        self.info
    }

    pub(crate) const fn mi_dimensions(self) -> (usize, usize) {
        (self.mi_rows, self.mi_cols)
    }

    pub(crate) const fn sb_h4(self) -> usize {
        self.sb_h4
    }

    pub(crate) const fn motion_layout(self) -> MotionFieldLayout {
        self.motion_layout
    }

    pub(crate) const fn frame_is_intra(self) -> bool {
        self.frame_is_intra
    }

    pub(crate) fn motion_field_header(self, hints: &[Option<u32>]) -> TemporalMotionField {
        let size = self.info.coded_luma_size();
        let mut field = TemporalMotionField::metadata_only(
            self.motion_layout,
            !self.frame_is_intra,
            (size.width(), size.height()),
            hints,
        );
        field.set_switch(self.is_switch);
        field
    }

    pub(crate) fn new_motion_field(
        self,
        reference_order_hints: &[Option<u32>],
        cell_pool: Option<Arc<crate::support::decode_buffers::TemporalCellPool>>,
    ) -> Option<TemporalMotionField> {
        let coded_size = self.info.coded_luma_size();
        let mut field = TemporalMotionField::new_with_metadata_in(
            self.mi_rows,
            self.mi_cols,
            !self.frame_is_intra,
            (coded_size.width(), coded_size.height()),
            reference_order_hints,
            cell_pool,
        )?;
        field.set_band_rows8(self.motion_layout.band_rows8());
        field.set_switch(self.is_switch);
        Some(field)
    }
}

#[expect(clippy::too_many_arguments)]
pub(super) fn derive_inter_walk_prologue<'payload>(
    candidate: &DecodePlannedObu,
    bytes: SourceBytes<'payload>,
    core: &FrameHeaderCore,
    sequence: &SequenceHeader,
    options: &DecodeOptions,
    reference: &ReferenceMetadata,
    bit_depth: BitDepth,
    geometry: FrameDecodeGeometry,
    initial_cdf_storage: Option<&mut Option<Arc<FrameCdfSubset>>>,
    payload_scratch: &mut crate::bitstream::tile_payload::TilePayloadScratch,
) -> Result<InterWalkPrologue<'payload>> {
    let offset = candidate.offset();
    let initial_cdfs = if let Some(storage) = initial_cdf_storage {
        resolve_initial_frame_cdfs_reusing(core, sequence, reference, candidate, offset, storage)?
    } else {
        resolve_initial_frame_cdfs(core, sequence, reference, Some(candidate), offset)?
    };
    let frame_size = geometry.frame_size();
    let frame_width = frame_size.width;
    let frame_height = frame_size.height;
    let intra_header = core.inter.is_none() && geometry.frame_is_intra();
    let (num_total_refs, ref_frame_idx, interpolation_filter, block_reference_select, kind) =
        if intra_header {
            (
                0,
                RefIdxBuf::default(),
                splot_core::headers::frame::InterpolationFilter::Eighttap,
                false,
                crate::pipeline::TileFactsKind::Intra,
            )
        } else {
            let inter = core
                .inter
                .as_ref()
                .ok_or(DecodeHeaderStateError::MissingInterControlRegion)?;
            let tail = core
                .inter_tail
                .as_ref()
                .ok_or(DecodeHeaderStateError::MissingInterTail)?;
            let num_total_refs = inter
                .num_total_refs
                .filter(|count| *count <= 7)
                .ok_or(DecodeHeaderStateError::InvalidInterReferenceMap)?;
            if inter.ref_frame_idx.len() != num_total_refs as usize {
                return Err(DecodeHeaderStateError::InvalidInterReferenceMap.into());
            }
            let interpolation_filter = inter
                .interpolation_filter
                .ok_or(DecodeHeaderStateError::MissingInterpolationFilter)?;
            (
                num_total_refs,
                inter.ref_frame_idx.clone(),
                interpolation_filter,
                tail.reference_select,
                crate::pipeline::TileFactsKind::Inter,
            )
        };
    let tile_plan = crate::pipeline::derive_tile_plan_with(
        candidate,
        bytes,
        sequence,
        core,
        options,
        kind,
        Some(&initial_cdfs),
        payload_scratch,
    )?;
    let tile_size = tile_plan
        .work_units()
        .iter()
        .map(crate::bitstream::tile_payload::DecodeTileWorkUnit::tile_size)
        .fold(0, u64::max);
    ensure_runtime_limits(
        options.limits(),
        frame_width,
        frame_height,
        tile_size,
        bit_depth,
        sequence.general.chroma_format_idc,
    )?;
    let quantization = core.quantization_params.as_ref().ok_or_else(|| {
        unsupported_at(
            "inter_missing_base_q",
            offset,
            "minimal inter residual decode requires a parsed base_q_idx",
            SPEC_HEADER,
        )
    })?;
    let quantizer_deltas = required_inter_quantizer_deltas(sequence, quantization)?;
    let setup = FilterSinkSetup {
        luma_width: frame_width as usize,
        luma_height: frame_height as usize,
        bit_depth,
        gdf_reference: (!intra_header).then(|| {
            crate::filters::gdf::GdfReferenceContext::from_reference_list(
                core.display_order_hint().unwrap_or(0),
                ref_frame_idx.as_slice(),
                &reference.ref_order_hint,
            )
        }),
        cfl_ds_filter_index: sequence
            .intra
            .as_ref()
            .map_or(0, |intra| intra.cfl_ds_filter_index),
        disable_loopfilters_across_tiles: sequence
            .filter
            .is_some_and(|filter| filter.disable_loopfilters_across_tiles),
        deblock_quant_deltas: crate::pipeline::deblock_quant_deltas(sequence, core),
    };
    Ok(InterWalkPrologue {
        tile_plan,
        setup,
        facts: InterBlockFacts {
            geometry,
            frame_interpolation_filter: interpolation_filter,
            num_total_refs: num_total_refs as usize,
            reference_select: block_reference_select,
            num_same_ref_compound: sequence
                .inter
                .as_ref()
                .map_or(0, |seq_inter| seq_inter.num_same_ref_compound)
                .min(u8::try_from(num_total_refs).unwrap_or(u8::MAX)),
            luma_use_tcq: core
                .lossless_info
                .as_ref()
                .is_some_and(|lossless| lossless.allow_tcq),
            residual_use_ddt: !intra_header
                && sequence
                    .transform_quant_entropy
                    .as_ref()
                    .is_some_and(|tq| tq.enable_inter_ddt),
        },
        ref_frame_idx,
        quantizer_deltas,
    })
}

pub(super) fn required_inter_quantizer_deltas(
    sequence: &SequenceHeader,
    quantization: &splot_core::headers::frame::QuantizationParams,
) -> Result<QuantizerDeltas> {
    effective_quantizer_deltas(sequence, quantization)
        .ok_or_else(|| DecodeHeaderStateError::MissingSequenceTransformQuantEntropy.into())
}

/// Whether one frame's walk can run as an entropy pass now and a deferred
/// reconstruction later.
///
/// Inter tile groups and key frames split; a multi-tile frame parses its
/// tiles one after another and numbers their units in frame superblock order.
/// Every other frame keeps the fused walk.
#[must_use]
pub(crate) fn splittable_inter_frame(obu_type: ObuType, core: &FrameHeaderCore) -> bool {
    use splot_core::headers::frame::FrameHeaderParseStatus;
    (match core.status {
        FrameHeaderParseStatus::InterHeaderComplete => matches!(
            obu_type,
            ObuType::LeadingTileGroup
                | ObuType::RegularTileGroup
                | ObuType::Switch
                | ObuType::RasFrame
        ),
        FrameHeaderParseStatus::IntraHeaderComplete => {
            matches!(obu_type, ObuType::ClosedLoopKey | ObuType::OpenLoopKey)
        }
        _ => false,
    }) && core.frame_is_intra.is_some()
        && !super::bru_inactive_frame(core)
}

/// One inter frame whose entropy pass is done and whose reconstruction is
/// still owed.
///
/// Everything reconstruction reads is owned here. Entropy products publish to
/// the canonical `PipelineFrame`, while the reference update records header
/// metadata before reconstruction runs after the next frame's entropy pass.
pub(crate) struct DeferredInterWalk {
    parse: InterFrameParse,
    parse_progress: Arc<super::ParseProgress>,
    payload_scratch: crate::bitstream::tile_payload::TilePayloadScratch,
}

/// The half of an inter walk that is settled before the § 8.2 pass reads its
/// first unit, so the scheduled reconstruction can be built while the pass runs.
pub(crate) struct InterWalkEarly<T: ReconSample> {
    pub(crate) core: Arc<FrameHeaderCore>,
    pub(crate) motion: MotionFieldHandle,
    pub(crate) workspace: Option<CurrentFrameWorkspace<T>>,
    pub(crate) setup: FilterSinkSetup,
    pub(crate) sequence: Arc<SequenceHeader>,
    pub(crate) reference: Arc<InterReferenceState<T>>,
    pub(crate) ref_frame_idx: RefIdxBuf,
    pub(crate) quantizer: FrameQuantizerSnapshot,
    pub(crate) parse_progress: Arc<super::ParseProgress>,
    pub(crate) params: block::TileWalkParams,
    pub(crate) prelude: block::TemporalPrelude,
    pub(crate) motion_field: super::find_mv_stack::TemporalMotionField,
    /// The frame records' deblock storage, which the frontier fills from the
    /// records the parse publishes.
    pub(crate) deblock: Option<crate::filters::deblock::OwnedDeblockRecords>,
    /// Recycled lossless grid storage for frames with a lossless segment when
    /// deblock streams records incrementally.
    pub(crate) lossless_cells: Option<[Vec<bool>; 2]>,
}

pub(crate) struct InterFrameStart<'payload, T: ReconSample> {
    pub(crate) records: FrameFilterRecords,
    pub(crate) candidate: DecodePlannedObu,
    pub(crate) core: Arc<FrameHeaderCore>,
    pub(crate) sequence: Arc<SequenceHeader>,
    pub(crate) options: &'payload DecodeOptions,
    pub(crate) reference: Box<InterReferenceState<T>>,
    pub(crate) bit_depth: BitDepth,
    pub(crate) geometry: FrameDecodeGeometry,
    pub(crate) motion: MotionFieldHandle,
    pub(crate) parse_progress: Arc<super::ParseProgress>,
    pub(crate) quantizer: FrameQuantizerSnapshot,
    pub(crate) products: FrameProductWriters,
}

impl<T: ReconSample> InterFrameStart<'_, T> {
    pub(crate) fn run(
        self,
        unit: UnitBytes,
        reusable: &mut block::ScheduledTileWorkspace<T>,
    ) -> Result<(InterWalkEarly<T>, PendingInterWalk)> {
        let Self {
            mut records,
            candidate,
            core,
            sequence,
            options,
            reference,
            bit_depth,
            geometry,
            motion,
            parse_progress,
            quantizer,
            mut products,
        } = self;
        let _scopes = quantizer.install_frame();
        let mut payload_scratch = core::mem::take(&mut reusable.payload);
        let (mut work_units, setup, facts, ref_frame_idx, quantizer_deltas, workspace) = {
            let view = unit.view();
            let prologue = derive_inter_walk_prologue(
                &candidate,
                view,
                &core,
                &sequence,
                options,
                &reference,
                bit_depth,
                geometry,
                Some(reusable.initial_cdfs()),
                &mut payload_scratch,
            )
            .and_then(|mut prologue| {
                let valid = (0..prologue.tile_plan.work_units().len()).all(|index| {
                    prologue
                        .tile_plan
                        .tile_mut(index)
                        .is_some_and(|(bytes, tile)| {
                            let span = tile.tile_byte_span();
                            view.get(span.start.get(), span.end().get())
                                .is_some_and(|own| core::ptr::eq(own, bytes))
                        })
                });
                if !valid {
                    prologue.tile_plan.retire_into(&mut payload_scratch);
                    return Err(block::invalid_inter_tile_scheduling_state());
                }
                let workspace = scheduled_recon_band(
                    core.intrabc,
                    geometry.info(),
                    parse_progress.kernels(),
                    &mut reusable.recon_band,
                )?;
                Ok((prologue, workspace))
            });
            let (
                InterWalkPrologue {
                    mut tile_plan,
                    setup,
                    facts,
                    ref_frame_idx,
                    quantizer_deltas,
                },
                workspace,
            ) = match prologue {
                Ok(prologue) => prologue,
                Err(error) => {
                    reusable.payload = payload_scratch;
                    return Err(error);
                }
            };
            (
                tile_plan.take_work_units(),
                setup,
                facts,
                ref_frame_idx,
                quantizer_deltas,
                workspace,
            )
        };
        let _quantizer_delta_scope = FrameQuantizerDeltasScope::install(quantizer_deltas);
        let quantizer = FrameQuantizerSnapshot::capture();
        let prepared = (|| {
            let block_setup = super::block::derive_inter_block_setup(
                &work_units,
                &sequence,
                &core,
                options,
                facts,
                ref_frame_idx.as_slice(),
                &reference,
                true,
                None,
                &mut products,
                core::mem::take(&mut records.cdef_grid_values),
            )?;
            motion.publish_metadata(block_setup.motion_field_metadata());
            let (parse_setup, params, prelude, motion_field) = block_setup.split();
            records.bru_modes.clone_from(&params.bru_modes);
            block::publish_tile_geometry(&work_units, &params, &parse_progress)?;
            let parser = InterFrameParser::new(parse_setup, work_units.len());
            let identities = reusable.install_identities(core, *reference)?;
            Ok((identities, parser, params, prelude, motion_field))
        })();
        let ((core, reference), parser, params, prelude, motion_field) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                if let Some(band) = workspace {
                    reusable.recon_band = Some(band);
                }
                crate::bitstream::tile_payload::retire_work_units(
                    &mut work_units,
                    &mut payload_scratch,
                );
                reusable.payload = payload_scratch;
                return Err(error);
            }
        };
        let previous_segment_ids = super::previous_segment_handle(&core, &reference).cloned();
        let deblock_active = core
            .deblocking_filter_params
            .is_some_and(|filter| filter.apply_deblocking_filter != [false; 4]);
        let has_lossless = core
            .lossless_info
            .as_ref()
            .is_some_and(|lossless| lossless.has_lossless_segment);
        let lossless_cells =
            (deblock_active && has_lossless).then(|| core::mem::take(&mut records.lossless_cells));
        let early = InterWalkEarly {
            core: Arc::clone(&core),
            motion: motion.clone(),
            workspace,
            setup,
            sequence: Arc::clone(&sequence),
            reference,
            ref_frame_idx,
            quantizer: quantizer.clone(),
            parse_progress: Arc::clone(&parse_progress),
            params,
            prelude,
            motion_field,
            deblock: deblock_active.then(|| {
                crate::filters::deblock::OwnedDeblockRecords::take_from(&mut records, true)
            }),
            lossless_cells,
        };
        let pending = PendingInterWalk {
            unit,
            work_units,
            records,
            core,
            sequence: Arc::clone(&sequence),
            previous_segment_ids,
            parse_progress: Arc::clone(&parse_progress),
            parser,
            quantizer,
            products,
            payload_scratch,
            sb_h4: geometry.sb_h4().max(1),
            mi_cols: geometry.mi_dimensions().1,
        };
        Ok((early, pending))
    }
}

/// Splitting the walk here lets the frame build its reconstruction batches
/// from the published prologue before the pass reads its first unit, so the
/// batches exist -- and can claim units -- while the pass runs. The pass owns
/// everything it reads, so it runs as its own row on any worker. It holds no
/// sample: the pass compiles once for every bit depth.
pub(crate) struct PendingInterWalk {
    unit: UnitBytes,
    work_units: Vec<DecodeTileWorkUnit>,
    records: FrameFilterRecords,
    core: Arc<FrameHeaderCore>,
    sequence: Arc<SequenceHeader>,
    previous_segment_ids: Option<SegmentIdMapHandle>,
    parse_progress: Arc<super::ParseProgress>,
    parser: InterFrameParser,
    quantizer: FrameQuantizerSnapshot,
    products: FrameProductWriters,
    payload_scratch: crate::bitstream::tile_payload::TilePayloadScratch,
    sb_h4: usize,
    mi_cols: usize,
}

impl PendingInterWalk {
    /// Parses superblock units in `chunk_units` batches while `continue_parsing`
    /// holds, returning whether entropy has ended.
    pub(crate) fn parse_units_while(
        &mut self,
        chunk_units: core::num::NonZeroUsize,
        continue_parsing: impl FnMut() -> bool,
    ) -> Result<bool> {
        let _quantizer_scopes = self.quantizer.install_frame();
        let view = self.unit.view();
        let parsed = self
            .work_units
            .first_mut()
            .ok_or_else(block::invalid_inter_tile_scheduling_state)
            .and_then(|tile| {
                let span = tile.tile_byte_span();
                let tile_bytes = view
                    .get(span.start.get(), span.end().get())
                    .ok_or_else(block::invalid_inter_tile_scheduling_state)?;
                self.parser.parse_chunks_while(
                    tile,
                    tile_bytes,
                    &self.sequence,
                    &self.core,
                    self.previous_segment_ids.as_ref(),
                    &self.parse_progress,
                    chunk_units,
                    continue_parsing,
                )
            });
        if parsed.is_err() {
            self.parse_progress.fail();
        }
        parsed
    }

    /// Finalizes entropy products after the last parsed unit.
    pub(crate) fn finish(mut self) -> Result<DeferredInterWalk> {
        let _quantizer_scopes = self.quantizer.install_frame();
        let parse = match self.parser.finish(
            &mut self.work_units,
            self.records,
            &self.core,
            self.previous_segment_ids.as_ref(),
            &self.parse_progress,
            self.products,
        ) {
            Ok(parse) => parse,
            Err(error) => {
                self.parse_progress.fail();
                return Err(error);
            }
        };
        crate::bitstream::tile_payload::retire_work_units(
            &mut self.work_units,
            &mut self.payload_scratch,
        );
        Ok(DeferredInterWalk {
            parse,
            parse_progress: self.parse_progress,
            payload_scratch: self.payload_scratch,
        })
    }

    pub(crate) fn tiles(&self) -> usize {
        self.work_units.len()
    }

    /// Hands each tile to its own scheduler row.
    pub(crate) fn into_tile_jobs(mut self) -> Result<TileParseJobs> {
        let mut tiles = Vec::new();
        tiles
            .try_reserve_exact(self.work_units.len())
            .map_err(|_| inter_allocation!("inter tile parse rows"))?;
        let (sb_h4, mi_cols) = (self.sb_h4, self.mi_cols);
        tiles.extend(self.work_units.drain(..).map(|tile| {
            let chunk_units = tile_chunk_units(tile.mi_col_range(), mi_cols, sb_h4);
            Mutex::new(Some(TileJobSlot::Unstarted(tile, chunk_units)))
        }));
        Ok(TileParseJobs {
            tiles,
            rest: RwLock::new(Some(TileWalkRest {
                unit: self.unit,
                parser: self.parser,
                work_units: self.work_units,
                records: self.records,
                products: self.products,
                payload_scratch: self.payload_scratch,
            })),
            core: self.core,
            sequence: self.sequence,
            previous_segment_ids: self.previous_segment_ids,
            parse_progress: self.parse_progress,
            quantizer: self.quantizer,
        })
    }
}

pub(crate) fn tile_chunk_units(
    cols: core::ops::Range<u32>,
    mi_cols: usize,
    sb_h4: usize,
) -> core::num::NonZeroUsize {
    let sb_cols = (cols.end as usize)
        .min(mi_cols)
        .saturating_sub(cols.start as usize)
        .div_ceil(sb_h4.max(1));
    core::num::NonZeroUsize::new(sb_cols).unwrap_or(core::num::NonZeroUsize::MIN)
}

enum TileJobSlot {
    Unstarted(DecodeTileWorkUnit, core::num::NonZeroUsize),
    Paused(
        DecodeTileWorkUnit,
        core::num::NonZeroUsize,
        block::PausedTile,
    ),
    Done(DecodeTileWorkUnit),
}

/// Outcome of one scheduled tile parse step.
#[expect(
    clippy::large_enum_variant,
    reason = "transient return value from parse_tile; FrameDone is moved immediately into deferred"
)]
pub(crate) enum TileParseOutcome {
    Paused,
    TileDone,
    FrameDone(DeferredInterWalk),
}

/// A multi-tile frame's § 8.2 pass as one scheduler row per tile. Every tile
/// starts from the frame's initial CDFs with its own symbol decoder and
/// above contexts (§ 8.2.2), so the tiles parse at once; the row that ends
/// the last tile merges them in tile order and saves the CDFs (§ 8.2.4).
pub(crate) struct TileParseJobs {
    tiles: Vec<Mutex<Option<TileJobSlot>>>,
    rest: RwLock<Option<TileWalkRest>>,
    core: Arc<FrameHeaderCore>,
    sequence: Arc<SequenceHeader>,
    previous_segment_ids: Option<SegmentIdMapHandle>,
    parse_progress: Arc<super::ParseProgress>,
    quantizer: FrameQuantizerSnapshot,
}

struct TileWalkRest {
    unit: UnitBytes,
    parser: InterFrameParser,
    work_units: Vec<DecodeTileWorkUnit>,
    records: FrameFilterRecords,
    products: FrameProductWriters,
    payload_scratch: crate::bitstream::tile_payload::TilePayloadScratch,
}

impl TileParseJobs {
    pub(crate) fn len(&self) -> usize {
        self.tiles.len()
    }

    #[cfg(test)]
    pub(crate) fn initial_chunk_units(&self, index: usize) -> Option<usize> {
        match self.tiles.get(index)?.lock().as_ref()? {
            TileJobSlot::Unstarted(_, chunk_units) => Some(chunk_units.get()),
            TileJobSlot::Paused(..) | TileJobSlot::Done(_) => None,
        }
    }

    /// Releases the shared bitstream unit and remaining tile jobs after a failure.
    pub(crate) fn fail(&self) {
        self.rest.write().take();
        for slot in &self.tiles {
            slot.lock().take();
        }
    }

    /// Steps tile `index` while `continue_parsing` holds; the row that finishes
    /// the last tile returns [`TileParseOutcome::FrameDone`].
    pub(crate) fn parse_tile(
        &self,
        index: usize,
        continue_parsing: impl FnMut() -> bool,
    ) -> Result<TileParseOutcome> {
        let parsed = self.parse_one(index, continue_parsing);
        if parsed.is_err() {
            self.parse_progress.fail();
        }
        parsed
    }

    fn parse_one(
        &self,
        index: usize,
        continue_parsing: impl FnMut() -> bool,
    ) -> Result<TileParseOutcome> {
        let invalid = block::invalid_inter_tile_scheduling_state;
        let _quantizer_scopes = self.quantizer.install_frame();
        let slot = self.tiles.get(index).ok_or_else(invalid)?;
        let taken = slot.lock().take().ok_or_else(invalid)?;
        let (tile, chunk_units, step) = match taken {
            TileJobSlot::Unstarted(mut tile, chunk_units) => {
                let span = tile.tile_byte_span();
                let (unit, open) = {
                    let guard = self.rest.read();
                    let rest = guard.as_ref().ok_or_else(invalid)?;
                    (
                        rest.unit.clone(),
                        rest.parser.open_tile(&tile, &self.parse_progress),
                    )
                };
                let step = open.and_then(|open| {
                    let view = unit.view();
                    let bytes = view
                        .get(span.start.get(), span.end().get())
                        .ok_or_else(invalid)?;
                    open.parse_chunks_while(
                        &mut tile,
                        bytes,
                        &self.sequence,
                        &self.core,
                        self.previous_segment_ids.as_ref(),
                        &self.parse_progress,
                        (index, self.tiles.len()),
                        chunk_units,
                        continue_parsing,
                    )
                });
                drop(unit);
                (tile, chunk_units, step)
            }
            TileJobSlot::Paused(mut tile, chunk_units, paused) => {
                let span = tile.tile_byte_span();
                let unit = {
                    let guard = self.rest.read();
                    guard.as_ref().ok_or_else(invalid)?.unit.clone()
                };
                let step = {
                    let view = unit.view();
                    let bytes = view
                        .get(span.start.get(), span.end().get())
                        .ok_or_else(invalid)?;
                    paused.parse_chunks_while(
                        &mut tile,
                        bytes,
                        &self.sequence,
                        &self.core,
                        self.previous_segment_ids.as_ref(),
                        &self.parse_progress,
                        chunk_units,
                        continue_parsing,
                    )
                };
                drop(unit);
                (tile, chunk_units, step)
            }
            TileJobSlot::Done(_) => return Err(invalid()),
        };
        match step? {
            block::TileParseStep::Paused(paused) => {
                let guard = self.rest.read();
                if guard.is_none() {
                    return Err(invalid());
                }
                *slot.lock() = Some(TileJobSlot::Paused(tile, chunk_units, paused));
                Ok(TileParseOutcome::Paused)
            }
            block::TileParseStep::Finished(parsed) => {
                let mut rest = self.rest.write();
                let Some(rest_inner) = rest.as_mut() else {
                    return Err(invalid());
                };
                *slot.lock() = Some(TileJobSlot::Done(tile));
                if !rest_inner.parser.keep_tile(index, parsed)? {
                    return Ok(TileParseOutcome::TileDone);
                }
                let TileWalkRest {
                    unit: _,
                    mut parser,
                    mut work_units,
                    mut records,
                    products,
                    mut payload_scratch,
                } = rest.take().ok_or_else(invalid)?;
                drop(rest);
                for slot in &self.tiles {
                    match slot.lock().take() {
                        Some(TileJobSlot::Done(tile)) => work_units.push(tile),
                        _ => return Err(invalid()),
                    }
                }
                parser.merge_tiles(&work_units, &self.parse_progress, &mut records)?;
                let parse = parser.finish(
                    &mut work_units,
                    records,
                    &self.core,
                    self.previous_segment_ids.as_ref(),
                    &self.parse_progress,
                    products,
                )?;
                crate::bitstream::tile_payload::retire_work_units(
                    &mut work_units,
                    &mut payload_scratch,
                );
                Ok(TileParseOutcome::FrameDone(DeferredInterWalk {
                    parse,
                    parse_progress: Arc::clone(&self.parse_progress),
                    payload_scratch,
                }))
            }
        }
    }
}

impl DeferredInterWalk {
    pub(crate) fn publish_products(&mut self) -> Result<()> {
        self.parse.publish_products()
    }
    /// Hands the scheduled frontier the filter state the pass settles last.
    pub(crate) fn attach_filters<T: ReconSample>(
        self,
        pending: block::PendingFilterAttach<T>,
        reconstruction: &block::ScheduledTileRecon<T>,
        filter_shell: crate::filters::wienerns_lr::recon::OwnedFilterShell<T>,
        reused_ccso: [Option<&crate::filters::ccso::CcsoUnitGrid>; 3],
    ) -> Result<()> {
        reconstruction.restore_payload_scratch(self.payload_scratch)?;
        self.parse.attach_filters(
            pending,
            reconstruction,
            &self.parse_progress,
            filter_shell,
            reused_ccso,
        )
    }
}

impl<T: ReconSample> InterWalkEarly<T> {
    /// Runs the temporal prelude and builds the scheduled reconstruction,
    /// which is everything the § 8.2 pass does not have to have finished for.
    pub(crate) fn prepare_scheduled(
        self,
        decode_scratch: InterDecodeScratch<T>,
        reusable: &mut block::ScheduledTileWorkspace<T>,
        temporal: &mut Arc<super::find_mv_stack::TemporalMvContext>,
        workers: Arc<block::InterReconScratchPool<T>>,
        progress: Arc<crate::pipeline::frame_progress::FrameProgress<T>>,
    ) -> Result<(block::ScheduledTileRecon<T>, block::PendingFilterAttach<T>)> {
        let Self {
            core,
            motion,
            workspace,
            setup,
            sequence,
            reference,
            ref_frame_idx,
            quantizer,
            parse_progress,
            params,
            prelude,
            motion_field,
            deblock,
            lossless_cells,
        } = self;
        let _quantizer_scopes = quantizer.install_frame();
        let (reconstruction, pending) = block::prepare_scheduled_recon(
            decode_scratch,
            reusable,
            temporal,
            workers,
            setup,
            progress,
            sequence,
            core,
            ref_frame_idx,
            reference,
            workspace,
            motion,
            &parse_progress,
            &params,
            prelude,
            motion_field,
            deblock,
            lossless_cells,
        )?;
        Ok((reconstruction, pending))
    }
}

fn scheduled_recon_band<T: ReconSample>(
    intrabc: Option<splot_core::headers::frame::IntrabcParams>,
    info: DecodedFrameInfo,
    kernels: splot_recon::KernelSelection,
    spare: &mut Option<CurrentFrameWorkspace<T>>,
) -> Result<Option<CurrentFrameWorkspace<T>>> {
    if !block::global_intrabc_enabled(intrabc) {
        *spare = None;
        return Ok(None);
    }
    Ok(Some(CurrentFrameWorkspace::new_band(
        info,
        kernels,
        info.storage_luma_size().height(),
        spare.take(),
    )?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use splot_core::headers::frame::IntrabcParams;
    use splot_recon::{KernelSelection, PlaneRect};

    #[test]
    fn non_global_intrabc_scheduled_inter_skips_band_workspace_allocation() {
        let info = DecodedFrameInfo::new(
            OutputIndex::new(0),
            BitDepth::Eight,
            PixelFormat::Yuv420,
            PlaneSize::new(64, 64).expect("size"),
            PlaneRect::new(0, 0, 64, 64).expect("rect"),
        )
        .expect("info");
        let mut spare: Option<CurrentFrameWorkspace<u8>> = None;

        let local_only = IntrabcParams {
            allow_intrabc: true,
            allow_global_intrabc: Some(false),
            allow_local_intrabc: Some(true),
            change_bvp_drl: None,
            max_bvp_drl_bits_minus_1: None,
        };
        assert!(
            scheduled_recon_band(None, info, KernelSelection::default(), &mut spare)
                .expect("none intrabc")
                .is_none()
        );
        assert!(
            scheduled_recon_band(
                Some(local_only),
                info,
                KernelSelection::default(),
                &mut spare
            )
            .expect("local intrabc")
            .is_none()
        );

        let global = IntrabcParams {
            allow_global_intrabc: Some(true),
            ..local_only
        };
        let band = scheduled_recon_band(Some(global), info, KernelSelection::default(), &mut spare)
            .expect("global intrabc")
            .expect("global intrabc allocates full band");
        assert_eq!(band.info(), info);
    }
}
