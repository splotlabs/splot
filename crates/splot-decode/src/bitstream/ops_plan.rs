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

pub_enums! {
    /// Caller-selected operating point within an `OBU_OPERATING_POINT_SET` (§ 6.10).
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub enum OperatingPointSelection {
        /// No operating point; the layer selections apply.
        #[default] None,
        /// An operating point of a global set, which can span several extended layers.
        Global {
            /// Id of the set, 0 to 15.
            ops_id: u8,
            /// Index of the operating point in the set, 0 to 6 and below `ops_cnt`.
            op_index: u8,
        },
        /// An operating point of a set that belongs to one extended layer.
        Local {
            /// Extended layer that carries the set, 0 to 30.
            xlayer_id: ExtendedLayerId,
            /// Id of the set, 0 to 15.
            ops_id: u8,
            /// Index of the operating point in the set, 0 to 6 and below `ops_cnt`.
            op_index: u8,
        },
    }
}

macro_rules! ops_fns {
    () => {};
    ($vis:vis const fn $n:ident($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => { $vis const fn $n($($a)*) -> $t { $b } ops_fns! { $($r)* } };
    ($vis:vis fn $n:ident($($a:tt)*) -> $t:ty => $b:expr; $($r:tt)*) => { $vis fn $n($($a)*) -> $t { $b } ops_fns! { $($r)* } };
    ($vis:vis fn $n:ident($($a:tt)*) => $b:block; $($r:tt)*) => { $vis fn $n($($a)*) $b ops_fns! { $($r)* } };
}

impl OperatingPointSelection {
    ops_fns! {
        pub(crate) const fn validate(self) -> Result<()> => {
            let Some((xlayer_id, ops_id, op_index)) = self.target() else { return Ok(()); };
            let reason = if matches!(self, Self::Local { .. }) && xlayer_id.get() > 30 {
                "local operating point extended layer must be within 0..=30"
            } else if ops_id > MAX_OPS_ID {
                "operating point set id must be within 0..=15"
            } else if op_index > MAX_OP_INDEX {
                "operating point index must be within 0..=6"
            } else { return Ok(()); };
            Err(DecodeError::InvalidOperatingPointSelection { reason })
        };
        pub(crate) fn validate_with(self, t: TemporalLayerSelection, e: EmbeddedLayerSelection, x: ExtendedLayerSelection) -> Result<()> => {
            self.validate()?;
            if !(self.is_none() || matches!(t, TemporalLayerSelection::All) && matches!(e, EmbeddedLayerSelection::All) && matches!(x, ExtendedLayerSelection::All)) {
                return Err(DecodeError::InvalidOperatingPointSelection { reason: "operating-point selection cannot be combined with explicit temporal, embedded, or extended layer selection" });
            }
            Ok(())
        };
        pub(crate) const fn is_none(self) -> bool => matches!(self, Self::None);
        const fn target(self) -> Option<(ExtendedLayerId, u8, u8)> => match self {
            Self::None => None,
            Self::Global { ops_id, op_index } => Some((GLOBAL_XLAYER_ID, ops_id, op_index)),
            Self::Local { xlayer_id, ops_id, op_index } => Some((xlayer_id, ops_id, op_index)),
        };
    }
}

pub_structs! {
    #[derive(Clone, Debug)]
    struct ResolvedOpsTarget { xlayer_mask: u32, per_xlayer: Vec<(ExtendedLayerId, [u8; 8])> }
    /// Resolves operating point membership as OPS OBUs activate, change, or reset (AV2 § 6.10.2 and § 6.10.7).
    #[derive(Clone, Debug)]
    pub struct OperatingPointTracker {
        selection: OperatingPointSelection, sets: OpsStore<OperatingPointSet>,
        resolved: Option<ResolvedOpsTarget>, ever_resolved: bool, unavailable_reason: Option<&'static str>,
    }
}

impl OperatingPointTracker {
    pub_getters! {
        "Creates a tracker for a requested operating point.\n\n# Errors\nReturns an error if the OPS ID, local extended layer ID, or operating point index is invalid."
        fn new(selection: OperatingPointSelection) -> Result<Self> => { selection.validate()?; Ok(Self::from_valid_selection(selection)) };
        "Observes an OBU in stream order.\n\n# Errors\nReturns an error if the OPS cannot activate in the decoder."
        fn observe(&mut self, obu: &ObuEnvelope<'_>) -> Result<()> => {
            if self.selection.is_none() || !Self::accepts(obu) { return Ok(()); }
            if let Err(error) = self.apply_obu(*obu) {
                self.sets.clear(); self.resolved = None;
                self.unavailable_reason = Some("the operating point set failed decoder checks");
                return Err(error);
            }
            Ok(())
        };
        "Returns the reason why the requested operating point is unavailable."
        #[must_use] const fn unavailable_reason(&self) -> Option<&'static str> => if self.selection.is_none() { None } else { self.unavailable_reason };
        "Returns a concrete layer triple's membership at the last observed OBU."
        #[must_use] fn contains(&self, xlayer: ExtendedLayerId, mlayer: EmbeddedLayerId, tlayer: TemporalLayerId) -> Option<bool> => {
            let resolved = self.resolved.as_ref()?;
            if xlayer.get() >= 31 || resolved.xlayer_mask & (1 << xlayer.get()) == 0 || mlayer.get() >= 8 || tlayer.get() >= 4 { return Some(false); }
            let Some((_, masks)) = resolved.per_xlayer.iter().find(|(id, _)| *id == xlayer) else { return Some(true); };
            Some(masks[usize::from(mlayer.get())] & (1 << tlayer.get()) != 0)
        };
    }

    ops_fns! {
        pub(crate) fn accepts(obu: &ObuEnvelope<'_>) -> bool => obu.header.obu_type == ObuType::OperatingPointSet && obu.header.temporal_layer_id == TemporalLayerId::BASE && obu.header.embedded_layer_id == EmbeddedLayerId::BASE;
        pub(crate) fn from_valid_selection(selection: OperatingPointSelection) -> Self => Self { selection, sets: OpsStore::default(), resolved: None, ever_resolved: false, unavailable_reason: Some("requested operating point is not present before frames") };
        pub(crate) const fn ever_resolved(&self) -> bool => self.ever_resolved;
        pub(crate) fn is_xlayer_selected(&self, xlayer: ExtendedLayerId) -> bool => xlayer.get() <= 30 && self.resolved.as_ref().map_or(matches!(self.selection, OperatingPointSelection::Local { .. }), |r| (r.xlayer_mask & (1u32 << xlayer.get())) != 0);
        pub(crate) fn should_fail_unavailable_frame(&self, xlayer: ExtendedLayerId) -> bool => self.resolved.is_none() && match self.selection {
            OperatingPointSelection::None => false,
            OperatingPointSelection::Global { .. } => xlayer != GLOBAL_XLAYER_ID,
            OperatingPointSelection::Local { xlayer_id, .. } => xlayer_id == xlayer,
        };
        pub(crate) fn unavailable_error(&self, offset: ByteOffset) -> DecodeError => DecodeError::MalformedSource {
            issue: DecodeSourceIssue::frame_unit_conformance(offset, None, "6.10.1", self.unavailable_reason.unwrap_or("requested operating point is unavailable").to_owned()),
        };
        pub(crate) fn resolved_entries(&self) -> Option<&[(ExtendedLayerId, [u8; 8])]> => Some(&self.resolved.as_ref()?.per_xlayer);
        pub(crate) fn apply_obu(&mut self, env: ObuEnvelope<'_>) -> Result<()> => {
            let parse_err = |msg| DecodeError::MalformedSource { issue: DecodeSourceIssue::obu_payload_parse(env.offset, "5.10", msg) };
            let mut reader = BitReader::new(env.payload, env.payload_offset());
            let ops = parse_operating_point_set(&mut reader, env.header.extended_layer_id).map_err(|e| parse_err(format!("failed to parse operating point set: {e}")))?;
            finish_obu_payload(&mut reader, env.payload, env.header.obu_type.is_extensible_obu()).map_err(|e| parse_err(format!("operating point set payload tail invalid: {e}")))?;
            validate_ops_semantics(&ops, env.offset)?;
            let (reset, xlayer, ops_id) = (ops.reset_flag, ops.xlayer_id, ops.ops_id);
            self.sets.apply(xlayer, ops_id, reset, (ops.ops_cnt > 0).then_some(ops));
            self.recompute_resolved();
            Ok(())
        };
        fn resolve(&self) -> core::result::Result<ResolvedOpsTarget, Option<&'static str>> => {
            let Some((key_xlayer, ops_id, op_index)) = self.selection.target() else { return Err(None); };
            let ops = self.sets.get(key_xlayer, ops_id).ok_or(Some("requested operating point set is missing or has been reset"))?;
            let payload = ops.payloads.get(usize::from(op_index)).ok_or(Some("requested operating point index is out of range for active OPS"))?;
            let mut per_xlayer = Vec::with_capacity(payload.xlayer_entries.len());
            for entry in &payload.xlayer_entries {
                let masks = resolve_entry_masks(&self.sets, key_xlayer, ops_id, op_index, entry.xlayer_id).ok_or(Some("operating point inherits from an unavailable operating point"))?;
                per_xlayer.push((entry.xlayer_id, masks));
            }
            Ok(ResolvedOpsTarget { xlayer_mask: payload.xlayer_map.unwrap_or((1u32 << 31) - 1), per_xlayer })
        };
        fn recompute_resolved(&mut self) => {
            match self.resolve() {
                Ok(target) => { self.resolved = Some(target); self.ever_resolved = true; self.unavailable_reason = None; }
                Err(reason) => { self.resolved = None; self.unavailable_reason = reason; }
            }
        };
    }
}

ops_fns! {
    pub(crate) fn validate_ops_semantics(ops: &OperatingPointSet, offset: ByteOffset) -> Result<()> => {
        let mut first = None;
        validate_ops_core(ops, |_| None, |violation| {
            let issue = match violation {
                OpsViolation::LocalReservedBits { .. } | OpsViolation::PtlReservedBits { .. } => return,
                OpsViolation::ReservedMlayerInfoIdc { ops_id } => ("6.10.2", format!("global OPS {ops_id} uses reserved ops_mlayer_info_idc 3")),
                OpsViolation::PayloadSizeMismatch { ops_id, payload_index, declared, computed } => ("6.10.2", format!("OPS {ops_id} payload {payload_index} declared {declared} bytes but parsed {computed} bytes")),
                OpsViolation::InheritedOpIndexOutOfRange { ops_id, payload_index, ref_op_index, .. } => ("6.10.2", format!("OPS {ops_id} payload {payload_index} self-inheritance index {ref_op_index} is invalid")),
            };
            first.get_or_insert(issue);
        });
        first.map_or(Ok(()), |(spec, msg)| Err(DecodeError::MalformedSource { issue: DecodeSourceIssue::sequence_header_conformance(offset, spec, msg) }))
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::output_effects::parse_ops_obu;
    use splot_core::headers::operating_point_set::OpsSeqProfileTierLevelInfo;

    macro_rules! eqs { ($($a:expr => $b:expr);* $(;)?) => { $(assert_eq!($a, $b);)* }; }

    #[test]
    fn tracker_local_cancel_and_inherited_global_membership() {
        const STREAM: &[u8] = include_bytes!(
            "../../../../tests/conformance/vectors/valid/syn-msdo-ops-random-access.obu"
        );
        let obus = splot_core::annexb::parse_annex_b_obus(STREAM).unwrap();
        let (x3, x7) = (ExtendedLayerId::from_bits(3), ExtendedLayerId::from_bits(7));
        let (m0, t0) = (EmbeddedLayerId::BASE, TemporalLayerId::BASE);
        let lsel = OperatingPointSelection::Local {
            xlayer_id: x3,
            ops_id: 2,
            op_index: 0,
        };
        let mut loc = OperatingPointTracker::new(lsel).unwrap();
        eqs! { loc.contains(x3, m0, t0) => None; }
        loc.observe(&obus[4]).unwrap();
        eqs! { loc.contains(x3, m0, t0) => Some(true); }
        loc.observe(&ObuEnvelope {
            payload: &[0x10, 0x40],
            ..obus[4]
        })
        .unwrap();
        eqs! { loc.contains(x3, m0, t0) => None; }
        let gsel = OperatingPointSelection::Global {
            ops_id: 1,
            op_index: 0,
        };
        let mut glb = OperatingPointTracker::new(gsel).unwrap();
        eqs! { glb.contains(x3, m0, t0) => None; }
        glb.observe(&obus[3]).unwrap();
        eqs! { glb.contains(x3, m0, t0) => None; }
        glb.observe(&obus[2]).unwrap();
        eqs! {
            glb.contains(x3, m0, t0) => Some(true); glb.contains(x7, m0, t0) => Some(true);
            glb.contains(GLOBAL_XLAYER_ID, m0, t0) => Some(false);
            glb.contains(x3, EmbeddedLayerId::from_bits(1), t0) => Some(false);
            glb.unavailable_reason() => None;
        }

        let mut reserved = [2, 4].map(|i| parse_ops_obu(obus[i]).unwrap());
        reserved[1].local_reserved_2bits = Some(3);
        reserved[0].payloads[0].xlayer_entries[0].ptl_info = Some(OpsSeqProfileTierLevelInfo {
            target_xlayer_id: x3,
            seq_profile_idc: splot_core::headers::sequence::ProfileIdc::from_bits(0),
            level_idx: 0,
            tier_flag: false,
            mlayer_count: 1,
            reserved_2bits: 3,
        });
        for ops in &reserved {
            let mut found = 0;
            validate_ops_core(ops, |_| None, |_| found += 1);
            assert!(found > 0 && validate_ops_semantics(ops, obus[2].offset).is_ok());
        }
    }
}
