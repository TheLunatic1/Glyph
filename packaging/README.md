# Package manager files

`aur/glyph-ssh-bin/` is the source copy of the Arch Linux (AUR) package. Changing it
here publishes nothing: the files have to be copied to
`ssh://aur@aur.archlinux.org/glyph-ssh-bin.git` and pushed there. After that, users
install it with an AUR helper, for example `yay -S glyph-ssh-bin`.

The AUR names `glyph` and `glyph-bin` belong to an unrelated program.

## For a new release

Wait until the release is public. Then, in `PKGBUILD`:

1. Change `pkgver` and set `pkgrel` back to 1.
2. Replace the first `sha256sums` entry with the checksum of
   `Glyph-v<version>-linux-x64.tar.gz` from the release's `SHA256SUMS.txt`.
3. Run `makepkg --printsrcinfo > .SRCINFO`.

## Glyph's own updater

In an AUR install it refuses, because `/usr/bin` is not writable, and says to update
Glyph the way it was installed.
