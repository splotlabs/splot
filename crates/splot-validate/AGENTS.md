# `splot-validate` Agent Rules

Read the repository root [AGENTS.md](../../AGENTS.md) together with this file.

## Ownership

`splot-validate` turns `splot-parser` facts and canonical `splot-core` HLS/DPB/layer state transitions into structured conformance diagnostics (`rule_id`, `severity`, optional `spec_section`, optional offset, `message`).

## Hard Rules

- **Thin multi-diagnostic lint layer only**: never duplicate bitstream parsers, header projection traits, frame unit segmentation, or a second DPB/OPS/LCR/CMVS/MSDO state machine. Feed each OBU to `splot_parser::Parser` once and emit diagnostics from its facts and from `splot-core` state and errors.
- **Single-threaded and runtime-free**: `splot-validate` depends only on `splot-core` and `splot-parser`; `splot-parallel` and `unsafe` are banned.
- **Diagnostic registry sync**: every emitted `rule_id` must match `docs/DIAGNOSTICS.md` (`cargo xtask check-diagnostic-registry`).
- **Coverage without bloat**: keep crate line coverage `>= 90%` using compact table-driven bitstream tests and committed strict fixtures (`tests/fixtures/MANIFEST.toml`), not hand-rolled parser-state mirroring scaffolding.
