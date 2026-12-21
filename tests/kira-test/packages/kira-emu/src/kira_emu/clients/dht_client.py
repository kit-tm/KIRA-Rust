from __future__ import annotations

import base64
import logging
from dataclasses import dataclass
from typing import Any

import varlink

from kira_emu.clients.dht_error import DHT_INTERFACE, DhtError
from kira_emu.clients.selectors import (
    EntryType,
    Selector,
    python_selector,
    varlink_selector,
)
from kira_emu.clients.varlink_service import VarlinkService

logger = logging.getLogger(__name__)


@dataclass(eq=False)
class DhtClient(VarlinkService):
    """
    Access to the DHT module (kira-dht) of the node via its varlink interface.

    Keys are application keys (names), values are UTF-8 strings.
    """

    INTERFACE = DHT_INTERFACE
    ADDRESS = "unix:@edu.kit.tm.telematics.kira.dht"
    # A routed request of the DHT is tried 3 times before it times out, about 30 s,
    # and a put may need 3 of them: a Stat for the revision, the write and its retry
    TIMEOUT = 90.0
    # Answering `is_up` takes no time of the DHT
    UP_TIMEOUT = 1.0

    def call(self, method: str, **params: Any) -> dict[str, Any]:
        """Calls a method of the DHT interface and returns the parameters of the reply.

        Raises `DhtError` if the call fails.
        """
        try:
            return self._call(method, self.TIMEOUT, **params)
        except varlink.VarlinkError as e:
            error = e.error()
            message = f"{method} failed: {error.removeprefix(self.INTERFACE + '.')}"
            if parameters := e.parameters():
                message += f" {parameters}"
            raise DhtError(message, error, parameters) from e
        except OSError as e:
            raise DhtError(f"{method} failed: {e}") from e

    def is_up(self) -> bool:
        """Returns if the DHT module serves its varlink interface."""
        try:
            self._call("GetInfo", self.UP_TIMEOUT, service=True)
        except (OSError, varlink.VarlinkError):
            return False
        return True

    def store(  # noqa: PLR0913, PLR0917
        self,
        key: str,
        value: str,
        entry_type: EntryType = "single",
        selector: Selector = None,
        lifetime: int | None = None,
        keep_alive: bool = False,
    ) -> int:
        """Stores the value; returns the granted lifetime in seconds.

        Elements of lists and dictionaries need a selector.
        """
        reply = self.call(
            "Put",
            key={"name": key},
            entry_type=entry_type,
            selector=varlink_selector(selector),
            value=base64.b64encode(value.encode("utf-8")).decode("ascii"),
            lifetime_secs=lifetime,
            keep_alive=keep_alive,
        )
        return reply["lifetime_secs"]

    def get(
        self,
        key: str,
        entry_type: EntryType | None = None,
        selector: Selector = None,
    ) -> tuple[EntryType, list[tuple[Selector, str]]]:
        """Returns the type of the entry and its elements with their selectors.

        Without a selector, all elements are returned. If `entry_type` is given,
        the entry must be of that type. Raises `DhtError`, also if there is no entry.
        """
        reply = self.call(
            "Get",
            key={"name": key},
            entry_type=entry_type,
            selector=varlink_selector(selector),
        )
        return reply["entry_type"], [
            (
                python_selector(element.get("selector")),
                base64.b64decode(element["value"]).decode("utf-8", "backslashreplace"),
            )
            for element in reply["elements"]
        ]

    def entry_type(self, key: str) -> EntryType | None:
        """Returns the type of the entry

        `None` if there is none.
        """
        try:
            return self.call("Stat", key={"name": key})["entry_type"]
        except DhtError as e:
            if e.not_found:
                return None
            raise

    def fetch(self, key: str) -> list[str]:
        """Returns the values of the entry"""
        try:
            _, elements = self.get(key)
        except DhtError as e:
            if e.not_found:
                return []
            raise
        return [value for _, value in elements]

    def local_entries(self) -> list[dict[str, Any]]:
        """Returns the entries stored locally on the node."""
        return self.call("DumpLocal")["entries"]
