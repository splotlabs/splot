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

Checkout builds target `x86-64-v3` on x86-64. At startup, Auto asks
`fearless_simd` for its Ice Lake AVX-512 capability, including OS register
state and the required instruction extensions. On a qualifying host the
operations that have an AVX-512 kernel use it, listed in `WideKernels`
(`crates/splot-recon/src/wide_kernels.rs`); other work uses AVX2. AArch64
uses NEON.

Rust callers can request a backend through `SimdPolicy`. An unavailable
request returns an error at startup. The C API uses Auto. A streaming decoder
retains its selected backend across frames and flushes, and a
`DecodeContext` across its synchronous decodes. A deferred
`Picture::apply_film_grain` uses the backend stored with the picture.

Run the **AVX-512 correctness qualification** Actions workflow on native
hardware to compare Auto and both forced policies against AVM. Its timing
option compares the forced backends on the same runner. Set the repository
variable `SPLOT_AVX512_RUNNER` to a registered wide-capable runner label for
repeatable access. The default Ubuntu hosted pool contains several CPU models;
the hardware check fails if the assigned runner lacks the required features.

Generic x86-64 is supported. Cargo uses the consuming workspace's
configuration when building splot as a dependency, so with generic x86-64
flags the decoder selects SSE2, AVX2 or AVX-512 kernels at startup. On Linux
GNU, this command builds a baseline CLI and C library while retaining the
release's packed relative relocations and glibc 2.36 requirement.

```bash
RUSTFLAGS="-C target-cpu=x86-64 -C link-arg=-Wl,-z,pack-relative-relocs" \
  cargo build --release --locked --target-dir target/baseline -p splot-cli -p splot-capi
```

Below the `x86-64-v3` floor the hot kernels run their loops in the
target-feature scope of the selected level (`in_scope!`, `with_simd!`), so
their vector operations stay inlined; code outside the kernels targets
baseline x86-64.

## Crates

```text
crates/splot-core      AV2 bitstream model and parsers
crates/splot-parallel  approved concurrency primitives
crates/splot-tables    generated AV2 § 9 tables
crates/splot-recon     reconstruction primitives and frame storage
crates/splot-decode    decode planning, streaming decoder, runtime output
crates/splot-validate  parser-driven conformance diagnostics
crates/splot-encode    encoder API, Y4M reader, IVF writer
crates/splot-cli       thin `splot` binary
crates/splot-capi      C ABI of the streaming decoder
xtask                  repository automation
fuzz                   cargo-fuzz targets outside the workspace
```

`cargo xtask check-dependency-direction` enforces the dependency direction.

## Gate

```bash
cargo xtask ci
```

It runs formatting, clippy, tests, doctests, rustdoc, optional external tool
checks, dependency and concurrency policy, spec mirror integrity, diagnostic
registry drift, the duplicate-code budget and the documentation budget.
`cargo xtask ci --fast` keeps formatting, clippy and the repo checks and skips
tests, rustdoc, external tools and the C ABI example, which GitHub CI runs.

## Release Splot

Install a dedicated GitHub App on this repository. Select only repositories that the App releases.
Grant **Contents** and **Pull requests** read and write access. Set the repository variables
`RELEASE_PLZ_APP_CLIENT_ID` and `RELEASE_PLZ_APP_SLUG` to the App client ID and slug.

Create the `studio-release-automation` environment in this repository. Permit deployments from
the `main` branch only. Store `RELEASE_PLZ_APP_PRIVATE_KEY` as a secret in that environment.
The Release PR job uses this environment for manual runs and calls from Release delivery.
Release delivery passes the key by name. GitHub supplies the value from the called job's
environment. After both entry points obtain an App token, remove the old repository secret.
[GitHub reusable workflow secrets](https://docs.github.com/en/actions/how-tos/reuse-automations/reuse-workflows#using-inputs-and-secrets-in-a-reusable-workflow)

The installation token starts the usual checks when the app creates or
updates a release PR. Delivery creates the tag and publishes the release in
one workflow with `GITHUB_TOKEN`.
[GitHub token events](https://docs.github.com/en/actions/concepts/security/github_token)

1. Review the app's release PR. Check the shared version and root changelog.
2. Check that the release notes include all product changes, including C API changes.
3. Check that CI, Portable x86, zizmor, PR title, and `license/cla` pass for the current PR head.
4. If this PR will produce the first public release, get the owner's approval.
5. Squash-merge the PR when you approve the release.
6. Check the three archives and their SHA-256 files on the release page.

Public download links use `https://github.com/splotlabs/splot/releases/latest/download/`
with the filenames below, starting with the first three-platform release.
The original 0.1.0 release uses a versioned Linux filename.

- `splot-x86_64-pc-windows-msvc.zip` for Windows x86-64-v3.
- `splot-x86_64-unknown-linux-gnu.tar.gz` for Linux GNU x86-64-v3.
- `splot-aarch64-apple-darwin.tar.gz` for macOS on Apple silicon.

Each native job extracts its archive and tests the CLI and both C link modes
against the committed AVM output. Delivery publishes the complete set together.

In 0.x, fixes increase the patch version. Features and breaking changes increase
the minor version. The changelog identifies breaking changes. Treat 1.0 as a
separate API decision. The pre-1.0 API policy applies to the C SDK.

To prepare the first release, run `gh workflow run release-pr.yml -r main -f bootstrap=true`.
Keep the draft for `0.1.0` open for owner review.
Mark the PR ready for review before you merge it.

To change a version, run the pinned `release-plz set-version <version>` on the
release PR branch. Run `cargo update --workspace --manifest-path fuzz/Cargo.toml`.
Edit the matching section in `CHANGELOG.md` to change the notes. Commit the
edits to the PR branch. Review the checks for the new head. If release-plz
replaces an edited PR after `main` changes, copy the edits to its replacement.
[release-plz set-version](https://release-plz.dev/docs/usage/set-version)

### Recover delivery

1. Open the failed **Release delivery** run. Check which job failed.
2. If the tag does not exist, re-run delivery for the original push of the merge commit.
3. If the tag exists, check that it resolves to the release PR's squash commit.
4. Set the shell variables `tag` and `pr` to the verified tag and merged PR number.
5. Run `gh workflow run release-delivery.yml -r main -f "tag=$tag" -f "pull_request=$pr"`.
6. Check the run result and published assets on the release page.

Keep the matching draft and staged assets. Delivery accepts stable versions.
Recovery can use the verified archives in the draft or a retained Actions
artifact. A rebuild must match the recorded checksums if the draft contains an uploaded asset.
Manual recovery can record new checksums for a draft with no completed assets.
Recovery for a public tag checks the recorded assets and makes no changes.
If the latest-release check fails after publication, check the tag on the public
release page. Verify the newest stable release and its assets before correcting
the latest selection in GitHub. Then repeat the verification for the same tag.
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
cargo xtask decoder-conformance-coverage
cargo xtask decoder-fixtures coverage
```
