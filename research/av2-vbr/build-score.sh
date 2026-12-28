#!/usr/bin/env bash
# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
set -euo pipefail
tool=$(cd "$(dirname "$0")" && pwd)
cd "$1"
test "$(git rev-parse HEAD)" = abf4940d3f0cd83f0cb5c6dafa4a346b5dce999a
git diff --exit-code HEAD -- crates
cargo build --release --locked -p splot-cli
deps=()
paths=()
while IFS= read -r -d '' dir; do
    deps+=("-Ldependency=$dir")
    for lib in "$dir"/libsplot_encode-*.rlib; do
        if test -f "$lib"; then paths+=("$lib"); fi
    done
done < <(find target/release -type d \( -name out -o -name deps \) -print0)
test "${#paths[@]}" = 1 || { echo "Use a clean target directory with a single release encoder" >&2; exit 1; }
args=()
if test "$(uname -m)" = x86_64; then args+=(-C target-cpu=x86-64-v3); fi
rustc --edition=2024 -C opt-level=3 -C panic=abort "${args[@]}" \
    --extern "splot_encode=${paths[0]}" "${deps[@]}" "$tool/frame_score.rs" -o "$2"
if [[ -n ${3:-} ]]; then
    recon=()
    while IFS= read -r -d '' lib; do recon+=("$lib"); done < <(find target/release -name 'libsplot_recon-*.rlib' -print0)
    test "${#recon[@]}" = 1 || { echo "Expected a single release recon library" >&2; exit 1; }
    rustc --edition=2024 -C opt-level=3 -C panic=abort "${args[@]}" \
        --extern "splot_recon=${recon[0]}" "${deps[@]}" "$tool/steps.rs" -o "$3"
fi
