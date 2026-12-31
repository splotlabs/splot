# `splot-core` Agent Rules

Read the repository root [AGENTS.md](../../AGENTS.md) together with this file.

## Ownership

`splot-core` owns AV2 syntax types, `BitReader`, OBU/IVF/Annex-B parsers, § 9 table lookups, and the single canonical HLS/DPB/reference-slot/OPS/LCR/CMVS/MSDO state machine shared by `splot-validate` and `splot-decode`.

## Hard Rules

- **No encoder writers or RDO helpers**: `splot-encode` owns bitstream encoding, rate sinks, and encoder header builders. Do not add encoder-only serialization or trial-write helpers here.
- **No `*View` traits or header projection structs**: pass `&SequenceHeader`, `&MultiFrameHeaderRecord`, and `&FrameHeaderCore` directly. Never add single-implementer projection traits or adapter structs.
- **One canonical HLS/DPB state machine**: extend the shared stream/layer/reference-slot state machine here rather than duplicating state transitions in `splot-validate` or `splot-decode`.
- **Runtime-free and safe**: `splot-parallel`, thread spawning, and `unsafe` are banned (`splot-core` depends only on `splot-tables`).
- **Typed, compact headers and errors**: malformed/truncated bitstreams return typed errors (prefer `error_enums!` / `debug_as_display!`); keep high-fanout headers (`FrameHeaderCore`, `MetadataPayload`, `SegmentFeature`) compact by boxing rare payloads (`Option<Box<T>>`/`Vec`) and narrowing bounded AV2 fields.
- **Compact parser tests**: cover positive, negative, and EOF bitstream cases with compact table-driven tests rather than hand-built struct-mirroring builders.
