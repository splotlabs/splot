// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::kernel_timing::{Fixture, fingerprint, measure_case, selected_case, verify_case};
use core::hint::black_box;

const SEED: u8 = 51;
const SYMBOLS: usize = 32;

#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Row<const L: usize> {
    prefix: u16,
    entries: [u16; L],
    suffix: u16,
}

impl<const L: usize> Row<L> {
    fn new(context: usize) -> Self {
        let n = L - 1;
        let mut entries = [0; L];
        for (i, probability) in entries[..n - 1].iter_mut().enumerate() {
            *probability = (32768 * (i + 1) / n + 7 * context) as u16;
        }
        entries[n - 1] = (context as u16 * 3) << CDF_COUNT_SHIFT;
        Self {
            prefix: 0xa53c,
            entries,
            suffix: 0xc35a,
        }
    }

    fn check(self, initial: Self, expected: [i32; L], label: &str) {
        assert_eq!(
            (self.prefix, self.suffix),
            (initial.prefix, initial.suffix),
            "{label}: CDF guards"
        );
        assert_eq!(
            self.entries.map(i32::from),
            expected,
            "{label}: CDF entries"
        );
    }

    fn bytes(self) -> impl Iterator<Item = u8> {
        [self.prefix]
            .into_iter()
            .chain(self.entries)
            .chain([self.suffix])
            .flat_map(u16::to_le_bytes)
    }
}

fn floor() -> &'static str {
    #[cfg(target_arch = "x86_64")]
    if let Some(token) = lane_token() {
        use fearless_simd::Simd;
        return if matches!(token.level(), fearless_simd::Level::Avx2(_)) {
            "avx2"
        } else {
            "sse2"
        };
    }
    #[cfg(target_arch = "aarch64")]
    if lane_token().is_some() {
        return "neon";
    }
    "fallback"
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
fn lane_read_id<const N: usize>() -> String {
    let count = if cfg!(all(target_arch = "x86_64", not(target_feature = "popcnt"))) {
        "nibble-count"
    } else if N <= 4 {
        "word-count-ones"
    } else if cfg!(target_arch = "aarch64") {
        "horizontal-mask-sum"
    } else {
        "mask-popcnt"
    };
    format!("cdf.lanes.{}.{count}", floor())
}

struct Case<'a> {
    label: &'a str,
    workload: &'a str,
    implementation: &'a str,
    descriptor: &'a str,
    fingerprint: u64,
    dispatch: bool,
}

impl Case<'_> {
    fn measure(&self, verify: impl FnOnce(), run: impl FnMut()) {
        let backend = floor();
        let requested = std::env::var("SPLOT_SIMD").unwrap_or_else(|_| "auto".into());
        assert!(
            requested == "auto" || requested == backend,
            "{} cannot select {requested}. The CDF build floor is {backend}.",
            self.label
        );
        let fixture = Fixture {
            workload_id: self.workload,
            descriptor: self.descriptor,
            input_fingerprint: self.fingerprint,
            requested_policy: &requested,
            resolved_backend: backend,
            implementation: self.implementation,
            production_dispatch: self.dispatch,
        };
        if !verify_case(self.label, &fixture, verify) {
            measure_case(self.label, Some(&fixture), run);
        }
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
fn bench_row<const N: usize, const L: usize>(token: LaneToken) {
    let initial = Row::<L>::new(0);
    let mut equal = initial;
    equal.entries[1] = equal.entries[0];
    let label = format!("cdf/adapt/{N}");
    let rate = 4;
    let symbols = [0, N / 2, N - 1];
    let adapt = |mut row: Row<L>, sequence: [usize; 3]| {
        for symbol in sequence {
            u16::adapt_probabilities(&mut row.entries, N, rate, symbol);
        }
        row
    };
    if selected_case(&label) {
        let descriptor = format!(
            r#"{{"version":1,"operation":"cdf-adapt","arity":{N},"storage":"u16","probability_bits":15,"row_entries":{L},"guard_entries":1,"rate":{rate},"symbols_per_call":3,"mutable_state":"restore row before three updates","pattern":"first middle last","cache_mode":"hot","parity":true}}"#
        );
        let route = match N {
            3..=5 => "lanes4",
            6 => "scalar1-lanes4",
            7 | 8 => "lanes8",
            _ => unreachable!("Unsupported CDF adaptation arity: {N}"),
        };
        Case {
            label: &label,
            workload: &label,
            implementation: &format!("cdf.adapt.{}.{route}", floor()),
            descriptor: &descriptor,
            dispatch: false,
            fingerprint: fingerprint(
                initial
                    .bytes()
                    .chain(symbols.map(|i| i as u8))
                    .chain(rate.to_le_bytes()),
            ),
        }
        .measure(
            || {
                for input in [initial, equal] {
                    let mut expected = input.entries.map(i32::from);
                    for sym in symbols {
                        i32::adapt_probabilities(&mut expected, N, rate, sym);
                    }
                    adapt(input, symbols).check(input, expected, &label);
                }
            },
            || {
                black_box(adapt(black_box(initial), black_box(symbols)));
            },
        );
    }
    let range = 50_000_u32;
    let value = 12_000_u32;
    for update in [false, true] {
        let label = format!("cdf/search/{N}/update={update}");
        if !selected_case(&label) {
            continue;
        }
        let search = |mut row: Row<L>, threshold, range| {
            let (symbol, cur, prev, lanes, below) =
                row_search_lanes::<N>(token, &row.entries, threshold, range);
            if update {
                let state = row.entries[N - 1];
                let r = trusted_rate::<N>(state);
                adapt_lanes::<N>(token, &mut row.entries, lanes, below, r & RATE_BITS);
                row.entries[N - 1] = counted(state, r);
            }
            ((symbol, cur, prev), row)
        };
        let descriptor = format!(
            r#"{{"version":1,"operation":"cdf-search","arity":{N},"storage":"u16","probability_bits":15,"row_entries":{L},"guard_entries":1,"range":{range},"symbol_value":{value},"update":{update},"symbols_per_call":1,"mutable_state":"restore row before search","cache_mode":"hot","parity":true}}"#
        );
        Case {
            label: &label,
            workload: &label,
            implementation: &lane_read_id::<N>(),
            descriptor: &descriptor,
            fingerprint: fingerprint(
                initial
                    .bytes()
                    .chain(range.to_le_bytes())
                    .chain(value.to_le_bytes())
                    .chain([u8::from(update)]),
            ),
            dispatch: false,
        }
        .measure(
            || {
                for input in [initial, equal] {
                    for threshold in [0, value, range / 2, range - 1] {
                        let mut wide = input.entries.map(i32::from);
                        let (sym, cur, prev) = early_exit_search::<_, N>(
                            &wide,
                            u64::from(threshold) << SV_SHIFT,
                            range << 16,
                        );
                        if update {
                            let shape = validate_cdf_shape(&wide).unwrap();
                            update_cdf(&mut wide, shape, sym);
                        }
                        let (interval, output) = search(input, threshold, range);
                        assert_eq!(
                            interval,
                            (sym as u32, cur >> 16, prev >> 16),
                            "{label}: threshold {threshold}"
                        );
                        output.check(input, wide, &label);
                    }
                }
            },
            || {
                black_box(search(
                    black_box(initial),
                    black_box(value),
                    black_box(range),
                ));
            },
        );
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
pub(super) fn row_cases() {
    if let Some(token) = lane_token() {
        bench_row::<3, 4>(token);
        bench_row::<4, 5>(token);
        bench_row::<5, 6>(token);
        bench_row::<6, 7>(token);
        bench_row::<7, 8>(token);
        bench_row::<8, 9>(token);
    }
}

fn bench_reads<const N: usize, const L: usize>(
    variant: &str,
    implementation: &str,
    sequence: &str,
    contexts: &[u8; SYMBOLS],
    update: bool,
    read: impl Fn(&mut SymbolDecoder<'_>, &mut [u16; L], Option<u64>) -> (u32, u64),
) {
    let suffix = if variant == "carried" || variant == "reload" {
        format!("/{sequence}")
    } else {
        String::new()
    };
    let label = format!("cdf/{variant}-32/{N}{suffix}/update={update}");
    if !selected_case(&label) {
        return;
    }
    let data: [u8; 64] = core::array::from_fn(|i| (i as u8).wrapping_mul(197).wrapping_add(SEED));
    let initial = [Row::<L>::new(0), Row::<L>::new(1)];
    let config = SymbolDecoderConfig::new().with_cdf_update_mode(if update {
        CdfUpdateMode::Enabled
    } else {
        CdfUpdateMode::Disabled
    });
    let decoder = SymbolDecoder::with_config(&data, config).unwrap();
    let decode = |mut decoder: SymbolDecoder<'_>,
                  mut rows: [Row<L>; 2],
                  contexts: &[u8; SYMBOLS]| {
        let mut previous = (u8::MAX, 0);
        let output = contexts.map(|ctx| {
            let carried = (ctx == previous.0).then_some(previous.1);
            let (symbol, word) = read(&mut decoder, &mut rows[usize::from(ctx)].entries, carried);
            previous = (ctx, word);
            symbol
        });
        (output, rows, decoder.checkpoint())
    };
    let descriptor = format!(
        r#"{{"version":1,"operation":"cdf-read","arity":{N},"storage":"u16","probability_bits":15,"row_entries":{L},"rows":2,"guard_entries":1,"seed":{SEED},"pattern":"affine-byte-197","payload_bytes":64,"contexts":"{sequence}","update":{update},"symbols_per_call":{SYMBOLS},"mutable_state":"restore decoder and rows before sequence","cache_mode":"hot","parity":true}}"#
    );
    let digest = fingerprint(
        data.into_iter()
            .chain(initial.into_iter().flat_map(Row::bytes))
            .chain(contexts.iter().copied())
            .chain([u8::from(update)])
            .chain(decoder.dif.to_le_bytes())
            .chain(decoder.range_hi.to_le_bytes())
            .chain(decoder.buffered.to_le_bytes())
            .chain(decoder.fed_bits.to_le_bytes()),
    );
    Case {
        label: &label,
        workload: &format!("cdf/read-32/{N}/{sequence}/update={update}"),
        implementation,
        descriptor: &descriptor,
        fingerprint: digest,
        dispatch: variant == "trusted",
    }
    .measure(
        || {
            for payload in [&data, &[0; 64], &[255; 64]] {
                let mut rows = initial;
                if payload != &data && N > 2 {
                    rows[0].entries[1] = rows[0].entries[0];
                }
                let decoder = SymbolDecoder::with_config(payload, config).unwrap();
                let mut reference = decoder.clone();
                let mut expected = rows.map(|r| r.entries.map(i32::from));
                let symbols = contexts.map(|ctx| {
                    u32::from(
                        reference
                            .read_symbol(&mut expected[usize::from(ctx)])
                            .unwrap()
                            .get(),
                    )
                });
                let (actual, output, checkpoint) = decode(decoder, rows, contexts);
                assert_eq!(actual, symbols, "{label}: symbols, seed {SEED}");
                assert_eq!(
                    checkpoint,
                    reference.checkpoint(),
                    "{label}: decoder state, seed {SEED}"
                );
                for i in 0..2 {
                    output[i].check(rows[i], expected[i], &label);
                }
            }
        },
        || {
            black_box(decode(
                black_box(decoder.clone()),
                black_box(initial),
                black_box(contexts),
            ));
        },
    );
}

fn read_context<const REUSE: bool, const L: usize>(
    decoder: &mut SymbolDecoder<'_>,
    row: &mut [u16; L],
    previous: Option<u64>,
) -> (u32, u64) {
    decoder.read_trusted_carried(row, if REUSE { previous } else { None })
}

fn reads<const N: usize, const L: usize>() {
    let repeated = [0; SYMBOLS];
    let changing = core::array::from_fn(|i| ((i / 2) % 2) as u8);
    let mut selected = String::from("cdf.early-exit");
    if trusted_uses_word::<N>() {
        selected = "cdf.packed-word".into();
    } else if N > 2 {
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        if lane_token().is_some() {
            selected = lane_read_id::<N>();
        }
    }
    for update in [false, true] {
        bench_reads::<N, L>(
            "trusted",
            &selected,
            "repeated",
            &repeated,
            update,
            |decoder, row, _| (decoder.read_trusted(row), 0),
        );
        if (3..=6).contains(&N) {
            bench_reads::<N, L>(
                "trusted-word",
                "cdf.packed-word",
                "repeated",
                &repeated,
                update,
                |decoder, row, _| {
                    decoder.ensure_buffered(15);
                    let word = row_word::<N>(row);
                    decoder.read_trusted_word::<N>(row, word, update)
                },
            );
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            if let Some(token) = lane_token() {
                bench_reads::<N, L>(
                    "trusted-lanes",
                    &lane_read_id::<N>(),
                    "repeated",
                    &repeated,
                    update,
                    |decoder, row, _| {
                        decoder.ensure_buffered(15);
                        let value = decoder.symbol_value();
                        (
                            decoder.read_trusted_lanes::<N>(token, row, value, update),
                            0,
                        )
                    },
                );
            }
        }
        if (3..=5).contains(&N) {
            for (name, contexts) in [("repeated", &repeated), ("changing", &changing)] {
                bench_reads::<N, L>(
                    "carried",
                    "cdf.packed-word.carry",
                    name,
                    contexts,
                    update,
                    read_context::<true, L>,
                );
                bench_reads::<N, L>(
                    "reload",
                    "cdf.packed-word.reload",
                    name,
                    contexts,
                    update,
                    read_context::<false, L>,
                );
            }
        }
    }
}

pub(super) fn read_cases() {
    reads::<2, 3>();
    reads::<3, 4>();
    reads::<4, 5>();
    reads::<5, 6>();
    reads::<6, 7>();
    reads::<7, 8>();
    reads::<8, 9>();
}

#[test]
#[should_panic(expected = "CDF guards")]
fn parity_detects_changed_suffix() {
    let initial = Row::<5>::new(0);
    let mut actual = initial;
    actual.suffix ^= 1;
    actual.check(
        initial,
        initial.entries.map(i32::from),
        "injected guard error",
    );
}

#[test]
#[should_panic(expected = "CDF entries")]
fn parity_detects_changed_count() {
    let initial = Row::<5>::new(0);
    let mut actual = initial;
    actual.entries[3] ^= 1 << CDF_COUNT_SHIFT;
    actual.check(
        initial,
        initial.entries.map(i32::from),
        "injected count error",
    );
}
