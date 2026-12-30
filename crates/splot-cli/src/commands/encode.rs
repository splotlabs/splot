// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `splot encode` — encode a Y4M file to an AV2 IVF or Annex B stream.

use std::io::{self, IsTerminal as _};
use std::num::{NonZeroU32, NonZeroU64};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context as _, Result, ensure};
use clap::{ArgGroup, Args, Subcommand, ValueEnum, value_parser};
use splot_encode::cli_driver::{
    self, CliEncodeRequest, EncodeEvent, parse_content_light, parse_crop, parse_level,
    parse_mastering_display, parse_preset_set, parse_sar, parse_sequence_change, parse_tiles,
};
use splot_encode::rate_control::{MAX_BITRATE_KBPS, MAX_BUFFER_MS};
use splot_encode::{
    ChromaSamplePosition, Config, ContentClass, ContentLightLevel, Crf, CroppingWindow,
    FilmGrainBlockSize, FrameHash, LevelIdx, MasteringDisplay, Preset, ThreadCount, Tier,
    TileLayout, Tune,
};

use crate::progress::{Meter, ProgressMode, Status};

mod presets;

/// Headings of `splot encode --help`.
const FILES: &str = "Input and output";
const RATE: &str = "Quality or bitrate (choose one mode)";
const SPEED: &str = "Speed and tuning";
const KEYS: &str = "Key frames and delay";
const SIZE: &str = "Frame size";
const GRAIN: &str = "Film grain";
const COLOR: &str = "Color and HDR (labels only, the samples do not change)";
const METADATA: &str = "Metadata";
const TILES: &str = "Tiles";
const FORMAT: &str = "Conformance and layers";

const GUIDE: &str = "\
Quality or bitrate: choose one mode. Two modes together are an error.
  --crf 20                      Constant quality. This is the default.
  --crf 20 --max-bitrate 4000   Constant quality with a limit of 4000 kbit/s.
  --bitrate 2000                Average bitrate (VBR), for files.
  --bitrate 2000 --rc cbr       Steady bitrate (CBR), for live streams.
  --qp 80                       One fixed quantizer, for tests.
  --lossless                    An exact copy of the input.

Speed and tuning: the encoder applies the options in this order. The last wins.
  --preset, --tune, --fast-decode, --low-delay, --preset-set

Examples:
  splot encode in.y4m -o out.ivf
  splot encode in.y4m -o out.ivf --crf 28 --preset 3
  ffmpeg -i in.mov -f yuv4mpegpipe - | splot encode - -o out.ivf --bitrate 2000";

/// `splot encode`, or `splot encode presets`.
#[derive(Args, Debug)]
#[command(subcommand_negates_reqs = true, disable_help_subcommand = true)]
#[command(
    override_usage = "splot encode [OPTIONS] --output <FILE> <INPUT>\n       splot encode presets [PRESET]"
)]
pub(crate) struct EncodeCommand {
    #[command(subcommand)]
    list: Option<EncodeList>,
    #[command(flatten)]
    encode: Option<EncodeArgs>,
}

/// The lists that `splot encode` prints.
#[derive(Subcommand, Debug)]
enum EncodeList {
    /// List the fields of a preset, for --preset-set.
    Presets(presets::PresetsArgs),
}

/// Arguments for `splot encode`.
#[derive(Args, Debug)]
#[command(after_help = GUIDE)]
#[command(group(ArgGroup::new("mode").args(["crf", "bitrate", "qp", "lossless"])))]
#[command(group(ArgGroup::new("buffered").multiple(true).args(["rc", "max_bitrate"])))]
#[command(group(ArgGroup::new("film_grain_mode").multiple(true).args(["film_grain", "denoise_noise_level"])))]
struct EncodeArgs {
    /// Y4M video to encode, or - for standard input.
    input: PathBuf,
    /// Output file, or - for standard output.
    #[arg(short = 'o', long, value_name = "FILE", help_heading = FILES)]
    output: PathBuf,
    /// Container of the output.
    #[arg(long, value_name = "FORMAT", value_enum, default_value_t = OutputFormat::Ivf, help_heading = FILES, hide_short_help = true)]
    output_format: OutputFormat,
    /// Encode only the first FRAMES frames.
    #[arg(long, value_name = "FRAMES", help_heading = FILES)]
    limit: Option<NonZeroU64>,
    /// Encode only the first frame, as a still picture.
    #[arg(long, help_heading = FILES, hide_short_help = true)]
    still: bool,
    /// Print bits and quality of each frame as CSV to standard output.
    ///
    /// The columns are frame, pts, qp, bits, psnr_y, psnr_u, psnr_v, xpsnr_y, xpsnr_u and xpsnr_v.
    #[arg(long, help_heading = FILES)]
    stats: bool,
    /// Live status line on standard error.
    ///
    /// auto shows it on a terminal, unless --stats prints there too. on shows it always, in a file or a pipe as one line every 10 seconds. off hides it.
    #[arg(long, value_enum, value_name = "WHEN", default_value_t, help_heading = FILES, hide_short_help = true)]
    progress: ProgressMode,

    /// Constant quality; higher makes a smaller file [default: 20].
    ///
    /// This is the default mode. Frames that other frames copy from get a finer quantizer.
    #[arg(long, value_name = "1-63", value_parser = value_parser!(u8).range(1..=i64::from(Crf::MAX)), help_heading = RATE)]
    crf: Option<u8>,
    /// Bitrate limit for constant quality, in kbit/s.
    ///
    /// Use it with --crf, or alone for the default CRF. A frame that does not fit the decoder buffer (--buffer) is coded again with a coarser quantizer.
    #[arg(long, value_name = "KBPS", value_parser = value_parser!(u32).range(1..=i64::from(MAX_BITRATE_KBPS)), conflicts_with_all = ["bitrate", "qp", "lossless"], help_heading = RATE)]
    max_bitrate: Option<u32>,
    /// Target bitrate, in kbit/s; the quality varies.
    #[arg(long, value_name = "KBPS", value_parser = value_parser!(u32).range(1..=i64::from(MAX_BITRATE_KBPS)), help_heading = RATE)]
    bitrate: Option<u32>,
    /// How to hold --bitrate [default: vbr].
    #[arg(long, value_name = "MODE", value_enum, requires = "bitrate", conflicts_with_all = ["crf", "max_bitrate", "qp", "lossless"], help_heading = RATE)]
    rc: Option<RcMode>,
    /// Read the input twice to give each frame its share of --bitrate.
    ///
    /// Analyze at half size. Use VBR and a stable, seekable Y4M file.
    #[arg(long, requires = "bitrate", conflicts_with_all = ["crf", "max_bitrate", "qp", "lossless"], help_heading = RATE, hide_short_help = true)]
    two_pass: bool,
    /// Decoder buffer, in milliseconds [default: 1000].
    ///
    /// Only for --rc cbr and --max-bitrate.
    #[arg(long, value_name = "MS", value_parser = value_parser!(u32).range(1..=i64::from(MAX_BUFFER_MS)), requires = "buffered", help_heading = RATE, hide_short_help = true)]
    buffer: Option<u32>,
    /// Buffer level at the start, in milliseconds [default: half].
    #[arg(long, value_name = "MS", requires = "buffered", help_heading = RATE, hide_short_help = true)]
    initial_buffer: Option<u32>,
    /// Fill the bits that --rc cbr does not use with padding.
    ///
    /// Padding goes only where the decoder buffer would overflow.
    #[arg(long, help_heading = RATE, hide_short_help = true)]
    cbr_padding: bool,
    /// Fixed quantizer for every frame; the limit is 255 for 8-bit input.
    ///
    /// This is base_q_idx of AV2; frames with trellis-coded quantization code up to 2 steps more, or 4 with 10 bits. The quality changes with the content; --crf is better for normal use.
    #[arg(long, value_name = "1-303", value_parser = value_parser!(u16).range(1..=303), help_heading = RATE)]
    qp: Option<u16>,
    /// The decoded video is equal to the input.
    ///
    /// Not with --tune, film grain, noise removal, --resize-denominator or --resize-schedule.
    #[arg(long, conflicts_with_all = ["tune", "film_grain", "resize_denominator", "resize_schedule"], help_heading = RATE)]
    lossless: bool,

    /// Speed: 0 is the slowest and best, 10 is the fastest.
    #[arg(long, value_name = "0-10", default_value_t = Preset::default().get(), value_parser = value_parser!(u8).range(0..=i64::from(Preset::MAX)), help_heading = SPEED)]
    preset: u8,
    /// Worker threads; auto uses each core.
    ///
    /// The number of threads does not change the output.
    #[arg(long, value_name = "N", default_value_t = ThreadCount::Auto, help_heading = SPEED)]
    threads: ThreadCount,
    /// Quality metric to tune for.
    #[arg(long, value_name = "METRIC", value_enum, default_value_t = TuneArg::Xpsnr, help_heading = SPEED)]
    tune: TuneArg,
    /// Type of the content; it selects the values of the preset.
    #[arg(long, value_enum, value_name = "TYPE", default_value = "auto", help_heading = SPEED, hide_short_help = true)]
    content: ContentArg,
    /// Make a stream that decodes faster, at a cost in size.
    ///
    /// Uses 64x64 superblocks, no Wiener-NS or GDF filter, and at most two CDEF strengths.
    #[arg(long, help_heading = SPEED, hide_short_help = true)]
    fast_decode: bool,
    /// Change one field of the preset; repeat for more fields.
    ///
    /// splot encode presets lists each field with its value and its meaning. The value applies to screen content too.
    #[arg(long, value_name = "FIELD=VALUE", value_parser = parse_preset_set, help_heading = SPEED, hide_short_help = true)]
    preset_set: Vec<(String, String)>,

    /// Low delay for live video: one packet for each frame, in display order.
    ///
    /// Sets the preset fields mini_gop_size, bitrate_mini_gop_size and lookahead_frames to 1. This costs compression.
    #[arg(long, help_heading = KEYS)]
    low_delay: bool,
    /// Update a reference frame in place; skip areas that do not change.
    ///
    /// This is the backward reference update (BRU) of AV2. Needs --low-delay.
    #[arg(long, requires = "low_delay", help_heading = KEYS, hide_short_help = true)]
    bru: bool,
    /// Most frames from one key frame to the next.
    ///
    /// A player can start at a key frame. A scene cut can start a key frame earlier.
    #[arg(long, value_name = "FRAMES", default_value_t = Config::DEFAULT_KEYINT, help_heading = KEYS)]
    keyint: NonZeroU32,
    /// Fewest frames before a key frame at a scene cut [default: 16].
    ///
    /// The count starts at the last key frame. At most --keyint. The default is 1 with temporal layers, and where --content auto finds other content. A scene that starts earlier gets no key frame, so a player cannot start there.
    #[arg(long, value_name = "FRAMES", conflicts_with_all = ["no_scene_cut", "still"], help_heading = KEYS, hide_short_help = true)]
    min_keyint: Option<NonZeroU32>,
    /// Start no key frame at a scene cut, only every --keyint frames.
    #[arg(long, help_heading = KEYS, hide_short_help = true)]
    no_scene_cut: bool,

    /// Scale each side to 8/N of the input, for N from 9 to 16 (half).
    ///
    /// The stream decodes to the smaller size. --stats compares with the resized input.
    #[arg(long, value_name = "9-16", value_parser = value_parser!(u8).range(9..=16), help_heading = SIZE, hide_short_help = true)]
    resize_denominator: Option<u8>,
    /// Encode each frame at its own size: 8/D of each side, from a list of D.
    ///
    /// The list repeats. D is 8 (full size) to 16, or to 32 with --bridge-frames. Not with --crop or tile sizes.
    #[arg(long, value_name = "D1,D2,..", value_delimiter = ',', conflicts_with_all = ["resize_denominator", "crop", "still", "tile_widths", "tile_heights"], help_heading = SIZE, hide_short_help = true)]
    resize_schedule: Vec<u8>,
    /// Go to a much smaller size of --resize-schedule in steps of at most 2x.
    ///
    /// Each step is a bridge frame, which has no picture of its own. This permits D up to 32.
    #[arg(long, requires = "resize_schedule", help_heading = SIZE, hide_short_help = true)]
    bridge_frames: bool,
    /// Samples to cut off the left, right, top and bottom.
    ///
    /// The cut applies after --resize-denominator, when the stream is decoded. L and T must be even for 4:2:0, and L for 4:2:2. --stats measures the full frame.
    #[arg(long, value_name = "L,R,T,B", value_parser = parse_crop, help_heading = SIZE, hide_short_help = true)]
    crop: Option<CroppingWindow>,
    /// Change the frame size at input frame FRAME; repeat for more changes.
    ///
    /// Starts a new coded video sequence and scales the input to WxH. FRAME counts from 0, is at least 1, and must increase. A new size needs --output-format annexb.
    #[arg(long, value_name = "FRAME:WxH", value_parser = parse_sequence_change, conflicts_with_all = ["still", "two_pass"], help_heading = SIZE, hide_short_help = true)]
    sequence_change: Vec<(u64, u32, u32)>,

    /// Measure the grain of the input, and add it again when the video plays.
    ///
    /// The encoder does not remove the grain first; --denoise-noise-level does. The PSNR of --stats does not include the added grain.
    #[arg(long, help_heading = GRAIN)]
    film_grain: bool,
    /// Remove noise first, and add it again as film grain; 0 is off.
    ///
    /// A higher value removes more noise. Film grain is then on without --film-grain.
    #[arg(long, value_name = "0-50", value_parser = value_parser!(u8).range(0..=i64::from(Config::MAX_DENOISE_NOISE_LEVEL)), help_heading = GRAIN, hide_short_help = true)]
    denoise_noise_level: Option<u8>,
    /// Side of the grain blocks, in luma samples [default: 16].
    #[arg(long, value_name = "SIZE", value_enum, requires = "film_grain_mode", help_heading = GRAIN, hide_short_help = true)]
    film_grain_block_size: Option<FilmGrainBlockSizeArg>,
    /// Blend the edges of the grain blocks.
    #[arg(long, requires = "film_grain_mode", help_heading = GRAIN, hide_short_help = true)]
    film_grain_overlap: bool,
    /// Update the grain model at each frame, not only at key frames.
    #[arg(long, requires = "film_grain_mode", conflicts_with = "still", help_heading = GRAIN, hide_short_help = true)]
    film_grain_update: bool,

    /// Color primaries (H.273): 1 is BT.709, 9 is BT.2020.
    #[arg(long, value_name = "N", help_heading = COLOR, hide_short_help = true)]
    color_primaries: Option<u8>,
    /// Transfer function (H.273): 1 is BT.709, 16 is PQ, 18 is HLG.
    #[arg(long, value_name = "N", help_heading = COLOR, hide_short_help = true)]
    transfer_characteristics: Option<u8>,
    /// Matrix coefficients (H.273): 1 is BT.709, 9 is BT.2020.
    #[arg(long, value_name = "N", help_heading = COLOR, hide_short_help = true)]
    matrix_coefficients: Option<u8>,
    /// Range of the samples [default: from the Y4M header, else limited].
    #[arg(long, value_name = "RANGE", value_enum, help_heading = COLOR, hide_short_help = true)]
    color_range: Option<ColorRangeArg>,
    /// Position of the chroma samples.
    ///
    /// The default is left for a C420mpeg2 input and top-left for C420paldv. For other input the stream declares no position.
    #[arg(long, value_name = "POSITION", value_enum, help_heading = COLOR, hide_short_help = true)]
    chroma_sample_position: Option<ChromaPositionArg>,
    /// Sample aspect ratio [default: from the Y4M header].
    #[arg(long, value_name = "W:H", value_parser = parse_sar, help_heading = COLOR, hide_short_help = true)]
    sar: Option<(u32, u32)>,
    /// HDR10 mastering display (SMPTE ST 2086).
    ///
    /// x and y are in units of 0.00002, and the luminance is in units of 0.0001 cd/m2.
    #[arg(long, value_name = "G(x,y)B(x,y)R(x,y)WP(x,y)L(max,min)", value_parser = parse_mastering_display, help_heading = COLOR, hide_short_help = true)]
    mastering_display: Option<MasteringDisplay>,
    /// HDR10 light level, MaxCLL and MaxFALL, in cd/m2.
    #[arg(long, value_name = "CLL,FALL", value_parser = parse_content_light, help_heading = COLOR, hide_short_help = true)]
    content_light: Option<ContentLightLevel>,

    /// Write the frame rate to the stream.
    #[arg(long, help_heading = METADATA, hide_short_help = true)]
    timing_info: bool,
    /// Write a timecode with each frame, which starts at 00:00:00.
    #[arg(long, help_heading = METADATA, hide_short_help = true)]
    timecode: bool,
    /// Write the presentation time of each frame.
    ///
    /// The time is in frames since the last key frame. This also turns on --timing-info.
    #[arg(long, help_heading = METADATA, hide_short_help = true)]
    temporal_point_info: bool,
    /// Mark each frame as progressive.
    #[arg(long, help_heading = METADATA, hide_short_help = true)]
    scan_type_info: bool,
    /// Write an MD5 hash of each frame, which splot decode --verify checks.
    ///
    /// The hash is of the samples before film grain.
    #[arg(long, value_name = "SCOPE", value_enum, help_heading = METADATA, hide_short_help = true)]
    frame_hash: Option<FrameHashArg>,
    /// ICC profile to copy to each key frame.
    #[arg(long, value_name = "FILE", help_heading = METADATA, hide_short_help = true)]
    icc: Option<PathBuf>,
    /// ITU-T T.35 data to copy to each key frame.
    ///
    /// The file starts with the country code. After country code 0xFF, the next byte is the extension byte. Then comes the payload, with the terminal provider code first.
    #[arg(long, value_name = "FILE", help_heading = METADATA, hide_short_help = true)]
    itut_t35: Option<PathBuf>,
    /// Private data to copy to each key frame: a 16-byte UUID, then the data.
    #[arg(long, value_name = "FILE", help_heading = METADATA, hide_short_help = true)]
    user_data_unregistered: Option<PathBuf>,
    /// Banding hints to copy to each frame.
    ///
    /// The file is one metadata_banding_hints() of AV2 § 5.17.8, padded to a byte. The encoder does not look for banding.
    #[arg(long, value_name = "FILE", help_heading = METADATA, hide_short_help = true)]
    banding_hints: Option<PathBuf>,

    /// Tile columns and rows, for more speed on many cores.
    ///
    /// Each number is a power of two up to 64, and a tile is at least one superblock. More tiles cost some compression. auto uses one tile. With presets 8 to 10 it uses two tiles from 259200 luma samples in a frame and four from 518400, but not for screen content or lossless.
    #[arg(long, value_name = "COLSxROWS", value_parser = parse_tiles, default_value = "auto", help_heading = TILES, hide_short_help = true)]
    tiles: TileLayout,
    /// Widths of the first tile columns, in superblocks.
    ///
    /// One more column takes the rest of the frame. Needs --tiles auto or 1x1.
    #[arg(long, value_name = "W1,W2,..", value_delimiter = ',', help_heading = TILES, hide_short_help = true)]
    tile_widths: Vec<u32>,
    /// Heights of the first tile rows, in superblocks.
    ///
    /// One more row takes the rest of the frame. Needs --tiles auto or 1x1.
    #[arg(long, value_name = "H1,H2,..", value_delimiter = ',', help_heading = TILES, hide_short_help = true)]
    tile_heights: Vec<u32>,
    /// Tile groups in a frame, at most one for each tile.
    #[arg(long, value_name = "N", default_value = "1", help_heading = TILES, hide_short_help = true)]
    tile_groups: NonZeroU32,
    /// Stop the loop filters at the tile edges.
    #[arg(long, help_heading = TILES, hide_short_help = true)]
    disable_loopfilters_across_tiles: bool,

    /// AV2 profile [default: the lowest that allows the input].
    ///
    /// 0, 1 and 2 allow 4:0:0 and 4:2:0. 3 adds 4:2:2, 4 adds 4:4:4, and 31 allows each format.
    #[arg(long, value_name = "N", value_parser = value_parser!(u8).range(0..=31), help_heading = FORMAT, hide_short_help = true)]
    profile: Option<u8>,
    /// AV2 level: max, auto, or a level from 2.0 to 8.3.
    ///
    /// max has no limits. auto is the lowest level that fits. The encoder refuses a stream above the picture size, tile, display rate, header rate, reference frame or target bitrate limit of the level. It does not check the other limits of Annex A.4: compressed frame size, symbol count, buffer model, CRF bitrate and, without --decoder-model, decode rate.
    #[arg(long, value_parser = parse_level_arg, default_value = "max", help_heading = FORMAT, hide_short_help = true)]
    level: LevelArg,
    /// AV2 tier.
    #[arg(long, value_enum, default_value_t = TierArg::Main, help_heading = FORMAT, hide_short_help = true)]
    tier: TierArg,
    /// Write the decoder model, with a removal time for each frame (Annex E).
    ///
    /// Needs a --level other than max, a --keyint of at most 511, and --rc cbr or --max-bitrate with an initial buffer of 1 to 1000 ms. This also turns on --timing-info.
    #[arg(long, conflicts_with = "still", help_heading = FORMAT, hide_short_help = true)]
    decoder_model: bool,
    /// Write the shared frame header data one time for each key frame.
    ///
    /// Each frame header refers to one multi-frame header OBU.
    #[arg(long, help_heading = FORMAT, hide_short_help = true)]
    multi_frame_header: bool,
    /// Quality layers in each frame; the second layer refines the first.
    #[arg(long, value_name = "1-2", default_value_t = 1, value_parser = value_parser!(u8).range(1..=2), help_heading = FORMAT, hide_short_help = true)]
    embedded_layers: u8,
    /// Extended layer ID of the stream (obu_xlayer_id).
    #[arg(long, value_name = "0-30", default_value_t = 0, value_parser = value_parser!(u8).range(0..=30), help_heading = FORMAT, hide_short_help = true)]
    extended_layer: u8,
    /// Write an atlas segment with one picture at each key frame.
    #[arg(long, help_heading = FORMAT, hide_short_help = true)]
    atlas: bool,
}

#[derive(Clone, Copy, Debug)]
struct LevelArg(Option<LevelIdx>);
fn parse_level_arg(value: &str) -> Result<LevelArg, String> {
    parse_level(value).map(LevelArg)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum FilmGrainBlockSizeArg {
    #[value(name = "16")]
    Size16,
    #[value(name = "32")]
    Size32,
}

macro_rules! val_enum {
    (@one $name:ident { $($(#[$doc:meta])* $var:ident),* }) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
        enum $name { $($(#[$doc])* $var),* }
    };
    (@one $name:ident => $to:ident { $($(#[$doc:meta])* $var:ident),* }) => {
        val_enum!(@one $name { $($(#[$doc])* $var),* });
        impl From<$name> for $to {
            fn from(v: $name) -> Self {
                match v { $($name::$var => Self::$var),* }
            }
        }
    };
    ($($name:ident $(=> $to:ident)? { $($(#[$doc:meta])* $var:ident),* $(,)? }),* $(,)?) => {
        $(val_enum!(@one $name $(=> $to)? { $($(#[$doc])* $var),* });)*
    };
}
val_enum!(
    ColorRangeArg { Limited, Full },
    ChromaPositionArg => ChromaSamplePosition { Left, Center, TopLeft, Top, BottomLeft, Bottom },
    RcMode {
        /// Hold the average over the stream; for files.
        Vbr,
        /// Hold a steady rate within a decoder buffer; for live streams.
        Cbr,
    },
    FrameHashArg => FrameHash {
        /// One hash for the Y, U and V samples together.
        Frame,
        /// One hash for each plane.
        PerPlane,
    },
    OutputFormat {
        /// IVF file.
        Ivf,
        /// Length-delimited OBUs of AV2 Annex B, without a container.
        Annexb,
    },
    TierArg {
        /// Main if the stream fits it, else high.
        Auto,
        /// The bitrate limits for most uses.
        Main,
        /// Higher bitrate limits, from level 4.0.
        High,
    },
    TuneArg => Tune {
        /// The errors that a viewer sees, with the weights of XPSNR.
        Xpsnr,
        /// The same weight for each error, for PSNR tests (xpsnr_aq=0).
        Psnr,
    },
    ContentArg => ContentClass {
        /// Look at the input at each key frame and each scene cut.
        Auto,
        /// Text, user interfaces and other drawn pictures.
        Screen,
        /// Camera content and animation.
        Natural,
    },
);

macro_rules! build_req {
    ($a:ident; copy: [$($cp:ident),*]; clone: [$($cl:ident),*]; $($k:ident : $v:expr),* $(,)?) => {
        CliEncodeRequest { $($cp: $a.$cp,)* $($cl: $a.$cl.clone(),)* $($k: $v,)* }
    };
}

/// Gives `meter` the numbers of each pass and packet.
fn event_observer(meter: &Meter, args: &EncodeArgs) -> impl FnMut(EncodeEvent<'_>) {
    let (name, two_pass) = (args.input.display().to_string(), args.two_pass);
    let (shared, mut coded, mut quantizers) = (meter.shared(), 0.0, 0.0);
    let (mut measured, mut noise) = (0.0, 0.0);
    move |event| match event {
        EncodeEvent::Pass {
            analysis,
            config,
            frames,
            progress,
        } => {
            let rate = f64::from(config.frame_rate.0) / f64::from(config.frame_rate.1);
            let mut status = Status::new(match (two_pass, analysis) {
                (false, _) => "encode",
                (true, true) => "pass 1/2",
                (true, false) => "pass 2/2",
            });
            status.coded = Some((progress, f64::from(config.embedded_layers.max(1))));
            status.total = frames;
            status.rate = Some(rate);
            let mut state = shared.lock();
            state.begin(status);
            if analysis || !two_pass {
                state.notes.push(format!(
                    "{name}: {}x{} {} {}-bit {rate:.2} fps, {}, preset {}, {} threads",
                    config.width,
                    config.height,
                    config.chroma.as_str(),
                    config.bit_depth.bits(),
                    config.rate_control,
                    config.preset.get(),
                    config.threads.resolve(),
                ));
            }
        }
        EncodeEvent::Packet(packet) => {
            for frame in &packet.stats {
                coded += 1.0;
                quantizers += f64::from(frame.qp);
                if !frame.xpsnr_y.is_nan() {
                    measured += 1.0;
                    noise += 10f64.powf(-frame.xpsnr_y / 20.0);
                }
            }
            let status = &mut shared.lock().status;
            status.frames += 1;
            status.bytes += packet.data.len() as u64;
            status.quality = Some((quantizers / coded, -20.0 * (noise / measured).log10()));
        }
    }
}

fn request(args: &EncodeArgs) -> CliEncodeRequest {
    build_req!(args;
        copy: [
            qp, lossless, crf, max_bitrate, bitrate, buffer, initial_buffer, two_pass, preset,
            low_delay, bru, fast_decode, multi_frame_header, still, decoder_model, embedded_layers,
            extended_layer, atlas, threads, tile_groups, disable_loopfilters_across_tiles, limit,
            resize_denominator, bridge_frames, crop, profile, film_grain, denoise_noise_level,
            film_grain_overlap, film_grain_update, cbr_padding, color_primaries,
            transfer_characteristics, matrix_coefficients, sar, timing_info, mastering_display,
            content_light, timecode, temporal_point_info, scan_type_info, keyint, min_keyint, stats
        ];
        clone: [
            input, output, preset_set, tiles, tile_widths, tile_heights, resize_schedule, icc,
            itut_t35, user_data_unregistered, banding_hints, sequence_change
        ];
        ivf: args.output_format == OutputFormat::Ivf,
        scene_cut: !args.no_scene_cut,
        content_class: args.content.into(),
        cbr: args.rc == Some(RcMode::Cbr),
        tune: args.tune.into(),
        level: args.level.0,
        tier: match args.tier { TierArg::Auto => None, TierArg::Main => Some(Tier::Main), TierArg::High => Some(Tier::High) },
        film_grain_block_size: args.film_grain_block_size.map(|s| if s == FilmGrainBlockSizeArg::Size16 { FilmGrainBlockSize::Size16 } else { FilmGrainBlockSize::Size32 }),
        full_range: args.color_range.map(|r| r == ColorRangeArg::Full),
        chroma_sample_position: args.chroma_sample_position.map(Into::into),
        frame_hash: args.frame_hash.map(Into::into),
    )
}

pub(crate) fn run(command: &EncodeCommand) -> Result<ExitCode> {
    if let Some(EncodeList::Presets(args)) = &command.list {
        ensure!(command.encode.is_none(), "presets takes no encode options");
        return presets::run(args);
    }
    let args = command.encode.as_ref().context("no input file")?;
    let req = request(args);
    let csv_on_screen = args.stats && io::stdout().is_terminal();
    let meter = Meter::start(args.progress, csv_on_screen, "encode")?;
    let result = match &meter {
        Some(meter) => cli_driver::run(&req, &mut event_observer(meter, args)),
        None => cli_driver::run(&req, &mut |_| ()),
    };
    if let Some(meter) = meter {
        meter.finish(result.is_ok());
    }
    result.map_err(anyhow::Error::msg)?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn two_pass_rejects_input_changes_before_publishing() -> Result<()> {
        use clap::Parser as _;
        use std::{
            fs,
            io::{Seek as _, Write as _},
        };

        let flags =
            "splot encode in.y4m -o out.ivf --bitrate 200 --two-pass --preset 10 --threads 1";
        let cli = crate::Cli::try_parse_from(flags.split_ascii_whitespace())?;
        let crate::Command::Encode(command) = cli.command else {
            anyhow::bail!("expected encode")
        };
        let mut req = request(command.encode.as_ref().context("missing encode options")?);
        let name = format!("splot-two-pass-{}", std::process::id());
        req.input = std::env::temp_dir().join(name).with_extension("y4m");
        req.output = req.input.with_extension("ivf");
        let mut input = fs::File::create_new(&req.input)?;
        fs::File::create_new(&req.output)?.write_all(b"keep")?;
        let header = b"YUV4MPEG2 W96 H64 F30:1 Ip C420jpeg\n";
        let samples = [100; 96 * 64 * 3 / 2];
        for (count, expected) in [
            (3, "header changed"),
            (2, "different frame counts"),
            (4, "different frame counts"),
        ] {
            let analysis = count == 3;
            input.rewind()?;
            input.write_all(header)?;
            for _ in 0..3 {
                input.write_all(b"FRAME\n")?;
                input.write_all(&samples)?;
            }
            let mut changed = None;
            let res = cli_driver::run(&req, &mut |event| {
                if matches!(event, EncodeEvent::Pass { analysis: pass, .. } if pass == analysis) {
                    changed = Some(if analysis {
                        input.rewind().and_then(|()| {
                            input.write_all(b"YUV4MPEG2 W96 H64 F60:1 Ip C420jpeg\n")
                        })
                    } else if count == 4 {
                        input
                            .write_all(b"FRAME\n")
                            .and_then(|()| input.write_all(&samples))
                    } else {
                        input.set_len((header.len() + 2 * (6 + samples.len())) as u64)
                    });
                }
            });
            changed.context("missing pass")??;
            ensure!(
                matches!(&res, Err(msg) if msg.contains(expected)),
                "{res:?}"
            );
            assert_eq!(fs::read(&req.output)?, b"keep");
        }
        req.sequence_change.push((1, 64, 64));
        let err = cli_driver::run(&req, &mut |_| ());
        assert!(matches!(err, Err(msg) if msg.contains("--sequence-change")));
        fs::remove_file(req.input)?;
        fs::remove_file(req.output)?;
        Ok(())
    }
}
