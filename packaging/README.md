# Package manager files

Source copies of the files that other package managers read. Changing them here
publishes nothing: each one has to be copied to the place in the table.

| Folder | Goes to | Users install with |
|---|---|---|
| `winget/` | Pull request to `microsoft/winget-pkgs`, in `manifests/t/TheLunatic1/Glyph/<version>/` | `winget install TheLunatic1.Glyph` |
| `scoop/` | Repository `TheLunatic1/scoop-glyph` | `scoop bucket add glyph https://github.com/TheLunatic1/scoop-glyph`, then `scoop install glyph/glyph` |
| `homebrew/` | Repository `TheLunatic1/homebrew-glyph` | `brew install --cask thelunatic1/glyph/glyph` |
| `aur/glyph-ssh-bin/` | `ssh://aur@aur.archlinux.org/glyph-ssh-bin.git` | `yay -S glyph-ssh-bin` |

The AUR names `glyph` and `glyph-bin` belong to an unrelated program.

## For a new release

Wait until the release is public, then take the checksums from its `SHA256SUMS.txt`.

- **winget:** change the version in all three files, and `InstallerUrl`,
  `InstallerSha256` (`Glyph-Setup-<version>.exe`), `ReleaseDate` and
  `ReleaseNotesUrl`. Check with `winget validate --manifest packaging\winget`.
- **Scoop:** change `version`, `url` and `hash` (`…-windows-x64.zip`). Scoop's
  `bin/checkver.ps1 -App glyph -Dir <bucket folder> -Update` does this by itself.
- **Homebrew:** change `version` and `sha256` (`…-macos-universal.zip`).
- **AUR:** change `pkgver` and the first `sha256sums` entry (`…-linux-x64.tar.gz`),
  set `pkgrel` back to 1, then run `makepkg --printsrcinfo > .SRCINFO`.

## Glyph's own updater

- In an AUR install it refuses, because `/usr/bin` is not writable, and says to
  update Glyph the way it was installed.
- In a Scoop install it can replace the files; Scoop then shows the older version
  until its next `scoop update glyph`.
- The Homebrew cask is marked `auto_updates`, and the winget package uses the same
  installer as the updater.
