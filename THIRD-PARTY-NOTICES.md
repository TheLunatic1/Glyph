# Third-Party Notices

Glyph itself is licensed under the Apache License 2.0 (see [`LICENSE`](LICENSE) and [`NOTICE`](NOTICE)). Glyph's binaries and this repository also contain the third-party components listed here, each under its own licence.

This file is maintained by hand and is **not complete**: it covers the components that are committed to this repository or embedded as prebuilt or separately built binaries. It does not yet list the several hundred Rust crates compiled into the binaries (see [Rust crates](#rust-crates)). Nothing here is legal advice.

## ZeroTier `libzt` (optional built-in ZeroTier support)

- **What:** `libzt`, ZeroTier's socket library, which contains the ZeroTier network virtualization engine. C++.
- **Upstream:** <https://github.com/zerotier/libzt>
- **Copyright:** (c) 2013-2021 ZeroTier, Inc.
- **Where it is in Glyph:** a prebuilt Windows DLL is committed at `assets/libzt/win-x64/libzt.dll` and embedded in Windows builds. For macOS and Linux releases the library is built in the release workflow from upstream commit `a6f6886a` (tag `1.8.10`) and embedded. It is loaded at runtime only when a ZeroTier feature is used. Details, hashes and what is unknown about the Windows binary are in [`assets/libzt/PROVENANCE.md`](assets/libzt/PROVENANCE.md).
- **Licence:** the licence text distributed with this component is ZeroTier's **Business Source License 1.1**, reproduced in full at [`assets/libzt/LICENSE-LIBZT.txt`](assets/libzt/LICENSE-LIBZT.txt). That text must accompany every copy of the library.

What that licence text says, in its own terms:

- It "is not an Open Source license".
- Its Additional Use Grant permits use provided the work is not, among other things, linked or included "in a commercial or for-profit application or other product not distributed under an Open Source Initiative (OSI) compliant license". Glyph is distributed under Apache-2.0.
- It names a **Change Date of 2026-01-01** and a **Change License of Apache License version 2.0**, and states that on the Change Date, or the fourth anniversary of the first public distribution of a specific version, whichever comes first, the licensor grants rights under the Change License.

That Change Date has passed. Because the exact upstream version of the committed Windows binary is unrecorded, this repository cannot itself demonstrate which licence terms apply to that specific build; check the upstream repository for the version you rely on. ZeroTier and the ZeroTier logo are trademarks of ZeroTier, Inc.; the licence grants no trademark rights.

### Third-party code inside `libzt`

`libzt` statically links other projects. The following were identified from strings in the committed Windows binary; the list may be incomplete, and the authoritative notices are the licence files in the `ext/` directories of the upstream `libzt` and ZeroTierOne source trees.

| Component | Licence | Copyright |
|---|---|---|
| lwIP (TCP/IP stack) | BSD 3-Clause | Copyright (c) 2001-2004 Swedish Institute of Computer Science |
| libnatpmp | BSD 3-Clause | Thomas Bernard |
| MiniUPnPc | BSD 3-Clause | Thomas Bernard |
| LZ4 | BSD 2-Clause | Yann Collet |

lwIP licence notice:

```
Copyright (c) 2001-2004 Swedish Institute of Computer Science.
All rights reserved.

Redistribution and use in source and binary forms, with or without modification,
are permitted provided that the following conditions are met:

1. Redistributions of source code must retain the above copyright notice,
   this list of conditions and the following disclaimer.
2. Redistributions in binary form must reproduce the above copyright notice,
   this list of conditions and the following disclaimer in the documentation
   and/or other materials provided with the distribution.
3. The name of the author may not be used to endorse or promote products
   derived from this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE AUTHOR ``AS IS'' AND ANY EXPRESS OR IMPLIED
WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF
MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT
SHALL THE AUTHOR BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL,
EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT
OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS
INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN
CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING
IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY
OF SUCH DAMAGE.
```

The full notices for libnatpmp, MiniUPnPc and LZ4 are not reproduced here yet; they are in the upstream source trees named above.

## IBM Plex Sans and IBM Plex Mono (fonts)

- **What:** the seven TrueType files in [`assets/fonts/`](assets/fonts/), embedded in the desktop app.
- **Upstream:** <https://github.com/IBM/plex>
- **Copyright:** the font files state "Copyright 2018 IBM Corp. All rights reserved." IBM Plex is a trademark of IBM Corp.
- **Licence:** SIL Open Font License, Version 1.1, as stated in the font files themselves: "This Font Software is licensed under the SIL Open Font License, Version 1.1. This license is available with a FAQ at: http://scripts.sil.org/OFL". The fonts are used unmodified. The licence text is not yet committed alongside the fonts.
- **Website:** [`website/public/fonts/`](website/public/fonts/) holds unmodified WOFF2 files of the same families from IBM's `@ibm/plex-sans` 2.0.0 and `@ibm/plex-mono` 2.5.0 packages, with the licence text. They are not part of the app.

## Lucide icons

- **What:** the Lucide icon font, compiled in through the [`lucide-icons`](https://crates.io/crates/lucide-icons) crate (declared licence: `MIT AND ISC`). It is not stored in this repository.
- **Upstream:** <https://github.com/lucide-icons/lucide> and <https://github.com/WhySoBad/lucide-icons-rs>
- **Licence:** Lucide is distributed under the ISC License; icons that Lucide inherited from the Feather project are under the MIT License. The licence texts are in the upstream repositories.

## Operating-system logos fetched at runtime

When a server's operating system has no built-in icon, Glyph downloads one from the [Devicon](https://github.com/devicons/devicon) project through the jsDelivr CDN and caches it locally. Devicon is MIT-licensed; the logos themselves are trademarks of their respective owners. These files are not part of the repository or the binaries.

## Rust crates

The binaries are built from the crates pinned in [`Cargo.lock`](Cargo.lock), almost all under the MIT, Apache-2.0, BSD or ISC licences. Their individual copyright notices are not reproduced in this file. You can list every crate and its declared licence with:

```bash
cargo tree --workspace --prefix none --format '{p} {l}' | sort -u
```

One crate worth naming because it is not pure Rust: [`ring`](https://github.com/briansmith/ring) (cryptographic primitives used for SSH and TLS) contains C and assembly code derived from BoringSSL and OpenSSL, under the licences described in its own `LICENSE` file.
