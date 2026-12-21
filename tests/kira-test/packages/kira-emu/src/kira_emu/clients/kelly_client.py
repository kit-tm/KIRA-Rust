from __future__ import annotations

import json
from dataclasses import dataclass
from subprocess import PIPE
from typing import TYPE_CHECKING
from urllib.parse import urlencode

if TYPE_CHECKING:
    from kira_emu.node.kira_node import KIRANode


@dataclass(frozen=True)
class KellyClient:
    """Access to the REST API of kellyd on the node."""

    node: KIRANode

    def kelly(
        self,
        path: str,
        params: dict[str, str] | None = None,
        post: bool = False,
        port: int = 8081,
        timeout: float = 120,
    ) -> dict | None:
        """Calls the REST API of kellyd and returns the decoded JSON response."""
        url = f"localhost:{port}/kelly/{path}"
        if params:
            url += "?" + urlencode(params)
        method = "-X POST " if post else ""
        p = self.node.exec(
            f"curl -sf --max-time {timeout} {method}'{url}'", logfile=PIPE
        )
        stdout, _ = p.communicate()
        if p.returncode != 0:
            return None
        try:
            return json.loads(stdout)
        except json.decoder.JSONDecodeError:
            return None

    def kelly_discover(
        self, completion: int = 2, requery: int | None = None, monitor: bool = False
    ) -> dict | None:
        """Runs a KeLLy topology discovery and returns the discovered topology.

        `requery` limits the rounds of queries to nodes with missing links, which are
        queried until none is left by default.
        """
        params = {
            "completion": str(completion),
            "monitor": str(monitor).lower(),
        }
        if requery is not None:
            params["requery"] = str(requery)
        return self.kelly("discover", params, post=True)

    def kelly_topology(self) -> dict | None:
        return self.kelly("topology")

    def kelly_is_up(self) -> bool:
        """Returns if kellyd answers on its REST API."""
        return self.kelly("stats", timeout=1) is not None
