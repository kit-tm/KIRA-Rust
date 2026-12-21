"""Emulated hosts: namespaces that run programs, and the daemons they run."""

from ns_emu.host.host import Host
from ns_emu.host.service import Service
from ns_emu.host.stop_services import is_running, stop_services
