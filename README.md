# KIRA – Kademlia-directed ID-based Routing Architecture
 - The [routing daemon](kirad) provides scalable zero-touch IPv6 connectivity,
 i.e., there is no manual configuration required to get connectivity between
 all nodes that run kirad (if the link layer of the nodes is connected).
 - The protocol specification is available at
   https://datatracker.ietf.org/doc/draft-bless-rtgwg-kira/
 - This implementation also provides supporting services like a [distributed hash table],
 registering and resolving DNS names using the DHT and scalable topology discovery [KeLLy].

## KIRA Implementation

This repository collects the different components used for the implementation of
the scalable zero-touch routing architecture [KIRA] in Rust started by Moritz
Hepp (2022) at the [Institute of Telematics] at [KIT]. This implementation
supplies a [routing daemon](kirad) that provides IPv6 connectivity without
configuration as well as a [distributed hash table] that can be used to provide
a simple key-value store to map names to IPv6 addresses. The IPv6 addresses are
currently randomly generated from the [ULA] address realm and are as such _not
routable_ on the Internet. As [KIRA] is designed to be a routing solution for
control planes it deliberately uses [ULA]s for now (they are not routable on the
Internet).

## Implementation Status
**This implementation is in version 0.1.0 and therefore is still work-in-progress in many parts.**


## What You Can Do With It

### 1. Run KIRA on your own hosts

Install `kirad` on a few Linux machines that are connected by Ethernet links,
and they form a routed IPv6 network on their own: no addresses, routes or names
to configure. Every node gets an IPv6 address from `fc00::/16` (sometimes called
NodeIP internally; it is constructed out of the 112-bit NodeID) and can reach
every other node by name, e.g. `ping k12.kira.internal` (see
[docs/dns.md](docs/dns.md)). The IPv6 address is meant to address the node and
thus assigned to every network interface (unless excluded by configuration).

```sh
make build-release
sudo make install                     # or the Debian package, see below
sudo systemctl enable --now kirad.service kira-dht.service kira-dns.service
```

See [Running on physical hosts](#running-on-physical-hosts) to exclude
interfaces, and [Northbound Interface](#northbound-interface) to look at the routing table.

### 2. Emulate large networks

#### a) In your own container or VM environment

The container image runs `kirad` and `kellyd` in one container per node:

```sh
make build-image-supervisord          # image kirad:latest
```

Connect the containers by point-to-point links (veth pairs, bridges, …) in
whatever tool you use: Containernet, Docker or Podman networks, Kubernetes,
your own scripts. Each container needs:

- IPv6 enabled and forwarding on (`net.ipv6.conf.default.disable_ipv6=0`,
  `net.ipv6.conf.all.forwarding=1`),
- `CAP_NET_ADMIN`, as `kirad` installs routes and forwarding state,
- no other IPv6 configuration: `kirad` assigns the addresses itself.

`examples/kira-only.py` shows this with [Containernet]. With `KIRA_DNS_RESOLV=1`,
the container image sends all name lookups to `kirad`, so `*.kira.internal`
names work in the containers too.

#### b) With kiratest

[`tests/kira-test`](tests/kira-test) emulates a topology from a GML file with one
network namespace per node, on one host or spread over several hosts. It needs
root and [uv]. `kiratest` is an interactive shell for looking around, failing
links, tracing paths:

```sh
cargo build --release
sudo uv --project=tests/kira-test run kiratest --release tests/topos/large-100.gml
```

`kirabench` measures convergence, recovery from link failures and node crashes, path
stretch and message overhead. One host with 64 cores runs about 1000 nodes that start
at the same time. Several hosts together emulate one larger topology over VXLAN
tunnels (`--cluster`); 4000 nodes on five or six such hosts converge in a few minutes.
The convergence will be faster if the load per host is less.
See [Large topologies](tests/kira-test/README.md#large-topologies) and
[Scale benchmark](tests/kira-test/README.md#scale-benchmark).

### 3. Discover the topology with KeLLy

[KeLLy](kira-kelly) discovers the link-layer topology of a whole KIRA network
from any single node, querying only a few percent of the nodes. `kellyd` runs
next to `kirad` and serves a GUI that draws the discovered topology live.

In the emulation, start it on all nodes and open the GUI of one of them:

```sh
cargo build --release
sudo uv --project=tests/kira-test run kiratest --release --kellyd tests/topos/large-100.gml
kiratest@host $ kelly_gui k0          # then open http://127.0.0.1:8081/
```

The GUI also shows the nodes and links missing or false compared with the
emulated topology. In the container image, `kellyd` runs already: open port
8081 of any container. On installed hosts, start `target/release/kellyd` next to
`kirad` and open `http://[::1]:8081/`.


## Repo Structure

- [KIRA Routing Daemon](kirad):
  Contains the crate representing the routing daemon executable.
- [Sans-I/O R²/KAD](kira-r2kad):
  Contains the implementation of the routing protocol of [KIRA], R²/KAD.
- [KIRA Library](kira-lib):
  Contains the different abstract modules, classes, traits to implement a complete
  routing daemon. Crucially this provides the i/o implementation of R²/KAD.
- [KIRA Forwarding](kira-forwarding):
  Contains the traits and implementations of the fast forwarding layer of KIRA.
- [KeLLy](kira-kelly):
  Contains `kellyd`, the KeLLy link-layer topology discovery running next to `kirad`.
- [Examples](examples):
  Contains minimal examples of running KIRA in an emulated network using [Containernet].

More specific information can be found in the respective folders and in the following chapters.

## Documentation

The [KIRA] routing daemon is primarily implemented in Rust,
leveraging the language's documentation capabilities through [rustdoc].
To generate and view the documentation for the respective packages, run:
```sh
make doc
```

## Fast Forwarding

Data packets are forwarded along paths identified by PathIDs (see section 3.10 of the [KIRA] draft).
The encapsulation carrying the PathIDs is selected with `--forwarding` (or `KIRA_FORWARDING`).
It has to be the same on all nodes of a network, as the modes also differ in how a path to
a contact is split into path segments, each with its own PathID:

| Mode             | Path segments | Encapsulation                                                                                         | PathID handling             | Overhead |
|:-----------------|:--------------|:------------------------------------------------------------------------------------------------------|:----------------------------|:---------|
| `gre` (default)  | one           | [GRE](https://datatracker.ietf.org/doc/rfc7676/) header                                                | nftables                    | 44 bytes |
| `srv6`           | up to two     | outer IPv6 header and, for two segments, a Reduced Segment Routing Header ([RFC 8754](https://datatracker.ietf.org/doc/rfc8754/)) | eBPF program at TC ingress  | 40 bytes, 64 bytes with two segments |

- **One segment**: the whole path has a single PathID. Paths of more than three hops require an
  explicit path setup in all nodes that are more than two hops away from the end of the path.
- **Two segments** (as specified in the draft): paths of up to three hops consist of one segment,
  longer paths get a second segment of two hops (paths of four and five hops) or three hops
  (longer paths). Only paths of six or more hops require an explicit path setup, and only in
  some of the nodes on the path.

The forwarding state installed by a path setup is soft state that is refreshed by the periodic
path probing. (GRE can't carry a second PathID with the tunnel devices of the Linux kernel,
which refuse to nest the encapsulation.)

### SRv6

The `srv6` mode is only available if `kirad` is built with the `srv6` feature:
```sh
cargo build --release --features srv6
```
Intermediate nodes replace the PathID in the destination address of the outer header,
which regular SRv6 endpoints don't do. This is done by an eBPF program ([`kira-forwarding-ebpf`](kira-forwarding-ebpf))
that is embedded into `kirad` and attached to the ingress of all interfaces managed by it.

Building it additionally requires:

- a nightly toolchain with the `rust-src` component: `rustup toolchain install nightly --component rust-src`
- [`bpf-linker`](https://github.com/aya-rs/bpf-linker#installation)

Running it requires:

- Linux >= 6.0 with `CONFIG_IPV6_SEG6_LWTUNNEL` and `CONFIG_BPF_SYSCALL`
- `CAP_NET_ADMIN` and `CAP_BPF` (or root)
- interfaces with Ethernet framing

The state of the eBPF program can be inspected with `bpftool net show` and `bpftool map dump name PATH_TABLE`.

## Key-Based Routing

Besides NodeIPs (`--node-ip-prefix`, default `fc00::/16`), which are routed *exactly* to the
node with the NodeId, `kirad` routes *KeyIPs* (`--key-ip-prefix`, default `fcbb::/16`):
a packet to `fcbb::/16` + a 112-bit key is delivered to the node *owning* the key, i.e., the
node whose NodeId is closest to the key by the XOR metric, as in KIRA's overlay routing and DHT.
A packet to the NodeIP of a non-existing node is dropped instead.

Each node derives prefix routes for the KeyIPs from its routing table: for each depth `d`,
the NodeIds sharing exactly the first `d` bits with the node form a *branch* (the bucket `d`,
or a subtree of the last bucket's range). Each non-empty branch is routed to one contact in
it, which is closer to all keys of the branch, and the keys left after the deepest non-empty
branch get `local` routes, so that sockets bound to `::` receive them. Compared to routes to
the owners of the keys, packets take about one more overlay hop on average, but the number of
routes doesn't depend on the bucket size. Keys of empty branches are
routed like the keys of the other half (the routes are mirrored). Nodes need about 20–30
routes on average and up to about 150 for 99 % of the nodes; only nodes whose NodeIds share
unusually long prefixes would need more than 4096 mirrored routes and drop some keys instead
(see the documentation of
`kira_r2kad::domain::key_routing`). The routes use the same encapsulation as the routes to
the contacts.

Key-based routing is enabled by default. `--no-key-routing` (`KIRA_NO_KEY_ROUTING=true`)
installs no key routes: the node then drops packets to KeyIPs, also those passing through,
so it has to be set on all nodes or none. KeLLy (`kellyd`) needs it on all nodes and exits on
a node without it; kiratest ignores `--no-key-routing` together with `--kellyd`.

## Northbound Interface

`kirad` serves its routing state to local applications like `kira-dht`, `kira-dns` and
`kellyd` through the varlink interface `edu.kit.tm.telematics.kira` (`--varlink`, default
`unix:/run/edu.kit.tm.telematics.kira`; `none` to disable it). An instance of the templated
systemd unit `kirad@<interface>.service` uses `unix:/run/kirad/<interface>/edu.kit.tm.telematics.kira`
instead, so clients need `KIRAD_VARLINK` (or `kellyd --kirad`) set accordingly. E.g.:

```sh
varlinkctl call unix:/run/edu.kit.tm.telematics.kira edu.kit.tm.telematics.kira.GetNodeInfo '{}'
varlinkctl call unix:/run/edu.kit.tm.telematics.kira edu.kit.tm.telematics.kira.GetRoutingTable '{}'
varlinkctl call --more unix:/run/edu.kit.tm.telematics.kira \
    edu.kit.tm.telematics.kira.MonitorRoutingTable \
    '{"initial": true, "contacts": true, "buckets": true, "underlay": true}'
```

Besides the overlay methods (`Closest`, `NextHop`, `GetContact`), it offers `GetNodeInfo`,
`GetRoutingTable` (buckets with their ID ranges and contacts with paths),
`GetUnderlayNeighborTable` (filtered by `state` and `interface_id`, with the node's state
sequence number), `GetVicinityGraph`, `KeyRoute` (`{"key": "<hex>"}`) and
`MonitorRoutingTable`, which streams notifications about the selected changes of contacts,
buckets and underlay neighbors. See `kira-northbound/src/edu.kit.tm.telematics.kira.varlink`
for the interface definition.

## Cloning the repository

To simply clone the repository use this:
```sh
git clone git@gitlab.kit.edu:kit/tm/telematics/kira/kira-rust.git
```

## Tasks

| Task                       | Command                                       | Description                                                                                                       |
|:---------------------------|:----------------------------------------------|:------------------------------------------------------------------------------------------------------------------|
| Build                      | `make build`, `cargo build`                   | Compiles the daemon with creates an executable                                                                    |
| Build (release)            | `make build-release`, `cargo build --release` | Compiles the daemon with release profile and creates an executable[^prod_executable_path]                         |
| Build (docker)             | `make build-images`                           | Compiles and builds provided docker images (no Rust install required)                                             |
| Code Documentation         | `make doc`                                    | Generates and views the documentation of all Rust packages                                                        |
| Install Daemon             | `make install`                                | Compiles the daemon with release profile and installs it system-wide                                              |
| Uninstall Daemon           | `make uninstall`                              | Removes the daemon installation from the system                                                                   |
| Debian Package             | `make pkg-debian-<TARGET>`                    | Build a Debian package for the target architecture[^arch] (targets: `x86_64`, `aarch64`)                          |

### Dependencies

- [Rust](https://www.rust-lang.org/):
  Build the daemon and documentation from source (not required for building the container images),
  a full Rust toolchain is recommended.
- [Docker](https://docs.docker.com/get-docker/):
  Run examples, build container images, cross compile Debian packages.
- [m4](https://pkgs.org/search/?q=%2Fusr%2Fbin%2Fm4): Install daemon, build Debian packages.
- [dpkg-shlibdeps](https://pkgs.org/search/?q=%2Fusr%2Fbin%2Fdpkg-shlibdeps):
  Build Debian packages.

## Running on physical hosts

To run the task on a physical host we recommend using the provided
[systemd-service](https://www.man7.org/linux/man-pages/man5/systemd.service.5.html) files.

### Installation

1. `make build-release`: Build the release version of `kirad`, the DHT module `kira-dht`
   and the DNS resolver `kira-dns`
2. `sudo make install`: install the daemons and their files to the system

If you're on a Debian-based system (dpkg), you can also build and install
the Debian packages for your architecture (example on `x86_64`):
```sh
make pkg-debian-x86_64
sudo apt-get install target/x86_64-unknown-linux-musl/debian/kirad_0.1.0-1_amd64.deb
sudo apt-get install target/x86_64-unknown-linux-musl/debian/kira-dht_0.1.0-1_amd64.deb
sudo apt-get install target/x86_64-unknown-linux-musl/debian/kira-dns_0.1.0-1_amd64.deb
```
The packages contain the DHT module `kira-dht` (see [DHT Module](#dht-module)) and the
DNS resolver `kira-dns` (see [DNS Resolver](#dns-resolver)).

Without a Rust toolchain for the build, [cargo-binstall] fetches the static binaries
(`x86_64-unknown-linux-musl`) of the release whose tag is the crate version:
```sh
cargo binstall --git https://gitlab.kit.edu/kit/tm/telematics/kira/kira-rust kirad kira-dht kira-dns
```
This installs only the binaries (to `~/.cargo/bin`). The systemd units and
`kira-resolved.conf` are in the tarballs of the [releases], or come with
`make install` and the Debian packages.

[cargo-binstall]: https://github.com/cargo-bins/cargo-binstall
[releases]: https://gitlab.kit.edu/kit/tm/telematics/kira/kira-rust/-/releases

#### Manage All Interfaces

```sh
systemctl enable --now kirad.service
```

#### Manage Some Interfaces

Currently, you can only blacklist interfaces using the `kirad@.service` by using the **numbers** of the interfaces:

```sh
systemctl enable --now kirad@$(systemd-escape 4,2).service
```

This will exclude the interface `4` and `2` interface from being managed by the routing daemon.
You can obtain a list of all your interfaces by running `ip link`.

#### DHT Module

The DHT module `kira-dht` runs next to `kirad` Its functionality can be accessed
at its varlink socket `/run/edu.kit.tm.telematics.kira.dht`:

```sh
systemctl enable --now kira-dht.service
```

Use `systemctl enable --now kira-dht.service` to start it at boot instead.
`kira-dht` waits for `kirad` and reconnects whenever it restarts.

> [!IMPORTANT]
> Running the DHT module only on _some nodes of the connected KIRA-network
> as this would require maintaining a dedicated routing table just for kira-dht.
> Ensure that you start kira-dht on every node if you use it.

#### DNS Resolver

The DNS resolver `kira-dns` registers the name of the node in the DHT and resolves
the names of other nodes, e.g. `k12.kira.internal` (see [docs/dns.md](docs/dns.md)):

```sh
systemctl enable --now kira-dns.service
```

It needs `kira-dht`, which it starts through its socket, and retries `kirad` until it runs.

## Message Statistics

To measure the overhead of KIRA, `kirad` counts the sent and received R²/KAD messages
and their bytes per message type and writes them as JSON on shutdown (SIGTERM/SIGINT):
```sh
kirad --benchmark-path stats.json --stats-interval 10   # or BENCH_PATH=… STATS_INTERVAL=…
```
- `stats.json`: totals and per message type (`per_kind`) the messages, the UDP payload bytes
  and the bytes on the wire (incl. 48 B of IPv6/UDP headers), each also as average per second.
  A message sent to several interfaces is counted once per interface.
- `stats.json.jsonl` (only with `--stats-interval N`, N > 0): a snapshot of the cumulative
  counters every N seconds, one JSON object per line, for rates over time. It survives a SIGKILL,
  which prevents writing `stats.json`.

In the emulation of [`kira-test`](tests/kira-test), set `KIRA_STATS_DIR` to get a file per node and sum them up afterwards:
```sh
KIRA_STATS_DIR=stats STATS_INTERVAL=5 KIRA_TOPOS="tests/topos/minimal.gml" uv --project=tests/kira-test run pytest
uv --project=tests/kira-test run python -m kira_emu.stats stats [--json]
```

## Development

You should install the following additional dependencies for development:

- [pre-commit](https://pre-commit.com/#3-install-the-git-hook-scripts):
  Catch invalid commits that would be flagged later by GitLab's CI.
- [Clippy](https://github.com/rust-lang/rust-clippy#step-2-install-clippy):
  Catch common mistakes in Rust code.
- [Nightly `rustfmt`](https://github.com/rust-lang/rustfmt#on-the-nightly-toolchain):
  make sure your Rust code conforms the set style guide.
- [rust-analyzer](https://rust-analyzer.github.io/book/installation.html):
  Language server for your favorite IDE (optional).
- _Userspace_ utilities of [nftables](https://wiki.nftables.org/wiki-nftables/index.php/Main_Page#Installing_nftables):
  [`kira-test`] uses the `nft` utility to query to current state of the forwarding tier;
  Generally handy for debugging the forwarding tier.
- [`bpftool`](https://github.com/libbpf/bpftool): the counterpart for the SRv6 forwarding,
  used by [`kira-test`] if `KIRA_FORWARDING=srv6` is set.

If you want to contribute to the Python-based emulation with network namespaces
at [`kira-test`](tests/kira-test), you should additionally install the used
project manager [uv](https://docs.astral.sh/uv/getting-started/installation/).

### Testing

You should test your changes before submitting any changes.
Write Rust unit tests and run them using:
```sh
cargo test --workspace
```

Additionally, you can test the `kirad` in network emulation scenarios
interactively using the _kiratest_ or run automatic tests on the provided topology:
```sh
uv --project=./tests/kira-test run kiratest tests/topos/minimal.gml
KIRA_TOPOS="tests/topos/minimal.gml" uv --project=tests/kira-test run pytest
```
Since the size of the emulated topologies is rather small, you should
probably build `kirad` with the `small_buckets` feature
to store less contacts per bucket of the routing table.
Pytest is doing this automatically but for _kiratest_ you have to build
a binary manually:
```sh
cargo build --features=small_buckets
```
More information on the Python-based emulation can be found at [`kira-test`](tests/kira-test).


[KIRA]: https://s.kit.edu/KIRA
[Institute of Telematics]: https://telematics.tm.kit.edu
[KIT]: https://www.kit.edu/
[distributed hash table]: https://en.wikipedia.org/wiki/Distributed_hash_table
[ULA]: https://datatracker.ietf.org/doc/html/rfc4193
[rustdoc]: https://doc.rust-lang.org/rustdoc/index.html
[Containernet]: https://containernet.github.io
[cargo-cross]: https://github.com/cross-rs/cross
[Docker]: https://www.docker.com/
[Podman]: https://podman.io/
[uv]: https://docs.astral.sh/uv/

[^prod_executable_path]: The executable can be found at `target/release/kirad`
[^arch]: `<TARGET>-unknown-linux-musl`, cross compilation is done using [cargo-cross] and requires [Docker] or [Podman].
