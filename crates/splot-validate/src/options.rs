// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Validation options, including caller-supplied external high-level-syntax availability (AV2 v1.0.0 § 7.3.8).

use std::collections::BTreeMap;

use splot_core::headers::operating_point_set::OperatingPointSet;
use splot_core::headers::sequence::{SequenceHeader, SequenceHeaderId};
use splot_core::span::ByteOffset;
use splot_core::types::ExtendedLayerId;

use crate::Diagnostic;

/// A validated snapshot of external sequence header and operating point set OBUs.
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
    /// Rejects malformed or unsupported OBUs, duplicate keys, sequence headers that require an LCR, and OPS resets or inherited layer configurations.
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

/// Whether caller-provided external HLS is available during validation (AV2 § 7.3.8).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ExternalHlsMode {
    /// No external HLS: only objects included in the bitstream are available.
    #[default]
    Disabled,
    /// The complete initial external HLS snapshot supplies content for activation and reference checks.
    Objects(ExternalHlsObjects),
}

/// Options controlling a validation run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ValidationOptions {
    /// Caller-provided external HLS availability (AV2 § 7.3.8).
    pub external_hls: ExternalHlsMode,
}
