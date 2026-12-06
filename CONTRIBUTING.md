# Contributing to Glyph

Thank you for contributing to **Glyph**!

## Development Prerequisites

- **A current stable Rust toolchain (2021 edition)** via [rustup.rs](https://rustup.rs). CI uses the latest stable release; no minimum version is declared.
- **Linux only (Debian / Ubuntu):**
  ```bash
  sudo apt-get update && sudo apt-get install -y \
    libx11-dev libxkbcommon-dev libwayland-dev libgtk-3-dev libxdo-dev \
    libasound2-dev libdbus-1-dev libxcursor-dev libxi-dev libxinerama-dev \
    libxrandr-dev libvulkan-dev libfontconfig1-dev pkg-config
  ```
- Optional, to run the same dependency checks as CI: [`cargo-deny`](https://github.com/EmbarkStudios/cargo-deny).

## Local Setup & Workflow

1. Clone the repository:
   ```bash
   git clone https://github.com/TheLunatic1/Glyph.git
   cd Glyph
   ```
2. Format the code (CI fails on unformatted code):
   ```bash
   cargo fmt --all
   ```
3. Run lint checks (CI enforces zero warnings):
   ```bash
   cargo clippy --workspace --all-targets -- -D warnings
   ```
4. Run the full unit and loopback E2E test suite:
   ```bash
   cargo test --workspace
   ```
5. If you changed dependencies, run `cargo deny check`. If you changed `scripts/`, run `bash scripts/tests/test_install.sh` and `python3 -B -m unittest discover -s scripts/tests -p "test_*.py"`.
6. Launch the desktop app from source:
   ```bash
   cargo run -p glyph-desktop
   ```

## Guidelines

- Do not add OpenSSL, `aws-lc`, `cmake`, `nasm-rs` or `libudev` crates to the dependency tree; CI and `deny.toml` reject them, so a plain `cargo build` keeps working without CMake or NASM. (The project is not pure Rust: `ring` compiles C and assembly, and the optional ZeroTier support loads the C++ `libzt` library. See the README's "Native (non-Rust) components".)
- Do not commit prebuilt native binaries. The one existing exception is documented in [`assets/libzt/PROVENANCE.md`](assets/libzt/PROVENANCE.md), and its SHA-256 is checked by the build and by CI.
- Add or update unit/E2E tests in the matching crate (`glyph-core`, `glyph-terminal`, `glyph-vnc`, `glyph-api`, `glyph-mcp`, `glyph-cli`, `glyph-desktop`) for any new behavior or MCP route. Failure paths (bad input, timeouts, refused connections) need tests as much as the happy path.
- The vault file, the vault key file, `.glyph` exports and sync snapshots are user data. A change to any of these formats must still read the old format and include a test that proves it.
- A new loopback API route must be listed as a read or a write route in `glyph-api` so the agent access levels apply to it.
- Update [`README.md`](README.md) and [`docs/MCP.md`](docs/MCP.md) when adding MCP tools or user-facing configuration changes, and add a line to the `## Unreleased` section of [`RELEASE_NOTES.md`](RELEASE_NOTES.md) for anything a user will notice. Keep claims checkable: describe what the code does, not how good it is, and do not describe unfinished work as done.
- Do not change the `version` in `Cargo.toml` in a pull request; a version change on `main` publishes a release.
- Report security problems privately as described in [`SECURITY.md`](SECURITY.md), not in a public issue or pull request.

## License

By contributing you agree that your contribution is licensed under the [Apache License 2.0](LICENSE), as section 5 of that licence describes.
