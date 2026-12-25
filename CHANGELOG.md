# Changelog

## 0.6.0 — security hardening
- Proxy: hop-by-hop stripping, WebSocket-only upgrades, header/connection limits & timeouts, constant-time API-key check, no `?apikey=` outside WebSocket, XFF spoof protection, static symlink/dotfile guard, default listen 127.0.0.1.
- IPC: request size cap + timeout, peer-uid check, umask-safe socket bind; 0700 state dir, 0600 config/logs.
- Supply chain: pinned + SHA-256-verified downloads (PostgREST, Supabase Auth, cloudflared).
- Supabase: autoconfirm/anonymous off by default, no default anon grants.

## 0.5.0 — Docker-free Supabase core · 0.4.0 TUI · 0.3.0 proxy/tunnel · 0.2.0 supervisor · 0.1.0 doctor
