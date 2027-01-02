#!/usr/bin/env python3
"""Read the Rust channel from a release checkout's rust-toolchain.toml."""

import argparse
import re
import tomllib
from pathlib import Path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("path", type=Path)
    args = parser.parse_args()

    with args.path.open("rb") as f:
        channel = tomllib.load(f)["toolchain"]["channel"]
    # Historical release tags predate the numeric pin.
    if not isinstance(channel, str) or not re.fullmatch(
        r"stable|[0-9]+\.[0-9]+\.[0-9]+", channel
    ):
        raise SystemExit(f"::error::Unexpected release toolchain {channel!r}")
    print(channel)


if __name__ == "__main__":
    main()
