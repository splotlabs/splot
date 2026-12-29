# Unified AV2 rate control for Splot

This directory holds research attachments. Start implementation from current `main`. Never merge this research branch or base a product PR on it. Use the full attachment commit from the epic to pin this directory in a cloud job.

- [16-page report](splot-rate-control.pdf) and [searchable report with paper and code links](splot-rate-control.md). Pages 2–5 cover Splot experiments, 6–10 review code and alternatives, 11–14 specify the proposed math, 15–16 describe validation.
- [Lab ZIP](splot-rate-control-lab.zip) contains the matching Markdown, ten input CSVs with checksums and pinned source URLs, six derived tables, replay and arithmetic tests. No media or external paper copies. [16 independent tests](test_contract.py) are also directly runnable.
- [Packet reader](check_ivf.py) independently checks the expected cadence and payload of a **Splot CLI Y4M** encode. It assumes zero-based PTS and one IVF record per displayed picture. It includes all in-band bytes, cannot distinguish filler by itself and does not check AV2 syntax.
- [Earlier two-pass pack](https://github.com/splotlabs/splot/tree/7da61029e57086bd867cec32da7ffcefcf49b5da/research/two-pass-vbr) contains separate synthetic Y4M controls and a different baseline. Keep its results separate.
- [Frozen protocol](https://github.com/splotlabs/splot/issues/3209#issuecomment-8154941829) and [holdout exclusions](https://github.com/splotlabs/splot/issues/3222#issuecomment-8182882515) apply to shared qualification work. Changes that target only a single mode must demonstrate identity for unaffected paths.

## Stage once for an offline job

Run the following in Bash from the **product checkout** with the correct branch already checked out. Pre-stage pinned Rust dependencies, AVM, relevant permitted source media and the base revision. Set `PACK` to the immutable attachment SHA from the epic. Keep the same shell for subsequent commands.

```bash
set -euo pipefail
git status --short
BASE=$(git rev-parse HEAD)
: "${PACK:?Set PACK to the full attachment commit in the epic}"
git fetch --no-tags origin refs/heads/research/unified-rate-control-20261229
LAB=$(mktemp -d)
for name in README.md splot-rate-control.pdf splot-rate-control.md splot-rate-control-lab.zip test_contract.py check_ivf.py
do
  git show "$PACK:research/unified-rate-control/$name" > "$LAB/$name"
done
printf 'Product base %s\nAttachments %s\nWorking data %s\n' "$BASE" "$PACK" "$LAB"
(
  cd "$LAB"
  printf '%s  %s\n' 1ba87bde3de0a8ad9f809b8675451401dad0e99d0b33a8f4971e6f1d3456b40c splot-rate-control.pdf b62727fe74f3245a4ccc41f56e003579586d7f4c67cc6e0c724b8632c721c93b splot-rate-control-lab.zip | sha256sum --check -
  python3 -m zipfile -e splot-rate-control-lab.zip .
  cd splot-rate-control-lab
  sha256sum --check SHA256SUMS
  cmp test_contract.py ../test_contract.py
  python3 test_contract.py
)
```

The 16 standard-library tests are executable examples for independent Rust tests. They do not measure an encoder. The optional archived curve replay uses a separate Python 3.12 environment. Install its pinned requirements only in that environment, before disconnecting. No product or CI dependency is needed.

```bash
(
  cd "$LAB/splot-rate-control-lab"
  python3.12 -m venv "$LAB/venv"
  "$LAB/venv/bin/python" -m pip install -r requirements.txt
  "$LAB/venv/bin/python" replay.py
)
```

Expect 584 records, 344 distinct recorded bitstream hashes, 30 curve comparisons, 0/126 off-diagonal splices winning against both stock modes on both metrics in all fits, and +2.2887% / +2.7886% seven-point two-pass penalties on the historical three-title set. See the enclosed lab README for the metric conventions. Recalculation verifies historical measurements only. No fresh encoding or general claim follows from it.

## Reproduce the opening before tuning

Use the input in [#3293](https://github.com/splotlabs/splot/issues/3293) or stage the checked original outside Git. Keep separate outputs per revision. Record the base commit and binary SHA. Test natural length separately if a requested limit affects planning. The requested 130-frame ceiling alone does not establish trusted duration.

```bash
cargo build --release --locked -p splot-cli
SPLOT="$PWD/target/release/splot"
INPUT=target/ctc-clips/SceneComposition_1.y4m
printf '%s  %s\n' efc83d8702488a7d5b8c1cc9262c175becbc9f65e1256a2d0022141f16bb61c3 "$INPUT" | sha256sum --check -
RUN=$(mktemp -d)
sha256sum "$SPLOT"
for rate in 135 412
do
  for passes in 1 2
  do
    flags=()
    if [ "$passes" = 2 ]; then flags+=(--two-pass); fi
    name="$RUN/page-$rate-$passes"
    "$SPLOT" encode "$INPUT" -o "$name.ivf" --limit 130 --preset 8 --keyint 120 --threads 1 --content auto --rc vbr --bitrate "$rate" --progress off --stats "${flags[@]}" > "$name.csv"
    "$SPLOT" validate --strict "$name.ivf"
    python3 "$LAB/check_ivf.py" "$name.ivf" 130 15 "$rate" > "$name.json"
  done
done
printf 'Development output %s\n' "$RUN"
```

The historical P8 412 kb/s records used 6,441,992 bits in one pass and 7,171,296 in two. The budget was 3,570,666.67 bits and both first crossed on packet eight. Record the new baseline even when different. Do not copy these as expected bytes for a fixed build. Use actual payload as the rate axis and retain separate useful-video and padding counts from the trace. Run the independent AVM decode and scoring steps separately.

## Check the product

Read the live [repository rules](https://github.com/splotlabs/splot/blob/main/AGENTS.md), applicable crate guidance, [source-use policy](https://github.com/splotlabs/splot/blob/main/docs/references/THIRD-PARTY-NOTICES.md) and [feature matrix](https://github.com/splotlabs/splot/blob/main/docs/IMPLEMENTATION-MATRIX.toml) before editing. Keep current sign-off boundaries. Use existing tools and honor the current version of each command. For a PR, replace BASE with its actual merge base.

```bash
cargo test --locked -p splot-encode
cargo test --locked -p splot-cli --test cli --test encode_decode_roundtrip
cargo test --locked -p xtask bd_rate
cargo xtask ci --fast
cargo xtask bd-rate --base "$BASE" --rows screen-vbr-p10,screen-two-pass-p10
cargo xtask bd-rate --base "$BASE" --jobs 2
python3 scripts/check-encoder-avm.py target/perf-streams --splot target/release/splot --avmdec "$SPLOT_AVM_DECODER"
cargo xtask ci
```

Stage the required assets and AVM ahead of the corresponding gate. Use the current repo pin for current CI and keep the frozen protocol pin for historical comparisons. The generated P10 scroll checks do not cover P8 changing screens. The current gate's own scorer and threading do not replace the pinned 1T/4T campaign. No FFmpeg, VMAF or scientific Python packages in product CI.

## Handoff for every work item

1. Read the parent, this task, linked decisions, last experiment comments and open PRs. Verify prerequisites by commit or evidence. Use the current product code. Preserve unrelated work and keep one independently reviewable change per PR. A second owner of the same experiment should reuse the first result.
2. Run the smallest failing test or matched baseline first. State the hypothesis and pass/fail criteria before changing it. Keep raw experiments outside the product. A rejected experiment can finish with reproducible data and removal of the rejected variant. A required safety fix stays open if it fails.
3. Post a compact result with issue, feature IDs, revisions, host, commands, exact input and output hashes, declared flags and effective decisions, tests, raw point links, rate bias/tails, quality, retries, latency, CPU, RSS, failures, limitations and the next ready dependency. Keep timing untraced. Use explicit pending status for missing prerequisites. A pending result is never a pass.
4. Continue independent cloud work if a host or dataset is missing. Do not open the sealed evaluation set for training. Do not declare a release or change a public default from cloud results alone.
