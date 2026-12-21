from collections.abc import Hashable, Mapping
from typing import Any


def config_names(tid: Hashable, attributes: Mapping[str, Any]) -> list[str]:
    """The name in the node's kirad config, by which a cluster file may pin it."""
    _ = tid
    cfg = attributes.get("config")
    name = cfg.get("name") if isinstance(cfg, dict) else getattr(cfg, "name", None)
    return [name] if name is not None else []
