// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 buffer removal timing OBU syntax model (AV2 v1.0.0 § 5.12).

use crate::error::Result;
use crate::syntax::{SyntaxObserver, SyntaxReader};
pub_enums! {
    /// Parsed `buffer_removal_timing_obu()` syntax (AV2 § 5.12).
    #[derive(Debug, Clone, PartialEq, Eq)]
    #[non_exhaustive]
    pub enum BufferRemovalTiming {
        /// One time for the extended layer of the OBU: `br_ops_dependent_flag` is 0.
        ExtendedLayer {
            /// Removal time in decoding clock ticks.
            br_time: u32,
        },
        /// Times for the operating points of a set: `br_ops_dependent_flag` is 1.
        OperatingPointSet {
            /// `ops_id` of the set.
            br_ops_id: u8,
            /// Number of operating points in the set.
            br_ops_cnt: u8,
            /// One entry for each operating point.
            op_times: Vec<BufferRemovalOpTiming>,
        },
    }
}
pub_structs! {
    /// Per-operating-point entry of an OPS-dependent buffer removal timing OBU (AV2 § 5.12).
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct BufferRemovalOpTiming {
        /// Index of the operating point in the set.
        pub index: u8,
        /// `br_decoder_model_present_op_flag`.
        pub decoder_model_present: bool,
        /// Removal time in decoding clock ticks; `None` without a decoder model.
        pub br_time_op: Option<u32>,
    }
}
impl BufferRemovalTiming {
    /// Returns `true` for the OPS-dependent form (`br_ops_dependent_flag == 1`).
    pub fn is_ops_dependent(&self) -> bool {
        matches!(self, Self::OperatingPointSet { .. })
    }
    /// Returns `(br_ops_id, br_ops_cnt)` for the OPS-dependent form, else `None`.
    pub fn ops_reference(&self) -> Option<(u8, u8)> {
        match self {
            Self::OperatingPointSet {
                br_ops_id,
                br_ops_cnt,
                ..
            } => Some((*br_ops_id, *br_ops_cnt)),
            Self::ExtendedLayer { .. } => None,
        }
    }
    /// Returns `br_time` for the extended-layer form, else `None`.
    pub fn extended_layer_time(&self) -> Option<u32> {
        match self {
            Self::ExtendedLayer { br_time } => Some(*br_time),
            Self::OperatingPointSet { .. } => None,
        }
    }
    /// Returns the per-operating-point timing entries (empty for extended-layer form).
    pub fn op_timings(&self) -> &[BufferRemovalOpTiming] {
        match self {
            Self::OperatingPointSet { op_times, .. } => op_times,
            Self::ExtendedLayer { .. } => &[],
        }
    }
}
noop_parsers! {
    /// Parses a `buffer_removal_timing_obu()` (AV2 § 5.12).
    parse_buffer_removal_timing() -> BufferRemovalTiming => parse_buffer_removal_timing_with_reader;
}
pub(crate) fn parse_buffer_removal_timing_with_reader<O: SyntaxObserver>(
    sr: &mut SyntaxReader<'_, '_, O>,
) -> Result<BufferRemovalTiming> {
    sr.in_struct("buffer_removal_timing_obu", Some("5.12"), |sr| {
        if sr.read_flag("br_ops_dependent_flag")? {
            let br_ops_id = sr.read_bits_u8("br_ops_id", 4)?;
            let br_ops_cnt = sr.read_bits_u8("br_ops_cnt", 3)?;
            let op_times = sr.read_loop_vec("op", usize::from(br_ops_cnt), |sr, idx| {
                let decoder_model_present = sr.read_flag("br_decoder_model_present_op_flag")?;
                let br_time_op = if decoder_model_present {
                    Some(sr.read_rg("br_time_op", 4)?)
                } else {
                    sr.absent("br_time_op", "!br_decoder_model_present_op_flag");
                    None
                };
                Ok(BufferRemovalOpTiming {
                    index: idx as u8,
                    decoder_model_present,
                    br_time_op,
                })
            })?;
            sr.absent("br_time", "br_ops_dependent_flag");
            Ok(BufferRemovalTiming::OperatingPointSet {
                br_ops_id,
                br_ops_cnt,
                op_times,
            })
        } else {
            sr.absents("!br_ops_dependent_flag", &["br_ops_id", "br_ops_cnt"]);
            Ok(BufferRemovalTiming::ExtendedLayer {
                br_time: sr.read_rg("br_time", 4)?,
            })
        }
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_bits::{parse_bits, tbits};
    #[test]
    fn brt_cases_and_truncation() {
        let ext = parse_bits(
            |b| tbits! { b; bit(0), rg(42, 4) },
            parse_buffer_removal_timing,
        )
        .unwrap();
        assert_eq!(
            (ext.clone(), ext.is_ops_dependent()),
            (BufferRemovalTiming::ExtendedLayer { br_time: 42 }, false)
        );
        let ops = parse_bits(
            |b| tbits! { b; bit(1), f(3, 4), f(2, 3), bit(1), rg(7, 4), bit(0) },
            parse_buffer_removal_timing,
        )
        .unwrap();
        let BufferRemovalTiming::OperatingPointSet {
            br_ops_id,
            br_ops_cnt,
            op_times,
        } = ops
        else {
            panic!()
        };
        assert_eq!(
            (
                br_ops_id,
                br_ops_cnt,
                op_times.len(),
                op_times[0].decoder_model_present,
                op_times[0].br_time_op,
                op_times[1].decoder_model_present,
                op_times[1].br_time_op
            ),
            (3, 2, 2, true, Some(7), false, None)
        );
        assert!(
            parse_bits(
                |b| tbits! { b; bit(1), f(0, 4), f(1, 3) },
                parse_buffer_removal_timing
            )
            .is_err()
        );
    }
}
#[cfg(test)]
mod proptests {
    use super::*;
    use crate::test_bits::reader_at_zero;
    use proptest::prelude::*;
    proptest! {
        #[test]
        fn buffer_removal_timing_parser_never_panics(data in proptest::collection::vec(any::<u8>(), 0..128)) {
            let _ = parse_buffer_removal_timing(&mut reader_at_zero(&data));
        }
    }
}
