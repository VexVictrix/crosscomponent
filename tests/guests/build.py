#!/usr/bin/env python3
"""Rebuild the guest components used by the browser tests.

Works on Linux, macOS and Windows. Requires Python 3.8+ and
`rustup target add wasm32-wasip2`.

    python tests/guests/build.py            # hello, sleeper, greeter
    python tests/guests/build.py --big      # also the large timing guest
    python tests/guests/build.py greeter    # only the named guests
"""

import argparse
import shutil
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
FIXTURES = HERE.parent / "fixtures"
TARGET = "wasm32-wasip2"

# Committed fixtures, needed by the browser tests.
DEFAULT_GUESTS = ["hello", "sleeper", "greeter"]
# Not committed (1.8 MB, slow to build); only the `compile-timing` test uses it.
OPTIONAL_GUESTS = ["big"]


def build(guest: str) -> None:
    crate = HERE / guest
    if not (crate / "Cargo.toml").is_file():
        sys.exit(f"error: no guest crate at {crate}")
    print(f"building {guest}...", flush=True)
    subprocess.run(
        ["cargo", "build", "--release", "--target", TARGET],
        cwd=crate,
        check=True,
    )
    built = crate / "target" / TARGET / "release" / f"{guest}.wasm"
    out = FIXTURES / f"{guest}_wasip2.wasm"
    shutil.copyfile(built, out)
    print(f"wrote {out.relative_to(HERE.parent.parent).as_posix()} "
          f"({out.stat().st_size // 1024} KB)")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    known = DEFAULT_GUESTS + OPTIONAL_GUESTS
    parser.add_argument("guests", nargs="*", metavar="GUEST",
                        help=f"guests to build: {', '.join(known)} "
                             "(default: all committed ones)")
    parser.add_argument("--big", action="store_true",
                        help="also build the large guest for the compile-timing test")
    args = parser.parse_args()
    for g in args.guests:
        if g not in known:
            parser.error(f"unknown guest {g!r} (expected one of: {', '.join(known)})")

    if shutil.which("cargo") is None:
        sys.exit("error: cargo not found on PATH")

    guests = args.guests or list(DEFAULT_GUESTS)
    if args.big and "big" not in guests:
        guests.append("big")

    FIXTURES.mkdir(parents=True, exist_ok=True)
    try:
        for g in guests:
            build(g)
    except subprocess.CalledProcessError as e:
        sys.exit(f"error: cargo failed with exit code {e.returncode}")


if __name__ == "__main__":
    main()
