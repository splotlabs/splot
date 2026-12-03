#!/usr/bin/env bash
# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

set -euo pipefail

directory=$1
archive=$(mktemp)
trap 'rm -f "$archive"' EXIT
mkdir -p "$directory"

install_binary() {
  local binary=$1 asset_url=$2 digest=$3
  curl --fail --silent --show-error --location "$asset_url" -o "$archive"
  printf '%s  %s\n' "$digest" "$archive" | sha256sum --check
  tar -xzf "$archive" --directory "$directory" "$binary"
  "$directory/$binary" --version
}

install_binary release-plz \
  https://github.com/release-plz/release-plz/releases/download/release-plz-v0.4.3/release-plz-x86_64-unknown-linux-gnu.tar.gz \
  f4b0cc404cd9a58cd1b33f49e439bba65186773f63e323ea47f3ea57e557a3d3

if [[ ${2:-} == --with-semver-checks ]]; then
  install_binary cargo-semver-checks \
    https://github.com/obi1kenobi/cargo-semver-checks/releases/download/v0.52.0/cargo-semver-checks-x86_64-unknown-linux-musl.tar.gz \
    4fc67b86b97db25d0bb8b0b0b90210cdf59289c19af5b2ab75e1f6b6c2afc771
fi
