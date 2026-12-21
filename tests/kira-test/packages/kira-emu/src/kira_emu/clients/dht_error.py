from __future__ import annotations

from typing import Any

DHT_INTERFACE = "edu.kit.tm.telematics.kira.dht"


class DhtError(Exception):
    """A failed call of the DHT module of a node.

    `error` is the varlink error, e.g. `edu.kit.tm.telematics.kira.dht.NotFound`,
    if the DHT module answered at all, and `parameters` its parameters.
    """

    def __init__(
        self, message: str, error: str | None = None, parameters: Any = None
    ) -> None:
        super().__init__(message)
        self.error = error
        self.parameters = parameters

    @property
    def not_found(self) -> bool:
        return self.error == f"{DHT_INTERFACE}.NotFound"
