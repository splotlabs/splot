// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Frame-configuration helpers for the frame-header core parser (AV2 § 5.18.3).

#[cfg(any(test, feature = "bitstream-writer"))]
use crate::bitio::BitReader;
use crate::error::Result;
use crate::syntax::{SyntaxObserver, SyntaxReader};
const SELECT_SCREEN_CONTENT_TOOLS: u8 = 2;
const SELECT_INTEGER_MV: u8 = 2;
pub_structs! {
    /// Flags derived by `screen_content_params()` (AV2 § 5.18.3.3).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[doc(hidden)]
    pub struct ScreenContentParams {
        pub allow_screen_content_tools: bool, pub force_integer_mv: bool,
    }
    /// Fields read by `intrabc_params()` (AV2 § 5.18.3.4).
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    #[expect(missing_docs, reason = "the fields are syntax elements of § 5.18.3.4")]
    pub struct IntrabcParams {
        pub allow_intrabc: bool, pub allow_global_intrabc: Option<bool>,
        pub allow_local_intrabc: Option<bool>, pub change_bvp_drl: Option<bool>,
        pub max_bvp_drl_bits_minus_1: Option<u32>,
    }
}
#[cfg(any(test, feature = "bitstream-writer"))]
#[doc(hidden)]
pub fn parse_screen_content_params_full(
    reader: &mut BitReader<'_>,
    seq_force_screen_content_tools: u8,
    seq_force_integer_mv: u8,
) -> Result<ScreenContentParams> {
    SyntaxReader::with_noop(reader, |sr| {
        parse_screen_content_params_with_reader(
            sr,
            seq_force_screen_content_tools,
            seq_force_integer_mv,
        )
    })
}
pub(crate) fn parse_screen_content_params_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    seq_force_screen_content_tools: u8,
    seq_force_integer_mv: u8,
) -> Result<ScreenContentParams> {
    sr.in_struct("screen_content_params", Some("5.18.3.3"), |sr| {
        let allow_screen_content_tools = sr.read_flag_or(
            seq_force_screen_content_tools == SELECT_SCREEN_CONTENT_TOOLS,
            "allow_screen_content_tools",
            "seq_force_screen_content_tools != SELECT_SCREEN_CONTENT_TOOLS",
            seq_force_screen_content_tools != 0,
        )?;
        let force_integer_mv = if allow_screen_content_tools {
            sr.read_flag_or(
                seq_force_integer_mv == SELECT_INTEGER_MV,
                "force_integer_mv",
                "seq_force_integer_mv != SELECT_INTEGER_MV",
                seq_force_integer_mv != 0,
            )?
        } else {
            sr.inferred_bool("force_integer_mv", "!allow_screen_content_tools", false);
            false
        };
        Ok(ScreenContentParams {
            allow_screen_content_tools,
            force_integer_mv,
        })
    })
}
#[cfg(any(test, feature = "bitstream-writer"))]
#[doc(hidden)]
pub fn parse_intrabc_params_full(
    reader: &mut BitReader<'_>,
    frame_is_intra: bool,
    allow_frame_max_bvp_drl_bits: bool,
) -> Result<IntrabcParams> {
    SyntaxReader::with_noop(reader, |sr| {
        parse_intrabc_params_with_reader(sr, frame_is_intra, allow_frame_max_bvp_drl_bits)
    })
}
pub(crate) fn parse_intrabc_params_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    frame_is_intra: bool,
    allow_frame_max_bvp_drl_bits: bool,
) -> Result<IntrabcParams> {
    sr.in_struct("intrabc_params", Some("5.18.3.4"), |sr| {
        let mut params = IntrabcParams {
            allow_intrabc: sr.read_flag("allow_intrabc")?,
            ..IntrabcParams::default()
        };
        if params.allow_intrabc {
            if frame_is_intra {
                let global = sr.read_flag("allow_global_intrabc")?;
                params.allow_global_intrabc = Some(global);
                if global {
                    params.allow_local_intrabc = Some(sr.read_flag("allow_local_intrabc")?);
                } else {
                    sr.inferred_bool("allow_local_intrabc", "!allow_global_intrabc", true);
                }
            }
            if allow_frame_max_bvp_drl_bits {
                let change = sr.read_flag("change_bvp_drl")?;
                params.change_bvp_drl = Some(change);
                params.max_bvp_drl_bits_minus_1 =
                    sr.read_if(change, |sr| sr.read_ns("max_bvp_drl_bits_minus_1", 2))?;
            }
        }
        Ok(params)
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;
    use crate::test_bits::{bits_bytes, reader_at_zero};
    #[test]
    fn screen_content_and_intrabc_cases() {
        for (raw, f_scc, f_imv, exp_allow, exp_bits) in [
            ("", 0, 0, false, 0),
            (
                "11",
                SELECT_SCREEN_CONTENT_TOOLS,
                SELECT_INTEGER_MV,
                true,
                2,
            ),
            (
                "0",
                SELECT_SCREEN_CONTENT_TOOLS,
                SELECT_INTEGER_MV,
                false,
                1,
            ),
        ] {
            let d = bits_bytes(|b| b.raw(raw));
            let mut r = reader_at_zero(&d);
            let p = parse_screen_content_params_full(&mut r, f_scc, f_imv).unwrap();
            assert_eq!(
                (p.allow_screen_content_tools, r.consumed_bits()),
                (exp_allow, exp_bits)
            );
        }
        for (raw, intra, drl, exp, exp_bits) in [
            ("0", true, false, IntrabcParams::default(), 1),
            (
                "110",
                true,
                false,
                IntrabcParams {
                    allow_intrabc: true,
                    allow_global_intrabc: Some(true),
                    allow_local_intrabc: Some(false),
                    ..IntrabcParams::default()
                },
                3,
            ),
            (
                "1010",
                true,
                true,
                IntrabcParams {
                    allow_intrabc: true,
                    allow_global_intrabc: Some(false),
                    change_bvp_drl: Some(true),
                    max_bvp_drl_bits_minus_1: Some(0),
                    ..IntrabcParams::default()
                },
                4,
            ),
            (
                "11010",
                true,
                true,
                IntrabcParams {
                    allow_intrabc: true,
                    allow_global_intrabc: Some(true),
                    allow_local_intrabc: Some(false),
                    change_bvp_drl: Some(true),
                    max_bvp_drl_bits_minus_1: Some(0),
                },
                5,
            ),
            (
                "10",
                true,
                false,
                IntrabcParams {
                    allow_intrabc: true,
                    allow_global_intrabc: Some(false),
                    ..IntrabcParams::default()
                },
                2,
            ),
        ] {
            let d = bits_bytes(|b| b.raw(raw));
            let mut r = reader_at_zero(&d);
            assert_eq!(
                (
                    parse_intrabc_params_full(&mut r, intra, drl).unwrap(),
                    r.consumed_bits()
                ),
                (exp, exp_bits)
            );
        }
        assert!(matches!(
            parse_intrabc_params_full(&mut reader_at_zero(&[]), true, false),
            Err(Error::UnexpectedEof { .. })
        ));
    }
}
