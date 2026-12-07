// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(in crate::validator::tests) fn sequence_header_payload_mlayer_dep_cleared(
    seq_header_id: u32,
) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; uvlc(seq_header_id), zeros(11), uvlc(0) }
    crate::validator::tests::fixtures::tbits! { bits; uvlc(0), zeros(4), f(1, 2), f(1, 3) }
    crate::validator::tests::fixtures::tbits! { bits; f(1, 1), bit(1), f(3, 4), f(3, 4) }
    crate::validator::tests::fixtures::tbits! { bits; f(15, 4), f(7, 4), zeros(3), raw("11") }
    crate::validator::tests::fixtures::tbits! { bits; zeros(2) }
    append_non_single_child_configs(&mut bits);
    bits.into_bytes()
}

pub(in crate::validator::tests) fn local_ops_mlayer_obu(
    xlayer: u8,
    ops_id: u32,
    mlayer_map: u8,
    tlayer_maps: &[u8],
) -> Vec<u8> {
    assert_eq!(mlayer_map.count_ones() as usize, tlayer_maps.len());
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; bit(0), f(ops_id, 4), f(1, 3) }
    crate::validator::tests::fixtures::tbits! { bits; zeros(16) }
    let mut body = Bits::default();
    crate::validator::tests::fixtures::tbits! { body; zeros(2), f(u32::from(mlayer_map), 8) }
    for &tlayer_map in tlayer_maps {
        body.f(u32::from(tlayer_map), 4);
    }
    body.align();
    let body_bytes = (body.bits.len() / 8) as u32;
    bits.f(body_bytes, 8);
    bits.bits.extend_from_slice(&body.bits);
    annex_b_obu_with_header(
        &layer_obu_header(18, 0, 0, xlayer),
        &finish_extensible(bits),
    )
}

pub(in crate::validator::tests) fn global_ops_explicit_obu(
    ops_id: u32,
    target_xlayer: u8,
    mlayer_map: u8,
    tlayer_maps: &[u8],
) -> Vec<u8> {
    assert_eq!(mlayer_map.count_ones() as usize, tlayer_maps.len());
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; bit(0), f(ops_id, 4), f(1, 3) }
    crate::validator::tests::fixtures::tbits! { bits; zeros(14), f(1, 2) }
    let mut body = Bits::default();
    crate::validator::tests::fixtures::tbits! { body; zeros(2), f(1u32 << target_xlayer, 31) }
    crate::validator::tests::fixtures::tbits! { body; f(u32::from(mlayer_map), 8) }
    for &tlayer_map in tlayer_maps {
        body.f(u32::from(tlayer_map), 4);
    }
    body.align();
    let body_bytes = (body.bits.len() / 8) as u32;
    bits.f(body_bytes, 8);
    bits.bits.extend_from_slice(&body.bits);
    annex_b_obu_with_header(&layer_obu_header(18, 0, 0, 31), &finish_extensible(bits))
}

pub(in crate::validator::tests) fn append_lcr_embedded_layer_info(
    bits: &mut Bits,
    mlayer_map: u8,
    tlayer_maps: &[u8],
) {
    assert_eq!(mlayer_map.count_ones() as usize, tlayer_maps.len());
    bits.f(u32::from(mlayer_map), 8);
    let mut next_tlayer = 0usize;
    for j in 0u8..8 {
        if mlayer_map & (1u8 << j) == 0 {
            continue;
        }
        bits.f(u32::from(tlayer_maps[next_tlayer]), 4);
        next_tlayer += 1;
        bits.zeros(16);
        if j > 0 {
            bits.f(0, u32::from(j));
        }
        crate::validator::tests::fixtures::tbits! { bits; bit(1), align() }
    }
}

pub(in crate::validator::tests) fn append_lcr_embedded_layer_info_with_dims(
    bits: &mut Bits,
    mlayer_map: u8,
    tlayer_maps: &[u8],
    dims: &[(u32, u32)],
) {
    assert_eq!(mlayer_map.count_ones() as usize, tlayer_maps.len());
    assert_eq!(mlayer_map.count_ones() as usize, dims.len());
    bits.f(u32::from(mlayer_map), 8);
    let mut next = 0usize;
    for j in 0u8..8 {
        if mlayer_map & (1u8 << j) == 0 {
            continue;
        }
        crate::validator::tests::fixtures::tbits! { bits; f(u32::from(tlayer_maps[next]), 4) }
        crate::validator::tests::fixtures::tbits! { bits; zeros(16) }
        if j > 0 {
            bits.f(0, u32::from(j));
        }
        crate::validator::tests::fixtures::tbits! { bits; bit(0), uvlc(dims[next].0) }
        crate::validator::tests::fixtures::tbits! { bits; uvlc(dims[next].1) }
        next += 1;
        bits.align();
    }
}

pub(in crate::validator::tests) fn local_lcr_obu_with_expected_dims(
    xlayer: u8,
    local_id: u32,
    mlayer_map: u8,
    tlayer_maps: &[u8],
    dims: &[(u32, u32)],
) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; f(0, 3), f(local_id, 3), zeros(13) }
    crate::validator::tests::fixtures::tbits! { bits; bit(1), align() }
    append_lcr_embedded_layer_info_with_dims(&mut bits, mlayer_map, tlayer_maps, dims);
    extensible_obu_tail(&mut bits);
    annex_b_obu_with_header(&layer_obu_header(16, 0, 0, xlayer), &bits.into_bytes())
}

pub(in crate::validator::tests) fn local_lcr_obu_with_embedded(
    xlayer: u8,
    local_id: u32,
    mlayer_map: u8,
    tlayer_maps: &[u8],
) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; f(0, 3), f(local_id, 3), zeros(13) }
    crate::validator::tests::fixtures::tbits! { bits; bit(1), align() }
    append_lcr_embedded_layer_info(&mut bits, mlayer_map, tlayer_maps);
    extensible_obu_tail(&mut bits);
    annex_b_obu_with_header(&layer_obu_header(16, 0, 0, xlayer), &bits.into_bytes())
}

pub(in crate::validator::tests) fn global_lcr_obu_with_embedded(
    global_id: u32,
    target_xlayer: u8,
    mlayer_map: u8,
    tlayer_maps: &[u8],
) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; f(global_id, 3) }
    crate::validator::tests::fixtures::tbits! { bits; f(1u32 << target_xlayer, 31), zeros(2) }
    crate::validator::tests::fixtures::tbits! { bits; bit(1), zeros(19) }
    let mut body = Bits::default();
    crate::validator::tests::fixtures::tbits! { body; zeros(3), bit(1), align() }
    append_lcr_embedded_layer_info(&mut body, mlayer_map, tlayer_maps);
    let body_bytes = (body.bits.len() / 8) as u32;
    bits.f(body_bytes, 8);
    bits.bits.extend_from_slice(&body.bits);
    extensible_obu_tail(&mut bits);
    annex_b_obu_with_header(&layer_obu_header(16, 0, 0, 31), &bits.into_bytes())
}

pub(in crate::validator::tests) fn multi_frame_header_obu_with_layers(
    seq_header_id: u32,
    tlayer: u8,
    mlayer: u8,
) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; uvlc(seq_header_id), uvlc(0), zeros(4) }
    crate::validator::tests::fixtures::tbits! { bits; bit(1) }
    annex_b_obu_with_header(&layer_obu_header(3, tlayer, mlayer, 0), &bits.into_bytes())
}

pub(in crate::validator::tests) fn frame_obu_mfh_ref_with_layers(
    tlayer: u8,
    mlayer: u8,
    cur_mfh_id: u32,
) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; bit(1), uvlc(cur_mfh_id) }
    annex_b_obu_with_header(&layer_obu_header(4, tlayer, mlayer, 0), &bits.into_bytes())
}

pub(in crate::validator::tests) fn global_ops_layer0_inherited_obu(
    ops_id: u32,
    embedded_ops_id: u32,
    embedded_op_index: u32,
) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; bit(0), f(ops_id, 4), f(1, 3) }
    crate::validator::tests::fixtures::tbits! { bits; zeros(14), f(2, 2) }
    let mut body = Bits::default();
    crate::validator::tests::fixtures::tbits! { body; zeros(2), f(0b1, 31), bit(0) }
    crate::validator::tests::fixtures::tbits! { body; f(embedded_ops_id, 4) }
    crate::validator::tests::fixtures::tbits! { body; f(embedded_op_index, 3), align() }
    let body_bytes = (body.bits.len() / 8) as u32;
    bits.f(body_bytes, 8);
    bits.bits.extend_from_slice(&body.bits);
    annex_b_obu_with_header(&layer_obu_header(18, 0, 0, 31), &finish_extensible(bits))
}

#[test]
fn layer_dependency_core_cases_1() {
    {
        let data = obus![
            td_and_seq_header(0, 1, 1),
            local_ops_mlayer_obu(0, 0, 0b10, &[0b1])
        ];
        assert_err(&validate(&data), "ops/mlayer-dependency-missing");
    }
    {
        let data = obus![
            td_and_seq_header(0, 1, 1),
            local_ops_mlayer_obu(0, 0, 0b1, &[0b10])
        ];
        assert_err(&validate(&data), "ops/tlayer-dependency-missing");
    }
    {
        let data = obus![
            td_and_seq_header(0, 1, 1),
            local_ops_mlayer_obu(0, 0, 0b11, &[0b11, 0b11])
        ];
        assert_no_errs(
            &validate(&data),
            &[
                "ops/mlayer-dependency-missing",
                "ops/tlayer-dependency-missing",
            ],
        );
    }
    {
        let mut data = temporal_delimiter_obu();
        data.extend(annex_b_obu(
            0x04,
            &sequence_header_payload_mlayer_dep_cleared(0),
        ));
        data.extend(local_ops_mlayer_obu(0, 0, 0b10, &[0b1]));
        assert_no_err(&validate(&data), "ops/mlayer-dependency-missing");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_ops_mlayer_obu(0, 0, 0b10, &[0b1]),
            annex_b_obu(0x04, &sequence_header_payload(1, 1))
        ];
        assert_err_count(&validate(&data), "ops/mlayer-dependency-missing", 1);
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_ops_mlayer_obu(0, 0, 0b10, &[0b1])
        ];
        assert_no_errs(
            &validate(&data),
            &[
                "ops/mlayer-dependency-missing",
                "ops/tlayer-dependency-missing",
            ],
        );
    }
    {
        let data = obus![
            td_and_seq_header(0, 1, 1),
            local_ops_mlayer_obu(0, 0, 0b10, &[0b1])
        ];
        let options = ext_hls_seq(5);
        assert_no_err(
            &validate_opts(&data, &options),
            "ops/mlayer-dependency-missing",
        );
    }
    {
        let data = obus![
            td_and_seq_header(0, 1, 1),
            global_ops_explicit_obu(1, 0, 0b10, &[0b1]),
            global_ops_layer0_inherited_obu(0, 1, 0)
        ];
        let report = validate(&data);
        assert_err_count(&report, "ops/mlayer-dependency-missing", 1);
        assert_no_err(&report, "ops/tlayer-dependency-missing");
    }
    {
        let data = obus![
            td_and_seq_header(0, 1, 1),
            global_ops_explicit_obu(0, 0, 0b10, &[0b1])
        ];
        assert_err(&validate(&data), "ops/mlayer-dependency-missing");
    }
    {
        let data = obus![
            td_and_seq_header(0, 1, 1),
            local_ops_mlayer_obu(0, 0, 0b10, &[0b1]),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        assert_err_count(&validate(&data), "ops/mlayer-dependency-missing", 1);
    }
    {
        let mut data = temporal_delimiter_obu();
        data.extend(local_lcr_obu_with_embedded(0, 5, 0b10, &[0b1]));
        data.extend(annex_b_obu(
            0x04,
            &sequence_header_payload_with_lcr(0, 5, 1, 1),
        ));
        data.extend(frame_obu_direct_seq_ref(CLK_HEADER, 0));
        assert_err(&validate(&data), "lcr/mlayer-dependency-missing");
    }
    {
        let mut data = temporal_delimiter_obu();
        data.extend(global_lcr_obu_with_embedded(5, 3, 0b1, &[0b10]));
        data.extend(annex_b_obu_with_header(
            &layer_obu_header(1, 0, 0, 3),
            &sequence_header_payload_with_lcr(0, 5, 1, 1),
        ));
        data.extend(frame_obu_direct_seq_ref_layer(4, 0, 0, 3, 0));
        assert_err(&validate(&data), "lcr/tlayer-dependency-missing");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_lcr_obu_with_embedded(0, 5, 0b11, &[0b11, 0b11]),
            annex_b_obu(0x04, &sequence_header_payload_with_lcr(0, 5, 1, 1)),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        assert_no_errs(
            &validate(&data),
            &[
                "lcr/mlayer-dependency-missing",
                "lcr/tlayer-dependency-missing",
            ],
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_lcr_obu_with_embedded(0, 5, 0b10, &[0b1]),
            annex_b_obu(0x04, &sequence_header_payload(1, 1))
        ];
        assert_no_errs(
            &validate(&data),
            &[
                "lcr/mlayer-dependency-missing",
                "lcr/tlayer-dependency-missing",
            ],
        );
    }
}

#[test]
fn layer_dependency_core_batch_1() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_lcr_obu_with_expected_dims(0, 5, 0b1, &[0b1], &[(17, 8)],),
            annex_b_obu(0x04, &sequence_header_payload_with_lcr(0, 5, 1, 1),),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        assert_err_sec(
            &validate(&data),
            "lcr/max-expected-dims-exceed-sequence-max",
            "6.8.9",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_lcr_obu_with_expected_dims(0, 5, 0b1, &[0b1], &[(16, 8)],),
            annex_b_obu(0x04, &sequence_header_payload_with_lcr(0, 5, 1, 1),),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        assert_no_err(
            &validate(&data),
            "lcr/max-expected-dims-exceed-sequence-max",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_lcr_obu_with_expected_dims(0, 5, 0b1, &[0b1], &[(17, 8)],),
            annex_b_obu(0x04, &sequence_header_payload_with_lcr(0, 5, 1, 1),)
        ];
        assert_no_err(
            &validate(&data),
            "lcr/max-expected-dims-exceed-sequence-max",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_lcr_obu_with_expected_dims(0, 5, 0b1, &[0b1], &[(17, 8)],),
            annex_b_obu(0x04, &sequence_header_payload_with_lcr(0, 5, 1, 1),),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        let options = ext_hls_empty();
        assert_no_err(
            &validate_opts(&data, &options),
            "lcr/max-expected-dims-exceed-sequence-max",
        );
    }
    {
        let td = temporal_delimiter_obu();
        let lcr = local_lcr_obu_with_embedded(0, 5, 0b10, &[0b1]);
        let seq_start = (td.len() + lcr.len()) as u64;
        let mut data = td;
        data.extend(lcr);
        data.extend(annex_b_obu(
            0x04,
            &sequence_header_payload_with_lcr(0, 5, 1, 1),
        ));
        data.extend(frame_obu_direct_seq_ref(CLK_HEADER, 0));
        let report = validate(&data);
        let offsets: Vec<_> = report
            .errors()
            .filter(|d| d.rule_id == "lcr/mlayer-dependency-missing")
            .map(|d| d.byte_offset)
            .collect();
        assert!(
            matches!(offsets.as_slice(), [Some(offset)] if offset.get() < seq_start),
            "exactly one diagnostic pointing at the LCR OBU (before byte {seq_start}) was \
         expected; report was: {report}"
        );
    }
}

#[test]
fn layer_dependency_core_cases_2() {
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_lcr_obu_with_embedded(0, 5, 0b10, &[0b1]),
            annex_b_obu(0x04, &sequence_header_payload_with_lcr(0, 5, 1, 1),),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ];
        assert_err_count(&validate(&data), "lcr/mlayer-dependency-missing", 1);
    }
    {
        let data = obus![
            td_and_seq_header(0, 1, 1),
            multi_frame_header_obu_with_layers(0, 0, 1),
            frame_obu_mfh_ref(CLK_HEADER, 1)
        ];
        assert_err(
            &validate(&data),
            "frame-header/mfh-mlayer-dependency-missing",
        );
    }
    {
        let data = obus![
            td_and_seq_header(0, 1, 1),
            multi_frame_header_obu_with_layers(0, 1, 0),
            frame_obu_mfh_ref(CLK_HEADER, 1)
        ];
        assert_err(
            &validate(&data),
            "frame-header/mfh-tlayer-dependency-missing",
        );
    }
    {
        let data = obus![
            td_and_seq_header(0, 1, 1),
            multi_frame_header_obu(0),
            frame_obu_mfh_ref_with_layers(1, 1, 1)
        ];
        assert_no_errs(
            &validate(&data),
            &[
                "frame-header/mfh-mlayer-dependency-missing",
                "frame-header/mfh-tlayer-dependency-missing",
            ],
        );
    }
    {
        let data = obus![td_and_seq_header(0, 1, 1), frame_obu_mfh_ref(CLK_HEADER, 2)];
        let report = validate(&data);
        assert_err(&report, "hls/unavailable-multi-frame-header");
        assert_no_errs(
            &report,
            &[
                "frame-header/mfh-mlayer-dependency-missing",
                "frame-header/mfh-tlayer-dependency-missing",
            ],
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            multi_frame_header_obu_with_layers(5, 0, 1),
            frame_obu_mfh_ref(CLK_HEADER, 1)
        ];
        let options = ext_hls_seq(5);
        assert_no_errs(
            &validate_opts(&data, &options),
            &[
                "frame-header/mfh-mlayer-dependency-missing",
                "frame-header/mfh-tlayer-dependency-missing",
            ],
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            multi_frame_header_obu_with_layers(5, 0, 1),
            frame_obu_mfh_ref(CLK_HEADER, 1)
        ];
        let report = validate(&data);
        assert_err(&report, "hls/unavailable-sequence-header");
        assert_no_errs(
            &report,
            &[
                "frame-header/mfh-mlayer-dependency-missing",
                "frame-header/mfh-tlayer-dependency-missing",
            ],
        );
    }
}

fn film_grain_obu_at_layer(update_flags: u32, chroma_idc: u32, tlayer: u8, mlayer: u8) -> Vec<u8> {
    let mut bits = Bits::default();
    crate::validator::tests::fixtures::tbits! { bits; f(update_flags, 8), uvlc(chroma_idc) }
    for _ in 0..update_flags.count_ones() {
        append_minimal_film_grain_model(&mut bits);
    }
    crate::validator::tests::fixtures::tbits! { bits; bit(1), align() }
    annex_b_obu_with_header(&layer_obu_header(23, tlayer, mlayer, 0), &bits.into_bytes())
}

#[test]
fn layer_dependency_core_cases_3() {
    {
        let seq = FrameCoreSeq {
            film_grain_params_present: true,
            max_mlayer_id: 1,
            ..FrameCoreSeq::base()
        };
        let data = obus![
            td_and_frame_core_seq(seq),
            film_grain_obu_at_layer(1 << 0, 0, 0, 1),
            sef_with_applied_grain(0)
        ];
        assert_err(
            &validate(&data),
            "frame-header/film-grain-mlayer-dependency-missing",
        );
    }
    {
        let seq = FrameCoreSeq {
            film_grain_params_present: true,
            max_tlayer_id: 1,
            ..FrameCoreSeq::base()
        };
        let data = obus![
            td_and_frame_core_seq(seq),
            film_grain_obu_at_layer(1 << 0, 0, 1, 0),
            sef_with_applied_grain(0)
        ];
        assert_err(
            &validate(&data),
            "frame-header/film-grain-tlayer-dependency-missing",
        );
    }
    {
        let seq = FrameCoreSeq {
            film_grain_params_present: true,
            ..FrameCoreSeq::base()
        };
        let data = obus![
            td_and_frame_core_seq(seq),
            film_grain_obu_bytes(1 << 0, 2),
            sef_with_applied_grain(0)
        ];
        assert_err(
            &validate(&data),
            "frame-header/film-grain-chroma-idc-mismatch",
        );
    }
}

#[test]
fn layer_dependency_core_batch_2() {
    {
        let seq = FrameCoreSeq {
            film_grain_params_present: true,
            max_mlayer_id: 1,
            ..FrameCoreSeq::base()
        };
        let data = obus![
            td_and_frame_core_seq(seq),
            film_grain_obu_bytes(1 << 0, 0),
            sef_with_applied_grain(0)
        ];
        let report = validate(&data);
        assert!(
            !has_error(&report, "frame-header/film-grain-mlayer-dependency-missing")
                && !has_error(&report, "frame-header/film-grain-tlayer-dependency-missing")
                && !has_error(&report, "frame-header/film-grain-chroma-idc-mismatch"),
            "satisfied film-grain layer-dependency / chroma constraints must be silent; \
         report was: {report}"
        );
    }
    {
        let seq = FrameCoreSeq {
            film_grain_params_present: true,
            ..FrameCoreSeq::base()
        };
        let data = obus![td_and_frame_core_seq(seq), sef_with_applied_grain(0)];
        let report = validate(&data);
        assert_err(&report, "frame-header/film-grain-model-unavailable");
        assert!(
            !has_error(&report, "frame-header/film-grain-mlayer-dependency-missing")
                && !has_error(&report, "frame-header/film-grain-tlayer-dependency-missing")
                && !has_error(&report, "frame-header/film-grain-chroma-idc-mismatch"),
            "an unavailable film-grain model must not be layer-checked; report was: {report}"
        );
    }
    {
        let seq = FrameCoreSeq {
            film_grain_params_present: true,
            max_mlayer_id: 1,
            ..FrameCoreSeq::base()
        };
        let data = obus![
            td_and_frame_core_seq(seq),
            film_grain_obu_at_layer(1 << 0, 2, 0, 1),
            sef_with_applied_grain(0)
        ];
        let options = ext_hls_empty();
        let report = validate_opts(&data, &options);
        assert!(
            !has_error(&report, "frame-header/film-grain-mlayer-dependency-missing")
                && !has_error(&report, "frame-header/film-grain-tlayer-dependency-missing")
                && !has_error(&report, "frame-header/film-grain-chroma-idc-mismatch"),
            "a Provided external-HLS mode must suppress the film-grain layer-dependency / chroma \
         checks; report was: {report}"
        );
    }
    {
        let seq = FrameCoreSeq {
            film_grain_params_present: true,
            ..FrameCoreSeq::base()
        };
        let data = obus![
            td_and_frame_core_seq(seq),
            film_grain_obu_bytes(1 << 0, 2),
            super::rap_replay_foundation::clk_intra_frame_applying_grain(0)
        ];
        assert_err(
            &validate(&data),
            "frame-header/film-grain-chroma-idc-mismatch",
        );
    }
    {
        let seq = FrameCoreSeq {
            film_grain_params_present: true,
            ..FrameCoreSeq::base()
        };
        let data = obus![
            td_and_frame_core_seq(seq),
            film_grain_obu_bytes(1 << 0, 4),
            sef_with_applied_grain(0)
        ];
        let report = validate(&data);
        assert_err(&report, "film-grain/chroma-idc-out-of-range");
        assert_no_err(&report, "frame-header/film-grain-chroma-idc-mismatch");
    }
}
