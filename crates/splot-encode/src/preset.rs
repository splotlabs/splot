// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Speed presets. Each preset is one column of [`PRESETS`]; encoder stages read the
//! preset's fields instead of comparing preset numbers. A [`Levels`] field
//! holds one value per [`PresetContext`] and is read with [`Levels::at`].

mod levels;
mod metadata;
mod parse;
mod screen;
mod table;
mod validate;

pub use levels::{
    CoeffLevel, FrameKind, LeafRefine, Levels, PresetContext, PresetError, ResolutionClass,
};
pub use metadata::{
    PresetField, PresetFieldShape, PresetFieldValue, PresetGroup, PresetIntegerRange,
    PresetValueKind,
};
pub use table::PRESETS;

#[cfg(test)]
use levels::{frames_high, frames_sd};
pub(crate) use screen::SCREEN_PRESETS;

use crate::error::{Error, Result};

/// Search limits of one speed preset. These are encoder policy, not AV2 syntax.
/// The presets in the field documents are those of [`PRESETS`], if they do not
/// name `SCREEN_PRESETS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresetParams {
    /// log2 of the smallest square block size searched (2 = 4x4), per frame
    /// kind. Key frames search 4xN from p0 to p6 and 8xN from p7 to p10.
    pub min_block_log2: Levels<u8>,
    /// log2 of the largest square block size searched (7 = 128x128); `8`
    /// also codes 256x256 superblocks in frames at least `sb256_min_height`
    /// tall, whose inter frames search 256x256 leaves (intra frames keep
    /// 128x128 superblocks, § 6.4.3).
    pub max_block_log2: u8,
    /// The smallest frame height, at least 64, that codes 256x256
    /// superblocks when `max_block_log2` is `8`.
    pub sb256_min_height: u16,
    /// `MaxPbAspectRatio` (§ 5.4.3), `2` or `4`: `reduce_pb_aspect_ratio`
    /// limits the leaves the partition search codes to that aspect ratio.
    /// `0`, the full set (8), in every row: a restriction removes tools.
    pub max_pb_aspect_ratio: u8,
    /// Number of luma intra modes, and of chroma modes, tried per block,
    /// best-ranked first: in key (intra) frames the intra search, in the
    /// other frame kinds the intra shortlist of a leaf in an inter frame.
    pub intra_modes: Levels<u8>,
    /// Partition search skips a block's remaining partitions once its
    /// unsplit cost does not exceed the best split cost so far, per frame
    /// kind. Off at p0.
    pub partition_early_exit: Levels<bool>,
    /// After its `NONE` trial, a block tries no other partition when the
    /// `NONE` leaf codes no coefficient, or when its distortion per sample
    /// is at most `(level * sqrt(lambda) / 16)^2` and its rate per sample
    /// at most `level / 256` bits, per frame kind; `0` is off. `1` at
    /// p0-p3, `4` at p4-p10.
    pub none_breakout: Levels<u8>,
    /// The largest log2 luma area (`log2 w + log2 h`) of a block whose
    /// `NONE` leaf with no coefficient ends the search under
    /// `none_breakout`, per frame kind; a larger skip leaf still tries the
    /// other partitions. `255` at any size. `10` (blocks under 64x32) on
    /// mid and leaf frames at p0-p7.
    pub breakout_area: Levels<u8>,
    /// A block that a second partition path reaches codes the choice its
    /// first search found, with one final trial, per frame kind: `1` when
    /// that choice is inter, `2` any choice, `0` searches it again.
    pub leaf_reuse: Levels<u8>,
    /// Rate-distortion optimized quantization. On in every row. FSC levels take
    /// it only with [`Self::palette`].
    pub rdoq: bool,
    /// RDOQ also quantizes the identity and 1D transform types outside mode
    /// trials; off, they take the deadzone quantizer.
    pub rdoq_every_type: bool,
    /// Chroma rate-distortion multiplier percentage for 4:2:0 subsampling
    /// (`25..=200`, `100` neutral). Attenuated smoothly by chroma sample
    /// density (`4:2:0` full, `4:2:2` half, `4:4:4` quarter) so chroma
    /// quantization, CCTX, and the chroma mode of the full search avoid
    /// over-spending on 4:4:4.
    pub chroma_lambda_pct: u8,
    /// Rate-distortion multiplier percentage (`25..=200`, `100` neutral).
    pub lambda_pct: u8,
    /// Parity hiding (`enable_parity_hiding`): a luma block with enough
    /// nonzero levels hides the parity of its first level in their sum. Off
    /// in every row: its gain per CPU does not beat the next slower row.
    pub parity_hiding: bool,
    /// The frames that quantize with TCQ (`allow_tcq`); they code no parity
    /// hiding. All frames of natural content; key and base frames of
    /// screen content from p0 to p7.
    pub tcq: Levels<bool>,
    /// The final trial of each leaf in the partition search runs the TCQ
    /// trellis; off, it prices TCQ blocks as plain levels and only the frame
    /// write runs the trellis.
    pub tcq_search_trellis: bool,
    /// The full mode trials, the luma transform-type search and the luma trial
    /// before the chroma search run the TCQ trellis; off, they price TCQ blocks
    /// as plain levels. On from p0 to p8. It acts on the TCQ frames only.
    pub tcq_type_trellis: bool,
    /// The candidates of a mode, transform-partition or leaf choice that
    /// get a full trial, with RDOQ and the transform-type search: `0` gives
    /// every candidate a `DCT_DCT` deadzone trial, and only a leaf's final
    /// trial and a choice between an IntraBC copy and the palette or FSC
    /// leaf that won run both; `255` gives every candidate a full trial;
    /// between, MDS1 ranks every candidate by the deadzone trial and this
    /// many of the best get the full trial (MDS2) that decides. A `fast_md`
    /// 1 search of the tree gives none, so at p3 to p5 the `4` of the key
    /// frame acts only in `leaf_refine`.
    pub full_trials: Levels<u8>,
    /// Luma transform-type search depth: depth `d` tries the first `2 * d +
    /// 1` types a block offers, most probable first. `0` codes every intra
    /// luma block with `DCT_DCT` and signals no type (`reduced_tx_set =
    /// 2`). `8` at p0 to p6. A `fast_md` 1 search of the tree tries
    /// none, so on key frames of p4 and p5 it acts only in `leaf_refine`.
    pub tx_type_depth: Levels<u8>,
    /// Luma types per block that get the exact trial: `0` tries every offered
    /// type; `k` ranks the offered types by the plain deadzone levels (error in
    /// the coefficient domain plus their frozen rate) and tries the best `k`.
    /// `1` codes the type whose coefficients cost least in the price of the
    /// first partition pass, without a trial, and looks at no other type when
    /// `DCT_DCT` costs at most ten levels. `2` for the inter frames of p6 and
    /// for the middle and leaf frames of p4 and p5, `1` at p9 and p10.
    pub tx_type_model_keep: Levels<u8>,
    /// Residual-guided luma transform-type early exit (`0..=3`): `0` disables
    /// early exit; `1` evaluates `DCT_DCT` first when offered and skips the
    /// remaining types when its quantized `eob == 0`; `2` also skips when
    /// `eob <= 1`; `3` as `2`, unless the FSC identity costs less. `3` at p7 to
    /// p10 with screen tools.
    pub tx_eob_skip: u8,
    /// `enable_chroma_dctonly` (§ 5.4.8): every chroma block takes
    /// `DCT_DCT` (§ 5.20.7.29). Off in every row: a restriction removes tools.
    pub chroma_dct_only: bool,
    /// `reduced_tx_part_set` (§ 5.4.8): a luma block with one split axis
    /// codes only the two-way transform partition (§ 5.20.6.3). Off in every row.
    pub reduced_tx_part_set: bool,
    /// The frame `reduced_tx_set` (§ 5.18.2), `0..=3`, which limits the luma
    /// types the search offers (§ 5.20.8.3). `4` in every row derives it:
    /// `2` when `tx_type_depth` is `0`, else `0`.
    pub reduced_tx_set: u8,
    /// Luma transform-partition search (`TX_MODE_SELECT`); off codes every
    /// block with its largest transform (`TX_MODE_LARGEST`). At p8 on key
    /// frames only, off from p9.
    pub tx_partition_search: Levels<bool>,
    /// Full-pel motion search radius in luma samples. The pyramid search
    /// clamps it to 32 samples at its coarsest (quarter) level, so values from
    /// 128 up search alike; the search from the seeds takes at most 8 steps
    /// of 2 samples.
    pub motion_range: Levels<u16>,
    /// Open-loop motion estimation of the lookahead: the radius of the
    /// quarter-resolution search against the adjacent frame, in quarter
    /// samples; the radius doubles for references two or more frames away,
    /// but not from `fast_md` 2 in screen content. Where that matches badly,
    /// every preset also searches 128 luma samples from a sixteenth of the
    /// resolution, which blurs text: p10 finds a page that moved by up to 96
    /// luma samples since the reference. From `fast_md` 2, a radius above 1 in
    /// natural content costs much more time.
    pub hme_range: u8,
    /// Open-loop motion estimation of the lookahead: the radius, in luma
    /// samples, of the full-resolution search around the coarse vector, less
    /// where the coarse match is good; the search around the zero vector covers
    /// half of it.
    pub me_range: u8,
    /// Open-loop seeds of the RD motion search: a leaf with lookahead motion
    /// against its reference also starts from the open-loop vectors of its
    /// square size, the parent and the four children, and when the mean
    /// open-loop SAD per sample of its square is at most this value the
    /// coarse full-pel window shrinks to one sample. `0` adds no seeds.
    pub me_seeds: u8,
    /// Compound skip by open-loop SAD: a leaf skips the compound search
    /// when one reference with lookahead motion predicts its square with a
    /// mean open-loop SAD per sample of at most this value / 16. `0` is off.
    /// Off at p0, 16 at p1 and p2, 24 at p3-p10; with screen tools 16 up to p4.
    pub compound_skip_sad: u8,
    /// Reference pruning margin, in 1/16: references whose least SAD at their
    /// lookahead, global and stack vectors exceeds
    /// `best_sad + (best_sad * margin) / 16` skip inter search and compound
    /// pairs, while always keeping the best past and best future references
    /// when available. `0` is off, but the staged search then takes 6, or 4
    /// from `fast_me` 2.
    pub hme_ref_prune: u8,
    /// `NEWMV` reference pruning, per frame kind: when a leaf has more than
    /// two references, only the two whose `GLOBALMV` and `NEARMV`
    /// candidates score lowest in MDS0 terms (luma SATD plus mode rate),
    /// and each other one within this margin, in 1/16, of the best, run the
    /// `NEWMV` search. `255` searches every reference.
    pub newmv_ref_margin: Levels<u8>,
    /// Sub-pel refinement depth: `0` full-pel, `1` half, `2` quarter, `3` eighth.
    pub subpel_depth: u8,
    /// Fast motion search level (`0..=3`), per frame kind: `0` keeps the full
    /// pyramid and 8-neighbour sub-pel search; `1` omits the half and quarter
    /// pyramids, searches from the seeds and uses 4-cardinal plus 1 winning
    /// diagonal sub-pel refinement; `2` runs a bounded 3-step small-diamond
    /// full-pel plus 4-cardinal half-pel search;
    /// in the single pass from `fast_md` 2, `1` and `2` alike add the diagonals
    /// beside the winning direction;
    /// `3` runs a 1-step full-pel cross around the best seed and at most 2
    /// half-pel probes along the winning gradient axis.
    pub fast_me: Levels<u8>,
    /// The largest frame `base_q_idx`, on the 8-bit scale of [`CoeffLevel`],
    /// that codes eighth-pel vectors when `subpel_depth` is `3`; other inter frames code quarter-pel vectors and
    /// refine to quarter samples. `0` never codes eighth-pel.
    pub eighth_pel_max_qindex: u16,
    /// Loop-filter search depth. Deblocking: `0` derives the level from the
    /// qp; depth 1, 2 or 3 tries `DfDeltaQ` 0, ±1 (3 offsets), then ±2 (5),
    /// then 3, -3 and -4 (8, the whole -4..=3 sequence range of
    /// `df_par_bits` 3) per plane, by SSE after deblocking. CDEF tries 8, 12
    /// or 16 strengths at depth 0, 1 or 2; depth 3 tries 16, as depth 2 does.
    pub loop_filter_search: u8,
    /// Fast in-loop filter search level (`0..=4`), per frame kind: `0` keeps
    /// the full search; `1` tries GDF only with `gdf_pic_qc_idx` 2 and 3,
    /// CCSO only in luma on mid and leaf frames, and no chroma Wiener-NS on
    /// leaf frames, and on an inter frame with coded blocks in at most half of
    /// its 64x64 units it tries only the saved bank of the luma Wiener-NS; `2`
    /// evaluates 4 coarse CDEF candidates with at most 2 strength sets and tied
    /// chroma strength, skips Wiener-NS least-squares fitting, and evaluates at
    /// most 2 GDF candidates and the first CCSO candidate, or neither tool on
    /// mid frames from `fast_md` 2; `3` uses qindex-default deblocking and one
    /// CDEF strength of the qindex checked against no CDEF across all frame
    /// kinds, and skips CCSO, restoration and GDF on leaf frames and from
    /// `fast_md` 2; `4` leaves out CDEF too.
    pub fast_filter_search: Levels<u8>,
    /// Frames per mini-GOP, `1..=32`: `1` codes every frame shown (IPPP);
    /// larger sizes code the last frame first as a hidden alt-ref and the
    /// frames between hierarchically. A key frame or the end of the input
    /// splits the last frames into powers of two. `8` in every row.
    pub mini_gop_size: u8,
    /// The mini-GOP of VBR and CBR, at most `mini_gop_size`. CBR also keeps it, and
    /// the longer ones, within the frames that the decoder buffer holds. `8` in every row of
    /// natural content. Screen content has `2` at preset 9 and `1` at preset 10,
    /// where a scroll frame far from its reference cannot copy the text.
    pub bitrate_mini_gop_size: u8,
    /// Frames the lookahead analyses before the next mini-GOP is coded, at
    /// least `mini_gop_size`; scene cuts and the temporal model see this
    /// far. 8 in every row. Longer mini-GOPs and a target bitrate raise it.
    pub lookahead_frames: u8,
    /// The pyramid layers below the base that later frames may reference; the
    /// frames under them are coded in display order and refresh no slot. A
    /// limit also keeps the frames of one layer independent of each other
    /// and plans the mini-GOPs that the lookahead holds, at least two, as one
    /// run, so that their frames are coded in parallel. It applies to the
    /// constant-quality modes without temporal layers, open-loop keys, switch
    /// frames or repeats. `255` sets no limit.
    pub reference_layers: u8,
    /// Strength in percent of the block-level temporal model: each
    /// superblock's qindex and lambda move with the importance of its
    /// lookahead blocks over the frame's, coded as `delta_q`, and each leaf's
    /// lambda with that of its blocks over the superblock's. `0` is off.
    /// `80` at p0-p9, `60` at p10, off in the screen-content rows, where the
    /// moves only cost bitrate.
    pub tpl_delta_q: u8,
    /// Adaptive mini-GOP sizing, and a temporal model that searches every reference
    /// of the decoded picture buffer. A mini-GOP of more than 2 frames can grow to 32, so the encoder
    /// queues 48 frames, or 64 when `reference_layers` overlaps two mini-GOPs. VBR and
    /// CBR stop at 16 and queue 58 frames. It gets shorter, down to 8 frames, while
    /// inter prediction fails in a third of its base frame. Screen content goes down
    /// to 4 frames and allows half of that: pages that scroll gain from it.
    pub tpl_pyramid: bool,
    /// XPSNR adaptive quantization in percent: each superblock moves its lambda and
    /// qindex, and each leaf its lambda, by this share of the XPSNR weight of its
    /// source blocks against the frame, averaged over the later frames that copy them
    /// (`tpl::BlockLog::visibility`). It adds to `tpl_delta_q`. `50` in every row;
    /// `Tune::Psnr` sets 0.
    pub xpsnr_aq: u8,
    /// Spatial variance adaptive quantization in percent under [`crate::Tune::Psnr`]:
    /// allocates finer steps to high-spatial-energy blocks while keeping lambda at
    /// frame MSE lambda plus TPL-only moves. `0` in every row by default;
    /// [`crate::Tune::Psnr`] sets `30` when `segmentation > 0` and `xpsnr_aq == 0`.
    pub psnr_aq: u8,
    /// Segmentation (§ 5.18.7.1), `0..=2`: `0` off; `1` codes the moves by
    /// `xpsnr_aq` or `psnr_aq` (one of which it needs), as a map of 4
    /// `SEG_LVL_ALT_Q` segments; `2` enables
    /// `enable_ext_seg` (16 segments), `SEG_LVL_GLOBALMV` / `SEG_LVL_SKIP` on
    /// static inter superblocks, `segmentation_temporal_update` over a
    /// compatible primary reference, and per-segment quantizer matrices
    /// (`pic_qm_num_minus_1 > 0`) when `quant_matrices > 0`.
    pub segmentation: u8,
    /// Temporal filtering, `0..=8` per frame kind, `0` off; the lookahead
    /// reads it at the normal coefficient level. Key frames: the most later
    /// neighbours that a key frame is filtered from before it is coded; the
    /// lookahead bounds them. Base frames: the most neighbours per side of
    /// a hidden mini-GOP base frame, which its show-existing frame outputs
    /// filtered. Mid and leaf frames are not filtered. Key frames: `8`, base
    /// frames: `2` in every row, off in `SCREEN_PRESETS`.
    pub tf_frames: Levels<u8>,
    /// The strength of `tf_frames` in percent per frame kind: the weight of
    /// a neighbour that equals the frame, against the frame itself. `0` is
    /// off. `50` in every row.
    pub tf_strength: Levels<u8>,
    /// The qindex decrease a key frame takes besides its TPL offset in
    /// `--crf` and bitrate modes, per resolution class (the key-frame cell
    /// is read); constant-qp mode ignores it. `4` on SD key frames at
    /// p0-p7.
    pub key_qindex_boost: Levels<u8>,
    /// `delta_q_res` of a frame with superblock qindex offsets: the qindex
    /// moves in steps of `1 << delta_q_res`, `0..=3`. `1` in every row.
    pub delta_q_res: u8,
    /// `DeltaQYDc` of every frame (§ 5.18.6.1), `-64..=63`; non-zero codes
    /// `equal_ac_dc_q = 0` with `y_dc_delta_q_enabled` (§ 5.4.8). `0` in
    /// every row (not measured).
    pub y_dc_delta_q: i8,
    /// `DeltaQUDc = DeltaQUAc` of every frame, `-64..=63`; non-zero codes the
    /// chroma delta enables. `0` in every row (not measured).
    pub u_delta_q: i8,
    /// `DeltaQVDc = DeltaQVAc` of every frame, `-64..=63`; a value other
    /// than `u_delta_q` codes `separate_uv_delta_q` and `diff_uv_delta`.
    /// `0` in every row (not measured).
    pub v_delta_q: i8,
    /// Compound candidates of an inter leaf that get a full RD trial, best
    /// prediction SATD first; skip-mode candidates are tried besides them.
    /// `0` codes neither compound nor skip-mode blocks. At least `1` in
    /// every row. From `fast_md` 2, above `1` also ranks the compounds of
    /// searched vectors.
    pub compound_candidates: u8,
    /// References whose pairs the compound search takes, closest first by
    /// the § 7.7 ranking, `1..=7` (`REFS_PER_FRAME`, § 3). `3` in every
    /// row.
    pub compound_refs: u8,
    /// `jmvd_scale_mode` values a `JOINT_NEWMV` candidate tries, `1..=5`
    /// (`JOINT_NEWMV_SCALE_FACTOR_CNT`, § 3). `1` (scale 0 only)
    /// in every row.
    pub jmvd_scales: u8,
    /// Same-reference compound pairs also try `NEAR_NEWMV` and `NEW_NEWMV`
    /// (§ 5.20.7.6 `compound_mode_same_refs`), not only `NEAR_NEARMV`. On
    /// at p0; off in p1..p10.
    pub same_ref_modes: bool,
    /// With adaptive MVD (`mvd_tools[0]`), each compound `NEWMV` trial also
    /// tries `use_amvd` (§ 5.20.7.6 `allow_amvd_mode`), `JOINT_NEWMV` with
    /// the scales below `JOINT_AMVD_SCALE_FACTOR_CNT`. On at p0..=p2; off in
    /// p3..=p10 and `SCREEN_PRESETS`.
    pub compound_amvd: bool,
    /// With adaptive MVD (`mvd_tools[0]`), the TIP `NEWMV` of `tip_newmv`
    /// also tries `use_amvd` (§ 5.20.7.6 `allow_amvd_mode`) and keeps the
    /// cheaper coding. On at p0; off in p1..=p10 and `SCREEN_PRESETS`.
    pub tip_amvd: bool,
    /// With `warp`, the best `WARPMV` survivors of a leaf also try each
    /// smooth-mask `warp_inter_intra` mode (§ 5.20.7.15), at `2` each wedge
    /// under that mode, and at `3` all modes again under the winning wedge, by
    /// luma SATD, `0..=3`. `3` at p0, `2` at p1-p2, `1` at p3, `0` from p4.
    pub warp_interintra: u8,
    /// With `warp`, each compound `NEW_NEWMV` trial also tries SATD+rate
    /// pre-screened `use_local_warp` (§ 5.20.7.14). On at p0-p2, off from p3
    /// and in `SCREEN_PRESETS`.
    pub compound_local_warp: bool,
    /// Inter frames start from the saved CDFs of a reference frame instead of
    /// the default CDFs, and the sequence enables CDF averaging.
    pub cdf_carry: bool,
    /// With `cdf_carry` and more than one tile (when `cdf_update_tile == 0`),
    /// `avg_cdf_type = 1` (§ 5.4.8): inter frames average the saved CDFs across
    /// tiles instead of blending the primary reference's CDFs with a second
    /// reference's. Single-tile sequences keep `avg_cdf_type = 0`.
    pub cdf_avg_across_tiles: bool,
    /// With `cdf_carry`, inter frames keep their primary reference but code
    /// `disable_cross_frame_cdf_init = 1` (§ 5.18.2): they start from the
    /// default CDFs.
    pub primary_default_cdfs: bool,
    /// Every frame codes `disable_cdf_update = 1` (§ 5.18.2): symbols code
    /// with CDFs that do not adapt, and the frame saves the CDFs it started
    /// from.
    pub disable_cdf_update: bool,
    /// The tile whose CDFs a frame of several tiles saves without
    /// `avg_cdf_type = 1` (§ 5.18.7.2 `context_update_tile_id`), `0..=1`:
    /// `0` selects the highest-importance tile automatically (falling back to
    /// tile `0` when importance is unavailable or equal), `1` the middle tile
    /// (`TileCols * TileRows / 2`).
    pub cdf_update_tile: u8,
    /// Inter frames code `signal_primary_ref_frame = 0` (`PRIMARY_REF_CHOOSE`,
    /// § 5.18.2) when the reference the decoder derives is their primary
    /// reference: the same CDFs for 3 fewer header bits.
    pub primary_ref_choose: bool,
    /// `long_term_frame_id_bits` (§ 5.4.6), `0..=7`: key frames code
    /// `long_term_id_plus_1` in this many bits, the ids cycling over the key
    /// frames.
    pub long_term_id_bits: u8,
    /// Hidden frames code `implicit_output_frame = 1` in a sequence with
    /// `monotonic_output_order_flag = 0` (§ 5.4.1, § 5.18.2), in place of
    /// show-existing frames.
    pub implicit_output: bool,
    /// An input frame equal on every plane to the frame before it is not
    /// coded: a show-existing frame with `derive_sef_order_hint = 0`
    /// (§ 5.18.2) shows that frame's slot again at its display order hint.
    /// Off in every row (not measured).
    pub sef_repeat: bool,
    /// `NumRefFrames` (§ 5.4.6), `0..=16`: `0` keeps the default 8 slots
    /// without `explicit_num_ref_frames`; `n` codes `n` slots, which the GOP
    /// planner uses.
    pub num_ref_frames: u8,
    /// `n > 0` codes the first frame of every `n`th mini-GOP as an
    /// `INTRA_ONLY_FRAME` (§ 5.18.2) that refreshes one slot; the later
    /// frames may still reference the frames before it. `0` in every row
    /// (not measured).
    pub intra_only: u8,
    /// Every `n`th periodic key opens its mini-GOP as an `OBU_OPEN_LOOP_KEY`
    /// (§ 7.4.4). With explicit output the first displayed picture shares
    /// the key's temporal unit. The other pictures before the key are leading.
    /// Requires `long_term_id_bits = 0`. Scene cuts stay closed-loop.
    /// Zero disables open-loop keys and is the default in all presets.
    pub open_loop_key: u8,
    /// `n > 0` codes the layer-0 frame of every `n`th mini-GOP, other than
    /// one of an open-loop key frame, as a `SWITCH_FRAME` (§ 5.18.2) of
    /// `switch_type`, in place of an intra-only frame. `0` in every row (not
    /// measured).
    pub switch_frames: u8,
    /// `0` codes `OBU_SWITCH` over the default references; `1` codes
    /// `OBU_RAS_FRAME` (§ 7.4.5) that references only the last closed-loop
    /// key frame by its long-term id, which no frame evicts. `1` needs
    /// `long_term_id_bits > 0` and a keyint of at most 65536 (widening
    /// `OrderHintBits` above 256). Random access at
    /// a RAS frame needs that key frame from external means (§ 7.3.9.1); the
    /// encoder does not write the copy. `2` codes `OBU_SWITCH` with
    /// `restricted_prediction_switch = 1`: later frames read only the samples
    /// of the frames before it. Needs `switch_frames > 0`. `0` in every
    /// row.
    pub switch_type: u8,
    /// `max_tlayer_id` (§ 5.4.1), `0..=3`: a frame at mini-GOP depth `d`
    /// codes `obu_tlayer_id = min(d, max_tlayer_id)` (§ 5.2.2), so dropping
    /// the higher temporal layers leaves a decodable stream. Without
    /// `implicit_output`, hidden frames repack into the preceding
    /// lower-or-equal-layer output's temporal unit (§ 7.3.6); `open_loop_key`
    /// requires `implicit_output`, and `keyint` may reach 65535 (widening
    /// `OrderHintBits` above 255). `0` in every row (not measured).
    pub max_tlayer_id: u8,
    /// Layer configuration and operating point set OBUs before each
    /// sequence header (§ 5.8.2, § 5.10, § 7.3.6), `0..=2`: `0` off; `1` codes
    /// a local LCR (`lcr_local_id = 1`, `seq_lcr_id = 1`) with the sequence's
    /// profile, level and tier; `2` also codes a local OPS (`ops_id = 0`,
    /// `ops_reset_flag = 1`) with one operating point per temporal layer
    /// `0..=max_tlayer_id`. Single-picture streams refuse values above `0`
    /// (`seq_lcr_id` is inferred `0`, § 5.4.1). `0` in every row.
    pub layer_records: u8,
    /// Explicit reference maps (§ 5.18.2), `0..=8`: `n` above `1` makes inter
    /// frames code their map with at most `n - 1` references, the first of the
    /// default map. `0` and `1` keep the default map, except for the frames that
    /// must not reference a held frame, such as one of another scene.
    pub explicit_refs: u8,
    /// Sequence tile info (§ 5.4.2), `0..=3`: `0` off; `1` the sequence codes
    /// the tile layout and frames reuse it (`allow_tile_info_change = 0`); `2`
    /// frames code `reuse_tile_info = 1`; `3` frames code `reuse_tile_info = 0`
    /// and their own tile info.
    pub seq_tile_info: u8,
    /// `enable_short_refresh_frame_flags`: inter frames code the one slot
    /// they refresh, or none, in `frame_to_refresh` (§ 5.18.2). On in every
    /// row.
    pub short_refresh: bool,
    /// Quantizer matrices (`using_qmatrix`, § 5.18.6.2), `0..=4`: `0` off (all
    /// `PRESETS` and `SCREEN_PRESETS` rows); `1` (`[10, 14]`), `2` (`[5, 9]`)
    /// and `3` (`[0, 14]`) select built-in matrices; `4` emits anisotropic
    /// user-defined `8x8`/`8x4`/`4x8` matrices across levels `10..=14` in
    /// `OBU_QUANTIZATION_MATRIX` (§ 5.13, § 5.4.11) before each key frame and
    /// reset point. Disabled in screen rows (`palette || integer_mv`) and
    /// lossless mode.
    pub quant_matrices: u8,
    /// Quantizer matrix curve tuning, `0..=2`: `0` auto (follows `xpsnr_aq`:
    /// PSNR when `xpsnr_aq == 0`, perceptual/XPSNR otherwise), `1`
    /// perceptual/XPSNR, `2` PSNR.
    pub qm_tuning: u8,
    /// Perceptual distortion weighting percentage (`0..=100`) applied in
    /// RDOQ, TCQ, and `FastZeroCache` when not PSNR-tuned.
    pub qm_rdo_alpha: u8,
    /// Inter frames predict motion vectors from the projected motion fields
    /// of their references and from the reference MV bank, and reorder the
    /// DRL candidates.
    pub mv_prediction: bool,
    /// `MaxDrlBits`, `1..=5`: `NEARMV` and `NEWMV` choose among the first
    /// `drl_bits + 1` entries of the reference MV stack.
    pub drl_bits: u8,
    /// With `mv_prediction`, `constrain_drl_reorder = 0` (§ 5.4.6): the DRL
    /// candidates are sorted by weight in every block (`DRL_REORDER_ALWAYS`)
    /// instead of under `DRL_REORDER_CONSTRAINT`.
    pub drl_reorder_always: bool,
    /// With `mv_prediction`, `enable_mv_traj` (§ 5.4.6): the projected motion
    /// field follows motion trajectories across references (§ 7.9.2).
    pub mv_traj: bool,
    /// Interpolation filter search: `0` codes `EIGHTTAP` frames; `1` codes
    /// `SWITCHABLE` frames whose winning inter leaf takes the Tier-1 filter
    /// with the lowest luma prediction SATD plus `interp_filter` rate (with
    /// `1/8`-pel cross polish and blended compound scoring); `2` additionally
    /// advances up to the top-2 Tier-1 filters for full-RD confirmation when
    /// the execution path and surviving shortlist permit (`TrialCoder` and
    /// `fast_md` 1 staged paths test surviving shortlisted filters, whereas
    /// single-pass `fast_md` >= 2 retains only the Tier-1 winner). Placed at
    /// `2` in p0..=p3, `1` in p4..=p10 and screen p0..=p1, `0` in screen
    /// p2..=p10; fast and staged paths skip it when `fast_me >= 3` or screen
    /// tools are active, whereas full-RD `refine_filter` is controlled by
    /// `interp_filter_search > 0`.
    pub interp_filter_search: u8,
    /// Sequence MVD tools `[enable_adaptive_mvd, enable_mvd_sign_derive,
    /// enable_flex_mvres]`: a `NEWMV` also tries adaptive-MVD steps and
    /// coarser block precisions, and coarse differences derive one sign.
    pub mvd_tools: [bool; 3],
    /// Extended partitions: `0` off, `1` adds `HORZ_3` and `VERT_3`, `2` also
    /// the uneven 4-way shapes. `0` in `PRESETS`; `1` at `SCREEN_PRESETS[0..=3]`.
    pub ext_partitions: u8,
    /// A three-way shape is tried only when the matching 2-way shape (`HORZ` or
    /// `VERT`, or `best_split` fallback) is within this margin, in 1/256, of
    /// the best cost so far and its 1D projection beats 2-way; `255` always
    /// tries it. `8` at p0, `0` in p1..p10; `4` at `SCREEN_PRESETS[0..=3]`.
    pub ext_three_way_margin: u8,
    /// An uneven four-way shape is tried only when the three-way shape of its
    /// axis costs within this margin, in 1/256, of the best; `255` always. `4`
    /// at p0; `0` in p1..p10.
    pub ext_four_way_margin: u8,
    /// Two-pass partition decision: a superblock takes levels from a first pass,
    /// and searches a block only within this many binary partition levels of
    /// them; `255` searches every partition. With `fast_md` above 0 the first
    /// pass of lossy camera content codes blocks with one transform, or one for
    /// each 64x64 part; elsewhere it reads the open-loop motion alone. A frame without lookahead motion has
    /// levels only with `fast_partition` above 0. At p7, frames of at
    /// most 480p search 1 level on mid frames, with `mds0_budgets` 2,1,1 on
    /// inter frames and `leaf_reuse` 2 on leaf frames; larger frames lose
    /// with these cells. With screen tools, `0` gives each 64x64 superblock of
    /// a lossy frame the cheapest tree of a first pass that prices intra
    /// blocks, copies, palettes, and in inter frames motion vectors.
    pub pd_window: Levels<u8>,
    /// Guided partition search: each superblock is searched with the quick
    /// trials of [`Self::fast_md`] `1` first, and the search of the preset then
    /// tries only shapes that cost at most this many percent more than the best
    /// shape of their block there; `0` is off. On at p0 on key, base and mid frames; off on its
    /// leaf frames, in p1..p10 and with screen tools.
    pub guide_margin: Levels<u8>,
    /// The first pass charges each block this many bits besides its
    /// residual.
    pub pd0_leaf_bits: u8,
    /// Partition depth floor, per frame kind (`0..=32`, `0` off): the guided
    /// search does not split below a square of side at least 16 that the first
    /// pass (`pd_window != 255`) finds flat. A first pass with transforms calls a
    /// square flat that costs at most 16 leaves without a residual, at every
    /// level above `0`. A first pass from open-loop motion compares the SAD per
    /// sample and the spread of the quadrants with this QP-scaled threshold.
    pub hme_depth_floor: Levels<u8>,
    /// Fast partition search level, per frame kind (`0..=4`, `0` off):
    /// `1` adds a first pass to frames without lookahead motion (defaulting
    /// `pd_window == 255` to `2`) and enforces early exit when `NONE` beats
    /// `SPLIT`; `2` codes a quadtree under first-pass guidance and merges coded
    /// quadrants into `HORZ` and `VERT`; `3` merges them into one of the two, the
    /// cut of a first pass with transforms (`pd_window`) or else `HORZ`, and
    /// merges nothing without such a pass; `4` codes the tree of the first pass
    /// without speculative split trials. With screen tools `3` keeps the shape
    /// that the screen content prefers and `2` keeps both halvings of a square; a
    /// first pass of `pd_window` 0 replaces the level in lossy frames. At p5 and
    /// p6 the key and base frames take `1` above the [`CoeffLevel::High`] limit,
    /// and `2` and `3` up to it.
    pub fast_partition: Levels<u8>,
    /// Reference statistics: a leaf of an inter frame skips the intra search
    /// when no intra leaf of its primary reference covers its collocated
    /// area grown by this many 8x8 cells; `255` is off, as in every screen row: new
    /// text on a still page has no intra leaf in its reference. It serves the
    /// searches that try intra in each leaf: those with an `intra_gate` of
    /// `255`, and the single pass of `fast_partition` 4.
    pub ref_intra_margin: u8,
    /// Inter-first leaf decision, per frame kind: an inter leaf searches
    /// intra only when the lowest SATD of a few non-angular and cardinal
    /// luma modes is within this margin, in 1/16, of its lowest inter
    /// prediction cost; `255` searches every mode first. `255` at p1 and
    /// p2, for the key and leaf frames of p0, and for the base frames of p3
    /// and p4, whose errors each later frame of the mini-GOP takes over.
    pub intra_gate: Levels<u8>,
    /// Chroma searches DC, the luma mode and CFL with derived alphas only. Off
    /// for the key frames of p5 and p6, where `leaf_refine` searches them all.
    pub chroma_fast: Levels<bool>,
    /// The leaves of the chosen partition tree are searched again and keep the
    /// choice with the lowest cost at final quality. The search is the full
    /// one, but an inter frame with an `intra_gate` below `255` searches the
    /// staged list and the compounds, and all intra modes only when an intra
    /// mode has the lowest cost. A frame coded in a single pass has no
    /// tree to refine. `All` at p2-p4, for inter frames at p1, for leaf
    /// frames at p0, and for key frames at p5 and p6; `Splits` for the other
    /// frames at p5 and p6, and for key frames at p7.
    pub leaf_refine: Levels<LeafRefine>,
    /// The partition and mode search costs each candidate by the SATD of its
    /// prediction and its exact mode rate, with source samples as the
    /// neighbours of later blocks; only the chosen tree codes its residual.
    /// A lossless frame searches with the residual.
    pub estimate_residual: Levels<bool>,
    /// The skip reads a primary reference only while fewer than this many
    /// frames separate it from a frame of its chain that searched intra in
    /// every leaf; so new content gets an intra search again.
    pub ref_intra_refresh: u8,
    /// Semi-decoupled partitioning (`enable_sdp`): each 64x64 node of an
    /// intra frame searches its luma tree on luma alone, then a chroma tree
    /// of `sdp_chroma_search`. On in every row.
    pub sdp: bool,
    /// The SDP chroma tree search, `0..=2`: `0` searches only the merges of
    /// the luma tree, `1` adds a fast variance-gated binary partition check,
    /// `2` every partition the chroma node allows (§ 5.20.3.2).
    pub sdp_chroma_search: u8,
    /// Extended SDP (`enable_extended_sdp`, § 5.20.3.1) with `sdp`, `0..=2`:
    /// an inter-frame node may code an `INTRA_REGION`, an intra luma tree and
    /// one chroma block. `1` tries the region where the shared tree of the
    /// same partition chose intra leaves only or boundary 8x4/4x8 rescue,
    /// `2` at every eligible nonzero-distortion/non-skip node. `1` at
    /// `PRESETS[0..=2]` and `SCREEN_PRESETS[0..=3]`.
    pub extended_sdp: u8,
    /// CCSO `(ccso_ext_filter, ccso_scale_idx, ccso_quant_idx)` triples the
    /// filter search tries per plane, `0..=112`: the first 8 of a fixed
    /// ladder, then every other triple of § 5.18.7.12; `0` disables CCSO in
    /// the sequence.
    pub ccso_candidates: u8,
    /// The largest `ccso_max_band_log2` of CCSO band offsets only
    /// (§ 5.18.7.12), `3..=6`: above `3` the search also tries 16, 32 and up
    /// to 64 bands from 64-band statistics of each unit.
    pub ccso_bo_band_log2: u8,
    /// Test all four `ccso_scale_idx` values (`0..=3`) in band-only CCSO mode
    /// (§ 5.18.7.12) without requiring extra edge-filter ladder candidates.
    pub ccso_bo_all_scales: bool,
    /// CCSO reuse in inter frames (§ 5.18.7.12), `0..=2`: `1` also prices
    /// `reuse_ccso` of each reference's saved parameters per plane, with
    /// `ccso_blk` coded per unit; `2` also `sb_reuse_ccso` of the saved
    /// `ccso_blk` flags, with those parameters or fresh ones.
    pub ccso_reuse: u8,
    /// `ccso_unit_matches_sb_size` (§ 5.4.10): CCSO units take the
    /// superblock size. Needs CCSO. Off in every row.
    pub ccso_unit_sb: bool,
    /// `gdf_unit_matches_sb_size` (§ 5.4.10): GDF units take the 64x64
    /// superblock size. Needs GDF and `max_block_log2` at most 6. Off in every row.
    pub gdf_unit_sb: bool,
    /// Luma Wiener-NS bank fits per frame, each on the units the previous fit
    /// took; `0` searches PC-Wiener alone.
    pub wiener_ns: u8,
    /// Luma loop-restoration unit sizes the Wiener-NS search prices for its
    /// filters, `1..=4`: the superblock size, then each larger size of
    /// § 5.18.7.11 up to 512 whose units do not cross a tile edge.
    pub lr_unit_sizes: u8,
    /// Chroma loop-restoration unit sizes the Wiener-NS chroma search prices
    /// for its filters, `1..=4`: the superblock size at chroma scale, then each
    /// larger size of § 5.18.7.11 up to 512 at that scale whose units do not
    /// cross a tile edge.
    pub lr_chroma_unit_sizes: u8,
    /// The most CDEF strength sets a frame codes, `0..=8`; 0 disables CDEF.
    pub cdef_strengths: u8,
    /// CDEF `(pri, sec)` strength pairs the search tries, `0..=64`: `0`
    /// takes 8, 12 or 16 by `loop_filter_search`; more than 16 adds the other
    /// pairs of § 5.18.7.10. Each pair costs one CDEF run of the frame.
    pub cdef_pairs: u8,
    /// The CDEF search also tries every `CdefDamping` `3..=6`, not only the
    /// one derived from the qindex, and keeps the lowest RD cost.
    pub cdef_damping_search: bool,
    /// The CDEF search also moves each strength set to the best strengths of
    /// the units that use it, while the RD cost falls.
    pub cdef_refine: bool,
    /// `CdefOnSkipTxfm` (§ 5.4.10): `0` `CDEF_ON_SKIP_TXFM_ADAPTIVE`, where
    /// [`Self::cdef_on_skip`] chooses per frame; `1` `ALWAYS_ON`, where CDEF
    /// filters skipped transform blocks and `cdef_on_skip` has no effect; `2`
    /// `DISABLED`, which refuses `cdef_on_skip`. `0` in every row: a
    /// restriction removes tools.
    pub cdef_on_skip_mode: u8,
    /// Wiener-NS bank fits per frame of each chroma plane; `0` codes chroma
    /// restoration off.
    pub wiener_ns_chroma: u8,
    /// `lr_tools_disable` (§ 5.4.10) of luma `RESTORE_PC_WIENER`, luma
    /// `RESTORE_WIENER_NONSEP` and chroma `RESTORE_WIENER_NONSEP`: the
    /// restoration search tries no disabled tool. Off in every row.
    pub lr_tools_disable: [bool; 3],
    /// The largest `NumFilterClasses` a luma bank fit tries, over the
    /// § 7.20.4 PC-Wiener classes; `1` fits one class.
    pub wiener_ns_classes: u8,
    /// Inter frames test Wiener-NS filter banks of every active reference
    /// (§ 5.18.7.11 `rst_ref_pic_idx`), not only the primary reference.
    pub wiener_ns_all_refs: bool,
    /// MRL candidates of an intra leaf that get an RD trial besides the luma
    /// shortlist, lowest SATD first; `0` disables MRL in the sequence.
    pub mrl_trials: u8,
    /// Shortlisted directional modes whose MRL lines are ranked (`1..=56`, § 5.20.5.5); above `2` ranks by SATD plus mode rate.
    pub mrl_modes: u8,
    /// Secondary transforms an intra luma type gets an RD trial of when its
    /// plain levels code `eob > 1`: the ones with the most output energy above
    /// the cost of one level, of the three kernels of the first four
    /// `most_probable_stx_set` values. `0` disables intra IST.
    pub intra_ist_trials: u8,
    /// Limit of [`Self::intra_ist_trials`] in a mode trial of a leaf.
    pub intra_ist_mode_trials: u8,
    /// A chroma pair in a leaf's final trial tries the CCTX rotation that
    /// leaves V the least energy; off disables `enable_cctx`. On at p0-p9.
    pub cctx: bool,
    /// CCTX rotations a chroma pair compares by RD, least V energy first; `1`
    /// tries the best one only when it leaves less than the smaller plain
    /// plane, `6` tries every rotation.
    pub cctx_candidates: u8,
    /// The chroma candidates of a CFL leaf include the three MHCCP
    /// directions; off disables `enable_mhccp`. On at p0.
    pub mhccp: bool,
    /// The winning luma mode of an intra leaf gets one RD trial with
    /// `fsc_mode`; off disables `enable_fsc`. On at p0 and in the
    /// screen-content rows.
    pub fsc: bool,
    /// Without `fsc`, `enable_idtx_intra` (§ 5.4.8): the winning luma mode of
    /// an intra leaf gets one RD trial with `fsc_mode`, which then codes a
    /// plain IDTX block without the FSC coefficient path (§ 5.20.5.5).
    pub idtx_intra: bool,
    /// A lossless intra leaf gets RD trials with `use_dpcm_y` and
    /// `use_dpcm_uv` (§ 5.20.5.5, § 5.20.5.6) in `V_PRED` and `H_PRED`. On in
    /// `PRESETS[0..=6]` and `SCREEN_PRESETS`; only lossless frames code DPCM.
    pub lossless_dpcm: bool,
    /// A lossless inter leaf: 1 codes each 4x4 luma unit with the cheaper
    /// of `DCT_DCT` and IDTX (`lossless_inter_tx_type`, § 5.20.8.2); 2 also
    /// tries the leaf with `lossless_tx_size = 1` (one IDTX per 32x32,
    /// § 5.20.6.1). 0 in `PRESETS`, 2 in `SCREEN_PRESETS`. On, the lossless
    /// switch-off keeps `tx_type_depth` 1 so `reduced_tx_set` is 0.
    pub lossless_inter_tx: u8,
    /// A lossless intra leaf: 1 keeps `enable_idtx_intra` and gives the
    /// winning luma mode RD trials with `fsc_mode` (IDTX, § 5.20.7.29) at
    /// `lossless_tx_size` 0 and 1 (§ 5.20.6.1); 2 also codes `enable_fsc`,
    /// whose FSC path inter IDTX luma takes too. 0 in `PRESETS`, 2 in `SCREEN_PRESETS`.
    pub lossless_fsc: u8,
    /// A lossless intra leaf gets the palette trials of `palette` (§ 5.20.8.1)
    /// over 4x4 Walsh-Hadamard residual units (§ 5.20.6.1); on, the lossless
    /// switch-off keeps `palette` and `allow_screen_content_tools`. Off in
    /// `PRESETS`, on in `SCREEN_PRESETS`.
    pub lossless_palette: bool,
    /// A lossless key or intra-only frame gets the IntraBC search of
    /// `intrabc` (§ 5.20.5.3, § 5.20.5.4); an IntraBC leaf is `is_inter`, so
    /// `lossless_inter_tx` gives it the 4x4 type choice and the
    /// `lossless_tx_size` trial (§ 5.20.6.1, § 5.20.8.2). Off in `PRESETS`, on in `SCREEN_PRESETS`.
    pub lossless_intrabc: bool,
    /// Compare the best intra luma mode with `DC_PRED` palettes of 2 to 8
    /// frequent luma values. Only `SCREEN_PRESETS` enables palette trials by
    /// default. With `integer_mv` on, `allow_screen_content_tools` stays set
    /// even when palette search is off (§ 5.18.3.3).
    pub palette: bool,
    /// Try all palette sizes `2..=8` up to 128 distinct luma values and add
    /// neighbor `PaletteCache`-snapped candidates (§ 5.20.8.1) in RD.
    pub palette_rdo: bool,
    /// Key and `intra_only` frames code `allow_intrabc`, and each leaf of
    /// at most 64x64 (other than 64x64) gets an RD trial of the closest
    /// earlier copy of its luma that the block hashes find. On at p0 and in
    /// the screen-content rows.
    pub intrabc: bool,
    /// With `intrabc`, key and `intra_only` frames also code
    /// `allow_local_intrabc = 1`, and the copy may come from the local area
    /// (§ 6.19.7.12). On at p0 and in `SCREEN_PRESETS`.
    pub intrabc_local: bool,
    /// Inter frames code `allow_intrabc = 1` with the local area only
    /// (§ 5.18.3.4), and their intra leaves get an IntraBC RD trial, also
    /// with `intrabc` off. Needs `intrabc_local`. Off in `PRESETS`, on in
    /// `SCREEN_PRESETS`.
    pub intrabc_inter: bool,
    /// `seq_max_bvp_drl_bits_minus_1`, `0..=2`: IntraBC leaves pick the
    /// nearest reference at `0`, or minimize coded syntax rate over
    /// `intrabc_drl + 2` references at `1..=2`. 2 at p0 and in
    /// `SCREEN_PRESETS`, else 0.
    pub intrabc_drl: u8,
    /// With `intrabc`, leaves under 8 samples on a side, chroma-offset
    /// leaves among them, get an RD trial of the best copy at or within 4
    /// samples of a reference block vector. On at p0 and in
    /// `SCREEN_PRESETS`.
    pub intrabc_small: bool,
    /// With `intrabc`, the best whole-sample copy of a leaf gets a
    /// half-sample and then a quarter-sample refinement step, priced
    /// against the `BILINEAR` prediction from the source, and the leaf codes
    /// `intrabc_precision = 1` for a fractional vector. On at p0; not
    /// measured in the other rows.
    pub intrabc_subpel: bool,
    /// With `intrabc`, each IntraBC candidate of a key-frame leaf gets a
    /// twin with `morph_pred = 1`, the § 7.13.3.26 brightness-adapted luma
    /// copy, and the leaf's RD trial picks one. Needs `bawp`, whose
    /// `enable_bawp` lets frames code `morph_pred`. On at p0; not measured in
    /// the other rows.
    pub intrabc_morph: bool,
    /// Inter frames code `force_integer_mv = 1`: whole-sample motion vectors
    /// and a whole-sample motion search. Off in every row: it pays only on
    /// screen content, whose preset rows turn it on.
    pub integer_mv: bool,
    /// The first frame picks the sequence's `cfl_ds_filter_index` by the
    /// down-sampled luma that best predicts its chroma; off codes `0`.
    pub cfl_filter: bool,
    /// The explicit CFL candidate may code alpha 0 (`CFL_SIGN_ZERO`) in one
    /// chroma plane when that plane's SATD is lowest there (§ 5.20.7.32).
    pub cfl_zero_alpha: bool,
    /// Compete explicit CFL zero-alpha variants `(alpha_u, alpha_v)`, `(0, alpha_v)`,
    /// and `(alpha_u, 0)` in RD and rank chroma modes by SATD plus syntax rate (§ 5.20.5.6, § 5.20.7.32). On at p0.
    pub cfl_rdo: bool,
    /// The DIP prediction with the lowest SATD gets one RD trial when it
    /// beats the best angular SATD; off disables `enable_dip`. On at p0.
    pub dip: bool,
    /// DIP predictions by SATD that get an RD trial: `1` gives the best one
    /// a trial when it beats the best angular SATD; more drop that gate.
    pub dip_trials: u8,
    /// Rank luma base, angle-delta, and DIP shortlist candidates by SATD plus
    /// exact mode syntax rate (§ 5.20.5.5, § 5.20.7.9).
    pub intra_rate_rank: bool,
    /// Leaves wider or taller than 64 also try inter, skip-mode and compound
    /// predictions; off, they code intra only.
    pub large_inter: bool,
    /// An inter leaf tries the luma transform partitions of a `TX_MODE_SELECT`
    /// frame when one quadrant of its luma prediction residual holds more than
    /// `inter_tx_split / 64` of the energy; `0` codes `NONE` without a trial.
    pub inter_tx_split: u8,
    /// GDF `(gdf_pic_qc_idx, gdf_pic_scale_idx)` pairs the filter search
    /// tries per frame; `0` disables GDF in the sequence. All 16 at p0-p7,
    /// 2 at p8, off from p9: each pair costs one filter-chain run.
    pub gdf_candidates: u8,
    /// The CDEF search also tries the frame with CDEF on skipped transform
    /// blocks (`cdef_on_skip_txfm_frame_enable`) and keeps the cheaper. Off
    /// in every row.
    pub cdef_on_skip: bool,
    /// With `loop_filter_search`, deblocking also moves the vertical and then
    /// the horizontal luma `DfDeltaQ` alone, or turns one direction off,
    /// when that lowers the luma SSE (§ 5.18.5.2).
    pub deblock_luma_split: bool,
    /// Price AV2 § 5.18.5.2 deblocking header bits (`apply_deblocking_filter`,
    /// `df_delta_q_present`, `df_par_bits`) with `lambda` during the deblocking
    /// search instead of comparing raw SSE alone.
    pub deblock_rd: bool,
    /// `dfParBits` of the sequence (§ 5.4.10), `3..=5`: `DfDeltaQ` spans
    /// `-(1 << (bits - 1))..(1 << (bits - 1))`; `loop_filter_search` 3 tries
    /// the whole span.
    pub deblock_offset_bits: u8,
    /// `enable_df_sub_pu`: each inter frame's deblocking also filters
    /// prediction sub-unit edges unless that raises the summed frame SSE
    /// (always without the deblock search).
    pub df_sub_pu: bool,
    /// `enable_inter_ddt`: inter ADST and FDST sides of length 8 or 16
    /// transform with the DDT kernels. On at p0 and p3-p6.
    pub inter_ddt: bool,
    /// `enable_inter_ist`: in a leaf's final trial, the secondary transforms a
    /// `DCT_DCT` inter luma block of at least 16x16 gets an RD trial of, chosen
    /// from its three kernels like [`Self::intra_ist_trials`]. `0` disables
    /// inter IST.
    pub inter_ist_trials: u8,
    /// TIP (`enable_tip`), `0..=2`: `1` inter frames with reference MVs and
    /// a TIP reference pair code `TIP_FRAME_AS_REF` with equal weights, and
    /// inter leaves also try the TIP `NEARMV` candidates; `2` also picks the
    /// frame's `tip_global_wtd_index` by the luma SSE of the TIP prediction
    /// over every other 64x64 block.
    pub tip: u8,
    /// TIP output (`disable_tip_output = 0`), `0..=200`: with `tip`, a
    /// shown non-reference frame with a TIP reference pair codes an
    /// `OBU_REGULAR_TIP` `TIP_FRAME_AS_OUTPUT` frame when the RD cost of
    /// the TIP output times 100 is at most this value times the RD cost of
    /// the frame coded normally; `0` is off. From `100` a TIP output that
    /// beats the estimated normal-frame cost and stays within `1.08x` its
    /// references' mean error skips the normal frame. `100` at p0-p9 and
    /// `SCREEN_PRESETS[0..=9]`, `0` at p10 and `SCREEN_PRESETS[10]`.
    pub tip_output: u8,
    /// TIP output frame search, `0..=2`: `0` codes zero global MV, the sharp
    /// filter and no TIP deblocking; `1` also tries the smooth and regular
    /// TIP filters; `2` also tries an open-loop-seeded luma-RD diamond over
    /// global MV rows and columns in `-15..=15` with full-YUV confirmation,
    /// plus TIP deblocking when the sequence enables `df_sub_pu` (and explicit
    /// TIP QP offsets when `tip_explicit_qp` is active). `2` at p0-p1, `1` at
    /// p2-p5, `0` at p6-p10 and `SCREEN_PRESETS`.
    pub tip_output_search: u8,
    /// With `tip_output` and `df_sub_pu`, `enable_tip_explicit_qp`: TIP
    /// output frames code `quantization_params()` at the frame qindex.
    pub tip_explicit_qp: bool,
    /// With `tip`, `enable_tip_hole_fill`: every TIP frame codes
    /// `allow_tip_hole_fill = 1`, so the TIP motion field fills its holes
    /// (§ 7.10.3).
    pub tip_hole_fill: bool,
    /// With `tip`, `enable_tip_hole_fill`: each `TIP_FRAME_AS_REF` frame
    /// compares TIP luma prediction SSE with `allow_tip_hole_fill` off versus
    /// on, and each `TIP_FRAME_AS_OUTPUT` frame compares full-plane YUV RD
    /// cost; sets `allow_tip_hole_fill = 1` only when hole fill strictly
    /// lowers cost (ties keep off). Takes precedence over
    /// [`Self::tip_hole_fill`].
    pub tip_hole_fill_choose: bool,
    /// Optical-flow refinement (`enable_opfl_refine = REFINE_AUTO`): inter
    /// frames with a past and a future reference code `REFINE_SWITCHABLE`,
    /// so compound blocks may code `use_optflow`; others code
    /// `REFINE_NONE`. On at p0-p8.
    pub opfl: bool,
    /// With `opfl`, inter frames code `opfl_refine_type = REFINE_ALL`
    /// instead of `REFINE_SWITCHABLE`: every compound block that allows it
    /// refines with optical flow and codes no `use_optflow` (§ 5.18.3.2).
    /// The compound shortlist ranks those blocks by the refined prediction.
    pub opfl_refine_all: bool,
    /// Per-frame `opfl_refine_type` choice (§ 5.18.3.2): probes bidirectional
    /// compound blocks on each eligible inter frame and picks `REFINE_NONE`,
    /// `REFINE_SWITCHABLE`, or `REFINE_ALL` by rate-distortion cost.
    pub opfl_refine_choose: bool,
    /// On `REFINE_SWITCHABLE` frames (`opfl` or `opfl_refine_choose`), score
    /// `use_optflow` in the compound shortlist and compare compound types
    /// against the refined prediction when it beats the plain average.
    pub optflow_typed_rank: bool,
    /// Decoder-side vector refinement (`enable_refinemv`): compound blocks
    /// with a past and a future reference may code `use_refinemv`. On at
    /// p0-p8.
    pub refinemv: bool,
    /// TIP refinement (`enable_tip_refinemv`): with `tip` and `opfl` or
    /// `refinemv`, TIP blocks and TIP output frames refine their projected
    /// vectors, and frames with a past and a future reference code no TIP
    /// weight; the `tip = 2` weight search is skipped. On at p0-p8.
    pub tip_refinemv: bool,
    /// Warped motion (`seq_enabled_motion_modes` `LOCALWARP`, `DELTAWARP`,
    /// `EXTENDWARP`), `0..=4`: inter frames code `allow_warpmv_mode`, at `1`
    /// where `global_motion` finds that content turns/zooms, at `2` also in
    /// other frames for leaves with a residual, at `3..=4` by layer gate. Each
    /// leaf trials one model beating its `NEWMV`, two from `3`; `3` adds
    /// bounded and `4` full multi-step + high-precision `DELTAWARP`
    /// (§ 5.20.7.7). `4` at p0, `3` at p1-p2, `2` at p3-p6, `1` at p7, `0`
    /// from p8.
    pub warp: u8,
    /// Global motion (`enable_global_motion`), `0..=2`: inter frames code
    /// `use_global_motion` with the models the lookahead estimates; `2`
    /// estimates `ROTZOOM` and `AFFINE` models (§ 5.18.9.1) from quarter-
    /// sample vectors and keeps one only where its § 7.13.3.19 block warp
    /// beats the zero model and the best translation by its parameter bits.
    /// `2` at p0, `1` at p1-p7, `0` from p8.
    pub global_motion: u8,
    /// With `global_motion`, inter frames code the `our_ref` and `their_ref`
    /// (§ 5.18.9.1) of the fewest parameter bits; off, `our_ref =
    /// NumTotalRefs` predicts every model from the identity.
    pub global_motion_predict: bool,
    /// Compound types beyond `COMPOUND_AVERAGE`, `0..=2`: `1` searches
    /// wedge and difference-weighted masks (`enable_masked_compound`), `2`
    /// also `cwp_idx` weights (`enable_cwp`). `2` at p0-p8, `0` from p9.
    pub compound_types: u8,
    /// `enable_imp_msk_bld`: `COMPOUND_AVERAGE` and TIP blocks blend with
    /// the implicit mask the decoder derives, and the compound shortlist
    /// scores that blend. Off in every row.
    pub implicit_mask: bool,
    /// Inter-intra (`seq_enabled_motion_modes[INTERINTRA]`): the cheapest
    /// single-reference `NEWMV` of a leaf adds its best smooth-mask
    /// `interintra_mode` by luma SATD, and with `interintra_search` its
    /// best wedge inter-intra, to the RD trials. On at p0; off in p1..p10.
    pub interintra: bool,
    /// With `interintra`, the leaf also tries its best wedge inter-intra
    /// (`wedge_interintra`, § 5.20.7.15) in the RD trials, `0..=1`. `0`
    /// in every row.
    pub interintra_search: u8,
    /// Block adaptive weighted prediction (`enable_bawp`; `allow_bawp` in the
    /// inter frames whose brightness differs from their references): the
    /// cheapest single-reference `NEWMV` of a leaf adds its best BAWP scale by
    /// luma SATD to the RD trials. The single pass from `fast_md` 2 ranks the
    /// implicit scale on the best candidate of a leaf in a base frame, if that
    /// has one reference. On in every row, off at p8-p10 with screen
    /// tools.
    pub bawp: bool,
    /// BAWP variants past the Stage-B-ranked scale of the cheapest `NEWMV`,
    /// `0..=2`: `1` retains both chroma modes when both beat plain `base` and
    /// tries `bases[1]` plus top-ref `NEARMV` (§ 5.20.7.6); `2` also tries
    /// every single-reference `NEARMV` candidate. `[2, 2, 1, 1, 1, 0, ...]` in
    /// `PRESETS` and `[1, 1, 0, ...]` in `SCREEN_PRESETS`.
    pub bawp_search: u8,
    /// TIP blocks also try `NEWMV` (`tip_pred_mode = 1`, § 5.20.7.6): a
    /// shared `TipNewmvSearch` scored by `TipSatds` and `price_inter_modes`
    /// across `TrialCoder` and `staged` `fast_md`. On at p0-p2; off in
    /// p3..p10 and `SCREEN_PRESETS`.
    pub tip_newmv: bool,
    /// Staged mode decision: the inter candidates of a leaf that each class
    /// (`[MVP, NEWMV, compound]`) keeps for the all-plane trials, lowest
    /// luma prediction SATD plus mode rate first. `255` keeps every one.
    pub mds0_budgets: Levels<[u8; 3]>,
    /// Light leaf decision, per frame kind: after `mds0_budgets`, only the
    /// inter candidate with the lowest MDS0 cost, and the second when its
    /// cost is within this margin, in 1/16, of the first, get a trial; a
    /// leaf left with one candidate codes it with its final trial alone.
    /// `255` is off.
    pub light_leaf: Levels<u8>,
    /// Early inter-skip breakout threshold, per frame kind (`0..=32`; `0` is
    /// off): before running `NEWMV`, compound, and intra searches on an inter
    /// leaf, scores the cheapest predicted zero-MVD candidates (`SkipMode` DRL
    /// 0, plus `GLOBALMV` and `NEARMV` DRL 0 on the first active reference)
    /// and accepts the best one immediately when its luma SATD passes the
    /// QP-scaled pre-check, its trial codes zero coefficients across all
    /// planes, and its distortion per luma sample is at most
    /// `(level / 64) * lambda`.
    pub skip_early_breakout: Levels<u8>,
    /// Fast mode decision level per frame kind (`0..=3`; `0` is off). Key
    /// frames at p0 and p1 and the base and mid frames of p0 take the full
    /// decision.
    pub fast_md: Levels<u8>,
    /// Wavefront search: the superblocks of one tile search in parallel,
    /// each once its left and top-right neighbours are committed, and price
    /// from CDFs averaged three to one from those two neighbours; one
    /// writer codes them in raster order with the exact CDFs. Superblock
    /// qindex targets stay on the `delta_q_res` steps of `base_q_idx`,
    /// where each row starts. Off searches in raster order from the exact
    /// running CDFs. On in every row.
    pub wavefront: bool,
    /// [`crate::TileLayout::Auto`] codes up to four tiles by the frame size.
    /// Off in the screen-content rows, where tiles cost 2 to 19% bitrate, and
    /// in lossless coding. On at p8-p10.
    pub auto_tiles: bool,
}

impl PresetParams {
    /// The preset of the first search of a superblock in `context`, `None`
    /// without a [`Self::guide_margin`]: quick trials of each block in the
    /// partition limits of this preset, without the screen content tools.
    pub(crate) fn guide(&self, context: PresetContext) -> Option<Self> {
        (self.guide_margin.at(context) > 0).then_some(Self {
            guide_margin: Levels::all(0),
            fast_md: Levels::all(1),
            extended_sdp: 0,
            same_ref_modes: false,
            fsc: false,
            idtx_intra: false,
            intrabc: false,
            ..*self
        })
    }

    /// Whether some inter frame tries a compound pair that takes one reference
    /// twice: the full decision and the refinement of all leaves do, the
    /// shortlist only with [`Self::same_ref_modes`].
    pub(crate) fn searches_same_ref_pairs(&self) -> bool {
        self.same_ref_modes
            || PresetContext::ALL.iter().any(|&at| {
                at.frame != FrameKind::Key
                    && (self.fast_md.at(at) == 0 || self.leaf_refine.at(at) == LeafRefine::All)
            })
    }
}

/// A speed preset, `0..=10`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Preset(u8);

impl Preset {
    /// The fastest preset value.
    pub const MAX: u8 = PRESETS.len() as u8 - 1;

    /// Creates a preset.
    ///
    /// # Errors
    /// Returns [`Error::InvalidPreset`] when `value` exceeds [`Self::MAX`].
    pub const fn new(value: u8) -> Result<Self> {
        if value <= Self::MAX {
            Ok(Self(value))
        } else {
            Err(Error::InvalidPreset { preset: value })
        }
    }

    /// Returns the preset number.
    #[must_use]
    pub const fn get(self) -> u8 {
        self.0
    }

    /// Returns the search limits of this preset.
    #[must_use]
    pub const fn params(self) -> &'static PresetParams {
        &PRESETS[self.0 as usize]
    }

    /// The row of [`SCREEN_PRESETS`] of this preset.
    pub(crate) fn screen_params(self) -> &'static PresetParams {
        &SCREEN_PRESETS[usize::from(self.0)]
    }
}

impl Default for Preset {
    fn default() -> Self {
        Self(5)
    }
}

#[cfg(test)]
#[path = "preset_tests.rs"]
mod tests;
