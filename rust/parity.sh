#!/bin/bash
# parity.sh <group|all> <seed> <count> [name]: runs random calls on the Go packages and on the port, and shows the
# first difference of each function. The groups are parts, store, translate and contract. With a name, only the functions that
# start with it.
set -e -o pipefail
cd "$(dirname "$0")/.."
group=${1:?group} seed=${2:?seed} count=${3:?count} name=${4:-}
if [ "$group" = all ]; then tags=parity features=(); else tags=parity_$group features=(--no-default-features --features "$group"); fi
target=${CARGO_TARGET_DIR:-rust/target}; mkdir -p "$target"; target=$(cd "$target" && pwd)
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT
go build -tags "$tags" -o "$work/go" ./cmd/parity
(cd rust && cargo build -q -p intact-parity "${features[@]}" && cp "$target/debug/intact-parity" "$work/rust")
"$work/go" gen "$seed" "$count" > "$work/all"
if [ -n "$name" ]; then grep -F "\"f\":\"$name" "$work/all" > "$work/in"; else mv "$work/all" "$work/in"; fi
"$work/go" run < "$work/in" > "$work/want"
"$work/rust" < "$work/in" > "$work/got"
python3 - "$work" <<'P'
import json, re, sys
w = sys.argv[1]
# Go writes a byte that is not UTF-8 as the escape \\ufffd, the port as the character.
lines = [open(f"{w}/{n}", encoding="utf8").read().replace("\\ufffd", "\ufffd").split("\n")[:-1] for n in ("in", "want", "got")]
assert len(lines[0]) == len(lines[1]) == len(lines[2]) and lines[0], [len(l) for l in lines]
# Go cuts a long text inside a character and writes U+FFFD at its end; the port cuts before that character.
cut = re.compile("\ufffd+(?=\\\\*\")")
lines[1] = [cut.sub("", a) if a != b and cut.sub("", a) == b else a for a, b in zip(*lines[1:])]
bad = [(i, a, b) for i, a, b in zip(*lines) if a != b]
shown = set()
for i, a, b in bad:
    f = json.loads(i)["f"]
    if f in shown: continue
    shown.add(f)
    at = next((k for k, (x, y) in enumerate(zip(a, b)) if x != y), min(len(a), len(b)))
    print("call:", i[:1500]); print("  go:  …" + a[max(0, at - 80):at + 300]); print("  rust:…" + b[max(0, at - 80):at + 300])
counts = {}
for i, a, b in zip(*lines):
    f = json.loads(i)["f"]; c = counts.setdefault(f, [0, 0, set()]); c[0] += 1; c[1] += a != b; c[2].add(a)
for f, (n, d, s) in sorted(counts.items()): print(f"{f}: {n} calls, {len(s)} different results, {d} differ from Go")
sys.exit(bool(bad))
P
