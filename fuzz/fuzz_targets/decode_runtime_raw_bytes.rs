// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
#![no_main]

use libfuzzer_sys::fuzz_target;
use splot_decode::{DecodeError, DecodeOutputOperation};
use splot_fuzz::decode_runtime::{
    FAILING_WRITER_FLAG, MAX_OUTPUT_BYTES, MINIMAL_EXPECTED_RAW, MINIMAL_FIXTURE,
    MINIMAL_LUMA_BYTES, MINIMAL_LUMA_SAMPLE, MINIMAL_PAYLOAD_BYTES, prepare,
};
use splot_fuzz::{BoundedCaptureWriter, FailAfterBytes};

fuzz_target!(|data: &[u8]| {
    let mut owned = Vec::new();
    let Some((ctx, flags, payload, bitstream, options)) = prepare(data, &mut owned) else {
        return;
    };
    if flags & FAILING_WRITER_FLAG == 0 {
        let mut wr = BoundedCaptureWriter::new(MAX_OUTPUT_BYTES);
        if ctx.decode_raw_bytes(bitstream, options, &mut wr).is_ok() && bitstream == MINIMAL_FIXTURE
        {
            let bytes = wr.bytes();
            assert_eq!(bytes.len(), MINIMAL_PAYLOAD_BYTES);
            assert!(
                bytes[..MINIMAL_LUMA_BYTES]
                    .iter()
                    .all(|&s| s == MINIMAL_LUMA_SAMPLE)
            );
            assert_eq!(bytes, MINIMAL_EXPECTED_RAW);
        }
    } else {
        let mut wr = FailAfterBytes::new(usize::from(payload.first().copied().unwrap_or(0)));
        if let Err(DecodeError::Output { source }) =
            ctx.decode_raw_bytes(bitstream, options, &mut wr)
        {
            assert_eq!(source.operation(), DecodeOutputOperation::WriteRawStream);
            assert_eq!(source.source_kind(), "io");
        }
    }
});
