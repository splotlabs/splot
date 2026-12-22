// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Public extraction API against the AVM a1ec4594d9 native I420 output without grain.

use md5::{Digest, Md5};
use splot_core::ivf::{parse_ivf_partial, write_ivf_frame};
use splot_decode::{DecodeLimits, extraction::ExtractionError};
use splot_encode::extraction::{DiagnosticPrefixes, extract_output};

const EIGHT: &[u8] = include_bytes!(
    "../../../tests/conformance/vectors/valid/syn-3frame-compound-average-64x64.ivf"
);
const TEN: &[u8] = include_bytes!(
    "../../../tests/conformance/vectors/valid/syn-3frame-deblock-subpu-chroma-64x32-10bit-q90.ivf"
);

#[test]
fn an_independent_range_keeps_both_references_timing_and_native_samples() {
    let ci =
        &include_bytes!("../../../tests/conformance/vectors/valid/syn-output-ci-2frame-64x64.ivf")
            [70..82];
    for (input, target, digest) in [
        (EIGHT, 356, 0x20f0_bfa1_67bd_4b3f_4bef_fd5e_8efd_631f),
        (TEN, 737, 0xd992_d5c6_c4da_c8a7_563c_0907_29bf_e826),
    ] {
        let mut units: Vec<_> = parse_ivf_partial(input)
            .frames
            .iter()
            .map(|f| f.payload.to_vec())
            .collect();
        units[0].splice(25..25, ci.iter().copied());
        let raw = units.concat();
        let mut ivf = input[..32].to_vec();
        for (i, unit) in units.iter().enumerate() {
            write_ivf_frame(&mut ivf, 3 + i as u64, unit).unwrap();
        }
        let mut stream = input.to_vec();
        stream[24] = 9;
        stream.extend_from_slice(&ivf[32..]);
        stream.extend_from_slice(&input[32..]);
        let length = raw.len();
        for (src, expected, offset, shift, pts) in [
            (stream, ivf, target, input.len() - 32, Some(5)),
            (raw.repeat(3), raw, target - 68, length, None),
        ] {
            let coded = offset + shift as u64;
            let result = extract_output(&src, coded, DecodeLimits::DEFAULT, &|| false).unwrap();
            assert_eq!(result.bytes, expected);
            assert_eq!(result.source.verified_start, 3);
            assert_eq!(result.source.units[5].index, 5);
            let unit = &result.output.units[2];
            assert_eq!(
                (unit.index, unit.coded, unit.display, unit.pts),
                (2, offset, offset, pts)
            );
            let mut candidates = unit.candidates.clone();
            candidates.sort_unstable();
            assert_eq!(
                candidates,
                [result.output.units[0].coded, result.output.units[1].coded]
            );
            let picture = result.output.target;
            let timing = picture
                .content_interpretation()
                .unwrap()
                .timing_info
                .unwrap();
            assert_eq!(
                (timing.time_scale, timing.num_units_in_display_tick),
                (30, 1)
            );
            let mut hash = Md5::new();
            picture
                .decoded_frame()
                .unwrap()
                .for_each_visible_byte_chunk(picture.simd_backend(), |chunk| hash.update(chunk));
            assert_eq!(u128::from_be_bytes(hash.finalize().into()), digest);
        }
    }
}

#[test]
fn no_extract_on_missing_context_bad_target_or_stop() {
    let units = parse_ivf_partial(EIGHT).frames;
    let missing = [units[0].payload, units[2].payload].concat();
    let extract =
        |input: &[u8], offset| extract_output(input, offset, DecodeLimits::DEFAULT, &|| false);
    assert!(extract(&missing, units[0].payload.len() as u64 + 3).is_err());
    assert!(extract(&EIGHT[..EIGHT.len() - 1], 344).is_err());
    assert!(matches!(
        extract(EIGHT, u64::MAX),
        Err(ExtractionError::Target)
    ));
    let external =
        include_bytes!("../../../tests/conformance/vectors/needs-external-hls/syn-lcr-64x64.ivf");
    assert!(matches!(
        extract(external, 47),
        Err(ExtractionError::Configuration)
    ));
    for stop_after in [0, 5] {
        let polls = std::cell::Cell::new(0);
        let result = extract_output(EIGHT, 344, DecodeLimits::DEFAULT, &|| {
            polls.set(polls.get() + 1);
            polls.get() > stop_after
        });
        assert!(matches!(result, Err(ExtractionError::Cancelled)));
    }
}

#[test]
fn malformed_payloads_keep_the_original_offset_and_all_prior_context() {
    let units = parse_ivf_partial(EIGHT).frames;
    let malformed = [2, 8, 0];
    let packets = [
        units[0].payload,
        &malformed,
        units[1].payload,
        units[2].payload,
    ];
    let mut ivf = EIGHT[..32].to_vec();
    ivf[24] = 4;
    for (i, packet) in packets.iter().enumerate() {
        write_ivf_frame(&mut ivf, 19 + i as u64, packet).unwrap();
    }
    let first = packets[0].len();
    for (input, overhead, header) in [(packets.concat(), 0, 0), (ivf, 12, 32)] {
        let target = header + 2 * overhead + first + 2;
        let plan = DiagnosticPrefixes::new(&input, target as u64, &|| false)
            .unwrap()
            .unwrap();
        assert_eq!((plan.target_unit(), plan.unit_count()), (1, 4));
        assert_eq!(plan.candidates().len(), 2);
        for (i, candidate) in plan.candidates().enumerate() {
            let end = target + 1 + i * (packets[2].len() + overhead);
            let mut expected = input[..end].to_vec();
            if header > 0 {
                expected[24] = (2 + i) as u8;
            }
            assert_eq!(candidate.unwrap(), expected);
        }
        let last = DiagnosticPrefixes::new(&input, input.len() as u64 - 1, &|| false)
            .unwrap()
            .unwrap();
        assert_eq!(last.candidates().len(), 0);
    }
}

#[test]
fn diagnostic_candidates_reject_unframed_data_external_state_and_cancel() {
    let plan = |input| DiagnosticPrefixes::new(input, 47, &|| false);
    let external =
        include_bytes!("../../../tests/conformance/vectors/needs-external-hls/syn-lcr-64x64.ivf");
    assert!(matches!(
        plan(external),
        Err(ExtractionError::Configuration)
    ));
    assert!(plan(&EIGHT[..EIGHT.len() - 1]).is_err());
    assert!(plan(&[1, 8, 3, 8]).is_err());
    assert!(matches!(
        plan(&[1, 9, 1, 8]),
        Err(ExtractionError::Boundary(0))
    ));
    let bridge =
        include_bytes!("../../../tests/conformance/vectors/valid/syn-bridge-celu-64x64.ivf");
    assert!(matches!(plan(bridge), Err(ExtractionError::Boundary(44))));
    assert!(matches!(plan(&bridge[44..]), Err(ExtractionError::Layers)));
    let short = [EIGHT, &[0]].concat();
    assert!(plan(&short).is_err());
    let excessive = [1, 8].repeat(splot_decode::extraction::MAX_UNITS + 1);
    assert!(matches!(plan(&excessive), Err(ExtractionError::Limit)));
    let polls = std::cell::Cell::new(0);
    assert!(matches!(
        DiagnosticPrefixes::new(EIGHT, 47, &|| {
            polls.set(polls.get() + 1);
            polls.get() > 2
        }),
        Err(ExtractionError::Cancelled)
    ));
    assert!(
        DiagnosticPrefixes::new(EIGHT, 33, &|| false)
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        DiagnosticPrefixes::new(EIGHT, 47, &|| true),
        Err(ExtractionError::Cancelled)
    ));
}
