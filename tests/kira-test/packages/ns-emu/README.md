# ns-emu

Emulates networks of hosts and switches in Linux network namespaces, free of any
assumption about the software that runs on the hosts.

- `ns_emu.netns`: network namespaces pinned in `/var/run/netns`, veth pairs, batched
  `ip` commands, the processes of namespaces, and running all of it rootless in a user
  namespace (`unshare`).
- `ns_emu.requirements`: checks for the programs and kernel modules of the host.
- `ns_emu.host`: emulated hosts (`Host`: a namespace that runs commands, pings and
  lists its processes) and their daemons (`Service`: started from a binary, found by
  it and stopped, also all daemons of many hosts at once).
- `ns_emu.topology`: the physical topology of a GML graph: hosts, switches (with their
  bridge options), cables between them, and the segments the switches form.
- `ns_emu.network`: the emulated network of a topology, built from exchangeable parts:
  a builder per kind of node, a cable factory per kind of edge and an ordered list of
  setup steps. Cables (veths, switch ports, trunks) go down, hang and up; switches
  lose power or hang, and block the frames between two ports.
- `ns_emu.cluster`: a topology distributed over several hosts, with VXLAN cables
  between them (two cable factories and a setup step for the network).
- `ns_emu.shell`: a `cmd` shell over a network, composed of command groups (cables,
  switches) that further groups extend.

A new kind of node, cable or setup is a new class passed to `Network`, not a change of
it.

`kira-emu` builds the emulation of KIRA networks on top of it.
