// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame-unit role mapping, tile-group checks, and § 7.23 reference-frame state tracking.

use std::borrow::Cow;

use splot_core::headers::frame::{SavedGlobalMotionOrderHints, SavedGlobalMotionParams};
use splot_core::headers::sequence::MAX_REF_FRAMES;

use super::*;

fn core_output_class(core: Option<&FrameHeaderCore>) -> Option<bool> {
    let core = core?;
    match (core.immediate_output_frame, core.implicit_output_frame) {
        (Some(immediate), Some(implicit)) => Some(immediate || implicit),
        (Some(true), _) | (_, Some(true)) => Some(true),
        _ => None,
    }
}

fn frame_seg_role(
    obu_type: ObuType,
    is_first_tile_group: Option<bool>,
    output: Option<bool>,
) -> SegRole {
    match obu_type {
        ObuType::LeadingSef | ObuType::RegularSef => SegRole::SefFrame,
        ObuType::BridgeFrame => SegRole::BridgeFrame { output },
        ObuType::LeadingTip | ObuType::RegularTip => SegRole::TipFrame { output },
        _ if obu_type.is_tile_group() => SegRole::TileFrame {
            is_first_tile_group,
            output,
        },
        _ => SegRole::Padding,
    }
}

impl ValidatorContext {
    pub(super) fn prelim_seg_role_for_frame(
        obu_type: ObuType,
        is_first_tile_group: Option<bool>,
    ) -> SegRole {
        frame_seg_role(obu_type, is_first_tile_group, None)
    }

    pub(super) fn seg_role_for(&self, obu: &ObuEnvelope<'_>, frame: &ObservedFrame) -> SegRole {
        match obu.header.obu_type {
            ObuType::ContentInterpretation => SegRole::ContentInterpretation,
            ObuType::MultiFrameHeader => SegRole::MultiFrameHeader,
            ObuType::BufferRemovalTiming => SegRole::BufferRemovalTiming,
            ObuType::QuantizationMatrix => SegRole::QuantizationMatrix,
            ObuType::FilmGrain => SegRole::FilmGrain,
            ObuType::MetadataShort | ObuType::MetadataGroup => SegRole::Metadata {
                is_suffix: metadata_is_suffix(obu),
            },
            ObuType::BridgeFrame => SegRole::BridgeFrame {
                output: self.bridge_output_class(obu),
            },
            t => frame_seg_role(
                t,
                frame.is_first_tile_group,
                core_output_class(frame.core.as_ref()),
            ),
        }
    }

    fn active_sequence_for(&self, xlayer: ExtendedLayerId) -> Option<&SequenceHeader> {
        let seq_id = self.active_sequence_by_xlayer[usize::from(xlayer.get())]?;
        self.hls.sequence_header(xlayer, seq_id)
    }

    fn bridge_output_class(&self, obu: &ObuEnvelope<'_>) -> Option<bool> {
        Some(
            self.active_sequence_for(obu.header.extended_layer_id)?
                .general
                .single_picture_header_flag,
        )
    }

    pub(super) fn frame_is_first_tile_group(obu: &ObuEnvelope<'_>) -> Option<bool> {
        obu.header
            .obu_type
            .is_tile_group()
            .then(|| obu.payload.first().map(|&byte| (byte & 0x80) != 0))
            .flatten()
    }

    pub(super) fn celu_role_for(obu: &ObuEnvelope<'_>) -> CeluRole {
        match obu.header.obu_type {
            ObuType::LayerConfigurationRecord => CeluRole::LayerConfigurationRecord,
            ObuType::OperatingPointSet => CeluRole::OperatingPointSet,
            ObuType::AtlasSegment => CeluRole::AtlasSegment,
            ObuType::SequenceHeader => CeluRole::SequenceHeader,
            ObuType::ContentInterpretation => CeluRole::ContentInterpretation,
            ObuType::BufferRemovalTiming
            | ObuType::QuantizationMatrix
            | ObuType::FilmGrain
            | ObuType::MetadataShort
            | ObuType::MetadataGroup
            | ObuType::MultiFrameHeader => CeluRole::FrameInterior,
            _ => CeluRole::Padding,
        }
    }

    pub(super) fn frame_celu_facts(
        &self,
        obu: &ObuEnvelope<'_>,
        core: Option<&FrameHeaderCore>,
        boundary: Option<FrameBoundary>,
    ) -> (FrameFacts, Option<u32>) {
        let obu_type = obu.header.obu_type;
        let type_decided = if obu_type == ObuType::BridgeFrame {
            self.bridge_output_class(obu)
        } else {
            type_decided_output(obu_type)
        };
        let (flag_output, order_hint, bits) = core.map_or((None, None, None), |core| {
            let bits = self
                .active_sequence_for(obu.header.extended_layer_id)
                .and_then(|seq| seq.inter.as_ref())
                .map(|inter| u32::from(inter.order_hint_bits));
            (core_output_class(Some(core)), core.order_hint_lsb, bits)
        });
        (
            FrameFacts {
                obu_type,
                boundary: boundary.unwrap_or(FrameBoundary::OpensNewUnit),
                output: type_decided.or(flag_output),
                order_hint,
                order_hint_bits: bits,
                leadingness: frame_leadingness(obu_type),
            },
            bits,
        )
    }
}

pub(super) fn tile_group_structure_checks(
    obu: &ObuEnvelope<'_>,
    reader: &mut BitReader<'_>,
    layout: TileGroupLayout,
    tile_size_bytes_field: Option<u32>,
    is_first: bool,
    report: &mut ValidationReport,
) {
    let mut err = |rule, sec, msg| report.err(rule, sec, obu.offset, msg);
    let num_tiles = layout.num_tiles;
    let Ok(structure) = parse_tile_group_structure(reader, layout, obu.payload.len() as u64) else {
        err(
            "tile-group/byte-alignment-zero-bit",
            "6.2.4",
            "the §5.19 tile_group_obu() byte_alignment() padding contains a non-zero zero_bit (§6.2.4 requires every alignment bit to be 0)".to_owned(),
        );
        return;
    };
    if structure.outcome == TileGroupStructureOutcome::Truncated {
        err(
            "tile-group/truncated-structure",
            "6.2.1",
            "the OBU payload ends inside the §5.19 tile_group_obu() structure (tile_start_and_end_present_flag / tg_start / tg_end / byte_alignment) before it could be read; the §6.2.1 OBU payload must contain every mandatory tile-group syntax element".to_owned(),
        );
        return;
    }
    let (s, e) = (structure.tg_start, structure.tg_end);
    if is_first && structure.tile_start_and_end_present_flag && s != 0 {
        err(
            "tile-group/first-tg-start-not-zero",
            "6.18",
            format!(
                "the first tile group codes tg_start={s}, but §6.18 requires tg_start to equal TileNum at tile_group_payload, which is 0 for the first tile group of the coded frame (§5.19 mirror :3956)"
            ),
        );
    }
    if e < s {
        err(
            "tile-group/tg-end-before-tg-start",
            "6.18",
            format!(
                "the tile group codes tg_end={e} < tg_start={s}, but §6.18 requires tg_end to be greater than or equal to tg_start"
            ),
        );
    }
    if structure.tile_start_and_end_present_flag && num_tiles > 0 && e >= num_tiles {
        err(
            "tile-group/tg-end-out-of-range",
            "6.18",
            format!(
                "the tile group codes tg_end={e}, which exceeds NumTiles-1={} (§6.18: tg_end is a zero-based tile index and the last tile group's tg_end is NumTiles-1)",
                num_tiles - 1
            ),
        );
    }
    if e >= s && (num_tiles == 0 || e < num_tiles) {
        tile_group_framing_checks(obu, &structure, tile_size_bytes_field, report);
    }
}

pub(super) fn tile_group_framing_checks(
    obu: &ObuEnvelope<'_>,
    structure: &splot_core::headers::tile_group::TileGroupStructure,
    tile_size_bytes_field: Option<u32>,
    report: &mut ValidationReport,
) {
    let (Some(header_bytes), Some(payload_size)) = (structure.header_bytes, structure.payload_size)
    else {
        return;
    };
    let tile_size_bytes = match tile_size_bytes_field {
        Some(tsb) if (1..=4).contains(&tsb) => tsb,
        None if structure.tg_end == structure.tg_start => 1,
        _ => return,
    };
    let start = usize::try_from(header_bytes).unwrap_or(usize::MAX);
    let end = usize::try_from(header_bytes.saturating_add(payload_size)).unwrap_or(usize::MAX);
    let Some(defect) = obu
        .payload
        .get(start..end.min(obu.payload.len()))
        .and_then(|region| {
            check_tile_group_framing(
                region,
                structure.tg_start,
                structure.tg_end,
                tile_size_bytes,
                false,
            )
        })
    else {
        return;
    };
    let anchor = ByteOffset::new(
        obu.payload_offset()
            .get()
            .saturating_add(header_bytes)
            .saturating_add(defect.size_field_offset()),
    );
    let (rule, sec, msg) = match defect {
        TileFramingDefect::SizeFieldTruncated {
            tile_num,
            available,
            ..
        } => (
            "tile-payload/size-field-truncated",
            "5.20.1",
            format!(
                "the §5.20.1 tile_group_payload() size field for TileNum={tile_num} is truncated: tile_size_minus_1 le(TileSizeBytes={tile_size_bytes}) needs {tile_size_bytes} bytes but only {available} remain in the payload region (§4.11.5 reads exactly TileSizeBytes bytes; §6.2.1 the OBU payload must contain every mandatory tile syntax element)"
            ),
        ),
        TileFramingDefect::TileSizeOverflowsPayload {
            tile_num,
            tile_size,
            tile_size_bytes: tsb,
            remaining,
            ..
        } => (
            "tile-payload/tile-size-overflows-payload",
            "5.20.1",
            format!(
                "the §5.20.1 tile_group_payload() framing for TileNum={tile_num} overflows the payload region: tileSize={tile_size} + TileSizeBytes={tsb} exceeds the {remaining} bytes still available, so the bookkeeping sz -= tileSize + TileSizeBytes (mirror :8571) would go negative"
            ),
        ),
        TileFramingDefect::ZeroSizeTile { tile_num, .. } => (
            "tile-payload/zero-size-tile",
            "8.2.4",
            format!(
                "the §5.20.1 tile_group_payload() framing gives TileNum={tile_num} a zero-size coded tile: init_symbol(0) starts SymbolMaxBits at -15 (§8.2.2, mirror 08:87) and the counter only decreases, so the §8.2.4 exit_symbol() requirement SymbolMaxBits >= -14 (mirror 08:342) can never be satisfied"
            ),
        ),
        _ => return,
    };
    report.err(rule, sec, anchor, msg);
}

pub(super) fn frame_tile_info_checks(
    t: &TileInfo,
    obu: &ObuEnvelope<'_>,
    report: &mut ValidationReport,
) {
    let mut err = |rule, msg| report.err(rule, "6.17.7.2", obu.offset, msg);
    for (val, max, name, max_name, rule) in [
        (
            t.tile_cols,
            MAX_TILE_COLS,
            "TileCols",
            "MAX_TILE_COLS",
            "frame-header/tile-cols-out-of-range",
        ),
        (
            t.tile_rows,
            MAX_TILE_ROWS,
            "TileRows",
            "MAX_TILE_ROWS",
            "frame-header/tile-rows-out-of-range",
        ),
    ] {
        if val > max {
            err(
                rule,
                format!(
                    "tile_info() derives {name} {val}, which must be less than or equal to {max_name} ({max})"
                ),
            );
        }
    }
    if u64::from(t.context_update_tile_id) >= u64::from(t.tile_cols) * u64::from(t.tile_rows) {
        err(
            "frame-header/context-update-tile-id-out-of-range",
            format!(
                "context_update_tile_id {} must be less than TileCols * TileRows ({} * {})",
                t.context_update_tile_id, t.tile_cols, t.tile_rows
            ),
        );
    }
}

pub(super) fn frame_ccso_params_checks(
    ccso: &CcsoParams,
    obu: &ObuEnvelope<'_>,
    report: &mut ValidationReport,
) {
    for (plane, params) in ccso.planes.iter().enumerate() {
        if params.ccso_ext_filter == Some(7) {
            report.err("frame-header/ccso-ext-filter-reserved", "6.17.7.8", obu.offset, format!(
                "ccso_ext_filter for plane {plane} is 7, which is the reserved value §6.17.7.8 forbids"
            ));
        }
        if let Some(max_band_log2) = params.ccso_max_band_log2
            && (1u32 << u32::from(max_band_log2)) > CCSO_BAND_NUM
        {
            report.err("frame-header/ccso-max-band-out-of-range", "6.17.7.8", obu.offset, format!(
                "ccso_max_band_log2 for plane {plane} is {max_band_log2}, so 1 << ccso_max_band_log2 == {} exceeds CCSO_BAND_NUM ({CCSO_BAND_NUM})",
                1u32 << u32::from(max_band_log2)
            ));
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct ReferenceStateTracker {
    layers: [Option<Box<ReferenceHeaderState>>; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum FrameRefUpdate {
    Refresh {
        clk_reset: Option<usize>,
        restrict_switch: Option<(EmbeddedLayerId, MLayerPresenceMap)>,
        refresh_frame_flags: u32,
        is_key_or_switch: bool,
        facts: RefSlotFacts,
        saved_gm: Box<(SavedGlobalMotionOrderHints, SavedGlobalMotionParams)>,
    },
    SefNoUpdate,
    PoisonAll,
}

impl ReferenceStateTracker {
    pub(super) fn apply(
        &mut self,
        header: ObuHeader,
        first_picture_in_tu: bool,
        update: &FrameRefUpdate,
    ) {
        let layer =
            self.layers[usize::from(header.extended_layer_id.get())].get_or_insert_default();
        match update {
            FrameRefUpdate::Refresh {
                clk_reset,
                restrict_switch,
                refresh_frame_flags,
                is_key_or_switch,
                facts,
                saved_gm,
            } => {
                if let Some(n) = *clk_reset {
                    layer.clk_reset(n);
                }
                if let Some((mlayer, presence)) = *restrict_switch {
                    layer.restrict_for_switch(mlayer, presence);
                }
                layer.apply_refresh(*refresh_frame_flags, *is_key_or_switch, *facts);
                layer.set_saved_gm(
                    *refresh_frame_flags,
                    *is_key_or_switch,
                    saved_gm.0,
                    saved_gm.1,
                );
                if clk_reset.is_none() {
                    layer.note_open_loop_frame(
                        header.embedded_layer_id,
                        header.obu_type,
                        first_picture_in_tu,
                        *refresh_frame_flags,
                    );
                }
            }
            FrameRefUpdate::SefNoUpdate => {}
            FrameRefUpdate::PoisonAll => layer.poison_all(),
        }
    }

    pub(super) fn layer(&self, xlayer: ExtendedLayerId) -> Option<&ReferenceHeaderState> {
        self.layers[usize::from(xlayer.get())].as_deref()
    }

    pub(super) fn prepare_for_frame(
        &mut self,
        xlayer: ExtendedLayerId,
        obu_type: ObuType,
        first_picture_in_tu: bool,
    ) {
        if let Some(layer) = self.layers[usize::from(xlayer.get())].as_deref_mut() {
            layer.prepare_for_frame(obu_type, first_picture_in_tu);
        }
    }

    pub(super) fn slot(&self, xlayer: ExtendedLayerId, idx: usize) -> RefSlotState {
        self.layer(xlayer)
            .map_or(RefSlotState::Unknown, |l| l.slot(idx))
    }

    pub(super) fn known_for(&self, xlayer: ExtendedLayerId) -> Option<&ReferenceHeaderState> {
        self.layer(xlayer).filter(|l| !l.has_unknown_active_slots())
    }
}

impl ValidatorContext {
    pub(super) fn observe_reference_state(
        &mut self,
        obu: &ObuEnvelope<'_>,
        first_picture_in_tu: bool,
        core: Option<&FrameHeaderCore>,
        boundary: Option<FrameBoundary>,
        report: &mut ValidationReport,
    ) {
        match boundary {
            None | Some(FrameBoundary::ContinuesUnit) => {}
            Some(FrameBoundary::OpensNewUnit) => {
                self.commit_pending_ref_update();
                self.reference_state.prepare_for_frame(
                    obu.header.extended_layer_id,
                    obu.header.obu_type,
                    first_picture_in_tu,
                );
                self.reference_state_checks(obu, core, report);
                let update = self.derive_ref_update(obu, core);
                self.pending_ref_update = Some((obu.header, first_picture_in_tu, update));
            }
            Some(FrameBoundary::Ambiguous) => {
                self.commit_pending_ref_update();
                self.pending_ref_update =
                    Some((obu.header, first_picture_in_tu, FrameRefUpdate::PoisonAll));
            }
        }
    }

    pub(super) fn commit_pending_ref_update(&mut self) {
        if let Some((header, first_picture_in_tu, update)) = self.pending_ref_update.take() {
            self.reference_state
                .apply(header, first_picture_in_tu, &update);
        }
    }

    fn effective_ref_state<'a>(
        &'a self,
        obu: &ObuEnvelope<'_>,
        core: &FrameHeaderCore,
    ) -> Option<Cow<'a, ReferenceHeaderState>> {
        let xlayer = obu.header.extended_layer_id;
        let layer = self.reference_state.layer(xlayer)?;
        Some(
            self.active_sequence_for(xlayer)
                .map_or(Cow::Borrowed(layer), |seq| {
                    layer.with_switch_restriction(
                        core,
                        obu.header.embedded_layer_id,
                        seq.general.mlayer_dependency_map.presence_map(),
                    )
                }),
        )
    }

    pub(super) fn derive_ref_update(
        &self,
        obu: &ObuEnvelope<'_>,
        core: Option<&FrameHeaderCore>,
    ) -> FrameRefUpdate {
        let Some(core) = core.filter(|c| {
            matches!(
                c.status,
                FrameHeaderParseStatus::IntraHeaderComplete
                    | FrameHeaderParseStatus::InterHeaderComplete
                    | FrameHeaderParseStatus::ShowExistingFrameComplete
            )
        }) else {
            return FrameRefUpdate::PoisonAll;
        };
        if core.show_existing_frame == Some(true) {
            return FrameRefUpdate::SefNoUpdate;
        }
        let xlayer = obu.header.extended_layer_id;
        (|| -> Option<FrameRefUpdate> {
            let (base_q_idx, delta_q_u_ac, delta_q_v_ac) =
                ReferenceHeaderState::effective_quantizer(
                    self.effective_ref_state(obu, core).as_deref(),
                    core,
                )?;
            let (frame_type, size) = (core.frame_type?, core.frame_size?);
            let (num_total_refs, saved_order_hints, saved_gm_params) =
                core.saved_global_motion_state();
            let facts = RefSlotFacts {
                order_hint: core.order_hint?,
                order_hint_lsb: core.order_hint_lsb?,
                width: size.width,
                height: size.height,
                base_q_idx,
                delta_q_u_ac,
                delta_q_v_ac,
                implicit_output_frame: core.implicit_output_frame?,
                immediate_output_frame: core.immediate_output_frame?,
                frame_type,
                long_term_id: core.long_term_id.and_then(|id| u32::try_from(id).ok()),
                lr_frame_filter_class_counts: RefSlotFacts::lr_class_counts(
                    core.lr_params.as_ref(),
                ),
                mlayer_id: obu.header.embedded_layer_id.get(),
                tlayer_id: obu.header.temporal_layer_id.get(),
                num_total_refs,
            };
            let seq = self.active_sequence_for(xlayer);
            let clk_reset = (core.starts_cvs && obu.header.obu_type == ObuType::ClosedLoopKey)
                .then(|| {
                    seq.and_then(|s| s.inter.as_ref())
                        .map_or(MAX_REF_FRAMES, |inter| usize::from(inter.num_ref_frames))
                });
            let restrict_switch = (frame_type == FrameType::Switch
                && core.restricted_prediction_switch == Some(true))
            .then_some(seq)
            .flatten()
            .map(|s| {
                (
                    obu.header.embedded_layer_id,
                    s.general.mlayer_dependency_map.presence_map(),
                )
            });
            Some(FrameRefUpdate::Refresh {
                clk_reset,
                restrict_switch,
                refresh_frame_flags: core.refresh_frame_flags?,
                is_key_or_switch: clk_reset.is_some() || is_key_or_switch(frame_type),
                facts,
                saved_gm: Box::new((saved_order_hints, saved_gm_params)),
            })
        })()
        .unwrap_or(FrameRefUpdate::PoisonAll)
    }

    pub(super) fn reference_state_checks(
        &self,
        obu: &ObuEnvelope<'_>,
        core: Option<&FrameHeaderCore>,
        report: &mut ValidationReport,
    ) {
        let Some(core) = core else {
            return;
        };
        let xlayer = obu.header.extended_layer_id;
        let mut err = |rule, sec, msg| report.err(rule, sec, obu.offset, msg);
        if core.show_existing_frame == Some(true)
            && let Some(idx) = core.frame_to_show_map_idx
            && self.reference_state.slot(xlayer, idx as usize) == RefSlotState::Invalid
        {
            err(
                "frame-header/show-existing-frame-invalid-slot",
                "6.17.2",
                format!(
                    "show-existing-frame references reference slot frame_to_show_map_idx {idx}, but the §7.23 reference-frame buffer state proves RefValid[{idx}] == 0 (the slot was invalidated by a CLK reset and not refreshed since)"
                ),
            );
        }
        let Some(inter) = core.inter.as_ref() else {
            return;
        };
        if let Some(&idx) = inter
            .ref_frame_idx
            .iter()
            .find(|&&idx| self.reference_state.slot(xlayer, idx as usize) == RefSlotState::Invalid)
        {
            err(
                "frame-header/ref-frame-idx-invalid-slot",
                "6.17.2",
                format!("inter frame ref_frame_idx names invalid reference slot {idx}"),
            );
        }
        if let Some(size) = core.frame_size
            && let Some(detail) = inter.ref_frame_idx.iter().find_map(|&idx| {
                let RefSlotState::Valid(f) = self.reference_state.slot(xlayer, idx as usize) else {
                    return None;
                };
                let axes = [
                    ("Width", "width", size.width, f.width),
                    ("Height", "height", size.height, f.height),
                ];
                axes.iter()
                    .find_map(|&(u, l, c, r)| {
                        let two = c.saturating_mul(2);
                        (two < r).then(|| format!("2*Frame{u} ({two}) < RefFrame{u}[{idx}] ({r}) — an inter frame may upscale a reference by at most 2x in {l}"))
                    })
                    .or_else(|| {
                        axes.iter().find_map(|&(u, l, c, r)| {
                            let max = r.saturating_mul(16);
                            (c > max).then(|| format!("Frame{u} ({c}) > 16*RefFrame{u}[{idx}] ({max}) — an inter frame may downscale a reference by at most 16x in {l}"))
                        })
                    })
            })
        {
            err("frame-header/ref-frame-scale-ratio", "6.17.2", format!("inter frame reference scaling is out of range: {detail} (§6.17.2 requires every ref_frame_idx[i] reference to satisfy FrameWidth/16 <= RefFrameWidth <= 2*FrameWidth and likewise for height, once the frame size is determined)"));
        }
        if inter.use_bru == Some(true)
            && let Some(bru_ref) = inter.bru_ref
            && let Some(&idx) = inter.ref_frame_idx.get(bru_ref as usize)
        {
            if let Some(size) = core.frame_size
                && let RefSlotState::Valid(facts) = self.reference_state.slot(xlayer, idx as usize)
                && (facts.width != size.width || facts.height != size.height)
            {
                err(
                    "frame-header/bru-ref-frame-size-mismatch",
                    "6.17.2",
                    format!(
                        "BRU frame {}x{} does not match bru_ref={bru_ref} slot {idx} dimensions {}x{}",
                        size.width, size.height, facts.width, facts.height
                    ),
                );
            }
            if let Some(refresh_frame_flags) = inter.refresh_frame_flags
                && idx < u32::BITS
                && (refresh_frame_flags & (1u32 << idx)) == 0
            {
                err(
                    "frame-header/bru-ref-refresh-flag-unset",
                    "6.17.2",
                    format!(
                        "BRU frame refresh_frame_flags {refresh_frame_flags:#x} does not set bru_ref={bru_ref} slot {idx}"
                    ),
                );
            }
        }
        if obu.header.obu_type == ObuType::RasFrame
            && let Some(layer) = self.reference_state.layer(xlayer)
            && let Some((idx, slot_lt)) = inter.ref_frame_idx.iter().find_map(|&idx| {
                let lt = layer.slot_long_term_id(idx as usize)?;
                (!lt.is_some_and(|id| core.ref_long_term_ids.contains(&id))).then_some((idx, lt))
            })
        {
            let desc = slot_lt.map_or_else(
                || "RefLongTermId -1 (not a long-term reference frame)".to_owned(),
                |id| format!("RefLongTermId {id}"),
            );
            err(
                "frame-header/ras-ref-long-term-id-not-in-use",
                "6.17.2",
                format!(
                    "OBU_RAS_FRAME ref_frame_idx selects reference slot {idx} whose modeled {desc} is not in the frame's ref_long_term_id list {:?} (§6.17.2: long_term_id_in_use(RefLongTermId[ref_frame_idx[i]]) must equal 1 — a RAS frame may reference only long-term frames it lists)",
                    core.ref_long_term_ids
                ),
            );
        }
        if inter
            .tip_frame_mode
            .is_some_and(|mode| mode != TipFrameMode::Disabled)
            && let Some(order_hint) = core.order_hint
            && let Some(state) = self.effective_ref_state(obu, core)
            && let Some([(past_slot, past), (future_slot, future)]) =
                state.tip_reference_pair(order_hint, &inter.ref_frame_idx)
            && !past.is_motion_field_eligible_by_frame_type()
            && !future.is_motion_field_eligible_by_frame_type()
        {
            err(
                "frame-header/tip-ref-pair-ineligible-frame-type",
                "7.9",
                format!(
                    "TIP frame has no inter-eligible reference in its ClosestPast (slot {past_slot}, {}) / ClosestFuture (slot {future_slot}, {}) pair (§7.9 / §7.10.1 requires is_ref_motion_field_eligible_by_frame_type for at least one of the two — neither KEY_FRAME nor INTRA_ONLY_FRAME)",
                    past.frame_type.label(),
                    future.frame_type.label(),
                ),
            );
        }
    }
}
