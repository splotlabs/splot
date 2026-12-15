// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use std::sync::{Mutex, MutexGuard};

use super::{BypassRun, CDF_COUNT_SHIFT, CdfStorage, SymbolDecoder};

/// The arithmetic coding operation that produced a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum EntropyCoding {
    /// One AV2 § 8.2.6 CDF-coded symbol.
    Cdf,
    /// One or more equiprobable AV2 § 8.2.3 bypass bits, most significant bit first.
    Bypass,
    /// A truncated unary value read through bypass coding.
    Unary,
}

/// A CDF row at an operation boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct EntropyCdf {
    /// Ascending Q15 cutoffs. Only the first `arity - 1` entries apply.
    pub cutoffs: [u16; 7],
    /// Number of symbols in the row.
    pub arity: u8,
    /// Index in the AV2 adaptation rate table.
    pub rate_index: u8,
    /// Number of adaptations, capped at 32.
    pub adaptation_count: u8,
    /// Whether this read adapts the row.
    pub updates: bool,
}

impl EntropyCdf {
    pub(super) fn new<T: CdfStorage>(cdf: &[T], arity: usize, updates: bool) -> Self {
        let mut cutoffs = [0; 7];
        for (cutoff, source) in cutoffs.iter_mut().zip(&cdf[..arity - 1]) {
            *cutoff = source.to_u32() as u16;
        }
        let state = cdf[arity - 1].to_u32();
        Self {
            cutoffs,
            arity: arity as u8,
            rate_index: (state & ((1 << CDF_COUNT_SHIFT) - 1)) as u8,
            adaptation_count: (state >> CDF_COUNT_SHIFT) as u8,
            updates,
        }
    }
}

/// An authoritative syntax read and its CDF selection context.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct EntropySyntax {
    /// Stable syntax name within the evidence schema.
    pub key: &'static str,
    /// CDF selector arguments in schema order.
    pub context: &'static str,
    /// CDF selector values in the same order as the argument names.
    pub values: [u16; 3],
}

impl EntropySyntax {
    /// Identifies a syntax read and its CDF selector arguments.
    #[must_use]
    pub const fn new(key: &'static str, context: &'static str, values: [u16; 3]) -> Self {
        Self {
            key,
            context,
            values,
        }
    }
}

/// Logical AV2 § 8.2 registers at a read boundary. Buffered lookahead is excluded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct EntropyState {
    /// Normalized SymbolRange.
    pub range: u16,
    /// SymbolValue in the active window.
    pub value: u16,
    /// Signed SymbolMaxBits. Negative values count zero padding.
    pub max_bits: i64,
    /// Tile-relative input position in bits. This stops at the payload end.
    pub consumed_bits: u64,
}

/// One captured range decoder operation within a selected scope.
///
/// The state of a batched bypass read includes only its consumed prefix.
/// The tile cursor measures input to the value window. It does not assign
/// a separate payload span to each operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct EntropySymbol {
    /// Zero-based ordinal within the scope. A multi-bit read advances by its bit count.
    pub ordinal: u64,
    /// Syntax identity and CDF selection arguments, when captured.
    pub syntax: Option<EntropySyntax>,
    pub(super) scope_tag: Option<[u32; 4]>,
    /// The decoded symbol or bypass value.
    pub value: u32,
    /// The coding operation.
    pub coding: EntropyCoding,
    /// Number of bypass bits. This is zero for CDF symbols.
    pub bypass_bits: u8,
    /// Pre-update probability state, available for CDF reads.
    pub cdf: Option<EntropyCdf>,
    /// The same row after the update decision, including unchanged rows.
    pub cdf_after: Option<EntropyCdf>,
    /// Registers before the first bit or symbol of this operation.
    pub before: EntropyState,
    /// Registers after normalization and any probability update.
    pub after: EntropyState,
    /// Decrease of SymbolMaxBits during § 8.2.6 normalization, including padding.
    /// Bypass reads use `bypass_bits` instead.
    pub normalization_bits: u8,
    /// The effective CDF range before the read. Zero for bypass coding.
    pub range: u16,
    /// The chosen interval width before renormalization.
    pub interval: u16,
}

impl EntropySymbol {
    /// Returns the scope tag supplied by the caller for this read.
    #[must_use]
    pub const fn scope_tag(&self) -> Option<[u32; 4]> {
        self.scope_tag
    }

    /// Estimates the coding cost as `log2(range / interval)` for CDF reads. Each equiprobable bypass bit costs one bit. Returns `None` if a CDF interval is empty or exceeds the range. The estimate excludes termination and padding.
    #[must_use]
    pub fn estimated_bits(self) -> Option<f64> {
        if self.coding != EntropyCoding::Cdf {
            return Some(f64::from(self.bypass_bits));
        }
        (self.interval > 0 && self.interval <= self.range)
            .then(|| (f64::from(self.range) / f64::from(self.interval)).log2())
    }
}

/// Reason that a symbol observation stopped.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum EntropyCaptureStop {
    /// A record or byte limit prevented the next record.
    Limit,
    /// The cancellation predicate returned true.
    Cancelled,
    /// The capture could not reserve record storage.
    AllocationFailed,
}

/// Bounded entropy observations from one decoder scope.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct EntropyCapture {
    /// The recorded reads in decode order, from the observer's start ordinal.
    pub symbols: Vec<EntropySymbol>,
    /// Why capture stopped before the end of the scope, if applicable.
    pub stopped: Option<EntropyCaptureStop>,
    /// The observed scope's end ordinal.
    pub end_ordinal: u64,
    next_syntax: Option<EntropySyntax>,
    scope_tag: Option<[u32; 4]>,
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
    /// Creates a sink bounded by the number and reserved storage of records.
    #[must_use]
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

    /// Records only reads that begin at or after this scope ordinal.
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
    #[must_use]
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
            let current = capture.symbols.capacity();
            let next = current.saturating_mul(2).max(16).min(self.limit);
            if capture.symbols.len() != current
                || capture.symbols.try_reserve_exact(next - current).is_ok()
            {
                capture.symbols.push(event);
                None
            } else {
                Some(EntropyCaptureStop::AllocationFailed)
            }
        };
    }
}

impl SymbolDecoder<'_> {
    pub(super) fn entropy_state(&self) -> EntropyState {
        EntropyState {
            range: self.range() as u16,
            value: self.symbol_value() as u16,
            max_bits: self.symbol_max_bits(),
            consumed_bits: self.consumed_bits().get(),
        }
    }

    #[cold]
    pub(super) fn observe_cdf<T: CdfStorage, R>(
        &mut self,
        row: &mut [T],
        arity: usize,
        updates: bool,
        read: impl FnOnce(&mut Self, &mut [T]) -> (u32, R),
    ) -> (u32, R) {
        let before = self.entropy_state();
        let cdf = EntropyCdf::new(row, arity, updates);
        let result = read(self, row);
        let after = self.entropy_state();
        let normalization_bits = (before.max_bits - after.max_bits) as u8;
        if let Some(observer) = self.observer {
            observer.push(EntropySymbol {
                ordinal: 0,
                syntax: None,
                scope_tag: None,
                value: result.0,
                coding: EntropyCoding::Cdf,
                bypass_bits: 0,
                cdf: Some(cdf),
                cdf_after: Some(EntropyCdf::new(row, arity, updates)),
                before,
                after,
                normalization_bits,
                range: before.range,
                interval: (u64::from(after.range) >> normalization_bits) as u16,
            });
        }
        result
    }

    #[cold]
    pub(super) fn observe_bypass(
        &self,
        before: EntropyState,
        value: u32,
        bits: u32,
        coding: EntropyCoding,
    ) {
        if bits != 0
            && let Some(observer) = self.observer
        {
            observer.push(EntropySymbol {
                ordinal: 0,
                syntax: None,
                scope_tag: None,
                value,
                coding,
                bypass_bits: bits as u8,
                cdf: None,
                cdf_after: None,
                before,
                after: self.entropy_state(),
                normalization_bits: 0,
                range: 0,
                interval: 0,
            });
        }
    }

    #[cold]
    pub(super) fn observe_run_bit(&self, run: BypassRun, one: bool) {
        let mut prefix = self.clone();
        prefix.end_bypass_run(BypassRun {
            left: run.left + 1,
            ..run
        });
        let mut current = self.clone();
        current.end_bypass_run(run);
        current.observe_bypass(
            prefix.entropy_state(),
            u32::from(one),
            1,
            EntropyCoding::Bypass,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cdf_observation_precedes_each_adaptation() {
        let mut decoder = SymbolDecoder::new(&[0x00, 0x80]).unwrap();
        let observer = EntropyObserver::new(2, usize::MAX, || false);
        let mut row = [16384, 0, 0];
        decoder.with_entropy_observer(&observer, |scoped| {
            assert_eq!(scoped.read_trusted(&mut row), 0);
            assert_eq!(row, [17408, 1 << CDF_COUNT_SHIFT, 0]);
            let mut copied = scoped.clone();
            assert_eq!(copied.read_trusted(&mut row), 0);
            *scoped = copied;
        });
        let mut ordinary = SymbolDecoder::new(&[0x00, 0x80]).unwrap();
        let mut ordinary_row = [16384, 0, 0];
        for _ in 0..2 {
            assert_eq!(ordinary.read_trusted(&mut ordinary_row), 0);
        }
        assert_eq!(decoder.checkpoint(), ordinary.checkpoint());
        assert_eq!(row, ordinary_row);
        assert_eq!(
            decoder.read_trusted(&mut row),
            ordinary.read_trusted(&mut ordinary_row)
        );
        assert_eq!(decoder.checkpoint(), ordinary.checkpoint());
        let capture = observer.into_capture();
        assert_eq!(capture.stopped, None);
        assert_eq!(capture.end_ordinal, 2);
        let first = capture.symbols[0].cdf.unwrap();
        let second = capture.symbols[1].cdf.unwrap();
        assert_eq!((first.cutoffs[0], first.adaptation_count), (16384, 0));
        assert_eq!((second.cutoffs[0], second.adaptation_count), (17408, 1));
    }
    #[test]
    fn c11_state_trace_matches_avm_through_padding_and_tile_reset() {
        let observer = EntropyObserver::new(8, usize::MAX, || false);
        for checked in [true, false] {
            let mut decoder = SymbolDecoder::new(&[0x90, 0x40]).unwrap();
            decoder.with_entropy_observer(&observer, |scoped| {
                let mut row = [16384, 0, 0];
                for _ in 0..2 {
                    if checked {
                        scoped.read_symbol_u16(&mut row).unwrap();
                    } else {
                        scoped.read_trusted(&mut row);
                    }
                }
                scoped.read_literal(3).unwrap();
                scoped.read_unary(5).unwrap();
            });
            assert_eq!(
                decoder.exit_symbol().unwrap().trailing_bit_position.get(),
                9
            );
        }
        let capture = observer.into_capture();
        assert_eq!(capture.stopped, None);
        assert_eq!(capture.end_ordinal, 16);
        let states = [
            (32768, 14303, 1, 15),
            (32896, 28607, 0, 16),
            (61696, 44543, -2, 16),
            (61696, 47871, -5, 16),
            (61696, 12799, -8, 16),
        ];
        let registers = |s: EntropyState| (s.range, s.value, s.max_bits, s.consumed_bits);
        assert_eq!(capture.symbols.len(), 8);
        for tile in capture.symbols.chunks_exact(4) {
            for (i, event) in tile.iter().enumerate() {
                assert_eq!(registers(event.before), states[i]);
                assert_eq!(registers(event.after), states[i + 1]);
                assert_eq!(event.value, [1, 0, 2, 2][i]);
                assert_eq!(event.normalization_bits, [1, 2, 0, 0][i]);
                assert_eq!(event.bypass_bits, [0, 0, 3, 3][i]);
                let row = |cdf: EntropyCdf| (cdf.cutoffs[0], cdf.adaptation_count);
                assert_eq!(
                    event.cdf.map(row),
                    [Some((16384, 0)), Some((15360, 1)), None, None][i]
                );
                assert_eq!(
                    event.cdf_after.map(row),
                    [Some((15360, 1)), Some((16448, 2)), None, None][i]
                );
            }
            assert_eq!(tile[2].coding, EntropyCoding::Bypass);
            assert_eq!(tile[3].coding, EntropyCoding::Unary);
        }
    }

    #[test]
    fn deferred_bypass_runs_match_individual_reads_across_refills() {
        let input = [
            0x95, 0x33, 0x8c, 0x17, 0x77, 0x30, 0x42, 0x49, 0x51, 0x63, 0x32, 0xdd,
        ];
        let capture = |batched| {
            let mut decoder = SymbolDecoder::new(&input).unwrap();
            let sink = EntropyObserver::new(70, usize::MAX, || false);
            decoder.with_entropy_observer(&sink, |d| {
                d.read_trusted(&mut [23541, 0, 0]);
                let mut run = d.bypass_run();
                for _ in 0..69 {
                    if batched {
                        d.read_bool_in(&mut run);
                    } else {
                        d.read_bool_trusted();
                    }
                }
                d.end_bypass_run(run);
            });
            (decoder.checkpoint(), sink.into_capture().symbols)
        };
        let single = capture(false);
        assert_eq!(single.1.len(), 70);
        assert_eq!(capture(true), single);
    }

    #[test]
    fn carried_rows_record_the_actual_update_decision() {
        use crate::symbol::{CdfUpdateMode, SymbolDecoderConfig};
        for mode in [CdfUpdateMode::Disabled, CdfUpdateMode::Enabled] {
            let config = SymbolDecoderConfig::new().with_cdf_update_mode(mode);
            let mut decoder = SymbolDecoder::with_config(&[0xa6, 0x80], config).unwrap();
            let observer = EntropyObserver::new(2, usize::MAX, || false);
            let mut row = [8000, 24000, 0, 0];
            decoder.with_entropy_observer(&observer, |d| {
                let (_, word) = d.read_trusted_carried(&mut row, None);
                d.read_trusted_carried(&mut row, Some(word));
            });
            let events = observer.into_capture().symbols;
            let updates = mode == CdfUpdateMode::Enabled;
            assert_eq!(events[0].cdf_after, events[1].cdf);
            assert_eq!(events[0].after, events[1].before);
            assert_eq!(events[1].cdf_after, Some(EntropyCdf::new(&row, 3, updates)));
            assert_eq!(events[1].cdf != events[1].cdf_after, updates);
        }
    }

    #[test]
    fn entropy_estimate_uses_the_effective_interval() {
        let state = SymbolDecoder::new(&[0x80]).unwrap().entropy_state();
        let mut symbol = EntropySymbol {
            before: state,
            after: state,
            cdf_after: None,
            normalization_bits: 0,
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
        assert_eq!(symbol.estimated_bits(), Some(2.0));
        symbol.interval = 32768;
        assert_eq!(symbol.estimated_bits(), Some(0.0));
        symbol.interval = 0;
        assert_eq!(symbol.estimated_bits(), None);
        symbol.interval = 65535;
        assert_eq!(symbol.estimated_bits(), None);
        symbol.coding = EntropyCoding::Unary;
        symbol.bypass_bits = 5;
        assert_eq!(symbol.estimated_bits(), Some(5.0));
    }
}
