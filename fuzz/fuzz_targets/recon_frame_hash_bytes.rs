// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
#![no_main]

use libfuzzer_sys::fuzz_target;
use splot_fuzz::recon::{FrameModel, backend, bit_depth, pixel_format};
use splot_fuzz::{FailAfterBytes, FuzzInput};
use splot_recon::{BitDepth, OutputIndex, PixelFormat, ReconSample};

fuzz_target!(|data: &[u8]| {
    let mut input = FuzzInput::new(data);
    let flags = input.byte();
    let (bd, pf) = (bit_depth(flags), pixel_format(flags >> 1));
    if bd == BitDepth::Eight && flags & 8 == 0 {
        run_case::<u8>(flags, &mut input, bd, pf);
    } else {
        run_case::<u16>(flags, &mut input, bd, pf);
    }
});

fn run_case<T: ReconSample>(flags: u8, input: &mut FuzzInput<'_>, bd: BitDepth, pf: PixelFormat) {
    let (out_idx, fail_budget) = (u64::from(input.byte()), input.bounded(128));
    let Some(m) = FrameModel::new(input, bd, pf, out_idx, flags & 0x10 != 0) else {
        return;
    };
    let Some(frame) = m.build::<T>(0) else { return };
    assert_eq!(frame.output_index(), OutputIndex::new(out_idx));
    let mut expected = Vec::new();
    for p in [Some(&m.y), m.u.as_ref(), m.v.as_ref()]
        .into_iter()
        .flatten()
    {
        for &s in &p.visible_samples {
            if bd == BitDepth::Eight {
                expected.push(s as u8);
            } else {
                expected.extend_from_slice(&s.to_le_bytes());
            }
        }
    }
    assert_eq!(
        splot_recon::visible_byte_len(frame.info()).ok(),
        Some(expected.len())
    );
    let (mut raw, mut raw2, mut chunks) = (Vec::new(), Vec::new(), Vec::new());
    assert!(frame.write_raw(backend(), &mut raw).is_ok() && raw == expected);
    assert!(frame.write_raw(backend(), &mut raw2).is_ok() && raw2 == raw);
    frame.for_each_visible_byte_chunk(backend(), |c| chunks.extend_from_slice(c));
    assert_eq!(chunks, raw);
    let Some(padded) = m.build::<T>(1) else {
        return;
    };
    assert_eq!(
        padded.output_index(),
        OutputIndex::new(out_idx.wrapping_add(1))
    );
    let mut padded_raw = Vec::new();
    assert!(padded.write_raw(backend(), &mut padded_raw).is_ok() && padded_raw == raw);
    chunks.clear();
    padded.for_each_visible_byte_chunk(backend(), |c| chunks.extend_from_slice(c));
    assert_eq!(chunks, raw);
    if flags & 0x20 != 0 {
        let mut w = FailAfterBytes::new(fail_budget);
        let res = frame.write_raw(backend(), &mut w);
        assert!(if fail_budget < expected.len() {
            res.is_err()
        } else {
            res.is_ok() && w.bytes_written == expected.len()
        });
    }
}
