"""Tests for scripts/gen_update_metadata.py. Run: python -m unittest discover -s scripts/tests -p "test_*.py"."""

from __future__ import annotations

import hashlib
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / "gen_update_metadata.py"
sys.path.insert(0, str(SCRIPT.parent))

import gen_update_metadata as gum  # noqa: E402

NOTES = """## v3.0.3 — Third

> intro

### What's New
- c

---

## v3.0.2 — Second

- b

---

## v3.0.0 — First
- a
"""


class ExtractVersionNotes(unittest.TestCase):
    def test_returns_only_the_requested_section(self) -> None:
        body = gum.extract_version_notes(NOTES, "3.0.2")
        self.assertEqual(body, "## v3.0.2 — Second\n\n- b\n")

    def test_first_and_last_sections(self) -> None:
        first = gum.extract_version_notes(NOTES, "v3.0.3")
        self.assertTrue(first.startswith("## v3.0.3 — Third\n"))
        self.assertTrue(first.endswith("- c\n"))
        self.assertNotIn("v3.0.2", first)
        self.assertEqual(gum.extract_version_notes(NOTES, "3.0.0"), "## v3.0.0 — First\n- a\n")

    def test_version_must_match_exactly(self) -> None:
        self.assertIsNone(gum.extract_version_notes(NOTES, "3.0"))
        self.assertIsNone(gum.extract_version_notes(NOTES, "3.0.30"))
        self.assertIsNone(gum.extract_version_notes(NOTES, "9.9.9"))

    def test_crlf_input(self) -> None:
        body = gum.extract_version_notes(NOTES.replace("\n", "\r\n"), "3.0.2")
        self.assertEqual(body, "## v3.0.2 — Second\n\n- b\n")


class Sha256Sums(unittest.TestCase):
    def test_format_and_order(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            b = Path(tmp) / "b.bin"
            a = Path(tmp) / "a.bin"
            b.write_bytes(b"bbb")
            a.write_bytes(b"aaa")
            text = gum.build_sha256sums([b, a])
        self.assertEqual(
            text,
            f"{hashlib.sha256(b'aaa').hexdigest()}  a.bin\n{hashlib.sha256(b'bbb').hexdigest()}  b.bin\n",
        )

    def test_duplicate_basenames_are_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            one = Path(tmp) / "one" / "x.bin"
            two = Path(tmp) / "two" / "x.bin"
            for p in (one, two):
                p.parent.mkdir()
                p.write_bytes(p.parent.name.encode())
            with self.assertRaises(ValueError):
                gum.build_sha256sums([one, two])


class ReleaseBodyCli(unittest.TestCase):
    def run_script(self, *args: str) -> subprocess.CompletedProcess:
        return subprocess.run(
            [sys.executable, str(SCRIPT), *args], capture_output=True, text=True, check=False
        )

    def test_writes_version_section(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            notes = Path(tmp) / "NOTES.md"
            out = Path(tmp) / "out" / "body.md"
            notes.write_text(NOTES, encoding="utf-8")
            res = self.run_script("--version", "3.0.2", "--notes", str(notes), "--release-body-out", str(out))
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertEqual(out.read_text(encoding="utf-8"), "## v3.0.2 — Second\n\n- b\n")

    def test_states_the_linux_requirement_below_the_heading(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            notes = Path(tmp) / "NOTES.md"
            out = Path(tmp) / "body.md"
            notes.write_text(NOTES, encoding="utf-8")
            res = self.run_script(
                "--version", "3.0.2", "--notes", str(notes), "--release-body-out", str(out),
                "--linux-glibc", "2.35", "--linux-zerotier-glibc", "2.38",
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            lines = out.read_text(encoding="utf-8").split("\n")
            self.assertEqual(lines[0], "## v3.0.2 \u2014 Second")
            self.assertRegex(lines[2], r"^\*\*Linux:\*\* .*glibc 2\.35 .*glibc 2\.38 ")
            self.assertEqual(lines[3:], ["", "- b", ""])

    def test_falls_back_to_whole_file_with_a_warning(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            notes = Path(tmp) / "NOTES.md"
            out = Path(tmp) / "body.md"
            notes.write_text(NOTES, encoding="utf-8")
            res = self.run_script("--version", "4.0.0", "--notes", str(notes), "--release-body-out", str(out))
            self.assertEqual(res.returncode, 0, res.stderr)
            self.assertIn("warning", res.stderr)
            self.assertEqual(out.read_text(encoding="utf-8"), NOTES)

    def test_missing_notes_file_is_an_error(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            res = self.run_script(
                "--version", "3.0.2", "--notes", str(Path(tmp) / "nope.md"),
                "--release-body-out", str(Path(tmp) / "body.md"),
            )
            self.assertNotEqual(res.returncode, 0)


if __name__ == "__main__":
    unittest.main()
