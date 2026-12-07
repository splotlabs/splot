// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;

#[derive(Default)]
pub(in crate::validator::tests) struct Bits {
    pub(in crate::validator::tests) bits: Vec<u8>,
}

impl Bits {
    pub(in crate::validator::tests) fn bit(&mut self, bit: u8) {
        self.bits.push(bit & 1);
    }

    pub(in crate::validator::tests) fn zeros(&mut self, n: usize) {
        self.bits.extend(std::iter::repeat_n(0, n));
    }

    pub(in crate::validator::tests) fn f(&mut self, value: u32, width: u32) {
        for shift in (0..width).rev() {
            self.bit(((value >> shift) & 1) as u8);
        }
    }

    pub(in crate::validator::tests) fn uvlc(&mut self, value: u32) {
        let code_num = value + 1;
        let leading_zeros = u32::BITS - 1 - code_num.leading_zeros();
        for _ in 0..leading_zeros {
            self.bit(0);
        }
        self.bit(1);
        if leading_zeros > 0 {
            self.f(code_num - (1 << leading_zeros), leading_zeros);
        }
    }

    /// Appends an `rg(n)` code for `value` (matching `BitReader::read_rg`).
    pub(in crate::validator::tests) fn rg(&mut self, value: u32, n: u32) {
        let q = value >> n;
        let remainder = value & ((1 << n) - 1);
        for _ in 0..q {
            self.bit(1);
        }
        self.bit(0);
        self.f(remainder, n);
    }

    pub(in crate::validator::tests) fn align(&mut self) {
        while !self.bits.len().is_multiple_of(8) {
            self.bit(0);
        }
    }

    /// Number of bits accumulated so far (for byte-exact test truncation).
    pub(in crate::validator::tests) fn bit_len(&self) -> usize {
        self.bits.len()
    }

    /// The raw per-bit values accumulated so far (one `u8` per bit), consuming the
    /// builder. Used to replay a bit sequence verbatim (e.g. a `frame_header_copy()`).
    pub(in crate::validator::tests) fn drain_bits(self) -> Vec<u8> {
        self.bits
    }

    pub(in crate::validator::tests) fn into_bytes(self) -> Vec<u8> {
        let mut bytes = Vec::new();
        for chunk in self.bits.chunks(8) {
            let mut byte = 0u8;
            for (i, bit) in chunk.iter().enumerate() {
                byte |= *bit << (7 - i);
            }
            bytes.push(byte);
        }
        bytes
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
    let mut data = Vec::with_capacity(payload.len() + header.len() + 1);
    data.push(size as u8);
    data.extend_from_slice(header);
    data.extend_from_slice(payload);
    data
}

pub(in crate::validator::tests) fn ivf_stream(payloads: &[&[u8]]) -> Vec<u8> {
    let mut data = Vec::new();
    let header = splot_core::ivf::IvfHeader::new(*b"AV02", 16, 16, 24, 1, payloads.len() as u32);
    assert!(splot_core::ivf::write_ivf_header(&mut data, &header).is_ok());
    for (pts, payload) in payloads.iter().enumerate() {
        assert!(splot_core::ivf::write_ivf_frame(&mut data, pts as u64, payload).is_ok());
    }
    data
}

pub(in crate::validator::tests) fn layer_obu_header(
    obu_type: u8,
    tlayer: u8,
    mlayer: u8,
    xlayer: u8,
) -> [u8; 2] {
    [
        0x80 | (obu_type << 2) | (tlayer & 0b11),
        ((mlayer & 0b111) << 5) | (xlayer & 0b1_1111),
    ]
}

pub(in crate::validator::tests) fn ceil_log2_u32(value: u32) -> u32 {
    if value <= 1 {
        0
    } else {
        u32::BITS - (value - 1).leading_zeros()
    }
}

pub(in crate::validator::tests) fn sequence_header_payload(
    max_tlayer_id: u32,
    max_mlayer_id: u32,
) -> Vec<u8> {
    sequence_header_payload_with_id(0, max_tlayer_id, max_mlayer_id)
}

pub(in crate::validator::tests) fn sequence_header_payload_with_id(
    seq_header_id: u32,
    max_tlayer_id: u32,
    max_mlayer_id: u32,
) -> Vec<u8> {
    sequence_header_payload_with_lcr(seq_header_id, 0, max_tlayer_id, max_mlayer_id)
}

pub(in crate::validator::tests) fn sequence_header_payload_with_lcr(
    seq_header_id: u32,
    seq_lcr_id: u32,
    max_tlayer_id: u32,
    max_mlayer_id: u32,
) -> Vec<u8> {
    let mut bits = Bits::default();
    bits.uvlc(seq_header_id);
    bits.f(0, 5); // seq_profile_idc
    bits.bit(0); // single_picture_header_flag
    bits.f(0, 5); // seq_level_idx
    bits.uvlc(0); // chroma_format_idc
    bits.uvlc(0); // bit_depth_idc
    bits.f(seq_lcr_id, 3); // seq_lcr_id
    bits.bit(0); // still_picture
    bits.f(max_tlayer_id, 2);
    bits.f(max_mlayer_id, 3);
    if max_mlayer_id > 0 {
        bits.f(max_mlayer_id, ceil_log2_u32(max_mlayer_id + 1)); // seq_max_mlayer_cnt_minus_1
    }
    bits.bit(1); // monotonic_output_order_flag
    bits.f(3, 4); // frame_width_bits_minus_1
    bits.f(3, 4); // frame_height_bits_minus_1
    bits.f(15, 4); // max_frame_width_minus_1
    bits.f(7, 4); // max_frame_height_minus_1
    bits.bit(0); // seq_cropping_window_present_flag
    bits.bit(0); // seq_initial_display_delay_present_flag
    bits.bit(0); // decoder_model_info_present_flag
    if max_mlayer_id > 0 {
        bits.bit(0); // mlayer_dependency_present_flag
    }
    if max_tlayer_id > 0 {
        bits.bit(0); // tlayer_dependency_present_flag
    }
    append_non_single_child_configs(&mut bits);
    bits.into_bytes()
}

pub(in crate::validator::tests) fn append_non_single_child_configs(bits: &mut Bits) {
    bits.zeros(26);
    bits.bit(1); // disable_drl_reorder
    bits.zeros(27);
    bits.f(0b11, 2); // seq_choose_screen_content_tools, seq_choose_integer_mv
    bits.zeros(12);
    bits.bit(1); // equal_ac_dc_q
    bits.zeros(18);
    bits.bit(1); // trailing_one_bit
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
pub(in crate::validator::tests) fn assert_err(report: &ValidationReport, rule_id: &str) {
    assert!(
        report.errors().any(|d| d.rule_id == rule_id),
        "expected error {rule_id}; got {report}"
    );
}

#[track_caller]
pub(in crate::validator::tests) fn assert_no_err(report: &ValidationReport, rule_id: &str) {
    assert!(
        !report.errors().any(|d| d.rule_id == rule_id),
        "unexpected error {rule_id}; got {report}"
    );
}

#[track_caller]
pub(in crate::validator::tests) fn assert_err_count(
    report: &ValidationReport,
    rule_id: &str,
    expected: usize,
) {
    assert_eq!(
        report.errors().filter(|d| d.rule_id == rule_id).count(),
        expected,
        "expected {expected} x error {rule_id}; got {report}"
    );
}

#[track_caller]
pub(in crate::validator::tests) fn assert_warn(report: &ValidationReport, rule_id: &str) {
    assert!(
        report.warnings().any(|d| d.rule_id == rule_id),
        "expected warning {rule_id}; got {report}"
    );
}

#[track_caller]
pub(in crate::validator::tests) fn assert_no_warn(report: &ValidationReport, rule_id: &str) {
    assert!(
        !report.warnings().any(|d| d.rule_id == rule_id),
        "unexpected warning {rule_id}; got {report}"
    );
}

#[track_caller]
pub(in crate::validator::tests) fn assert_has(report: &ValidationReport, rule_id: &str) {
    assert!(
        report.diagnostics.iter().any(|d| d.rule_id == rule_id),
        "expected {rule_id}; got {report}"
    );
}

#[track_caller]
pub(in crate::validator::tests) fn assert_lacks(report: &ValidationReport, rule_id: &str) {
    assert!(
        !report.diagnostics.iter().any(|d| d.rule_id == rule_id),
        "unexpected {rule_id}; got {report}"
    );
}

#[track_caller]
pub(in crate::validator::tests) fn assert_no_errs(report: &ValidationReport, rule_ids: &[&str]) {
    for &rule_id in rule_ids {
        assert_no_err(report, rule_id);
    }
}

#[track_caller]
pub(in crate::validator::tests) fn assert_err_sec(
    report: &ValidationReport,
    rule_id: &str,
    sec: &str,
) {
    assert!(
        report
            .errors()
            .any(|d| d.rule_id == rule_id && d.spec_section.as_deref() == Some(sec)),
        "expected {rule_id} (§{sec}); got {report}"
    );
}

#[track_caller]
pub(in crate::validator::tests) fn assert_err_msg(
    report: &ValidationReport,
    rule_id: &str,
    needle: &str,
) {
    assert!(
        report
            .errors()
            .any(|d| d.rule_id == rule_id && d.message.contains(needle)),
        "expected {rule_id} containing {needle:?}; got {report}"
    );
}

pub(in crate::validator::tests) fn ext_hls_empty() -> ValidationOptions {
    ValidationOptions {
        external_hls: crate::options::ExternalHlsMode::Provided(
            crate::options::ExternalHlsSet::new(),
        ),
    }
}

pub(in crate::validator::tests) fn ext_hls_seq(id: u32) -> ValidationOptions {
    ValidationOptions {
        external_hls: crate::options::ExternalHlsMode::Provided(
            crate::options::ExternalHlsSet::new().with_sequence_header_id(id),
        ),
    }
}

pub(in crate::validator::tests) fn sequence_header_payload_with_decoder_model_info() -> Vec<u8> {
    sequence_header_payload_with_decoder_model_sum(0, 0, 0)
}

/// A complete, activatable sequence header (`seq_header_id`, `max_tlayer_id == 1`,
/// `max_mlayer_id == 1`) carrying explicit `seq_decoder_model_info()` (§ 5.4.13)
/// with the given `decoder_buffer_delay` / `encoder_buffer_delay`.
pub(in crate::validator::tests) fn sequence_header_payload_with_decoder_model_sum(
    seq_header_id: u32,
    decoder_delay: u32,
    encoder_delay: u32,
) -> Vec<u8> {
    let mut bits = Bits::default();
    bits.uvlc(seq_header_id); // seq_header_id
    bits.f(0, 5); // seq_profile_idc
    bits.bit(0); // single_picture_header_flag
    bits.f(0, 5); // seq_level_idx
    bits.uvlc(0); // chroma_format_idc
    bits.uvlc(0); // bit_depth_idc
    bits.f(0, 3); // seq_lcr_id
    bits.bit(0); // still_picture
    bits.f(1, 2); // max_tlayer_id
    bits.f(1, 3); // max_mlayer_id
    bits.f(1, 1); // seq_max_mlayer_cnt_minus_1 -> SeqMaxMlayerCnt = 2 (layers 0, 1)
    bits.bit(1); // monotonic_output_order_flag
    bits.f(3, 4); // frame_width_bits_minus_1
    bits.f(3, 4); // frame_height_bits_minus_1
    bits.f(15, 4); // max_frame_width_minus_1
    bits.f(7, 4); // max_frame_height_minus_1
    bits.bit(0); // seq_cropping_window_present_flag
    bits.bit(0); // seq_initial_display_delay_present_flag
    bits.bit(1); // decoder_model_info_present_flag
    bits.f(1, 32); // num_units_in_decoding_tick
    bits.bit(1); // seq_decoder_model_info_present_flag
    bits.uvlc(decoder_delay); // decoder_buffer_delay
    bits.uvlc(encoder_delay); // encoder_buffer_delay
    bits.bit(0); // low_delay_mode_flag
    bits.bit(0); // mlayer_dependency_present_flag
    bits.bit(0); // tlayer_dependency_present_flag
    append_non_single_child_configs(&mut bits);
    bits.into_bytes()
}

pub(in crate::validator::tests) fn stream_with_sequence_header(
    max_tlayer_id: u32,
    max_mlayer_id: u32,
) -> Vec<u8> {
    annex_b_obu(0x04, &sequence_header_payload(max_tlayer_id, max_mlayer_id))
}

pub(in crate::validator::tests) fn sequence_header_obu_for_xlayer(
    xlayer: u8,
    max_tlayer_id: u32,
    max_mlayer_id: u32,
) -> Vec<u8> {
    let payload = sequence_header_payload(max_tlayer_id, max_mlayer_id);
    if xlayer == 0 {
        annex_b_obu(0x04, &payload)
    } else {
        annex_b_obu_with_header(&layer_obu_header(1, 0, 0, xlayer), &payload)
    }
}

pub(in crate::validator::tests) fn temporal_delimiter_obu() -> Vec<u8> {
    annex_b_obu(0x08, &[])
}

/// Whether `report` is conformant once the expected `celu/missing-output-frame-unit`
/// finding is set aside. A minimal HLS-only fixture (a sequence header / CI at a concrete
/// `obu_xlayer_id` with no frame-bearing OBU) is a *header-only* coded extended layer unit:
/// § 7.3.6 line 536 ("at least one coded output frame unit shall be present") applies to
/// every CELU, so such a fixture legitimately fires `celu/missing-output-frame-unit`. These
/// fixtures exercise an orthogonal concern (HLS parsing / timing / levels), so the helper
/// confirms the stream is otherwise conformant without weakening that concern's assertion.
pub(in crate::validator::tests) fn conformant_apart_from_header_only_celu(
    report: &ValidationReport,
) -> bool {
    report
        .errors()
        .all(|d| d.rule_id == "celu/missing-output-frame-unit")
}

/// Like [`conformant_apart_from_header_only_celu`], for a fixture with no coded
/// extended layer unit at all (a lone delimiter, or global OBUs only): § 7.3.1
/// makes it fire `obu-order/temporal-unit-without-coded-layer` and nothing else.
pub(in crate::validator::tests) fn only_lacks_coded_layer(report: &ValidationReport) -> bool {
    report
        .errors()
        .all(|d| d.rule_id == "obu-order/temporal-unit-without-coded-layer")
}
