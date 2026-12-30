// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `splot encode` — encode a Y4M file to an AV2 IVF or Annex B stream.

use std::io::{self, IsTerminal as _};
use std::num::NonZeroU32;
use std::process::ExitCode;

use anyhow::{Context as _, Result, ensure};
use clap::{ArgGroup, Args, Error, Subcommand};
use splot_encode::cli_driver::{
    self, CliEncodeRequest, EncodeEvent, parse_content_light, parse_crop, parse_level,
    parse_mastering_display, parse_preset_set, parse_sar, parse_sequence_change, parse_tiles,
};
use splot_encode::rate_control::{MAX_BITRATE_KBPS, MAX_BUFFER_MS};
use splot_encode::{
    ChromaSamplePosition, Config, ContentClass, Crf, FilmGrainBlockSize, FrameHash, Preset,
    ThreadCount, Tier, TileLayout, Tune,
};

use super::arg_spec::{Kind, Spec, arg_spec, impl_spec_args};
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
#[derive(Args)]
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
#[derive(Subcommand)]
enum EncodeList {
    /// List the fields of a preset, for --preset-set.
    Presets(presets::PresetsArgs),
}

struct EncodeArgs {
    req: CliEncodeRequest,
    progress: ProgressMode,
}

const ENCODE_SPECS: &[Spec] = &[
    arg_spec!("input", "Y4M video to encode, or - for standard input", value_name: Some("INPUT"), required: true, kind: Kind::PositionalPath),
    arg_spec!("output", "Output file, or - for standard output", short: Some('o'), value_name: Some("FILE"), heading: Some(FILES), required: true, kind: Kind::Path),
    arg_spec!("output-format", "Container of the output", value_name: Some("FORMAT"), heading: Some(FILES), hide_short: true, default: Some("ivf"), kind: Kind::Values(&[("ivf", "IVF file"), ("annexb", "Length-delimited OBUs of AV2 Annex B, without a container")])),
    arg_spec!("limit", "Encode only the first FRAMES frames", value_name: Some("FRAMES"), heading: Some(FILES), kind: Kind::NonZeroU64),
    arg_spec!("still", "Encode only the first frame, as a still picture", heading: Some(FILES), hide_short: true),
    arg_spec!("stats", "Print bits and quality of each frame as CSV to standard output", heading: Some(FILES), long_help: Some("Print bits and quality of each frame as CSV to standard output.\n\nThe columns are frame, pts, qp, bits, psnr_y, psnr_u, psnr_v, xpsnr_y, xpsnr_u and xpsnr_v.")),
    arg_spec!("progress", "Live status line on standard error", value_name: Some("WHEN"), heading: Some(FILES), hide_short: true, default: Some("auto"), long_help: Some("Live status line on standard error.\n\nauto shows it on a terminal, unless --stats prints there too. on shows it always, in a file or a pipe as one line every 10 seconds. off hides it."), kind: Kind::Values(ProgressMode::VALUES)),
    arg_spec!("crf", "Constant quality; higher makes a smaller file [default: 20]", value_name: Some("1-63"), heading: Some(RATE), long_help: Some("Constant quality; higher makes a smaller file [default: 20].\n\nThis is the default mode. Frames that other frames copy from get a finer quantizer."), kind: Kind::Range(1, Crf::MAX as i64)),
    arg_spec!("max-bitrate", "Bitrate limit for constant quality, in kbit/s", value_name: Some("KBPS"), heading: Some(RATE), long_help: Some("Bitrate limit for constant quality, in kbit/s.\n\nUse it with --crf, or alone for the default CRF. A frame that does not fit the decoder buffer (--buffer) is coded again with a coarser quantizer."), conflicts: &["bitrate", "qp", "lossless"], kind: Kind::Range(1, MAX_BITRATE_KBPS as i64)),
    arg_spec!("bitrate", "Target bitrate, in kbit/s; the quality varies", value_name: Some("KBPS"), heading: Some(RATE), kind: Kind::Range(1, MAX_BITRATE_KBPS as i64)),
    arg_spec!("rc", "How to hold --bitrate [default: vbr]", value_name: Some("MODE"), heading: Some(RATE), requires: Some("bitrate"), conflicts: &["crf", "max-bitrate", "qp", "lossless"], kind: Kind::Values(&[("vbr", "Hold the average over the stream; for files"), ("cbr", "Hold a steady rate within a decoder buffer; for live streams")])),
    arg_spec!("two-pass", "Read the input twice to give each frame its share of --bitrate", heading: Some(RATE), hide_short: true, requires: Some("bitrate"), conflicts: &["crf", "max-bitrate", "qp", "lossless"], long_help: Some("Read the input twice to give each frame its share of --bitrate.\n\nAnalyze at half size. Use VBR and a stable, seekable Y4M file.")),
    arg_spec!("buffer", "Decoder buffer, in milliseconds [default: 1000]", value_name: Some("MS"), heading: Some(RATE), hide_short: true, requires: Some("buffered"), long_help: Some("Decoder buffer, in milliseconds [default: 1000].\n\nOnly for --rc cbr and --max-bitrate."), kind: Kind::Range(1, MAX_BUFFER_MS as i64)),
    arg_spec!("initial-buffer", "Buffer level at the start, in milliseconds [default: half]", value_name: Some("MS"), heading: Some(RATE), hide_short: true, requires: Some("buffered"), kind: Kind::Range(0, u32::MAX as i64)),
    arg_spec!("cbr-padding", "Fill the bits that --rc cbr does not use with padding", heading: Some(RATE), hide_short: true, long_help: Some("Fill the bits that --rc cbr does not use with padding.\n\nPadding goes only where the decoder buffer would overflow.")),
    arg_spec!("qp", "Fixed quantizer for every frame; the limit is 255 for 8-bit input", value_name: Some("1-303"), heading: Some(RATE), long_help: Some("Fixed quantizer for every frame; the limit is 255 for 8-bit input.\n\nThis is base_q_idx of AV2; frames with trellis-coded quantization code up to 2 steps more, or 4 with 10 bits. The quality changes with the content; --crf is better for normal use."), kind: Kind::Range(1, 303)),
    arg_spec!("lossless", "The decoded video is equal to the input", heading: Some(RATE), conflicts: &["tune", "film-grain", "resize-denominator", "resize-schedule"], long_help: Some("The decoded video is equal to the input.\n\nNot with --tune, film grain, noise removal, --resize-denominator or --resize-schedule.")),
    arg_spec!("preset", "Speed: 0 is the slowest and best, 10 is the fastest", value_name: Some("0-10"), heading: Some(SPEED), default: Some("5"), kind: Kind::Range(0, Preset::MAX as i64)),
    arg_spec!("threads", "Worker threads; auto uses each core", value_name: Some("N"), heading: Some(SPEED), default: Some("auto"), long_help: Some("Worker threads; auto uses each core.\n\nThe number of threads does not change the output."), kind: Kind::Check(|v| v.parse::<ThreadCount>().map(drop).map_err(|e| e.to_string()))),
    arg_spec!("tune", "Quality metric to tune for", value_name: Some("METRIC"), heading: Some(SPEED), default: Some("xpsnr"), kind: Kind::Values(&[("xpsnr", "The errors that a viewer sees, with the weights of XPSNR"), ("psnr", "The same weight for each error, for PSNR tests (xpsnr_aq=0)")])),
    arg_spec!("content", "Type of the content; it selects the values of the preset", value_name: Some("TYPE"), heading: Some(SPEED), hide_short: true, default: Some("auto"), kind: Kind::Values(&[("auto", "Look at the input at each key frame and each scene cut"), ("screen", "Text, user interfaces and other drawn pictures"), ("natural", "Camera content and animation")])),
    arg_spec!("fast-decode", "Make a stream that decodes faster, at a cost in size", heading: Some(SPEED), hide_short: true, long_help: Some("Make a stream that decodes faster, at a cost in size.\n\nUses 64x64 superblocks, no Wiener-NS or GDF filter, and at most two CDEF strengths.")),
    arg_spec!("preset-set", "Change one field of the preset; repeat for more fields", value_name: Some("FIELD=VALUE"), heading: Some(SPEED), hide_short: true, long_help: Some("Change one field of the preset; repeat for more fields.\n\nsplot encode presets lists each field with its value and its meaning. The value applies to screen content too."), kind: Kind::ManyCheck(|v| parse_preset_set(v).map(drop))),
    arg_spec!("low-delay", "Low delay for live video: one packet for each frame, in display order", heading: Some(KEYS), long_help: Some("Low delay for live video: one packet for each frame, in display order.\n\nSets the preset fields mini_gop_size, bitrate_mini_gop_size and lookahead_frames to 1. This costs compression.")),
    arg_spec!("bru", "Update a reference frame in place; skip areas that do not change", heading: Some(KEYS), hide_short: true, requires: Some("low-delay"), long_help: Some("Update a reference frame in place; skip areas that do not change.\n\nThis is the backward reference update (BRU) of AV2. Needs --low-delay.")),
    arg_spec!("keyint", "Most frames from one key frame to the next", value_name: Some("FRAMES"), heading: Some(KEYS), default: Some("120"), long_help: Some("Most frames from one key frame to the next.\n\nA player can start at a key frame. A scene cut can start a key frame earlier."), kind: Kind::Range(1, u32::MAX as i64)),
    arg_spec!("min-keyint", "Fewest frames before a key frame at a scene cut [default: 16]", value_name: Some("FRAMES"), heading: Some(KEYS), hide_short: true, conflicts: &["no-scene-cut", "still"], long_help: Some("Fewest frames before a key frame at a scene cut [default: 16].\n\nThe count starts at the last key frame. At most --keyint. The default is 1 with temporal layers, and where --content auto finds other content. A scene that starts earlier gets no key frame, so a player cannot start there."), kind: Kind::Range(1, u32::MAX as i64)),
    arg_spec!("no-scene-cut", "Start no key frame at a scene cut, only every --keyint frames", heading: Some(KEYS), hide_short: true),
    arg_spec!("resize-denominator", "Scale each side to 8/N of the input, for N from 9 to 16 (half)", value_name: Some("9-16"), heading: Some(SIZE), hide_short: true, long_help: Some("Scale each side to 8/N of the input, for N from 9 to 16 (half).\n\nThe stream decodes to the smaller size. --stats compares with the resized input."), kind: Kind::Range(9, 16)),
    arg_spec!("resize-schedule", "Encode each frame at its own size: 8/D of each side, from a list of D", value_name: Some("D1,D2,.."), heading: Some(SIZE), hide_short: true, conflicts: &["resize-denominator", "crop", "still", "tile-widths", "tile-heights"], long_help: Some("Encode each frame at its own size: 8/D of each side, from a list of D.\n\nThe list repeats. D is 8 (full size) to 16, or to 32 with --bridge-frames. Not with --crop or tile sizes."), kind: Kind::CommaRange(0, 255)),
    arg_spec!("bridge-frames", "Go to a much smaller size of --resize-schedule in steps of at most 2x", heading: Some(SIZE), hide_short: true, requires: Some("resize-schedule"), long_help: Some("Go to a much smaller size of --resize-schedule in steps of at most 2x.\n\nEach step is a bridge frame, which has no picture of its own. This permits D up to 32.")),
    arg_spec!("crop", "Samples to cut off the left, right, top and bottom", value_name: Some("L,R,T,B"), heading: Some(SIZE), hide_short: true, long_help: Some("Samples to cut off the left, right, top and bottom.\n\nThe cut applies after --resize-denominator, when the stream is decoded. L and T must be even for 4:2:0, and L for 4:2:2. --stats measures the full frame."), kind: Kind::Check(|v| parse_crop(v).map(drop))),
    arg_spec!("sequence-change", "Change the frame size at input frame FRAME; repeat for more changes", value_name: Some("FRAME:WxH"), heading: Some(SIZE), hide_short: true, conflicts: &["still", "two-pass"], long_help: Some("Change the frame size at input frame FRAME; repeat for more changes.\n\nStarts a new coded video sequence and scales the input to WxH. FRAME counts from 0, is at least 1, and must increase. A new size needs --output-format annexb."), kind: Kind::ManyCheck(|v| parse_sequence_change(v).map(drop))),
    arg_spec!("film-grain", "Measure the grain of the input, and add it again when the video plays", heading: Some(GRAIN), long_help: Some("Measure the grain of the input, and add it again when the video plays.\n\nThe encoder does not remove the grain first; --denoise-noise-level does. The PSNR of --stats does not include the added grain.")),
    arg_spec!("denoise-noise-level", "Remove noise first, and add it again as film grain; 0 is off", value_name: Some("0-50"), heading: Some(GRAIN), hide_short: true, long_help: Some("Remove noise first, and add it again as film grain; 0 is off.\n\nA higher value removes more noise. Film grain is then on without --film-grain."), kind: Kind::Range(0, Config::MAX_DENOISE_NOISE_LEVEL as i64)),
    arg_spec!("film-grain-block-size", "Side of the grain blocks, in luma samples [default: 16]", value_name: Some("SIZE"), heading: Some(GRAIN), hide_short: true, requires: Some("film_grain_mode"), kind: Kind::Values(&[("16", ""), ("32", "")])),
    arg_spec!("film-grain-overlap", "Blend the edges of the grain blocks", heading: Some(GRAIN), hide_short: true, requires: Some("film_grain_mode")),
    arg_spec!("film-grain-update", "Update the grain model at each frame, not only at key frames", heading: Some(GRAIN), hide_short: true, requires: Some("film_grain_mode"), conflicts: &["still"]),
    arg_spec!("color-primaries", "Color primaries (H.273): 1 is BT.709, 9 is BT.2020", value_name: Some("N"), heading: Some(COLOR), hide_short: true, kind: Kind::Range(0, 255)),
    arg_spec!("transfer-characteristics", "Transfer function (H.273): 1 is BT.709, 16 is PQ, 18 is HLG", value_name: Some("N"), heading: Some(COLOR), hide_short: true, kind: Kind::Range(0, 255)),
    arg_spec!("matrix-coefficients", "Matrix coefficients (H.273): 1 is BT.709, 9 is BT.2020", value_name: Some("N"), heading: Some(COLOR), hide_short: true, kind: Kind::Range(0, 255)),
    arg_spec!("color-range", "Range of the samples [default: from the Y4M header, else limited]", value_name: Some("RANGE"), heading: Some(COLOR), hide_short: true, kind: Kind::Values(&[("limited", ""), ("full", "")])),
    arg_spec!("chroma-sample-position", "Position of the chroma samples", value_name: Some("POSITION"), heading: Some(COLOR), hide_short: true, long_help: Some("Position of the chroma samples.\n\nThe default is left for a C420mpeg2 input and top-left for C420paldv. For other input the stream declares no position."), kind: Kind::Values(&[("left", ""), ("center", ""), ("top-left", ""), ("top", ""), ("bottom-left", ""), ("bottom", "")])),
    arg_spec!("sar", "Sample aspect ratio [default: from the Y4M header]", value_name: Some("W:H"), heading: Some(COLOR), hide_short: true, kind: Kind::Check(|v| parse_sar(v).map(drop))),
    arg_spec!("mastering-display", "HDR10 mastering display (SMPTE ST 2086)", value_name: Some("G(x,y)B(x,y)R(x,y)WP(x,y)L(max,min)"), heading: Some(COLOR), hide_short: true, long_help: Some("HDR10 mastering display (SMPTE ST 2086).\n\nx and y are in units of 0.00002, and the luminance is in units of 0.0001 cd/m2."), kind: Kind::Check(|v| parse_mastering_display(v).map(drop))),
    arg_spec!("content-light", "HDR10 light level, MaxCLL and MaxFALL, in cd/m2", value_name: Some("CLL,FALL"), heading: Some(COLOR), hide_short: true, kind: Kind::Check(|v| parse_content_light(v).map(drop))),
    arg_spec!("timing-info", "Write the frame rate to the stream", heading: Some(METADATA), hide_short: true),
    arg_spec!("timecode", "Write a timecode with each frame, which starts at 00:00:00", heading: Some(METADATA), hide_short: true),
    arg_spec!("temporal-point-info", "Write the presentation time of each frame", heading: Some(METADATA), hide_short: true, long_help: Some("Write the presentation time of each frame.\n\nThe time is in frames since the last key frame. This also turns on --timing-info.")),
    arg_spec!("scan-type-info", "Mark each frame as progressive", heading: Some(METADATA), hide_short: true),
    arg_spec!("frame-hash", "Write an MD5 hash of each frame, which splot decode --verify checks", value_name: Some("SCOPE"), heading: Some(METADATA), hide_short: true, long_help: Some("Write an MD5 hash of each frame, which splot decode --verify checks.\n\nThe hash is of the samples before film grain."), kind: Kind::Values(&[("frame", "One hash for the Y, U and V samples together"), ("per-plane", "One hash for each plane")])),
    arg_spec!("icc", "ICC profile to copy to each key frame", value_name: Some("FILE"), heading: Some(METADATA), hide_short: true, kind: Kind::Path),
    arg_spec!("itut-t35", "ITU-T T.35 data to copy to each key frame", value_name: Some("FILE"), heading: Some(METADATA), hide_short: true, long_help: Some("ITU-T T.35 data to copy to each key frame.\n\nThe file starts with the country code. After country code 0xFF, the next byte is the extension byte. Then comes the payload, with the terminal provider code first."), kind: Kind::Path),
    arg_spec!("user-data-unregistered", "Private data to copy to each key frame: a 16-byte UUID, then the data", value_name: Some("FILE"), heading: Some(METADATA), hide_short: true, kind: Kind::Path),
    arg_spec!("banding-hints", "Banding hints to copy to each frame", value_name: Some("FILE"), heading: Some(METADATA), hide_short: true, long_help: Some("Banding hints to copy to each frame.\n\nThe file is one metadata_banding_hints() of AV2 § 5.17.8, padded to a byte. The encoder does not look for banding."), kind: Kind::Path),
    arg_spec!("tiles", "Tile columns and rows, for more speed on many cores", value_name: Some("COLSxROWS"), heading: Some(TILES), hide_short: true, default: Some("auto"), long_help: Some("Tile columns and rows, for more speed on many cores.\n\nEach number is a power of two up to 64, and a tile is at least one superblock. More tiles cost some compression. auto uses one tile. With presets 8 to 10 it uses two tiles from 259200 luma samples in a frame and four from 518400, but not for screen content or lossless."), kind: Kind::Check(|v| parse_tiles(v).map(drop))),
    arg_spec!("tile-widths", "Widths of the first tile columns, in superblocks", value_name: Some("W1,W2,.."), heading: Some(TILES), hide_short: true, long_help: Some("Widths of the first tile columns, in superblocks.\n\nOne more column takes the rest of the frame. Needs --tiles auto or 1x1."), kind: Kind::CommaRange(0, u32::MAX as i64)),
    arg_spec!("tile-heights", "Heights of the first tile rows, in superblocks", value_name: Some("H1,H2,.."), heading: Some(TILES), hide_short: true, long_help: Some("Heights of the first tile rows, in superblocks.\n\nOne more row takes the rest of the frame. Needs --tiles auto or 1x1."), kind: Kind::CommaRange(0, u32::MAX as i64)),
    arg_spec!("tile-groups", "Tile groups in a frame, at most one for each tile", value_name: Some("N"), heading: Some(TILES), hide_short: true, default: Some("1"), kind: Kind::Range(1, u32::MAX as i64)),
    arg_spec!("disable-loopfilters-across-tiles", "Stop the loop filters at the tile edges", heading: Some(TILES), hide_short: true),
    arg_spec!("profile", "AV2 profile [default: the lowest that allows the input]", value_name: Some("N"), heading: Some(FORMAT), hide_short: true, long_help: Some("AV2 profile [default: the lowest that allows the input].\n\n0, 1 and 2 allow 4:0:0 and 4:2:0. 3 adds 4:2:2, 4 adds 4:4:4, and 31 allows each format."), kind: Kind::Range(0, 31)),
    arg_spec!("level", "AV2 level: max, auto, or a level from 2.0 to 8.3", value_name: Some("LEVEL"), heading: Some(FORMAT), hide_short: true, default: Some("max"), long_help: Some("AV2 level: max, auto, or a level from 2.0 to 8.3.\n\nmax has no limits. auto is the lowest level that fits. The encoder refuses a stream above the picture size, tile, display rate, header rate, reference frame or target bitrate limit of the level. It does not check the other limits of Annex A.4: compressed frame size, symbol count, buffer model, CRF bitrate and, without --decoder-model, decode rate."), kind: Kind::Check(|v| parse_level(v).map(drop))),
    arg_spec!("tier", "AV2 tier", value_name: Some("TIER"), heading: Some(FORMAT), hide_short: true, default: Some("main"), kind: Kind::Values(&[("auto", "Main if the stream fits it, else high"), ("main", "The bitrate limits for most uses"), ("high", "Higher bitrate limits, from level 4.0")])),
    arg_spec!("decoder-model", "Write the decoder model, with a removal time for each frame (Annex E)", heading: Some(FORMAT), hide_short: true, conflicts: &["still"], long_help: Some("Write the decoder model, with a removal time for each frame (Annex E).\n\nNeeds a --level other than max, a --keyint of at most 511, and --rc cbr or --max-bitrate with an initial buffer of 1 to 1000 ms. This also turns on --timing-info.")),
    arg_spec!("multi-frame-header", "Write the shared frame header data one time for each key frame", heading: Some(FORMAT), hide_short: true, long_help: Some("Write the shared frame header data one time for each key frame.\n\nEach frame header refers to one multi-frame header OBU.")),
    arg_spec!("embedded-layers", "Quality layers in each frame; the second layer refines the first", value_name: Some("1-2"), heading: Some(FORMAT), hide_short: true, default: Some("1"), kind: Kind::Range(1, 2)),
    arg_spec!("extended-layer", "Extended layer ID of the stream (obu_xlayer_id)", value_name: Some("0-30"), heading: Some(FORMAT), hide_short: true, default: Some("0"), kind: Kind::Range(0, 30)),
    arg_spec!("atlas", "Write an atlas segment with one picture at each key frame", heading: Some(FORMAT), hide_short: true),
];

impl_spec_args!(
    EncodeArgs,
    ENCODE_SPECS,
    |cmd| cmd
        .after_help(GUIDE)
        .group(ArgGroup::new("EncodeArgs").multiple(true).args(ENCODE_SPECS.iter().map(|s| s.id)))
        .group(ArgGroup::new("mode").args(["crf", "bitrate", "qp", "lossless"]))
        .group(ArgGroup::new("buffered").multiple(true).args(["rc", "max-bitrate"]))
        .group(ArgGroup::new("film_grain_mode").multiple(true).args(["film-grain", "denoise-noise-level"])),
    |m| {
        let input = m.path("input").ok_or_else(|| Error::new(clap::error::ErrorKind::MissingRequiredArgument))?;
        let output = m.path("output").ok_or_else(|| Error::raw(
            clap::error::ErrorKind::MissingRequiredArgument,
            "the following required arguments were not provided:\n  --output <FILE>",
        ))?;
        Ok(Self {
            req: CliEncodeRequest {
                input, output,
                ivf: m.str("output-format") != Some("annexb"),
                limit: m.opt("limit"), still: m.flag("still"), stats: m.flag("stats"),
                crf: m.opt("crf"), max_bitrate: m.opt("max-bitrate"), bitrate: m.opt("bitrate"),
                cbr: m.str("rc") == Some("cbr"), two_pass: m.flag("two-pass"),
                buffer: m.opt("buffer"), initial_buffer: m.opt("initial-buffer"), cbr_padding: m.flag("cbr-padding"),
                qp: m.opt("qp"), lossless: m.flag("lossless"),
                preset: m.opt("preset").unwrap_or(Preset::default().get()),
                threads: m.opt("threads").unwrap_or(ThreadCount::Auto),
                tune: if m.str("tune") == Some("psnr") { Tune::Psnr } else { Tune::Xpsnr },
                content_class: match m.str("content") { Some("screen") => ContentClass::Screen, Some("natural") => ContentClass::Natural, _ => ContentClass::Auto },
                fast_decode: m.flag("fast-decode"),
                preset_set: m.many("preset-set", |s| parse_preset_set(s).ok()),
                low_delay: m.flag("low-delay"), bru: m.flag("bru"),
                keyint: m.opt("keyint").unwrap_or(Config::DEFAULT_KEYINT),
                min_keyint: m.opt("min-keyint"), scene_cut: !m.flag("no-scene-cut"),
                resize_denominator: m.opt("resize-denominator"),
                resize_schedule: m.many("resize-schedule", |s| s.parse().ok()),
                bridge_frames: m.flag("bridge-frames"),
                crop: m.parsed("crop", parse_crop),
                sequence_change: m.many("sequence-change", |s| parse_sequence_change(s).ok()),
                film_grain: m.flag("film-grain"), denoise_noise_level: m.opt("denoise-noise-level"),
                film_grain_block_size: m.str("film-grain-block-size").map(|s| if s == "32" { FilmGrainBlockSize::Size32 } else { FilmGrainBlockSize::Size16 }),
                film_grain_overlap: m.flag("film-grain-overlap"), film_grain_update: m.flag("film-grain-update"),
                color_primaries: m.opt("color-primaries"), transfer_characteristics: m.opt("transfer-characteristics"),
                matrix_coefficients: m.opt("matrix-coefficients"), full_range: m.str("color-range").map(|s| s == "full"),
                chroma_sample_position: m.str("chroma-sample-position").and_then(|s| match s {
                    "left" => Some(ChromaSamplePosition::Left), "center" => Some(ChromaSamplePosition::Center),
                    "top-left" => Some(ChromaSamplePosition::TopLeft), "top" => Some(ChromaSamplePosition::Top),
                    "bottom-left" => Some(ChromaSamplePosition::BottomLeft), "bottom" => Some(ChromaSamplePosition::Bottom),
                    _ => None,
                }),
                sar: m.parsed("sar", parse_sar), mastering_display: m.parsed("mastering-display", parse_mastering_display),
                content_light: m.parsed("content-light", parse_content_light),
                timing_info: m.flag("timing-info"), timecode: m.flag("timecode"),
                temporal_point_info: m.flag("temporal-point-info"), scan_type_info: m.flag("scan-type-info"),
                frame_hash: m.str("frame-hash").map(|s| if s == "per-plane" { FrameHash::PerPlane } else { FrameHash::Frame }),
                icc: m.path("icc"), itut_t35: m.path("itut-t35"),
                user_data_unregistered: m.path("user-data-unregistered"), banding_hints: m.path("banding-hints"),
                tiles: m.parsed("tiles", parse_tiles).unwrap_or(TileLayout::Auto),
                tile_widths: m.many("tile-widths", |s| s.parse().ok()),
                tile_heights: m.many("tile-heights", |s| s.parse().ok()),
                tile_groups: m.opt("tile-groups").unwrap_or(NonZeroU32::MIN),
                disable_loopfilters_across_tiles: m.flag("disable-loopfilters-across-tiles"),
                profile: m.opt("profile"), level: m.parsed("level", parse_level).flatten(),
                tier: match m.str("tier") { Some("auto") => None, Some("high") => Some(Tier::High), _ => Some(Tier::Main) },
                decoder_model: m.flag("decoder-model"), multi_frame_header: m.flag("multi-frame-header"),
                embedded_layers: m.opt("embedded-layers").unwrap_or(1), extended_layer: m.opt("extended-layer").unwrap_or(0),
                atlas: m.flag("atlas"),
            },
            progress: ProgressMode::from_arg(m.str("progress")),
        })
    },
    group: "EncodeArgs"
);

/// Gives `meter` the numbers of each pass and packet.
fn event_observer(meter: &Meter, req: &CliEncodeRequest) -> impl FnMut(EncodeEvent<'_>) {
    let (name, two_pass) = (req.input.display().to_string(), req.two_pass);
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

pub(crate) fn run(command: &EncodeCommand) -> Result<ExitCode> {
    if let Some(EncodeList::Presets(args)) = &command.list {
        ensure!(command.encode.is_none(), "presets takes no encode options");
        return presets::run(args);
    }
    let args = command.encode.as_ref().context("no input file")?;
    let req = &args.req;
    let csv_on_screen = req.stats && io::stdout().is_terminal();
    let meter = Meter::start(args.progress, csv_on_screen, "encode")?;
    let result = match &meter {
        Some(meter) => cli_driver::run(req, &mut event_observer(meter, req)),
        None => cli_driver::run(req, &mut |_| ()),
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
        let mut req = command.encode.context("missing encode options")?.req;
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
