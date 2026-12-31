#!/usr/bin/env python3
"""Start the packaged app and require that all its data is beside it.

Usage: python scripts/test-portable-data.py target/package/windows/flectar-mail.exe

The app starts from another working folder with a fresh profile. Its
databases, caches and log must appear in `data` beside the program, and
nothing in the user's application data folders. The profile is removed
afterwards. Windows only.
"""
import os
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

READY_SECONDS = 180
SETTLE_SECONDS = 5


def main(binary):
    binary = Path(binary).resolve()
    data = binary.with_name("data")
    usual = [Path(os.environ[name]) / "flectar-mail" for name in ("APPDATA", "LOCALAPPDATA")]
    for path in [data, *usual]:
        if path.exists():
            sys.exit(f"FAIL: {path} is already there")
    expected = [data / name for name in ("flectar-mail.db", "keyring.json", "cache/tmp", "logs/flectar-mail.log")]
    process = subprocess.Popen(
        [binary], cwd=tempfile.gettempdir(),
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    try:
        deadline = time.monotonic() + READY_SECONDS
        while missing := [path for path in expected if not path.exists()]:
            if process.poll() is not None:
                sys.exit(f"FAIL: the app exited with {process.returncode}")
            if time.monotonic() > deadline:
                sys.exit(f"FAIL: missing {', '.join(map(str, missing))}")
            time.sleep(0.5)
        time.sleep(SETTLE_SECONDS)
        if process.poll() is not None:
            sys.exit(f"FAIL: the app exited with {process.returncode}")
        if stray := [str(path) for path in usual if path.exists()]:
            sys.exit(f"FAIL: the app also wrote to {', '.join(stray)}")
        print("Data beside the program:", ", ".join(sorted(path.name for path in data.iterdir())))
    finally:
        if process.poll() is None:
            process.kill()
        process.wait()
        for _ in range(10):
            shutil.rmtree(data, ignore_errors=True)
            if not data.exists():
                break
            time.sleep(0.5)


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    main(sys.argv[1])
