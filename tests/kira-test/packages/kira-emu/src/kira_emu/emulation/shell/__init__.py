import argparse
import logging
import os
import random
import socket
import subprocess
import sys
from pathlib import Path
from typing import TYPE_CHECKING

import networkx as nx
from kira_common.domain import (
    ENV_NODE_IP_PREFIX,
    ENV_PATH_IP_PREFIX,
    IPPrefixes,
    parse_ip_prefix,
)
from kira_common.paths import REPO_ROOT

from kira_emu import requirements
from kira_emu.unshare import probe_netns_cap, unshare_emulation

if TYPE_CHECKING:
    from kira_emu.emulation.cluster import Cluster

# exit codes
ERR_CMD_FAILED = 1
ERR_UNSHARE_FAILED = 2
ERR_PERM = 3

# `--kellyd` without a path: the binary of the selected build profile
_PROFILE_KELLYD = Path("kellyd")


logger = logging.getLogger(__name__)
logger.setLevel(logging.INFO)


def build_arg_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="Nest Test Script")
    parser.add_argument(
        "test_gml",
        type=str,
        nargs="?",
        default="-",
        help="The gml file path or '-' for stdin",
    )
    parser.add_argument(
        "--otel",
        action="store_true",
        help="Enable open telemetry exports on all nodes",
    )
    parser.add_argument(
        "-q",
        "--quiet",
        action="store_true",
        help="Makes commands less verbose",
    )
    parser.add_argument(
        "-b",
        "--binary",
        default=None,
        type=Path,
        help="path to kirad binary (default: target/debug/kirad)",
    )
    parser.add_argument(
        "--release",
        action="store_true",
        help=(
            "use the binaries of the release build (target/release) for all paths"
            " that aren't given, instead of target/debug"
        ),
    )
    parser.add_argument(
        "--kellyd",
        nargs="?",
        const=_PROFILE_KELLYD,
        default=None,
        type=Path,
        metavar="PATH",
        help=(
            "start the KeLLy daemon next to kirad on every node"
            " (default path: target/debug/kellyd, with --release"
            " target/release/kellyd), see the command kelly_gui"
        ),
    )
    parser.add_argument(
        "--silent-links",
        action="store_true",
        help=(
            "links fail silently: `down` keeps their carrier up and drops their"
            " frames, like a failure behind a switch (default: $KIRA_SILENT_LINKS)"
        ),
    )
    parser.add_argument(
        "--no-key-routing",
        action="store_true",
        help=(
            "start kirad without key-based routing (routes to KeyIPs);"
            " ignored with --kellyd, which needs it on all nodes"
        ),
    )
    parser.add_argument(
        "--dht-binary",
        default=None,
        type=Path,
        help=(
            "path to the binary of the DHT module (kira-dht) started on every node"
            " (default: target/debug/kira-dht)"
        ),
    )
    parser.add_argument(
        "--no-dht",
        action="store_true",
        help="don't start the DHT module (kira-dht) on the nodes",
    )
    parser.add_argument(
        "--dns-binary",
        default=None,
        type=Path,
        help=(
            "path to the binary of the DNS resolver (kira-dns) started on every node,"
            " which resolves the names of the nodes (`<name>.kira.internal`)"
            " (default: target/debug/kira-dns)"
        ),
    )
    parser.add_argument(
        "--no-dns",
        action="store_true",
        help="don't start the DNS resolver (kira-dns) on the nodes (with --no-dht)",
    )
    parser.add_argument(
        "-l",
        "--log-processing",
        action="store_true",
        help=(
            "Enable post processing of log files, substituting node-ids with node tids"
        ),
    )
    parser.add_argument(
        "--flamegraph",
        nargs="*",
        help="Create flamegraph for node with tid",
    )
    parser.add_argument(
        "filename",
        nargs="?",
        help="Commands to execute non-interactively",
        type=argparse.FileType("r"),
    )
    parser.add_argument(
        "--seed", type=int, default=None, help="Random seed for reproducibility"
    )
    default_prefixes = IPPrefixes()
    parser.add_argument(
        "--node-ip-prefix",
        type=parse_ip_prefix,
        default=None,
        help=(
            "/16 IPv6 prefix of NodeIPs passed to all nodes"
            f" (default: ${ENV_NODE_IP_PREFIX} or {default_prefixes.node_ip})"
        ),
    )
    parser.add_argument(
        "--path-ip-prefix",
        type=parse_ip_prefix,
        default=None,
        help=(
            "/16 IPv6 prefix of PathIPs passed to all nodes"
            f" (default: ${ENV_PATH_IP_PREFIX} or {default_prefixes.path_ip})"
        ),
    )
    parser.add_argument(
        "--start-interval",
        type=float,
        default=None,
        metavar="SECONDS",
        help=(
            "start the daemons staggered, waiting SECONDS after each batch"
            " (see --start-batch), e.g. to keep a host with many nodes responsive"
        ),
    )
    parser.add_argument(
        "--start-batch",
        type=int,
        default=None,
        metavar="N",
        help="number of daemons started at once with --start-interval (default: 1)",
    )
    parser.add_argument(
        "--cluster",
        type=Path,
        default=None,
        help=(
            "TOML file of the hosts emulating the topology together (see"
            " kira_emu.emulation.cluster): only the nodes of this host are emulated,"
            " links to nodes on other hosts are VXLAN tunnels"
        ),
    )
    parser.add_argument(
        "--host",
        default=None,
        help="name of this host in the cluster file (default: the hostname)",
    )
    return parser


def resolve_binaries(args: argparse.Namespace) -> None:
    """Fills the binary paths that weren't given with those of the build profile
    (`--release` or debug) in the target directory of the repository.
    """
    target = REPO_ROOT / "target" / ("release" if args.release else "debug")
    if args.binary is None:
        args.binary = target / "kirad"
    if args.dht_binary is None:
        args.dht_binary = target / "kira-dht"
    if args.dns_binary is None:
        args.dns_binary = target / "kira-dns"
    if args.kellyd is _PROFILE_KELLYD:
        args.kellyd = target / "kellyd"


def cluster_from_args(
    parser: argparse.ArgumentParser, args: argparse.Namespace, graph: nx.Graph
) -> "Cluster | None":
    from kira_emu.emulation.cluster import Cluster, ClusterError  # noqa: PLC0415

    if args.cluster is None:
        if args.host is not None:
            parser.error("--host requires --cluster")
        return None
    try:
        cluster = Cluster.load(args.cluster, args.host or socket.gethostname())
    except (OSError, ClusterError) as e:
        parser.error(f"cluster file {args.cluster}: {e}")

    # all hosts have to derive the same NodeIDs
    missing = [
        tid for tid, cfg in graph.nodes(data="config") if not (cfg or {}).get("node_id")
    ]
    if missing and args.seed is None:
        parser.error(
            f"{len(missing)} nodes have no node_id in the GML file: pass the same"
            " --seed on all hosts or bake the NodeIDs in with alter_gml_config"
        )
    return cluster


def ip_prefixes_from_args(
    parser: argparse.ArgumentParser, args: argparse.Namespace
) -> IPPrefixes:
    """Prefixes from the arguments, falling back to the environment variables."""
    default_prefixes = IPPrefixes()
    try:
        node_ip = args.node_ip_prefix or parse_ip_prefix(
            os.environ.get(ENV_NODE_IP_PREFIX, str(default_prefixes.node_ip))
        )
        path_ip = args.path_ip_prefix or parse_ip_prefix(
            os.environ.get(ENV_PATH_IP_PREFIX, str(default_prefixes.path_ip))
        )
        return IPPrefixes(node_ip, path_ip)
    except ValueError as e:
        parser.error(str(e))


def run_shell() -> None:  # noqa: PLR0912, PLR0915
    parser = build_arg_parser()
    args = parser.parse_args()
    resolve_binaries(args)
    build_hint = "`cargo build --release`" if args.release else "`cargo build`"
    if not args.binary.is_file():
        parser.error(
            f"kirad binary '{args.binary}' not found: build it with {build_hint}"
        )
    ip_prefixes = ip_prefixes_from_args(parser, args)
    dht_binary: Path | None = None if args.no_dht else args.dht_binary
    if dht_binary is not None and not dht_binary.is_file():
        parser.error(
            f"kira-dht binary '{dht_binary}' not found:"
            f" build it with {build_hint} or pass --no-dht"
        )
    # kira-dns stores the names in the DHT
    dns_binary: Path | None = (
        None if args.no_dns or dht_binary is None else args.dns_binary
    )
    if dns_binary is not None and not dns_binary.is_file():
        parser.error(
            f"kira-dns binary '{dns_binary}' not found:"
            f" build it with {build_hint} or pass --no-dns"
        )
    if args.seed is not None:
        random.seed(args.seed)

    # Load the configuration from the GML file
    graph: nx.Graph
    if args.test_gml == "-":
        graph = nx.readwrite.read_gml(sys.stdin.buffer)
    else:
        graph = nx.readwrite.read_gml(args.test_gml)

    cluster = cluster_from_args(parser, args, graph)
    for problem in requirements.missing(cluster=cluster is not None):
        logger.warning(problem)

    if cluster is not None:
        # the VXLAN tunnels need the network of the host
        if not probe_netns_cap():
            parser.error("--cluster requires root (CAP_SYS_ADMIN and CAP_NET_ADMIN)")
        unshared = False
    elif not args.otel:
        # run emulation completely isolated from host Linux system
        # this allows us to run NeST without CAP_SYS_ADMIN (needed for netns creation)
        unshared = False if probe_netns_cap() else unshare_emulation()
    else:
        # not possible for open telemetry (unless the server is run inside too)
        # because you'd need veths (requires CAP_NET_ADMIN) or pasta (https://passt.top/passt/about/).
        unshared = False

        # enable OTel for all nodes
        for _, cfg in graph.nodes(data="config"):
            cfg["otel"] = True

    # import lazily to delay privilege checks of NeST after potential unshare
    from kira_emu.emulation.shell.debug_shell import DebugShell  # noqa: PLC0415
    from kira_emu.emulation.test import KIRATest  # noqa: PLC0415

    # Create and run the test

    test = KIRATest[str](
        graph,
        kirad_binary=args.binary,
        perf=args.flamegraph,
        ip_prefixes=ip_prefixes,
        dht_binary=dht_binary,
        dns_binary=dns_binary,
        cluster=cluster,
        start_interval=args.start_interval,
        start_batch=args.start_batch,
        kellyd_binary=args.kellyd,
        key_routing=not args.no_key_routing,
        silent_links=args.silent_links or None,
    )
    shell = DebugShell(
        test, unshared=unshared, post_process_log_files=args.log_processing
    )
    shell.quiet = args.quiet

    if args.filename is not None:
        # non-interactive
        shell.exit_on_failure = True
        shell.print_cmd = True

        for cmd_line in args.filename.read().splitlines():
            print(cmd_line)
            shell.onecmd(cmd_line)
            if shell.failure:
                print("Last command failed. Exiting...")
                break
            print()
        shell.do_exit("")
    elif args.test_gml == "-":
        # Ensure interactive repl still works although stdin was used to pipe
        try:
            with open("/dev/tty") as tty:
                sys.stdin = tty
                shell.cmdloop()
        finally:
            # restore to default
            sys.stdin = sys.__stdin__
    else:
        shell.cmdloop()

    # Directly generating the svg with flamegraph
    # doesn't work because of the ungraceful stop by NeST
    # => perf then generate flamegraph
    if args.flamegraph:
        logger.info("Generating flamegraphs")
        for tid in args.flamegraph:
            node = test.topology.nodes[tid]
            subprocess.run(
                [
                    "flamegraph",
                    "-o",
                    f"log/flamegraph-{node}.svg",
                    "--perfdata",
                    f"log/perf-{node}.data",
                    "--subtitle",
                    "kirad@k18",
                ],
                check=False,
            )

    exit_code = ERR_CMD_FAILED if shell.failure else 0
    sys.exit(exit_code)


if __name__ == "__main__":
    run_shell()
