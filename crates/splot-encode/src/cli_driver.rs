// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! CLI driver and flag parsers for `splot encode`, kept inside `splot-encode` so `splot-cli` remains a thin argument-parsing shell.

use std::fs::{self, File, Metadata};
use std::io::{self, BufReader, BufWriter, Read, Seek, Write};
use std::num::{NonZeroU32, NonZeroU64};
use std::path::{Path, PathBuf};

use crate::ivf::IvfWriter;
use crate::rate_control::StreamExtent;
use crate::xpsnr::{Evaluator, Quality};
use crate::y4m::{Y4mHeader, Y4mReader};
use crate::{
    BitDepth, ChromaSamplePosition, Config, ContentClass, ContentLightLevel, CroppingWindow,
    Encoder, FilmGrainBlockSize, FirstPass, FrameHash, LevelIdx, MAX_FRAME_DIMENSION,
    MasteringDisplay, Packet, Preset, PresetParams, ProfileIdc, Progress, RateControlMode,
    SourceFrame, SourcePlanes, ThreadCount, Tier, TileLayout, Tune,
};

/// The preset overrides of `--low-delay`.
const LOW_DELAY: [(&str, &str); 3] = [
    ("mini_gop_size", "1"),
    ("bitrate_mini_gop_size", "1"),
    ("lookahead_frames", "1"),
];

/// Default decoder buffer of `--rc cbr` and `--max-bitrate`, in milliseconds.
const CBR_BUFFER_MS: u32 = 1000;

/// The level names of Annex A.4 Table A.7, by `seq_level_idx`.
const LEVEL_NAMES: [&str; 22] = [
    "2.0", "2.1", "3.0", "3.1", "4.0", "4.1", "5.0", "5.1", "5.2", "5.3", "6.0", "6.1", "6.2",
    "6.3", "7.0", "7.1", "7.2", "7.3", "8.0", "8.1", "8.2", "8.3",
];

/// Flat request passed from `splot-cli` `EncodeArgs` to [`run`].
#[derive(Debug)]
pub struct CliEncodeRequest {
    pub input: PathBuf,
    pub output: PathBuf,
    pub ivf: bool,
    pub qp: Option<u16>,
    pub lossless: bool,
    pub crf: Option<u8>,
    pub max_bitrate: Option<u32>,
    pub bitrate: Option<u32>,
    pub cbr: bool,
    pub buffer: Option<u32>,
    pub initial_buffer: Option<u32>,
    pub two_pass: bool,
    pub preset: u8,
    pub preset_set: Vec<(String, String)>,
    pub low_delay: bool,
    pub bru: bool,
    pub tune: Tune,
    pub fast_decode: bool,
    pub multi_frame_header: bool,
    pub still: bool,
    pub decoder_model: bool,
    pub embedded_layers: u8,
    pub extended_layer: u8,
    pub atlas: bool,
    pub threads: ThreadCount,
    pub tiles: TileLayout,
    pub tile_widths: Vec<u32>,
    pub tile_heights: Vec<u32>,
    pub tile_groups: NonZeroU32,
    pub disable_loopfilters_across_tiles: bool,
    pub limit: Option<NonZeroU64>,
    pub resize_denominator: Option<u8>,
    pub resize_schedule: Vec<u8>,
    pub bridge_frames: bool,
    pub crop: Option<CroppingWindow>,
    pub profile: Option<u8>,
    pub level: Option<LevelIdx>,
    pub tier: Option<Tier>,
    pub film_grain: bool,
    pub denoise_noise_level: Option<u8>,
    pub film_grain_block_size: Option<FilmGrainBlockSize>,
    pub film_grain_overlap: bool,
    pub film_grain_update: bool,
    pub cbr_padding: bool,
    pub color_primaries: Option<u8>,
    pub transfer_characteristics: Option<u8>,
    pub matrix_coefficients: Option<u8>,
    pub full_range: Option<bool>,
    pub chroma_sample_position: Option<ChromaSamplePosition>,
    pub sar: Option<(u32, u32)>,
    pub timing_info: bool,
    pub mastering_display: Option<MasteringDisplay>,
    pub content_light: Option<ContentLightLevel>,
    pub icc: Option<PathBuf>,
    pub itut_t35: Option<PathBuf>,
    pub user_data_unregistered: Option<PathBuf>,
    pub timecode: bool,
    pub temporal_point_info: bool,
    pub scan_type_info: bool,
    pub banding_hints: Option<PathBuf>,
    pub frame_hash: Option<FrameHash>,
    pub keyint: NonZeroU32,
    pub min_keyint: Option<NonZeroU32>,
    pub scene_cut: bool,
    pub content_class: ContentClass,
    pub sequence_change: Vec<(u64, u32, u32)>,
    pub stats: bool,
}

/// What [`run`] tells its caller during the encode.
#[derive(Debug)]
pub enum EncodeEvent<'a> {
    /// A pass over the input starts.
    Pass {
        /// The first pass of `--two-pass`, which writes no packet.
        analysis: bool,
        /// Configuration of the output stream.
        config: &'a Config,
        /// Frames that the pass will code; `None` when the input does not tell.
        frames: Option<u64>,
        /// Frames that the pass has coded, readable from any thread.
        progress: Progress,
    },
    /// The output file has a new packet.
    Packet(&'a Packet),
}

/// Parses `--sequence-change FRAME:WxH`.
///
/// # Errors
/// Returns an error message when the value does not match `FRAME:WxH` or has out-of-range dimensions.
#[cold]
#[inline(never)]
pub fn parse_sequence_change(value: &str) -> Result<(u64, u32, u32), String> {
    let invalid = || invalid_arg(value, "FRAME:WxH");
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

/// Parses `--tiles auto|COLSxROWS`.
///
/// # Errors
/// Returns an error message when the value is not `auto` or a valid `COLSxROWS` power-of-two tile grid.
pub fn parse_tiles(value: &str) -> Result<TileLayout, String> {
    if value == "auto" {
        return Ok(TileLayout::Auto);
    }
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
        .ok_or_else(|| invalid_arg(value, "auto or COLSxROWS"))?;
    Ok(TileLayout::Uniform {
        cols_log2: log2(cols)?,
        rows_log2: log2(rows)?,
    })
}

/// Parses `--sar W:H`.
///
/// # Errors
/// Returns an error message when the value is not `W:H`.
pub fn parse_sar(value: &str) -> Result<(u32, u32), String> {
    value
        .split_once(':')
        .and_then(|(width, height)| Some((width.parse().ok()?, height.parse().ok()?)))
        .ok_or_else(|| invalid_arg(value, "W:H"))
}

/// Parses `--crop L,R,T,B`.
///
/// # Errors
/// Returns an error message when the value is not `L,R,T,B`.
pub fn parse_crop(value: &str) -> Result<CroppingWindow, String> {
    let invalid = || invalid_arg(value, "L,R,T,B");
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
///
/// # Errors
/// Returns an error message when the value does not match SMPTE ST 2086 integer notation.
pub fn parse_mastering_display(value: &str) -> Result<MasteringDisplay, String> {
    let invalid = || {
        invalid_arg(
            value,
            "G(x,y)B(x,y)R(x,y)WP(x,y)L(max,min), in that order, in integers",
        )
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
///
/// # Errors
/// Returns an error message when the value is not `CLL,FALL`.
pub fn parse_content_light(value: &str) -> Result<ContentLightLevel, String> {
    value
        .split_once(',')
        .and_then(|(cll, fall)| {
            Some(ContentLightLevel {
                max_cll: cll.parse().ok()?,
                max_fall: fall.parse().ok()?,
            })
        })
        .ok_or_else(|| invalid_arg(value, "CLL,FALL"))
}

/// Parses `--preset-set FIELD=VALUE`.
///
/// # Errors
/// Returns an error message when the value is not `FIELD=VALUE` or no preset field has this name.
pub fn parse_preset_set(value: &str) -> Result<(String, String), String> {
    let (field, value) = value
        .split_once('=')
        .ok_or_else(|| invalid_arg(value, "FIELD=VALUE"))?;
    if !PresetParams::FIELDS.contains(&field) {
        return Err(format!(
            "no preset field `{field}`; `splot encode presets` lists the fields"
        ));
    }
    Ok((field.to_owned(), value.to_owned()))
}

/// Parses `--level auto|max|2.0..8.3`.
///
/// # Errors
/// Returns an error message when the value is not a valid Annex A.4 level token.
pub fn parse_level(value: &str) -> Result<Option<LevelIdx>, String> {
    let index = match value {
        "auto" => return Ok(None),
        "max" => 31,
        _ => LEVEL_NAMES
            .iter()
            .position(|&name| name == value)
            .ok_or_else(|| invalid_arg(value, "auto, max or a level from 2.0 to 8.3"))?
            as u8,
    };
    Ok(Some(LevelIdx::from_bits(index)))
}

enum Output {
    Ivf(IvfWriter<BufWriter<File>>),
    AnnexB(BufWriter<File>),
}

impl CliEncodeRequest {
    fn buffer_ms(&self) -> (u32, u32) {
        let buffer_ms = self.buffer.unwrap_or(CBR_BUFFER_MS);
        (buffer_ms, self.initial_buffer.unwrap_or(buffer_ms / 2))
    }

    fn rate_control(&self) -> RateControlMode {
        let (buffer_ms, initial_ms) = self.buffer_ms();
        let qp = self.lossless.then_some(0).or(self.qp);
        match (qp, self.crf, self.bitrate) {
            (_, _, Some(bitrate_kbps)) if self.cbr => RateControlMode::Cbr {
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

#[cold]
#[inline(never)]
fn invalid_arg(value: &str, expected: &str) -> String {
    format!("`{value}` is not {expected}")
}

fn ctx_msg<T, E: std::fmt::Display>(res: Result<T, E>, msg: &str) -> Result<T, String> {
    match res {
        Ok(value) => Ok(value),
        Err(err) => Err(fmt_ctx(msg, &err)),
    }
}

#[cold]
#[inline(never)]
fn write_stats(stdout: &mut io::StdoutLock<'_>, stats: &[crate::FrameStats]) -> io::Result<()> {
    for s in stats {
        writeln!(
            stdout,
            "{},{},{},{},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4}",
            s.frame_index,
            s.pts,
            s.qp,
            s.bits,
            s.psnr_y,
            s.psnr_u,
            s.psnr_v,
            s.xpsnr_y,
            s.xpsnr_u,
            s.xpsnr_v
        )?;
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn fmt_ctx(msg: &str, err: &dyn std::fmt::Display) -> String {
    format!("{msg}: {err}")
}

fn ctx<T, E: std::fmt::Display>(
    res: Result<T, E>,
    msg: impl FnOnce() -> String,
) -> Result<T, String> {
    match res {
        Ok(value) => Ok(value),
        Err(err) => Err(fmt_ctx(&msg(), &err)),
    }
}

#[cold]
#[inline(never)]
fn validate_sequence_changes(
    req: &CliEncodeRequest,
    base_config: &Config,
    header: &Y4mHeader,
) -> Result<(), String> {
    let mut prev = 0u64;
    for &(frame, width, height) in &req.sequence_change {
        if frame <= prev {
            return Err("--sequence-change frame indices must be strictly increasing".to_owned());
        }
        prev = frame;
        if let Some(limit) = req.limit
            && frame >= limit.get()
        {
            return Err(format!(
                "--sequence-change frame {frame} is not reached before --limit {}",
                limit.get()
            ));
        }
        if req.ivf && (width != header.width || height != header.height) {
            return Err(format!(
                "--sequence-change with changed dimensions ({width}x{height} != {}x{}) requires --output-format annexb",
                header.width, header.height
            ));
        }
        let mut next_config = base_config.clone();
        next_config.width = width;
        next_config.height = height;
        ctx(next_config.validate(), || {
            format!("invalid --sequence-change {frame}:{width}x{height}")
        })?;
    }
    Ok(())
}

/// Only streams accept packets directly. A regular destination stays unchanged
/// until the completed encode is copied from a private file handle.
enum PendingOutput {
    Stream,
    Existing(File),
    New(PathBuf),
}

impl PendingOutput {
    #[cold]
    #[inline(never)]
    fn open(&mut self, req: &CliEncodeRequest, input: Option<&Metadata>) -> io::Result<File> {
        let path = &req.output;
        if path.as_os_str() == "-" {
            #[cfg(unix)]
            let stdout = std::os::fd::AsFd::as_fd(&io::stdout()).try_clone_to_owned()?;
            #[cfg(windows)]
            let stdout =
                std::os::windows::io::AsHandle::as_handle(&io::stdout()).try_clone_to_owned()?;
            return Ok(File::from(stdout));
        }
        let mut output = File::options();
        output.write(true);
        let alias = || io::Error::other("the input and output are the same file");
        #[cfg(not(unix))]
        if input.is_some()
            && let Ok(target) = path.canonicalize()
            && req.input.canonicalize()? == target
        {
            return Err(alias());
        }
        #[cfg(windows)]
        if input.is_none() {
            std::os::windows::fs::OpenOptionsExt::share_mode(&mut output, 0);
        }
        *self = match output.open(path) {
            Ok(file) => {
                let output = file.metadata()?;
                if !output.is_file() {
                    return Ok(file);
                }
                #[cfg(unix)]
                {
                    use std::os::unix::{fs::MetadataExt, io::AsFd};
                    let stdin;
                    let source = if let Some(file) = input {
                        file
                    } else {
                        stdin = File::from(io::stdin().as_fd().try_clone_to_owned()?).metadata()?;
                        &stdin
                    };
                    if source.dev() == output.dev() && source.ino() == output.ino() {
                        return Err(alias());
                    }
                }
                Self::Existing(file)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let mut target = path.clone();
                for _ in 0..64 {
                    let Ok(link) = fs::read_link(&target) else {
                        break;
                    };
                    target.pop();
                    target.push(link);
                }
                Self::New(target)
            }
            Err(e) => return Err(e),
        };
        Self::temporary_file()
    }

    fn temporary_file() -> io::Result<File> {
        use std::hash::{BuildHasher, RandomState};
        let mut options = File::options();
        options.create_new(true).read(true).write(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
            options
                .share_mode(0)
                .custom_flags(FILE_FLAG_DELETE_ON_CLOSE);
        }
        let dir = std::env::temp_dir();
        let seed = RandomState::new();
        for n in 0..64 {
            let name = seed.hash_one((std::process::id(), n));
            let path = dir.join(format!(".splot-encode-{name:016x}.tmp"));
            let file = match options.open(&path) {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                result => result?,
            };
            #[cfg(not(windows))]
            fs::remove_file(path)?;
            return Ok(file);
        }
        Err(io::Error::other("no free temporary output name"))
    }

    #[cold]
    #[inline(never)]
    fn publish(self, encoded: &mut File) -> io::Result<()> {
        let mut output = match self {
            Self::Stream => return Ok(()),
            Self::Existing(file) => file,
            Self::New(path) => File::create_new(path)?,
        };
        encoded.rewind()?;
        output.rewind()?;
        output.set_len(0)?;
        io::copy(encoded, &mut output).map(drop)
    }
}

#[cold]
#[inline(never)]
fn validate_request(req: &CliEncodeRequest) -> Result<(), String> {
    let denoise_active = req.denoise_noise_level.is_some_and(|level| level > 0);
    if req.lossless && denoise_active {
        return Err("--lossless cannot be used with --denoise-noise-level > 0".to_owned());
    }
    if !(req.film_grain || denoise_active)
        && (req.film_grain_block_size.is_some() || req.film_grain_overlap || req.film_grain_update)
    {
        return Err(
            "--film-grain-block-size, --film-grain-overlap and --film-grain-update require --film-grain or --denoise-noise-level > 0"
                .to_owned(),
        );
    }
    if !req.cbr
        && req.max_bitrate.is_none()
        && (req.buffer.is_some() || req.initial_buffer.is_some())
    {
        return Err("--buffer and --initial-buffer need --rc cbr or --max-bitrate".to_owned());
    }
    if req.cbr_padding && !req.cbr {
        return Err("--cbr-padding needs --rc cbr".to_owned());
    }
    if req.stats && req.output.as_os_str() == "-" {
        return Err("--stats and -o - cannot both write to standard output".to_owned());
    }
    if req.two_pass {
        if req.cbr || req.bitrate.is_none() {
            return Err("--two-pass needs VBR".to_owned());
        }
        if !req.sequence_change.is_empty() {
            return Err("--two-pass cannot be used with --sequence-change".to_owned());
        }
    }
    Ok(())
}

#[inline(never)]
fn open_input_reader(
    file: Option<&File>,
) -> Result<Y4mReader<BufReader<Box<dyn Read + '_>>>, String> {
    let input: Box<dyn Read + '_> = match file {
        Some(file) => Box::new(file),
        None => Box::new(io::stdin().lock()),
    };
    ctx_msg(
        Y4mReader::new(BufReader::new(input)),
        "failed to read Y4M input",
    )
}

/// Runs the `splot encode` CLI driver and reports its progress to `on_event`.
///
/// # Errors
/// Returns a formatted diagnostic string on invalid arguments, I/O errors, or encoder failures.
pub fn run(
    req: &CliEncodeRequest,
    on_event: &mut dyn FnMut(EncodeEvent<'_>),
) -> Result<(), String> {
    validate_request(req)?;
    let mut input_info = None;
    let file = if req.input.as_os_str() == "-" {
        None
    } else {
        let mut options = File::options();
        options.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_SHARE_READ: u32 = 1;
            const FILE_SHARE_DELETE: u32 = 4;
            options.share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE);
        }
        let file = ctx(options.open(&req.input), || {
            format!("failed to open input file: {}", req.input.display())
        })?;
        input_info = Some(ctx_msg(file.metadata(), "failed to inspect input file")?);
        Some(file)
    };
    let analysis_input = if req.two_pass {
        let Some(mut input) = file.as_ref() else {
            return Err("--two-pass needs a seekable input file".to_owned());
        };
        ctx_msg(
            input.stream_position(),
            "--two-pass needs a seekable input file",
        )?;
        Some(input)
    } else {
        None
    };
    let mut reader = open_input_reader(file.as_ref())?;
    let header = *reader.header();
    let mut config = y4m_config(&header)?;
    config.content = header.content_description();
    let content = &mut config.content;
    if let Some(code_point) = req.color_primaries {
        content.color_primaries = code_point;
    }
    if let Some(code_point) = req.transfer_characteristics {
        content.transfer_characteristics = code_point;
    }
    if let Some(code_point) = req.matrix_coefficients {
        content.matrix_coefficients = code_point;
    }
    if let Some(full) = req.full_range {
        content.full_range = full;
    }
    if let Some(position) = req.chroma_sample_position {
        content.chroma_sample_position = Some(position);
    }
    content.sample_aspect_ratio = req.sar.or(content.sample_aspect_ratio);
    content.timing_info = req.timing_info || req.decoder_model || req.temporal_point_info;
    content.mastering_display = req.mastering_display;
    content.content_light_level = req.content_light;
    let read = |path: &Option<PathBuf>| -> Result<Option<Vec<u8>>, String> {
        path.as_ref()
            .map(|p| ctx(std::fs::read(p), || format!("read {}", p.display())))
            .transpose()
    };
    let metadata = &mut config.key_frame_metadata;
    metadata.icc_profile = read(&req.icc)?;
    metadata.itut_t35 = read(&req.itut_t35)?;
    metadata.user_data_unregistered = read(&req.user_data_unregistered)?;
    let frame_metadata = &mut config.frame_metadata;
    frame_metadata.timecode = req.timecode;
    frame_metadata.temporal_point_info = req.temporal_point_info;
    frame_metadata.scan_type = req.scan_type_info;
    frame_metadata.banding_hints = read(&req.banding_hints)?;
    frame_metadata.decoded_frame_hash = req.frame_hash;
    config.rate_control = req.rate_control();
    config.preset = Preset::new(req.preset).map_err(|e| e.to_string())?;
    if req.low_delay {
        config.preset_overrides = LOW_DELAY
            .iter()
            .map(|&(field, value)| (field.to_owned(), value.to_owned()))
            .collect();
    }
    config
        .preset_overrides
        .extend(req.preset_set.iter().cloned());
    config.threads = req.threads;
    config.tiles = if req.tile_widths.is_empty() && req.tile_heights.is_empty() {
        req.tiles.clone()
    } else if matches!(
        req.tiles,
        TileLayout::Auto
            | TileLayout::Uniform {
                cols_log2: 0,
                rows_log2: 0
            }
    ) {
        TileLayout::Explicit {
            widths: req.tile_widths.clone(),
            heights: req.tile_heights.clone(),
        }
    } else {
        return Err("--tile-widths and --tile-heights need --tiles auto or 1x1".to_owned());
    };
    config.tile_groups = req.tile_groups;
    config.disable_loopfilters_across_tiles = req.disable_loopfilters_across_tiles;
    config.keyint = req.keyint;
    config.min_keyint = req.min_keyint;
    config.scene_cut = req.scene_cut;
    config.content_class = req.content_class;
    config.resize_denominator = req.resize_denominator;
    config.resize_schedule.clone_from(&req.resize_schedule);
    config.bridge_frames = req.bridge_frames;
    config.crop = req.crop;
    config.profile = req.profile.map(ProfileIdc::from_bits);
    config.embedded_layers = req.embedded_layers;
    config.extended_layer = req.extended_layer;
    config.atlas = req.atlas;
    config.bru = req.bru;
    config.level = req.level;
    config.tier = req.tier;
    config.film_grain = req.film_grain;
    config.denoise_noise_level = req.denoise_noise_level.unwrap_or(0);
    config.film_grain_block_size = req
        .film_grain_block_size
        .unwrap_or(FilmGrainBlockSize::Size16);
    config.film_grain_overlap = req.film_grain_overlap;
    config.film_grain_update = req.film_grain_update;
    config.cbr_padding = req.cbr_padding;
    config.tune = req.tune;
    config.fast_decode = req.fast_decode;
    config.multi_frame_header = req.multi_frame_header;
    config.single_picture = req.still;
    config.decoder_model = req.decoder_model;
    if req.ivf && (u16::try_from(header.width).is_err() || u16::try_from(header.height).is_err()) {
        return Err("IVF output supports at most 65535 samples per side".to_owned());
    }
    if !req.sequence_change.is_empty() {
        validate_sequence_changes(req, &config, &header)?;
    }
    let requested = req.limit.map_or(u64::MAX, NonZeroU64::get);
    let limit = if req.still { 1 } else { requested };
    let file_frames = input_info
        .as_ref()
        .filter(|file| file.is_file())
        .map(|file| reader.frames_in(file.len()));
    let extent = input_stream_extent(file_frames, limit);
    let frames = extent.legacy_hint();
    config.frame_count_hint = extent.verified_total();
    let mut setup = config.clone();
    let mut verified_extent = extent;
    let mut pass_hashes = Vec::new();
    if let Some(mut input) = analysis_input {
        ctx_msg(config.validate(), "failed to create the encoder")?;
        let (weights, hashes) = first_pass(&mut reader, &config, limit, on_event)?;
        setup.first_pass = weights;
        pass_hashes = hashes;
        let accepted = setup.first_pass.len() as u64;
        setup.frame_count_hint = Some(accepted);
        verified_extent = StreamExtent::Verified(accepted);
        ctx_msg(input.rewind(), "failed to rewind the two-pass input")?;
        reader = open_input_reader(file.as_ref())?;
        if reader.header() != &header {
            return Err("the Y4M header changed between passes".to_owned());
        }
    }
    let accepted = setup.first_pass.len() as u64;
    let mut encoder = ctx_msg(
        Encoder::new_with_extent(setup, verified_extent),
        "failed to create the encoder",
    )?;
    on_event(EncodeEvent::Pass {
        analysis: false,
        config: encoder.config(),
        frames,
        progress: encoder.progress(),
    });
    let mut pending = PendingOutput::Stream;
    let mut writer = None;
    let mut stdout = io::stdout().lock();
    if req.stats {
        writeln!(
            stdout,
            "frame,pts,qp,bits,psnr_y,psnr_u,psnr_v,xpsnr_y,xpsnr_u,xpsnr_v"
        )
        .map_err(|e| e.to_string())?;
    }
    let mut emit_packet = |packet: &Packet| -> Result<(), String> {
        let sink = if let Some(output) = &mut writer {
            output
        } else {
            let output = ctx(pending.open(req, input_info.as_ref()), || {
                format!("failed to create output file: {}", req.output.display())
            })?;
            let output = BufWriter::new(output);
            writer.insert(if req.ivf {
                Output::Ivf(IvfWriter::new(output, &config).map_err(|e| e.to_string())?)
            } else {
                Output::AnnexB(output)
            })
        };
        match sink {
            Output::Ivf(writer) => writer.write_packet(packet),
            Output::AnnexB(writer) => writer.write_all(&packet.data),
        }
        .map_err(|e| e.to_string())?;
        on_event(EncodeEvent::Packet(packet));
        if req.stats {
            write_stats(&mut stdout, &packet.stats).map_err(|e| e.to_string())?;
        }
        Ok(())
    };
    let mut next_change = 0usize;
    let mut frames_read = 0u64;
    for pts in 0..limit {
        let frame = ctx_msg(reader.read_source(&config, pts), "failed to read Y4M input")?;
        if req.two_pass && frame.is_some() != (pts < accepted) {
            return Err(format!(
                "the two passes read different frame counts (first pass {accepted}, mismatch at index {pts})"
            ));
        }
        let Some(frame) = frame else { break };
        frames_read += 1;
        if let Some(&(_, width, height)) = req
            .sequence_change
            .get(next_change)
            .filter(|&&(at, _, _)| at == pts)
        {
            let mut next = config.clone();
            next.width = width;
            next.height = height;
            let packets = ctx_msg(
                encoder.reconfigure(next),
                "failed to reconfigure the encoder for --sequence-change",
            )?;
            for packet in packets {
                emit_packet(&packet)?;
            }
            next_change += 1;
        }
        let frame = frame.map_err(|e| e.to_string())?;
        if req.two_pass && pass_hashes.get(pts as usize) != Some(&frame_fingerprint(&frame)) {
            return Err(format!(
                "the Y4M input changed between passes at index {pts}"
            ));
        }
        let active = encoder.config();
        let frame = if active.width == header.width && active.height == header.height {
            frame
        } else {
            frame
                .resized_with(encoder.backend(), active)
                .map_err(|e| e.to_string())?
        };
        encoder.send_frame(frame).map_err(|e| e.to_string())?;
        while let Some(packet) = encoder.receive_packet().map_err(|e| e.to_string())? {
            emit_packet(&packet)?;
        }
    }
    if let Some(&(frame, _, _)) = req.sequence_change.get(next_change) {
        return Err(format!(
            "--sequence-change at frame {frame} was not reached (input ended after {frames_read} frames)"
        ));
    }
    encoder.flush().map_err(|e| e.to_string())?;
    while let Some(packet) = encoder.receive_packet().map_err(|e| e.to_string())? {
        emit_packet(&packet)?;
    }
    let mut output = match writer {
        Some(Output::Ivf(writer)) => writer.finish(),
        Some(Output::AnnexB(mut writer)) => writer.flush().map(|()| writer),
        None => return Err("the input has no frames".to_owned()),
    }
    .map_err(|e| e.to_string())?;
    ctx(pending.publish(output.get_mut()), || {
        format!("failed to publish output file: {}", req.output.display())
    })
}

pub(crate) const fn input_stream_extent(file_frames: Option<u64>, limit: u64) -> StreamExtent {
    if let Some(frames) = file_frames {
        let bounded = if frames < limit { frames } else { limit };
        StreamExtent::Verified(bounded)
    } else if limit != u64::MAX {
        StreamExtent::Hint(limit)
    } else {
        StreamExtent::Unknown
    }
}

#[inline(never)]
pub(crate) fn frame_fingerprint(frame: &SourceFrame) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut step = |word: u64| hash = (hash ^ word).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    match frame.planes() {
        SourcePlanes::Eight(planes) => {
            for (samples, stride) in planes {
                step(stride as u64);
                step(samples.len() as u64);
                let (words, tail) = samples.as_chunks::<8>();
                for word in words {
                    step(u64::from_le_bytes(*word));
                }
                for &sample in tail {
                    step(u64::from(sample));
                }
            }
        }
        SourcePlanes::Ten(planes) => {
            for (samples, stride) in planes {
                step(stride as u64);
                step(samples.len() as u64);
                let (words, tail) = samples.as_chunks::<4>();
                for &[a, b, c, d] in words {
                    step(
                        u64::from(a)
                            | (u64::from(b) << 16)
                            | (u64::from(c) << 32)
                            | (u64::from(d) << 48),
                    );
                }
                for &sample in tail {
                    step(u64::from(sample));
                }
            }
        }
    }
    hash
}

fn first_pass(
    reader: &mut Y4mReader<BufReader<Box<dyn Read + '_>>>,
    config: &Config,
    limit: u64,
    on_event: &mut dyn FnMut(EncodeEvent<'_>),
) -> Result<(Vec<u64>, Vec<u64>), String> {
    let mut first = ctx_msg(FirstPass::new(config), "failed to create the first pass")?;
    let mut hashes = Vec::new();
    on_event(EncodeEvent::Pass {
        analysis: true,
        config,
        frames: config.frame_count_hint,
        progress: first.progress(),
    });
    for pts in 0..limit {
        let Some(frame) = ctx_msg(reader.read_source(config, pts), "failed to read Y4M input")?
        else {
            break;
        };
        let frame = frame.map_err(|e| e.to_string())?;
        hashes.push(frame_fingerprint(&frame));
        first.send_frame(frame).map_err(|e| e.to_string())?;
    }
    Ok((first.finish().map_err(|e| e.to_string())?, hashes))
}

/// Opens a Y4M file with the reader type of [`run`], so that the binary has the
/// code of the reader one time.
fn open_y4m(path: &Path) -> Result<Y4mReader<BufReader<Box<dyn Read>>>, String> {
    let input: Box<dyn Read> = Box::new(ctx(File::open(path), || {
        format!("failed to open input file: {}", path.display())
    })?);
    ctx(Y4mReader::new(BufReader::new(input)), || {
        format!("failed to read Y4M input: {}", path.display())
    })
}

/// The configuration of an encoder for the format of `header`.
fn y4m_config(header: &Y4mHeader) -> Result<Config, String> {
    let mut config = Config::new(header.width, header.height);
    config.bit_depth = match header.bit_depth {
        8 => BitDepth::Eight,
        10 => BitDepth::Ten,
        bits => {
            return Err(format!(
                "{bits}-bit input is not supported; use 8-bit or 10-bit input"
            ));
        }
    };
    config.chroma = header.format;
    config.frame_rate = header.frame_rate;
    Ok(config)
}

/// Compares the Y4M file `decoded` with the first frames of the Y4M file
/// `source` for `splot xpsnr`. Returns the number of frames and their quality.
///
/// # Errors
/// Returns an error message for an unreadable file, for files of different
/// formats, and for a `source` with fewer frames.
#[cold]
#[inline(never)]
pub fn compare_files(source: &Path, decoded: &Path) -> Result<(u64, Quality), String> {
    let open = |path: &Path| {
        let reader = open_y4m(path)?;
        let config = y4m_config(reader.header())?;
        Ok::<_, String>((reader, config))
    };
    let next = |(reader, config): &mut (Y4mReader<_>, Config), path: &Path| {
        let message = || format!("failed to read a frame of {}", path.display());
        let frame = ctx(reader.read_source(config, 0), message)?;
        ctx(frame.transpose(), message)
    };
    let (mut sources, mut frames) = (open(source)?, open(decoded)?);
    let mut evaluator = Evaluator::new(sources.1.frame_rate);
    let mut count = 0;
    while let Some(frame) = next(&mut frames, decoded)? {
        let original = next(&mut sources, source)?
            .ok_or_else(|| format!("{} has only {count} frames", source.display()))?;
        ctx(evaluator.frame(original, &frame), || {
            format!("failed to compare frame {count}")
        })?;
        count += 1;
    }
    if count == 0 {
        return Err(format!("{} has no frames", decoded.display()));
    }
    Ok((count, evaluator.video()))
}

/// Validates and muxes independent Annex B streams for `splot mux`.
///
/// # Errors
/// Returns an error message on mismatched `--xlayers`, unreadable inputs, or muxer failure.
#[cold]
#[inline(never)]
pub fn mux_files(
    inputs: &[PathBuf],
    xlayers: Option<&[u8]>,
    layer_records: u8,
    atlas: bool,
    doh_constraint: bool,
) -> Result<Vec<u8>, String> {
    let xlayers: std::borrow::Cow<'_, [u8]> = if let Some(list) = xlayers {
        if list.len() != inputs.len() {
            return Err(format!(
                "--xlayers count ({}) must match input count ({}).",
                list.len(),
                inputs.len()
            ));
        }
        std::borrow::Cow::Borrowed(list)
    } else {
        if inputs.len() > 31 {
            return Err("Too many inputs for default extended layer IDs (max 8).".to_owned());
        }
        std::borrow::Cow::Owned((0..inputs.len() as u8).collect())
    };
    let mut buffers = Vec::with_capacity(inputs.len());
    for path in inputs {
        buffers.push(ctx(std::fs::read(path), || {
            format!("failed to read input file: {}", path.display())
        })?);
    }
    let streams: Vec<crate::MuxStream<'_>> = xlayers
        .iter()
        .zip(&buffers)
        .map(|(&xlayer, data)| crate::MuxStream { xlayer, data })
        .collect();
    let options = crate::MuxOptions {
        layer_records,
        atlas,
        doh_constraint,
    };
    ctx(crate::mux_streams(&streams, &options), || {
        "failed to mux multistream bitstream".to_owned()
    })
}
