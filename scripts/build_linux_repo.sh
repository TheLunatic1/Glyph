#!/usr/bin/env bash
# Turns the glyph-ssh packages of one release into signed package repositories for
# apt, dnf/zypper and pacman: plain files for any web server. Used by
# .github/workflows/linux-repo.yml.
#
#   scripts/build_linux_repo.sh <folder with the packages> <empty output folder>
#
# Needs apt-ftparchive (apt-utils), createrepo_c (createrepo-c), repo-add
# (pacman-package-manager, makepkg, libarchive-tools) and gpg, with exactly one secret key in $GNUPGHOME.
set -euo pipefail

IN="$1"
OUT="$2"

one() {
  local found
  found="$(find "$IN" -maxdepth 1 -type f -name "$1")"
  if [ -z "$found" ] || [ "$(printf '%s\n' "$found" | wc -l)" -ne 1 ]; then
    echo "Expected exactly one $1 in $IN, found: ${found:-none}" >&2
    exit 1
  fi
  printf '%s\n' "$found"
}
DEB="$(one 'glyph-ssh_*_amd64.deb')"
RPM="$(one 'glyph-ssh-*.x86_64.rpm')"
ARCH="$(one 'glyph-ssh-*-x86_64.pkg.tar.zst')"

KEYS="$(gpg --batch --list-secret-keys --with-colons | awk -F: '$1 == "sec" { want = 1 } $1 == "fpr" && want { print $10; want = 0 }')"
if [ -z "$KEYS" ] || [ "$(printf '%s\n' "$KEYS" | wc -l)" -ne 1 ]; then
  echo "Expected exactly one secret signing key" >&2
  exit 1
fi
sign() { gpg --batch --yes --local-user "$KEYS" --digest-algo SHA512 "$@"; }

mkdir -p "$OUT"
if [ -n "$(ls -A "$OUT")" ]; then
  echo "$OUT is not empty" >&2
  exit 1
fi
gpg --batch --armor --export "$KEYS" > "$OUT/key.asc"

# apt: the signed InRelease lists the checksum of Packages, which lists the .deb's.
mkdir -p "$OUT/deb/pool" "$OUT/deb/dists/stable/main/binary-amd64"
cp "$DEB" "$OUT/deb/pool/"
(
  cd "$OUT/deb"
  apt-ftparchive packages pool > dists/stable/main/binary-amd64/Packages
  gzip -9nk dists/stable/main/binary-amd64/Packages
  apt-ftparchive \
    -o APT::FTPArchive::Release::Origin=Glyph \
    -o APT::FTPArchive::Release::Label=Glyph \
    -o APT::FTPArchive::Release::Suite=stable \
    -o APT::FTPArchive::Release::Codename=stable \
    -o APT::FTPArchive::Release::Architectures=amd64 \
    -o APT::FTPArchive::Release::Components=main \
    release dists/stable > Release.new
  mv Release.new dists/stable/Release
  sign --clearsign --output dists/stable/InRelease dists/stable/Release
  sign --armor --detach-sign --output dists/stable/Release.gpg dists/stable/Release
)

# dnf and zypper: the signed repomd.xml covers the metadata, which holds the .rpm's
# checksum. The .rpm stays the file of the release, unsigned.
mkdir -p "$OUT/rpm"
cp "$RPM" "$OUT/rpm/"
createrepo_c --quiet "$OUT/rpm"
sign --armor --detach-sign --output "$OUT/rpm/repodata/repomd.xml.asc" "$OUT/rpm/repodata/repomd.xml"

# pacman: package and database each have a signature.
mkdir -p "$OUT/arch"
cp "$ARCH" "$OUT/arch/"
sign --detach-sign --output "$OUT/arch/$(basename "$ARCH").sig" "$OUT/arch/$(basename "$ARCH")"
repo-add --quiet "$OUT/arch/glyph-ssh.db.tar.gz" "$OUT/arch/$(basename "$ARCH")"
for f in db files; do
  # repo-add makes links; GitHub Pages serves only real files.
  rm -f "$OUT/arch/glyph-ssh.$f"
  mv "$OUT/arch/glyph-ssh.$f.tar.gz" "$OUT/arch/glyph-ssh.$f"
  sign --detach-sign --output "$OUT/arch/glyph-ssh.$f.sig" "$OUT/arch/glyph-ssh.$f"
done

cat > "$OUT/index.html" <<'HTML'
<!DOCTYPE html>
<html lang="en"><meta charset="utf-8"><title>Glyph packages for Linux</title>
<p>Package repositories of <a href="https://glyph.nratlabs.com/">Glyph</a> for apt, dnf, zypper and pacman. To add the right one to your system:</p>
<pre>curl -fsSL https://glyph.nratlabs.com/linux | sudo sh</pre>
</html>
HTML
if [ -n "$(find "$OUT" -type l)" ]; then
  echo "The output has symbolic links" >&2
  exit 1
fi
