// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

//! AV2 bitstream syntax observation and bounded bit-span recording.

use crate::error::Error;
use crate::span::BitSpan;
use core::fmt;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
pub(crate) mod reader;
pub(crate) use reader::SyntaxReader;
pub_enums! {
    /// AV2 v1.0.0 bitstream descriptor used to read a syntax element (§ 4.11).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
    #[non_exhaustive]
    pub enum SyntaxDescriptor {
        /// `f(n)`: n bits, unsigned.
        F(u32),
        /// `uvlc()`: unsigned variable-length code.
        Uvlc,
        /// `svlc()`: signed variable-length code.
        Svlc,
        /// `leb128()`: little-endian groups of 7 bits.
        Leb128,
        /// `su(n)`: n bits, signed.
        Su(u32),
        /// `ns(n)`: unsigned value less than n.
        Ns(u32),
        /// `rg(n)`: Rice-Golomb code with an n-bit remainder.
        Rg(u32),
        /// `tu(mx)`: truncated unary code with maximum mx.
        Tu(u32),
        /// Subexponential code relative to a reference value.
        Subexp,
        /// Run of this many raw bytes.
        Bytes(usize),
    }
    /// Raw value of an observed or inferred AV2 syntax element.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
    #[non_exhaustive]
    pub enum SyntaxValue {
        /// One-bit flag.
        Bool(bool),
        /// Unsigned integer.
        Unsigned(u64),
        /// Signed integer.
        Signed(i64),
        /// Raw bytes; only the length is kept.
        Bytes {
            /// Length in bytes.
            len: usize,
        },
    }
    /// Nesting scope entered during syntax parsing.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    #[non_exhaustive]
    pub enum ScopeKind {
        /// Syntax structure, such as `tile_info()`.
        Structure {
            /// Name in the specification, without the parentheses.
            name: &'static str,
            /// Section number, such as `5.18.7.2`.
            spec_section: Option<&'static str>,
        },
        /// One iteration of a loop.
        LoopItem {
            /// Name of the loop variable or item.
            name: &'static str,
            /// Value of the loop variable.
            index: usize,
        },
        /// Branch that depends on an expression.
        Condition {
            /// The expression.
            condition: &'static str,
            /// Its value.
            taken: bool,
        },
    }
    /// Owned, serializable form of [`ScopeKind`] stored in a [`SyntaxTrace`].
    #[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
    #[non_exhaustive]
    pub enum RecordedScope {
        /// Syntax structure, such as `tile_info()`.
        Structure {
            /// Name in the specification, without the parentheses.
            name: Cow<'static, str>,
            /// Section number, such as `5.18.7.2`.
            spec_section: Option<Cow<'static, str>>,
        },
        /// One iteration of a loop.
        LoopItem {
            /// Name of the loop variable or item.
            name: Cow<'static, str>,
            /// Value of the loop variable.
            index: usize,
        },
        /// Branch that depends on an expression.
        Condition {
            /// The expression.
            condition: Cow<'static, str>,
            /// Its value.
            taken: bool,
        },
    }
    /// One event in a recorded [`SyntaxTrace`].
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[non_exhaustive]
    pub enum SyntaxEvent {
        /// Start of a scope; later events are in it until its `ExitScope`.
        EnterScope(RecordedScope),
        /// End of the scope that started last.
        ExitScope,
        /// Syntax element that is in the bitstream.
        FieldRead(RecordedFieldRead),
        /// Syntax element that is not in the bitstream.
        FieldAbsent(RecordedFieldAbsent),
    }
}
pub_structs! {
    /// A syntax field read directly from the bitstream.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct SyntaxFieldRead {
        /// Name in the specification.
        pub name: &'static str,
        /// Descriptor that decoded the element.
        pub descriptor: SyntaxDescriptor,
        /// Value before any offset or clip that the semantics add.
        pub value: SyntaxValue,
        /// Bits of the element, relative to the start of the OBU payload.
        pub span: BitSpan,
    }
    /// Owned, serializable form of [`SyntaxFieldRead`] stored in a [`SyntaxTrace`].
    #[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub struct RecordedFieldRead {
        /// Name in the specification.
        pub name: Cow<'static, str>,
        /// Descriptor that decoded the element.
        pub descriptor: SyntaxDescriptor,
        /// Value before any offset or clip that the semantics add.
        pub value: SyntaxValue,
        /// Bits of the element, relative to the start of the OBU payload.
        pub span: BitSpan,
    }
    /// A syntax field absent from the bitstream because of a syntax condition.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct SyntaxFieldAbsent {
        /// Name in the specification.
        pub name: &'static str,
        /// Expression that is the reason for the absence.
        pub condition: &'static str,
        /// Value that the specification gives to the absent element, if any.
        pub inferred: Option<SyntaxValue>,
    }
    /// Owned, serializable form of [`SyntaxFieldAbsent`] stored in a [`SyntaxTrace`].
    #[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
    pub struct RecordedFieldAbsent {
        /// Name in the specification.
        pub name: Cow<'static, str>,
        /// Expression that is the reason for the absence.
        pub condition: Cow<'static, str>,
        /// Value that the specification gives to the absent element, if any.
        pub inferred: Option<SyntaxValue>,
    }
    /// A parse error reported with its exact OBU-payload-relative bit position.
    #[derive(Debug)]
    pub struct SyntaxErrorRef<'a> {
        /// Position of the failure, relative to the start of the OBU payload.
        pub bit_offset: u64,
        /// Element that failed; `None` when no single element is the cause.
        pub field: Option<&'static str>,
        /// The parse error.
        pub error: &'a Error,
    }
    /// Owned, serializable form of [`SyntaxErrorRef`] stored in a [`SyntaxTrace`].
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct RecordedSyntaxError {
        /// Position of the failure, relative to the start of the OBU payload.
        pub bit_offset: u64,
        /// Element that failed; `None` when no single element is the cause.
        pub field: Option<Cow<'static, str>>,
        /// Text of the parse error.
        pub message: String,
    }
    /// Caller-configured bounds on recorded syntax output for hostile input.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub struct SyntaxLimits {
        /// Maximum number of recorded scopes and fields.
        pub max_elements: usize,
        /// Maximum nesting of recorded scopes.
        pub max_depth: usize,
    }
    /// Bounded, serializable trace collected by [`SyntaxRecorder`].
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct SyntaxTrace {
        /// Recorded events in bitstream order.
        pub events: Vec<SyntaxEvent>,
        /// Error that ended the parse, if any.
        pub error: Option<RecordedSyntaxError>,
        /// Events are missing because of `max_elements`.
        pub elements_truncated: bool,
        /// Events are missing because of `max_depth`.
        pub depth_truncated: bool,
        /// Number of scopes and fields, also those that are not recorded.
        pub total_observed: usize,
        /// Deepest nesting, also when it is not recorded.
        pub max_depth_reached: usize,
    }
}
impl fmt::Display for SyntaxDescriptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::F(n) => write!(f, "f({n})"),
            Self::Uvlc => f.write_str("uvlc()"),
            Self::Svlc => f.write_str("svlc()"),
            Self::Leb128 => f.write_str("leb128()"),
            Self::Su(n) => write!(f, "su({n})"),
            Self::Ns(n) => write!(f, "ns({n})"),
            Self::Rg(n) => write!(f, "rg({n})"),
            Self::Tu(mx) => write!(f, "tu({mx})"),
            Self::Subexp => f.write_str("subexp"),
            Self::Bytes(len) => write!(f, "bytes({len})"),
        }
    }
}
macro_rules! impl_syntax_value_from {
    ($($src:ty => $v:ident($conv:expr)),+ $(,)?) => {
        $(impl From<$src> for SyntaxValue {
            fn from(v: $src) -> Self { Self::$v($conv(v)) }
        })+
    };
}
impl_syntax_value_from!(bool => Bool(|v| v), u8 => Unsigned(u64::from), u32 => Unsigned(u64::from), i32 => Signed(i64::from));
impl fmt::Display for SyntaxValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Bool(v) => write!(f, "{}", u8::from(v)),
            Self::Unsigned(v) => write!(f, "{v}"),
            Self::Signed(v) => write!(f, "{v}"),
            Self::Bytes { len } => write!(f, "<{len} bytes>"),
        }
    }
}
impl From<ScopeKind> for RecordedScope {
    fn from(scope: ScopeKind) -> Self {
        match scope {
            ScopeKind::Structure { name, spec_section } => Self::Structure {
                name: Cow::Borrowed(name),
                spec_section: spec_section.map(Cow::Borrowed),
            },
            ScopeKind::LoopItem { name, index } => Self::LoopItem {
                name: Cow::Borrowed(name),
                index,
            },
            ScopeKind::Condition { condition, taken } => Self::Condition {
                condition: Cow::Borrowed(condition),
                taken,
            },
        }
    }
}
impl From<SyntaxFieldRead> for RecordedFieldRead {
    fn from(f: SyntaxFieldRead) -> Self {
        Self {
            name: Cow::Borrowed(f.name),
            descriptor: f.descriptor,
            value: f.value,
            span: f.span,
        }
    }
}
impl From<SyntaxFieldAbsent> for RecordedFieldAbsent {
    fn from(f: SyntaxFieldAbsent) -> Self {
        Self {
            name: Cow::Borrowed(f.name),
            condition: Cow::Borrowed(f.condition),
            inferred: f.inferred,
        }
    }
}
/// Observer receiving AV2 syntax structure, field, and error events during parsing.
pub trait SyntaxObserver {
    /// Called when entering a syntax structure, loop iteration, or condition.
    fn enter_scope(&mut self, scope: ScopeKind);
    /// Called when leaving the most recently entered scope.
    fn exit_scope(&mut self);
    /// Called after a syntax element is read from the bitstream.
    fn on_field_read(&mut self, field: SyntaxFieldRead);
    /// Called when a conditional syntax element is absent from the bitstream.
    fn on_field_absent(&mut self, field: SyntaxFieldAbsent);
    /// Called when parsing fails, after all prior fields have been reported.
    fn on_error(&mut self, event: SyntaxErrorRef<'_>);
    #[doc(hidden)]
    #[inline]
    fn is_noop(&self) -> bool {
        false
    }
}
impl<T: SyntaxObserver + ?Sized> SyntaxObserver for &mut T {
    #[inline]
    fn enter_scope(&mut self, scope: ScopeKind) {
        (**self).enter_scope(scope);
    }
    #[inline]
    fn exit_scope(&mut self) {
        (**self).exit_scope();
    }
    #[inline]
    fn on_field_read(&mut self, field: SyntaxFieldRead) {
        (**self).on_field_read(field);
    }
    #[inline]
    fn on_field_absent(&mut self, field: SyntaxFieldAbsent) {
        (**self).on_field_absent(field);
    }
    #[inline]
    fn on_error(&mut self, event: SyntaxErrorRef<'_>) {
        (**self).on_error(event);
    }
    #[expect(
        clippy::inline_always,
        reason = "allows static observer branches to fold away in hot parsers"
    )]
    #[inline(always)]
    fn is_noop(&self) -> bool {
        (**self).is_noop()
    }
}
/// Zero-sized observer that discards all events at zero runtime cost.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopObserver;
impl SyntaxObserver for NoopObserver {
    #[inline(always)]
    fn enter_scope(&mut self, _scope: ScopeKind) {}
    #[inline(always)]
    fn exit_scope(&mut self) {}
    #[inline(always)]
    fn on_field_read(&mut self, _field: SyntaxFieldRead) {}
    #[inline(always)]
    fn on_field_absent(&mut self, _field: SyntaxFieldAbsent) {}
    #[inline(always)]
    fn on_error(&mut self, _event: SyntaxErrorRef<'_>) {}
    #[expect(
        clippy::inline_always,
        reason = "allows static observer branches to fold away in hot parsers"
    )]
    #[inline(always)]
    fn is_noop(&self) -> bool {
        true
    }
}
impl SyntaxLimits {
    /// Default element limit (`16_384`).
    pub const DEFAULT_MAX_ELEMENTS: usize = 16_384;
    /// Default nesting depth limit (`32`).
    pub const DEFAULT_MAX_DEPTH: usize = 32;
    /// Creates explicit bounds for [`SyntaxRecorder`].
    pub const fn new(max_elements: usize, max_depth: usize) -> Self {
        Self {
            max_elements,
            max_depth,
        }
    }
}
impl Default for SyntaxLimits {
    fn default() -> Self {
        Self::new(Self::DEFAULT_MAX_ELEMENTS, Self::DEFAULT_MAX_DEPTH)
    }
}
impl SyntaxTrace {
    /// Returns `true` if either element or depth truncation occurred.
    pub const fn is_truncated(&self) -> bool {
        self.elements_truncated || self.depth_truncated
    }
    /// Iterates over all recorded fields read from the bitstream.
    pub fn fields_read(&self) -> impl Iterator<Item = &RecordedFieldRead> {
        self.events.iter().filter_map(|e| match e {
            SyntaxEvent::FieldRead(f) => Some(f),
            _ => None,
        })
    }
    /// Iterates over all recorded absent / inferred fields.
    pub fn fields_absent(&self) -> impl Iterator<Item = &RecordedFieldAbsent> {
        self.events.iter().filter_map(|e| match e {
            SyntaxEvent::FieldAbsent(f) => Some(f),
            _ => None,
        })
    }
}
/// Bounded [`SyntaxObserver`] that records events into a [`SyntaxTrace`].
#[derive(Debug, Clone, Default)]
pub struct SyntaxRecorder {
    limits: SyntaxLimits,
    events: Vec<SyntaxEvent>,
    error: Option<RecordedSyntaxError>,
    recorded_elements: usize,
    total_observed: usize,
    actual_depth: usize,
    recorded_depth: usize,
    max_depth_reached: usize,
    elements_truncated: bool,
    depth_truncated: bool,
    scope_recorded_stack: Vec<bool>,
}
impl SyntaxRecorder {
    /// Creates a recorder with the given element and nesting limits.
    pub fn new(limits: SyntaxLimits) -> Self {
        Self {
            limits,
            ..Self::default()
        }
    }
    /// Creates a recorder with [`SyntaxLimits::default`].
    pub fn with_default_limits() -> Self {
        Self::new(SyntaxLimits::default())
    }
    /// Consumes the recorder and returns the collected [`SyntaxTrace`].
    pub fn finish(self) -> SyntaxTrace {
        SyntaxTrace {
            events: self.events,
            error: self.error,
            elements_truncated: self.elements_truncated,
            depth_truncated: self.depth_truncated,
            total_observed: self.total_observed,
            max_depth_reached: self.max_depth_reached,
        }
    }
    /// Returns the number of elements recorded so far (excluding `ExitScope`).
    pub const fn recorded_elements(&self) -> usize {
        self.recorded_elements
    }
    fn can_record_element(&mut self) -> bool {
        self.total_observed = self.total_observed.saturating_add(1);
        if self.recorded_elements >= self.limits.max_elements {
            self.elements_truncated = true;
            return false;
        }
        if self.actual_depth > self.limits.max_depth {
            self.depth_truncated = true;
            return false;
        }
        true
    }
    fn record_dropped(&mut self) {
        self.total_observed = self.total_observed.saturating_add(1);
        if self.actual_depth > self.limits.max_depth {
            self.depth_truncated = true;
        }
    }
    fn record_leaf(&mut self, event: SyntaxEvent) {
        if !self.scope_recorded_stack.last().copied().unwrap_or(true) {
            self.record_dropped();
        } else if self.can_record_element() {
            self.recorded_elements = self.recorded_elements.saturating_add(1);
            self.events.push(event);
        }
    }
}
impl SyntaxObserver for SyntaxRecorder {
    fn enter_scope(&mut self, scope: ScopeKind) {
        self.actual_depth = self.actual_depth.saturating_add(1);
        self.max_depth_reached = self.max_depth_reached.max(self.actual_depth);
        let recorded = if !self.scope_recorded_stack.last().copied().unwrap_or(true) {
            self.record_dropped();
            false
        } else if self.can_record_element() {
            self.recorded_elements = self.recorded_elements.saturating_add(1);
            self.recorded_depth = self.recorded_depth.saturating_add(1);
            self.events.push(SyntaxEvent::EnterScope(scope.into()));
            true
        } else {
            false
        };
        if self.scope_recorded_stack.len() <= self.limits.max_depth.saturating_add(1) {
            self.scope_recorded_stack.push(recorded);
        }
    }
    fn exit_scope(&mut self) {
        let recorded = if self.actual_depth <= self.scope_recorded_stack.len() {
            self.scope_recorded_stack.pop().unwrap_or(false)
        } else {
            false
        };
        self.actual_depth = self.actual_depth.saturating_sub(1);
        if recorded {
            self.recorded_depth = self.recorded_depth.saturating_sub(1);
            self.events.push(SyntaxEvent::ExitScope);
        }
    }
    fn on_field_read(&mut self, field: SyntaxFieldRead) {
        self.record_leaf(SyntaxEvent::FieldRead(field.into()));
    }
    fn on_field_absent(&mut self, field: SyntaxFieldAbsent) {
        self.record_leaf(SyntaxEvent::FieldAbsent(field.into()));
    }
    fn on_error(&mut self, event: SyntaxErrorRef<'_>) {
        if self.error.is_none() {
            self.error = Some(RecordedSyntaxError {
                bit_offset: event.bit_offset,
                field: event.field.map(Cow::Borrowed),
                message: event.error.to_string(),
            });
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::ByteOffset;
    fn read_ev(name: &'static str, bits: u32, value: SyntaxValue, off: u64) -> SyntaxFieldRead {
        SyntaxFieldRead {
            name,
            descriptor: SyntaxDescriptor::F(bits),
            value,
            span: BitSpan::new(off, u64::from(bits)),
        }
    }
    #[test]
    fn recorder_enforces_limits_and_scope_balance() {
        let mut r = SyntaxRecorder::new(SyntaxLimits::new(2, 8));
        r.enter_scope(ScopeKind::Structure {
            name: "outer",
            spec_section: Some("5.4"),
        });
        r.on_field_read(read_ev("a", 1, SyntaxValue::Bool(true), 0));
        r.on_field_read(read_ev("b", 3, SyntaxValue::Unsigned(5), 1));
        r.on_error(SyntaxErrorRef {
            bit_offset: 4,
            field: Some("c"),
            error: &Error::UnexpectedEof {
                offset: ByteOffset::new(0),
                needed: 1,
            },
        });
        r.exit_scope();
        let t = r.finish();
        assert!(t.elements_truncated && !t.depth_truncated && t.total_observed == 3);
        assert_eq!((t.fields_read().count(), t.events.len()), (1, 3));
        assert!(matches!(
            t.events.as_slice(),
            [
                SyntaxEvent::EnterScope(_),
                SyntaxEvent::FieldRead(_),
                SyntaxEvent::ExitScope
            ]
        ));
        let err = t.error.as_ref().unwrap();
        assert_eq!((err.bit_offset, err.field.as_deref()), (4, Some("c")));
        let mut r = SyntaxRecorder::new(SyntaxLimits::new(16, 1));
        r.enter_scope(ScopeKind::Structure {
            name: "level1",
            spec_section: None,
        });
        r.enter_scope(ScopeKind::Structure {
            name: "level2",
            spec_section: None,
        });
        r.on_field_read(read_ev("deep_field", 1, SyntaxValue::Bool(false), 0));
        r.exit_scope();
        r.on_field_read(read_ev("outer_field", 2, SyntaxValue::Unsigned(3), 1));
        r.exit_scope();
        let t = r.finish();
        assert!(t.depth_truncated && !t.elements_truncated && t.max_depth_reached == 2);
        assert_eq!(
            t.fields_read().map(|f| f.name.as_ref()).collect::<Vec<_>>(),
            vec!["outer_field"]
        );
    }
}
