// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

pub(in crate::validator::tests) fn extensible_obu_tail(bits: &mut Bits) {
    bits.bit(0);
    bits.bit(1);
}

pub(in crate::validator::tests) fn global_lcr_obu(
    global_id: u32,
    xlayer_map: u32,
    atlas_id: Option<u32>,
) -> Vec<u8> {
    let mut bits = Bits::default();
    bits.f(global_id, 3);
    bits.f(xlayer_map, 31);
    bits.zeros(4);
    bits.bit(u8::from(atlas_id.is_some()));
    bits.zeros(9);
    bits.f(atlas_id.unwrap_or(0), 3);
    bits.f(0, 5);
    extensible_obu_tail(&mut bits);
    annex_b_obu_with_header(&layer_obu_header(16, 0, 0, 31), &bits.into_bytes())
}

pub(in crate::validator::tests) fn global_lcr_obu_with_nonzero_reserved() -> Vec<u8> {
    let mut bits = Bits::default();
    bits.f(1, 3);
    bits.f(0b1, 31);
    bits.zeros(17);
    bits.f(0b1_0001, 5);
    extensible_obu_tail(&mut bits);
    annex_b_obu_with_header(&layer_obu_header(16, 0, 0, 31), &bits.into_bytes())
}

pub(in crate::validator::tests) fn local_lcr_obu(
    xlayer: u8,
    global_id: u32,
    local_id: u32,
    local_atlas_id: Option<u32>,
) -> Vec<u8> {
    let mut bits = Bits::default();
    bits.f(global_id, 3);
    bits.f(local_id, 3);
    bits.bit(0);
    bits.bit(u8::from(local_atlas_id.is_some()));
    bits.f(local_atlas_id.unwrap_or(0), 3);
    bits.zeros(9);
    bits.align();
    extensible_obu_tail(&mut bits);
    annex_b_obu_with_header(&layer_obu_header(16, 0, 0, xlayer), &bits.into_bytes())
}

pub(in crate::validator::tests) fn atlas_obu(xlayer: u8, atlas_segment_id: u32) -> Vec<u8> {
    let mut bits = Bits::default();
    bits.f(atlas_segment_id, 3);
    bits.uvlc(2);
    bits.uvlc(0);
    bits.uvlc(0);
    bits.bit(0);
    extensible_obu_tail(&mut bits);
    annex_b_obu_with_header(&layer_obu_header(17, 0, 0, xlayer), &bits.into_bytes())
}

pub(in crate::validator::tests) fn atlas_obu_bad_mode(xlayer: u8) -> Vec<u8> {
    let mut bits = Bits::default();
    bits.f(0, 3);
    bits.uvlc(5);
    extensible_obu_tail(&mut bits);
    annex_b_obu_with_header(&layer_obu_header(17, 0, 0, xlayer), &bits.into_bytes())
}

pub(in crate::validator::tests) fn atlas_multistream_obu(xlayer: u8) -> Vec<u8> {
    let mut bits = Bits::default();
    bits.f(0, 3);
    bits.uvlc(3);
    bits.uvlc(0);
    bits.uvlc(0);
    bits.uvlc(0);
    bits.zeros(6);
    bits.uvlc(0);
    bits.uvlc(0);
    bits.uvlc(0);
    bits.uvlc(0);
    bits.bit(0);
    extensible_obu_tail(&mut bits);
    annex_b_obu_with_header(&layer_obu_header(17, 0, 0, xlayer), &bits.into_bytes())
}

pub(in crate::validator::tests) fn atlas_basic_duplicate_stream_obu(xlayer: u8) -> Vec<u8> {
    let mut bits = Bits::default();
    bits.f(0, 3);
    bits.uvlc(1);
    bits.bit(1);
    bits.uvlc(0);
    bits.uvlc(0);
    bits.uvlc(1);
    for _ in 0..2 {
        bits.f(5, 5);
        bits.uvlc(0);
        bits.uvlc(0);
        bits.uvlc(0);
        bits.uvlc(0);
    }
    bits.bit(0);
    extensible_obu_tail(&mut bits);
    annex_b_obu_with_header(&layer_obu_header(17, 0, 0, xlayer), &bits.into_bytes())
}

pub(in crate::validator::tests) fn atlas_multistream_duplicate_stream_obu() -> Vec<u8> {
    let mut bits = Bits::default();
    bits.f(0, 3);
    bits.uvlc(3);
    bits.uvlc(0);
    bits.uvlc(0);
    bits.uvlc(1);
    bits.bit(0);
    for _ in 0..2 {
        bits.f(5, 5);
        bits.uvlc(0);
        bits.uvlc(0);
        bits.uvlc(0);
        bits.uvlc(0);
    }
    bits.bit(0);
    extensible_obu_tail(&mut bits);
    annex_b_obu_with_header(&layer_obu_header(17, 0, 0, 31), &bits.into_bytes())
}

pub(in crate::validator::tests) fn global_lcr_obu_with_dependent_flag() -> Vec<u8> {
    let mut bits = Bits::default();
    bits.f(1, 3);
    bits.f(0b1, 31);
    bits.zeros(3);
    bits.bit(1);
    bits.zeros(18);
    extensible_obu_tail(&mut bits);
    annex_b_obu_with_header(&layer_obu_header(16, 0, 0, 31), &bits.into_bytes())
}

pub(in crate::validator::tests) fn sequence_header_obu_with_lcr(
    xlayer: u8,
    seq_lcr_id: u32,
) -> Vec<u8> {
    let payload = sequence_header_payload_with_lcr(0, seq_lcr_id, 0, 0);
    annex_b_obu_with_header(&layer_obu_header(1, 0, 0, xlayer), &payload)
}

#[test]
fn lcr_atlas_cases_1() {
    {
        let data = obus![temporal_delimiter_obu(), sequence_header_obu_with_lcr(3, 5)];
        assert_err(
            &validate(&data),
            "hls/unavailable-layer-configuration-record",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            local_lcr_obu(3, 0, 5, None),
            sequence_header_obu_with_lcr(3, 5)
        ];
        assert_no_err(
            &validate(&data),
            "hls/unavailable-layer-configuration-record",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_lcr_obu(5, 0b1000, None),
            sequence_header_obu_with_lcr(3, 5)
        ];
        assert_no_errs(
            &validate(&data),
            &[
                "hls/unavailable-layer-configuration-record",
                "lcr/global-xlayer-map-missing-xlayer",
            ],
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_lcr_obu(5, 0b1, None),
            sequence_header_obu_with_lcr(3, 5)
        ];
        assert_err(&validate(&data), "lcr/global-xlayer-map-missing-xlayer");
    }
    {
        let data = obus![temporal_delimiter_obu(), local_lcr_obu(3, 2, 1, None)];
        assert_err(&validate(&data), "lcr/global-lcr-unavailable");
    }
    {
        let data = obus![temporal_delimiter_obu(), local_lcr_obu(3, 2, 1, None)];
        let options = ext_hls_empty();
        assert_no_err(
            &validate_opts(&data, &options),
            "lcr/global-lcr-unavailable",
        );
    }
    {
        let data = obus![temporal_delimiter_obu(), local_lcr_obu(3, 0, 1, Some(4))];
        assert_err(&validate(&data), "atlas/local-atlas-unavailable");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            atlas_obu(31, 4),
            local_lcr_obu(3, 0, 1, Some(4))
        ];
        assert_err(&validate(&data), "atlas/local-atlas-unavailable");
    }
    {
        let data = obus![temporal_delimiter_obu(), local_lcr_obu(3, 0, 1, Some(4))];
        let options = ext_hls_empty();
        assert_no_err(
            &validate_opts(&data, &options),
            "atlas/local-atlas-unavailable",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            atlas_obu(3, 4),
            temporal_delimiter_obu(),
            local_lcr_obu(3, 0, 1, Some(4))
        ];
        assert_no_err(&validate(&data), "atlas/local-atlas-unavailable");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_lcr_obu(5, 0b1, None),
            sequence_header_obu_with_lcr(3, 5)
        ];
        let options = ext_hls_empty();
        assert_no_err(
            &validate_opts(&data, &options),
            "lcr/global-xlayer-map-missing-xlayer",
        );
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_lcr_obu_with_nonzero_reserved()
        ];
        assert_warn(&validate(&data), "lcr/reserved-bits-nonzero");
    }
    {
        let data = obus![temporal_delimiter_obu(), atlas_obu_bad_mode(31)];
        assert_err(&validate(&data), "atlas/segment-mode-out-of-range");
    }
    {
        let data = obus![temporal_delimiter_obu(), global_lcr_obu(0, 0b1, None)];
        assert_err(&validate(&data), "lcr/global-id-out-of-range");
    }
    {
        let data = obus![temporal_delimiter_obu(), global_lcr_obu(1, 0, None)];
        assert_err(&validate(&data), "lcr/xlayer-map-empty");
    }
    {
        let data = obus![temporal_delimiter_obu(), local_lcr_obu(3, 0, 0, None)];
        assert_err(&validate(&data), "lcr/local-id-zero");
    }
    {
        let data = obus![
            temporal_delimiter_obu(),
            global_lcr_obu_with_dependent_flag()
        ];
        assert_warn(&validate(&data), "lcr/dependent-xlayers-flag-nonzero");
    }
}

#[test]
fn lcr_atlas_batch_1() {
    {
        let agg = super::lcr_msdo_cmvs::AggInfo {
            config_idc: 3,
            aggregate_level_idx: 0,
            max_tier_flag: 0,
            max_interop: 0,
        };
        let data = obus![
            temporal_delimiter_obu(),
            super::lcr_msdo_cmvs::global_lcr_obu_agreement(1, 0b1, Some(agg), None, false,)
        ];
        assert_err(&validate(&data), "lcr/config-idc-reserved");
    }
    {
        let agg = super::lcr_msdo_cmvs::AggInfo {
            config_idc: 0,
            aggregate_level_idx: 22,
            max_tier_flag: 0,
            max_interop: 0,
        };
        let data = obus![
            temporal_delimiter_obu(),
            super::lcr_msdo_cmvs::global_lcr_obu_agreement(1, 0b1, Some(agg), None, false,)
        ];
        assert_err(&validate(&data), "lcr/aggregate-level-idx-reserved");
    }
    {
        let agg = super::lcr_msdo_cmvs::AggInfo {
            config_idc: 0,
            aggregate_level_idx: 0,
            max_tier_flag: 0,
            max_interop: 3,
        };
        let data = obus![
            temporal_delimiter_obu(),
            super::lcr_msdo_cmvs::global_lcr_obu_agreement(1, 0b1, Some(agg), None, false,)
        ];
        assert_err(&validate(&data), "lcr/max-interop-reserved");
    }
    {
        let agg = super::lcr_msdo_cmvs::AggInfo {
            config_idc: 2,
            aggregate_level_idx: 31,
            max_tier_flag: 0,
            max_interop: 15,
        };
        let data = obus![
            temporal_delimiter_obu(),
            super::lcr_msdo_cmvs::global_lcr_obu_agreement(1, 0b1, Some(agg), None, false,)
        ];
        let report = validate(&data);
        for rule in [
            "lcr/config-idc-reserved",
            "lcr/aggregate-level-idx-reserved",
            "lcr/max-interop-reserved",
        ] {
            assert_no_err(&report, rule);
        }
    }
    {
        {
            let data = obus![temporal_delimiter_obu(), atlas_multistream_obu(3)];
            assert_err(&validate(&data), "atlas/multistream-requires-global-xlayer");
        }
        {
            let data = obus![temporal_delimiter_obu(), atlas_multistream_obu(31)];
            assert_no_err(&validate(&data), "atlas/multistream-requires-global-xlayer");
        }
        {
            let data = obus![
                temporal_delimiter_obu(),
                atlas_basic_duplicate_stream_obu(3)
            ];
            assert_err(&validate(&data), "atlas/duplicate-input-stream-id");
        }
        {
            let data = obus![
                temporal_delimiter_obu(),
                atlas_multistream_duplicate_stream_obu()
            ];
            assert_err(&validate(&data), "atlas/duplicate-input-stream-id");
        }
    }
}

pub(in crate::validator::tests) fn finish_extensible(mut bits: Bits) -> Vec<u8> {
    bits.bit(0);
    bits.bit(1);
    bits.align();
    bits.into_bytes()
}

pub(in crate::validator::tests) fn finish_non_extensible(mut bits: Bits) -> Vec<u8> {
    bits.bit(1);
    bits.align();
    bits.into_bytes()
}

pub(in crate::validator::tests) fn append_minimal_global_payload(bits: &mut Bits) {
    let mut body = Bits::default();
    body.zeros(2);
    body.f(0b1, 31);
    body.align();
    let body_bytes = (body.bits.len() / 8) as u32;
    bits.f(body_bytes, 8);
    bits.bits.extend_from_slice(&body.bits);
}

pub(in crate::validator::tests) fn global_ops_obu(
    reset: bool,
    ops_id: u32,
    ops_cnt: u32,
) -> Vec<u8> {
    let mut bits = Bits::default();
    bits.bit(u8::from(reset));
    bits.f(ops_id, 4);
    bits.f(ops_cnt, 3);
    if ops_cnt > 0 {
        bits.zeros(16);
        for _ in 0..ops_cnt {
            append_minimal_global_payload(&mut bits);
        }
    }
    annex_b_obu_with_header(&layer_obu_header(18, 0, 0, 31), &finish_extensible(bits))
}

pub(in crate::validator::tests) fn global_ops_idc_obu(idc: u32) -> Vec<u8> {
    let mut bits = Bits::default();
    bits.zeros(5);
    bits.f(1, 3);
    bits.zeros(14);
    bits.f(idc, 2);
    append_minimal_global_payload(&mut bits);
    annex_b_obu_with_header(&layer_obu_header(18, 0, 0, 31), &finish_extensible(bits))
}

pub(in crate::validator::tests) fn global_ops_inherited_obu(
    ops_id: u32,
    embedded_ops_id: u32,
    embedded_op_index: u32,
) -> Vec<u8> {
    let mut bits = Bits::default();
    bits.bit(0);
    bits.f(ops_id, 4);
    bits.f(1, 3);
    bits.zeros(14);
    bits.f(2, 2);
    let mut body = Bits::default();
    body.zeros(2);
    body.f(0b11, 31);
    body.bit(1);
    body.zeros(9);
    body.f(embedded_ops_id, 4);
    body.f(embedded_op_index, 3);
    body.align();
    let body_bytes = (body.bits.len() / 8) as u32;
    bits.f(body_bytes, 8);
    bits.bits.extend_from_slice(&body.bits);
    annex_b_obu_with_header(&layer_obu_header(18, 0, 0, 31), &finish_extensible(bits))
}

pub(in crate::validator::tests) fn local_ops_obu(
    xlayer: u8,
    reset: bool,
    ops_id: u32,
    ops_cnt: u32,
    reserved_2bits: u32,
    ptl_present: bool,
    size_delta: i32,
) -> Vec<u8> {
    let mut bits = Bits::default();
    bits.bit(u8::from(reset));
    bits.f(ops_id, 4);
    bits.f(ops_cnt, 3);
    if ops_cnt > 0 {
        bits.zeros(12);
        bits.bit(u8::from(ptl_present));
        bits.bit(0);
        bits.f(reserved_2bits, 2);
        for index in 0..ops_cnt {
            let mut body = Bits::default();
            if ptl_present {
                body.zeros(14);
                body.f(0b11, 2);
            }
            body.zeros(10);
            body.align();
            let body_bytes = (body.bits.len() / 8) as i64;
            let declared = if index == 0 {
                (body_bytes + i64::from(size_delta)).max(0) as u32
            } else {
                body_bytes as u32
            };
            bits.f(declared, 8);
            bits.bits.extend_from_slice(&body.bits);
        }
    }
    annex_b_obu_with_header(
        &layer_obu_header(18, 0, 0, xlayer),
        &finish_extensible(bits),
    )
}

pub(in crate::validator::tests) fn brt_dependent_obu(
    xlayer: u8,
    br_ops_id: u32,
    br_ops_cnt: u32,
) -> Vec<u8> {
    let mut bits = Bits::default();
    bits.bit(1);
    bits.f(br_ops_id, 4);
    bits.f(br_ops_cnt, 3);
    for _ in 0..br_ops_cnt {
        bits.bit(0);
    }
    annex_b_obu_with_header(
        &layer_obu_header(15, 0, 0, xlayer),
        &finish_non_extensible(bits),
    )
}

pub(in crate::validator::tests) fn brt_extended_layer_obu(xlayer: u8) -> Vec<u8> {
    let mut bits = Bits::default();
    bits.bit(0);
    bits.rg(0, 4);
    annex_b_obu_with_header(
        &layer_obu_header(15, 0, 0, xlayer),
        &finish_non_extensible(bits),
    )
}

pub(in crate::validator::tests) fn local_ops_obu_with_delays(
    xlayer: u8,
    reset: bool,
    ops_id: u32,
    decoder_delay: u32,
    encoder_delay: u32,
) -> Vec<u8> {
    let mut bits = Bits::default();
    bits.bit(u8::from(reset));
    bits.f(ops_id, 4);
    bits.f(1, 3);
    bits.zeros(16);
    let mut body = Bits::default();
    body.bit(1);
    body.uvlc(decoder_delay);
    body.uvlc(encoder_delay);
    body.zeros(10);
    body.align();
    let body_bytes = (body.bits.len() / 8) as u32;
    bits.f(body_bytes, 8);
    bits.bits.extend_from_slice(&body.bits);
    annex_b_obu_with_header(
        &layer_obu_header(18, 0, 0, xlayer),
        &finish_extensible(bits),
    )
}

pub(in crate::validator::tests) fn clk_frame_for_xlayer(xlayer: u8, seq_header_id: u32) -> Vec<u8> {
    frame_obu_direct_seq_ref_layer(4, 0, 0, xlayer, seq_header_id)
}

pub(in crate::validator::tests) fn decoder_model_warning_count(
    report: &ValidationReport,
    rule: &str,
) -> usize {
    report.warnings().filter(|d| d.rule_id == rule).count()
}
