// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(in crate::validator::tests) fn frame_hash_payload(reserved: u8) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; zeros(7), bit(reserved) }
    for _ in 0..16 {
        bits.f(0, 8);
    }
    bits.align();
    metadata_short_payload(0x00, 5, &bits.into_bytes())
}

#[test]
fn metadata_semantics_cases_1() {
    {
        let report = validate(&global_metadata_short_stream(&frame_hash_payload(1)));
        assert!(
            has_warning(&report, "metadata/decoded-frame-hash-reserved-nonzero"),
            "report was: {report}"
        );
    }
    {
        let report = validate(&global_metadata_short_stream(&frame_hash_payload(0)));
        assert!(
            !has_warning(&report, "metadata/decoded-frame-hash-reserved-nonzero"),
            "report was: {report}"
        );
    }
    {
        let payload = metadata_short_payload(0x00, 8, &[0x68]);
        assert_err(
            &validate(&global_metadata_short_stream(&payload)),
            "metadata/scan-type-pic-struct-reserved",
        );
    }
    {
        let payload = [0x08, 0x04, 0x80];
        let report = validate(&global_metadata_short_stream(&payload));
        assert!(
            !report.errors().any(|d| d.rule_id.starts_with("metadata/")),
            "report was: {report}"
        );
    }
}

pub(in crate::validator::tests) fn group_unit_payload(
    layer_idc: u8,
    persistence_idc: u8,
) -> Vec<u8> {
    assert_ne!(layer_idc, 3, "LAYER_VALUES would require layer-map bytes");
    vec![
        0x00,
        0x00,
        0x00,
        0x06,
        0x00,
        (layer_idc << 5) | ((persistence_idc & 0x07) << 2),
        0x00,
        0x80,
    ]
}

#[test]
fn metadata_semantics_batch_1() {
    {
        let short = metadata_short_payload(0x04, 1, &[0x12, 0x34, 0x56, 0x78]);
        let report = validate(&global_metadata_short_stream(&short));
        assert!(
            has_warning(&report, "metadata/persistence-idc-reserved"),
            "report was: {report}"
        );
        assert!(
            only_lacks_coded_layer(&report),
            "a reserved value is a warning, not an error: {report}"
        );
        let report = Validator::new(false)
            .validate_bytes(&global_metadata_group_stream(&group_unit_payload(0, 4)));
        assert!(
            has_warning(&report, "metadata/persistence-idc-reserved"),
            "report was: {report}"
        );
        assert!(only_lacks_coded_layer(&report), "report was: {report}");
    }
    {
        let short = metadata_short_payload(0x01, 1, &[0x12, 0x34, 0x56, 0x78]);
        let report = validate(&global_metadata_short_stream(&short));
        assert!(
            !has_warning(&report, "metadata/persistence-idc-reserved"),
            "report was: {report}"
        );
        let report = Validator::new(false)
            .validate_bytes(&global_metadata_group_stream(&group_unit_payload(0, 1)));
        assert!(
            !has_warning(&report, "metadata/persistence-idc-reserved"),
            "report was: {report}"
        );
        let cancelled = [0x0C, 0x01, 0x80];
        let report = validate(&global_metadata_short_stream(&cancelled));
        assert!(
            !has_warning(&report, "metadata/persistence-idc-reserved"),
            "a cancel unit must not warn about its persistence bits: {report}"
        );
    }
    {
        let report = Validator::new(false)
            .validate_bytes(&global_metadata_group_stream(&group_unit_payload(4, 1)));
        assert!(
            has_warning(&report, "metadata/group-layer-idc-reserved"),
            "report was: {report}"
        );
        assert!(only_lacks_coded_layer(&report), "report was: {report}");
    }
    {
        let report = Validator::new(false)
            .validate_bytes(&global_metadata_group_stream(&group_unit_payload(2, 1)));
        assert!(
            !has_warning(&report, "metadata/group-layer-idc-reserved"),
            "report was: {report}"
        );
    }
}

pub(in crate::validator::tests) fn metadata_short_obu_at(
    xlayer: u8,
    first: u8,
    metadata_type: u8,
    unit: &[u8],
) -> Vec<u8> {
    annex_b_obu_with_header(
        &layer_obu_header(8, 0, 0, xlayer),
        &metadata_short_payload(first, metadata_type, unit),
    )
}

#[test]
fn cancel_unknown_type_emits_nothing() {
    let report = validate(&global_metadata_short_stream(&[0x08, 0x05, 0x80]));
    assert!(only_lacks_coded_layer(&report), "report was: {report}");
    assert_eq!(report.warnings().count(), 0, "report was: {report}");
    assert!(
        !report
            .diagnostics
            .iter()
            .any(|d| d.rule_id.starts_with("metadata/")),
        "report was: {report}"
    );
}

#[test]
fn metadata_truncated_observer_is_silent() {
    use splot_core::annexb::parse_annex_b_obus;
    let data = obus![
        temporal_delimiter_obu(),
        annex_b_obu_with_header(&layer_obu_header(8, 0, 0, 31), &[0x00, 0x01],),
        annex_b_obu_with_header(&layer_obu_header(9, 0, 0, 31), &[0x00],)
    ];
    let validation = validate(&data);
    assert_err(&validation, "metadata/unit-payload-underflow");
    assert_err(&validation, "bitstream/parse-error");
    assert!(
        !validation.diagnostics.iter().any(|diagnostic| {
            matches!(
                diagnostic.rule_id.as_str(),
                "metadata/hdr-cll-repeat-content-differs"
                    | "metadata/hdr-mdcv-repeat-content-differs"
                    | "metadata/hdr-cll-first-coded-picture"
                    | "metadata/hdr-mdcv-first-coded-picture"
            )
        }),
        "malformed metadata must not create stateful semantic false positives: {validation}"
    );
    let obus = parse_annex_b_obus(&data).unwrap_or_default();
    assert_eq!(obus.len(), 3, "the test stream must parse into three OBUs");
    let options = ValidationOptions::default();
    let mut observer_report = ValidationReport::new();
    let mut context = ValidatorContext::default();
    for obu in &obus {
        let mut parsed = crate::checks::ParsedObuPayload::parse(obu);
        context.observe_obu(obu, &mut parsed, &options, &mut observer_report);
    }
    assert!(
        observer_report.diagnostics.is_empty(),
        "the state observer must leave malformed-payload reporting to the validator checks: \
         {observer_report}"
    );
}

pub(in crate::validator::tests) fn hdr_mdcv_unit(luminance_min: u32) -> Vec<u8> {
    let mut unit = Vec::new();
    for v in [10u16, 20, 30, 40, 50, 60, 70, 80] {
        unit.extend_from_slice(&v.to_be_bytes());
    }
    unit.extend_from_slice(&1_000_000u32.to_be_bytes());
    unit.extend_from_slice(&luminance_min.to_be_bytes());
    unit
}

#[test]
fn metadata_semantics_batch_2() {
    {
        let unit = [0x12, 0x34, 0x56, 0x78];
        let data = obus![
            global_metadata_short_stream(&metadata_short_payload(0x11, 1, &unit)),
            annex_b_obu_with_header(
                &layer_obu_header(8, 0, 0, 31),
                &metadata_short_payload(0x11, 1, &unit),
            )
        ];
        assert_no_err(&validate(&data), "metadata/hdr-cll-repeat-content-differs");
    }
    {
        let data = obus![
            global_metadata_short_stream(&metadata_short_payload(
                0x11,
                1,
                &[0x12, 0x34, 0x56, 0x78]
            )),
            annex_b_obu_with_header(
                &layer_obu_header(8, 0, 0, 31),
                &metadata_short_payload(0x11, 1, &[0x99, 0x99, 0x56, 0x78]),
            ),
            annex_b_obu_with_header(
                &layer_obu_header(8, 0, 0, 31),
                &metadata_short_payload(0x01, 1, &[0x00, 0x01, 0x56, 0x78]),
            )
        ];
        assert_err_count(
            &validate(&data),
            "metadata/hdr-cll-repeat-content-differs",
            1,
        );
    }
}

#[test]
fn metadata_semantics_cases_2() {
    {
        let mut data =
            global_metadata_short_stream(&metadata_short_payload(0x11, 2, &hdr_mdcv_unit(5)));
        data.extend(annex_b_obu_with_header(
            &layer_obu_header(8, 0, 0, 31),
            &metadata_short_payload(0x11, 2, &hdr_mdcv_unit(9)),
        ));
        assert_err(&validate(&data), "metadata/hdr-mdcv-repeat-content-differs");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 0)),
            metadata_short_obu_at(0, 0x11, 1, &[0x12, 0x34, 0x56, 0x78]),
            temporal_delimiter_obu(),
            annex_b_obu(0x10, &[]),
            metadata_short_obu_at(0, 0x11, 1, &[0x99, 0x99, 0x56, 0x78])
        ];
        assert_no_err(&validate(&data), "metadata/hdr-cll-repeat-content-differs");
    }
    {
        let mut data = global_metadata_short_stream(&metadata_short_payload(
            0x11,
            1,
            &[0x12, 0x34, 0x56, 0x78],
        ));
        data.extend(annex_b_obu(0x04, &sequence_header_payload(0, 0)));
        data.extend(metadata_short_obu_at(0, 0x21, 1, &[0x99, 0x99, 0x56, 0x78]));
        assert_err(&validate(&data), "metadata/hdr-cll-repeat-content-differs");
    }
    {
        let unit = [0x12, 0x34, 0x56, 0x78];
        let data = obus![
            global_metadata_short_stream(&metadata_short_payload(0x11, 1, &unit)),
            annex_b_obu(0x04, &sequence_header_payload(0, 0)),
            metadata_short_obu_at(0, 0x21, 1, &unit)
        ];
        assert_no_err(&validate(&data), "metadata/hdr-cll-repeat-content-differs");
    }
    {
        let mut data = global_metadata_short_stream(&metadata_short_payload(
            0x01,
            1,
            &[0x12, 0x34, 0x56, 0x78],
        ));
        data.extend(annex_b_obu_with_header(
            &layer_obu_header(8, 0, 0, 31),
            &metadata_short_payload(0x01, 1, &[0x99, 0x99, 0x56, 0x78]),
        ));
        assert_no_err(&validate(&data), "metadata/hdr-cll-repeat-content-differs");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu_with_header(
                &layer_obu_header(8, 0, 0, 31),
                &metadata_short_payload(0x11, 1, &[0x12, 0x34, 0x56, 0x78]),
            ),
            annex_b_obu(0x04, &sequence_header_payload(0, 0)),
            temporal_delimiter_obu(),
            metadata_short_obu_at(0, 0x21, 1, &[0x99, 0x99, 0x56, 0x78]),
            annex_b_obu(0x10, &[])
        ];
        assert_no_err(&validate(&data), "metadata/hdr-cll-repeat-content-differs");
    }
}

pub(in crate::validator::tests) fn global_group_cll_obu(
    xlayer_map: u32,
    content: [u8; 4],
) -> Vec<u8> {
    let map_count = xlayer_map.count_ones() as u8;
    let mut payload = vec![
        0x00,
        0x00,
        0x01,
        (1 + 2 + 4 + map_count) << 1,
        0x04,
        0x64,
        0x00,
    ];
    payload.extend_from_slice(&xlayer_map.to_be_bytes());
    payload.extend(std::iter::repeat_n(0b0000_0010u8, usize::from(map_count)));
    payload.extend_from_slice(&content);
    payload.push(0x80);
    annex_b_obu_with_header(&layer_obu_header(9, 0, 0, 31), &payload)
}

#[test]
fn metadata_semantics_batch_3() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_group_cll_obu(0b01, [0x12, 0x34, 0x56, 0x78]),
            global_group_cll_obu(0b10, [0x99, 0x99, 0x56, 0x78])
        ];
        assert_no_err(&validate(&data), "metadata/hdr-cll-repeat-content-differs");
        let data = obus![
            temporal_delimiter_obu(),
            global_group_cll_obu(0b0011, [0x12, 0x34, 0x56, 0x78]),
            global_group_cll_obu(0b1100, [0x99, 0x99, 0x56, 0x78])
        ];
        assert_no_err(&validate(&data), "metadata/hdr-cll-repeat-content-differs");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_group_cll_obu(0b01, [0x12, 0x34, 0x56, 0x78]),
            global_group_cll_obu(0b11, [0x99, 0x99, 0x56, 0x78])
        ];
        let report = validate(&data);
        let finding = report
            .errors()
            .find(|d| d.rule_id == "metadata/hdr-cll-repeat-content-differs");
        assert!(
            finding.is_some_and(|finding| finding
                .message
                .contains("obu_xlayer_id 0 / obu_mlayer_id 1")),
            "overlapping global LAYER_VALUES targeting must be compared and the \
         finding must name a shared embedded layer; report was: {report}"
        );
        assert_err_count(&report, "metadata/hdr-cll-repeat-content-differs", 1);
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            annex_b_obu(0x04, &sequence_header_payload(0, 0)),
            metadata_short_obu_at(0, 0x11, 1, &[0x12, 0x34, 0x56, 0x78]),
            temporal_delimiter_obu(),
            metadata_short_obu_at(0, 0x11, 1, &[0x99, 0x99, 0x56, 0x78])
        ];
        assert_err(&validate(&data), "metadata/hdr-cll-repeat-content-differs");
    }
}
