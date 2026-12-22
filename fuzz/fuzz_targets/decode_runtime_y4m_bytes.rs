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

const FRAME_MARKER: &[u8] = b"\nFRAME\n";

fuzz_target!(|data: &[u8]| {
    let mut owned = Vec::new();
    let Some((ctx, flags, payload, bitstream, options)) = prepare(data, &mut owned) else {
        return;
    };
    if flags & FAILING_WRITER_FLAG == 0 {
        let mut wr = BoundedCaptureWriter::new(MAX_OUTPUT_BYTES);
        if ctx.decode_y4m_bytes(bitstream, options, &mut wr).is_ok() && bitstream == MINIMAL_FIXTURE
        {
            assert_minimal_y4m(wr.bytes());
        }
    } else {
        let mut wr = FailAfterBytes::new(usize::from(payload.first().copied().unwrap_or(0)));
        if let Err(DecodeError::Output { source }) =
            ctx.decode_y4m_bytes(bitstream, options, &mut wr)
        {
            match source.source_kind() {
                "io" => assert_eq!(source.operation(), DecodeOutputOperation::WriteY4mStream),
                "y4m" | "frame_set" => {
                    assert_eq!(source.operation(), DecodeOutputOperation::SerializeY4m)
                }
                kind => panic!("unexpected runtime Y4M output source kind {kind}"),
            }
        }
    }
});

fn assert_minimal_y4m(bytes: &[u8]) {
    assert!(bytes.starts_with(b"YUV4MPEG2 "));
    let off = bytes
        .windows(FRAME_MARKER.len())
        .position(|w| w == FRAME_MARKER)
        .expect("missing FRAME");
    let (hdr, body) = (&bytes[..off], &bytes[off + FRAME_MARKER.len()..]);
    for tok in [b"W64".as_slice(), b"H64", b"Ip", b"A0:0", b"C420"] {
        assert!(hdr.split(|&b| b == b' ').any(|c| c == tok));
    }
    let fps = hdr
        .split(|&b| b == b' ')
        .find(|c| c.starts_with(b"F"))
        .expect("missing F");
    let fps_str = core::str::from_utf8(&fps[1..]).expect("utf8 fps");
    let (n, d) = fps_str.split_once(':').expect("fps colon");
    assert!(n.parse::<u32>().unwrap_or(0) != 0 && d.parse::<u32>().unwrap_or(0) != 0);
    assert_eq!(body.len(), MINIMAL_PAYLOAD_BYTES);
    assert!(
        body[..MINIMAL_LUMA_BYTES]
            .iter()
            .all(|&s| s == MINIMAL_LUMA_SAMPLE)
    );
    assert_eq!(body, MINIMAL_EXPECTED_RAW);
    assert!(body.windows(FRAME_MARKER.len()).all(|w| w != FRAME_MARKER));
}
