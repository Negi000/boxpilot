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
