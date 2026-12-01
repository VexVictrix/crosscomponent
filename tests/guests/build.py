#!/usr/bin/env python3
"""Rebuild the guest components used by the browser tests.

Works on Linux, macOS and Windows. Requires Python 3.8+ and
`rustup target add wasm32-wasip2`.

    python tests/guests/build.py            # hello, sleeper, greeter, cat, fetcher
    python tests/guests/build.py --big      # also the large timing guest
    python tests/guests/build.py greeter    # only the named guests
    python tests/guests/build.py --wac      # only the wac compositions (needs `wac`, `wasm-tools`)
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
DEFAULT_GUESTS = ["hello", "sleeper", "greeter", "cat", "fetcher"]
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


WAC_DIR = HERE.parent / "wac"
WAC_OUT = FIXTURES / "wac"

# (output fixture, wac arguments). Inputs are tests/wac/*.wat compiled to
# tests/wac/target/.
WAC_COMPOSITIONS = [
    ("plugged", ["plug", "user.wasm", "--plug", "math.wasm"]),
    ("reexport", ["compose", "{wac}/reexport.wac",
                  "--dep", "test:math=math.wasm", "--dep", "test:user=user.wasm"]),
    ("instreexport", ["compose", "{wac}/instreexport.wac",
                      "--dep", "test:math=math.wasm", "--dep", "test:pass=pass.wasm"]),
    ("counter_plugged", ["plug", "counter_user.wasm", "--plug", "counter.wasm"]),
    ("strings8", ["plug", "app.wasm", "--plug", "greeter8.wasm"]),
    ("strings16", ["plug", "app.wasm", "--plug", "greeter16.wasm"]),
]


def build_wac() -> None:
    """Compile tests/wac/*.wat with `wasm-tools` and compose them with
    `wac`."""
    for tool, install in [("wac", "cargo install wac-cli --no-default-features"),
                          ("wasm-tools", "cargo install wasm-tools")]:
        if shutil.which(tool) is None:
            sys.exit(f"error: {tool} not found on PATH ({install})")
    work = WAC_DIR / "target"
    work.mkdir(parents=True, exist_ok=True)
    for src in sorted(WAC_DIR.glob("*.wat")):
        out = work / src.with_suffix(".wasm").name
        subprocess.run(["wasm-tools", "parse", str(src), "-o", str(out)], check=True)
    WAC_OUT.mkdir(parents=True, exist_ok=True)
    for name, args in WAC_COMPOSITIONS:
        out = WAC_OUT / f"{name}.wasm"
        args = [a.replace("{wac}", str(WAC_DIR)) for a in args]
        subprocess.run(["wac", *args, "-o", str(out)], cwd=work, check=True)
        print(f"wrote {out.relative_to(HERE.parent.parent).as_posix()}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    known = DEFAULT_GUESTS + OPTIONAL_GUESTS
    parser.add_argument("guests", nargs="*", metavar="GUEST",
                        help=f"guests to build: {', '.join(known)} "
                             "(default: all committed ones)")
    parser.add_argument("--big", action="store_true",
                        help="also build the large guest for the compile-timing test")
    parser.add_argument("--wac", action="store_true",
                        help="only rebuild the wac compositions in tests/fixtures/wac")
    args = parser.parse_args()
    for g in args.guests:
        if g not in known:
            parser.error(f"unknown guest {g!r} (expected one of: {', '.join(known)})")

    if shutil.which("cargo") is None:
        sys.exit("error: cargo not found on PATH")
    if args.wac:
        try:
            build_wac()
        except subprocess.CalledProcessError as e:
            sys.exit(f"error: command failed with exit code {e.returncode}")
        return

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
