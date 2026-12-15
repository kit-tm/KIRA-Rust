"""The programs and kernel support of the host the emulation needs.

`kiratest` warns about the missing ones before it starts the emulation, the integration
tests refuse to start without them: otherwise the tests fail in ways that look like bugs
of KIRA, e.g. every PathID lookup fails without `nft`.
"""

import re
import shutil
import subprocess
from pathlib import Path

from kira_common.domain import forwarding_mode

# `ip -j route get` prints the destination of encapsulations only from 6.9.0 on, see
# https://git.kernel.org/pub/scm/network/iproute2/iproute2.git/commit/?id=0f32ef97babcbe77140a69218917937e6a50fb6c
MIN_IPROUTE2 = (6, 9, 0)


def missing(forwarding: str | None = None, cluster: bool = False) -> list[str]:
    """Returns why the host can't run the emulation, one message per missing piece.

    `forwarding` is the forwarding mode of kirad (`gre` or `srv6`), by default the
    configured one; `cluster` adds what emulations spanning several hosts need.
    """
    forwarding = forwarding or forwarding_mode()
    problems = [
        *_program("ping", "iputils", "the reachability checks"),
        *_program("curl", "curl", "the REST API of kellyd"),
        *_iproute2(),
    ]
    if forwarding == "srv6":
        problems += _program("bpftool", "bpftool", "reading the eBPF PathID tables")
    else:
        problems += _program("nft", "nftables", "reading the nftables PathID tables")
        problems += _kernel_module("ip6_gre", "the GRE tunnels of kirad")
    if cluster:
        problems += _kernel_module("vxlan", "the links between the hosts")
    return problems


def _program(name: str, package: str, purpose: str) -> list[str]:
    if shutil.which(name) is not None:
        return []
    return [f"{name} (package {package}) not found in PATH: needed for {purpose}"]


def _iproute2() -> list[str]:
    if shutil.which("ip") is None:
        return ["ip (package iproute2) not found in PATH: needed to set up the network"]
    output = subprocess.run(
        ["ip", "-V"], capture_output=True, text=True, check=False
    ).stdout
    version = iproute2_version(output)
    if version is None:
        return [f"iproute2 version unknown ({output.strip()!r}): need {_dotted()}"]
    if version < MIN_IPROUTE2:
        return [
            f"iproute2 {'.'.join(map(str, version))} is too old: need {_dotted()} for"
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


def _kernel_module(name: str, purpose: str) -> list[str]:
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


def _dotted() -> str:
    return ".".join(map(str, MIN_IPROUTE2))
