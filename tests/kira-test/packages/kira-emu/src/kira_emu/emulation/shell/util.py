from argparse import Action, ArgumentParser, ArgumentTypeError, Namespace
from collections.abc import Sequence
from typing import Any

from kira_common.domain import NodeID, NodeIP, PathIP, get_ip_prefixes

from kira_emu.domain.topology import KIRANodeView
from kira_emu.node import KIRANode


class StoreNode(Action):
    def __init__(self, node_view: KIRANodeView, *args, **kwargs) -> None:  # noqa: ANN002, ANN003
        self.node_view = node_view
        super().__init__(*args, **kwargs)

        assert self.nargs is None or self.nargs == "?"
        assert self.const is None
        assert self.type is None
        assert self.choices is None

    def __call__(
        self,
        parser: ArgumentParser,
        namespace: Namespace,
        values: str | Sequence[Any] | None,
        option_string: str | None = None,
    ) -> None:
        _ = parser
        if values is None:
            if self.nargs != "?":
                raise ValueError("Node parameter missing")
            setattr(namespace, self.dest, None)
            return

        assert type(values) is str
        assert option_string is None
        setattr(namespace, self.dest, resolve_node(self.node_view, values))

    def format_usage(self) -> str:
        return "Topology ID | Node-ID | Node-IP"


def resolve_node(node_view: KIRANodeView, value: str) -> KIRANode:
    """The node by its NodeID, NodeIP or name."""
    try:
        nid = NodeID.fromhex(value)
    except ValueError:
        pass
    else:
        try:
            return node_view.by_nid(nid)
        except KeyError as e:
            raise ArgumentTypeError(f"Unknown Node-ID: {nid}") from e
    try:
        nip = NodeIP(value)
    except ValueError:
        pass
    else:
        try:
            return node_view.by_nip(nip)
        except KeyError as e:
            raise ArgumentTypeError(f"Unknown Node-IP: {nip}") from e
    node = node_view.by_name(value)
    if node is None:
        raise ArgumentTypeError(f"Unknown Topology ID: {value}")
    return node


class StoreKIRAIP(Action):
    def __init__(self, *args, **kwargs) -> None:  # noqa: ANN002, ANN003
        super().__init__(*args, **kwargs)

        assert self.nargs is None or self.nargs == "?"
        assert self.const is None
        assert self.type is None
        assert self.choices is None

    def __call__(
        self,
        parser: ArgumentParser,
        namespace: Namespace,
        values: str | Sequence[Any] | None,
        option_string: str | None = None,
    ) -> None:
        _ = parser
        if values is None:
            if self.nargs != "?":
                raise ValueError("KIRAIP parameter missing")

            setattr(namespace, self.dest, None)
            return

        assert type(values) is str
        assert option_string is None

        ip_str = values.split("/")[0]  # remove subnet mask if present

        try:
            ip = NodeIP(ip_str)
        except ValueError:
            ip = PathIP(ip_str)
        setattr(namespace, self.dest, ip)

    def format_usage(self) -> str:
        prefixes = get_ip_prefixes()
        return f"{prefixes.node_ip} | {prefixes.path_ip}"
