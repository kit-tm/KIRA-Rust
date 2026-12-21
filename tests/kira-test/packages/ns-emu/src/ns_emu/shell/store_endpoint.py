from argparse import Action, ArgumentParser, Namespace
from collections.abc import Callable, Hashable, Sequence
from typing import Any


class StoreEndpoint(Action):
    """Stores the topology id of an end of cables, a host or a switch, by the name
    `resolve` takes (raising `ArgumentTypeError` for unknown names).
    """

    def __init__(
        self,
        resolve: Callable[[str], Hashable],
        *args,  # noqa: ANN002
        **kwargs,  # noqa: ANN003
    ) -> None:
        self.resolve = resolve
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
                raise ValueError("Endpoint parameter missing")
            setattr(namespace, self.dest, None)
            return

        assert type(values) is str
        assert option_string is None
        setattr(namespace, self.dest, self.resolve(values))

    def format_usage(self) -> str:
        return "Switch | Host"
