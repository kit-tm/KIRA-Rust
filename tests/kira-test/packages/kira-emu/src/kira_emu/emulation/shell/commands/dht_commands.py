from __future__ import annotations

import argparse

from ns_emu.shell import with_argparser

from kira_emu.clients import DhtClient, DhtError, EntryType, Selector
from kira_emu.emulation.shell.util import StoreNode
from kira_emu.node import KIRANode


def _type_name(entry_type: EntryType) -> str:
    """The name of the entry type in the shell."""
    return {"single": "single entry", "array": "list", "dictionary": "dict"}[entry_type]


def _element_name(key: str, selector: Selector) -> str:
    """The key of the entry, followed by the selector of an element."""
    return key if selector is None else f"{key}[{selector}]"


class DhtCommands:
    """Commands on the DHT modules: `store`, `fetch` and `local_hashtable`."""

    @staticmethod
    def _add_entry_args(parser: argparse.ArgumentParser) -> None:
        """Adds the type and selector of an entry of the DHT to the parser."""
        types = parser.add_mutually_exclusive_group()
        for flag, entry_type in (
            ("--single", "single"),
            ("--list", "array"),
            ("--dict", "dictionary"),
        ):
            types.add_argument(
                flag,
                dest="entry_type",
                action="store_const",
                const=entry_type,
            )

        selectors = parser.add_mutually_exclusive_group()
        selectors.add_argument(
            "--idx",
            type=int,
            help="index of an element of a list (implies --list)",
        )
        selectors.add_argument(
            "--key",
            dest="identifier",
            help="key of an element of a dictionary (implies --dict)",
        )

    def _entry_args(
        self, args: argparse.Namespace
    ) -> tuple[EntryType | None, Selector] | None:
        """The type and selector of the entry; `None` if they contradict each other.

        The type is inferred from the selector if not given.
        """

        if args.idx is not None:
            implied, selector = "array", args.idx
        elif args.identifier is not None:
            implied, selector = "dictionary", args.identifier
        else:
            return args.entry_type, None

        # check that supplied entry_type matches entry_type implied by selector
        if args.entry_type not in {None, implied}:
            flag = "--idx" if implied == "array" else "--key"
            print(f"ERR: {flag} selects an element of a {_type_name(implied)}")
            self._cmd_failed()
            return None
        return implied, selector

    @property
    def _store_parser(self) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser(
            description=(
                "Store a value in the Distributed Hash Table: a single entry,"
                " or an element of a list or dictionary."
            )
        )
        parser.add_argument(
            "node",
            action=StoreNode,
            node_view=self.test.topology.nodes,
            help="identifier of the node to store from",
        )
        parser.add_argument(
            "entry_key",
            metavar="key",
            help="key of the entry",
        )
        parser.add_argument(
            "value",
            help="Value",
        )
        self._add_entry_args(parser)
        parser.add_argument(
            "-l",
            "--lifetime",
            type=int,
            help="requested lifetime in seconds (default: of the DHT module)",
        )
        parser.add_argument(
            "--keep-alive",
            action="store_true",
            help="the node refreshes the entry before it expires",
        )
        return parser

    @with_argparser("_store_parser")
    def do_store(self, args: argparse.Namespace) -> None:
        node: KIRANode = args.node
        entry = self._entry_args(args)
        if entry is None:
            return
        entry_type, selector = entry
        entry_type = entry_type or "single"
        if entry_type != "single" and selector is None:
            flag = "--idx" if entry_type == "array" else "--key"
            print(f"ERR: storing in a {_type_name(entry_type)} needs {flag}")
            self._cmd_failed()
            return

        try:
            lifetime = node.dht.store(
                args.entry_key,
                args.value,
                entry_type,
                selector,
                args.lifetime,
                args.keep_alive,
            )
        except DhtError as e:
            self._dht_failed(node, e, args.entry_key, entry_type)
            return
        print(f"Stored {_element_name(args.entry_key, selector)} for {lifetime} s")

    @property
    def _fetch_parser(self) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser(
            description=(
                "Obtain an entry of the Distributed Hash Table, whatever its type,"
                " or an element of it."
            )
        )
        parser.add_argument(
            "node",
            action=StoreNode,
            node_view=self.test.topology.nodes,
            help="identifier of the node to start the fetch query",
        )
        parser.add_argument(
            "entry_key",
            metavar="key",
            help="key of the entry",
        )
        self._add_entry_args(parser)
        return parser

    @with_argparser("_fetch_parser")
    def do_fetch(self, args: argparse.Namespace) -> None:
        node: KIRANode = args.node
        key = args.entry_key
        entry = self._entry_args(args)
        if entry is None:
            return
        entry_type, selector = entry

        try:
            entry_type, elements = node.dht.get(key, entry_type, selector)
        except DhtError as e:
            if e.not_found:
                print(f"No value with key {_element_name(key, selector)} found!")
                self._cmd_failed()
            else:
                self._dht_failed(node, e, key, entry_type)
            return

        if entry_type == "single" or selector is not None:
            for element_selector, value in elements:
                print(f"{_element_name(key, element_selector)}={value}")
            return
        brackets = "[]" if entry_type == "array" else "{}"
        print(f"{key} ({_type_name(entry_type)}) = {brackets[0]}")
        for element_selector, value in elements:
            print(f"    {element_selector}: {value}")
        print(brackets[1])

    def _dht_failed(
        self,
        node: KIRANode,
        error: DhtError,
        key: str,
        entry_type: EntryType | None,
    ) -> None:
        """Reports a failed call of the DHT.

        Names the actual type on a mismatch.
        """
        self._cmd_failed()
        if error.error == f"{DhtClient.INTERFACE}.Unsupported" and entry_type:
            try:
                actual = node.dht.entry_type(key)
            except DhtError:
                actual = None
            if actual is not None and actual != entry_type:
                print(
                    f"ERR: {key} is a {_type_name(actual)},"
                    f" not a {_type_name(entry_type)}"
                )
                return
        print(f"ERR: {error}")

    @property
    def _local_hashtable_parser(self) -> argparse.ArgumentParser:
        parser = argparse.ArgumentParser(
            description="Dumps the entries of the DHT stored locally on a node."
        )
        parser.add_argument(
            "node",
            action=StoreNode,
            node_view=self.test.topology.nodes,
            help="identifier of a node",
        )
        return parser

    @with_argparser("_local_hashtable_parser")
    def do_local_hashtable(self, args: argparse.Namespace) -> None:
        node: KIRANode = args.node

        try:
            entries = node.dht.local_entries()
        except DhtError as e:
            print(f"ERR: {e}")
            self._cmd_failed()
            return
        if not entries:
            print("No entries stored locally.")
        for entry in entries:
            print(f"{entry['key_id']} {entry['entry_type']} ({entry['role']})")
            for element in entry["elements"]:
                selector = element.get("selector") or {}
                name = selector.get("index", selector.get("identifier"))

                prefix = f"[{name}] " if name is not None else ""
                state = "" if element["exists"] else ", deleted"
                revision = element["revision"]

                print(
                    f"    {prefix}revision {revision},"
                    f" {element['size']} B, {element['lifetime_secs']} s left{state}"
                )
