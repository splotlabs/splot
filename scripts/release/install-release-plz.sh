#!/usr/bin/env bash
# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

set -euo pipefail

version=0.4.3
digest=f4b0cc404cd9a58cd1b33f49e439bba65186773f63e323ea47f3ea57e557a3d3
asset=release-plz-x86_64-unknown-linux-gnu.tar.gz
archive=$(mktemp)
trap 'rm -f "$archive"' EXIT
curl --fail --silent --show-error --location \
  "https://github.com/release-plz/release-plz/releases/download/release-plz-v${version}/${asset}" \
  -o "$archive"
printf '%s  %s\n' "$digest" "$archive" | sha256sum --check
mkdir -p "$1"
tar -xzf "$archive" --directory "$1" release-plz
"$1/release-plz" --version
