#!/usr/bin/env python3
"""Fail if a Linux binary needs a newer glibc than promised.

    python3 scripts/check_linux_glibc.py --max 2.35 target/release/glyph-desktop ...

A program built on a new system can ask for functions that older systems do not
have, and then it does not start there. This reads the version table of each
64-bit ELF file. References marked weak are ignored, as the loader ignores them.
"""

from __future__ import annotations

import argparse
from pathlib import Path
import re
import struct
import sys

SHT_GNU_VERNEED = 0x6FFFFFFE
VER_FLG_WEAK = 0x2


def required_versions(data: bytes) -> list[str]:
    """Return the version names (GLIBC_2.35, GCC_3.0, ...) the loader insists on."""
    if data[:6] != b"\x7fELF\x02\x01":
        raise ValueError("not a 64-bit little-endian ELF file")
    (table,) = struct.unpack_from("<Q", data, 0x28)
    entry_size, count = struct.unpack_from("<HH", data, 0x3A)

    def section(index: int) -> tuple[int, int, int, int]:
        _, kind, _, _, offset, _, link, info = struct.unpack_from("<IIQQQQII", data, table + index * entry_size)
        return kind, offset, link, info

    names = []
    found_table = False
    for index in range(count):
        kind, need, link, files = section(index)
        if kind != SHT_GNU_VERNEED:
            continue
        found_table = True
        strings = section(link)[1]
        for _ in range(files):
            _, entries, _, first, following = struct.unpack_from("<HHIII", data, need)
            aux = need + first
            for _ in range(entries):
                _, flags, _, name, next_aux = struct.unpack_from("<IHHII", data, aux)
                if not flags & VER_FLG_WEAK:
                    start = strings + name
                    names.append(data[start:data.index(b"\0", start)].decode("ascii"))
                aux += next_aux
            need += following
    if not found_table:
        raise ValueError("no version table: not a dynamically linked glibc program")
    return names


def glibc_needed(data: bytes) -> tuple[int, int]:
    """Return the newest glibc version the file insists on, as (major, minor)."""
    found = [re.fullmatch(r"GLIBC_(\d+)\.(\d+)(?:\.\d+)?", name) for name in required_versions(data)]
    versions = [(int(m[1]), int(m[2])) for m in found if m]
    if not versions:
        raise ValueError("no glibc version found")
    return max(versions)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--max", required=True, help="Newest glibc allowed, e.g. 2.35")
    parser.add_argument("files", type=Path, nargs="+")
    args = parser.parse_args()
    if not re.fullmatch(r"\d+\.\d+", args.max):
        parser.error("--max must look like 2.35")
    major, minor = args.max.split(".")
    limit = (int(major), int(minor))

    failed = False
    for path in args.files:
        try:
            needed = glibc_needed(path.read_bytes())
        except (OSError, ValueError, struct.error) as error:
            print(f"::error::{path}: {error}")
            failed = True
            continue
        print(f"{path}: needs glibc {needed[0]}.{needed[1]}")
        if needed > limit:
            print(f"::error::{path} needs glibc {needed[0]}.{needed[1]}, but releases promise {args.max}. Build on an older system.")
            failed = True
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
