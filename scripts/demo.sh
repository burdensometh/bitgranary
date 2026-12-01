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
step layout
step sweep --keep 1
step verify

# A detached rewrite builds its object now but publishes later. Foreground work commits in
# between, and publishing keeps those appends while never reviving rows deleted meanwhile.
step rewrite 1 --detach
step pending
step append fixtures/demo.tsv
step delete 1
step pending
pending_gen=$(step pending | sed -n 's/^generation=\([0-9]*\) segment=.*/\1/p' | head -1)
step publish-index "$pending_gen"
step pending
step layout
step verify
