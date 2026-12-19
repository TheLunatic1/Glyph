"""Prepares the site's files. Render runs this on every deploy.

public/code.json       lines per crate and per file, and number of tests, counted
                       from crates/
public/releases.json   the copy of the release list used when a visitor's browser
                       cannot reach GitHub; kept as it is if GitHub does not answer
public/*.html          scripts and styles get a ?v= made from their content, so a
                       browser never uses an old copy with a new page

    python website/update-release.py            asks GitHub
    python website/update-release.py file.json  uses a saved answer instead
"""

import hashlib
import json
import pathlib
import re
import sys
import urllib.request

URL = "https://api.github.com/repos/TheLunatic1/Glyph/releases?per_page=5"
SITE = pathlib.Path(__file__).resolve().parent
OUT = SITE / "public" / "releases.json"


def trim(release):
    keep = ("tag_name", "html_url", "published_at", "draft", "prerelease", "body")
    out = {key: release[key] for key in keep}
    out["assets"] = [
        {key: asset.get(key) for key in ("name", "size", "digest", "browser_download_url")}
        for asset in release["assets"]
    ]
    return out


def count_code():
    lines, files, tests = {}, {}, 0
    for crate in sorted((SITE.parent / "crates").iterdir()):
        for file in sorted(crate.rglob("*.rs")):
            text = file.read_text(encoding="utf-8")
            count = text.count("\n")
            lines[crate.name] = lines.get(crate.name, 0) + count
            files.setdefault(crate.name, {})[file.relative_to(crate).as_posix()] = count
            tests += len(re.findall(r"#\[(?:tokio::)?test\b", text))
    result = json.dumps({"lines": lines, "tests": tests, "files": files}, indent=1) + "\n"
    (SITE / "public" / "code.json").write_text(result, encoding="utf-8", newline="\n")
    print(f"code.json: {sum(lines.values())} lines, {tests} tests")


def stamp_files():
    public = SITE / "public"

    def stamp(match):
        data = (public / match[1]).read_bytes().replace(b"\r\n", b"\n")
        return f'"{match[1]}?v={hashlib.sha256(data).hexdigest()[:8]}"'

    for page in public.glob("*.html"):
        old = page.read_text(encoding="utf-8")
        new = re.sub(r'"([\w-]+\.(?:js|css))(?:\?v=\w+)?"', stamp, old)
        if new != old:
            page.write_text(new, encoding="utf-8", newline="\n")
            print(f"{page.name}: new file versions")


def main():
    stamp_files()
    count_code()
    if len(sys.argv) > 1:
        answer = json.loads(pathlib.Path(sys.argv[1]).read_text(encoding="utf-8"))
    else:
        request = urllib.request.Request(URL, headers={"User-Agent": "glyph-website"})
        with urllib.request.urlopen(request, timeout=20) as reply:
            answer = json.load(reply)
    releases = [trim(r) for r in answer if not r["draft"] and not r["prerelease"]][:5]
    if not releases or not releases[0]["assets"]:
        raise SystemExit("GitHub returned no usable release; keeping the old file")
    # The page shows notes for the newest version only.
    for release in releases[1:]:
        release["body"] = ""
    text = json.dumps(releases, indent=1) + "\n"
    OUT.write_text(text, encoding="utf-8", newline="\n")
    print(f"releases.json: {releases[0]['tag_name']}")


if __name__ == "__main__":
    main()
