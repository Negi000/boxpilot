use crate::config::{
    extract_listen_port, load_config, normalize_route_prefix, normalize_unit_name,
    normalize_upstream_addr, sample_config_toml, save_config, validate_service_name, RestartPolicy,
    RouteConfig, ServiceConfig, StatePaths,
};
use crate::daemon::{ensure_daemon_running, is_daemon_running, run_daemon, send_request};
use crate::doctor::{self, format_bytes};
use crate::protocol::{ProxyStatus, Request, ServiceStatus};
use crate::tunnel::{
    ensure_cloudflared, extract_trycloudflare_url, fetch_request, TUNNEL_SERVICE_NAME,
};
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::net::TcpStream;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const AUTOSTART_BEGIN: &str = "# >>> hakokeel autostart >>>";
const AUTOSTART_END: &str = "# <<< hakokeel autostart <<<";

#[derive(Parser)]
#[command(
    name = "hakokeel",
    version,
    about = "Rootless process supervisor & single-port reverse proxy for restricted Linux sandboxes and VPS"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Inspect OS, cgroup v2 quotas, sandbox capabilities, and listening TCP ports
    Doctor {
        /// Output diagnostics as pretty JSON
        #[arg(long)]
        json: bool,
    },
    /// Create a sample hakokeel.toml if it does not already exist
    Init {
        /// Custom config file path
        #[arg(short, long)]
        config: Option<PathBuf>,
    },
    /// Ensure daemon is running, reload config, and start autostart services
    Up {
        /// Wait until services with health_port accept TCP connections
        #[arg(long)]
        wait_ready: bool,
        /// Readiness timeout in seconds
        #[arg(long, default_value_t = 30)]
        timeout_secs: u64,
    },
    /// Register and start a supervised service
    Run {
        /// Service name
        name: String,
        /// Working directory
        #[arg(long)]
        cwd: Option<String>,
        /// Restart policy
        #[arg(long, value_enum, default_value_t = RestartPolicy::Always)]
        restart: RestartPolicy,
        /// Optional TCP port to check for readiness and runtime liveness
        #[arg(long)]
        health_port: Option<u16>,
        /// Maximum consecutive restarts before marking failed (0 = unlimited)
        #[arg(long, default_value_t = 10)]
        max_restarts: u32,
        /// Runtime TCP health-check interval in seconds (0 = disable)
        #[arg(long, default_value_t = 10)]
        health_check_interval_secs: u64,
        /// Environment variable (KEY=VALUE), repeatable
        #[arg(long = "env")]
        envs: Vec<String>,
        /// Wait until health_port accepts TCP connections
        #[arg(long)]
        wait_ready: bool,
        /// Readiness timeout in seconds
        #[arg(long, default_value_t = 30)]
        timeout_secs: u64,
        /// Command to run (after --)
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Show status of all supervised services, proxy, and tunnel
    #[command(visible_alias = "ps")]
    Status {
        /// Output status as pretty JSON
        #[arg(long)]
        json: bool,
    },
    /// Start a configured service
    Start {
        name: String,
        #[arg(long)]
        wait_ready: bool,
        #[arg(long, default_value_t = 30)]
        timeout_secs: u64,
    },
    /// Stop a running service
    Stop { name: String },
    /// Restart a service
    Restart {
        name: String,
        #[arg(long)]
        wait_ready: bool,
        #[arg(long, default_value_t = 30)]
        timeout_secs: u64,
    },
    /// Stop and remove a service from hakokeel.toml
    Rm { name: String },
    /// View service logs
    Logs {
        name: String,
        /// Number of trailing lines to show
        #[arg(short = 'n', long, default_value_t = 50)]
        lines: usize,
        /// Follow new log lines
        #[arg(short = 'f', long)]
        follow: bool,
    },
    /// Manage the built-in single-port HTTP/WebSocket/static reverse proxy
    Proxy {
        #[command(subcommand)]
        action: ProxyCommands,
    },
    /// Manage zero-port public HTTPS exposure via Cloudflare Tunnel
    Tunnel {
        #[command(subcommand)]
        action: TunnelCommands,
    },
    /// Manage Docker-free self-hosted Supabase Core (PostgreSQL + PostgREST + Auth)
    Supabase {
        #[command(subcommand)]
        action: SupabaseCommands,
    },
    /// Send an HTTP/HTTPS request using built-in Rust TLS (no curl/wget/ca-certs needed)
    Fetch {
        url: String,
        /// HTTP method (GET, POST, PATCH, DELETE, etc.)
        #[arg(short = 'X', long = "method", default_value = "GET")]
        method: String,
        /// Request header ('Name: Value'), repeatable
        #[arg(short = 'H', long = "header")]
        headers: Vec<String>,
        /// Request body string
        #[arg(short = 'd', long = "data")]
        data: Option<String>,
        /// Optional output file path (prints to stdout when omitted)
        #[arg(short = 'o', long = "output")]
        output: Option<PathBuf>,
    },
    /// Open interactive real-time TUI dashboard
    #[command(visible_aliases = ["ui", "dash"])]
    Top {
        /// Render a single snapshot to stdout (works without a TTY)
        #[arg(long)]
        once: bool,
        /// Refresh interval in milliseconds
        #[arg(long, default_value_t = 500)]
        interval_ms: u64,
    },
    /// Stop all services, proxy, and shut down the daemon
    Down,
    /// Configure automatic `hakokeel up` on login shell startup (~/.profile)
    Autostart {
        #[arg(long, conflicts_with_all = ["disable", "status"])]
        enable: bool,
        #[arg(long, conflicts_with_all = ["enable", "status"])]
        disable: bool,
        #[arg(long, conflicts_with_all = ["enable", "disable"])]
        status: bool,
    },
    /// Check for or install the latest hakokeel release (SHA-256 verified)
    Update {
        /// Only check if a newer release is available without modifying the binary
        #[arg(long)]
        check: bool,
        /// Output update check result as JSON (with --check)
        #[arg(long)]
        json: bool,
        /// Specific release tag to install (e.g. v0.6.3)
        #[arg(long = "version")]
        target_version: Option<String>,
        /// Restart the running hakokeel daemon after updating (briefly restarts supervised services)
        #[arg(long)]
        restart: bool,
        /// Reinstall even if already on the latest version
        #[arg(long)]
        force: bool,
    },
    /// Install non-systemd compatibility symlinks (e.g. /usr/local/bin/systemctl)
    InstallShims,
    /// Internal background daemon entrypoint
    #[command(hide = true)]
    DaemonRun,
}

#[derive(Subcommand)]
pub enum ProxyCommands {
    /// Show reverse proxy status and mounted routes
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Enable the built-in reverse proxy
    Enable {
        /// Address and port to bind (e.g. 127.0.0.1:18080 or 0.0.0.0:18080)
        #[arg(long)]
        listen: Option<String>,
    },
    /// Disable the built-in reverse proxy
    Disable,
    /// Mount a route prefix to an upstream HTTP/WebSocket port or static directory
    Route {
        /// Path prefix (e.g. /, /game, /ai)
        prefix: String,
        /// Upstream host:port or http://host:port
        #[arg(long, conflicts_with = "static_dir")]
        upstream: Option<String>,
        /// Local directory containing static files (e.g. HTML5/Wasm game)
        #[arg(long, conflicts_with = "upstream")]
        static_dir: Option<PathBuf>,
        /// Keep the matched prefix when forwarding to upstream
        #[arg(long)]
        no_strip_prefix: bool,
    },
    /// Remove a mounted route prefix
    Rm { prefix: String },
}

#[derive(Subcommand)]
pub enum TunnelCommands {
    /// Start a Cloudflare Quick Tunnel (or named tunnel with --token)
    Start {
        /// Target local URL (defaults to hakokeel proxy on 127.0.0.1:<port>)
        #[arg(long)]
        target: Option<String>,
        /// Optional Cloudflare Tunnel token for a persistent custom domain
        #[arg(long)]
        token: Option<String>,
    },
    /// Show tunnel status and current trycloudflare.com URL
    Status,
    /// Stop and remove the tunnel service
    Stop,
}

#[derive(Subcommand)]
pub enum SupabaseCommands {
    /// Provision and start PostgreSQL (+ optional pgvector), Auth, PostgREST, and API gateway
    Up {
        /// Public base URL for Auth callbacks/issuer (defaults to http://127.0.0.1:<proxy_port>)
        #[arg(long)]
        public_url: Option<String>,
        /// Skip attempting optional pgvector package installation
        #[arg(long)]
        no_pgvector: bool,
    },
    /// Show status and memory RSS of Supabase services
    Status,
    /// Print Supabase URL, anon/service_role keys, and DATABASE_URL
    Keys {
        #[arg(long, conflicts_with = "json")]
        env: bool,
        #[arg(long, conflicts_with = "env")]
        json: bool,
    },
    /// Execute SQL against the Supabase database and reload PostgREST schema cache
    Sql {
        /// Inline SQL query
        query: Option<String>,
        /// Path to a .sql file
        #[arg(short = 'f', long = "file")]
        file: Option<PathBuf>,
    },
    /// Stop Supabase services (preserves data unless --purge is passed)
    Down {
        /// Delete database data directory and generated secrets
        #[arg(long)]
        purge: bool,
    },
}

pub fn run_entrypoint() -> Result<()> {
    let argv0 = std::env::args().next().unwrap_or_default();
    let prog_name = Path::new(&argv0)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("hakokeel");

    if prog_name == "systemctl" {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let code = run_systemctl_shim(&args)?;
        std::process::exit(code);
    }

    let cli = Cli::parse();
    let paths = StatePaths::resolve();

    match cli.command {
        Commands::Doctor { json } => {
            let report = doctor::collect_report();
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", doctor::format_report(&report));
            }
        }
        Commands::Init { config } => {
            let path = config.unwrap_or_else(|| paths.config.clone());
            if path.exists() {
                println!("config already exists: {}", path.display());
            } else {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&path, sample_config_toml())?;
                println!("created sample config: {}", path.display());
            }
        }
        Commands::Up {
            wait_ready,
            timeout_secs,
        } => {
            ensure_daemon_running(&paths)?;
            let resp = send_request(&paths, &Request::Reload)?;
            if !resp.ok {
                anyhow::bail!("{}", resp.message);
            }
            println!("{}", resp.message);
            if wait_ready {
                let status_resp = send_request(&paths, &Request::Status)?;
                if let Some(svcs) = status_resp.services {
                    wait_for_ports(&svcs, None, timeout_secs)?;
                }
            }
        }
        Commands::Run {
            name,
            cwd,
            restart,
            health_port,
            max_restarts,
            health_check_interval_secs,
            envs,
            wait_ready,
            timeout_secs,
            command,
        } => {
            validate_service_name(&name)?;
            let cmd_str = build_command_string(&command);
            let mut env_map = BTreeMap::new();
            for item in envs {
                let (k, v) = item
                    .split_once('=')
                    .with_context(|| format!("invalid --env '{}': expected KEY=VALUE", item))?;
                env_map.insert(k.to_string(), v.to_string());
            }

            paths.ensure_dirs()?;
            let mut cfg = load_config(&paths.config)?;
            cfg.services.insert(
                name.clone(),
                ServiceConfig {
                    command: cmd_str,
                    cwd,
                    env: env_map,
                    restart,
                    restart_delay_ms: 2000,
                    max_restarts,
                    autostart: true,
                    health_port,
                    health_check_interval_secs,
                    ..ServiceConfig::default()
                },
            );
            save_config(&paths.config, &cfg)?;

            ensure_daemon_running(&paths)?;
            let resp = send_request(&paths, &Request::Start { name: name.clone() })?;
            if !resp.ok {
                anyhow::bail!("{}", resp.message);
            }
            println!("{}", resp.message);
            if wait_ready {
                let status_resp = send_request(&paths, &Request::Status)?;
                if let Some(svcs) = status_resp.services {
                    wait_for_ports(&svcs, Some(&name), timeout_secs)?;
                }
            }
        }
        Commands::Status { json } => {
            let daemon_up = is_daemon_running(&paths);
            let (mut services, proxy) = if daemon_up {
                let resp = send_request(&paths, &Request::Status)?;
                (resp.services.unwrap_or_default(), resp.proxy)
            } else {
                (Vec::new(), None)
            };
            refresh_service_memory(&mut services);
            if json {
                println!("{}", serde_json::to_string_pretty(&services)?);
            } else {
                let tunnel_url = read_active_tunnel_url(&paths, &services);
                print_status_table(&services, daemon_up, proxy.as_ref(), tunnel_url.as_deref());
            }
        }
        Commands::Start {
            name,
            wait_ready,
            timeout_secs,
        } => {
            let name = normalize_unit_name(&name);
            ensure_daemon_running(&paths)?;
            let resp = send_request(&paths, &Request::Start { name: name.clone() })?;
            if !resp.ok {
                anyhow::bail!("{}", resp.message);
            }
            println!("{}", resp.message);
            if wait_ready {
                let status_resp = send_request(&paths, &Request::Status)?;
                if let Some(svcs) = status_resp.services {
                    wait_for_ports(&svcs, Some(&name), timeout_secs)?;
                }
            }
        }
        Commands::Stop { name } => {
            let name = normalize_unit_name(&name);
            if !is_daemon_running(&paths) {
                println!("daemon is not running");
                return Ok(());
            }
            let resp = send_request(&paths, &Request::Stop { name })?;
            if !resp.ok {
                anyhow::bail!("{}", resp.message);
            }
            println!("{}", resp.message);
        }
        Commands::Restart {
            name,
            wait_ready,
            timeout_secs,
        } => {
            let name = normalize_unit_name(&name);
            ensure_daemon_running(&paths)?;
            let resp = send_request(&paths, &Request::Restart { name: name.clone() })?;
            if !resp.ok {
                anyhow::bail!("{}", resp.message);
            }
            println!("{}", resp.message);
            if wait_ready {
                let status_resp = send_request(&paths, &Request::Status)?;
                if let Some(svcs) = status_resp.services {
                    wait_for_ports(&svcs, Some(&name), timeout_secs)?;
                }
            }
        }
        Commands::Rm { name } => {
            let name = normalize_unit_name(&name);
            if is_daemon_running(&paths) {
                let resp = send_request(&paths, &Request::Remove { name: name.clone() })?;
                if !resp.ok {
                    anyhow::bail!("{}", resp.message);
                }
                println!("{}", resp.message);
            }
            let mut cfg = load_config(&paths.config)?;
            if cfg.services.remove(&name).is_some() {
                save_config(&paths.config, &cfg)?;
                println!("removed '{}' from {}", name, paths.config.display());
            } else {
                println!("service '{}' not in {}", name, paths.config.display());
            }
        }
        Commands::Logs {
            name,
            lines,
            follow,
        } => {
            let name = normalize_unit_name(&name);
            let log_path = paths.service_log(&name);
            show_logs(&log_path, lines, follow)?;
        }
        Commands::Proxy { action } => {
            handle_proxy_command(&paths, action)?;
        }
        Commands::Tunnel { action } => {
            handle_tunnel_command(&paths, action)?;
        }
        Commands::Supabase { action } => match action {
            SupabaseCommands::Up {
                public_url,
                no_pgvector,
            } => {
                crate::supabase::supabase_up(&paths, public_url, !no_pgvector)?;
            }
            SupabaseCommands::Status => {
                crate::supabase::supabase_status(&paths)?;
            }
            SupabaseCommands::Keys { env, json } => {
                crate::supabase::supabase_keys(&paths, env, json)?;
            }
            SupabaseCommands::Sql { query, file } => {
                crate::supabase::supabase_sql(&paths, query, file)?;
            }
            SupabaseCommands::Down { purge } => {
                crate::supabase::supabase_down(&paths, purge)?;
            }
        },
        Commands::Fetch {
            url,
            method,
            headers,
            data,
            output,
        } => {
            fetch_request(&method, &url, &headers, data.as_deref(), output.as_deref())?;
        }
        Commands::Top { once, interval_ms } => {
            crate::tui::run_top(&paths, once, interval_ms)?;
        }
        Commands::Down => {
            if !is_daemon_running(&paths) {
                println!("hakokeel daemon is not running");
                return Ok(());
            }
            let resp = send_request(&paths, &Request::Shutdown)?;
            if !resp.ok {
                anyhow::bail!("{}", resp.message);
            }
            println!("{}", resp.message);
            let deadline = Instant::now() + Duration::from_secs(9);
            while Instant::now() < deadline && is_daemon_running(&paths) {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        Commands::Autostart {
            enable,
            disable,
            status,
        } => {
            let profile = profile_path()?;
            if enable {
                set_autostart(&profile, true)?;
                println!("enabled hakokeel autostart in {}", profile.display());
            } else if disable {
                set_autostart(&profile, false)?;
                println!("disabled hakokeel autostart in {}", profile.display());
            } else {
                let _ = status;
                let enabled = is_autostart_enabled(&profile);
                println!(
                    "autostart: {} ({})",
                    if enabled { "enabled" } else { "disabled" },
                    profile.display()
                );
            }
        }
        Commands::Update {
            check,
            json,
            target_version,
            restart,
            force,
        } => {
            if check {
                let res = crate::update::check_for_update(&paths, true)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&res)?);
                } else if res.update_available {
                    println!(
                        "update available: {} -> {} ({})",
                        res.current_version, res.latest_version, res.release_url
                    );
                    println!("Run 'hakokeel update' to upgrade.");
                } else {
                    println!("hakokeel is up to date ({})", res.current_version);
                }
            } else {
                match crate::update::perform_self_update(&paths, target_version.as_deref(), force)?
                {
                    crate::update::UpdateOutcome::AlreadyUpToDate { version } => {
                        println!("hakokeel is already up to date ({})", version);
                    }
                    crate::update::UpdateOutcome::Updated {
                        from,
                        to,
                        binary_path,
                    } => {
                        println!(
                            "updated hakokeel {} -> {} ({})",
                            from,
                            to,
                            binary_path.display()
                        );
                        if is_daemon_running(&paths) {
                            if restart {
                                let _ = send_request(&paths, &Request::Shutdown);
                                let deadline = Instant::now() + Duration::from_secs(9);
                                while Instant::now() < deadline && is_daemon_running(&paths) {
                                    std::thread::sleep(Duration::from_millis(100));
                                }
                                let st = std::process::Command::new(&binary_path)
                                    .arg("up")
                                    .status()
                                    .context("failed to restart updated hakokeel daemon")?;
                                if !st.success() {
                                    anyhow::bail!("restarting updated daemon failed ({})", st);
                                }
                            } else {
                                println!(
                                    "note: running daemon keeps existing services uninterrupted; run 'hakokeel down && hakokeel up' (or 'hakokeel update --restart') when ready to reload the daemon."
                                );
                            }
                        }
                    }
                }
            }
        }
        Commands::InstallShims => {
            install_shims()?;
        }
        Commands::DaemonRun => {
            run_daemon(paths)?;
        }
    }

    Ok(())
}

fn handle_proxy_command(paths: &StatePaths, action: ProxyCommands) -> Result<()> {
    match action {
        ProxyCommands::Status { json } => {
            let status = if is_daemon_running(paths) {
                let resp = send_request(paths, &Request::Status)?;
                resp.proxy
            } else {
                let cfg = load_config(&paths.config)?;
                Some(ProxyStatus {
                    enabled: cfg.proxy.enabled,
                    listening: false,
                    listen: cfg.proxy.listen,
                    routes: cfg.proxy.routes,
                    last_error: None,
                })
            };
            let st = status.context("daemon did not return proxy status")?;
            if json {
                println!("{}", serde_json::to_string_pretty(&st)?);
            } else {
                let state = if !st.enabled {
                    "disabled"
                } else if st.listening {
                    "listening"
                } else {
                    "error"
                };
                println!("Proxy: {} ({})", state, st.listen);
                if let Some(ref err) = st.last_error {
                    println!("Error: {}", err);
                }
                if st.routes.is_empty() {
                    println!("Routes: (none)");
                } else {
                    println!("Routes:");
                    for (prefix, cfg) in &st.routes {
                        let target = if let Some(ref u) = cfg.upstream {
                            format!("upstream -> {} (strip_prefix={})", u, cfg.strip_prefix)
                        } else if let Some(ref s) = cfg.static_dir {
                            format!("static -> {}", s)
                        } else {
                            "unconfigured".to_string()
                        };
                        println!("  {:<16} {}", prefix, target);
                    }
                }
            }
        }
        ProxyCommands::Enable { listen } => {
            paths.ensure_dirs()?;
            let mut cfg = load_config(&paths.config)?;
            cfg.proxy.enabled = true;
            if let Some(addr) = listen {
                extract_listen_port(&addr)?;
                cfg.proxy.listen = addr;
            }
            save_config(&paths.config, &cfg)?;
            ensure_daemon_running(paths)?;
            let resp = send_request(paths, &Request::Reload)?;
            if !resp.ok {
                anyhow::bail!("{}", resp.message);
            }
            println!("{}", resp.message);
        }
        ProxyCommands::Disable => {
            let mut cfg = load_config(&paths.config)?;
            cfg.proxy.enabled = false;
            save_config(&paths.config, &cfg)?;
            if is_daemon_running(paths) {
                let resp = send_request(paths, &Request::Reload)?;
                if !resp.ok {
                    anyhow::bail!("{}", resp.message);
                }
                println!("{}", resp.message);
            } else {
                println!("proxy disabled in {}", paths.config.display());
            }
        }
        ProxyCommands::Route {
            prefix,
            upstream,
            static_dir,
            no_strip_prefix,
        } => {
            let norm_prefix = normalize_route_prefix(&prefix)?;
            let route_cfg = match (upstream, static_dir) {
                (Some(u), None) => RouteConfig {
                    upstream: Some(normalize_upstream_addr(&u)?),
                    static_dir: None,
                    strip_prefix: !no_strip_prefix,
                    cors: false,
                    supabase_apikey_auth: false,
                },
                (None, Some(d)) => {
                    let abs = fs::canonicalize(&d)
                        .with_context(|| format!("static_dir '{}' not found", d.display()))?;
                    if !abs.is_dir() {
                        anyhow::bail!("static_dir '{}' is not a directory", abs.display());
                    }
                    RouteConfig {
                        upstream: None,
                        static_dir: Some(abs.to_string_lossy().into_owned()),
                        strip_prefix: true,
                        cors: false,
                        supabase_apikey_auth: false,
                    }
                }
                _ => anyhow::bail!("specify exactly one of --upstream or --static-dir"),
            };

            paths.ensure_dirs()?;
            let mut cfg = load_config(&paths.config)?;
            cfg.proxy.enabled = true;
            cfg.proxy.routes.insert(norm_prefix.clone(), route_cfg);
            save_config(&paths.config, &cfg)?;

            ensure_daemon_running(paths)?;
            let resp = send_request(paths, &Request::Reload)?;
            if !resp.ok {
                anyhow::bail!("{}", resp.message);
            }
            println!("mounted '{}' ({})", norm_prefix, resp.message);
        }
        ProxyCommands::Rm { prefix } => {
            let norm_prefix = normalize_route_prefix(&prefix)?;
            let mut cfg = load_config(&paths.config)?;
            let removed = cfg.proxy.routes.remove(&norm_prefix).is_some();
            save_config(&paths.config, &cfg)?;
            if is_daemon_running(paths) {
                let resp = send_request(paths, &Request::Reload)?;
                if !resp.ok {
                    anyhow::bail!("{}", resp.message);
                }
            }
            if removed {
                println!("removed route '{}'", norm_prefix);
            } else {
                println!("route '{}' was not configured", norm_prefix);
            }
        }
    }
    Ok(())
}

pub(crate) fn start_tunnel(
    paths: &StatePaths,
    target: Option<String>,
    token: Option<String>,
) -> Result<String> {
    paths.ensure_dirs()?;
    let mut cfg = load_config(&paths.config)?;

    let tunnel_target = match target {
        Some(t) => t,
        None => {
            cfg.proxy.enabled = true;
            let port = extract_listen_port(&cfg.proxy.listen)?;
            format!("http://127.0.0.1:{}", port)
        }
    };

    let (cloudflared_bin, cert_path) = ensure_cloudflared(paths)?;

    let log_path = paths.service_log(TUNNEL_SERVICE_NAME);
    let _ = fs::remove_file(&log_path);

    let cmd_args = if token.is_some() {
        vec![
            cloudflared_bin.to_string_lossy().into_owned(),
            "tunnel".to_string(),
            "--no-autoupdate".to_string(),
            "--protocol".to_string(),
            "http2".to_string(),
            "run".to_string(),
        ]
    } else {
        vec![
            cloudflared_bin.to_string_lossy().into_owned(),
            "tunnel".to_string(),
            "--no-autoupdate".to_string(),
            "--protocol".to_string(),
            "http2".to_string(),
            "--url".to_string(),
            tunnel_target.clone(),
        ]
    };

    let mut env = BTreeMap::new();
    env.insert(
        "SSL_CERT_FILE".to_string(),
        cert_path.to_string_lossy().into_owned(),
    );
    if let Some(ref tok) = token {
        env.insert("TUNNEL_TOKEN".to_string(), tok.clone());
    }

    cfg.services.insert(
        TUNNEL_SERVICE_NAME.to_string(),
        ServiceConfig {
            command: build_command_string(&cmd_args),
            cwd: None,
            env,
            restart: RestartPolicy::Always,
            restart_delay_ms: 3000,
            autostart: true,
            health_port: None,
            ..ServiceConfig::default()
        },
    );
    save_config(&paths.config, &cfg)?;

    ensure_daemon_running(paths)?;
    let reload = send_request(paths, &Request::Reload)?;
    if !reload.ok {
        anyhow::bail!("{}", reload.message);
    }
    let _ = send_request(
        paths,
        &Request::Restart {
            name: TUNNEL_SERVICE_NAME.to_string(),
        },
    )?;

    if token.is_some() {
        return Ok(format!(
            "named tunnel active (service '{}')",
            TUNNEL_SERVICE_NAME
        ));
    }

    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if let Ok(log) = fs::read_to_string(&log_path) {
            if let Some(url) = extract_trycloudflare_url(&log) {
                return Ok(url);
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    anyhow::bail!(
        "URL not printed within 20s; check `hakokeel logs {}`",
        TUNNEL_SERVICE_NAME
    )
}

pub(crate) fn stop_tunnel(paths: &StatePaths) -> Result<bool> {
    if is_daemon_running(paths) {
        let _ = send_request(
            paths,
            &Request::Remove {
                name: TUNNEL_SERVICE_NAME.to_string(),
            },
        )?;
    }
    let mut cfg = load_config(&paths.config)?;
    let removed = cfg.services.remove(TUNNEL_SERVICE_NAME).is_some();
    save_config(&paths.config, &cfg)?;
    Ok(removed)
}

fn handle_tunnel_command(paths: &StatePaths, action: TunnelCommands) -> Result<()> {
    match action {
        TunnelCommands::Start { target, token } => {
            if token.is_none() {
                eprintln!("starting Cloudflare Quick Tunnel ...");
            }
            match start_tunnel(paths, target, token.clone()) {
                Ok(info) => {
                    if token.is_some() {
                        println!("{}", info);
                    } else {
                        println!("tunnel ready: {}", info);
                    }
                }
                Err(e) => {
                    if e.to_string().contains("URL not printed within 20s") {
                        println!("tunnel started, but {}", e);
                    } else {
                        return Err(e);
                    }
                }
            }
        }
        TunnelCommands::Status => {
            if !is_daemon_running(paths) {
                println!("tunnel: stopped (daemon is not running)");
                return Ok(());
            }
            let resp = send_request(paths, &Request::Status)?;
            let svcs = resp.services.unwrap_or_default();
            if let Some(svc) = svcs.iter().find(|s| s.name == TUNNEL_SERVICE_NAME) {
                println!(
                    "tunnel: {} (pid={}, restarts={})",
                    svc.state,
                    svc.pid
                        .map(|p| p.to_string())
                        .unwrap_or_else(|| "-".to_string()),
                    svc.restarts
                );
                if let Some(url) = read_active_tunnel_url(paths, &svcs) {
                    println!("url:    {}", url);
                }
            } else {
                println!("tunnel: not configured");
            }
        }
        TunnelCommands::Stop => {
            if stop_tunnel(paths)? {
                println!("stopped and removed '{}'", TUNNEL_SERVICE_NAME);
            } else {
                println!("tunnel was not configured");
            }
        }
    }
    Ok(())
}

pub(crate) fn read_active_tunnel_url(
    paths: &StatePaths,
    services: &[ServiceStatus],
) -> Option<String> {
    let running = services
        .iter()
        .any(|s| s.name == TUNNEL_SERVICE_NAME && s.state == "running");
    if !running {
        return None;
    }
    let log_path = paths.service_log(TUNNEL_SERVICE_NAME);
    let content = fs::read_to_string(log_path).ok()?;
    extract_trycloudflare_url(&content)
}

fn run_systemctl_shim(args: &[String]) -> Result<i32> {
    let paths = StatePaths::resolve();

    let mut positional: Vec<&str> = Vec::new();
    for arg in args {
        match arg.as_str() {
            "--version" => {
                println!("hakokeel systemctl-compat {}", env!("CARGO_PKG_VERSION"));
                return Ok(0);
            }
            "--no-pager" | "--quiet" | "-q" | "--plain" | "--no-legend" => {}
            _ if arg.starts_with('-') => {}
            other => positional.push(other),
        }
    }

    let cmd = positional.first().copied().unwrap_or("list-units");
    match cmd {
        "start" => {
            let unit = match positional.get(1) {
                Some(u) => normalize_unit_name(u),
                None => {
                    eprintln!("systemctl (hakokeel): missing unit name");
                    return Ok(1);
                }
            };
            ensure_daemon_running(&paths)?;
            let resp = send_request(&paths, &Request::Start { name: unit })?;
            if resp.ok {
                println!("{}", resp.message);
                Ok(0)
            } else {
                eprintln!("{}", resp.message);
                Ok(1)
            }
        }
        "stop" => {
            let unit = match positional.get(1) {
                Some(u) => normalize_unit_name(u),
                None => {
                    eprintln!("systemctl (hakokeel): missing unit name");
                    return Ok(1);
                }
            };
            if !is_daemon_running(&paths) {
                return Ok(0);
            }
            let resp = send_request(&paths, &Request::Stop { name: unit })?;
            if resp.ok {
                println!("{}", resp.message);
                Ok(0)
            } else {
                eprintln!("{}", resp.message);
                Ok(1)
            }
        }
        "restart" => {
            let unit = match positional.get(1) {
                Some(u) => normalize_unit_name(u),
                None => {
                    eprintln!("systemctl (hakokeel): missing unit name");
                    return Ok(1);
                }
            };
            ensure_daemon_running(&paths)?;
            let resp = send_request(&paths, &Request::Restart { name: unit })?;
            if resp.ok {
                println!("{}", resp.message);
                Ok(0)
            } else {
                eprintln!("{}", resp.message);
                Ok(1)
            }
        }
        "daemon-reload" => {
            ensure_daemon_running(&paths)?;
            let resp = send_request(&paths, &Request::Reload)?;
            if resp.ok {
                println!("{}", resp.message);
                Ok(0)
            } else {
                eprintln!("{}", resp.message);
                Ok(1)
            }
        }
        "is-active" => {
            let unit = match positional.get(1) {
                Some(u) => normalize_unit_name(u),
                None => {
                    println!("inactive");
                    return Ok(3);
                }
            };
            if !is_daemon_running(&paths) {
                println!("inactive");
                return Ok(3);
            }
            let resp = send_request(&paths, &Request::Status)?;
            let state = resp
                .services
                .unwrap_or_default()
                .into_iter()
                .find(|s| s.name == unit)
                .map(|s| s.state);
            match state.as_deref() {
                Some("running") => {
                    println!("active");
                    Ok(0)
                }
                Some("failed") => {
                    println!("failed");
                    Ok(3)
                }
                _ => {
                    println!("inactive");
                    Ok(3)
                }
            }
        }
        "status" => {
            let running = is_daemon_running(&paths);
            let (mut svcs, proxy) = if running {
                let resp = send_request(&paths, &Request::Status)?;
                (resp.services.unwrap_or_default(), resp.proxy)
            } else {
                (Vec::new(), None)
            };
            refresh_service_memory(&mut svcs);
            if let Some(raw_unit) = positional.get(1) {
                let unit = normalize_unit_name(raw_unit);
                if let Some(svc) = svcs.iter().find(|s| s.name == unit) {
                    print_systemctl_unit(svc);
                    Ok(if svc.state == "running" { 0 } else { 3 })
                } else {
                    eprintln!("Unit {}.service could not be found.", unit);
                    Ok(4)
                }
            } else {
                let tunnel_url = read_active_tunnel_url(&paths, &svcs);
                print_status_table(&svcs, running, proxy.as_ref(), tunnel_url.as_deref());
                Ok(if running { 0 } else { 3 })
            }
        }
        "list-units" => {
            let running = is_daemon_running(&paths);
            let (mut svcs, proxy) = if running {
                let resp = send_request(&paths, &Request::Status)?;
                (resp.services.unwrap_or_default(), resp.proxy)
            } else {
                (Vec::new(), None)
            };
            refresh_service_memory(&mut svcs);
            let tunnel_url = read_active_tunnel_url(&paths, &svcs);
            print_status_table(&svcs, running, proxy.as_ref(), tunnel_url.as_deref());
            Ok(0)
        }
        other => {
            eprintln!("systemctl (hakokeel): unsupported subcommand '{}'", other);
            Ok(1)
        }
    }
}

fn refresh_service_memory(services: &mut [ServiceStatus]) {
    for s in services.iter_mut() {
        if s.state == "running" {
            if let Some(pid) = s.pid {
                s.rss_bytes = crate::protocol::read_rss_bytes(pid).or(s.rss_bytes);
            }
        }
    }
}

fn print_systemctl_unit(svc: &ServiceStatus) {
    let active_label = match svc.state.as_str() {
        "running" => "active (running)",
        "backoff" => "activating (auto-restart)",
        "failed" => "failed (start-limit-hit)",
        "stopped" => "inactive (dead)",
        "exited" => "inactive (exited)",
        other => other,
    };
    println!("● {}.service - managed by hakokeel", svc.name);
    println!("   Active: {}", active_label);
    if let Some(pid) = svc.pid {
        println!(" Main PID: {}", pid);
    }
    if let Some(rss) = svc.rss_bytes {
        println!("   Memory: {} (tree PSS/RSS)", format_bytes(rss));
    }
    println!(" Restarts: {}", svc.restarts);
    if let Some(code) = svc.last_exit_code {
        println!("Last Exit: {}", code);
    }
    println!("  Command: {}", svc.command);
}

fn print_status_table(
    services: &[ServiceStatus],
    daemon_up: bool,
    proxy: Option<&ProxyStatus>,
    tunnel_url: Option<&str>,
) {
    if !daemon_up {
        println!("hakokeel daemon is not running.");
        return;
    }
    if let Some(p) = proxy {
        if p.enabled {
            if p.listening {
                println!(
                    "Proxy  : listening on {} ({} route(s))",
                    p.listen,
                    p.routes.len()
                );
            } else {
                println!(
                    "Proxy  : error on {} ({})",
                    p.listen,
                    p.last_error.as_deref().unwrap_or("unknown")
                );
            }
        }
    }
    if let Some(url) = tunnel_url {
        println!("Tunnel : {}", url);
    }
    if services.is_empty() {
        println!("No services registered. Use `hakokeel run <name> -- <cmd>` to add one.");
        return;
    }
    println!(
        "{:<18} {:<10} {:<8} {:<9} {:<9} {:<12} {:<6}",
        "NAME", "STATE", "PID", "UPTIME", "RESTARTS", "MEM(TREE)", "PORT"
    );
    for s in services {
        let pid = s
            .pid
            .map(|p| p.to_string())
            .unwrap_or_else(|| "-".to_string());
        let uptime = s
            .uptime_secs
            .map(format_uptime)
            .unwrap_or_else(|| "-".to_string());
        let mem = s
            .rss_bytes
            .map(|b| format!("{:.1} MiB", b as f64 / (1024.0 * 1024.0)))
            .unwrap_or_else(|| "-".to_string());
        let port = s
            .health_port
            .map(|p| p.to_string())
            .unwrap_or_else(|| "-".to_string());
        println!(
            "{:<18} {:<10} {:<8} {:<9} {:<9} {:<12} {:<6}",
            s.name, s.state, pid, uptime, s.restarts, mem, port
        );
    }
}

pub(crate) fn format_uptime(secs: u64) -> String {
    if secs < 60 {
        format!("{}s", secs)
    } else if secs < 3600 {
        format!("{}m{}s", secs / 60, secs % 60)
    } else {
        format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
    }
}

fn wait_for_ports(
    services: &[ServiceStatus],
    filter_name: Option<&str>,
    timeout_secs: u64,
) -> Result<()> {
    let ports: Vec<(String, u16)> = services
        .iter()
        .filter(|s| filter_name.map(|n| s.name == n).unwrap_or(true))
        .filter_map(|s| s.health_port.map(|p| (s.name.clone(), p)))
        .collect();
    if ports.is_empty() {
        return Ok(());
    }
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    for (name, port) in ports {
        loop {
            if TcpStream::connect_timeout(
                &format!("127.0.0.1:{}", port).parse()?,
                Duration::from_millis(250),
            )
            .is_ok()
            {
                println!("ready: {} (127.0.0.1:{})", name, port);
                break;
            }
            if Instant::now() >= deadline {
                anyhow::bail!("timed out waiting for '{}' on port {}", name, port);
            }
            std::thread::sleep(Duration::from_millis(150));
        }
    }
    Ok(())
}

fn show_logs(log_path: &Path, lines: usize, follow: bool) -> Result<()> {
    if !log_path.exists() {
        println!("(no log file yet: {})", log_path.display());
        if !follow {
            return Ok(());
        }
        while !log_path.exists() {
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    let file =
        File::open(log_path).with_context(|| format!("failed to open {}", log_path.display()))?;
    let reader = BufReader::new(&file);
    let mut ring: Vec<String> = Vec::new();
    for l in reader.lines().map_while(Result::ok) {
        ring.push(l);
    }
    let start = ring.len().saturating_sub(lines);
    for line in &ring[start..] {
        println!("{}", line);
    }

    if !follow {
        return Ok(());
    }

    let mut pos = fs::metadata(log_path).map(|m| m.len()).unwrap_or(0);
    loop {
        std::thread::sleep(Duration::from_millis(200));
        let len = match fs::metadata(log_path) {
            Ok(m) => m.len(),
            Err(_) => continue,
        };
        if len < pos {
            pos = 0;
        }
        if len > pos {
            let mut f = File::open(log_path)?;
            f.seek(SeekFrom::Start(pos))?;
            let mut buf = String::new();
            let n = f.read_to_string(&mut buf)?;
            if n > 0 {
                print!("{}", buf);
                pos += n as u64;
            }
        }
    }
}

fn profile_path() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").context("HOME environment variable is not set")?;
    Ok(PathBuf::from(home).join(".profile"))
}

fn is_autostart_enabled(profile: &Path) -> bool {
    fs::read_to_string(profile)
        .map(|s| s.contains(AUTOSTART_BEGIN))
        .unwrap_or(false)
}

fn set_autostart(profile: &Path, enable: bool) -> Result<()> {
    let content = if profile.exists() {
        fs::read_to_string(profile)?
    } else {
        String::new()
    };

    let stripped = strip_autostart_block(&content);
    let new_content = if enable {
        let exe =
            std::env::current_exe().unwrap_or_else(|_| PathBuf::from("/usr/local/bin/hakokeel"));
        let block = format!(
            "\n{}\n{} up >/dev/null 2>&1 || true\n{}\n",
            AUTOSTART_BEGIN,
            exe.display(),
            AUTOSTART_END
        );
        format!("{}{}", stripped.trim_end(), block)
    } else {
        stripped
    };

    fs::write(profile, new_content)
        .with_context(|| format!("failed to write {}", profile.display()))?;
    Ok(())
}

fn strip_autostart_block(content: &str) -> String {
    const LEGACY_BEGIN: &str = "# >>> boxpilot autostart >>>";
    const LEGACY_END: &str = "# <<< boxpilot autostart <<<";
    let mut out = String::new();
    let mut in_block = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed == AUTOSTART_BEGIN || trimmed == LEGACY_BEGIN {
            in_block = true;
            continue;
        }
        if trimmed == AUTOSTART_END || trimmed == LEGACY_END {
            in_block = false;
            continue;
        }
        if !in_block {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn install_shims() -> Result<()> {
    if Path::new("/run/systemd/system").exists() {
        anyhow::bail!(
            "refusing to install systemctl shim: real systemd detected (/run/systemd/system exists)"
        );
    }
    let exe = std::env::current_exe().context("failed to determine current executable path")?;
    let target = Path::new("/usr/local/bin/systemctl");

    if target.symlink_metadata().is_ok() {
        let existing_link = fs::read_link(target).ok();
        let points_to_hakokeel = existing_link
            .as_ref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .map(|n| n == "hakokeel" || n == "boxpilot")
            .unwrap_or(false);
        if !points_to_hakokeel {
            anyhow::bail!(
                "refusing to overwrite existing {} (not a symlink to hakokeel or legacy boxpilot)",
                target.display()
            );
        }
        fs::remove_file(target)?;
    }

    symlink(&exe, target).with_context(|| {
        format!(
            "failed to symlink {} -> {}",
            target.display(),
            exe.display()
        )
    })?;
    println!("installed shim: {} -> {}", target.display(), exe.display());
    Ok(())
}

pub fn build_command_string(args: &[String]) -> String {
    if args.len() == 1 {
        return args[0].clone();
    }
    args.iter()
        .map(|a| sh_quote(a))
        .collect::<Vec<_>>()
        .join(" ")
}

fn sh_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':' | '=' | '@' | '+')
        })
    {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', "'\"'\"'"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_strip_autostart_block() {
        let input = "export FOO=bar\n# >>> hakokeel autostart >>>\n/usr/local/bin/hakokeel up >/dev/null 2>&1 || true\n# <<< hakokeel autostart <<<\n# >>> boxpilot autostart >>>\n/usr/local/bin/boxpilot up >/dev/null 2>&1 || true\n# <<< boxpilot autostart <<<\nexport BAZ=1\n";
        assert_eq!(
            strip_autostart_block(input),
            "export FOO=bar\nexport BAZ=1\n"
        );
    }

    #[test]
    fn test_build_command_string() {
        let single = vec!["node server.js".to_string()];
        assert_eq!(build_command_string(&single), "node server.js");

        let multi = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "echo \"hi $USER\"".to_string(),
        ];
        assert_eq!(
            build_command_string(&multi),
            "/bin/sh -c 'echo \"hi $USER\"'"
        );
    }
}
