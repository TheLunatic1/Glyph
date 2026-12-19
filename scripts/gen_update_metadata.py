#!/usr/bin/env python3
"""Generate electron-updater YAML manifests and SHA-256 checksum files for Glyph releases."""

from __future__ import annotations

import argparse
import base64
from datetime import datetime, timezone
import hashlib
from pathlib import Path
import sys


def file_hashes(path: Path) -> tuple[str, str, int]:
    """Return (base64_sha512, hex_sha256, size_bytes) streamed in 1 MiB chunks."""
    h512 = hashlib.sha512()
    h256 = hashlib.sha256()
    size = 0
    with path.open("rb") as f:
        while chunk := f.read(1024 * 1024):
            h512.update(chunk)
            h256.update(chunk)
            size += len(chunk)
    return base64.b64encode(h512.digest()).decode("ascii"), h256.hexdigest(), size


def build_manifest(
    version: str,
    primary: Path,
    extras: list[Path],
    notes_path: Path | None,
) -> str:
    """Format an electron-updater compatible latest*.yml manifest."""
    entries = []
    for item in [primary, *extras]:
        sha512_b64, _, size = file_hashes(item)
        entries.append((item.name, sha512_b64, size))

    primary_name, primary_sha512, _ = entries[0]
    release_date = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.000Z")

    lines = [
        f"version: {version}",
        "files:",
    ]
    for name, sha512_b64, size in entries:
        lines.extend(
            [
                f"  - url: {name}",
                f"    sha512: {sha512_b64}",
                f"    size: {size}",
            ]
        )
    lines.extend(
        [
            f"path: {primary_name}",
            f"sha512: {primary_sha512}",
        ]
    )

    if notes_path and notes_path.is_file():
        notes_raw = notes_path.read_text(encoding="utf-8").replace("\r\n", "\n").strip("\n")
        if notes_raw:
            lines.append("releaseNotes: |")
            for note_line in notes_raw.split("\n"):
                lines.append(f"  {note_line}" if note_line else "")

    lines.append(f"releaseDate: '{release_date}'")
    return "\n".join(lines) + "\n"


def build_sha256sums(paths: list[Path]) -> str:
    """Format standard two-space `<sha256>  <filename>` lines sorted by basename."""
    names = [p.name for p in paths]
    duplicates = sorted({n for n in names if names.count(n) > 1})
    if duplicates:
        # Two files with one basename would give SHA256SUMS.txt two different
        # digests for the same asset name, and clients take the first match.
        raise ValueError(f"duplicate file names in checksum list: {', '.join(duplicates)}")
    rows = []
    for p in sorted(paths, key=lambda x: x.name):
        _, sha256_hex, _ = file_hashes(p)
        rows.append(f"{sha256_hex}  {p.name}")
    return "\n".join(rows) + ("\n" if rows else "")


def extract_version_notes(notes_text: str, version: str) -> str | None:
    """Return the `## v<version> ...` section of a cumulative notes file, or None if absent.

    The section runs from its `## ` heading to the next `## ` heading. A trailing
    `---` separator and surrounding blank lines are dropped.
    """
    wanted = version.lstrip("vV")
    section: list[str] | None = None
    for line in notes_text.replace("\r\n", "\n").split("\n"):
        if line.startswith("## "):
            if section is not None:
                break
            words = line[3:].split()
            if words and words[0].lstrip("vV") == wanted:
                section = [line]
            continue
        if section is not None:
            section.append(line)
    if section is None:
        return None
    while section and section[-1].strip() in ("", "---"):
        section.pop()
    return "\n".join(section) + "\n"


def add_linux_requirement(body: str, glibc: str, zerotier_glibc: str) -> str:
    """Insert a line saying what the Linux files need, below the `## ` heading.

    The website reads the first `glibc <number>` in this line (website/public/site.js).
    """
    line = (
        f"**Linux:** the desktop app and command line need glibc {glibc} or newer. "
        f"Built-in ZeroTier needs glibc {zerotier_glibc} or newer. `ldd --version` shows yours."
    )
    heading, _, rest = body.partition("\n")
    if not heading.startswith("## "):
        return f"{line}\n\n{body}"
    return f"{heading}\n\n{line}\n\n{rest.lstrip(chr(10))}"


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--manifest", type=Path, help="Output path for latest*.yml")
    parser.add_argument("--version", default="3.0.0", help="Semantic version without leading v")
    parser.add_argument("--primary", type=Path, help="Primary update asset path")
    parser.add_argument("--extra", type=Path, action="append", default=[], help="Additional asset")
    parser.add_argument("--notes", type=Path, help="Markdown release notes file")
    parser.add_argument("--sha256-out", type=Path, help="Output path for SHA-256 summary file")
    parser.add_argument("--sha256-files", type=Path, nargs="*", default=[], help="Files to hash")
    parser.add_argument(
        "--release-body-out",
        type=Path,
        help="Write only the --version section of --notes here (for the GitHub release body)",
    )
    parser.add_argument("--linux-glibc", help="glibc the Linux programs need; stated in the release body")
    parser.add_argument("--linux-zerotier-glibc", help="glibc the embedded libzt needs")
    args = parser.parse_args()

    if bool(args.linux_glibc) != bool(args.linux_zerotier_glibc):
        parser.error("--linux-glibc and --linux-zerotier-glibc go together")

    if args.release_body_out:
        if not args.notes or not args.notes.is_file():
            parser.error("--notes must name an existing file when --release-body-out is specified")
        notes_text = args.notes.read_text(encoding="utf-8")
        body = extract_version_notes(notes_text, args.version)
        if body is None:
            # A release should not fail on a notes-formatting slip; say so and use the whole file.
            print(
                f"warning: no '## v{args.version.lstrip('vV')}' section in {args.notes}; using the whole file",
                file=sys.stderr,
            )
            body = notes_text.replace("\r\n", "\n")
        if args.linux_glibc:
            body = add_linux_requirement(body, args.linux_glibc, args.linux_zerotier_glibc)
        args.release_body_out.parent.mkdir(parents=True, exist_ok=True)
        args.release_body_out.write_text(body, encoding="utf-8", newline="\n")

    if args.manifest:
        if not args.primary:
            parser.error("--primary is required when --manifest is specified")
        manifest_text = build_manifest(
            version=args.version.lstrip("vV"),
            primary=args.primary,
            extras=args.extra,
            notes_path=args.notes,
        )
        args.manifest.parent.mkdir(parents=True, exist_ok=True)
        args.manifest.write_text(manifest_text, encoding="utf-8", newline="\n")

    if args.sha256_out:
        sums_text = build_sha256sums(args.sha256_files)
        args.sha256_out.parent.mkdir(parents=True, exist_ok=True)
        args.sha256_out.write_text(sums_text, encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
