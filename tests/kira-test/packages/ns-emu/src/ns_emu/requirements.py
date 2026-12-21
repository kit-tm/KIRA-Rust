"""Checks for the programs and kernel support of the host.

Each check returns one message per missing piece, empty if nothing is missing, so the
callers collect them and report them together before they start an emulation.
"""

import re
import shutil
import subprocess
from pathlib import Path

# `ip -j route get` prints the destination of encapsulations only from 6.9.0 on, see
# https://git.kernel.org/pub/scm/network/iproute2/iproute2.git/commit/?id=0f32ef97babcbe77140a69218917937e6a50fb6c
MIN_IPROUTE2 = (6, 9, 0)


def program(name: str, package: str, purpose: str) -> list[str]:
    if shutil.which(name) is not None:
        return []
    return [f"{name} (package {package}) not found in PATH: needed for {purpose}"]


def iproute2(minimum: tuple[int, ...] = MIN_IPROUTE2) -> list[str]:
    if shutil.which("ip") is None:
        return ["ip (package iproute2) not found in PATH: needed to set up the network"]
    output = subprocess.run(
        ["ip", "-V"], capture_output=True, text=True, check=False
    ).stdout
    version = iproute2_version(output)
    wanted = ".".join(map(str, minimum))
    if version is None:
        return [f"iproute2 version unknown ({output.strip()!r}): need {wanted}"]
    if version < minimum:
        return [
            f"iproute2 {'.'.join(map(str, version))} is too old: need {wanted} for"
            " the JSON output of encapsulating routes"
        ]
    return []


def iproute2_version(output: str) -> tuple[int, ...] | None:
    """The version in the output of `ip -V`, e.g. `ip utility, iproute2-6.12.0`.

    Versions before 4.15 were snapshot dates like `iproute2-ss200127`: too old anyway.
    """
    match = re.search(r"iproute2-(\d+)\.(\d+)(?:\.(\d+))?", output)
    if match is not None:
        return tuple(int(part or 0) for part in match.groups())
    if re.search(r"iproute2-ss\d+", output):
        return (0, 0, 0)
    return None


def kernel_module(name: str, purpose: str) -> list[str]:
    # loaded or built in
    if Path("/sys/module", name).exists():
        return []
    # the kernel loads it on demand if it's installed
    modprobe = shutil.which("modprobe") or shutil.which(
        "modprobe", path="/usr/sbin:/sbin"
    )
    if modprobe is not None:
        dry_run = subprocess.run(
            [modprobe, "--dry-run", "--quiet", name], capture_output=True, check=False
        )
        if dry_run.returncode == 0:
            return []
    return [f"kernel module {name} not available: needed for {purpose}"]
