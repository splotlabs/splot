// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;
use crate::{ExternalHlsError, ExternalHlsMode, ExternalHlsObjects};

fn external_options(bytes: &[u8]) -> ValidationOptions {
    ValidationOptions {
        external_hls: ExternalHlsMode::Objects(ExternalHlsObjects::from_annex_b(bytes).unwrap()),
    }
}

#[test]
fn external_sequence_header_contents_apply_when_a_frame_activates_the_key() {
    let stream = obus![
        td(),
        frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
        annex_b_obu_with_header(&layer_obu_header(6, 2, 0, 0), &[])
    ];
    let v = Validator::new(false);
    for (limit, exceeds) in [(1, true), (2, false)] {
        let opts = external_options(&sequence_header_obu_for_xlayer(0, limit, 0));
        let r = v.validate_bytes_with_options(&stream, &opts);
        assert_no_err(&r, "hls/unavailable-sequence-header");
        assert_eq!(
            has_error(&r, "sequence-state/tlayer-exceeds-max"),
            exceeds,
            "{r}"
        );
        assert_eq!(
            v.validate_reader_with_options(stream.as_slice(), &opts)
                .unwrap()
                .to_string(),
            r.to_string()
        );
    }
}

#[test]
fn external_hls_batch_1() {
    let opts0 = external_options(&sequence_header_obu_for_xlayer(0, 0, 0));
    assert_err(
        &validate_opts(
            &obus![td(), frame_obu_direct_seq_ref_layer(4, 0, 0, 1, 0)],
            &opts0,
        ),
        "hls/unavailable-sequence-header",
    );
    assert_no_errs(
        &validate_opts(
            &obus![
                td_and_seq_header(0, 2, 0),
                frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
                annex_b_obu_with_header(&layer_obu_header(6, 2, 0, 0), &[])
            ],
            &opts0,
        ),
        &[
            "sequence-state/tlayer-exceeds-max",
            "hls/repeated-sequence-header-not-identical",
        ],
    );
    let r = validate_opts(
        &obus![
            td(),
            brt_dependent_obu(31, 3, 3),
            global_ops_obu(false, 3, 3),
            brt_dependent_obu(31, 3, 3),
            global_ops_obu(false, 3, 0),
            brt_dependent_obu(31, 3, 3)
        ],
        &external_options(&global_ops_obu(false, 3, 2)),
    );
    assert_err_count(&r, "brt/ops-count-mismatch", 1);
    assert_err_msg(&r, "brt/ops-count-mismatch", "supplied externally");
    assert_err_count(&r, "brt/unavailable-operating-point-set", 1);
}

#[test]
fn external_snapshot_checks_complete_objects_and_exact_unique_keys() {
    let first = sequence_header_obu_for_xlayer(0, 0, 0);
    let second = sequence_header_obu_for_xlayer(1, 0, 0);
    let ops = global_ops_obu(false, 3, 2);
    let objs = ExternalHlsObjects::from_annex_b(&obus![&second, &ops, &first]).unwrap();
    assert_eq!(
        objs.sequence_headers()
            .map(|(x, id)| (x.get(), id.get()))
            .collect::<Vec<_>>(),
        [(0, 0), (1, 0)]
    );
    assert_eq!(
        objs.operating_point_sets()
            .map(|(x, id)| (x.get(), id))
            .collect::<Vec<_>>(),
        [(31, 3)]
    );
    assert!(matches!(
        ExternalHlsObjects::from_annex_b(&[]),
        Err(ExternalHlsError::Empty)
    ));
    assert!(matches!(
        ExternalHlsObjects::from_annex_b(&obus![&first, &first]),
        Err(ExternalHlsError::Duplicate { .. })
    ));
    assert!(matches!(
        ExternalHlsObjects::from_annex_b(&first[..first.len() - 1]),
        Err(ExternalHlsError::Syntax(_))
    ));
    assert!(
        matches!(ExternalHlsObjects::from_annex_b(&local_ops_obu(2, false, 0, 1, 2, false, 0)), Err(ExternalHlsError::InvalidObject(d)) if d.rule_id == "ops/local-reserved-bits-nonzero")
    );
    assert!(matches!(
        ExternalHlsObjects::from_annex_b(&global_ops_obu(false, 3, 0)),
        Err(ExternalHlsError::Unsupported { .. })
    ));
    assert!(matches!(
        ExternalHlsObjects::from_annex_b(&global_ops_inherited_obu(0, 1, 0)),
        Err(ExternalHlsError::Unsupported { .. })
    ));
}

#[test]
fn external_hls_batch_2() {
    let opts = external_options(&sequence_header_obu_for_xlayer(0, 0, 0));
    for (ft, want) in [(4, false), (7, true)] {
        let s = obus![
            td(),
            frame_obu_direct_seq_ref_layer(4, 0, 0, 0, 0),
            td_and_seq_header(0, 2, 0),
            frame_obu_direct_seq_ref_layer(ft, 0, 0, 0, 0)
        ];
        assert_eq!(
            has_error(
                &validate_opts(&s, &opts),
                "hls/repeated-sequence-header-not-identical"
            ),
            want
        );
    }
    let s = obus![td_and_seq(3), td(), frame_obu_direct_seq_ref(CLK_HEADER, 3)];
    for (id, want) in [(3, false), (4, true)] {
        let opts = external_options(&annex_b_obu(
            0x04,
            &sequence_header_payload_with_id(id, 1, 1),
        ));
        assert_eq!(
            has_error(
                &validate_opts(&s, &opts),
                "hls/unavailable-at-random-access-point"
            ),
            want
        );
    }
}

#[test]
fn external_sequence_header_supplies_state_for_avm_fixture() {
    use splot_core::{annexb::parse_annex_b_obus, ivf::parse_ivf_partial, types::ObuType};
    let fixture = include_bytes!(
        "../../../../../tests/conformance/vectors/valid/syn-3frame-padded-filters-422-134x69-10bit-q150.ivf"
    );
    let input = parse_ivf_partial(fixture);
    assert!(input.error.is_none());
    let mut stream: Vec<_> = input
        .frames
        .into_iter()
        .flat_map(|f| f.payload.iter().copied())
        .collect();
    let mut start = 0;
    let range = parse_annex_b_obus(&stream)
        .unwrap()
        .into_iter()
        .find_map(|obu| {
            let end = usize::try_from(obu.offset.get() + u64::from(obu.size)).unwrap();
            let r = core::mem::replace(&mut start, end)..end;
            (obu.header.obu_type == ObuType::SequenceHeader).then_some(r)
        })
        .unwrap();
    let opts = external_options(&stream[range.clone()]);
    stream.drain(range);
    let v = Validator::new(false);
    assert_err(
        &v.validate_bytes(&stream),
        "hls/unavailable-sequence-header",
    );
    let exec = v.validate_reader_with_evidence(
        stream.as_slice(),
        &opts,
        ValidationLimits {
            max_unit_bytes: 8192,
            max_obus: 64,
            max_diagnostics: 64,
        },
        || false,
    );
    assert!(matches!(exec.completion, ValidationCompletion::EndOfInput));
    assert_eq!(exec.counts.errors, 0, "{}", exec.report);
}
