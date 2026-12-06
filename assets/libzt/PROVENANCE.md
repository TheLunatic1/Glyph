# Provenance of the bundled `libzt` binaries

Glyph's optional built-in ZeroTier support loads ZeroTier's `libzt` shared library (C++) at runtime. This file records where each platform's copy comes from and what is and is not known about it.

## Windows x64: `win-x64/libzt.dll` (committed, prebuilt)

This binary is committed to the repository and embedded into the Windows builds by `crates/glyph-core/build.rs`. The maintainer obtained it from ZeroTier's own `libzt` project and did not modify it. **It was not built by this project's CI, and its exact upstream version and source commit are not recorded.** What can be established from the file itself:

| Property | Value |
|---|---|
| Path | `assets/libzt/win-x64/libzt.dll` |
| Size | 968,192 bytes |
| SHA-256 | `e03f95c2acf6eedca449c7b610f2dfd4e415ea010f4ddf76b73ed31d2520cbe1` |
| Git blob | `5a7c4261b8e9d25fe8ca184f4260295514d48021` |
| Added in commit | `97280eb` (2026-12-01) |
| Format | PE32+ DLL, machine `x86-64` |
| PE link timestamp | `1638858126` = 2021-12-07 06:22:06 UTC |
| Authenticode signature | None (the PE security directory is empty) |
| Imports of note | `MSVCP140.dll`, `VCRUNTIME140.dll`, `VCRUNTIME140_1.dll` (needs the Microsoft Visual C++ runtime) |
| Embedded build paths | `D:\a\libzt\libzt\ext\lwip\src\...` |
| Version resource | None found |

What the embedded paths suggest, and what they do not prove: `D:\a\<repo>\<repo>` is the checkout layout of a GitHub Actions Windows runner for a repository named `libzt`, which is consistent with a build of <https://github.com/zerotier/libzt> made in late 2021. That is an inference. Nothing in this repository ties the file to a specific upstream release, tag or commit, and the build cannot currently be reproduced from here.

A link timestamp is written by the linker and can be set to any value, so it is evidence of age, not proof.

The SHA-256 above is enforced in three places, so the file cannot change without a visible text change: `crates/glyph-core/build.rs` fails the build if the committed file differs, and `.github/workflows/ci.yml` and `release.yml` check it as well. At runtime, Glyph writes the embedded library to its data folder before loading it, and uses that copy only if its SHA-256 equals the embedded bytes.

To check the copy you have:

```bash
sha256sum assets/libzt/win-x64/libzt.dll
```
```powershell
Get-FileHash assets\libzt\win-x64\libzt.dll -Algorithm SHA256
```

Planned replacement: build the Windows DLL in the release workflow from a pinned upstream commit, as is already done for the other platforms, and remove the committed binary.

## macOS (arm64 + x64) and Linux x64 (built in CI, not committed)

`.github/workflows/release.yml` fetches <https://github.com/zerotier/libzt> at commit `a6f6886a8c8c07249f9e5d0cae431848727fe845` (tag `1.8.10`), checks that the checked-out commit is exactly that one, builds the `zt-shared` target with CMake, and embeds the result through the `GLYPH_LIBZT_EMBED_PATH` build variable. The resulting binaries' hashes are not recorded or pinned (`GLYPH_LIBZT_EMBED_SHA256` is not set in the workflow), so these builds are not reproducibly verified.

Because the Windows binary carries a 2021 link date and the other platforms build tag `1.8.10`, the platforms may not be running the same `libzt` version.

## Source builds

A plain `cargo build` on Windows x64 embeds the committed DLL after checking its SHA-256. On other platforms nothing is embedded unless `GLYPH_LIBZT_EMBED_PATH` points at a `libzt` you built. When nothing is embedded, Glyph looks for a `libzt` file next to the executable, in `../Resources` beside it, and then in `/usr/local/lib` and `/usr/lib` (Linux) or `/opt/homebrew/lib` and `/usr/local/lib` (macOS), and loads the first one it finds without a hash check; if none is found, ZeroTier is unavailable. Setting `GLYPH_LIBZT_EMBED_SHA256` as well makes the build fail if that file's SHA-256 differs.

In release builds the `GLYPH_LIBZT_PATH` runtime override is accepted only as an absolute path, and its use is logged. Glyph no longer searches the system library path for a bare `libzt` file name; it only tries the fixed absolute locations listed above.

## Licence

See [`LICENSE-LIBZT.txt`](LICENSE-LIBZT.txt) in this directory and the ZeroTier section of [`THIRD-PARTY-NOTICES.md`](../../THIRD-PARTY-NOTICES.md).
