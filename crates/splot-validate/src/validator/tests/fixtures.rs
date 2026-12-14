// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Integration tests.

use super::*;

#[derive(Clone, Default)]
pub(in crate::validator::tests) struct Bits {
    pub(in crate::validator::tests) bits: Vec<u8>,
}

macro_rules! tbits {
    ($b:ident; $($m:ident($($arg:expr),*)),+ $(,)?) => {{ $( $b.$m($($arg),*); )+ }};
}
pub(in crate::validator::tests) use tbits;

impl Bits {
    pub(in crate::validator::tests) fn bit(&mut self, bit: u8) {
        self.bits.push(bit & 1);
    }
    pub(in crate::validator::tests) fn zeros(&mut self, n: usize) {
        self.bits.extend(std::iter::repeat_n(0, n));
    }
    pub(in crate::validator::tests) fn raw(&mut self, s: &str) {
        for c in s.chars() {
            match c {
                '0' => self.bit(0),
                '1' => self.bit(1),
                _ => {}
            }
        }
    }
    pub(in crate::validator::tests) fn f(&mut self, value: u32, width: u32) {
        for shift in (0..width).rev() {
            self.bit(((value >> shift) & 1) as u8);
        }
    }
    pub(in crate::validator::tests) fn uvlc(&mut self, value: u32) {
        let code_num = value + 1;
        let lz = u32::BITS - 1 - code_num.leading_zeros();
        self.zeros(lz as usize);
        self.bit(1);
        if lz > 0 {
            self.f(code_num - (1 << lz), lz);
        }
    }
    pub(in crate::validator::tests) fn rg(&mut self, value: u32, n: u32) {
        for _ in 0..(value >> n) {
            self.bit(1);
        }
        self.bit(0);
        self.f(value & ((1 << n) - 1), n);
    }
    pub(in crate::validator::tests) fn align(&mut self) {
        while !self.bits.len().is_multiple_of(8) {
            self.bit(0);
        }
    }
    pub(in crate::validator::tests) fn bit_len(&self) -> usize {
        self.bits.len()
    }
    pub(in crate::validator::tests) fn drain_bits(self) -> Vec<u8> {
        self.bits
    }
    pub(in crate::validator::tests) fn into_bytes(self) -> Vec<u8> {
        self.bits
            .chunks(8)
            .map(|c| {
                c.iter()
                    .enumerate()
                    .fold(0u8, |b, (i, &bit)| b | (bit << (7 - i)))
            })
            .collect()
    }
}

pub(in crate::validator::tests) fn annex_b_obu(header: u8, payload: &[u8]) -> Vec<u8> {
    annex_b_obu_with_header(&[header], payload)
}

pub(in crate::validator::tests) fn annex_b_obu_with_header(
    header: &[u8],
    payload: &[u8],
) -> Vec<u8> {
    let size = payload.len() + header.len();
    assert!(u8::try_from(size).is_ok());
    let mut data = Vec::with_capacity(size + 1);
    data.push(size as u8);
    data.extend_from_slice(header);
    data.extend_from_slice(payload);
    data
}

pub(in crate::validator::tests) fn ivf_stream(payloads: &[&[u8]]) -> Vec<u8> {
    let mut data = Vec::new();
    let h = splot_core::ivf::IvfHeader::new(*b"AV02", 16, 16, 24, 1, payloads.len() as u32);
    assert!(splot_core::ivf::write_ivf_header(&mut data, &h).is_ok());
    for (pts, payload) in payloads.iter().enumerate() {
        assert!(splot_core::ivf::write_ivf_frame(&mut data, pts as u64, payload).is_ok());
    }
    data
}

pub(in crate::validator::tests) fn layer_obu_header(obu_type: u8, t: u8, m: u8, x: u8) -> [u8; 2] {
    [
        0x80 | (obu_type << 2) | (t & 0b11),
        ((m & 0b111) << 5) | (x & 0b1_1111),
    ]
}

pub(in crate::validator::tests) fn ceil_log2_u32(v: u32) -> u32 {
    if v <= 1 {
        0
    } else {
        u32::BITS - (v - 1).leading_zeros()
    }
}

pub(in crate::validator::tests) fn sequence_header_payload(max_t: u32, max_m: u32) -> Vec<u8> {
    sequence_header_payload_with_lcr(0, 0, max_t, max_m)
}

pub(in crate::validator::tests) fn sequence_header_payload_with_id(
    id: u32,
    max_t: u32,
    max_m: u32,
) -> Vec<u8> {
    sequence_header_payload_with_lcr(id, 0, max_t, max_m)
}

pub(in crate::validator::tests) fn sequence_header_payload_with_lcr(
    seq_header_id: u32,
    seq_lcr_id: u32,
    max_tlayer_id: u32,
    max_mlayer_id: u32,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; uvlc(seq_header_id), zeros(11), uvlc(0), uvlc(0), f(seq_lcr_id, 3), bit(0), f(max_tlayer_id, 2), f(max_mlayer_id, 3) }
    if max_mlayer_id > 0 {
        b.f(max_mlayer_id, ceil_log2_u32(max_mlayer_id + 1));
    }
    tbits! { b; bit(1), f(3, 4), f(3, 4), f(15, 4), f(7, 4), zeros(3) }
    if max_mlayer_id > 0 {
        b.bit(0);
    }
    if max_tlayer_id > 0 {
        b.bit(0);
    }
    append_non_single_child_configs(&mut b);
    b.into_bytes()
}

pub(in crate::validator::tests) fn append_non_single_child_configs(bits: &mut Bits) {
    tbits! { bits; zeros(26), bit(1), zeros(27), f(0b11, 2), zeros(12), bit(1), zeros(18), bit(1) }
}

pub(in crate::validator::tests) fn validate(bytes: &[u8]) -> ValidationReport {
    Validator::new(false).validate_bytes(bytes)
}

pub(in crate::validator::tests) fn validate_opts(
    bytes: &[u8],
    options: &ValidationOptions,
) -> ValidationReport {
    Validator::new(false).validate_bytes_with_options(bytes, options)
}

#[track_caller]
pub(in crate::validator::tests) fn assert_err(r: &ValidationReport, id: &str) {
    assert!(
        r.errors().any(|d| d.rule_id == id),
        "expected error {id}; got {r}"
    );
}
#[track_caller]
pub(in crate::validator::tests) fn assert_no_err(r: &ValidationReport, id: &str) {
    assert!(
        !r.errors().any(|d| d.rule_id == id),
        "unexpected error {id}; got {r}"
    );
}
#[track_caller]
pub(in crate::validator::tests) fn assert_err_count(r: &ValidationReport, id: &str, n: usize) {
    assert_eq!(
        r.errors().filter(|d| d.rule_id == id).count(),
        n,
        "expected {n} x error {id}; got {r}"
    );
}
#[track_caller]
pub(in crate::validator::tests) fn assert_warn(r: &ValidationReport, id: &str) {
    assert!(
        r.warnings().any(|d| d.rule_id == id),
        "expected warning {id}; got {r}"
    );
}
#[track_caller]
pub(in crate::validator::tests) fn assert_no_warn(r: &ValidationReport, id: &str) {
    assert!(
        !r.warnings().any(|d| d.rule_id == id),
        "unexpected warning {id}; got {r}"
    );
}
#[track_caller]
pub(in crate::validator::tests) fn assert_has(r: &ValidationReport, id: &str) {
    assert!(
        r.diagnostics.iter().any(|d| d.rule_id == id),
        "expected {id}; got {r}"
    );
}
#[track_caller]
pub(in crate::validator::tests) fn assert_lacks(r: &ValidationReport, id: &str) {
    assert!(
        !r.diagnostics.iter().any(|d| d.rule_id == id),
        "unexpected {id}; got {r}"
    );
}
#[track_caller]
pub(in crate::validator::tests) fn assert_no_errs(r: &ValidationReport, ids: &[&str]) {
    for &id in ids {
        assert_no_err(r, id);
    }
}
#[track_caller]
pub(in crate::validator::tests) fn assert_err_sec(r: &ValidationReport, id: &str, sec: &str) {
    assert!(
        r.errors()
            .any(|d| d.rule_id == id && d.spec_section.as_deref() == Some(sec)),
        "expected {id} (§{sec}); got {r}"
    );
}
#[track_caller]
pub(in crate::validator::tests) fn assert_err_msg(r: &ValidationReport, id: &str, needle: &str) {
    assert!(
        r.errors()
            .any(|d| d.rule_id == id && d.message.contains(needle)),
        "expected {id} containing {needle:?}; got {r}"
    );
}

#[track_caller]
pub(in crate::validator::tests) fn check_err(data: &[u8], id: &str) {
    assert_err(&validate(data), id);
}
#[track_caller]
pub(in crate::validator::tests) fn check_ok(data: &[u8], id: &str) {
    assert_no_err(&validate(data), id);
}
#[track_caller]
pub(in crate::validator::tests) fn check_sec(data: &[u8], id: &str, sec: &str) {
    assert_err_sec(&validate(data), id, sec);
}
#[track_caller]
pub(in crate::validator::tests) fn check_cnt(data: &[u8], id: &str, n: usize) {
    assert_err_count(&validate(data), id, n);
}
#[track_caller]
pub(in crate::validator::tests) fn check_msg(data: &[u8], id: &str, needle: &str) {
    assert_err_msg(&validate(data), id, needle);
}
#[track_caller]
pub(in crate::validator::tests) fn check_cases(cases: &[(Vec<u8>, &str, bool)]) {
    for (data, id, expect) in cases {
        if *expect {
            check_err(data, id);
        } else {
            check_ok(data, id);
        }
    }
}

pub(in crate::validator::tests) fn ext_hls_empty() -> ValidationOptions {
    ValidationOptions {
        external_hls: crate::options::ExternalHlsMode::Provided(
            crate::options::ExternalHlsSet::new(),
        ),
    }
}

pub(in crate::validator::tests) fn ext_hls_seq(id: u32) -> ValidationOptions {
    ext_hls_seqs(&[id])
}

pub(in crate::validator::tests) fn ext_hls_seqs(ids: &[u32]) -> ValidationOptions {
    let set = ids
        .iter()
        .fold(crate::options::ExternalHlsSet::new(), |s, &id| {
            s.with_sequence_header_id(id)
        });
    ValidationOptions {
        external_hls: crate::options::ExternalHlsMode::Provided(set),
    }
}

pub(in crate::validator::tests) fn sequence_header_payload_with_decoder_model_info() -> Vec<u8> {
    sequence_header_payload_with_decoder_model_sum(0, 0, 0)
}

pub(in crate::validator::tests) fn sequence_header_payload_with_decoder_model_sum(
    seq_header_id: u32,
    decoder_delay: u32,
    encoder_delay: u32,
) -> Vec<u8> {
    let mut b = Bits::default();
    tbits! { b; uvlc(seq_header_id), zeros(11), uvlc(0), uvlc(0), zeros(4), f(1, 2), f(1, 3), f(1, 1), bit(1), f(3, 4), f(3, 4), f(15, 4), f(7, 4), zeros(2), bit(1), f(1, 32), bit(1), uvlc(decoder_delay), uvlc(encoder_delay), zeros(3) }
    append_non_single_child_configs(&mut b);
    b.into_bytes()
}

pub(in crate::validator::tests) fn stream_with_sequence_header(max_t: u32, max_m: u32) -> Vec<u8> {
    annex_b_obu(0x04, &sequence_header_payload(max_t, max_m))
}

pub(in crate::validator::tests) fn sequence_header_obu_for_xlayer(
    xlayer: u8,
    max_t: u32,
    max_m: u32,
) -> Vec<u8> {
    sequence_obu(xlayer, &sequence_header_payload(max_t, max_m))
}

pub(in crate::validator::tests) fn sequence_obu(xlayer: u8, payload: &[u8]) -> Vec<u8> {
    if xlayer == 0 {
        annex_b_obu(0x04, payload)
    } else {
        annex_b_obu_with_header(&layer_obu_header(1, 0, 0, xlayer), payload)
    }
}

pub(in crate::validator::tests) fn td() -> Vec<u8> {
    annex_b_obu(0x08, &[])
}

pub(in crate::validator::tests) fn conformant_apart_from_header_only_celu(
    r: &ValidationReport,
) -> bool {
    r.errors()
        .all(|d| d.rule_id == "celu/missing-output-frame-unit")
}

pub(in crate::validator::tests) fn only_lacks_coded_layer(r: &ValidationReport) -> bool {
    r.errors()
        .all(|d| d.rule_id == "obu-order/temporal-unit-without-coded-layer")
}
