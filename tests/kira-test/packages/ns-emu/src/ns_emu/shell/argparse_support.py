"""argparse for the commands of a `cmd.Cmd` shell."""

import copy
import shlex
from argparse import ArgumentError, ArgumentParser, ArgumentTypeError, Namespace
from collections.abc import Callable
from functools import wraps


def with_argparser[S, R](
    parser: ArgumentParser | str,
) -> Callable[[Callable[[S, Namespace], R]], Callable[[S, str | Namespace], R | None]]:
    """
    Decorator that parses arguments with an ArgumentParser first
    before calling the method with the parsed arguments dictionary.
    """

    def decorator(
        f: Callable[[S, Namespace], R],
    ) -> Callable[[S, str | Namespace], R | None]:
        if isinstance(parser, ArgumentParser):
            static_parser = copy.deepcopy(parser)

            # set function (do_ prefix stripped) as program name for correct help
            static_parser.prog = f.__name__.removeprefix("do_")
            active_parser = static_parser
        else:
            active_parser = None

        @wraps(f)  # copy function meta-data like name, docs, ...
        def wrapper(self: S, arg: str | Namespace) -> R | None:
            if active_parser is not None:
                instance_parser = active_parser
            elif isinstance(parser, str):
                # looked up once per instance: the parser refers to its test
                parsers = self.__dict__.setdefault("_argparsers", {})
                if parser not in parsers:
                    parsers[parser] = getattr(self, parser)
                    parsers[parser].prog = f.__name__.removeprefix("do_")
                    wrapper.__doc__ = parsers[parser].format_help()
                instance_parser = parsers[parser]
            else:
                raise ValueError("Unable to obtain active ArgumentParser")

            if type(arg) is str:
                args = shlex.split(arg)
                try:
                    parsed_args = instance_parser.parse_args(args)
                except SystemExit:  # prevent exit of argument parser
                    return None
                except (ArgumentError, ArgumentTypeError) as e:
                    print(e)
                    return None
            elif isinstance(arg, Namespace):
                parsed_args = arg
            else:
                raise TypeError(
                    f"arg has to be str of Namespace but is type '{type(arg)}'"
                )

            return f(self, parsed_args)

        if active_parser is None:
            # setup for @init_argparser
            wrapper._parser = parser  # pyright: ignore
        else:
            # overwrite doc string of f with help of parser so Cmd can pick it up
            wrapper.__doc__ = active_parser.format_help()

        return wrapper

    return decorator


def init_argparser[C](cls: C) -> C:
    """
    Queries each 'do_X' method for a potential attached Argparser
    function to update the docs of the method accordingly.
    """

    init = cls.__init__

    @wraps(init)
    def init_wrapper(self: object, *args, **kwargs) -> None:
        init(self, *args, **kwargs)  # pyright: ignore

        # also the commands of the mixins the shell is composed of
        for name in dir(cls):
            f = getattr(cls, name)
            if not name.startswith("do_") or not hasattr(f, "_parser"):
                continue

            parser: ArgumentParser = getattr(self, f._parser)
            parser.prog = f.__name__.removeprefix("do_")
            f.__doc__ = parser.format_help()

    cls.__init__ = init_wrapper  # pyright: ignore

    return cls
