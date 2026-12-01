// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Explicit multistream atlas presentation (AV2 Annex D).

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufReader, Write};
use std::num::NonZeroU64;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Context as _, Result, bail, ensure};
use clap::{Args, ValueEnum};
use splot_core::headers::atlas_segment::AtlasModeInfo;
use splot_core::stream_reader::TemporalUnitReader;
use splot_decode::{
    AtlasCompositor, AtlasLayout, AtlasResamplingFilter, DataProps, DecodeLimitThreshold,
    DecodeLimits, Decoder, DecoderSettings, Picture, PictureSamples, PlaneId, SendStatus,
    ThreadCount,
};

const REORDER_WINDOW: usize = 32;

/// Selectable atlas presentation resampling filter.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
enum FilterArg {
    /// Nearest-neighbor floor mapping (default).
    #[default]
    Nearest,
    /// Separable triangle filter with downscale antialiasing.
    Bilinear,
    /// Separable Lanczos windowed sinc filter with normalized radius 3.
    #[value(alias = "lanczos")]
    Lanczos3,
}

impl From<FilterArg> for AtlasResamplingFilter {
    fn from(value: FilterArg) -> Self {
        match value {
            FilterArg::Nearest => Self::Nearest,
            FilterArg::Bilinear => Self::Bilinear,
            FilterArg::Lanczos3 => Self::Lanczos3,
        }
    }
}

/// Arguments for optional atlas presentation.
#[derive(Args, Debug)]
pub(crate) struct ComposeArgs {
    /// Input AV2 stream in Annex B or IVF format.
    input: PathBuf,
    /// Write the raw composite planes to this file. Use '-' for standard output.
    #[arg(short, long)]
    output: PathBuf,
    /// Supply one length-framed atlas OBU from this file. Repeat for additional atlases.
    #[arg(long, value_name = "FILE")]
    external_atlas: Vec<PathBuf>,
    /// Select a global atlas by ID when several layouts apply to the same picture.
    #[arg(long, value_parser = clap::value_parser!(u8).range(0..=7))]
    atlas_id: Option<u8>,
    /// Select the presentation resampling filter (lanczos3 uses radius 3; alias: lanczos).
    #[arg(long, value_enum, default_value_t = FilterArg::Nearest)]
    filter: FilterArg,
    /// Set the number of decoder threads.
    #[arg(long, default_value_t = ThreadCount::Auto)]
    threads: ThreadCount,
    /// Set separate byte limits for one decoded frame, all pending pictures, and the compositor
    /// workspace (canvas, temporaries, scratch, and filter plans). The compositor accepts pictures
    /// within a window of 32 input temporal units.
    #[arg(long, default_value = "268435456")]
    max_bytes: NonZeroU64,
}

pub(crate) fn run(args: &ComposeArgs) -> Result<ExitCode> {
    let input = File::open(&args.input)
        .with_context(|| format!("Cannot open {}.", args.input.display()))?;
    let mut units = TemporalUnitReader::new(BufReader::new(input));
    let byte_limit = DecodeLimitThreshold::Max(args.max_bytes.get());
    let limits = DecodeLimits::default().with_max_decoded_frame_bytes(byte_limit);
    let mut decoder = Decoder::new_with_external_atlases(
        DecoderSettings::default()
            .with_threads(args.threads)
            .with_limits(limits),
        super::decode::read_external_atlases(&args.external_atlas)?,
    )?;
    let mut output = CompositeOutput {
        compositor: AtlasCompositor::new(limits).with_resampling_filter(args.filter.into()),
        atlas_id: args.atlas_id,
        pending: VecDeque::new(),
        retained_bytes: 0,
        max_bytes: args.max_bytes.get(),
        completed: [None; REORDER_WINDOW],
        latest_unit: 0,
    };
    super::decode::publish_composite(&args.output, |writer| {
        while let Some(unit) = units.next_temporal_unit()? {
            let index = u64::try_from(unit.index)?;
            let pts = i64::try_from(unit.pts.unwrap_or(index))
                .context("The presentation timestamp exceeds the signed 64-bit range.")?;
            let props = DataProps::default().with_pts(pts).with_user_data(index);
            while decoder.send_data(unit.bytes, props)? == SendStatus::Full {
                if let Some(picture) = decoder.get_picture()? {
                    output.push(picture, writer)?;
                }
            }
            if index == 0
                && units
                    .ivf_header()
                    .is_some_and(|header| header.fourcc != *b"AV02")
            {
                bail!("The IVF input must contain AV2.");
            }
        }
        if let Some(warning) = units.ivf_warning() {
            bail!("Invalid IVF input. {warning}");
        }
        decoder.drain();
        while let Some(picture) = decoder.get_picture()? {
            output.push(picture, writer)?;
        }
        if let Some(group) = output.pending.front() {
            bail!(
                "Temporal unit {} lacks one or more atlas pictures.",
                group.unit
            );
        }
        ensure!(
            output.completed.iter().any(Option::is_some),
            "The stream has no multistream atlas to compose."
        );
        Ok(())
    })?;
    Ok(ExitCode::SUCCESS)
}

struct PresentationGroup {
    unit: u64,
    pts: i64,
    layout: Arc<AtlasLayout>,
    required: u32,
    received: u32,
    bytes: u64,
    pictures: Vec<Picture>,
}

struct CompositeOutput {
    compositor: AtlasCompositor,
    atlas_id: Option<u8>,
    pending: VecDeque<PresentationGroup>,
    retained_bytes: u64,
    max_bytes: u64,
    completed: [Option<u64>; REORDER_WINDOW],
    latest_unit: u64,
}

impl CompositeOutput {
    fn push(&mut self, picture: Picture, writer: &mut dyn Write) -> Result<()> {
        let mut candidates = picture
            .atlas_associations()
            .iter()
            .filter(|a| a.scope.is_global() && self.atlas_id.is_none_or(|id| a.atlas_id == id))
            .filter_map(|association| {
                let Some(layout) = &association.layout else {
                    return Some(Err(anyhow::anyhow!(
                        "Global atlas {} is unavailable.",
                        association.atlas_id
                    )));
                };
                match &layout.atlas.mode_info {
                    AtlasModeInfo::Multistream(info) | AtlasModeInfo::MultistreamAlpha(info) => {
                        Some(Ok((layout, info)))
                    }
                    _ if self.atlas_id.is_some() => Some(Err(anyhow::anyhow!(
                        "Only multistream atlas modes 3 and 4 support composition."
                    ))),
                    _ => None,
                }
            });
        let Some((layout, info)) = candidates.next().transpose()? else {
            return Ok(());
        };
        ensure!(
            candidates.next().is_none(),
            "Several global atlases apply to this picture. Select one with --atlas-id."
        );
        let required = info
            .segments
            .iter()
            .fold(0u32, |mask, segment| mask | 1 << segment.input_stream_id);
        let layer = picture.extended_layer_id().get();
        let layer_bit = 1u32 << layer;
        if required & layer_bit == 0 {
            return Ok(());
        }
        let props = picture.props();
        let (unit, pts) = (props.user_data, props.pts);
        self.latest_unit = self.latest_unit.max(unit);
        let oldest = self.latest_unit.saturating_sub(REORDER_WINDOW as u64 - 1);
        ensure!(
            unit >= oldest && self.pending.iter().all(|group| group.unit >= oldest),
            "Pictures exceed the reorder window of {REORDER_WINDOW} temporal units."
        );
        ensure!(
            !self.completed.contains(&Some(unit)),
            "Temporal unit {unit} has an additional picture after composition."
        );
        let group = if let Some(index) = self.pending.iter().position(|group| group.unit == unit) {
            &mut self.pending[index]
        } else {
            self.pending.push_back_mut(PresentationGroup {
                unit,
                pts,
                layout: Arc::clone(layout),
                required,
                received: 0,
                bytes: 0,
                pictures: Vec::with_capacity(info.segments.len()),
            })
        };
        ensure!(
            Arc::ptr_eq(&group.layout, layout),
            "Temporal unit {unit} contains different global atlas layouts."
        );
        ensure!(
            group.received & layer_bit == 0,
            "Temporal unit {unit} contains multiple pictures for extended layer {layer}."
        );
        let bytes = [PlaneId::Y, PlaneId::U, PlaneId::V]
            .into_iter()
            .filter_map(|id| picture.plane(id))
            .map(|plane| match plane {
                PictureSamples::Eight(plane) => size_of_val(plane.samples()) as u64,
                PictureSamples::Ten(plane) => size_of_val(plane.samples()) as u64,
            })
            .sum::<u64>();
        ensure!(
            bytes <= self.max_bytes - self.retained_bytes,
            "Pending atlas pictures exceed the storage limit of {} bytes.",
            self.max_bytes
        );
        self.retained_bytes += bytes;
        group.bytes += bytes;
        group.received |= layer_bit;
        group.pictures.push(picture);
        while self
            .pending
            .front()
            .is_some_and(|group| group.required == group.received)
        {
            let Some(group) = self.pending.pop_front() else {
                break;
            };
            let pictures: Vec<_> = group.pictures.iter().collect();
            let canvas = self
                .compositor
                .compose(&group.layout, group.pts, &pictures)?;
            canvas.write_raw(writer)?;
            self.retained_bytes -= group.bytes;
            self.completed[(group.unit % REORDER_WINDOW as u64) as usize] = Some(group.unit);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_extra_picture_after_a_completed_atlas_is_rejected() -> Result<()> {
        let stream = include_bytes!(
            "../../../../tests/conformance/vectors/valid/syn-atlas-alpha-paired-8bit.obu"
        );
        let mut units = TemporalUnitReader::new(&stream[..]);
        let first = units
            .next_temporal_unit()?
            .context("Missing first temporal unit")?;
        let decode_first = || -> Result<Decoder> {
            let mut decoder =
                Decoder::new(DecoderSettings::default().with_threads(ThreadCount::from(1usize)))?;
            assert_eq!(
                decoder.send_data(
                    first.bytes,
                    DataProps::default().with_pts(0).with_user_data(0)
                )?,
                SendStatus::Accepted,
            );
            decoder.drain();
            Ok(decoder)
        };
        let mut output = CompositeOutput {
            compositor: AtlasCompositor::new(DecodeLimits::default()),
            atlas_id: None,
            pending: VecDeque::new(),
            retained_bytes: 0,
            max_bytes: 1 << 20,
            completed: [None; REORDER_WINDOW],
            latest_unit: 0,
        };
        let mut raw = Vec::new();
        let mut decoder = decode_first()?;
        while let Some(picture) = decoder.get_picture()? {
            output.push(picture, &mut raw)?;
        }
        let written = raw.len();
        assert_eq!(written, 144 * 64 * 3 / 2);
        let extra = decode_first()?
            .get_picture()?
            .context("Missing repeated picture")?;
        let error = output.push(extra, &mut raw).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Temporal unit 0 has an additional picture after composition."
        );
        assert_eq!(raw.len(), written);
        Ok(())
    }
}
