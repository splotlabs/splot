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
use clap::Error;
use splot_core::headers::atlas_segment::AtlasModeInfo;
use splot_core::stream_reader::TemporalUnitReader;
use splot_decode::{
    AtlasCompositor, AtlasLayout, AtlasResamplingFilter, DataProps, DecodeLimitThreshold,
    DecodeLimits, Decoder, DecoderSettings, Picture, PictureSamples, PlaneId, SendStatus,
    ThreadCount,
};

use super::arg_spec::{Kind, Spec, arg_spec, impl_spec_args};

const REORDER_WINDOW: usize = 32;

/// Arguments for optional atlas presentation.
pub(crate) struct ComposeArgs {
    input: PathBuf,
    output: PathBuf,
    external_atlas: Vec<PathBuf>,
    atlas_id: Option<u8>,
    filter: AtlasResamplingFilter,
    threads: ThreadCount,
    max_bytes: NonZeroU64,
}

const COMPOSE_SPECS: &[Spec] = &[
    arg_spec!("input", "Input AV2 stream in Annex B or IVF format", value_name: Some("INPUT"), required: true, kind: Kind::PositionalPath),
    arg_spec!("output", "Write the raw composite planes to this file. Use '-' for standard output", short: Some('o'), value_name: Some("OUTPUT"), required: true, kind: Kind::Path),
    arg_spec!("external-atlas", "Supply one length-framed atlas OBU from this file. Repeat for additional atlases", value_name: Some("FILE"), kind: Kind::ManyPath),
    arg_spec!("atlas-id", "Select a global atlas by ID when several layouts apply to the same picture", value_name: Some("ATLAS_ID"), kind: Kind::Range(0, 7)),
    arg_spec!("filter", "Select the presentation resampling filter (any pic-scale ResamplingFunction name such as nearest, bilinear, lanczos3 [alias: lanczos], spline36, mitchell-netravalli, or catmull-rom)", value_name: Some("FILTER"), default: Some("nearest"), kind: Kind::Check(|v| v.parse::<AtlasResamplingFilter>().map(drop).map_err(|e| e.to_string()))),
    arg_spec!("threads", "Set the number of decoder threads", value_name: Some("THREADS"), default: Some("auto"), kind: Kind::Check(|v| v.parse::<ThreadCount>().map(drop).map_err(|e| e.to_string()))),
    arg_spec!("max-bytes", "Set separate byte limits for one decoded frame, all pending pictures, and the compositor workspace (canvas, temporaries, scratch, and filter plans). The compositor accepts pictures within a window of 32 input temporal units", value_name: Some("MAX_BYTES"), default: Some("268435456"), kind: Kind::NonZeroU64),
];

impl_spec_args!(ComposeArgs, COMPOSE_SPECS, |cmd| cmd, |m| {
    let miss = || Error::new(clap::error::ErrorKind::MissingRequiredArgument);
    Ok(Self {
        input: m.path("input").ok_or_else(miss)?,
        output: m.path("output").ok_or_else(miss)?,
        external_atlas: m.paths("external-atlas"),
        atlas_id: m.opt("atlas-id"),
        filter: m.opt("filter").unwrap_or(AtlasResamplingFilter::NEAREST),
        threads: m.opt("threads").unwrap_or(ThreadCount::Auto),
        max_bytes: m.opt("max-bytes").unwrap_or(NonZeroU64::MIN),
    })
});

pub(crate) fn run(args: &ComposeArgs) -> Result<ExitCode> {
    let input = File::open(&args.input)
        .with_context(|| format!("Cannot open {}.", args.input.display()))?;
    let mut units = TemporalUnitReader::new(BufReader::new(input));
    let limits = DecodeLimits::default()
        .with_max_decoded_frame_bytes(DecodeLimitThreshold::Max(args.max_bytes.get()));
    let mut decoder = Decoder::new_with_external_atlases(
        DecoderSettings::default()
            .with_threads(args.threads)
            .with_limits(limits),
        super::decode::read_external_atlases(&args.external_atlas)?,
    )?;
    let mut output = CompositeOutput::new(
        AtlasCompositor::new(limits).with_resampling_filter(args.filter),
        args.atlas_id,
        args.max_bytes.get(),
    );
    super::decode::publish_composite(&args.output, |writer| {
        while let Some(unit) = units.next_temporal_unit()? {
            let index = u64::try_from(unit.index)?;
            let pts = i64::try_from(unit.pts.unwrap_or(index))
                .context("The presentation timestamp exceeds the signed 64-bit range.")?;
            let props = DataProps::default().with_pts(pts).with_user_data(index);
            while decoder.send_data(unit.bytes, props)? == SendStatus::Full {
                if let Some(pic) = decoder.get_picture()? {
                    output.push(pic, writer)?;
                }
            }
            if index == 0 && units.ivf_header().is_some_and(|h| h.fourcc != *b"AV02") {
                bail!("The IVF input must contain AV2.");
            }
        }
        if let Some(w) = units.ivf_warning() {
            bail!("Invalid IVF input. {w}");
        }
        decoder.drain();
        while let Some(pic) = decoder.get_picture()? {
            output.push(pic, writer)?;
        }
        if let Some(g) = output.pending.front() {
            bail!("Temporal unit {} lacks one or more atlas pictures.", g.unit);
        }
        ensure!(
            output.completed.iter().any(Option::is_some),
            "The stream has no multistream atlas to compose."
        );
        Ok(())
    })?;
    Ok(ExitCode::SUCCESS)
}

struct Group {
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
    pending: VecDeque<Group>,
    retained_bytes: u64,
    max_bytes: u64,
    completed: [Option<u64>; REORDER_WINDOW],
    latest_unit: u64,
}

impl CompositeOutput {
    fn new(compositor: AtlasCompositor, atlas_id: Option<u8>, max_bytes: u64) -> Self {
        Self {
            compositor,
            atlas_id,
            pending: VecDeque::new(),
            retained_bytes: 0,
            max_bytes,
            completed: [None; REORDER_WINDOW],
            latest_unit: 0,
        }
    }
    fn push(&mut self, picture: Picture, writer: &mut dyn Write) -> Result<()> {
        let mut candidates = picture
            .atlas_associations()
            .iter()
            .filter(|a| a.scope.is_global() && self.atlas_id.is_none_or(|id| a.atlas_id == id))
            .filter_map(|a| {
                let Some(layout) = &a.layout else {
                    return Some(Err(anyhow::anyhow!(
                        "Global atlas {} is unavailable.",
                        a.atlas_id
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
            .fold(0u32, |m, s| m | 1 << s.input_stream_id);
        let layer = picture.extended_layer_id().get();
        let layer_bit = 1u32 << layer;
        if required & layer_bit == 0 {
            return Ok(());
        }
        let DataProps {
            user_data: unit,
            pts,
            ..
        } = picture.props();
        self.latest_unit = self.latest_unit.max(unit);
        let oldest = self.latest_unit.saturating_sub(REORDER_WINDOW as u64 - 1);
        ensure!(
            unit >= oldest && self.pending.iter().all(|g| g.unit >= oldest),
            "Pictures exceed the reorder window of {REORDER_WINDOW} temporal units."
        );
        ensure!(
            !self.completed.contains(&Some(unit)),
            "Temporal unit {unit} has an additional picture after composition."
        );
        let group = if let Some(i) = self.pending.iter().position(|g| g.unit == unit) {
            &mut self.pending[i]
        } else {
            self.pending.push_back_mut(Group {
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
        let bytes: u64 = [PlaneId::Y, PlaneId::U, PlaneId::V]
            .into_iter()
            .filter_map(|id| picture.plane(id))
            .map(|p| match p {
                PictureSamples::Eight(p) => size_of_val(p.samples()) as u64,
                PictureSamples::Ten(p) => size_of_val(p.samples()) as u64,
            })
            .sum();
        ensure!(
            bytes <= self.max_bytes - self.retained_bytes,
            "Pending atlas pictures exceed the storage limit of {} bytes.",
            self.max_bytes
        );
        self.retained_bytes += bytes;
        group.bytes += bytes;
        group.received |= layer_bit;
        let backend = picture.simd_backend();
        group.pictures.push(picture);
        while self
            .pending
            .front()
            .is_some_and(|g| g.required == g.received)
        {
            let Some(g) = self.pending.pop_front() else {
                break;
            };
            let pics: Vec<_> = g.pictures.iter().collect();
            self.compositor
                .compose(&g.layout, g.pts, &pics)?
                .write_raw(backend, writer)?;
            self.retained_bytes -= g.bytes;
            self.completed[(g.unit % REORDER_WINDOW as u64) as usize] = Some(g.unit);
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
        let mut tu_reader = TemporalUnitReader::new(&stream[..]);
        let first = tu_reader
            .next_temporal_unit()?
            .context("Missing first temporal unit")?;
        let decode_first = || -> Result<Decoder> {
            let mut d =
                Decoder::new(DecoderSettings::default().with_threads(ThreadCount::from(1usize)))?;
            assert_eq!(
                d.send_data(
                    first.bytes,
                    DataProps::default().with_pts(0).with_user_data(0)
                )?,
                SendStatus::Accepted
            );
            d.drain();
            Ok(d)
        };
        let mut output =
            CompositeOutput::new(AtlasCompositor::new(DecodeLimits::default()), None, 1 << 20);
        let (mut raw, mut dec) = (Vec::new(), decode_first()?);
        while let Some(p) = dec.get_picture()? {
            output.push(p, &mut raw)?;
        }
        assert_eq!(raw.len(), 144 * 64 * 3 / 2);
        let extra = decode_first()?
            .get_picture()?
            .context("Missing repeated picture")?;
        assert!(
            output.push(extra, &mut raw).unwrap_err().to_string()
                == "Temporal unit 0 has an additional picture after composition."
                && raw.len() == 144 * 64 * 3 / 2
        );
        Ok(())
    }
}
