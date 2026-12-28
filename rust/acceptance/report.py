"""Reads the events of the Go tests and says which tests reached the Rust server, and which of them failed."""

import json
import re
import sys
from collections import defaultdict
from pathlib import Path

out = Path(sys.argv[-1])
text, result, requests = defaultdict(list), {}, defaultdict(int)
rest = []
for line in (out / "events.json").read_text().splitlines():
    try:
        event = json.loads(line)
    except ValueError:
        rest.append(line)
        continue
    test = event.get("Test", "").split("/")[0]
    if event["Action"] in ("output", "build-output"):
        if event.get("Output", "").startswith("RUSTBIN "):
            requests[test] += 1
        (text[test] if test else rest).append(event.get("Output", ""))
    elif test and "/" not in event["Test"] and event["Action"] in ("pass", "fail", "skip"):
        result[test] = event["Action"]
if "--ended" in sys.argv:
    print("\n".join(result))
    sys.exit()
unfinished = [t for t in text if t and t not in result]
reached = [t for t in result if requests[t]]
failed = sorted(t for t in result if result[t] == "fail")
with (out / "tests.txt").open("w") as f:
    for test in sorted(result):
        f.write(f"{result[test]} {requests[test]} {test}\n")
for test in failed + unfinished:
    lines = [line for line in "".join(text[test]).splitlines() if not re.match(r"RUSTBIN |=== |--- PASS", line)]
    print(f"=== {test} ({requests[test]} requests)")
    print("\n".join(line[:400] for line in lines[-25:]))
if not result:
    print("".join(rest)[-4000:])
print(f"{len(result)} tests, {len(reached)} reached the Rust server; {len(failed)} failed, {len(unfinished)} did not end")
sys.exit(bool(failed or unfinished or not result))
