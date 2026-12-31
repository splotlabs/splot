# AGENTS.md

Canonical rules for humans and coding agents in this repository. `CLAUDE.md`
and `.github/copilot-instructions.md` point here.

## Behavior

1. Ask, do not assume. When ambiguity materially changes intent, architecture,
   or requirements, ask first; when running unattended and non-blocking, pick
   the most reasonable interpretation and record the assumption.
2. Aim for the best design that fits the problem — never a hack, workaround, or
   speculative abstraction. After understanding the real flow, stop at the first
   rung that holds: existing code, standard library, installed dependency, or
   the minimum new code that works.
3. Fix root causes within scope during the session; keep unrelated fixes
   separate. For a deferred fix, follow the
   [shared issue procedure](https://github.com/splotlabs/.github/blob/main/AGENTS.md#defects-found-during-work).
4. Flag uncertainty explicitly; verify hypotheses with small local checks.
5. Reduction and cleanup work must delete more complexity than it adds. Do not
   add xtask commands, budget ratchets, status-matrix rows, or process docs
   unless explicitly asked, and never move code merely to game line-count tools.

## Project and Crate Boundaries

`splot` is a Rust AV2 toolkit (stable Rust 1.100.1, edition 2024, resolver 3;
fuzzing uses nightly). Before editing a crate that has its own `AGENTS.md`,
read that file in addition to this one:

| Crate | Role & Dependencies | Crate Rules |
| --- | --- | --- |
| `crates/splot-core` | AV2 syntax, parsers, canonical HLS/DPB state -> `splot-tables` | [AGENTS.md](crates/splot-core/AGENTS.md) |
| `crates/splot-recon` | Padded frame storage, `PlaneSlice`/`PlaneMut`, SIMD kernels -> `core`, `tables` | [AGENTS.md](crates/splot-recon/AGENTS.md) |
| `crates/splot-decode` | Planning, tile decode, rolling SB-row pipeline -> `core`, `parallel`, `recon` | [AGENTS.md](crates/splot-decode/AGENTS.md) |
| `crates/splot-parser` | Temporal unit framing, OBU payload facts and frame units for external consumers -> `core` | [AGENTS.md](crates/splot-parser/AGENTS.md) |
| `crates/splot-validate` | Parser-driven conformance diagnostics -> `core`, `parser` | [AGENTS.md](crates/splot-validate/AGENTS.md) |
| `crates/splot-parallel` | Sole approved concurrency runtime (`WorkerPool`, `RowScheduler`) | no `splot-*` deps |
| `crates/splot-tables` | Generated AV2 § 9 tables | dependency-free |
| `crates/splot-encode` | Encoder API, Y4M input, IVF writer -> `core`, `parallel`, `recon`, `decode` | read `THIRD-PARTY-NOTICES.md` |
| `crates/splot-cli` | Thin CLI binary -> `core`, `parallel`, `decode`, `validate`, `encode` | nothing depends on it |
| `crates/splot-capi` | C ABI of the streaming decoder (`splot.h`, `abi.rs`) -> `core`, `decode` | nothing depends on it |
| `xtask` / `fuzz` | Standalone automation / out-of-workspace `cargo-fuzz` targets | standalone |

`cargo xtask check-dependency-direction` enforces the crate graph.

## Anti-Slop Rules

- **No single-implementer traits or `*View` projections**: a trait requires
  `>= 2` production implementers (or `dyn` type erasure / breaking a crate
  cycle). Pass concrete types (`&SequenceHeader`, `&FrameHeaderCore`,
  `PlaneSlice`, `PlaneMut`) directly.
- **No 1:1 per-submodule error-wrapper ladders**: use one flat domain
  `thiserror` enum per crate or subsystem boundary instead of per-file wrappers.
- **No twin `u8`/`u16` plumbing**: keep sample dispatch generic over
  `ReconSample` down to measured arch-specialized SIMD inner loops.
- **Replace, never layer**: delete superseded paths, dead fields, compatibility
  shims, and orphaned `pub(crate)` helpers in the same PR.
- **Test behavior at entry points**: prefer compact table-driven tests,
  `#[cfg(test)]` scalar-oracle loops, and bitstream fixtures over white-box
  tests that mirror private helper decompositions.
- **No cosmetic line-packing macros**: use macros or tables only to remove real
  AST duplication across types/lanes, never wrapper macros that obscure control
  flow just to compress line counts.
- **Line counts do not grow silently**: `check-source-lines`,
  `check-comment-density`, and `check-doc-budget` gate per-crate LOC,
  implementation comments, and manual markdown on the merge base, so no count is
  stored. Never accept growth for refactors, bug fixes, or scaffolding —
  simplify the touched crate first. When genuine net-new capability or required
  regression coverage still needs lines, a commit carries the trailer the check
  names, `Loc-Accept: <unit> +N <reason>` (no human sign-off pause; comment
  growth needs maintainer approval). Never raise `max_deletable_lines = 0`.

## Before Editing

- Run `git status --short`, inspect files you will change, and preserve user work.
- Non-trivial changes use a stable Feature ID from `docs/IMPLEMENTATION-MATRIX.toml`.
- Commit subjects and PR titles use Conventional Commits with single-word scopes.

## Autonomous Work

The owner enables autonomous mode in the task ("autonomous", "take it to merge")
or by handing over a GitHub issue; otherwise commit, push, PR, or merge must be
requested. In autonomous mode, run the full loop without asking: branch,
implement, commit, run the gate and code review, push, open the PR, address
every review comment, and merge when CI is green. Stop only for owner decisions
(unclear requirement, larger restructure or competing sound designs, destructive
action, or a rule under `Human Sign-Off`), asking once with options and a
recommendation. Never merge with a hack, weakened check, or skipped test.

## Acceptance

Use `cargo xtask ci` as the full gate (GitHub CI runs it). Locally, run
`cargo xtask ci --fast` (fmt, clippy, repo checks) plus tests for touched
crates. Generated status markdown is never committed; render it on demand.

## Coding Standards

- Put codec and validation fixes in the owning library; keep `splot-cli` thin
  and keep independent test oracles separate from production code.
- Library errors use `thiserror`; `anyhow` is allowed only in `splot-cli` and `xtask`.
- No reachable library `unwrap`, `expect`, `panic!`, `todo!`, or `unimplemented!`.
  Never satisfy panic lints with silent fallbacks (`unwrap_or`, `.ok()`,
  `else { return }`) on bitstream values; return a typed error.
- Use strong types at public boundaries (enum for closed sets, struct for
  coupled values, `Option` for absence); one type and function per concept.
- Items called only by tests are `#[cfg(test)]`, not `pub`. Public items have docs.
- Every `.rs` file starts with the PolyForm SPDX header. Target `<= 1000`
  physical lines per file (hard cap `2500`).
- `unsafe_code = "forbid"` workspace-wide except reviewed modules in
  `splot-decode`, `splot-parallel`, `splot-recon`, and `splot-capi` (`deny` +
  module `allow`).
- Waive lints with `#[expect(lint, reason = "...")]` on the smallest item, or on
  the crate when most of its modules need it. Delete stale expectations. Use `#[allow]` only for target/cfg-gated code,
  macros, generated files, and `unsafe_code` boundaries. Test items under
  `#[test]` / `#[cfg(test)]` need no panic-lint waiver; `crates/*/tests/` and
  `cfg(all(test, ...))` helpers still do.

## Rust and C Decoder API

`splot-capi` mirrors `Decoder`, `DecoderSettings`, and `Picture` in dav1d/dav2d
shape (open, send, get, flush, drain, close; plain structs; no demuxing or file
I/O). Any public API change on those types updates `splot-capi` (`splot.h`,
`abi.rs`) or explains why a C host does not need it. New struct fields take
reserved space without changing sizes or existing offsets.

## AV2, Diagnostics, and Encoder Gate

- Ground AV2 syntax, constants, tables, and semantics in `docs/spec/av2/1.0.0/`
  (cite `§ N.M` + mirror path). AV2 OBU headers are § 5.2.2; never use AV1 tables.
- AVM is the differential-testing oracle. Findings carry stable `rule_id`,
  `severity`, optional `spec_section`, optional offset, and `message`.
- Before changing encoder-facing code or research docs, read
  `docs/references/THIRD-PARTY-NOTICES.md`. rav1e and SVT-AV1 are engineering
  inspiration only; AV2 behavior comes from the AV2 spec and AVM.

## Performance and Testing

- Decode speed is a product requirement across 8-bit, 10-bit, and all thread
  counts. Measure first, keep repeatable net wins, explain any per-stream loss
  above ~0.5%, and never tune with fixed caps or per-stream heuristics. See
  [crates/splot-recon/AGENTS.md](crates/splot-recon/AGENTS.md) and
  [crates/splot-decode/AGENTS.md](crates/splot-decode/AGENTS.md) for SIMD and
  runtime rules.
- Binary size is gated by `check-binary-size` (`tests/perf/binary-size.toml`)
  for `splot` and `libsplot_capi.so` (`x86-64-v3` and portable `x86-64`). Keep
  `Result<T, E>` and high-fanout header/tile/worker/RD structs small (box rare
  payloads, narrow bounded ints/bitmasks, collapse exclusive states), forward
  `thiserror` `Debug` via `debug_as_display!`, pass `&dyn Fn`/`&mut dyn FnMut`
  on multi-caller encoder search helpers, outline boxing `From`/fallback paths
  (not leaf `sret` error constructors), and gate `#[inline(always)]` on data.
- Testing priority: parser unit tests, property/fuzz no-panic coverage,
  `inspect` snapshots, conformance vectors, then AVM differential tests. When a
  shared default changes, test affected callers through normal entry points.
  See `docs/TESTING.md`.

## Licensing and Human Sign-Off

Project code, docs, tests, fixtures, and automation are PolyForm Noncommercial
1.0.0 except the quarantined AV2 spec mirror (`docs/references/THIRD-PARTY-NOTICES.md`).

Ask before: adding a third-party dependency, changing the crate dependency
graph, adding an `unsafe` block, algorithmic encoder choices, ambiguous AV2
spec interpretation, or changing legal/licensing terms.

## Comments and Docs

Comments are rare and state only what is true of the code now (no history,
ticket IDs, milestones, or "previously" wording). A `TODO(spec: FEATURE-ID)` is
one sentence. Enforced by `check-ai-slop`, `check-comment-density`, and
`check-doc-budget`.
