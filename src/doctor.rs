use serde::Serialize;
use std::collections::BTreeSet;
use std::ffi::CStr;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Serialize)]
pub struct SystemReport {
    pub os_pretty_name: Option<String>,
    pub sysname: String,
    pub kernel_release: String,
    pub arch: String,
    pub init_process: Option<String>,
    pub has_systemd: bool,
    pub has_docker: bool,
    pub server_ip: Option<String>,
    pub server_port: Option<String>,
    pub memory_cgroup_max_bytes: Option<u64>,
    pub memory_cgroup_current_bytes: Option<u64>,
    pub memory_cgroup_working_bytes: Option<u64>,
    pub memory_cgroup_anon_bytes: Option<u64>,
    pub memory_cgroup_cache_bytes: Option<u64>,
    pub memory_host_total_bytes: Option<u64>,
    pub cpu_cgroup_max_cores: Option<f64>,
    pub cpu_host_parallelism: Option<usize>,
    pub capabilities: Capabilities,
    pub listening_tcp_ports: Vec<u16>,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct CgroupMemoryStat {
    pub anon_bytes: u64,
    pub file_bytes: u64,
    pub inactive_file_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Capabilities {
    pub effective_uid: u32,
    pub cap_eff_hex: Option<String>,
    pub tracer_pid: Option<u32>,
    pub emulated_root_proot: bool,
    pub subreaper: bool,
    pub landlock_abi: Option<i32>,
    pub unprivileged_userns: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ProcStatusInfo {
    pub cap_eff_hex: Option<String>,
    pub tracer_pid: Option<u32>,
}

pub fn collect_report() -> SystemReport {
    let os_pretty_name = fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|s| parse_os_pretty_name(&s));
    let (sysname, kernel_release, arch) = read_uname();
    let init_process = fs::read_to_string("/proc/1/comm")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let has_systemd = Path::new("/run/systemd/system").exists();
    let has_docker = Path::new("/var/run/docker.sock").exists();

    let server_ip = std::env::var("SERVER_IP").ok().filter(|s| !s.is_empty());
    let server_port = std::env::var("SERVER_PORT").ok().filter(|s| !s.is_empty());

    let memory_cgroup_max_bytes = fs::read_to_string("/sys/fs/cgroup/memory.max")
        .ok()
        .and_then(|s| parse_cgroup_memory_max(&s));
    let memory_cgroup_current_bytes = fs::read_to_string("/sys/fs/cgroup/memory.current")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok());
    let memory_cgroup_stat = fs::read_to_string("/sys/fs/cgroup/memory.stat")
        .ok()
        .map(|s| parse_cgroup_memory_stat(&s));
    let (memory_cgroup_working_bytes, memory_cgroup_anon_bytes, memory_cgroup_cache_bytes) =
        match (memory_cgroup_current_bytes, memory_cgroup_stat) {
            (Some(cur), Some(st)) => (
                Some(cur.saturating_sub(st.inactive_file_bytes)),
                Some(st.anon_bytes),
                Some(st.file_bytes),
            ),
            _ => (None, None, None),
        };
    let memory_host_total_bytes = fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| parse_meminfo_total_bytes(&s));

    let cpu_cgroup_max_cores = fs::read_to_string("/sys/fs/cgroup/cpu.max")
        .ok()
        .and_then(|s| parse_cgroup_cpu_max(&s));
    let cpu_host_parallelism = std::thread::available_parallelism().ok().map(|n| n.get());

    let effective_uid = unsafe { libc::geteuid() };
    let proc_status = fs::read_to_string("/proc/self/status")
        .ok()
        .map(|s| parse_proc_status(&s))
        .unwrap_or_default();
    let emulated_root_proot =
        effective_uid == 0 && proc_status.cap_eff_hex.as_deref() == Some("0000000000000000");

    let subreaper = probe_subreaper();
    let landlock_abi = probe_landlock_abi();
    let unprivileged_userns = read_unprivileged_userns();

    let mut ports = BTreeSet::new();
    if let Ok(tcp) = fs::read_to_string("/proc/net/tcp") {
        for p in parse_proc_net_tcp_ports(&tcp) {
            ports.insert(p);
        }
    }
    if let Ok(tcp6) = fs::read_to_string("/proc/net/tcp6") {
        for p in parse_proc_net_tcp_ports(&tcp6) {
            ports.insert(p);
        }
    }

    SystemReport {
        os_pretty_name,
        sysname,
        kernel_release,
        arch,
        init_process,
        has_systemd,
        has_docker,
        server_ip,
        server_port,
        memory_cgroup_max_bytes,
        memory_cgroup_current_bytes,
        memory_cgroup_working_bytes,
        memory_cgroup_anon_bytes,
        memory_cgroup_cache_bytes,
        memory_host_total_bytes,
        cpu_cgroup_max_cores,
        cpu_host_parallelism,
        capabilities: Capabilities {
            effective_uid,
            cap_eff_hex: proc_status.cap_eff_hex,
            tracer_pid: proc_status.tracer_pid,
            emulated_root_proot,
            subreaper,
            landlock_abi,
            unprivileged_userns,
        },
        listening_tcp_ports: ports.into_iter().collect(),
    }
}

pub fn format_report(r: &SystemReport) -> String {
    let mut out = String::new();
    out.push_str("=== hakokeel doctor ===\n");
    out.push_str(&format!(
        "OS        : {}\n",
        r.os_pretty_name.as_deref().unwrap_or("unknown")
    ));
    out.push_str(&format!(
        "Kernel    : {} {} ({})\n",
        r.sysname, r.kernel_release, r.arch
    ));
    out.push_str(&format!(
        "PID 1     : {}\n",
        r.init_process.as_deref().unwrap_or("unknown")
    ));
    out.push_str(&format!(
        "systemd   : {}\n",
        if r.has_systemd {
            "available"
        } else {
            "unavailable"
        }
    ));
    out.push_str(&format!(
        "Docker    : {}\n",
        if r.has_docker {
            "available (/var/run/docker.sock)"
        } else {
            "unavailable"
        }
    ));
    if r.server_ip.is_some() || r.server_port.is_some() {
        out.push_str(&format!(
            "Panel Env : SERVER_IP={} SERVER_PORT={}\n",
            r.server_ip.as_deref().unwrap_or("-"),
            r.server_port.as_deref().unwrap_or("-")
        ));
    }

    out.push_str("\n--- Quotas (cgroup v2 vs host) ---\n");
    match r.memory_cgroup_max_bytes {
        Some(bytes) => out.push_str(&format!("Memory max (cgroup) : {}\n", format_bytes(bytes))),
        None => out.push_str("Memory max (cgroup) : unlimited / unavailable\n"),
    }
    if let Some(cur) = r.memory_cgroup_current_bytes {
        if let Some(work) = r.memory_cgroup_working_bytes {
            let anon = r.memory_cgroup_anon_bytes.unwrap_or(0);
            let cache = r.memory_cgroup_cache_bytes.unwrap_or(0);
            out.push_str(&format!(
                "Memory cur (cgroup) : {} working / {} total (anon: {}, cache: {})\n",
                format_bytes(work),
                format_bytes(cur),
                format_bytes(anon),
                format_bytes(cache),
            ));
        } else {
            out.push_str(&format!("Memory cur (cgroup) : {}\n", format_bytes(cur)));
        }
    }
    match r.memory_host_total_bytes {
        Some(bytes) => out.push_str(&format!("Memory total (host) : {}\n", format_bytes(bytes))),
        None => out.push_str("Memory total (host) : unknown\n"),
    }
    match r.cpu_cgroup_max_cores {
        Some(cores) => out.push_str(&format!("CPU max (cgroup)    : {:.2} cores\n", cores)),
        None => out.push_str("CPU max (cgroup)    : unlimited / unavailable\n"),
    }
    match r.cpu_host_parallelism {
        Some(n) => out.push_str(&format!("CPU parallelism     : {} logical CPUs\n", n)),
        None => out.push_str("CPU parallelism     : unknown\n"),
    }

    out.push_str("\n--- Sandbox Capabilities ---\n");
    out.push_str(&format!(
        "Effective UID          : {}\n",
        r.capabilities.effective_uid
    ));
    out.push_str(&format!(
        "CapEff                 : {}\n",
        r.capabilities.cap_eff_hex.as_deref().unwrap_or("unknown")
    ));
    out.push_str(&format!(
        "TracerPid              : {}\n",
        r.capabilities
            .tracer_pid
            .map(|p| p.to_string())
            .unwrap_or_else(|| "unknown".to_string())
    ));
    out.push_str(&format!(
        "Emulated root (proot)  : {}\n",
        if r.capabilities.emulated_root_proot {
            "yes (euid=0 with CapEff=0)"
        } else {
            "no"
        }
    ));
    out.push_str(&format!(
        "PR_SET_CHILD_SUBREAPER : {}\n",
        if r.capabilities.subreaper {
            "supported"
        } else {
            "unsupported"
        }
    ));
    match r.capabilities.landlock_abi {
        Some(abi) => out.push_str(&format!(
            "Landlock LSM           : supported (ABI v{})\n",
            abi
        )),
        None => out.push_str("Landlock LSM           : unsupported\n"),
    }
    out.push_str(&format!(
        "unprivileged_userns    : {}\n",
        r.capabilities.unprivileged_userns
    ));

    out.push_str("\n--- Listening TCP Ports ---\n");
    if r.listening_tcp_ports.is_empty() {
        out.push_str("(none detected)\n");
    } else {
        let list: Vec<String> = r
            .listening_tcp_ports
            .iter()
            .map(|p| p.to_string())
            .collect();
        out.push_str(&format!("{}\n", list.join(", ")));
    }

    out
}

pub fn format_bytes(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    if bytes as f64 >= GIB {
        format!("{:.2} GiB ({} bytes)", bytes as f64 / GIB, bytes)
    } else {
        format!("{:.1} MiB ({} bytes)", bytes as f64 / MIB, bytes)
    }
}

pub fn parse_proc_status(content: &str) -> ProcStatusInfo {
    let mut info = ProcStatusInfo::default();
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("CapEff:") {
            let val = rest.trim();
            if !val.is_empty() {
                info.cap_eff_hex = Some(val.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("TracerPid:") {
            if let Ok(pid) = rest.trim().parse::<u32>() {
                info.tracer_pid = Some(pid);
            }
        }
    }
    info
}

fn read_uname() -> (String, String, String) {
    unsafe {
        let mut uts: libc::utsname = std::mem::zeroed();
        if libc::uname(&mut uts) == 0 {
            let sysname = CStr::from_ptr(uts.sysname.as_ptr())
                .to_string_lossy()
                .into_owned();
            let release = CStr::from_ptr(uts.release.as_ptr())
                .to_string_lossy()
                .into_owned();
            let machine = CStr::from_ptr(uts.machine.as_ptr())
                .to_string_lossy()
                .into_owned();
            (sysname, release, machine)
        } else {
            ("unknown".into(), "unknown".into(), "unknown".into())
        }
    }
}

fn probe_subreaper() -> bool {
    unsafe {
        let ok = libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) == 0;
        if ok {
            let _ = libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 0, 0, 0, 0);
        }
        ok
    }
}

fn probe_landlock_abi() -> Option<i32> {
    const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1;
    let res = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<libc::c_void>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    if res > 0 {
        Some(res as i32)
    } else {
        None
    }
}

fn read_unprivileged_userns() -> String {
    match fs::read_to_string("/proc/sys/kernel/unprivileged_userns_clone") {
        Ok(content) => match content.trim() {
            "1" => "enabled (1)".to_string(),
            "0" => "disabled (0)".to_string(),
            other => format!("value ({})", other),
        },
        Err(_) => "unknown (probe on demand)".to_string(),
    }
}

pub fn parse_os_pretty_name(content: &str) -> Option<String> {
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("PRETTY_NAME=") {
            let trimmed = rest.trim().trim_matches('"').trim_matches('\'');
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

pub fn parse_cgroup_memory_max(content: &str) -> Option<u64> {
    let trimmed = content.trim();
    if trimmed.is_empty() || trimmed == "max" {
        return None;
    }
    trimmed.parse::<u64>().ok()
}

pub fn parse_meminfo_total_bytes(content: &str) -> Option<u64> {
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            let kib = rest.split_whitespace().next()?.parse::<u64>().ok()?;
            return Some(kib.saturating_mul(1024));
        }
    }
    None
}

pub fn parse_cgroup_cpu_max(content: &str) -> Option<f64> {
    let mut parts = content.split_whitespace();
    let quota = parts.next()?;
    let period = parts.next()?;
    if quota == "max" {
        return None;
    }
    let quota_val = quota.parse::<f64>().ok()?;
    let period_val = period.parse::<f64>().ok()?;
    if period_val <= 0.0 {
        return None;
    }
    Some(quota_val / period_val)
}

pub fn parse_proc_net_tcp_ports(content: &str) -> Vec<u16> {
    let mut ports = BTreeSet::new();
    for line in content.lines().skip(1) {
        let mut cols = line.split_whitespace();
        let _sl = cols.next();
        let local_addr = match cols.next() {
            Some(v) => v,
            None => continue,
        };
        let _rem_addr = cols.next();
        let state = match cols.next() {
            Some(v) => v,
            None => continue,
        };
        // 0A = TCP_LISTEN
        if state != "0A" {
            continue;
        }
        if let Some((_ip, port_hex)) = local_addr.rsplit_once(':') {
            if let Ok(port) = u16::from_str_radix(port_hex, 16) {
                ports.insert(port);
            }
        }
    }
    ports.into_iter().collect()
}

pub fn parse_cgroup_memory_stat(content: &str) -> CgroupMemoryStat {
    let mut stat = CgroupMemoryStat::default();
    for line in content.lines() {
        let mut cols = line.split_whitespace();
        let (Some(key), Some(val_str)) = (cols.next(), cols.next()) else {
            continue;
        };
        let Ok(val) = val_str.parse::<u64>() else {
            continue;
        };
        match key {
            "anon" => stat.anon_bytes = val,
            "file" => stat.file_bytes = val,
            "inactive_file" => stat.inactive_file_bytes = val,
            _ => {}
        }
    }
    stat
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_cgroup_memory_max() {
        assert_eq!(parse_cgroup_memory_max("4724461568\n"), Some(4724461568));
        assert_eq!(parse_cgroup_memory_max("max\n"), None);
        assert_eq!(parse_cgroup_memory_max(""), None);
    }

    #[test]
    fn test_parse_cgroup_memory_stat() {
        let sample = "\
anon 445644800
file 2621440000
kernel 123456
inactive_file 2500000000
active_file 121440000
";
        let st = parse_cgroup_memory_stat(sample);
        assert_eq!(st.anon_bytes, 445_644_800);
        assert_eq!(st.file_bytes, 2_621_440_000);
        assert_eq!(st.inactive_file_bytes, 2_500_000_000);
    }

    #[test]
    fn test_parse_cgroup_cpu_max() {
        assert_eq!(parse_cgroup_cpu_max("125000 100000\n"), Some(1.25));
        assert_eq!(parse_cgroup_cpu_max("max 100000\n"), None);
        assert_eq!(parse_cgroup_cpu_max("100000 0\n"), None);
    }

    #[test]
    fn test_parse_proc_status() {
        let sample = "\
Name:\thakokeel
TracerPid:\t14
CapInh:\t0000000000000000
CapEff:\t0000000000000000
";
        let info = parse_proc_status(sample);
        assert_eq!(info.cap_eff_hex.as_deref(), Some("0000000000000000"));
        assert_eq!(info.tracer_pid, Some(14));
    }

    #[test]
    fn test_parse_proc_net_tcp_ports() {
        let sample = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000:0016 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 12345 1 0000000000000000 100 0 0 10 0
   1: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00:00000000  1000        0 12346 1 0000000000000000 100 0 0 10 0
   2: 0100007F:C350 0100007F:1F90 01 00000000:00000000 00:00000000 00:00000000  1000        0 12347 1 0000000000000000 100 0 0 10 0
   3: 00000000000000000000000000000000:0BB8 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 12348 1 0000000000000000 100 0 0 10 0
";
        assert_eq!(parse_proc_net_tcp_ports(sample), vec![22, 3000, 8080]);
    }

    #[test]
    fn test_collect_report_smoke() {
        let report = collect_report();
        assert!(!report.sysname.is_empty());
        assert!(!report.arch.is_empty());
        let formatted = format_report(&report);
        assert!(formatted.contains("=== hakokeel doctor ==="));
    }
}
