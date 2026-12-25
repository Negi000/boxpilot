use crate::cli::build_command_string;
use crate::config::{
    extract_listen_port, load_config, save_config, RestartPolicy, RouteConfig, ServiceConfig,
    StatePaths,
};
use crate::daemon::{ensure_daemon_running, is_daemon_running, send_request};
use crate::protocol::{Request, ServiceStatus};
use crate::tunnel::ensure_cacert;
use anyhow::{Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufReader, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const DB_SERVICE: &str = "supabase-db";
pub const AUTH_SERVICE: &str = "supabase-auth";
pub const REST_SERVICE: &str = "supabase-rest";

const POSTGREST_VERSION: &str = "v16.8";
const AUTH_VERSION: &str = "v2.200.0";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SupabaseSecrets {
    pub jwt_secret: String,
    pub db_password: String,
    pub anon_key: String,
    pub service_role_key: String,
    pub pg_port: u16,
    pub rest_port: u16,
    pub auth_port: u16,
}

#[derive(Debug, Clone)]
pub struct PostgresBins {
    pub initdb: PathBuf,
    pub postgres: PathBuf,
    pub psql: PathBuf,
    pub pg_isready: PathBuf,
}

#[derive(Debug, Clone)]
pub struct PgLayout {
    pub pgdata: PathBuf,
    pub sock_dir: PathBuf,
    pub as_postgres_user: bool,
}

impl PgLayout {
    /// Intentionally checks userspace `libc::geteuid() == 0` (NOT `real_euid()`).
    /// Under `proot -0`, `initdb`/`postgres` also see faked `euid == 0` and refuse
    /// to run as root, so we must drop to `su -s /bin/sh postgres` there. By contrast,
    /// `daemon.rs` uses `real_euid()` for `SO_PEERCRED` because the kernel never fakes it.
    pub fn resolve(paths: &StatePaths) -> Self {
        let is_root = unsafe { libc::geteuid() == 0 };
        if is_root {
            Self {
                pgdata: PathBuf::from("/var/lib/hakokeel/supabase/pgdata"),
                sock_dir: PathBuf::from("/tmp/hakokeel-pg"),
                as_postgres_user: true,
            }
        } else {
            let uid = unsafe { libc::geteuid() };
            Self {
                pgdata: paths.supabase_dir.join("pgdata"),
                sock_dir: PathBuf::from(format!("/tmp/hakokeel-pg-{}", uid)),
                as_postgres_user: false,
            }
        }
    }
}

pub fn secrets_path(paths: &StatePaths) -> PathBuf {
    paths.supabase_dir.join("secrets.json")
}

pub fn env_path(paths: &StatePaths) -> PathBuf {
    paths.supabase_dir.join("supabase.env")
}

fn auth_migrations_dir(paths: &StatePaths) -> PathBuf {
    paths.supabase_dir.join("auth-migrations")
}

fn postgrest_bin_path(paths: &StatePaths) -> PathBuf {
    paths.bins_dir.join("postgrest")
}

fn auth_bin_path(paths: &StatePaths) -> PathBuf {
    paths.bins_dir.join("supabase-auth")
}

fn postgrest_sha256() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "1503b44f19e306e1419360db2c3ad2cf114f4b5bab64b269b87ed1e9b7ee3d38",
        _ => "b71a3d14938c9539d04080d14ecfb21bf2ee010feb8f20261abd38eabcaf2fac",
    }
}

fn auth_sha256() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "a6726fcf961964d667cc27d7b7d259ed4af385b1d067f724a191a4b0129606b9",
        _ => "99584134a45538a950f880ed53edc2a08164e08b1d5fd8c61afde968c856bb3f",
    }
}

fn postgrest_download_url() -> Result<String> {
    match std::env::consts::ARCH {
        "x86_64" => Ok(format!(
            "https://github.com/PostgREST/postgrest/releases/download/{v}/postgrest-{v}-linux-static-x86-64.tar.xz",
            v = POSTGREST_VERSION
        )),
        "aarch64" => Ok(format!(
            "https://github.com/PostgREST/postgrest/releases/download/{v}/postgrest-{v}-linux-static-aarch64.tar.xz",
            v = POSTGREST_VERSION
        )),
        other => anyhow::bail!("unsupported architecture for PostgREST: {}", other),
    }
}

fn auth_download_url() -> Result<String> {
    match std::env::consts::ARCH {
        "x86_64" => Ok(format!(
            "https://github.com/supabase/auth/releases/download/{v}/auth-{v}-amd64.tar.xz",
            v = AUTH_VERSION
        )),
        "aarch64" => Ok(format!(
            "https://github.com/supabase/auth/releases/download/{v}/auth-{v}-arm64.tar.xz",
            v = AUTH_VERSION
        )),
        other => anyhow::bail!("unsupported architecture for supabase/auth: {}", other),
    }
}

/// Email auto-confirm is OFF by default (no SMTP => users cannot confirm).
/// Opt in with `HAKOKEEL_AUTOCONFIRM=1 hakokeel supabase up` for dev/demo use.
fn autoconfirm_enabled() -> bool {
    matches!(
        std::env::var("HAKOKEEL_AUTOCONFIRM").as_deref(),
        Ok("1") | Ok("true")
    )
}

pub fn random_alphanumeric(len: usize) -> Result<String> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let rng = SystemRandom::new();
    let mut out = String::with_capacity(len);
    let mut buf = [0u8; 64];
    while out.len() < len {
        rng.fill(&mut buf)
            .map_err(|_| anyhow::anyhow!("CSPRNG failed"))?;
        for &b in &buf {
            // Rejection sampling to avoid modulo bias (62 * 4 = 248).
            if b < 248 {
                out.push(ALPHABET[(b % 62) as usize] as char);
                if out.len() == len {
                    break;
                }
            }
        }
    }
    Ok(out)
}

pub fn sign_hs256_jwt(role: &str, secret: &str, iat: u64, exp: u64) -> String {
    let header = r#"{"alg":"HS256","typ":"JWT"}"#;
    let payload = format!(
        r#"{{"role":"{}","iss":"supabase","iat":{},"exp":{}}}"#,
        role, iat, exp
    );
    let h_b64 = URL_SAFE_NO_PAD.encode(header.as_bytes());
    let p_b64 = URL_SAFE_NO_PAD.encode(payload.as_bytes());
    let signing_input = format!("{}.{}", h_b64, p_b64);
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let sig = hmac::sign(&key, signing_input.as_bytes());
    let s_b64 = URL_SAFE_NO_PAD.encode(sig.as_ref());
    format!("{}.{}", signing_input, s_b64)
}

/// Bind `preferred` on `127.0.0.1` if free and not in `reserved`; otherwise
/// ask the OS for an ephemeral unused port (retrying up to 16 times).
pub fn pick_available_port(preferred: u16, reserved: &[u16]) -> Result<u16> {
    if !reserved.contains(&preferred) {
        if let Ok(listener) = std::net::TcpListener::bind(("127.0.0.1", preferred)) {
            let port = listener.local_addr()?.port();
            drop(listener);
            return Ok(port);
        }
    }
    for _ in 0..16 {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
            .context("failed to allocate ephemeral localhost port")?;
        let port = listener.local_addr()?.port();
        drop(listener);
        if port > 0 && !reserved.contains(&port) {
            return Ok(port);
        }
    }
    anyhow::bail!("could not allocate an available localhost port");
}

pub fn load_or_create_secrets(paths: &StatePaths) -> Result<SupabaseSecrets> {
    paths.ensure_dirs()?;
    let sp = secrets_path(paths);
    if sp.exists() {
        let raw =
            fs::read_to_string(&sp).with_context(|| format!("failed to read {}", sp.display()))?;
        let secrets: SupabaseSecrets = serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse {}", sp.display()))?;
        return Ok(secrets);
    }

    let jwt_secret = random_alphanumeric(48)?;
    let db_password = random_alphanumeric(32)?;
    let iat = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(1_700_000_000);
    let exp = iat + 315_360_000; // ~10 years
    let anon_key = sign_hs256_jwt("anon", &jwt_secret, iat, exp);
    let service_role_key = sign_hs256_jwt("service_role", &jwt_secret, iat, exp);

    let pg_port = pick_available_port(15432, &[])?;
    let rest_port = pick_available_port(13000, &[pg_port])?;
    let auth_port = pick_available_port(19999, &[pg_port, rest_port])?;

    let secrets = SupabaseSecrets {
        jwt_secret,
        db_password,
        anon_key,
        service_role_key,
        pg_port,
        rest_port,
        auth_port,
    };

    write_secret_file(&sp, &serde_json::to_string_pretty(&secrets)?)?;
    Ok(secrets)
}

fn write_secret_file(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    let mut f = File::create(&tmp)?;
    f.write_all(content.as_bytes())?;
    f.flush()?;
    drop(f);
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    fs::rename(&tmp, path)?;
    Ok(())
}

pub fn write_env_file(
    paths: &StatePaths,
    secrets: &SupabaseSecrets,
    api_url: &str,
) -> Result<PathBuf> {
    let ep = env_path(paths);
    let db_url = format!(
        "postgres://postgres:{}@127.0.0.1:{}/postgres",
        secrets.db_password, secrets.pg_port
    );
    let content = format!(
        "SUPABASE_URL={api}\nSUPABASE_ANON_KEY={anon}\nSUPABASE_SERVICE_ROLE_KEY={svc}\nDATABASE_URL={db}\nJWT_SECRET={jwt}\n",
        api = api_url,
        anon = secrets.anon_key,
        svc = secrets.service_role_key,
        db = db_url,
        jwt = secrets.jwt_secret
    );
    write_secret_file(&ep, &content)?;
    Ok(ep)
}

pub fn extract_tar_xz(archive_path: &Path, dest_dir: &Path) -> Result<()> {
    fs::create_dir_all(dest_dir)
        .with_context(|| format!("failed to create extract dir {}", dest_dir.display()))?;

    let tmp_tar = archive_path.with_extension("tmp.tar");
    {
        let xz_file = File::open(archive_path)
            .with_context(|| format!("failed to open {}", archive_path.display()))?;
        let mut reader = BufReader::new(xz_file);
        let mut tar_file = File::create(&tmp_tar)
            .with_context(|| format!("failed to create temp tar {}", tmp_tar.display()))?;
        lzma_rs::xz_decompress(&mut reader, &mut tar_file).with_context(|| {
            format!("failed to decompress xz archive {}", archive_path.display())
        })?;
        tar_file.flush()?;
    }

    let unpack_res = (|| -> Result<()> {
        let tar_file = File::open(&tmp_tar)?;
        let mut archive = tar::Archive::new(BufReader::new(tar_file));
        for entry in archive.entries()? {
            let mut entry = entry?;
            let entry_path = entry.path()?.into_owned();
            // Reject traversal attempts and absolute paths.
            let mut clean = PathBuf::new();
            for comp in entry_path.components() {
                match comp {
                    Component::Normal(p) => clean.push(p),
                    Component::CurDir => {}
                    Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                        anyhow::bail!(
                            "refusing unsafe archive entry path: {}",
                            entry_path.display()
                        );
                    }
                }
            }
            if clean.as_os_str().is_empty() {
                continue;
            }

            let kind = entry.header().entry_type();
            if kind.is_symlink() || kind.is_hard_link() {
                continue;
            }

            let target = dest_dir.join(&clean);
            if kind.is_dir() {
                fs::create_dir_all(&target)?;
            } else if kind.is_file() {
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)?;
                }
                entry.unpack(&target)?;
            }
        }
        Ok(())
    })();

    let _ = fs::remove_file(&tmp_tar);
    let _ = fs::remove_file(archive_path);
    unpack_res
}

fn postgres_bins_from_dir(bin_dir: &Path) -> Option<PostgresBins> {
    let initdb = bin_dir.join("initdb");
    let postgres = bin_dir.join("postgres");
    let psql = bin_dir.join("psql");
    let pg_isready = bin_dir.join("pg_isready");
    if initdb.exists() && postgres.exists() && psql.exists() && pg_isready.exists() {
        Some(PostgresBins {
            initdb,
            postgres,
            psql,
            pg_isready,
        })
    } else {
        None
    }
}

fn consider_pg_candidate(best: &mut Option<(u32, PostgresBins)>, ver: u32, bin_dir: &Path) {
    if let Some(bins) = postgres_bins_from_dir(bin_dir) {
        if best.as_ref().map(|(bv, _)| ver >= *bv).unwrap_or(true) {
            *best = Some((ver, bins));
        }
    }
}

fn find_postgres_bins_in(
    debian_root: &Path,
    rhel_root: &Path,
    alpine_root: &Path,
    path_var: Option<&std::ffi::OsStr>,
) -> Option<(u32, PostgresBins)> {
    let mut best: Option<(u32, PostgresBins)> = None;

    // Debian / Ubuntu: /usr/lib/postgresql/<ver>/bin
    if let Ok(entries) = fs::read_dir(debian_root) {
        for entry in entries.flatten() {
            let ver_str = entry.file_name().to_string_lossy().into_owned();
            if let Ok(ver) = ver_str.parse::<u32>() {
                consider_pg_candidate(&mut best, ver, &entry.path().join("bin"));
            }
        }
    }

    // Fedora / Rocky / RHEL (PGDG): /usr/pgsql-<ver>/bin
    if let Ok(entries) = fs::read_dir(rhel_root) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(ver_str) = name.strip_prefix("pgsql-") {
                if let Ok(ver) = ver_str.parse::<u32>() {
                    consider_pg_candidate(&mut best, ver, &entry.path().join("bin"));
                }
            }
        }
    }

    // Alpine: /usr/libexec/postgresql<ver> (binaries directly inside or in /bin)
    if let Ok(entries) = fs::read_dir(alpine_root) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(ver_str) = name.strip_prefix("postgresql") {
                if let Ok(ver) = ver_str.parse::<u32>() {
                    let p = entry.path();
                    consider_pg_candidate(&mut best, ver, &p);
                    consider_pg_candidate(&mut best, ver, &p.join("bin"));
                }
            }
        }
    }

    if best.is_some() {
        return best;
    }

    // Fallback: locate in PATH
    let path_var = path_var?;
    let locate = |name: &str| -> Option<PathBuf> {
        for dir in std::env::split_paths(path_var) {
            let p = dir.join(name);
            if p.exists() {
                return Some(p);
            }
        }
        None
    };
    Some((
        0,
        PostgresBins {
            initdb: locate("initdb")?,
            postgres: locate("postgres")?,
            psql: locate("psql")?,
            pg_isready: locate("pg_isready")?,
        },
    ))
}

fn find_postgres_bins() -> Option<(u32, PostgresBins)> {
    let path_var = std::env::var_os("PATH");
    find_postgres_bins_in(
        Path::new("/usr/lib/postgresql"),
        Path::new("/usr"),
        Path::new("/usr/libexec"),
        path_var.as_deref(),
    )
}

fn run_apt_install(pkgs: &[&str]) -> Result<()> {
    let status = Command::new("apt-get")
        .env("DEBIAN_FRONTEND", "noninteractive")
        .args(["-o", "APT::Sandbox::User=root", "update"])
        .status()
        .context("failed to run apt-get update")?;
    if !status.success() {
        anyhow::bail!("apt-get update failed with status {}", status);
    }

    let mut args = vec![
        "-o",
        "APT::Sandbox::User=root",
        "install",
        "-y",
        "--no-install-recommends",
    ];
    args.extend_from_slice(pkgs);
    let status = Command::new("apt-get")
        .env("DEBIAN_FRONTEND", "noninteractive")
        .args(&args)
        .status()
        .with_context(|| format!("failed to install {:?}", pkgs))?;
    if !status.success() {
        anyhow::bail!("apt-get install {:?} failed with status {}", pkgs, status);
    }
    Ok(())
}

fn ensure_supabase_binaries(
    paths: &StatePaths,
    with_pgvector: bool,
) -> Result<(u32, PostgresBins, PathBuf)> {
    paths.ensure_dirs()?;
    let cert_path = ensure_cacert(paths)?;

    let (pg_ver, pg_bins) = match find_postgres_bins() {
        Some(pair) => pair,
        None => {
            let is_root = unsafe { libc::geteuid() == 0 };
            if is_root && Path::new("/usr/bin/apt-get").exists() {
                eprintln!(
                    "installing PostgreSQL via apt-get (container-safe root sandbox mode)..."
                );
                run_apt_install(&["postgresql", "postgresql-client"])?;
                let (ver, bins) = find_postgres_bins()
                    .context("PostgreSQL binaries still not found after apt-get install")?;
                if with_pgvector {
                    let pkg = if ver > 0 {
                        format!("postgresql-{}-pgvector", ver)
                    } else {
                        "postgresql-16-pgvector".to_string()
                    };
                    eprintln!(
                        "attempting optional {} install for AI vector memory...",
                        pkg
                    );
                    let _ = Command::new("apt-get")
                        .env("DEBIAN_FRONTEND", "noninteractive")
                        .args([
                            "-o",
                            "APT::Sandbox::User=root",
                            "install",
                            "-y",
                            "--no-install-recommends",
                            &pkg,
                        ])
                        .status();
                }
                (ver, bins)
            } else {
                anyhow::bail!(
                    "PostgreSQL (initdb/postgres/psql/pg_isready) not found.\n\
                     Install PostgreSQL for your distro and re-run:\n\
                       - Debian/Ubuntu: apt-get install -y postgresql postgresql-client\n\
                       - Alpine:        apk add postgresql postgresql-client\n\
                       - Fedora/Rocky:  dnf install -y postgresql-server postgresql"
                );
            }
        }
    };

    // Ensure PostgREST static binary
    let pgrst_bin = postgrest_bin_path(paths);
    if !pgrst_bin.exists() {
        let url = postgrest_download_url()?;
        let archive = paths.bins_dir.join("postgrest.tar.xz");
        let stage = paths.bins_dir.join(".postgrest-extract");
        let _ = fs::remove_dir_all(&stage);
        eprintln!("downloading PostgREST {} ...", POSTGREST_VERSION);
        crate::tunnel::fetch_verified(&url, &archive, None, postgrest_sha256())?;
        extract_tar_xz(&archive, &stage)?;
        let extracted = stage.join("postgrest");
        if !extracted.exists() {
            anyhow::bail!("postgrest binary missing in extracted archive");
        }
        fs::rename(&extracted, &pgrst_bin)?;
        fs::set_permissions(&pgrst_bin, fs::Permissions::from_mode(0o755))?;
        let _ = fs::remove_dir_all(&stage);
        eprintln!("installed PostgREST -> {}", pgrst_bin.display());
    }

    // Ensure Supabase Auth (GoTrue) binary + SQL migrations
    let auth_bin = auth_bin_path(paths);
    let mig_dir = auth_migrations_dir(paths);
    if !auth_bin.exists() || !mig_dir.exists() {
        let url = auth_download_url()?;
        let archive = paths.bins_dir.join("auth.tar.xz");
        let stage = paths.bins_dir.join(".auth-extract");
        let _ = fs::remove_dir_all(&stage);
        eprintln!("downloading Supabase Auth {} ...", AUTH_VERSION);
        crate::tunnel::fetch_verified(&url, &archive, None, auth_sha256())?;
        extract_tar_xz(&archive, &stage)?;
        let extracted_bin = stage.join("auth");
        if !extracted_bin.exists() {
            anyhow::bail!("auth binary missing in extracted archive");
        }
        fs::rename(&extracted_bin, &auth_bin)?;
        fs::set_permissions(&auth_bin, fs::Permissions::from_mode(0o755))?;

        let extracted_mig = stage.join("migrations");
        if extracted_mig.is_dir() {
            let _ = fs::remove_dir_all(&mig_dir);
            fs::rename(&extracted_mig, &mig_dir)?;
        }
        let _ = fs::remove_dir_all(&stage);
        eprintln!(
            "installed Supabase Auth -> {} (migrations -> {})",
            auth_bin.display(),
            mig_dir.display()
        );
    }

    Ok((pg_ver, pg_bins, cert_path))
}

fn run_as_pg_user(layout: &PgLayout, cmd_str: &str) -> Result<()> {
    let status = if layout.as_postgres_user {
        Command::new("su")
            .args(["-s", "/bin/sh", "postgres", "-c", cmd_str])
            .status()
            .with_context(|| format!("failed to run as postgres: {}", cmd_str))?
    } else {
        Command::new("/bin/sh")
            .args(["-c", cmd_str])
            .status()
            .with_context(|| format!("failed to run: {}", cmd_str))?
    };
    if !status.success() {
        anyhow::bail!("command failed ({}): {}", status, cmd_str);
    }
    Ok(())
}

fn ensure_pg_dirs_and_owner(layout: &PgLayout) -> Result<()> {
    if let Some(parent) = layout.pgdata.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::create_dir_all(&layout.pgdata)?;
    fs::create_dir_all(&layout.sock_dir)?;

    if layout.as_postgres_user {
        if let Some(parent) = layout.pgdata.parent() {
            let _ = Command::new("chown")
                .args(["postgres:postgres", &parent.to_string_lossy()])
                .status();
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o755));
        }
        let st = Command::new("chown")
            .args([
                "-R",
                "postgres:postgres",
                &layout.pgdata.to_string_lossy(),
                &layout.sock_dir.to_string_lossy(),
            ])
            .status()
            .context("failed to chown pgdata/sock_dir to postgres")?;
        if !st.success() {
            anyhow::bail!("chown to postgres failed ({})", st);
        }
    }
    let _ = fs::set_permissions(&layout.pgdata, fs::Permissions::from_mode(0o700));
    let _ = fs::set_permissions(&layout.sock_dir, fs::Permissions::from_mode(0o755));
    Ok(())
}

fn init_pg_cluster_if_needed(
    pg_bins: &PostgresBins,
    layout: &PgLayout,
    secrets: &SupabaseSecrets,
) -> Result<()> {
    ensure_pg_dirs_and_owner(layout)?;
    if layout.pgdata.join("PG_VERSION").exists() {
        return Ok(());
    }

    eprintln!(
        "initializing PostgreSQL cluster in {} ...",
        layout.pgdata.display()
    );
    let init_cmd = format!(
        "{} -D '{}' --encoding=UTF8 --locale=C.UTF-8 -U postgres --auth-local=trust --auth-host=scram-sha-256",
        pg_bins.initdb.display(),
        layout.pgdata.display()
    );
    run_as_pg_user(layout, &init_cmd)?;

    // Append container-friendly tuning (safe for 64M /dev/shm and 4 GiB VPS/Altare).
    let conf_path = layout.pgdata.join("postgresql.conf");
    let mut conf = fs::read_to_string(&conf_path).unwrap_or_default();
    let block = format!(
        "\n# >>> hakokeel supabase tuning >>>\n\
listen_addresses = '127.0.0.1'\n\
port = {port}\n\
unix_socket_directories = '{sock}'\n\
shared_buffers = 64MB\n\
dynamic_shared_memory_type = mmap\n\
max_connections = 40\n\
work_mem = 4MB\n\
maintenance_work_mem = 32MB\n\
# <<< hakokeel supabase tuning <<<\n",
        port = secrets.pg_port,
        sock = layout.sock_dir.display()
    );
    conf.push_str(&block);
    fs::write(&conf_path, conf)?;

    let hba_path = layout.pgdata.join("pg_hba.conf");
    let hba = "\
# Managed by hakokeel supabase
local   all             all                                     trust
host    all             all             127.0.0.1/32            scram-sha-256
host    all             all             ::1/128                 scram-sha-256
";
    fs::write(&hba_path, hba)?;
    ensure_pg_dirs_and_owner(layout)?;
    Ok(())
}

fn run_psql_sql(
    pg_bins: &PostgresBins,
    layout: &PgLayout,
    port: u16,
    sql: &str,
    fatal: bool,
) -> Result<bool> {
    let mut cmd = if layout.as_postgres_user {
        let mut c = Command::new("su");
        let shell_cmd = format!(
            "exec '{}' -v ON_ERROR_STOP=1 -h '{}' -p {} -U postgres -d postgres",
            pg_bins.psql.display(),
            layout.sock_dir.display(),
            port
        );
        c.args(["-s", "/bin/sh", "postgres", "-c", &shell_cmd]);
        c
    } else {
        let mut c = Command::new(&pg_bins.psql);
        c.args([
            "-v",
            "ON_ERROR_STOP=1",
            "-h",
            &layout.sock_dir.to_string_lossy(),
            "-p",
            &port.to_string(),
            "-U",
            "postgres",
            "-d",
            "postgres",
        ]);
        c
    };

    cmd.stdin(Stdio::piped());
    if !fatal {
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
    }

    let mut child = cmd.spawn().context("failed to spawn psql")?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(sql.as_bytes())?;
        stdin.flush()?;
    }
    let status = child.wait()?;
    if !status.success() {
        if fatal {
            anyhow::bail!("psql exited with status {}", status);
        }
        return Ok(false);
    }
    Ok(true)
}

fn wait_for_pg_ready(pg_bins: &PostgresBins, port: u16, timeout_secs: u64) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    while Instant::now() < deadline {
        let ok = Command::new(&pg_bins.pg_isready)
            .args(["-h", "127.0.0.1", "-p", &port.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    anyhow::bail!("timed out waiting for PostgreSQL on 127.0.0.1:{}", port);
}

fn wait_for_tcp_port(port: u16, name: &str, timeout_secs: u64) -> Result<()> {
    let addr: std::net::SocketAddr = format!("127.0.0.1:{}", port).parse()?;
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    while Instant::now() < deadline {
        if TcpStream::connect_timeout(&addr, Duration::from_millis(250)).is_ok() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    anyhow::bail!("timed out waiting for {} on 127.0.0.1:{}", name, port);
}

fn build_bootstrap_sql(db_password: &str) -> String {
    format!(
        r#"
ALTER USER postgres WITH PASSWORD '{pw}';

DO $$
BEGIN
  IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'supabase_admin') THEN
    CREATE ROLE supabase_admin WITH SUPERUSER CREATEDB CREATEROLE REPLICATION BYPASSRLS LOGIN PASSWORD '{pw}';
  ELSE
    ALTER ROLE supabase_admin WITH PASSWORD '{pw}';
  END IF;

  IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'anon') THEN
    CREATE ROLE anon NOLOGIN NOINHERIT;
  END IF;

  IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'authenticated') THEN
    CREATE ROLE authenticated NOLOGIN NOINHERIT;
  END IF;

  IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'service_role') THEN
    CREATE ROLE service_role NOLOGIN NOINHERIT BYPASSRLS;
  END IF;

  IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'authenticator') THEN
    CREATE ROLE authenticator NOINHERIT LOGIN PASSWORD '{pw}';
  ELSE
    ALTER ROLE authenticator WITH PASSWORD '{pw}';
  END IF;

  IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'supabase_auth_admin') THEN
    CREATE ROLE supabase_auth_admin NOINHERIT CREATEROLE LOGIN PASSWORD '{pw}';
  ELSE
    ALTER ROLE supabase_auth_admin WITH PASSWORD '{pw}';
  END IF;
END
$$;

GRANT anon, authenticated, service_role TO authenticator;
GRANT CREATE ON DATABASE postgres TO supabase_auth_admin;
ALTER DATABASE postgres SET "app.settings.jwt_exp" TO '3600';

CREATE SCHEMA IF NOT EXISTS extensions;
CREATE EXTENSION IF NOT EXISTS "uuid-ossp" WITH SCHEMA extensions;
CREATE EXTENSION IF NOT EXISTS pgcrypto WITH SCHEMA extensions;

CREATE SCHEMA IF NOT EXISTS auth AUTHORIZATION supabase_auth_admin;
GRANT USAGE ON SCHEMA public, extensions, auth TO postgres, anon, authenticated, service_role, supabase_auth_admin;
GRANT ALL ON SCHEMA public TO postgres, service_role;
GRANT ALL PRIVILEGES ON SCHEMA auth TO supabase_auth_admin;

ALTER USER supabase_auth_admin SET search_path = auth, public, extensions;
ALTER ROLE anon SET statement_timeout = '3s';
ALTER ROLE authenticated SET statement_timeout = '8s';

-- Safer defaults: new tables/sequences are NOT exposed to anon automatically
-- (grant explicitly + enable RLS), and new functions are not executable by PUBLIC/anon.
ALTER DEFAULT PRIVILEGES FOR ROLE postgres IN SCHEMA public GRANT ALL ON TABLES TO authenticated, service_role;
ALTER DEFAULT PRIVILEGES FOR ROLE postgres IN SCHEMA public GRANT ALL ON SEQUENCES TO authenticated, service_role;
ALTER DEFAULT PRIVILEGES FOR ROLE postgres IN SCHEMA public GRANT ALL ON FUNCTIONS TO service_role;
ALTER DEFAULT PRIVILEGES FOR ROLE postgres IN SCHEMA public REVOKE EXECUTE ON FUNCTIONS FROM PUBLIC;
"#,
        pw = db_password
    )
}

fn build_auth_env(
    paths: &StatePaths,
    secrets: &SupabaseSecrets,
    api_url: &str,
    site_url: &str,
    cert_path: &Path,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert("GOTRUE_API_HOST".into(), "127.0.0.1".into());
    env.insert("GOTRUE_API_PORT".into(), secrets.auth_port.to_string());
    env.insert(
        "API_EXTERNAL_URL".into(),
        format!("{}/auth/v1", api_url.trim_end_matches('/')),
    );
    env.insert("GOTRUE_DB_DRIVER".into(), "postgres".into());
    env.insert(
        "GOTRUE_DB_DATABASE_URL".into(),
        format!(
            "postgres://supabase_auth_admin:{}@127.0.0.1:{}/postgres",
            secrets.db_password, secrets.pg_port
        ),
    );
    env.insert("GOTRUE_DB_NAMESPACE".into(), "auth".into());
    env.insert(
        "GOTRUE_DB_MIGRATIONS_PATH".into(),
        auth_migrations_dir(paths).to_string_lossy().into_owned(),
    );
    env.insert("GOTRUE_DB_MAX_POOL_SIZE".into(), "10".into());
    env.insert("GOTRUE_DB_MAX_IDLE_POOL_SIZE".into(), "5".into());
    env.insert("GOTRUE_DB_CONN_MAX_IDLE_TIME".into(), "1s".into());
    env.insert("GOTRUE_SITE_URL".into(), site_url.to_string());
    env.insert("GOTRUE_JWT_ADMIN_ROLES".into(), "service_role".into());
    env.insert("GOTRUE_JWT_AUD".into(), "authenticated".into());
    env.insert(
        "GOTRUE_JWT_DEFAULT_GROUP_NAME".into(),
        "authenticated".into(),
    );
    env.insert("GOTRUE_JWT_EXP".into(), "3600".into());
    env.insert("GOTRUE_JWT_SECRET".into(), secrets.jwt_secret.clone());
    env.insert(
        "GOTRUE_JWT_ISSUER".into(),
        format!("{}/auth/v1", api_url.trim_end_matches('/')),
    );
    env.insert("GOTRUE_EXTERNAL_EMAIL_ENABLED".into(), "true".into());
    env.insert(
        "GOTRUE_MAILER_AUTOCONFIRM".into(),
        if autoconfirm_enabled() {
            "true"
        } else {
            "false"
        }
        .into(),
    );
    env.insert(
        "GOTRUE_EXTERNAL_ANONYMOUS_USERS_ENABLED".into(),
        "false".into(),
    );
    env.insert(
        "SSL_CERT_FILE".into(),
        cert_path.to_string_lossy().into_owned(),
    );
    env
}

fn build_rest_env(secrets: &SupabaseSecrets) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert(
        "PGRST_DB_URI".into(),
        format!(
            "postgres://authenticator:{}@127.0.0.1:{}/postgres",
            secrets.db_password, secrets.pg_port
        ),
    );
    env.insert("PGRST_DB_SCHEMAS".into(), "public".into());
    env.insert("PGRST_DB_ANON_ROLE".into(), "anon".into());
    env.insert(
        "PGRST_DB_EXTRA_SEARCH_PATH".into(),
        "public,extensions".into(),
    );
    env.insert("PGRST_DB_MAX_ROWS".into(), "1000".into());
    env.insert("PGRST_DB_POOL".into(), "10".into());
    env.insert("PGRST_JWT_SECRET".into(), secrets.jwt_secret.clone());
    env.insert("PGRST_SERVER_HOST".into(), "127.0.0.1".into());
    env.insert("PGRST_SERVER_PORT".into(), secrets.rest_port.to_string());
    env.insert("PGRST_OPENAPI_MODE".into(), "follow-privileges".into());
    env
}

pub fn supabase_up(
    paths: &StatePaths,
    public_url: Option<String>,
    with_pgvector: bool,
) -> Result<()> {
    let (_pg_ver, pg_bins, cert_path) = ensure_supabase_binaries(paths, with_pgvector)?;
    let secrets = load_or_create_secrets(paths)?;
    let layout = PgLayout::resolve(paths);
    init_pg_cluster_if_needed(&pg_bins, &layout, &secrets)?;

    let mut cfg = load_config(&paths.config)?;
    let proxy_port = extract_listen_port(&cfg.proxy.listen)?;
    let api_url = public_url.unwrap_or_else(|| format!("http://127.0.0.1:{}", proxy_port));
    let site_url = api_url.clone();

    // Register and start PostgreSQL first.
    let db_cmd = if layout.as_postgres_user {
        format!(
            "[ ! -L '{sock}' ] && mkdir -p '{sock}' && chown postgres:postgres '{sock}' && chmod 755 '{sock}' && exec su -s /bin/sh postgres -c \"exec '{pg}' -D '{data}'\"",
            sock = layout.sock_dir.display(),
            pg = pg_bins.postgres.display(),
            data = layout.pgdata.display()
        )
    } else {
        format!(
            "mkdir -p '{sock}' && chmod 755 '{sock}' && exec '{pg}' -D '{data}'",
            sock = layout.sock_dir.display(),
            pg = pg_bins.postgres.display(),
            data = layout.pgdata.display()
        )
    };

    cfg.services.insert(
        DB_SERVICE.to_string(),
        ServiceConfig {
            command: db_cmd,
            cwd: None,
            env: BTreeMap::new(),
            restart: RestartPolicy::Always,
            restart_delay_ms: 2000,
            autostart: true,
            health_port: Some(secrets.pg_port),
            ..ServiceConfig::default()
        },
    );
    save_config(&paths.config, &cfg)?;

    ensure_daemon_running(paths)?;
    let _ = send_request(paths, &Request::Reload)?;
    let _ = send_request(
        paths,
        &Request::Start {
            name: DB_SERVICE.to_string(),
        },
    )?;
    eprintln!(
        "waiting for PostgreSQL on 127.0.0.1:{} ...",
        secrets.pg_port
    );
    wait_for_pg_ready(&pg_bins, secrets.pg_port, 25)?;

    // Idempotent role/schema bootstrap.
    eprintln!("bootstrapping Supabase roles & extensions...");
    let boot_sql = build_bootstrap_sql(&secrets.db_password);
    run_psql_sql(&pg_bins, &layout, secrets.pg_port, &boot_sql, true)?;

    // Optional pgvector extension (non-fatal if package unavailable).
    let pgvector_ok = run_psql_sql(
        &pg_bins,
        &layout,
        secrets.pg_port,
        "CREATE EXTENSION IF NOT EXISTS vector WITH SCHEMA extensions;",
        false,
    )
    .unwrap_or(false);
    eprintln!(
        "pgvector extension: {}",
        if pgvector_ok {
            "enabled"
        } else {
            "not installed (optional)"
        }
    );

    // Run Supabase Auth (GoTrue) SQL migrations.
    let auth_bin = auth_bin_path(paths);
    let auth_env = build_auth_env(paths, &secrets, &api_url, &site_url, &cert_path);
    eprintln!("running Supabase Auth migrations...");
    let mig_status = Command::new(&auth_bin)
        .arg("migrate")
        .envs(&auth_env)
        .status()
        .context("failed to run supabase-auth migrate")?;
    if !mig_status.success() {
        anyhow::bail!("supabase-auth migrate failed with status {}", mig_status);
    }

    // Post-migration grants so RLS policies can call auth.uid(), auth.role(), auth.jwt().
    let post_sql = r#"
GRANT USAGE ON SCHEMA auth TO anon, authenticated, service_role;
GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA auth TO postgres, anon, authenticated, service_role;
NOTIFY pgrst, 'reload schema';
"#;
    run_psql_sql(&pg_bins, &layout, secrets.pg_port, post_sql, true)?;

    // Register Auth & PostgREST and wire Kong-compatible gateway routes.
    let mut cfg = load_config(&paths.config)?;
    cfg.services.insert(
        AUTH_SERVICE.to_string(),
        ServiceConfig {
            command: build_command_string(&[
                auth_bin.to_string_lossy().into_owned(),
                "serve".into(),
            ]),
            cwd: None,
            env: auth_env,
            restart: RestartPolicy::Always,
            restart_delay_ms: 2000,
            autostart: true,
            health_port: Some(secrets.auth_port),
            ..ServiceConfig::default()
        },
    );

    let pgrst_bin = postgrest_bin_path(paths);
    cfg.services.insert(
        REST_SERVICE.to_string(),
        ServiceConfig {
            command: build_command_string(&[pgrst_bin.to_string_lossy().into_owned()]),
            cwd: None,
            env: build_rest_env(&secrets),
            restart: RestartPolicy::Always,
            restart_delay_ms: 2000,
            autostart: true,
            health_port: Some(secrets.rest_port),
            ..ServiceConfig::default()
        },
    );

    cfg.proxy.enabled = true;
    cfg.proxy.supabase_api_keys = vec![secrets.anon_key.clone(), secrets.service_role_key.clone()];
    cfg.proxy.routes.insert(
        "/rest/v1".to_string(),
        RouteConfig {
            upstream: Some(format!("127.0.0.1:{}", secrets.rest_port)),
            static_dir: None,
            strip_prefix: true,
            cors: true,
            supabase_apikey_auth: true,
        },
    );
    cfg.proxy.routes.insert(
        "/auth/v1".to_string(),
        RouteConfig {
            upstream: Some(format!("127.0.0.1:{}", secrets.auth_port)),
            static_dir: None,
            strip_prefix: true,
            cors: true,
            supabase_apikey_auth: true,
        },
    );
    save_config(&paths.config, &cfg)?;

    let reload = send_request(paths, &Request::Reload)?;
    if !reload.ok {
        anyhow::bail!("{}", reload.message);
    }
    let _ = send_request(
        paths,
        &Request::Start {
            name: AUTH_SERVICE.to_string(),
        },
    )?;
    let _ = send_request(
        paths,
        &Request::Start {
            name: REST_SERVICE.to_string(),
        },
    )?;

    wait_for_tcp_port(secrets.auth_port, AUTH_SERVICE, 20)?;
    wait_for_tcp_port(secrets.rest_port, REST_SERVICE, 20)?;

    let env_file = write_env_file(paths, &secrets, &api_url)?;

    println!("=== Supabase Core ready (Docker-free!) ===");
    println!("SUPABASE_URL     : {}", api_url);
    println!("ENV FILE (0600)  : {}", env_file.display());
    println!(
        "pgvector         : {}",
        if pgvector_ok {
            "enabled"
        } else {
            "unavailable"
        }
    );
    println!(
        "Gateway routes   : /rest/v1 -> 127.0.0.1:{}, /auth/v1 -> 127.0.0.1:{}",
        secrets.rest_port, secrets.auth_port
    );
    println!("\nPrint keys for your app with: hakokeel supabase keys --env");
    Ok(())
}

pub fn supabase_status(paths: &StatePaths) -> Result<()> {
    let daemon_up = is_daemon_running(paths);
    let svcs: Vec<ServiceStatus> = if daemon_up {
        send_request(paths, &Request::Status)?
            .services
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let targets = [DB_SERVICE, AUTH_SERVICE, REST_SERVICE];
    let mut total_rss = 0u64;
    println!("=== hakokeel supabase status ===");
    for name in targets {
        if let Some(s) = svcs.iter().find(|x| x.name == name) {
            let rss = if s.state == "running" {
                s.pid
                    .and_then(crate::protocol::read_rss_bytes)
                    .or(s.rss_bytes)
                    .unwrap_or(0)
            } else {
                s.rss_bytes.unwrap_or(0)
            };
            total_rss += rss;
            println!(
                "{:<16} {:<10} pid={:<6} rss={:.1} MiB  port={}",
                s.name,
                s.state,
                s.pid.map(|p| p.to_string()).unwrap_or_else(|| "-".into()),
                rss as f64 / (1024.0 * 1024.0),
                s.health_port
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| "-".into())
            );
        } else {
            println!("{:<16} stopped", name);
        }
    }
    println!(
        "Total Supabase Mem (tree PSS/RSS): {:.1} MiB",
        total_rss as f64 / (1024.0 * 1024.0)
    );

    if let (Some((_v, pg_bins)), Ok(secrets)) =
        (find_postgres_bins(), load_or_create_secrets_readonly(paths))
    {
        let layout = PgLayout::resolve(paths);
        let pgv = run_psql_sql(
            &pg_bins,
            &layout,
            secrets.pg_port,
            "SELECT 1 FROM pg_extension WHERE extname = 'vector';",
            false,
        )
        .unwrap_or(false);
        println!(
            "pgvector          : {}",
            if pgv { "installed" } else { "not installed" }
        );
    }

    if let Ok(cfg) = load_config(&paths.config) {
        if let Ok(port) = extract_listen_port(&cfg.proxy.listen) {
            println!("Local API URL     : http://127.0.0.1:{}", port);
        }
    }
    Ok(())
}

fn load_or_create_secrets_readonly(paths: &StatePaths) -> Result<SupabaseSecrets> {
    let sp = secrets_path(paths);
    let raw = fs::read_to_string(&sp).with_context(|| {
        format!(
            "Supabase not initialized ({} missing); run `hakokeel supabase up`",
            sp.display()
        )
    })?;
    Ok(serde_json::from_str(&raw)?)
}

pub fn supabase_keys(paths: &StatePaths, env_fmt: bool, json_fmt: bool) -> Result<()> {
    let secrets = load_or_create_secrets_readonly(paths)?;
    let cfg = load_config(&paths.config)?;
    let port = extract_listen_port(&cfg.proxy.listen).unwrap_or(18080);
    let api_url = format!("http://127.0.0.1:{}", port);
    let db_url = format!(
        "postgres://postgres:{}@127.0.0.1:{}/postgres",
        secrets.db_password, secrets.pg_port
    );

    if json_fmt {
        let val = serde_json::json!({
            "supabase_url": api_url,
            "anon_key": secrets.anon_key,
            "service_role_key": secrets.service_role_key,
            "database_url": db_url,
        });
        println!("{}", serde_json::to_string_pretty(&val)?);
    } else if env_fmt {
        println!("SUPABASE_URL={}", api_url);
        println!("SUPABASE_ANON_KEY={}", secrets.anon_key);
        println!("SUPABASE_SERVICE_ROLE_KEY={}", secrets.service_role_key);
        println!("DATABASE_URL={}", db_url);
    } else {
        println!("SUPABASE_URL              : {}", api_url);
        println!("SUPABASE_ANON_KEY         : {}", secrets.anon_key);
        println!("SUPABASE_SERVICE_ROLE_KEY : {}", secrets.service_role_key);
        println!("DATABASE_URL              : {}", db_url);
    }
    Ok(())
}

pub fn supabase_sql(
    paths: &StatePaths,
    query: Option<String>,
    file: Option<PathBuf>,
) -> Result<()> {
    let (_v, pg_bins) = find_postgres_bins().context("PostgreSQL binaries not found")?;
    let secrets = load_or_create_secrets_readonly(paths)?;
    let layout = PgLayout::resolve(paths);

    let sql = match (query, file) {
        (Some(q), None) => q,
        (None, Some(f)) => fs::read_to_string(&f)
            .with_context(|| format!("failed to read SQL file {}", f.display()))?,
        _ => anyhow::bail!("specify either a SQL query string or -f <file.sql>"),
    };

    let full_sql = format!("{}\nNOTIFY pgrst, 'reload schema';\n", sql.trim());
    run_psql_sql(&pg_bins, &layout, secrets.pg_port, &full_sql, true)?;
    Ok(())
}

pub fn supabase_down(paths: &StatePaths, purge: bool) -> Result<()> {
    if is_daemon_running(paths) {
        for name in [AUTH_SERVICE, REST_SERVICE, DB_SERVICE] {
            let _ = send_request(
                paths,
                &Request::Remove {
                    name: name.to_string(),
                },
            );
        }
    }

    let mut cfg = load_config(&paths.config)?;
    for name in [AUTH_SERVICE, REST_SERVICE, DB_SERVICE] {
        cfg.services.remove(name);
    }
    cfg.proxy.routes.remove("/rest/v1");
    cfg.proxy.routes.remove("/auth/v1");
    cfg.proxy.supabase_api_keys.clear();
    save_config(&paths.config, &cfg)?;

    if is_daemon_running(paths) {
        let _ = send_request(paths, &Request::Reload);
    }

    if purge {
        let layout = PgLayout::resolve(paths);
        let _ = fs::remove_dir_all(&layout.pgdata);
        let _ = fs::remove_file(secrets_path(paths));
        let _ = fs::remove_file(env_path(paths));
        println!("stopped Supabase services and purged database data & secrets");
    } else {
        println!("stopped Supabase services (data & secrets preserved; use --purge to wipe)");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sign_hs256_jwt_verifies() {
        let secret = "supersecretkey1234567890supersecretkey1234567890";
        let jwt = sign_hs256_jwt("anon", secret, 1_700_000_000, 2_015_360_000);
        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);

        let payload_bytes = URL_SAFE_NO_PAD.decode(parts[1]).unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&payload_bytes).unwrap();
        assert_eq!(payload["role"], "anon");
        assert_eq!(payload["iss"], "supabase");
        assert_eq!(payload["iat"], 1_700_000_000);
        assert_eq!(payload["exp"], 2_015_360_000);

        let sig_bytes = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
        assert!(hmac::verify(&key, signing_input.as_bytes(), &sig_bytes).is_ok());
    }

    #[test]
    fn test_random_alphanumeric() {
        let a = random_alphanumeric(48).unwrap();
        let b = random_alphanumeric(48).unwrap();
        assert_eq!(a.len(), 48);
        assert_ne!(a, b);
        assert!(a.chars().all(|c| c.is_ascii_alphanumeric()));
    }

    #[test]
    fn test_extract_tar_xz_roundtrip() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = PathBuf::from(format!("/tmp/bp-xz-test-{}", nanos));
        fs::create_dir_all(&base).unwrap();

        // Build a tiny in-memory tar containing hello.txt
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            let data = b"hello hakokeel supabase";
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "sub/hello.txt", &data[..])
                .unwrap();
            builder.finish().unwrap();
        }

        // Compress with lzma_rs
        let xz_path = base.join("sample.tar.xz");
        {
            let mut f = File::create(&xz_path).unwrap();
            let mut reader = std::io::Cursor::new(&tar_bytes);
            lzma_rs::xz_compress(&mut reader, &mut f).unwrap();
        }

        let out_dir = base.join("out");
        extract_tar_xz(&xz_path, &out_dir).unwrap();
        let extracted = fs::read_to_string(out_dir.join("sub/hello.txt")).unwrap();
        assert_eq!(extracted, "hello hakokeel supabase");
        assert!(!xz_path.exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_pick_available_port_falls_back_when_occupied() {
        let held = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let held_port = held.local_addr().unwrap().port();
        let picked = pick_available_port(held_port, &[]).unwrap();
        assert!(picked > 0);
        assert_ne!(picked, held_port);
        drop(held);

        let reserved_pick = pick_available_port(held_port, &[held_port]).unwrap();
        assert!(reserved_pick > 0);
        assert_ne!(reserved_pick, held_port);
    }

    #[test]
    fn test_find_postgres_bins_discovers_debian_rhel_and_alpine_layouts() {
        fn touch_pg_bins(dir: &Path) {
            fs::create_dir_all(dir).unwrap();
            for name in ["initdb", "postgres", "psql", "pg_isready"] {
                fs::write(dir.join(name), "").unwrap();
            }
        }

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = PathBuf::from(format!("/tmp/bp-pgfind-{}", nanos));
        let deb = base.join("deb");
        let rhel = base.join("rhel");
        let alpine = base.join("alpine");
        let empty = base.join("empty");
        fs::create_dir_all(&empty).unwrap();

        // Debian layout: /usr/lib/postgresql/16/bin
        touch_pg_bins(&deb.join("16/bin"));
        let (v, b) = find_postgres_bins_in(&deb, &empty, &empty, None).unwrap();
        assert_eq!(v, 16);
        assert_eq!(b.postgres, deb.join("16/bin/postgres"));

        // RHEL/Fedora/Rocky layout: /usr/pgsql-17/bin
        touch_pg_bins(&rhel.join("pgsql-17/bin"));
        let (v, b) = find_postgres_bins_in(&empty, &rhel, &empty, None).unwrap();
        assert_eq!(v, 17);
        assert_eq!(b.postgres, rhel.join("pgsql-17/bin/postgres"));

        // Alpine layout: /usr/libexec/postgresql16 (direct binaries)
        touch_pg_bins(&alpine.join("postgresql16"));
        let (v, b) = find_postgres_bins_in(&empty, &empty, &alpine, None).unwrap();
        assert_eq!(v, 16);
        assert_eq!(b.postgres, alpine.join("postgresql16/postgres"));

        // Highest version wins across layouts
        let (v, _) = find_postgres_bins_in(&deb, &rhel, &alpine, None).unwrap();
        assert_eq!(v, 17);

        let _ = fs::remove_dir_all(&base);
    }
}
