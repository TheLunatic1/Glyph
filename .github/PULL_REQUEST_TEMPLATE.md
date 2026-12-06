## Description
Please include a summary of the change and which issue is fixed. Please also include relevant motivation and context.

Fixes # (issue)

## Type of change
Please delete options that are not relevant.

- [ ] Bug fix (non-breaking change which fixes an issue)
- [ ] New feature (non-breaking change which adds functionality)
- [ ] Breaking change (fix or feature that would cause existing functionality to not work as expected)
- [ ] This change requires a documentation update

## Checklist:
- [ ] My code follows the style guidelines of this project
- [ ] I have performed a self-review of my own code
- [ ] I have commented my code, particularly in hard-to-understand areas
- [ ] My changes generate no new warnings
- [ ] `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace` pass locally
- [ ] I added tests for new behaviour, including failure paths
- [ ] Changes to the vault, key file, `.glyph` or sync formats still read the old format, with a test
- [ ] User-visible changes have a line under `## Unreleased` in `RELEASE_NOTES.md`, and `README.md` / `docs/MCP.md` are updated where needed
- [ ] I did not change the `version` in `Cargo.toml`
