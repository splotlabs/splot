// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Planner-level `OBU_OPERATING_POINT_SET` selection and dependency closure.

use splot_core::annexb::ObuEnvelope;
use splot_core::bitio::BitReader;
use splot_core::headers::operating_point_set::{OperatingPointSet, parse_operating_point_set};
use splot_core::hls_state::ops::{
    MAX_OP_INDEX, MAX_OPS_ID, OpsStore, OpsViolation, resolve_entry_masks,
    validate_ops_semantics as validate_ops_core,
};
use splot_core::obu::finish_obu_payload;
use splot_core::span::ByteOffset;
use splot_core::types::{
    EmbeddedLayerId, ExtendedLayerId, GLOBAL_XLAYER_ID, ObuType, TemporalLayerId,
};

use super::stream_plan::{
    DecodeSourceIssue, EmbeddedLayerSelection, ExtendedLayerSelection, TemporalLayerSelection,
};
use crate::error::{DecodeError, Result};

/// Caller-selected operating point within an `OBU_OPERATING_POINT_SET` (§ 6.10).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OperatingPointSelection {
    /// Do not filter by `OBU_OPERATING_POINT_SET`; use explicit layer selections.
    #[default]
    None,
    /// Select operating point `op_index` (`0..=6`) from global OPS `ops_id` (`0..=15`).
    Global {
        /// `ops_id` (`0..=15`).
        ops_id: u8,
        /// Operating point index (`0..=6`, `< ops_cnt`).
        op_index: u8,
    },
    /// Select operating point `op_index` (`0..=6`) from local OPS `(xlayer_id, ops_id)`.
    Local {
        /// Extended layer carrying the local OPS (`0..=30`).
        xlayer_id: ExtendedLayerId,
        /// `ops_id` (`0..=15`).
        ops_id: u8,
        /// Operating point index (`0..=6`, `< ops_cnt`).
        op_index: u8,
    },
}

impl OperatingPointSelection {
    pub(crate) const fn validate(self) -> Result<()> {
        match self {
            Self::None => Ok(()),
            Self::Global { ops_id, op_index } => {
                if ops_id > MAX_OPS_ID {
                    return Err(DecodeError::InvalidOperatingPointSelection {
                        reason: "operating point set id must be within 0..=15",
                    });
                }
                if op_index > MAX_OP_INDEX {
                    return Err(DecodeError::InvalidOperatingPointSelection {
                        reason: "operating point index must be within 0..=6",
                    });
                }
                Ok(())
            }
            Self::Local {
                xlayer_id,
                ops_id,
                op_index,
            } => {
                if xlayer_id.get() > 30 {
                    return Err(DecodeError::InvalidOperatingPointSelection {
                        reason: "local operating point extended layer must be within 0..=30",
                    });
                }
                if ops_id > MAX_OPS_ID {
                    return Err(DecodeError::InvalidOperatingPointSelection {
                        reason: "operating point set id must be within 0..=15",
                    });
                }
                if op_index > MAX_OP_INDEX {
                    return Err(DecodeError::InvalidOperatingPointSelection {
                        reason: "operating point index must be within 0..=6",
                    });
                }
                Ok(())
            }
        }
    }

    pub(crate) fn validate_with(
        self,
        temporal: TemporalLayerSelection,
        embedded: EmbeddedLayerSelection,
        extended: ExtendedLayerSelection,
    ) -> Result<()> {
        self.validate()?;
        if !matches!(self, Self::None)
            && (!matches!(temporal, TemporalLayerSelection::All)
                || !matches!(embedded, EmbeddedLayerSelection::All)
                || !matches!(extended, ExtendedLayerSelection::All))
        {
            return Err(DecodeError::InvalidOperatingPointSelection {
                reason: "operating-point selection cannot be combined with explicit temporal, embedded, or extended layer selection",
            });
        }
        Ok(())
    }

    pub(crate) const fn is_none(self) -> bool {
        matches!(self, Self::None)
    }

    const fn target(self) -> Option<(ExtendedLayerId, u8, u8)> {
        match self {
            Self::None => None,
            Self::Global { ops_id, op_index } => Some((GLOBAL_XLAYER_ID, ops_id, op_index)),
            Self::Local {
                xlayer_id,
                ops_id,
                op_index,
            } => Some((xlayer_id, ops_id, op_index)),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ResolvedOpsTarget {
    pub(crate) xlayer_mask: u32,
    pub(crate) per_xlayer: Vec<(ExtendedLayerId, [u8; 8])>,
}

/// Resolves operating point membership as OPS OBUs activate, change, or reset
/// (AV2 § 6.10.2 and § 6.10.7). Use one tracker per input stream.
#[derive(Clone, Debug)]
pub struct OperatingPointTracker {
    selection: OperatingPointSelection,
    sets: OpsStore<OperatingPointSet>,
    resolved: Option<ResolvedOpsTarget>,
    ever_resolved: bool,
    unavailable_reason: Option<&'static str>,
}

impl OperatingPointTracker {
    /// Creates a tracker for a requested operating point.
    ///
    /// # Errors
    ///
    /// Returns an error if the OPS ID, local extended layer ID, or operating
    /// point index is invalid.
    pub fn new(selection: OperatingPointSelection) -> Result<Self> {
        selection.validate()?;
        Ok(Self::from_valid_selection(selection))
    }

    /// Observes an OBU in stream order. Only a base-layer OPS OBU can update
    /// the tracker.
    ///
    /// # Errors
    ///
    /// Returns an error if the OPS cannot activate in the decoder. After an
    /// error, previous membership is unavailable until a reset or update.
    pub fn observe(&mut self, obu: &ObuEnvelope<'_>) -> Result<()> {
        if self.selection.is_none() || !Self::accepts(obu) {
            return Ok(());
        }
        if let Err(error) = self.apply_obu(*obu) {
            self.sets.clear();
            self.resolved = None;
            self.unavailable_reason = Some("the operating point set failed decoder checks");
            return Err(error);
        }
        Ok(())
    }

    /// Returns the reason why the requested operating point is unavailable.
    /// A selection of [`OperatingPointSelection::None`] has no reason.
    #[must_use]
    pub const fn unavailable_reason(&self) -> Option<&'static str> {
        if self.selection.is_none() {
            return None;
        }
        self.unavailable_reason
    }

    /// Returns a concrete layer triple's membership at the last observed OBU.
    /// Returns `None` if there is no resolved operating point.
    ///
    /// Membership describes the decoder's OPS filter. A local selection
    /// filters embedded and temporal layers only within its own extended
    /// layer. Frame-level decode, dependency
    /// availability, and conformance checks can still reject the stream.
    #[must_use]
    pub fn contains(
        &self,
        xlayer: ExtendedLayerId,
        mlayer: EmbeddedLayerId,
        tlayer: TemporalLayerId,
    ) -> Option<bool> {
        let resolved = self.resolved.as_ref()?;
        if xlayer.get() >= 31 || resolved.xlayer_mask & (1 << xlayer.get()) == 0 {
            return Some(false);
        }
        if mlayer.get() >= 8 || tlayer.get() >= 4 {
            return Some(false);
        }
        let Some((_, masks)) = resolved.per_xlayer.iter().find(|(id, _)| *id == xlayer) else {
            return Some(true);
        };
        Some(masks[usize::from(mlayer.get())] & (1 << tlayer.get()) != 0)
    }

    pub(crate) fn accepts(obu: &ObuEnvelope<'_>) -> bool {
        obu.header.obu_type == ObuType::OperatingPointSet
            && obu.header.temporal_layer_id == TemporalLayerId::BASE
            && obu.header.embedded_layer_id == EmbeddedLayerId::BASE
    }

    pub(crate) fn from_valid_selection(selection: OperatingPointSelection) -> Self {
        Self {
            selection,
            sets: OpsStore::default(),
            resolved: None,
            ever_resolved: false,
            unavailable_reason: Some("requested operating point is not present before frames"),
        }
    }

    pub(crate) const fn is_resolved(&self) -> bool {
        self.resolved.is_some()
    }

    pub(crate) const fn ever_resolved(&self) -> bool {
        self.ever_resolved
    }

    pub(crate) fn is_xlayer_selected(&self, xlayer: ExtendedLayerId) -> bool {
        let id = xlayer.get();
        if id > 30 {
            return false;
        }
        if let Some(resolved) = &self.resolved {
            return (resolved.xlayer_mask & (1u32 << id)) != 0;
        }
        match self.selection {
            OperatingPointSelection::Local { .. } => true,
            OperatingPointSelection::Global { .. } | OperatingPointSelection::None => false,
        }
    }

    pub(crate) fn should_fail_unavailable_frame(&self, xlayer: ExtendedLayerId) -> bool {
        if self.resolved.is_some() {
            return false;
        }
        match self.selection {
            OperatingPointSelection::None => false,
            OperatingPointSelection::Global { .. } => xlayer != GLOBAL_XLAYER_ID,
            OperatingPointSelection::Local { xlayer_id, .. } => xlayer_id == xlayer,
        }
    }

    pub(crate) fn unavailable_error(&self, offset: ByteOffset) -> DecodeError {
        let message = self
            .unavailable_reason
            .unwrap_or("requested operating point is unavailable")
            .to_owned();
        DecodeError::MalformedSource {
            issue: DecodeSourceIssue::frame_unit_conformance(offset, None, "6.10.1", message),
        }
    }

    pub(crate) fn resolved_entries(&self) -> &[(ExtendedLayerId, [u8; 8])] {
        self.resolved
            .as_ref()
            .map_or(&[][..], |resolved| &resolved.per_xlayer)
    }

    pub(crate) fn apply_obu(&mut self, envelope: ObuEnvelope<'_>) -> Result<()> {
        let mut reader = BitReader::new(envelope.payload, envelope.payload_offset());
        let ops = parse_operating_point_set(&mut reader, envelope.header.extended_layer_id)
            .map_err(|error| DecodeError::MalformedSource {
                issue: DecodeSourceIssue::obu_payload_parse(
                    envelope.offset,
                    "5.10",
                    format!("failed to parse operating point set: {error}"),
                ),
            })?;
        finish_obu_payload(
            &mut reader,
            envelope.payload,
            envelope.header.obu_type.is_extensible_obu(),
        )
        .map_err(|error| DecodeError::MalformedSource {
            issue: DecodeSourceIssue::obu_payload_parse(
                envelope.offset,
                "5.10",
                format!("operating point set payload tail invalid: {error}"),
            ),
        })?;
        validate_ops_semantics(&ops, envelope.offset)?;
        let reset = ops.reset_flag;
        let xlayer = ops.xlayer_id;
        let ops_id = ops.ops_id;
        let record = (ops.ops_cnt > 0).then_some(ops);
        self.sets.apply(xlayer, ops_id, reset, record);
        self.recompute_resolved();
        Ok(())
    }

    fn recompute_resolved(&mut self) {
        let Some((key_xlayer, ops_id, op_index)) = self.selection.target() else {
            self.resolved = None;
            self.unavailable_reason = None;
            return;
        };
        let Some(ops) = self.sets.get(key_xlayer, ops_id) else {
            self.resolved = None;
            self.unavailable_reason =
                Some("requested operating point set is missing or has been reset");
            return;
        };
        let Some(payload) = ops.payloads.get(usize::from(op_index)) else {
            self.resolved = None;
            self.unavailable_reason =
                Some("requested operating point index is out of range for active OPS");
            return;
        };
        let mut per_xlayer = Vec::with_capacity(payload.xlayer_entries.len());
        for entry in &payload.xlayer_entries {
            let Some(masks) =
                resolve_entry_masks(&self.sets, key_xlayer, ops_id, op_index, entry.xlayer_id)
            else {
                self.resolved = None;
                self.unavailable_reason =
                    Some("operating point inherits from an unavailable operating point");
                return;
            };
            per_xlayer.push((entry.xlayer_id, masks));
        }
        let xlayer_mask = payload.xlayer_map.unwrap_or((1u32 << 31) - 1);
        self.resolved = Some(ResolvedOpsTarget {
            xlayer_mask,
            per_xlayer,
        });
        self.ever_resolved = true;
        self.unavailable_reason = None;
    }
}

pub(crate) fn validate_ops_semantics(ops: &OperatingPointSet, offset: ByteOffset) -> Result<()> {
    let mut first = None;
    validate_ops_core(
        ops,
        false,
        |_| None,
        |violation| {
            if first.is_none() {
                first = Some(violation);
            }
        },
    );
    let Some(violation) = first else {
        return Ok(());
    };
    let (spec, msg) = match violation {
        OpsViolation::LocalReservedBits { xlayer_id, .. } => (
            "6.10.2",
            format!("local OPS {xlayer_id} has non-zero ops_reserved_2bits"),
        ),
        OpsViolation::ReservedMlayerInfoIdc { ops_id } => (
            "6.10.2",
            format!("global OPS {ops_id} uses reserved ops_mlayer_info_idc 3"),
        ),
        OpsViolation::PayloadSizeMismatch {
            ops_id,
            payload_index,
            declared,
            computed,
        } => (
            "6.10.2",
            format!(
                "OPS {ops_id} payload {payload_index} declared {declared} bytes but parsed {computed} bytes"
            ),
        ),
        OpsViolation::PtlReservedBits {
            ops_id,
            payload_index,
            xlayer_id,
            ..
        } => (
            "6.10.4",
            format!(
                "OPS {ops_id} payload {payload_index} xlayer {xlayer_id} has non-zero ops_ptl_reserved_2bits"
            ),
        ),
        OpsViolation::InheritedOpIndexOutOfRange {
            ops_id,
            payload_index,
            ref_op_index,
            ..
        } => (
            "6.10.2",
            format!(
                "OPS {ops_id} payload {payload_index} self-inheritance index {ref_op_index} is invalid"
            ),
        ),
    };
    Err(DecodeError::MalformedSource {
        issue: DecodeSourceIssue::sequence_header_conformance(offset, spec, msg),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracker_clears_a_cancelled_local_selection() {
        let stream = include_bytes!(
            "../../../../tests/conformance/vectors/valid/syn-msdo-ops-random-access.obu"
        );
        let obus = splot_core::annexb::parse_annex_b_obus(stream).unwrap();
        let x3 = ExtendedLayerId::from_bits(3);
        let mut tracker = OperatingPointTracker::new(OperatingPointSelection::Local {
            xlayer_id: x3,
            ops_id: 2,
            op_index: 0,
        })
        .unwrap();
        let membership = |t: &OperatingPointTracker| {
            t.contains(x3, EmbeddedLayerId::BASE, TemporalLayerId::BASE)
        };
        assert_eq!(membership(&tracker), None);
        tracker.observe(&obus[4]).unwrap();
        assert_eq!(membership(&tracker), Some(true));
        let cancel = ObuEnvelope {
            payload: &[0x10, 0x40],
            ..obus[4]
        };
        tracker.observe(&cancel).unwrap();
        assert_eq!(membership(&tracker), None);
    }

    #[test]
    fn tracker_resolves_inherited_global_membership_from_stream() {
        let stream = include_bytes!(
            "../../../../tests/conformance/vectors/valid/syn-msdo-ops-random-access.obu"
        );
        let obus = splot_core::annexb::parse_annex_b_obus(stream).unwrap();
        let selection = OperatingPointSelection::Global {
            ops_id: 1,
            op_index: 0,
        };
        let mut tracker = OperatingPointTracker::new(selection).unwrap();
        let x3 = ExtendedLayerId::from_bits(3);
        let x7 = ExtendedLayerId::from_bits(7);
        let m0 = EmbeddedLayerId::BASE;
        let t0 = TemporalLayerId::BASE;
        assert_eq!(tracker.contains(x3, m0, t0), None);
        tracker.observe(&obus[3]).unwrap();
        assert_eq!(tracker.contains(x3, m0, t0), None);
        tracker.observe(&obus[2]).unwrap();
        assert_eq!(tracker.contains(x3, m0, t0), Some(true));
        assert_eq!(tracker.contains(x7, m0, t0), Some(true));
        assert_eq!(tracker.contains(GLOBAL_XLAYER_ID, m0, t0), Some(false));
        assert_eq!(
            tracker.contains(x3, EmbeddedLayerId::from_bits(1), t0),
            Some(false)
        );
        assert_eq!(tracker.unavailable_reason(), None);
    }
}
