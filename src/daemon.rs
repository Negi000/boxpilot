use crate::config::{load_config, ServiceConfig, StatePaths};
use crate::protocol::{read_rss_bytes, Request, Response, ServiceStatus};
use crate::proxy::{ProxyRuntime, SharedProxyRuntime};
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt as StdCommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader as TokioBufReader};
use tokio::net::{UnixListener, UnixStream as TokioUnixStream};
use tokio::process::Command as TokioCommand;
use tokio::sync::{watch, Mutex};
use tokio::task::JoinHandle;

const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024; // 5 MiB

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoopSignal {
    Run,
    Stop,
}

#[derive(Debug)]
struct RuntimeService {
    config: ServiceConfig,
    state: String,
    pid: Option<u32>,
    started_at: Option<Instant>,
    restarts: u32,
    last_exit_code: Option<i32>,
    stop_tx: Option<watch::Sender<LoopSignal>>,
    task: Option<JoinHandle<()>>,
}

impl RuntimeService {
    fn new(config: ServiceConfig) -> Self {
        Self {
            config,
            state: "stopped".to_string(),
            pid: None,
            started_at: None,
            restarts: 0,
            last_exit_code: None,
            stop_tx: None,
            task: None,
        }
    }

    fn is_task_active(&self) -> bool {
        self.task
            .as_ref()
            .map(|h| !h.is_finished())
            .unwrap_or(false)
    }

    fn to_status(&self, name: &str) -> ServiceStatus {
        let uptime_secs = if self.state == "running" {
            self.started_at.map(|t| t.elapsed().as_secs())
        } else {
            None
        };
        let rss_bytes = if self.state == "running" {
            self.pid.and_then(read_rss_bytes)
        } else {
            None
        };
        ServiceStatus {
            name: name.to_string(),
            state: self.state.clone(),
            pid: self.pid,
            uptime_secs,
            restarts: self.restarts,
            last_exit_code: self.last_exit_code,
            rss_bytes,
            health_port: self.config.health_port,
            command: self.config.command.clone(),
        }
    }
}

struct DaemonState {
    paths: StatePaths,
    services: BTreeMap<String, Arc<Mutex<RuntimeService>>>,
    proxy: SharedProxyRuntime,
}

pub fn send_request(paths: &StatePaths, req: &Request) -> Result<Response> {
    let stream = UnixStream::connect(&paths.sock).with_context(|| {
        format!(
            "failed to connect to daemon socket {}",
            paths.sock.display()
        )
    })?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;

    let mut line = serde_json::to_string(req)?;
    line.push('\n');
    let mut writer = &stream;
    writer.write_all(line.as_bytes())?;
    writer.flush()?;

    let mut reader = BufReader::new(&stream);
    let mut resp_line = String::new();
    let n = reader.read_line(&mut resp_line)?;
    if n == 0 {
        anyhow::bail!("daemon closed connection without responding");
    }
    let resp: Response = serde_json::from_str(&resp_line).context("invalid daemon response")?;
    Ok(resp)
}

pub fn is_daemon_running(paths: &StatePaths) -> bool {
    matches!(send_request(paths, &Request::Ping), Ok(r) if r.ok)
}

pub fn ensure_daemon_running(paths: &StatePaths) -> Result<()> {
    paths.ensure_dirs()?;
    if is_daemon_running(paths) {
        return Ok(());
    }

    // Remove stale socket if present
    let _ = fs::remove_file(&paths.sock);

    let exe = std::env::current_exe().context("failed to determine hakokeel executable path")?;
    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&paths.daemon_log)
        .with_context(|| format!("failed to open {}", paths.daemon_log.display()))?;
    let _ = fs::set_permissions(&paths.daemon_log, fs::Permissions::from_mode(0o600));
    let log_err = log_file
        .try_clone()
        .context("failed to clone daemon log file descriptor")?;

    let mut cmd = StdCommand::new(exe);
    cmd.arg("daemon-run")
        .env("HAKOKEEL_HOME", &paths.home)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err));

    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }

    let _child = cmd.spawn().context("failed to spawn hakokeel daemon")?;

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if is_daemon_running(paths) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    anyhow::bail!(
        "timed out waiting for hakokeel daemon to start; check {}",
        paths.daemon_log.display()
    );
}

pub fn run_daemon(paths: StatePaths) -> Result<()> {
    paths.ensure_dirs()?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .build()
        .context("failed to build Tokio runtime")?;
    rt.block_on(daemon_main(paths))
}

async fn daemon_main(paths: StatePaths) -> Result<()> {
    // Best-effort subreaper so orphan grandchild processes stay attached to daemon.
    let subreaper_ok = unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) == 0 };
    eprintln!(
        "[{}] hakokeel daemon starting (pid={}, home={}, subreaper={})",
        utc_timestamp_now(),
        std::process::id(),
        paths.home.display(),
        subreaper_ok
    );

    let _ = fs::remove_file(&paths.sock);
    // Bind under a restrictive umask so the socket is never briefly world-accessible.
    let old_umask = unsafe { libc::umask(0o177) };
    let bound = UnixListener::bind(&paths.sock);
    unsafe { libc::umask(old_umask) };
    let listener =
        bound.with_context(|| format!("failed to bind Unix socket {}", paths.sock.display()))?;
    let _ = fs::set_permissions(&paths.sock, fs::Permissions::from_mode(0o600));
    let _ = fs::write(&paths.daemon_pid, format!("{}\n", std::process::id()));

    let state = Arc::new(Mutex::new(DaemonState {
        paths: paths.clone(),
        services: BTreeMap::new(),
        proxy: Arc::new(Mutex::new(ProxyRuntime::new())),
    }));

    // Auto-start services configured with autostart = true and apply proxy config
    if let Err(e) = reload_services(&state, true).await {
        eprintln!(
            "[{}] failed to load initial config: {e:#}",
            utc_timestamp_now()
        );
    }

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("failed to register SIGTERM handler")?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .context("failed to register SIGINT handler")?;

    loop {
        tokio::select! {
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, _)) => {
                        let st = Arc::clone(&state);
                        let sd_tx = shutdown_tx.clone();
                        tokio::spawn(async move {
                            if let Err(e) = handle_client(stream, st, sd_tx).await {
                                eprintln!("[{}] ipc client error: {e:#}", utc_timestamp_now());
                            }
                        });
                    }
                    Err(e) => {
                        eprintln!("[{}] accept error: {e}", utc_timestamp_now());
                    }
                }
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    eprintln!("[{}] shutdown requested via IPC", utc_timestamp_now());
                    break;
                }
            }
            _ = sigterm.recv() => {
                eprintln!("[{}] received SIGTERM, shutting down", utc_timestamp_now());
                break;
            }
            _ = sigint.recv() => {
                eprintln!("[{}] received SIGINT, shutting down", utc_timestamp_now());
                break;
            }
        }
    }

    let proxy = {
        let guard = state.lock().await;
        Arc::clone(&guard.proxy)
    };
    proxy.lock().await.stop().await;
    stop_all_services(&state).await;
    let _ = fs::remove_file(&paths.sock);
    let _ = fs::remove_file(&paths.daemon_pid);
    eprintln!("[{}] hakokeel daemon stopped", utc_timestamp_now());
    Ok(())
}

/// Returns the process's real kernel effective UID from `/proc/self/status`
/// (falling back to `libc::geteuid()`). Under `proot -0`, `geteuid()` is faked as 0
/// while `SO_PEERCRED` reports the real host/container UID (e.g. 1000).
fn real_euid() -> u32 {
    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                if let Some(eff) = rest.split_whitespace().nth(1) {
                    if let Ok(uid) = eff.parse::<u32>() {
                        return uid;
                    }
                }
            }
        }
    }
    unsafe { libc::geteuid() }
}

async fn handle_client(
    stream: TokioUnixStream,
    state: Arc<Mutex<DaemonState>>,
    shutdown_tx: watch::Sender<bool>,
) -> Result<()> {
    let peer_uid = stream.peer_cred().ok().map(|c| c.uid());
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = TokioBufReader::new(read_half);
    let mut line = String::new();
    // Cap request size (1 MiB) and wait time (10s) so a local client cannot exhaust memory or hang a task.
    let mut limited = tokio::io::AsyncReadExt::take(&mut reader, 1024 * 1024);
    let n = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        limited.read_line(&mut line),
    )
    .await
    .map_err(|_| anyhow::anyhow!("request read timeout"))??;
    if n == 0 {
        return Ok(());
    }
    // Reject peers running as a different (non-root) uid.
    if let Some(uid) = peer_uid {
        let me_euid = unsafe { libc::geteuid() };
        let me_real = real_euid();
        if uid != me_euid && uid != me_real && uid != 0 {
            return Ok(());
        }
    }

    let resp = match serde_json::from_str::<Request>(&line) {
        Ok(req) => process_request(req, &state, &shutdown_tx).await,
        Err(e) => Response::err(format!("invalid request JSON: {}", e)),
    };

    let mut out = serde_json::to_string(&resp)?;
    out.push('\n');
    write_half.write_all(out.as_bytes()).await?;
    write_half.flush().await?;
    Ok(())
}

async fn process_request(
    req: Request,
    state: &Arc<Mutex<DaemonState>>,
    shutdown_tx: &watch::Sender<bool>,
) -> Response {
    match req {
        Request::Ping => Response::ok("pong"),
        Request::Reload => match reload_services(state, true).await {
            Ok(msg) => Response::ok(msg),
            Err(e) => Response::err(format!("{e:#}")),
        },
        Request::Start { name } => match start_service(state, &name, false).await {
            Ok(msg) => Response::ok(msg),
            Err(e) => Response::err(format!("{e:#}")),
        },
        Request::Stop { name } => match stop_service(state, &name).await {
            Ok(msg) => Response::ok(msg),
            Err(e) => Response::err(format!("{e:#}")),
        },
        Request::Restart { name } => match restart_service(state, &name).await {
            Ok(msg) => Response::ok(msg),
            Err(e) => Response::err(format!("{e:#}")),
        },
        Request::Remove { name } => match remove_service(state, &name).await {
            Ok(msg) => Response::ok(msg),
            Err(e) => Response::err(format!("{e:#}")),
        },
        Request::Status => {
            let list = collect_statuses(state).await;
            let proxy = {
                let guard = state.lock().await;
                Arc::clone(&guard.proxy)
            };
            let proxy_status = proxy.lock().await.status();
            Response::with_status("ok", list, proxy_status)
        }
        Request::Shutdown => {
            let _ = shutdown_tx.send(true);
            Response::ok("daemon shutting down")
        }
    }
}

async fn reload_services(state: &Arc<Mutex<DaemonState>>, start_autostart: bool) -> Result<String> {
    let (config_path, proxy) = {
        let guard = state.lock().await;
        (guard.paths.config.clone(), Arc::clone(&guard.proxy))
    };
    let cfg = load_config(&config_path)?;
    proxy.lock().await.apply_config(&cfg.proxy).await;
    let proxy_status = proxy.lock().await.status();

    let mut started = 0usize;
    let mut to_start = Vec::new();

    {
        let mut guard = state.lock().await;
        for (name, svc_cfg) in &cfg.services {
            if let Some(entry) = guard.services.get(name) {
                let mut rt = entry.lock().await;
                rt.config = svc_cfg.clone();
                if start_autostart
                    && svc_cfg.autostart
                    && !rt.is_task_active()
                    && (rt.state != "stopped" && rt.state != "failed"
                        || (rt.state == "stopped" && rt.last_exit_code.is_none()))
                {
                    to_start.push(name.clone());
                }
            } else {
                guard.services.insert(
                    name.clone(),
                    Arc::new(Mutex::new(RuntimeService::new(svc_cfg.clone()))),
                );
                if start_autostart && svc_cfg.autostart {
                    to_start.push(name.clone());
                }
            }
        }
    }

    for name in to_start {
        if start_service(state, &name, false).await.is_ok() {
            started += 1;
        }
    }

    let proxy_msg = if !proxy_status.enabled {
        "proxy=off".to_string()
    } else if proxy_status.listening {
        format!("proxy={}", proxy_status.listen)
    } else {
        format!(
            "proxy=error({})",
            proxy_status.last_error.as_deref().unwrap_or("unknown")
        )
    };

    Ok(format!(
        "reloaded {} service(s), started {}, {}",
        cfg.services.len(),
        started,
        proxy_msg
    ))
}

async fn start_service(
    state: &Arc<Mutex<DaemonState>>,
    name: &str,
    reset_restarts: bool,
) -> Result<String> {
    let (paths, entry) = {
        let mut guard = state.lock().await;
        let cfg = load_config(&guard.paths.config)?;
        let svc_cfg = cfg.services.get(name).cloned().with_context(|| {
            format!(
                "service '{}' not found in {}",
                name,
                guard.paths.config.display()
            )
        })?;
        let entry = guard
            .services
            .entry(name.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(RuntimeService::new(svc_cfg.clone()))))
            .clone();
        {
            let mut rt = entry.lock().await;
            if rt.is_task_active() && rt.state == "running" {
                return Ok(format!(
                    "service '{}' is already running (pid={})",
                    name,
                    rt.pid.unwrap_or(0)
                ));
            }
            rt.config = svc_cfg;
        }
        (guard.paths.clone(), entry)
    };

    // If a previous task is finishing or in backoff, stop it cleanly first.
    stop_entry(&entry).await;

    let (stop_tx, stop_rx) = watch::channel(LoopSignal::Run);
    let svc_name = name.to_string();
    let entry_clone = Arc::clone(&entry);
    let task = tokio::spawn(async move {
        supervise_service(paths, svc_name, entry_clone, stop_rx).await;
    });

    {
        let mut rt = entry.lock().await;
        if reset_restarts {
            rt.restarts = 0;
        }
        rt.stop_tx = Some(stop_tx);
        rt.task = Some(task);
    }

    // Brief wait so immediate status calls see pid & running state.
    tokio::time::sleep(Duration::from_millis(80)).await;
    let rt = entry.lock().await;
    Ok(format!(
        "started '{}' (state={}, pid={})",
        name,
        rt.state,
        rt.pid
            .map(|p| p.to_string())
            .unwrap_or_else(|| "-".to_string())
    ))
}

async fn stop_service(state: &Arc<Mutex<DaemonState>>, name: &str) -> Result<String> {
    let entry = {
        let guard = state.lock().await;
        guard
            .services
            .get(name)
            .cloned()
            .with_context(|| format!("service '{}' is not loaded", name))?
    };
    stop_entry(&entry).await;
    Ok(format!("stopped '{}'", name))
}

async fn restart_service(state: &Arc<Mutex<DaemonState>>, name: &str) -> Result<String> {
    let _ = stop_service(state, name).await;
    start_service(state, name, false).await
}

async fn remove_service(state: &Arc<Mutex<DaemonState>>, name: &str) -> Result<String> {
    let entry = {
        let mut guard = state.lock().await;
        guard.services.remove(name)
    };
    if let Some(entry) = entry {
        stop_entry(&entry).await;
        Ok(format!("removed '{}'", name))
    } else {
        Ok(format!("service '{}' was not running", name))
    }
}

async fn stop_all_services(state: &Arc<Mutex<DaemonState>>) {
    let entries: Vec<Arc<Mutex<RuntimeService>>> = {
        let guard = state.lock().await;
        guard.services.values().cloned().collect()
    };
    for entry in entries {
        stop_entry(&entry).await;
    }
}

async fn stop_entry(entry: &Arc<Mutex<RuntimeService>>) {
    let (stop_tx, task) = {
        let mut rt = entry.lock().await;
        (rt.stop_tx.take(), rt.task.take())
    };
    if let Some(tx) = stop_tx {
        let _ = tx.send(LoopSignal::Stop);
    }
    if let Some(handle) = task {
        let _ = tokio::time::timeout(Duration::from_secs(8), handle).await;
    }
    let mut rt = entry.lock().await;
    rt.state = "stopped".to_string();
    rt.pid = None;
    rt.started_at = None;
}

async fn collect_statuses(state: &Arc<Mutex<DaemonState>>) -> Vec<ServiceStatus> {
    let pairs: Vec<(String, Arc<Mutex<RuntimeService>>)> = {
        let guard = state.lock().await;
        guard
            .services
            .iter()
            .map(|(k, v)| (k.clone(), Arc::clone(v)))
            .collect()
    };
    let mut out = Vec::with_capacity(pairs.len());
    for (name, entry) in pairs {
        let rt = entry.lock().await;
        out.push(rt.to_status(&name));
    }
    out
}

fn compute_backoff_delay_ms(base_ms: u64, max_ms: u64, consecutive_failures: u32) -> u64 {
    let shift = consecutive_failures.saturating_sub(1).min(10);
    let cap = max_ms.max(base_ms);
    base_ms.saturating_mul(1u64 << shift).min(cap)
}

async fn probe_tcp_localhost(port: u16) -> bool {
    let addr = format!("127.0.0.1:{}", port);
    matches!(
        tokio::time::timeout(
            Duration::from_secs(2),
            tokio::net::TcpStream::connect(&addr),
        )
        .await,
        Ok(Ok(_))
    )
}

async fn monitor_health_port(
    port: Option<u16>,
    interval_secs: u64,
    start_grace_secs: u64,
    max_failures: u32,
) {
    let (Some(port), true, true) = (port, interval_secs > 0, max_failures > 0) else {
        std::future::pending::<()>().await;
        return;
    };
    let interval = Duration::from_secs(interval_secs);
    let grace_deadline = Instant::now() + Duration::from_secs(start_grace_secs);
    let grace_step = interval.min(Duration::from_secs(1));

    // Startup grace phase: wait until port accepts TCP or grace window elapses.
    while Instant::now() < grace_deadline {
        if probe_tcp_localhost(port).await {
            break;
        }
        tokio::time::sleep(grace_step).await;
    }

    // Steady-state phase: consecutive failed probes trigger restart.
    let mut failures: u32 = 0;
    loop {
        tokio::time::sleep(interval).await;
        if probe_tcp_localhost(port).await {
            failures = 0;
        } else {
            failures = failures.saturating_add(1);
            if failures >= max_failures {
                return;
            }
        }
    }
}

async fn supervise_service(
    paths: StatePaths,
    name: String,
    entry: Arc<Mutex<RuntimeService>>,
    mut stop_rx: watch::Receiver<LoopSignal>,
) {
    let log_path = paths.service_log(&name);
    let rotated_path = paths.service_log_rotated(&name);
    let log_writer = Arc::new(Mutex::new(LogWriter {
        path: log_path,
        rotated_path,
    }));
    let mut consecutive_failures: u32 = 0;

    loop {
        if *stop_rx.borrow() == LoopSignal::Stop {
            break;
        }

        let cfg = {
            let rt = entry.lock().await;
            rt.config.clone()
        };

        let mut cmd = TokioCommand::new("/bin/sh");
        cmd.arg("-c")
            .arg(&cfg.command)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .envs(&cfg.env)
            .process_group(0);

        if let Some(ref cwd) = cfg.cwd {
            cmd.current_dir(cwd);
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                consecutive_failures = consecutive_failures.saturating_add(1);
                append_log_line(&log_writer, "sys", &format!("spawn failed: {}", e)).await;
                if cfg.max_restarts > 0 && consecutive_failures >= cfg.max_restarts {
                    append_log_line(
                        &log_writer,
                        "sys",
                        &format!(
                            "'{}' reached max_restarts ({}); marking state=failed",
                            name, cfg.max_restarts
                        ),
                    )
                    .await;
                    let mut rt = entry.lock().await;
                    rt.state = "failed".to_string();
                    rt.pid = None;
                    rt.started_at = None;
                    break;
                }
                let delay_ms = compute_backoff_delay_ms(
                    cfg.restart_delay_ms,
                    cfg.max_restart_delay_ms,
                    consecutive_failures,
                );
                append_log_line(
                    &log_writer,
                    "sys",
                    &format!(
                        "backoff {}ms before restart (failure {}/{})",
                        delay_ms, consecutive_failures, cfg.max_restarts
                    ),
                )
                .await;
                {
                    let mut rt = entry.lock().await;
                    rt.state = "backoff".to_string();
                    rt.pid = None;
                    rt.started_at = None;
                }
                if wait_or_stop(&mut stop_rx, Duration::from_millis(delay_ms)).await {
                    let mut rt = entry.lock().await;
                    rt.state = "stopped".to_string();
                    break;
                }
                let mut rt = entry.lock().await;
                rt.restarts = rt.restarts.saturating_add(1);
                continue;
            }
        };

        let pid = child.id().unwrap_or(0);
        let run_started = Instant::now();
        append_log_line(
            &log_writer,
            "sys",
            &format!("started '{}' (pid={}) cmd={}", name, pid, cfg.command),
        )
        .await;

        {
            let mut rt = entry.lock().await;
            rt.state = "running".to_string();
            rt.pid = Some(pid);
            rt.started_at = Some(run_started);
        }

        let out_task = child.stdout.take().map(|stdout| {
            let lw = Arc::clone(&log_writer);
            tokio::spawn(async move {
                let mut lines = TokioBufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    append_log_line(&lw, "out", &line).await;
                }
            })
        });
        let err_task = child.stderr.take().map(|stderr| {
            let lw = Arc::clone(&log_writer);
            tokio::spawn(async move {
                let mut lines = TokioBufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    append_log_line(&lw, "err", &line).await;
                }
            })
        });

        let mut stopped_by_user = false;
        let mut unhealthy = false;
        let health_fut = monitor_health_port(
            cfg.health_port,
            cfg.health_check_interval_secs,
            cfg.health_start_grace_secs,
            cfg.health_check_retries,
        );
        tokio::pin!(health_fut);

        let exit_status = tokio::select! {
            res = child.wait() => res.ok(),
            _ = &mut health_fut => {
                unhealthy = true;
                append_log_line(
                    &log_writer,
                    "sys",
                    &format!(
                        "health check failed for '{}' on 127.0.0.1:{} ({} consecutive failures); restarting",
                        name,
                        cfg.health_port.unwrap_or(0),
                        cfg.health_check_retries
                    ),
                )
                .await;
                terminate_child(pid, &mut child).await;
                None
            }
            _ = stop_rx.changed() => {
                if *stop_rx.borrow() == LoopSignal::Stop {
                    stopped_by_user = true;
                    terminate_child(pid, &mut child).await;
                }
                None
            }
        };

        // Gracefully clean up any surviving grandchildren in the exited process group
        // before draining logs and restarting.
        if !stopped_by_user && !unhealthy && pid > 0 {
            cleanup_process_group(pid).await;
        }

        // Avoid hanging forever if a grandchild keeps stdout/stderr pipes open.
        if let Some(t) = out_task {
            let _ = tokio::time::timeout(Duration::from_millis(300), t).await;
        }
        if let Some(t) = err_task {
            let _ = tokio::time::timeout(Duration::from_millis(300), t).await;
        }

        if stopped_by_user || *stop_rx.borrow() == LoopSignal::Stop {
            append_log_line(
                &log_writer,
                "sys",
                &format!("stopped '{}' (pid={})", name, pid),
            )
            .await;
            let mut rt = entry.lock().await;
            rt.state = "stopped".to_string();
            rt.pid = None;
            rt.started_at = None;
            break;
        }

        let (code, success) = match exit_status {
            Some(status) => {
                let c = status.code().or_else(|| status.signal().map(|s| 128 + s));
                (c, status.success())
            }
            None => (None, false),
        };

        if !unhealthy {
            append_log_line(
                &log_writer,
                "sys",
                &format!(
                    "exited '{}' (pid={}, code={})",
                    name,
                    pid,
                    code.map(|c| c.to_string())
                        .unwrap_or_else(|| "?".to_string())
                ),
            )
            .await;
        }

        let should_restart = unhealthy
            || match cfg.restart {
                crate::config::RestartPolicy::Always => true,
                crate::config::RestartPolicy::OnFailure => !success,
                crate::config::RestartPolicy::Never => false,
            };

        let run_duration = run_started.elapsed();
        if !unhealthy && run_duration >= Duration::from_secs(cfg.stable_window_secs) {
            consecutive_failures = 0;
        } else {
            consecutive_failures = consecutive_failures.saturating_add(1);
        }

        {
            let mut rt = entry.lock().await;
            rt.last_exit_code = code;
            rt.pid = None;
            rt.started_at = None;
            if !should_restart {
                rt.state = "exited".to_string();
                break;
            }
            if cfg.max_restarts > 0 && consecutive_failures >= cfg.max_restarts {
                rt.state = "failed".to_string();
                drop(rt);
                append_log_line(
                    &log_writer,
                    "sys",
                    &format!(
                        "'{}' reached max_restarts ({}); marking state=failed",
                        name, cfg.max_restarts
                    ),
                )
                .await;
                break;
            }
            rt.state = "backoff".to_string();
        }

        let delay_ms = compute_backoff_delay_ms(
            cfg.restart_delay_ms,
            cfg.max_restart_delay_ms,
            consecutive_failures,
        );
        append_log_line(
            &log_writer,
            "sys",
            &format!(
                "backoff {}ms before restart (failure {}/{})",
                delay_ms,
                consecutive_failures,
                if cfg.max_restarts == 0 {
                    "inf".to_string()
                } else {
                    cfg.max_restarts.to_string()
                }
            ),
        )
        .await;

        if wait_or_stop(&mut stop_rx, Duration::from_millis(delay_ms)).await {
            let mut rt = entry.lock().await;
            rt.state = "stopped".to_string();
            break;
        }

        let mut rt = entry.lock().await;
        rt.restarts = rt.restarts.saturating_add(1);
    }
}

async fn terminate_child(pid: u32, child: &mut tokio::process::Child) {
    if pid > 0 {
        if !signal_process_group(pid, libc::SIGTERM) {
            let _ = unsafe { libc::kill(pid as i32, libc::SIGTERM) };
        }
    } else {
        let _ = child.start_kill();
    }

    match tokio::time::timeout(Duration::from_secs(5), child.wait()).await {
        Ok(_) => {
            if pid > 0 {
                cleanup_process_group(pid).await;
            }
        }
        Err(_) => {
            if pid > 0 {
                if !signal_process_group(pid, libc::SIGKILL) {
                    let _ = unsafe { libc::kill(pid as i32, libc::SIGKILL) };
                }
            } else {
                let _ = child.kill().await;
            }
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            if pid > 0 {
                cleanup_process_group(pid).await;
            }
        }
    }
}

/// Signals only the process group `-pgid` without falling back to a bare PID.
/// Safe to use after `child.wait()` has already reaped the group leader.
fn signal_process_group(pgid: u32, sig: i32) -> bool {
    unsafe { libc::kill(-(pgid as i32), sig) == 0 }
}

/// Sends SIGTERM to surviving grandchildren in `pgid`, waits up to 1s for clean
/// exit, and escalates to SIGKILL only if members remain alive.
async fn cleanup_process_group(pgid: u32) {
    if pgid == 0 || !signal_process_group(pgid, 0) {
        return;
    }
    let _ = signal_process_group(pgid, libc::SIGTERM);
    let deadline = Instant::now() + Duration::from_millis(1000);
    while Instant::now() < deadline {
        if !signal_process_group(pgid, 0) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _ = signal_process_group(pgid, libc::SIGKILL);
}

async fn wait_or_stop(stop_rx: &mut watch::Receiver<LoopSignal>, dur: Duration) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(dur) => false,
        _ = stop_rx.changed() => *stop_rx.borrow() == LoopSignal::Stop,
    }
}

struct LogWriter {
    path: PathBuf,
    rotated_path: PathBuf,
}

impl LogWriter {
    fn write_line(&self, stream: &str, text: &str) {
        if let Ok(meta) = fs::metadata(&self.path) {
            if meta.len() >= MAX_LOG_BYTES {
                let _ = fs::rename(&self.path, &self.rotated_path);
            }
        }
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&self.path)
        {
            let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600));
            let line = format!("[{}] [{}] {}\n", utc_timestamp_now(), stream, text);
            let _ = f.write_all(line.as_bytes());
        }
    }
}

async fn append_log_line(writer: &Arc<Mutex<LogWriter>>, stream: &str, text: &str) {
    let w = writer.lock().await;
    w.write_line(stream, text);
}

fn utc_timestamp_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format_unix_utc(secs)
}

pub fn format_unix_utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let tod = secs % 86_400;
    let hour = tod / 3600;
    let min = (tod % 3600) / 60;
    let sec = tod % 60;

    // Howard Hinnant's civil_from_days algorithm
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };

    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        y, m, d, hour, min, sec
    )
}

#[allow(dead_code)]
fn _unused(_p: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_unix_utc() {
        assert_eq!(format_unix_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_unix_utc(1_700_000_000), "2023-11-14T22:13:20Z");
    }

    #[test]
    fn test_compute_backoff_delay_ms() {
        assert_eq!(compute_backoff_delay_ms(1000, 30_000, 0), 1000);
        assert_eq!(compute_backoff_delay_ms(1000, 30_000, 1), 1000);
        assert_eq!(compute_backoff_delay_ms(1000, 30_000, 2), 2000);
        assert_eq!(compute_backoff_delay_ms(1000, 30_000, 3), 4000);
        assert_eq!(compute_backoff_delay_ms(1000, 30_000, 6), 30_000);
        assert_eq!(compute_backoff_delay_ms(1000, 30_000, 100), 30_000);
        // max_ms smaller than base_ms clamps up to base_ms
        assert_eq!(compute_backoff_delay_ms(5000, 1000, 1), 5000);
        // overflow safety
        assert_eq!(
            compute_backoff_delay_ms(u64::MAX / 2, u64::MAX, 5),
            u64::MAX
        );
    }
}
