// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{CDF_COUNT_SHIFT, CdfStorage};
use std::sync::{Mutex, MutexGuard};
pub_enums! {
    /// Arithmetic coding operation that produced a value.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    #[non_exhaustive]
    pub enum EntropyCoding { Cdf, Bypass, Unary }
    /// Reason that a symbol observation stopped.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum EntropyCaptureStop { Limit, Cancelled, AllocationFailed }
}
pub_structs! {
    /// CDF row immediately before the decoder read the symbol.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct EntropyCdf { pub cutoffs: [u16; 7], pub arity: u8, pub rate_index: u8, pub adaptation_count: u8, pub updates: bool }
    /// Authoritative syntax read and its CDF selection context.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct EntropySyntax { pub key: &'static str, pub context: &'static str, pub values: [u16; 3] }
    /// One captured range decoder operation within a selected scope.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct EntropySymbol {
        pub ordinal: u64, pub syntax: Option<EntropySyntax>, pub(super) scope_tag: Option<[u32; 4]>,
        pub value: u32, pub coding: EntropyCoding, pub bypass_bits: u8,
        pub cdf: Option<EntropyCdf>, pub range: u16, pub interval: u16,
    }
    /// Bounded entropy observations from one decoder scope.
    #[derive(Debug, Default)]
    #[non_exhaustive]
    pub struct EntropyCapture {
        pub symbols: Vec<EntropySymbol>, pub stopped: Option<EntropyCaptureStop>, pub end_ordinal: u64,
        next_syntax: Option<EntropySyntax>, scope_tag: Option<[u32; 4]>,
    }
}
impl EntropyCdf {
    pub(super) fn new<T: CdfStorage>(cdf: &[T], arity: usize, updates: bool) -> Self {
        let mut cutoffs = [0; 7];
        for (dst, src) in cutoffs.iter_mut().zip(&cdf[..arity - 1]) {
            *dst = src.to_u32() as u16;
        }
        let state = cdf[arity - 1].to_u32();
        Self {
            cutoffs,
            arity: arity as u8,
            updates,
            rate_index: (state & ((1 << CDF_COUNT_SHIFT) - 1)) as u8,
            adaptation_count: (state >> CDF_COUNT_SHIFT) as u8,
        }
    }
}
impl EntropySyntax {
    /// Identifies a syntax read and its CDF selector arguments.
    pub const fn new(key: &'static str, context: &'static str, values: [u16; 3]) -> Self {
        Self {
            key,
            context,
            values,
        }
    }
}
impl EntropySymbol {
    /// Returns the caller-supplied scope tag for this read.
    pub const fn scope_tag(&self) -> Option<[u32; 4]> {
        self.scope_tag
    }
    /// Estimates coding cost in bits (`log2(range / interval)` for CDF, `bypass_bits` otherwise).
    pub fn estimated_bits(self) -> Option<f64> {
        if self.coding != EntropyCoding::Cdf {
            return Some(f64::from(self.bypass_bits));
        }
        (self.interval > 0 && self.interval <= self.range)
            .then(|| (f64::from(self.range) / f64::from(self.interval)).log2())
    }
}
/// Record sink shared by an observing decoder and its temporary state copies.
pub struct EntropyObserver {
    capture: Mutex<EntropyCapture>,
    start: u64,
    limit: usize,
    cancelled: Box<dyn Fn() -> bool + Send + Sync>,
}
impl std::fmt::Debug for EntropyObserver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EntropyObserver").finish_non_exhaustive()
    }
}
impl EntropyObserver {
    /// Creates a sink bounded by event count and reserved bytes.
    pub fn new(
        max_events: usize,
        max_bytes: usize,
        cancelled: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            capture: Mutex::default(),
            start: 0,
            limit: max_events.min(max_bytes / size_of::<EntropySymbol>()),
            cancelled: Box::new(cancelled),
        }
    }
    /// Records only reads starting at or after `ordinal`.
    #[must_use]
    pub fn with_start(mut self, ordinal: u64) -> Self {
        self.start = ordinal;
        self
    }
    fn lock(&self) -> MutexGuard<'_, EntropyCapture> {
        self.capture
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    /// Returns the observations after all decoder copies release this observer.
    pub fn into_capture(self) -> EntropyCapture {
        self.capture
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    pub(super) fn annotate(&self, syntax: EntropySyntax) {
        self.lock().next_syntax = Some(syntax);
    }
    pub(super) fn replace_scope_tag(&self, tag: Option<[u32; 4]>) -> Option<[u32; 4]> {
        core::mem::replace(&mut self.lock().scope_tag, tag)
    }
    pub(super) fn push(&self, mut event: EntropySymbol) {
        let mut capture = self.lock();
        event.ordinal = capture.end_ordinal;
        event.syntax = capture.next_syntax.take();
        event.scope_tag = capture.scope_tag;
        capture.end_ordinal += u64::from(event.bypass_bits.max(1));
        if event.ordinal < self.start || capture.stopped.is_some() {
            return;
        }
        capture.stopped = if (self.cancelled)() {
            Some(EntropyCaptureStop::Cancelled)
        } else if capture.symbols.len() == self.limit {
            Some(EntropyCaptureStop::Limit)
        } else {
            let cur = capture.symbols.capacity();
            let next = cur.saturating_mul(2).max(16).min(self.limit);
            if capture.symbols.len() != cur || capture.symbols.try_reserve_exact(next - cur).is_ok()
            {
                capture.symbols.push(event);
                None
            } else {
                Some(EntropyCaptureStop::AllocationFailed)
            }
        };
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::symbol::SymbolDecoder;
    #[test]
    fn observation_precedes_adaptation_and_estimates_bits() {
        let (mut dec, obs, mut row) = (
            SymbolDecoder::new(&[0x00, 0x80]).unwrap(),
            EntropyObserver::new(2, usize::MAX, || false),
            [16384, 0, 0],
        );
        dec.with_entropy_observer(&obs, |scoped| {
            assert_eq!(scoped.read_trusted(&mut row), 0);
            assert_eq!(row, [17408, 1 << CDF_COUNT_SHIFT, 0]);
            let mut copied = scoped.clone();
            assert_eq!(copied.read_trusted(&mut row), 0);
            *scoped = copied;
        });
        let (mut ord, mut orow) = (SymbolDecoder::new(&[0x00, 0x80]).unwrap(), [16384, 0, 0]);
        for _ in 0..2 {
            assert_eq!(ord.read_trusted(&mut orow), 0);
        }
        assert_eq!(
            (dec.checkpoint(), row, dec.read_trusted(&mut row)),
            (ord.checkpoint(), orow, ord.read_trusted(&mut orow))
        );
        assert_eq!(dec.checkpoint(), ord.checkpoint());
        let cap = obs.into_capture();
        assert_eq!((cap.stopped, cap.end_ordinal), (None, 2));
        let (c0, c1) = (cap.symbols[0].cdf.unwrap(), cap.symbols[1].cdf.unwrap());
        assert_eq!(
            (
                (c0.cutoffs[0], c0.adaptation_count),
                (c1.cutoffs[0], c1.adaptation_count)
            ),
            ((16384, 0), (17408, 1))
        );
        let mut s = EntropySymbol {
            ordinal: 0,
            syntax: None,
            scope_tag: None,
            value: 0,
            coding: EntropyCoding::Cdf,
            bypass_bits: 0,
            cdf: None,
            range: 32768,
            interval: 8192,
        };
        assert_eq!(s.estimated_bits(), Some(2.0));
        s.interval = 32768;
        assert_eq!(s.estimated_bits(), Some(0.0));
        s.interval = 0;
        assert_eq!(s.estimated_bits(), None);
        s.interval = 65535;
        assert_eq!(s.estimated_bits(), None);
        s.coding = EntropyCoding::Unary;
        s.bypass_bits = 5;
        assert_eq!(s.estimated_bits(), Some(5.0));
    }
}
