// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! `splot-validate` — turns [`splot_core`] parser output into structured AV2
//! conformance diagnostics.
//!
//! Diagnostics are the product: every finding has a stable [`Diagnostic::rule_id`],
//! a [`Severity`], an optional spec section, an optional byte/bit offset, and a
//! human-readable message. A malformed bitstream is a [`ValidationReport`], never
//! a process failure.
//!
//! Licensed under PolyForm Noncommercial 1.0.0; commercial use requires a
//! separate written license from Bartosz Tomczyk.

pub(crate) mod checks;
pub mod diagnostic;
pub mod explain;
pub mod options;
pub mod render;
pub mod validator;

mod annex_a;
mod celu;
mod context;
mod frame_unit;
mod reference_state;

pub use context::layer_metadata::{EffectiveContentInterpretation, LayerMetadataTracker};
pub use diagnostic::{Diagnostic, Severity, ValidationReport};
pub use explain::DiagnosticInfo;
pub use options::{
    ExternalHlsError, ExternalHlsMode, ExternalHlsObjects, ExternalHlsSet, ValidationOptions,
};
pub use render::{RenderOptions, RenderedReport, ReportSummary, Truncation};
pub use validator::{
    DiagnosticCounts, StreamValidateError, ValidationCompletion, ValidationCoverage,
    ValidationExecution, ValidationLimits, Validator,
};

/// Compact 32-bit set of `ExtendedLayerId` (`0..32`), iterating in ascending id order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct XLayerSet(u32);

impl XLayerSet {
    pub(crate) const fn from_mask(mask: u32) -> Self {
        Self(mask)
    }

    pub(crate) const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub(crate) const fn len(self) -> usize {
        self.0.count_ones() as usize
    }

    pub(crate) const fn contains(self, id: splot_core::types::ExtendedLayerId) -> bool {
        (self.0 & (1u32 << id.get())) != 0
    }

    pub(crate) const fn insert(&mut self, id: splot_core::types::ExtendedLayerId) -> bool {
        let bit = 1u32 << id.get();
        let added = (self.0 & bit) == 0;
        self.0 |= bit;
        added
    }

    pub(crate) const fn clear(&mut self) {
        self.0 = 0;
    }

    pub(crate) const fn union_with(&mut self, other: Self) {
        self.0 |= other.0;
    }

    pub(crate) const fn iter(self) -> XLayerIter {
        XLayerIter(self.0)
    }
}

pub(crate) struct XLayerIter(u32);

impl Iterator for XLayerIter {
    type Item = splot_core::types::ExtendedLayerId;

    fn next(&mut self) -> Option<Self::Item> {
        if self.0 == 0 {
            return None;
        }
        let bit = u8::try_from(self.0.trailing_zeros()).ok()?;
        self.0 &= self.0 - 1;
        Some(splot_core::types::ExtendedLayerId::from_bits(bit))
    }
}

/// Compact 8-bit set of `EmbeddedLayerId` (`0..8`), iterating in ascending id order.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct MLayerSet(u8);

impl MLayerSet {
    pub(crate) const fn from_mask(mask: u8) -> Self {
        Self(mask)
    }

    pub(crate) const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub(crate) const fn len(self) -> usize {
        self.0.count_ones() as usize
    }

    pub(crate) const fn contains(self, id: splot_core::types::EmbeddedLayerId) -> bool {
        (self.0 & (1u8 << id.get())) != 0
    }

    pub(crate) const fn insert(&mut self, id: splot_core::types::EmbeddedLayerId) -> bool {
        let bit = 1u8 << id.get();
        let added = (self.0 & bit) == 0;
        self.0 |= bit;
        added
    }

    pub(crate) const fn iter(self) -> MLayerIter {
        MLayerIter(self.0)
    }
}

pub(crate) struct MLayerIter(u8);

impl Iterator for MLayerIter {
    type Item = splot_core::types::EmbeddedLayerId;

    fn next(&mut self) -> Option<Self::Item> {
        if self.0 == 0 {
            return None;
        }
        let bit = u8::try_from(self.0.trailing_zeros()).ok()?;
        self.0 &= self.0 - 1;
        Some(splot_core::types::EmbeddedLayerId::from_bits(bit))
    }
}
