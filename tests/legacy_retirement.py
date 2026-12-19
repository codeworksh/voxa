"""Verify retired Swift bridge files, build requirements and FFI calls are absent."""

from __future__ import annotations

import argparse
from pathlib import Path
import subprocess
import sys


REPO_ROOT = Path(__file__).resolve().parents[1]

RETIRED_FILES = (
    "src/Cleanup.swift",
    "tests/CleanupTests.swift",
    "tests/tear/Validators.swift",
    "tests/tear/validators.ts",
    "tests/tear/polish.tear.ts",
    "tests/tear/rewrite.tear.ts",
)

FORBIDDEN_BUILD_TOKENS = (
    "Cleanup.swift",
    "swiftc",
    "libcleanup",
    "FoundationModels",
    "/usr/lib/swift",
)

FORBIDDEN_BRIDGE_SYMBOLS = (
    "polish_text",
    "instruct_text",
    "cleanup_available",
)

CHECKED_SOURCES = (
    "src/main.rs",
    "src/intelligence.h",
    "src/output.h",
    "src/preferences.h",
    "src/dashboard.h",
    "src/output_ui.h",
)


def check_source_tree(root: Path) -> None:
    swift_files = [
        str(p.relative_to(root))
        for p in root.rglob("*.swift")
        if ".git" not in p.parts and "target" not in p.parts
    ]
    assert not swift_files, f"unexpected Swift source files remain: {swift_files}"

    for rel in RETIRED_FILES:
        assert not (root / rel).exists(), f"retired file still present: {rel}"

    build_rs = (root / "build.rs").read_text(encoding="utf-8")
    for token in FORBIDDEN_BUILD_TOKENS:
        assert token not in build_rs, f"retired token {token!r} still in build.rs"

    for rel in CHECKED_SOURCES:
        text = (root / rel).read_text(encoding="utf-8")
        for sym in FORBIDDEN_BRIDGE_SYMBOLS:
            assert sym not in text, f"retired FFI symbol {sym!r} still in {rel}"


def check_binary_linkage(binary: Path) -> None:
    assert binary.is_file(), f"missing binary: {binary}"
    if sys.platform != "darwin":
        return
    proc = subprocess.run(
        ["xcrun", "otool", "-L", str(binary)],
        capture_output=True,
        text=True,
        timeout=10,
        check=True,
    )
    for line in proc.stdout.splitlines()[1:]:
        dep = line.strip().split(" (", 1)[0]
        assert "FoundationModels" not in dep, f"binary still links FoundationModels: {dep}"
        assert "libswift" not in dep, f"binary still links Swift runtime: {dep}"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Verify retired Swift bridge removal.")
    parser.add_argument("--binary", type=Path, default=None, help="Optional built desktop binary to inspect.")
    args = parser.parse_args(argv)

    check_source_tree(REPO_ROOT)
    if args.binary is not None:
        check_binary_linkage(args.binary)
        print(f"legacy_retirement: ok (source + binary {args.binary.name})")
    else:
        print("legacy_retirement: ok (source)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
