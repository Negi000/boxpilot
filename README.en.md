# boxpilot

[![ci](https://github.com/Negi000/boxpilot/actions/workflows/ci.yml/badge.svg)](https://github.com/Negi000/boxpilot/actions/workflows/ci.yml)
[![release](https://img.shields.io/github/v/release/Negi000/boxpilot)](https://github.com/Negi000/boxpilot/releases)
[![license](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

English | [日本語](README.md)

**No Docker. No systemd. One 3.3 MB Rust binary for process supervision, HTTPS exposure, and a lightweight Supabase Core.**

Built for restricted Linux sandboxes (Altare, Pterodactyl panels, `proot -0` containers) as well as regular lightweight VPS instances — bundling a rootless process supervisor, single-port reverse proxy, real-time TUI dashboard, Cloudflare Tunnel manager, and a **Docker-free Supabase Core**.

![boxpilot TUI demo](docs/demo.svg)

## Key Features
- **Single static binary (`musl`)**: Zero runtime dependencies (`v0.6.0`: ~`3.3 MB`), with built-in TLS, TUI, and `.tar.xz` extraction.
- **Docker-free Supabase Core**: `boxpilot supabase up` launches **PostgreSQL (+ `pgvector`) + PostgREST (`/rest/v1`) + Supabase Auth (`/auth/v1`) + Kong-compatible API gateway** (CORS, `apikey` validation, `Authorization` fallback injection) with freshly generated HS256 `anon` / `service_role` keys.
- **Rootless & non-PID-1 friendly**: Runs background services with auto-restart and process-group cleanup even without `systemd` or cgroup write access (including `proot -0` fake root).
- **Single-port reverse proxy**: HTTP/1.1, SSE streaming, WebSocket upgrades, and static file serving (MIME detection, path-traversal, dotfile, and symlink-escape guards).
- **Zero-extra-port HTTPS exposure**: `boxpilot tunnel start` downloads a CA bundle and SHA-256-verified `cloudflared` binary to expose your proxy via `trycloudflare.com` or a named tunnel (`--token`).
- **Real-time TUI dashboard**: `boxpilot top` (`ui` / `dash`) displays cgroup v2 memory/CPU limits, OOM kills, throttling, services, proxy/tunnel state, and live logs (`--once` snapshot for non-TTY use).
- **`systemctl` shim**: Handles basic `start`/`stop`/`restart`/`status`/`is-active`/`daemon-reload` calls for existing scripts and AI agents.

## Install

```bash
# Prebuilt binary with SHA-256 verification (x86_64 / aarch64 Linux musl)
curl -fsSL https://raw.githubusercontent.com/Negi000/boxpilot/main/install.sh | sh
```

Or build from source:

```bash
cargo build --release --target x86_64-unknown-linux-musl
```

## Quickstart

```bash
# Diagnose OS, cgroup limits, proot/Landlock support, and listening ports
boxpilot doctor

# Launch Docker-free Supabase Core (auto-confirm is OFF by default)
boxpilot supabase up
# For dev/demo signup without SMTP:
# BOXPILOT_AUTOCONFIRM=1 boxpilot supabase up
boxpilot supabase status
boxpilot supabase keys --env
boxpilot supabase sql "CREATE TABLE public.scores (id serial PRIMARY KEY, player text, score int);"
boxpilot supabase down           # keeps data and keys (--purge deletes everything)

# Real-time TUI dashboard (use ssh -t over SSH)
boxpilot top
boxpilot top --once

# Supervise a service
boxpilot run my-ai --health-port 19001 --wait-ready -- ./start-ai.sh

# Single-port reverse proxy (binds 127.0.0.1:18080 by default)
boxpilot proxy route /game --static-dir ./dist-game
boxpilot proxy route /ai --upstream 127.0.0.1:19001
boxpilot proxy status

# Expose via Cloudflare Tunnel
boxpilot tunnel start
# or: boxpilot tunnel start --token <CLOUDFLARE_TUNNEL_TOKEN>
boxpilot tunnel status
boxpilot tunnel stop

# Built-in HTTP/HTTPS client (no curl/wget/ca-certificates required)
boxpilot fetch https://example.com -o index.html

# Inspect / manage services
boxpilot status
boxpilot logs my-ai -n 50
boxpilot stop my-ai
boxpilot rm my-ai
```

## Security

See [SECURITY.md](SECURITY.md) for the full threat model and vulnerability reporting process.

- Proxy defaults to `127.0.0.1:18080` (explicit `--listen 0.0.0.0:18080` required to expose on all interfaces).
- Hop-by-hop header stripping, WebSocket-only upgrades, header read timeout, 64 KiB header cap, 1024 connection cap, upstream timeouts, constant-time API key comparison, `?apikey=` rejected outside WebSocket, loopback-only `X-Forwarded-For` trust, dotfile and symlink-escape blocking.
- State dir `0700`; config, secrets, logs, and IPC socket `0600` (bound under `umask 0o177`); IPC request size cap (1 MiB), timeout, and `SO_PEERCRED` UID check (with `proot -0` real-UID compatibility).
- Pinned versions and embedded SHA-256 verification for PostgREST, Supabase Auth, and `cloudflared`.
- Cloudflare Tunnel `--token` is passed via `TUNNEL_TOKEN` env var (never in command-line args).
- Supabase email auto-confirm and anonymous sign-ins are OFF by default, and new tables do not auto-grant permissions to `anon`.

## Supported Platforms & Limitations
- **Supported**: Linux `x86_64` and `aarch64` (static `musl` binary).
- **Supabase Core**: installs PostgreSQL via `apt-get` on Debian/Ubuntu-based environments (not bundled in the binary).
- **Not supported**: Windows, macOS.

## Contributing & License

Contributions are welcome — see [CONTRIBUTING.md](CONTRIBUTING.md).

Dual-licensed under [MIT](LICENSE-MIT) OR [Apache-2.0](LICENSE-APACHE).
