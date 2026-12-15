// SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
// SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

use super::*;
use crate::kernel_timing::{Fixture, KernelSource, checked_case, fingerprint, selected_case};
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(C)]
struct Row<const L: usize> {
    prefix: u16,
    entries: [u16; L],
    suffix: u16,
}
impl<const L: usize> Row<L> {
    fn new(context: usize) -> Self {
        let (n, mut entries) = (L - 1, [0; L]);
        for (i, p) in entries[..n - 1].iter_mut().enumerate() {
            *p = (32768 * (i + 1) / n + 7 * context) as u16;
        }
        if context == 1 && n > 2 {
            entries[1] = entries[0];
        }
        entries[n - 1] = (context as u16 * 3) << CDF_COUNT_SHIFT;
        Self {
            prefix: 0xa53c,
            entries,
            suffix: 0xc35a,
        }
    }
    fn bytes(self) -> impl Iterator<Item = u8> {
        [self.prefix]
            .into_iter()
            .chain(self.entries)
            .chain([self.suffix])
            .flat_map(u16::to_le_bytes)
    }
    fn check(&self, before: Self, wide: [i32; L]) {
        assert_eq!((self.prefix, self.suffix), (before.prefix, before.suffix));
        assert_eq!(self.entries.map(i32::from), wide);
    }
}
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn token_name(token: LaneToken) -> &'static str {
    use fearless_simd::{Level, Simd};
    match token.level() {
        #[cfg(target_arch = "aarch64")]
        Level::Neon(_) => "neon",
        #[cfg(target_arch = "x86_64")]
        Level::Avx2(_) => "avx2",
        #[cfg(target_arch = "x86_64")]
        Level::Sse2(_) => "sse2",
        _ => unreachable!("Unsupported CDF lane token."),
    }
}
fn cdf_floor() -> &'static str {
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
    if let Some(token) = lane_token() {
        return token_name(token);
    }
    "fallback"
}
impl ReadPath {
    fn identity<const N: usize>(self, update: bool) -> (String, KernelSource<'static>) {
        match self {
            Self::Word => ("cdf.packed-word".into(), KernelSource::Packed),
            Self::EarlyExit => (
                "cdf.early-exit".into(),
                if update && N > 2 && cdf_floor() != "fallback" {
                    KernelSource::Composite
                } else {
                    KernelSource::Scalar
                },
            ),
            #[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
            Self::Lanes(token) => {
                let isa = token_name(token);
                let count = if cfg!(all(target_arch = "x86_64", not(target_feature = "popcnt"))) {
                    "nibble-count"
                } else if low_word_interval(N) {
                    "word-count-ones"
                } else if cfg!(target_arch = "aarch64") {
                    "horizontal-mask-sum"
                } else {
                    "mask-popcnt"
                };
                (
                    format!("cdf.lanes.{isa}.{count}"),
                    KernelSource::NativeSimd(isa),
                )
            }
        }
    }
}
fn policy() -> String {
    let req = std::env::var("SPLOT_SIMD").unwrap_or_else(|_| "auto".into());
    assert!(
        req == "auto" || req == cdf_floor(),
        "The CDF build floor is {}. Cannot select {req}.",
        cdf_floor()
    );
    req
}
fn fixture<'a>(
    workload: &'a str,
    descriptor: &'a str,
    digest: u64,
    requested: &'a str,
    entry: &'a (String, KernelSource<'static>),
    dispatch: bool,
) -> Fixture<'a> {
    Fixture {
        workload_id: workload,
        descriptor,
        input_fingerprint: digest,
        requested_policy: requested,
        resolved_backend: cdf_floor(),
        implementation: &entry.0,
        source: entry.1,
        production_dispatch: dispatch,
    }
}
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
fn row<const N: usize, const L: usize>(token: LaneToken, requested: &str) {
    let input = Row::<L>::new(1);
    let shape = format!(
        r#""version":1,"parity":true,"arity":{N},"row_entries":{L},"storage":"u16","probability_bits":15,"guard_each_side":1,"mutable_state":"restore row","cache_mode":"hot""#
    );
    let label = format!("cdf/adapt/{N}");
    if selected_case(&label) {
        let (symbols, rate) = ([0, N / 2, N - 1], 4u32);
        let desc = format!(
            r#"{{{shape},"operation":"cdf-adapt","rate":{rate},"symbols":{symbols:?},"symbols_per_call":3}}"#
        );
        let digest = fingerprint(
            input
                .bytes()
                .chain(symbols.map(|i| i as u8))
                .chain(rate.to_le_bytes()),
        );
        let isa = token_name(token);
        let (sh, src) = match row_lanes(N) {
            4 => ("lanes4", KernelSource::GenericSimd(isa)),
            5 => ("scalar1-lanes4", KernelSource::Composite),
            8 => ("lanes8", KernelSource::GenericSimd(isa)),
            _ => unreachable!("Unsupported CDF row width."),
        };
        let id = (format!("cdf.adapt.{isa}.{sh}"), src);
        checked_case(
            &label,
            &fixture(&label, &desc, digest, requested, &id, false),
            &mut (input, symbols, rate),
            |&mut (mut out, syms, r)| {
                for s in syms {
                    u16::adapt_probabilities(&mut out.entries, N, r, s);
                }
                out
            },
            |&(init, syms, r), out| {
                let mut wide = init.entries.map(i32::from);
                for s in syms {
                    i32::adapt_probabilities(&mut wide, N, r, s);
                }
                out.check(init, wide);
            },
        );
    }
    let (range, value) = (50_000u32, 12_000u32);
    for update in [false, true] {
        let label = format!("cdf/search/{N}/update={update}");
        if !selected_case(&label) {
            continue;
        }
        let desc = format!(
            r#"{{{shape},"operation":"cdf-search","range":{range},"symbol_value":{value},"update":{update},"symbols_per_call":1}}"#
        );
        let digest = fingerprint(
            input
                .bytes()
                .chain(range.to_le_bytes())
                .chain(value.to_le_bytes())
                .chain([u8::from(update)]),
        );
        let id = ReadPath::Lanes(token).identity::<N>(update);
        checked_case(
            &label,
            &fixture(&label, &desc, digest, requested, &id, false),
            &mut (input, value, range),
            |&mut (mut out, val, rng)| {
                let (sym, cur, prev, row) = row_search_lanes::<N>(token, &out.entries, val, rng);
                if update {
                    let state = out.entries[N - 1];
                    adapt_lanes::<N>(token, &mut out.entries, row, state);
                }
                (sym, cur, prev, out)
            },
            |&(init, val, rng), (sym, cur, prev, out)| {
                let mut wide = init.entries.map(i32::from);
                let (s, c, p) =
                    early_exit_search::<_, N>(&wide, u64::from(val) << SV_SHIFT, rng << 16);
                assert_eq!((sym, cur, prev), (s as u32, c >> 16, p >> 16));
                if update {
                    let sh = validate_cdf_shape(&wide).unwrap();
                    update_cdf(&mut wide, sh, s);
                }
                out.check(init, wide);
            },
        );
    }
}
#[cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]
pub(super) fn rows() {
    if let Some(t) = lane_token() {
        let p = policy();
        row::<3, 4>(t, &p);
        row::<4, 5>(t, &p);
        row::<5, 6>(t, &p);
        row::<6, 7>(t, &p);
        row::<7, 8>(t, &p);
        row::<8, 9>(t, &p);
    }
}
struct ReadInput<'a, const L: usize> {
    requested: &'a str,
    data: &'a [u8],
    decoder: SymbolDecoder<'a>,
    initial: [Row<L>; 2],
    update: bool,
}
impl<'a, const L: usize> ReadInput<'a, L> {
    fn case(
        &self,
        label: &str,
        name: &str,
        contexts: &[u8; 32],
        entry: &(String, KernelSource<'static>),
        dispatch: bool,
        read: impl Fn(&mut SymbolDecoder<'a>, &mut [u16; L], Option<u64>) -> (u32, u64),
    ) {
        let (n, update) = (L - 1, self.update);
        if !selected_case(label) {
            return;
        }
        let workload = format!("cdf/read-32/{n}/{name}/update={update}");
        let desc = format!(
            r#"{{"version":1,"parity":true,"operation":"cdf-read","word_state":"empty-at-entry","arity":{n},"row_entries":{L},"rows":2,"storage":"u16","probability_bits":15,"guard_each_side":1,"seed":51,"pattern":"affine-byte-197","payload_bytes":64,"contexts":"{name}","symbols_per_call":32,"update":{update},"mutable_state":"restore decoder and rows","cache_mode":"hot"}}"#
        );
        let digest = fingerprint(
            self.data
                .iter()
                .copied()
                .chain(self.initial.into_iter().flat_map(Row::bytes))
                .chain(*contexts)
                .chain([u8::from(update)])
                .chain(self.decoder.dif.to_le_bytes())
                .chain(self.decoder.range_hi.to_le_bytes())
                .chain(self.decoder.buffered.to_le_bytes())
                .chain(self.decoder.fed_bits.to_le_bytes()),
        );
        checked_case(
            label,
            &fixture(&workload, &desc, digest, self.requested, entry, dispatch),
            &mut (self.decoder.clone(), self.initial, *contexts),
            |state| {
                let (mut dec, mut rows, ctxs) = state.clone();
                let mut last = (u8::MAX, 0);
                let out = ctxs.map(|ctx| {
                    let (sym, word) = read(
                        &mut dec,
                        &mut rows[usize::from(ctx)].entries,
                        (ctx == last.0).then_some(last.1),
                    );
                    last = (ctx, word);
                    sym
                });
                (out, rows, dec.checkpoint())
            },
            |(dec, init, ctxs), (out, rows, cp)| {
                let (mut reference, mut wide) =
                    (dec.clone(), init.map(|r| r.entries.map(i32::from)));
                let exp = ctxs.map(|ctx| {
                    u32::from(
                        reference
                            .read_symbol(&mut wide[usize::from(ctx)])
                            .unwrap()
                            .get(),
                    )
                });
                assert_eq!((out, cp), (exp, reference.checkpoint()));
                for i in 0..2 {
                    rows[i].check(init[i], wide[i]);
                }
            },
        );
    }
}
fn reads_of<const N: usize, const L: usize>(requested: &str) {
    let data: [u8; 64] = core::array::from_fn(|i| (i * 197 + 51) as u8);
    let initial = [Row::<L>::new(0), Row::<L>::new(1)];
    for update in [false, true] {
        let cfg = SymbolDecoderConfig::new().with_cdf_update_mode(if update {
            CdfUpdateMode::Enabled
        } else {
            CdfUpdateMode::Disabled
        });
        let (repeated, changing) = ([0u8; 32], core::array::from_fn(|i| ((i / 2) % 2) as u8));
        let input = ReadInput {
            requested,
            data: &data,
            decoder: SymbolDecoder::with_config(&data, cfg).unwrap(),
            initial,
            update,
        };
        let path = ReadPath::select::<N>();
        input.case(
            &format!("cdf/trusted-32/{N}/update={update}"),
            "repeated",
            &repeated,
            &path.identity::<N>(update),
            true,
            |d, r, _| (d.read_trusted(r), 0),
        );
        if N >= 3 {
            let lbl = |p| format!("cdf/trusted-{p}-32/{N}/update={update}");
            let early = ReadPath::EarlyExit;
            input.case(
                &lbl("early-exit"),
                "repeated",
                &repeated,
                &early.identity::<N>(update),
                false,
                |d, r, _| (d.read_selected::<N>(r, update, early), 0),
            );
            if N <= 6 && !matches!(path, ReadPath::Word) {
                let word = ReadPath::Word;
                input.case(
                    &lbl("word"),
                    "repeated",
                    &repeated,
                    &word.identity::<N>(update),
                    false,
                    |d, r, _| (d.read_selected::<N>(r, update, word), 0),
                );
            }
        }
        if (3..=5).contains(&N) {
            let entry = if N == 4 && update && cdf_floor() == "avx2" {
                path.identity::<N>(update)
            } else {
                ("cdf.packed-word.carry".into(), KernelSource::Packed)
            };
            for (name, ctxs) in [("repeated", &repeated), ("changing", &changing)] {
                input.case(
                    &format!("cdf/carried-32/{N}/{name}/update={update}"),
                    name,
                    ctxs,
                    &entry,
                    false,
                    SymbolDecoder::read_trusted_carried,
                );
            }
        }
    }
}
pub(super) fn reads() {
    let p = policy();
    reads_of::<2, 3>(&p);
    reads_of::<3, 4>(&p);
    reads_of::<4, 5>(&p);
    reads_of::<5, 6>(&p);
    reads_of::<6, 7>(&p);
    reads_of::<7, 8>(&p);
    reads_of::<8, 9>(&p);
}
