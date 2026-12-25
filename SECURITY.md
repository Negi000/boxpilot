# Security Policy

## Reporting a vulnerability
Please report privately via GitHub **Security Advisories** ("Report a vulnerability" on the repo's Security tab). Do not open public issues for vulnerabilities. This is a solo-maintained project; vulnerability reports are reviewed on a best-effort basis.

## Threat model
- hakokeel runs as an unprivileged user; the **config file (`~/.hakokeel/hakokeel.toml`) is a trust boundary** — services run as `/bin/sh -c` commands from it. The state dir is created `0700`, config/logs/secrets `0600`, and the IPC socket `0600` with peer-uid checks.
- The reverse proxy listens on `127.0.0.1:18080` by default. Exposing it (`--listen 0.0.0.0:…` or `tunnel start`) makes **every route public**; routes without auth are your responsibility. Supabase routes require an API key.
- Proxy hardening: hop-by-hop header stripping, WebSocket-only upgrades, header read timeout, 64 KiB header cap, 1024 connection cap, upstream timeouts, constant-time API-key compare, static-file symlink/dotfile protection, `X-Forwarded-For` only trusted from loopback.
- Downloads of PostgREST, Supabase Auth and cloudflared are pinned to a version and verified against embedded SHA-256 sums. (`cacert.pem` is a rolling bundle and cannot be pinned.)
- Supabase defaults: services bind to 127.0.0.1, random secrets, email auto-confirm and anonymous sign-ins **off** (`HAKOKEEL_AUTOCONFIRM=1` to opt in), no default table grants to `anon`. Always enable RLS; avoid `SECURITY DEFINER` functions exposed in `public`.
- Out of scope: kernel/container escapes, a malicious local root user, DoS by an authenticated local user.
