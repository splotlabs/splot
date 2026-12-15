// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

#[derive(Clone, Copy)]
pub(crate) struct SeqPtl {
    pub(crate) seq_header_id: u32,
    pub(crate) seq_lcr_id: u32,
    pub(crate) profile: u32,
    pub(crate) level: u32,
    pub(crate) tier: u32,
    pub(crate) max_mlayer_id: u32,
}

#[derive(Clone, Copy)]
pub(crate) struct SeqRep {
    pub(crate) seq_header_id: u32,
    pub(crate) seq_lcr_id: u32,
    pub(crate) width_minus_1: u32,
    pub(crate) height_minus_1: u32,
    pub(crate) chroma_format_idc: u32,
    pub(crate) bit_depth_idc: u32,
    pub(crate) cropping: Option<(u32, u32, u32, u32)>,
}

pub(crate) fn seq_header_ptl_payload(p: SeqPtl) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; uvlc(p.seq_header_id), f(p.profile, 5), bit(0), f(p.level, 5) }
    if p.level > 3 {
        b.bit(p.tier as u8);
    }
    tbits! { b; uvlc(0), uvlc(0), f(p.seq_lcr_id, 3), bit(0), f(1, 2), f(p.max_mlayer_id, 3) }
    if p.max_mlayer_id > 0 {
        b.f(p.max_mlayer_id, ceil_log2_u32(p.max_mlayer_id + 1));
    }
    tbits! { b; bit(1), f(3, 4), f(3, 4), f(15, 4), f(7, 4), zeros(4 + usize::from(p.max_mlayer_id > 0)) }
    append_non_single_child_configs(&mut b);
    annex_b_obu(0x04, &b.into_bytes())
}

pub(crate) fn seq_header_rep_obu(xlayer: u8, rep: SeqRep) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; uvlc(rep.seq_header_id), zeros(11), uvlc(rep.chroma_format_idc), uvlc(rep.bit_depth_idc), f(rep.seq_lcr_id, 3), bit(0), f(1, 2), f(0, 3), bit(1), f(3, 4), f(3, 4), f(rep.width_minus_1, 4), f(rep.height_minus_1, 4) }
    match rep.cropping {
        Some((left, right, top, bot)) => {
            tbits! { b; bit(1), uvlc(left), uvlc(right), uvlc(top), uvlc(bot) }
        }
        None => b.bit(0),
    }
    b.zeros(3);
    append_non_single_child_configs(&mut b);
    sequence_obu(xlayer, &b.into_bytes())
}

pub(crate) fn local_lcr_obu_with_ptl(
    xlayer: u8,
    id: u32,
    prof: u32,
    lvl: u32,
    tier: u32,
    meta: u32,
) -> Vec<u8> {
    bits_obu!(ext 16, 0, 0, xlayer; f(0, 3), f(id, 3), raw("10"), f(prof, 5), f(lvl, 5), bit(tier as u8), f(meta, 3), zeros(14), align())
}

pub(crate) fn append_lcr_rep_info(
    b: &mut Bits,
    w: u32,
    h: u32,
    fmt: Option<(u32, u32)>,
    crop: Option<(u32, u32, u32, u32)>,
) {
    tbits! { b; uvlc(w), uvlc(h), bit(u8::from(fmt.is_some())), bit(u8::from(crop.is_some())) }
    if let Some((bd, ch)) = fmt {
        tbits! { b; uvlc(bd), uvlc(ch) }
    }
    if let Some((l, r, t, bt)) = crop {
        tbits! { b; uvlc(l), uvlc(r), uvlc(t), uvlc(bt) }
    }
}

pub(crate) fn local_lcr_obu_with_rep_info(
    x: u8,
    id: u32,
    w: u32,
    h: u32,
    fmt: Option<(u32, u32)>,
    crop: Option<(u32, u32, u32, u32)>,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; f(0, 3), f(id, 3), zeros(10), bit(1), zeros(3) }
    append_lcr_rep_info(&mut b, w, h, fmt, crop);
    b.align();
    extensible_obu_tail(&mut b);
    annex_b_obu_with_header(&layer_obu_header(16, 0, 0, x), &b.into_bytes())
}

pub(crate) fn global_lcr_obu_with_rep_info(
    id: u32,
    tx: u8,
    w: u32,
    h: u32,
    fmt: Option<(u32, u32)>,
    crop: Option<(u32, u32, u32, u32)>,
) -> Vec<u8> {
    let (mut b, mut body) = (Bits::default(), Bits::default());
    tbits! { b; f(id, 3), f(1u32 << tx, 31), zeros(2), bit(1), zeros(19) }
    tbits! { body; bit(1), zeros(3) }
    append_lcr_rep_info(&mut body, w, h, fmt, crop);
    body.align();
    let bytes = (body.bits.len() / 8) as u32;
    debug_assert!(bytes < 128);
    b.f(bytes, 8);
    b.bits.extend_from_slice(&body.bits);
    extensible_obu_tail(&mut b);
    annex_b_obu_with_header(&layer_obu_header(16, 0, 0, 31), &b.into_bytes())
}

pub(crate) fn global_lcr_obu_with_ptl(id: u32, tx: u8, p: u32, l: u32, t: u32, m: u32) -> Vec<u8> {
    global_lcr_obu_agreement(
        id,
        1u32 << tx,
        None,
        Some(&[GlobalPtl {
            seq_profile_idc: p,
            max_level_idx: l,
            tier_flag: t as u8,
            max_mlayer_count: m,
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
    use crate::options::{ExternalHlsMode, ExternalHlsSet, ValidationOptions};
    let (clk0, s8) = (
        frame_obu_direct_seq_ref(CLK_HEADER, 0),
        seq_header_ptl_payload(LEVEL_8),
    );
    let lcr_l4 = obus![td(), local_lcr_obu_with_ptl(0, 5, 0, 4, 0, 1)];
    let seq_start = lcr_l4.len() as u64;
    let bad = obus![lcr_l4, &s8, &clk0];
    let r = validate(&bad);
    let offs: Vec<_> = r
        .errors()
        .filter(|d| d.rule_id == "lcr/ptl-level-exceeds-max")
        .map(|d| d.byte_offset)
        .collect();
    assert!(
        matches!(offs.as_slice(), [Some(o)] if o.get() < seq_start),
        "{r}"
    );
    for opts in [
        ext_hls_empty(),
        ValidationOptions {
            external_hls: ExternalHlsMode::Provided(
                ExternalHlsSet::new().with_operating_point_set(0, 3),
            ),
        },
    ] {
        assert_no_err(&validate_opts(&bad, &opts), "lcr/ptl-level-exceeds-max");
    }
    chk_cases! {
        "lcr/ptl-profile-exceeds-max" => [td(), local_lcr_obu_with_ptl(0, 5, 1, 31, 0, 7), seq_header_ptl_payload(SeqPtl { profile: 3, level: 0, ..LEVEL_8 }), &clk0] => true;
        "lcr/ptl-tier-exceeds-max" => [td(), local_lcr_obu_with_ptl(0, 5, 0, 31, 0, 7), seq_header_ptl_payload(SeqPtl { level: 5, tier: 1, ..LEVEL_8 }), &clk0] => true;
        "lcr/ptl-mlayer-count-exceeds-max" => [td(), local_lcr_obu_with_ptl(0, 5, 0, 31, 0, 1), seq_header_ptl_payload(SeqPtl { level: 0, max_mlayer_id: 1, ..LEVEL_8 }), &clk0] => true;
        "lcr/ptl-level-exceeds-max" => [td(), global_lcr_obu_with_ptl(5, 0, 0, 4, 0, 1), &s8, &clk0] => true;
    }
    chk!(noerrs &["lcr/ptl-profile-exceeds-max", "lcr/ptl-level-exceeds-max", "lcr/ptl-tier-exceeds-max", "lcr/ptl-mlayer-count-exceeds-max"]; td(), local_lcr_obu_with_ptl(0, 5, 2, 5, 1, 2), seq_header_ptl_payload(SeqPtl { profile: 2, level: 5, tier: 1, max_mlayer_id: 1, ..LEVEL_8 }), &clk0);
    chk!(noerrs &["lcr/ptl-level-exceeds-max", "lcr/ptl-profile-exceeds-max"]; td(), local_lcr_obu(0, 0, 5, None), seq_header_ptl_payload(SeqPtl { profile: 4, level: 20, ..LEVEL_8 }));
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
    chk!(cnt "lcr/ptl-level-exceeds-max", 1; td(), local_lcr_obu_with_ptl(0, 5, 0, 31, 0, 7), &s8, local_lcr_obu_with_ptl(0, 5, 0, 4, 0, 7), &s8, &clk0);
}
