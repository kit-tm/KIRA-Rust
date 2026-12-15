from kira_emu.requirements import iproute2_version


def test_iproute2_version_of_releases():
    assert iproute2_version("ip utility, iproute2-6.12.0, libbpf 1.6.3") == (6, 12, 0)
    assert iproute2_version("ip utility, iproute2-6.9") == (6, 9, 0)


def test_iproute2_snapshots_are_older_than_every_release():
    assert iproute2_version("ip utility, iproute2-ss200127") == (0, 0, 0)


def test_iproute2_version_unknown():
    assert iproute2_version("ip: command not found") is None
