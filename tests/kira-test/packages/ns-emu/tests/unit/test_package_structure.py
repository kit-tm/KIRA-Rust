"""ns-emu stays generic and made of small files: one class per file."""

import ast
from pathlib import Path

import pytest

SOURCES = Path(__file__).parents[2] / "src" / "ns_emu"
MAX_LINES = 300
FILES = sorted(SOURCES.rglob("*.py"))


def _tree(path: Path) -> ast.Module:
    return ast.parse(path.read_text(), filename=str(path))


@pytest.mark.parametrize("path", FILES, ids=lambda p: str(p.relative_to(SOURCES)))
def test_imports_nothing_of_kira(path: Path):
    imported = []
    for node in ast.walk(_tree(path)):
        if isinstance(node, ast.Import):
            imported += [alias.name for alias in node.names]
        elif isinstance(node, ast.ImportFrom) and node.module is not None:
            imported.append(node.module)
    assert not [name for name in imported if name.startswith("kira")]


@pytest.mark.parametrize("path", FILES, ids=lambda p: str(p.relative_to(SOURCES)))
def test_at_most_one_class_per_file(path: Path):
    classes = [n.name for n in _tree(path).body if isinstance(n, ast.ClassDef)]
    assert len(classes) <= 1, classes


@pytest.mark.parametrize("path", FILES, ids=lambda p: str(p.relative_to(SOURCES)))
def test_files_are_small(path: Path):
    assert len(path.read_text().splitlines()) <= MAX_LINES
