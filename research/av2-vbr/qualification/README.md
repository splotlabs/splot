<!-- SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0 -->
<!-- SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com> -->

# Sealed input staging for #3222–#3225

Use the [frozen protocol](https://github.com/splotlabs/splot/issues/3209#issuecomment-8154941829).
The following commands check metadata and files. They do not download media, encode,
score, or make a release decision. A passing metadata check says nothing about either
native host. **If #3222 records a no-go, keep the masters sealed and skip qualification.**

## Safe rehearsal without any masters

Run in this directory with Python 3.11 or newer. The test suite requires only the
standard library and the stock checkout's four text catalogues. It creates temporary
4×2 test pictures locally. Use an absolute checkout path.

```sh
export SPLOT_BASE="$HOME/splot-base"
python3 -m unittest -v test_manifest
```

The operator can generate a blank template outside Git. Set `PRIVATE` to an empty
private directory. Leave the placeholders blank for a rehearsal. The validator
rejects this incomplete document.

```sh
python3 -c 'import json, manifest; print(json.dumps(manifest.template(), indent=2))' > "$PRIVATE/blank.json"
```

## Source review and freeze

The curator works from a source register, before scoring. Use independently sourced
SDR 4:2:0 raw masters. Exclude every title previously seen in development, tuning,
validation, CI or earlier qualifications. Treat crops, edits, other cuts and
transcodes as the same original, even if the labels and file digests differ. Include
all 46 files from the [first](https://github.com/splotlabs/splot/issues/3136#issuecomment-8132330222)
and [second](https://github.com/splotlabs/splot/issues/3136#issuecomment-8150003307)
protocols in that exclusion, including the six omitted by the shortened second run.

Fill the template's ten variable fields for each row. Keep the 41 fixed cells and
their prescribed metadata. The JSON root holds `schema` (integer 1) and `titles`.
Use UTF-8, no duplicate keys and at most 1 MiB. Keep sensitive source records,
permissions and media out of Git and public logs.

| Field | Required information |
|---|---|
| `title_id` | Stable human-readable original title identifier |
| `original_id` | Stable source register identifier, shared across every derivative of that original |
| `aliases` | All other known names or IDs as a list, empty if none |
| `provenance` | Unique original accession or stable reference without credentials or temporary query strings |
| `rights` | Recorded permission or licence reference covering local use on both hosts |
| `raw_master` | Set to `true` only after verifying the source and lineage |
| `source` | Unique relative Y4M path with forward slashes and a distinctive filename, e.g. `camera/a017.y4m` |
| `input_sha256` | Lowercase SHA-256 of the entire exact staged Y4M, including framing |
| `chroma` | Header spelling `420`, `420jpeg` or `420mpeg2` at 8 bits, `420p10` at 10 bits |
| `full_range` | Boolean consistent with the header and source register. Absent range tags default to limited |

The validator checks case, punctuation, common prefixes, resolution and derivative
labels, selected source families, file and plane digests. `history.json` pins the
46 #3136 files, 24 generated development patterns, ten research and CI inputs, and
the four stock catalogue hashes. The tool reads `ewouth-av2.toml`, `manifest.toml`
and `decoder-oracle.toml` under `tests/conformance`, plus `tests/fixtures/MANIFEST.toml`.
The original title register remains necessary. The validator cannot discover
undeclared edits or unrelated names for the same footage, infer transfer
characteristics from untagged pixels, establish rights or guarantee the coverage of
external catalogues. Review all such cases, including external AVM/dav2d inputs and
later experiments, before sealing. Resolve ambiguous identities before measurement.
If the register changes, update and review the exclusions before the next freeze.

| Suite | Count | Frames at 30000/1001 or 60000/1001 | Coverage |
|---|---:|---|---|
| main | 30 | 900 or 1,799 | Five classes × three sizes × two bit depths |
| short | 10 | 60 or 120 | Separate 720p challenge, both depths per class |
| long | 1 | 8,992 at 30000/1001 | Separate 300 s 1080p 10-bit camera title |

Classes are `camera` for camera/pan, `grain` for dark/noisy/grain, `animation`
for animation/fade/cut, `screen` for screen/text/scroll and `mixed` for camera/UI.
At 8 bits use 30000/1001 for 1280×720 and 3840×2160, and 60000/1001 for
1920×1080. Reverse the cadence at 10 bits. The four targets are 500, 1000, 2000
and 4000 kb/s at 720p. Multiply by 2 at 1080p or 8 at 2160p, and again by 2
above 50 fps. Each host needs 50,377 frames, or **424,884,441,600 plane bytes
(395.704 GiB)** plus Y4M framing, work files and result storage.

Run the metadata check on the completed document. It reads no Y4M files.
Record its exact `manifest_sha256` and `history_sha256` in the #3222 freeze
receipt alongside the source revisions, settings, coefficients and criteria.

```sh
python3 manifest.py "$PRIVATE/sealed.json" --repo "$SPLOT_BASE"
```

## Native staging after a positive #3222 decision

Use two separate clean source checkouts and the identical sealed manifest on each
physical host. Set `SPLOT_CANDIDATE`, `AVM_SOURCE`, `AVMDEC`, `MEDIA_ROOT`
and `PRIVATE` to absolute local paths. Take `CANDIDATE_SHA` and `SEALED_SHA256`
from the reviewed #3222 receipt, independently of local files. Run the following
in Bash from this directory. Use the repository toolchain and default SIMD flags.

```bash
set -euo pipefail
test "$(git -C "$SPLOT_BASE" rev-parse HEAD)" = abf4940d3f0cd83f0cb5c6dafa4a346b5dce999a
test "$(git -C "$SPLOT_CANDIDATE" rev-parse HEAD)" = "$CANDIDATE_SHA"
test "$(git -C "$AVM_SOURCE" rev-parse HEAD)" = 01803db6afa5a0616702a3814fc5934ab9e99adf
test -z "$(git -C "$AVM_SOURCE" status --porcelain --untracked-files=no)"
test -z "${RUSTFLAGS:-}${CARGO_ENCODED_RUSTFLAGS:-}${CARGO_TARGET_DIR:-}"
rustc +1.100.1 -Vv
for src in "$SPLOT_BASE" "$SPLOT_CANDIDATE"
do
  test -z "$(git -C "$src" status --porcelain)"
  (cd "$src" && cargo +1.100.1 build --release --locked -p splot-cli)
done
python3 - "$SPLOT_BASE/target/release/splot" "$SPLOT_CANDIDATE/target/release/splot" "$AVMDEC" <<'PY'
import hashlib, sys
for path in sys.argv[1:]:
    with open(path, "rb") as f:
        print(hashlib.file_digest(f, "sha256").hexdigest(), path)
PY
python3 manifest.py "$PRIVATE/sealed.json" --repo "$SPLOT_BASE" \
  --expect "$SEALED_SHA256" --verify-media "$MEDIA_ROOT" > "$PRIVATE/staging.json"
cat "$PRIVATE/staging.json"
```

Require exit 0, the frozen hashes and `verified_y4m` equal to 41. Metadata-only
output reports 0. A missing file, symlink, detected alias collision, incomplete
grid, malformed Y4M, repeated plane digest, bad hash or extra frame fails the run.
Media verification reads one file at a time in bounded blocks. Use a read-only
staging tree. Each file must contain exactly the named frames, with matching
geometry, cadence, bit depth, chroma and range. The verifier accepts 8-bit
default 420 for an omitted C tag and progressive or unspecified interlacing.
I/O for this preflight is outside the encoder and all timing regions. It does
not add an input traversal to the encoder.

### Apple M2 Max · #3223

```bash
test "$(uname -m)" = arm64
test "$(sysctl -n machdep.cpu.brand_string)" = "Apple M2 Max"
test "$(sysctl -in sysctl.proc_translated 2>/dev/null || true)" != 1
sw_vers
sysctl hw.ncpu hw.perflevel0.physicalcpu hw.perflevel1.physicalcpu
pmset -g batt
pmset -g therm
```

Record scheduler policy, actual core use, AC power, thermal state, native process
architecture and runtime SIMD. Do not equate macOS thread counts with physical
affinity. Keep FFmpeg and diagnostic VMAF on the owner's Mac only.

### Intel Core i7-12700H · #3224

For native Linux, record the hardware and topology before selecting CPUs.

```bash
test "$(uname -m)" = x86_64
grep -m1 '^model name' /proc/cpuinfo | grep -F i7-12700H
uname -a
lscpu
lscpu -e=CPU,CORE,SOCKET,ONLINE,MAXMHZ
grep -m1 '^microcode' /proc/cpuinfo
for f in /sys/bus/event_source/devices/cpu_{core,atom}/cpus \
         /sys/devices/system/cpu/cpu*/topology/thread_siblings_list \
         /sys/devices/system/cpu/cpu*/cpufreq/scaling_governor \
         /sys/devices/system/cpu/intel_pstate/no_turbo
do
  if test -r "$f"; then printf '%s %s\n' "$f" "$(cat "$f")"; fi
done
```

Verify native execution independently. Record AC, power limits, turbo, temperature,
microcode, effective SIMD and SMT. Use one fixed P-core for 1T and four distinct
P-cores for 4T, with identical placement on both sides. Log any migration. Record
a separate whole-CPU diagnostic. A VM or another Intel SKU cannot qualify.

### Before reporting either host

- Check tile, overspend, conformance, AVM raw hashes and thread determinism on
  development inputs first. Record build and competitor capabilities.
- Use one warmup, A/A noise control, then at least three balanced alternating
  A/B pairs at 1T and 4T. Re-run noisy trials (A/A over 3% or throttling) in
  up to two additional batches. Keep all logs. Do not tune on sealed data.
- Run the frozen stock one-pass and two-pass controls, candidate and supported
  competitors. Report wall and process-tree CPU, both passes, peak RSS, first
  output, p99, drain, decode cost, keys and payload. Decode, score and trace
  outside timing. Match both CPU and wall within 5% without extrapolation.
- Keep the three suites separate. Apply the frozen quality, rate, temporal and
  resource gates on each host. Recompute from raw data. Missing evidence,
  unsupported categories and inconclusive results cannot establish leadership.
  A new round of tuning requires fresh titles.
