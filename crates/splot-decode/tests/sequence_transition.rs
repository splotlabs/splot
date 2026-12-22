// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Closed-loop-key sequence activation integration tests.

#![expect(clippy::unwrap_used, reason = "fails the test")]

mod common;

use core::num::NonZeroU64;

use common::{context, raw_with, report_with};
use splot_core::ivf::{IvfHeader, write_ivf_frame, write_ivf_header};
use splot_decode::{DecodeError as E, DecodeOptions as Opt};

macro_rules! fx {
    ($n:literal) => {
        include_bytes!(concat!("../../../tests/conformance/vectors/valid/", $n))
    };
}

const FIRST: &[u8] = fx!("syn-flat-intra-64x64-minimal.ivf");
const COMPAT_2: &[u8] = fx!("syn-flat-intra-64x64-q80.ivf");
const CROP_2: &[u8] = fx!("syn-crop-intra-64x64-q80.ivf");
const COMPAT_TR: &[u8] = fx!("syn-2seq-compatible-intra-64x64.obu");
const CROP_TR: &[u8] = fx!("syn-2seq-crop-intra-64x64.obu");
const TEN_2: &[u8] = fx!("syn-flat-intra-64x64-10bit-q80.ivf");
const INTER_2: &[u8] = fx!("syn-2frame-flatstep-inter-y-dc-delta1-64x64-q80.ivf");
const TEN_INTER: &[u8] = fx!("syn-2frame-inter-64x64-10bit.ivf");
const FIRST_RAW: &[u8] = fx!("syn-flat-intra-64x64-minimal.raw");
const Y4M_PFX: &[u8] = b"YUV4MPEG2 W64 H64 F30:1 Ip A0:0 C420\nFRAME\n";

fn rep_ivf(second: &[u8]) -> Vec<u8> {
    let mut b = Vec::new();
    write_ivf_header(&mut b, &IvfHeader::new(*b"AV02", 64, 64, 30, 1, 2)).unwrap();
    write_ivf_frame(&mut b, 0, &FIRST[44..]).unwrap();
    write_ivf_frame(&mut b, 1, &second[44..]).unwrap();
    b
}
fn push_ivf_payloads(out: &mut Vec<u8>, ivf: &[u8]) {
    let mut cur = 32;
    while cur < ivf.len() {
        let len = u32::from_le_bytes(ivf[cur..cur + 4].try_into().unwrap()) as usize;
        out.extend_from_slice(&ivf[cur + 12..cur + 12 + len]);
        cur += 12 + len;
    }
}
fn assert_y4m_mismatch(second: &[u8], kind: &str, needle: &str) {
    let mut y4m = Vec::new();
    let err = context(1, 1)
        .decode_y4m_bytes(&rep_ivf(second), Opt::DEFAULT, &mut y4m)
        .unwrap_err();
    assert!(y4m.starts_with(Y4M_PFX) && y4m.len() == Y4M_PFX.len() + 6144);
    assert!(
        matches!(err, E::Output { ref source } if source.operation().as_str() == "serialize_y4m" && source.source_kind() == kind && source.source_message().contains(needle))
    );
}

#[test]
fn changed_sequence_activates_at_clk_and_matches_reference_output() {
    let rep = report_with(1, 1, CROP_TR, &Opt::DEFAULT).unwrap();
    let (f0, f1) = (&rep.frames[0], &rep.frames[1]);
    assert_eq!(
        (
            rep.frames.len(),
            f0.visible_luma_width,
            f0.visible_luma_height
        ),
        (2, 64, 64)
    );
    assert_eq!(
        f0.value,
        "92c4477c8b50d5646c6ed5351cbb8f4fc04517ba39354a127c306e196fd059af"
    );
    assert_eq!(
        (
            f1.visible_luma_left,
            f1.visible_luma_top,
            f1.visible_luma_width,
            f1.visible_luma_height
        ),
        (2, 2, 60, 60)
    );
    assert_eq!(
        f1.value,
        "db63b846c386f8b66acb6f4750abd436a4c2e5b9cbe63166d1c93f1fcc4e20b9"
    );
}

#[test]
fn following_inter_frame_uses_the_new_sequence_and_references() {
    let mut inp = FIRST[44..].to_vec();
    push_ivf_payloads(&mut inp, INTER_2);
    let rep = report_with(1, 1, &inp, &Opt::DEFAULT).unwrap();
    assert_eq!(rep.frames.len(), 3);
    assert_eq!(
        rep.frames[1].value,
        "ebf2ba02fa61281e66533bc142260d49971a96101442d7df7d099b1d2be3bad5"
    );
    assert_eq!(
        rep.frames[2].value,
        "e73a3b0168597953992650452b153d6d316f649254b2493864fb6d320a3d8f53"
    );
    assert_eq!(raw_with(1, 1, &inp, &Opt::DEFAULT).unwrap().len(), 18_432);
}

#[test]
fn raw_output_allows_format_change() {
    assert_eq!(
        raw_with(1, 1, CROP_TR, &Opt::DEFAULT).unwrap().len(),
        11_544
    );
}

#[test]
fn compatible_sequence_change_writes_one_y4m_stream() {
    let mut y4m = Vec::new();
    context(1, 1)
        .decode_y4m_bytes(&rep_ivf(COMPAT_2), Opt::DEFAULT, &mut y4m)
        .unwrap();
    assert!(y4m.starts_with(b"YUV4MPEG2 W64 H64 F30:1 Ip A0:0 C420\n"));
    assert_eq!(y4m.windows(6).filter(|w| *w == b"FRAME\n").count(), 2);
    assert_eq!(
        report_with(1, 1, COMPAT_TR, &Opt::DEFAULT)
            .unwrap()
            .frames
            .len(),
        2
    );
}

#[test]
fn incompatible_sequence_change_leaves_one_streamed_y4m_frame() {
    assert_y4m_mismatch(CROP_2, "y4m", "stream/frame mismatch");
}

#[test]
fn bit_depth_change_matches_reference_raw_and_is_rejected_by_y4m() {
    let ab = [&FIRST[44..], &TEN_2[44..]].concat();
    let rep = report_with(1, 1, &ab, &Opt::DEFAULT).unwrap();
    assert_eq!(
        (
            rep.frames.len(),
            rep.frames[0].bit_depth,
            rep.frames[1].bit_depth
        ),
        (2, 8, 10)
    );
    assert_eq!(
        rep.frames[1].value,
        "973eb3fc4b112c865f939dc1339824ca0b2a1522ca2b5ec70311afb459436e2d"
    );
    assert_eq!(raw_with(1, 1, &ab, &Opt::DEFAULT).unwrap().len(), 18_432);
    assert_y4m_mismatch(TEN_2, "frame_set", "sample bit depth");
}

#[test]
fn threaded_bit_depth_changes_between_inter_runs_match_serial_decode() {
    let mut inp = Vec::new();
    for ivf in [INTER_2; 4]
        .into_iter()
        .chain([TEN_INTER; 4])
        .chain([INTER_2; 2])
    {
        push_ivf_payloads(&mut inp, ivf);
    }
    let serial = report_with(1, 1, &inp, &Opt::DEFAULT).unwrap();
    assert_eq!(serial.frames.len(), 20);
    let h = std::thread::spawn(move || {
        let cfg = splot_decode::DecodeRuntimeConfig::new(splot_parallel::ThreadCount::from(4usize));
        splot_decode::DecodeContext::new(cfg)
            .unwrap()
            .decode_frame_report_bytes(&inp, Opt::DEFAULT, common::picture_digest)
    });
    let dl = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !h.is_finished() && std::time::Instant::now() < dl {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(h.is_finished(), "the threaded decode hung");
    assert_eq!(h.join().unwrap().unwrap().frames, serial.frames);
}

#[test]
fn output_limit_stops_before_the_next_sequence() {
    let opts = Opt::DEFAULT.with_output_frame_limit(NonZeroU64::new(1));
    assert_eq!(raw_with(1, 1, CROP_TR, &opts).unwrap(), FIRST_RAW);
}

#[test]
fn truncated_repeated_sequence_fails_closed() {
    let whole = raw_with(1, 1, CROP_TR, &Opt::DEFAULT).unwrap();
    let mut raw = Vec::new();
    let err = context(1, 1)
        .decode_raw_bytes(&CROP_TR[..CROP_TR.len() - 1], Opt::DEFAULT, &mut raw)
        .unwrap_err();
    assert!(raw.len() < whole.len() && whole.starts_with(&raw));
    assert!(matches!(err, E::MalformedSource { .. }));
}
