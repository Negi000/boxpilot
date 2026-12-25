use crate::config::RouteConfig;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Ping,
    Reload,
    Start { name: String },
    Stop { name: String },
    Restart { name: String },
    Remove { name: String },
    Status,
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub services: Option<Vec<ServiceStatus>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy: Option<ProxyStatus>,
}

impl Response {
    pub fn ok(message: impl Into<String>) -> Self {
        Self {
            ok: true,
            message: message.into(),
            services: None,
            proxy: None,
        }
    }

    pub fn err(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            message: message.into(),
            services: None,
            proxy: None,
        }
    }

    pub fn with_status(
        message: impl Into<String>,
        services: Vec<ServiceStatus>,
        proxy: ProxyStatus,
    ) -> Self {
        Self {
            ok: true,
            message: message.into(),
            services: Some(services),
            proxy: Some(proxy),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyStatus {
    pub enabled: bool,
    pub listening: bool,
    pub listen: String,
    pub routes: BTreeMap<String, RouteConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceStatus {
    pub name: String,
    pub state: String,
    pub pid: Option<u32>,
    pub uptime_secs: Option<u64>,
    pub restarts: u32,
    pub last_exit_code: Option<i32>,
    pub rss_bytes: Option<u64>,
    pub health_port: Option<u16>,
    pub command: String,
}

/// Parses `(ppid, pgrp)` from a Linux `/proc/<pid>/stat` line.
/// Finds the last `')'` so process names containing spaces or parentheses parse cleanly.
pub fn parse_proc_stat_ppid_pgrp(stat: &str) -> Option<(u32, u32)> {
    let close = stat.rfind(')')?;
    let rest = stat.get(close + 1..)?;
    let mut fields = rest.split_whitespace();
    let _state = fields.next()?;
    let ppid = fields.next()?.parse::<u32>().ok()?;
    let pgrp = fields.next()?.parse::<u32>().ok()?;
    Some((ppid, pgrp))
}

/// Parses the `Pss:` entry (in kB) from `/proc/<pid>/smaps_rollup` and converts to bytes.
pub fn parse_smaps_rollup_pss_bytes(content: &str) -> Option<u64> {
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("Pss:") {
            let kb = rest.split_whitespace().next()?.parse::<u64>().ok()?;
            return Some(kb.saturating_mul(1024));
        }
    }
    None
}

fn read_single_pid_mem_bytes(pid: u32) -> Option<u64> {
    if let Ok(rollup) = fs::read_to_string(format!("/proc/{}/smaps_rollup", pid)) {
        if let Some(pss) = parse_smaps_rollup_pss_bytes(&rollup) {
            return Some(pss);
        }
    }
    let statm = fs::read_to_string(format!("/proc/{}/statm", pid)).ok()?;
    let rss_pages = statm.split_whitespace().nth(1)?.parse::<u64>().ok()?;
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if page_size <= 0 {
        return None;
    }
    Some(rss_pages.saturating_mul(page_size as u64))
}

/// Given `(pid, ppid, pgrp)` triples, returns sorted unique PIDs belonging to
/// `root_pid`'s process group or descendant tree (including setsid grandchildren).
pub fn collect_descendant_and_pgrp_pids(root_pid: u32, procs: &[(u32, u32, u32)]) -> Vec<u32> {
    use std::collections::BTreeSet;
    let mut set = BTreeSet::new();
    for &(pid, _ppid, pgrp) in procs {
        if pid == root_pid || pgrp == root_pid {
            set.insert(pid);
        }
    }
    if set.is_empty() {
        return Vec::new();
    }
    loop {
        let mut added = false;
        for &(pid, ppid, _pgrp) in procs {
            if set.contains(&ppid) && set.insert(pid) {
                added = true;
            }
        }
        if !added {
            break;
        }
    }
    set.into_iter().collect()
}

/// Measures memory usage across a service's entire process tree (descendants + process group).
/// Prefers kernel PSS (`smaps_rollup`) to avoid double-counting shared pages (e.g. Postgres workers),
/// falling back to `statm` RSS per PID when `smaps_rollup` is unreadable.
pub fn read_rss_bytes(pid: u32) -> Option<u64> {
    let mut procs = Vec::new();
    if let Ok(entries) = fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(p) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            if let Ok(stat) = fs::read_to_string(entry.path().join("stat")) {
                if let Some((ppid, pgrp)) = parse_proc_stat_ppid_pgrp(&stat) {
                    procs.push((p, ppid, pgrp));
                }
            }
        }
    }

    let pids = collect_descendant_and_pgrp_pids(pid, &procs);
    if pids.is_empty() {
        return read_single_pid_mem_bytes(pid);
    }

    let mut total = 0u64;
    let mut any = false;
    for p in pids {
        if let Some(b) = read_single_pid_mem_bytes(p) {
            total = total.saturating_add(b);
            any = true;
        }
    }
    if any {
        Some(total)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_proc_stat_handles_spaces_and_parens() {
        let line = "1234 (my (app) v1) S 100 200 300 0 -1 4194304";
        assert_eq!(parse_proc_stat_ppid_pgrp(line), Some((100, 200)));
        assert_eq!(parse_proc_stat_ppid_pgrp("malformed"), None);
    }

    #[test]
    fn test_parse_smaps_rollup_pss_bytes() {
        let sample = "\
555555554000-7ffff7fff000 ---p 00000000 00:00 0          [rollup]
Rss:               12340 kB
Pss:                4096 kB
Shared_Clean:       8192 kB
";
        assert_eq!(parse_smaps_rollup_pss_bytes(sample), Some(4096 * 1024));
        assert_eq!(parse_smaps_rollup_pss_bytes("Rss: 100 kB\n"), None);
    }

    #[test]
    fn test_collect_descendant_and_pgrp_pids_walks_tree_and_pgrp() {
        let procs = vec![
            (1, 0, 1),
            (100, 1, 100),   // root (e.g. su wrapper)
            (101, 100, 100), // direct child (postgres leader)
            (102, 101, 999), // setsid grandchild (different pgrp!)
            (103, 999, 100), // same pgrp even if reparented
            (200, 1, 200),   // unrelated service
            (201, 200, 200), // unrelated child
        ];
        assert_eq!(
            collect_descendant_and_pgrp_pids(100, &procs),
            vec![100, 101, 102, 103]
        );
        assert!(collect_descendant_and_pgrp_pids(9999, &procs).is_empty());
    }
}
