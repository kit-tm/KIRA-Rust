# ns-emu

Emulates networks of hosts and switches in Linux network namespaces, free of any
assumption about the software that runs on the hosts.

- `ns_emu.netns`: network namespaces pinned in `/var/run/netns`, veth pairs, batched
  `ip` commands, the processes of namespaces, and running all of it rootless in a user
  namespace (`unshare`).
- `ns_emu.requirements`: checks for the programs and kernel modules of the host.

`kira-emu` builds the emulation of KIRA networks on top of it.
