// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

#[derive(Clone, Copy)]
pub(in crate::validator::tests) struct SeqPtl {
    pub(in crate::validator::tests) seq_header_id: u32,
    pub(in crate::validator::tests) seq_lcr_id: u32,
    pub(in crate::validator::tests) profile: u32,
    pub(in crate::validator::tests) level: u32,
    pub(in crate::validator::tests) tier: u32,
    pub(in crate::validator::tests) max_mlayer_id: u32,
}

#[derive(Clone, Copy)]
pub(in crate::validator::tests) struct SeqRep {
    pub(in crate::validator::tests) seq_header_id: u32,
    pub(in crate::validator::tests) seq_lcr_id: u32,
    pub(in crate::validator::tests) width_minus_1: u32,
    pub(in crate::validator::tests) height_minus_1: u32,
    pub(in crate::validator::tests) chroma_format_idc: u32,
    pub(in crate::validator::tests) bit_depth_idc: u32,
    pub(in crate::validator::tests) cropping: Option<(u32, u32, u32, u32)>,
}

pub(in crate::validator::tests) fn seq_header_ptl_payload(p: SeqPtl) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; uvlc(p.seq_header_id), f(p.profile, 5), bit(0), f(p.level, 5) }
    if p.level > 3 {
        b.bit(p.tier as u8);
    }
    tbits! { b; uvlc(0), uvlc(0), f(p.seq_lcr_id, 3), bit(0), f(1, 2), f(p.max_mlayer_id, 3) }
    if p.max_mlayer_id > 0 {
        b.f(p.max_mlayer_id, ceil_log2_u32(p.max_mlayer_id + 1));
    }
    tbits! { b; bit(1), f(3, 4), f(3, 4), f(15, 4), f(7, 4), zeros(3) }
    b.zeros(1 + usize::from(p.max_mlayer_id > 0));
    append_non_single_child_configs(&mut b);
    annex_b_obu(0x04, &b.into_bytes())
}

pub(in crate::validator::tests) fn seq_header_rep_obu(xlayer: u8, rep: SeqRep) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; uvlc(rep.seq_header_id), zeros(11), uvlc(rep.chroma_format_idc), uvlc(rep.bit_depth_idc),
    f(rep.seq_lcr_id, 3), bit(0), f(1, 2), f(0, 3), bit(1), f(3, 4), f(3, 4),
    f(rep.width_minus_1, 4), f(rep.height_minus_1, 4) }
    match rep.cropping {
        Some((left, right, top, bottom)) => {
            tbits! { b; bit(1), uvlc(left), uvlc(right), uvlc(top), uvlc(bottom) }
        }
        None => b.bit(0),
    }
    b.zeros(3);
    append_non_single_child_configs(&mut b);
    sequence_obu(xlayer, &b.into_bytes())
}

pub(in crate::validator::tests) fn local_lcr_obu_with_ptl(
    xlayer: u8,
    local_id: u32,
    max_profile: u32,
    max_level: u32,
    max_tier: u32,
    max_mlayer_count: u32,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(0, 3), f(local_id, 3), raw("10"), f(max_profile, 5), f(max_level, 5), bit(max_tier as u8), f(max_mlayer_count, 3), zeros(14), align() }
    extensible_obu_tail(&mut b);
    annex_b_obu_with_header(&layer_obu_header(16, 0, 0, xlayer), &b.into_bytes())
}

pub(in crate::validator::tests) fn append_lcr_rep_info(
    bits: &mut Bits,
    width: u32,
    height: u32,
    format: Option<(u32, u32)>,
    cropping: Option<(u32, u32, u32, u32)>,
) {
    tbits! { bits; uvlc(width), uvlc(height), bit(u8::from(format.is_some())), bit(u8::from(cropping.is_some())) }
    if let Some((bd, ch)) = format {
        tbits! { bits; uvlc(bd), uvlc(ch) }
    }
    if let Some((l, r, t, bt)) = cropping {
        tbits! { bits; uvlc(l), uvlc(r), uvlc(t), uvlc(bt) }
    }
}

pub(in crate::validator::tests) fn local_lcr_obu_with_rep_info(
    xlayer: u8,
    local_id: u32,
    width: u32,
    height: u32,
    format: Option<(u32, u32)>,
    cropping: Option<(u32, u32, u32, u32)>,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(0, 3), f(local_id, 3), zeros(10), bit(1), zeros(3) }
    append_lcr_rep_info(&mut b, width, height, format, cropping);
    b.align();
    extensible_obu_tail(&mut b);
    annex_b_obu_with_header(&layer_obu_header(16, 0, 0, xlayer), &b.into_bytes())
}

pub(in crate::validator::tests) fn global_lcr_obu_with_rep_info(
    global_id: u32,
    target_xlayer: u8,
    width: u32,
    height: u32,
    format: Option<(u32, u32)>,
    cropping: Option<(u32, u32, u32, u32)>,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(global_id, 3), f(1u32 << target_xlayer, 31), zeros(2), bit(1), zeros(19) }
    let mut body = Bits::default();
    tbits! { body; bit(1), zeros(3) }
    append_lcr_rep_info(&mut body, width, height, format, cropping);
    body.align();
    let bytes = (body.bits.len() / 8) as u32;
    debug_assert!(bytes < 128);
    b.f(bytes, 8);
    b.bits.extend_from_slice(&body.bits);
    extensible_obu_tail(&mut b);
    annex_b_obu_with_header(&layer_obu_header(16, 0, 0, 31), &b.into_bytes())
}

pub(in crate::validator::tests) fn global_lcr_obu_with_ptl(
    global_id: u32,
    target_xlayer: u8,
    max_profile: u32,
    max_level: u32,
    max_tier: u32,
    max_mlayer_count: u32,
) -> Vec<u8> {
    global_lcr_obu_agreement(
        global_id,
        1u32 << target_xlayer,
        None,
        Some(&[GlobalPtl {
            seq_profile_idc: max_profile,
            max_level_idx: max_level,
            tier_flag: max_tier as u8,
            max_mlayer_count,
        }]),
        false,
    )
}

const LEVEL_8: SeqPtl = SeqPtl {
    seq_header_id: 0,
    seq_lcr_id: 5,
    profile: 0,
    level: 8,
    tier: 0,
    max_mlayer_id: 0,
};

#[test]
fn lcr_ptl_batch_1() {
    let clk0 = frame_obu_direct_seq_ref(CLK_HEADER, 0);
    let s8 = seq_header_ptl_payload(LEVEL_8);
    check_cnt(
        &obus![td(), local_lcr_obu_with_ptl(0, 5, 0, 4, 0, 1), &s8, &clk0],
        "lcr/ptl-level-exceeds-max",
        1,
    );
    check_cases(&[
        (
            obus![
                td(),
                local_lcr_obu_with_ptl(0, 5, 1, 31, 0, 7),
                seq_header_ptl_payload(SeqPtl {
                    profile: 3,
                    level: 0,
                    ..LEVEL_8
                }),
                &clk0
            ],
            "lcr/ptl-profile-exceeds-max",
            true,
        ),
        (
            obus![
                td(),
                local_lcr_obu_with_ptl(0, 5, 0, 31, 0, 7),
                seq_header_ptl_payload(SeqPtl {
                    level: 5,
                    tier: 1,
                    ..LEVEL_8
                }),
                &clk0
            ],
            "lcr/ptl-tier-exceeds-max",
            true,
        ),
        (
            obus![
                td(),
                local_lcr_obu_with_ptl(0, 5, 0, 31, 0, 1),
                seq_header_ptl_payload(SeqPtl {
                    level: 0,
                    max_mlayer_id: 1,
                    ..LEVEL_8
                }),
                &clk0
            ],
            "lcr/ptl-mlayer-count-exceeds-max",
            true,
        ),
        (
            obus![td(), global_lcr_obu_with_ptl(5, 0, 0, 4, 0, 1), &s8, &clk0],
            "lcr/ptl-level-exceeds-max",
            true,
        ),
    ]);
    assert_no_errs(
        &validate(&obus![
            td(),
            local_lcr_obu_with_ptl(0, 5, 2, 5, 1, 2),
            seq_header_ptl_payload(SeqPtl {
                profile: 2,
                level: 5,
                tier: 1,
                max_mlayer_id: 1,
                ..LEVEL_8
            }),
            &clk0
        ]),
        &[
            "lcr/ptl-profile-exceeds-max",
            "lcr/ptl-level-exceeds-max",
            "lcr/ptl-tier-exceeds-max",
            "lcr/ptl-mlayer-count-exceeds-max",
        ],
    );
    assert_no_errs(
        &validate(&obus![
            td(),
            local_lcr_obu(0, 0, 5, None),
            seq_header_ptl_payload(SeqPtl {
                profile: 4,
                level: 20,
                ..LEVEL_8
            })
        ]),
        &["lcr/ptl-level-exceeds-max", "lcr/ptl-profile-exceeds-max"],
    );
    let mut unconf = obus![
        td(),
        local_lcr_obu_with_ptl(0, 5, 0, 4, 0, 1),
        seq_header_ptl_payload(SeqPtl {
            seq_lcr_id: 0,
            level: 0,
            ..LEVEL_8
        }),
        seq_header_ptl_payload(SeqPtl {
            seq_header_id: 1,
            ..LEVEL_8
        })
    ];
    check_ok(&unconf, "lcr/ptl-level-exceeds-max");
    unconf.extend(frame_obu_direct_seq_ref(CLK_HEADER, 1));
    check_err(&unconf, "lcr/ptl-level-exceeds-max");
    check_cnt(
        &obus![
            td(),
            local_lcr_obu_with_ptl(0, 5, 0, 31, 0, 7),
            &s8,
            local_lcr_obu_with_ptl(0, 5, 0, 4, 0, 7),
            &s8,
            &clk0
        ],
        "lcr/ptl-level-exceeds-max",
        1,
    );
}

#[test]
fn lcr_ptl_diagnostic_points_at_lcr_obu() {
    let prefix = obus![td(), local_lcr_obu_with_ptl(0, 5, 0, 4, 0, 1)];
    let seq_start = prefix.len() as u64;
    let r = validate(&obus![
        prefix,
        seq_header_ptl_payload(LEVEL_8),
        frame_obu_direct_seq_ref(CLK_HEADER, 0)
    ]);
    let offs: Vec<_> = r
        .errors()
        .filter(|d| d.rule_id == "lcr/ptl-level-exceeds-max")
        .map(|d| d.byte_offset)
        .collect();
    assert!(
        matches!(offs.as_slice(), [Some(o)] if o.get() < seq_start),
        "{r}"
    );
}

#[test]
fn lcr_ptl_batch_2() {
    use crate::options::{ExternalHlsMode, ExternalHlsSet, ValidationOptions};
    let data = obus![
        td(),
        local_lcr_obu_with_ptl(0, 5, 0, 4, 0, 1),
        seq_header_ptl_payload(LEVEL_8),
        frame_obu_direct_seq_ref(CLK_HEADER, 0)
    ];
    check_err(&data, "lcr/ptl-level-exceeds-max");
    for opts in [
        ext_hls_empty(),
        ValidationOptions {
            external_hls: ExternalHlsMode::Provided(
                ExternalHlsSet::new().with_operating_point_set(0, 3),
            ),
        },
    ] {
        assert_no_err(&validate_opts(&data, &opts), "lcr/ptl-level-exceeds-max");
    }
}
