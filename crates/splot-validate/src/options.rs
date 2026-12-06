// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Validation options, including caller-supplied external high-level-syntax
//! availability (AV2 v1.0.0 § 7.3.8).
//!
//! AV2 § 7.3.8.1 requires each referenced HLS OBU to be available "by inclusion in
//! the bitstream or by provision through external means". The validator models
//! in-band availability automatically; external availability must be declared
//! explicitly by the caller, so the default assumes none.

use std::collections::BTreeMap;

use splot_core::headers::operating_point_set::OperatingPointSet;
use splot_core::headers::sequence::{MAX_SEQ_NUM, SequenceHeader, SequenceHeaderId};
use splot_core::span::ByteOffset;
use splot_core::types::ExtendedLayerId;

use crate::Diagnostic;

/// Caller-declared external HLS objects (AV2 § 7.3.8): objects provided "through
/// external means" rather than in-band in the bitstream.
///
/// Only declared availability *keys* are modeled (not the object contents), enough to
/// resolve in-band-vs-external availability of a reference.
///
/// Partial declaration: the set enumerates only the kinds the caller can describe —
/// sequence headers ([`Self::with_sequence_header_id`]) and operating point sets
/// ([`Self::with_operating_point_set`]). Other kinds (LCRs, atlas segments) MAY exist
/// externally without being listed. For the kinds it can express the set is authoritative;
/// see [`ExternalHlsMode::Provided`] for the suppression policy.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExternalHlsSet {
    sequence_header_ids: u16,
    /// Bitmask of `ops_id` (`0..16`) per `obu_xlayer_id` (`0..32`) declared available
    /// externally (AV2 § 7.3.8.5).
    operating_point_sets: [u16; 32],
}

impl ExternalHlsSet {
    /// Creates an empty external-HLS set.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Declares that a sequence header with `seq_header_id` is available externally
    /// (AV2 § 7.3.8.6). This ID-only declaration applies to every extended layer.
    /// In-band headers remain local to the extended layer that contains them.
    ///
    /// An out-of-range id (`>= MAX_SEQ_NUM`) cannot be a valid `seq_header_id`
    /// (AV2 § 6.4.1), so it is ignored — declaring one must not make the set act as
    /// though a valid external sequence header were available.
    #[must_use]
    pub fn with_sequence_header_id(mut self, seq_header_id: u32) -> Self {
        if seq_header_id < MAX_SEQ_NUM {
            self.sequence_header_ids |= 1u16 << seq_header_id;
        }
        self
    }

    /// Returns `true` if a sequence header with `seq_header_id` was declared.
    #[must_use]
    pub(crate) fn has_sequence_header(&self, seq_header_id: u32) -> bool {
        seq_header_id < MAX_SEQ_NUM && (self.sequence_header_ids & (1u16 << seq_header_id)) != 0
    }

    /// Returns `true` if any sequence header at all was declared externally. Used to
    /// decide whether an externally-provided sequence header could be the active one
    /// for an extended layer (AV2 § 7.3.8.1).
    #[must_use]
    pub(crate) fn declares_any_sequence_header(&self) -> bool {
        self.sequence_header_ids != 0
    }

    /// Declares that an operating point set with `ops_id` for `obu_xlayer_id` is
    /// available externally (AV2 § 7.3.8.5).
    ///
    /// An out-of-range key (`obu_xlayer_id > 31` or `ops_id > 15`) cannot identify a
    /// valid OPS (`obu_xlayer_id` is `f(5)`, `ops_id` is `f(4)`), so it is ignored.
    #[must_use]
    pub fn with_operating_point_set(mut self, obu_xlayer_id: u8, ops_id: u8) -> Self {
        if obu_xlayer_id <= 31 && ops_id <= 15 {
            self.operating_point_sets[usize::from(obu_xlayer_id)] |= 1u16 << ops_id;
        }
        self
    }

    /// Returns `true` if an operating point set with `ops_id` for `obu_xlayer_id` was
    /// declared available externally (AV2 § 7.3.8.5).
    #[must_use]
    pub(crate) fn has_operating_point_set(&self, obu_xlayer_id: u8, ops_id: u8) -> bool {
        obu_xlayer_id <= 31
            && ops_id <= 15
            && (self.operating_point_sets[usize::from(obu_xlayer_id)] & (1u16 << ops_id)) != 0
    }
}

/// A validated snapshot of external sequence header and operating point set OBUs.
///
/// Each object has an exact extended-layer key. Availability does not activate a
/// sequence header. The stream replaces definitions and applies OPS resets as
/// specified by AV2 § 7.3.8.1 and § 6.10.1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalHlsObjects {
    pub(crate) sequences: BTreeMap<(ExtendedLayerId, SequenceHeaderId), ExternalSequenceHeader>,
    pub(crate) operating_points: BTreeMap<(ExtendedLayerId, u8), Box<OperatingPointSet>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExternalSequenceHeader {
    pub(crate) header: Box<SequenceHeader>,
    pub(crate) fingerprint: u64,
}

impl ExternalHlsObjects {
    /// Parses a nonempty Annex B snapshot of sequence header and OPS definitions.
    ///
    /// # Errors
    /// Rejects malformed or unsupported OBUs, duplicate keys, sequence headers
    /// that require an LCR, and OPS resets or inherited layer configurations.
    pub fn from_annex_b(bytes: &[u8]) -> Result<Self, ExternalHlsError> {
        crate::context::parse_external_hls(bytes)
    }

    /// Returns the sequence header keys in extended-layer and sequence-ID order.
    pub fn sequence_headers(
        &self,
    ) -> impl Iterator<Item = (ExtendedLayerId, SequenceHeaderId)> + '_ {
        self.sequences.keys().copied()
    }

    /// Returns the OPS keys in extended-layer and OPS-ID order.
    pub fn operating_point_sets(&self) -> impl Iterator<Item = (ExtendedLayerId, u8)> + '_ {
        self.operating_points.keys().copied()
    }
}

/// An external HLS snapshot error. Byte offsets are relative to the snapshot.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ExternalHlsError {
    /// No objects were supplied.
    #[error("Supply at least one external HLS object.")]
    Empty,
    /// A native parser rejected the OBU envelope or payload.
    #[error("Invalid external HLS syntax. {0}")]
    Syntax(#[from] splot_core::error::Error),
    /// A native per-object check rejected an OBU.
    #[error("Invalid external HLS object. {0}")]
    InvalidObject(Box<Diagnostic>),
    /// An OBU needs state that the snapshot cannot express.
    #[error("Unsupported external HLS object at byte {offset}. {reason}")]
    Unsupported {
        /// Byte offset of the OBU header.
        offset: ByteOffset,
        /// Why the snapshot cannot express the OBU.
        reason: &'static str,
    },
    /// More than one OBU defines the same native key.
    #[error("Duplicate external HLS object at byte {offset}.")]
    Duplicate {
        /// Byte offset of the duplicate OBU header.
        offset: ByteOffset,
    },
}

/// Whether caller-provided external HLS is available during validation
/// (AV2 § 7.3.8). Defaults to [`ExternalHlsMode::Disabled`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ExternalHlsMode {
    /// No external HLS: only objects included in the bitstream are available. This
    /// is the default — the validator never assumes external availability unless the
    /// caller supplies it.
    #[default]
    Disabled,
    /// External HLS exists alongside in-band ones. The carried [`ExternalHlsSet`] is a
    /// partial declaration: it enumerates only sequence headers and operating point sets, so
    /// other kinds (LCRs, atlas segments) MAY exist externally without being listed.
    ///
    /// Suppression policy (zero-false-positive): because an unenumerated external local LCR
    /// could win the § 6.4.1 `seq_lcr_id` resolution, *any* Provided mode (even empty or
    /// OPS-only) suppresses the association-dependent § 6.4.1 / § 6.8.5 / § 6.8.8 / § 6.8.9 LCR
    /// checks; checks that read no LCR association stay active.
    ///
    /// For the expressible kinds (sequence headers, operating point sets) the declaration is
    /// authoritative: the § 7.3.8.1 random-access-point replay suppresses a dangling
    /// reference only when the exact referenced key is declared, so a reference to an
    /// expressible key the caller did not declare still fires.
    Provided(ExternalHlsSet),
    /// The complete initial external HLS snapshot supplies content for activation
    /// and reference checks.
    ///
    /// RAP replay does not decide availability for keys with both supplied and
    /// in-band definitions. Linear validation uses the current definition.
    Objects(ExternalHlsObjects),
}

/// Options controlling a validation run.
///
/// The default disables external HLS, so [`crate::Validator::validate_bytes`] (which
/// uses the default) is unchanged. Use
/// [`crate::Validator::validate_bytes_with_options`] to supply non-default options.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ValidationOptions {
    /// Caller-provided external HLS availability (AV2 § 7.3.8).
    pub external_hls: ExternalHlsMode,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_does_not_assume_external_hls() {
        let options = ValidationOptions::default();
        assert_eq!(options.external_hls, ExternalHlsMode::Disabled);
    }

    #[test]
    fn external_hls_set_records_declared_ids() {
        let set = ExternalHlsSet::new()
            .with_sequence_header_id(3)
            .with_sequence_header_id(7);
        assert!(set.has_sequence_header(3));
        assert!(set.has_sequence_header(7));
        assert!(!set.has_sequence_header(5));
    }

    #[test]
    fn external_hls_set_ignores_out_of_range_ids() {
        let set = ExternalHlsSet::new().with_sequence_header_id(MAX_SEQ_NUM);
        assert!(!set.has_sequence_header(MAX_SEQ_NUM));
        assert!(!set.declares_any_sequence_header());
    }

    #[test]
    fn external_hls_set_records_operating_point_sets() {
        let set = ExternalHlsSet::new()
            .with_operating_point_set(31, 5)
            .with_operating_point_set(2, 0);
        assert!(set.has_operating_point_set(31, 5));
        assert!(set.has_operating_point_set(2, 0));
        assert!(!set.has_operating_point_set(31, 4));
        assert!(!set.has_operating_point_set(3, 5));
        let out_of_range = ExternalHlsSet::new().with_operating_point_set(32, 16);
        assert!(!out_of_range.has_operating_point_set(32, 16));
    }
}
