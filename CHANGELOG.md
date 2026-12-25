# Changelog

## 0.6.3 — process-tree memory, cgroup working-set stats & SHA-256 self-update
- Process-tree memory: `read_rss_bytes` now scans `/proc` to aggregate the full descendant + process-group tree (including `setsid` grandchildren), preferring kernel PSS from `smaps_rollup` to avoid double-counting shared pages (e.g. Postgres workers). Refreshed client-side in `status`, `supabase status`, `systemctl status`, and `top` for seamless compatibility with older running daemons; table column labeled `MEM(TREE)`.
- cgroup v2 memory clarity: `doctor` and `top` now parse `/sys/fs/cgroup/memory.stat` to report working set (`current - inactive_file`) alongside `anon` and reclaimable `cache` instead of misleading raw page-cache totals.
- Update detection & self-update: added `src/update.rs`, `hakokeel update` (`--check`, `--json`, `--version`, `--restart`, `--force`), 6h cached startup check in interactive `hakokeel top` (`HAKOKEEL_NO_UPDATE_CHECK=1` to opt out), yellow header update badge, and `U` key background self-update. Verifies `.sha256` + `--version` smoke test and atomically replaces the canonical executable without interrupting running services unless `--restart` is passed.
- `install.sh`: atomic same-directory staging rename to prevent `ETXTBSY` when upgrading a running host.

## 0.6.2 — project renamed to hakokeel
- Renamed crate, binary, GitHub repository, config directory (`~/.hakokeel`), config/socket filenames (`hakokeel.toml`, `hakokeel.sock`), health endpoint (`/__hakokeel/health`), PG paths (`/var/lib/hakokeel`, `/tmp/hakokeel-pg*`), tunnel service (`hakokeel-tunnel`), and env vars (`HAKOKEEL_*`) from `boxpilot` to `hakokeel`.
- Upgrade compatibility: `install-shims` cleanly replaces a legacy `/usr/local/bin/systemctl -> boxpilot` symlink, and `autostart` strips legacy `# >>> boxpilot autostart >>>` blocks from `~/.profile`.

## 0.6.1 — supervisor resilience & honest scope
- Daemon survival: restored `panic = "unwind"` in release builds so a task panic cannot abort the supervisor daemon; eliminated all non-test `.unwrap()` / `.expect()` calls across `src/*.rs` (including CRLF-safe `redirect_response`).
- Supervisor resilience: added exponential backoff (`max_restart_delay_ms`), `max_restarts` limit transitioning to `failed` state (not auto-started by unrelated reloads; `--max-restarts` CLI flag), `stable_window_secs` reset, runtime TCP health-port monitoring (`--health-check-interval-secs`), and `failed` reporting in TUI and `systemctl` shim.
- Process cleanup: replaced immediate post-exit `SIGKILL` with graceful grandchild `SIGTERM` (1s wait) before escalating to `SIGKILL`, using group-only signaling after `child.wait()`.
- Supabase portability: dynamic localhost port fallback (`pick_available_port`) instead of fixed ports; multi-distro PostgreSQL binary discovery (Debian/Ubuntu, Fedora/Rocky/RHEL, Alpine, and `PATH`) with distro-specific install hints; documented why `PgLayout::resolve` intentionally uses userspace `geteuid()` under `proot -0`.
- Tests: added unit tests for backoff, redirect CRLF rejection, port fallback, and multi-distro PG discovery, plus integration tests for crash-loop `failed` state, runtime health-port restart, and graceful grandchild `SIGTERM`.
- Docs: clarified early-stage status, Supabase Core scope & missing features, auto-install distro limits, comparison table, "when not to use", and best-effort security response.

## 0.6.0 — security hardening
- Proxy: hop-by-hop stripping, WebSocket-only upgrades, header/connection limits & timeouts, constant-time API-key check, no `?apikey=` outside WebSocket, XFF spoof protection, static symlink/dotfile guard, default listen 127.0.0.1.
- IPC: request size cap + timeout, peer-uid check, umask-safe socket bind; 0700 state dir, 0600 config/logs.
- Supply chain: pinned + SHA-256-verified downloads (PostgREST, Supabase Auth, cloudflared).
- Supabase: autoconfirm/anonymous off by default, no default anon grants.

## 0.5.0 — Docker-free Supabase core · 0.4.0 TUI · 0.3.0 proxy/tunnel · 0.2.0 supervisor · 0.1.0 doctor
