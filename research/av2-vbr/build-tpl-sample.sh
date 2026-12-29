#!/usr/bin/env bash
# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

set -euo pipefail

src=$(cd "$(dirname "$0")" && pwd)
dst=$PWD/tpl-sample
cd "$1"
test "$(git rev-parse HEAD)" = 28cb738f9d0a449561a40e4ec39c454f29f9c06e
git diff --exit-code HEAD -- crates
cargo build --locked --profile ci-release -p splot-cli
where=${CARGO_TARGET_DIR:-target}/ci-release
test -x "$where/splot"
deps=()
libs=()
while IFS= read -r -d '' dir; do
    deps+=("-Ldependency=$dir")
    for lib in "$dir"/libsplot_encode-*.rlib; do
        if test -f "$lib"; then libs+=("$lib"); fi
    done
done < <(find "$where" -type d \( -name out -o -name deps \) -print0)
test "${#libs[@]}" = 1 || { echo "Use a clean encoder target" >&2; exit 1; }
rustc --edition=2024 -D warnings -C opt-level=2 -C panic=abort -C target-cpu=x86-64-v3 \
    --extern "splot_encode=${libs[0]}" "${deps[@]}" "$src/tpl_sample.rs" -o "$dst"
sha256sum "$dst"
