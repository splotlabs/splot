// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Encoder configuration and its validation.

pub mod options;

use core::num::NonZeroU32;
use std::collections::BTreeMap;

use splot_core::headers::sequence::{ChromaFormatIdc, CroppingWindow, LevelIdx, ProfileIdc, Tier};
use splot_parallel::ThreadCount;
use splot_recon::{BitDepth, PixelFormat, PlaneSize};

use crate::content::{ContentDescription, FrameMetadata, KeyFrameMetadata};
use crate::error::{Error, Result};
use crate::intra_frame::check_frame_setup;
use crate::preset::{Preset, PresetContext, PresetField, PresetParams, ResolutionClass};
use crate::rate_control::{Crf, RateRequest, check_bitrate, check_cbr, max_qindex};

/// The source of a resolved preset value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PresetOrigin {
    /// The selected speed preset supplies the value.
    Preset,
    /// The screen-content row supplies a value that differs from the speed preset.
    ScreenContent,
    /// The tune supplies the value.
    Tune,
    /// Fast decode supplies the value.
    FastDecode,
    /// An explicit override supplies the value.
    Explicit,
    /// Lossless coding forces the value.
    Lossless,
}

/// A resolved preset row.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ResolvedPreset {
    /// The resolved preset values.
    pub params: PresetParams,
    base: &'static PresetParams,
    screen_base: Option<&'static PresetParams>,
    overrides: BTreeMap<&'static str, PresetOrigin>,
}

impl ResolvedPreset {
    /// Returns the source of the field value in this context.
    #[must_use]
    pub fn origin(&self, field: &PresetField, context: PresetContext) -> PresetOrigin {
        if let Some(&origin) = self.overrides.get(field.name) {
            origin
        } else if self.screen_base.is_some_and(|screen| {
            let value = field.value(screen, context);
            value == field.value(&self.params, context) && value != field.value(self.base, context)
        }) {
            PresetOrigin::ScreenContent
        } else {
            PresetOrigin::Preset
        }
    }
}

/// Effective configuration before the encoder receives frame samples.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ResolvedConfig {
    /// The frame width in luma samples after resize.
    pub coded_width: u32,
    /// The frame height in luma samples after resize.
    pub coded_height: u32,
    /// The resolution class of the coded frame.
    pub resolution: ResolutionClass,
    /// The preset row of the stream; with [`ContentClass::Auto`], of a sequence
    /// with natural content.
    pub normal: ResolvedPreset,
    /// The preset row of a sequence that starts with screen content, with
    /// [`ContentClass::Auto`] only.
    pub screen: Option<ResolvedPreset>,
}

/// Largest frame dimension AV2 can signal: `max_frame_width_minus_1` has at most
/// 16 bits (§ 5.4.1, `docs/spec/av2/1.0.0/05-syntax-structures.md`).
pub const MAX_FRAME_DIMENSION: u32 = 1 << 16;

/// The longest key frame interval with temporal layers: below the top layer
/// `get_disp_order_hint` (§ 5.18.2) resolves up to 16-bit `OrderHint`s
/// (`order_hint_bits_minus_1` is `f(4)`, § 5.4.6), and an open-loop key frame
/// codes `OrderHint = keyint`.
const MAX_TEMPORAL_LAYER_KEYINT: u32 = (1 << 16) - 1;

/// The longest key frame interval with RAS frames (`switch_type = 1`, § 7.4.5):
/// every RAS frame codes an `OrderHint` below `1 << OrderHintBits`, at most
/// `1 << 16` (§ 5.4.6).
const MAX_RAS_KEYINT: u32 = 1 << 16;

/// `OrderHintBits` (§ 5.4.6, `8..=16`) needed for `keyint` under
/// `max_tlayer_id` and `switch_type`: keeps `8` for default streams and
/// widens up to `16` when temporal layers (`keyint > 255`) or RAS frames
/// (`switch_type == 1`, `keyint > 256`) need wider `OrderHint`s (§ 5.18.2,
/// § 7.4.5).
pub(crate) const fn required_order_hint_bits(
    keyint: u32,
    max_tlayer_id: u8,
    switch_type: u8,
) -> u8 {
    let mut bits = 8u8;
    if max_tlayer_id > 0 && keyint > 255 {
        let needed = (keyint.ilog2() + 1) as u8;
        if needed > bits {
            bits = needed;
        }
    }
    if switch_type == 1 && keyint > 256 {
        let needed = ((keyint - 1).ilog2() + 1) as u8;
        if needed > bits {
            bits = needed;
        }
    }
    if bits > 16 { 16 } else { bits }
}

/// The quality metric the encoder tunes its choices for; each takes
/// [`Tune::overrides`] before [`Config::preset_overrides`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tune {
    /// XPSNR: the preset without overrides. Its `xpsnr_aq` weights the errors
    /// of each block by how well a viewer sees them.
    #[default]
    Xpsnr,
    /// PSNR: each squared error has the same weight.
    Psnr,
}

impl Tune {
    /// The preset overrides of this tune.
    #[must_use]
    pub const fn overrides(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Xpsnr => &[],
            Self::Psnr => &[("xpsnr_aq", "0")],
        }
    }
}

/// Luma block size of § 7.21.7 film-grain synthesis (`film_grain_block_size`,
/// § 5.18.10.2, § 6.17.10.2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FilmGrainBlockSize {
    /// 16x16 luma blocks (`film_grain_block_size = 0`), the default.
    #[default]
    Size16,
    /// 32x32 luma blocks (`film_grain_block_size = 1`).
    Size32,
}

impl FilmGrainBlockSize {
    /// The § 5.18.10.2 `film_grain_block_size` bit (`false` for 16x16, `true`
    /// for 32x32).
    #[must_use]
    pub const fn is_32(self) -> bool {
        matches!(self, Self::Size32)
    }
}

/// How the encoder picks the quantizer of each frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RateControlMode {
    /// Every frame uses the same quantizer index.
    ConstantQp {
        /// The frame-header `base_q_idx`, `1..=255` at 8 bits and `1..=303` at
        /// 10 bits (`MaxQ`, § 6.4.1 Table 6.3); `0` codes every frame lossless.
        /// A frame with trellis-coded quantization codes up to 2 steps more, or 4 with 10 bits.
        qp: u16,
    },
    /// Constant quality with lookahead offsets; see [`crate::Crf`].
    Crf {
        /// The rate factor, `1..=63`; higher means fewer bits.
        crf: u8,
    },
    /// [`Self::Crf`] under a maximum bitrate: a decoder buffer that fills at
    /// `max_bitrate_kbps`. Where the CRF frames need more than that, the
    /// quantizers are planned as in [`Self::Cbr`], never finer than in CRF.
    /// A frame that would still underflow the buffer is coded again at a
    /// coarser quantizer before it is committed.
    CappedCrf {
        /// The rate factor, `1..=63`; higher means fewer bits.
        crf: u8,
        /// The bitrate the decoder buffer fills at, in kilobits per second.
        max_bitrate_kbps: u32,
        /// The buffer size in milliseconds at `max_bitrate_kbps`.
        buffer_ms: u32,
        /// The decoder buffer level before the first frame, in milliseconds
        /// at `max_bitrate_kbps`, `0..=buffer_ms`.
        initial_ms: u32,
    },
    /// Variable bitrate around a target average. A frame that overspends more
    /// than the frames after it can repay is coded again at a coarser quantizer.
    Vbr {
        /// The target bitrate in kilobits per second.
        bitrate_kbps: u32,
    },
    /// Constant bitrate with a decoder buffer that no frame may underflow
    /// or overflow.
    Cbr {
        /// The target bitrate in kilobits per second.
        bitrate_kbps: u32,
        /// The buffer size in milliseconds at the target bitrate.
        buffer_ms: u32,
        /// The decoder buffer level before the first frame, in milliseconds
        /// at the target bitrate, `0..=buffer_ms`.
        initial_ms: u32,
    },
}

impl core::fmt::Display for RateControlMode {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match *self {
            Self::ConstantQp { qp: 0 } => f.write_str("lossless"),
            Self::ConstantQp { qp } => write!(f, "qp {qp}"),
            Self::Crf { crf } => write!(f, "crf {crf}"),
            Self::CappedCrf {
                crf,
                max_bitrate_kbps,
                ..
            } => write!(f, "crf {crf} up to {max_bitrate_kbps} kbit/s"),
            Self::Vbr { bitrate_kbps } => write!(f, "vbr {bitrate_kbps} kbit/s"),
            Self::Cbr { bitrate_kbps, .. } => write!(f, "cbr {bitrate_kbps} kbit/s"),
        }
    }
}

/// The tile layout of the frames (§ 5.18.7.3).
///
/// The encoder codes the tiles of a frame in parallel. A tile predicts and
/// adapts its CDFs without the other tiles, so more tiles cost compression.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum TileLayout {
    /// One tile or, with [`PresetParams::auto_tiles`], up to four uniform
    /// tiles of at least 480x270 luma samples each; two tiles split the longer
    /// side of the frame.
    #[default]
    Auto,
    /// `1 << cols_log2` tile columns by `1 << rows_log2` tile rows of uniform
    /// spacing, capped at one tile per superblock column and row.
    Uniform {
        /// Log2 of the tile column count, `0..=6`.
        cols_log2: u8,
        /// Log2 of the tile row count, `0..=6`.
        rows_log2: u8,
    },
    /// Coded tile sizes (`uniform_tile_spacing_flag = 0`) in superblocks of the
    /// sequence: the first columns and rows; one more column or row takes the
    /// rest of the frame when the sizes do not reach its edge. A preset with
    /// `seq_tile_info` above 0 refuses it.
    Explicit {
        /// Tile column widths.
        widths: Vec<u32>,
        /// Tile row heights.
        heights: Vec<u32>,
    },
}

impl TileLayout {
    /// The largest `cols_log2` and `rows_log2`: `MAX_TILE_COLS` and
    /// `MAX_TILE_ROWS` are 64 (§ 3).
    pub const MAX_LOG2: u8 = 6;

    /// `(cols_log2, rows_log2)` of a sequence of `width`x`height` frames;
    /// explicit sizes code none.
    pub(crate) fn uniform_log2(&self, auto_tiles: bool, (width, height): (u32, u32)) -> (u8, u8) {
        const MIN_TILE_AREA: u32 = 480 * 270;
        match *self {
            Self::Auto if auto_tiles => {
                let tiles = width.saturating_mul(height) / MIN_TILE_AREA;
                match (tiles, width >= height) {
                    (0..=1, _) => (0, 0),
                    (2..=3, true) => (1, 0),
                    (2..=3, false) => (0, 1),
                    _ => (1, 1),
                }
            }
            Self::Uniform {
                cols_log2,
                rows_log2,
            } => (cols_log2, rows_log2),
            Self::Auto | Self::Explicit { .. } => (0, 0),
        }
    }

    /// Whether this layout resolves to more than one tile on a `width`x`height`
    /// frame with superblocks of `sb_size`, matching frame tile construction.
    pub(crate) fn has_multiple_tiles(
        &self,
        auto_tiles: bool,
        (width, height): (u32, u32),
        sb_size: splot_core::headers::sequence::SuperblockSize,
    ) -> bool {
        let sb = 4 * splot_core::tile::num_4x4_blocks_wide(sb_size);
        let sb_cols = width.next_multiple_of(8).div_ceil(sb);
        let sb_rows = height.next_multiple_of(8).div_ceil(sb);
        match self {
            Self::Auto | Self::Uniform { .. } => {
                let (cols_log2, rows_log2) = self.uniform_log2(auto_tiles, (width, height));
                (cols_log2 > 0 && sb_cols > 1) || (rows_log2 > 0 && sb_rows > 1)
            }
            Self::Explicit { widths, heights } => {
                let splits = |sizes: &[u32], sbs: u32| {
                    let mut start = 0u32;
                    sizes.iter().any(|&size| {
                        start = start.saturating_add(size);
                        start > 0 && start < sbs
                    })
                };
                splits(widths, sb_cols) || splits(heights, sb_rows)
            }
        }
    }
}

/// The content that the preset row fits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ContentClass {
    /// The encoder looks at the source and decides at each closed-loop key frame
    /// and, unless [`Config::min_keyint`] or [`Config::scene_cut`] holds back its
    /// key frame, at each scene cut. A scene with other content starts a sequence
    /// with a key frame.
    #[default]
    Auto,
    /// Screen content: text, user interfaces and other drawn pictures.
    Screen,
    /// Camera content and animation.
    Natural,
}

/// The encoder configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Config {
    /// Frame width in luma samples.
    pub width: u32,
    /// Frame height in luma samples.
    pub height: u32,
    /// Sample bit depth.
    pub bit_depth: BitDepth,
    /// Chroma format: 4:2:0, 4:2:2, 4:4:4 or monochrome (`mono_chrome`, luma alone).
    pub chroma: PixelFormat,
    /// Frame rate as `(numerator, denominator)` frames per second.
    pub frame_rate: (u32, u32),
    /// What the source declares about its samples: colour, range, chroma
    /// sample position, sample aspect ratio, timing and HDR metadata. Nothing
    /// by default.
    pub content: ContentDescription,
    /// ICC profile, T.35 and user data payloads written in front of every
    /// key frame. None by default.
    pub key_frame_metadata: KeyFrameMetadata,
    /// Timecode, temporal point info, scan type and banding hints metadata
    /// written in front of every output frame. None by default.
    pub frame_metadata: FrameMetadata,
    /// Rate-control mode.
    pub rate_control: RateControlMode,
    /// Speed preset.
    pub preset: Preset,
    /// `(field, value)` overrides of the preset's [`PresetParams`], applied in
    /// order by [`PresetParams::set`]. They apply to the screen-content row
    /// too, so they win over the screen-content switch.
    pub preset_overrides: Vec<(String, String)>,
    /// Worker-thread policy. It never changes the output bytes. With constant QP
    /// or CRF the frames code on these threads while the calling thread plans the
    /// next ones. With more than one thread and `warp = 3`, the default of preset 0,
    /// the encoder holds the input frames of some key-frame intervals, up to 1 GiB
    /// of them, and codes these at the same time, which takes up to about 4 times
    /// their memory; [`Encoder::packet_delay`](crate::Encoder::packet_delay) counts
    /// the held frames.
    pub threads: ThreadCount,
    /// Tile layout of every frame. The thread count never changes it.
    pub tiles: TileLayout,
    /// Tile groups per frame: the tiles split in raster order into this many
    /// tile group OBUs of consecutive tiles (§ 5.19), at most one per tile.
    /// `1`, the default, codes one tile group.
    pub tile_groups: NonZeroU32,
    /// The in-loop filters stop at tile edges: the sequence codes
    /// `disable_loopfilters_across_tiles = 1` (§ 5.4.10). Off by default.
    pub disable_loopfilters_across_tiles: bool,
    /// The most frames from one key frame to the next.
    pub keyint: NonZeroU32,
    /// The fewest frames from a key frame to a key frame at a scene cut, up to
    /// [`Self::keyint`]. `None`, the default, is 16, 1 with temporal layers, and 1
    /// where [`Self::content_class`] changes the row. The first frame of a scene
    /// that starts earlier is an intra-only frame, where no decoder can start;
    /// with temporal layers it is an inter frame.
    /// Needs [`Self::scene_cut`]. [`crate::SourceFrame::with_key_frame`] always starts
    /// a key frame.
    pub min_keyint: Option<NonZeroU32>,
    /// A scene cut starts a key frame. On by default. When off, there is a key
    /// frame every [`Self::keyint`] frames and at each
    /// [`crate::SourceFrame::with_key_frame`], and no other: a scene cut is like one that
    /// is too early for [`Self::min_keyint`].
    pub scene_cut: bool,
    /// The content that the preset row fits. The row never depends on the
    /// source with a value other than [`ContentClass::Auto`].
    pub content_class: ContentClass,
    /// Fixed-ratio resize: every frame is coded at `8 / denominator` of the
    /// input size per axis, `9..=16`; `None` codes the input size. AV2 has no
    /// superres, so the stream decodes to the coded size.
    pub resize_denominator: Option<u8>,
    /// Per-frame resize schedule: denominators in `8..=16` (or `8..=32` when
    /// [`Self::bridge_frames`] is enabled) cycling by display frame index
    /// (`8` = full sequence maximum size, `9..=D` = `8 / D` per axis via
    /// `frame_size_override_flag` and scaled references, § 5.18.4,
    /// § 7.13.3.17). Empty (the default) disables per-frame resize.
    pub resize_schedule: Vec<u8>,
    /// Emit `OBU_BRIDGE_FRAME`s before down-scaled inter frames under
    /// [`Self::resize_schedule`] (§ 5.18.2, § 5.18.4.2, § 6.17.2), chaining
    /// `<= 2x` steps when needed and unlocking denominators `8..=32`. Off by
    /// default.
    pub bridge_frames: bool,
    /// Cropping window, in luma samples of the coded frame (after
    /// [`Self::resize_denominator`]): the stream codes it in the sequence
    /// header (§ 5.4.1) and decodes to the window (§ 5.18.4.4). `None`, the
    /// default, codes no window.
    pub crop: Option<CroppingWindow>,
    /// The `seq_profile_idc` of the stream (Annex A.2 Table A.1). `None`, the
    /// default, codes the lowest profile that allows [`Self::chroma`] and
    /// [`Self::embedded_layers`]: 0 for 4:0:0 and 4:2:0 (or 1 when
    /// `embedded_layers > 1`, since Annex A.2 Table A.3 requires IOP 1+),
    /// 3 for 4:2:2, and 4 for 4:4:4.
    pub profile: Option<ProfileIdc>,
    /// The `seq_level_idx` of the stream (Annex A.4 Table A.7). The default
    /// is 31, the maximum parameters level, which has no level constraints.
    /// `None` codes the lowest level whose limits the encoder can check hold,
    /// and 31 when none holds. See [`Self::tier`] for the checked limits.
    pub level: Option<LevelIdx>,
    /// The `seq_tier` of the stream (§ 5.4.1). The default is the main tier.
    /// `None` tries the main tier before the high tier at each level.
    ///
    /// A level other than 31 refuses a stream that breaks one of these
    /// Annex A.4 limits: picture size, width, height and the 16-sample
    /// minimum; tile count and tile columns; display rate and frame-header
    /// rate at the frame rate; reference frames; and the CBR, VBR or capped
    /// CRF bitrate; with [`Self::decoder_model`] also the decode rate and the
    /// tile count at one frame per decoding tick. The caller is responsible
    /// for the other limits: `CompressedSize`, `FrameSymbolCount`, the decode
    /// rate without the decoder model, the Annex E buffer model, and the
    /// bitrate of CRF and constant-QP streams.
    pub tier: Option<Tier>,
    /// Film grain: every key frame codes a grain model fitted to the noise of
    /// its source (none under a threshold), and every output frame applies it
    /// (§ 5.14, § 5.18.10.1). Off by default.
    pub film_grain: bool,
    /// Frequency-domain Wiener pre-denoiser strength (`0..=50`, `0` = off).
    /// Values `1..=50` denoise each input frame before coding and temporal
    /// filtering, automatically enable film grain synthesis, and fit the film
    /// grain model to the removed noise residual (`source - denoised`).
    pub denoise_noise_level: u8,
    /// Luma block size of § 7.21.7 film-grain synthesis
    /// (`film_grain_block_size`, § 5.18.10.2). 16x16 by default; requires
    /// [`Self::film_grain`] or [`Self::denoise_noise_level`] above 0.
    pub film_grain_block_size: FilmGrainBlockSize,
    /// Overlap blending between adjacent § 7.21.7 film-grain blocks
    /// (`overlap_flag`, § 5.18.10.2). Off by default; requires
    /// [`Self::film_grain`] or [`Self::denoise_noise_level`] above 0.
    pub film_grain_overlap: bool,
    /// Per-frame film grain model updates through the 8 § 5.14 `fgm_id` slots
    /// (`0..=7`), reusing matching slots and evicting least-recently-used slots
    /// (§ 5.18.10.1, § 7.3.8.8). Off by default; requires [`Self::film_grain`]
    /// or [`Self::denoise_noise_level`] above 0 and is refused with
    /// [`Self::single_picture`].
    pub film_grain_update: bool,
    /// CBR filler: when a temporal unit leaves the decoder buffer of
    /// [`RateControlMode::Cbr`] fuller than its size, the unit ends with one
    /// `OBU_PADDING` (§ 5.16) of the overflow, so the stream keeps the
    /// bitrate. Off by default; only CBR takes it.
    pub cbr_padding: bool,
    /// The metric the encoder tunes for; [`Tune::Xpsnr`] by default.
    pub tune: Tune,
    /// Fast decode: the preset takes [`Self::FAST_DECODE`] before
    /// [`Self::preset_overrides`]. Off by default.
    pub fast_decode: bool,
    /// At each random access point, the encoder writes a multi-frame header
    /// OBU (§ 5.7) after the sequence header, and every frame header refers
    /// to it with `cur_mfh_id = 1` (§ 5.18.2). Off by default.
    pub multi_frame_header: bool,
    /// Single picture: the stream is one key frame under a sequence header
    /// with `single_picture_header_flag = 1` (§ 5.4.1, § 5.18.2); a second
    /// frame is refused. Off by default.
    pub single_picture: bool,
    /// Decoder model in decoding schedule mode (Annex E.4.2): the sequence
    /// header codes `seq_initial_display_delay_minus_1` (the largest distance
    /// from coding order to display order), `num_units_in_decoding_tick`
    /// (one frame period) and `seq_decoder_model_info()`, and each frame unit
    /// that decodes a frame codes a buffer removal timing OBU whose `br_time`
    /// counts the decoded frames since the last random access point
    /// (§ 5.4.1, § 5.4.13, § 5.12). The smoothing buffer fills at the level
    /// BitRate (Annex E.3); `decoder_buffer_delay` is the initial buffer of
    /// the rate control, 90 units per millisecond, and `encoder_buffer_delay`
    /// makes their sum one second (Annex E.7.8). Off by default.
    ///
    /// It needs a level other than 31, [`ContentDescription::timing_info`],
    /// CBR or capped CRF with an initial buffer of 1 to 1000 ms, a `keyint`
    /// up to 511, and a preset without `open_loop_key` and `sef_repeat`. The
    /// level also refuses a decode rate or tile count above its limits at one
    /// frame per decoding tick (Annex A.4). The encoder does not run the
    /// Annex E model: the rate control keeps its own buffer.
    pub decoder_model: bool,
    /// Embedded quality layers (`1` or `2`): `1`, the default, codes one
    /// single-layer stream; `2` codes ML0 at the base quantizer and an ML1
    /// quality refinement layer at a finer quantizer in each temporal unit
    /// (§ 5.4.1, § 5.8.8, § 7.3.6), emitting a local LCR automatically and
    /// selecting an IOP 1+ profile when [`Self::profile`] is `None`.
    pub embedded_layers: u8,
    /// Extended layer id (`obu_xlayer_id`, `0..=30`; § 5.2.2): `0`, the
    /// default, omits the OBU header extension on base-layer OBUs; values
    /// `1..=30` tag every coded extended-layer OBU with the 2-byte extension
    /// header while keeping `OBU_TEMPORAL_DELIMITER` global (`31`).
    pub extended_layer: u8,
    /// Single-stream atlas segment OBU (`OBU_ATLAS_SEGMENT`, `SINGLE_ATLAS`
    /// mode, § 5.9, § 7.3.7). When `true`, each random access point includes
    /// a global (`obu_xlayer_id = 31`) single-mode atlas OBU after the
    /// temporal delimiter and before the coded extended layer unit. Off by
    /// default.
    pub atlas: bool,
    /// Backward reference update (`enable_bru`, § 5.4.6, § 5.18.2, § 7.2):
    /// allows inter frames in low-delay IPPP coding to update a reference slot
    /// in place, copying unchanged frames (`bru_inactive = 1`) or unchanged
    /// superblocks (`BRU_INACTIVE` / `BRU_SUPPORT`). Off by default.
    pub bru: bool,
    /// Expected number of input frames, if known. Rate control can use it
    /// to limit borrowing from future frames. This does not limit input or
    /// change when the encoder needs a flush. Defaults to `None` for streams.
    pub frame_count_hint: Option<u64>,
    /// The coded bits of each input frame in a first pass, in input order
    /// ([`Self::first_pass_config`]); [`RateControlMode::Vbr`] splits its
    /// budget using weights blended halfway between each positive frame's
    /// size and the pass mean, while zero-size frames receive weight zero.
    /// Empty (the default) or uniform input is one pass; frames past the end
    /// take the mean budget.
    pub first_pass: Vec<u64>,
}

impl Config {
    /// Default quantizer index for [`RateControlMode::ConstantQp`].
    pub const DEFAULT_QP: u16 = 80;

    /// Default rate factor for [`RateControlMode::Crf`], the mode of
    /// `splot encode` without a rate-control flag: its 8-bit base qindex is
    /// [`Self::DEFAULT_QP`].
    pub const DEFAULT_CRF: u8 = 20;
    /// Default key-frame interval.
    pub const DEFAULT_KEYINT: NonZeroU32 = match NonZeroU32::new(120) {
        Some(keyint) => keyint,
        None => NonZeroU32::MIN,
    };

    /// Largest valid [`Self::denoise_noise_level`].
    pub const MAX_DENOISE_NOISE_LEVEL: u8 = 50;

    /// The `resize_denominator` range: down to half size, the largest step
    /// of the § 7.13.3.18 resampler.
    pub const RESIZE_DENOMINATORS: core::ops::RangeInclusive<u8> = 9..=16;

    /// The `resize_schedule` denominator range without bridge frames: `8` keeps
    /// the sequence maximum size and `9..=16` scales each axis to `8 / D`,
    /// keeping every pair of frames within the AV2 § 6.17.2 2x
    /// reference-scaling bound.
    pub const RESIZE_SCHEDULE_DENOMINATORS: core::ops::RangeInclusive<u8> = 8..=16;

    /// The `resize_schedule` denominator range when [`Self::bridge_frames`] is
    /// enabled: `8..=32` (down to quarter size per axis via chained `<= 2x`
    /// `OBU_BRIDGE_FRAME` steps, § 6.17.2).
    pub const RESIZE_SCHEDULE_BRIDGE_DENOMINATORS: core::ops::RangeInclusive<u8> = 8..=32;

    /// The preset overrides of [`Self::fast_decode`]: 64x64 superblocks, no
    /// Wiener-NS or GDF, and at most two CDEF strength sets.
    pub const FAST_DECODE: [(&str, &str); 5] = [
        ("max_block_log2", "6"),
        ("wiener_ns", "0"),
        ("wiener_ns_chroma", "0"),
        ("gdf_candidates", "0"),
        ("cdef_strengths", "2"),
    ];

    /// Creates an 8-bit 4:2:0 configuration at 30 fps with default settings.
    #[must_use]
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            bit_depth: BitDepth::Eight,
            chroma: PixelFormat::Yuv420,
            frame_rate: (30, 1),
            content: ContentDescription::default(),
            key_frame_metadata: KeyFrameMetadata::default(),
            frame_metadata: FrameMetadata::default(),
            rate_control: RateControlMode::ConstantQp {
                qp: Self::DEFAULT_QP,
            },
            preset: Preset::default(),
            preset_overrides: Vec::new(),
            threads: ThreadCount::Auto,
            tiles: TileLayout::default(),
            tile_groups: NonZeroU32::MIN,
            disable_loopfilters_across_tiles: false,
            keyint: Self::DEFAULT_KEYINT,
            min_keyint: None,
            scene_cut: true,
            content_class: ContentClass::Auto,
            resize_denominator: None,
            resize_schedule: Vec::new(),
            bridge_frames: false,
            crop: None,
            profile: None,
            level: Some(LevelIdx::from_bits(31)),
            tier: Some(Tier::Main),
            film_grain: false,
            denoise_noise_level: 0,
            film_grain_block_size: FilmGrainBlockSize::default(),
            film_grain_overlap: false,
            film_grain_update: false,
            cbr_padding: false,
            tune: Tune::Xpsnr,
            frame_count_hint: None,
            first_pass: Vec::new(),
            fast_decode: false,
            multi_frame_header: false,
            single_picture: false,
            decoder_model: false,
            embedded_layers: 1,
            extended_layer: 0,
            atlas: false,
            bru: false,
        }
    }

    /// Checks that the encoder supports this configuration.
    ///
    /// # Errors
    /// Returns [`Error::InvalidDimensions`], [`Error::InvalidResize`],
    /// [`Error::InvalidCrop`], [`Error::InvalidProfile`], [`Error::InvalidLevel`],
    /// [`Error::InvalidFrameRate`], [`Error::InvalidContentDescription`],
    /// [`Error::InvalidMasteringDisplay`], [`Error::InvalidMetadata`] (its
    /// `field` names the failed record, `key_frame_metadata` first),
    /// [`Error::InvalidTiles`], [`Error::InvalidQp`],
    /// [`Error::InvalidCrf`], [`Error::InvalidBitrate`], [`Error::LosslessWith`],
    /// [`Error::SinglePictureWith`], [`Error::DecoderModelWith`],
    /// [`Error::InvalidEmbeddedLayers`], [`Error::EmbeddedLayersWith`],
    /// [`Error::InvalidExtendedLayer`], [`Error::AtlasWith`],
    /// [`Error::BruWith`], [`Error::PaddingWithoutCbr`],
    /// [`Error::InvalidDenoiseNoiseLevel`],
    /// [`Error::FilmGrainOptionWithoutFilmGrain`],
    /// [`Error::KeyintWithTemporalLayers`],
    /// [`Error::MinKeyintAboveKeyint`], [`Error::MinKeyintWithoutSceneCut`] or
    /// [`Error::Preset`].
    pub fn validate(&self) -> Result<()> {
        self.validated_presets(|_, _| {}).map(|_| ())
    }

    /// Whether film grain synthesis is active (`film_grain` or
    /// `denoise_noise_level > 0`).
    #[must_use]
    pub(crate) const fn film_grain_enabled(&self) -> bool {
        self.film_grain || self.denoise_noise_level > 0
    }

    pub(crate) fn validated_presets(
        &self,
        record: impl FnMut(&'static str, PresetOrigin),
    ) -> Result<[PresetParams; 2]> {
        self.resolve_presets(record, |_, _| {})
    }

    fn resolve_presets(
        &self,
        record_normal: impl FnMut(&'static str, PresetOrigin),
        record_screen: impl FnMut(&'static str, PresetOrigin),
    ) -> Result<[PresetParams; 2]> {
        if self.denoise_noise_level > Self::MAX_DENOISE_NOISE_LEVEL {
            return Err(Error::InvalidDenoiseNoiseLevel {
                level: self.denoise_noise_level,
            });
        }
        let lossless_refused = [
            (self.film_grain, "film grain"),
            (self.denoise_noise_level > 0, "denoise_noise_level"),
            (self.resize_denominator.is_some(), "resize"),
            (!self.resize_schedule.is_empty(), "resize_schedule"),
            (self.bridge_frames, "bridge_frames"),
        ];
        if let Some(&(_, what)) = lossless_refused
            .iter()
            .find(|&&(on, _)| on && self.is_lossless())
        {
            return Err(Error::LosslessWith {
                what: what.to_owned(),
            });
        }
        let is_screen = self.content_class == ContentClass::Screen;
        let base = if is_screen {
            self.preset.screen_params()
        } else {
            self.preset.params()
        };
        let normal = self.apply_preset(base, is_screen, record_normal)?;
        let screen = if self.content_class == ContentClass::Auto {
            self.apply_preset(self.preset.screen_params(), true, record_screen)?
        } else {
            normal
        };
        let rows = [normal, screen];
        if let Some(min_keyint) = self.min_keyint {
            if self.single_picture {
                return Err(Error::SinglePictureWith {
                    what: "min_keyint".to_owned(),
                });
            }
            if !self.scene_cut {
                return Err(Error::MinKeyintWithoutSceneCut);
            }
            if min_keyint > self.keyint {
                return Err(Error::MinKeyintAboveKeyint {
                    min_keyint: min_keyint.get(),
                    keyint: self.keyint.get(),
                });
            }
        }
        if self.single_picture && rows.iter().any(|row| row.cdef_on_skip_mode != 0) {
            return Err(Error::SinglePictureWith {
                what: "cdef_on_skip_mode (CdefOnSkipTxfm is inferred adaptive, § 5.4.10)"
                    .to_owned(),
            });
        }
        if self.single_picture && rows.iter().any(|row| row.layer_records > 0) {
            return Err(Error::SinglePictureWith {
                what: "layer_records (seq_lcr_id is inferred 0, § 5.4.1)".to_owned(),
            });
        }
        if self.single_picture && self.film_grain_update {
            return Err(Error::SinglePictureWith {
                what: "film_grain_update (a single picture codes only one frame)".to_owned(),
            });
        }
        if let Some(what) = self.decoder_model_refusal(&rows) {
            return Err(Error::DecoderModelWith { what });
        }
        if !(1..=2).contains(&self.embedded_layers) {
            return Err(Error::InvalidEmbeddedLayers {
                count: self.embedded_layers,
            });
        }
        if let Some(what) = self.embedded_layers_refusal(&rows) {
            return Err(Error::EmbeddedLayersWith { what });
        }
        if self.extended_layer > 30 {
            return Err(Error::InvalidExtendedLayer {
                id: self.extended_layer,
            });
        }
        if self.single_picture && self.extended_layer > 0 {
            return Err(Error::SinglePictureWith {
                what: "extended_layer".to_owned(),
            });
        }
        if self.single_picture && self.atlas {
            return Err(Error::SinglePictureWith {
                what: "atlas".to_owned(),
            });
        }
        if self.atlas && self.extended_layer > 0 {
            return Err(Error::AtlasWith {
                what: "extended_layer above 0 (single-stream atlas targets extended layer 0)",
            });
        }
        if let Some(what) = self.bru_refusal(&rows) {
            return Err(Error::BruWith { what });
        }
        if self.bridge_frames && self.single_picture {
            return Err(Error::SinglePictureWith {
                what: "bridge_frames".to_owned(),
            });
        }
        if let Some(what) = self.bridge_frames_refusal(&rows) {
            return Err(Error::BridgeFramesWith { what });
        }
        if self.keyint.get() > MAX_TEMPORAL_LAYER_KEYINT
            && rows.iter().any(|row| row.max_tlayer_id > 0)
        {
            return Err(Error::KeyintWithTemporalLayers {
                keyint: self.keyint.get(),
                max: MAX_TEMPORAL_LAYER_KEYINT,
            });
        }
        let dimension_ok = |value| (1..=MAX_FRAME_DIMENSION).contains(&value);
        if !dimension_ok(self.width) || !dimension_ok(self.height) {
            return Err(Error::InvalidDimensions {
                width: self.width,
                height: self.height,
            });
        }
        if let Some(denominator) = self.resize_denominator
            && !Self::RESIZE_DENOMINATORS.contains(&denominator)
        {
            return Err(Error::InvalidResize { denominator });
        }
        if !self.resize_schedule.is_empty() {
            let allowed = if self.bridge_frames {
                Self::RESIZE_SCHEDULE_BRIDGE_DENOMINATORS
            } else {
                Self::RESIZE_SCHEDULE_DENOMINATORS
            };
            if let Some(&denominator) = self.resize_schedule.iter().find(|d| !allowed.contains(d)) {
                return Err(Error::InvalidResizeSchedule { denominator });
            }
            if self.single_picture {
                return Err(Error::SinglePictureWith {
                    what: "resize_schedule (frame_size_override_flag is inferred 0, § 5.18.2)"
                        .to_owned(),
                });
            }
            if self.resize_denominator.is_some() {
                return Err(Error::ResizeScheduleWith {
                    what: "resize_denominator",
                });
            }
            if self.crop.is_some() {
                return Err(Error::ResizeScheduleWith { what: "crop" });
            }
            if matches!(self.tiles, TileLayout::Explicit { .. }) {
                return Err(Error::ResizeScheduleWith {
                    what: "explicit tile layout",
                });
            }
        }
        let chroma = ChromaFormatIdc::try_new(u32::from(self.chroma.chroma_format_idc()));
        if let Some(window) = self.crop {
            let (width, height) = self
                .resized_dimensions()
                .unwrap_or((self.width, self.height));
            if !chroma.is_some_and(|chroma| window.fits(width, height, chroma)) {
                return Err(Error::InvalidCrop {
                    window,
                    width,
                    height,
                });
            }
        }
        if let Some(profile) = self.profile
            && !chroma.is_some_and(|chroma| profile.allows_chroma(chroma))
        {
            return Err(Error::InvalidProfile {
                profile,
                chroma: self.chroma,
            });
        }
        if let Some((level, reason)) = self.level_refusal() {
            return Err(Error::InvalidLevel {
                level,
                tier: self.tier.unwrap_or_default(),
                reason,
            });
        }
        if self.frame_rate.0 == 0 || self.frame_rate.1 == 0 {
            return Err(Error::InvalidFrameRate {
                numerator: self.frame_rate.0,
                denominator: self.frame_rate.1,
            });
        }
        self.content.validate(self.chroma)?;
        self.key_frame_metadata.validate()?;
        self.frame_metadata
            .validate(self.frame_rate, self.content.timing_info)?;
        let tiles_refused = match &self.tiles {
            TileLayout::Auto => None,
            TileLayout::Uniform {
                cols_log2,
                rows_log2,
            } => (*cols_log2.max(rows_log2) > TileLayout::MAX_LOG2)
                .then_some("more than 64 tile columns or rows"),
            TileLayout::Explicit { widths, heights } => {
                if widths.contains(&0) || heights.contains(&0) {
                    Some("a tile of 0 superblocks")
                } else if rows.iter().any(|row| row.seq_tile_info > 0) {
                    Some("seq_tile_info codes only a uniform layout")
                } else {
                    None
                }
            }
        };
        if let Some(reason) = tiles_refused {
            return Err(Error::InvalidTiles {
                tiles: Box::new(self.tiles.clone()),
                reason,
            });
        }
        if self.keyint.get() > MAX_RAS_KEYINT && rows.iter().any(|row| row.switch_type == 1) {
            return Err(crate::preset::PresetError::OutOfRange {
                field: "switch_type",
                value: 1,
                allowed: "0 with a keyint above 65536: a RAS frame codes an OrderHint under \
                          65536, 1 << 16 (§ 7.4.5)"
                    .to_owned(),
            }
            .into());
        }
        if self.cbr_padding && !matches!(self.rate_control, RateControlMode::Cbr { .. }) {
            return Err(Error::PaddingWithoutCbr);
        }
        if !self.film_grain_enabled() {
            if self.film_grain_block_size != FilmGrainBlockSize::default() {
                return Err(Error::FilmGrainOptionWithoutFilmGrain {
                    what: "film_grain_block_size",
                });
            }
            if self.film_grain_overlap {
                return Err(Error::FilmGrainOptionWithoutFilmGrain {
                    what: "film_grain_overlap",
                });
            }
            if self.film_grain_update {
                return Err(Error::FilmGrainOptionWithoutFilmGrain {
                    what: "film_grain_update",
                });
            }
        }
        match self.rate_control {
            RateControlMode::ConstantQp { qp } if qp > max_qindex(self.bit_depth) => {
                Err(Error::InvalidQp {
                    qp,
                    max: max_qindex(self.bit_depth),
                })
            }
            RateControlMode::Crf { crf } | RateControlMode::CappedCrf { crf, .. }
                if crf == 0 || crf > Crf::MAX =>
            {
                Err(Error::InvalidCrf { crf })
            }
            RateControlMode::Vbr { bitrate_kbps } => {
                check_bitrate(bitrate_kbps, None, self.frame_rate)
            }
            RateControlMode::Cbr {
                bitrate_kbps,
                buffer_ms,
                initial_ms,
            }
            | RateControlMode::CappedCrf {
                max_bitrate_kbps: bitrate_kbps,
                buffer_ms,
                initial_ms,
                ..
            } => check_cbr(bitrate_kbps, (buffer_ms, initial_ms), self.frame_rate),
            _ => Ok(()),
        }?;
        Ok(rows)
    }

    /// Why a requested [`Self::level`] is not codable with [`Self::tier`]
    /// and [`Self::profile`]; a single picture refuses the high tier at
    /// every level, the automatic one (reported as 31) included.
    fn level_refusal(&self) -> Option<(LevelIdx, &'static str)> {
        let high = self.tier == Some(Tier::High);
        if high && self.single_picture {
            let level = self.level.unwrap_or(LevelIdx::from_bits(31));
            return Some((
                level,
                "a single picture codes no seq_tier, so only the main tier (§ 5.4.1)",
            ));
        }
        let level = self.level?;
        let reason = match level.get() {
            22..=30 | 32.. => "the level is reserved (Annex A.4 Table A.7)",
            31 => return None,
            _ if high && !level.codes_tier(false) => {
                "the high tier needs level 4.0 or above (§ 5.4.1)"
            }
            _ if self.profile == Some(ProfileIdc::Configurable) => {
                "profile 31 defines no Annex A.2 Table A.2 factors for a level"
            }
            _ => return None,
        };
        Some((level, reason))
    }

    /// The decoder buffer level before the first frame of CBR and capped
    /// CRF, in milliseconds.
    pub(crate) const fn initial_buffer_ms(&self) -> Option<u32> {
        match self.rate_control {
            RateControlMode::Cbr { initial_ms, .. }
            | RateControlMode::CappedCrf { initial_ms, .. } => Some(initial_ms),
            _ => None,
        }
    }

    /// Why [`Self::decoder_model`] cannot code this configuration with the
    /// preset `rows`; level 31 is refused when the level is chosen.
    fn decoder_model_refusal(&self, rows: &[PresetParams; 2]) -> Option<&'static str> {
        if !self.decoder_model {
            return None;
        }
        let initial_ms = self.initial_buffer_ms();
        Some(if self.single_picture {
            "a single picture, which codes no decoder model (§ 5.4.1)"
        } else if !self.content.timing_info {
            "a stream without timing_info(), which gives DecCT its time_scale (§ 6.4.1)"
        } else if initial_ms.is_none() {
            "a rate control without a decoder buffer: it needs CBR or capped CRF"
        } else if !initial_ms.is_some_and(|ms| (1..=1000).contains(&ms)) {
            "an initial buffer outside 1..=1000 ms: decoder_buffer_delay is 1..=90000 (Annex E.7.8)"
        } else if self.keyint.get() > 511 {
            "a keyint above 511: br_time rg(4) codes at most 511 ticks (§ 4.11.10)"
        } else if rows.iter().any(|row| row.open_loop_key > 0) {
            "open_loop_key: random access there drops the leading frames (Annex E.7.1)"
        } else if rows.iter().any(|row| row.sef_repeat) {
            "sef_repeat: a repeat decodes no frame, so removal runs ahead of the output"
        } else {
            return None;
        })
    }

    /// Why [`Self::embedded_layers`] above 1 cannot code this configuration
    /// with the preset `rows`.
    fn embedded_layers_refusal(&self, rows: &[PresetParams; 2]) -> Option<&'static str> {
        if self.embedded_layers <= 1 {
            return None;
        }
        Some(if self.single_picture {
            "single_picture (max_mlayer_id is inferred 0, § 5.4.1)"
        } else if self.is_lossless() {
            "lossless coding"
        } else if self.decoder_model {
            "decoder_model"
        } else if self.profile == Some(ProfileIdc::Main420Ip0) {
            "profile 0 (Annex A.2 Table A.3 requires IOP 1 or higher)"
        } else if rows.iter().any(|row| row.open_loop_key > 0) {
            "open_loop_key"
        } else if rows.iter().any(|row| row.switch_frames > 0) {
            "switch_frames"
        } else if rows.iter().any(|row| row.sef_repeat) {
            "sef_repeat"
        } else if rows.iter().any(|row| row.max_tlayer_id > 0) {
            "max_tlayer_id"
        } else if !self.resize_schedule.is_empty() {
            "resize_schedule"
        } else if rows.iter().any(|row| row.num_ref_frames == 1) {
            "num_ref_frames=1 (disjoint layer pools require at least 2 slots)"
        } else {
            return None;
        })
    }

    /// Why [`Self::bru`] cannot code this configuration with `rows` (§ 6.18.2).
    fn bru_refusal(&self, rows: &[PresetParams; 2]) -> Option<&'static str> {
        if !self.bru {
            return None;
        }
        let rc = RateRequest::from_config(self);
        let bitrate_rc = rc.has_target_bitrate() || rc.buffer.is_some();
        Some(if self.single_picture {
            "single_picture (no inter frames, § 5.4.1)"
        } else if self.embedded_layers > 1 {
            "embedded_layers above 1 (requires single-layer immediate output, § 6.18.2)"
        } else if self.keyint.get() == 1 {
            "keyint 1 (all-intra has no inter frames to update)"
        } else if rows.iter().any(|row| row.mini_gop_size > 1)
            || (bitrate_rc && rows.iter().any(|row| row.bitrate_mini_gop_size > 1))
        {
            "mini_gop_size above 1 (BRU requires low-delay IPPP coding, § 6.18.2)"
        } else if rows.iter().any(|row| row.max_tlayer_id > 0) {
            "max_tlayer_id above 0"
        } else if rows.iter().any(|row| row.open_loop_key > 0) {
            "open_loop_key"
        } else if rows.iter().any(|row| row.switch_frames > 0) {
            "switch_frames"
        } else if rows.iter().any(|row| row.implicit_output) {
            "implicit_output"
        } else if rows.iter().any(|row| row.sef_repeat) {
            "sef_repeat"
        } else if !self.resize_schedule.is_empty() {
            "resize_schedule"
        } else if self.bridge_frames {
            "bridge_frames"
        } else {
            return None;
        })
    }

    /// Why [`Self::bridge_frames`] cannot code this configuration with `rows`
    /// (§ 5.18.2, § 6.17.2).
    fn bridge_frames_refusal(&self, rows: &[PresetParams; 2]) -> Option<&'static str> {
        if !self.bridge_frames {
            return None;
        }
        Some(if self.resize_schedule.is_empty() {
            "an empty resize_schedule"
        } else if self.resize_denominator.is_some() {
            "resize_denominator"
        } else if self.crop.is_some() {
            "crop"
        } else if matches!(self.tiles, TileLayout::Explicit { .. }) {
            "explicit tile layout"
        } else if self.embedded_layers > 1 {
            "embedded_layers above 1"
        } else if self.decoder_model {
            "decoder_model"
        } else if rows.iter().any(|row| row.open_loop_key > 0) {
            "open_loop_key"
        } else if rows.iter().any(|row| row.switch_frames > 0) {
            "switch_frames"
        } else if rows
            .iter()
            .any(|row| row.num_ref_frames == 1 && row.long_term_id_bits > 0)
        {
            "num_ref_frames=1 with long_term_id_bits above 0"
        } else {
            return None;
        })
    }

    /// The configuration of the coded frames: the frame size after
    /// [`Self::resize_denominator`], which it clears. A denominator outside
    /// [`Self::RESIZE_DENOMINATORS`], which [`Self::validate`] rejects, keeps
    /// the input size.
    #[must_use]
    pub fn coded(&self) -> Self {
        self.resized().unwrap_or_else(|| self.clone())
    }

    pub(crate) fn resized(&self) -> Option<Self> {
        let (width, height) = self.resized_dimensions()?;
        Some(Self {
            width,
            height,
            resize_denominator: None,
            resize_schedule: Vec::new(),
            bridge_frames: false,
            ..self.clone()
        })
    }

    pub(crate) fn resized_dimensions(&self) -> Option<(u32, u32)> {
        let denominator = self
            .resize_denominator
            .filter(|value| Self::RESIZE_DENOMINATORS.contains(value))?;
        Some(scale_dimensions(self.width, self.height, denominator))
    }

    /// Coded luma dimensions `(width, height)` for display frame `display_index`
    /// under [`Self::resize_schedule`], or `None` when per-frame resize is off.
    pub(crate) fn scheduled_dimensions(&self, display_index: u64) -> Option<(u32, u32)> {
        if self.resize_schedule.is_empty() {
            return None;
        }
        let idx = usize::try_from(display_index % self.resize_schedule.len() as u64).ok()?;
        Some(scale_dimensions(
            self.width,
            self.height,
            self.resize_schedule[idx],
        ))
    }

    /// The constant qindex of [`Self::first_pass_config`].
    pub const FIRST_PASS_QP: u16 = 128;

    /// Half-size analysis at [`Self::FIRST_PASS_QP`] with VBR's mini-GOP size,
    /// no film grain, crop or first pass of its own. A smaller frame can have
    /// more superblocks if their size changes. If the final layout exceeds
    /// this pass's grid or tile count limits, analysis uses automatic tiling
    /// with one group.
    ///
    /// # Errors
    /// Returns the configuration and frame setup errors of [`Self::resolve`].
    pub fn first_pass_config(&self) -> Result<Self> {
        let mini_gop = self.resolve()?.normal.params.bitrate_mini_gop_size;
        let mut first = self.clone();
        first.resize_denominator = Some(16);
        first.resize_schedule.clear();
        first.bridge_frames = false;
        first.rate_control = RateControlMode::ConstantQp {
            qp: Self::FIRST_PASS_QP,
        };
        first.film_grain = false;
        first.denoise_noise_level = 0;
        first.film_grain_block_size = FilmGrainBlockSize::default();
        first.film_grain_overlap = false;
        first.film_grain_update = false;
        first.cbr_padding = false;
        first.crop = None;
        first.embedded_layers = 1;
        first.extended_layer = 0;
        first.atlas = false;
        first.bru = false;
        first.first_pass = Vec::new();
        first
            .preset_overrides
            .push(("mini_gop_size".to_owned(), mini_gop.to_string()));
        if first.tiles != TileLayout::Auto {
            match first.resolve() {
                Ok(_) => {}
                Err(
                    Error::InvalidTiles { .. }
                    | Error::LevelExceeded {
                        limit: "TileCols" | "NumTiles",
                        ..
                    },
                ) => {
                    first.tiles = TileLayout::Auto;
                    first.tile_groups = NonZeroU32::MIN;
                    first.resolve()?;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(first)
    }

    /// `row` with [`Tune::overrides`] of [`Self::tune`], then
    /// [`Self::FAST_DECODE`] (when [`Self::fast_decode`]), then
    /// [`Self::preset_overrides`] applied, checked by
    /// [`PresetParams::validate`].
    #[cfg(test)]
    pub(crate) fn override_preset(&self, row: &PresetParams) -> Result<PresetParams> {
        self.apply_preset(row, false, |_, _| {})
    }

    #[inline(never)]
    fn apply_preset(
        &self,
        row: &PresetParams,
        screen_row: bool,
        mut record: impl FnMut(&'static str, PresetOrigin),
    ) -> Result<PresetParams> {
        let mut row = *row;
        let mut origins: BTreeMap<&'static str, (usize, PresetOrigin)> = BTreeMap::new();
        let mut step = 0usize;
        let mut note = |field: &'static str, origin: PresetOrigin| {
            origins.insert(field, (step, origin));
            step += 1;
            record(field, origin);
        };
        for (name, value) in self.tune.overrides() {
            note(row.set_field(name, value)?, PresetOrigin::Tune);
        }
        if self.fast_decode {
            for (name, value) in Self::FAST_DECODE {
                note(row.set_field(name, value)?, PresetOrigin::FastDecode);
            }
        }
        let mut explicit_intrabc_inter = false;
        let mut explicit_bitrate_mini_gop = false;
        let mut explicit_gdf_unit_sb = false;
        let mut explicit_psnr_aq = false;
        let mut explicit_opfl_refine_choose = false;
        let mut explicit_tip_refinemv = false;
        for (name, value) in &self.preset_overrides {
            if self.is_lossless() && PresetParams::lossless_refuses(name, value) {
                return Err(Error::LosslessWith { what: name.clone() });
            }
            let field = row.set_field(name, value)?;
            note(field, PresetOrigin::Explicit);
            explicit_intrabc_inter |= field == "intrabc_inter";
            explicit_bitrate_mini_gop |= field == "bitrate_mini_gop_size";
            explicit_gdf_unit_sb |= field == "gdf_unit_sb";
            explicit_psnr_aq |= field == "psnr_aq";
            explicit_opfl_refine_choose |= field == "opfl_refine_choose";
            explicit_tip_refinemv |= field == "tip_refinemv";
        }
        let mut record_derived = |target: &'static str, causes: &[(&'static str, bool)]| {
            if let Some(origin) = causes
                .iter()
                .filter(|&&(_, active)| active)
                .filter_map(|&(name, _)| origins.get(name).copied())
                .max_by_key(|&(s, _)| s)
                .map(|(_, o)| o)
            {
                record(target, origin);
            }
        };
        if !explicit_opfl_refine_choose
            && row.opfl_refine_choose
            && (!row.opfl || row.opfl_refine_all)
        {
            row.opfl_refine_choose = false;
            record_derived(
                "opfl_refine_choose",
                &[
                    ("opfl", !row.opfl),
                    ("opfl_refine_all", row.opfl_refine_all),
                ],
            );
        }
        if !explicit_tip_refinemv
            && row.tip_refinemv
            && !row.opfl
            && !row.opfl_refine_choose
            && !row.refinemv
        {
            row.tip_refinemv = false;
            record_derived(
                "tip_refinemv",
                &[
                    ("opfl", true),
                    ("opfl_refine_choose", true),
                    ("refinemv", true),
                ],
            );
        }
        if screen_row && !row.intrabc_local && !explicit_intrabc_inter && row.intrabc_inter {
            row.intrabc_inter = false;
            record_derived("intrabc_inter", &[("intrabc_local", true)]);
        }
        if !explicit_bitrate_mini_gop && row.bitrate_mini_gop_size > row.mini_gop_size {
            row.bitrate_mini_gop_size = row.mini_gop_size;
            record_derived("bitrate_mini_gop_size", &[("mini_gop_size", true)]);
        }
        if (row.gdf_candidates == 0 || row.max_block_log2 > 6)
            && !explicit_gdf_unit_sb
            && row.gdf_unit_sb
        {
            row.gdf_unit_sb = false;
            record_derived(
                "gdf_unit_sb",
                &[
                    ("gdf_candidates", row.gdf_candidates == 0),
                    ("max_block_log2", row.max_block_log2 > 6),
                ],
            );
        }
        if self.tune == Tune::Psnr
            && row.xpsnr_aq == 0
            && !explicit_psnr_aq
            && !self.is_lossless()
            && row.segmentation > 0
        {
            row.psnr_aq = 30;
            record("psnr_aq", PresetOrigin::Tune);
        }
        if self.is_lossless() {
            row.set_lossless_with(|name| record(name, PresetOrigin::Lossless));
        }
        row.validate()?;
        Ok(row)
    }

    /// Validates the configuration and resolves both possible preset rows.
    ///
    /// Frame kind, coefficient level and content detection depend on the encode.
    /// Each row contains values for all preset contexts.
    ///
    /// # Errors
    /// Returns the same configuration errors as [`Self::validate`].
    /// Returns a tile layout or coding error if the encoder cannot set up the coded frame.
    pub fn resolve(&self) -> Result<ResolvedConfig> {
        let mut normal_overrides = BTreeMap::new();
        let mut screen_overrides = BTreeMap::new();
        let [normal, screen] = self.resolve_presets(
            |key, origin| {
                normal_overrides.insert(key, origin);
            },
            |key, origin| {
                screen_overrides.insert(key, origin);
            },
        )?;
        let resized = self.resized();
        let coded = resized.as_ref().unwrap_or(self);
        check_frame_setup(coded, &normal)?;
        let detects = self.content_class == ContentClass::Auto;
        if detects {
            check_frame_setup(coded, &screen)?;
        }
        let base = self.preset.params();
        Ok(ResolvedConfig {
            coded_width: coded.width,
            coded_height: coded.height,
            resolution: ResolutionClass::of(coded.width, coded.height),
            screen: detects.then(|| ResolvedPreset {
                params: screen,
                base,
                screen_base: Some(self.preset.screen_params()),
                overrides: screen_overrides,
            }),
            normal: ResolvedPreset {
                params: normal,
                base,
                screen_base: (self.content_class == ContentClass::Screen)
                    .then(|| self.preset.screen_params()),
                overrides: normal_overrides,
            },
        })
    }

    /// Whether every frame is coded lossless: `ConstantQp` at `qp` 0.
    #[must_use]
    pub const fn is_lossless(&self) -> bool {
        matches!(self.rate_control, RateControlMode::ConstantQp { qp: 0 })
    }

    /// Returns the Y, U and V plane sizes of one frame; monochrome has Y alone.
    ///
    /// # Errors
    /// Returns [`Error::InvalidDimensions`] for a zero dimension.
    pub fn plane_sizes(&self) -> Result<Vec<PlaneSize>> {
        self.with_plane_sizes(<[PlaneSize]>::to_vec)
    }

    pub(crate) fn with_plane_sizes<R>(&self, read: impl FnOnce(&[PlaneSize]) -> R) -> Result<R> {
        let invalid = || Error::InvalidDimensions {
            width: self.width,
            height: self.height,
        };
        let luma =
            PlaneSize::new(self.width as usize, self.height as usize).map_err(|_| invalid())?;
        let chroma = self.chroma.chroma_size(luma).map_err(|_| invalid())?;
        Ok(match chroma {
            Some(chroma) => read(&[luma, chroma, chroma]),
            None => read(&[luma]),
        })
    }
}

/// Scales `(width, height)` by `8 / denominator` (rounded, at least 1 per axis).
/// A denominator of `8` returns `(width, height)` unchanged.
pub(crate) fn scale_dimensions(width: u32, height: u32, denominator: u8) -> (u32, u32) {
    if denominator == 8 {
        return (width, height);
    }
    let scale = |value: u32| {
        let scaled = (u64::from(value) * 8 + u64::from(denominator / 2)) / u64::from(denominator);
        u32::try_from(scaled).unwrap_or(value).max(1)
    };
    (scale(width), scale(height))
}

#[cfg(test)]
mod tests;
