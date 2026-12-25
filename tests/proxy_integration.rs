use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn temp_home(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = PathBuf::from(format!("/tmp/bp-proxy-it-{}-{}", label, nanos));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

fn http_get_raw(addr: &str, path: &str) -> String {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    write!(
        s,
        "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
        path, addr
    )
    .unwrap();
    let mut buf = String::new();
    s.read_to_string(&mut buf).unwrap();
    buf
}

fn spawn_mock_upstream() -> (u16, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        for stream in listener.incoming().take(2) {
            let mut s = match stream {
                Ok(s) => s,
                Err(_) => break,
            };
            let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
            let mut req_buf = [0u8; 2048];
            let n = s.read(&mut req_buf).unwrap_or(0);
            let req_str = String::from_utf8_lossy(&req_buf[..n]);
            let first_line = req_str.lines().next().unwrap_or("");
            let path = first_line.split_whitespace().nth(1).unwrap_or("/");

            if req_str.to_ascii_lowercase().contains("upgrade: websocket") {
                write!(
                    s,
                    "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n"
                )
                .unwrap();
                s.flush().unwrap();
                // Simple raw bidirectional echo for upgrade test.
                let mut msg = [0u8; 64];
                if let Ok(m) = s.read(&mut msg) {
                    if m > 0 {
                        let _ = s.write_all(&msg[..m]);
                        let _ = s.flush();
                    }
                }
            } else {
                let body = format!("{{\"path\":\"{}\"}}", path);
                write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .unwrap();
                let _ = s.flush();
            }
        }
    });
    (port, handle)
}

#[test]
fn test_proxy_portal_static_traversal_http_and_websocket_upgrade() {
    let bin = env!("CARGO_BIN_EXE_hakokeel");
    let home = temp_home("e2e");
    let game_dir = home.join("game");
    fs::create_dir_all(&game_dir).unwrap();
    fs::write(game_dir.join("index.html"), "<h1>HakoKeel Game</h1>").unwrap();
    fs::write(game_dir.join("engine.wasm"), b"\x00asm\x01\x00\x00\x00").unwrap();

    let (upstream_port, upstream_thread) = spawn_mock_upstream();
    let proxy_port = free_port();
    let proxy_addr = format!("127.0.0.1:{}", proxy_port);

    // Enable proxy on ephemeral port.
    let out = Command::new(bin)
        .env("HAKOKEEL_HOME", &home)
        .args(["proxy", "enable", "--listen", &proxy_addr])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Mount static browser game route and HTTP/WS upstream route.
    let out = Command::new(bin)
        .env("HAKOKEEL_HOME", &home)
        .args([
            "proxy",
            "route",
            "/game",
            "--static-dir",
            game_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let out = Command::new(bin)
        .env("HAKOKEEL_HOME", &home)
        .args([
            "proxy",
            "route",
            "/api",
            "--upstream",
            &format!("127.0.0.1:{}", upstream_port),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 1. Health endpoint
    let health = http_get_raw(&proxy_addr, "/__hakokeel/health");
    assert!(health.starts_with("HTTP/1.1 200"));
    assert!(health.contains(r#"{"ok":true}"#));

    // 2. Built-in portal at /
    let portal = http_get_raw(&proxy_addr, "/");
    assert!(portal.starts_with("HTTP/1.1 200"));
    assert!(portal.contains("/game/"));
    assert!(portal.contains("/api/"));

    // 3. Trailing-slash 307 redirect
    let redir = http_get_raw(&proxy_addr, "/game");
    assert!(redir.starts_with("HTTP/1.1 307"));
    assert!(redir.to_ascii_lowercase().contains("location: /game/"));

    // 4. Static index.html
    let idx = http_get_raw(&proxy_addr, "/game/");
    assert!(idx.starts_with("HTTP/1.1 200"));
    assert!(idx.contains("<h1>HakoKeel Game</h1>"));

    // 5. Static .wasm MIME type
    let wasm = http_get_raw(&proxy_addr, "/game/engine.wasm");
    assert!(wasm.starts_with("HTTP/1.1 200"));
    assert!(wasm
        .to_ascii_lowercase()
        .contains("content-type: application/wasm"));

    // 6. Path traversal blocked (403)
    let trav = http_get_raw(&proxy_addr, "/game/../hakokeel.toml");
    assert!(trav.starts_with("HTTP/1.1 403"));

    // 7. Upstream HTTP reverse proxy (strip prefix)
    let api = http_get_raw(&proxy_addr, "/api/echo");
    assert!(api.starts_with("HTTP/1.1 200"));
    assert!(api.contains(r#"{"path":"/echo"}"#));

    // 8. WebSocket 101 Switching Protocols + bidirectional echo
    let mut ws = TcpStream::connect(&proxy_addr).unwrap();
    ws.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    write!(
        ws,
        "GET /api/ws HTTP/1.1\r\nHost: {}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
        proxy_addr
    )
    .unwrap();
    ws.flush().unwrap();

    let mut hdr_buf = Vec::new();
    let mut byte = [0u8; 1];
    while !hdr_buf.ends_with(b"\r\n\r\n") {
        let n = ws.read(&mut byte).unwrap();
        assert!(n > 0, "EOF before upgrade headers");
        hdr_buf.push(byte[0]);
    }
    let hdrs = String::from_utf8_lossy(&hdr_buf);
    assert!(
        hdrs.starts_with("HTTP/1.1 101"),
        "expected 101, got: {}",
        hdrs
    );

    ws.write_all(b"ping-from-client").unwrap();
    ws.flush().unwrap();
    let mut echo = [0u8; 16];
    ws.read_exact(&mut echo).unwrap();
    assert_eq!(&echo, b"ping-from-client");

    let _ = upstream_thread.join();

    // Shutdown cleanly.
    let down = Command::new(bin)
        .env("HAKOKEEL_HOME", &home)
        .args(["down"])
        .output()
        .unwrap();
    assert!(down.status.success());
    let _ = fs::remove_dir_all(&home);
}
