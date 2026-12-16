// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! Structured validation diagnostics and reports.

use core::fmt;

use serde::Serialize;
use splot_core::span::{BitOffset, ByteOffset};

/// Severity of a [`Diagnostic`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Severity {
    /// A bitstream conformance violation.
    Error,
    /// A non-fatal concern worth surfacing.
    Warning,
    /// Informational only.
    Info,
}

impl fmt::Display for Severity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Error => "ERROR",
            Self::Warning => "WARNING",
            Self::Info => "INFO",
        })
    }
}

/// A single validator finding with a stable rule id and location.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Diagnostic {
    /// Stable, machine-readable rule identifier (e.g. `"obu-header/global-xlayer-required"`).
    pub rule_id: String,
    /// AV2 spec section the rule derives from (e.g. `"6.2.2"`), if any.
    pub spec_section: Option<String>,
    /// Severity of the finding.
    pub severity: Severity,
    /// Byte offset the finding applies to, if known.
    pub byte_offset: Option<ByteOffset>,
    /// Bit offset within [`Diagnostic::byte_offset`], if known.
    pub bit_offset: Option<BitOffset>,
    /// Human-readable message.
    pub message: String,
}

impl Diagnostic {
    /// Creates a diagnostic with the given severity, rule id, and message.
    #[must_use]
    pub fn new(severity: Severity, rule_id: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            rule_id: rule_id.into(),
            spec_section: None,
            severity,
            byte_offset: None,
            bit_offset: None,
            message: message.into(),
        }
    }
    /// Creates an [`Severity::Error`] diagnostic.
    #[must_use]
    pub fn error(rule_id: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(Severity::Error, rule_id, message)
    }
    /// Creates a [`Severity::Warning`] diagnostic.
    #[must_use]
    pub fn warning(rule_id: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(Severity::Warning, rule_id, message)
    }
    /// Creates a [`Severity::Info`] diagnostic.
    #[must_use]
    pub fn info(rule_id: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(Severity::Info, rule_id, message)
    }
    /// Sets the spec section.
    #[must_use]
    pub fn with_spec_section(mut self, section: impl Into<String>) -> Self {
        self.spec_section = Some(section.into());
        self
    }
    /// Sets the byte offset.
    #[must_use]
    pub fn with_byte_offset(mut self, offset: ByteOffset) -> Self {
        self.byte_offset = Some(offset);
        self
    }
    /// Sets the bit offset.
    #[must_use]
    pub fn with_bit_offset(mut self, offset: BitOffset) -> Self {
        self.bit_offset = Some(offset);
        self
    }
    pub(crate) fn at(
        sev: Severity,
        id: &'static str,
        sec: &'static str,
        off: ByteOffset,
        msg: impl Into<String>,
    ) -> Self {
        Self::new(sev, id, msg)
            .with_spec_section(sec)
            .with_byte_offset(off)
    }
    pub(crate) fn err_fmt(
        id: &'static str,
        sec: &'static str,
        off: ByteOffset,
        args: fmt::Arguments<'_>,
    ) -> Self {
        Self::at(Severity::Error, id, sec, off, std::fmt::format(args))
    }
    pub(crate) fn err_bit(
        id: &'static str,
        sec: &'static str,
        off: ByteOffset,
        bit: BitOffset,
        args: fmt::Arguments<'_>,
    ) -> Self {
        Self::err_fmt(id, sec, off, args).with_bit_offset(bit)
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.severity, self.rule_id)?;
        if let Some(sec) = &self.spec_section {
            write!(f, " (§{sec})")?;
        }
        if let Some(off) = self.byte_offset {
            write!(f, " @byte {off}")?;
            if let Some(bit) = self.bit_offset {
                write!(f, ".{bit}")?;
            }
        }
        write!(f, ": {}", self.message)
    }
}

/// A collection of [`Diagnostic`]s produced by validating one bitstream.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ValidationReport {
    /// All diagnostics, in the order they were produced.
    pub diagnostics: Vec<Diagnostic>,
}

impl ValidationReport {
    /// Creates an empty report.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
    /// Appends a diagnostic.
    pub fn push(&mut self, diagnostic: Diagnostic) {
        self.diagnostics.push(diagnostic);
    }
    pub(crate) fn push_at(
        &mut self,
        sev: Severity,
        id: &'static str,
        sec: &'static str,
        off: ByteOffset,
        msg: impl Into<String>,
    ) {
        self.push(Diagnostic::at(sev, id, sec, off, msg));
    }
    pub(crate) fn err(
        &mut self,
        id: &'static str,
        sec: &'static str,
        off: ByteOffset,
        msg: impl Into<String>,
    ) {
        self.push_at(Severity::Error, id, sec, off, msg);
    }
    pub(crate) fn info(
        &mut self,
        id: &'static str,
        sec: &'static str,
        off: ByteOffset,
        msg: impl Into<String>,
    ) {
        self.push_at(Severity::Info, id, sec, off, msg);
    }
    pub(crate) fn push_fmt(
        &mut self,
        sev: Severity,
        id: &'static str,
        sec: &'static str,
        off: ByteOffset,
        args: fmt::Arguments<'_>,
    ) {
        self.push_at(sev, id, sec, off, std::fmt::format(args));
    }
    pub(crate) fn err_bit(
        &mut self,
        id: &'static str,
        sec: &'static str,
        off: ByteOffset,
        bit: BitOffset,
        args: fmt::Arguments<'_>,
    ) {
        self.push(Diagnostic::err_bit(id, sec, off, bit, args));
    }
    /// Returns `true` if there are no [`Severity::Error`] diagnostics.
    #[must_use]
    pub fn is_conformant(&self) -> bool {
        !self
            .diagnostics
            .iter()
            .any(|d| d.severity == Severity::Error)
    }
    /// Iterates over the error diagnostics.
    pub fn errors(&self) -> impl Iterator<Item = &Diagnostic> {
        self.diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Error)
    }
    /// Iterates over the warning diagnostics.
    pub fn warnings(&self) -> impl Iterator<Item = &Diagnostic> {
        self.diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Warning)
    }
}

macro_rules! emit_err {
    ($r:expr, $off:expr, $id:expr, $sec:expr; $($fmt:tt)+) => { $r.push_fmt($crate::diagnostic::Severity::Error, $id, $sec, $off, format_args!($($fmt)+)) };
}
macro_rules! emit_warn {
    ($r:expr, $off:expr, $id:expr, $sec:expr; $($fmt:tt)+) => { $r.push_fmt($crate::diagnostic::Severity::Warning, $id, $sec, $off, format_args!($($fmt)+)) };
}
macro_rules! diag_err {
    ($off:expr, $id:expr, $sec:expr; $($fmt:tt)+) => { $crate::diagnostic::Diagnostic::err_fmt($id, $sec, $off, format_args!($($fmt)+)) };
}
macro_rules! emit_bit {
    ($r:expr, $off:expr, $bit:expr, $id:expr, $sec:expr; $($fmt:tt)+) => { $r.err_bit($id, $sec, $off, $bit, format_args!($($fmt)+)) };
}
macro_rules! check_err {
    ($c:expr => $r:expr, $off:expr, $id:expr, $sec:expr; $($fmt:tt)+) => { if $c { $r.push_fmt($crate::diagnostic::Severity::Error, $id, $sec, $off, format_args!($($fmt)+)); } };
}
macro_rules! check_warn {
    ($c:expr => $r:expr, $off:expr, $id:expr, $sec:expr; $($fmt:tt)+) => { if $c { $r.push_fmt($crate::diagnostic::Severity::Warning, $id, $sec, $off, format_args!($($fmt)+)); } };
}
macro_rules! check_bit {
    ($c:expr => $r:expr, $off:expr, $bit:expr, $id:expr, $sec:expr; $($fmt:tt)+) => { if $c { $r.err_bit($id, $sec, $off, $bit, format_args!($($fmt)+)); } };
}
macro_rules! match_err {
    (@munch $v:expr, $r:expr, $off:expr; [$(($($arm:tt)+))*]) => {
        match $v { $($($arm)+,)* }
    };
    (@munch $v:expr, $r:expr, $off:expr; [$(($($arm:tt)+))*] _;) => {
        match $v { $($($arm)+,)* _ => {} }
    };
    (@munch $v:expr, $r:expr, $off:expr; [$(($($arm:tt)+))*] $p:pat $(if $g:expr)? => $id:expr, $sec:expr, ($($fmt:tt)+); $($rest:tt)*) => {
        $crate::diagnostic::match_err!(@munch $v, $r, $off; [$(($($arm)+))* ($p $(if $g)? => $crate::diagnostic::emit_err!($r, $off, $id, $sec; $($fmt)+))] $($rest)*)
    };
    ($v:expr => $r:expr, $off:expr; $($rest:tt)*) => {
        $crate::diagnostic::match_err!(@munch $v, $r, $off; [] $($rest)*)
    };
}
pub(crate) use {
    check_bit, check_err, check_warn, diag_err, emit_bit, emit_err, emit_warn, match_err,
};

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn report_and_display_basics() {
        let mut r = ValidationReport::new();
        assert!(r.is_conformant() && r.errors().count() == 0);
        r.push(Diagnostic::warning("w", "a warning"));
        assert!(r.is_conformant());
        let d = Diagnostic::error("obu-header/x", "bad")
            .with_spec_section("6.2.2")
            .with_byte_offset(ByteOffset::new(5));
        assert_eq!(d.to_string(), "[ERROR] obu-header/x (§6.2.2) @byte 5: bad");
        r.push(d);
        assert!(!r.is_conformant() && r.errors().count() == 1 && r.warnings().count() == 1);
    }
}
