// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::sync::Arc;

use super::*;
use crate::{
    DecodeContext, DecodeDiagnosticDetails, DecodeDiagnosticReport, DecodeError,
    DecodeRuntimeConfig, FRAME_HASH_MISMATCH_RULE_ID, ThreadCount,
};
use FrameHashCheck::{FilmGrainSkipped, PlaneCountDiffers, ReservedHashType, Verified};

const RESERVED_TYPE: u8 = 0x10;
const PER_PLANE: u8 = 8;
const HAS_GRAIN: u8 = 4;
const MONOCHROME: u8 = 2;

macro_rules! ivf {
    ($name:literal) => {
        include_bytes!(concat!(
            "../../../../tests/conformance/vectors/valid/",
            $name
        ))
        .as_slice()
    };
}

/// The hashes of each frame of `ivf`: one for each `(numerator, denominator)` part of its bytes.
fn hashes(ivf: &[u8], frame_len: usize, clean: bool, parts: &[(usize, usize)]) -> Vec<Vec<u8>> {
    let (mut raw, options) = (
        Vec::new(),
        DecodeOptions::DEFAULT.with_skip_film_grain(clean),
    );
    let context = DecodeContext::new(DecodeRuntimeConfig::default()).unwrap();
    context.decode_raw_bytes(ivf, options, &mut raw).unwrap();
    let of_frame = |mut frame: &[u8]| {
        let of_part = |&(numerator, denominator)| {
            let (plane, rest) = frame.split_at(frame_len * numerator / denominator);
            frame = rest;
            Md5::digest(plane)
        };
        parts.iter().flat_map(of_part).collect()
    };
    raw.chunks(frame_len).map(of_frame).collect()
}

/// `ivf` with a suffix metadata short OBU of `flags` and `hashes` in each temporal unit.
fn with_hashes(ivf: &[u8], flags: u8, hashes: &[Vec<u8>]) -> Vec<u8> {
    let (mut out, mut rest) = (ivf[..32].to_vec(), &ivf[32..]);
    for hash in hashes {
        let len = u32::from_le_bytes(rest[..4].try_into().unwrap());
        let (unit, next) = rest.split_at(12 + len as usize);
        let obu = [
            &[hash.len() as u8 + 5, 0x20, 0x92, 5, flags],
            &hash[..],
            &[0x80],
        ]
        .concat();
        out.extend((len + obu.len() as u32).to_le_bytes());
        out.extend(&unit[4..]);
        out.extend(obu);
        rest = next;
    }
    assert!(rest.is_empty());
    out
}

/// Decodes `ivf` with the check and returns the check of each output picture.
fn verify(ivf: &[u8], threads: usize, clean: bool) -> (Result<()>, Vec<Option<FrameHashCheck>>) {
    let checks = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let seen = Arc::clone(&checks);
    let runtime = DecodeRuntimeConfig::new(ThreadCount::from(threads));
    let context = DecodeContext::new(runtime).unwrap();
    let context = context.with_output_observer(move |picture| seen.lock().push(picture.frame_hash));
    let options = DecodeOptions::DEFAULT.with_skip_film_grain(clean);
    let result = context.decode_discard_reader(ivf, options.with_verify_frame_hashes(true));
    let checks = checks.lock().clone();
    (result, checks)
}

#[test]
fn output_pictures_are_checked_against_their_hashes() {
    let grain_10 = ivf!("syn-3frame-filmgrain-inter-64x64-10bit.ivf");
    for (ivf, frames, frame_len, monochrome, film_grain) in [
        (ivf!("syn-filmgrain-intra-64x64.ivf"), 1, 6144, 0, true),
        (grain_10, 3, 12288, 0, true),
        (ivf!("syn-crop-intra-64x64-q80.ivf"), 1, 5400, 0, false),
        (ivf!("syn-mono-intra-64x64.ivf"), 1, 4096, MONOCHROME, false),
    ] {
        for flags in [0, PER_PLANE, HAS_GRAIN, PER_PLANE | HAS_GRAIN] {
            let (per_plane, has_grain) = (flags & PER_PLANE != 0, flags & HAS_GRAIN != 0);
            let (parts, plane) = match (per_plane, monochrome) {
                (true, 0) => (&[(2, 3), (1, 6), (1, 6)][..], Some(PlaneId::V)),
                (true, _) => (&[(1, 1)][..], Some(PlaneId::Y)),
                (false, _) => (&[(1, 1)][..], None),
            };
            let mut hashes = hashes(ivf, frame_len, !has_grain, parts);
            let build = |flags, hashes: &[_]| with_hashes(ivf, flags | monochrome, hashes);
            let (right, reserved) = (build(flags, &hashes), build(flags | RESERVED_TYPE, &hashes));
            *hashes[frames - 1].last_mut().unwrap() ^= 1;
            let wrong = build(flags, &hashes);
            let skipped = if film_grain && has_grain {
                FilmGrainSkipped
            } else {
                Verified
            };
            for threads in [1, 4] {
                for (stream, clean, expected) in [
                    (&right[..], false, Some(Verified)),
                    (&right, true, Some(skipped)),
                    (&reserved, false, Some(ReservedHashType)),
                    (ivf, false, None),
                ] {
                    let (result, checks) = verify(stream, threads, clean);
                    result.unwrap();
                    assert_eq!(checks, vec![expected; frames], "{flags} {threads} {clean}");
                }
                let (result, checks) = verify(&wrong, threads, false);
                assert_eq!(checks, vec![Some(Verified); frames - 1]);
                let error = result.unwrap_err();
                let report = DecodeDiagnosticReport::from_decode_error(&error).unwrap();
                assert_eq!(report.diagnostic.rule_id, FRAME_HASH_MISMATCH_RULE_ID);
                let DecodeDiagnosticDetails::FrameHashMismatch(found) = report.details else {
                    panic!("{error:?}");
                };
                let mut decoded = found.carried;
                decoded[15] ^= 1;
                let expected = DecodeFrameHashMismatch {
                    output_index: frames as u64 - 1,
                    has_grain,
                    plane,
                    carried: *hashes[frames - 1].last_chunk().unwrap(),
                    decoded,
                };
                assert_eq!(found, expected);
            }
        }
    }
    let luma = with_hashes(grain_10, PER_PLANE | MONOCHROME, &vec![vec![0; 16]; 3]);
    assert_eq!(verify(&luma, 1, false).1, [Some(PlaneCountDiffers); 3]);
}

#[test]
fn a_picture_with_several_hashes_is_checked_against_each() {
    let ivf = ivf!("syn-filmgrain-intra-64x64.ivf");
    let [clean, mut grain] = [true, false].map(|clean| hashes(ivf, 6144, clean, &[(1, 1)]));
    let clean = with_hashes(ivf, 0, &clean);
    let both = with_hashes(&clean, HAS_GRAIN, &grain);
    for clean in [false, true] {
        assert_eq!(verify(&both, 1, clean).1, [Some(Verified)]);
    }
    grain[0][0] ^= 1;
    let error = verify(&with_hashes(&clean, HAS_GRAIN, &grain), 1, false).0;
    assert!(matches!(error, Err(DecodeError::FrameHash { source }) if source.has_grain));
}
