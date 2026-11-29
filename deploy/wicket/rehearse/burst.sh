#!/bin/bash
# Burst test of mf's HTTPS (mf-re8, wicket wk-zueus): burst.sh <mf binary> <n at once> <rounds>
# Against $MF_URL with $MF_TOKEN or $MF_TOKEN_FILE (and $MF_CA_FILE), n `mf whoami` at once,
# `rounds` times. Prints how many failed and the commonest errors. Read-only on the forge.
set -u
M=${1:?usage: burst.sh <mf binary> <n> <rounds>} n=${2:-24} rounds=${3:-5}
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT
for r in $(seq "$rounds"); do
  pids=()
  for i in $(seq "$n"); do
    ( timeout 60 "$M" whoami >/dev/null 2>>"$out/err" || echo x >> "$out/bad" ) & pids+=($!)
  done
  wait "${pids[@]}"
done
echo "$((n * rounds)) calls, $n at once: $(cat "$out/bad" 2>/dev/null | wc -l) failed"
cut -c1-160 "$out/err" 2>/dev/null | sort | uniq -c | sort -rn | head -3
