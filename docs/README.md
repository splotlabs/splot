# Developer guide

Everything you need to work on splot. For using splot, see the
[user README](../README.md). Contributor and coding-agent rules are in
[AGENTS.md](../AGENTS.md).

## Toolchain

The workspace pins stable Rust in `rust-toolchain.toml` (edition 2024, resolver
3); rustup selects and installs it. SIMD kernels use `fearless_simd`. Only
`cargo +nightly fuzz` needs a nightly toolchain.

```bash
rustup show active-toolchain
cargo build --release
```

Checkout builds target `x86-64-v3` on x86-64. At startup, Auto queries
`fearless_simd` for Ice Lake AVX-512 (including OS register state); qualifying
hosts run the AVX-512 kernels in `WideKernels`
(`crates/splot-recon/src/wide_kernels.rs`) and AVX2 elsewhere. AArch64 uses NEON.
Rust callers can request a backend via `SimdPolicy` (unavailable requests fail at
startup); the C API uses Auto. Streaming decoders, `DecodeContext`, and deferred
`Picture::apply_film_grain` retain their selected backend.

Run the **AVX-512 correctness qualification** Actions workflow on native
hardware to compare Auto and forced policies against AVM (with optional timing
comparison). Set repository variable `SPLOT_AVX512_RUNNER` to a wide-capable
runner label; hosted Ubuntu jobs fail if the assigned CPU lacks AVX-512.

Generic x86-64 is supported: when built as a dependency with baseline flags, the
decoder selects SSE2, AVX2, or AVX-512 at startup. On Linux GNU, build a baseline
CLI and C library (preserving packed relative relocations and glibc 2.36) with:

```bash
RUSTFLAGS="-C target-cpu=x86-64 -C link-arg=-Wl,-z,pack-relative-relocs" \
  cargo build --release --locked --target-dir target/baseline -p splot-cli -p splot-capi
```

Below `x86-64-v3`, hot kernels run inside the selected target-feature scope
(`in_scope!`, `with_simd!`) while non-kernel code targets baseline x86-64.

## Crates

See [AGENTS.md](../AGENTS.md#project-and-crate-boundaries) for the crate map,
crate-level `AGENTS.md` guides, and dependency rules (`cargo xtask check-dependency-direction`).

## Gate

```bash
cargo xtask ci
```

It runs formatting, clippy, tests, doctests, rustdoc, external checks, crate
dependency/concurrency/zero-copy/SIMD policies, spec mirror integrity,
diagnostic registry drift, per-crate LOC and structural budgets, duplicate-code
budgets, and the documentation budget. `cargo xtask ci --fast` runs formatting,
clippy, and all repo checks while skipping full tests, rustdoc, external tools,
and the C ABI example.

## Release Splot

Install the dedicated GitHub App with **Contents** and **Pull requests**
read/write access, and set repository variables `RELEASE_PLZ_APP_CLIENT_ID` and
`RELEASE_PLZ_APP_SLUG`. In the `studio-release-automation` environment (branch
`main` only), store `RELEASE_PLZ_APP_PRIVATE_KEY` for both Release PR and
Release delivery ([reusable workflow secrets](https://docs.github.com/en/actions/how-tos/reuse-automations/reuse-workflows#using-inputs-and-secrets-in-a-reusable-workflow)).
The App installation token triggers normal checks on release PRs; delivery tags
and publishes using `GITHUB_TOKEN` ([token events](https://docs.github.com/en/actions/concepts/security/github_token)).

1. Review the release PR's shared version, `CHANGELOG.md` (including C API changes), and green CI, Portable x86, zizmor, PR title, and `license/cla` checks.
2. Squash-merge the PR when ready, then verify the three archives and SHA-256 files on the release page.

Public download links use `https://github.com/splotlabs/splot/releases/latest/download/`
for Windows (`splot-x86_64-pc-windows-msvc.zip`), Linux GNU
(`splot-x86_64-unknown-linux-gnu.tar.gz`), and Apple silicon macOS
(`splot-aarch64-apple-darwin.tar.gz`). Each native job extracts its archive and
verifies the CLI and both C link modes against committed AVM output. In `0.x`,
fixes bump patch and features/breaking changes bump minor (the pre-1.0 policy
applies to the C SDK).

To override a version on the release PR branch, run `release-plz set-version <version>`,
run `cargo update --workspace --manifest-path fuzz/Cargo.toml`, update
`CHANGELOG.md`, commit, and verify checks ([release-plz set-version](https://release-plz.dev/docs/usage/set-version)).

### Recover delivery

1. Open the failed **Release delivery** run. Check which job failed.
2. Before tagging, retry temporary failures on the original push. Merge workflow fixes before recovery.
3. If the tag exists, check that it resolves to the release PR's squash commit.
4. Set `tag` to the expected tag and `pr` to the merged PR number.
5. Run `gh workflow run release-delivery.yml -r main -f "tag=$tag" -f "pull_request=$pr"`.
   Add `-f create_missing_tag=true` only if the current version has no tag or release.
   The workflow checks CI and tags the original squash commit.
6. Check the run result and published assets on the release page.

Delivery accepts stable versions. Keep the matching draft and assets.
Recovery uses verified draft archives or a retained Actions artifact.
Rebuilds must match recorded checksums unless manual recovery finds no completed uploads.
Recovery for a public tag checks the recorded assets and makes no changes.
If the latest-release check fails, verify the newest stable tag and its assets on GitHub.
Correct the latest selection and verify the same tag again.
If source changes accumulated during recovery, run `gh workflow run release-pr.yml -r main`.

If delivery reports a conflict, compare the draft, source SHA and checksums.
Finish an earlier tagged candidate before you prepare a later release.
For an unpublished candidate that cannot deliver, record the exact `vX.Y.Z=SHA`
in the repository variable `RELEASE_SUPERSEDED_TAGS`. Separate entries with spaces.
Merge a source fix and review the next release PR.
Keep all tags and public assets in place.

## Documents

- [ARCHITECTURE.md](./ARCHITECTURE.md) - crate boundaries and runtime policies
- [TESTING.md](./TESTING.md) - test layers and proof rules
- [CONFORMANCE.md](./CONFORMANCE.md) - conformance claim policy
- [DIAGNOSTICS.md](./DIAGNOSTICS.md) - CI-enforced diagnostic registry input
- [DECISIONS/](./DECISIONS/) - durable architectural decisions
- [references/THIRD-PARTY-NOTICES.md](./references/THIRD-PARTY-NOTICES.md) -
  legal and source-boundary notices

Machine-readable sources of truth:

- `docs/IMPLEMENTATION-MATRIX.toml` (the canonical status ledger)
- `docs/DECODER-SUPPORT-MATRIX.toml`
- `docs/LOCAL-REFERENCE-EVIDENCE.toml`
- `docs/audits/av2-conformance-ledger.json`
- `tests/conformance/manifest.toml`
- `tests/conformance/decoder-oracle.toml`
- `tests/conformance/decoder-oracle-coverage.toml`

Generated markdown status reports are not committed. Render them on demand:

```bash
cargo xtask feature-status
cargo xtask spec-coverage
cargo xtask decoder-support
cargo xtask decoder-fixtures coverage
```
