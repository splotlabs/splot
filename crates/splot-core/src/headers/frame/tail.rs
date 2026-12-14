// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 § 5.18.2 intra coding-mode and film-grain tail after CCSO.

use crate::bitio::BitReader;
use crate::error::Result;
use crate::syntax::{SyntaxObserver, SyntaxReader};
pub_enums! {
    /// Transform mode (`TxMode`, AV2 § 5.18.8.1).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[non_exhaustive]
    pub enum TxMode { Only4x4, Largest, Select }
}
enum_labels! {
    /// Returns a stable snake-case label for tools and JSON output.
    TxMode.label { Self::Only4x4 => "only_4x4", Self::Largest => "tx_mode_largest", Self::Select => "tx_mode_select" }
}
pub_structs! {
    /// Parsed `film_grain_config()` (AV2 § 5.18.10.1).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
    pub struct FilmGrainConfig {
        pub apply_grain: bool,
        #[serde(skip_serializing_if = "Option::is_none")] pub fgm_id: Option<u8>,
        #[serde(skip_serializing_if = "Option::is_none")] pub grain_seed: Option<u16>,
    }
    /// Parsed § 5.18.2 intra-tail structures.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct FrameHeaderTail {
        pub tx_mode: TxMode, pub reference_select: bool, pub skip_mode_present: bool,
        pub allow_bawp: bool, pub allow_warpmv_mode: bool, pub reduced_tx_set: u8,
        pub use_global_motion: bool, pub film_grain: FilmGrainConfig,
    }
    /// Sequence/frame inputs consumed by the § 5.18.2 intra tail.
    #[derive(Debug, Clone, Copy)]
    pub struct FrameTailInput {
        pub coded_lossless: bool, pub film_grain_params_present: bool,
        pub single_picture_header_flag: bool, pub immediate_output_frame: bool,
        pub implicit_output_frame: bool,
    }
}
noop_parsers! {
    /// Reads `read_tx_mode()` (AV2 § 5.18.8.1).
    read_tx_mode(coded_lossless: bool) -> TxMode => read_tx_mode_with_reader;
}
pub(crate) fn read_tx_mode_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    coded_lossless: bool,
) -> Result<TxMode> {
    sr.in_struct("read_tx_mode", Some("5.18.8.1"), |sr| {
        if coded_lossless {
            sr.inferred_bool("tx_mode_select", "CodedLossless", false);
            Ok(TxMode::Only4x4)
        } else if sr.read_flag("tx_mode_select")? {
            Ok(TxMode::Select)
        } else {
            Ok(TxMode::Largest)
        }
    })
}
/// Parses `film_grain_config()` (AV2 § 5.18.10.1).
///
/// # Errors
/// Returns [`Error::UnexpectedEof`](crate::error::Error::UnexpectedEof) on truncation.
pub fn parse_film_grain_config(
    reader: &mut BitReader<'_>,
    input: &FrameTailInput,
) -> Result<FilmGrainConfig> {
    SyntaxReader::with_noop(reader, |sr| parse_film_grain_config_with_reader(sr, *input))
}
pub(crate) fn parse_film_grain_config_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    input: FrameTailInput,
) -> Result<FilmGrainConfig> {
    sr.in_struct("film_grain_config", Some("5.18.10.1"), |sr| {
        let apply_grain = if !input.film_grain_params_present
            || (!input.immediate_output_frame && !input.implicit_output_frame)
        {
            sr.inferred_bool(
                "apply_grain",
                "!film_grain_params_present || (!immediate_output_frame && !implicit_output_frame)",
                false,
            );
            false
        } else {
            sr.read_flag_or(
                !input.single_picture_header_flag,
                "apply_grain",
                "single_picture_header_flag",
                true,
            )?
        };
        let (fgm_id, grain_seed) = if apply_grain {
            (
                Some(sr.read_bits_u8("fgm_id", 3)?),
                Some(sr.read_bits("grain_seed", 16)? as u16),
            )
        } else {
            sr.absents("!apply_grain", &["fgm_id", "grain_seed"]);
            (None, None)
        };
        Ok(FilmGrainConfig {
            apply_grain,
            fgm_id,
            grain_seed,
        })
    })
}
/// Parses the full § 5.18.2 intra tail after `ccso_params()`.
///
/// # Errors
/// Returns [`Error::UnexpectedEof`](crate::error::Error::UnexpectedEof) on truncation.
pub fn parse_intra_tail(
    reader: &mut BitReader<'_>,
    input: &FrameTailInput,
) -> Result<FrameHeaderTail> {
    SyntaxReader::with_noop(reader, |sr| parse_intra_tail_with_reader(sr, *input))
}
pub(crate) fn parse_intra_tail_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
    input: FrameTailInput,
) -> Result<FrameHeaderTail> {
    Ok(FrameHeaderTail {
        tx_mode: read_tx_mode_with_reader(sr, input.coded_lossless)?,
        reference_select: false,
        skip_mode_present: false,
        allow_bawp: false,
        allow_warpmv_mode: false,
        reduced_tx_set: sr.read_bits_u8("reduced_tx_set", 2)?,
        use_global_motion: false,
        film_grain: parse_film_grain_config_with_reader(sr, input)?,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;
    use crate::test_bits::{bits_bytes, reader_at_zero, tbits};
    fn base_input() -> FrameTailInput {
        FrameTailInput {
            coded_lossless: false,
            film_grain_params_present: true,
            single_picture_header_flag: false,
            immediate_output_frame: true,
            implicit_output_frame: false,
        }
    }
    #[test]
    fn read_tx_mode_lossless_reads_no_bits() {
        let mut r = reader_at_zero(&[]);
        assert_eq!(read_tx_mode(&mut r, true).unwrap(), TxMode::Only4x4);
        assert_eq!(r.consumed_bits(), 0);
    }
    #[test]
    fn read_tx_mode_select_and_largest() {
        for (bit, exp) in [(1, TxMode::Select), (0, TxMode::Largest)] {
            let d = bits_bytes(|b| {
                b.bit(bit);
            });
            let mut r = reader_at_zero(&d);
            assert_eq!(
                (read_tx_mode(&mut r, false).unwrap(), r.consumed_bits()),
                (exp, 1)
            );
        }
        assert!(matches!(
            read_tx_mode(&mut reader_at_zero(&[]), false),
            Err(Error::UnexpectedEof { .. })
        ));
    }
    #[test]
    fn film_grain_config_single_picture_infers_apply_grain_one_then_reads_id_and_seed() {
        let input = FrameTailInput {
            single_picture_header_flag: true,
            ..base_input()
        };
        let d = bits_bytes(|b| {
            tbits! { b; f(5, 3), f(0xBEEF, 16) }
        });
        let mut r = reader_at_zero(&d);
        let fg = parse_film_grain_config(&mut r, &input).unwrap();
        assert_eq!(
            (fg.apply_grain, fg.fgm_id, fg.grain_seed, r.consumed_bits()),
            (true, Some(5), Some(0xBEEF), 19)
        );
    }
    #[test]
    fn film_grain_config_reads_apply_grain_bit_then_fields() {
        let d = bits_bytes(|b| {
            tbits! { b; bit(1), f(2, 3), f(0x1234, 16) }
        });
        let mut r = reader_at_zero(&d);
        let fg = parse_film_grain_config(&mut r, &base_input()).unwrap();
        assert_eq!(
            (fg.apply_grain, fg.fgm_id, fg.grain_seed, r.consumed_bits()),
            (true, Some(2), Some(0x1234), 20)
        );
    }
    #[test]
    fn parse_intra_tail_full_lossy_with_grain() {
        let d = bits_bytes(|b| {
            tbits! { b; bit(1), f(2, 2), bit(1), f(7, 3), f(0xABCD, 16) }
        });
        let mut r = reader_at_zero(&d);
        let tail = parse_intra_tail(&mut r, &base_input()).unwrap();
        assert_eq!(
            tail,
            FrameHeaderTail {
                tx_mode: TxMode::Select,
                reference_select: false,
                skip_mode_present: false,
                allow_bawp: false,
                allow_warpmv_mode: false,
                reduced_tx_set: 2,
                use_global_motion: false,
                film_grain: FilmGrainConfig {
                    apply_grain: true,
                    fgm_id: Some(7),
                    grain_seed: Some(0xABCD),
                },
            }
        );
        assert_eq!(r.consumed_bits(), 23);
    }
    #[test]
    fn film_grain_and_tail_edge_cases() {
        for (input, data, exp_bits) in [
            (
                FrameTailInput {
                    film_grain_params_present: false,
                    ..base_input()
                },
                vec![],
                0,
            ),
            (
                FrameTailInput {
                    immediate_output_frame: false,
                    ..base_input()
                },
                vec![],
                0,
            ),
            (
                base_input(),
                bits_bytes(|b| {
                    b.bit(0);
                }),
                1,
            ),
        ] {
            let mut r = reader_at_zero(&data);
            let fg = parse_film_grain_config(&mut r, &input).unwrap();
            assert_eq!(
                (fg.apply_grain, fg.fgm_id, fg.grain_seed, r.consumed_bits()),
                (false, None, None, exp_bits)
            );
        }
        let trunc = bits_bytes(|b| {
            tbits! { b; bit(1), f(0, 3), f(0, 8) }
        });
        assert!(matches!(
            parse_film_grain_config(&mut reader_at_zero(&trunc), &base_input()),
            Err(Error::UnexpectedEof { .. })
        ));
        let lossless = FrameTailInput {
            coded_lossless: true,
            film_grain_params_present: false,
            ..base_input()
        };
        let d = bits_bytes(|b| {
            b.f(0, 2);
        });
        let mut r = reader_at_zero(&d);
        let t = parse_intra_tail(&mut r, &lossless).unwrap();
        assert_eq!(
            (
                t.tx_mode,
                t.reduced_tx_set,
                t.film_grain.apply_grain,
                r.consumed_bits()
            ),
            (TxMode::Only4x4, 0, false, 2)
        );
        for inp in [base_input(), lossless] {
            assert!(matches!(
                parse_intra_tail(&mut reader_at_zero(&[]), &inp),
                Err(Error::UnexpectedEof { .. })
            ));
        }
    }
}
#[cfg(test)]
mod proptests {
    use super::*;
    use crate::test_bits::reader_at_zero;
    use proptest::prelude::*;
    proptest! {
        #[test]
        fn parse_intra_tail_never_panics(
            data in proptest::collection::vec(any::<u8>(), 0..32),
            flags in any::<(bool, bool, bool, bool, bool)>(),
        ) {
            let (coded_lossless, film_grain_params_present, single_picture_header_flag, immediate_output_frame, implicit_output_frame) = flags;
            let input = FrameTailInput {
                coded_lossless, film_grain_params_present, single_picture_header_flag, immediate_output_frame, implicit_output_frame,
            };
            let _ = parse_intra_tail(&mut reader_at_zero(&data), &input);
        }
    }
}
