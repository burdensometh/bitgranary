#!/usr/bin/env bash
set -euo pipefail
cd -- "$(dirname -- "$0")/.."

parent=${1:-/tmp}
mkdir -p -- "$parent"
root=$(mktemp -d "$parent/demo.XXXXXX")
bin=$PWD/target/debug/bitgranary
expr="score >= 8 AND (NOT (score > 18) OR city = 'west')"

step() {
    printf '+'
    printf ' %q' "$bin" "$root/db" "$@"
    printf '\n'
    "$bin" "$root/db" "$@"
}

if [[ ! -x "$bin" ]]; then
    cargo build --offline --locked --bin bitgranary
fi
step init 'score:int?' 'city:enum?=east,west'
step append fixtures/demo.tsv --index score
step verify
step explain "$expr"
step query "$expr"
step query "$expr" --mode scan
step cursor "$expr" 2
step delete 2,4,4
step rewrite 1
step query "$expr"
step cursor "$expr" 2 --from v1:1:4
step retain v1:1:4
step retentions
step layout
step sweep --keep 1
step release 1
step sweep --keep 1
step verify
