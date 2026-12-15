// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 frame-header **size / configuration** writers (`ENC-BITSTREAM-WRITER`) — the inverses of the § 5.18.4 `frame_size()` and § 5.18.3 `screen_content_params()` / `intrabc_params()` parsers in [`splot_core::headers::frame`]:

use crate::write::guard::{WriteError, WriteResult, reject_fh};
use splot_core::headers::frame::{FrameSize, IntrabcParams};
use splot_core::write::BitWriter;

const SELECT_SCREEN_CONTENT_TOOLS: u8 = 2;
const SELECT_INTEGER_MV: u8 = 2;

/// Writes `frame_size()` (AV2 v1.0.0 § 5.18.4.1), the inverse of `parse_frame_size`.
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_frame_size(
    writer: &mut BitWriter,
    size: &FrameSize,
    frame_size_override_flag: bool,
    frame_width_bits: u32,
    frame_height_bits: u32,
    default_dims: Option<(u32, u32)>,
) -> WriteResult<()> {
    writer.draft(|w| {
        reject_fh(size.width == 0 || size.height == 0, "frame_size")?;
        if frame_size_override_flag {
            w.write_bits(size.width - 1, frame_width_bits)?;
            w.write_bits(size.height - 1, frame_height_bits)
        } else {
            reject_fh(
                default_dims != Some((size.width, size.height)),
                "frame_size",
            )
        }
    })
}

/// Writes `screen_content_params()` (AV2 v1.0.0 § 5.18.3.3), the inverse of `parse_screen_content_params_full`.
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_screen_content_params(
    writer: &mut BitWriter,
    allow_screen_content_tools: bool,
    force_integer_mv: bool,
    seq_force_screen_content_tools: u8,
    seq_force_integer_mv: u8,
) -> WriteResult<()> {
    writer.draft(|w| {
        if seq_force_screen_content_tools == SELECT_SCREEN_CONTENT_TOOLS {
            w.write_flag(allow_screen_content_tools)?;
        } else {
            reject_fh(
                allow_screen_content_tools != (seq_force_screen_content_tools != 0),
                "allow_screen_content_tools",
            )?;
        }
        if allow_screen_content_tools && seq_force_integer_mv == SELECT_INTEGER_MV {
            w.write_flag(force_integer_mv)
        } else {
            reject_fh(
                force_integer_mv != (allow_screen_content_tools && seq_force_integer_mv != 0),
                "force_integer_mv",
            )
        }
    })
}

/// Writes `intrabc_params()` (AV2 v1.0.0 § 5.18.3.4), the inverse of `parse_intrabc_params_full`.
///
/// # Errors
/// Returns [`WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_intrabc_params(
    writer: &mut BitWriter,
    params: &IntrabcParams,
    frame_is_intra: bool,
    allow_frame_max_bvp_drl_bits: bool,
) -> WriteResult<()> {
    writer.draft(|w| {
        let missing = |what| WriteError::NonCanonicalFrameHeader { what };
        w.write_flag(params.allow_intrabc)?;
        if params.allow_intrabc && frame_is_intra {
            let global = params
                .allow_global_intrabc
                .ok_or_else(|| missing("allow_global_intrabc"))?;
            w.write_flag(global)?;
            if global {
                let local = params
                    .allow_local_intrabc
                    .ok_or_else(|| missing("allow_local_intrabc"))?;
                w.write_flag(local)?;
            } else {
                reject_fh(params.allow_local_intrabc.is_some(), "allow_local_intrabc")?;
            }
        } else {
            reject_fh(
                params.allow_global_intrabc.is_some(),
                "allow_global_intrabc",
            )?;
            reject_fh(params.allow_local_intrabc.is_some(), "allow_local_intrabc")?;
        }
        if params.allow_intrabc && allow_frame_max_bvp_drl_bits {
            let change = params
                .change_bvp_drl
                .ok_or_else(|| missing("change_bvp_drl"))?;
            w.write_flag(change)?;
            if change {
                let raw = params
                    .max_bvp_drl_bits_minus_1
                    .ok_or_else(|| missing("max_bvp_drl_bits_minus_1"))?;
                w.write_ns(raw, 2)?;
            } else {
                reject_fh(
                    params.max_bvp_drl_bits_minus_1.is_some(),
                    "max_bvp_drl_bits_minus_1",
                )?;
            }
        } else {
            reject_fh(params.change_bvp_drl.is_some(), "change_bvp_drl")?;
            reject_fh(
                params.max_bvp_drl_bits_minus_1.is_some(),
                "max_bvp_drl_bits_minus_1",
            )?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use splot_core::bitio::BitReader;
    use splot_core::headers::frame::{
        parse_frame_size, parse_intrabc_params_full, parse_screen_content_params_full,
    };
    use splot_core::span::ByteOffset;
    const SELECT_SCC: u8 = SELECT_SCREEN_CONTENT_TOOLS;
    const SELECT_IMV: u8 = SELECT_INTEGER_MV;
    fn roundtrip_frame_size(
        size: FrameSize,
        override_flag: bool,
        w_bits: u32,
        h_bits: u32,
        default_dims: Option<(u32, u32)>,
    ) {
        let mut writer = BitWriter::new();
        write_frame_size(
            &mut writer,
            &size,
            override_flag,
            w_bits,
            h_bits,
            default_dims,
        )
        .unwrap();
        let bytes = writer.into_bytes();
        let mut reader = BitReader::new(&bytes, ByteOffset::new(0));
        let parsed = parse_frame_size(&mut reader, override_flag, w_bits, h_bits, default_dims)
            .unwrap()
            .expect("size present");
        assert_eq!(parsed, size);
    }
    #[test]
    fn frame_size_override_round_trips() {
        roundtrip_frame_size(FrameSize::new(1920, 1080), true, 12, 12, None);
        roundtrip_frame_size(FrameSize::new(1, 1), true, 1, 1, None);
        roundtrip_frame_size(FrameSize::new(65536, 65536), true, 16, 16, Some((1, 1)));
    }
    #[test]
    fn frame_size_non_override_writes_no_bits() {
        let mut writer = BitWriter::new();
        write_frame_size(
            &mut writer,
            &FrameSize::new(640, 480),
            false,
            12,
            12,
            Some((640, 480)),
        )
        .unwrap();
        assert_eq!(writer.bit_len(), 0);
        roundtrip_frame_size(FrameSize::new(640, 480), false, 12, 12, Some((640, 480)));
    }
    #[test]
    fn frame_size_override_too_wide_rejected() {
        let mut writer = BitWriter::new();
        let err = write_frame_size(&mut writer, &FrameSize::new(4097, 1), true, 12, 12, None)
            .unwrap_err();
        assert_eq!(
            err,
            WriteError::ValueTooWide {
                value: 4096,
                width_bits: 12
            }
        );
        assert_eq!(writer.bit_len(), 0);
    }
    #[test]
    fn frame_size_overwide_height_bits_rejected_before_any_bit() {
        let mut writer = BitWriter::new();
        let err =
            write_frame_size(&mut writer, &FrameSize::new(2, 2), true, 12, 33, None).unwrap_err();
        assert_eq!(
            err,
            WriteError::BitWidthTooLarge {
                requested: 33,
                max: 32
            }
        );
        assert_eq!(writer.bit_len(), 0);
    }
    #[test]
    fn frame_size_zero_dimension_rejected() {
        let mut writer = BitWriter::new();
        let err =
            write_frame_size(&mut writer, &FrameSize::new(0, 1), true, 12, 12, None).unwrap_err();
        assert_eq!(
            err,
            WriteError::NonCanonicalFrameHeader { what: "frame_size" }
        );
        assert_eq!(writer.bit_len(), 0);
    }
    #[test]
    fn frame_size_non_override_mismatch_rejected() {
        let mut writer = BitWriter::new();
        let err = write_frame_size(
            &mut writer,
            &FrameSize::new(640, 480),
            false,
            12,
            12,
            Some((1, 1)),
        )
        .unwrap_err();
        assert_eq!(
            err,
            WriteError::NonCanonicalFrameHeader { what: "frame_size" }
        );
        assert_eq!(writer.bit_len(), 0);
    }
    fn roundtrip_scc(allow: bool, imv: bool, seq_scc: u8, seq_imv: u8) {
        let mut writer = BitWriter::new();
        write_screen_content_params(&mut writer, allow, imv, seq_scc, seq_imv).unwrap();
        let bytes = writer.into_bytes();
        let mut reader = BitReader::new(&bytes, ByteOffset::new(0));
        let parsed = parse_screen_content_params_full(&mut reader, seq_scc, seq_imv).unwrap();
        assert_eq!(parsed.allow_screen_content_tools, allow);
        assert_eq!(parsed.force_integer_mv, imv);
    }
    #[test]
    fn scc_select_both_round_trips() {
        roundtrip_scc(true, true, SELECT_SCC, SELECT_IMV);
        roundtrip_scc(true, false, SELECT_SCC, SELECT_IMV);
        roundtrip_scc(false, false, SELECT_SCC, SELECT_IMV);
    }
    #[test]
    fn scc_forced_round_trips() {
        roundtrip_scc(false, false, 0, 0);
        roundtrip_scc(true, true, 1, 1);
    }
    #[test]
    fn scc_inferred_allow_mismatch_rejected() {
        let mut writer = BitWriter::new();
        let err = write_screen_content_params(&mut writer, true, false, 0, 0).unwrap_err();
        assert_eq!(
            err,
            WriteError::NonCanonicalFrameHeader {
                what: "allow_screen_content_tools"
            }
        );
        assert_eq!(writer.bit_len(), 0);
    }
    #[test]
    fn scc_inferred_imv_mismatch_rejected() {
        let mut writer = BitWriter::new();
        let err = write_screen_content_params(&mut writer, true, true, SELECT_SCC, 0).unwrap_err();
        assert_eq!(
            err,
            WriteError::NonCanonicalFrameHeader {
                what: "force_integer_mv"
            }
        );
        assert_eq!(writer.bit_len(), 0);
    }
    fn roundtrip_intrabc(p: IntrabcParams, intra: bool, drl: bool) {
        let mut writer = BitWriter::new();
        write_intrabc_params(&mut writer, &p, intra, drl).unwrap();
        let bytes = writer.into_bytes();
        let mut reader = BitReader::new(&bytes, ByteOffset::new(0));
        let parsed = parse_intrabc_params_full(&mut reader, intra, drl).unwrap();
        assert_eq!(parsed, p);
    }
    #[test]
    fn intrabc_disallowed_round_trips() {
        roundtrip_intrabc(
            IntrabcParams {
                allow_intrabc: false,
                allow_global_intrabc: None,
                allow_local_intrabc: None,
                change_bvp_drl: None,
                max_bvp_drl_bits_minus_1: None,
            },
            true,
            true,
        );
    }
    #[test]
    fn intrabc_all_branches_round_trip() {
        roundtrip_intrabc(
            IntrabcParams {
                allow_intrabc: true,
                allow_global_intrabc: Some(true),
                allow_local_intrabc: Some(false),
                change_bvp_drl: Some(true),
                max_bvp_drl_bits_minus_1: Some(1),
            },
            true,
            true,
        );
        roundtrip_intrabc(
            IntrabcParams {
                allow_intrabc: true,
                allow_global_intrabc: Some(false),
                allow_local_intrabc: None,
                change_bvp_drl: Some(false),
                max_bvp_drl_bits_minus_1: None,
            },
            true,
            true,
        );
        roundtrip_intrabc(
            IntrabcParams {
                allow_intrabc: true,
                allow_global_intrabc: None,
                allow_local_intrabc: None,
                change_bvp_drl: None,
                max_bvp_drl_bits_minus_1: None,
            },
            false,
            false,
        );
    }
    fn base_intrabc() -> IntrabcParams {
        IntrabcParams {
            allow_intrabc: true,
            allow_global_intrabc: Some(false),
            allow_local_intrabc: None,
            change_bvp_drl: Some(false),
            max_bvp_drl_bits_minus_1: None,
        }
    }
    fn assert_intrabc_rejected(p: IntrabcParams, intra: bool, drl: bool, what: &'static str) {
        let mut writer = BitWriter::new();
        let err = write_intrabc_params(&mut writer, &p, intra, drl).unwrap_err();
        assert_eq!(err, WriteError::NonCanonicalFrameHeader { what });
        assert_eq!(writer.bit_len(), 0);
    }
    #[test]
    fn intrabc_global_present_without_gate_rejected() {
        let mut p = base_intrabc();
        p.change_bvp_drl = None;
        assert_intrabc_rejected(p, false, false, "allow_global_intrabc");
    }
    #[test]
    fn intrabc_local_present_without_global_rejected() {
        let mut p = base_intrabc();
        p.allow_local_intrabc = Some(true); // global is Some(false) -> local must be None
        assert_intrabc_rejected(p, true, true, "allow_local_intrabc");
    }
    #[test]
    fn intrabc_change_present_without_gate_rejected() {
        let p = base_intrabc();
        assert_intrabc_rejected(p, true, false, "change_bvp_drl");
    }
    #[test]
    fn intrabc_max_out_of_ns_domain_rejected() {
        let p = IntrabcParams {
            allow_intrabc: true,
            allow_global_intrabc: Some(false),
            allow_local_intrabc: None,
            change_bvp_drl: Some(true),
            max_bvp_drl_bits_minus_1: Some(2), // ns(2) domain is {0, 1}
        };
        let mut writer = BitWriter::new();
        let err = write_intrabc_params(&mut writer, &p, true, true).unwrap_err();
        assert_eq!(
            err,
            WriteError::ValueOutOfRange {
                descriptor: "ns",
                value: 2
            }
        );
        assert_eq!(writer.bit_len(), 0);
    }
}

#[cfg(test)]
mod proptests {
    use super::*;
    use proptest::prelude::*;
    use splot_core::bitio::BitReader;
    use splot_core::headers::frame::{
        parse_frame_size, parse_intrabc_params_full, parse_screen_content_params_full,
    };
    use splot_core::span::ByteOffset;
    fn pack(bits: &[bool]) -> Vec<u8> {
        crate::write::test_bits::Bits::pack_padded(bits, 4)
    }
    proptest! {
        #[test]
        fn frame_size_round_trips(
            override_flag in any::<bool>(),
            w_bits in 1u32..=16,
            h_bits in 1u32..=16,
            bits in proptest::collection::vec(any::<bool>(), 0..40),
            dw in 1u32..=4096,
            dh in 1u32..=4096,
        ) {
            let packed = pack(&bits);
            let default_dims = Some((dw, dh));
            let mut reader = BitReader::new(&packed, ByteOffset::new(0));
            if let Ok(Some(size)) =
                parse_frame_size(&mut reader, override_flag, w_bits, h_bits, default_dims)
            {
                let mut writer = BitWriter::new();
                write_frame_size(&mut writer, &size, override_flag, w_bits, h_bits, default_dims)
                    .unwrap();
                let written = writer.into_bytes();
                let mut reparse = BitReader::new(&written, ByteOffset::new(0));
                let reparsed =
                    parse_frame_size(&mut reparse, override_flag, w_bits, h_bits, default_dims)
                        .unwrap()
                        .unwrap();
                prop_assert_eq!(reparsed, size);
            }
        }
        #[test]
        fn scc_round_trips(
            seq_scc in 0u8..=2,
            seq_imv in 0u8..=2,
            bits in proptest::collection::vec(any::<bool>(), 0..8),
        ) {
            let packed = pack(&bits);
            let mut reader = BitReader::new(&packed, ByteOffset::new(0));
            if let Ok(scc) = parse_screen_content_params_full(&mut reader, seq_scc, seq_imv) {
                let mut writer = BitWriter::new();
                write_screen_content_params(
                    &mut writer,
                    scc.allow_screen_content_tools,
                    scc.force_integer_mv,
                    seq_scc,
                    seq_imv,
                )
                .unwrap();
                let written = writer.into_bytes();
                let mut reparse = BitReader::new(&written, ByteOffset::new(0));
                let reparsed =
                    parse_screen_content_params_full(&mut reparse, seq_scc, seq_imv).unwrap();
                prop_assert_eq!(reparsed, scc);
            }
        }
        #[test]
        fn intrabc_round_trips(
            intra in any::<bool>(),
            drl in any::<bool>(),
            bits in proptest::collection::vec(any::<bool>(), 0..8),
        ) {
            let packed = pack(&bits);
            let mut reader = BitReader::new(&packed, ByteOffset::new(0));
            if let Ok(p) = parse_intrabc_params_full(&mut reader, intra, drl) {
                let mut writer = BitWriter::new();
                write_intrabc_params(&mut writer, &p, intra, drl).unwrap();
                let written = writer.into_bytes();
                let mut reparse = BitReader::new(&written, ByteOffset::new(0));
                let reparsed = parse_intrabc_params_full(&mut reparse, intra, drl).unwrap();
                prop_assert_eq!(reparsed, p);
            }
        }
    }
}
