use crate::config::{ProxyConfig, RouteConfig};
use crate::protocol::ProxyStatus;
use bytes::Bytes;
use http::header::{
    AUTHORIZATION, CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HOST, LOCATION, UPGRADE,
};
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode, Uri};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::{Body, Frame, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch, Mutex};
use tokio::task::JoinHandle;

type ProxyBody = BoxBody<Bytes, std::io::Error>;

const CORS_ALLOW_METHODS: &str = "GET, HEAD, PUT, PATCH, POST, DELETE, OPTIONS";
const MAX_CONNECTIONS: usize = 1024;
const MAX_HEADER_BUF: usize = 64 * 1024;
const UPSTREAM_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const UPSTREAM_RESPONSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);
const CORS_ALLOW_HEADERS: &str = "authorization, x-client-info, apikey, content-type, prefer, range, accept-profile, content-profile, x-supabase-api-version";
const CORS_EXPOSE_HEADERS: &str = "content-range, x-supabase-api-version";

#[derive(Debug, Clone, Default)]
pub struct ProxySnapshot {
    pub routes: BTreeMap<String, RouteConfig>,
    pub supabase_api_keys: Vec<String>,
}

struct ReceiverBody {
    rx: mpsc::Receiver<Result<Frame<Bytes>, std::io::Error>>,
}

impl Body for ReceiverBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        self.rx.poll_recv(cx)
    }
}

pub struct ProxyRuntime {
    enabled: bool,
    listen: String,
    listening: bool,
    last_error: Option<String>,
    snapshot_tx: watch::Sender<Arc<ProxySnapshot>>,
    stop_tx: Option<watch::Sender<bool>>,
    task: Option<JoinHandle<()>>,
}

impl ProxyRuntime {
    pub fn new() -> Self {
        let (snapshot_tx, _rx) = watch::channel(Arc::new(ProxySnapshot::default()));
        Self {
            enabled: false,
            listen: "127.0.0.1:18080".to_string(),
            listening: false,
            last_error: None,
            snapshot_tx,
            stop_tx: None,
            task: None,
        }
    }

    pub async fn apply_config(&mut self, cfg: &ProxyConfig) {
        self.enabled = cfg.enabled;
        self.snapshot_tx.send_replace(Arc::new(ProxySnapshot {
            routes: cfg.routes.clone(),
            supabase_api_keys: cfg.supabase_api_keys.clone(),
        }));

        let needs_restart = !cfg.enabled
            || self.listen != cfg.listen
            || self.task.as_ref().map(|h| h.is_finished()).unwrap_or(true);

        if !needs_restart {
            return;
        }

        self.stop().await;
        self.listen = cfg.listen.clone();
        self.last_error = None;

        if !cfg.enabled {
            return;
        }

        match TcpListener::bind(&cfg.listen).await {
            Ok(listener) => {
                let (stop_tx, stop_rx) = watch::channel(false);
                let snap_rx = self.snapshot_tx.subscribe();
                let handle = tokio::spawn(accept_loop(listener, snap_rx, stop_rx));
                self.stop_tx = Some(stop_tx);
                self.task = Some(handle);
                self.listening = true;
                self.last_error = None;
            }
            Err(e) => {
                self.listening = false;
                self.last_error = Some(format!("failed to bind {}: {}", cfg.listen, e));
            }
        }
    }

    pub async fn stop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(handle) = self.task.take() {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), handle).await;
        }
        self.listening = false;
    }

    pub fn status(&self) -> ProxyStatus {
        let listening = self.listening
            && self
                .task
                .as_ref()
                .map(|h| !h.is_finished())
                .unwrap_or(false);
        ProxyStatus {
            enabled: self.enabled,
            listening,
            listen: self.listen.clone(),
            routes: self.snapshot_tx.borrow().routes.clone(),
            last_error: self.last_error.clone(),
        }
    }
}

pub type SharedProxyRuntime = Arc<Mutex<ProxyRuntime>>;

async fn accept_loop(
    listener: TcpListener,
    snap_rx: watch::Receiver<Arc<ProxySnapshot>>,
    mut stop_rx: watch::Receiver<bool>,
) {
    let limiter = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    loop {
        tokio::select! {
            res = listener.accept() => {
                match res {
                    Ok((stream, peer_addr)) => {
                        let snap = snap_rx.borrow().clone();
                        let permit = match limiter.clone().try_acquire_owned() {
                            Ok(p) => p,
                            Err(_) => { drop(stream); continue; }
                        };
                        tokio::spawn(async move {
                            let _permit = permit;
                            let io = TokioIo::new(stream);
                            let svc = service_fn(move |req| {
                                let s = snap.clone();
                                async move { Ok::<_, std::convert::Infallible>(handle_request(req, peer_addr, s).await) }
                            });
                            let _ = hyper::server::conn::http1::Builder::new()
                                .timer(hyper_util::rt::TokioTimer::new())
                                .header_read_timeout(std::time::Duration::from_secs(10))
                                .max_buf_size(MAX_HEADER_BUF)
                                .max_headers(100)
                                .preserve_header_case(false)
                                .serve_connection(io, svc)
                                .with_upgrades()
                                .await;
                        });
                    }
                    Err(_) => {
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                }
            }
            _ = stop_rx.changed() => {
                if *stop_rx.borrow() {
                    break;
                }
            }
        }
    }
}

async fn handle_request(
    mut req: Request<Incoming>,
    peer_addr: SocketAddr,
    snap: Arc<ProxySnapshot>,
) -> Response<ProxyBody> {
    let path = req.uri().path().to_string();

    if path == "/__boxpilot/health" {
        return json_response(StatusCode::OK, r#"{"ok":true}"#);
    }

    let matched = match_route(&snap.routes, &path);
    let (prefix, route) = match matched {
        Some(pair) => pair,
        None => {
            if path == "/" {
                return html_response(StatusCode::OK, render_portal_html(&snap.routes));
            }
            return text_response(
                StatusCode::NOT_FOUND,
                format!("boxpilot proxy: no route matched '{}'\n", path),
            );
        }
    };

    // CORS preflight handling for Supabase / browser game APIs.
    if route.cors && req.method() == Method::OPTIONS {
        return cors_preflight_response();
    }

    // Kong-compatible Supabase API key validation and Authorization fallback injection.
    if route.supabase_apikey_auth && !is_open_auth_path(&path) && !snap.supabase_api_keys.is_empty()
    {
        let extracted = extract_supabase_apikey(
            req.headers(),
            if is_websocket_upgrade(&req) {
                req.uri().query()
            } else {
                None
            },
            &snap.supabase_api_keys,
        );
        match extracted {
            Some(apikey) if key_is_valid(&snap.supabase_api_keys, &apikey) => {
                if !req.headers().contains_key(AUTHORIZATION) {
                    if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {}", apikey)) {
                        req.headers_mut().insert(AUTHORIZATION, hv);
                    }
                }
            }
            _ => {
                let mut resp =
                    json_response(StatusCode::UNAUTHORIZED, r#"{"message":"Invalid API key"}"#);
                if route.cors {
                    apply_cors_headers(resp.headers_mut());
                }
                return resp;
            }
        }
    }

    let is_upgrade = is_websocket_upgrade(&req);
    if prefix != "/"
        && path == prefix
        && (route.static_dir.is_some() || route.strip_prefix)
        && (req.method() == Method::GET || req.method() == Method::HEAD)
        && !is_upgrade
        && !route.supabase_apikey_auth
    {
        let mut loc = format!("{}/", prefix);
        if let Some(q) = req.uri().query() {
            loc.push('?');
            loc.push_str(q);
        }
        let mut resp = redirect_response(StatusCode::TEMPORARY_REDIRECT, &loc);
        if route.cors {
            apply_cors_headers(resp.headers_mut());
        }
        return resp;
    }

    let mut resp = if let Some(ref static_dir) = route.static_dir {
        serve_static(req.method(), &path, prefix, Path::new(static_dir)).await
    } else if let Some(ref upstream) = route.upstream {
        proxy_upstream(req, peer_addr, prefix, upstream, route.strip_prefix).await
    } else {
        text_response(
            StatusCode::BAD_GATEWAY,
            format!(
                "boxpilot proxy: route '{}' has neither upstream nor static_dir\n",
                prefix
            ),
        )
    };

    if route.cors {
        apply_cors_headers(resp.headers_mut());
    }
    resp
}

/// Constant-time comparison against every configured key (no early exit).
pub fn key_is_valid(keys: &[String], candidate: &str) -> bool {
    let mut ok = false;
    for k in keys {
        let (a, b) = (k.as_bytes(), candidate.as_bytes());
        let mut diff = (a.len() ^ b.len()) as u8;
        for (i, x) in a.iter().enumerate() {
            diff |= x ^ b.get(i).copied().unwrap_or(0);
        }
        ok |= std::hint::black_box(diff) == 0;
    }
    ok
}

/// Remove hop-by-hop headers (RFC 9110 §7.6.1) plus anything named in `Connection`.
/// Prevents Connection-header smuggling tricks. WebSocket upgrades keep Connection/Upgrade.
pub fn strip_hop_by_hop(headers: &mut HeaderMap, keep_upgrade: bool) {
    let mut named: Vec<String> = Vec::new();
    for v in headers.get_all(CONNECTION).iter() {
        if let Ok(s) = v.to_str() {
            for tok in s.split(',') {
                let t = tok.trim().to_ascii_lowercase();
                if !t.is_empty() {
                    named.push(t);
                }
            }
        }
    }
    for n in named {
        if n == "upgrade" && keep_upgrade {
            continue;
        }
        if n == "transfer-encoding" || n == "content-length" || n == "host" {
            continue;
        }
        headers.remove(n.as_str());
    }
    for h in [
        "keep-alive",
        "proxy-connection",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
    ] {
        headers.remove(h);
    }
    if !keep_upgrade {
        headers.remove(CONNECTION);
        headers.remove(UPGRADE);
    }
}

pub fn is_open_auth_path(path: &str) -> bool {
    path.starts_with("/auth/v1/health")
        || path.starts_with("/auth/v1/verify")
        || path.starts_with("/auth/v1/callback")
        || path.starts_with("/auth/v1/authorize")
        || path.starts_with("/auth/v1/.well-known/")
}

pub fn extract_supabase_apikey(
    headers: &HeaderMap,
    query: Option<&str>,
    valid_keys: &[String],
) -> Option<String> {
    if let Some(val) = headers.get("apikey").and_then(|v| v.to_str().ok()) {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if let Some(q) = query {
        for pair in q.split('&') {
            if let Some(v) = pair.strip_prefix("apikey=") {
                let decoded = percent_decode(v);
                if !decoded.is_empty() {
                    return Some(decoded);
                }
            }
        }
    }
    if let Some(auth) = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()) {
        if let Some(tok) = auth
            .strip_prefix("Bearer ")
            .or_else(|| auth.strip_prefix("bearer "))
        {
            let trimmed = tok.trim();
            if key_is_valid(valid_keys, trimmed) {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn cors_preflight_response() -> Response<ProxyBody> {
    build_response(
        StatusCode::NO_CONTENT,
        &[
            ("access-control-allow-origin", "*"),
            ("access-control-allow-methods", CORS_ALLOW_METHODS),
            ("access-control-allow-headers", CORS_ALLOW_HEADERS),
            ("access-control-expose-headers", CORS_EXPOSE_HEADERS),
            ("access-control-max-age", "86400"),
            (CONTENT_LENGTH.as_str(), "0"),
        ],
        empty_body(),
    )
}

fn apply_cors_headers(headers: &mut HeaderMap) {
    if !headers.contains_key("access-control-allow-origin") {
        headers.insert("access-control-allow-origin", HeaderValue::from_static("*"));
    }
    if !headers.contains_key("access-control-expose-headers") {
        headers.insert(
            "access-control-expose-headers",
            HeaderValue::from_static(CORS_EXPOSE_HEADERS),
        );
    }
}

pub fn match_route<'a>(
    routes: &'a BTreeMap<String, RouteConfig>,
    path: &str,
) -> Option<(&'a str, &'a RouteConfig)> {
    let mut best: Option<(&'a str, &'a RouteConfig)> = None;
    for (prefix, route) in routes {
        let matches = if prefix == "/" {
            path.starts_with('/')
        } else if path == prefix {
            true
        } else if let Some(rest) = path.strip_prefix(prefix.as_str()) {
            rest.starts_with('/')
        } else {
            false
        };
        if matches {
            match best {
                None => best = Some((prefix.as_str(), route)),
                Some((bp, _)) if prefix.len() > bp.len() => best = Some((prefix.as_str(), route)),
                _ => {}
            }
        }
    }
    best
}

pub fn rewrite_upstream_uri(uri: &Uri, prefix: &str, strip_prefix: bool) -> String {
    let orig_path = uri.path();
    let new_path = if strip_prefix && prefix != "/" {
        let stripped = orig_path.strip_prefix(prefix).unwrap_or(orig_path);
        if stripped.is_empty() {
            "/"
        } else if stripped.starts_with('/') {
            stripped
        } else {
            return match uri.query() {
                Some(q) => format!("/{}?{}", stripped, q),
                None => format!("/{}", stripped),
            };
        }
    } else {
        orig_path
    };
    match uri.query() {
        Some(q) => format!("{}?{}", new_path, q),
        None => new_path.to_string(),
    }
}

fn is_websocket_upgrade(req: &Request<Incoming>) -> bool {
    let is_ws = req
        .headers()
        .get(UPGRADE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().eq_ignore_ascii_case("websocket"))
        .unwrap_or(false);
    if !is_ws {
        return false;
    }
    req.headers()
        .get_all(CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|s| {
            s.split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"))
        })
}

async fn proxy_upstream(
    mut req: Request<Incoming>,
    peer_addr: SocketAddr,
    prefix: &str,
    upstream: &str,
    strip_prefix: bool,
) -> Response<ProxyBody> {
    let is_upgrade = is_websocket_upgrade(&req);
    let target_pq = rewrite_upstream_uri(req.uri(), prefix, strip_prefix);
    let new_uri: Uri = match target_pq.parse() {
        Ok(u) => u,
        Err(_) => return text_response(StatusCode::BAD_REQUEST, "invalid rewritten URI\n"),
    };

    let upstream_stream =
        match tokio::time::timeout(UPSTREAM_CONNECT_TIMEOUT, TcpStream::connect(upstream))
            .await
            .unwrap_or_else(|_| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "connect timeout",
                ))
            }) {
            Ok(s) => s,
            Err(e) => {
                return text_response(
                    StatusCode::BAD_GATEWAY,
                    format!("boxpilot proxy: upstream {} unreachable: {}\n", upstream, e),
                );
            }
        };

    let io = TokioIo::new(upstream_stream);
    let (mut sender, conn) = match hyper::client::conn::http1::handshake(io).await {
        Ok(pair) => pair,
        Err(e) => {
            return text_response(
                StatusCode::BAD_GATEWAY,
                format!(
                    "boxpilot proxy: handshake failed with {}: {}\n",
                    upstream, e
                ),
            );
        }
    };

    let orig_host = req
        .headers()
        .get(HOST)
        .cloned()
        .and_then(|v| v.to_str().ok().map(|s| s.to_string()));

    if is_upgrade {
        tokio::spawn(async move {
            let _ = conn.with_upgrades().await;
        });
    } else {
        tokio::spawn(async move {
            let _ = conn.await;
        });
    }

    if is_upgrade {
        let client_upgrade = hyper::upgrade::on(&mut req);
        let (mut parts, body) = req.into_parts();
        parts.uri = new_uri;
        strip_hop_by_hop(&mut parts.headers, true);
        set_forwarded_headers(&mut parts.headers, prefix, orig_host.as_deref(), peer_addr);
        let out_req = Request::from_parts(parts, body);

        let mut upstream_res = match send_timed(&mut sender, out_req).await {
            Ok(r) => r,
            Err(e) => {
                return text_response(
                    StatusCode::BAD_GATEWAY,
                    format!("boxpilot proxy: upstream upgrade failed: {}\n", e),
                );
            }
        };

        if upstream_res.status() == StatusCode::SWITCHING_PROTOCOLS {
            let upstream_upgrade = hyper::upgrade::on(&mut upstream_res);
            tokio::spawn(async move {
                if let (Ok(client_io), Ok(upstream_io)) =
                    tokio::join!(client_upgrade, upstream_upgrade)
                {
                    let mut c = TokioIo::new(client_io);
                    let mut u = TokioIo::new(upstream_io);
                    let _ = tokio::io::copy_bidirectional(&mut c, &mut u).await;
                }
            });
        }

        let (res_parts, res_body) = upstream_res.into_parts();
        let boxed = res_body.map_err(std::io::Error::other).boxed();
        Response::from_parts(res_parts, boxed)
    } else {
        let (mut parts, body) = req.into_parts();
        parts.uri = new_uri;
        strip_hop_by_hop(&mut parts.headers, false);
        set_forwarded_headers(&mut parts.headers, prefix, orig_host.as_deref(), peer_addr);
        if !parts.headers.contains_key(HOST) {
            if let Ok(hv) = HeaderValue::from_str(upstream) {
                parts.headers.insert(HOST, hv);
            }
        }
        let out_req = Request::from_parts(parts, body);

        match send_timed(&mut sender, out_req).await {
            Ok(res) if res.status() == StatusCode::SWITCHING_PROTOCOLS => {
                drop(res);
                text_response(
                    StatusCode::BAD_GATEWAY,
                    "boxpilot proxy: unexpected upgrade from upstream\n",
                )
            }
            Ok(res) => {
                let (res_parts, res_body) = res.into_parts();
                let boxed = res_body.map_err(std::io::Error::other).boxed();
                Response::from_parts(res_parts, boxed)
            }
            Err(e) => text_response(
                StatusCode::BAD_GATEWAY,
                format!("boxpilot proxy: upstream error from {}: {}\n", upstream, e),
            ),
        }
    }
}

async fn send_timed(
    sender: &mut hyper::client::conn::http1::SendRequest<Incoming>,
    req: Request<Incoming>,
) -> Result<Response<Incoming>, String> {
    match tokio::time::timeout(UPSTREAM_RESPONSE_TIMEOUT, sender.send_request(req)).await {
        Ok(Ok(r)) => Ok(r),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("upstream response timeout".to_string()),
    }
}

fn set_forwarded_headers(
    headers: &mut HeaderMap,
    prefix: &str,
    orig_host: Option<&str>,
    peer_addr: SocketAddr,
) {
    if let Ok(hv) = HeaderValue::from_str(prefix) {
        headers.insert("x-forwarded-prefix", hv);
    }
    if let Some(host) = orig_host {
        if let Ok(hv) = HeaderValue::from_str(host) {
            headers.insert("x-forwarded-host", hv);
        }
    }
    let ip_str = peer_addr.ip().to_string();
    // Only trust an inbound X-Forwarded-For from a local front (e.g. cloudflared);
    // direct remote clients cannot spoof it.
    let xff = match headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
        Some(existing) if !existing.is_empty() && peer_addr.ip().is_loopback() => {
            format!("{}, {}", existing, ip_str)
        }
        _ => ip_str,
    };
    if let Ok(hv) = HeaderValue::from_str(&xff) {
        headers.insert("x-forwarded-for", hv);
    }
}

pub fn resolve_static_path(
    root: &Path,
    req_path: &str,
    prefix: &str,
) -> Result<PathBuf, StatusCode> {
    let rel_raw = if prefix == "/" {
        req_path
    } else {
        req_path.strip_prefix(prefix).unwrap_or(req_path)
    };
    let decoded = percent_decode(rel_raw);
    if decoded.contains('\0') {
        return Err(StatusCode::BAD_REQUEST);
    }

    let trimmed = decoded.trim_start_matches('/');
    let mut target = root.to_path_buf();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(part) => {
                if part.to_string_lossy().starts_with('.') {
                    return Err(StatusCode::FORBIDDEN);
                }
                target.push(part)
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(StatusCode::FORBIDDEN);
            }
        }
    }
    Ok(target)
}

async fn serve_static(
    method: &Method,
    req_path: &str,
    prefix: &str,
    root: &Path,
) -> Response<ProxyBody> {
    if method != Method::GET && method != Method::HEAD {
        return text_response(StatusCode::METHOD_NOT_ALLOWED, "method not allowed\n");
    }

    let mut target = match resolve_static_path(root, req_path, prefix) {
        Ok(p) => p,
        Err(code) => {
            return text_response(
                code,
                if code == StatusCode::FORBIDDEN {
                    "403 Forbidden\n"
                } else {
                    "400 Bad Request\n"
                },
            );
        }
    };

    if let Ok(meta) = tokio::fs::metadata(&target).await {
        if meta.is_dir() {
            target.push("index.html");
        }
    } else {
        return text_response(StatusCode::NOT_FOUND, "404 Not Found\n");
    }

    let meta = match tokio::fs::metadata(&target).await {
        Ok(m) if m.is_file() => m,
        _ => return text_response(StatusCode::NOT_FOUND, "404 Not Found\n"),
    };

    // Symlink-escape guard: the real path must stay inside the real root.
    match (
        tokio::fs::canonicalize(root).await,
        tokio::fs::canonicalize(&target).await,
    ) {
        (Ok(r), Ok(t)) if t.starts_with(&r) => {}
        _ => return text_response(StatusCode::FORBIDDEN, "403 Forbidden\n"),
    }

    let len = meta.len();
    let mime = mime_type_for_path(&target);

    let len_str = len.to_string();
    if method == Method::HEAD {
        return build_response(
            StatusCode::OK,
            &[
                (CONTENT_TYPE.as_str(), mime),
                (CONTENT_LENGTH.as_str(), &len_str),
            ],
            empty_body(),
        );
    }

    let mut file = match tokio::fs::File::open(&target).await {
        Ok(f) => f,
        Err(_) => return text_response(StatusCode::NOT_FOUND, "404 Not Found\n"),
    };

    let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(4);
    tokio::spawn(async move {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match file.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    let chunk = Bytes::copy_from_slice(&buf[..n]);
                    if tx.send(Ok(Frame::data(chunk))).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                    break;
                }
            }
        }
    });

    build_response(
        StatusCode::OK,
        &[
            (CONTENT_TYPE.as_str(), mime),
            (CONTENT_LENGTH.as_str(), &len_str),
            ("x-content-type-options", "nosniff"),
        ],
        ReceiverBody { rx }.boxed(),
    )
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn mime_type_for_path(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("html") | Some("htm") => "text/html; charset=utf-8",
        Some("js") | Some("mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json",
        Some("wasm") => "application/wasm",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("ico") => "image/x-icon",
        Some("txt") | Some("md") => "text/plain; charset=utf-8",
        Some("xml") => "application/xml",
        Some("mp3") => "audio/mpeg",
        Some("ogg") => "audio/ogg",
        Some("wav") => "audio/wav",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("pck") | Some("data") | Some("bin") => "application/octet-stream",
        _ => "application/octet-stream",
    }
}

fn render_portal_html(routes: &BTreeMap<String, RouteConfig>) -> String {
    let mut items = String::new();
    if routes.is_empty() {
        items.push_str("<p class=\"empty\">No routes mounted yet. Use <code>boxpilot proxy route /game --static-dir ...</code> or <code>boxpilot supabase up</code>.</p>");
    } else {
        items.push_str("<ul>");
        for (prefix, cfg) in routes {
            let href = if prefix == "/" {
                "/".to_string()
            } else {
                format!("{}/", prefix)
            };
            let target = if let Some(ref u) = cfg.upstream {
                format!("upstream → {}", html_escape(u))
            } else if let Some(ref s) = cfg.static_dir {
                format!("static → {}", html_escape(s))
            } else {
                "unconfigured".to_string()
            };
            items.push_str(&format!(
                "<li><a href=\"{h}\"><span class=\"p\">{p}</span><span class=\"t\">{t}</span></a></li>",
                h = html_escape(&href),
                p = html_escape(prefix),
                t = target
            ));
        }
        items.push_str("</ul>");
    }

    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>boxpilot proxy</title>
<style>
  :root {{ color-scheme: dark; }}
  body {{ margin: 0; font-family: ui-sans-serif, system-ui, sans-serif; background: #0d1117; color: #e6edf3; display: flex; min-height: 100vh; align-items: center; justify-content: center; padding: 24px; }}
  .card {{ width: 100%; max-width: 560px; background: #161b22; border: 1px solid #30363d; border-radius: 12px; padding: 28px; box-shadow: 0 8px 24px rgba(0,0,0,.35); }}
  h1 {{ margin: 0 0 6px; font-size: 22px; }}
  .sub {{ margin: 0 0 20px; color: #8b949e; font-size: 14px; }}
  ul {{ list-style: none; padding: 0; margin: 0; display: grid; gap: 10px; }}
  a {{ display: flex; justify-content: space-between; align-items: center; padding: 12px 14px; border-radius: 8px; background: #0d1117; border: 1px solid #30363d; color: #58a6ff; text-decoration: none; gap: 12px; }}
  a:hover {{ border-color: #58a6ff; }}
  .p {{ font-weight: 600; font-family: ui-monospace, monospace; }}
  .t {{ color: #8b949e; font-size: 12px; font-family: ui-monospace, monospace; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }}
  .empty {{ color: #8b949e; font-size: 14px; line-height: 1.5; }}
  code {{ background: #0d1117; padding: 2px 6px; border-radius: 4px; border: 1px solid #30363d; }}
</style>
</head>
<body>
  <div class="card">
    <h1>boxpilot proxy</h1>
    <p class="sub">Single-port gateway · v{}</p>
    {}
  </div>
</body>
</html>
"#,
        env!("CARGO_PKG_VERSION"),
        items
    )
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn empty_body() -> ProxyBody {
    Full::new(Bytes::new())
        .map_err(|never| match never {})
        .boxed()
}

fn bytes_body(b: Bytes) -> ProxyBody {
    Full::new(b).map_err(|never| match never {}).boxed()
}

fn build_response(
    status: StatusCode,
    headers: &[(&str, &str)],
    body: ProxyBody,
) -> Response<ProxyBody> {
    let mut resp = Response::new(body);
    *resp.status_mut() = status;
    for (k, v) in headers {
        if let (Ok(name), Ok(val)) = (
            hyper::header::HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            resp.headers_mut().insert(name, val);
        }
    }
    resp
}

fn text_response(status: StatusCode, body: impl Into<String>) -> Response<ProxyBody> {
    let b = Bytes::from(body.into());
    let len_str = b.len().to_string();
    build_response(
        status,
        &[
            (CONTENT_TYPE.as_str(), "text/plain; charset=utf-8"),
            (CONTENT_LENGTH.as_str(), &len_str),
        ],
        bytes_body(b),
    )
}

fn json_response(status: StatusCode, body: impl Into<String>) -> Response<ProxyBody> {
    let b = Bytes::from(body.into());
    let len_str = b.len().to_string();
    build_response(
        status,
        &[
            (CONTENT_TYPE.as_str(), "application/json"),
            (CONTENT_LENGTH.as_str(), &len_str),
        ],
        bytes_body(b),
    )
}

fn html_response(status: StatusCode, body: impl Into<String>) -> Response<ProxyBody> {
    let b = Bytes::from(body.into());
    let len_str = b.len().to_string();
    build_response(
        status,
        &[
            (CONTENT_TYPE.as_str(), "text/html; charset=utf-8"),
            (CONTENT_LENGTH.as_str(), &len_str),
        ],
        bytes_body(b),
    )
}

fn redirect_response(status: StatusCode, location: &str) -> Response<ProxyBody> {
    let Ok(loc_val) = HeaderValue::from_str(location) else {
        return text_response(StatusCode::BAD_REQUEST, "invalid redirect location\n");
    };
    let mut resp = Response::new(empty_body());
    *resp.status_mut() = status;
    resp.headers_mut().insert(LOCATION, loc_val);
    resp.headers_mut()
        .insert(CONTENT_LENGTH, HeaderValue::from_static("0"));
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route_upstream(u: &str, strip_prefix: bool) -> RouteConfig {
        RouteConfig {
            upstream: Some(u.to_string()),
            static_dir: None,
            strip_prefix,
            cors: false,
            supabase_apikey_auth: false,
        }
    }

    #[test]
    fn test_match_route_segment_aware_longest_prefix() {
        let mut routes = BTreeMap::new();
        routes.insert("/".to_string(), route_upstream("127.0.0.1:8000", false));
        routes.insert("/game".to_string(), route_upstream("127.0.0.1:3000", true));
        routes.insert(
            "/game/api".to_string(),
            route_upstream("127.0.0.1:3001", true),
        );

        assert_eq!(match_route(&routes, "/").unwrap().0, "/");
        assert_eq!(match_route(&routes, "/gamepad").unwrap().0, "/");
        assert_eq!(match_route(&routes, "/game").unwrap().0, "/game");
        assert_eq!(match_route(&routes, "/game/index.html").unwrap().0, "/game");
        assert_eq!(match_route(&routes, "/game/api").unwrap().0, "/game/api");
        assert_eq!(
            match_route(&routes, "/game/api/status").unwrap().0,
            "/game/api"
        );
    }

    #[test]
    fn test_rewrite_upstream_uri() {
        let u1: Uri = "/ai/status?verbose=1".parse().unwrap();
        assert_eq!(rewrite_upstream_uri(&u1, "/ai", true), "/status?verbose=1");
        assert_eq!(
            rewrite_upstream_uri(&u1, "/ai", false),
            "/ai/status?verbose=1"
        );

        let u2: Uri = "/ai".parse().unwrap();
        assert_eq!(rewrite_upstream_uri(&u2, "/ai", true), "/");

        let u3: Uri = "/hello".parse().unwrap();
        assert_eq!(rewrite_upstream_uri(&u3, "/", true), "/hello");
    }

    #[test]
    fn test_resolve_static_path_and_mime() {
        let root = Path::new("/tmp/game");
        assert_eq!(
            resolve_static_path(root, "/game/engine.wasm", "/game").unwrap(),
            PathBuf::from("/tmp/game/engine.wasm")
        );
        assert_eq!(
            resolve_static_path(root, "/game/my%20file.js", "/game").unwrap(),
            PathBuf::from("/tmp/game/my file.js")
        );
        assert_eq!(
            resolve_static_path(root, "/game/../boxpilot.toml", "/game").unwrap_err(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            resolve_static_path(root, "/game/%2e%2e/secret", "/game").unwrap_err(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            mime_type_for_path(Path::new("engine.wasm")),
            "application/wasm"
        );
        assert_eq!(
            mime_type_for_path(Path::new("index.html")),
            "text/html; charset=utf-8"
        );
    }

    #[test]
    fn test_supabase_open_auth_and_apikey_extraction() {
        assert!(is_open_auth_path("/auth/v1/health"));
        assert!(is_open_auth_path("/auth/v1/verify?token=abc"));
        assert!(is_open_auth_path("/auth/v1/.well-known/jwks.json"));
        assert!(!is_open_auth_path("/auth/v1/signup"));
        assert!(!is_open_auth_path("/rest/v1/scores"));

        let valid = vec!["anon-jwt".to_string(), "service-jwt".to_string()];
        let mut h = HeaderMap::new();
        h.insert("apikey", HeaderValue::from_static("anon-jwt"));
        assert_eq!(
            extract_supabase_apikey(&h, None, &valid).as_deref(),
            Some("anon-jwt")
        );

        let empty = HeaderMap::new();
        assert_eq!(
            extract_supabase_apikey(&empty, Some("foo=1&apikey=service-jwt"), &valid).as_deref(),
            Some("service-jwt")
        );

        let mut bearer_h = HeaderMap::new();
        bearer_h.insert(AUTHORIZATION, HeaderValue::from_static("Bearer anon-jwt"));
        assert_eq!(
            extract_supabase_apikey(&bearer_h, None, &valid).as_deref(),
            Some("anon-jwt")
        );
    }

    #[test]
    fn test_key_is_valid_constant_time_semantics() {
        let keys = vec!["abc123".to_string(), "zzz".to_string()];
        assert!(key_is_valid(&keys, "abc123"));
        assert!(key_is_valid(&keys, "zzz"));
        assert!(!key_is_valid(&keys, "abc12"));
        assert!(!key_is_valid(&keys, "abc1234"));
        assert!(!key_is_valid(&keys, ""));
        assert!(!key_is_valid(&[], "abc123"));
    }

    #[test]
    fn test_strip_hop_by_hop_removes_connection_listed_headers() {
        let mut h = HeaderMap::new();
        h.insert(
            "connection",
            HeaderValue::from_static("keep-alive, X-Secret-Hop"),
        );
        h.insert("x-secret-hop", HeaderValue::from_static("1"));
        h.insert("keep-alive", HeaderValue::from_static("timeout=5"));
        h.insert("te", HeaderValue::from_static("trailers"));
        h.insert("proxy-authorization", HeaderValue::from_static("x"));
        h.insert("upgrade", HeaderValue::from_static("h2c"));
        h.insert("x-keep", HeaderValue::from_static("yes"));
        strip_hop_by_hop(&mut h, false);
        for n in [
            "connection",
            "x-secret-hop",
            "keep-alive",
            "te",
            "proxy-authorization",
            "upgrade",
        ] {
            assert!(!h.contains_key(n), "{} should be stripped", n);
        }
        assert!(h.contains_key("x-keep"));

        let mut w = HeaderMap::new();
        w.insert("connection", HeaderValue::from_static("Upgrade"));
        w.insert("upgrade", HeaderValue::from_static("websocket"));
        strip_hop_by_hop(&mut w, true);
        assert!(w.contains_key("upgrade"));
    }

    #[test]
    fn test_static_blocks_dotfiles_and_symlink_escape() {
        assert_eq!(
            resolve_static_path(Path::new("/srv"), "/.env", "/").unwrap_err(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            resolve_static_path(Path::new("/srv"), "/a/.git/config", "/").unwrap_err(),
            StatusCode::FORBIDDEN
        );
        let base = std::env::temp_dir().join(format!("bp-sym-{}", std::process::id()));
        let root = base.join("root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(base.join("secret.txt"), "top").unwrap();
        std::os::unix::fs::symlink(base.join("secret.txt"), root.join("leak.txt")).unwrap();
        std::fs::write(root.join("ok.txt"), "ok").unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let leak = rt.block_on(serve_static(&Method::GET, "/leak.txt", "/", &root));
        assert_eq!(leak.status(), StatusCode::FORBIDDEN);
        let ok = rt.block_on(serve_static(&Method::GET, "/ok.txt", "/", &root));
        assert_eq!(ok.status(), StatusCode::OK);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_redirect_response_rejects_invalid_header_without_panic() {
        let resp = redirect_response(StatusCode::TEMPORARY_REDIRECT, "/ok\r\nX-Injected: evil");
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(!resp.headers().contains_key(LOCATION));
    }
}
