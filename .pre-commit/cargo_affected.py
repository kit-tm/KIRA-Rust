#!/usr/bin/env python3
"""Runs a cargo command on the workspace crates affected by the given files.

Used by the Rust hooks of `.pre-commit-config.yaml`, which pass the changed files:

    cargo_affected.py [--dry-run] -- <cargo args with {packages} and {features}> -- <files>

Affected crates are those containing a changed file, plus all workspace crates depending
on them (through normal, dev or build dependencies). A change of a file outside the crates
that influences all of them (e.g. `Cargo.lock`) affects the whole workspace.

`{packages}` is replaced by `-p <crate>` for each affected crate; `{features}` by all
features of the affected crates, like `--all-features`; Except the ones in `OPT_IN_FEATURES`:
Building them needs more than the stable toolchain (the eBPF program of the SRv6 forwarding
needs nightly and bpf-linker). They are only enabled if a file of one of their crates
(`OPT_IN_TRIGGERS`) changed, or if `KIRA_CHECK_SRV6=1` (`KIRA_CHECK_SRV6=0` never enables them).

Exits successfully without running cargo if no crate is affected.
"""

import json
import os
import subprocess
import sys
from pathlib import Path

# Features needing a nightly toolchain and bpf-linker (eBPF program of the SRv6 forwarding).
OPT_IN_FEATURES = {"srv6"}
# Crates whose changes enable the opt-in features.
OPT_IN_TRIGGERS = {"kira-forwarding", "kira-forwarding-ebpf", "kira-forwarding-common"}
OPT_IN_ENV = "KIRA_CHECK_SRV6"
# Files outside the crates that affect every crate of the workspace.
GLOBAL_FILES = {
    "Cargo.toml",
    "Cargo.lock",
    ".cargo/config.toml",
    "rust-toolchain",
    "rust-toolchain.toml",
    "clippy.toml",
    ".clippy.toml",
}


def workspace() -> tuple[Path, dict[str, dict]]:
    """The workspace root and its member packages by name."""

    out = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"],
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    metadata = json.loads(out)

    members = set(metadata["workspace_members"])
    packages = {p["name"]: p for p in metadata["packages"] if p["id"] in members}
    return Path(metadata["workspace_root"]), packages


def touched_packages(
    root: Path, packages: dict[str, dict], files: list[str]
) -> tuple[set[str], bool]:
    """The packages containing `files`, and whether a global file changed."""

    dirs = {name: Path(p["manifest_path"]).parent for name, p in packages.items()}
    touched: set[str] = set()
    everything = False

    for file in files:
        path = (Path.cwd() / file).resolve()
        try:
            relative = path.relative_to(root).as_posix()
        except ValueError:
            continue
        if relative in GLOBAL_FILES:
            everything = True
            continue

        # the innermost crate containing the file
        owners = [name for name, d in dirs.items() if path.is_relative_to(d)]
        if owners:
            touched.add(max(owners, key=lambda name: len(dirs[name].parts)))
    return touched, everything


def dependents(packages: dict[str, dict], seeds: set[str]) -> set[str]:
    """`seeds` and all workspace packages depending on them, transitively."""

    reverse: dict[str, set[str]] = {name: set() for name in packages}
    for name, package in packages.items():
        for dependency in package["dependencies"]:
            if dependency["name"] in reverse:
                reverse[dependency["name"]].add(name)
    affected = set(seeds)
    stack = list(seeds)
    while stack:
        for dependent in reverse[stack.pop()]:
            if dependent not in affected:
                affected.add(dependent)
                stack.append(dependent)
    return affected


def features(package: dict, opt_in: bool) -> list[str]:
    """All features of `package`, without those enabling an opt-in feature."""

    table: dict[str, list[str]] = package["features"]

    def excluded(feature: str, seen: set[str]) -> bool:
        if feature in OPT_IN_FEATURES:
            return True

        seen.add(feature)
        for value in table.get(feature, []):
            # `crate/feature` or `crate?/feature` of a dependency
            if value.split("/")[-1] in OPT_IN_FEATURES:
                return True
            if value in table and value not in seen and excluded(value, seen):
                return True
        return False

    def implicit(feature: str) -> bool:
        # an optional dependency on its own, enabled by the features using it
        # alone it would be unused (e.g. `aya-build` without `srv6`)
        return table[feature] == [f"dep:{feature}"]

    return sorted(
        f for f in table if not implicit(f) and (opt_in or not excluded(f, set()))
    )


def main() -> int:
    args = sys.argv[1:]
    dry_run = "--dry-run" in args[: args.index("--")] if "--" in args else False
    try:
        start = args.index("--")
        end = args.index("--", start + 1)
    except ValueError:
        print(__doc__, file=sys.stderr)
        return 2
    command, files = args[start + 1 : end], args[end + 1 :]
    # `--` within the cargo command (e.g. before clippy's lints) is written as `---`
    command = ["--" if arg == "---" else arg for arg in command]

    root, packages = workspace()
    touched, everything = touched_packages(root, packages, files)
    affected = set(packages) if everything else dependents(packages, touched)
    if not affected:
        print("No Rust crate affected")
        return 0

    env = os.environ.get(OPT_IN_ENV)
    opt_in = env == "1" if env in ("0", "1") else bool(touched & OPT_IN_TRIGGERS)

    expanded: list[str] = []
    for arg in command:
        if arg == "{packages}":
            for name in sorted(affected):
                expanded += ["-p", name]
        elif arg == "{features}":
            selected = [
                f"{name}/{feature}"
                for name in sorted(affected)
                for feature in features(packages[name], opt_in)
            ]
            if selected:
                expanded += ["--features", ",".join(selected)]
        else:
            expanded.append(arg)

    print(
        f"Affected crates: {', '.join(sorted(affected))}"
        + ("" if opt_in else f" (without {', '.join(sorted(OPT_IN_FEATURES))})"),
        flush=True,
    )
    if dry_run:
        print(" ".join(["cargo", *expanded]))
        return 0
    return subprocess.run(["cargo", *expanded], check=False, cwd=root).returncode


if __name__ == "__main__":
    sys.exit(main())
