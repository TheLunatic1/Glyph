#!/usr/bin/env bash
# Tests for scripts/install.sh. No network: `curl` and `uname` are replaced by
# stubs that serve a fake release from a local directory.
#
# Run: bash scripts/tests/test_install.sh
set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
INSTALL_SH="$SCRIPT_DIR/../install.sh"
TAG="v9.9.9"
CLI_ASSET="Glyph-$TAG-linux-x64-cli.tar.gz"

ROOT="$(mktemp -d)"
trap 'rm -rf "$ROOT"' EXIT

STUBS="$ROOT/stubs"
RELEASE="$ROOT/release"
mkdir -p "$STUBS" "$RELEASE"

cat > "$STUBS/curl" <<'EOF'
#!/usr/bin/env bash
# Serves $FAKE_RELEASE_DIR/<basename of URL>; exit 22 like `curl -f` on a 404.
url=""
dest=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o) dest="$2"; shift 2 ;;
    -H|--proto|--proto-redir) shift 2 ;;
    https://*) url="$1"; shift ;;
    http://*) echo "stub curl: refusing plain http: $1" >&2; exit 1 ;;
    *) shift ;;
  esac
done
case "$url" in
  */releases/latest)
    printf '{\n  "tag_name": "%s",\n  "name": "x"\n}\n' "$FAKE_LATEST_TAG"
    exit 0
    ;;
esac
src="$FAKE_RELEASE_DIR/${url##*/}"
[ -f "$src" ] || exit 22
if [ -n "$dest" ]; then cp "$src" "$dest"; else cat "$src"; fi
EOF

cat > "$STUBS/uname" <<'EOF'
#!/usr/bin/env bash
case "${1:-}" in
  -m) echo x86_64 ;;
  *) echo Linux ;;
esac
EOF
chmod +x "$STUBS/curl" "$STUBS/uname"

# A fake release: one CLI tarball and its checksum file.
mkdir -p "$ROOT/payload"
printf '#!/bin/sh\necho fake glyph-cli\n' > "$ROOT/payload/glyph-cli"
chmod +x "$ROOT/payload/glyph-cli"
tar -czf "$ROOT/good.tar.gz" -C "$ROOT/payload" .
GOOD_SHA="$(sha256sum "$ROOT/good.tar.gz" 2>/dev/null | awk '{print $1}')"
[ -n "$GOOD_SHA" ] || GOOD_SHA="$(shasum -a 256 "$ROOT/good.tar.gz" | awk '{print $1}')"

# Whether this filesystem gives real symlinks (Git Bash on Windows copies instead).
HAVE_SYMLINKS=0
ln -s "$ROOT/good.tar.gz" "$ROOT/link-probe" 2>/dev/null && [ -L "$ROOT/link-probe" ] && HAVE_SYMLINKS=1

PASSED=0
FAILED=0
CASE=""
OUT=""
STATUS=0
DEST=""

pass() { PASSED=$((PASSED + 1)); }
flunk() {
  FAILED=$((FAILED + 1))
  printf 'FAIL [%s]: %s\n' "$CASE" "$1" >&2
  printf '  exit status: %s\n  output:\n%s\n' "$STATUS" "$OUT" | sed 's/^/    /' >&2
}
check() { # check <description> <command...>
  local what="$1"
  shift
  if "$@"; then pass; else flunk "$what"; fi
}
not() { ! "$@"; }
output_has() { printf '%s' "$OUT" | grep -Fq -- "$1"; }
exists() { [ -e "$1" ]; }
failed() { [ "$STATUS" -ne 0 ]; }
succeeded() { [ "$STATUS" -eq 0 ]; }
content_is() { [ "$(cat "$1" 2>/dev/null)" = "$2" ]; }

reset_release() { # reset_release [good|nosums|unlisted|mismatch|emptysums]
  rm -rf "$RELEASE"
  mkdir -p "$RELEASE"
  cp "$ROOT/good.tar.gz" "$RELEASE/$CLI_ASSET"
  case "${1:-good}" in
    good) printf '%s  %s\n' "$GOOD_SHA" "$CLI_ASSET" > "$RELEASE/SHA256SUMS.txt" ;;
    nosums) ;;
    emptysums) : > "$RELEASE/SHA256SUMS.txt" ;;
    unlisted) printf '%s  %s\n' "$GOOD_SHA" "Glyph-$TAG-linux-x64.tar.gz" > "$RELEASE/SHA256SUMS.txt" ;;
    mismatch)
      printf '%s  %s\n' "0000000000000000000000000000000000000000000000000000000000000000" "$CLI_ASSET" \
        > "$RELEASE/SHA256SUMS.txt"
      ;;
  esac
}

new_case() {
  CASE="$1"
  DEST="$ROOT/dest-$PASSED-$FAILED-$RANDOM"
  mkdir -p "$DEST/bin" "$DEST/home"
}

run_script() { # run_script <script path> [args...]
  local script="$1"
  shift
  OUT="$(
    PATH="$STUBS:$PATH" HOME="$DEST/home" XDG_DATA_HOME="$DEST/home/.local/share" \
      FAKE_RELEASE_DIR="$RELEASE" FAKE_LATEST_TAG="$TAG" \
      bash "$script" --dir "$DEST/bin" --no-modify-path "$@" 2>&1
  )"
  STATUS=$?
}
run_install() { run_script "$INSTALL_SH" "$@"; }

# --- verified install -------------------------------------------------------
new_case "installs the latest release when the checksum matches"
reset_release good
run_install
check "exit status 0" succeeded
check "glyph-cli installed" exists "$DEST/bin/glyph-cli"
check "glyph shortcut created" exists "$DEST/bin/glyph"
check "reports the checksum match" output_has "SHA-256 matches"
if [ "$HAVE_SYMLINKS" -eq 1 ]; then
  check "glyph is a symlink" test -L "$DEST/bin/glyph"
fi

new_case "installs an explicit --version without a leading v"
reset_release good
run_install --version "${TAG#v}"
check "exit status 0" succeeded
check "glyph-cli installed" exists "$DEST/bin/glyph-cli"

# --- the `glyph` name belongs to someone else --------------------------------
new_case "does not overwrite an unrelated file named glyph"
reset_release good
printf 'not ours\n' > "$DEST/bin/glyph"
run_install
check "exit status 0" succeeded
check "glyph-cli installed" exists "$DEST/bin/glyph-cli"
check "unrelated glyph file untouched" content_is "$DEST/bin/glyph" "not ours"
check "says it left the file alone" output_has "Left $DEST/bin/glyph alone"

if [ "$HAVE_SYMLINKS" -eq 1 ]; then
  new_case "does not repoint an unrelated symlink named glyph"
  reset_release good
  printf 'other tool\n' > "$DEST/other-tool"
  ln -s "$DEST/other-tool" "$DEST/bin/glyph"
  run_install
  check "exit status 0" succeeded
  check "symlink still points at the other tool" test "$(readlink "$DEST/bin/glyph")" = "$DEST/other-tool"
  check "other tool not overwritten" content_is "$DEST/other-tool" "other tool"

  new_case "refreshes its own glyph shortcut on reinstall"
  reset_release good
  run_install
  run_install
  check "exit status 0" succeeded
  check "shortcut points at glyph-cli" test "$(readlink "$DEST/bin/glyph")" = "$DEST/bin/glyph-cli"
fi

# --- fail closed --------------------------------------------------------------
for kind in nosums emptysums unlisted mismatch; do
  new_case "refuses to install: $kind"
  reset_release "$kind"
  run_install
  check "exit status non-zero" failed
  check "glyph-cli not installed" not exists "$DEST/bin/glyph-cli"
  check "glyph shortcut not created" not exists "$DEST/bin/glyph"
done

new_case "refuses to install when the release asset is missing"
reset_release good
rm -f "$RELEASE/$CLI_ASSET"
run_install
check "exit status non-zero" failed
check "glyph-cli not installed" not exists "$DEST/bin/glyph-cli"

new_case "a mismatch is still fatal with --insecure-skip-checksum"
reset_release mismatch
run_install --insecure-skip-checksum
check "exit status non-zero" failed
check "glyph-cli not installed" not exists "$DEST/bin/glyph-cli"

new_case "--insecure-skip-checksum installs without a checksum file, loudly"
reset_release nosums
run_install --insecure-skip-checksum
check "exit status 0" succeeded
check "glyph-cli installed" exists "$DEST/bin/glyph-cli"
check "warns" output_has "WARNING"

new_case "rejects a tag that is not a version"
reset_release good
run_install --version "v1/../../evil"
check "exit status non-zero" failed
check "glyph-cli not installed" not exists "$DEST/bin/glyph-cli"

# --- truncated download of the installer itself -------------------------------
TOTAL_BYTES="$(wc -c < "$INSTALL_SH")"
TOTAL_LINES="$(wc -l < "$INSTALL_SH")"
for percent in 10 35 60 85 99; do
  new_case "installer cut off at ${percent}% does nothing"
  reset_release good
  head -c "$((TOTAL_BYTES * percent / 100))" "$INSTALL_SH" > "$ROOT/truncated.sh"
  run_script "$ROOT/truncated.sh"
  check "nothing installed" not exists "$DEST/bin/glyph-cli"
  check "install dir not created or left empty" test -z "$(ls -A "$DEST/bin" 2>/dev/null)"
done

new_case "installer missing only its last line does nothing"
reset_release good
head -n "$((TOTAL_LINES - 1))" "$INSTALL_SH" > "$ROOT/truncated.sh"
run_script "$ROOT/truncated.sh"
check "nothing installed" not exists "$DEST/bin/glyph-cli"
check "last line of the installer is the main call" test "$(tail -n 1 "$INSTALL_SH")" = 'main "$@"'

# --- uninstall ----------------------------------------------------------------
new_case "uninstall keeps an unrelated file named glyph"
reset_release good
printf 'not ours\n' > "$DEST/bin/glyph"
run_install
run_install --uninstall
check "exit status 0" succeeded
check "glyph-cli removed" not exists "$DEST/bin/glyph-cli"
check "unrelated glyph file kept" content_is "$DEST/bin/glyph" "not ours"

if [ "$HAVE_SYMLINKS" -eq 1 ]; then
  new_case "uninstall removes its own glyph shortcut"
  reset_release good
  run_install
  run_install --uninstall
  check "exit status 0" succeeded
  check "glyph-cli removed" not exists "$DEST/bin/glyph-cli"
  check "glyph shortcut removed" not test -L "$DEST/bin/glyph"
fi

printf '%s checks passed, %s failed\n' "$PASSED" "$FAILED"
[ "$FAILED" -eq 0 ]
