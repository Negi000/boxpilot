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
    let dir = PathBuf::from(format!("/tmp/bp-sb-gw-{}-{}", label, nanos));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

fn send_raw(addr: &str, req: &str) -> String {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    s.write_all(req.as_bytes()).unwrap();
    s.flush().unwrap();
    let mut buf = String::new();
    s.read_to_string(&mut buf).unwrap();
    buf
}

fn spawn_echo_auth_upstream() -> (u16, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        for stream in listener.incoming().take(2) {
            let mut s = match stream {
                Ok(s) => s,
                Err(_) => break,
            };
            let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
            let mut buf = [0u8; 2048];
            let n = s.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let auth_hdr = req
                .lines()
                .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                .unwrap_or("")
                .to_string();
            let body = format!("{{\"auth\":\"{}\"}}", auth_hdr.trim().replace('"', "'"));
            write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
            let _ = s.flush();
        }
    });
    (port, handle)
}

#[test]
fn test_supabase_gateway_cors_apikey_and_bearer_injection() {
    let bin = env!("CARGO_BIN_EXE_boxpilot");
    let home = temp_home("e2e");
    let (upstream_port, upstream_thread) = spawn_echo_auth_upstream();
    let proxy_port = free_port();
    let proxy_addr = format!("127.0.0.1:{}", proxy_port);

    let toml_cfg = format!(
        r#"
[proxy]
enabled = true
listen = "{addr}"
supabase_api_keys = ["test-anon-key", "test-service-key"]

[proxy.routes."/rest/v1"]
upstream = "127.0.0.1:{up}"
strip_prefix = true
cors = true
supabase_apikey_auth = true

[proxy.routes."/auth/v1"]
upstream = "127.0.0.1:{up}"
strip_prefix = true
cors = true
supabase_apikey_auth = true
"#,
        addr = proxy_addr,
        up = upstream_port
    );
    fs::write(home.join("boxpilot.toml"), toml_cfg).unwrap();

    let up = Command::new(bin)
        .env("BOXPILOT_HOME", &home)
        .args(["up"])
        .output()
        .unwrap();
    assert!(
        up.status.success(),
        "{}",
        String::from_utf8_lossy(&up.stderr)
    );

    // 1. CORS OPTIONS preflight
    let opt = send_raw(
        &proxy_addr,
        &format!(
            "OPTIONS /rest/v1/scores HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            proxy_addr
        ),
    );
    assert!(opt.starts_with("HTTP/1.1 204"), "got:\n{}", opt);
    assert!(opt
        .to_ascii_lowercase()
        .contains("access-control-allow-origin: *"));

    // 2. Missing apikey -> 401 with CORS header
    let missing = send_raw(
        &proxy_addr,
        &format!(
            "GET /rest/v1/scores HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            proxy_addr
        ),
    );
    assert!(missing.starts_with("HTTP/1.1 401"), "got:\n{}", missing);
    assert!(missing.contains("Invalid API key"));
    assert!(missing
        .to_ascii_lowercase()
        .contains("access-control-allow-origin: *"));

    // 3. Invalid apikey -> 401
    let bad = send_raw(
        &proxy_addr,
        &format!(
            "GET /rest/v1/scores HTTP/1.1\r\nHost: {}\r\napikey: wrong\r\nConnection: close\r\n\r\n",
            proxy_addr
        ),
    );
    assert!(bad.starts_with("HTTP/1.1 401"), "got:\n{}", bad);

    // 4. Open auth endpoint (/auth/v1/health) bypasses apikey check
    let health = send_raw(
        &proxy_addr,
        &format!(
            "GET /auth/v1/health HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
            proxy_addr
        ),
    );
    assert!(health.starts_with("HTTP/1.1 200"), "got:\n{}", health);

    // 5. Valid apikey without Authorization header auto-injects Bearer <apikey>
    let ok = send_raw(
        &proxy_addr,
        &format!(
            "GET /rest/v1/scores HTTP/1.1\r\nHost: {}\r\napikey: test-anon-key\r\nConnection: close\r\n\r\n",
            proxy_addr
        ),
    );
    assert!(ok.starts_with("HTTP/1.1 200"), "got:\n{}", ok);
    assert!(
        ok.to_ascii_lowercase().contains("bearer test-anon-key"),
        "expected injected Bearer token, got:\n{}",
        ok
    );

    let _ = upstream_thread.join();

    let down = Command::new(bin)
        .env("BOXPILOT_HOME", &home)
        .args(["down"])
        .output()
        .unwrap();
    assert!(down.status.success());
    let _ = fs::remove_dir_all(&home);
}
