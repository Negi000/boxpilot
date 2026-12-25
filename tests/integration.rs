use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn temp_home(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = PathBuf::from(format!("/tmp/bp-it-{}-{}", label, nanos));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn test_supervisor_lifecycle_crash_recovery_and_systemctl_shim() {
    let bin = env!("CARGO_BIN_EXE_boxpilot");
    let home = temp_home("life");

    // Start a worker that prints heartbeats forever.
    let out = Command::new(bin)
        .env("BOXPILOT_HOME", &home)
        .args([
            "run",
            "test-worker",
            "--",
            "/bin/sh",
            "-c",
            "i=0; while true; do echo \"hb-$i\"; i=$((i+1)); sleep 1; done",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // Wait for initial heartbeat.
    std::thread::sleep(Duration::from_millis(1200));

    let status_out = Command::new(bin)
        .env("BOXPILOT_HOME", &home)
        .args(["status", "--json"])
        .output()
        .unwrap();
    assert!(status_out.status.success());
    let svcs: serde_json::Value = serde_json::from_slice(&status_out.stdout).unwrap();
    let svc = &svcs[0];
    assert_eq!(svc["name"], "test-worker");
    assert_eq!(svc["state"], "running");
    let pid1 = svc["pid"].as_u64().unwrap() as i32;
    assert!(pid1 > 0);

    // Verify logs captured stdout.
    let logs_out = Command::new(bin)
        .env("BOXPILOT_HOME", &home)
        .args(["logs", "test-worker", "-n", "10"])
        .output()
        .unwrap();
    let logs_text = String::from_utf8_lossy(&logs_out.stdout);
    assert!(
        logs_text.contains("hb-0"),
        "logs missing hb-0: {}",
        logs_text
    );

    // Simulate a crash (SIGKILL) and verify auto-restart.
    unsafe {
        libc::kill(pid1, libc::SIGKILL);
    }
    std::thread::sleep(Duration::from_millis(3200));

    let status_after = Command::new(bin)
        .env("BOXPILOT_HOME", &home)
        .args(["status", "--json"])
        .output()
        .unwrap();
    let svcs2: serde_json::Value = serde_json::from_slice(&status_after.stdout).unwrap();
    let svc2 = &svcs2[0];
    assert_eq!(svc2["state"], "running");
    assert_eq!(svc2["restarts"].as_u64().unwrap(), 1);
    let pid2 = svc2["pid"].as_u64().unwrap() as i32;
    assert_ne!(pid1, pid2);

    // Test systemctl symlink shim in temp dir.
    let shim = home.join("systemctl");
    symlink(bin, &shim).unwrap();
    let sc_out = Command::new(&shim)
        .env("BOXPILOT_HOME", &home)
        .args(["is-active", "test-worker.service"])
        .output()
        .unwrap();
    assert!(sc_out.status.success());
    assert_eq!(String::from_utf8_lossy(&sc_out.stdout).trim(), "active");

    let sc_status = Command::new(&shim)
        .env("BOXPILOT_HOME", &home)
        .args(["status", "test-worker"])
        .output()
        .unwrap();
    assert!(sc_status.status.success());
    assert!(String::from_utf8_lossy(&sc_status.stdout).contains("active (running)"));

    // Clean shutdown.
    let down_out = Command::new(bin)
        .env("BOXPILOT_HOME", &home)
        .args(["down"])
        .output()
        .unwrap();
    assert!(down_out.status.success());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn test_crash_loop_backoff_hits_failed_and_recovers_on_manual_start() {
    let bin = env!("CARGO_BIN_EXE_boxpilot");
    let home = temp_home("backoff");
    let cfg = r#"
[proxy]
enabled = false

[services.flaky]
command = "exit 1"
restart = "always"
restart_delay_ms = 100
max_restart_delay_ms = 200
max_restarts = 3
autostart = true
"#;
    fs::write(home.join("boxpilot.toml"), cfg).unwrap();

    let up = Command::new(bin)
        .env("BOXPILOT_HOME", &home)
        .args(["up"])
        .output()
        .unwrap();
    assert!(
        up.status.success(),
        "up failed: {}",
        String::from_utf8_lossy(&up.stderr)
    );

    // Wait for 3 failures with 100ms + 200ms backoff (~0.3s + spawn overhead).
    let mut reached_failed = false;
    let mut restarts_at_failed = 0u64;
    for _ in 0..40 {
        std::thread::sleep(Duration::from_millis(150));
        let st = Command::new(bin)
            .env("BOXPILOT_HOME", &home)
            .args(["status", "--json"])
            .output()
            .unwrap();
        let svcs: serde_json::Value = serde_json::from_slice(&st.stdout).unwrap();
        if svcs[0]["state"] == "failed" {
            reached_failed = true;
            restarts_at_failed = svcs[0]["restarts"].as_u64().unwrap();
            break;
        }
    }
    assert!(reached_failed, "service did not reach failed state");
    assert_eq!(restarts_at_failed, 2);

    // Wait longer to confirm daemon does NOT keep restarting a failed service.
    std::thread::sleep(Duration::from_millis(600));
    let st_later = Command::new(bin)
        .env("BOXPILOT_HOME", &home)
        .args(["status", "--json"])
        .output()
        .unwrap();
    let svcs_later: serde_json::Value = serde_json::from_slice(&st_later.stdout).unwrap();
    assert_eq!(svcs_later[0]["state"], "failed");
    assert_eq!(svcs_later[0]["restarts"].as_u64().unwrap(), 2);

    // systemctl shim is-active should report "failed" (exit 3).
    let shim = home.join("systemctl");
    symlink(bin, &shim).unwrap();
    let sc = Command::new(&shim)
        .env("BOXPILOT_HOME", &home)
        .args(["is-active", "flaky"])
        .output()
        .unwrap();
    assert_eq!(sc.status.code(), Some(3));
    assert_eq!(String::from_utf8_lossy(&sc.stdout).trim(), "failed");

    // Fix the service, reload (should NOT auto-start a failed service), then start manually.
    let fixed_cfg = cfg.replace("exit 1", "sleep 30");
    fs::write(home.join("boxpilot.toml"), fixed_cfg).unwrap();
    let up2 = Command::new(bin)
        .env("BOXPILOT_HOME", &home)
        .args(["up"])
        .output()
        .unwrap();
    assert!(up2.status.success());

    let st_after_reload = Command::new(bin)
        .env("BOXPILOT_HOME", &home)
        .args(["status", "--json"])
        .output()
        .unwrap();
    let svcs_reload: serde_json::Value = serde_json::from_slice(&st_after_reload.stdout).unwrap();
    assert_eq!(
        svcs_reload[0]["state"], "failed",
        "reload must not auto-start a failed service"
    );

    let start_out = Command::new(bin)
        .env("BOXPILOT_HOME", &home)
        .args(["start", "flaky"])
        .output()
        .unwrap();
    assert!(start_out.status.success());
    std::thread::sleep(Duration::from_millis(300));
    let st_fixed = Command::new(bin)
        .env("BOXPILOT_HOME", &home)
        .args(["status", "--json"])
        .output()
        .unwrap();
    let svcs_fixed: serde_json::Value = serde_json::from_slice(&st_fixed.stdout).unwrap();
    assert_eq!(svcs_fixed[0]["state"], "running");
    assert!(svcs_fixed[0]["pid"].as_u64().unwrap() > 0);

    let _ = Command::new(bin)
        .env("BOXPILOT_HOME", &home)
        .args(["down"])
        .output();
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn test_runtime_health_port_restarts_unhealthy_service() {
    let bin = env!("CARGO_BIN_EXE_boxpilot");
    let home = temp_home("health");
    let marker = home.join("seen");
    let script = home.join("srv.py");

    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    fs::write(
        &script,
        format!(
            r#"import os, socket, time
port = {port}
marker = {marker:?}
first = not os.path.exists(marker)
if first:
    open(marker, "w").write("1")
s = socket.socket()
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("127.0.0.1", port))
s.listen(8)
if first:
    time.sleep(0.8)
    s.close()
    time.sleep(30)
else:
    while True:
        try:
            c, _ = s.accept()
            c.close()
        except OSError:
            break
"#,
            port = port,
            marker = marker.to_string_lossy()
        ),
    )
    .unwrap();

    let cfg = format!(
        r#"
[proxy]
enabled = false

[services.probe]
command = "exec python3 {}"
restart = "always"
restart_delay_ms = 200
health_port = {}
health_check_interval_secs = 1
health_check_retries = 2
health_start_grace_secs = 5
autostart = true
"#,
        script.display(),
        port
    );
    fs::write(home.join("boxpilot.toml"), cfg).unwrap();

    let up = Command::new(bin)
        .env("BOXPILOT_HOME", &home)
        .args(["up"])
        .output()
        .unwrap();
    assert!(up.status.success());

    std::thread::sleep(Duration::from_millis(500));
    let st1 = Command::new(bin)
        .env("BOXPILOT_HOME", &home)
        .args(["status", "--json"])
        .output()
        .unwrap();
    let svcs1: serde_json::Value = serde_json::from_slice(&st1.stdout).unwrap();
    let pid1 = svcs1[0]["pid"].as_u64().unwrap();

    let mut restarted = false;
    for _ in 0..40 {
        std::thread::sleep(Duration::from_millis(300));
        let st = Command::new(bin)
            .env("BOXPILOT_HOME", &home)
            .args(["status", "--json"])
            .output()
            .unwrap();
        let svcs: serde_json::Value = serde_json::from_slice(&st.stdout).unwrap();
        if svcs[0]["restarts"].as_u64().unwrap_or(0) >= 1 && svcs[0]["state"] == "running" {
            let pid2 = svcs[0]["pid"].as_u64().unwrap();
            assert_ne!(pid1, pid2);
            restarted = true;
            break;
        }
    }
    assert!(
        restarted,
        "unhealthy service was not restarted by health probe"
    );

    let logs = fs::read_to_string(home.join("logs/probe.log")).unwrap_or_default();
    assert!(
        logs.contains("health check failed"),
        "expected health check failure log, got: {}",
        logs
    );

    let _ = Command::new(bin)
        .env("BOXPILOT_HOME", &home)
        .args(["down"])
        .output();
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn test_graceful_grandchild_sigterm_on_parent_exit() {
    let bin = env!("CARGO_BIN_EXE_boxpilot");
    let home = temp_home("grandchild");
    let marker = home.join("caught.txt");

    let cmd_str = format!(
        "(trap 'echo caught-term > \"{}\"; exit 0' TERM; while true; do sleep 0.1; done) & sleep 0.3; exit 0",
        marker.display()
    );
    let out = Command::new(bin)
        .env("BOXPILOT_HOME", &home)
        .args([
            "run",
            "parent-exit",
            "--restart",
            "never",
            "--",
            "/bin/sh",
            "-c",
            &cmd_str,
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let mut caught = false;
    for _ in 0..30 {
        std::thread::sleep(Duration::from_millis(150));
        if let Ok(text) = fs::read_to_string(&marker) {
            if text.trim() == "caught-term" {
                caught = true;
                break;
            }
        }
    }
    assert!(
        caught,
        "grandchild did not receive graceful SIGTERM before SIGKILL"
    );

    let _ = Command::new(bin)
        .env("BOXPILOT_HOME", &home)
        .args(["down"])
        .output();
    let _ = fs::remove_dir_all(&home);
}
