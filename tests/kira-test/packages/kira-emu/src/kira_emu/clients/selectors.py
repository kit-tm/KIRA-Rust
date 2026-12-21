from __future__ import annotations

from typing import Any, Literal

type EntryType = Literal["single", "array", "dictionary"]
# Index of an element of a list or identifier of an element of a dictionary
type Selector = int | str | None


def varlink_selector(selector: Selector) -> dict[str, int | str] | None:
    """The selector as parameter of the DHT interface."""
    match selector:
        case None:
            return None
        case int():
            return {"index": selector}
        case str():
            return {"identifier": selector}


def python_selector(selector: dict[str, Any] | None) -> Selector:
    """The selector of a reply of the DHT interface."""
    if selector is None:
        return None
    return selector.get("index", selector.get("identifier"))
