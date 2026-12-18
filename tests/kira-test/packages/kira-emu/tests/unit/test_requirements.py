from kira_emu.requirements import (
    RAISE_NEIGHBOR_LIMITS,
    iproute2_version,
    neighbor_limits,
)


def test_iproute2_version_of_releases():
    assert iproute2_version("ip utility, iproute2-6.12.0, libbpf 1.6.3") == (6, 12, 0)
    assert iproute2_version("ip utility, iproute2-6.9") == (6, 9, 0)


def test_iproute2_snapshots_are_older_than_every_release():
    assert iproute2_version("ip utility, iproute2-ss200127") == (0, 0, 0)


def test_iproute2_version_unknown():
    assert iproute2_version("ip: command not found") is None


def _sysctls(tmp_path, gc_thresh3):
    (tmp_path / "gc_thresh3").write_text(f"{gc_thresh3}\n")
    return tmp_path


def test_small_topologies_need_no_neighbor_check(tmp_path):
    assert neighbor_limits(50, 10_000, tmp_path) == []


def test_neighbor_limits_large_enough(tmp_path):
    assert neighbor_limits(500, 3000, _sysctls(tmp_path, 131072)) == []


def test_neighbor_limits_too_low(tmp_path):
    [problem] = neighbor_limits(500, 3000, _sysctls(tmp_path, 1024))
    assert "6000 neighbor entries" in problem
    assert "gc_thresh3 = 1024" in problem
    assert RAISE_NEIGHBOR_LIMITS in problem


def test_neighbor_limits_unreadable_in_a_network_namespace(tmp_path):
    [problem] = neighbor_limits(500, 3000, tmp_path / "missing")
    assert "can't be read" in problem
    assert RAISE_NEIGHBOR_LIMITS in problem
