"""A shell over an emulated network, composed of command groups (mixins)."""

from ns_emu.shell.argparse_support import init_argparser, with_argparser
from ns_emu.shell.cable_commands import CableCommands
from ns_emu.shell.network_shell import NetworkShell
from ns_emu.shell.store_endpoint import StoreEndpoint
from ns_emu.shell.switch_commands import SwitchCommands
from ns_emu.shell.symbols import cable_symbol
