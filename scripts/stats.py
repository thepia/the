#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
"""Codebase KPIs for `the`: lines, types, tests, public surface, and domain counts.

Deterministic and dependency-free (stdlib only). Declaration counts are by line-anchored regex, not a
full Rust parse, so they are close-but-approximate (a `struct` inside a comment/string can be
miscounted); they are stable enough for tracking KPIs over time. Run via `just stats`."""

from __future__ import annotations

import re
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CRATES = ROOT / "crates"

# Line-anchored declaration patterns (optional `pub`/`pub(..)`, `async`, `unsafe`).
VIS = r"(?:pub(?:\([^)]*\))?\s+)?"
PATTERNS = {
    "structs": re.compile(rf"^\s*{VIS}struct\s+\w"),
    "enums": re.compile(rf"^\s*{VIS}enum\s+\w"),
    "traits": re.compile(rf"^\s*{VIS}trait\s+\w"),
    "fns": re.compile(rf"^\s*{VIS}(?:async\s+)?(?:unsafe\s+)?fn\s+\w"),
}
PUB = re.compile(r"^\s*pub(?:\([^)]*\))?\s+(?:struct|enum|trait|(?:async\s+)?(?:unsafe\s+)?fn)\s+\w")
TEST = re.compile(r"^\s*#\[(?:tokio::)?test\]")
IMPL = re.compile(r"^\s*impl\s+(\w+)\s+for\s+")  # domain: impl Op/Target/Subject for ...
TODO = re.compile(r"\b(TODO|FIXME|XXX)\b")


def rust_files():
    for p in sorted(CRATES.rglob("*.rs")):
        if "/target/" not in str(p):
            yield p


def crate_of(p: Path) -> str:
    rel = p.relative_to(CRATES).parts
    return rel[0] if rel else "?"


def is_test_path(p: Path) -> bool:
    return "tests" in p.relative_to(CRATES).parts


def main() -> int:
    per_crate: dict[str, dict] = {}
    totals = {k: 0 for k in ("files", "lines", "code", "comment", "blank", "tests", "pub", "todo")}
    totals.update({k: 0 for k in PATTERNS})
    impls: dict[str, int] = {}
    src_lines = test_lines = 0

    for p in rust_files():
        crate = crate_of(p)
        c = per_crate.setdefault(crate, {k: 0 for k in ("files", "lines", "tests")})
        c["files"] += 1
        totals["files"] += 1
        text = p.read_text(encoding="utf-8", errors="replace")
        for line in text.splitlines():
            s = line.strip()
            totals["lines"] += 1
            c["lines"] += 1
            if is_test_path(p):
                test_lines += 1
            else:
                src_lines += 1
            if not s:
                totals["blank"] += 1
            elif s.startswith("//"):
                totals["comment"] += 1
            else:
                totals["code"] += 1
            for name, pat in PATTERNS.items():
                if pat.match(line):
                    totals[name] += 1
            if PUB.match(line):
                totals["pub"] += 1
            if TEST.match(line):
                totals["tests"] += 1
                c["tests"] += 1
            m = IMPL.match(line)
            if m:
                impls[m.group(1)] = impls.get(m.group(1), 0) + 1
            if TODO.search(s):
                totals["todo"] += 1

    n_crates = sum(1 for d in CRATES.iterdir() if (d / "Cargo.toml").is_file())

    print(f"the — codebase stats\n")
    print(f"  crates          {n_crates}")
    print(f"  rust files      {totals['files']}")
    print(f"  lines (total)   {totals['lines']}   ({src_lines} src, {test_lines} tests)")
    print(f"    code          {totals['code']}")
    print(f"    comment       {totals['comment']}")
    print(f"    blank         {totals['blank']}")
    print()
    print(f"  structs         {totals['structs']}")
    print(f"  enums           {totals['enums']}")
    print(f"  traits          {totals['traits']}")
    print(f"  fns             {totals['fns']}")
    print(f"  public items    {totals['pub']}")
    print(f"  tests           {totals['tests']}")
    print(f"  TODO/FIXME      {totals['todo']}")
    print()
    # Domain KPIs: trait implementations that define the product's extension points.
    for trait, label in (("Op", "socket ops"), ("Target", "CLI commands"), ("Subject", "use subjects")):
        if trait in impls:
            print(f"  {label:<15} {impls[trait]}")
    print()
    print(f"  {'crate':<16} {'files':>6} {'lines':>7} {'tests':>6}")
    print(f"  {'-' * 16} {'-' * 6} {'-' * 7} {'-' * 6}")
    for crate in sorted(per_crate):
        c = per_crate[crate]
        print(f"  {crate:<16} {c['files']:>6} {c['lines']:>7} {c['tests']:>6}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
