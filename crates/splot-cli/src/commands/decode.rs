// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `splot decode` — experimental decoder for the currently supported AV2 subset.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read as _, Write as _};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context as _, Result};
use clap::Error;
use serde::ser::SerializeMap as _;
use serde::{Serialize, Serializer};
use splot_core::hls_state::ops::{MAX_OP_INDEX, MAX_OPS_ID};
use splot_core::span::ByteOffset;
use splot_core::stream_reader::DEFAULT_MAX_UNIT_BYTES;
use splot_decode::{
    DecodeContext, DecodeDiagnosticDetails, DecodeDiagnosticReport, DecodeError, DecodeOptions,
    DecodeOutputError, DecodeOutputErrorDetails, DecodeRuntimeConfig, EmbeddedLayerId,
    EmbeddedLayerSelection, ExtendedLayerId, ExtendedLayerSelection, ExternalAtlases,
    FrameHashCheck, OperatingPointSelection, OutputPictureEvent, PlaneId, TemporalLayerId,
    TemporalLayerSelection, Y4mFrameRate,
};
use splot_parallel::{FrameDelay, ThreadCount};

use super::arg_spec::{Kind, Spec, arg_spec, impl_spec_args};
use crate::progress::{Meter, ProgressMode};

mod hash;

static OUTPUT_TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Headings of `splot decode --help`.
const FILES: &str = "Input and output";
const SPEED: &str = "Speed";
const LAYERS: &str = "Layers (only for streams that have more than one)";

const GUIDE: &str = "\
Output: choose one format.
  -o out.y4m                       Y4M video. This is the default.
  -o out.yuv --output-format raw   Samples without a header.
  --output-format hash             One hash for each frame, on standard output.
  --output-format null             No output, for a speed test or --verify.

Layers: the default is all layers. To write fewer, use --operating-point, or
one option for each type: temporal, embedded and extended. They work together.

Examples:
  splot decode in.ivf -o out.y4m
  splot decode in.ivf -o - | ffplay -
  splot decode in.obu -o out.y4m --frame-rate 30:1
  splot decode in.ivf --output-format null --verify";

/// What `splot decode` writes.
#[derive(Clone, Copy, Eq, PartialEq)]
enum DecodeOutputFormat {
    Y4m,
    Raw,
    Hash,
    Null,
}

impl DecodeOutputFormat {
    fn as_str(self) -> &'static str {
        ["y4m", "raw", "hash", "null"][self as usize]
    }
}

/// Arguments for `splot decode`.
pub(crate) struct DecodeArgs {
    input: PathBuf,
    output: Option<PathBuf>,
    output_format: Option<DecodeOutputFormat>,
    frame_rate: Option<Y4mFrameRate>,
    limit: Option<NonZeroU64>,
    skip_film_grain: bool,
    verify: bool,
    json: bool,
    progress: ProgressMode,
    threads: ThreadCount,
    frame_delay: FrameDelay,
    temporal_layer: Option<TemporalLayerSelection>,
    temporal_output_mask: Option<TemporalLayerSelection>,
    embedded_layer: Option<EmbeddedLayerSelection>,
    embedded_output_mask: Option<EmbeddedLayerSelection>,
    extended_layer: Option<ExtendedLayerSelection>,
    extended_output_mask: Option<ExtendedLayerSelection>,
    operating_point: Option<OperatingPointSelection>,
    external_atlas: Vec<PathBuf>,
}

const DECODE_SPECS: &[Spec] = &[
    arg_spec!("input", "AV2 stream to decode: an IVF file or an Annex B stream", value_name: Some("INPUT"), required: true, kind: Kind::PositionalPath),
    arg_spec!("output", "Output file, or - for standard output", short: Some('o'), value_name: Some("FILE"), heading: Some(FILES), required_unless: Some("output-format"), long_help: Some("Output file, or - for standard output.\n\ny4m and raw need it. hash and null do not take it. The file appears only when the decode succeeds."), kind: Kind::Path),
    arg_spec!("output-format", "What to write [default: y4m]", value_name: Some("FORMAT"), heading: Some(FILES), requires_if: &[("y4m", "output"), ("raw", "output")], kind: Kind::Values(&[("y4m", "Video with a header, for players and encoders"), ("raw", "Planes without a header; 10-bit samples are little-endian"), ("hash", "One SHA-256 hash for each frame, without film grain"), ("null", "Nothing; the decoder does all other work")])),
    arg_spec!("frame-rate", "Frame rate in the Y4M header, for example 30000:1001", value_name: Some("NUM:DEN"), heading: Some(FILES), long_help: Some("Frame rate in the Y4M header, for example 30000:1001.\n\nThe default is the rate in the stream, or else the rate of the IVF file. Y4M output from an Annex B stream always needs this option. Only for y4m."), kind: Kind::Check(|v| parse_y4m_frame_rate(v).map(drop))),
    arg_spec!("limit", "Stop after FRAMES output frames", value_name: Some("FRAMES"), heading: Some(FILES), kind: Kind::NonZeroU64),
    arg_spec!("skip-film-grain", "Leave out the film grain that the stream asks for", heading: Some(FILES), long_help: Some("Leave out the film grain that the stream asks for.\n\nThe hash output never has film grain.")),
    arg_spec!("verify", "Compare each output frame with the MD5 hash in the stream", heading: Some(FILES), long_help: Some("Compare each output frame with the MD5 hash in the stream.\n\nThe first difference is an error. If there is none, standard error gets the number of frames that match, and of frames that have no usable hash. splot encode --frame-hash writes the hashes.")),
    arg_spec!("json", "Print a decode error or the hash output as JSON", heading: Some(FILES), hide_short: true, long_help: Some("Print a decode error or the hash output as JSON.\n\nJSON goes to standard output, but with -o - an error goes to standard error. A wrong option or an input file that does not open gives a text error.")),
    arg_spec!("progress", "Live status line on standard error", value_name: Some("WHEN"), heading: Some(FILES), hide_short: true, default: Some("auto"), long_help: Some("Live status line on standard error.\n\nauto shows it on a terminal, unless the video goes to standard output. on shows it always, in a file or a pipe as one line every 10 seconds. off hides it."), kind: Kind::Values(ProgressMode::VALUES)),
    arg_spec!("threads", "Worker threads; auto uses each core", value_name: Some("N"), heading: Some(SPEED), default: Some("auto"), long_help: Some("Worker threads; auto uses each core.\n\nThe number of threads does not change the output."), kind: Kind::Check(|v| v.parse::<ThreadCount>().map(drop).map_err(|e| e.to_string()))),
    arg_spec!("frame-delay", "Frames to decode at the same time; auto uses the number of threads", value_name: Some("N"), heading: Some(SPEED), hide_short: true, default: Some("auto"), long_help: Some("Frames to decode at the same time; auto uses the number of threads.\n\nThe number of threads is also the maximum. A smaller number needs less memory. It does not change the output."), kind: Kind::Check(|v| v.parse::<FrameDelay>().map(drop).map_err(|e| e.to_string()))),
    arg_spec!("temporal-layer", "Highest temporal layer to write, 0 to 3 [default: all]", value_name: Some("LAYER"), heading: Some(LAYERS), hide_short: true, long_help: Some("Highest temporal layer to write, 0 to 3 [default: all].\n\nEach temporal layer adds frames to the lower ones, so layer 0 has the lowest frame rate."), kind: Kind::Check(|v| parse_layer_arg(v, 3, "temporal").map(drop))),
    arg_spec!("temporal-output-mask", "Temporal layers to write, as a bit mask from 1 to 15 (0xf)", value_name: Some("MASK"), heading: Some(LAYERS), hide_short: true, conflicts: &["temporal-layer"], long_help: Some("Temporal layers to write, as a bit mask from 1 to 15 (0xf).\n\nBit 0 is layer 0, so 5 writes the layers 0 and 2. The decoder also decodes the layers that these need, but does not write them."), kind: Kind::Check(|v| parse_output_mask(v, 0x0F, "temporal").map(drop))),
    arg_spec!("embedded-layer", "The one embedded layer to write, 0 to 7 [default: all]", value_name: Some("LAYER"), heading: Some(LAYERS), hide_short: true, long_help: Some("The one embedded layer to write, 0 to 7 [default: all].\n\nEmbedded layers are versions of one video with different qualities or sizes. Without this option, the output has the frames of all of them, and y4m gives an error if the sizes differ. The decoder also decodes the layers that this layer needs, but does not write them."), kind: Kind::Check(|v| parse_layer_arg(v, 7, "embedded").map(drop))),
    arg_spec!("embedded-output-mask", "Embedded layers to write, as a bit mask from 1 to 255 (0xff)", value_name: Some("MASK"), heading: Some(LAYERS), hide_short: true, conflicts: &["embedded-layer"], kind: Kind::Check(|v| parse_output_mask(v, 0xFF, "embedded").map(drop))),
    arg_spec!("extended-layer", "The one extended layer to write, 0 to 30 [default: all]", value_name: Some("LAYER"), heading: Some(LAYERS), hide_short: true, long_help: Some("The one extended layer to write, 0 to 30 [default: all].\n\nExtended layers are independent videos in one stream, for example from splot mux. y4m and raw can hold only one of them, so choose one for such a stream."), kind: Kind::Check(|v| parse_layer_arg(v, 30, "extended").map(drop))),
    arg_spec!("extended-output-mask", "Extended layers to write, as a bit mask from 1 to 0x7fffffff", value_name: Some("MASK"), heading: Some(LAYERS), hide_short: true, conflicts: &["extended-layer"], kind: Kind::Check(|v| parse_output_mask(v, 0x7FFF_FFFF, "extended").map(drop))),
    arg_spec!("operating-point", "Operating point to decode: a set of layers that the stream defines", value_name: Some("SPEC"), heading: Some(LAYERS), hide_short: true, conflicts: &["temporal-layer", "temporal-output-mask", "embedded-layer", "embedded-output-mask", "extended-layer", "extended-output-mask"], long_help: Some("Operating point to decode: a set of layers that the stream defines.\n\nSPEC is global:OPS_ID:OP_INDEX or local:XLAYER:OPS_ID:OP_INDEX, with XLAYER 0 to 30, OPS_ID 0 to 15 and OP_INDEX 0 to 6. y4m and raw need a point with one extended layer. Not with the other layer options."), kind: Kind::Check(|v| parse_operating_point(v).map(drop))),
    arg_spec!("external-atlas", "File with an atlas OBU that the stream does not have; repeat for more files", value_name: Some("FILE"), heading: Some(LAYERS), hide_short: true, long_help: Some("File with an atlas OBU that the stream does not have; repeat for more files.\n\nThe file has one OBU with its Annex B length. An atlas tells how the extended layers go together in one picture; splot compose draws that picture. Here, only the hash output shows the atlas."), kind: Kind::ManyPath),
];

impl_spec_args!(DecodeArgs, DECODE_SPECS, |cmd| cmd.after_help(GUIDE), |m| {
    let input = m
        .path("input")
        .ok_or_else(|| Error::new(clap::error::ErrorKind::MissingRequiredArgument))?;
    Ok(Self {
        input,
        output: m.path("output"),
        output_format: m.str("output-format").and_then(|s| match s {
            "y4m" => Some(DecodeOutputFormat::Y4m),
            "raw" => Some(DecodeOutputFormat::Raw),
            "hash" => Some(DecodeOutputFormat::Hash),
            "null" => Some(DecodeOutputFormat::Null),
            _ => None,
        }),
        frame_rate: m.parsed("frame-rate", parse_y4m_frame_rate),
        limit: m.opt("limit"),
        skip_film_grain: m.flag("skip-film-grain"),
        verify: m.flag("verify"),
        json: m.flag("json"),
        progress: ProgressMode::from_arg(m.str("progress")),
        threads: m.opt("threads").unwrap_or(ThreadCount::Auto),
        frame_delay: m.opt("frame-delay").unwrap_or(FrameDelay::Auto),
        temporal_layer: m
            .str("temporal-layer")
            .and_then(|s| parse_layer_arg(s, 3, "temporal").ok())
            .map(|o| {
                o.map_or(TemporalLayerSelection::All, |id| {
                    TemporalLayerSelection::Target(TemporalLayerId::from_bits(id))
                })
            }),
        temporal_output_mask: m
            .str("temporal-output-mask")
            .and_then(|s| parse_output_mask(s, 0x0F, "temporal").ok())
            .map(|v| TemporalLayerSelection::OutputMask(v as u8)),
        embedded_layer: m
            .str("embedded-layer")
            .and_then(|s| parse_layer_arg(s, 7, "embedded").ok())
            .map(|o| {
                o.map_or(EmbeddedLayerSelection::All, |id| {
                    EmbeddedLayerSelection::Target(EmbeddedLayerId::from_bits(id))
                })
            }),
        embedded_output_mask: m
            .str("embedded-output-mask")
            .and_then(|s| parse_output_mask(s, 0xFF, "embedded").ok())
            .map(|v| EmbeddedLayerSelection::OutputMask(v as u8)),
        extended_layer: m
            .str("extended-layer")
            .and_then(|s| parse_layer_arg(s, 30, "extended").ok())
            .map(|o| {
                o.map_or(ExtendedLayerSelection::All, |id| {
                    ExtendedLayerSelection::Target(ExtendedLayerId::from_bits(id))
                })
            }),
        extended_output_mask: m
            .str("extended-output-mask")
            .and_then(|s| parse_output_mask(s, 0x7FFF_FFFF, "extended").ok())
            .map(ExtendedLayerSelection::OutputMask),
        operating_point: m.parsed("operating-point", parse_operating_point),
        external_atlas: m.paths("external-atlas"),
    })
});

fn parse_layer_arg(v: &str, max: u8, name: &str) -> core::result::Result<Option<u8>, String> {
    if v.eq_ignore_ascii_case("all") {
        return Ok(None);
    }
    match v.parse::<u8>() {
        Ok(id) if id <= max => Ok(Some(id)),
        _ => Err(format!(
            "{name} layer must be 'all' or an integer in 0..={max}"
        )),
    }
}
fn parse_output_mask(v: &str, max: u32, name: &str) -> core::result::Result<u32, String> {
    let mask = match v.strip_prefix("0x").or_else(|| v.strip_prefix("0X")) {
        Some(hex) => u32::from_str_radix(hex, 16),
        None => v.parse::<u32>(),
    }
    .map_err(|_| format!("{name} output mask must be an integer in 1..={max}"))?;
    if mask == 0 || mask > max {
        return Err(format!(
            "{name} output mask must be non-zero within 1..={max}"
        ));
    }
    Ok(mask)
}

fn parse_u8_bounded(v: &str, max: u8, name: &str) -> core::result::Result<u8, String> {
    v.parse::<u8>()
        .ok()
        .filter(|&p| p <= max)
        .ok_or_else(|| format!("{name} must be an integer in 0..={max}"))
}
fn parse_operating_point(v: &str) -> core::result::Result<OperatingPointSelection, String> {
    let mut p = v.split(':');
    match (p.next(), p.next(), p.next(), p.next(), p.next()) {
        (Some(s), Some(id), Some(idx), None, None) if s.eq_ignore_ascii_case("global") => {
            Ok(OperatingPointSelection::Global {
                ops_id: parse_u8_bounded(id, MAX_OPS_ID, "ops_id")?,
                op_index: parse_u8_bounded(idx, MAX_OP_INDEX, "op_index")?,
            })
        }
        (Some(s), Some(xl), Some(id), Some(idx), None) if s.eq_ignore_ascii_case("local") => {
            Ok(OperatingPointSelection::Local {
                xlayer_id: ExtendedLayerId::from_bits(parse_u8_bounded(xl, 30, "extended layer")?),
                ops_id: parse_u8_bounded(id, MAX_OPS_ID, "ops_id")?,
                op_index: parse_u8_bounded(idx, MAX_OP_INDEX, "op_index")?,
            })
        }
        _ => Err(
            "operating point must be 'global:OPS_ID:OP_INDEX' or 'local:XLAYER:OPS_ID:OP_INDEX'"
                .to_owned(),
        ),
    }
}
fn parse_y4m_frame_rate(v: &str) -> core::result::Result<Y4mFrameRate, String> {
    let (n, d) = v
        .split_once(':')
        .ok_or_else(|| "frame rate must be NUM:DEN, for example 30:1".to_owned())?;
    let parse = |s: &str, kind: &str| {
        s.parse()
            .map_err(|_| format!("frame-rate {kind} must be a 32-bit unsigned integer"))
    };
    Y4mFrameRate::new(parse(n, "numerator")?, parse(d, "denominator")?).map_err(|e| e.to_string())
}

struct OptD<T>(Option<T>);
impl<T: core::fmt::Display> core::fmt::Display for OptD<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.0.as_ref().map_or(Ok(()), |v| v.fmt(f))
    }
}

fn render_text_diagnostic(
    report: &DecodeDiagnosticReport,
    fmt: DecodeOutputFormat,
) -> io::Result<()> {
    let (mut err, d) = (BufWriter::new(io::stderr().lock()), &report.diagnostic);
    writeln!(
        err,
        "rule_id: {}\nseverity: {}\nspec_section: {}\nmessage: {}\noutput_format: {}",
        d.rule_id,
        d.severity,
        d.spec_section.unwrap_or_default(),
        d.message,
        fmt.as_str()
    )?;
    match &report.details {
        DecodeDiagnosticDetails::MalformedSource(x) => writeln!(
            err,
            "detail_kind: malformed_source\nsource_issue_kind: {}\nparser_rule_id: {}\nbyte_offset: {}\nivf_frame_index: {}\nparser_message: {}",
            x.source_issue_kind,
            x.parser_rule_id.unwrap_or_default(),
            OptD(x.byte_offset),
            OptD(x.frame_index),
            x.parser_message
        )?,
        DecodeDiagnosticDetails::ResourceLimit(x) => writeln!(
            err,
            "detail_kind: resource_limit\nlimit_name: {}\nlimit: {}\nactual: {}\nunit: {}",
            x.limit_name,
            OptD(x.limit),
            OptD(x.actual),
            x.unit
        )?,
        DecodeDiagnosticDetails::UnsupportedStructure(x) => writeln!(
            err,
            "detail_kind: unsupported_structure\nunsupported_reason: {}\nobu_type: {}\nbyte_offset: {}",
            x.unsupported_reason, x.obu_type, x.byte_offset
        )?,
        DecodeDiagnosticDetails::UnsupportedFeature(x) => writeln!(
            err,
            "detail_kind: unsupported_feature\nunsupported_reason: {}\nbyte_offset: {}",
            x.unsupported_reason,
            OptD(x.byte_offset)
        )?,
        DecodeDiagnosticDetails::OutputError(x) => writeln!(
            err,
            "detail_kind: output_error\noutput_operation: {}\noutput_source_kind: {}\noutput_source_message: {}",
            x.operation, x.source_kind, x.source_message
        )?,
        DecodeDiagnosticDetails::FrameHashMismatch(x) => writeln!(
            err,
            "detail_kind: frame_hash_mismatch\noutput_index: {}\nplane: {}\nhas_grain: {}\ncarried_hash: {}\ndecoded_hash: {}",
            x.output_index,
            x.plane.map_or("all", PlaneId::name),
            x.has_grain,
            md5_hex(x.carried),
            md5_hex(x.decoded)
        )?,
        _ => writeln!(err, "detail_kind: unknown")?,
    }
    err.flush()
}

fn md5_hex(hash: [u8; 16]) -> String {
    format!("{:032x}", u128::from_be_bytes(hash))
}

struct DecodeDiagnosticJson<'a>(&'a DecodeDiagnosticReport, DecodeOutputFormat);
impl Serialize for DecodeDiagnosticJson<'_> {
    fn serialize<S: Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        let (d, mut m) = (&self.0.diagnostic, ser.serialize_map(None)?);
        ser_kv!(m; "rule_id" => d.rule_id, "severity" => d.severity.as_str(), "spec_section" => d.spec_section.unwrap_or_default(), "message" => d.message, "output_format" => self.1.as_str());
        match &self.0.details {
            DecodeDiagnosticDetails::MalformedSource(x) => {
                ser_kv!(m; "detail_kind" => "malformed_source", "source_issue_kind" => x.source_issue_kind);
                ser_opt!(m; "parser_rule_id" => x.parser_rule_id);
                ser_kv!(m; "parser_message" => &x.parser_message);
                ser_opt!(m; "byte_offset" => x.byte_offset, "ivf_frame_index" => x.frame_index);
            }
            DecodeDiagnosticDetails::ResourceLimit(x) => {
                ser_kv!(m; "detail_kind" => "resource_limit", "limit_name" => x.limit_name);
                ser_opt!(m; "limit" => x.limit, "actual" => x.actual);
                ser_kv!(m; "unit" => x.unit);
            }
            DecodeDiagnosticDetails::UnsupportedStructure(x) => {
                ser_kv!(m; "detail_kind" => "unsupported_structure", "unsupported_reason" => x.unsupported_reason, "obu_type" => x.obu_type, "byte_offset" => x.byte_offset);
            }
            DecodeDiagnosticDetails::UnsupportedFeature(x) => {
                ser_kv!(m; "detail_kind" => "unsupported_feature", "unsupported_reason" => x.unsupported_reason);
                ser_opt!(m; "byte_offset" => x.byte_offset);
            }
            DecodeDiagnosticDetails::OutputError(x) => {
                ser_kv!(m; "detail_kind" => "output_error", "output_operation" => x.operation, "output_source_kind" => x.source_kind, "output_source_message" => &x.source_message);
            }
            DecodeDiagnosticDetails::FrameHashMismatch(x) => {
                ser_kv!(m; "detail_kind" => "frame_hash_mismatch", "output_index" => x.output_index, "plane" => x.plane.map_or("all", PlaneId::name), "has_grain" => x.has_grain, "carried_hash" => md5_hex(x.carried), "decoded_hash" => md5_hex(x.decoded));
            }
            _ => m.serialize_entry("detail_kind", "unknown")?,
        }
        m.end()
    }
}

/// Finds how many output pictures one second of the video has.
#[derive(Default)]
struct PictureRate {
    first_layer: Option<(ExtendedLayerId, EmbeddedLayerId)>,
    /// Pictures of all layers and of the first layer.
    pictures: (u64, u64),
    last_pts: Option<i64>,
    /// Smallest distance of two timestamps, which is one frame at a constant frame rate.
    step: Option<u64>,
}

impl PictureRate {
    /// Counts `picture`. The rate is `given`, else from the timing info, else from the timestamps.
    fn add(&mut self, picture: &OutputPictureEvent, given: Option<(u32, u32)>) -> Option<f64> {
        let layer = (picture.extended_layer_id, picture.embedded_layer_id);
        self.pictures.0 += 1;
        self.pictures.1 += u64::from(*self.first_layer.get_or_insert(layer) == layer);
        if let Some((pts, _)) = picture.timestamp {
            let distance = self.last_pts.replace(pts).map(|last| last.abs_diff(pts));
            self.step = distance
                .into_iter()
                .chain(self.step)
                .filter(|&d| d > 0)
                .min();
        }
        let ratio = |(numerator, denominator)| f64::from(numerator) / f64::from(denominator);
        given
            .or(picture.frame_rate)
            .map(ratio)
            .or_else(|| Some(ratio(picture.timestamp?.1) / self.step? as f64))
            .map(|rate| rate * self.pictures.0 as f64 / self.pictures.1 as f64)
            .filter(|rate| rate.is_normal())
    }
}

/// Gives `meter` the numbers of each output picture of `input`.
fn picture_observer(
    meter: &Meter,
    args: &DecodeArgs,
    input: &File,
    ctx: &DecodeContext,
) -> impl Fn(OutputPictureEvent) + Send + Sync + 'static {
    let file = input.metadata().ok().filter(fs::Metadata::is_file);
    let size = file.map(|file| file.len() as f64);
    let given_rate = args
        .frame_rate
        .map(|rate| (rate.numerator(), rate.denominator()));
    let name = args.input.display().to_string();
    let machine = format!("{} threads, {}", ctx.threads(), ctx.selected_backend());
    let total = args.limit.map(NonZeroU64::get);
    let (shared, video) = (meter.shared(), Mutex::new(PictureRate::default()));
    move |picture| {
        let mut video = video.lock().unwrap_or_else(PoisonError::into_inner);
        let state = &mut *shared.lock();
        let status = &mut state.status;
        status.total = total;
        status.frames += 1;
        status.bytes = status.bytes.max(picture.input_end);
        status.input_done = size.map(|size| status.bytes as f64 / size);
        status.rate = video.add(&picture, given_rate);
        if status.frames == 1 {
            let rate = status
                .rate
                .map_or_else(String::new, |rate| format!(" {rate:.2} fps"));
            state.notes.push(format!(
                "{name}: {}x{} {} {}-bit{rate}, {machine}",
                picture.width,
                picture.height,
                picture.pixel_format.as_str(),
                picture.bit_depth.bits(),
            ));
        }
    }
}

pub(crate) fn run(args: &DecodeArgs) -> Result<ExitCode> {
    let fmt = args.output_format.unwrap_or(DecodeOutputFormat::Y4m);
    if args.frame_rate.is_some() && fmt != DecodeOutputFormat::Y4m {
        anyhow::bail!("--frame-rate is only valid with Y4M output");
    }
    if args.output.is_some() && matches!(fmt, DecodeOutputFormat::Hash | DecodeOutputFormat::Null) {
        anyhow::bail!("-o cannot be used with hash or null");
    }
    if let (Ok(input), Some(Ok(output))) = (
        fs::canonicalize(&args.input),
        args.output.as_deref().map(fs::canonicalize),
    ) && input == output
        && input.is_file()
    {
        anyhow::bail!("the input and output are the same file");
    }
    let options = DecodeOptions::default()
        .with_output_frame_limit(args.limit)
        .with_y4m_frame_rate_override(args.frame_rate)
        .with_skip_film_grain(args.skip_film_grain)
        .with_verify_frame_hashes(args.verify)
        .with_temporal_layer_selection(
            args.temporal_layer
                .or(args.temporal_output_mask)
                .unwrap_or_default(),
        )
        .with_embedded_layer_selection(
            args.embedded_layer
                .or(args.embedded_output_mask)
                .unwrap_or_default(),
        )
        .with_extended_layer_selection(
            args.extended_layer
                .or(args.extended_output_mask)
                .unwrap_or_default(),
        )
        .with_operating_point_selection(args.operating_point.unwrap_or_default());
    let input = File::open(&args.input)
        .map(BufReader::new)
        .with_context(|| format!("failed to read input file: {}", args.input.display()))?;
    let mut ctx = DecodeContext::new(
        DecodeRuntimeConfig::new(args.threads).with_frame_delay(args.frame_delay),
    )?;
    if !args.external_atlas.is_empty() {
        ctx = ctx.with_external_atlases(read_external_atlases(&args.external_atlas)?);
    }
    let output = args.output.as_deref();
    let to_stdout = output.is_some_and(is_stdout_path);
    let meter = Meter::start(args.progress, to_stdout, "decode")?;
    let progress = meter
        .as_ref()
        .map(|meter| picture_observer(meter, args, input.get_ref(), &ctx));
    let checks = args.verify.then(Arc::<Mutex<BTreeMap<&str, u64>>>::default);
    if progress.is_some() || checks.is_some() {
        let checks = checks.clone();
        ctx = ctx.with_output_observer(move |picture| {
            if let Some(checks) = &checks {
                let mut checks = checks.lock().unwrap_or_else(PoisonError::into_inner);
                let check = picture.frame_hash.map_or("no_hash", FrameHashCheck::as_str);
                *checks.entry(check).or_default() += 1;
            }
            if let Some(progress) = &progress {
                progress(picture);
            }
        });
    }
    let mut hashes = None;
    let result = match (fmt, output) {
        (DecodeOutputFormat::Null, _) => ctx
            .decode_discard_reader(input, options)
            .map_err(RunError::Decode),
        (DecodeOutputFormat::Hash, _) => {
            let be = ctx.simd_backend();
            ctx.decode_frame_report_reader(input, options, |f| hash::digest(be, f))
                .map(|report| hashes = Some(report))
                .map_err(RunError::Decode)
        }
        (DecodeOutputFormat::Raw, Some(p)) if cfg!(unix) && p == Path::new("/dev/null") => ctx
            .decode_discard_reader(input, options)
            .map_err(RunError::Decode),
        (DecodeOutputFormat::Raw, Some(p)) => publish_output(p, Artifact::Raw, &options, |w, o| {
            ctx.decode_raw_reader(input, o, w)
        }),
        (DecodeOutputFormat::Y4m, Some(p)) => publish_output(p, Artifact::Y4m, &options, |w, o| {
            ctx.decode_y4m_reader(input, o, w)
        }),
        (DecodeOutputFormat::Y4m | DecodeOutputFormat::Raw, None) => {
            anyhow::bail!("decode output target was not resolved")
        }
    };
    if let Some(meter) = meter {
        meter.finish(result.is_ok());
    }
    let Err(error) = result else {
        if let Some(checks) = checks {
            let mut checks = checks.lock().unwrap_or_else(PoisonError::into_inner);
            let frames: u64 = checks.values().sum();
            let verified = checks.remove(FrameHashCheck::Verified.as_str());
            let verified = verified.unwrap_or(0);
            let mut line = vec![format!(
                "verified the hashes of {verified} of {frames} output frames"
            )];
            line.extend(checks.iter().map(|(reason, frames)| {
                format!("{frames} not checked ({})", reason.replace('_', " "))
            }));
            eprintln!("{}", line.join("; "));
        }
        if let Some(report) = &hashes {
            hash::render(report, args.json)?;
        }
        return Ok(ExitCode::SUCCESS);
    };
    let report = match &error {
        RunError::Decode(DecodeError::Input { source }) => anyhow::bail!(
            "failed to read input file: {}: {source}",
            args.input.display()
        ),
        RunError::Decode(error) => DecodeDiagnosticReport::from_decode_error(error)
            .ok_or_else(|| anyhow::anyhow!("failed to plan decode input: {error}"))?,
        RunError::OutputFile(error) => {
            DecodeDiagnosticReport::output_error(DecodeOutputErrorDetails {
                operation: error.operation,
                source_kind: "io",
                source_message: error.source.to_string(),
            })
        }
    };
    if args.json {
        let to_err = matches!(fmt, DecodeOutputFormat::Y4m | DecodeOutputFormat::Raw) && to_stdout;
        let mut out: BufWriter<Box<dyn io::Write>> = BufWriter::new(if to_err {
            Box::new(io::stderr().lock())
        } else {
            Box::new(io::stdout().lock())
        });
        serde_json::to_writer_pretty(&mut out, &DecodeDiagnosticJson(&report, fmt))
            .context("failed to serialize decode diagnostic")?;
        writeln!(out)?;
        out.flush()?;
    } else {
        render_text_diagnostic(&report, fmt)?;
    }
    Ok(ExitCode::from(1))
}

/// A failed operation on the output file.
#[derive(Debug)]
struct OutputFileError {
    operation: &'static str,
    source: io::Error,
}

impl core::fmt::Display for OutputFileError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let (operation, source) = (self.operation, &self.source);
        write!(f, "decode output failed: {operation} failed: {source}")
    }
}

impl core::error::Error for OutputFileError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        Some(&self.source)
    }
}

enum RunError {
    Decode(DecodeError),
    OutputFile(OutputFileError),
}

impl From<OutputFileError> for RunError {
    fn from(error: OutputFileError) -> Self {
        Self::OutputFile(error)
    }
}

/// The kind of samples an output file holds.
#[derive(Clone, Copy)]
enum Artifact {
    Y4m,
    Raw,
}

/// One operation on an output file.
#[derive(Clone, Copy)]
enum Step {
    WriteStream,
    ResolvePath,
    CreateTemp,
    WriteTemp,
    FlushTemp,
    SyncTemp,
    Rename,
    CleanupTemp,
}

impl Artifact {
    const fn label(self) -> &'static str {
        match self {
            Self::Y4m => "Y4M",
            Self::Raw => "raw",
        }
    }

    const fn error(self, step: Step, source: io::Error) -> OutputFileError {
        let (y4m, raw) = match step {
            Step::WriteStream => ("write_y4m_stream", "write_raw_stream"),
            Step::ResolvePath => ("resolve_y4m_output_path", "resolve_raw_output_path"),
            Step::CreateTemp => ("create_y4m_temp_file", "create_raw_temp_file"),
            Step::WriteTemp => ("write_y4m_temp_file", "write_raw_temp_file"),
            Step::FlushTemp => ("flush_y4m_temp_file", "flush_raw_temp_file"),
            Step::SyncTemp => ("sync_y4m_temp_file", "sync_raw_temp_file"),
            Step::Rename => ("rename_y4m_output", "rename_raw_output"),
            Step::CleanupTemp => ("cleanup_y4m_temp_file", "cleanup_raw_temp_file"),
        };
        let operation = match self {
            Self::Y4m => y4m,
            Self::Raw => raw,
        };
        OutputFileError { operation, source }
    }
}

fn publish_output(
    path: &Path,
    artifact: Artifact,
    options: &DecodeOptions,
    write: impl FnOnce(
        &mut (dyn io::Write + Send),
        DecodeOptions,
    ) -> core::result::Result<(), DecodeError>,
) -> core::result::Result<(), RunError> {
    publish_output_with(
        path,
        artifact,
        |w, indep| write(w, options.with_independent_input(indep)).map_err(RunError::Decode),
        |e| {
            let source = match e {
                RunError::OutputFile(e) => &e.source,
                RunError::Decode(DecodeError::Output {
                    source: DecodeOutputError::Io { source, .. },
                }) => source,
                RunError::Decode(_) => return false,
            };
            source.kind() == io::ErrorKind::BrokenPipe
        },
    )
}

pub(super) fn publish_composite(
    path: &Path,
    write: impl FnOnce(&mut (dyn io::Write + Send)) -> Result<()>,
) -> Result<()> {
    publish_output_with(
        path,
        Artifact::Raw,
        |w, _| write(w),
        |e| {
            e.chain().any(|c| {
                c.downcast_ref::<io::Error>()
                    .is_some_and(|io| io.kind() == io::ErrorKind::BrokenPipe)
            })
        },
    )
}

fn publish_output_with<E: From<OutputFileError>>(
    path: &Path,
    artifact: Artifact,
    write: impl FnOnce(&mut (dyn io::Write + Send), bool) -> Result<(), E>,
    ignore_err: impl FnOnce(&E) -> bool,
) -> Result<(), E> {
    if is_stdout_path(path) {
        return write_stream_output(io::stdout(), artifact, write, ignore_err);
    }
    let existing = fs::metadata(path).ok().filter(|m| !m.is_dir());
    if existing.as_ref().is_some_and(|m| !m.is_file()) {
        let f = OpenOptions::new()
            .write(true)
            .open(path)
            .map_err(|s| artifact.error(Step::WriteStream, s))?;
        return write_stream_output(f, artifact, write, ignore_err);
    }
    let resolved = (existing.is_some() || path.is_symlink())
        .then(|| fs::canonicalize(path))
        .transpose()
        .map_err(|s| artifact.error(Step::ResolvePath, s))?;
    let path = resolved.as_deref().unwrap_or(path);
    let final_name = path.file_name().filter(|n| !n.is_empty()).ok_or_else(|| {
        let label = artifact.label();
        artifact.error(
            Step::ResolvePath,
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{label} output path must include a file name"),
            ),
        )
    })?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut output = AtomicOutput {
        parent,
        final_name,
        permissions: existing.map(|m| m.permissions()),
        artifact,
        temp: None,
        write_error: None,
    };
    if let Err(err) = write(&mut output, true) {
        let err = output.write_error.map_or(err, E::from);
        if let Some((f, p)) = output.temp {
            drop(f);
            return Err(cleanup_temp_file(&p, artifact, err));
        }
        return Err(err);
    }
    output.finish().map_err(E::from)
}

struct AtomicOutput<'a> {
    parent: &'a Path,
    final_name: &'a OsStr,
    permissions: Option<fs::Permissions>,
    artifact: Artifact,
    temp: Option<(BufWriter<File>, PathBuf)>,
    write_error: Option<OutputFileError>,
}

impl AtomicOutput<'_> {
    fn create_temp(&self) -> Result<(BufWriter<File>, PathBuf), OutputFileError> {
        let nonce = OUTPUT_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let label = self.artifact.label();
        let temp_label = label.to_ascii_lowercase();
        let mut last_collision = None;
        for attempt in 0..64 {
            let name: OsString = format!(
                ".splot-decode-{temp_label}-{}-{nonce}-{attempt}.tmp",
                std::process::id()
            )
            .into();
            if name == self.final_name {
                continue;
            }
            let path = self.parent.join(name);
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(f) => {
                    if let Some(permissions) = self.permissions.clone()
                        && let Err(s) = f.set_permissions(permissions)
                    {
                        let err = self.artifact.error(Step::CreateTemp, s);
                        return Err(cleanup_temp_file(&path, self.artifact, err));
                    }
                    return Ok((BufWriter::new(f), path));
                }
                Err(s) if s.kind() == io::ErrorKind::AlreadyExists => last_collision = Some(s),
                Err(s) => return Err(self.artifact.error(Step::CreateTemp, s)),
            }
        }
        Err(self.artifact.error(
            Step::CreateTemp,
            last_collision.unwrap_or_else(|| {
                io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("could not allocate a unique {label} temporary output name"),
                )
            }),
        ))
    }
    fn open(&mut self) -> Result<&mut BufWriter<File>, OutputFileError> {
        let (file, _) = match self.temp {
            Some(ref mut t) => t,
            None => self.temp.insert(self.create_temp()?),
        };
        Ok(file)
    }
    fn io_op<T>(
        &mut self,
        step: Step,
        f: impl FnOnce(&mut BufWriter<File>) -> io::Result<T>,
    ) -> io::Result<T> {
        let artifact = self.artifact;
        self.open()
            .and_then(|w| f(w).map_err(|s| artifact.error(step, s)))
            .map_err(|err| {
                let msg = err.to_string();
                self.write_error = Some(err);
                io::Error::other(msg)
            })
    }
    fn finish(self) -> Result<(), OutputFileError> {
        let (mut file, path) = match self.temp {
            Some(t) => t,
            None => self.create_temp()?,
        };
        let res = file
            .flush()
            .map_err(|s| self.artifact.error(Step::FlushTemp, s))
            .and_then(|()| {
                file.get_ref()
                    .sync_all()
                    .map_err(|s| self.artifact.error(Step::SyncTemp, s))
            });
        drop(file);
        res.and_then(|()| {
            fs::rename(&path, self.parent.join(self.final_name))
                .map_err(|s| self.artifact.error(Step::Rename, s))
        })
        .map_err(|e| cleanup_temp_file(&path, self.artifact, e))?;
        if let Ok(dir) = File::open(self.parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    }
}

impl io::Write for AtomicOutput<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.io_op(Step::WriteTemp, |f| f.write(bytes))
    }
    fn flush(&mut self) -> io::Result<()> {
        self.io_op(Step::FlushTemp, io::Write::flush)
    }
}

fn write_stream_output<E: From<OutputFileError>>(
    output: impl io::Write + Send,
    artifact: Artifact,
    write: impl FnOnce(&mut (dyn io::Write + Send), bool) -> Result<(), E>,
    ignore_err: impl FnOnce(&E) -> bool,
) -> Result<(), E> {
    let mut out = BufWriter::new(output);
    match write(&mut out, false).and_then(|()| {
        out.flush()
            .map_err(|s| E::from(artifact.error(Step::WriteStream, s)))
    }) {
        Err(e) if ignore_err(&e) => Ok(()),
        r => r,
    }
}

fn is_stdout_path(path: &Path) -> bool {
    matches!(path.to_str(), Some("-" | "/dev/stdout"))
}

fn cleanup_temp_file<E: From<OutputFileError>>(path: &Path, artifact: Artifact, err: E) -> E {
    match fs::remove_file(path) {
        Ok(()) => err,
        Err(s) if s.kind() == io::ErrorKind::NotFound => err,
        Err(s) => artifact.error(Step::CleanupTemp, s).into(),
    }
}

pub(super) fn read_external_atlases(paths: &[PathBuf]) -> Result<ExternalAtlases> {
    let (mut atlases, mut bytes) = (ExternalAtlases::default(), Vec::new());
    for path in paths {
        bytes.clear();
        File::open(path)
            .and_then(|f| {
                f.take(DEFAULT_MAX_UNIT_BYTES as u64 + 1)
                    .read_to_end(&mut bytes)
            })
            .with_context(|| format!("Cannot read external atlas {}", path.display()))?;
        anyhow::ensure!(
            bytes.len() <= DEFAULT_MAX_UNIT_BYTES,
            "External atlas {} exceeds the unit size limit of {DEFAULT_MAX_UNIT_BYTES} bytes.",
            path.display()
        );
        atlases
            .insert(&bytes, ByteOffset::new(0))
            .with_context(|| format!("Invalid external atlas {}", path.display()))?;
    }
    Ok(atlases)
}
