# Introduction

This is a Python project managed by [uv] for testing the behavior of the
`kirad` Rust daemon in emulated topologies: every node is a network [namespace][namespaces]
running `kirad`, every link a veth pair.

The workspace has four packages:

- `ns-emu`: the generic emulation of networks in Linux network namespaces, free of
  anything specific to KIRA (see its [README](packages/ns-emu/README.md)).
- `kira-emu`: the emulation of KIRA networks on top of it, the `kiratest` shell and
  the integration tests.
- `kira-common`: the definitions of KIRA the other packages share (NodeIDs, IPs).
- `kira-gml`: tools to generate and alter GML topologies.

# Dependencies

The following tools and dependencies are required to run this project.
This _only_ includes dependencies not managed by [uv].

- [uv]: Python package and project manager
- [iproute] >= 6.9.0 [^1]: Probing setup IPv6-routes by `kirad`.
- _Userspace_ utilities of [nftables]: Check the current state of the forwarding tier
- `bpftool`: Check the current state of the forwarding tier with SRv6 forwarding
- Linux based operating system with root privileges:
  the emulation uses network [namespaces] for the different topology nodes.
  This is a Linux exclusive feature and requires `CAP_SYS_ADMIN`.

The emulation configures only what `kirad` can't do itself, as on a real host: the
namespaces, the links (up), and IP forwarding. The interfaces get their IPv6
link-local addresses from the kernel, `kirad` assigns its NodeIP to them, and
duplicate address detection (DAD) runs as by default, so addresses are usable about
a second after a link came up.

# Usage

You can test topologies interactively using a shell called _kiratest_.
Instructions on how to use the shell can be acquired by typing `help` inside the
shell. To start the shell on the minimal topology (20 nodes):
```sh
uv --project=./tests/kira-test run kiratest tests/topos/minimal.gml
```
The shell uses the binaries of the debug build (`target/debug`) by default. With
`--release`, it uses those of `cargo build --release` (`target/release`) instead. Paths
given explicitly (`--binary`, `--dht-binary`, `--dns-binary`, `--kellyd PATH`) take
precedence.

It is recommended to automatically create the directory `/var/run/netns` on boot.
Otherwise, you have to manually create the directory once before running
_kiratest_ in unshare(2) isolation. This can be achieved using tmpfiles.d(5):
```sh
printf "d /run/netns 0755 root root -\n" | sudo install -m 0644 /dev/stdin /etc/tmpfiles.d/netns.conf
sudo systemd-tmpfiles --create /etc/tmpfiles.d/netns.conf
```

**Note:** Currently, unshare(2) isolation of _kiratest_ isn't supported if you want
to collect OpenTelemetry data (`--otel` option). You have to ensure to have
`CAP_SYS_ADMIN`[^cap_sys_admin] to create namespaces (and manage networking).

### Distributed Hash Table

The shell starts the DHT module `kira-dht` next to `kirad` on every node.
The shell commands `store`, `fetch` and `local_hashtable` use the varlink interface
of `kira-dht`.
The log is written next to the one of `kirad` (`log/<node>.dht.log`). Its options
can be set by the `KIRA_DHT_*` environment variables (see `cargo run -p kira-dht -- --help`).

The `kira-dht` binary can be built using
```
cargo build -p kira-dht
```
By default, `target/debug/kira-dht` is used. Another binary can be passed with
`--dht-binary` (none with `--no-dht`). The `check` shell-command shows if a working
DHT was detected at the node.

## `kirad` integration tests

The integration tests for `kirad` are located at `kira-test/packages/kira-emu/tests`.
They are using the [pytest] framework.

The required `kirad` binaries are automatically compiled by pytest.
Alternatively you can provide paths to already compiled binaries
using the environment variables `KIRAD_BIN`, `KIRAD_BIN_SMALL-K` and `KIRA_DHT_BIN`.
You can specify a list of special topology files separated by colons
using the `KIRA_TOPOS` environment variable.
Otherwise, generic tests run on `tiny.gml`, `triangle.gml`, `minimal.gml` and
`large-100.gml` of [`./tests/topos`].

Running the tests can be as simple as just running this command from the root
of the repository:
```sh
KIRA_TOPOS="tests/topos/minimal.gml" uv --project=tests/kira-test run pytest
```

The daemons inherit the environment of the tests. To run the tests with the SRv6-based
fast forwarding (requires `kirad` binaries built with the `srv6` feature and `bpftool`)
set `KIRA_FORWARDING`:
```sh
KIRA_FORWARDING=srv6 KIRAD_BIN=... KIRAD_BIN_SMALL-K=... uv --project=tests/kira-test run pytest
```

## Topology files (GML)

Topologies are defined in the [GML format].
[`./tests/topos`] holds only the topologies the tests name: the generic tests run on
`tiny.gml`, `triangle.gml`, `minimal.gml` and `large-100.gml` (or the files listed in
`KIRA_TOPOS`), the other tests name theirs, and `large.gml` is a fixture of the
cluster unit tests. Nothing picks topologies by pattern, so a new one has to be listed
where it is used.

There are several tools provided to generate, alter and show topologies.
All tools are capable of reading from `stdin` and writing to `stdout` as applicable.
For instance, generating a Newman–Watts–Strogatz small-world graph
with at least three connected components, saving it to `random.gml`
while also displaying it to the terminal using `kitten icat`[^kitty]:
```sh
uv --project=tests/kira-test run generate_random_gml watts -c 3 --seed 42 \
    | tee random.gml \
    | uv --project=tests/kira-test run show_graph \
    | kitten icat
```

Note that `generate_random_gml` by itself doesn't generate _any_ node configs.
If you use the generated topology in _kiratest_, new NodeIds will be
generated on every startup, unless you specify a seed for reproducibility:
```sh
uv --project=tests/kira-test run generate_random_gml erdos \
    | uv --project=tests/kira-test run kiratest --seed 1234
```

To bake in static NodeIds you can use the `alter_gml_config` utility like this:
```sh
uv --project=tests/kira-test run generate_random_gml erdos \
    | uv --project=tests/kira-test run alter_gml_config --seed 0000 - randomize > random_backed_config.gml
```

You can use `alter_gml_config` also to remove the configs of all or some nodes
on existing files, or randomize the NodeIds:
```sh
uv --project=tests/kira-test run alter_gml_config tests/topos/tiny.gml prune 1 > tiny_pruned.gml
uv --project=tests/kira-test run alter_gml_config tests/topos/tiny.gml randomize > tiny_random.gml
```

### Switches and parallel links

Edges between nodes are point-to-point links (veth pairs). A node with `switch 1`
and without `config` is an L2 switch instead: it runs no `kirad`. The emulation creates
a Linux bridge for it in its own network namespace. Its edges to nodes are switch
ports, so several nodes share one "physical" link, and kirad sees all of them as
direct neighbors. Edges between switches are trunks that join the switches to one
segment (one broadcast domain). STP is off, so the switches must not form a loop.
```
node [ id 10 label "s0" switch 1 ]
node [ id 11 label "s1" switch 1 snooping 1 querier 1 membership_interval 6 ]
edge [ source 0 target 10 ]   # port of node 0 at s0
edge [ source 10 target 11 ]  # trunk s0 - s1
```
By default, a switch floods multicast like an unmanaged one. With `snooping 1` it
forwards kirad's discovery only to ports that joined its group (MLD snooping).
`querier`, `query_interval`, `query_response_interval`, `membership_interval`,
`querier_interval`, `startup_query_interval` and `last_member_interval` (in seconds)
set the MLD timers of the bridge.

Two nodes may be connected more than once. They can have parallel point-to-point links
(the file then needs `multigraph 1`), a link next to a segment, several segments, or
several ports in one segment. The test sees one link between them,
`test.logical.link("k0", "k1")`, which fails or repairs all of them; the single
connections are in `link.connections`. Their state is always derived from the
emulated network (`kira_emu.expected`). The physical links (veths, switch ports and trunks) are in
`test.cables`, by their GML edge: `test.cable("k0", "s0")`, `test.cables_of("k0")`.

Links can fail silently as well: `link.down(silent=True)` keeps the carrier of both
ends up and drops every frame arriving at them (nftables, `netdev` ingress hook), like
a link over a medium or switch that fails in between; `link.down()` takes both ends
down. kirad notices a silent failure only by the missing messages, after 34–47 s
(`test_silent.py`).

The shell works on the physical links. A link is named by its two ends, nodes or
switches, and with only one end all its links are meant:

- `down k0 s0` pulls the cable of k0 at s0 (the ends lose the carrier), `hang k0 s0`
  lets it drop all frames while the carrier stays, `up k0 s0` repairs either.
  `down k0 k1` pulls the veths between k0 and k1 (`--key 1` only the second of
  parallel ones), `down s0 s1` the trunk, `down k0` all links of k0.
- `block k0 k1` lets the switches drop the frames between two members of a segment,
  while both keep their carrier and hear the others; `block --one-way k0 k1` drops
  only the frames from k0 to k1 (a unidirectional link). `unblock` reverts it.
- `links [k0]` lists the links with their state (`-` up, `✗` down, `~` hung) and the
  blocked pairs (`✗` both ways, `✗→` one way).
- `switch s0 down` powers a switch off, so its ports lose the carrier; `switch s0
  hang` stops it forwarding while the ports keep the carrier. `switches` lists the
  switches with their ports and the groups learned by snooping.

Switches and parallel links aren't supported with `--cluster`.

`generate_random_gml --switches N --ports K` adds N switches with ports to K random
nodes. `test_switch.py` uses `switch-star.gml`, `switch-line.gml`,
`switch-cascade.gml`, `switch-mixed-20.gml` and `switch-30.gml`,
`test_switch_snooping.py` uses `switch-star-snoop.gml`, and `test_multilink.py` uses
`multilink.gml`.

## Large topologies

All network namespaces share the kernel's neighbor tables, whose size is limited
host-wide by the sysctls `net.ipv6.neigh.default.gc_thresh{1,2,3}` of the initial
namespace (defaults 128/512/1024 entries). Every interface needs neighbor entries,
including one for kirad's multicast address `ff12::6b69:7261`, so topologies with more than about
1000 interface ends exceed the limit. For example, 200 nodes with about six links each
fail, while 100 such nodes work.

The kernel then can't create neighbor entries (`ENOBUFS`), and UDP multicast sends fail
with `EINVAL`, even in namespaces unrelated to the topology. `kirad` logs
`Multicast to interface failed unexpectedly` and `Sending protocol message failed:
... Invalid argument`, its underlay neighbor discovery breaks, and the network doesn't
converge, while `ping` between existing neighbors may still work.

Raise the limits before emulating large topologies (IPv4 has the same limits):
```sh
sudo sysctl -w net.ipv6.neigh.default.gc_thresh1=8192 \
    net.ipv6.neigh.default.gc_thresh2=65536 \
    net.ipv6.neigh.default.gc_thresh3=131072
```
The setting lasts until the next reboot. To keep it, add the same values to a file in
`/etc/sysctl.d/`, e.g. `/etc/sysctl.d/90-kira-emu.conf`.

For topologies of more than 50 nodes, _kiratest_ warns when it sets up the links if
`gc_thresh3` is below two entries per interface end. In a network namespace of its own,
e.g. rootless under `unshare --net`, it can't read the limit and warns to check it.

## Topologies spanning several hosts

_kiratest_ can emulate one topology on several hosts together, e.g. to go beyond
the nodes a single host can run. Every host loads the same GML file and the same
cluster file, emulates only the nodes assigned to it and connects them to the nodes
on other hosts over VXLAN tunnels. The hosts derive the assignment of the nodes and
the tunnels from the two files alone, so they don't need to talk to each other.

The cluster file (TOML) names the hosts and their underlay addresses:
```toml
# all optional: underlay interface, VNI of the first tunnel, UDP port, MTU in the nodes
device = "eth0"
vni_base = 1000
port = 4789
mtu = 1450

[hosts.alpha]
address = "192.0.2.1"

[hosts.beta]
address = "192.0.2.2"
nodes = ["k7", "k8"]  # optional: nodes pinned to this host (labels or names)
```

Start _kiratest_ on every host at about the same time, as root, with the same
files, `kirad` version and environment (e.g. `KIRA_FORWARDING`):
```sh
sudo uv --project=./tests/kira-test run kiratest big.gml --cluster cluster.toml --host alpha
```
`--host` defaults to the hostname. The NodeIDs must be the same on all hosts: either
the GML file contains them (see `alter_gml_config`) or all hosts pass the same `--seed`.

A node is assigned to the host named by its GML attribute `host`, otherwise to the
host listing it in `nodes`, otherwise automatically: every host gets an equal share
of the nodes, as one connected region with few links to other hosts. The regions
grow together from seeds far apart and are then improved by swapping nodes between
hosts. Some topologies, like trees, can't be split into equal connected parts; then
a host's region may consist of several pieces (pin nodes to change that). Type
`hosts` in the shell to see the assignment.

Notes:
- UDP port 4789 (or `port`) must be open between the hosts. Unshare isolation isn't
  available with `--cluster`.
- VXLAN adds 50 bytes (70 over IPv6), so the tunnels have a smaller MTU than the veth
  links unless the underlay supports larger frames and you raise `mtu`.
- Each shell sees the nodes of its host only: `checkup`, `check`, `vicinity` and
  `traceroute` work on local nodes. `check` and `vicinity` compare with the whole
  topology, also beyond the host. `traceroute` stops where a packet leaves the host
  (shown as `↷`). `pingall` pings the NodeIPs of all nodes, also on other hosts
  (`pingall --local` only local ones).
- `link`, `down` and `up` change only the local end of a tunnel. That is enough to
  cut the link, but the other host assumes it is still up in its own checks. Tunnels
  can't `hang`.

## Scale benchmark

_kirabench_ measures how kirad behaves in a large emulated topology, on one host or
spanning several (`--cluster` as above):
```sh
sudo uv --project=./tests/kira-test run kirabench run big.gml target/release/kirad \
    --cluster cluster.toml --host alpha --start-at 1796040000 --timeout 1800 \
    --trace-pairs 200 --fail-links 20 --fail-nodes 20 --result result.json
```
It reports, in this order:
- **Convergence:** the time until 300 random pairs (`--pairs`) ping each other. The
  sources are nodes of this host, the destinations any node.
- **All hosts converged:** in a cluster, a host that converged waits for the others.
  Until then the network as a whole still changes and the CPUs are saturated, so
  pings fail now and then although the routes are in place.
- **Recheck:** all pairs once more. Each pair that fails is pinged again for up to
  120 s and logged (`RECHECKFAIL`) with its destination host, the hops of its path
  in the forwarding tables, and when it answered again.
- **Stretch** (`--trace-pairs`): the underlay hops of random pairs along the
  forwarding tables, also through the nodes of other hosts, divided by the hops of
  the shortest path.
- **Link failures** (`--fail-links`, at `--fail-at`, restored at `--restore-at`) and
  **node crashes** (`--fail-nodes`: kirad killed and links down at `--node-fail-at`,
  restarted at `--node-restore-at`): the time until the pairs, and the pairs across
  the failed links or around the crashed nodes, answer again.

Start kirabench on all hosts with the same files and arguments, including
`--start-at`, the common start (unix time) the failure times count from. All hosts
then fail the same links and nodes at the same time, each its own part of them. The
hosts reach each other over HTTP on `--port` (default 8199) of their addresses in
the cluster file: for the waiting and for tracing paths across hosts. Choose
`--fail-at` well after the convergence and the tracing, which take several minutes
with thousands of nodes. Use `--hold` to keep a host running until the others are
done with it.

The results, including the wall times of the phases, go to `--result` (JSON), the
traced pairs to `--stretch`. With message statistics (`KIRA_STATS_DIR=stats
STATS_INTERVAL=5`, see the main README), `kirabench phases` prints the control
message overhead per phase, summed up over the result and the `stats/` folder of
each host's run directory:
```sh
uv --project=./tests/kira-test run kirabench phases run-alpha run-beta
```

Each node needs about 25 MB of memory and its share of the CPUs while the network
converges: with 800 nodes per host on 64 cores, the CPUs are saturated for about
five minutes, and convergence takes 4–5 minutes at 4000–4800 nodes.

# Development

This project uses the Python project manager [uv].
[uv] automatically provides a Python environment with the required project
dependencies. If you want your editor to pick up the dependencies you should
start your editor with `uv run <EDITOR>`.

For instance, you could start [Neovim] with [Ruff] and [Pyright] setup
as language servers through [`nvim-lspconfig`] and all dependencies will
be correctly picked up by [Ruff] and [Pyright]:

```sh
uv --project=./tests/kira-test run nvim .
```

[uv]: https://docs.astral.sh/uv/
[iproute]: https://wiki.linuxfoundation.org/networking/iproute2
[nftables]: https://wiki.nftables.org/wiki-nftables/index.php/Main_Page#Installing_nftables
[namespaces]: https://en.wikipedia.org/wiki/Linux_namespaces
[pytest]: https://docs.pytest.org/en/stable/index.html
[`./tests/topos`]: ../topos
[GML format]: https://networkx.org/documentation/stable/reference/readwrite/gml.html
[Ruff]: https://docs.astral.sh/ruff/
[Pyright]: https://github.com/microsoft/pyright
[Neovim]: https://neovim.io/
[`nvim-lspconfig`]: https://github.com/neovim/nvim-lspconfig
[^1]: Prior to version 6.9.0 there is an [issue with the JSON output](https://git.kernel.org/pub/scm/network/iproute2/iproute2.git/commit/?id=0f32ef97babcbe77140a69218917937e6a50fb6c).
[^cap_sys_admin]: By using your favorite privilege escalation tool like `sudo`, `run0` or even `run0 --empower` if you don't want to change your user.
[^kitty]: This only works in the [kitty](https://sw.kovidgoyal.net/kitty/) terminal emulator.
          You may have success with [`timg`](https://github.com/hzeller/timg).
