from collections.abc import Mapping
from typing import Any

# the attribute that makes a node a switch
SWITCH_KEY = "switch"

# attribute of a switch -> option of `ip link add type bridge`, a time in centiseconds
_TIMER_OPTIONS = {
    "query_interval": "mcast_query_interval",
    "query_response_interval": "mcast_query_response_interval",
    "membership_interval": "mcast_membership_interval",
    "querier_interval": "mcast_querier_interval",
    "startup_query_interval": "mcast_startup_query_interval",
    "last_member_interval": "mcast_last_member_interval",
}
_FLAG_OPTIONS = {"snooping": "mcast_snooping", "querier": "mcast_querier"}

# the attributes a switch may have
SWITCH_ATTRIBUTES = frozenset({SWITCH_KEY, "label", *_TIMER_OPTIONS, *_FLAG_OPTIONS})


def bridge_options(attributes: Mapping[str, Any]) -> list[str]:
    """Arguments of `ip link add <name> type bridge` for the switch's attributes.

    STP stays off (redundant L2 paths are rejected), and MLD snooping is off unless
    the switch enables it.
    """
    flags = {"mcast_snooping": "0"}
    for attribute, option in _FLAG_OPTIONS.items():
        if attribute in attributes:
            flags[option] = "1" if attributes[attribute] else "0"
    options = ["stp_state", "0"]
    for option, value in flags.items():
        options += [option, value]
    for attribute, option in _TIMER_OPTIONS.items():
        if attribute in attributes:
            options += [option, str(round(float(attributes[attribute]) * 100))]
    return options
