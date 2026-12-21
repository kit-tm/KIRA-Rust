import subprocess

from ns_emu.netns.errors import NetnsError


def run_command(
    args: list[str], check: bool = True, stdin: str | None = None
) -> subprocess.CompletedProcess:
    """Runs the command in the namespace of the calling thread, with `stdin`.

    Raises NetnsError with the command's error output if it fails and `check` is set.
    """
    proc = subprocess.run(
        args, input=stdin, text=True, capture_output=True, check=False
    )
    if check and proc.returncode != 0:
        raise NetnsError(f"{' '.join(args)} failed: {proc.stderr.strip()}")
    return proc
