// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::write::test_bits::Bits;
use splot_core::bitio::BitReader;
use splot_core::headers::quantizer_matrix::{
    FundamentalQmTransform, QuantizerMatrixLevel, QuantizerMatrixObu, UserDefinedQmPlane,
    UserDefinedQmTransform, parse_quantizer_matrix,
};
use splot_core::span::ByteOffset;
fn parse(bytes: &[u8]) -> QuantizerMatrixObu {
    parse_quantizer_matrix(&mut BitReader::new(bytes, ByteOffset::new(0))).unwrap()
}

fn single_level_obu(
    tx8x8: Vec<u8>,
    tx8x4: Vec<u8>,
    tx4x8: Vec<u8>,
    chroma_present: bool,
) -> QuantizerMatrixObu {
    let mk = |t: FundamentalQmTransform, vals: Vec<u8>| {
        let (w, h) = t.dimensions();
        let p = UserDefinedQmPlane::new(w, h, vals);
        let planes = if chroma_present {
            vec![p.clone(), p.clone(), p]
        } else {
            vec![p]
        };
        UserDefinedQmTransform::new(t, planes)
    };
    let transforms = vec![
        mk(FundamentalQmTransform::Tx8x8, tx8x8),
        mk(FundamentalQmTransform::Tx8x4, tx8x4),
        mk(FundamentalQmTransform::Tx4x8, tx4x8),
    ];
    QuantizerMatrixObu::new(
        1 << 12,
        chroma_present,
        vec![QuantizerMatrixLevel::user_defined(12, transforms)],
    )
}

#[test]
fn quantizer_matrix_round_trips_and_rejects() {
    let mut b = Bits::default();
    b.f(0, 15);
    let reset = parse(&b.into_bytes());
    let mut w = BitWriter::new();
    write_quantizer_matrix(&mut w, &reset).unwrap();
    assert_eq!(parse(&w.into_bytes()), reset);
    let mut b = Bits::default();
    crate::write::test_bits::tbits! { b; f(1, 15), raw("01") }
    let data = b.into_bytes();
    let def = parse(&data);
    let mut w = BitWriter::new();
    write_quantizer_matrix(&mut w, &def).unwrap();
    assert_eq!(w.into_bytes(), data);
    assert_eq!(parse(&data), def);
    let mut wc = BitWriter::new();
    write_quantizer_matrix_compact(&mut wc, &def).unwrap();
    assert_eq!(parse(&wc.into_bytes()), def);
    let mut bad_bm = def.clone();
    bad_bm.qm_bit_map = 1 << 15;
    let mut bad_len = def;
    bad_len.levels.clear();
    for bad in [bad_bm, bad_len] {
        let mut w = BitWriter::new();
        assert!(write_quantizer_matrix(&mut w, &bad).is_err());
        assert_eq!(w.bit_len(), 0);
    }
}

#[test]
fn compact_quantizer_matrix_uses_coef_repeat_and_guards_mirrors() {
    let flat = single_level_obu(vec![32; 64], vec![32; 32], vec![32; 32], true);
    let mut w_plain = BitWriter::new();
    let mut w_compact = BitWriter::new();
    write_quantizer_matrix(&mut w_plain, &flat).unwrap();
    write_quantizer_matrix_compact(&mut w_compact, &flat).unwrap();
    assert!(w_compact.bit_len() < w_plain.bit_len());
    assert_eq!(parse(&w_compact.into_bytes()), flat);

    let tx8x4_asym: Vec<u8> = (0..32)
        .map(|i| if i < 12 { 32 + (i % 7) as u8 } else { 128 })
        .collect();
    let mut tx4x8 = vec![0u8; 32];
    for r in 0..8 {
        for c in 0..4 {
            tx4x8[r * 4 + c] = tx8x4_asym[c * 8 + r];
        }
    }
    let mut sym8x8 = vec![129u8; 64];
    for r in 0..8 {
        for c in 0..8 {
            if r + c < 4 {
                sym8x8[r * 8 + c] = 40 + ((r + c) as u8) * 3;
            }
        }
    }
    sym8x8[2] = 61;
    sym8x8[2 * 8] = 61;
    sym8x8[8 + 1] = 129;

    let guarded = single_level_obu(sym8x8, tx8x4_asym, tx4x8, false);
    let mut wg_plain = BitWriter::new();
    let mut wg_compact = BitWriter::new();
    write_quantizer_matrix(&mut wg_plain, &guarded).unwrap();
    write_quantizer_matrix_compact(&mut wg_compact, &guarded).unwrap();
    assert!(wg_compact.bit_len() < wg_plain.bit_len());
    assert_eq!(parse(&wg_compact.into_bytes()), guarded);

    let mut asym8x8 = vec![255u8; 64];
    asym8x8[0] = 35;
    asym8x8[1] = 47;
    asym8x8[8] = 52;
    let asym = single_level_obu(asym8x8.clone(), vec![64; 32], vec![96; 32], true);
    let mut wa_plain = BitWriter::new();
    let mut wa_compact = BitWriter::new();
    write_quantizer_matrix(&mut wa_plain, &asym).unwrap();
    write_quantizer_matrix_compact(&mut wa_compact, &asym).unwrap();
    assert!(wa_compact.bit_len() < wa_plain.bit_len());
    assert_eq!(parse(&wa_compact.into_bytes()), asym);

    let repeat_8x4: Vec<u8> = (0..32)
        .map(|i| if i < 6 { 40 + i as u8 } else { 199 })
        .collect();
    let repeat_4x8: Vec<u8> = (0..32)
        .map(|i| if i < 6 { 55 + i as u8 * 2 } else { 181 })
        .collect();
    let repeat_only = single_level_obu(asym8x8, repeat_8x4, repeat_4x8, false);
    let mut wr_plain = BitWriter::new();
    let mut wr_compact = BitWriter::new();
    write_quantizer_matrix(&mut wr_plain, &repeat_only).unwrap();
    write_quantizer_matrix_compact(&mut wr_compact, &repeat_only).unwrap();
    assert!(wr_compact.bit_len() < wr_plain.bit_len());
    assert_eq!(parse(&wr_compact.into_bytes()), repeat_only);
}
