// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `splot encode` — encode a Y4M file to an AV2 IVF or Annex B stream.

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::num::{NonZeroU32, NonZeroU64};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context as _, Result, bail};
use clap::{Args, ValueEnum};
use splot_encode::ivf::IvfWriter;
use splot_encode::y4m::Y4mReader;
use splot_encode::{
    BitDepth, ChromaSamplePosition, Config, ContentLightLevel, CroppingWindow, Encoder,
    FilmGrainBlockSize, FirstPass, FrameHash, LevelIdx, MAX_FRAME_DIMENSION, MasteringDisplay,
    Packet, Preset, ProfileIdc, RateControlMode, SourceFrame, ThreadCount, Tier, TileLayout, Tune,
};

/// Arguments for `splot encode`.
#[derive(Args, Debug)]
#[command(group(clap::ArgGroup::new("buffered").multiple(true).args(["rc", "max_bitrate"])))]
#[command(group(clap::ArgGroup::new("film_grain_mode").multiple(true).args(["film_grain", "denoise_noise_level"])))]
pub(crate) struct EncodeArgs {
    /// Input Y4M file, or `-` for standard input.
    input: PathBuf,
    /// Output file, in the container of `--output-format`.
    #[arg(short = 'o', long)]
    output: PathBuf,
    /// Output container: `ivf`, or `annexb`, the raw length-delimited
    /// OBUs of AV2 Annex B without a container header.
    #[arg(long, value_enum, default_value_t = OutputFormat::Ivf)]
    output_format: OutputFormat,
    /// Constant quantizer (`base_q_idx`) for every frame: 1..=255 at 8 bits, 1..=303 at 10 bits; `--lossless` codes 0.
    #[arg(long, conflicts_with_all = ["crf", "bitrate"], value_parser = clap::value_parser!(u16).range(1..=303))]
    qp: Option<u16>,
    /// Lossless: every frame at `base_q_idx` 0, so the decoder output equals the input samples.
    #[arg(long, conflicts_with_all = ["qp", "crf", "bitrate", "max_bitrate", "film_grain"])]
    lossless: bool,
    /// Constant quality with lookahead offsets: rate factor 1..=63, higher is smaller; the default mode, at 20.
    #[arg(long, conflicts_with = "bitrate")]
    crf: Option<u8>,
    /// Maximum bitrate of constant quality (`--crf` or the default) in kilobits per second: a frame that would underflow the decoder buffer of `--buffer` is coded again more coarsely.
    #[arg(long, value_name = "KBPS", conflicts_with_all = ["qp", "bitrate"])]
    max_bitrate: Option<u32>,
    /// Target bitrate in kilobits per second.
    #[arg(long)]
    bitrate: Option<u32>,
    /// Bitrate mode for `--bitrate`: `vbr` (default) or `cbr` (decoder buffer of `--buffer`).
    #[arg(long, value_enum, requires = "bitrate")]
    rc: Option<RcMode>,
    /// Decoder buffer of `--rc cbr` and `--max-bitrate`, in milliseconds at the bitrate [default: 1000].
    #[arg(long, value_name = "MS", requires = "buffered")]
    buffer: Option<u32>,
    /// Decoder buffer level before the first frame, in milliseconds at the bitrate [default: half of `--buffer`].
    #[arg(long, value_name = "MS", requires = "buffered")]
    initial_buffer: Option<u32>,
    /// Two-pass VBR: a first pass at half size and constant qindex reads the input once more and sets each frame's share of the budget. Needs a file input.
    #[arg(long, requires = "bitrate")]
    two_pass: bool,
    /// Speed preset: 0 is the slowest and best, 10 the fastest.
    #[arg(long, default_value_t = Preset::default().get())]
    preset: u8,
    /// Overrides one field of the preset, as FIELD=VALUE; repeat for more
    /// fields. It wins over the screen-content switch. Flags take 0, 1,
    /// false or true; a per-frame-kind field (`intra_modes`, `tcq`,
    /// `tf_frames`, `tf_strength`) takes one value or four comma-separated
    /// values for key, base, mid and leaf frames; `mvd_tools` takes three
    /// comma-separated flags. An unknown FIELD lists the valid names.
    #[arg(long, value_name = "FIELD=VALUE", value_parser = parse_preset_set)]
    preset_set: Vec<(String, String)>,
    /// Low delay: one packet per input frame, in display order. Sets
    /// `mini_gop_size=1` and `bitrate_mini_gop_size=1` (IPPP, every frame
    /// shown) and `lookahead_frames=1` before `--preset-set`; off by default.
    #[arg(long)]
    low_delay: bool,
    /// Backward Reference Update (BRU): enable `enable_bru = 1` and update the
    /// backward reference in place with whole-frame inactive copies and
    /// active/support/inactive superblock coding; requires `--low-delay`
    /// (IPPP); off by default.
    #[arg(long)]
    bru: bool,
    /// The metric the encoder tunes for: `psnr` (default), `ssim`
    /// (superblock lambda and qindex follow the luma variance) or `vq`
    /// (trials keep the AC energy of the source); before `--preset-set`.
    #[arg(long, value_enum, default_value_t = TuneArg::Psnr)]
    tune: TuneArg,
    /// Fast decode: 64x64 superblocks, no Wiener-NS or GDF, and at most two
    /// CDEF strength sets, before `--preset-set`; off by default.
    #[arg(long)]
    fast_decode: bool,
    /// Multi-frame header: each key frame codes a multi-frame header OBU, and
    /// every frame header refers to it instead of the sequence header; off by
    /// default.
    #[arg(long)]
    multi_frame_header: bool,
    /// Single picture: codes the first input frame as a still picture
    /// (`single_picture_header_flag = 1`) and reads no other frame.
    #[arg(long)]
    still: bool,
    /// Decoder model: signals the Annex E decoder model with a removal time
    /// per decoded frame. Needs `--level` other than `max`, `--timing-info`,
    /// and `--rc cbr` or `--max-bitrate` with an initial buffer of 1 to 1000 ms.
    #[arg(long)]
    decoder_model: bool,
    /// Embedded quality layers per temporal unit: `1` (default, single layer)
    /// or `2` (ML0 base plus ML1 refinement layer, with local LCR and IOP 1+).
    #[arg(long, value_name = "N", default_value_t = 1)]
    embedded_layers: u8,
    /// Extended layer id (`obu_xlayer_id`, `0..=30`): `0` (default) omits the
    /// OBU header extension on base-layer OBUs; `1..=30` tags every coded
    /// extended-layer OBU with the 2-byte extension header.
    #[arg(long, value_name = "N", default_value_t = 0)]
    extended_layer: u8,
    /// Single-stream atlas segment OBU: emit a global (`obu_xlayer_id = 31`)
    /// `SINGLE_ATLAS` `OBU_ATLAS_SEGMENT` in each key-frame temporal unit;
    /// off by default.
    #[arg(long)]
    atlas: bool,
    /// Worker-thread policy: `auto` (default), a positive integer, or `0` (alias for auto).
    #[arg(long, default_value_t = ThreadCount::Auto)]
    threads: ThreadCount,
    /// Tile columns x rows, each a power of two up to 64. More tiles code faster
    /// on more threads and cost some compression.
    #[arg(long, value_parser = parse_tiles, default_value = "1x1")]
    tiles: TileLayout,
    /// Tile column widths in superblocks of the sequence: the first columns of
    /// a non-uniform layout; one more column takes the rest of the frame.
    /// Needs `--tiles 1x1`.
    #[arg(long, value_name = "W1,W2,..", value_delimiter = ',')]
    tile_widths: Vec<u32>,
    /// Tile row heights in superblocks of the sequence, as `--tile-widths`.
    #[arg(long, value_name = "H1,H2,..", value_delimiter = ',')]
    tile_heights: Vec<u32>,
    /// Tile groups per frame: the tiles split in raster order into N tile
    /// group OBUs; N above the tile count codes one tile per group.
    #[arg(long, value_name = "N", default_value = "1")]
    tile_groups: NonZeroU32,
    /// The in-loop filters stop at tile edges (`disable_loopfilters_across_tiles`).
    #[arg(long)]
    disable_loopfilters_across_tiles: bool,
    /// Stop after this many input frames.
    #[arg(long)]
    limit: Option<NonZeroU64>,
    /// Fixed-ratio resize: codes every frame at 8/D of the input size per
    /// axis, D in 9..=16; off by default. The IVF, its decode and the
    /// `--stats` PSNR (against the resized source) are at the coded size.
    #[arg(long, value_name = "D")]
    resize_denominator: Option<u8>,
    /// Per-frame resize schedule: comma-separated denominators in 8..=16 (or
    /// 8..=32 with `--bridge-frames`), cycling by display frame index (`8` =
    /// full sequence maximum size, `9..=D` = 8/D per axis with scaled
    /// references); off by default.
    #[arg(long, value_name = "D1,D2,..", value_delimiter = ',')]
    resize_schedule: Vec<u8>,
    /// Bridge frames: emit `OBU_BRIDGE_FRAME`s before down-scaled inter frames
    /// under `--resize-schedule`, chaining <= 2x steps and unlocking
    /// denominators 8..=32; off by default.
    #[arg(long)]
    bridge_frames: bool,
    /// Cropping window: cut L, R, T and B luma samples off the left, right,
    /// top and bottom of the coded frame (after --resize-denominator); the
    /// stream decodes to the rest. L and T fall on a chroma sample (even for
    /// 4:2:0, L even for 4:2:2). Off by default. The `--stats` PSNR covers the
    /// full coded frame.
    #[arg(long, value_name = "L,R,T,B", value_parser = parse_crop)]
    crop: Option<CroppingWindow>,
    /// `seq_profile_idc`: 0, 1 or 2 (4:0:0 and 4:2:0), 3 (adds 4:2:2), 4
    /// (adds 4:4:4) or 31 (Configurable, every format). The default is the
    /// lowest profile that allows the input chroma format.
    #[arg(long, value_parser = clap::value_parser!(u8).range(0..=31))]
    profile: Option<u8>,
    /// Level: `max` (default, `seq_level_idx` 31, no level limits), a level
    /// from 2.0 to 8.3, or `auto` (the lowest level that holds). The encoder
    /// refuses a stream over the picture size, tile, display-rate,
    /// header-rate, reference-frame or target-bitrate limit of the level;
    /// the other Annex A.4 limits (compressed frame size, symbol count,
    /// decode rate, buffer model, CRF bitrate) are not checked.
    #[arg(long, value_parser = parse_level, default_value = "max")]
    level: LevelArg,
    /// Tier: `main` (default), `high` (level 4.0 and above) or `auto` (main
    /// first).
    #[arg(long, value_enum, default_value_t = TierArg::Main)]
    tier: TierArg,
    /// Film grain: each key frame codes a grain model fitted to the noise of
    /// its source, and every output frame applies it at decode; off by
    /// default. Without `--denoise-noise-level`, the encoder does not denoise,
    /// so the stats PSNR does not include the grain.
    #[arg(long)]
    film_grain: bool,
    /// Frequency-domain Wiener pre-denoiser strength (`0..=50`, `0` = off):
    /// denoises each input frame before coding, enables film grain synthesis,
    /// and fits the film grain model to the removed noise residual.
    #[arg(long, value_name = "N")]
    denoise_noise_level: Option<u8>,
    /// Luma block size of film grain synthesis: `16` (default) or `32`;
    /// requires `--film-grain` or `--denoise-noise-level`.
    #[arg(long, value_enum, requires = "film_grain_mode")]
    film_grain_block_size: Option<FilmGrainBlockSizeArg>,
    /// Blend the edges of adjacent film grain blocks (`overlap_flag = 1`);
    /// requires `--film-grain` or `--denoise-noise-level`, off by default.
    #[arg(long, requires = "film_grain_mode")]
    film_grain_overlap: bool,
    /// Update film grain model slots (`fgm_id` 0..7) per output frame across a
    /// GOP, reusing matching slots; requires `--film-grain` or
    /// `--denoise-noise-level`, off by default.
    #[arg(long, requires = "film_grain_mode", conflicts_with = "still")]
    film_grain_update: bool,
    /// CBR filler: a temporal unit that would overflow the decoder buffer
    /// ends with a padding OBU of the overflow, so the stream keeps the
    /// target bitrate. Only with `--rc cbr`; off by default.
    #[arg(long)]
    cbr_padding: bool,
    /// H.273 colour primaries code point (1 BT.709, 9 BT.2020), written to
    /// the stream as declared; the samples are not converted. Without the
    /// colour flags the stream declares no colour.
    #[arg(long, value_name = "N")]
    color_primaries: Option<u8>,
    /// H.273 transfer characteristics code point (1 BT.709, 16 PQ, 18 HLG).
    #[arg(long, value_name = "N")]
    transfer_characteristics: Option<u8>,
    /// H.273 matrix coefficients code point (1 BT.709, 9 BT.2020 NCL).
    #[arg(long, value_name = "N")]
    matrix_coefficients: Option<u8>,
    /// Sample range; the default is the Y4M `XCOLORRANGE`, else limited.
    #[arg(long, value_enum)]
    color_range: Option<ColorRangeArg>,
    /// Chroma sample position of 4:2:0 or 4:2:2 input; the default is the
    /// one of a `C420mpeg2` (left) or `C420paldv` (top-left) Y4M header.
    #[arg(long, value_enum)]
    chroma_sample_position: Option<ChromaPositionArg>,
    /// Sample aspect ratio; the default is the Y4M `A` tag.
    #[arg(long, value_name = "W:H", value_parser = parse_sar)]
    sar: Option<(u32, u32)>,
    /// Write the frame rate to the stream as timing info; off by default.
    #[arg(long)]
    timing_info: bool,
    /// HDR mastering display as `G(x,y)B(x,y)R(x,y)WP(x,y)L(max,min)`:
    /// chromaticities in units of 0.00002, luminance in units of 0.0001
    /// cd/m2 (the SMPTE ST 2086 integers).
    #[arg(long, value_name = "G(x,y)B(x,y)R(x,y)WP(x,y)L(max,min)", value_parser = parse_mastering_display)]
    mastering_display: Option<MasteringDisplay>,
    /// HDR content light level, MaxCLL and MaxFALL in cd/m2.
    #[arg(long, value_name = "CLL,FALL", value_parser = parse_content_light)]
    content_light: Option<ContentLightLevel>,
    /// ICC profile file (ISO 15076-1, at least its 128-byte header): every
    /// key frame carries its bytes unchanged in an ICC profile metadata OBU.
    #[arg(long, value_name = "FILE")]
    icc: Option<PathBuf>,
    /// ITU-T T.35 file: byte 0 is the country code, byte 1 the extension
    /// byte when the code is 0xFF, then the payload (at least one byte, the
    /// terminal provider code first). Every key frame carries it unchanged
    /// in a T.35 metadata OBU.
    #[arg(long, value_name = "FILE")]
    itut_t35: Option<PathBuf>,
    /// Unregistered user data file: a 16-byte UUID, then the payload. Every
    /// key frame carries it unchanged in a user data metadata OBU.
    #[arg(long, value_name = "FILE")]
    user_data_unregistered: Option<PathBuf>,
    /// Every output frame carries a full timecode metadata OBU, counted from
    /// 00:00:00 frame 0 at the input frame rate, without dropped counts.
    #[arg(long)]
    timecode: bool,
    /// Every output frame carries a temporal point info metadata OBU: its
    /// presentation time in frames since the last key frame; a key frame or
    /// a leading frame counts from the key frame before. Needs
    /// `--timing-info`.
    #[arg(long)]
    temporal_point_info: bool,
    /// Every output frame carries a scan type metadata OBU: a progressive
    /// frame, not a duplicate. Every key frame then writes a content
    /// interpretation OBU.
    #[arg(long)]
    scan_type_info: bool,
    /// Banding hints file: the bytes of one metadata_banding_hints() (AV2
    /// § 5.17.8), padded to a byte. Every output frame carries it in a
    /// banding hints metadata OBU. The encoder does not detect banding.
    #[arg(long, value_name = "FILE")]
    banding_hints: Option<PathBuf>,
    /// Every output frame carries an MD5 decoded frame hash metadata OBU
    /// (AV2 § 6.16.13) of its samples before film grain, after its frame.
    #[arg(long, value_enum)]
    frame_hash: Option<FrameHashArg>,
    /// Distance between key frames, in frames.
    #[arg(long, default_value_t = Config::DEFAULT_KEYINT)]
    keyint: NonZeroU32,
    /// Start a new coded video sequence at input frame FRAME with dimensions WxH;
    /// repeat with strictly increasing frame indices > 0. Dimension changes require
    /// `--output-format annexb`.
    #[arg(long, value_name = "FRAME:WxH", value_parser = parse_sequence_change)]
    sequence_change: Vec<(u64, u32, u32)>,
    /// Print `frame,pts,qp,bits,psnr_y,psnr_u,psnr_v` CSV lines to stdout.
    #[arg(long)]
    stats: bool,
}

/// Parses `--sequence-change FRAME:WxH`.
#[cold]
#[inline(never)]
fn parse_sequence_change(value: &str) -> Result<(u64, u32, u32), String> {
    let invalid = || format!("`{value}` is not FRAME:WxH");
    let (frame, dims) = value.split_once(':').ok_or_else(invalid)?;
    let (width, height) = dims.split_once('x').ok_or_else(invalid)?;
    let frame: u64 = frame.parse().map_err(|_| invalid())?;
    if frame == 0 {
        return Err("`--sequence-change` frame index must be > 0".to_owned());
    }
    let width: u32 = width.parse().map_err(|_| invalid())?;
    let height: u32 = height.parse().map_err(|_| invalid())?;
    if !(1..=MAX_FRAME_DIMENSION).contains(&width) || !(1..=MAX_FRAME_DIMENSION).contains(&height) {
        return Err(format!(
            "`--sequence-change` size {width}x{height} is outside 1..={MAX_FRAME_DIMENSION}"
        ));
    }
    Ok((frame, width, height))
}

/// Validates `--sequence-change` schedule, container compatibility, and
/// every scheduled replacement configuration before opening output.
#[cold]
#[inline(never)]
fn validate_sequence_changes(
    args: &EncodeArgs,
    base_config: &Config,
    header: &splot_encode::y4m::Y4mHeader,
    ivf: bool,
) -> Result<()> {
    if args.still {
        bail!("--sequence-change cannot be used with --still");
    }
    if args.two_pass {
        bail!("--sequence-change cannot be used with --two-pass");
    }
    let mut prev = 0u64;
    for &(frame, width, height) in &args.sequence_change {
        if frame <= prev {
            bail!("--sequence-change frame indices must be strictly increasing");
        }
        prev = frame;
        if let Some(limit) = args.limit
            && frame >= limit.get()
        {
            bail!(
                "--sequence-change frame {frame} is not reached before --limit {}",
                limit.get()
            );
        }
        if ivf && (width != header.width || height != header.height) {
            bail!(
                "--sequence-change with changed dimensions ({width}x{height} != {}x{}) requires --output-format annexb",
                header.width,
                header.height
            );
        }
        let mut next_config = base_config.clone();
        next_config.width = width;
        next_config.height = height;
        next_config
            .validate()
            .with_context(|| format!("invalid --sequence-change {frame}:{width}x{height}"))?;
    }
    Ok(())
}

/// Applies a scheduled `--sequence-change` at `(width, height)`, flushing the
/// previous coded video sequence.
#[cold]
#[inline(never)]
fn apply_sequence_change(
    encoder: &mut Encoder,
    current_config: &mut Config,
    width: u32,
    height: u32,
) -> Result<Vec<Packet>> {
    current_config.width = width;
    current_config.height = height;
    encoder
        .reconfigure(current_config.clone())
        .context("failed to reconfigure the encoder for --sequence-change")
}

/// Parses `--tiles COLSxROWS`.
fn parse_tiles(value: &str) -> Result<TileLayout, String> {
    let log2 = |count: &str| match count.parse::<u32>() {
        Ok(count)
            if count.is_power_of_two() && count.ilog2() <= u32::from(TileLayout::MAX_LOG2) =>
        {
            Ok(count.ilog2() as u8)
        }
        _ => Err(format!(
            "tile count `{count}` is not a power of two in 1..=64"
        )),
    };
    let (cols, rows) = value
        .split_once('x')
        .ok_or_else(|| format!("`{value}` is not COLSxROWS"))?;
    Ok(TileLayout::Uniform {
        cols_log2: log2(cols)?,
        rows_log2: log2(rows)?,
    })
}

/// Parses `--sar W:H`.
fn parse_sar(value: &str) -> Result<(u32, u32), String> {
    value
        .split_once(':')
        .and_then(|(width, height)| Some((width.parse().ok()?, height.parse().ok()?)))
        .ok_or_else(|| format!("`{value}` is not W:H"))
}

/// Parses `--crop L,R,T,B`.
fn parse_crop(value: &str) -> Result<CroppingWindow, String> {
    let invalid = || format!("`{value}` is not L,R,T,B");
    let mut parts = value.split(',');
    let (Some(l), Some(r), Some(t), Some(b), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return Err(invalid());
    };
    Ok(CroppingWindow {
        left: l.parse().map_err(|_| invalid())?,
        right: r.parse().map_err(|_| invalid())?,
        top: t.parse().map_err(|_| invalid())?,
        bottom: b.parse().map_err(|_| invalid())?,
    })
}

/// Parses `--mastering-display G(x,y)B(x,y)R(x,y)WP(x,y)L(max,min)`.
fn parse_mastering_display(value: &str) -> Result<MasteringDisplay, String> {
    let invalid = || {
        format!("`{value}` is not G(x,y)B(x,y)R(x,y)WP(x,y)L(max,min), in that order, in integers")
    };
    let mut rest = value;
    let mut pair = |name: &str| {
        let (x, y) = rest
            .strip_prefix(name)?
            .strip_prefix('(')?
            .split_once(')')
            .and_then(|(pair, tail)| {
                rest = tail;
                pair.split_once(',')
            })?;
        Some((x.parse::<u32>().ok()?, y.parse::<u32>().ok()?))
    };
    let mut chromaticity = |name: &str| {
        let (x, y) = pair(name)?;
        Some((u16::try_from(x).ok()?, u16::try_from(y).ok()?))
    };
    let primaries = [chromaticity("G"), chromaticity("B"), chromaticity("R")];
    let white_point = chromaticity("WP");
    let luminance = pair("L");
    match (primaries, white_point, luminance, rest) {
        ([Some(green), Some(blue), Some(red)], Some(white_point), Some((max, min)), "") => {
            Ok(MasteringDisplay {
                primaries: [green, blue, red],
                white_point,
                luminance_max: max,
                luminance_min: min,
            })
        }
        _ => Err(invalid()),
    }
}

/// Parses `--content-light CLL,FALL`.
fn parse_content_light(value: &str) -> Result<ContentLightLevel, String> {
    value
        .split_once(',')
        .and_then(|(cll, fall)| {
            Some(ContentLightLevel {
                max_cll: cll.parse().ok()?,
                max_fall: fall.parse().ok()?,
            })
        })
        .ok_or_else(|| format!("`{value}` is not CLL,FALL"))
}

/// Luma block sizes of `splot encode --film-grain-block-size`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum FilmGrainBlockSizeArg {
    #[value(name = "16")]
    Size16,
    #[value(name = "32")]
    Size32,
}

/// Ranges of `splot encode --color-range`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum ColorRangeArg {
    Limited,
    Full,
}

/// Positions of `splot encode --chroma-sample-position`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum ChromaPositionArg {
    Left,
    Center,
    TopLeft,
    Top,
    BottomLeft,
    Bottom,
}

/// Parses `--preset-set FIELD=VALUE`.
fn parse_preset_set(value: &str) -> Result<(String, String), String> {
    let (field, value) = value
        .split_once('=')
        .ok_or_else(|| format!("`{value}` is not FIELD=VALUE"))?;
    Ok((field.to_owned(), value.to_owned()))
}

/// Bitrate modes of `splot encode --bitrate`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum RcMode {
    Vbr,
    Cbr,
}

/// Hashes of `splot encode --frame-hash`: one over all planes, or one per plane.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum FrameHashArg {
    Frame,
    PerPlane,
}

/// Containers of `splot encode --output-format`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum OutputFormat {
    Ivf,
    Annexb,
}

/// The open output file of an encode: an IVF container, or the temporal
/// units back to back as raw Annex B.
enum Output {
    Ivf(IvfWriter<BufWriter<File>>),
    AnnexB(BufWriter<File>),
}

/// `splot encode --level`: `None` is `auto`.
#[derive(Clone, Copy, Debug)]
struct LevelArg(Option<LevelIdx>);

/// The level names of Annex A.4 Table A.7, by `seq_level_idx`.
const LEVEL_NAMES: [&str; 22] = [
    "2.0", "2.1", "3.0", "3.1", "4.0", "4.1", "5.0", "5.1", "5.2", "5.3", "6.0", "6.1", "6.2",
    "6.3", "7.0", "7.1", "7.2", "7.3", "8.0", "8.1", "8.2", "8.3",
];

/// Parses `--level auto|max|2.0..8.3`.
fn parse_level(value: &str) -> Result<LevelArg, String> {
    let index = match value {
        "auto" => return Ok(LevelArg(None)),
        "max" => 31,
        _ => LEVEL_NAMES
            .iter()
            .position(|&name| name == value)
            .ok_or_else(|| format!("`{value}` is not auto, max or a level from 2.0 to 8.3"))?
            as u8,
    };
    Ok(LevelArg(Some(LevelIdx::from_bits(index))))
}

/// `splot encode --tier`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum TierArg {
    Auto,
    Main,
    High,
}

/// Metrics of `splot encode --tune`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum TuneArg {
    Psnr,
    Ssim,
    Vq,
}

/// The preset overrides of `--low-delay`.
const LOW_DELAY: [(&str, &str); 3] = [
    ("mini_gop_size", "1"),
    ("bitrate_mini_gop_size", "1"),
    ("lookahead_frames", "1"),
];

/// Default decoder buffer of `--rc cbr` and `--max-bitrate`, in milliseconds.
const CBR_BUFFER_MS: u32 = 1000;

impl EncodeArgs {
    /// `--buffer` and `--initial-buffer` with their defaults.
    fn buffer_ms(&self) -> (u32, u32) {
        let buffer_ms = self.buffer.unwrap_or(CBR_BUFFER_MS);
        (buffer_ms, self.initial_buffer.unwrap_or(buffer_ms / 2))
    }

    fn rate_control(&self) -> RateControlMode {
        let (buffer_ms, initial_ms) = self.buffer_ms();
        let qp = self.lossless.then_some(0).or(self.qp);
        match (qp, self.crf, self.bitrate) {
            (_, _, Some(bitrate_kbps)) if self.rc == Some(RcMode::Cbr) => RateControlMode::Cbr {
                bitrate_kbps,
                buffer_ms,
                initial_ms,
            },
            (_, _, Some(bitrate_kbps)) => RateControlMode::Vbr { bitrate_kbps },
            (Some(qp), None, None) => RateControlMode::ConstantQp { qp },
            (_, crf, None) => {
                let crf = crf.unwrap_or(Config::DEFAULT_CRF);
                match self.max_bitrate {
                    Some(max_bitrate_kbps) => RateControlMode::CappedCrf {
                        crf,
                        max_bitrate_kbps,
                        buffer_ms,
                        initial_ms,
                    },
                    None => RateControlMode::Crf { crf },
                }
            }
        }
    }
}

/// Runs `splot encode`.
///
/// # Errors
/// Returns an error for unreadable or malformed input, an unsupported input
/// format or setting, an encoder failure, or an output write failure.
pub(crate) fn run(args: &EncodeArgs) -> Result<ExitCode> {
    if let Some(level) = args.denoise_noise_level
        && level > Config::MAX_DENOISE_NOISE_LEVEL
    {
        bail!(
            "denoise_noise_level {level} is outside 0..={}",
            Config::MAX_DENOISE_NOISE_LEVEL
        );
    }
    let denoise_active = args.denoise_noise_level.is_some_and(|level| level > 0);
    if args.lossless && denoise_active {
        bail!("--lossless cannot be used with --denoise-noise-level > 0");
    }
    if !(args.film_grain || denoise_active)
        && (args.film_grain_block_size.is_some()
            || args.film_grain_overlap
            || args.film_grain_update)
    {
        bail!(
            "--film-grain-block-size, --film-grain-overlap and --film-grain-update require --film-grain or --denoise-noise-level > 0"
        );
    }
    if args.rc != Some(RcMode::Cbr)
        && args.max_bitrate.is_none()
        && (args.buffer.is_some() || args.initial_buffer.is_some())
    {
        bail!("--buffer and --initial-buffer need --rc cbr or --max-bitrate");
    }
    let input: Box<dyn Read> = if args.input.as_os_str() == "-" {
        Box::new(io::stdin().lock())
    } else {
        Box::new(
            File::open(&args.input)
                .with_context(|| format!("failed to open input file: {}", args.input.display()))?,
        )
    };
    let mut reader = Y4mReader::new(BufReader::new(input)).context("failed to read Y4M input")?;
    let header = *reader.header();

    let mut config = Config::new(header.width, header.height);
    config.bit_depth = match header.bit_depth {
        8 => BitDepth::Eight,
        10 => BitDepth::Ten,
        bits => bail!("{bits}-bit input is not supported; use 8-bit or 10-bit input"),
    };
    config.chroma = header.format;
    config.frame_rate = header.frame_rate;
    config.content = header.content_description();
    let content = &mut config.content;
    if let Some(code_point) = args.color_primaries {
        content.color_primaries = code_point;
    }
    if let Some(code_point) = args.transfer_characteristics {
        content.transfer_characteristics = code_point;
    }
    if let Some(code_point) = args.matrix_coefficients {
        content.matrix_coefficients = code_point;
    }
    if let Some(range) = args.color_range {
        content.full_range = range == ColorRangeArg::Full;
    }
    if let Some(position) = args.chroma_sample_position {
        content.chroma_sample_position = Some(match position {
            ChromaPositionArg::Left => ChromaSamplePosition::Left,
            ChromaPositionArg::Center => ChromaSamplePosition::Center,
            ChromaPositionArg::TopLeft => ChromaSamplePosition::TopLeft,
            ChromaPositionArg::Top => ChromaSamplePosition::Top,
            ChromaPositionArg::BottomLeft => ChromaSamplePosition::BottomLeft,
            ChromaPositionArg::Bottom => ChromaSamplePosition::Bottom,
        });
    }
    content.sample_aspect_ratio = args.sar.or(content.sample_aspect_ratio);
    content.timing_info = args.timing_info;
    content.mastering_display = args.mastering_display;
    content.content_light_level = args.content_light;
    let read = |path: &Option<PathBuf>| {
        path.as_ref()
            .map(|path| std::fs::read(path).with_context(|| format!("read {}", path.display())))
            .transpose()
    };
    let metadata = &mut config.key_frame_metadata;
    metadata.icc_profile = read(&args.icc)?;
    metadata.itut_t35 = read(&args.itut_t35)?;
    metadata.user_data_unregistered = read(&args.user_data_unregistered)?;
    let frame_metadata = &mut config.frame_metadata;
    frame_metadata.timecode = args.timecode;
    frame_metadata.temporal_point_info = args.temporal_point_info;
    frame_metadata.scan_type = args.scan_type_info;
    frame_metadata.banding_hints = read(&args.banding_hints)?;
    frame_metadata.decoded_frame_hash = args.frame_hash.map(|hash| match hash {
        FrameHashArg::Frame => FrameHash::Frame,
        FrameHashArg::PerPlane => FrameHash::PerPlane,
    });
    config.rate_control = args.rate_control();
    config.preset = Preset::new(args.preset)?;
    if args.low_delay {
        config.preset_overrides = LOW_DELAY
            .iter()
            .map(|&(field, value)| (field.to_owned(), value.to_owned()))
            .collect();
    }
    config
        .preset_overrides
        .extend(args.preset_set.iter().cloned());
    config.threads = args.threads;
    config.tiles = if args.tile_widths.is_empty() && args.tile_heights.is_empty() {
        args.tiles.clone()
    } else if args.tiles == TileLayout::default() {
        TileLayout::Explicit {
            widths: args.tile_widths.clone(),
            heights: args.tile_heights.clone(),
        }
    } else {
        bail!("--tile-widths and --tile-heights need --tiles 1x1");
    };
    config.tile_groups = args.tile_groups;
    config.disable_loopfilters_across_tiles = args.disable_loopfilters_across_tiles;
    config.keyint = args.keyint;
    config.resize_denominator = args.resize_denominator;
    config.resize_schedule.clone_from(&args.resize_schedule);
    config.bridge_frames = args.bridge_frames;
    config.crop = args.crop;
    config.profile = args.profile.map(ProfileIdc::from_bits);
    config.embedded_layers = args.embedded_layers;
    config.extended_layer = args.extended_layer;
    config.atlas = args.atlas;
    config.bru = args.bru;
    config.level = args.level.0;
    config.tier = match args.tier {
        TierArg::Auto => None,
        TierArg::Main => Some(Tier::Main),
        TierArg::High => Some(Tier::High),
    };
    config.film_grain = args.film_grain;
    config.denoise_noise_level = args.denoise_noise_level.unwrap_or(0);
    config.film_grain_block_size = match args.film_grain_block_size {
        Some(FilmGrainBlockSizeArg::Size32) => FilmGrainBlockSize::Size32,
        Some(FilmGrainBlockSizeArg::Size16) | None => FilmGrainBlockSize::Size16,
    };
    config.film_grain_overlap = args.film_grain_overlap;
    config.film_grain_update = args.film_grain_update;
    config.cbr_padding = args.cbr_padding;
    config.tune = match args.tune {
        TuneArg::Psnr => Tune::Psnr,
        TuneArg::Ssim => Tune::Ssim,
        TuneArg::Vq => Tune::Vq,
    };
    config.fast_decode = args.fast_decode;
    config.multi_frame_header = args.multi_frame_header;
    config.single_picture = args.still;
    config.decoder_model = args.decoder_model;
    let ivf = args.output_format == OutputFormat::Ivf;
    if ivf && (u16::try_from(header.width).is_err() || u16::try_from(header.height).is_err()) {
        bail!("IVF output supports at most 65535 samples per side");
    }
    if !args.sequence_change.is_empty() {
        validate_sequence_changes(args, &config, &header, ivf)?;
    }
    if args.two_pass {
        config.validate().context("failed to create the encoder")?;
        config.first_pass = first_pass(args, &config)?;
    }
    let mut encoder = Encoder::new(config.clone()).context("failed to create the encoder")?;

    // The output file is created at the first packet, so bad input never truncates it.
    let mut writer = None;
    let mut stdout = io::stdout().lock();
    if args.stats {
        writeln!(stdout, "frame,pts,qp,bits,psnr_y,psnr_u,psnr_v")?;
    }
    let mut emit_packet = |packet: &Packet| -> Result<()> {
        if writer.is_none() {
            let output = File::create(&args.output).with_context(|| {
                format!("failed to create output file: {}", args.output.display())
            })?;
            let output = BufWriter::new(output);
            writer = Some(if ivf {
                Output::Ivf(IvfWriter::new(output, &config)?)
            } else {
                Output::AnnexB(output)
            });
        }
        match &mut writer {
            Some(Output::Ivf(writer)) => writer.write_packet(packet)?,
            Some(Output::AnnexB(writer)) => writer.write_all(&packet.data)?,
            None => {}
        }
        if args.stats {
            for s in &packet.stats {
                writeln!(
                    stdout,
                    "{},{},{},{},{:.4},{:.4},{:.4}",
                    s.frame_index, s.pts, s.qp, s.bits, s.psnr_y, s.psnr_u, s.psnr_v
                )?;
            }
        }
        Ok(())
    };

    let limit = if args.still {
        1
    } else {
        args.limit.map_or(u64::MAX, NonZeroU64::get)
    };
    let mut current_config = (!args.sequence_change.is_empty()).then(|| config.clone());
    let mut next_change = 0usize;
    let mut frames_read = 0u64;
    for pts in 0..limit {
        let Some(planes) = reader.read_frame().context("failed to read Y4M input")? else {
            break;
        };
        frames_read += 1;
        if let Some(&(_, width, height)) = args
            .sequence_change
            .get(next_change)
            .filter(|&&(at, _, _)| at == pts)
            && let Some(active) = current_config.as_mut()
        {
            for packet in apply_sequence_change(&mut encoder, active, width, height)? {
                emit_packet(&packet)?;
            }
            next_change += 1;
        }
        let frame = SourceFrame::new(&config, pts, planes)?;
        let active = current_config.as_ref().unwrap_or(&config);
        let frame = if active.width == header.width && active.height == header.height {
            frame
        } else {
            frame.resized(active)?
        };
        encoder.send_frame(frame)?;
        while let Some(packet) = encoder.receive_packet()? {
            emit_packet(&packet)?;
        }
    }
    if let Some(&(frame, _, _)) = args.sequence_change.get(next_change) {
        if writer.take().is_some() {
            let _ = std::fs::remove_file(&args.output);
        }
        bail!(
            "--sequence-change at frame {frame} was not reached (input ended after {frames_read} frames)"
        );
    }
    encoder.flush()?;
    while let Some(packet) = encoder.receive_packet()? {
        emit_packet(&packet)?;
    }
    match writer {
        Some(Output::Ivf(writer)) => {
            writer.finish()?;
        }
        Some(Output::AnnexB(mut writer)) => writer.flush()?,
        None => bail!("the input has no frames"),
    }
    Ok(ExitCode::SUCCESS)
}

/// The first-pass bits of each input frame of `args` for `config`, reading
/// the input file once more.
fn first_pass(args: &EncodeArgs, config: &Config) -> Result<Vec<u64>> {
    if args.rc == Some(RcMode::Cbr) {
        bail!("--two-pass needs VBR, not --rc cbr");
    }
    if args.input.as_os_str() == "-" {
        bail!("--two-pass reads the input twice and needs a file, not stdin");
    }
    let input = File::open(&args.input)
        .with_context(|| format!("failed to open input file: {}", args.input.display()))?;
    let mut reader = Y4mReader::new(BufReader::new(input)).context("failed to read Y4M input")?;
    let mut first = FirstPass::new(config).context("failed to create the first pass")?;
    for pts in 0..args.limit.map_or(u64::MAX, NonZeroU64::get) {
        let Some(planes) = reader.read_frame().context("failed to read Y4M input")? else {
            break;
        };
        first.send_frame(SourceFrame::new(config, pts, planes)?)?;
    }
    Ok(first.finish()?)
}
