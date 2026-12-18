# `splot-parser` Agent Rules

Read the repository root [AGENTS.md](../../AGENTS.md) together with this file.

## Ownership

`splot-parser` provides reusable AV2 Annex-B and IVF elementary stream framing, OBU payload syntax facts, frame-unit boundaries, active `StreamInfo`, and `RandomAccess` discovery for external consumers and `splot-validate`.

## Hard Rules

- **Structure and facts only**: never decide conformance (`splot-validate` owns diagnostics) and never decode pixels or schedule tiles (`splot-decode` owns decoding). Record malformed payload syntax as a fact in `ObuFacts::payload` and continue without panicking.
- **Zero-copy and O(1) bounded state**: `Obus`, `Obu`, and `ObuFacts` borrow caller slices, `Unit` borrows `UnitReader`'s buffer, `TuFramer` keeps scalar offsets only, and `Parser` state never grows with stream length.
- **Minimal dependency surface**: `splot-parser` depends only on `splot-core` and `thiserror` (`splot-parallel` and `unsafe` are banned; re-export `splot_core` so downstream consumers need no second dependency for header types).
- **Explicit unknown values**: absent stream signaling stays `None`/unknown rather than silently substituting defaults; external configuration enters explicitly via `provide_sequence_header` / `expect_external_configuration`.
