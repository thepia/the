#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
"""Feature-gated test-coverage gate (SPEC-0009 IMPL1; the kept-spike lesson, 2026-12-05).

A test module behind a cargo feature does NOT run under a default `cargo test --workspace`: the
feature is off, so the module is not compiled, so its tests silently never run. tractor's `runtime`
layer (the router actor + capability-actor contract) is exactly this shape, and its tests would have
had ZERO gate coverage until a `test-<feature>` step was wired in. This check makes that wiring
mandatory instead of a thing someone has to remember.

Deterministically: for each crate, find feature-gated module declarations in `lib.rs`
(`#[cfg(feature = "F")]` on a `mod M;`). If that module's source carries tests, the feature F MUST be
exercised by a `cargo test ... --features F` line in `justfile` or the CI workflow; otherwise the tests
are dead weight and this fails.

Honest scope: it matches `--features F` on any `cargo test` line (not which crate), so it proves a
feature's tests run SOMEWHERE in the gate, not that the `-p` target is perfect. That is the failure
mode that bit us (no run at all). Written in Python-via-uv, not awk, because BSD awk lacks gawk's
3-arg match() and silently bails on macOS -> false green (python-uv-shebang rule).

    ./scripts/check-feature-test-coverage.py        (or: uv run scripts/check-feature-test-coverage.py)
"""

import re
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
JUSTFILE = ROOT / "justfile"
CI = ROOT / ".github" / "workflows" / "ci.yml"

CFG_FEATURE = re.compile(r'#\[cfg\(feature\s*=\s*"([^"]+)"\)\]')
MOD_DECL = re.compile(r"^\s*(?:pub\s+)?mod\s+([A-Za-z0-9_]+)\s*;")
INLINE_MOD = re.compile(r"^\s*(?:pub\s+)?mod\s+([A-Za-z0-9_]+)\s*\{")
# A line that keeps a pending feature attribute attached to the mod below it: another attribute, a
# doc/line comment, or a blank line. Anything else clears the pending feature.
SKIP = re.compile(r"^\s*(?:#\[|//|$)")
TEST_MARKER = re.compile(r"#\[(?:cfg\(test\)|test\]|tokio::test)")
# `cargo test ... --features <names>` (space- or =-separated, comma lists allowed).
FEATURES_RUN = re.compile(r"cargo test[^\n#]*?--features[=\s]+([A-Za-z0-9_,\-]+)")


def covered_features() -> set[str]:
    """Every feature named in a `cargo test --features` run wired into the gate or CI."""
    covered: set[str] = set()
    for f in (JUSTFILE, CI):
        if not f.exists():
            continue
        for m in FEATURES_RUN.finditer(f.read_text(encoding="utf-8")):
            covered.update(m.group(1).split(","))
    return covered


def feature_gated_mods(lib: Path):
    """Yield (feature, module) for each `#[cfg(feature="F")]` sitting on a `(pub) mod M;` decl."""
    pending: str | None = None
    for line in lib.read_text(encoding="utf-8").splitlines():
        m = CFG_FEATURE.search(line)
        if m:
            pending = m.group(1)
            continue
        if pending is not None:
            mod = MOD_DECL.match(line)
            if mod:
                yield pending, mod.group(1)
                pending = None
                continue
            if not SKIP.match(line):
                pending = None


def module_source(src: Path, module: str) -> Path | None:
    for cand in (src / f"{module}.rs", src / module / "mod.rs"):
        if cand.is_file():
            return cand
    return None


def on_by_default(crate_dir: Path) -> set[str]:
    """Features that are ON in a plain build of this crate (so their gated tests DO run under a
    default `cargo test --workspace`): the `default` list plus its transitive feature closure."""
    cargo = crate_dir / "Cargo.toml"
    if not cargo.is_file():
        return set()
    features = tomllib.loads(cargo.read_text(encoding="utf-8")).get("features", {})
    on: set[str] = set()
    stack = list(features.get("default", []))
    while stack:
        f = stack.pop()
        if f in on or f not in features:  # skip dep:/crate-name entries and already-seen
            continue
        on.add(f)
        stack.extend(features[f])
    return on


def inline_test_features(source: Path):
    """Yield (feature, module) for each inline `mod M {` whose `#[cfg(...)]` names both a feature and
    `test`, e.g. `#[cfg(all(test, unix, feature = "F"))]`."""
    pending: str | None = None
    for line in source.read_text(encoding="utf-8").splitlines():
        attr = line.strip()
        if attr.startswith("#[cfg("):
            m = re.search(r'feature\s*=\s*"([^"]+)"', attr)
            if m and re.search(r"\btest\b", attr) and "not(" not in attr:
                pending = m.group(1)
                continue
        if pending is not None:
            mod = INLINE_MOD.match(line)
            if mod:
                yield pending, mod.group(1)
                pending = None
            elif not SKIP.match(line):
                pending = None


def main() -> int:
    covered = covered_features()
    problems: list[str] = []

    for lib in sorted(ROOT.glob("crates/*/src/lib.rs")):
        crate_dir = lib.parent.parent
        src = lib.parent
        default_on = on_by_default(crate_dir)
        for feat, module in feature_gated_mods(lib):
            # A default-on feature is compiled in a plain build, so its tests already run under
            # `cargo test --workspace`; only non-default features can silently skip their tests.
            if feat in default_on:
                continue
            mod_src = module_source(src, module)
            if mod_src is None:
                continue
            if not TEST_MARKER.search(mod_src.read_text(encoding="utf-8")):
                continue
            if feat not in covered:
                rel = crate_dir.relative_to(ROOT)
                problems.append(
                    f'{rel} has tests behind `#[cfg(feature = "{feat}")]` (mod {module}), '
                    f"but no `cargo test ... --features {feat}` runs in justfile or CI.\n"
                    f"    -> add a `test-{feat}` recipe + CI step, or those tests silently never run."
                )

    for source in sorted(ROOT.glob("crates/*/src/**/*.rs")):
        crate_dir = ROOT / "crates" / source.relative_to(ROOT / "crates").parts[0]
        for feat, module in inline_test_features(source):
            if feat not in covered and feat not in on_by_default(crate_dir):
                problems.append(
                    f'{source.relative_to(ROOT)} has tests behind feature "{feat}" (inline mod '
                    f"{module}), but no `cargo test ... --features {feat}` runs in justfile or CI."
                )

    if problems:
        print(
            f"feature-test-coverage: {len(problems)} uncovered feature-gated test module(s)",
            file=sys.stderr,
        )
        for p in problems:
            print(f"  - {p}", file=sys.stderr)
        return 1

    print("feature-test-coverage OK (every feature-gated test module has a --features run in the gate)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
