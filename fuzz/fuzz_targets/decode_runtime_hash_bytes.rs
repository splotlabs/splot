// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
#![no_main]

use libfuzzer_sys::fuzz_target;
use splot_decode::{PictureFrame, PixelFormat};
use splot_fuzz::decode_runtime::{MINIMAL_FIXTURE, prepare};

#[path = "../../crates/splot-decode/tests/common/sha256.rs"]
mod sha256;

fuzz_target!(|data: &[u8]| {
    let mut owned = Vec::new();
    let Some((ctx, _, _, bitstream, options)) = prepare(data, &mut owned) else {
        return;
    };
    if let Ok(report) = ctx.decode_frame_report_bytes(bitstream, options, sha256::picture_digest)
        && bitstream == MINIMAL_FIXTURE
    {
        assert_eq!((report.threads, report.frames.len()), (ctx.threads(), 1));
        let f = &report.frames[0];
        assert_eq!(
            (
                f.output_index,
                f.visible_luma_left,
                f.visible_luma_top,
                f.visible_luma_width,
                f.visible_luma_height
            ),
            (0, 0, 0, 64, 64)
        );
        assert_eq!(
            (f.chroma_left, f.chroma_top, f.chroma_width, f.chroma_height),
            (Some(0), Some(0), Some(32), Some(32))
        );
        assert_eq!((f.bit_depth, f.pixel_format), (8, PixelFormat::Yuv420));
        assert_eq!(
            f.value,
            "92c4477c8b50d5646c6ed5351cbb8f4fc04517ba39354a127c306e196fd059af"
        );
    }
});
