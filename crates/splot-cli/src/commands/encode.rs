// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `splot encode` — encode a Y4M file to an AV2 IVF or Annex B stream.

use std::io::{self, IsTerminal as _};
use std::num::{NonZeroU32, NonZeroU64};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::{Args, ValueEnum};
use splot_encode::cli_driver::{
    self, CliEncodeRequest, EncodeEvent, parse_content_light, parse_crop, parse_level,
    parse_mastering_display, parse_preset_set, parse_sar, parse_sequence_change, parse_tiles,
};
use splot_encode::{
    ChromaSamplePosition, Config, ContentClass, ContentLightLevel, CroppingWindow,
    FilmGrainBlockSize, FrameHash, LevelIdx, MasteringDisplay, Preset, ThreadCount, Tier,
    TileLayout, Tune,
};

use crate::progress::{Meter, ProgressMode, Status};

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
    /// Output container: `ivf`, or `annexb`, the raw length-delimited OBUs of AV2 Annex B without a container header.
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
    /// Overrides one field of the preset, as FIELD=VALUE; repeat for more fields. It wins over the screen-content switch. Flags take 0, 1, false or true; a per-frame-kind field (`intra_modes`, `tcq`, `tf_frames`, `tf_strength`) takes one value or four comma-separated values for key, base, mid and leaf frames; `mvd_tools` takes three comma-separated flags. An unknown FIELD lists the valid names.
    #[arg(long, value_name = "FIELD=VALUE", value_parser = parse_preset_set)]
    preset_set: Vec<(String, String)>,
    /// Low delay: one packet per input frame, in display order. Sets `mini_gop_size=1` and `bitrate_mini_gop_size=1` (IPPP, every frame shown) and `lookahead_frames=1` before `--preset-set`; off by default.
    #[arg(long)]
    low_delay: bool,
    /// Backward Reference Update (BRU): enable `enable_bru = 1` and update the backward reference in place with whole-frame inactive copies and active/support/inactive superblock coding; requires `--low-delay` (IPPP); off by default.
    #[arg(long)]
    bru: bool,
    /// The metric the encoder tunes for: `psnr` (default), `ssim` (superblock lambda and qindex follow the luma variance) or `vq` (trials keep the AC energy of the source); before `--preset-set`.
    #[arg(long, value_enum, default_value_t = TuneArg::Psnr)]
    tune: TuneArg,
    /// Fast decode: 64x64 superblocks, no Wiener-NS or GDF, and at most two CDEF strength sets, before `--preset-set`; off by default.
    #[arg(long)]
    fast_decode: bool,
    /// Write a multi-frame header OBU at each random access point. Each frame header refers to it. Off by default.
    #[arg(long)]
    multi_frame_header: bool,
    /// Single picture: codes the first input frame as a still picture (`single_picture_header_flag = 1`) and reads no other frame.
    #[arg(long)]
    still: bool,
    /// Decoder model: signals the Annex E decoder model with a removal time per decoded frame. Needs `--level` other than `max`, `--timing-info`, and `--rc cbr` or `--max-bitrate` with an initial buffer of 1 to 1000 ms.
    #[arg(long)]
    decoder_model: bool,
    /// Embedded quality layers per temporal unit: `1` (default, single layer) or `2` (ML0 base plus ML1 refinement layer, with local LCR and IOP 1+).
    #[arg(long, value_name = "N", default_value_t = 1)]
    embedded_layers: u8,
    /// Extended layer id (`obu_xlayer_id`, `0..=30`): `0` (default) omits the OBU header extension on base-layer OBUs; `1..=30` tags every coded extended-layer OBU with the 2-byte extension header.
    #[arg(long, value_name = "N", default_value_t = 0)]
    extended_layer: u8,
    /// Write a global (`obu_xlayer_id = 31`) `SINGLE_ATLAS` `OBU_ATLAS_SEGMENT` at each random access point. Off by default.
    #[arg(long)]
    atlas: bool,
    /// Worker-thread policy: `auto` (default), a positive integer, or `0` (alias for auto).
    #[arg(long, default_value_t = ThreadCount::Auto)]
    threads: ThreadCount,
    /// Code N key-frame sections, each from one key frame to the next, at the same time: the same output in less time on more threads, for the memory of all their frames. Needs constant QP or CRF without film grain, layers, `--bru` or a resize schedule; other streams code in order. The default is 1; at preset 0 without `--low-delay` it is 4 for each thread, within 1 GiB of input frames, and the encoder takes up to 4 times that memory.
    #[arg(long, value_name = "N")]
    sections: Option<NonZeroU32>,
    /// `auto`, or tile columns x rows, each a power of two up to 64. More tiles code faster on more threads and cost some compression. `auto` codes one tile; presets 8 to 10 code two tiles from 259200 luma samples per frame and four from 518400, but not for screen content or lossless coding.
    #[arg(long, value_name = "COLSxROWS", value_parser = parse_tiles, default_value = "auto")]
    tiles: TileLayout,
    /// Tile column widths in superblocks of the sequence: the first columns of a non-uniform layout; one more column takes the rest of the frame. Needs `--tiles auto` or `1x1`.
    #[arg(long, value_name = "W1,W2,..", value_delimiter = ',')]
    tile_widths: Vec<u32>,
    /// Tile row heights in superblocks of the sequence, as `--tile-widths`.
    #[arg(long, value_name = "H1,H2,..", value_delimiter = ',')]
    tile_heights: Vec<u32>,
    /// Tile groups per frame: the tiles split in raster order into N tile group OBUs; N above the tile count codes one tile per group.
    #[arg(long, value_name = "N", default_value = "1")]
    tile_groups: NonZeroU32,
    /// The in-loop filters stop at tile edges (`disable_loopfilters_across_tiles`).
    #[arg(long)]
    disable_loopfilters_across_tiles: bool,
    /// Stop after this many input frames.
    #[arg(long)]
    limit: Option<NonZeroU64>,
    /// Fixed-ratio resize: codes every frame at 8/D of the input size per axis, D in 9..=16; off by default. The IVF, its decode and the `--stats` PSNR (against the resized source) are at the coded size.
    #[arg(long, value_name = "D")]
    resize_denominator: Option<u8>,
    /// Per-frame resize schedule: comma-separated denominators in 8..=16 (or 8..=32 with `--bridge-frames`), cycling by display frame index (`8` = full sequence maximum size, `9..=D` = 8/D per axis with scaled references); off by default.
    #[arg(long, value_name = "D1,D2,..", value_delimiter = ',')]
    resize_schedule: Vec<u8>,
    /// Bridge frames: emit `OBU_BRIDGE_FRAME`s before down-scaled inter frames under `--resize-schedule`, chaining <= 2x steps and unlocking denominators 8..=32; off by default.
    #[arg(long)]
    bridge_frames: bool,
    /// Cropping window: cut L, R, T and B luma samples off the left, right, top and bottom of the coded frame (after --resize-denominator); the stream decodes to the rest. L and T fall on a chroma sample (even for 4:2:0, L even for 4:2:2). Off by default. The `--stats` PSNR covers the full coded frame.
    #[arg(long, value_name = "L,R,T,B", value_parser = parse_crop)]
    crop: Option<CroppingWindow>,
    /// `seq_profile_idc`: 0, 1 or 2 (4:0:0 and 4:2:0), 3 (adds 4:2:2), 4 (adds 4:4:4) or 31 (Configurable, every format). The default is the lowest profile that allows the input chroma format.
    #[arg(long, value_parser = clap::value_parser!(u8).range(0..=31))]
    profile: Option<u8>,
    /// Level: `max` (default, `seq_level_idx` 31, no level limits), a level from 2.0 to 8.3, or `auto` (the lowest level that holds). The encoder refuses a stream over the picture size, tile, display-rate, header-rate, reference-frame or target-bitrate limit of the level; the other Annex A.4 limits (compressed frame size, symbol count, decode rate, buffer model, CRF bitrate) are not checked.
    #[arg(long, value_parser = parse_level_arg, default_value = "max")]
    level: LevelArg,
    /// Tier: `main` (default), `high` (level 4.0 and above) or `auto` (main first).
    #[arg(long, value_enum, default_value_t = TierArg::Main)]
    tier: TierArg,
    /// Film grain: each key frame codes a grain model fitted to the noise of its source, and every output frame applies it at decode; off by default. Without `--denoise-noise-level`, the encoder does not denoise, so the stats PSNR does not include the grain.
    #[arg(long)]
    film_grain: bool,
    /// Frequency-domain Wiener pre-denoiser strength (`0..=50`, `0` = off): denoises each input frame before coding, enables film grain synthesis, and fits the film grain model to the removed noise residual.
    #[arg(long, value_name = "N")]
    denoise_noise_level: Option<u8>,
    /// Luma block size of film grain synthesis: `16` (default) or `32`; requires `--film-grain` or `--denoise-noise-level`.
    #[arg(long, value_enum, requires = "film_grain_mode")]
    film_grain_block_size: Option<FilmGrainBlockSizeArg>,
    /// Blend the edges of adjacent film grain blocks (`overlap_flag = 1`); requires `--film-grain` or `--denoise-noise-level`, off by default.
    #[arg(long, requires = "film_grain_mode")]
    film_grain_overlap: bool,
    /// Update film grain model slots (`fgm_id` 0..7) per output frame across a GOP, reusing matching slots; requires `--film-grain` or `--denoise-noise-level`, off by default.
    #[arg(long, requires = "film_grain_mode", conflicts_with = "still")]
    film_grain_update: bool,
    /// CBR filler: a temporal unit that would overflow the decoder buffer ends with a padding OBU of the overflow, so the stream keeps the target bitrate. Only with `--rc cbr`; off by default.
    #[arg(long)]
    cbr_padding: bool,
    /// H.273 colour primaries code point (1 BT.709, 9 BT.2020), written to the stream as declared; the samples are not converted. Without the colour flags the stream declares no colour.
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
    /// Chroma sample position of 4:2:0 or 4:2:2 input; the default is the one of a `C420mpeg2` (left) or `C420paldv` (top-left) Y4M header.
    #[arg(long, value_enum)]
    chroma_sample_position: Option<ChromaPositionArg>,
    /// Sample aspect ratio; the default is the Y4M `A` tag.
    #[arg(long, value_name = "W:H", value_parser = parse_sar)]
    sar: Option<(u32, u32)>,
    /// Write the frame rate to the stream as timing info; off by default.
    #[arg(long)]
    timing_info: bool,
    /// HDR mastering display as `G(x,y)B(x,y)R(x,y)WP(x,y)L(max,min)`: chromaticities in units of 0.00002, luminance in units of 0.0001 cd/m2 (the SMPTE ST 2086 integers).
    #[arg(long, value_name = "G(x,y)B(x,y)R(x,y)WP(x,y)L(max,min)", value_parser = parse_mastering_display)]
    mastering_display: Option<MasteringDisplay>,
    /// HDR content light level, MaxCLL and MaxFALL in cd/m2.
    #[arg(long, value_name = "CLL,FALL", value_parser = parse_content_light)]
    content_light: Option<ContentLightLevel>,
    /// ICC profile file (ISO 15076-1, at least its 128-byte header): every key frame carries its bytes unchanged in an ICC profile metadata OBU.
    #[arg(long, value_name = "FILE")]
    icc: Option<PathBuf>,
    /// ITU-T T.35 file: byte 0 is the country code, byte 1 the extension byte when the code is 0xFF, then the payload (at least one byte, the terminal provider code first). Every key frame carries it unchanged in a T.35 metadata OBU.
    #[arg(long, value_name = "FILE")]
    itut_t35: Option<PathBuf>,
    /// Unregistered user data file: a 16-byte UUID, then the payload. Every key frame carries it unchanged in a user data metadata OBU.
    #[arg(long, value_name = "FILE")]
    user_data_unregistered: Option<PathBuf>,
    /// Every output frame carries a full timecode metadata OBU, counted from 00:00:00 frame 0 at the input frame rate, without dropped counts.
    #[arg(long)]
    timecode: bool,
    /// Every output frame carries a temporal point info metadata OBU: its presentation time in frames since the last key frame; a key frame or a leading frame counts from the key frame before. Needs `--timing-info`.
    #[arg(long)]
    temporal_point_info: bool,
    /// Mark each output frame as progressive and unique in a scan type metadata OBU. Write a content interpretation OBU at each random access point.
    #[arg(long)]
    scan_type_info: bool,
    /// Banding hints file: the bytes of one metadata_banding_hints() (AV2 § 5.17.8), padded to a byte. Every output frame carries it in a banding hints metadata OBU. The encoder does not detect banding.
    #[arg(long, value_name = "FILE")]
    banding_hints: Option<PathBuf>,
    /// Every output frame carries an MD5 decoded frame hash metadata OBU (AV2 § 6.16.13) of its samples before film grain, after its frame.
    #[arg(long, value_enum)]
    frame_hash: Option<FrameHashArg>,
    /// The most frames from one key frame to the next; a scene cut can start a key frame earlier.
    #[arg(long, default_value_t = Config::DEFAULT_KEYINT)]
    keyint: NonZeroU32,
    /// The fewest frames from a key frame to a key frame at a scene cut, at most `--keyint`. By default 16, or 1 with temporal layers and where `--content auto` finds other content. A scene that starts earlier gets no key frame, so no decoder can start there.
    #[arg(long, value_name = "FRAMES", conflicts_with_all = ["no_scene_cut", "still"])]
    min_keyint: Option<NonZeroU32>,
    /// Start no key frames at scene cuts, only one every `--keyint` frames.
    #[arg(long)]
    no_scene_cut: bool,
    /// The content: `screen` for text and user interfaces, `natural` for camera content and animation, or `auto` to look at the source at each key frame and scene cut.
    #[arg(long, value_enum, value_name = "CLASS", default_value = "auto")]
    content: ContentArg,
    /// Start a new coded video sequence at input frame FRAME with dimensions WxH; repeat with strictly increasing frame indices > 0. Dimension changes require `--output-format annexb`.
    #[arg(long, value_name = "FRAME:WxH", value_parser = parse_sequence_change)]
    sequence_change: Vec<(u64, u32, u32)>,
    /// Print `frame,pts,qp,bits,psnr_y,psnr_u,psnr_v,xpsnr_y,xpsnr_u,xpsnr_v` CSV lines to stdout.
    #[arg(long)]
    stats: bool,
    /// Live status line on standard error: `auto` shows it on a terminal unless `--stats` prints there too, `on` always (one line every 10 seconds in a file or pipe), `off` never.
    #[arg(long, value_enum, value_name = "WHEN", default_value_t)]
    progress: ProgressMode,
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
    (@one $name:ident { $($var:ident),* }) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
        enum $name { $($var),* }
    };
    (@one $name:ident => $to:ident { $($var:ident),* }) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
        enum $name { $($var),* }
        impl From<$name> for $to {
            fn from(v: $name) -> Self {
                match v { $($name::$var => Self::$var),* }
            }
        }
    };
    ($($name:ident $(=> $to:ident)? { $($var:ident),* }),* $(,)?) => {
        $(val_enum!(@one $name $(=> $to)? { $($var),* });)*
    };
}
val_enum!(
    ColorRangeArg { Limited, Full },
    ChromaPositionArg => ChromaSamplePosition { Left, Center, TopLeft, Top, BottomLeft, Bottom },
    RcMode { Vbr, Cbr },
    FrameHashArg => FrameHash { Frame, PerPlane },
    OutputFormat { Ivf, Annexb },
    TierArg { Auto, Main, High },
    TuneArg => Tune { Psnr, Ssim, Vq },
    ContentArg => ContentClass { Auto, Screen, Natural },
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
                    "{name}: {}x{} {} {}-bit {rate:.2} fps, preset {}, {} threads",
                    config.width,
                    config.height,
                    config.chroma.as_str(),
                    config.bit_depth.bits(),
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

pub(crate) fn run(args: &EncodeArgs) -> Result<ExitCode> {
    let req = build_req!(args;
        copy: [
            qp, lossless, crf, max_bitrate, bitrate, buffer, initial_buffer, two_pass, preset,
            low_delay, bru, fast_decode, multi_frame_header, still, decoder_model, embedded_layers,
            extended_layer, atlas, threads, sections, tile_groups, disable_loopfilters_across_tiles, limit,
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
    );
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
