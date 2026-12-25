use crate::config::StatePaths;
use anyhow::{Context, Result};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const TUNNEL_SERVICE_NAME: &str = "boxpilot-tunnel";
const CACERT_URL: &str = "https://curl.se/ca/cacert.pem";

pub const CLOUDFLARED_VERSION: &str = "2026.12.2";

/// Returns (url, pinned sha256) for the pinned cloudflared release.
pub fn cloudflared_download_url() -> Result<(&'static str, &'static str)> {
    match std::env::consts::ARCH {
        "x86_64" => Ok((
            "https://github.com/cloudflare/cloudflared/releases/download/2026.12.2/cloudflared-linux-amd64",
            "758796d8fdea3c095a6899865e50a7a80b99d12d63a6e0e881ac14dcb1da51c2",
        )),
        "aarch64" => Ok((
            "https://github.com/cloudflare/cloudflared/releases/download/2026.12.2/cloudflared-linux-arm64",
            "4dcab96c353485a9b7f3919c2762f2875560553469460c821a696b6f16e2d947",
        )),
        other => anyhow::bail!("unsupported CPU architecture for cloudflared: {}", other),
    }
}

/// SHA-256 of a file as lowercase hex.
pub fn sha256_file(path: &Path) -> Result<String> {
    use std::io::Read;
    let mut f = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = [0u8; 65536];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
    }
    Ok(ctx
        .finish()
        .as_ref()
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect())
}

/// Download and verify against a pinned SHA-256; the file is deleted on mismatch.
pub fn fetch_verified(url: &str, dest: &Path, mode: Option<u32>, sha256: &str) -> Result<u64> {
    let n = fetch_to_file(url, dest, mode)?;
    let got = sha256_file(dest)?;
    if !got.eq_ignore_ascii_case(sha256) {
        let _ = fs::remove_file(dest);
        anyhow::bail!(
            "checksum mismatch for {} (expected {}, got {}); download discarded",
            url,
            sha256,
            got
        );
    }
    Ok(n)
}

pub fn fetch_to_file(url: &str, dest: &Path, mode: Option<u32>) -> Result<u64> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }

    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout(Duration::from_secs(180))
        .build();

    let resp = agent
        .get(url)
        .call()
        .with_context(|| format!("HTTPS/HTTP request failed for {}", url))?;

    let tmp_name = format!(
        ".{}.tmp",
        dest.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("download")
    );
    let tmp_path = dest.with_file_name(tmp_name);

    let mut reader = resp.into_reader();
    let mut file = File::create(&tmp_path)
        .with_context(|| format!("failed to create temp file {}", tmp_path.display()))?;
    let bytes = io::copy(&mut reader, &mut file)
        .with_context(|| format!("failed writing download to {}", tmp_path.display()))?;
    file.flush()?;
    drop(file);

    if let Some(m) = mode {
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(m))
            .with_context(|| format!("failed to chmod {}", tmp_path.display()))?;
    }

    fs::rename(&tmp_path, dest).with_context(|| {
        format!(
            "failed to move {} to {}",
            tmp_path.display(),
            dest.display()
        )
    })?;
    Ok(bytes)
}

pub fn fetch_request(
    method: &str,
    url: &str,
    headers: &[String],
    data: Option<&str>,
    out: Option<&Path>,
) -> Result<()> {
    let method_upper = method.to_ascii_uppercase();
    if method_upper == "GET" && headers.is_empty() && data.is_none() {
        if let Some(dest) = out {
            let bytes = fetch_to_file(url, dest, None)?;
            eprintln!("saved {} bytes to {}", bytes, dest.display());
            return Ok(());
        }
    }

    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout(Duration::from_secs(60))
        .build();

    let mut req = agent.request(&method_upper, url);
    for h in headers {
        let (k, v) = h
            .split_once(':')
            .with_context(|| format!("invalid header '{}': expected 'Name: Value'", h))?;
        req = req.set(k.trim(), v.trim());
    }

    let call_res = if let Some(body) = data {
        req.send_string(body)
    } else {
        req.call()
    };

    match call_res {
        Ok(resp) => {
            if let Some(dest) = out {
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent)?;
                }
                let mut reader = resp.into_reader();
                let mut file = File::create(dest)?;
                let bytes = io::copy(&mut reader, &mut file)?;
                file.flush()?;
                eprintln!("saved {} bytes to {}", bytes, dest.display());
            } else {
                let mut reader = resp.into_reader();
                let stdout = io::stdout();
                let mut handle = stdout.lock();
                io::copy(&mut reader, &mut handle)?;
                handle.flush()?;
            }
            Ok(())
        }
        Err(ureq::Error::Status(code, resp)) => {
            let mut body = String::new();
            let _ = resp.into_reader().read_to_string(&mut body);
            if !body.is_empty() {
                eprintln!("HTTP {}: {}", code, body);
            } else {
                eprintln!("HTTP {}", code);
            }
            anyhow::bail!("request failed with HTTP {}", code);
        }
        Err(ureq::Error::Transport(t)) => {
            anyhow::bail!("request transport error for {}: {}", url, t);
        }
    }
}

pub fn ensure_cacert(paths: &StatePaths) -> Result<PathBuf> {
    paths.ensure_dirs()?;
    let cert_path = paths.certs_dir.join("cacert.pem");
    if !cert_path.exists() {
        eprintln!("downloading CA bundle -> {}", cert_path.display());
        let bytes = fetch_to_file(CACERT_URL, &cert_path, Some(0o644))?;
        eprintln!("downloaded cacert.pem ({} bytes)", bytes);
    }
    Ok(cert_path)
}

pub fn ensure_cloudflared(paths: &StatePaths) -> Result<(PathBuf, PathBuf)> {
    let cert_path = ensure_cacert(paths)?;

    let bin_path = paths.bins_dir.join("cloudflared");
    if !bin_path.exists() {
        let (url, sum) = cloudflared_download_url()?;
        eprintln!(
            "downloading cloudflared {} -> {}",
            CLOUDFLARED_VERSION,
            bin_path.display()
        );
        let bytes = fetch_verified(url, &bin_path, Some(0o755), sum)?;
        eprintln!(
            "downloaded cloudflared ({:.1} MiB)",
            bytes as f64 / (1024.0 * 1024.0)
        );
    }

    Ok((bin_path, cert_path))
}

pub fn extract_trycloudflare_url(log_content: &str) -> Option<String> {
    const PREFIX: &str = "https://";
    const SUFFIX: &str = ".trycloudflare.com";
    let mut latest: Option<String> = None;

    for line in log_content.lines() {
        let mut search_from = 0;
        while let Some(rel_start) = line[search_from..].find(PREFIX) {
            let start = search_from + rel_start;
            let after_scheme = start + PREFIX.len();
            if let Some(rel_end) = line[after_scheme..].find(SUFFIX) {
                let sub = &line[after_scheme..after_scheme + rel_end];
                let valid_sub = !sub.is_empty()
                    && sub != "api"
                    && sub
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
                if valid_sub {
                    let full_end = after_scheme + rel_end + SUFFIX.len();
                    latest = Some(line[start..full_end].to_string());
                }
                search_from = after_scheme + rel_end + SUFFIX.len();
            } else {
                break;
            }
        }
    }

    latest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_trycloudflare_url_filters_api() {
        let sample = r#"
[2026-12-25T02:20:00Z] [err] 2026-12-25T02:20:00Z INF Requesting new quick Tunnel on trycloudflare.com...
[2026-12-25T02:20:01Z] [err] POST https://api.trycloudflare.com/tunnel
[2026-12-25T02:20:03Z] [err] |  https://swift-fox-123.trycloudflare.com                              |
"#;
        assert_eq!(
            extract_trycloudflare_url(sample).as_deref(),
            Some("https://swift-fox-123.trycloudflare.com")
        );

        let only_api = "POST https://api.trycloudflare.com/tunnel\n";
        assert_eq!(extract_trycloudflare_url(only_api), None);

        let multiple = r#"
https://old-tunnel-1.trycloudflare.com
https://api.trycloudflare.com/foo
https://new-tunnel-2.trycloudflare.com
"#;
        assert_eq!(
            extract_trycloudflare_url(multiple).as_deref(),
            Some("https://new-tunnel-2.trycloudflare.com")
        );
    }
}
