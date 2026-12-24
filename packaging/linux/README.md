# Linux packages

`nfpm.yaml` describes the package `glyph-ssh`. For each release, `release.yml` builds it as
`.deb`, `.rpm` and pacman package and adds the three files to the release. Then
`linux-repo.yml` puts them into signed package repositories on GitHub Pages
(<https://thelunatic1.github.io/Glyph/>). Only the newest version is kept there.

Users add the repository once and install Glyph like any other package:

```bash
curl -fsSL https://glyph.nratlabs.com/linux | sudo sh   # website/public/linux
sudo apt install glyph-ssh           # Ubuntu, Debian, Mint
sudo dnf install glyph-ssh           # Fedora
sudo zypper install glyph-ssh        # openSUSE
sudo pacman -Syu glyph-ssh           # Arch, Manjaro
```

## Set up once

```powershell
powershell -ExecutionPolicy Bypass -File packaging\linux\new-signing-key.ps1
```

This creates the signing key, stores it as the repository secret `LINUX_REPO_GPG_KEY` and
turns on GitHub Pages (Source: GitHub Actions). Keep a private copy of the key file. If the
key is lost or replaced, everyone has to run the setup command again. If it leaks, someone
who can also change the files on GitHub Pages could publish a false update.

## If publishing the repository fails

The release itself is not affected. Fix the cause, then run **Linux package repository**
under **Actions** on GitHub.

## What is checked

The setup script fetches the public key over HTTPS. After that, apt, dnf, zypper and pacman
refuse package lists the key did not sign, and packages whose checksum differs from the list.
The `.deb` and `.rpm` files carry no signature of their own.
