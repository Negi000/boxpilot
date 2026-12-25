use crate::config::StatePaths;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const GITHUB_REPO: &str = "Negi000/hakokeel";
pub const LATEST_API_URL: &str = "https://api.github.com/repos/Negi000/hakokeel/releases/latest";
pub const RELEASE_DOWNLOAD_BASE: &str = "https://github.com/Negi000/hakokeel/releases/download";
const CACHE_TTL_SECS: u64 = 6 * 3600;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub release_url: String,
    pub checked_at: u64,
}

#[derive(Debug, Clone)]
pub enum UpdateOutcome {
    AlreadyUpToDate {
        version: String,
    },
    Updated {
        from: String,
        to: String,
        binary_path: PathBuf,
    },
}

#[derive(Debug, Deserialize)]
struct GithubLatestRelease {
    tag_name: String,
    html_url: Option<String>,
}

pub fn update_cache_path(paths: &StatePaths) -> PathBuf {
    paths.home.join("update-check.json")
}

/// Parses `X.Y.Z` or `vX.Y.Z` into `(major, minor, patch)`. Rejects pre-release suffixes.
pub fn parse_semver(s: &str) -> Option<(u64, u64, u64)> {
    let trimmed = s.trim();
    let core = trimmed.strip_prefix('v').unwrap_or(trimmed);
    if core.is_empty() || !core.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return None;
    }
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

pub fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_semver(current), parse_semver(latest)) {
        (Some(c), Some(l)) => l > c,
        _ => false,
    }
}

/// Validates and normalizes a release tag to `vX.Y.Z`.
pub fn validate_release_tag(tag: &str) -> Result<String> {
    let trimmed = tag.trim();
    let (maj, min, pat) = parse_semver(trimmed)
        .with_context(|| format!("invalid release version '{}'; expected vX.Y.Z", tag))?;
    Ok(format!("v{}.{}.{}", maj, min, pat))
}

/// Extracts and validates the 64-char hex SHA-256 digest from a `.sha256` file body.
pub fn parse_sha256_file(content: &str) -> Result<String> {
    let token = content
        .split_whitespace()
        .next()
        .context("empty SHA-256 checksum file")?;
    if token.len() != 64 || !token.chars().all(|c| c.is_ascii_hexdigit()) {
        anyhow::bail!("invalid SHA-256 checksum format in release checksum file");
    }
    Ok(token.to_ascii_lowercase())
}

pub fn release_asset_name(arch: &str) -> Result<&'static str> {
    match arch {
        "x86_64" => Ok("hakokeel-linux-x86_64"),
        "aarch64" => Ok("hakokeel-linux-aarch64"),
        other => anyhow::bail!("unsupported architecture for self-update: {}", other),
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn update_check_disabled() -> bool {
    matches!(
        std::env::var("HAKOKEEL_NO_UPDATE_CHECK").as_deref(),
        Ok("1") | Ok("true")
    )
}

fn write_cache(paths: &StatePaths, result: &UpdateCheckResult) {
    if paths.ensure_dirs().is_err() {
        return;
    }
    let path = update_cache_path(paths);
    let tmp = paths.home.join(".update-check.json.tmp");
    let Ok(body) = serde_json::to_string_pretty(result) else {
        return;
    };
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    if let Ok(mut f) = opts.open(&tmp) {
        if f.write_all(body.as_bytes()).is_ok() && f.flush().is_ok() {
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
            let _ = fs::rename(&tmp, &path);
            return;
        }
    }
    let _ = fs::remove_file(&tmp);
}

pub fn check_for_update(paths: &StatePaths, force: bool) -> Result<UpdateCheckResult> {
    let current = format!("v{}", env!("CARGO_PKG_VERSION"));
    let now = now_unix_secs();

    if !force && update_check_disabled() {
        return Ok(UpdateCheckResult {
            current_version: current.clone(),
            latest_version: current,
            update_available: false,
            release_url: format!("https://github.com/{}/releases", GITHUB_REPO),
            checked_at: now,
        });
    }

    if !force {
        let cache_path = update_cache_path(paths);
        if let Ok(raw) = fs::read_to_string(&cache_path) {
            if let Ok(mut cached) = serde_json::from_str::<UpdateCheckResult>(&raw) {
                if now.saturating_sub(cached.checked_at) < CACHE_TTL_SECS {
                    cached.current_version = current.clone();
                    cached.update_available = is_newer_version(&current, &cached.latest_version);
                    return Ok(cached);
                }
            }
        }
    }

    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .build();

    let resp = agent
        .get(LATEST_API_URL)
        .set(
            "User-Agent",
            &format!("hakokeel/{}", env!("CARGO_PKG_VERSION")),
        )
        .set("Accept", "application/vnd.github+json")
        .call()
        .context("failed to query GitHub Releases API for latest version")?;

    let body = resp
        .into_string()
        .context("failed to read GitHub Releases API response")?;
    let rel: GithubLatestRelease =
        serde_json::from_str(&body).context("failed to parse GitHub Releases API response")?;

    let latest = validate_release_tag(&rel.tag_name)?;
    let release_url = rel
        .html_url
        .unwrap_or_else(|| format!("https://github.com/{}/releases/tag/{}", GITHUB_REPO, latest));

    let result = UpdateCheckResult {
        current_version: current.clone(),
        update_available: is_newer_version(&current, &latest),
        latest_version: latest,
        release_url,
        checked_at: now,
    };

    write_cache(paths, &result);
    Ok(result)
}

pub fn perform_self_update(
    paths: &StatePaths,
    target_version: Option<&str>,
    force: bool,
) -> Result<UpdateOutcome> {
    let current = format!("v{}", env!("CARGO_PKG_VERSION"));
    let tag = match target_version {
        Some(v) => validate_release_tag(v)?,
        None => check_for_update(paths, true)?.latest_version,
    };

    if !force && target_version.is_none() && !is_newer_version(&current, &tag) {
        return Ok(UpdateOutcome::AlreadyUpToDate { version: current });
    }

    let asset = release_asset_name(std::env::consts::ARCH)?;
    let bin_url = format!("{}/{}/{}", RELEASE_DOWNLOAD_BASE, tag, asset);
    let sum_url = format!("{}.sha256", bin_url);

    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout(Duration::from_secs(15))
        .build();
    let sum_body = agent
        .get(&sum_url)
        .set(
            "User-Agent",
            &format!("hakokeel/{}", env!("CARGO_PKG_VERSION")),
        )
        .call()
        .with_context(|| format!("failed to fetch checksum {}", sum_url))?
        .into_string()
        .context("failed to read checksum response body")?;
    let expected_sha256 = parse_sha256_file(&sum_body)?;

    let exe_path = std::env::current_exe()
        .context("failed to determine current executable path")?
        .canonicalize()
        .context("failed to resolve canonical executable path")?;
    let exe_dir = exe_path
        .parent()
        .context("executable path has no parent directory")?;
    let tmp_path = exe_dir.join(format!(".hakokeel.update.{}.tmp", std::process::id()));

    if let Err(e) =
        crate::tunnel::fetch_verified(&bin_url, &tmp_path, Some(0o755), &expected_sha256)
    {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    let smoke = Command::new(&tmp_path).arg("--version").output();
    let smoke_ok = match smoke {
        Ok(out) if out.status.success() => {
            String::from_utf8_lossy(&out.stdout).contains("hakokeel")
        }
        _ => false,
    };
    if !smoke_ok {
        let _ = fs::remove_file(&tmp_path);
        anyhow::bail!("downloaded binary failed '--version' smoke check; update aborted");
    }

    if let Err(e) = fs::rename(&tmp_path, &exe_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e).with_context(|| {
            format!(
                "failed to replace {} with updated binary",
                exe_path.display()
            )
        });
    }

    let refreshed = UpdateCheckResult {
        current_version: tag.clone(),
        latest_version: tag.clone(),
        update_available: false,
        release_url: format!("https://github.com/{}/releases/tag/{}", GITHUB_REPO, tag),
        checked_at: now_unix_secs(),
    };
    write_cache(paths, &refreshed);

    Ok(UpdateOutcome::Updated {
        from: current,
        to: tag,
        binary_path: exe_path,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_semver_and_compare() {
        assert_eq!(parse_semver("0.6.2"), Some((0, 6, 2)));
        assert_eq!(parse_semver("v1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_semver("v1.2.3-rc.1"), None);
        assert_eq!(parse_semver("v1.2"), None);
        assert_eq!(parse_semver("latest"), None);
        assert!(is_newer_version("v0.6.2", "v0.6.3"));
        assert!(is_newer_version("0.6.2", "v0.7.0"));
        assert!(is_newer_version("v0.6.9", "v0.10.0"));
        assert!(!is_newer_version("v0.6.2", "v0.6.2"));
        assert!(!is_newer_version("v0.6.3", "v0.6.2"));
    }

    #[test]
    fn test_validate_release_tag() {
        assert_eq!(validate_release_tag("0.6.3").unwrap(), "v0.6.3");
        assert_eq!(validate_release_tag("v1.0.0").unwrap(), "v1.0.0");
        assert!(validate_release_tag("../evil").is_err());
        assert!(validate_release_tag("v1.2.3-beta").is_err());
    }

    #[test]
    fn test_parse_sha256_file() {
        let valid = "cd01292ed96814cdf1fb36701f4b4c73543f44620259763c4b6b70b4a3dcabb0  hakokeel-linux-x86_64\n";
        assert_eq!(
            parse_sha256_file(valid).unwrap(),
            "cd01292ed96814cdf1fb36701f4b4c73543f44620259763c4b6b70b4a3dcabb0"
        );
        assert!(parse_sha256_file("").is_err());
        assert!(parse_sha256_file("not-a-hash  file").is_err());
    }

    #[test]
    fn test_release_asset_name() {
        assert_eq!(
            release_asset_name("x86_64").unwrap(),
            "hakokeel-linux-x86_64"
        );
        assert_eq!(
            release_asset_name("aarch64").unwrap(),
            "hakokeel-linux-aarch64"
        );
        assert!(release_asset_name("riscv64").is_err());
    }
}
