# KeLLy: KIRA-enabled Link-Layer Topology Discovery

`kellyd` discovers the link-layer topology of a KIRA network, following
P. Seehofer, R. Bless, H. Mahrt, M. Zitterbart:
*Scalable and Efficient Link Layer Topology Discovery for Autonomic Networks*, CNSM 2023.

It runs as a separate process next to `kirad` on every node:

```
 kellyd ── UDP (KeLLy messages) ──> kellyd of other nodes
   │
   └── varlink edu.kit.tm.telematics.kira (northbound interface) ──> kirad
```

- **Routing state** is read from the local `kirad` through its northbound varlink interface
  (`--kirad` or `KIRAD_VARLINK`, default `unix:/run/edu.kit.tm.telematics.kira`):
  `GetNodeInfo`, the routing table with bucket ranges (`GetRoutingTable`), the
  bidirectional underlay neighbors (`GetUnderlayNeighborTable`), and the notifications of
  `MonitorRoutingTable` about changes of the contacts, buckets and underlay neighbors.
- **Own messages** (CBOR over UDP, port 19220) are exchanged with the `kellyd`s of other nodes.
  Queries are sent to the *KeyIP* of the queried identifier (`fcbb::/16` + key), so that
  KIRA's key-based routing in the data plane delivers them to the node owning the key.
  All other messages go to NodeIPs. Key-based routing therefore has to be enabled on all
  nodes (the default, i.e., no `kirad --no-key-routing`); kellyd exits if its `kirad` runs
  without it.

## How it works

1. **ID space walk.** A queried node returns its contacts with their source routes (nodes and
   links) and its *discovery range*: the ID ranges of its buckets that are not full (and of its
   last bucket), of which it knows all nodes. The discovering node queries the first identifier
   after the covered ranges until the whole ID space is covered, in up to
   `--max-parallel-walks` walks in parallel. This guarantees that all nodes are found while
   querying only about 1/(2k−2) of the nodes (≈ 4 % for k = 20). At most
   `--max-outstanding-queries` queries (16) wait for their answer at a time, and the timeouts of
   retries are spread out: the answers come as bursts of datagrams, which `kellyd` receives into a
   1 MiB buffer (beyond `net.core.rmem_max` with `CAP_NET_ADMIN`).
2. **Link completion.** Every `kellyd` sends its degree and the XOR sum of its neighbors'
   NodeIds to the nodes in its discovery range, which return them in answers. The receivers
   acknowledge them, unacknowledged ones are sent again after 1, 2, 4 and 8 s, and all are
   refreshed every 30 s. The parameters carry KIRA's state sequence number of the node, which
   increases with every change of its underlay neighbors: of the parameters passed on by other
   nodes, the discovering node keeps the newest, while parameters received from the node
   itself always replace the known ones (the number starts again after a restart). Missing links of
   nodes with one or two missing links are calculated (stages 1–3). The remaining gaps are
   filled by querying the nodes still missing links, and those of unknown degree, themselves:
   in rounds of a quarter of them (the ones missing most links first), as every answer may
   let the link completion find the links of other nodes, until no node is left to query.
   `requery=N` limits the rounds, `requery=0` turns this off. A node is asked at most once,
   so nodes that don't answer leave their links missing (`incomplete_nodes`, or
   `unverified_nodes` if their degree is unknown).
3. **Incremental updates.** A monitoring node registers at the *relays* of the discovery
   ranges (the two nodes with the lowest NodeIds in a range). Nodes send their current
   neighbor list to their relay on every change, which forwards it to the monitors. Relays
   announce their monitors to the nodes in their range, so that a node selecting a different
   relay still reaches them.

Key-based routing delivers a key to the node closest to it by the XOR metric; a node owning the
target of a query therefore proves that the block of
identifiers around the target beyond the shared prefix is empty, which keeps the walk
progressing even through empty parts of the ID space.

## REST API (default `[::]:8081`)

| Request                                                     | Description                                                                  |
|:------------------------------------------------------------|:-----------------------------------------------------------------------------|
| `POST /kelly/discover?completion=0..3[&requery=N]&monitor=bool` | Runs a discovery and returns the topology when done.                      |
| `GET /kelly/topology[?format=gml]`                          | The last discovered topology (kept up to date while monitoring), JSON or GML. |
| `GET /kelly/stats`                                          | Statistics of the node, its last discovery and monitoring.                   |
| `GET /`                                                     | The GUI (see below).                                                         |

The JSON topology lists the nodes, the links with their origin (`discovered`, `calculated`,
`reported`), whether all nodes are guaranteed to be found (`all_nodes`), the nodes whose
routing tables were received (`queried`) and those re-queried for missing links (`requeried`,
answered or not), the prefix of the NodeIPs (`node_ip_prefix`) and statistics such as the
number of queried nodes and sequential query rounds (`iterations`).

## Example

```sh
kirad &                       # serves unix:/run/edu.kit.tm.telematics.kira
kellyd &
curl -X POST 'localhost:8081/kelly/discover?completion=3&monitor=true'
curl 'localhost:8081/kelly/topology?format=gml'
```

## GUI

kellyd serves a GUI at `/` (a single page without external resources, in
[`gui/index.html`](gui/index.html)): it starts a discovery with the options above and draws the
discovered topology as a force-directed graph, the links colored by their origin, with the
statistics of the discovery and of monitoring. It marks the queried nodes (in the ID space
walk, re-queried, re-queried without answer) and shows the NodeIP of a node, which can also be
searched for. With auto-refresh, it follows the changes a
monitoring node receives.

In the emulation, kellyd runs in the network namespace of its node. The debug shell of kiratest
makes the GUI of a node reachable from the host and adds the names of the nodes and the
comparison with the emulated topology (links missing or false, nodes not discovered):

```sh
sudo uv --project=tests/kira-test run kiratest -b target/release/kirad --kellyd target/release/kellyd topology.gml
kiratest@host $ kelly_gui k0  # http://127.0.0.1:8081/, again with another node to switch
```

`kelly_gui -b ::` serves it for browsers on other hosts (or use `ssh -L 8081:127.0.0.1:8081`),
`kelly_gui --stop` ends it. kiratest has to run as root, as an unprivileged emulation has its
own network.

## Tests

- `cargo test -p kira-kelly`: unit tests and an in-process simulation of networks of
  `kellyd`s with converged KIRA routing tables (random, power-law-like and grid topologies).
- `tests/kira-test/packages/kira-emu/tests/integration/test_kelly.py`: emulated networks
  with `kirad` and `kellyd` on every node, comparing the discovered with the real topology.
