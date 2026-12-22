// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
#![no_main]

use libfuzzer_sys::fuzz_target;
use splot_fuzz::recon::{FrameModel, backend, bit_depth, pixel_format};
use splot_fuzz::{FailAfterBytes, FuzzInput};
use splot_recon::{BitDepth, PixelFormat, ReconSample, Y4mFrameRate, Y4mWriter};

fuzz_target!(|data: &[u8]| {
    let mut input = FuzzInput::new(data);
    let sel = input.byte();
    let (bd, pf) = (bit_depth(sel), pixel_format(sel >> 1));
    if bd == BitDepth::Eight && sel & 8 == 0 {
        run_y4m::<u8>(&mut input, bd, pf);
    } else {
        run_y4m::<u16>(&mut input, bd, pf);
    }
});

fn run_y4m<T: ReconSample>(input: &mut FuzzInput<'_>, bd: BitDepth, pf: PixelFormat) {
    let Some(m0) = FrameModel::new(input, bd, pf, 0, false) else {
        return;
    };
    let (Some(first), Ok(rate)) = (
        m0.build::<T>(0),
        Y4mFrameRate::new(1 + u32::from(input.byte()), 1 + u32::from(input.byte())),
    ) else {
        return;
    };
    let mode = input.byte();
    if mode & 1 == 0 {
        let mut bytes = Vec::new();
        {
            let Ok(mut wr) = Y4mWriter::from_frame(&mut bytes, &first, rate) else {
                return;
            };
            let _ = wr.write_frame(backend(), &first);
            let extra = input.bounded(2);
            for i in 1..=extra {
                if let Some(f) = m0.build::<T>(i as u8) {
                    let _ = wr.write_frame(backend(), &f);
                }
            }
            if mode & 2 != 0 {
                let alt = match pf {
                    PixelFormat::Monochrome => PixelFormat::Yuv420,
                    PixelFormat::Yuv420 => PixelFormat::Monochrome,
                    PixelFormat::Yuv422 => PixelFormat::Yuv444,
                    PixelFormat::Yuv444 => PixelFormat::Yuv422,
                };
                if let Some(f) = FrameModel::new(input, bd, alt, extra as u64 + 1, false)
                    .and_then(|m| m.build::<T>(0))
                {
                    let _ = wr.write_frame(backend(), &f);
                }
            }
            let _ = wr.flush();
        }
        assert!(bytes.starts_with(b"YUV4MPEG2 "));
    } else if let Ok(mut wr) =
        Y4mWriter::from_frame(FailAfterBytes::new(input.bounded(128)), &first, rate)
    {
        let _ = wr.write_frame(backend(), &first);
        let _ = wr.flush();
    }
}
