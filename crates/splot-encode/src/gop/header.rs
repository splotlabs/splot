// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The frame-level tools, frame headers and OBUs of the planned frames.

use crate::encoder_syntax::{EncoderReferences, SharedRecon};
use crate::frame::{SourceFrame, by_depth};
use crate::headers::{
    BruFrameParams, EncodedFrameHeader, EncoderHeaderError, EncoderStreamParams, FrameFilmGrain,
    FrameFilterParams, FrameTiles, InterFrameParams, KeyFrameTxParams, ShowExistingFrameOptions,
    SwitchFrameParams, build_hidden_key_frame_header, build_inter_frame_header,
    build_intra_only_frame_header, build_key_frame_header, build_open_loop_key_frame_header,
    build_tip_output_frame_header, encode_inter_frame_obu_with_bru, encode_key_frame_temporal_unit,
    encode_show_existing_frame_obu_in_xlayer, encode_temporal_delimiter_obu,
    encode_tip_output_frame_obu,
};
use splot_core::headers::frame::{
    FrameHeaderCore, FrameSize, InterpolationFilter, REFS_PER_FRAME, TipGlobalMv, TxMode,
};
use splot_core::headers::sequence::SequenceHeader;
use splot_core::tile::{MAX_TILE_COLS, MAX_TILE_ROWS, TileStarts};
use splot_core::types::{ExtendedLayerId, TemporalLayerId};
use splot_recon::{BitDepth, PlaneId, ReconSample};

use crate::config::{Config, TileLayout};
use crate::error::{Error, Result, coding};
use crate::preset::{FrameKind, PresetContext, PresetParams};
use crate::rate_control::FrameType;
use crate::tpl::FrameImportance;

use super::{GopFrame, ShowExistingFlags, SwitchKind};

/// The frame tile layout of `config` and `preset` over the frames of the
/// sequence of `params` and `view`:
/// an explicit layout gets the start of each listed size, and one more
/// column or row when the sizes end inside the frame.
pub(crate) fn frame_tiles(
    config: &Config,
    preset: &PresetParams,
    (params, view): (&EncoderStreamParams, &SequenceHeader),
) -> Result<FrameTiles> {
    let refused = |reason| Error::InvalidTiles {
        tiles: Box::new(config.tiles.clone()),
        reason,
    };
    let (cols_log2, rows_log2) = config
        .tiles
        .uniform_log2(preset.auto_tiles, (params.width, params.height));
    let base = FrameTiles {
        cols_log2,
        rows_log2,
        middle_cdf_update_tile: preset.cdf_update_tile == 1,
        reuse_tile_info: preset.seq_tile_info < 3,
        ..FrameTiles::default()
    };
    let tiles = match &config.tiles {
        TileLayout::Auto | TileLayout::Uniform { .. } => base,
        TileLayout::Explicit { widths, heights } => {
            let sb = 4 * splot_core::tile::num_4x4_blocks_wide(params.sb_size);
            let axis = |sizes: &[u32], frame: u32, max: u32| {
                let sbs = frame.next_multiple_of(8).div_ceil(sb);
                let mut starts = TileStarts::default();
                let mut start = 0u32;
                for &size in core::iter::once(&0).chain(sizes) {
                    start = start.saturating_add(size);
                    if start < sbs {
                        if starts.len() == max as usize {
                            return Err(refused("more than 64 tile columns or rows"));
                        }
                        starts
                            .push(start)
                            .ok_or(refused("more than 64 tile columns or rows"))?;
                    } else if start > sbs {
                        return Err(refused("tiles beyond the frame edge"));
                    }
                }
                Ok(starts)
            };
            FrameTiles {
                explicit: Some([
                    axis(widths, params.width, MAX_TILE_COLS)?,
                    axis(heights, params.height, MAX_TILE_ROWS)?,
                ]),
                ..base
            }
        }
    };
    tiles
        .check(view)
        .map_err(|_| refused("a layout that tile_params() does not code (§ 5.18.7.3)"))?;
    for &denominator in &config.resize_schedule {
        if denominator != 8 {
            let (w, h) = crate::config::scale_dimensions(config.width, config.height, denominator);
            tiles
                .check_for_size(view, FrameSize::new(w, h))
                .map_err(|_| {
                    refused("a layout that tile_params() does not code for a scheduled resize")
                })?;
        }
    }
    Ok(tiles)
}

/// The frame-level tool choices of `preset` in `context` for a frame at
/// `qindex`, on the 8-bit scale: the transform parameters, whether inter frames code compound and skip-mode
/// blocks, whether their motion vectors are eighth-pel, whether they take
/// temporal motion vectors, whether they code switchable interpolation
/// filters, their TIP weight, whether they force integer vectors, their
/// `opfl_refine_type`, and the `tiles`.
pub(crate) fn frame_tools(
    (preset, context): (&PresetParams, PresetContext),
    tiles: &FrameTiles,
    qindex: u32,
) -> FrameTools {
    (
        adaptive_tx_params(preset, context, qindex),
        preset.compound_candidates > 0,
        (
            !preset.integer_mv
                && preset.subpel_depth == 3
                && preset.eighth_pel_max_qindex > 0
                && qindex <= u32::from(preset.eighth_pel_max_qindex),
            preset.mv_prediction,
            preset.interp_filter_search > 0,
            (preset.tip > 0 && preset.mv_prediction).then_some(TipFrameChoice {
                weight: TIP_EQUAL_WEIGHT,
                hole_fill: preset.tip_hole_fill && !preset.tip_hole_fill_choose,
            }),
            preset.integer_mv,
            match (
                preset.opfl,
                preset.opfl_refine_all,
                preset.opfl_refine_choose,
            ) {
                (_, _, true) if preset.compound_candidates > 0 => REFINE_SWITCHABLE,
                (_, _, true) | (false, _, false) => REFINE_NONE,
                (true, false, false) => REFINE_SWITCHABLE,
                (true, true, false) => REFINE_ALL,
            },
            preset.warp > 0,
            [None; REFS_PER_FRAME],
            preset.global_motion_predict,
            preset.explicit_refs.checked_sub(1).filter(|&refs| refs > 0),
        ),
        *tiles,
    )
}

/// Frame-level TIP parameters: `tip_global_wtd_index` and `allow_tip_hole_fill`
/// (§ 5.18.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TipFrameChoice {
    pub(crate) weight: u8,
    pub(crate) hole_fill: bool,
}

/// `(qindex, TipGlobalMv, TipInterpFilter, TIP deblocking)` of a
/// `TIP_FRAME_AS_OUTPUT` frame; see [`GopFrame::tip_output_unit`].
pub(crate) type TipOutputChoice = (u32, TipGlobalMv, Option<InterpolationFilter>, bool);

/// `opfl_refine_type` `REFINE_NONE` (§ 3): no compound optical-flow refinement.
pub(crate) const REFINE_NONE: u8 = 0;

/// `opfl_refine_type` `REFINE_SWITCHABLE` (§ 3): compound blocks code
/// `use_optflow`.
pub(crate) const REFINE_SWITCHABLE: u8 = 1;

/// `opfl_refine_type` `REFINE_ALL` (§ 3): every compound block that allows
/// it refines with optical flow.
pub(crate) const REFINE_ALL: u8 = 2;

/// `tip_global_wtd_index` of `Tip_Weighting_Factor` 8 (`CWP_EQUAL`), the
/// plain average of the two TIP references (§ 7.13.3.1).
const TIP_EQUAL_WEIGHT: u8 = 0;

/// `(tx, compound, (high_precision_mv, use_ref_frame_mvs,
/// switchable_interp_filter, tip, force_integer_mv,
/// opfl_refine_type, warp, global_motion, global_motion_predict,
/// explicit_refs), tiles)` of [`frame_tools`].
pub(crate) type FrameTools = (
    KeyFrameTxParams,
    bool,
    (
        bool,
        bool,
        bool,
        Option<TipFrameChoice>,
        bool,
        u8,
        bool,
        [Option<[i32; 6]>; REFS_PER_FRAME],
        bool,
        Option<u8>,
    ),
    FrameTiles,
);

/// A temporal delimiter (when `sef_flags.opens_temporal_unit`), the prefix
/// `metadata` OBUs and the `OBU_REGULAR_SEF`, or the `OBU_LEADING_SEF` when
/// `sef_flags.leading`, that outputs `slot`, with the explicit `order_hint`
/// when given, and the film grain of `film_grain`, in the temporal layer
/// `tlayer` of the frame it shows; with `multi_frame_header` it codes
/// `cur_mfh_id = 1`.
pub(crate) fn show_existing_unit(
    view: &SequenceHeader,
    slot: u32,
    order_hint: Option<u32>,
    (film_grain, multi_frame_header, sef_flags, metadata): (
        Option<FrameFilmGrain>,
        bool,
        ShowExistingFlags,
        &[u8],
    ),
    (xlayer, tlayer): (ExtendedLayerId, TemporalLayerId),
) -> Result<Vec<u8>> {
    let mut unit = if sef_flags.opens_temporal_unit {
        encode_temporal_delimiter_obu().map_err(header_error)?
    } else {
        Vec::new()
    };
    unit.extend_from_slice(metadata);
    let options = ShowExistingFrameOptions {
        multi_frame_header,
        leading: sef_flags.leading,
        xlayer,
        tlayer,
    };
    unit.extend(
        encode_show_existing_frame_obu_in_xlayer(view, slot, order_hint, film_grain, options)
            .map_err(header_error)?,
    );
    Ok(unit)
}

/// The `grain_seed` of coded frame `frame_index`. Coded and show-existing
/// frames take the even and odd steps of one bijection of `0..65535`, so no
/// two output frames within 32768 of each other share a seed, and no seed is
/// zero, which would keep the § 7.21.7.2 random register at zero.
pub(crate) fn coded_grain_seed(frame_index: u64) -> u16 {
    grain_seed(frame_index.wrapping_mul(2))
}

/// The `grain_seed` of the `n`-th show-existing frame; see [`coded_grain_seed`].
pub(crate) fn shown_grain_seed(n: u64) -> u16 {
    grain_seed(n.wrapping_mul(2).wrapping_add(1))
}

fn grain_seed(step: u64) -> u16 {
    (1 + step % 65535 * 7919 % 65535) as u16
}

impl GopFrame {
    /// The frame header at `qindex` with `filters`, parsed with `refs`; an
    /// inter frame with `compound` sets `reference_select` and
    /// `skip_mode_present`. The header codes the low bits of the planned
    /// `OrderHint`, so the `OrderHint` the decoder derives must equal it.
    pub(crate) fn header(
        &self,
        view: &SequenceHeader,
        refs: &EncoderReferences,
        qindex: u32,
        filters: &FrameFilterParams,
        (tx, compound, mv_tools, tiles): FrameTools,
    ) -> Result<FrameHeaderCore> {
        self.header_with_bru(
            view,
            refs,
            qindex,
            filters,
            (tx, compound, mv_tools, tiles),
            None,
        )
    }

    /// [`Self::header`] with optional § 5.18.2 BRU parameters.
    pub(crate) fn header_with_bru(
        &self,
        view: &SequenceHeader,
        refs: &EncoderReferences,
        qindex: u32,
        filters: &FrameFilterParams,
        (tx, compound, mv_tools, tiles): FrameTools,
        bru: Option<BruFrameParams>,
    ) -> Result<FrameHeaderCore> {
        let core = match self.frame_type {
            FrameType::Key if self.open_loop => {
                let params = self.inter_params(
                    refs,
                    qindex,
                    filters,
                    (tx, compound, mv_tools, tiles),
                    ExtendedLayerId::BASE,
                    None,
                )?;
                build_open_loop_key_frame_header(view, refs.header_view(), &params)
                    .map_err(header_error)?
                    .core
            }
            FrameType::Key if !self.show_frame => {
                build_hidden_key_frame_header(view, qindex, self.order_hint, filters, tx, &tiles)
                    .map_err(header_error)?
            }
            FrameType::Key => {
                build_key_frame_header(view, qindex, self.order_hint, filters, tx, &tiles)
                    .map_err(header_error)?
            }
            FrameType::Inter => {
                let params = self.inter_params(
                    refs,
                    qindex,
                    filters,
                    (tx, compound, mv_tools, tiles),
                    ExtendedLayerId::BASE,
                    bru,
                )?;
                inter_header(view, refs, &params, self.intra_only)?.core
            }
        };
        match core.display_order_hint() {
            Some(derived) if derived == self.order_hint => Ok(core),
            derived => Err(Error::OrderHintMismatch {
                planned: self.order_hint,
                derived,
            }),
        }
    }

    /// The OBUs of the frame `core` built by [`Self::header`] with
    /// `(qindex, filters, tools)`, whose `tile_groups` tile groups carry
    /// `tiles`, after a temporal delimiter when the frame opens its temporal
    /// unit. Each random access point repeats the headers (§ 7.3.8.1).
    /// Frame metadata precedes the frame OBUs. The header uses the smallest
    /// `TileSizeBytes` that fits the tiles.
    #[cfg(test)]
    pub(crate) fn temporal_unit(
        &self,
        seq: &SequenceHeader,
        refs: &EncoderReferences,
        (qindex, filters, (tx, compound, mv_tools, layout)): (u32, &FrameFilterParams, FrameTools),
        core: &FrameHeaderCore,
        tile_data: (&[&[u8]], u32),
        obus: (&[u8], &[u8], ExtendedLayerId),
    ) -> Result<Vec<u8>> {
        self.temporal_unit_with_bru(
            seq,
            refs,
            (qindex, filters, (tx, compound, mv_tools, layout)),
            core,
            tile_data,
            obus,
            None,
        )
    }

    /// [`Self::temporal_unit`] with optional § 5.18.2 / § 5.19 BRU parameters
    /// and per-tile `bru_tile_active` flags.
    #[expect(clippy::too_many_arguments, reason = "the parts of one temporal unit")]
    pub(crate) fn temporal_unit_with_bru(
        &self,
        seq: &SequenceHeader,
        refs: &EncoderReferences,
        (qindex, filters, (tx, compound, mv_tools, layout)): (u32, &FrameFilterParams, FrameTools),
        core: &FrameHeaderCore,
        (tiles, tile_groups): (&[&[u8]], u32),
        (pre_seq_obus, key_obus, xlayer): (&[u8], &[u8], ExtendedLayerId),
        bru: Option<(BruFrameParams, &[bool])>,
    ) -> Result<Vec<u8>> {
        let longest = tiles.split_last().map_or(0, |(_, rest)| {
            rest.iter()
                .map(|tile| tile.len().saturating_sub(1))
                .max()
                .unwrap_or(0)
        });
        let size_bytes = (1..4u8).find(|&n| longest >> (8 * n) == 0).unwrap_or(4);
        let layout = FrameTiles {
            size_bytes,
            ..layout
        };
        let mut expected = core.clone();
        if let Some(info) = expected.tile_info.as_mut() {
            info.tile_size_bytes = info.tile_size_bytes.map(|_| u32::from(size_bytes));
        }
        if !self.opens_temporal_unit && self.is_random_access() {
            return Err(Error::Unsupported {
                what: "a random access point after another frame of its temporal unit",
            });
        }
        if self.frame_type == FrameType::Key {
            let tools = (tx, compound, mv_tools, layout);
            let core = self.header(seq, refs, qindex, filters, tools)?;
            return encode_key_frame_temporal_unit(
                seq,
                &core,
                true,
                (tiles, tile_groups),
                (pre_seq_obus, key_obus),
                xlayer,
            )
            .map_err(header_error);
        }
        let header = inter_header(
            seq,
            refs,
            &self.inter_params(
                refs,
                qindex,
                filters,
                (tx, compound, mv_tools, layout),
                xlayer,
                bru.map(|(params, _)| params),
            )?,
            self.intra_only,
        )?;
        if header.core != expected {
            return Err(Error::Unsupported {
                what: "an inter frame header that changed after coding",
            });
        }
        let mut unit = if self.is_random_access() {
            crate::headers::encode_access_prefix(seq, true, pre_seq_obus, xlayer)
                .map_err(header_error)?
        } else if self.opens_temporal_unit {
            encode_temporal_delimiter_obu().map_err(header_error)?
        } else {
            Vec::new()
        };
        unit.extend_from_slice(key_obus);
        unit.extend(
            encode_inter_frame_obu_with_bru(
                &header,
                tiles,
                tile_groups,
                bru.map(|(_, actives)| actives),
            )
            .map_err(header_error)?,
        );
        Ok(unit)
    }

    /// Builds and serializes a whole-frame inactive BRU temporal unit
    /// (`use_bru = 1, bru_inactive = 1`, § 5.18.2 / § 5.19) updating `bru_slot`.
    #[cold]
    #[inline(never)]
    pub(crate) fn bru_inactive_unit(
        &self,
        view: &SequenceHeader,
        refs: &EncoderReferences,
        bru_slot: u32,
        (qindex, tx): (u32, KeyFrameTxParams),
        (key_obus, xlayer): (&[u8], ExtendedLayerId),
    ) -> Result<(FrameHeaderCore, Vec<u8>)> {
        let probe = InterFrameParams {
            base_q_idx: qindex,
            order_hint: self.order_hint,
            refresh_frame_flags: self.refresh_frame_flags,
            show_frame: self.show_frame,
            primary_slot: self.primary_slot,
            leading: self.leading,
            tlayer: self.tlayer,
            mlayer: self.mlayer,
            xlayer,
            tx,
            ..InterFrameParams::default()
        };
        let probed = inter_header(view, refs, &probe, false)?;
        let bru_ref = probed
            .core
            .inter
            .as_ref()
            .and_then(|inter| {
                let count = inter.num_total_refs.unwrap_or(0) as usize;
                inter
                    .ref_frame_idx
                    .iter()
                    .take(count)
                    .zip(inter.order_hints.iter())
                    .position(|(&slot, &hint)| {
                        slot == bru_slot
                            && hint != splot_core::headers::frame::RESTRICTED_ORDER_HINT
                    })
            })
            .and_then(|pos| u32::try_from(pos).ok())
            .ok_or(Error::Unsupported {
                what: "BRU reference slot absent from reference list",
            })?;
        let params = InterFrameParams {
            bru: Some(BruFrameParams {
                bru_ref,
                inactive: true,
            }),
            ..probe
        };
        let header = inter_header(view, refs, &params, false)?;
        if header.core.display_order_hint() != Some(self.order_hint) {
            return Err(Error::OrderHintMismatch {
                planned: self.order_hint,
                derived: header.core.display_order_hint(),
            });
        }
        let mut unit = if self.opens_temporal_unit {
            encode_temporal_delimiter_obu().map_err(header_error)?
        } else {
            Vec::new()
        };
        unit.extend_from_slice(key_obus);
        unit.extend(encode_inter_frame_obu_with_bru(&header, &[], 1, None).map_err(header_error)?);
        Ok((header.core, unit))
    }

    /// The header and OBUs of the frame as a `TIP_FRAME_AS_OUTPUT` frame with
    /// `tip` (`tip_global_wtd_index` and `allow_tip_hole_fill`), the film grain
    /// of `film_grain` and the chroma of the plane quantizer deltas
    /// `plane_delta_q` over the reference map `ref_frame_idx` references,
    /// after a temporal delimiter when the frame opens its temporal unit and
    /// the prefix `metadata` OBUs; `tip_output` is its
    /// `(qindex, TipGlobalMv, TipInterpFilter, TIP deblocking)`, the qindex
    /// coded only with `enable_tip_explicit_qp`.
    pub(crate) fn tip_output_unit(
        &self,
        view: &SequenceHeader,
        refs: &EncoderReferences,
        ref_frame_idx: &[u32],
        (tip, film_grain, plane_delta_q, frame_size): (
            TipFrameChoice,
            Option<FrameFilmGrain>,
            [i8; 3],
            Option<FrameSize>,
        ),
        (multi_frame_header, metadata, xlayer): (bool, &[u8], ExtendedLayerId),
        (qindex, mv, filter, deblocking): TipOutputChoice,
    ) -> Result<(FrameHeaderCore, Vec<u8>)> {
        let params = InterFrameParams {
            base_q_idx: qindex,
            tip_global_mv: mv,
            tip_filter: filter,
            tip_deblocking: deblocking,
            order_hint: self.order_hint,
            refresh_frame_flags: self.refresh_frame_flags,
            show_frame: self.show_frame,
            tip_weight: Some(tip.weight),
            tip_hole_fill: tip.hole_fill,
            ref_slots: self.map_slots(),
            leading: self.leading,
            tlayer: self.tlayer,
            mlayer: self.mlayer,
            xlayer,
            tx: KeyFrameTxParams {
                film_grain,
                plane_delta_q,
                multi_frame_header,
                frame_size,
                ..KeyFrameTxParams::default()
            },
            ..InterFrameParams::default()
        };
        let header =
            build_tip_output_frame_header(view, refs.header_view(), &params, ref_frame_idx)
                .map_err(header_error)?;
        if header.core.display_order_hint() != Some(self.order_hint) {
            return Err(Error::OrderHintMismatch {
                planned: self.order_hint,
                derived: header.core.display_order_hint(),
            });
        }
        let mut unit = if self.opens_temporal_unit {
            encode_temporal_delimiter_obu().map_err(header_error)?
        } else {
            Vec::new()
        };
        unit.extend_from_slice(metadata);
        unit.extend(encode_tip_output_frame_obu(&header).map_err(header_error)?);
        Ok((header.core, unit))
    }

    /// [`InterFrameParams::ref_slots`].
    fn map_slots(&self) -> Option<u32> {
        self.explicit_map.then_some(self.ref_slots)
    }

    /// The inter frame parameters; `tip_hole_fill` follows `tip` when the
    /// sequence enables `enable_tip_hole_fill` (`PresetParams::tip_hole_fill`
    /// or `PresetParams::tip_hole_fill_choose`). A RAS frame lists the
    /// long-term id that `refs` holds in its key frame's slot.
    fn inter_params(
        &self,
        refs: &EncoderReferences,
        qindex: u32,
        filters: &FrameFilterParams,
        (
            tx,
            compound,
            (
                high_precision_mv,
                use_ref_frame_mvs,
                switchable_interp_filter,
                tip,
                force_integer_mv,
                opfl_refine_type,
                warp,
                global_motion,
                global_motion_predict,
                explicit_refs,
            ),
            tiles,
        ): FrameTools,
        xlayer: ExtendedLayerId,
        bru: Option<BruFrameParams>,
    ) -> Result<InterFrameParams> {
        let switch = match self.switch {
            None => None,
            Some(SwitchKind::Switch) => Some(SwitchFrameParams::Switch),
            Some(SwitchKind::Ras) => Some(ras_params(refs, self.ref_slots)?),
            Some(SwitchKind::Restricted) => Some(SwitchFrameParams::Restricted),
        };
        Ok(InterFrameParams {
            base_q_idx: qindex,
            order_hint: self.order_hint,
            refresh_frame_flags: self.refresh_frame_flags,
            show_frame: self.show_frame,
            filters: *filters,
            tx,
            tiles,
            reference_select: compound,
            skip_mode_present: compound,
            high_precision_mv,
            use_ref_frame_mvs,
            switchable_interp_filter,
            primary_slot: self.primary_slot,
            tip_weight: tip.map(|choice| choice.weight),
            tip_global_mv: TipGlobalMv::default(),
            tip_filter: None,
            tip_deblocking: false,
            tip_hole_fill: tip.is_some_and(|choice| choice.hole_fill),
            force_integer_mv,
            opfl_refine_type,
            warp,
            global_motion,
            global_motion_predict,
            explicit_refs,
            ref_slots: self.map_slots(),
            implicit_output: self.implicit_output,
            leading: self.leading,
            switch,
            tlayer: self.tlayer,
            mlayer: self.mlayer,
            xlayer,
            bru,
        })
    }
}

/// [`choose_inter_header`] with the parameters of each `reuse_ccso` plane
/// loaded from its reference, as the decoder loads them (§ 5.18.7.12); the
/// `INTRA_ONLY_FRAME` header of `params` when `intra_only`.
fn inter_header(
    view: &SequenceHeader,
    refs: &EncoderReferences,
    params: &InterFrameParams,
    intra_only: bool,
) -> Result<EncodedFrameHeader> {
    if intra_only {
        return build_intra_only_frame_header(view, refs.header_view(), params)
            .map_err(header_error);
    }
    let mut header = choose_inter_header(view, refs, params).map_err(header_error)?;
    refs.resolve_ccso_reuse(&mut header.core)
        .map_err(header_error)?;
    Ok(header)
}

/// The inter header of `params` with an explicit `primary_ref_frame`; with
/// `choose_primary_ref_frame` the `PRIMARY_REF_CHOOSE` header instead when
/// the reference the decoder derives (§ 5.18.2) is the explicit one, which
/// keeps the CDFs and every `DerivedPrimaryRefFrame` use.
fn choose_inter_header(
    view: &SequenceHeader,
    refs: &EncoderReferences,
    params: &InterFrameParams,
) -> core::result::Result<EncodedFrameHeader, EncoderHeaderError> {
    let explicit = InterFrameParams {
        tx: KeyFrameTxParams {
            choose_primary_ref_frame: false,
            ..params.tx
        },
        ..*params
    };
    let header = build_inter_frame_header(view, refs.header_view(), &explicit)?;
    let coded = header
        .core
        .inter
        .as_ref()
        .and_then(|inter| inter.primary_ref_frame);
    if !params.tx.choose_primary_ref_frame
        || params.switch.is_some()
        || refs.chosen_primary_ref_frame(&header.core) != coded
    {
        return Ok(header);
    }
    build_inter_frame_header(view, refs.header_view(), params)
}

/// The switch fields of a RAS frame that references `ref_slots`, the key
/// frame's slot: the long-term id that `refs` holds there.
#[cold]
#[inline(never)]
fn ras_params(refs: &EncoderReferences, ref_slots: u32) -> Result<SwitchFrameParams> {
    let slot = ref_slots.trailing_zeros() as usize;
    let id = refs
        .header_view()
        .valid_facts(slot)
        .and_then(|f| f.long_term_id)
        .ok_or(Error::Unsupported {
            what: "a RAS frame whose key frame has no long-term id",
        })?;
    Ok(SwitchFrameParams::Ras { long_term_id: id })
}

fn header_error<E: std::error::Error + Send + Sync + 'static>(source: E) -> Error {
    coding("frame header")(source)
}

fn adaptive_tx_params(
    preset: &PresetParams,
    context: PresetContext,
    qindex: u32,
) -> KeyFrameTxParams {
    let mut tx = crate::tx_choice::key_frame_tx_params(preset, context);
    if qindex == 0 {
        return tx;
    }
    if tx.tx_mode == TxMode::Select
        && context.frame == FrameKind::Leaf
        && (qindex >= 193 || (preset.fast_md.at(context) >= 1 && qindex >= 176))
    {
        tx.tx_mode = TxMode::Largest;
    }
    let depth = preset.tx_type_depth.at(context);
    let keep_idtx = preset.fsc || preset.idtx_intra;
    if preset.reduced_tx_set >= 4 && depth > 0 && !keep_idtx {
        tx.reduced_tx_set = match context.frame {
            FrameKind::Key => 0,
            FrameKind::Base => {
                if qindex >= 193 && preset.fast_md.at(context) >= 1 {
                    3
                } else {
                    0
                }
            }
            FrameKind::Mid => {
                if qindex >= 180 || (depth <= 3 && qindex >= 150) {
                    3
                } else {
                    0
                }
            }
            FrameKind::Leaf => {
                if depth <= 2 && qindex >= 193 {
                    2
                } else if qindex >= 165 || depth <= 3 {
                    1
                } else if qindex >= 105 {
                    3
                } else {
                    0
                }
            }
        };
    }
    tx
}

/// Checks `plan.primary_slot` after final `qindex` (§ 5.18.7.1) and resets
/// stale cross-frame CDF initialization on extreme QP jumps (`> 128`) or large
/// luma DC shifts (`> 48 << shift`) while keeping `primary_slot` intact.
pub(crate) fn resolve_primary_ref(
    plan: &GopFrame,
    source: &SourceFrame,
    refs: &EncoderReferences,
    (qindex, bit_depth): (u32, BitDepth),
    tx: &mut KeyFrameTxParams,
) {
    let Some(slot) = plan.primary_slot else {
        return;
    };
    let header_view = refs.header_view();
    let slot_idx = usize::try_from(slot).unwrap_or(usize::MAX);
    let qp_jump = header_view
        .slot_facts_or_default(slot_idx)
        .is_some_and(|facts| facts.base_q_idx.abs_diff(qindex) > 128);
    let dc_jump = refs
        .reference_slot_frame(slot)
        .is_some_and(|ref_frame| dc_mean_jump(source, &ref_frame, bit_depth));
    if qp_jump || dc_jump {
        tx.disable_cross_frame_cdf_init = true;
    }
}

/// Returns `true` when global luma mean shifts by more than `48 << shift`
/// between `source` and reconstructed `ref_frame`.
fn dc_mean_jump(source: &SourceFrame, ref_frame: &SharedRecon, bit_depth: BitDepth) -> bool {
    let shift = bit_depth.bits().saturating_sub(8);
    let Ok(pair) = source.depth_views().zip(ref_frame.as_ref()) else {
        return false;
    };
    by_depth!(pair, (src_views, ref_decoded) => {
        let Some(src) = src_views[0] else {
            return false;
        };
        let Some(ref_plane) = ref_decoded.as_frame_ref().plane(PlaneId::Y) else {
            return false;
        };
        if ref_plane.visible_size() != src.visible_size() {
            return false;
        }
        let w = src.width();
        let h = src.height();
        let rect = ref_plane.visible_rect();
        let ref_samples = ref_plane.samples();
        let ref_stride = ref_plane.stride_samples();
        let mut src_sum = 0u64;
        let mut ref_sum = 0u64;
        let mut count = 0u64;
        for y in (0..h).step_by(4) {
            let s_row = src.row(y);
            let r_base = (rect.y() + y) * ref_stride + rect.x();
            for x in (0..w).step_by(4) {
                src_sum += u64::from(s_row[x].to_u16());
                ref_sum += u64::from(ref_samples[r_base + x].to_u16());
                count += 1;
            }
        }
        if count == 0 {
            return false;
        }
        (src_sum / count).abs_diff(ref_sum / count) > (48u64 << shift)
    })
}

/// Chooses the `context_update_tile_id` with highest lookahead complexity inside
/// tile bounds when `avg_cdf_type == 0` on multi-tile frames and `cdf_update_tile == 0`.
pub(crate) fn best_cdf_update_tile(
    tiles: &FrameTiles,
    seq: &SequenceHeader,
    frame_is_intra: bool,
    frame_size: FrameSize,
    importance: Option<FrameImportance<'_>>,
    cdf_update_tile: u8,
) -> Option<u32> {
    if cdf_update_tile != 0 {
        return None;
    }
    let tq = &seq.transform_quant_entropy;
    if tq.enable_avg_cdf && tq.avg_cdf_type != 0 {
        return None;
    }
    let importance = importance?;
    let ([cols, rows], sb_shift2) = tiles.tile_layout(seq, frame_is_intra, frame_size)?;
    if cols.count * rows.count <= 1 {
        return None;
    }
    let (imp_cols, imp_rows, side) = importance.grid;
    if imp_cols == 0 || imp_rows == 0 || side == 0 {
        return None;
    }
    let mut best = None;
    for tr in 0..rows.count {
        let y0 = (rows.starts[tr as usize] as usize) << (sb_shift2 + 2);
        let y1 = rows
            .starts
            .get(tr as usize + 1)
            .map_or(frame_size.height as usize, |&s| {
                (s as usize) << (sb_shift2 + 2)
            });
        for tc in 0..cols.count {
            let x0 = (cols.starts[tc as usize] as usize) << (sb_shift2 + 2);
            let x1 = cols
                .starts
                .get(tc as usize + 1)
                .map_or(frame_size.width as usize, |&s| {
                    (s as usize) << (sb_shift2 + 2)
                });
            let c0 = x0 / side;
            let c1 = x1.div_ceil(side).min(imp_cols);
            let r0 = y0 / side;
            let r1 = y1.div_ceil(side).min(imp_rows);
            let mut score = 0u64;
            for r in r0..r1 {
                for c in c0..c1 {
                    let block = importance.logs[r * imp_cols + c];
                    score += u64::from(block.weight.max(1)) * (u64::from(block.log2) + 1);
                }
            }
            let id = tr * cols.count + tc;
            if best.is_none_or(|(best_score, _)| score > best_score) {
                best = Some((score, id));
            }
        }
    }
    best.map(|(_, id)| id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preset::{PRESETS, ResolutionClass, SCREEN_PRESETS};
    use crate::test_support::{checked_stream, decode, encode_units, mixed_frames};
    use crate::{Config, Preset, RateControlMode};
    use splot_recon::BitDepth;

    #[test]
    fn adaptive_frame_tx_mode_and_reduced_set_respect_lossy_and_layer_rules() {
        let tiles = FrameTiles::default();
        let preset = &PRESETS[6];
        let hd_leaf = PresetContext {
            resolution: ResolutionClass::Hd,
            frame: FrameKind::Leaf,
            coeff: crate::preset::CoeffLevel::Low,
        };
        let hd_key = PresetContext {
            frame: FrameKind::Key,
            ..hd_leaf
        };
        let (key_tx, ..) = frame_tools((preset, hd_key), &tiles, 210);
        assert_eq!((key_tx.tx_mode, key_tx.reduced_tx_set), (TxMode::Select, 0));

        let (leaf_hi_tx, ..) = frame_tools((preset, hd_leaf), &tiles, 210);
        assert_eq!(leaf_hi_tx.tx_mode, TxMode::Largest);
        assert_eq!(leaf_hi_tx.reduced_tx_set, 1);

        let (leaf_lo_tx, ..) = frame_tools((preset, hd_leaf), &tiles, 80);
        assert_eq!(leaf_lo_tx.tx_mode, TxMode::Select);
        assert_eq!(leaf_lo_tx.reduced_tx_set, 0);

        let screen = &SCREEN_PRESETS[9];
        let (screen_leaf, ..) = frame_tools((screen, hd_leaf), &tiles, 210);
        assert_eq!(screen_leaf.reduced_tx_set, 0);
        assert_ne!(screen_leaf.tx_mode, TxMode::Only4x4);
    }

    #[test]
    fn dynamic_per_frame_tx_mode_and_reduced_tx_set_conform_in_multi_frame_gop() {
        let mut config = Config::new(128, 96);
        config.preset = Preset::new(6).unwrap();
        config.bit_depth = BitDepth::Eight;
        config.rate_control = RateControlMode::ConstantQp { qp: 200 };
        let frames = mixed_frames(&config, 9, 42);
        checked_stream(&config, &frames);
        let units = encode_units(&config, frames.clone());
        let stream = units.concat();
        let recon = decode(&stream);

        let preset = &PRESETS[6];
        let mut planner = crate::encoder::gop_planner(&config, preset).unwrap();
        let mut tx_modes = Vec::new();
        let mut tx_sets = Vec::new();
        let mut idx = 0usize;
        while idx < frames.len() {
            let len = planner.next_len(frames.len() - idx, true).unwrap();
            let batch = planner.plan(len).unwrap();
            for step in batch {
                if let crate::gop::GopStep::Code(item) = step {
                    let context = PresetContext {
                        resolution: ResolutionClass::of(config.width, config.height),
                        frame: crate::preset::FrameKind::of(
                            item.frame_type == FrameType::Key,
                            item.layer,
                            item.refresh_frame_flags,
                        ),
                        coeff: crate::preset::CoeffLevel::of(200),
                    };
                    let (tx, ..) = frame_tools((preset, context), &FrameTiles::default(), 200);
                    assert_ne!(tx.tx_mode, TxMode::Only4x4);
                    tx_modes.push(tx.tx_mode);
                    tx_sets.push(tx.reduced_tx_set);
                }
            }
            idx += len;
        }
        assert!(
            tx_modes.contains(&TxMode::Select) && tx_modes.contains(&TxMode::Largest),
            "tx_modes={tx_modes:?} tx_sets={tx_sets:?}"
        );
        assert!(tx_sets.contains(&0) && tx_sets.iter().any(|&s| s > 0));

        if let Some(avmdec) = std::env::var_os("SPLOT_AVM_DECODER") {
            let avm = crate::test_support::avm_decode(
                std::path::Path::new(&avmdec),
                &units,
                (128, 96),
                BitDepth::Eight,
                "adaptive_tx_gop",
            );
            assert_eq!(avm, recon);
        }
    }
}
