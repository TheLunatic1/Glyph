#!/usr/bin/env bash
set -euo pipefail

REPO="TheLunatic1/Glyph"
INSTALL_DIR="${GLYPH_INSTALL_DIR:-$HOME/.local/bin}"
MODE="cli"
VERSION=""
UNINSTALL=0
MODIFY_PATH=1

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
  -h, --help         Show this help message
EOF
}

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
      [ $# -ge 2 ] || { echo "Error: --version requires a value" >&2; exit 1; }
      VERSION="$2"
      shift 2
      ;;
    --dir)
      [ $# -ge 2 ] || { echo "Error: --dir requires a value" >&2; exit 1; }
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

log() {
  printf '[glyph] %s\n' "$*"
}

fail() {
  printf '[glyph] ERROR: %s\n' "$*" >&2
  exit 1
}

fetch_text() {
  local url="$1"
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL -H "User-Agent: Glyph-Installer" "$url"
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
    curl -fL --progress-bar -H "User-Agent: Glyph-Installer" "$url" -o "$dest"
  elif command -v wget >/dev/null 2>&1; then
    wget -q --show-progress "$url" -O "$dest"
  else
    fail "Either curl or wget is required."
  fi
}

verify_sha256() {
  local file_path="$1"
  local asset_name="$2"
  local sums_file="$3"
  local expected=""
  local actual=""

  expected="$(grep -E "  \*?(.*/)?${asset_name}\$" "$sums_file" | awk '{print $1}' | head -n 1 || true)"
  if [ -z "$expected" ]; then
    log "Warning: checksum for $asset_name not listed in SHA256SUMS.txt; skipping digest check."
    return 0
  fi

  if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$file_path" | awk '{print $1}')"
  elif command -v shasum >/dev/null 2>&1; then
    actual="$(shasum -a 256 "$file_path" | awk '{print $1}')"
  else
    fail "Neither sha256sum nor shasum is installed to verify download integrity."
  fi

  local actual_lc=""
  local expected_lc=""
  actual_lc="$(printf '%s' "$actual" | tr '[:upper:]' '[:lower:]')"
  expected_lc="$(printf '%s' "$expected" | tr '[:upper:]' '[:lower:]')"

  if [ "$actual_lc" != "$expected_lc" ]; then
    fail "SHA-256 verification failed for $asset_name (expected $expected, got $actual)."
  fi
  log "SHA-256 verified ($asset_name): $actual"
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
Comment=Pure-Rust SSH, SFTP, ZeroTier & Server Suite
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
  for bin in glyph-cli glyph glyph-desktop glyph-mcp Glyph.AppImage; do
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

if [ "$UNINSTALL" -eq 1 ]; then
  do_uninstall
  exit 0
fi

OS_RAW="$(uname -s)"
ARCH_RAW="$(uname -m)"

case "$OS_RAW" in
  Linux) OS="linux" ;;
  Darwin) OS="macos" ;;
  *) fail "Unsupported operating system: $OS_RAW" ;;
esac

case "$ARCH_RAW" in
  x86_64|amd64) ARCH="x64" ;;
  arm64|aarch64) ARCH="arm64" ;;
  *) fail "Unsupported CPU architecture: $ARCH_RAW" ;;
esac

if [ "$OS" = "linux" ] && [ "$ARCH" != "x64" ]; then
  fail "Prebuilt Linux release binaries currently target x86_64/amd64 (detected $ARCH_RAW)."
fi

if [ -z "$VERSION" ]; then
  log "Fetching latest Glyph release tag..."
  API_JSON="$(fetch_text "https://api.github.com/repos/$REPO/releases/latest")"
  VERSION="$(printf '%s\n' "$API_JSON" | grep -m1 '"tag_name"' | sed -E 's/.*"tag_name":[[:space:]]*"([^"]+)".*/\1/')"
  [ -n "$VERSION" ] || fail "Unable to resolve latest release tag from GitHub."
else
  case "$VERSION" in
    v*) ;;
    *) VERSION="v$VERSION" ;;
  esac
fi

log "Installing Glyph $VERSION ($OS/$ARCH, mode=$MODE) into $INSTALL_DIR..."
mkdir -p "$INSTALL_DIR"

TMPDIR="$(mktemp -d)"
trap 'rm -rf "$TMPDIR"' EXIT

BASE_URL="https://github.com/$REPO/releases/download/$VERSION"
SUMS_FILE="$TMPDIR/SHA256SUMS.txt"
download_file "$BASE_URL/SHA256SUMS.txt" "$SUMS_FILE" || true

install_tar_binary() {
  local asset="$1"
  local archive="$TMPDIR/$asset"
  download_file "$BASE_URL/$asset" "$archive"
  if [ -s "$SUMS_FILE" ]; then
    verify_sha256 "$archive" "$asset" "$SUMS_FILE"
  fi
  local stage="$TMPDIR/stage-$asset"
  mkdir -p "$stage"
  tar -xzf "$archive" -C "$stage"
  for bin in glyph-cli glyph-desktop glyph-mcp; do
    local found=""
    found="$(find "$stage" -type f -name "$bin" | head -n 1 || true)"
    if [ -n "$found" ]; then
      chmod +x "$found"
      mv -f "$found" "$INSTALL_DIR/$bin"
      log "Installed $INSTALL_DIR/$bin"
    fi
  done
  if [ -x "$INSTALL_DIR/glyph-cli" ] && { [ ! -e "$INSTALL_DIR/Glyph" ] || [ -L "$INSTALL_DIR/glyph" ]; }; then
    ln -sf "$INSTALL_DIR/glyph-cli" "$INSTALL_DIR/glyph"
    log "Linked $INSTALL_DIR/glyph -> $INSTALL_DIR/glyph-cli"
  fi
  local logo=""
  logo="$(find "$stage" -type f -name "logo.png" | head -n 1 || true)"
  if [ "$OS" = "linux" ] && [ -x "$INSTALL_DIR/glyph-desktop" ]; then
    register_linux_desktop_entry "$INSTALL_DIR/glyph-desktop" "$logo"
  fi
}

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
      APPIMAGE_NAME="Glyph-$VERSION-linux-x64.AppImage"
      APPIMAGE_DL="$TMPDIR/$APPIMAGE_NAME"
      download_file "$BASE_URL/$APPIMAGE_NAME" "$APPIMAGE_DL"
      if [ -s "$SUMS_FILE" ]; then
        verify_sha256 "$APPIMAGE_DL" "$APPIMAGE_NAME" "$SUMS_FILE"
      fi
      chmod +x "$APPIMAGE_DL"
      mv -f "$APPIMAGE_DL" "$INSTALL_DIR/Glyph.AppImage"
      log "Installed $INSTALL_DIR/Glyph.AppImage"
      register_linux_desktop_entry "$INSTALL_DIR/Glyph.AppImage" ""
      ;;
  esac
elif [ "$OS" = "macos" ]; then
  case "$MODE" in
    cli)
      install_tar_binary "Glyph-$VERSION-macos-universal-cli.tar.gz"
      ;;
    desktop|appimage)
      command -v ditto >/dev/null 2>&1 || fail "macOS ditto utility is required."
      ZIP_NAME="Glyph-$VERSION-macos-universal.zip"
      ZIP_DL="$TMPDIR/$ZIP_NAME"
      download_file "$BASE_URL/$ZIP_NAME" "$ZIP_DL"
      if [ -s "$SUMS_FILE" ]; then
        verify_sha256 "$ZIP_DL" "$ZIP_NAME" "$SUMS_FILE"
      fi
      STAGE_MAC="$TMPDIR/mac-stage"
      mkdir -p "$STAGE_MAC"
      ditto -xk "$ZIP_DL" "$STAGE_MAC"
      APP_SRC="$(find "$STAGE_MAC" -maxdepth 2 -name '*.app' -type d | head -n 1 || true)"
      [ -n "$APP_SRC" ] || fail "Glyph.app not found inside $ZIP_NAME"
      APP_DST="/Applications/Glyph.app"
      if [ -w "/Applications" ]; then
        rm -rf "$APP_DST"
        ditto "$APP_SRC" "$APP_DST"
        xattr -dr com.apple.quarantine "$APP_DST" 2>/dev/null || true
        log "Installed $APP_DST"
        if [ -x "$APP_DST/Contents/MacOS/glyph-cli" ]; then
          ln -sf "$APP_DST/Contents/MacOS/glyph-cli" "$INSTALL_DIR/glyph-cli"
          ln -sf "$APP_DST/Contents/MacOS/glyph-cli" "$INSTALL_DIR/glyph"
          log "Linked $INSTALL_DIR/glyph-cli (and glyph) -> $APP_DST/Contents/MacOS/glyph-cli"
        fi
      else
        fail "/Applications is not writable; re-run with CLI mode or install with sufficient permissions."
      fi
      ;;
  esac
fi

ensure_path_configured
log "Done! Launch Desktop GUI anytime with \`glyph-cli gui\`, interactive TUI with \`glyph-cli\` (or \`glyph\`), or update with \`glyph-cli update\`."
