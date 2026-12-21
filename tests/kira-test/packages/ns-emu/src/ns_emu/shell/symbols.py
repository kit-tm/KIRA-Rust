"""The symbols of the state of cables in the output of the shell."""

from ns_emu.network import Cable


def cable_symbol(cable: Cable) -> str:
    """- up, ✗ down, ~ hung."""
    if cable.is_up():
        return "-"
    return "~" if cable.hung() else "✗"
