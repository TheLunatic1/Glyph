#!/usr/bin/env bash
# Glyph installer for Linux and macOS.
#
# Everything below is a function definition; nothing runs until `main "$@"` on
# the last line. A download that is cut off part-way through `curl ... | bash`
# therefore does nothing instead of running half a script.
set -euo pipefail

REPO="TheLunatic1/Glyph"
INSTALL_DIR="${GLYPH_INSTALL_DIR:-$HOME/.local/bin}"
MODE="cli"
VERSION=""
UNINSTALL=0
MODIFY_PATH=1
SKIP_CHECKSUM=0

OS=""
ARCH=""
BASE_URL=""
SUMS_FILE=""
# Not `local`: the EXIT trap runs after main() has returned.
WORK_DIR=""
APP_STAGING=""

usage() {
  cat <<'EOF'
Glyph Terminal Installer & Manager (Linux / macOS)

Usage:
  curl -fsSL https://raw.githubusercontent.com/TheLunatic1/Glyph/main/scripts/install.sh | bash
  curl -fsSL https://raw.githubusercontent.com/TheLunatic1/Glyph/main/scripts/install.sh | bash -s -- [OPTIONS]

Options:
  --cli              Install headless terminal CLI & TUI (`glyph-cli` / `glyph`) only (default, zero GUI deps)
  --desktop          Install Desktop GUI (`glyph-desktop`), MCP server (`glyph-mcp`), and CLI (`glyph-cli`)
  --appimage         On Linux, install `Glyph.AppImage` + desktop launcher alongside `glyph-cli`
  --all              Same as `--desktop`
  --version <tag>    Install a specific release tag (e.g. v3.0.3) instead of latest
  --dir <path>       Target install directory (default: ~/.local/bin)
  --uninstall        Remove installed Glyph binaries and desktop shortcuts
  --no-modify-path   Do not append PATH export to shell rc files
  --insecure-skip-checksum
                     Install even if SHA256SUMS.txt cannot be fetched or does not list
                     the download. Not recommended: the download is then unchecked.
  -h, --help         Show this help message

Every download is compared with the SHA256SUMS.txt of the same GitHub release and
the install stops if they differ or the checksum cannot be found. That detects a
corrupted or truncated download. It does not prove who built the release.
EOF
}

log() {
  printf '[glyph] %s\n' "$*"
}

fail() {
  printf '[glyph] ERROR: %s\n' "$*" >&2
  exit 1
}

cleanup() {
  if [ -n "$WORK_DIR" ]; then
    rm -rf "$WORK_DIR"
  fi
  if [ -n "$APP_STAGING" ]; then
    rm -rf "$APP_STAGING"
  fi
}

parse_args() {
  while [ $# -gt 0 ]; do
    case "$1" in
      --cli)
        MODE="cli"
        shift
        ;;
      --desktop|--all)
        MODE="desktop"
        shift
        ;;
      --appimage)
        MODE="appimage"
        shift
        ;;
      --version)
        [ $# -ge 2 ] || fail "--version requires a value"
        VERSION="$2"
        shift 2
        ;;
      --dir)
        [ $# -ge 2 ] || fail "--dir requires a value"
        INSTALL_DIR="$2"
        shift 2
        ;;
      --uninstall)
        UNINSTALL=1
        shift
        ;;
      --no-modify-path)
        MODIFY_PATH=0
        shift
        ;;
      --insecure-skip-checksum)
        SKIP_CHECKSUM=1
        shift
        ;;
      -h|--help)
        usage
        exit 0
        ;;
      *)
        echo "Unknown option: $1" >&2
        usage >&2
        exit 1
        ;;
    esac
  done
}

fetch_text() {
  local url="$1"
  if command -v curl >/dev/null 2>&1; then
    curl --proto '=https' --proto-redir '=https' --tlsv1.2 -fsSL -H "User-Agent: Glyph-Installer" "$url"
  elif command -v wget >/dev/null 2>&1; then
    wget -qO- "$url"
  else
    fail "Either curl or wget is required."
  fi
}

download_file() {
  local url="$1"
  local dest="$2"
  if command -v curl >/dev/null 2>&1; then
    curl --proto '=https' --proto-redir '=https' --tlsv1.2 -fL --progress-bar -H "User-Agent: Glyph-Installer" "$url" -o "$dest"
  elif command -v wget >/dev/null 2>&1; then
    wget -q --show-progress "$url" -O "$dest"
  else
    fail "Either curl or wget is required."
  fi
}

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    fail "Neither sha256sum nor shasum is installed to verify download integrity."
  fi
}

# Prints the digest listed for exactly `asset_name` (an optional leading `*` and
# any directory part of the listed name are ignored). Prints nothing if absent.
expected_sha256() {
  local asset_name="$1"
  local sums_file="$2"
  awk -v want="$asset_name" '
    {
      name = $2
      sub(/^\*/, "", name)
      sub(/^.*\//, "", name)
      sub(/\r$/, "", name)
      if (name == want) { print tolower($1); exit }
    }' "$sums_file"
}

fetch_checksums() {
  SUMS_FILE="$WORK_DIR/SHA256SUMS.txt"
  if download_file "$BASE_URL/SHA256SUMS.txt" "$SUMS_FILE" && [ -s "$SUMS_FILE" ]; then
    return 0
  fi
  rm -f "$SUMS_FILE"
  if [ "$SKIP_CHECKSUM" -eq 1 ]; then
    log "WARNING: SHA256SUMS.txt could not be fetched; continuing unchecked because --insecure-skip-checksum was given."
    return 0
  fi
  fail "Could not fetch $BASE_URL/SHA256SUMS.txt, so downloads cannot be checked. Nothing was installed. Check the release tag and your connection (or pass --insecure-skip-checksum to install unchecked)."
}

verify_sha256() {
  local file_path="$1"
  local asset_name="$2"
  local expected=""
  local actual=""

  if [ -f "$SUMS_FILE" ]; then
    expected="$(expected_sha256 "$asset_name" "$SUMS_FILE")"
  fi
  if ! printf '%s' "$expected" | grep -Eq '^[0-9a-f]{64}$'; then
    if [ "$SKIP_CHECKSUM" -eq 1 ]; then
      log "WARNING: no checksum available for $asset_name; installing it unchecked (--insecure-skip-checksum)."
      return 0
    fi
    fail "SHA256SUMS.txt has no valid checksum for $asset_name. Nothing was installed from it."
  fi

  actual="$(sha256_of "$file_path" | tr '[:upper:]' '[:lower:]')"
  if [ "$actual" != "$expected" ]; then
    fail "SHA-256 mismatch for $asset_name (expected $expected, got $actual). The download is corrupt or has been altered; nothing was installed from it."
  fi
  log "SHA-256 matches SHA256SUMS.txt ($asset_name): $actual"
}

download_verified() {
  local asset="$1"
  local dest="$2"
  download_file "$BASE_URL/$asset" "$dest" || fail "Download failed: $BASE_URL/$asset"
  verify_sha256 "$dest" "$asset"
}

# True when `path` is a symlink that points at a glyph-cli binary, i.e. the
# `glyph` shortcut this installer creates.
is_glyph_alias() {
  local path="$1"
  local target=""
  [ -L "$path" ] || return 1
  target="$(readlink "$path" 2>/dev/null || true)"
  case "$target" in
    glyph-cli|*/glyph-cli) return 0 ;;
  esac
  return 1
}

# Creates or refreshes the short `glyph` command. An existing file or an
# unrelated symlink of that name belongs to something else and is left alone.
link_glyph_alias() {
  local target="$1"
  local alias_path="$INSTALL_DIR/glyph"
  if is_glyph_alias "$alias_path" || { [ ! -e "$alias_path" ] && [ ! -L "$alias_path" ]; }; then
    ln -sf "$target" "$alias_path"
    log "Linked $alias_path -> $target"
  else
    log "Left $alias_path alone: it already exists and is not Glyph's shortcut. Use \`glyph-cli\` instead."
  fi
}

register_linux_desktop_entry() {
  local exec_path="$1"
  local icon_src="${2:-}"
  local apps_dir="${XDG_DATA_HOME:-$HOME/.local/share}/applications"
  local icon_dir="${XDG_DATA_HOME:-$HOME/.local/share}/icons/hicolor/256x256/apps"
  mkdir -p "$apps_dir"

  local icon_name="utilities-terminal"
  if [ -n "$icon_src" ] && [ -f "$icon_src" ]; then
    mkdir -p "$icon_dir"
    cp -f "$icon_src" "$icon_dir/glyph.png"
    icon_name="glyph"
  fi

  cat > "$apps_dir/glyph.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=Glyph
Comment=SSH, SFTP, ZeroTier & Server Suite
Exec="$exec_path"
Icon=$icon_name
Categories=Utility;Development;Network;
Terminal=false
EOF
  log "Registered desktop entry: $apps_dir/glyph.desktop"
}

ensure_path_configured() {
  case ":$PATH:" in
    *":$INSTALL_DIR:"*)
      return 0
      ;;
  esac

  local path_line="export PATH=\"$INSTALL_DIR:\$PATH\""
  local rc=""
  if [ "$MODIFY_PATH" -eq 1 ]; then
    for rc in "$HOME/.bashrc" "$HOME/.zshrc"; do
      if [ -f "$rc" ]; then
        if ! grep -Fq "$INSTALL_DIR" "$rc" 2>/dev/null; then
          printf '\n# Added by Glyph installer\n%s\n' "$path_line" >> "$rc"
          log "Added $INSTALL_DIR to PATH in $rc"
        fi
      fi
    done
  fi

  log "Add $INSTALL_DIR to your current shell PATH with:"
  printf '  %s\n' "$path_line"
}

do_uninstall() {
  local removed=0
  local bin=""

  # Checked before glyph-cli is removed. Only Glyph's own shortcut is deleted;
  # an unrelated program that happens to be called `glyph` stays.
  if is_glyph_alias "$INSTALL_DIR/glyph"; then
    rm -f "$INSTALL_DIR/glyph"
    log "Removed $INSTALL_DIR/glyph"
    removed=1
  elif [ -e "$INSTALL_DIR/glyph" ] || [ -L "$INSTALL_DIR/glyph" ]; then
    log "Left $INSTALL_DIR/glyph alone: it is not Glyph's shortcut."
  fi

  for bin in glyph-cli glyph-desktop glyph-mcp Glyph.AppImage; do
    if [ -e "$INSTALL_DIR/$bin" ] || [ -L "$INSTALL_DIR/$bin" ]; then
      rm -f "$INSTALL_DIR/$bin"
      log "Removed $INSTALL_DIR/$bin"
      removed=1
    fi
  done

  local desktop_file="${XDG_DATA_HOME:-$HOME/.local/share}/applications/glyph.desktop"
  local icon_file="${XDG_DATA_HOME:-$HOME/.local/share}/icons/hicolor/256x256/apps/glyph.png"
  if [ -e "$desktop_file" ]; then
    rm -f "$desktop_file"
    log "Removed $desktop_file"
    removed=1
  fi
  if [ -e "$icon_file" ]; then
    rm -f "$icon_file"
    log "Removed $icon_file"
    removed=1
  fi

  if [ "$removed" -eq 0 ]; then
    log "No Glyph installation found in $INSTALL_DIR."
  else
    log "Uninstall complete. Vault data (if any) was preserved."
  fi
}

detect_platform() {
  local os_raw=""
  local arch_raw=""
  os_raw="$(uname -s)"
  arch_raw="$(uname -m)"

  case "$os_raw" in
    Linux) OS="linux" ;;
    Darwin) OS="macos" ;;
    *) fail "Unsupported operating system: $os_raw" ;;
  esac

  case "$arch_raw" in
    x86_64|amd64) ARCH="x64" ;;
    arm64|aarch64) ARCH="arm64" ;;
    *) fail "Unsupported CPU architecture: $arch_raw" ;;
  esac

  if [ "$OS" = "linux" ] && [ "$ARCH" != "x64" ]; then
    fail "Prebuilt Linux release binaries currently target x86_64/amd64 (detected $arch_raw)."
  fi
}

resolve_version() {
  local api_json=""
  if [ -z "$VERSION" ]; then
    log "Fetching latest Glyph release tag..."
    api_json="$(fetch_text "https://api.github.com/repos/$REPO/releases/latest")" || fail "Unable to reach the GitHub releases API."
    VERSION="$(printf '%s\n' "$api_json" | grep -m1 '"tag_name"' | sed -E 's/.*"tag_name":[[:space:]]*"([^"]+)".*/\1/' || true)"
    [ -n "$VERSION" ] || fail "Unable to resolve latest release tag from GitHub."
  else
    case "$VERSION" in
      v*) ;;
      *) VERSION="v$VERSION" ;;
    esac
  fi
  # The tag becomes part of download URLs and file names.
  if ! printf '%s' "$VERSION" | grep -Eq '^v[0-9][0-9A-Za-z.+-]*$'; then
    fail "Unexpected release tag: $VERSION"
  fi
}

install_tar_binary() {
  local asset="$1"
  local archive="$WORK_DIR/$asset"
  local stage="$WORK_DIR/stage-$asset"
  local bin=""
  local found=""
  local logo=""

  download_verified "$asset" "$archive"
  mkdir -p "$stage"
  tar -xzf "$archive" -C "$stage"
  for bin in glyph-cli glyph-desktop glyph-mcp; do
    found="$(find "$stage" -type f -name "$bin" | head -n 1 || true)"
    if [ -n "$found" ]; then
      chmod +x "$found"
      mv -f "$found" "$INSTALL_DIR/$bin"
      log "Installed $INSTALL_DIR/$bin"
    fi
  done
  if [ -x "$INSTALL_DIR/glyph-cli" ]; then
    link_glyph_alias "$INSTALL_DIR/glyph-cli"
  fi
  logo="$(find "$stage" -type f -name "logo.png" | head -n 1 || true)"
  if [ "$OS" = "linux" ] && [ -x "$INSTALL_DIR/glyph-desktop" ]; then
    register_linux_desktop_entry "$INSTALL_DIR/glyph-desktop" "$logo"
  fi
}

install_linux_appimage() {
  local name="Glyph-$VERSION-linux-x64.AppImage"
  local dl="$WORK_DIR/$name"
  download_verified "$name" "$dl"
  chmod +x "$dl"
  mv -f "$dl" "$INSTALL_DIR/Glyph.AppImage"
  log "Installed $INSTALL_DIR/Glyph.AppImage"
  register_linux_desktop_entry "$INSTALL_DIR/Glyph.AppImage" ""
}

install_macos_app() {
  local zip_name="Glyph-$VERSION-macos-universal.zip"
  local zip_dl="$WORK_DIR/$zip_name"
  local stage="$WORK_DIR/mac-stage"
  local app_src=""
  local app_dst="/Applications/Glyph.app"
  local app_old="/Applications/.Glyph.app.previous.$$"

  command -v ditto >/dev/null 2>&1 || fail "macOS ditto utility is required."
  [ -w "/Applications" ] || fail "/Applications is not writable; re-run with CLI mode or install with sufficient permissions."

  download_verified "$zip_name" "$zip_dl"
  mkdir -p "$stage"
  ditto -xk "$zip_dl" "$stage"
  app_src="$(find "$stage" -maxdepth 2 -name '*.app' -type d | head -n 1 || true)"
  [ -n "$app_src" ] || fail "Glyph.app not found inside $zip_name"

  # Copy next to the destination first, then swap with two renames, so a failed
  # or interrupted copy never leaves /Applications without a working Glyph.app.
  APP_STAGING="/Applications/.Glyph.app.installing.$$"
  rm -rf "$APP_STAGING"
  ditto "$app_src" "$APP_STAGING"
  xattr -dr com.apple.quarantine "$APP_STAGING" 2>/dev/null || true
  if [ -e "$app_dst" ]; then
    mv "$app_dst" "$app_old"
  fi
  if ! mv "$APP_STAGING" "$app_dst"; then
    if [ -e "$app_old" ]; then
      mv "$app_old" "$app_dst"
    fi
    fail "Could not move the new Glyph.app into /Applications; the previous version was kept."
  fi
  APP_STAGING=""
  rm -rf "$app_old"
  log "Installed $app_dst"

  if [ -x "$app_dst/Contents/MacOS/glyph-cli" ]; then
    ln -sf "$app_dst/Contents/MacOS/glyph-cli" "$INSTALL_DIR/glyph-cli"
    log "Linked $INSTALL_DIR/glyph-cli -> $app_dst/Contents/MacOS/glyph-cli"
    link_glyph_alias "$app_dst/Contents/MacOS/glyph-cli"
  fi
}

main() {
  parse_args "$@"

  if [ "$UNINSTALL" -eq 1 ]; then
    do_uninstall
    exit 0
  fi

  detect_platform
  resolve_version

  log "Installing Glyph $VERSION ($OS/$ARCH, mode=$MODE) into $INSTALL_DIR..."
  mkdir -p "$INSTALL_DIR"

  trap cleanup EXIT
  WORK_DIR="$(mktemp -d)"
  BASE_URL="https://github.com/$REPO/releases/download/$VERSION"
  fetch_checksums

  if [ "$OS" = "linux" ]; then
    case "$MODE" in
      cli)
        install_tar_binary "Glyph-$VERSION-linux-x64-cli.tar.gz"
        ;;
      desktop)
        install_tar_binary "Glyph-$VERSION-linux-x64.tar.gz"
        ;;
      appimage)
        install_tar_binary "Glyph-$VERSION-linux-x64-cli.tar.gz"
        install_linux_appimage
        ;;
    esac
  elif [ "$OS" = "macos" ]; then
    case "$MODE" in
      cli)
        install_tar_binary "Glyph-$VERSION-macos-universal-cli.tar.gz"
        ;;
      desktop|appimage)
        install_macos_app
        ;;
    esac
  fi

  ensure_path_configured
  log "Done! Launch Desktop GUI anytime with \`glyph-cli gui\`, interactive TUI with \`glyph-cli\` (or \`glyph\`), or update with \`glyph-cli update\`."
}

main "$@"
