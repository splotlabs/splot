// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::{BypassRun, CDF_COUNT_SHIFT, CdfStorage, SymbolDecoder};
use std::sync::{Mutex, MutexGuard};
pub_enums! {
    /// Arithmetic coding operation that produced a value.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    #[non_exhaustive]
    pub enum EntropyCoding {
        /// Symbol with an adaptive CDF.
        Cdf,
        /// Literal bits with equal probability.
        Bypass,
        /// Unary code of bypass bits.
        Unary,
    }
    /// Reason that a symbol observation stopped.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum EntropyCaptureStop {
        /// The capture contains the maximum number of events.
        Limit,
        /// The cancel callback returned `true`.
        Cancelled,
        /// Memory for more events was not available.
        AllocationFailed,
    }
}
pub_structs! {
    /// CDF row at an operation boundary.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct EntropyCdf {
        /// The first `arity - 1` stored CDF values; the other entries are 0.
        pub cutoffs: [u16; 7],
        /// Number of symbols, 2 to 8.
        pub arity: u8,
        /// Low bits of the state entry, which select the adaptation rate.
        pub rate_index: u8,
        /// Number of adaptations, from the high bits of the state entry.
        pub adaptation_count: u8,
        /// The read adapts the CDF.
        pub updates: bool,
    }
    /// Authoritative syntax read and its CDF selection context.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct EntropySyntax {
        /// Name of the syntax element or its CDF table.
        pub key: &'static str,
        /// Names of the arguments in `values`.
        pub context: &'static str,
        /// Arguments that select the CDF.
        pub values: [u16; 3],
    }
    /// Logical AV2 § 8.2 registers at a read boundary. Buffered lookahead is excluded.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct EntropyState {
        /// `SymbolRange`: size of the current interval.
        pub range: u16,
        /// `SymbolValue`: position in that interval.
        pub value: u16,
        /// `SymbolMaxBits`: unread bits; negative after the end of the data.
        pub max_bits: i64,
        /// Bits of tile data used up to this point.
        pub consumed_bits: u64,
    }
    /// One captured range decoder operation within a selected scope.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct EntropySymbol {
        /// Position in the order of operations; a bypass read counts once for each bit.
        pub ordinal: u64,
        /// Syntax element, when the decoder named it before the read.
        pub syntax: Option<EntropySyntax>,
        pub(super) scope_tag: Option<[u32; 4]>,
        /// Decoded value.
        pub value: u32,
        /// Operation that decoded the value.
        pub coding: EntropyCoding,
        /// Number of bypass bits; 0 for a CDF read.
        pub bypass_bits: u8,
        /// CDF before the read; `None` for bypass.
        pub cdf: Option<EntropyCdf>,
        /// CDF after the read; `None` for bypass.
        pub cdf_after: Option<EntropyCdf>,
        /// Registers before the read.
        pub before: EntropyState,
        /// Registers after the read.
        pub after: EntropyState,
        /// Bits shifted in after a CDF read.
        pub normalization_bits: u8,
        /// `SymbolRange` before a CDF read; 0 for bypass.
        pub range: u16,
        /// Part of `range` that belongs to the symbol; 0 for bypass.
        pub interval: u16,
    }
    /// Totals of a group of reads.
    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    #[non_exhaustive]
    pub struct EntropyCost {
        /// Number of reads in the group.
        pub reads: u32,
        /// Reads that [`EntropySymbol::estimated_bits`] cannot price; `bits` leaves them out.
        pub unpriced_reads: u32,
        /// Bypass bits, which `bits` includes.
        pub bypass_bits: u32,
        /// Sum of [`EntropySymbol::estimated_bits`].
        pub bits: f64,
    }
    /// Totals of all reads in one scope, split by the part of the block that owns them.
    #[derive(Clone, Copy, Debug, Default, PartialEq)]
    #[non_exhaustive]
    pub struct EntropyCosts {
        /// Reads that belong to no transform.
        pub block: EntropyCost,
        /// The cross-component transform type, which U and V share.
        pub shared_uv: EntropyCost,
        /// Coefficient reads of the Y transforms.
        pub y: EntropyCost,
        /// Coefficient reads of the U transforms.
        pub u: EntropyCost,
        /// Coefficient reads of the V transforms.
        pub v: EntropyCost,
    }
    /// Bounded entropy observations from one decoder scope.
    #[derive(Debug, Default)]
    #[non_exhaustive]
    pub struct EntropyCapture {
        /// Operations in decoding order.
        pub symbols: Vec<EntropySymbol>,
        /// Reason that later operations are missing; `None` when the capture is complete.
        pub stopped: Option<EntropyCaptureStop>,
        /// Position after the last operation, also when `symbols` does not contain it.
        pub end_ordinal: u64,
        /// Totals of all reads, also of those before the start ordinal or beyond the budget.
        pub costs: EntropyCosts,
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
    /// Returns the plane, x, y and transform size of the transform that owns this read, if any.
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
impl EntropyCosts {
    fn add(&mut self, read: &EntropySymbol) {
        let cost = match read.scope_tag {
            Some([0, ..]) => &mut self.y,
            Some([1, ..]) => &mut self.u,
            Some([2, ..]) => &mut self.v,
            _ if read.syntax.is_some_and(|s| s.key == "cctx_type") => &mut self.shared_uv,
            _ => &mut self.block,
        };
        cost.reads += 1;
        cost.bypass_bits += u32::from(read.bypass_bits);
        match read.estimated_bits() {
            Some(bits) => cost.bits += bits,
            None => cost.unpriced_reads += 1,
        }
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
        capture.costs.add(&event);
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
        let (before, cdf) = (self.entropy_state(), EntropyCdf::new(row, arity, updates));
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
        let (mut prefix, mut current) = (self.clone(), self.clone());
        prefix.end_bypass_run(BypassRun {
            left: run.left + 1,
            ..run
        });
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
        let state = SymbolDecoder::new(&[0x80]).unwrap().entropy_state();
        let mut s = EntropySymbol {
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
        assert_eq!(
            (capture.stopped, capture.end_ordinal, capture.symbols.len()),
            (None, 16, 8)
        );
        let states = [
            (32768, 14303, 1, 15),
            (32896, 28607, 0, 16),
            (61696, 44543, -2, 16),
            (61696, 47871, -5, 16),
            (61696, 12799, -8, 16),
        ];
        let registers = |s: EntropyState| (s.range, s.value, s.max_bits, s.consumed_bits);
        for tile in capture.symbols.chunks_exact(4) {
            for (i, event) in tile.iter().enumerate() {
                assert_eq!(
                    (registers(event.before), registers(event.after)),
                    (states[i], states[i + 1])
                );
                assert_eq!(
                    (event.value, event.normalization_bits, event.bypass_bits),
                    ([1, 0, 2, 2][i], [1, 2, 0, 0][i], [0, 0, 3, 3][i])
                );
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
            assert_eq!(
                (tile[2].coding, tile[3].coding),
                (EntropyCoding::Bypass, EntropyCoding::Unary)
            );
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
            assert_eq!(
                (events[0].cdf_after, events[0].after),
                (events[1].cdf, events[1].before)
            );
            assert_eq!(events[1].cdf_after, Some(EntropyCdf::new(&row, 3, updates)));
            assert_eq!(events[1].cdf != events[1].cdf_after, updates);
        }
    }
}
