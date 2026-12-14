// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(in crate::validator::tests) fn sequence_header_payload_mlayer_dep_cleared(
    seq_header_id: u32,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; uvlc(seq_header_id), zeros(11), uvlc(0), uvlc(0), zeros(4), f(1, 2), f(1, 3), f(1, 1), bit(1), f(3, 4), f(3, 4), f(15, 4), f(7, 4), zeros(3), raw("11"), zeros(2) }
    append_non_single_child_configs(&mut b);
    b.into_bytes()
}

fn ops_with_body(xlayer: u8, ops_id: u32, mode_bits: u32, body: &Bits) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; bit(0), f(ops_id, 4), f(1, 3), zeros(14), f(mode_bits, 2), f((body.bits.len() / 8) as u32, 8) }
    b.bits.extend_from_slice(&body.bits);
    annex_b_obu_with_header(&layer_obu_header(18, 0, 0, xlayer), &finish_extensible(b))
}

pub(in crate::validator::tests) fn local_ops_mlayer_obu(
    xlayer: u8,
    ops_id: u32,
    mlayer_map: u8,
    tlayer_maps: &[u8],
) -> Vec<u8> {
    assert_eq!(mlayer_map.count_ones() as usize, tlayer_maps.len());
    let mut body = Bits::default();
    tbits! { body; zeros(2), f(u32::from(mlayer_map), 8) }
    for &tm in tlayer_maps {
        body.f(u32::from(tm), 4);
    }
    body.align();
    ops_with_body(xlayer, ops_id, 0, &body)
}

pub(in crate::validator::tests) fn global_ops_explicit_obu(
    ops_id: u32,
    target_xlayer: u8,
    mlayer_map: u8,
    tlayer_maps: &[u8],
) -> Vec<u8> {
    assert_eq!(mlayer_map.count_ones() as usize, tlayer_maps.len());
    let mut body = Bits::default();
    tbits! { body; zeros(2), f(1u32 << target_xlayer, 31), f(u32::from(mlayer_map), 8) }
    for &tm in tlayer_maps {
        body.f(u32::from(tm), 4);
    }
    body.align();
    ops_with_body(31, ops_id, 1, &body)
}

pub(in crate::validator::tests) fn global_ops_layer0_inherited_obu(
    ops_id: u32,
    emb_ops: u32,
    emb_op: u32,
) -> Vec<u8> {
    let mut body = Bits::default();
    tbits! { body; zeros(2), f(0b1, 31), bit(0), f(emb_ops, 4), f(emb_op, 3), align() }
    ops_with_body(31, ops_id, 2, &body)
}

fn append_lcr_emb_inner(
    b: &mut Bits,
    mlayer_map: u8,
    tlayer_maps: &[u8],
    dims: Option<&[(u32, u32)]>,
) {
    assert_eq!(mlayer_map.count_ones() as usize, tlayer_maps.len());
    if let Some(d) = dims {
        assert_eq!(mlayer_map.count_ones() as usize, d.len());
    }
    b.f(u32::from(mlayer_map), 8);
    let mut next = 0;
    for j in 0u8..8 {
        if mlayer_map & (1u8 << j) == 0 {
            continue;
        }
        tbits! { b; f(u32::from(tlayer_maps[next]), 4), zeros(16) }
        if j > 0 {
            b.f(0, u32::from(j));
        }
        if let Some(d) = dims {
            tbits! { b; bit(0), uvlc(d[next].0), uvlc(d[next].1) }
        } else {
            b.bit(1);
        }
        next += 1;
        b.align();
    }
}

pub(in crate::validator::tests) fn local_lcr_obu_with_expected_dims(
    xlayer: u8,
    local_id: u32,
    mlayer_map: u8,
    tlayer_maps: &[u8],
    dims: &[(u32, u32)],
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(0, 3), f(local_id, 3), zeros(13), bit(1), align() }
    append_lcr_emb_inner(&mut b, mlayer_map, tlayer_maps, Some(dims));
    extensible_obu_tail(&mut b);
    annex_b_obu_with_header(&layer_obu_header(16, 0, 0, xlayer), &b.into_bytes())
}

pub(in crate::validator::tests) fn local_lcr_obu_with_embedded(
    xlayer: u8,
    local_id: u32,
    mlayer_map: u8,
    tlayer_maps: &[u8],
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(0, 3), f(local_id, 3), zeros(13), bit(1), align() }
    append_lcr_emb_inner(&mut b, mlayer_map, tlayer_maps, None);
    extensible_obu_tail(&mut b);
    annex_b_obu_with_header(&layer_obu_header(16, 0, 0, xlayer), &b.into_bytes())
}

pub(in crate::validator::tests) fn global_lcr_obu_with_embedded(
    global_id: u32,
    target_xlayer: u8,
    mlayer_map: u8,
    tlayer_maps: &[u8],
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(global_id, 3), f(1u32 << target_xlayer, 31), zeros(2), bit(1), zeros(19) }
    let mut body = Bits::default();
    tbits! { body; zeros(3), bit(1), align() }
    append_lcr_emb_inner(&mut body, mlayer_map, tlayer_maps, None);
    b.f((body.bits.len() / 8) as u32, 8);
    b.bits.extend_from_slice(&body.bits);
    extensible_obu_tail(&mut b);
    annex_b_obu_with_header(&layer_obu_header(16, 0, 0, 31), &b.into_bytes())
}

pub(in crate::validator::tests) fn multi_frame_header_obu_with_layers(
    seq_id: u32,
    t: u8,
    m: u8,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; uvlc(seq_id), uvlc(0), zeros(4), bit(1) }
    annex_b_obu_with_header(&layer_obu_header(3, t, m, 0), &b.into_bytes())
}

pub(in crate::validator::tests) fn frame_obu_mfh_ref_with_layers(
    t: u8,
    m: u8,
    cur_mfh_id: u32,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; bit(1), uvlc(cur_mfh_id) }
    annex_b_obu_with_header(&layer_obu_header(4, t, m, 0), &b.into_bytes())
}

#[test]
fn layer_dependency_core_cases_1() {
    let ops_m = "ops/mlayer-dependency-missing";
    let ops_t = "ops/tlayer-dependency-missing";
    let lcr_m = "lcr/mlayer-dependency-missing";
    let lcr_t = "lcr/tlayer-dependency-missing";
    let seq_lcr = || annex_b_obu(0x04, &sequence_header_payload_with_lcr(0, 5, 1, 1));

    check_cases(&[
        (
            obus![
                td_and_seq_header(0, 1, 1),
                local_ops_mlayer_obu(0, 0, 0b10, &[0b1])
            ],
            ops_m,
            true,
        ),
        (
            obus![
                td_and_seq_header(0, 1, 1),
                local_ops_mlayer_obu(0, 0, 0b1, &[0b10])
            ],
            ops_t,
            true,
        ),
        (
            obus![
                td(),
                annex_b_obu(0x04, &sequence_header_payload_mlayer_dep_cleared(0)),
                local_ops_mlayer_obu(0, 0, 0b10, &[0b1])
            ],
            ops_m,
            false,
        ),
        (
            obus![
                td_and_seq_header(0, 1, 1),
                global_ops_explicit_obu(0, 0, 0b10, &[0b1])
            ],
            ops_m,
            true,
        ),
        (
            obus![
                td(),
                local_lcr_obu_with_embedded(0, 5, 0b10, &[0b1]),
                seq_lcr(),
                frame_obu_direct_seq_ref(CLK_HEADER, 0)
            ],
            lcr_m,
            true,
        ),
        (
            obus![
                td(),
                global_lcr_obu_with_embedded(5, 3, 0b1, &[0b10]),
                annex_b_obu_with_header(
                    &layer_obu_header(1, 0, 0, 3),
                    &sequence_header_payload_with_lcr(0, 5, 1, 1)
                ),
                frame_obu_direct_seq_ref_layer(4, 0, 0, 3, 0)
            ],
            lcr_t,
            true,
        ),
    ]);
    for d in [
        obus![
            td_and_seq_header(0, 1, 1),
            local_ops_mlayer_obu(0, 0, 0b11, &[0b11, 0b11])
        ],
        obus![td(), local_ops_mlayer_obu(0, 0, 0b10, &[0b1])],
    ] {
        assert_no_errs(&validate(&d), &[ops_m, ops_t]);
    }
    check_cnt(
        &obus![
            td(),
            local_ops_mlayer_obu(0, 0, 0b10, &[0b1]),
            annex_b_obu(0x04, &sequence_header_payload(1, 1))
        ],
        ops_m,
        1,
    );
    assert_no_err(
        &validate_opts(
            &obus![
                td_and_seq_header(0, 1, 1),
                local_ops_mlayer_obu(0, 0, 0b10, &[0b1])
            ],
            &ext_hls_seq(5),
        ),
        ops_m,
    );
    let r = validate(&obus![
        td_and_seq_header(0, 1, 1),
        global_ops_explicit_obu(1, 0, 0b10, &[0b1]),
        global_ops_layer0_inherited_obu(0, 1, 0)
    ]);
    assert_err_count(&r, ops_m, 1);
    assert_no_err(&r, ops_t);
    check_cnt(
        &obus![
            td_and_seq_header(0, 1, 1),
            local_ops_mlayer_obu(0, 0, 0b10, &[0b1]),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ],
        ops_m,
        1,
    );
    for d in [
        obus![
            td(),
            local_lcr_obu_with_embedded(0, 5, 0b11, &[0b11, 0b11]),
            seq_lcr(),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ],
        obus![
            td(),
            local_lcr_obu_with_embedded(0, 5, 0b10, &[0b1]),
            annex_b_obu(0x04, &sequence_header_payload(1, 1))
        ],
    ] {
        assert_no_errs(&validate(&d), &[lcr_m, lcr_t]);
    }
}

#[test]
fn layer_dependency_core_batch_1() {
    let rule = "lcr/max-expected-dims-exceed-sequence-max";
    let seq_lcr = || annex_b_obu(0x04, &sequence_header_payload_with_lcr(0, 5, 1, 1));
    let over = obus![
        td(),
        local_lcr_obu_with_expected_dims(0, 5, 0b1, &[0b1], &[(17, 8)]),
        seq_lcr(),
        frame_obu_direct_seq_ref(CLK_HEADER, 0)
    ];
    check_sec(&over, rule, "6.8.9");
    check_ok(
        &obus![
            td(),
            local_lcr_obu_with_expected_dims(0, 5, 0b1, &[0b1], &[(16, 8)]),
            seq_lcr(),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ],
        rule,
    );
    check_ok(
        &obus![
            td(),
            local_lcr_obu_with_expected_dims(0, 5, 0b1, &[0b1], &[(17, 8)]),
            seq_lcr()
        ],
        rule,
    );
    assert_no_err(&validate_opts(&over, &ext_hls_empty()), rule);

    let (t, lcr) = (td(), local_lcr_obu_with_embedded(0, 5, 0b10, &[0b1]));
    let seq_start = (t.len() + lcr.len()) as u64;
    let r = validate(&obus![
        t,
        lcr,
        seq_lcr(),
        frame_obu_direct_seq_ref(CLK_HEADER, 0)
    ]);
    let offsets: Vec<_> = r
        .errors()
        .filter(|d| d.rule_id == "lcr/mlayer-dependency-missing")
        .map(|d| d.byte_offset)
        .collect();
    assert!(
        matches!(offsets.as_slice(), [Some(o)] if o.get() < seq_start),
        "{r}"
    );
}

#[test]
fn layer_dependency_core_cases_2() {
    let mfh_rules = &[
        "frame-header/mfh-mlayer-dependency-missing",
        "frame-header/mfh-tlayer-dependency-missing",
    ];
    check_cnt(
        &obus![
            td(),
            local_lcr_obu_with_embedded(0, 5, 0b10, &[0b1]),
            annex_b_obu(0x04, &sequence_header_payload_with_lcr(0, 5, 1, 1)),
            frame_obu_direct_seq_ref(CLK_HEADER, 0)
        ],
        "lcr/mlayer-dependency-missing",
        1,
    );
    check_err(
        &obus![
            td_and_seq_header(0, 1, 1),
            multi_frame_header_obu_with_layers(0, 0, 1),
            frame_obu_mfh_ref(CLK_HEADER, 1)
        ],
        mfh_rules[0],
    );
    check_err(
        &obus![
            td_and_seq_header(0, 1, 1),
            multi_frame_header_obu_with_layers(0, 1, 0),
            frame_obu_mfh_ref(CLK_HEADER, 1)
        ],
        mfh_rules[1],
    );
    assert_no_errs(
        &validate(&obus![
            td_and_seq_header(0, 1, 1),
            multi_frame_header_obu(0),
            frame_obu_mfh_ref_with_layers(1, 1, 1)
        ]),
        mfh_rules,
    );

    let r1 = validate(&obus![
        td_and_seq_header(0, 1, 1),
        frame_obu_mfh_ref(CLK_HEADER, 2)
    ]);
    assert_err(&r1, "hls/unavailable-multi-frame-header");
    assert_no_errs(&r1, mfh_rules);

    let unavail = obus![
        td(),
        multi_frame_header_obu_with_layers(5, 0, 1),
        frame_obu_mfh_ref(CLK_HEADER, 1)
    ];
    assert_no_errs(&validate_opts(&unavail, &ext_hls_seq(5)), mfh_rules);
    let r2 = validate(&unavail);
    assert_err(&r2, "hls/unavailable-sequence-header");
    assert_no_errs(&r2, mfh_rules);
}

fn fg_at_layer(flags: u32, chroma: u32, t: u8, m: u8) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(flags, 8), uvlc(chroma) }
    for _ in 0..flags.count_ones() {
        append_minimal_film_grain_model(&mut b);
    }
    tbits! { b; bit(1), align() }
    annex_b_obu_with_header(&layer_obu_header(23, t, m, 0), &b.into_bytes())
}

#[test]
fn layer_dependency_core_cases_3() {
    let fg_seq = |max_t, max_m| {
        td_and_frame_core_seq(FrameCoreSeq {
            film_grain_params_present: true,
            max_tlayer_id: max_t,
            max_mlayer_id: max_m,
            ..FrameCoreSeq::base()
        })
    };
    check_err(
        &obus![
            fg_seq(0, 1),
            fg_at_layer(1, 0, 0, 1),
            sef_with_applied_grain(0)
        ],
        "frame-header/film-grain-mlayer-dependency-missing",
    );
    check_err(
        &obus![
            fg_seq(1, 0),
            fg_at_layer(1, 0, 1, 0),
            sef_with_applied_grain(0)
        ],
        "frame-header/film-grain-tlayer-dependency-missing",
    );
    check_err(
        &obus![
            fg_seq(0, 0),
            film_grain_obu_bytes(1, 2),
            sef_with_applied_grain(0)
        ],
        "frame-header/film-grain-chroma-idc-mismatch",
    );
}

#[test]
fn layer_dependency_core_batch_2() {
    let fg_rules = &[
        "frame-header/film-grain-mlayer-dependency-missing",
        "frame-header/film-grain-tlayer-dependency-missing",
        "frame-header/film-grain-chroma-idc-mismatch",
    ];
    let fg_seq = |max_m| {
        td_and_frame_core_seq(FrameCoreSeq {
            film_grain_params_present: true,
            max_mlayer_id: max_m,
            ..FrameCoreSeq::base()
        })
    };
    assert_no_errs(
        &validate(&obus![
            fg_seq(1),
            film_grain_obu_bytes(1, 0),
            sef_with_applied_grain(0)
        ]),
        fg_rules,
    );

    let r1 = validate(&obus![fg_seq(0), sef_with_applied_grain(0)]);
    assert_err(&r1, "frame-header/film-grain-model-unavailable");
    assert_no_errs(&r1, fg_rules);

    assert_no_errs(
        &validate_opts(
            &obus![
                fg_seq(1),
                fg_at_layer(1, 2, 0, 1),
                sef_with_applied_grain(0)
            ],
            &ext_hls_empty(),
        ),
        fg_rules,
    );
    check_err(
        &obus![
            fg_seq(0),
            film_grain_obu_bytes(1, 2),
            super::rap_replay_foundation::clk_intra_frame_applying_grain(0)
        ],
        fg_rules[2],
    );

    let r2 = validate(&obus![
        fg_seq(0),
        film_grain_obu_bytes(1, 4),
        sef_with_applied_grain(0)
    ]);
    assert_err(&r2, "film-grain/chroma-idc-out-of-range");
    assert_no_err(&r2, fg_rules[2]);
}
