# Contributing to hakokeel

Thank you for your interest in contributing!

## Development setup

- Rust (stable toolchain)
- `musl-tools` (for static Linux release builds)
- Optional: `cargo-audit` for dependency vulnerability checks

## Before opening a pull request

Run the same checks enforced by CI:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo audit
```

For static release verification:

```bash
cargo build --release --target x86_64-unknown-linux-musl
```

## Guidelines

- Keep changes focused and small; include unit or integration tests for behavioral or security changes.
- Preserve compatibility with restricted Linux sandboxes (no `systemd`, no Docker, `proot -0` fake root, minimal base images without `curl` or `ca-certificates`).
- Never commit secrets, keys, tokens, or generated state files.
- Report security vulnerabilities privately as described in [SECURITY.md](SECURITY.md).
- By contributing, you agree that your contributions will be licensed under the same dual license (`MIT OR Apache-2.0`).
