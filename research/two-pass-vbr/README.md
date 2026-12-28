# Splot AV2 two-pass VBR research pack

These are attachments for the two-pass VBR epic. Use the actual Splot default branch as the code base. Keep this archive branch separate from implementation PRs. All links below are usable without a ChatGPT session.

- [14-page report](splot-two-pass.pdf) · [Searchable Markdown with the same findings, source links and papers](splot-two-pass.md)
- [Reproduction archive](splot-two-pass-lab.zip) · SHA-256 `90ebb0daf36be109d73c83f5e2b82ba76001d9261ba7d8e6d666af85fba11933`
- The PDF SHA-256 is `dc0668fd1ad44c89fa22755744c84ea02d725209bf598c01c4ffd0299420042c`. The report covers [f67f46525](https://github.com/splotlabs/splot/commit/f67f4652533388cf1c6b2f0fa66e9eae8e8986e7). Recheck the diff against the real PR base. Its numbers are historical controls.

The archive contains scripts, generated inputs and all 192 scored runs with decoder checks, per-packet bits and per-picture statistics. There are no encoder or decoder executables, external test vectors or third-party papers in it. The report links to source material. The full sweeps use separately downloaded, hash-checked inputs. Follow the ZIP's README for those.

## Cloud setup from a normal Splot checkout

Use the full attachment commit from the epic link as `PACK`. Fetch this branch once at environment setup if the runtime is offline. Save files outside the worktree. The SHA check prevents a different bundle from silently replacing the controls. The following uses only Git, Python 3 and the usual Linux command-line tools. An agent with only the issue text can implement the specified deterministic unit tests without fetching anything.

```bash
set -eu
git status --short
BASE_SHA=$(git rev-parse HEAD)
git fetch --no-tags origin refs/heads/research/two-pass-vbr-20261228
PACK=$(git rev-parse FETCH_HEAD)
LAB=$(mktemp -d)
git show "$PACK:research/two-pass-vbr/splot-two-pass-lab.zip" > "$LAB/bundle.zip"
git show "$PACK:research/two-pass-vbr/splot-two-pass.md" > "$LAB/report.md"
(cd "$LAB" && printf '%s  bundle.zip\n' 90ebb0daf36be109d73c83f5e2b82ba76001d9261ba7d8e6d666af85fba11933 | sha256sum --check - && python3 -m zipfile -e bundle.zip . && python3 check_results.py results)
printf 'base %s\npack %s\nlab %s\n' "$BASE_SHA" "$PACK" "$LAB"
```

Record the PR's actual base before editing. A rebased or previously modified checkout needs the intended merge base. Read the current [agent rules](https://github.com/splotlabs/splot/blob/main/AGENTS.md), [source policy](https://github.com/splotlabs/splot/blob/main/docs/references/THIRD-PARTY-NOTICES.md), applicable crate guidance and [feature entry](https://github.com/splotlabs/splot/blob/f5ade9373451ad5ce4f0c7b566b7818ff55913e1/docs/IMPLEMENTATION-MATRIX.toml#L7290). Use `ENC-TWO-PASS-VBR`, with `ENC-RATE-CONTROL` and `ENC-RATE-CONTROL-V2` where relevant. Respect the project's sign-off rules. Separate experimental strategies from approval to ship one. No new required dependency, public mode or automatic switch is implied.

### Reproduce the two faults before editing

Use the same commands with a fresh output directory for each candidate. The original CLI accepted the first tile invocation and rejected only the second with a proxy tile-edge error. The second command should succeed after the fix. Never use a broad exception handler to pass a failure.

```bash
cargo build --release -p splot-cli --locked
SPLOT="$(pwd)/target/release/splot"
RUN=$(mktemp -d)
"$SPLOT" encode "$LAB/inputs/tile.y4m" --preset 7 --bitrate 200 --threads 1 --tile-widths 1,3 -o "$RUN/one.ivf"
"$SPLOT" encode "$LAB/inputs/tile.y4m" --preset 7 --bitrate 200 --threads 1 --tile-widths 1,3 --two-pass -o "$RUN/two.ivf"
```

The spending test runs independently. It measures output packets, which may contain a hidden picture and a display event. On the audited binary, both auto paths cross 307,200 bits on packet 22 of 96.

```bash
RUN=$(mktemp -d)
for content in auto natural screen
do
  for passes in 1 2
  do
    flags=()
    if [ "$passes" = 2 ]; then flags+=(--two-pass); fi
    "$SPLOT" encode "$LAB/inputs/moving.y4m" --preset 8 --bitrate 96 --threads 1 --progress off --content "$content" "${flags[@]}" -o "$RUN/$content-$passes.ivf"
  done
done
python3 - "$RUN" <<'PY'
from itertools import accumulate
from pathlib import Path
from struct import unpack_from
import sys
files = sorted(Path(sys.argv[1]).glob("*.ivf"))
assert len(files) == 6
for stream in files:
    data = stream.read_bytes()
    assert data[:4] == b"DKIF" and data[8:12] == b"AV02"
    off = unpack_from("<H", data, 6)[0]
    num, den = unpack_from("<II", data, 16)
    assert num == 30 * den and den > 0
    sizes = []
    while off < len(data):
        size, pts = unpack_from("<IQ", data, off)
        assert pts == len(sizes)
        sizes.append(8 * size)
        off += 12 + size
    assert off == len(data) and len(sizes) == 96
    cross = next((k for k, s in enumerate(accumulate(sizes), 1) if s > 307200), None)
    print(stream.stem, "kb/s", sum(sizes) / 3200, "first over budget", cross)
PY
```

### Checks and evidence

Run relevant tests before and after each change. Match the repository's current toolchain and CPU requirements. Check out the actual base commit and pre-stage the pinned AVM decoder, Cargo dependencies and external vectors in the cloud setup phase if permitted. Keep the checks below distinct. A missing external prerequisite leaves the relevant result pending. Continue the independent work.

```bash
cargo test -p splot-encode --locked --lib rate_control::tests::two_pass_vbr_follows_the_first_pass
cargo test -p splot-encode --locked --test packet_identity the_first_pass_does_not_depend_on_the_pts
cargo test -p splot-cli --locked --test encode_decode_roundtrip crf_and_bitrate_clips_encode_validate_and_decode_to_the_encoder_stats
cargo test -p xtask --locked bd_rate
cargo xtask ci --fast
cargo test -p splot-encode --locked --all-targets
cargo test -p splot-encode --locked --doc
cargo test -p splot-cli --locked --all-targets
```

With the base, corpus in `target/perf-streams`, release CLI and the project's pinned `SPLOT_AVM_DECODER` available, also run the following. Preserve independent point results outside temporary gate directories.

```bash
cargo xtask bd-rate --base "$BASE_SHA" --jobs 2
python3 scripts/check-encoder-avm.py target/perf-streams --splot target/release/splot --avmdec "$SPLOT_AVM_DECODER"
cargo xtask ci
```

Use the native XPSNR scorer for both sides. A standalone QP-only sweep cannot establish VBR results. No CI installation or invocation of FFmpeg, VMAF or SciPy. Optional offline analysis in the lab uses NumPy and SciPy. Keep it separate from Splot’s dependency graph. Stage additional metrics according to the owner protocol in [#3136](https://github.com/splotlabs/splot/issues/3136#issuecomment-8150003307). Hold AQ constant within pairs and run its interactions separately.

Record commit IDs, commands, binary and input hashes, capabilities, content mode, requested and effective tools, frame count, exact duration, actual packet payload, target error, quality, burst and tail measurements, pass times, peak memory and decode checks. Include raw data, failures and unsupported comparisons. Preserve these outside the source tree. No physical-host timing claim follows from a shared VM. Link the outstanding native handoff to the issue.

### Competing implementations

Start with the [SVT-AV2 v0.1 guide](https://github.com/AOMediaCodec/SVT-AV2/blob/3864e443b70b4669d591078865617641ad4833c3/Docs/svt-av2_encoder_user_guide.md#vbr-two-passes), [settings](https://github.com/AOMediaCodec/SVT-AV2/blob/master/Docs/Parameters.md) and [rate model](https://github.com/AOMediaCodec/SVT-AV2/blob/ccf93dd74c642744a0363e5f1758af1d5dc12099/Docs/Appendix-Rate-Control.md). Inspect pinned binary help, validate both passes and retain actual settings. Use a fresh directory per run. This example assumes a compatible random-access input and an installed CLI.

```bash
svtav2 -i input.y4m -b output.ivf --preset 5 --rc 1 --tbr 500 --pred-struct 2 --irefresh-type 2 --keyint 120 --passes 2 --stats stats.log
```

Repeat with one pass and no stats file. Check the latest stable build when benchmarking. Match input format, key spacing, random access, CPU resources and total time including both passes. Record differences in actual key placement, threads, alignment, color handling or latency. Report mismatched points separately. The [AVM public interface](https://aomedia.googlesource.com/avm/+/refs/heads/main/av2/av2_cx_iface.c#700) has a one-pass constraint in the code examined. Its analysis routines are useful design references and its decoder is an oracle. Only include a two-pass competitor when both passes are demonstrably supported. Use [Herglotz et al.](https://arxiv.org/abs/2304.12852) for interpolation sensitivity. Report losses and inconclusive comparisons alongside wins.
