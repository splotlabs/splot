# `splot-validate` Agent Rules

Read the repository root [AGENTS.md](../../AGENTS.md) together with this file.

## Ownership

`splot-validate` turns `splot-core` parse results and canonical HLS/DPB/layer state transitions into structured conformance diagnostics (`rule_id`, `severity`, optional `spec_section`, optional offset, `message`).

## Hard Rules

- **Thin multi-diagnostic lint layer only**: never duplicate bitstream parsers, header projection traits, or a second DPB/OPS/LCR/CMVS/MSDO state machine. Drive `splot-core` directly and emit diagnostics from its state and errors.
- **Single-threaded and runtime-free**: `splot-validate` depends only on `splot-core`; `splot-parallel` and `unsafe` are banned.
- **Diagnostic registry sync**: every emitted `rule_id` must match `docs/DIAGNOSTICS.md` (`cargo xtask check-diagnostic-registry`).
- **Coverage without bloat**: keep crate line coverage `>= 90%` using compact table-driven bitstream tests and committed strict fixtures (`tests/fixtures/MANIFEST.toml`), not hand-rolled parser-state mirroring scaffolding.
