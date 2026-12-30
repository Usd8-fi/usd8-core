#!/usr/bin/env python3
"""Audit every independent lock graph with only operator-approved exceptions.

cargo-audit 0.22.2 has no --config option. Its current-directory audit.toml
replaces (rather than merges with) CARGO_HOME/audit.toml. Run in a private
controlled directory so ambient configuration cannot silently suppress findings.

RUSTSEC-2026-0387 (crypto-bigint < 0.7.6) is ignored only because alloy-primitives
keeps k256 0.13 as an inactive optional dependency in every lockfile. The
build-path gate below fails if any graph actually builds a vulnerable version.
RUSTSEC-2026-0543 (chrono, unmaintained) is ignored on the same terms: serde_with
lists it as an inactive optional dependency, and the gate fails if it is ever built.
"""
import pathlib
import re
import shlex
import subprocess
import tempfile

ROOT = pathlib.Path(__file__).resolve().parents[2]
GRAPHS = (".", "job-api", "score-api", "score-core")
# (package, first patched version) for advisories ignored as lockfile-only.
# None means that no version is patched, so building any version fails.
LOCKFILE_ONLY = (("crypto-bigint", (0, 7, 6)), ("chrono", None))


def version_tuple(text):
    return tuple(int(part) for part in re.match(r"(\d+)\.(\d+)\.(\d+)", text).groups())


def built_vulnerable(graph_dir, cwd):
    """Return vulnerable lockfile-only packages reachable in the resolved build graph."""
    command = [
        "cargo", "+1.94.1", "tree", "--locked", "--all-features", "--target", "all",
        "-e", "normal,build,dev", "--prefix", "none", "--format", "{p}",
        "--manifest-path", str(graph_dir / "Cargo.toml"),
    ]
    result = subprocess.run(command, cwd=cwd, capture_output=True, text=True)
    if result.returncode:
        print(result.stderr, flush=True)
        return None
    found = set()
    for line in result.stdout.splitlines():
        parts = line.split()
        if len(parts) < 2 or not parts[1].startswith("v"):
            continue
        for package, patched in LOCKFILE_ONLY:
            if parts[0] == package and (
                patched is None or version_tuple(parts[1][1:]) < patched
            ):
                found.add(f"{package} {parts[1]}")
    return sorted(found)


def main():
    status = 0
    with tempfile.TemporaryDirectory(prefix="usd8-audit-") as directory:
        cwd = pathlib.Path(directory)
        (cwd / ".cargo").mkdir()
        (cwd / ".cargo/audit.toml").write_text("[advisories]\nignore = []\n")
        for graph in GRAPHS:
            lockfile = (ROOT / graph / "Cargo.lock").resolve()
            if not lockfile.is_file():
                print(f"Missing lockfile: {lockfile}", flush=True)
                status = 2
                continue
            command = [
                "cargo", "+1.94.1", "audit", "--deny", "warnings",
                "--ignore", "RUSTSEC-2021-0127",
                "--ignore", "RUSTSEC-2024-0388", "--ignore", "RUSTSEC-2024-0436",
                "--ignore", "RUSTSEC-2026-0387", "--ignore", "RUSTSEC-2026-0543",
                "--file", str(lockfile),
            ]
            print(f"\n[{graph}] {shlex.join(command)}", flush=True)
            result = subprocess.run(command, cwd=cwd)
            code = result.returncode if result.returncode >= 0 else 2
            status = max(status, code)
            print(f"[{graph}] audit exit={code}", flush=True)
            built = built_vulnerable(lockfile.parent, cwd)
            if built is None:
                print(f"[{graph}] build-path gate unavailable", flush=True)
                status = max(status, 2)
            elif built:
                print(f"[{graph}] build-path gate FAILED: builds {', '.join(built)}", flush=True)
                status = max(status, 1)
            else:
                print(f"[{graph}] build-path gate passed", flush=True)
    return status


if __name__ == "__main__":
    raise SystemExit(main())
