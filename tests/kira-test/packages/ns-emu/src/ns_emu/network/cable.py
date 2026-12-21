from __future__ import annotations

from abc import ABC, abstractmethod
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from ns_emu.netns import Namespace


class Cable(ABC):
    """A physical link: a veth between two hosts, a switch port, a trunk, a tunnel.

    `down()` pulls it, so its ends lose the carrier. `hang()` (or
    `down(silent=True)`) keeps the carrier but drops every frame, as when a device in
    between fails: the hosts notice it only by the missing messages. `up()` repairs
    either.

    Subclasses tell how to switch the carrier and the dropping of frames.
    """

    _is_up: bool = True
    _silent: bool = False

    @abstractmethod
    def _set_carrier(self, up: bool) -> None: ...

    @abstractmethod
    def _set_dropping(self, drop: bool) -> None: ...

    @abstractmethod
    def interface(self, of: Namespace) -> str | None:
        """The cable's interface in the namespace, None if it doesn't end there."""

    def is_local(self) -> bool:
        """Whether this host emulates both ends of the cable."""
        return True

    def _carrier_allowed(self) -> bool:
        """Whether the cable may have carrier when up, e.g. its switches have power."""
        return True

    def down(self, silent: bool = False) -> None:
        if not self._is_up:
            return
        if silent:
            self._set_dropping(True)
        else:
            self._set_carrier(False)
        self._silent = silent
        self._is_up = False

    def hang(self) -> None:
        self.down(silent=True)

    def up(self) -> None:
        if self._is_up:
            return
        if self._silent:
            self._set_dropping(False)
        elif self._carrier_allowed():
            self._set_carrier(True)
        self._is_up = True

    def is_up(self) -> bool:
        return self._is_up

    def is_down(self) -> bool:
        return not self.is_up()

    def hung(self) -> bool:
        """Whether it is down with the carrier kept (see `hang()`)."""
        return not self._is_up and self._silent

    def wants_carrier(self) -> bool:
        """Whether the cable has carrier as far as it is concerned: up or hung."""
        return self._is_up or self._silent

    def fails_silently(self) -> bool:
        """Whether the cable is (or was last) down with the carrier up."""
        return self._silent
