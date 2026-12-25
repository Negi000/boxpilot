# hakokeel

[![ci](https://github.com/Negi000/hakokeel/actions/workflows/ci.yml/badge.svg)](https://github.com/Negi000/hakokeel/actions/workflows/ci.yml)
[![release](https://img.shields.io/github/v/release/Negi000/hakokeel)](https://github.com/Negi000/hakokeel/releases)
[![license](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

English | [日本語](README.md)

**No Docker. No systemd. One 3.7 MB Rust binary for rootless supervision, HTTPS exposure, and a minimal Docker-free Supabase-compatible core.**

An **early-stage (`v0.6.3`)** tool built for personal projects, restricted Linux sandboxes (Altare, Pterodactyl panels, `proot -0` containers), and small VPS instances.
Named from **`hako` (箱 / box) + `keel`** — the backbone that keeps a small box steady (formerly `boxpilot`).

![hakokeel TUI demo](docs/demo.svg)

> Field report (Japanese): [Running Supabase Core and Hermes on an Altare sandbox](docs/field-report-01-altare.md)
> (no Docker/systemd, `proot` environment, observing since 2026-12-25)

## Key Features
- **Single static binary (`musl`)**: Zero runtime dependencies (`v0.6.3`: ~`3.7 MB` on `x86_64`). Keeps `panic = "unwind"` in release builds so a panic in one task cannot abort the supervisor daemon.
- **Resilient rootless supervisor**: Works without `systemd` or cgroup write access (including `proot -0`). Includes exponential backoff, `max_restarts` limit transitioning to `failed` (not auto-restarted on unrelated reloads), runtime TCP health checks (`health_port`), graceful `SIGTERM` cleanup of surviving grandchildren (1s grace before `SIGKILL`), 5 MiB log rotation, a basic `systemctl` shim, and **full process-tree PSS/RSS memory accounting (`MEM(TREE)`)**.
- **Minimal Docker-free Supabase-compatible core**: `hakokeel supabase up` launches **PostgreSQL (+ `pgvector`) + PostgREST (`/rest/v1`) + Supabase Auth (`/auth/v1`) + Kong-compatible API gateway** with CSPRNG-generated HS256 keys and automatic free-port fallback.
- **Single-port reverse proxy**: HTTP/1.1, SSE, WebSocket upgrades, and static file serving (MIME detection, traversal/dotfile/symlink-escape guards, CRLF-safe redirects).
- **Zero-extra-port HTTPS exposure**: `hakokeel tunnel start` fetches a CA bundle and SHA-256-verified `cloudflared` even on bare images without `curl` or `ca-certificates`.
- **Real-time TUI dashboard & self-update**: `hakokeel top` (`ui` / `dash`) displays cgroup v2 working-set memory & reclaimable cache breakdown, CPU limits, OOM kills, throttling, services, proxy/tunnel state, and live logs (`--once` snapshot for non-TTY use). Includes a header update badge and `U` key / `hakokeel update` for SHA-256-verified atomic self-updates.

## Supabase Compatibility Scope (Important)

This is a **minimal subset** of Supabase, not a drop-in replacement for the full self-hosted Docker stack.

| Component | Status | Notes |
| :--- | :---: | :--- |
| PostgreSQL 16 (+ `pgvector`) | ✅ | Auto-install via `apt-get` on **Debian/Ubuntu only**. Pre-installed binaries on Alpine / Fedora / Rocky are auto-discovered. |
| PostgREST (`/rest/v1`) | ✅ | Static binary fetched with SHA-256 verification |
| Supabase Auth / GoTrue (`/auth/v1`) | ✅ | Binary & migrations fetched automatically; autoconfirm & anonymous sign-in OFF by default |
| HS256 JWT (`anon` / `service_role`) | ✅ | Static JWT pair (Kong-compatible `apikey` check + Bearer injection) |
| New API key format (`sb_publishable_*`, etc.) | ❌ | Not supported |
| Storage | ❌ | Not supported |
| Realtime | ❌ | Not supported |
| Edge Functions | ❌ | Not supported |
| Studio (web UI) | ❌ | Not supported (use `hakokeel supabase sql`) |

## Comparison

| Tool | No systemd | No Docker | Built-in Proxy / Tunnel | Supabase-compat core | Best fit |
| :--- | :---: | :---: | :---: | :---: | :--- |
| **hakokeel** | ✅ | ✅ | ✅ | ✅ (minimal) | All-in-one supervision in restricted sandboxes & small VPSes |
| `systemd` | ❌ | ✅ | ❌ | ❌ | Standard Linux host service management |
| `supervisord` / `pm2` | ✅ | ✅ | ❌ | ❌ | Process supervision only |
| Docker Compose + official Supabase | — | ❌ | △ | ✅ (full) | Production / full Supabase feature set |
| PocketBase | ✅ | ✅ | ❌ (built-in TLS) | ❌ (custom SQLite API) | Lightweight single-binary BaaS |

## When NOT to use hakokeel
- You need **full production Supabase** (Storage, Realtime, Edge Functions, Studio, or `sb_publishable_*` keys).
- You run multi-node or high-availability production clusters (use Docker / Kubernetes).
- You need Windows or macOS support (Linux `x86_64` / `aarch64` `musl` only).
- You require a battle-tested, long-lived project (`v0.6.3` is early-stage solo-maintained OSS).

## Install

```bash
# Prebuilt binary with SHA-256 verification (x86_64 / aarch64 Linux musl)
curl -fsSL https://raw.githubusercontent.com/Negi000/hakokeel/main/install.sh | sh
```

Or build from source:

```bash
cargo build --release --target x86_64-unknown-linux-musl
```

## Quickstart

```bash
# Diagnose OS, cgroup limits, proot/Landlock support, and listening ports
hakokeel doctor

# Launch minimal Docker-free Supabase-compatible core
# (Debian/Ubuntu auto-installs PostgreSQL; Alpine/Fedora/Rocky require pre-installing postgresql first)
hakokeel supabase up
# For dev/demo signup without SMTP:
# HAKOKEEL_AUTOCONFIRM=1 hakokeel supabase up
hakokeel supabase status
hakokeel supabase keys --env
hakokeel supabase sql "CREATE TABLE public.scores (id serial PRIMARY KEY, player text, score int);"
hakokeel supabase down           # keeps data and keys (--purge deletes everything)

# Real-time TUI dashboard (use ssh -t over SSH)
hakokeel top
hakokeel top --once

# Supervise a service (defaults: max_restarts=10, runtime health check every 10s)
hakokeel run my-ai --health-port 19001 --max-restarts 10 --health-check-interval-secs 10 --wait-ready -- ./start-ai.sh

# Single-port reverse proxy (binds 127.0.0.1:18080 by default)
hakokeel proxy route /game --static-dir ./dist-game
hakokeel proxy route /ai --upstream 127.0.0.1:19001
hakokeel proxy status

# Expose via Cloudflare Tunnel
hakokeel tunnel start
# or: hakokeel tunnel start --token <CLOUDFLARE_TUNNEL_TOKEN>
hakokeel tunnel status
hakokeel tunnel stop

# Built-in HTTP/HTTPS client (no curl/wget/ca-certificates required)
hakokeel fetch https://example.com -o index.html

# Inspect / manage services
hakokeel status
hakokeel logs my-ai -n 50
hakokeel stop my-ai
hakokeel rm my-ai

# Check for or install the latest release (SHA-256 verified; keeps running services alive by default)
hakokeel update --check
hakokeel update                # atomic binary replacement only
hakokeel update --restart      # replace and restart daemon
# Opt out of interactive TUI update check: HAKOKEEL_NO_UPDATE_CHECK=1
```

## Security

See [SECURITY.md](SECURITY.md) for the threat model and best-effort solo-maintainer disclosure policy.

- Proxy defaults to `127.0.0.1:18080` (explicit `--listen 0.0.0.0:18080` required to expose externally).
- Hop-by-hop header stripping, WebSocket-only upgrades, 10s / 64 KiB / 100-header limits, 1024 connection cap, upstream timeouts, constant-time API key compare, `?apikey=` rejected outside WebSocket, loopback-only XFF trust, dotfile/symlink-escape blocking, CRLF-safe redirects.
- State dir `0700`; config, secrets, logs, and IPC socket `0600` (`umask 0o177`); IPC 1 MiB / 10s cap and `SO_PEERCRED` UID check (with `proot -0` real-UID compatibility).
- Pinned versions and embedded SHA-256 verification for PostgREST, Supabase Auth, and `cloudflared`; `TUNNEL_TOKEN` passed via env var.
- Supabase autoconfirm & anonymous sign-ins OFF by default; no default `anon` table grants.

## Contributing & License

Contributions are welcome — see [CONTRIBUTING.md](CONTRIBUTING.md).

Dual-licensed under [MIT](LICENSE-MIT) OR [Apache-2.0](LICENSE-APACHE).
