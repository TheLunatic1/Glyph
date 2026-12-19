"""Writes public/releases.json, the copy of the release list the site uses when
a visitor's browser cannot reach GitHub. Render runs this on every deploy. If
GitHub does not answer, the existing file is kept.

    python website/update-release.py            asks GitHub
    python website/update-release.py file.json  uses a saved answer instead
"""

import json
import pathlib
import sys
import urllib.request

URL = "https://api.github.com/repos/TheLunatic1/Glyph/releases?per_page=5"
OUT = pathlib.Path(__file__).parent / "public" / "releases.json"


def trim(release):
    keep = ("tag_name", "html_url", "published_at", "draft", "prerelease", "body")
    out = {key: release[key] for key in keep}
    out["assets"] = [
        {key: asset.get(key) for key in ("name", "size", "digest", "browser_download_url")}
        for asset in release["assets"]
    ]
    return out


def main():
    if len(sys.argv) > 1:
        answer = json.loads(pathlib.Path(sys.argv[1]).read_text(encoding="utf-8"))
    else:
        request = urllib.request.Request(URL, headers={"User-Agent": "glyph-website"})
        with urllib.request.urlopen(request, timeout=20) as reply:
            answer = json.load(reply)
    releases = [trim(r) for r in answer if not r["draft"] and not r["prerelease"]]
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
