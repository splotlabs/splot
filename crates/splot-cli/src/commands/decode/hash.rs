// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! SHA-256 reports for raw intermediate output.

use std::io::{self, BufWriter, Write as _};

use anyhow::{Context as _, Result};
use serde::{Serialize, Serializer};
use sha2::{Digest, Sha256};
use splot_decode::{DecodeFrameReport, DecodeFrameSummary, PictureFrame};

use crate::commands::atlas::PictureAtlasView;

const VARIANT: &str = "raw_intermediate_output";
const ALGORITHM: &str = "splot-dfh-sha256-v1";
const BYTE_STREAM: &str = "av2-output-samples-v1";

pub(super) fn digest(frame: PictureFrame<'_>) -> String {
    let mut hasher = Sha256::new();
    frame.for_each_visible_byte_chunk(|bytes| hasher.update(bytes));
    to_hex(hasher)
}

fn to_hex(hasher: Sha256) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut hex = String::with_capacity(64);
    for byte in hasher.finalize() {
        hex.push(char::from(DIGITS[usize::from(byte >> 4)]));
        hex.push(char::from(DIGITS[usize::from(byte & 15)]));
    }
    hex
}

#[derive(Serialize)]
struct HashReport<'a> {
    contract_id: &'static str,
    contract_version: u32,
    selected_output_variants: [&'static str; 1],
    selected_thread_policy: String,
    #[serde(serialize_with = "serialize_frames")]
    frames: &'a [DecodeFrameSummary<String>],
}

#[derive(Serialize)]
struct HashFrame<'a> {
    output_index: u64,
    visible_luma_left: u32,
    visible_luma_top: u32,
    visible_luma_width: u32,
    visible_luma_height: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    chroma_left: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    chroma_top: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    chroma_width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    chroma_height: Option<u32>,
    bit_depth: u8,
    pixel_format: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    atlas: Option<PictureAtlasView<'a>>,
    hashes: [HashEntry<'a>; 1],
}

fn serialize_frames<S: Serializer>(
    frames: &[DecodeFrameSummary<String>],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(frames.iter().map(|frame| HashFrame {
        output_index: frame.output_index,
        visible_luma_left: frame.visible_luma_left,
        visible_luma_top: frame.visible_luma_top,
        visible_luma_width: frame.visible_luma_width,
        visible_luma_height: frame.visible_luma_height,
        chroma_left: frame.chroma_left,
        chroma_top: frame.chroma_top,
        chroma_width: frame.chroma_width,
        chroma_height: frame.chroma_height,
        bit_depth: frame.bit_depth,
        pixel_format: frame.pixel_format.as_str(),
        atlas: PictureAtlasView::of(frame),
        hashes: [HashEntry {
            variant: VARIANT,
            algorithm_id: ALGORITHM,
            byte_stream_id: BYTE_STREAM,
            digest_hex: &frame.value,
        }],
    }))
}

#[derive(Serialize)]
struct HashEntry<'a> {
    variant: &'static str,
    algorithm_id: &'static str,
    byte_stream_id: &'static str,
    digest_hex: &'a str,
}

pub(super) fn render(report: &DecodeFrameReport<String>, json: bool) -> Result<()> {
    let report = HashReport {
        contract_id: "splot.decode.hash_report",
        contract_version: 1,
        selected_output_variants: [VARIANT],
        selected_thread_policy: report.threads.to_string(),
        frames: &report.frames,
    };
    let mut out = BufWriter::new(io::stdout().lock());
    if json {
        serde_json::to_writer_pretty(&mut out, &report)
            .context("failed to serialize decode hash report")?;
        writeln!(out)?;
        out.flush()?;
        return Ok(());
    }
    writeln!(out, "contract_id: {}", report.contract_id)?;
    writeln!(out, "contract_version: {}", report.contract_version)?;
    writeln!(
        out,
        "selected_thread_policy: {}",
        report.selected_thread_policy
    )?;
    writeln!(out, "selected_output_variant: {VARIANT}")?;
    for frame in report.frames {
        writeln!(out, "frame.output_index: {}", frame.output_index)?;
        writeln!(
            out,
            "frame.visible_luma: {},{},{}x{}",
            frame.visible_luma_left,
            frame.visible_luma_top,
            frame.visible_luma_width,
            frame.visible_luma_height
        )?;
        writeln!(out, "frame.pixel_format: {}", frame.pixel_format.as_str())?;
        writeln!(out, "frame.bit_depth: {}", frame.bit_depth)?;
        if let Some(atlas) = PictureAtlasView::of(frame) {
            write!(out, "frame.atlas: ")?;
            serde_json::to_writer(&mut out, &atlas)?;
            writeln!(out)?;
        }
        writeln!(
            out,
            "frame.hash: {VARIANT} {ALGORITHM} {BYTE_STREAM} {}",
            frame.value
        )?;
    }
    out.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_sample_digests_are_stable_across_chunk_boundaries() {
        for (samples, expected) in [
            (
                &[101, 102, 111, 112][..],
                "224a16a96e1b0b8b96ee83ec8146eed4144a1fabeb478cceb9ca26cb22e6ed0f",
            ),
            (
                &[1, 2, 255],
                "0526d0e18ea19dfaad9d79166bec1e18d6221ef6b1830385fe9bf67022ed5f96",
            ),
            (
                &[1, 0, 2, 1, 255, 3],
                "2ac60eed0d8e830b4c8807c24809d6e4511cada2c1457a89fa1cc03ca00efd72",
            ),
            (
                &[1, 0, 2, 1, 255, 1, 255, 3, 33, 0, 1, 2],
                "a6f36b1a26e02def03117c77bac50366d6a7c77e37bcb874fd5dcbcd34eee99c",
            ),
            (
                &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 20, 21, 22, 23],
                "93d30f9d5c5bca8daf2ecaef55337ac84ba835d871b199bd5c581fcd53dff922",
            ),
        ] {
            for size in 1..=samples.len() {
                let mut hasher = Sha256::new();
                for chunk in samples.chunks(size) {
                    hasher.update(chunk);
                }
                assert_eq!(to_hex(hasher), expected);
            }
        }
    }
}
