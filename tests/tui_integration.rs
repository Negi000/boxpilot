use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn temp_home(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = PathBuf::from(format!("/tmp/bp-tui-it-{}-{}", label, nanos));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn test_top_once_snapshot() {
    let bin = env!("CARGO_BIN_EXE_hakokeel");
    let home = temp_home("once");

    let run = Command::new(bin)
        .env("HAKOKEEL_HOME", &home)
        .args([
            "run",
            "snap-worker",
            "--",
            "/bin/sh",
            "-c",
            "while true; do echo snapshot-heartbeat; sleep 1; done",
        ])
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );

    std::thread::sleep(Duration::from_millis(800));

    let snap = Command::new(bin)
        .env("HAKOKEEL_HOME", &home)
        .args(["top", "--once"])
        .output()
        .unwrap();
    assert!(
        snap.status.success(),
        "top --once failed: {}",
        String::from_utf8_lossy(&snap.stderr)
    );
    let out = String::from_utf8_lossy(&snap.stdout);
    let expected_header = format!("hakokeel v{}", env!("CARGO_PKG_VERSION"));
    assert!(out.contains(&expected_header), "missing header:\n{}", out);
    assert!(out.contains("snap-worker"), "missing service:\n{}", out);
    assert!(out.contains("running"), "missing state:\n{}", out);
    assert!(
        out.contains("snapshot-heartbeat"),
        "missing log line:\n{}",
        out
    );

    let down = Command::new(bin)
        .env("HAKOKEEL_HOME", &home)
        .args(["down"])
        .output()
        .unwrap();
    assert!(down.status.success());
    let _ = fs::remove_dir_all(&home);
}
