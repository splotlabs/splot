// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
#![no_main]

use std::sync::OnceLock;

use libfuzzer_sys::fuzz_target;
use splot_decode::{
    DecodeContext, DecodeFrameReport, DecodeOptions, DecodeRuntimeConfig, PictureFrame, PixelFormat,
};
use splot_parallel::ThreadCount;

#[path = "../../crates/splot-decode/tests/common/sha256.rs"]
mod sha256;

#[path = "../support/decode_runtime.rs"]
mod decode_runtime;

const FIXTURE_MODE_FLAG: u8 = 0b1000_0000;
const MAX_RAW_INPUT_BYTES: usize = 4096;

static CONTEXT: OnceLock<Option<DecodeContext>> = OnceLock::new();

fuzz_target!(|data: &[u8]| {
    let (flags, payload) = match data.split_first() {
        Some((flags, payload)) => (*flags, payload),
        None => (0, &[][..]),
    };
    let Some(context) = CONTEXT
        .get_or_init(|| {
            DecodeContext::new(DecodeRuntimeConfig::new(ThreadCount::from(1usize))).ok()
        })
        .as_ref()
    else {
        return;
    };
    let fixture_bytes;
    let bitstream = if flags & FIXTURE_MODE_FLAG == 0 {
        let len = payload.len().min(MAX_RAW_INPUT_BYTES);
        &payload[..len]
    } else {
        fixture_bytes = decode_runtime::mutated_minimal_fixture(payload);
        fixture_bytes.as_slice()
    };
    let options = DecodeOptions::new(decode_runtime::limits(flags, bitstream.len()));
    if let Ok(report) =
        context.decode_frame_report_bytes(bitstream, options, sha256::picture_digest)
    {
        if bitstream == decode_runtime::MINIMAL_FIXTURE {
            assert_minimal_hash_report_shape(&report);
        }
    }
});

fn assert_minimal_hash_report_shape(report: &DecodeFrameReport<String>) {
    assert_eq!(report.threads.get(), 1);
    assert_eq!(report.frames.len(), 1);
    let frame = &report.frames[0];
    assert_eq!(frame.output_index, 0);
    assert_eq!(frame.visible_luma_left, 0);
    assert_eq!(frame.visible_luma_top, 0);
    assert_eq!(frame.visible_luma_width, 64);
    assert_eq!(frame.visible_luma_height, 64);
    assert_eq!(frame.chroma_left, Some(0));
    assert_eq!(frame.chroma_top, Some(0));
    assert_eq!(frame.chroma_width, Some(32));
    assert_eq!(frame.chroma_height, Some(32));
    assert_eq!(frame.bit_depth, 8);
    assert_eq!(frame.pixel_format, PixelFormat::Yuv420);
    assert_eq!(
        frame.value,
        "92c4477c8b50d5646c6ed5351cbb8f4fc04517ba39354a127c306e196fd059af"
    );
}
