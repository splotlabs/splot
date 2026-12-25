// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Speed presets. Each preset is one column of [`PRESETS`]; encoder stages read the
//! preset's fields instead of comparing preset numbers. A [`Levels`] field
//! holds one value per [`PresetContext`] and is read with [`Levels::at`].

mod metadata;

pub use metadata::{
    PresetField, PresetFieldShape, PresetFieldValue, PresetGroup, PresetIntegerRange,
    PresetValueKind,
};

use crate::error::{Error, Result};
use crate::rate_control::FrameType;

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
    /// p0-p6, `4` at p7-p10.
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
    /// Rate-distortion optimized quantization. On in every row.
    pub rdoq: bool,
    /// RDOQ also quantizes the identity and 1D transform types outside mode
    /// trials; off, they take the deadzone quantizer.
    pub rdoq_every_type: bool,
    /// Chroma rate-distortion multiplier percentage for 4:2:0 subsampling
    /// (`25..=200`, `100` neutral). Attenuated smoothly by chroma sample
    /// density (`4:2:0` full, `4:2:2` half, `4:4:4` quarter) so chroma
    /// quantization, CCTX, and chroma mode selection avoid over-spending on
    /// 4:4:4.
    pub chroma_lambda_pct: u8,
    /// Rate-distortion multiplier percentage (`25..=200`, `100` neutral).
    pub lambda_pct: u8,
    /// Parity hiding (`enable_parity_hiding`): a luma block with enough
    /// nonzero levels hides the parity of its first level in their sum. Off
    /// in every row: its gain per CPU does not beat the next slower row.
    pub parity_hiding: bool,
    /// The frames that quantize with TCQ (`allow_tcq`); they code no parity
    /// hiding. Key and base frames at p0-p7.
    pub tcq: Levels<bool>,
    /// The final trial of each leaf in the partition search runs the TCQ
    /// trellis; off, it prices TCQ blocks as plain levels and only the frame
    /// write runs the trellis. Mode trials always price plain levels.
    pub tcq_search_trellis: bool,
    /// The luma transform-type search and the luma trial before the chroma
    /// search run the TCQ trellis; off, they price TCQ blocks as plain
    /// levels. On from p0 to p6. It acts on the TCQ frames only (key and
    /// base).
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
    /// 2`). `8` at p0. A `fast_md` 1 search of the tree tries none, so
    /// at p4 and p5 the `3` of the key frame acts only in `leaf_refine`.
    pub tx_type_depth: Levels<u8>,
    /// Luma types per block that get the exact trial: `0` tries every offered
    /// type; `k` ranks the offered types by the plain deadzone levels (error in
    /// the coefficient domain plus their frozen rate) and tries the best `k`.
    /// `1` codes the type whose coefficients cost least in the price of the
    /// first partition pass, without a trial. `2` at p6 and for the inter frames
    /// of p4 and p5, `1` at p10.
    pub tx_type_model_keep: Levels<u8>,
    /// Residual-guided luma transform-type early exit (`0..=2`): `0` disables
    /// early exit; `1` evaluates `DCT_DCT` first when offered and skips the
    /// remaining types when its quantized `eob == 0`; `2` also skips when
    /// `eob <= 1`.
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
    /// Full-pel motion search radius in luma samples. The search clamps it
    /// to 32 samples at its coarsest (quarter) level, so values from 128 up
    /// search alike.
    pub motion_range: Levels<u16>,
    /// Open-loop motion estimation of the lookahead: the radius of the
    /// quarter-resolution search against the adjacent frame, in quarter
    /// samples; the radius doubles for references two or more frames away.
    /// With `fast_md` 2, natural frames search at most 2, and the radius of
    /// screen content does not double. So p10 finds a page that moved by up to
    /// 96 luma samples since the reference: 96 for each frame against the
    /// adjacent frame, 12 for each frame across a mini-GOP of 8.
    pub hme_range: u8,
    /// Open-loop motion estimation of the lookahead: the radius, in luma
    /// samples, of the full-resolution search around the coarse vector; the
    /// search around the zero vector covers half of it.
    pub me_range: u8,
    /// Open-loop seeds of the RD motion search: a leaf with lookahead motion
    /// against its reference also starts from the open-loop vectors of its
    /// square size, the parent and the four children, and when the mean
    /// open-loop SAD per sample of its square is at most this value the
    /// coarse full-pel window shrinks to one sample. `0` adds no seeds.
    pub me_seeds: u8,
    /// Compound skip by open-loop SAD: a leaf skips the compound search
    /// when one reference with lookahead motion predicts its square with a
    /// mean open-loop SAD per sample of at most this value / 16. `0` is
    /// off. 16 at p0-p2 and 24 at p3-p10; with screen tools 16 up to p4.
    pub compound_skip_sad: u8,
    /// Open-loop HME and coarse-pyramid reference pruning margin, in 1/16:
    /// references whose coarse SAD exceeds `best_sad + (best_sad * margin) / 16`
    /// skip inter search and compound pairs, while always keeping the best past
    /// and best future references when available. `0` is off.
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
    /// pyramid and 8-neighbour sub-pel search; `1` omits half/quarter pyramids
    /// when `motion_range <= 16` and uses 4-cardinal plus 1 winning diagonal
    /// sub-pel refinement; `2` omits coarse pyramids unconditionally and runs
    /// bounded 3-step small-diamond full-pel plus 4-cardinal half-pel search;
    /// `3` runs a 1-step full-pel cross around the best seed and at most 2
    /// half-pel probes along the winning gradient axis.
    pub fast_me: Levels<u8>,
    /// The largest frame `base_q_idx` that codes eighth-pel vectors when
    /// `subpel_depth` is `3`; other inter frames code quarter-pel vectors and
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
    /// mid frames of `fast_md` 2; `3` uses qindex-default deblocking and one
    /// CDEF strength of the qindex, always on in base frames of `fast_md` 2 and
    /// checked against no CDEF in the others, and skips CCSO, restoration and
    /// GDF on leaf frames and at `fast_md` 2; `4` leaves out CDEF too.
    pub fast_filter_search: Levels<u8>,
    /// Frames per mini-GOP, `1..=32`: `1` codes every frame shown (IPPP);
    /// larger sizes code the last frame first as a hidden alt-ref and the
    /// frames between hierarchically. A key frame or the end of the input
    /// splits the last frames into powers of two. `8` in every row.
    pub mini_gop_size: u8,
    /// The mini-GOP of VBR and CBR, at most `mini_gop_size`: their rate
    /// controllers pick one base qindex per mini-GOP.
    pub bitrate_mini_gop_size: u8,
    /// Frames the lookahead analyses before the next mini-GOP is coded, at
    /// least `mini_gop_size`; scene cuts and the temporal model see this
    /// far. 8 in every row.
    pub lookahead_frames: u8,
    /// The pyramid layers below the base that later frames may reference; the
    /// frames under them are coded in display order and refresh no slot. A
    /// limit also plans two mini-GOPs as one run, which the lookahead then
    /// holds, so that the last frames of a mini-GOP and the base frame of the
    /// next are coded in parallel. It applies to the constant-quality modes
    /// without temporal layers, open-loop keys, switch frames or repeats. `255` sets
    /// no limit.
    pub reference_layers: u8,
    /// Strength in percent of the block-level temporal model: each
    /// superblock's qindex and lambda move with the importance of its
    /// lookahead blocks over the frame's, coded as `delta_q`. `0` is off.
    /// `60` in every row, off in the screen-content rows, where the moves
    /// only cost bitrate.
    pub tpl_delta_q: u8,
    /// Adaptive mini-GOP sizing, DPB multi-ref TPL, and pyramid QP level (`0..=2`, `0` off).
    /// From `1`, a mini-GOP of more than 2 frames can grow to 16, so the encoder
    /// queues 24 frames, or 32 when `reference_layers` overlaps two mini-GOPs.
    pub tpl_pyramid: u8,
    /// SSIM adaptive quantization in percent: each superblock moves its
    /// lambda and qindex by this share of the SSIM weight of its 16x16 luma
    /// blocks against the frame (`tpl::ssim_lambda_log2`). `10` at p0-p6,
    /// `0` in p7-p10 and `SCREEN_PRESETS`; `Tune::Ssim` and `Tune::Vq` set 30.
    pub ssim_aq: u8,
    /// Segmentation (§ 5.18.7.1), `0..=2`: `0` off; `1` codes a source
    /// activity map of 4 `SEG_LVL_ALT_Q` segments; `2` enables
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
    /// every row. `fast_md` 2 has no trial: above `1` it also ranks the
    /// compounds of searched vectors.
    pub compound_candidates: u8,
    /// References whose pairs the compound search takes, closest first by
    /// the § 7.7 ranking, `1..=7` (`REFS_PER_FRAME`, § 3). `3` in every
    /// row.
    pub compound_refs: u8,
    /// `jmvd_scale_mode` values a `JOINT_NEWMV` candidate tries, `1..=5`
    /// (`JOINT_NEWMV_SCALE_FACTOR_CNT`, § 3). `5` at p0; `1` (scale 0 only)
    /// in p1..p10.
    pub jmvd_scales: u8,
    /// Same-reference compound pairs also try `NEAR_NEWMV` and `NEW_NEWMV`
    /// (§ 5.20.7.6 `compound_mode_same_refs`), not only `NEAR_NEARMV`. Off
    /// in every row.
    pub same_ref_modes: bool,
    /// With adaptive MVD (`mvd_tools[0]`), each compound `NEWMV` trial also
    /// tries `use_amvd` (§ 5.20.7.6 `allow_amvd_mode`), `JOINT_NEWMV` with
    /// the scales below `JOINT_AMVD_SCALE_FACTOR_CNT`. Off in every row
    /// (`mvd_tools[0]` is off in every row).
    pub compound_amvd: bool,
    /// With adaptive MVD (`mvd_tools[0]`), the TIP `NEWMV` of `tip_newmv`
    /// also tries `use_amvd` (§ 5.20.7.6 `allow_amvd_mode`) and keeps the
    /// cheaper coding. Off in every row (not measured at p0).
    pub tip_amvd: bool,
    /// With `warp`, the best `WARPMV` of a leaf also tries each smooth-mask
    /// `warp_inter_intra` mode (§ 5.20.7.15), and at `2` each wedge, by luma
    /// SATD, `0..=2`. `2` at p0; `0` in p1..p10.
    pub warp_interintra: u8,
    /// With `warp`, each compound `NEW_NEWMV` trial also tries
    /// `use_local_warp` (§ 5.20.7.14). On at p0; off in p1..p10.
    pub compound_local_warp: bool,
    /// Inter frames start from the saved CDFs of a reference frame instead of
    /// the default CDFs, and the sequence enables CDF averaging.
    pub cdf_carry: bool,
    /// With `cdf_carry`, `avg_cdf_type = 1` (§ 5.4.8): inter frames average
    /// the saved CDFs across tiles instead of blending the primary
    /// reference's CDFs with a second reference's.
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
    /// `0` the first tile, `1` the middle tile (`TileCols * TileRows / 2`).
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
    /// Explicit reference maps (§ 5.4.6, § 5.18.2), `0..=8`: `0` off; `1` the
    /// sequence sets `explicit_ref_frame_map` and frames keep the default map;
    /// `n` above `1` makes inter frames code their map with at most `n - 1`
    /// references, the first of the default map.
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
    /// Quantizer matrices (`using_qmatrix`, § 5.18.6.2), `0..=4`: `0` off; `1`
    /// (`[10, 14]`), `2` (`[5, 9]`) and `3` (`[0, 14]`) select built-in
    /// matrices whose level rises linearly with `base_q_idx` over the band; `4`
    /// emits user-defined radial frequency-tilted `8x8`/`8x4`/`4x8` matrices in
    /// `OBU_QUANTIZATION_MATRIX` (§ 5.13, § 5.4.11) at level 8 before each key
    /// frame and reset point.
    pub quant_matrices: u8,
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
    /// `SWITCHABLE` frames whose winning inter leaf takes the filter with
    /// the lowest luma prediction SATD plus `interp_filter` rate at its final
    /// vectors; `2` also keeps a filter other than the winner's only when a
    /// trial confirms it.
    pub interp_filter_search: u8,
    /// Sequence MVD tools `[enable_adaptive_mvd, enable_mvd_sign_derive,
    /// enable_flex_mvres]`: a `NEWMV` also tries adaptive-MVD steps and
    /// coarser block precisions, and coarse differences derive one sign.
    pub mvd_tools: [bool; 3],
    /// Extended partitions: `0` off, `1` adds `HORZ_3` and `VERT_3`, `2` also
    /// the uneven 4-way shapes. `2` at p0; `0` in p1..p10.
    pub ext_partitions: u8,
    /// A three-way shape is tried only when the `NONE` cost is within this
    /// margin, in 1/256, of the best cost so far; `255` always tries it. `8`
    /// at p0; `0` in p1..p10.
    pub ext_three_way_margin: u8,
    /// An uneven four-way shape is tried only when the three-way shape of its
    /// axis costs within this margin, in 1/256, of the best; `255` always. `4`
    /// at p0; `0` in p1..p10.
    pub ext_four_way_margin: u8,
    /// Two-pass partition decision: an inter-frame superblock with
    /// lookahead motion takes first-pass levels from the open-loop motion
    /// alone, and searches a block only within this many binary partition
    /// levels of them; `255` searches every partition. At p7, frames of at
    /// most 480p search 1 level on mid frames, with `mds0_budgets` 2,1,1 on
    /// inter frames and `leaf_reuse` 2 on leaf frames; larger frames lose
    /// with these cells. With screen tools, `0` gives each 64x64 superblock of
    /// a lossy frame the cheapest tree of a first pass that prices intra
    /// blocks, copies, palettes, and in inter frames motion vectors.
    pub pd_window: Levels<u8>,
    /// The first pass charges each square this many bits besides its
    /// residual.
    pub pd0_leaf_bits: u8,
    /// Open-loop adaptive partition depth floor, per frame kind (`0..=32`,
    /// `0` off): during the first partition pass (`pd_window != 255`), a
    /// square of side at least 16 whose open-loop SAD per sample and quadrant
    /// spread stay below this QP-scaled threshold clamps its cell floor so the
    /// guided search does not split below that square.
    pub hme_depth_floor: Levels<u8>,
    /// Fast partition search level, per frame kind (`0..=4`, `0` off):
    /// `1` adds an open-loop spatial-variance first pass on frames without
    /// lookahead motion (defaulting `pd_window == 255` to `2`) and enforces
    /// early exit when `NONE` beats `SPLIT`; `2` codes a quadtree under
    /// first-pass guidance and merges coded quadrants into `HORZ` and `VERT`;
    /// `3` also prunes `HORZ` and `VERT` whenever `NONE` or `SPLIT` is codable;
    /// `4` codes a direct single-pass open-loop quadtree without speculative
    /// split trials. With screen tools `3` keeps the shape that the screen
    /// content prefers and `2` keeps both halvings of a square; a first pass of
    /// `pd_window` 0 replaces the level in lossy frames. At p5 and p6 the key
    /// and base frames take `1` above the [`CoeffLevel::High`] limit, and `2`
    /// and `3` up to it.
    pub fast_partition: Levels<u8>,
    /// Reference statistics: a leaf of an inter frame skips the intra search
    /// when no intra leaf of its primary reference covers its collocated
    /// area grown by this many 8x8 cells; `255` is off.
    pub ref_intra_margin: u8,
    /// Inter-first leaf decision, per frame kind: an inter leaf searches
    /// intra only when the lowest SATD of a few non-angular and cardinal
    /// luma modes is within this margin, in 1/16, of its lowest inter
    /// prediction cost; `255` searches every mode first.
    pub intra_gate: Levels<u8>,
    /// Chroma searches DC, the luma mode and CFL with derived alphas only.
    pub chroma_fast: Levels<bool>,
    /// The leaves of the chosen partition tree are searched again and keep the
    /// choice with the lowest cost at final quality. The search is the full
    /// one, but an inter frame with an `intra_gate` below `255` searches the
    /// staged list and the compounds. A frame coded in a single pass has no
    /// tree to refine. `All` at p2-p4, for mid and leaf frames at p1, and for
    /// key frames at p5; `Splits` for the other frames at p5 and at p6.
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
    /// The SDP chroma tree search, `0..=1`: `0` searches only the merges of
    /// the luma tree, `1` every partition the chroma node allows (§ 5.20.3.2).
    pub sdp_chroma_search: u8,
    /// Extended SDP (`enable_extended_sdp`, § 5.20.3.1) with `sdp`, `0..=2`:
    /// an inter-frame node may code an `INTRA_REGION`, an intra luma tree and
    /// one chroma block. `1` tries the region where the shared tree of the
    /// same partition chose intra leaves only, `2` at every eligible node. `1`
    /// at p0; `0` in p1..p10 and `SCREEN_PRESETS`.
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
    /// Luma loop-restoration unit sizes the Wiener-NS search tries,
    /// `1..=4`: the superblock size, then each larger size of § 5.18.7.11 up
    /// to 512 whose units do not cross a tile edge; the lowest RD cost wins.
    pub lr_unit_sizes: u8,
    /// Chroma loop-restoration unit sizes the Wiener-NS chroma search tries,
    /// `1..=4`: the size derived from the luma units, then each larger size
    /// of § 5.18.7.11 up to 512 at chroma scale whose units do not cross a
    /// tile edge; the lowest RD cost wins.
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
    /// `most_probable_stx_set` values whose three kernels a luma block ranks
    /// by kept energy in a leaf's final trial when its plain levels code
    /// `eob > 1`; the best gets one RD trial. `0` disables intra IST. `4` at
    /// p0 with `intra_ist_rd`, `1` at p1 and p2; `0` in p3..p10.
    pub ist_sets: u8,
    /// An intra luma block gives an RD trial to every kernel of the
    /// `ist_sets` sets in place of the one that keeps the most energy. On at
    /// p0; off in p1..p10.
    pub intra_ist_rd: bool,
    /// A chroma pair in a leaf's final trial tries the CCTX rotation that
    /// leaves V the least energy; off disables `enable_cctx`. On at p0-p7.
    pub cctx: bool,
    /// CCTX rotations a chroma pair compares by RD, least V energy first; `1`
    /// tries the best one only when it leaves less than the smaller plain
    /// plane, `6` tries every rotation.
    pub cctx_candidates: u8,
    /// The chroma candidates of a CFL leaf include the three MHCCP
    /// directions; off disables `enable_mhccp`. On at p0.
    pub mhccp: bool,
    /// The winning luma mode of an intra leaf gets one RD trial with
    /// `fsc_mode`; off disables `enable_fsc`. Off in every row: it pays only
    /// on screen content, whose preset rows turn it on.
    pub fsc: bool,
    /// Without `fsc`, `enable_idtx_intra` (§ 5.4.8): the winning luma mode of
    /// an intra leaf gets one RD trial with `fsc_mode`, which then codes a
    /// plain IDTX block without the FSC coefficient path (§ 5.20.5.5).
    pub idtx_intra: bool,
    /// A lossless intra leaf gets RD trials with `use_dpcm_y` and
    /// `use_dpcm_uv` (§ 5.20.5.5, § 5.20.5.6) in `V_PRED` and `H_PRED`. Off
    /// in `PRESETS`, on in `SCREEN_PRESETS`; only lossless frames code DPCM.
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
    /// The first frame switches the sequence to the screen-content row of
    /// its preset (screen IntraBC, FSC, palette, integer MV, lossless tools)
    /// when it looks like screen content.
    pub screen_detect: bool,
    /// Compare the best intra luma mode with `DC_PRED` palettes of 2 to 8
    /// frequent luma values. Only `SCREEN_PRESETS` enables palette trials by
    /// default. With `integer_mv` on, `allow_screen_content_tools` stays set
    /// even when palette search is off (§ 5.18.3.3).
    pub palette: bool,
    /// Key and `intra_only` frames code `allow_intrabc`, and each leaf of
    /// at most 64x64 (other than 64x64) gets an RD trial of the closest
    /// earlier copy of its luma that the block hashes find. Off in every
    /// row: it pays only on screen content, whose preset rows turn it on.
    pub intrabc: bool,
    /// With `intrabc`, key and `intra_only` frames also code
    /// `allow_local_intrabc = 1`, and the copy may come from the local area
    /// (§ 6.19.7.12). Off in `PRESETS`, on in `SCREEN_PRESETS`.
    pub intrabc_local: bool,
    /// Inter frames code `allow_intrabc = 1` with the local area only
    /// (§ 5.18.3.4), and their intra leaves get an IntraBC RD trial, also
    /// with `intrabc` off. Needs `intrabc_local`. Off in `PRESETS`, on in
    /// `SCREEN_PRESETS`.
    pub intrabc_inter: bool,
    /// `seq_max_bvp_drl_bits_minus_1`, `0..=2`: IntraBC leaves pick the
    /// nearest reference at `0`, or minimize coded syntax rate over
    /// `intrabc_drl + 2` references at `1..=2`. 0 in `PRESETS`, 2 in
    /// `SCREEN_PRESETS`.
    pub intrabc_drl: u8,
    /// With `intrabc`, leaves under 8 samples on a side, chroma-offset
    /// leaves among them, get an RD trial of the best copy at or within 4
    /// samples of a reference block vector. Off in `PRESETS`, on in
    /// `SCREEN_PRESETS`.
    pub intrabc_small: bool,
    /// With `intrabc`, the best whole-sample copy of a leaf gets a
    /// half-sample and then a quarter-sample refinement step, priced
    /// against the `BILINEAR` prediction from the source, and the leaf codes
    /// `intrabc_precision = 1` for a fractional vector. Off in every row,
    /// the screen-content rows too: not measured.
    pub intrabc_subpel: bool,
    /// With `intrabc`, each IntraBC candidate of a key-frame leaf gets a
    /// twin with `morph_pred = 1`, the § 7.13.3.26 brightness-adapted luma
    /// copy, and the leaf's RD trial picks one. Needs `bawp`, whose
    /// `enable_bawp` lets frames code `morph_pred`. Off in every row, the
    /// screen-content rows too: not measured.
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
    /// The DIP prediction with the lowest SATD gets one RD trial when it
    /// beats the best angular SATD; off disables `enable_dip`. On at p0.
    pub dip: bool,
    /// DIP predictions by SATD that get an RD trial: `1` gives the best one
    /// a trial when it beats the best angular SATD; more drop that gate.
    pub dip_trials: u8,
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
    /// blocks (`cdef_on_skip_txfm_frame_enable`) and keeps the cheaper. On
    /// at p0; off in p1..p10.
    pub cdef_on_skip: bool,
    /// With `loop_filter_search`, deblocking also moves the vertical and then
    /// the horizontal luma `DfDeltaQ` alone, or turns one direction off,
    /// when that lowers the luma SSE (§ 5.18.5.2).
    pub deblock_luma_split: bool,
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
    /// `enable_inter_ist`: in a leaf's final trial, a `DCT_DCT` inter luma
    /// block of at least 16x16 ranks the three secondary kernels by kept
    /// energy and gives the best one an RD trial. On at p0; off in p1..p10.
    pub inter_ist: bool,
    /// With `inter_ist`, an inter luma block gives an RD trial to every
    /// kernel in place of the one that keeps the most energy.
    pub inter_ist_rd: bool,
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
    /// the frame coded normally; `0` is off. `100` in every row.
    pub tip_output: u8,
    /// TIP output frame search, `0..=2`: `0` codes zero global MV, the sharp
    /// filter and no TIP deblocking; `1` also tries the regular and smooth
    /// TIP filters; `2` then tries the global MV rows and columns `-2..=2`
    /// (each axis alone, then the best row with the best column) and TIP
    /// deblocking when the sequence enables `df_sub_pu`. Each candidate is a
    /// whole TIP reconstruction scored by the TIP output RD cost.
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
    /// p0-p7.
    pub refinemv: bool,
    /// TIP refinement (`enable_tip_refinemv`): with `tip` and `opfl` or
    /// `refinemv`, TIP blocks and TIP output frames refine their projected
    /// vectors, and frames with a past and a future reference code no TIP
    /// weight; the `tip = 2` weight search is skipped. On at p0-p7.
    pub tip_refinemv: bool,
    /// Warped motion (`seq_enabled_motion_modes` `LOCALWARP`, `DELTAWARP`,
    /// `EXTENDWARP`), `0..=2`: inter frames code `allow_warpmv_mode`, at `1`
    /// with `global_motion` where the content turns or zooms, at `2` in a
    /// layer that picks warp. A leaf gives this many warp models of its best
    /// translational reference an RD trial when their luma SATD plus rate
    /// beats its `NEWMV`. `2` at p0, `1` at p1-p7, `0` from p8.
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
    /// (`wedge_interintra`, § 5.20.7.15) in the RD trials, `0..=1`. `1` at p0;
    /// `0` in p1..p10.
    pub interintra_search: u8,
    /// Block adaptive weighted prediction (`enable_bawp`; `allow_bawp` in the
    /// inter frames whose brightness differs from their references): the
    /// cheapest single-reference `NEWMV` of a leaf adds its best BAWP scale by
    /// luma SATD to the RD trials. The single pass of `fast_md` 2 ranks the
    /// implicit scale on the best candidate of a leaf in a base frame, if that
    /// has one reference and a large luma SATD: other leaves gain less than the
    /// second prediction costs. On in every row, off at p8-p10 with screen
    /// tools.
    pub bawp: bool,
    /// BAWP variants past the luma-ranked scale of the cheapest `NEWMV`,
    /// `0..=2`: `1` adds that scale without chroma weighting
    /// (`use_bawp_chroma = 0`), `2` also tries BAWP on every single-
    /// reference `NEARMV` candidate (§ 5.20.7.6). `0` in every row.
    pub bawp_search: u8,
    /// TIP blocks also try `NEWMV` (`tip_pred_mode = 1`, § 5.20.7.6): a
    /// pattern search scored by the decoder's TIP prediction. On at p0; off in
    /// p1..p10.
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
    /// Fast mode decision level per frame kind (`0..=2`; `0` is off). At p1,
    /// key and base frames take the full decision.
    pub fast_md: Levels<u8>,
    /// Psychovisual RD in percent: the trial distortion of a luma block
    /// adds its AC-energy loss (`TileSamples::block_ac_loss`). `0` in every row;
    /// `Tune::Vq` sets 50.
    pub psy_rd: u8,
    /// Wavefront search: the superblocks of one tile search in parallel,
    /// each once its left and top-right neighbours are committed, and price
    /// from CDFs averaged three to one from those two neighbours; one
    /// writer codes them in raster order with the exact CDFs. Superblock
    /// qindex targets stay on the `delta_q_res` steps of `base_q_idx`,
    /// where each row starts. Off searches in raster order from the exact
    /// running CDFs. On at p1-p10 and in every row of `SCREEN_PRESETS`.
    pub wavefront: bool,
    /// [`crate::TileLayout::Auto`] codes up to four tiles by the frame size.
    /// Off in the screen-content rows, where tiles cost 2 to 19% bitrate, and
    /// in lossless coding. On at p8-p10.
    pub auto_tiles: bool,
}

/// The resolution class of a frame, by luma area.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ResolutionClass {
    /// At most 480p (854x480).
    #[default]
    Sd,
    /// At most 1080p (1920x1088).
    Hd,
    /// Larger than 1080p.
    Uhd,
}

impl ResolutionClass {
    /// The class of a `width` x `height` frame.
    #[must_use]
    pub const fn of(width: u32, height: u32) -> Self {
        match width as u64 * height as u64 {
            ..=409_920 => Self::Sd,
            409_921..=2_088_960 => Self::Hd,
            _ => Self::Uhd,
        }
    }
}

/// The kind of a frame in the mini-GOP hierarchy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FrameKind {
    /// A key frame.
    #[default]
    Key,
    /// An inter frame of mini-GOP layer 0.
    Base,
    /// An inter frame above layer 0 that refreshes a reference slot.
    Mid,
    /// An inter frame above layer 0 that refreshes no reference slot.
    Leaf,
}

impl FrameKind {
    /// The kind of a frame of `frame_type` on mini-GOP `layer` that
    /// refreshes the slots of `refresh_frame_flags`.
    #[must_use]
    pub const fn of(frame_type: FrameType, layer: u8, refresh_frame_flags: u32) -> Self {
        match (frame_type, layer, refresh_frame_flags) {
            (FrameType::Key, ..) => Self::Key,
            (_, 0, _) => Self::Base,
            (_, _, 0) => Self::Leaf,
            _ => Self::Mid,
        }
    }
}

/// The coefficient level of a frame, from its qindex: a fine quantizer
/// leaves high levels.
///
/// The limit 104 is the qindex of a base frame at CRF 32. Up to it, the wider
/// partition search of [`PresetParams::fast_partition`] costs more work at p5
/// and p6 than its gain in rate is worth; the gain grows with the qindex. No
/// preset row uses the limit 192.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CoeffLevel {
    /// qindex above 192.
    Low,
    /// qindex 105..=192.
    #[default]
    Normal,
    /// qindex at most 104.
    High,
}

impl CoeffLevel {
    /// The level of a frame coded at `qindex`.
    #[must_use]
    pub const fn of(qindex: u32) -> Self {
        match qindex {
            ..=104 => Self::High,
            105..=192 => Self::Normal,
            _ => Self::Low,
        }
    }
}

/// The context a [`Levels`] field takes its value for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PresetContext {
    /// The resolution class.
    pub resolution: ResolutionClass,
    /// The frame kind.
    pub frame: FrameKind,
    /// The coefficient level.
    pub coeff: CoeffLevel,
}

impl PresetContext {
    /// All stored contexts in frame, resolution and coefficient order.
    pub const ALL: [Self; 36] = {
        let frames = [
            FrameKind::Key,
            FrameKind::Base,
            FrameKind::Mid,
            FrameKind::Leaf,
        ];
        let resolutions = [
            ResolutionClass::Sd,
            ResolutionClass::Hd,
            ResolutionClass::Uhd,
        ];
        let levels = [CoeffLevel::Low, CoeffLevel::Normal, CoeffLevel::High];
        let mut contexts = [Self {
            frame: FrameKind::Key,
            resolution: ResolutionClass::Sd,
            coeff: CoeffLevel::Low,
        }; 36];
        let mut i = 0;
        while i < contexts.len() {
            contexts[i] = Self {
                frame: frames[i / 9],
                resolution: resolutions[(i / 3) % 3],
                coeff: levels[i % 3],
            };
            i += 1;
        }
        contexts
    };
}

/// One value of a preset field per [`PresetContext`]: 4 frame kinds by 3
/// resolution classes by 3 coefficient levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Levels<T>([T; 36]);

impl<T: Copy> Levels<T> {
    /// `value` in every context.
    #[must_use]
    pub const fn all(value: T) -> Self {
        Self([value; 36])
    }

    /// One value per frame kind (key, base, mid, leaf).
    #[must_use]
    pub const fn by_frame(values: [T; 4]) -> Self {
        let mut out = [values[0]; 36];
        let mut i = 0;
        while i < out.len() {
            out[i] = values[i / 9];
            i += 1;
        }
        Self(out)
    }

    /// The value in `context`.
    #[must_use]
    pub const fn at(&self, context: PresetContext) -> T {
        self.0
            [context.frame as usize * 9 + context.resolution as usize * 3 + context.coeff as usize]
    }

    /// The values of every context.
    #[must_use]
    pub const fn values(&self) -> &[T; 36] {
        &self.0
    }
}

/// One [`Levels::by_frame`] per preset from one row of 11 values per frame
/// kind (key, base, mid, leaf).
const fn frames<T: Copy>(rows: [[T; 11]; 4]) -> [Levels<T>; 11] {
    let mut out = [Levels::all(rows[0][0]); 11];
    let mut i = 0;
    while i < out.len() {
        out[i] = Levels::by_frame([rows[0][i], rows[1][i], rows[2][i], rows[3][i]]);
        i += 1;
    }
    out
}

/// [`frames`] of `rows`, with the [`ResolutionClass::Sd`] contexts from
/// `sd` instead. In the table, the `sd` cells that differ search less on
/// inter frames at p7 (see `pd_window`) or boost the key frame (see
/// `key_qindex_boost`); 720p loses with them.
const fn frames_sd<T: Copy>(rows: [[T; 11]; 4], sd: [[T; 11]; 4]) -> [Levels<T>; 11] {
    with_class(frames(rows), frames(sd), 3, ResolutionClass::Sd as usize)
}

/// [`frames`] of `rows`, with the [`CoeffLevel::High`] contexts from `high`
/// instead.
const fn frames_high<T: Copy>(rows: [[T; 11]; 4], high: [[T; 11]; 4]) -> [Levels<T>; 11] {
    with_class(frames(rows), frames(high), 1, CoeffLevel::High as usize)
}

/// `rows`, with the contexts of `class` from `other` instead, on the axis of
/// [`Levels`] whose classes are `stride` cells apart.
const fn with_class<T: Copy>(
    mut rows: [Levels<T>; 11],
    other: [Levels<T>; 11],
    stride: usize,
    class: usize,
) -> [Levels<T>; 11] {
    let mut i = 0;
    while i < 11 * 36 {
        let (preset, cell) = (i / 36, i % 36);
        if cell / stride % 3 == class {
            rows[preset].0[cell] = other[preset].0[cell];
        }
        i += 1;
    }
    rows
}

/// A preset field override that [`PresetParams::set`] rejects.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PresetError {
    /// No [`PresetParams`] field has this name.
    #[error("unknown preset field `{name}`; valid fields: {}", PresetParams::FIELDS.join(", "))]
    UnknownField {
        /// The requested name.
        name: String,
    },
    /// The value does not parse as the field's type or is outside its range.
    #[error("preset field `{field}` does not accept `{value}`; expected {expected}")]
    InvalidValue {
        /// The field.
        field: &'static str,
        /// The rejected value.
        value: String,
        /// The values the field accepts.
        expected: &'static str,
    },
    /// A field is outside the range the encoder supports, alone or against
    /// another field.
    #[error("preset field `{field}` = {value} is outside {allowed}")]
    OutOfRange {
        /// The field.
        field: &'static str,
        /// Its value.
        value: u16,
        /// The supported range.
        allowed: String,
    },
}

impl PresetParams {
    /// Whether a lossless encode refuses the override `name=value`: a
    /// non-zero `segmentation`, `quant_matrices` or plane quantizer delta,
    /// which has no lossless meaning.
    pub(crate) fn lossless_refuses(name: &str, value: &str) -> bool {
        matches!(
            name,
            "segmentation" | "quant_matrices" | "y_dc_delta_q" | "u_delta_q" | "v_delta_q"
        ) && value != "0"
    }

    /// Switches off every search that a lossless frame forbids (§ 5.18.2
    /// `CodedLossless`: TCQ, parity hiding, delta-q, the loop filters) or that
    /// changes the coded samples (RDOQ, the temporal filter, TIP output), and
    /// the tools whose lossless forms are a later search (IST, CCTX, DDT,
    /// inter-frame IntraBC) or need a lossless field (FSC, IDTX, transform
    /// types, palette, IntraBC).
    #[cfg(test)]
    pub(crate) fn set_lossless(&mut self) {
        self.set_lossless_with(|_| {});
    }

    /// Reports each field the lossless policy sets, including fields that already match.
    pub(crate) fn set_lossless_with(&mut self, mut forced: impl FnMut(&'static str)) {
        macro_rules! force {
            ($($field:ident = $value:expr;)*) => {
                $(self.$field = $value; forced(stringify!($field));)*
            };
        }
        force! {
            rdoq = false;
            rdoq_every_type = false;
            parity_hiding = false;
            tcq = Levels::all(false);
            tcq_search_trellis = false;
            tcq_type_trellis = false;
            tx_type_depth = Levels::all(u8::from(self.lossless_inter_tx > 0));
            tx_partition_search = Levels::all(false);
            inter_tx_split = 0;
            tpl_delta_q = 0;
            tpl_pyramid = 0;
            ssim_aq = 0;
            segmentation = 0;
            quant_matrices = 0;
            tf_frames = Levels::all(0);
            tf_strength = Levels::all(0);
            tip_output = 0;
            ist_sets = 0;
            intra_ist_rd = false;
            inter_ist = false;
            inter_ist_rd = false;
            inter_ddt = false;
            cctx = false;
            fsc = self.lossless_fsc == 2;
            idtx_intra = self.lossless_fsc > 0;
            palette = self.lossless_palette;
            intrabc = self.lossless_intrabc;
            intrabc_inter = false;
            y_dc_delta_q = 0;
            u_delta_q = 0;
            v_delta_q = 0;
            auto_tiles = false;
        }
        if self.lossless_inter_tx > 0 {
            force! { tx_type_model_keep = Levels::all(0); }
        }
    }

    /// `[y_dc_delta_q, u_delta_q, v_delta_q]`, the plane quantizer deltas of every frame.
    pub(crate) const fn plane_delta_q(&self) -> [i8; 3] {
        [self.y_dc_delta_q, self.u_delta_q, self.v_delta_q]
    }

    pub(crate) fn ref_slots(&self) -> u8 {
        match self.num_ref_frames {
            0 => 8,
            slots => slots,
        }
    }

    /// Capacity for every tail and switch position. Each bisection holds a
    /// hidden frame in addition to the newest shown frame and any RAS key.
    /// The three columns cover temporal layers 1, 2 and 3 in both output
    /// modes. Higher layers cannot replace lower ones, so size 13 can need
    /// more slots than 14. Restricted switches add a layer-0 plan under
    /// repacking. See `accepted_slot_counts_cover_short_and_full_plans`.
    pub(crate) fn required_slots(&self, size: u8) -> u8 {
        let pinned = u8::from(self.switch_type == 1);
        if self.max_tlayer_id == 0 || size == 1 {
            return 1 + size.ilog2() as u8 + pinned;
        }

        let slots = match size {
            2..=3 => [3, 3, 3],
            4..=6 => [5, 4, 4],
            7..=12 => [6, 7, 8],
            13 => [6, 8, 13],
            14..=26 => [7, 8, 11],
            27 => [7, 9, 11],
            _ => [8, 9, 11],
        }[usize::from(self.max_tlayer_id - 1)];
        if self.switch_type != 2 || self.implicit_output {
            return slots + pinned;
        }
        slots
            + match (self.max_tlayer_id, size) {
                (3, 13) => 3,
                (3, 7..) => 2,
                (2, 7..) if self.sef_repeat => 2,
                _ => 1,
            }
    }

    /// Checks the ranges the encoder supports, per field and across fields;
    /// every [`PRESETS`] row passes, a row with overrides may not.
    ///
    /// # Errors
    /// Returns [`PresetError::OutOfRange`] for the first field outside its range.
    pub fn validate(&self) -> core::result::Result<(), PresetError> {
        let check = |field, value: u8, range: PresetIntegerRange, bound: &str| {
            let PresetIntegerRange { min, max } = range;
            if (min..=max).contains(&i32::from(value)) {
                Ok(())
            } else {
                Err(PresetError::OutOfRange {
                    field,
                    value: value.into(),
                    allowed: format!("{min}..={max}{bound}"),
                })
            }
        };
        macro_rules! check {
            ($field:ident) => {
                check(stringify!($field), self.$field, ranges::$field, "")
            };
        }
        check!(max_block_log2)?;
        if self.intrabc_morph && !self.bawp {
            return Err(PresetError::OutOfRange {
                field: "intrabc_morph",
                value: 1,
                allowed: "0 without bawp (morph_pred needs enable_bawp)".to_owned(),
            });
        }
        if self.intrabc_inter && !self.intrabc_local {
            return Err(PresetError::OutOfRange {
                field: "intrabc_inter",
                value: 1,
                allowed: "0 without intrabc_local (inter frames code only the local area)"
                    .to_owned(),
            });
        }
        if i32::from(self.sb256_min_height) < ranges::sb256_min_height.min {
            return Err(PresetError::OutOfRange {
                field: "sb256_min_height",
                value: self.sb256_min_height,
                allowed: format!(
                    "{}..={}",
                    ranges::sb256_min_height.min,
                    ranges::sb256_min_height.max
                ),
            });
        }
        for &min in self.min_block_log2.values() {
            check(
                "min_block_log2",
                min,
                PresetIntegerRange::new(ranges::min_block_log2.min, self.max_block_log2.into()),
                " (max_block_log2)",
            )?;
        }
        for &modes in self.intra_modes.values() {
            check("intra_modes", modes, ranges::intra_modes, "")?;
        }
        for &budget in self.mds0_budgets.values().as_flattened() {
            check("mds0_budgets", budget, ranges::mds0_budgets, " per class")?;
        }
        for &level in self.skip_early_breakout.values() {
            check(
                "skip_early_breakout",
                level,
                ranges::skip_early_breakout,
                "",
            )?;
        }
        for &level in self.fast_md.values() {
            check("fast_md", level, ranges::fast_md, "")?;
        }
        check!(subpel_depth)?;
        for &level in self.fast_me.values() {
            check("fast_me", level, ranges::fast_me, "")?;
        }
        check!(loop_filter_search)?;
        for &level in self.fast_filter_search.values() {
            check("fast_filter_search", level, ranges::fast_filter_search, "")?;
        }
        check!(mini_gop_size)?;
        check(
            "bitrate_mini_gop_size",
            self.bitrate_mini_gop_size,
            PresetIntegerRange::new(ranges::bitrate_mini_gop_size.min, self.mini_gop_size.into()),
            " (..mini_gop_size)",
        )?;
        check(
            "lookahead_frames",
            self.lookahead_frames,
            PresetIntegerRange::new(self.mini_gop_size.into(), ranges::lookahead_frames.max),
            " (mini_gop_size..)",
        )?;
        check!(drl_bits)?;
        check!(intrabc_drl)?;
        check!(lossless_inter_tx)?;
        check!(lossless_fsc)?;
        check!(reduced_tx_set)?;
        check!(tx_eob_skip)?;
        if !matches!(self.max_pb_aspect_ratio, 0 | 2 | 4) {
            return Err(PresetError::OutOfRange {
                field: "max_pb_aspect_ratio",
                value: self.max_pb_aspect_ratio.into(),
                allowed: "0, 2 or 4 (MaxPbAspectRatio, § 5.4.3)".to_owned(),
            });
        }
        check(
            "ccso_unit_sb",
            u8::from(self.ccso_unit_sb),
            PresetIntegerRange::new(0, i32::from(self.ccso_candidates > 0)),
            " (1 needs ccso_candidates: § 5.4.10 codes ccso_unit_matches_sb_size with enable_ccso)",
        )?;
        check(
            "gdf_unit_sb",
            u8::from(self.gdf_unit_sb),
            PresetIntegerRange::new(
                0,
                i32::from(self.gdf_candidates > 0 && self.max_block_log2 <= 6),
            ),
            " (1 needs gdf_candidates and 64x64 superblocks, max_block_log2 at most 6: \
             § 5.4.10 codes gdf_unit_matches_sb_size with enable_gdf at BLOCK_64X64)",
        )?;
        check!(tpl_delta_q)?;
        check!(tpl_pyramid)?;
        check!(ssim_aq)?;
        check!(segmentation)?;
        check!(psy_rd)?;
        check!(chroma_lambda_pct)?;
        check!(lambda_pct)?;
        for &frames in self.tf_frames.values() {
            check("tf_frames", frames, ranges::tf_frames, "")?;
        }
        for &floor in self.hme_depth_floor.values() {
            check("hme_depth_floor", floor, ranges::hme_depth_floor, "")?;
        }
        for &level in self.fast_partition.values() {
            check("fast_partition", level, ranges::fast_partition, "")?;
        }
        check!(delta_q_res)?;
        check!(interp_filter_search)?;
        check!(ext_partitions)?;
        check!(sdp_chroma_search)?;
        check!(extended_sdp)?;
        check!(wiener_ns_classes)?;
        check!(gdf_candidates)?;
        check!(cdef_strengths)?;
        check!(ccso_candidates)?;
        check!(ccso_bo_band_log2)?;
        check!(ccso_reuse)?;
        check!(lr_unit_sizes)?;
        check!(lr_chroma_unit_sizes)?;
        check!(deblock_offset_bits)?;
        check!(cdef_pairs)?;
        check(
            "cdef_on_skip_mode",
            self.cdef_on_skip_mode,
            PresetIntegerRange::new(
                ranges::cdef_on_skip_mode.min,
                if self.cdef_on_skip {
                    1
                } else {
                    ranges::cdef_on_skip_mode.max
                },
            ),
            " (2, CDEF_ON_SKIP_TXFM_DISABLED, refuses cdef_on_skip: § 5.4.10)",
        )?;
        check!(compound_refs)?;
        check!(jmvd_scales)?;
        check!(interintra_search)?;
        check!(warp_interintra)?;
        check!(bawp_search)?;
        check!(tip)?;
        check!(cdf_update_tile)?;
        check!(long_term_id_bits)?;
        check!(max_tlayer_id)?;
        check!(layer_records)?;
        check!(num_ref_frames)?;
        check!(switch_frames)?;
        if self.open_loop_key > 0
            && (self.long_term_id_bits > 0 || self.max_tlayer_id > 0 && !self.implicit_output)
        {
            return Err(PresetError::OutOfRange {
                field: "open_loop_key",
                value: self.open_loop_key.into(),
                allowed: "0 with long_term_id_bits > 0 or temporal layers without implicit_output (§ 7.3.6)".into(),
            });
        }
        check(
            "switch_type",
            self.switch_type,
            PresetIntegerRange::new(0, if self.switch_frames > 0 { 2 } else { 0 }),
            " (above 0 needs switch_frames > 0)",
        )?;
        if self.switch_type == 1 && self.long_term_id_bits == 0 {
            return Err(PresetError::OutOfRange {
                field: "switch_type",
                value: 1,
                allowed: "0 or 2 when long_term_id_bits = 0 (RAS needs the key frame's id)".into(),
            });
        }
        for size in [self.mini_gop_size, self.bitrate_mini_gop_size] {
            if self.sef_repeat && matches!((self.max_tlayer_id, size), (2.., 3) | (3, 5 | 6)) {
                let max = size.ilog2();
                return Err(PresetError::OutOfRange {
                    field: "max_tlayer_id",
                    value: self.max_tlayer_id.into(),
                    allowed: format!("0..={max} with sef_repeat and a mini-GOP of {size}"),
                });
            }
            let required = self.required_slots(size);
            if self.ref_slots() < required {
                return Err(PresetError::OutOfRange {
                    field: "num_ref_frames",
                    value: self.num_ref_frames.into(),
                    allowed: format!(
                        "{required}..=16 for a mini-GOP of {size} (0 selects 8 slots)"
                    ),
                });
            }
        }
        check!(explicit_refs)?;
        check!(seq_tile_info)?;
        check!(tip_output)?;
        check!(tip_output_search)?;
        check!(quant_matrices)?;
        check(
            "tip_refinemv",
            u8::from(self.tip_refinemv),
            PresetIntegerRange::new(
                0,
                i32::from(self.opfl || self.opfl_refine_choose || self.refinemv),
            ),
            " (1 needs opfl, opfl_refine_choose, or refinemv)",
        )?;
        check!(warp)?;
        check!(compound_types)?;
        check!(global_motion)
    }
}

/// The largest [`PresetParams::compound_types`]; tests also take
/// [`crate::mode_decision::FORCED_COMPOUND_TYPES`].
#[cfg(not(test))]
const MAX_COMPOUND_TYPES: u8 = 2;
#[cfg(test)]
const MAX_COMPOUND_TYPES: u8 = crate::mode_decision::FORCED_COMPOUND_TYPES;

/// A [`PresetParams`] field type that [`PresetParams::set`] parses.
trait FieldValue: Sized {
    /// The accepted values, for [`PresetError::InvalidValue`].
    const EXPECTED: &'static str;
    const SHAPE: PresetFieldShape = PresetFieldShape::Scalar(Self::KIND);
    const KIND: PresetValueKind;
    const INTEGER_RANGE: Option<PresetIntegerRange>;
    fn value_at(&self, context: PresetContext) -> PresetFieldValue;
    fn parse(value: &str) -> Option<Self>;
}

impl FieldValue for u8 {
    const KIND: PresetValueKind = PresetValueKind::U8;
    const INTEGER_RANGE: Option<PresetIntegerRange> =
        Some(PresetIntegerRange::new(0, u8::MAX as i32));
    fn value_at(&self, _: PresetContext) -> PresetFieldValue {
        PresetFieldValue::U8(*self)
    }

    const EXPECTED: &'static str = "an integer in 0..=255";
    fn parse(value: &str) -> Option<Self> {
        value.parse().ok()
    }
}

const PLANE_DELTA_RANGE: PresetIntegerRange = PresetIntegerRange::new(-64, 63);

impl FieldValue for i8 {
    const KIND: PresetValueKind = PresetValueKind::I8;
    const INTEGER_RANGE: Option<PresetIntegerRange> = Some(PLANE_DELTA_RANGE);
    fn value_at(&self, _: PresetContext) -> PresetFieldValue {
        PresetFieldValue::I8(*self)
    }

    const EXPECTED: &'static str = "an integer in -64..=63 (su(7), § 5.18.6.3)";
    fn parse(value: &str) -> Option<Self> {
        value
            .parse()
            .ok()
            .filter(|&v| (PLANE_DELTA_RANGE.min..=PLANE_DELTA_RANGE.max).contains(&i32::from(v)))
    }
}

impl FieldValue for u16 {
    const KIND: PresetValueKind = PresetValueKind::U16;
    const INTEGER_RANGE: Option<PresetIntegerRange> =
        Some(PresetIntegerRange::new(0, u16::MAX as i32));
    fn value_at(&self, _: PresetContext) -> PresetFieldValue {
        PresetFieldValue::U16(*self)
    }

    const EXPECTED: &'static str = "an integer in 0..=65535";
    fn parse(value: &str) -> Option<Self> {
        value.parse().ok()
    }
}

impl FieldValue for bool {
    const KIND: PresetValueKind = PresetValueKind::Bool;
    const INTEGER_RANGE: Option<PresetIntegerRange> = None;
    fn value_at(&self, _: PresetContext) -> PresetFieldValue {
        PresetFieldValue::Bool(*self)
    }

    const EXPECTED: &'static str = "0, 1, false or true";
    fn parse(value: &str) -> Option<Self> {
        match value {
            "0" | "false" => Some(false),
            "1" | "true" => Some(true),
            _ => None,
        }
    }
}

/// What the refinement of the leaves of a chosen partition tree tries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LeafRefine {
    /// No refinement.
    #[default]
    Off,
    /// All choices of a leaf.
    All,
    /// The transform partitions of a leaf with a residual.
    Splits,
}

impl FieldValue for LeafRefine {
    const KIND: PresetValueKind = PresetValueKind::U8;
    const INTEGER_RANGE: Option<PresetIntegerRange> =
        Some(PresetIntegerRange::new(0, Self::Splits as i32));
    fn value_at(&self, _: PresetContext) -> PresetFieldValue {
        PresetFieldValue::U8(*self as u8)
    }

    const EXPECTED: &'static str = "0 or false, 1 or true, or 2";
    fn parse(value: &str) -> Option<Self> {
        match value {
            "0" | "false" => Some(Self::Off),
            "1" | "true" => Some(Self::All),
            "2" => Some(Self::Splits),
            _ => None,
        }
    }
}

impl FieldValue for [u8; 3] {
    const KIND: PresetValueKind = PresetValueKind::U8Triple;
    const INTEGER_RANGE: Option<PresetIntegerRange> = u8::INTEGER_RANGE;
    fn value_at(&self, _: PresetContext) -> PresetFieldValue {
        PresetFieldValue::U8Triple(*self)
    }

    const EXPECTED: &'static str = "three comma-separated integers in 0..=255, such as 6,2,4";
    fn parse(value: &str) -> Option<Self> {
        parse_triple(value)
    }
}

fn parse_levels_dyn(
    value: &str,
    parse_one: &mut dyn FnMut(usize, &str) -> Option<()>,
) -> Option<bool> {
    if parse_one(0, value).is_some() {
        return Some(true);
    }
    let separator = if value.contains('/') { '/' } else { ',' };
    let mut parts = value.split(separator);
    for idx in 0..4 {
        parse_one(idx, parts.next()?)?;
    }
    parts.next().is_none().then_some(false)
}

impl<T: FieldValue + Copy + Default> FieldValue for Levels<T> {
    const SHAPE: PresetFieldShape = PresetFieldShape::Contextual(Self::KIND);
    const KIND: PresetValueKind = T::KIND;
    const INTEGER_RANGE: Option<PresetIntegerRange> = T::INTEGER_RANGE;
    fn value_at(&self, context: PresetContext) -> PresetFieldValue {
        self.at(context).value_at(context)
    }

    const EXPECTED: &'static str = "one value for every frame, or four values for key, base, mid and leaf frames, separated by commas (by slashes for mds0_budgets)";
    fn parse(value: &str) -> Option<Self> {
        let mut parsed = [T::default(); 4];
        let all = parse_levels_dyn(value, &mut |idx, part| {
            parsed[idx] = T::parse(part)?;
            Some(())
        })?;
        Some(if all {
            Self::all(parsed[0])
        } else {
            Self::by_frame(parsed)
        })
    }
}

impl FieldValue for [bool; 3] {
    const KIND: PresetValueKind = PresetValueKind::BoolTriple;
    const INTEGER_RANGE: Option<PresetIntegerRange> = None;
    fn value_at(&self, _: PresetContext) -> PresetFieldValue {
        PresetFieldValue::BoolTriple(*self)
    }

    const EXPECTED: &'static str = "three comma-separated flags, such as 1,0,1";
    fn parse(value: &str) -> Option<Self> {
        parse_triple(value)
    }
}

fn parse_triple_dyn(
    value: &str,
    parse_one: &mut dyn FnMut(usize, &str) -> Option<()>,
) -> Option<()> {
    let mut parts = value.split(',');
    for idx in 0..3 {
        parse_one(idx, parts.next()?)?;
    }
    parts.next().is_none().then_some(())
}

fn parse_triple<T: FieldValue + Copy + Default>(value: &str) -> Option<[T; 3]> {
    let mut parsed = [T::default(); 3];
    parse_triple_dyn(value, &mut |idx, part| {
        parsed[idx] = T::parse(part)?;
        Some(())
    })?;
    Some(parsed)
}

trait AssignField {
    fn assign(&mut self, value: &str) -> core::result::Result<(), &'static str>;
}

impl<T: FieldValue> AssignField for T {
    fn assign(&mut self, value: &str) -> core::result::Result<(), &'static str> {
        *self = T::parse(value).ok_or(T::EXPECTED)?;
        Ok(())
    }
}

fn assign_field(
    slot: &mut dyn AssignField,
    field: &'static str,
    value: &str,
) -> core::result::Result<&'static str, PresetError> {
    slot.assign(value)
        .map(|()| field)
        .map_err(|expected| PresetError::InvalidValue {
            field,
            value: value.to_owned(),
            expected,
        })
}

/// Builds the preset rows, field descriptors and setter from one table.
/// Each field takes help text, optional validation bounds and 11 preset values.
macro_rules! preset_table {
    (
        preset: [p0, p1, p2, p3, p4, p5, p6, p7, p8, p9, p10],
        $($group:ident { $($help:literal $([$min:expr, $max:expr])? $field:ident: $values:expr,)* })*
    ) => {
        /// Search limits indexed by preset: `0` is the slowest and best, `10` the fastest.
        pub const PRESETS: [PresetParams; 11] = {
            const fn preset(i: usize) -> PresetParams {
                PresetParams { $($($field: { let values: [_; 11] = $values; values[i] },)*)* }
            }
            [
                preset(0), preset(1), preset(2), preset(3), preset(4), preset(5),
                preset(6), preset(7), preset(8), preset(9), preset(10),
            ]
        };

        mod ranges {
            use super::PresetIntegerRange;

            $($($(
                #[expect(non_upper_case_globals, reason = "the name matches the preset field")]
                pub(super) const $field: PresetIntegerRange = PresetIntegerRange::new($min, $max);
            )?)*)*
        }

        impl PresetParams {
            /// Describes each accepted override field, in table order.
            pub const FIELD_DESCRIPTORS: &'static [PresetField] = &[
                $($(
                    PresetField::new(
                        stringify!($field),
                        PresetGroup::$group,
                        $help,
                        preset_table!(@range $field $(, $min)?),
                        |p| &p.$field,
                        |p, context| p.$field.value_at(context),
                    ),
                )*)*
            ];

            /// Finds the descriptor for one exact override key.
            #[must_use]
            pub fn field(name: &str) -> Option<&'static PresetField> {
                Self::FIELD_DESCRIPTORS.iter().find(|field| field.name == name)
            }

            /// The field names [`Self::set`] accepts, in table order.
            pub const FIELDS: &'static [&'static str] = &[$($(stringify!($field),)*)*];

            /// Sets the field `name` to `value`: an integer in the field's
            /// type range, `0`, `1`, `false` or `true` for a flag, one value
            /// or four comma-separated values (key, base, mid, leaf frames)
            /// for a [`Levels`] field, three comma-separated flags for
            /// `mvd_tools`, and three comma-separated integers, or four such
            /// triples separated by `/`, for `mds0_budgets`.
            ///
            /// # Errors
            /// Returns [`PresetError::UnknownField`] when no field has this
            /// name, or [`PresetError::InvalidValue`] when `value` does not fit
            /// the field.
            pub fn set(&mut self, name: &str, value: &str) -> core::result::Result<(), PresetError> {
                self.set_field(name, value).map(|_| ())
            }

            pub(crate) fn set_field(
                &mut self,
                name: &str,
                value: &str,
            ) -> core::result::Result<&'static str, PresetError> {
                let (field, slot): (&'static str, &mut dyn AssignField) = match name {
                    $($(stringify!($field) => (stringify!($field), &mut self.$field),)*)*
                    _ => return Err(PresetError::UnknownField { name: name.to_owned() }),
                };
                assign_field(slot, field, value)
            }
        }
    };
    (@range $field:ident, $min:expr) => { Some(ranges::$field) };
    (@range $field:ident) => { None };
}

#[rustfmt::skip]
preset_table! {
    preset:                    [   p0,    p1,    p2,    p3,    p4,    p5,    p6,    p7,    p8,    p9,   p10],
    Partition {
        "Smallest square block size to search, as a base-2 logarithm. The maximum block size limits this value." [2, 8]
        min_block_log2:        frames([
                               [    2,     2,     2,     2,     2,     2,     2,     3,     3,     3,     3],
                               [    2,     2,     2,     2,     2,     2,     3,     3,     3,     3,     3],
                               [    2,     2,     2,     2,     2,     2,     3,     3,     3,     3,     3],
                               [    2,     2,     2,     2,     2,     2,     3,     3,     3,     3,     3]]),
        "Largest square block size to search, as a base-2 logarithm." [2, 8]
        max_block_log2:        [    8,     8,     6,     6,     6,     6,     6,     6,     6,     6,     6],
        "Minimum frame height in samples for 256x256 superblocks. Requires max_block_log2 of 8." [64, u16::MAX as i32]
        sb256_min_height:      [  720,   720,   720,   720,   720,   720,   720,   720,   720,   720,   720],
        "Code reduce_pb_aspect_ratio: leaves at most this aspect ratio, 2 or 4. Zero keeps every aspect ratio." [0, 4]
        max_pb_aspect_ratio:   [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Stop the partition search when the unsplit cost is at most the best split cost."
        partition_early_exit:  frames([
                               [false,  true,  true,  true,  true,  true,  true,  true,  true,  true,  true],
                               [false,  true,  true,  true,  true,  true,  true,  true,  true,  true,  true],
                               [false,  true,  true,  true,  true,  true,  true,  true,  true,  true,  true],
                               [false,  true,  true,  true,  true,  true,  true,  true,  true,  true,  true]]),
        "Threshold for ending the partition search after testing an unsplit block. Zero disables this check."
        none_breakout:         frames([
                               [    1,     1,     1,     1,     1,     1,     1,     4,     4,     4,     4],
                               [    1,     1,     1,     1,     1,     1,     1,     4,     4,     4,     4],
                               [    1,     1,     1,     1,     1,     1,     1,     4,     4,     4,     4],
                               [    1,     1,     1,     1,     1,     1,     1,     4,     4,     4,     4]]),
        "Largest unsplit block with no coefficients that can end the search, as a base-2 logarithm of luma area."
        breakout_area:         frames([
                               [  255,   255,   255,   255,   255,   255,   255,   255,   255,   255,   255],
                               [  255,   255,   255,   255,   255,   255,   255,   255,   255,   255,   255],
                               [   10,    10,    10,    10,    10,    10,    10,    10,   255,   255,   255],
                               [   10,    10,    10,    10,    10,    10,    10,    10,   255,   255,   255]]),
        "Reuse decisions when different partition paths reach the same block. Use 0 for none, 1 for inter, or 2 for all."
        leaf_reuse:            frames_sd([
                               [    1,     1,     1,     1,     1,     1,     1,     1,     2,     2,     2],
                               [    1,     1,     1,     1,     1,     1,     1,     1,     2,     2,     2],
                               [    1,     1,     1,     1,     1,     1,     1,     1,     2,     2,     2],
                               [    1,     1,     1,     1,     1,     1,     1,     1,     2,     2,     2]], [
                               [    1,     1,     1,     1,     1,     1,     1,     1,     2,     2,     2],
                               [    1,     1,     1,     1,     1,     1,     1,     1,     2,     2,     2],
                               [    1,     1,     1,     1,     1,     1,     1,     1,     2,     2,     2],
                               [    1,     1,     1,     1,     1,     1,     1,     2,     2,     2,     2]]),
        "Depth of the search for extended partition shapes. Zero disables this search." [0, 2]
        ext_partitions:        [    2,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Cost margin in units of 1/256 for testing three-way partitions. Use 255 to always test these partitions."
        ext_three_way_margin:  [    8,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Cost margin in units of 1/256 for testing four-way partitions. Use 255 to always test these partitions."
        ext_four_way_margin:   [    4,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Maximum difference in binary partition levels from the first-pass decision. Use 255 to search every partition."
        pd_window:             frames_sd([
                               [  255,     2,     6,     2,     2,     2,     2,     2,     2,     2,     0],
                               [  255,     2,     6,     2,     2,     2,     2,     2,     2,     2,     0],
                               [  255,     6,     6,     2,     2,     2,     2,     2,     2,     2,     0],
                               [  255,     6,     6,     2,     2,     2,     2,     2,     2,     2,     0]], [
                               [  255,     2,     6,     2,     2,     2,     2,     2,     2,     2,     0],
                               [  255,     2,     6,     2,     2,     2,     2,     2,     2,     2,     0],
                               [  255,     6,     6,     2,     2,     2,     2,     1,     2,     2,     0],
                               [  255,     6,     6,     2,     2,     2,     2,     2,     2,     2,     0]]),
        "Extra bits to charge each square block in the first partition pass."
        pd0_leaf_bits:         [    8,     8,     8,     8,     8,     8,     8,     8,     8,     8,     8],
        "Open-loop adaptive partition depth floor for uniform low-SAD squares during the first pass. Zero disables this check." [0, 32]
        hme_depth_floor:       frames([[    0,     0,     0,     0,     0,     0,     0,     8,     8,     8,     8]; 4]),
        "Fast partition search level per frame kind (0 off, 1 intra variance PD0, 2 quadtree with merged quadrants, 3 quadtree only, 4 direct open-loop quadtree)." [0, 4]
        fast_partition:        frames_high([
                               [    0,     1,     0,     1,     1,     1,     1,     2,     3,     3,     4],
                               [    0,     1,     0,     1,     1,     1,     1,     3,     3,     4,     4],
                               [    0,     0,     0,     1,     2,     3,     3,     3,     4,     4,     4],
                               [    0,     0,     0,     1,     2,     3,     3,     3,     4,     4,     4]], [
                               [    0,     1,     0,     1,     1,     2,     2,     2,     3,     3,     4],
                               [    0,     1,     0,     1,     1,     3,     3,     3,     3,     4,     4],
                               [    0,     0,     0,     1,     2,     3,     3,     3,     4,     4,     4],
                               [    0,     0,     0,     1,     2,     3,     3,     3,     4,     4,     4]]),
        "Margin in 8x8 cells for skipping intra search based on the primary reference. Use 255 to disable this check."
        ref_intra_margin:      [    1,     1,     1,     1,     1,     1,     1,     1,     1,     1,     1],
        "Margin, in sixteenths, of the best inter cost within which an inter leaf still searches intra modes. Use 255 to search every intra mode first."
        intra_gate:            frames([[  255,   255,   255,     0,     0,     0,     0,     0,     0,     0,     0]; 4]),
        "Search only DC, the luma mode and CFL with derived alphas for chroma."
        chroma_fast:           frames([[false, false, false, false, false,  true,  true,  true,  true,  true,  true]; 4]),
        "Search the leaves of the chosen partition tree again and keep the choice with the lowest cost at final quality: 1 tries all choices, 2 only the transform partitions."
        leaf_refine:           { use LeafRefine::{All, Off, Splits}; frames([
                               [  Off,   Off,   All,   All,   All,   All,Splits,   Off,   Off,   Off,   Off],
                               [  Off,   Off,   All,   All,   All,Splits,Splits,   Off,   Off,   Off,   Off],
                               [  Off,   All,   All,   All,   All,Splits,Splits,   Off,   Off,   Off,   Off],
                               [  Off,   All,   All,   All,   All,Splits,Splits,   Off,   Off,   Off,   Off]]) },
        "Estimate the residual cost from the prediction during the search, and code the residual of the chosen tree only."
        estimate_residual:     frames([[false, false, false, false, false, false, false,  true,  true,  true,  true]; 4]),
        "Maximum distance from an intra refresh for the reference-based intra search check."
        ref_intra_refresh:     [    4,     4,     4,     4,     4,     4,     4,     4,     4,     4,     4],
        "Allow separate luma and chroma partition trees."
        sdp:                   [ true,  true,  true,  true,  true,  true,  true,  true,  true,  true,  true],
        "Search more chroma partitions when separate partition trees are active." [0, 1]
        sdp_chroma_search:     [    1,     1,     1,     0,     0,     0,     0,     0,     0,     0,     0],
        "Search for isolated chroma regions in separate partition trees." [0, 2]
        extended_sdp:          [    1,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
    }
    Intra {
        "Number of luma and chroma intra modes to test per block." [1, u8::MAX as i32]
        intra_modes:           frames([
                               [   13,     6,    12,     8,     8,     8,     8,     1,     1,     1,     1],
                               [   13,     6,    12,     8,     8,     8,     8,     1,     1,     1,     1],
                               [   13,    12,    12,     8,     8,     8,     8,     1,     1,     1,     1],
                               [   13,    12,    12,     8,     8,     8,     8,     1,     1,     1,     1]]),
        "Number of multiple reference line candidates to test."
        mrl_trials:            [    2,     2,     2,     2,     2,     2,     2,     0,     0,     0,     0],
        "Select the chroma-from-luma downsampling filter from the first frame."
        cfl_filter:            [ true,  true,  true,  true,  true,  true,  true,  true,  true,  true,  true],
        "Allow zero alpha in one plane of the explicit chroma-from-luma candidate."
        cfl_zero_alpha:        [ true,  true,  true, false, false, false, false, false, false, false, false],
        "Test multi-hypothesis cross-component prediction on chroma-from-luma leaves."
        mhccp:                 [ true, false, false, false, false, false, false, false, false, false, false],
        "Test the best derived intra prediction when its SATD is lower than the best angular prediction."
        dip:                   [ true, false, false, false, false, false, false, false, false, false, false],
        "Number of derived intra prediction candidates to test."
        dip_trials:            [    4,     1,     1,     1,     1,     1,     1,     1,     1,     1,     1],
    }
    Transform {
        "Number of ranked candidates that receive full quantization and transform search. Use 255 for all candidates or 0 for only the final leaf trial."
        full_trials:           frames([
                               [    6,     4,     4,     4,     4,     4,     0,     0,     0,     0,     0],
                               [    6,     4,     4,     0,     0,     0,     0,     0,     0,     0,     0],
                               [    6,     4,     4,     0,     0,     0,     0,     0,     0,     0,     0],
                               [    6,     4,     4,     0,     0,     0,     0,     0,     0,     0,     0]]),
        "Use rate-distortion optimized quantization."
        rdoq:                  [ true,  true,  true,  true,  true,  true,  true,  true,  true,  true,  true],
        "Use rate-distortion optimized quantization for identity and one-dimensional transforms outside mode trials."
        rdoq_every_type:       [ true,  true,  true,  true,  true,  true,  true, false, false, false, false],
        "Chroma rate-distortion multiplier percentage for 4:2:0 (100 neutral, attenuated for 4:2:2 and 4:4:4)." [25, 200]
        chroma_lambda_pct:     [   70,    70,    70,    70,    70,    70,    70,    70,    80,   100,   100],
        "Rate-distortion multiplier percentage (100 neutral)." [25, 200]
        lambda_pct:            [   65,    65,    65,    65,    65,    65,    65,    70,    70,    70,    70],
        "Allow luma blocks to hide the parity of the first nonzero coefficient."
        parity_hiding:         [false, false, false, false, false, false, false, false, false, false, false],
        "Use trellis-coded quantization. This mode excludes parity hiding."
        tcq:                   frames([
                               [ true,  true,  true,  true,  true,  true,  true,  true, false, false, false],
                               [ true,  true,  true,  true,  true,  true,  true,  true, false, false, false],
                               [false; 11], [false; 11]]),
        "Run the quantization trellis in each leaf's final trial during partition search."
        tcq_search_trellis:    [ true,  true,  true,  true,  true,  true,  true,  true, false, false, false],
        "Run the quantization trellis during luma transform search and before the chroma search."
        tcq_type_trellis:      [ true,  true,  true,  true,  true,  true,  true, false, false, false, false],
        "Depth of the luma transform-type search. Zero uses DCT_DCT for each intra luma block."
        tx_type_depth:         frames([
                               [    8,     3,     3,     3,     3,     3,     2,     1,     1,     1,     2],
                               [    8,     3,     3,     3,     2,     2,     2,     1,     1,     1,     2],
                               [    8,     3,     3,     3,     2,     2,     2,     1,     1,     1,     2],
                               [    8,     3,     3,     3,     2,     2,     2,     1,     1,     1,     2]]),
        "Number of ranked luma transform types to test exactly. Zero tests all offered types. One codes the cheapest type without a test."
        tx_type_model_keep:    frames([
                               [    0,     0,     0,     0,     0,     0,     2,     0,     0,     0,     1],
                               [    0,     0,     0,     0,     2,     2,     2,     0,     0,     0,     1],
                               [    0,     0,     0,     0,     2,     2,     2,     0,     0,     0,     1],
                               [    0,     0,     0,     0,     2,     2,     2,     0,     0,     0,     1]]),
        "Skip remaining luma transform types when DCT_DCT yields eob == 0 (1) or eob <= 1 (2). Zero disables early exit." [0, 2]
        tx_eob_skip:           [    0,     0,     0,     0,     0,     0,     0,     2,     2,     2,     2],
        "Code enable_chroma_dctonly: every chroma block uses DCT_DCT."
        chroma_dct_only:       [false, false, false, false, false, false, false, false, false, false, false],
        "Code reduced_tx_part_set: blocks with one split axis use only two-way transform partitions."
        reduced_tx_part_set:   [false, false, false, false, false, false, false, false, false, false, false],
        "Frame reduced_tx_set, 0 to 3. Four derives it from tx_type_depth." [0, 4]
        reduced_tx_set:        [    4,     4,     4,     4,     4,     4,     4,     4,     4,     4,     4],
        "Search luma transform partitions. If disabled, each block uses its largest transform."
        tx_partition_search:   frames([
                               [ true,  true,  true,  true,  true,  true,  true,  true,  true, false, false],
                               [ true,  true,  true,  true,  true,  true,  true,  true, false, false, false],
                               [ true,  true,  true,  true,  true,  true,  true,  true, false, false, false],
                               [ true,  true,  true,  true,  true,  true,  true,  true, false, false, false]]),
        "Residual threshold for testing inter transform splits. Zero disables this test."
        inter_tx_split:        [   24,    24,    24,    24,    24,    24,    24,    24,     0,     0,     0],
        "Number of intra secondary transform sets to test."
        ist_sets:              [    4,     1,     1,     0,     0,     0,     0,     0,     0,     0,     0],
        "Use rate-distortion trials to select intra secondary transforms."
        intra_ist_rd:          [ true, false, false, false, false, false, false, false, false, false, false],
        "Test cross-chroma transform rotation in the final leaf trial."
        cctx:                  [ true,  true,  true,  true,  true,  true,  true,  true, false, false, false],
        "Number of cross-chroma transform candidates to test."
        cctx_candidates:       [    1,     1,     1,     1,     1,     1,     1,     1,     1,     1,     1],
        "Allow secondary transforms on inter luma blocks."
        inter_ist:             [ true, false, false, false, false, false, false, false, false, false, false],
        "Test each allowed inter secondary transform with a rate-distortion trial. Requires inter_ist."
        inter_ist_rd:          [ true, false, false, false, false, false, false, false, false, false, false],
        "Allow data-driven transforms on inter blocks."
        inter_ddt:             [ true, false, false,  true,  true,  true,  true, false, false, false, false],
    }
    Inter {
        "Full-pel motion search radius in luma samples. Values of 128 or more have the same effect."
        motion_range:          frames([[  256,   128,   128,    64,    64,    64,    64,    24,     8,     8,     8]; 4]),
        "Lookahead motion search radius in quarter-resolution samples. Distant references double the radius."
        hme_range:             [   16,    16,    16,     8,     8,     8,     8,     8,     4,     4,     4],
        "Lookahead refinement radius in full-resolution luma samples."
        me_range:              [   16,    16,    16,     8,     8,     8,     8,     6,     2,     2,     2],
        "Open-loop SAD threshold for reducing the full-pel search near a lookahead vector. Zero disables the extra seeds."
        me_seeds:              [    4,     4,     4,     4,     4,     4,     4,     4,     4,     4,     4],
        "Skip compound search below this mean open-loop SAD per sample, in sixteenths. Zero disables this check."
        compound_skip_sad:     [   16,    16,    16,    24,    24,    24,    24,    24,    24,    24,    24],
        "Prune inter references whose coarse open-loop SAD exceeds the best by more than this margin, in sixteenths. Zero disables this check."
        hme_ref_prune:         [    0,     0,     0,     0,     0,     0,     0,     2,     2,     2,     2],
        "Extra reference candidates within this cost margin, in sixteenths, receive a NEWMV trial. Use 255 to search all references."
        newmv_ref_margin:      frames([
                               [  255,   255,   255,   255,   255,   255,   255,   255,     0,     0,     0],
                               [  255,   255,   255,   255,   255,   255,   255,   255,     0,     0,     0],
                               [  255,   255,   255,   255,   255,   255,   255,   255,     0,     0,     0],
                               [  255,   255,   255,   255,   255,   255,   255,   255,     0,     0,     0]]),
        "Motion precision to test. Use 0 for full, 1 for half, 2 for quarter, or 3 for eighth samples." [0, 3]
        subpel_depth:          [    3,     3,     3,     3,     3,     3,     3,     2,     2,     2,     2],
        "Fast motion search level per frame kind (0 full, 1 lazy pyramid/5-pt subpel, 2 3-step diamond/4-pt halfpel, 3 1-step cross/2-pt halfpel)." [0, 3]
        fast_me:               frames([
                               [    0,     0,     0,     1,     1,     1,     1,     1,     1,     1,     2],
                               [    0,     0,     0,     1,     1,     1,     1,     1,     1,     1,     2],
                               [    0,     0,     0,     1,     1,     1,     1,     1,     1,     1,     1],
                               [    0,     0,     0,     1,     1,     1,     1,     1,     1,     1,     1]]),
        "Largest qindex that allows eighth-pel vectors. Requires subpel_depth of 3. Zero disables eighth-pel vectors."
        eighth_pel_max_qindex: [  128,   128,   128,   128,   128,   128,   128,     0,     0,     0,     0],
        "Number of compound candidates to test with full rate-distortion trials. Zero also disables skip-mode blocks."
        compound_candidates:   [    8,     6,     6,     4,     4,     4,     4,     2,     2,     2,     1],
        "Number of closest references to use in compound pairs." [1, 7]
        compound_refs:         [    3,     3,     3,     3,     3,     3,     3,     3,     3,     3,     3],
        "Number of joint motion-vector difference scales to test." [1, 5]
        jmvd_scales:           [    5,     1,     1,     1,     1,     1,     1,     1,     1,     1,     1],
        "Test more compound modes that use the same reference twice."
        same_ref_modes:        [false, false, false, false, false, false, false, false, false, false, false],
        "Test adaptive motion-vector differences for compound motion. Requires the first mvd_tools flag."
        compound_amvd:         [false, false, false, false, false, false, false, false, false, false, false],
        "Test adaptive motion-vector differences for TIP NEWMV. Requires the first mvd_tools flag and tip_newmv."
        tip_amvd:              [false, false, false, false, false, false, false, false, false, false, false],
        "Test warp with smooth inter-intra masks, or also wedge masks at level 2. Requires warp." [0, 2]
        warp_interintra:       [    2,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Test local warp for compound NEW_NEWMV. Requires warp."
        compound_local_warp:   [ true, false, false, false, false, false, false, false, false, false, false],
        "Allow inter searches on large leaves."
        large_inter:           [ true,  true,  true,  true,  true,  true,  true,  true,  true,  true,  true],
        "Predict motion vectors from projected reference motion fields."
        mv_prediction:         [ true,  true,  true,  true,  true,  true,  true,  true,  true,  true,  true],
        "Number of motion-vector stack entries to test, minus one." [1, 5]
        drl_bits:              [    5,     3,     3,     3,     3,     3,     3,     2,     1,     1,     1],
        "Allow dynamic reference list reordering without its usual constraint. Requires mv_prediction."
        drl_reorder_always:    [ true,  true,  true,  true,  true,  true,  true, false,  true,  true, false],
        "Allow motion trajectory projection. Requires mv_prediction."
        mv_traj:               [ true,  true,  true,  true,  true,  true,  true, false, false, false, false],
        "Flags for adaptive motion-vector differences, derived motion-vector sign, and flexible motion-vector precision, in that order."
        mvd_tools:             [[false, true, true], [false; 3], [false; 3], [false, true, true], [false, true, true], [false, true, true], [false, true, true],
                               [false; 3], [false; 3], [false; 3], [false; 3]],
        "Interpolation filter search depth. Zero uses the EIGHTTAP filter." [0, 2]
        interp_filter_search:  [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Carry symbol probabilities from a reference frame into an inter frame."
        cdf_carry:             [ true,  true,  true,  true,  true,  true,  true,  true,  true,  true,  true],
        "Average symbol probabilities across tiles. Requires cdf_carry."
        cdf_avg_across_tiles:  [false, false, false, false, false, false, false, false, false, false, false],
        "Keep the primary reference and start from default symbol probabilities. Requires cdf_carry."
        primary_default_cdfs:  [false, false, false, false, false, false, false, false, false, false, false],
        "Keep symbol probabilities fixed during each frame."
        disable_cdf_update:    [false, false, false, false, false, false, false, false, false, false, false],
        "Save symbol probabilities from the first tile at 0 or the middle tile at 1." [0, 1]
        cdf_update_tile:       [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Omit the primary reference index when the decoder can derive the same reference."
        primary_ref_choose:    [ true,  true,  true, false, false, false, false, false, false, false, false],
        "Number of bits for long-term key-frame identifiers. Requires open_loop_key to be zero." [0, 7]
        long_term_id_bits:     [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Show a hidden reference frame without a show-existing frame."
        implicit_output:       [false, false, false, false, false, false, false, false, false, false, false],
        "Show the previous frame again when the input matches it on all planes."
        sef_repeat:            [false, false, false, false, false, false, false, false, false, false, false],
        "Number of reference slots. Zero selects the default. The mini-GOP sizes constrain this value." [0, 16]
        num_ref_frames:        [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Select frames to code as intra-only frames."
        intra_only:            [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Code every nth periodic key frame as open-loop. Zero disables open-loop key frames. Requires long_term_id_bits to be zero."
        open_loop_key:         [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Code the layer-0 frame of every nth mini-GOP as a switch frame. Zero disables switch frames." [0, 255]
        switch_frames:         [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Select the switch frame type: 0 codes OBU_SWITCH, 1 codes OBU_RAS_FRAME, 2 codes OBU_SWITCH with restricted_prediction_switch. Requires switch_frames above zero; 1 requires long_term_id_bits above zero and a keyint of at most 65536. Random access at a RAS frame needs the key frame from external means; the encoder does not write that copy." [0, 2]
        switch_type:           [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Highest temporal layer: mini-GOP depths above it share it. Zero codes one layer. Keyint may reach 65535; open_loop_key requires implicit_output." [0, 3]
        max_tlayer_id:         [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Code local LCR (1) or local LCR and local OPS (2) OBUs before each sequence header. Single-picture streams require zero." [0, 2]
        layer_records:         [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Select the explicit frame reference signaling mode." [0, 8]
        explicit_refs:         [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Select which tile information the sequence header signals." [0, 3]
        seq_tile_info:         [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Allow shorter signaling of refreshed reference slots."
        short_refresh:         [ true,  true,  true,  true,  true,  true,  true,  true,  true,  true,  true],
        "Quantization matrix mode: 0 off, 1..=3 built-in level bands, 4 user-defined matrices in OBU_QUANTIZATION_MATRIX. Lossless mode requires zero." [0, 4]
        quant_matrices:        [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Temporal interpolated prediction level. Zero disables TIP." [0, 2]
        tip:                   [    1,     1,     1,     1,     1,     1,     1,     1,     1,     1,     0],
        "Threshold for outputting a TIP prediction, as a percentage. Zero disables TIP output." [0, 200]
        tip_output:            [  100,   100,   100,   100,   100,   100,   100,   100,   100,   100,   100],
        "Extra search for TIP output parameters." [0, 2]
        tip_output_search:     [    2,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Allow explicit TIP quantizers. Requires tip_output and df_sub_pu."
        tip_explicit_qp:       [false, false, false, false, false, false, false, false, false, false, false],
        "Allow TIP to fill gaps in projected motion. Requires tip."
        tip_hole_fill:         [false, false, false, false, false, false, false, false, false, false, false],
        "Choose TIP hole fill per frame by luma SSE (ref) or RD cost (output). Requires tip."
        tip_hole_fill_choose:  [false, false, false, false, false, false, false, false, false, false, false],
        "Enable optical flow refinement of compound predictions."
        opfl:                  [ true,  true,  true,  true,  true,  true,  true,  true,  true, false, false],
        "Refine all eligible compound predictions. Requires opfl."
        opfl_refine_all:       [ true, false, false, false, false, false, false, false, false, false, false],
        "Choose per-frame optical flow refinement type (none, switchable, or all)."
        opfl_refine_choose:    [false, false, false, false, false, false, false, false, false, false, false],
        "Score use_optflow in the compound shortlist and compare compound types against it on REFINE_SWITCHABLE frames. Requires opfl or opfl_refine_choose."
        optflow_typed_rank:    [false, false, false, false, false, false, false, false, false, false, false],
        "Allow decoder-side motion vector refinement."
        refinemv:              [ true,  true,  true,  true,  true,  true,  true,  true, false, false, false],
        "Refine TIP motion vectors. Requires opfl or refinemv."
        tip_refinemv:          [ true,  true,  true,  true,  true,  true,  true,  true, false, false, false],
        "Warped motion search level. Zero disables warp." [0, 2]
        warp:                  [    2,     1,     1,     1,     1,     1,     1,     1,     0,     0,     0],
        "Global motion search level. Zero disables global motion search." [0, 2]
        global_motion:         [    2,     1,     1,     1,     1,     1,     1,     1,     0,     0,     0],
        "Predict global motion parameters from reference frames. Requires global_motion."
        global_motion_predict: [ true, false, false, false, false, false, false, false, false, false, false],
        "Number of compound prediction types to search beyond the basic type." [0, super::MAX_COMPOUND_TYPES as i32]
        compound_types:        [    2,     2,     2,     2,     2,     2,     2,     2,     2,     0,     0],
        "Allow implicit masks in compound prediction."
        implicit_mask:         [false, false, false, false, false, false, false, false, false, false, false],
        "Test a blend of inter and intra predictions."
        interintra:            [ true, false, false, false, false, false, false, false, false, false, false],
        "Test wedge masks as well as smooth inter-intra masks. Requires interintra." [0, 1]
        interintra_search:     [    1,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Allow block adaptive weighted prediction."
        bawp:                  [ true,  true,  true,  true,  true,  true,  true,  true,  true,  true,  true],
        "Search extra block adaptive weights. Requires bawp." [0, 2]
        bawp_search:           [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Test NEWMV for temporal interpolated prediction."
        tip_newmv:             [ true, false, false, false, false, false, false, false, false, false, false],
    }
    Filters {
        "Search depth for deblocking and CDEF parameters." [0, 3]
        loop_filter_search:    [    3,     2,     2,     1,     1,     1,     1,     0,     0,     0,     0],
        "Fast in-loop filter search level per frame kind (0 full, 1 without rare choices, 2 fast diet, 3 default deblocking and one CDEF strength, 4 the same without CDEF)." [0, 4]
        fast_filter_search:    frames([
                               [    0,     0,     0,     0,     1,     1,     1,     1,     1,     2,     2],
                               [    0,     0,     0,     0,     1,     1,     1,     1,     2,     3,     3],
                               [    0,     0,     0,     0,     1,     1,     1,     2,     2,     3,     3],
                               [    0,     0,     0,     0,     1,     1,     1,     2,     3,     3,     4]]),
        "Number of cross-component sample offset candidates to test." [0, 112]
        ccso_candidates:       [    8,     4,     4,     4,     4,     4,     4,     4,     1,     0,     0],
        "Maximum log2 band count for CCSO band-only offsets." [3, 6]
        ccso_bo_band_log2:     [    3,     3,     3,     3,     3,     3,     3,     3,     3,     3,     3],
        "Control which earlier CCSO parameters to test again." [0, 2]
        ccso_reuse:            [    2,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Code ccso_unit_matches_sb_size: CCSO units use the superblock size. Requires ccso_candidates."
        ccso_unit_sb:          [false, false, false, false, false, false, false, false, false, false, false],
        "Code gdf_unit_matches_sb_size: GDF units use the superblock size. Requires gdf_candidates and max_block_log2 of at most 6."
        gdf_unit_sb:           [false, false, false, false, false, false, false, false, false, false, false],
        "Search depth for the nonseparable luma Wiener filter."
        wiener_ns:             [    2,     2,     2,     2,     2,     2,     2,     2,     2,     0,     0],
        "Number of luma loop restoration unit sizes to test." [1, 4]
        lr_unit_sizes:         [    4,     1,     1,     1,     1,     1,     1,     1,     1,     1,     1],
        "Number of chroma loop restoration unit sizes to test." [1, 4]
        lr_chroma_unit_sizes:  [    4,     1,     1,     1,     1,     1,     1,     1,     1,     1,     1],
        "Search depth for the nonseparable chroma Wiener filter."
        wiener_ns_chroma:      [    2,     2,     2,     2,     2,     2,     2,     2,     2,     0,     0],
        "Code lr_tools_disable for luma PC-Wiener, luma Wiener-NS and chroma Wiener-NS, such as 1,0,0."
        lr_tools_disable:      [[false; 3]; 11],
        "Maximum number of classes to test in a luma Wiener filter bank." [1, u8::MAX as i32]
        wiener_ns_classes:     [   16,    16,    16,    16,    16,    16,    16,     4,     4,     4,     4],
        "Test Wiener-NS filter banks of every active reference frame, not only the primary reference."
        wiener_ns_all_refs:    [false, false, false, false, false, false, false, false, false, false, false],
        "Number of guided detail filter candidates to test." [0, 16]
        gdf_candidates:        [   16,    16,    16,    16,    16,    16,    16,    16,     2,     0,     0],
        "Maximum number of CDEF strength sets to signal in a frame. Zero disables CDEF." [0, 8]
        cdef_strengths:        [    8,     8,     8,     8,     8,     8,     8,     8,     8,     4,     4],
        "Number of CDEF primary and secondary strength pairs to test. Zero uses loop_filter_search." [0, 64]
        cdef_pairs:            [   64,    16,    16,    16,    16,    16,    16,     0,     0,     0,     0],
        "Search all allowed CDEF damping values."
        cdef_damping_search:   [ true, false, false, false, false, false, false, false, false, false, false],
        "Code CdefOnSkipTxfm: 0 adaptive (cdef_on_skip chooses), 1 always on, 2 disabled." [0, 2]
        cdef_on_skip_mode:     [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Test applying CDEF to skipped transform blocks."
        cdef_on_skip:          [ true, false, false, false, false, false, false, false, false, false, false],
        "Search separate vertical and horizontal luma deblocking offsets. Requires loop_filter_search."
        deblock_luma_split:    [false, false, false, false, false, false, false, false, false, false, false],
        "Number of bits available for deblocking offsets." [3, 5]
        deblock_offset_bits:   [    3,     3,     3,     3,     3,     3,     3,     3,     3,     3,     3],
        "Deblock edges inside prediction units."
        df_sub_pu:             [ true, false, false, false, false, false, false, false, false, false, false],
    }
    ScreenContent {
        "Test forward skip coding on the best intra luma mode."
        fsc:                   [false, false, false, false, false, false, false, false, false, false, false],
        "Test an identity transform on the best intra luma mode when fsc is disabled."
        idtx_intra:            [false, false, false, false, false, false, false, false, false, false, false],
        "Select screen content tools when the first frame has screen content."
        screen_detect:         [ true,  true,  true,  true,  true,  true,  true,  true,  true,  true,  true],
        "Test palette prediction on intra leaves."
        palette:               [false, false, false, false, false, false, false, false, false, false, false],
        "Test intra block copy."
        intrabc:               [false, false, false, false, false, false, false, false, false, false, false],
        "Allow local intra block copy in key frames. Requires intrabc."
        intrabc_local:         [false, false, false, false, false, false, false, false, false, false, false],
        "Allow intra block copy in inter frames. Requires intrabc_local."
        intrabc_inter:         [false, false, false, false, false, false, false, false, false, false, false],
        "Number of bits minus one for the intra block copy reference index." [0, 2]
        intrabc_drl:           [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Allow intra block copy on small or chroma-offset blocks. Requires intrabc."
        intrabc_small:         [false, false, false, false, false, false, false, false, false, false, false],
        "Refine the best intra block copy to subpixel precision. Requires intrabc."
        intrabc_subpel:        [false, false, false, false, false, false, false, false, false, false, false],
        "Test morph prediction for intra block copy. Requires intrabc and bawp."
        intrabc_morph:         [false, false, false, false, false, false, false, false, false, false, false],
        "Restrict inter motion vectors to whole samples."
        integer_mv:            [false, false, false, false, false, false, false, false, false, false, false],
    }
    Lossless {
        "Test differential pulse-code modulation on lossless intra leaves."
        lossless_dpcm:         [false, false, false, false, false, false, false, false, false, false, false],
        "Test DCT_DCT or IDTX on each 4x4 luma unit of lossless inter leaves (1), and also one IDTX per 32x32 (2)." [0, 2]
        lossless_inter_tx:     [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Test FSC on lossless intra leaves with plain IDTX coefficients (1), or with the FSC coefficient path (2)." [0, 2]
        lossless_fsc:          [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Test palette prediction on lossless intra leaves."
        lossless_palette:      [false, false, false, false, false, false, false, false, false, false, false],
        "Test intra block copy on lossless key and intra-only frames."
        lossless_intrabc:      [false, false, false, false, false, false, false, false, false, false, false],
    }
    Gop {
        "Number of frames per mini-GOP. One shows every frame directly." [1, 32]
        mini_gop_size:         [    8,     8,     8,     8,     8,     8,     8,     8,     8,     8,     8],
        "Number of frames per mini-GOP in bitrate modes. The mini_gop_size field limits this value." [1, 32]
        bitrate_mini_gop_size: [    8,     8,     8,     8,     8,     4,     4,     4,     2,     2,     1],
        "Number of frames to analyze before encoding. Use at least mini_gop_size." [1, u8::MAX as i32]
        lookahead_frames:      [    8,     8,     8,     8,     8,     8,     8,     8,     8,     8,     8],
        "Pyramid layers below the base that later frames may reference. Use 255 for every layer."
        reference_layers:      [  255,     2,     2,     2,     2,     2,     2,     2,     2,     2,     1],
        "Block-level temporal model strength, in percent." [0, 200]
        tpl_delta_q:           [   60,    60,    60,    60,    60,    60,    60,    60,    60,    60,    60],
        "Adaptive mini-GOP sizing, DPB multi-ref TPL, and pyramid QP level (0 off, 1 dynamic GOP + DPB TPL, 2 + pyramid QP)." [0, 2]
        tpl_pyramid:           [    0,     2,     2,     2,     2,     2,     2,     2,     1,     0,     0],
        "Strength of variance-based adaptive quantization, in percent." [0, 200]
        ssim_aq:               [   10,    10,    10,    10,    10,    10,    10,     0,     0,     0,     0],
        "Enable segmentation (1: 4-seg ALT_Q; 2: ext seg, SKIP/GLOBALMV, temporal, per-seg QM). Lossless requires 0." [0, 2]
        segmentation:          [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Number of neighboring frames per side for temporal filtering. Zero disables it." [0, 8]
        tf_frames:             frames([[8; 11], [2; 11], [0; 11], [0; 11]]),
        "Temporal filter strength, in percent. Zero disables it."
        tf_strength:           frames([[50; 11]; 4]),
        "Amount to reduce the key-frame qindex in CRF and bitrate modes."
        key_qindex_boost:      frames_sd([[0; 11]; 4], [
                               [4, 4, 4, 4, 4, 4, 4, 4, 0, 0, 0],
                               [0; 11], [0; 11], [0; 11]]),
        "Log2 step size for superblock quantizer offsets." [0, 3]
        delta_q_res:           [    1,     1,     1,     1,     1,     1,     1,     1,     1,     1,     1],
        "Luma DC quantizer offset, in qindex units. Lossless mode requires zero."
        y_dc_delta_q:          [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "U plane quantizer offset, in qindex units. Lossless mode requires zero."
        u_delta_q:             [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "V plane quantizer offset, in qindex units. Lossless mode requires zero."
        v_delta_q:             [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
    }
    ModeDecision {
        "Weight of lost luma texture in rate-distortion decisions, in percent." [0, 200]
        psy_rd:                [    0,     0,     0,     0,     0,     0,     0,     0,     0,     0,     0],
        "Three candidate budgets for the first mode decision pass. Use slashes to separate frame kinds." [1, u8::MAX as i32]
        mds0_budgets:          frames_sd([
                               [[255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [4, 2, 2], [1, 1, 1], [1, 1, 1], [1, 1, 1]],
                               [[255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [4, 2, 2], [1, 1, 1], [1, 1, 1], [1, 1, 1]],
                               [[255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [4, 2, 2], [1, 1, 1], [1, 1, 1], [1, 1, 1]],
                               [[255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [4, 2, 2], [1, 1, 1], [1, 1, 1], [1, 1, 1]]], [
                               [[255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [4, 2, 2], [1, 1, 1], [1, 1, 1], [1, 1, 1]],
                               [[255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [2, 1, 1], [1, 1, 1], [1, 1, 1], [1, 1, 1]],
                               [[255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [2, 1, 1], [1, 1, 1], [1, 1, 1], [1, 1, 1]],
                               [[255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [255; 3], [2, 1, 1], [1, 1, 1], [1, 1, 1], [1, 1, 1]]]),
        "Control how much work the encoder omits for inexpensive inter leaves."
        light_leaf:            frames([
                               [  255,   255,   255,     0,     0,     0,     0,     0,     0,     0,     0],
                               [  255,   255,   255,     0,     0,     0,     0,     0,     0,     0,     0],
                               [  255,   255,   255,     0,     0,     0,     0,     0,     0,     0,     0],
                               [  255,   255,   255,     0,     0,     0,     0,     0,     0,     0,     0]]),
        "Threshold for breaking out early on a zero-coefficient inter skip candidate. Zero disables this check." [0, 32]
        skip_early_breakout:   frames([
                               [    0,     0,     0,     0,     0,     0,     0,     4,     8,     8,     8],
                               [    0,     0,     0,     0,     0,     0,     0,     4,     8,     8,     8],
                               [    0,     0,     0,     0,     0,     0,     0,     4,     8,     8,     8],
                               [    0,     0,     0,     0,     0,     0,     0,     4,     8,     8,     8]]),
        "Fast mode decision level (0 full search, 1 fast cost selection, 2 single-pass direct coding)." [0, 2]
        fast_md:               frames([
                               [    0,     0,     1,     1,     1,     1,     1,     1,     1,     1,     2],
                               [    0,     0,     1,     1,     1,     1,     1,     1,     1,     2,     2],
                               [    0,     1,     1,     1,     1,     1,     1,     1,     2,     2,     2],
                               [    0,     1,     1,     1,     1,     1,     1,     1,     2,     2,     2]]),
    }
    Threading {
        "Allow parallel searches across rows and frames in a mini-GOP."
        wavefront:             [false,  true,  true,  true,  true,  true,  true,  true,  true,  true,  true],
        "Choose up to four tiles from the frame size when the tile layout is auto."
        auto_tiles:            [false, false, false, false, false, false, false, false,  true,  true,  true],
    }
}

/// The rows of a sequence whose first frame looks like screen content: the
/// `PRESETS` row in `natural` with the screen-content tools on and extended SDP
/// off. p0 and p1 search every chroma partition: merges of their luma tree cost
/// 5% of the bits on 4:4:4 content. `none_breakout` off: it ends blocks before
/// their IntraBC leaves. `leaf_reuse` off, except on the frames of p0 and p1
/// that search every partition. p0 to p4 start from the p3 row: the other tools
/// of p0 to p2 give screen content about 1% for each doubling of the work. p1
/// to p4 search more vectors, compounds and filters than that row: its smaller
/// search saves 1% of the work and costs 0.26% of the bits. The key frame of p8
/// has the partition search of p7, because the other frames predict from it:
/// this saves 17% to 37% of the bits and doubles the work.
pub(crate) static SCREEN_PRESETS: [PresetParams; 11] = {
    let mut rows = PRESETS;
    let mut i = 0;
    while i < rows.len() {
        let fast = i >= 8;
        let natural = PRESETS[match i {
            0..=4 => 3,
            8 => 9,
            _ => i,
        }];
        rows[i] = PresetParams {
            fsc: true,
            palette: true,
            intrabc: true,
            intrabc_local: true,
            intrabc_inter: true,
            intrabc_drl: 2,
            intrabc_small: true,
            integer_mv: true,
            lossless_dpcm: true,
            lossless_inter_tx: 2,
            lossless_fsc: 2,
            lossless_palette: true,
            lossless_intrabc: true,
            sdp_chroma_search: if i < 2 { 1 } else { 0 },
            extended_sdp: 0,
            min_block_log2: Levels::by_frame(if i == 9 { [2, 3, 3, 3] } else { [2; 4] }),
            max_block_log2: 6,
            none_breakout: Levels::all(0),
            breakout_area: Levels::all(255),
            leaf_reuse: Levels::by_frame(match i {
                0 => [2, 2, 0, 0],
                1 => [2, 0, 0, 0],
                _ => [0; 4],
            }),
            full_trials: Levels::all(if i < 3 { 2 } else { 0 }),
            skip_early_breakout: Levels::all(0),
            pd_window: Levels::by_frame(match i {
                0..=7 => [255; 4],
                8 => [255, 0, 0, 0],
                _ => [0; 4],
            }),
            hme_depth_floor: Levels::all(if i < 10 { 0 } else { 8 }),
            fast_partition: Levels::by_frame(match i {
                0 => [0, 0, 2, 2],
                1 => [0, 2, 2, 2],
                2..=6 => [2; 4],
                7 => [2, 2, 4, 4],
                8 => [2, 3, 4, 4],
                _ => [4; 4],
            }),
            pd0_leaf_bits: if 3 <= i && i <= 7 {
                4
            } else {
                natural.pd0_leaf_bits
            },
            intra_gate: Levels::all(255),
            ext_partitions: if i < 4 { 1 } else { 0 },
            ext_three_way_margin: if i < 4 { 4 } else { 0 },
            intra_modes: match i {
                0 => Levels::all(12),
                1..=3 => Levels::all(10),
                4 => Levels::all(9),
                6 => Levels::by_frame([2, 1, 1, 1]),
                _ => natural.intra_modes,
            },
            chroma_lambda_pct: if i < 9 { 70 } else { 100 },
            lambda_pct: if fast { 100 } else { natural.lambda_pct },
            tpl_delta_q: 0,
            tf_frames: Levels::all(0),
            tx_type_model_keep: Levels::all(0),
            cctx: true,
            cfl_zero_alpha: i == 0,
            df_sub_pu: i == 0,
            inter_ddt: false,
            motion_range: match i {
                0 => Levels::all(128),
                1..=3 => Levels::all(96),
                6 => frames_sd([[48; 11]; 4], [[48; 11], [48; 11], [48; 11], [24; 11]])[i],
                _ => natural.motion_range,
            },
            hme_range: if i == 0 { 16 } else { 24 },
            me_range: match i {
                0 => 16,
                1..=4 => 12,
                8 | 9 => 6,
                _ => natural.me_range,
            },
            compound_skip_sad: if i < 5 { 16 } else { 24 },
            hme_ref_prune: if i < 5 { 0 } else { 2 },
            subpel_depth: [3, 2, 2, 2, 2, 2, 2, 1, 2, 2, 2][i],
            eighth_pel_max_qindex: if i == 0 { 128 } else { 0 },
            compound_candidates: [6, 6, 6, 6, 4, 4, 3, 2, 1, 1, 1][i],
            compound_types: if i < 7 { 2 } else { 0 },
            fast_me: match i {
                0..=3 => Levels::all(0),
                9 | 10 => Levels::all(2),
                _ => natural.fast_me,
            },
            drl_reorder_always: i == 0,
            mv_traj: i == 0,
            mvd_tools: [false; 3],
            refinemv: i < 5,
            tip: if i < 10 { 1 } else { 0 },
            opfl: i < 10,
            tip_refinemv: i < 10,
            primary_ref_choose: i < 4,
            loop_filter_search: if i < 5 { 2 } else { natural.loop_filter_search },
            ccso_candidates: match i {
                0..=3 => 6,
                7 => 2,
                _ => natural.ccso_candidates,
            },
            wiener_ns: if i == 7 { 1 } else { natural.wiener_ns },
            wiener_ns_chroma: if i == 7 { 1 } else { natural.wiener_ns_chroma },
            reference_layers: match i {
                0 | 1 => 255,
                2..=7 => 1,
                _ => 2,
            },
            auto_tiles: false,
            warp: [2, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0][i],
            global_motion: [2, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0][i],
            global_motion_predict: i == 0,
            bawp: !fast,
            chroma_fast: Levels::all(false),
            leaf_refine: Levels::all(LeafRefine::Off),
            estimate_residual: Levels::all(false),
            newmv_ref_margin: Levels::all(if fast { 0 } else { 255 }),
            tpl_pyramid: if i == 0 || fast {
                0
            } else {
                natural.tpl_pyramid
            },
            bitrate_mini_gop_size: PRESETS[i].bitrate_mini_gop_size,
            ssim_aq: 0,
            mds0_budgets: Levels::all(match i {
                0..=5 => [255; 3],
                6 => [4, 2, 2],
                7 => [2, 1, 1],
                _ => [1, 1, 1],
            }),
            light_leaf: Levels::all(255),
            fast_md: Levels::all(if i < 10 { 0 } else { 2 }),
            tx_type_depth: Levels::all([3, 3, 3, 3, 3, 2, 2, 2, 2, 1, 1][i]),
            tx_partition_search: Levels::all(false),
            inter_tx_split: if i < 6 { 24 } else { 0 },
            cdef_strengths: if fast { 4 } else { 8 },
            cdef_pairs: 0,
            gdf_candidates: if i < 9 { 8 } else { 0 },
            ..natural
        };
        i += 1;
    }
    rows
};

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
        Self(6)
    }
}

#[cfg(test)]
#[path = "preset_tests.rs"]
mod tests;
