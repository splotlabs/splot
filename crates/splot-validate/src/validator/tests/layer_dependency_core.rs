// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

pub(crate) fn sequence_header_payload_mlayer_dep_cleared(seq_header_id: u32) -> Vec<u8> {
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

fn ops_maps(xlayer: u8, ops_id: u32, mode: u32, target_x: Option<u8>, m: u8, ts: &[u8]) -> Vec<u8> {
    assert_eq!(m.count_ones() as usize, ts.len());
    let mut body = Bits::default();
    body.zeros(2);
    if let Some(tx) = target_x {
        body.f(1u32 << tx, 31);
    }
    body.f(u32::from(m), 8);
    for &tm in ts {
        body.f(u32::from(tm), 4);
    }
    body.align();
    ops_with_body(xlayer, ops_id, mode, &body)
}

pub(crate) fn local_ops_mlayer_obu(x: u8, id: u32, m: u8, ts: &[u8]) -> Vec<u8> {
    ops_maps(x, id, 0, None, m, ts)
}
pub(crate) fn global_ops_explicit_obu(id: u32, tx: u8, m: u8, ts: &[u8]) -> Vec<u8> {
    ops_maps(31, id, 1, Some(tx), m, ts)
}
pub(crate) fn global_ops_layer0_inherited_obu(id: u32, emb_ops: u32, emb_op: u32) -> Vec<u8> {
    let mut body = Bits::default();
    tbits! { body; zeros(2), f(0b1, 31), bit(0), f(emb_ops, 4), f(emb_op, 3), align() }
    ops_with_body(31, id, 2, &body)
}

fn append_lcr_emb(b: &mut Bits, m: u8, ts: &[u8], dims: Option<&[(u32, u32)]>) {
    assert_eq!(m.count_ones() as usize, ts.len());
    if let Some(d) = dims {
        assert_eq!(m.count_ones() as usize, d.len());
    }
    b.f(u32::from(m), 8);
    let mut next = 0;
    for j in 0u8..8 {
        if m & (1u8 << j) == 0 {
            continue;
        }
        tbits! { b; f(u32::from(ts[next]), 4), zeros(16) }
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

fn local_lcr_emb(x: u8, id: u32, m: u8, ts: &[u8], dims: Option<&[(u32, u32)]>) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(0, 3), f(id, 3), zeros(13), bit(1), align() }
    append_lcr_emb(&mut b, m, ts, dims);
    extensible_obu_tail(&mut b);
    annex_b_obu_with_header(&layer_obu_header(16, 0, 0, x), &b.into_bytes())
}

pub(crate) fn local_lcr_obu_with_expected_dims(
    x: u8,
    id: u32,
    m: u8,
    ts: &[u8],
    d: &[(u32, u32)],
) -> Vec<u8> {
    local_lcr_emb(x, id, m, ts, Some(d))
}
pub(crate) fn local_lcr_obu_with_embedded(x: u8, id: u32, m: u8, ts: &[u8]) -> Vec<u8> {
    local_lcr_emb(x, id, m, ts, None)
}
pub(crate) fn global_lcr_obu_with_embedded(id: u32, tx: u8, m: u8, ts: &[u8]) -> Vec<u8> {
    let (mut b, mut body) = (Bits::default(), Bits::default());
    tbits! { b; f(id, 3), f(1u32 << tx, 31), zeros(2), bit(1), zeros(19) }
    tbits! { body; zeros(3), bit(1), align() }
    append_lcr_emb(&mut body, m, ts, None);
    b.f((body.bits.len() / 8) as u32, 8);
    b.bits.extend_from_slice(&body.bits);
    extensible_obu_tail(&mut b);
    annex_b_obu_with_header(&layer_obu_header(16, 0, 0, 31), &b.into_bytes())
}

pub(crate) fn multi_frame_header_obu_with_layers(seq_id: u32, t: u8, m: u8) -> Vec<u8> {
    bits_obu!(layer 3, t, m, 0; uvlc(seq_id), uvlc(0), zeros(4), bit(1))
}
pub(crate) fn frame_obu_mfh_ref_with_layers(t: u8, m: u8, cur_mfh_id: u32) -> Vec<u8> {
    bits_obu!(layer 4, t, m, 0; bit(1), uvlc(cur_mfh_id))
}

#[test]
fn layer_dependency_core_cases_1() {
    let (ops_m, ops_t, lcr_m, lcr_t) = (
        "ops/mlayer-dependency-missing",
        "ops/tlayer-dependency-missing",
        "lcr/mlayer-dependency-missing",
        "lcr/tlayer-dependency-missing",
    );
    let seq_lcr = || annex_b_obu(0x04, &sequence_header_payload_with_lcr(0, 5, 1, 1));
    let clk = || frame_obu_direct_seq_ref(CLK_HEADER, 0);
    chk_cases! {
        ops_m =>
            [td_and_seq_header(0, 1, 1), local_ops_mlayer_obu(0, 0, 0b10, &[0b1])] => true,
            [td(), annex_b_obu(0x04, &sequence_header_payload_mlayer_dep_cleared(0)), local_ops_mlayer_obu(0, 0, 0b10, &[0b1])] => false,
            [td_and_seq_header(0, 1, 1), global_ops_explicit_obu(0, 0, 0b10, &[0b1])] => true;
        ops_t => [td_and_seq_header(0, 1, 1), local_ops_mlayer_obu(0, 0, 0b1, &[0b10])] => true;
        lcr_m => [td(), local_lcr_obu_with_embedded(0, 5, 0b10, &[0b1]), seq_lcr(), clk()] => true;
        lcr_t => [td(), global_lcr_obu_with_embedded(5, 3, 0b1, &[0b10]), annex_b_obu_with_header(&layer_obu_header(1, 0, 0, 3), &sequence_header_payload_with_lcr(0, 5, 1, 1)), frame_obu_direct_seq_ref_layer(4, 0, 0, 3, 0)] => true;
    }
    chk!(noerrs &[ops_m, ops_t]; td_and_seq_header(0, 1, 1), local_ops_mlayer_obu(0, 0, 0b11, &[0b11, 0b11]));
    chk!(noerrs &[ops_m, ops_t]; td(), local_ops_mlayer_obu(0, 0, 0b10, &[0b1]));
    chk!(cnt ops_m, 1; td(), local_ops_mlayer_obu(0, 0, 0b10, &[0b1]), annex_b_obu(0x04, &sequence_header_payload(1, 1)));
    chk!(opt ext_hls_seq(5), ok ops_m; td_and_seq_header(0, 1, 1), local_ops_mlayer_obu(0, 0, 0b10, &[0b1]));
    let r = validate(&obus![
        td_and_seq_header(0, 1, 1),
        global_ops_explicit_obu(1, 0, 0b10, &[0b1]),
        global_ops_layer0_inherited_obu(0, 1, 0)
    ]);
    assert_err_count(&r, ops_m, 1);
    assert_no_err(&r, ops_t);
    chk!(cnt ops_m, 1; td_and_seq_header(0, 1, 1), local_ops_mlayer_obu(0, 0, 0b10, &[0b1]), clk());
    chk!(noerrs &[lcr_m, lcr_t]; td(), local_lcr_obu_with_embedded(0, 5, 0b11, &[0b11, 0b11]), seq_lcr(), clk());
    chk!(noerrs &[lcr_m, lcr_t]; td(), local_lcr_obu_with_embedded(0, 5, 0b10, &[0b1]), annex_b_obu(0x04, &sequence_header_payload(1, 1)));
}

#[test]
fn layer_dependency_core_batch_1() {
    let rule = "lcr/max-expected-dims-exceed-sequence-max";
    let (seq_lcr, clk) = (
        || annex_b_obu(0x04, &sequence_header_payload_with_lcr(0, 5, 1, 1)),
        || frame_obu_direct_seq_ref(CLK_HEADER, 0),
    );
    let over = obus![
        td(),
        local_lcr_obu_with_expected_dims(0, 5, 0b1, &[0b1], &[(17, 8)]),
        seq_lcr(),
        clk()
    ];
    check_sec(&over, rule, "6.8.9");
    chk!(ok rule; td(), local_lcr_obu_with_expected_dims(0, 5, 0b1, &[0b1], &[(16, 8)]), seq_lcr(), clk());
    chk!(ok rule; td(), local_lcr_obu_with_expected_dims(0, 5, 0b1, &[0b1], &[(17, 8)]), seq_lcr());
    assert_no_err(&validate_opts(&over, &ext_hls_empty()), rule);
    let (t, lcr) = (td(), local_lcr_obu_with_embedded(0, 5, 0b10, &[0b1]));
    let seq_start = (t.len() + lcr.len()) as u64;
    let r = validate(&obus![t, lcr, seq_lcr(), clk()]);
    let offs: Vec<_> = r
        .errors()
        .filter(|d| d.rule_id == "lcr/mlayer-dependency-missing")
        .map(|d| d.byte_offset)
        .collect();
    assert!(
        matches!(offs.as_slice(), [Some(o)] if o.get() < seq_start),
        "{r}"
    );
}

#[test]
fn layer_dependency_core_cases_2() {
    let mfh = &[
        "frame-header/mfh-mlayer-dependency-missing",
        "frame-header/mfh-tlayer-dependency-missing",
    ];
    chk!(cnt "lcr/mlayer-dependency-missing", 1; td(), local_lcr_obu_with_embedded(0, 5, 0b10, &[0b1]), annex_b_obu(0x04, &sequence_header_payload_with_lcr(0, 5, 1, 1)), frame_obu_direct_seq_ref(CLK_HEADER, 0));
    chk!(err mfh[0]; td_and_seq_header(0, 1, 1), multi_frame_header_obu_with_layers(0, 0, 1), frame_obu_mfh_ref(CLK_HEADER, 1));
    chk!(err mfh[1]; td_and_seq_header(0, 1, 1), multi_frame_header_obu_with_layers(0, 1, 0), frame_obu_mfh_ref(CLK_HEADER, 1));
    chk!(noerrs mfh; td_and_seq_header(0, 1, 1), multi_frame_header_obu(0), frame_obu_mfh_ref_with_layers(1, 1, 1));
    let r1 = validate(&obus![
        td_and_seq_header(0, 1, 1),
        frame_obu_mfh_ref(CLK_HEADER, 2)
    ]);
    assert_err(&r1, "hls/unavailable-multi-frame-header");
    assert_no_errs(&r1, mfh);
    let unavail = obus![
        td(),
        multi_frame_header_obu_with_layers(5, 0, 1),
        frame_obu_mfh_ref(CLK_HEADER, 1)
    ];
    assert_no_errs(&validate_opts(&unavail, &ext_hls_seq(5)), mfh);
    let r2 = validate(&unavail);
    assert_err(&r2, "hls/unavailable-sequence-header");
    assert_no_errs(&r2, mfh);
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
    let fg_rules = &[
        "frame-header/film-grain-mlayer-dependency-missing",
        "frame-header/film-grain-tlayer-dependency-missing",
        "frame-header/film-grain-chroma-idc-mismatch",
    ];
    let fg_seq = |max_t, max_m| {
        td_and_frame_core_seq(FrameCoreSeq {
            film_grain_params_present: true,
            max_tlayer_id: max_t,
            max_mlayer_id: max_m,
            ..FrameCoreSeq::base()
        })
    };
    chk!(err fg_rules[0]; fg_seq(0, 1), fg_at_layer(1, 0, 0, 1), sef_with_applied_grain(0));
    chk!(err fg_rules[1]; fg_seq(1, 0), fg_at_layer(1, 0, 1, 0), sef_with_applied_grain(0));
    chk!(err fg_rules[2]; fg_seq(0, 0), film_grain_obu_bytes(1, 2), sef_with_applied_grain(0));
    chk!(noerrs fg_rules; fg_seq(0, 1), film_grain_obu_bytes(1, 0), sef_with_applied_grain(0));
    let r1 = validate(&obus![fg_seq(0, 0), sef_with_applied_grain(0)]);
    assert_err(&r1, "frame-header/film-grain-model-unavailable");
    assert_no_errs(&r1, fg_rules);
    chk!(opt ext_hls_empty(), noerrs fg_rules; fg_seq(0, 1), fg_at_layer(1, 2, 0, 1), sef_with_applied_grain(0));
    chk!(err fg_rules[2]; fg_seq(0, 0), film_grain_obu_bytes(1, 2), super::rap_replay_foundation::clk_intra_frame_applying_grain(0));
    chk!(both "film-grain/chroma-idc-out-of-range", fg_rules[2]; fg_seq(0, 0), film_grain_obu_bytes(1, 4), sef_with_applied_grain(0));
}
