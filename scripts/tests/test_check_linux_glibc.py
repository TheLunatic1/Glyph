"""Tests for scripts/check_linux_glibc.py, on small ELF files made here."""

from __future__ import annotations

from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / "check_linux_glibc.py"
sys.path.insert(0, str(SCRIPT.parent))

import check_linux_glibc as check  # noqa: E402


def elf(*libraries: list[tuple[str, bool]]) -> bytes:
    """An ELF file whose version table lists (version name, is weak) per library."""
    strings = b"\0"
    need = b""
    for at, versions in enumerate(libraries):
        aux = b""
        for n, (name, weak) in enumerate(versions):
            last = n == len(versions) - 1
            aux += struct.pack("<IHHII", 0, 2 if weak else 0, n + 2, len(strings), 0 if last else 16)
            strings += name.encode() + b"\0"
        following = 0 if at == len(libraries) - 1 else 16 + len(aux)
        need += struct.pack("<HHIII", 1, len(versions), 0, 16, following) + aux
    need_at, strings_at = 64, 64 + len(need)
    table_at = strings_at + len(strings)

    def section(kind: int, offset: int, size: int, link: int, info: int) -> bytes:
        return struct.pack("<IIQQQQIIQQ", 0, kind, 0, 0, offset, size, link, info, 1, 0)

    header = bytearray(64)
    header[:6] = b"\x7fELF\x02\x01"
    struct.pack_into("<Q", header, 0x28, table_at)
    struct.pack_into("<HH", header, 0x3A, 64, 3)
    return (
        bytes(header) + need + strings
        + section(0, 0, 0, 0, 0)
        + section(check.SHT_GNU_VERNEED, need_at, len(need), 2, len(libraries))
        + section(3, strings_at, len(strings), 0, 0)
    )


class GlibcNeededTests(unittest.TestCase):
    def test_takes_the_newest_across_libraries(self) -> None:
        data = elf([("GLIBC_2.2.5", False), ("GLIBC_2.35", False)], [("GCC_3.0", False)], [("GLIBC_2.9", False)])
        self.assertEqual(check.glibc_needed(data), (2, 35))

    def test_weak_versions_do_not_count(self) -> None:
        self.assertEqual(check.glibc_needed(elf([("GLIBC_2.34", False), ("GLIBC_2.39", True)])), (2, 34))

    def test_rejects_files_it_cannot_judge(self) -> None:
        for data in (b"#!/bin/sh\n", elf([("GCC_3.0", False)]), elf()[:64] + b"\0" * 200):
            with self.assertRaises((ValueError, struct.error)):
                check.glibc_needed(data)


class CommandTests(unittest.TestCase):
    def run_on(self, limit: str, data: bytes) -> subprocess.CompletedProcess[str]:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "program"
            path.write_bytes(data)
            return subprocess.run(
                [sys.executable, "-B", str(SCRIPT), "--max", limit, str(path)], capture_output=True, text=True, check=False
            )

    def test_passes_at_the_limit_and_fails_above_it(self) -> None:
        self.assertEqual(self.run_on("2.35", elf([("GLIBC_2.35", False)])).returncode, 0)
        res = self.run_on("2.35", elf([("GLIBC_2.43", False)]))
        self.assertEqual(res.returncode, 1)
        self.assertIn("needs glibc 2.43", res.stdout)

    def test_fails_on_an_unreadable_file(self) -> None:
        self.assertEqual(self.run_on("2.35", b"nonsense").returncode, 1)


if __name__ == "__main__":
    unittest.main()
