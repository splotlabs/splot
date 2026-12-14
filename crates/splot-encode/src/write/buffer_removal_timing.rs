// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! The `buffer_removal_timing_obu()` writer (AV2 v1.0.0 § 5.12, `docs/spec/av2/1.0.0/05-syntax-structures.md#s-5-12`) — the inverse of [`splot_core::headers::buffer_removal_timing::parse_buffer_removal_timing`].

#[cfg(test)]
use crate::write::guard::WriteError;
use crate::write::guard::{WriteResult, reject_brt};
use splot_core::headers::buffer_removal_timing::BufferRemovalTiming;
use splot_core::write::BitWriter;

const BR_OPS_ID_BITS: u32 = 4;
const BR_OPS_COUNT_BITS: u32 = 3;
const BR_TIME_RG_ORDER: u32 = 4;

/// Writes a `buffer_removal_timing_obu()` body (AV2 v1.0.0 § 5.12), the inverse of [`splot_core::headers::buffer_removal_timing::parse_buffer_removal_timing`]. The OBU header and the `trailing_bits()` tail are the dispatch's job ([`crate::write::write_complete_obu`]); this writes the typed body only.
///
/// # Errors
/// Returns [`crate::write::WriteError`] if the model is non-canonical or a field is out of range.
pub fn write_buffer_removal_timing(
    writer: &mut BitWriter,
    brt: &BufferRemovalTiming,
) -> WriteResult<()> {
    writer.draft_aligned(|writer| {
        match brt {
            BufferRemovalTiming::ExtendedLayer { br_time } => {
                writer.write_bit(0)?;
                writer.write_rg(*br_time, BR_TIME_RG_ORDER)?;
            }
            BufferRemovalTiming::OperatingPointSet {
                br_ops_id,
                br_ops_cnt,
                op_times,
            } => {
                reject_brt(op_times.len() != usize::from(*br_ops_cnt), "op_count")?;
                writer.write_bit(1)?;
                writer.write_bits_u8(*br_ops_id, BR_OPS_ID_BITS)?;
                writer.write_bits_u8(*br_ops_cnt, BR_OPS_COUNT_BITS)?;
                for (i, op) in op_times.iter().enumerate() {
                    reject_brt(usize::from(op.index) != i, "op_index")?;
                    reject_brt(
                        op.decoder_model_present != op.br_time_op.is_some(),
                        "op_decoder_model_flag",
                    )?;
                    writer.write_flag(op.decoder_model_present)?;
                    if let Some(br_time_op) = op.br_time_op {
                        writer.write_rg(br_time_op, BR_TIME_RG_ORDER)?;
                    }
                }
            }
            _ => return Err(crate::write::guard::err_brt("variant")),
        }
        Ok(())
    })
}

#[cfg(test)]
#[path = "buffer_removal_timing_tests.rs"]
mod tests;
