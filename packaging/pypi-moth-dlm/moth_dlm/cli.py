"""Console entry point for the Moth Download Manager CLI."""

import os
import platform
import shutil
import subprocess
import sys
from pathlib import Path


def _platform_dir() -> str:
    machine = platform.machine().lower()
    if machine in ("amd64", "x86_64"):
        arch = "x64"
    elif machine in ("arm64", "aarch64"):
        arch = "arm64"
    else:
        arch = machine or "unknown"
    return f"{sys.platform}-{arch}"


def find_binary() -> str | None:
    """MOTH_BINARY, then a staged binary, then `moth` on PATH."""
    override = os.environ.get("MOTH_BINARY")
    if override:
        return override
    exe = "moth.exe" if os.name == "nt" else "moth"
    staged = Path(__file__).parent / "native" / _platform_dir() / exe
    if staged.is_file():
        return str(staged)
    return shutil.which("moth")


def main() -> int:
    binary = find_binary()
    if binary is None:
        print(
            "moth: the Moth CLI binary was not found. Install Moth Download "
            "Manager or set MOTH_BINARY to the moth executable.",
            file=sys.stderr,
        )
        return 127
    return subprocess.call([binary, *sys.argv[1:]])


if __name__ == "__main__":
    raise SystemExit(main())
