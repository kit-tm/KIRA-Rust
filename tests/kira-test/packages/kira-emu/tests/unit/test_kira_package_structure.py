"""kira-emu is made of small files: one class per file.

Only the packages already split that way are checked; the others follow as they are
split.
"""

import ast
from pathlib import Path

import pytest

SOURCES = Path(__file__).parents[2] / "src" / "kira_emu"
CHECKED = [
    "clients",
    "emulation/shell/commands",
    "expected",
    "node",
    "otel",
    "services",
]
MAX_LINES = 300
FILES = sorted(
    path for package in CHECKED for path in (SOURCES / package).rglob("*.py")
)


def _classes(path: Path) -> list[str]:
    tree = ast.parse(path.read_text(), filename=str(path))
    return [n.name for n in tree.body if isinstance(n, ast.ClassDef)]


@pytest.mark.parametrize("path", FILES, ids=lambda p: str(p.relative_to(SOURCES)))
def test_at_most_one_class_per_file(path: Path):
    assert len(_classes(path)) <= 1, _classes(path)


@pytest.mark.parametrize("path", FILES, ids=lambda p: str(p.relative_to(SOURCES)))
def test_files_are_small(path: Path):
    assert len(path.read_text().splitlines()) <= MAX_LINES
