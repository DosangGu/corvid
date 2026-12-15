#!/usr/bin/env python3
"""Dispatch Corvid platform tests to the current OS runner."""
from pathlib import Path
import platform
import sys

HERE = Path(__file__).resolve().parent
PLATFORMS = {
    "Linux": HERE / "linux",
    "Darwin": HERE / "macos",
    "Windows": HERE / "windows",
}


def main():
    system = platform.system()
    directory = PLATFORMS.get(system)
    if directory is None:
        raise SystemExit(f"unsupported platform {system}")
    sys.path.insert(0, str(directory))
    import run
    run.main(sys.argv[1:])


if __name__ == "__main__":
    main()
