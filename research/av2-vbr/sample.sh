#!/usr/bin/env bash
# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>
set -euo pipefail
export LC_ALL=C
binary=$(command -v "${1:?unstripped Splot CLI}")
source=${2:?reproduction camera folder}
clip=${3:?title}
preset=${4:?preset}
root=${5:?new output directory}
case "$preset" in
    5) size=4 ;;
    8) size=2 ;;
    10) size=1 ;;
    *) exit 2 ;;
esac
mkdir "$root"
gprofng collect app -p hi -o "$root/samples.er" "$binary" encode "$source/$clip.y4m" \
    --threads 1 --progress off --stats --content auto --preset "$preset" --qp 128 \
    --resize-denominator 16 --preset-set "mini_gop_size=$size" -o "$root/probe.ivf" >"$root/collector.stdout"
sed '1{/^Creating experiment directory /d;}' "$root/collector.stdout" >"$root/probe.csv"
cmp "$root/probe.ivf" "$source/$clip-auto-p$preset-proxy.ivf"
cmp "$root/probe.csv" "$source/$clip-auto-p$preset-proxy.csv"
sha256sum "$binary" "$source/$clip.y4m" "$root/probe.ivf" "$root/probe.csv" > "$root/digests"
gprofng display text -functions "$root/samples.er" >"$root/functions.txt"
gprofng display text -calltree "$root/samples.er" >"$root/tree.txt"
head -n 25 "$root/functions.txt" |cut -c1-120
