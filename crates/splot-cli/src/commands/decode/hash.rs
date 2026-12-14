// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! SHA-256 reports for raw intermediate output.

use std::fmt::Write as _;
use std::io::{self, BufWriter, Write as _};

use anyhow::{Context as _, Result};
use serde::ser::SerializeMap as _;
use serde::{Serialize, Serializer};
use sha2::{Digest, Sha256};
use splot_decode::{DecodeFrameReport, DecodeFrameSummary, PictureFrame};

use crate::commands::atlas::PictureAtlasView;

const VARIANT: &str = "raw_intermediate_output";
const ALGORITHM: &str = "splot-dfh-sha256-v1";
const BYTE_STREAM: &str = "av2-output-samples-v1";

pub(super) fn digest(frame: PictureFrame<'_>) -> String {
    let mut h = Sha256::new();
    frame.for_each_visible_byte_chunk(|b| h.update(b));
    let mut hex = String::with_capacity(64);
    for b in h.finalize() {
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

struct HashEntry<'a>(&'a str);
impl Serialize for HashEntry<'_> {
    fn serialize<S: Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        let mut m = ser.serialize_map(Some(4))?;
        for (k, v) in [
            ("variant", VARIANT),
            ("algorithm_id", ALGORITHM),
            ("byte_stream_id", BYTE_STREAM),
            ("digest_hex", self.0),
        ] {
            m.serialize_entry(k, v)?;
        }
        m.end()
    }
}

struct HashFrame<'a>(&'a DecodeFrameSummary<String>);
impl Serialize for HashFrame<'_> {
    fn serialize<S: Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        let (f, mut m) = (self.0, ser.serialize_map(None)?);
        m.serialize_entry("output_index", &f.output_index)?;
        for (k, v) in [
            ("visible_luma_left", f.visible_luma_left),
            ("visible_luma_top", f.visible_luma_top),
            ("visible_luma_width", f.visible_luma_width),
            ("visible_luma_height", f.visible_luma_height),
        ] {
            m.serialize_entry(k, &v)?;
        }
        for (k, v) in [
            ("chroma_left", f.chroma_left),
            ("chroma_top", f.chroma_top),
            ("chroma_width", f.chroma_width),
            ("chroma_height", f.chroma_height),
        ] {
            if let Some(v) = v {
                m.serialize_entry(k, &v)?;
            }
        }
        m.serialize_entry("bit_depth", &f.bit_depth)?;
        m.serialize_entry("pixel_format", f.pixel_format.as_str())?;
        if let Some(a) = PictureAtlasView::of(f) {
            m.serialize_entry("atlas", &a)?;
        }
        m.serialize_entry("hashes", &[HashEntry(&f.value)])?;
        m.end()
    }
}

struct HashReport<'a>(&'a DecodeFrameReport<String>);
impl Serialize for HashReport<'_> {
    fn serialize<S: Serializer>(&self, ser: S) -> Result<S::Ok, S::Error> {
        let mut m = ser.serialize_map(Some(5))?;
        m.serialize_entry("contract_id", "splot.decode.hash_report")?;
        m.serialize_entry("contract_version", &1u32)?;
        m.serialize_entry("selected_output_variants", &[VARIANT])?;
        m.serialize_entry("selected_thread_policy", &self.0.threads.to_string())?;
        let frames: Vec<_> = self.0.frames.iter().map(HashFrame).collect();
        m.serialize_entry("frames", &frames)?;
        m.end()
    }
}

pub(super) fn render(report: &DecodeFrameReport<String>, json: bool) -> Result<()> {
    let mut out = BufWriter::new(io::stdout().lock());
    if json {
        serde_json::to_writer_pretty(&mut out, &HashReport(report))
            .context("failed to serialize decode hash report")?;
        writeln!(out)?;
    } else {
        writeln!(
            out,
            "contract_id: splot.decode.hash_report\ncontract_version: 1\nselected_thread_policy: {}\nselected_output_variant: {VARIANT}",
            report.threads
        )?;
        for f in &report.frames {
            writeln!(
                out,
                "frame.output_index: {}\nframe.visible_luma: {},{},{}x{}\nframe.pixel_format: {}\nframe.bit_depth: {}",
                f.output_index,
                f.visible_luma_left,
                f.visible_luma_top,
                f.visible_luma_width,
                f.visible_luma_height,
                f.pixel_format.as_str(),
                f.bit_depth
            )?;
            if let Some(atlas) = PictureAtlasView::of(f) {
                write!(out, "frame.atlas: ")?;
                serde_json::to_writer(&mut out, &atlas)?;
                writeln!(out)?;
            }
            writeln!(
                out,
                "frame.hash: {VARIANT} {ALGORITHM} {BYTE_STREAM} {}",
                f.value
            )?;
        }
    }
    out.flush()?;
    Ok(())
}
