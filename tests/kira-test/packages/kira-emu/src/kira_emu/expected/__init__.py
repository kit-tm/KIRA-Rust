"""The topology kirad should see, derived from the state of the emulated network.

Nothing here keeps state of its own: links are up while their cables or paths
through segments are, so the view always matches the network.
"""

from kira_emu.expected.cable_connection import CableConnection
from kira_emu.expected.cable_finder import CableFinder
from kira_emu.expected.connection import Connection
from kira_emu.expected.connection_finder import ConnectionFinder
from kira_emu.expected.link import Link
from kira_emu.expected.logical_view import LogicalView, default_finders
from kira_emu.expected.segment_connection import SegmentConnection
from kira_emu.expected.segment_finder import SegmentFinder
from kira_emu.expected.vicinity import Vicinity
