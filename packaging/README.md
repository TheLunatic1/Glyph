# Packages

- `linux/`: the `glyph-ssh` package for apt, dnf, zypper and pacman, published with each
  release. See its [README](linux/README.md).
- `aur/glyph-ssh-bin/`: the Arch User Repository package. Not published yet: the AUR had
  closed the registration of new accounts in December 2026.

## AUR

Publishing means copying the files to `ssh://aur@aur.archlinux.org/glyph-ssh-bin.git` and
pushing there. The AUR names `glyph` and `glyph-bin` belong to an unrelated program.

For a new release, once it is public, change `PKGBUILD`:

1. Change `pkgver` and set `pkgrel` back to 1.
2. Replace the first `sha256sums` entry with the checksum of
   `Glyph-v<version>-linux-x64.tar.gz` from the release's `SHA256SUMS.txt`.
3. Run `makepkg --printsrcinfo > .SRCINFO`.
