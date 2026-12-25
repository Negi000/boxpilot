use crate::cli::{format_uptime, read_active_tunnel_url, start_tunnel, stop_tunnel};
use crate::config::{load_config, save_config, StatePaths};
use crate::daemon::{ensure_daemon_running, is_daemon_running, send_request};
use crate::doctor::{
    collect_report, format_bytes, parse_cgroup_cpu_max, parse_cgroup_memory_max,
    parse_cgroup_memory_stat, parse_meminfo_total_bytes,
};
use crate::protocol::{read_rss_bytes, ProxyStatus, Request, ServiceStatus};
use crate::tunnel::TUNNEL_SERVICE_NAME;
use anyhow::Result;
use ratatui::backend::{CrosstermBackend, TestBackend};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Gauge, Paragraph, Row, Table, TableState, Wrap};
use ratatui::{Frame, Terminal};
use std::fs;
use std::io::{self, BufRead, BufReader, IsTerminal};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const MAX_LOG_LINES: usize = 150;

#[derive(Debug, Clone)]
pub struct MemorySample {
    pub source: &'static str,
    pub used_bytes: u64,
    pub total_bytes: u64,
    #[allow(dead_code)]
    pub raw_used_bytes: Option<u64>,
    #[allow(dead_code)]
    pub anon_bytes: Option<u64>,
    pub cache_bytes: Option<u64>,
    pub oom_kills: Option<u64>,
}

impl Default for MemorySample {
    fn default() -> Self {
        Self {
            source: "host",
            used_bytes: 0,
            total_bytes: 0,
            raw_used_bytes: None,
            anon_bytes: None,
            cache_bytes: None,
            oom_kills: None,
        }
    }
}

impl MemorySample {
    pub fn ratio(&self) -> f64 {
        if self.total_bytes == 0 {
            0.0
        } else {
            (self.used_bytes as f64 / self.total_bytes as f64).clamp(0.0, 1.0)
        }
    }
}

#[derive(Debug, Clone)]
pub struct CpuSample {
    pub source: &'static str,
    pub used_cores: f64,
    pub capacity_cores: f64,
    pub percent: f64,
    pub nr_throttled: Option<u64>,
}

impl Default for CpuSample {
    fn default() -> Self {
        Self {
            source: "host",
            used_cores: 0.0,
            capacity_cores: 1.0,
            percent: 0.0,
            nr_throttled: None,
        }
    }
}

pub struct ResourceSampler {
    prev_cgroup_usec: Option<u64>,
    prev_host_cpu: Option<(u64, u64)>,
    prev_time: Instant,
    capacity_cores: f64,
}

impl ResourceSampler {
    pub fn new() -> Self {
        let host_cpus = std::thread::available_parallelism()
            .map(|n| n.get() as f64)
            .unwrap_or(1.0);
        let capacity_cores = fs::read_to_string("/sys/fs/cgroup/cpu.max")
            .ok()
            .and_then(|s| parse_cgroup_cpu_max(&s))
            .unwrap_or(host_cpus);

        Self {
            prev_cgroup_usec: None,
            prev_host_cpu: None,
            prev_time: Instant::now(),
            capacity_cores,
        }
    }

    pub fn sample(&mut self) -> (MemorySample, CpuSample) {
        let mem = self.sample_memory();
        let cpu = self.sample_cpu();
        (mem, cpu)
    }

    fn sample_memory(&self) -> MemorySample {
        let cgroup_max = fs::read_to_string("/sys/fs/cgroup/memory.max")
            .ok()
            .and_then(|s| parse_cgroup_memory_max(&s));
        let cgroup_cur = fs::read_to_string("/sys/fs/cgroup/memory.current")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok());

        if let (Some(total), Some(cur)) = (cgroup_max, cgroup_cur) {
            let oom_kills = fs::read_to_string("/sys/fs/cgroup/memory.events")
                .ok()
                .and_then(|s| parse_cgroup_oom_kills(&s));
            let stat = fs::read_to_string("/sys/fs/cgroup/memory.stat")
                .ok()
                .map(|s| parse_cgroup_memory_stat(&s));
            let (used_bytes, anon_bytes, cache_bytes) = match stat {
                Some(st) => (
                    cur.saturating_sub(st.inactive_file_bytes),
                    Some(st.anon_bytes),
                    Some(st.file_bytes),
                ),
                None => (cur, None, None),
            };
            return MemorySample {
                source: "cgroup",
                used_bytes,
                total_bytes: total,
                raw_used_bytes: Some(cur),
                anon_bytes,
                cache_bytes,
                oom_kills,
            };
        }

        let meminfo = fs::read_to_string("/proc/meminfo").unwrap_or_default();
        let total = parse_meminfo_total_bytes(&meminfo).unwrap_or(0);
        let avail = parse_meminfo_available_bytes(&meminfo).unwrap_or(0);
        let used = total.saturating_sub(avail);
        MemorySample {
            source: "host",
            used_bytes: used,
            total_bytes: total,
            ..MemorySample::default()
        }
    }

    fn sample_cpu(&mut self) -> CpuSample {
        let now = Instant::now();
        let delta_wall_usec = now.duration_since(self.prev_time).as_micros().max(1) as u64;

        // Refresh cgroup cpu.max dynamically if available.
        if let Ok(content) = fs::read_to_string("/sys/fs/cgroup/cpu.max") {
            if let Some(cores) = parse_cgroup_cpu_max(&content) {
                self.capacity_cores = cores;
            }
        }

        if let Ok(stat) = fs::read_to_string("/sys/fs/cgroup/cpu.stat") {
            let (usage_opt, throttled) = parse_cgroup_cpu_stat(&stat);
            if let Some(cur_usec) = usage_opt {
                let sample = match self.prev_cgroup_usec {
                    Some(prev_usec) => compute_cgroup_cpu_sample(
                        prev_usec,
                        cur_usec,
                        delta_wall_usec,
                        self.capacity_cores,
                        throttled,
                    ),
                    None => CpuSample {
                        source: "cgroup",
                        used_cores: 0.0,
                        capacity_cores: self.capacity_cores,
                        percent: 0.0,
                        nr_throttled: throttled,
                    },
                };
                self.prev_cgroup_usec = Some(cur_usec);
                self.prev_time = now;
                return sample;
            }
        }

        if let Ok(proc_stat) = fs::read_to_string("/proc/stat") {
            if let Some((busy, total)) = parse_proc_stat_cpu(&proc_stat) {
                let pct = match self.prev_host_cpu {
                    Some((pb, pt)) => {
                        let db = busy.saturating_sub(pb);
                        let dt = total.saturating_sub(pt);
                        if dt > 0 {
                            (db as f64 / dt as f64 * 100.0).clamp(0.0, 100.0)
                        } else {
                            0.0
                        }
                    }
                    None => 0.0,
                };
                self.prev_host_cpu = Some((busy, total));
                self.prev_time = now;
                let used_cores = self.capacity_cores * (pct / 100.0);
                return CpuSample {
                    source: "host",
                    used_cores,
                    capacity_cores: self.capacity_cores,
                    percent: pct,
                    nr_throttled: None,
                };
            }
        }

        self.prev_time = now;
        CpuSample {
            source: "host",
            capacity_cores: self.capacity_cores,
            ..Default::default()
        }
    }
}

pub fn parse_cgroup_cpu_stat(content: &str) -> (Option<u64>, Option<u64>) {
    let mut usage_usec = None;
    let mut nr_throttled = None;
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        match (parts.next(), parts.next()) {
            (Some("usage_usec"), Some(v)) => usage_usec = v.parse::<u64>().ok(),
            (Some("nr_throttled"), Some(v)) => nr_throttled = v.parse::<u64>().ok(),
            _ => {}
        }
    }
    (usage_usec, nr_throttled)
}

pub fn parse_cgroup_oom_kills(content: &str) -> Option<u64> {
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        if let (Some("oom_kill"), Some(v)) = (parts.next(), parts.next()) {
            return v.parse::<u64>().ok();
        }
    }
    None
}

pub fn parse_meminfo_available_bytes(content: &str) -> Option<u64> {
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("MemAvailable:") {
            let kib = rest.split_whitespace().next()?.parse::<u64>().ok()?;
            return Some(kib.saturating_mul(1024));
        }
    }
    None
}

pub fn parse_proc_stat_cpu(content: &str) -> Option<(u64, u64)> {
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("cpu ") {
            let vals: Vec<u64> = rest
                .split_whitespace()
                .filter_map(|s| s.parse::<u64>().ok())
                .collect();
            if vals.len() >= 4 {
                let total: u64 = vals.iter().sum();
                let idle = vals[3].saturating_add(*vals.get(4).unwrap_or(&0));
                let busy = total.saturating_sub(idle);
                return Some((busy, total));
            }
        }
    }
    None
}

pub fn compute_cgroup_cpu_sample(
    prev_usec: u64,
    cur_usec: u64,
    delta_wall_usec: u64,
    capacity_cores: f64,
    nr_throttled: Option<u64>,
) -> CpuSample {
    let cap = if capacity_cores > 0.0 {
        capacity_cores
    } else {
        1.0
    };
    let delta_cpu = cur_usec.saturating_sub(prev_usec) as f64;
    let delta_wall = (delta_wall_usec.max(1)) as f64;
    let used_cores = (delta_cpu / delta_wall).max(0.0);
    let percent = (used_cores / cap * 100.0).clamp(0.0, 100.0);
    CpuSample {
        source: "cgroup",
        used_cores,
        capacity_cores: cap,
        percent,
        nr_throttled,
    }
}

pub struct TuiApp {
    pub env_tag: String,
    pub daemon_up: bool,
    pub services: Vec<ServiceStatus>,
    pub proxy: Option<ProxyStatus>,
    pub tunnel_url: Option<String>,
    pub available_update: Option<String>,
    pub selected: usize,
    pub table_state: TableState,
    pub log_lines: Vec<String>,
    pub log_scroll_from_bottom: usize,
    pub mem: MemorySample,
    pub cpu: CpuSample,
    pub status_msg: String,
    tunnel_busy: bool,
    tunnel_rx: Option<mpsc::Receiver<Result<String, String>>>,
    update_check_rx: Option<mpsc::Receiver<Option<String>>>,
    update_busy: bool,
    update_rx: Option<mpsc::Receiver<Result<String, String>>>,
}

impl TuiApp {
    pub fn new(env_tag: String) -> Self {
        let mut table_state = TableState::default();
        table_state.select(Some(0));
        Self {
            env_tag,
            daemon_up: false,
            services: Vec::new(),
            proxy: None,
            tunnel_url: None,
            available_update: None,
            selected: 0,
            table_state,
            log_lines: Vec::new(),
            log_scroll_from_bottom: 0,
            mem: MemorySample::default(),
            cpu: CpuSample::default(),
            status_msg: "Ready".to_string(),
            tunnel_busy: false,
            tunnel_rx: None,
            update_check_rx: None,
            update_busy: false,
            update_rx: None,
        }
    }

    pub fn selected_service_name(&self) -> Option<&str> {
        self.services.get(self.selected).map(|s| s.name.as_str())
    }

    pub fn refresh(&mut self, paths: &StatePaths, sampler: &mut ResourceSampler) {
        let (mem, cpu) = sampler.sample();
        self.mem = mem;
        self.cpu = cpu;

        let daemon_up = is_daemon_running(paths);
        self.daemon_up = daemon_up;
        if daemon_up {
            if let Ok(resp) = send_request(paths, &Request::Status) {
                let mut services = resp.services.unwrap_or_default();
                for s in &mut services {
                    if s.state == "running" {
                        if let Some(pid) = s.pid {
                            s.rss_bytes = read_rss_bytes(pid).or(s.rss_bytes);
                        }
                    }
                }
                self.services = services;
                self.proxy = resp.proxy;
            }
        } else {
            self.services.clear();
            self.proxy = load_config(&paths.config).ok().map(|cfg| ProxyStatus {
                enabled: cfg.proxy.enabled,
                listening: false,
                listen: cfg.proxy.listen,
                routes: cfg.proxy.routes,
                last_error: None,
            });
        }

        if self.services.is_empty() {
            self.selected = 0;
            self.table_state.select(None);
            self.log_lines.clear();
            self.tunnel_url = None;
        } else {
            if self.selected >= self.services.len() {
                self.selected = self.services.len() - 1;
            }
            self.table_state.select(Some(self.selected));
            if let Some(name) = self.selected_service_name().map(|s| s.to_string()) {
                let log_path = paths.service_log(&name);
                self.log_lines = read_tail_lines(&log_path, MAX_LOG_LINES);
            }
            self.tunnel_url = read_active_tunnel_url(paths, &self.services);
        }

        // Poll background tunnel task completion if active.
        if let Some(ref rx) = self.tunnel_rx {
            if let Ok(res) = rx.try_recv() {
                self.tunnel_busy = false;
                self.tunnel_rx = None;
                match res {
                    Ok(msg) => self.status_msg = msg,
                    Err(err) => self.status_msg = format!("Tunnel error: {}", err),
                }
            }
        }

        // Poll background update check (once at interactive startup).
        if let Some(ref rx) = self.update_check_rx {
            if let Ok(ver) = rx.try_recv() {
                self.available_update = ver;
                self.update_check_rx = None;
            }
        }

        // Poll background self-update completion if active.
        if let Some(ref rx) = self.update_rx {
            if let Ok(res) = rx.try_recv() {
                self.update_busy = false;
                self.update_rx = None;
                match res {
                    Ok(msg) => {
                        self.available_update = None;
                        self.status_msg = msg;
                    }
                    Err(err) => self.status_msg = format!("Update error: {}", err),
                }
            }
        }
    }

    fn move_selection(&mut self, delta: isize) {
        if self.services.is_empty() {
            return;
        }
        let len = self.services.len() as isize;
        let next = (self.selected as isize + delta).clamp(0, len - 1) as usize;
        if next != self.selected {
            self.selected = next;
            self.table_state.select(Some(self.selected));
            self.log_scroll_from_bottom = 0;
        }
    }
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Terminal<CrosstermBackend<io::Stdout>>> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen)?;
        let backend = CrosstermBackend::new(stdout);
        let terminal = Terminal::new(backend)?;
        Ok(terminal)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(io::stdout(), LeaveAlternateScreen);
}

pub fn run_top(paths: &StatePaths, once: bool, interval_ms: u64) -> Result<()> {
    if once {
        return run_top_once(paths);
    }

    if !io::stdin().is_terminal() {
        anyhow::bail!(
            "interactive TUI requires a TTY; run via 'ssh -t ... hakokeel top' or use 'hakokeel top --once'"
        );
    }

    let report = collect_report();
    let env_tag = if report.capabilities.emulated_root_proot || !report.has_systemd {
        "proot/container".to_string()
    } else {
        "host".to_string()
    };

    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        prev_hook(info);
    }));

    let mut terminal = TerminalGuard::enter()?;
    let _guard = TerminalGuard;

    let mut sampler = ResourceSampler::new();
    let mut app = TuiApp::new(env_tag);
    {
        let (tx, rx) = mpsc::channel();
        let paths_clone = paths.clone();
        app.update_check_rx = Some(rx);
        std::thread::spawn(move || {
            let ver = crate::update::check_for_update(&paths_clone, false)
                .ok()
                .filter(|r| r.update_available)
                .map(|r| r.latest_version);
            let _ = tx.send(ver);
        });
    }
    app.refresh(paths, &mut sampler);
    std::thread::sleep(Duration::from_millis(120));
    app.refresh(paths, &mut sampler);

    let tick_interval = Duration::from_millis(interval_ms.max(150));
    let mut last_tick = Instant::now();

    loop {
        terminal.draw(|f| draw_ui(f, &mut app))?;

        let timeout = tick_interval
            .checked_sub(last_tick.elapsed())
            .unwrap_or(Duration::from_millis(10));
        let poll_dur = timeout.min(Duration::from_millis(100));

        if event::poll(poll_dur)? {
            if let Event::Key(key) = event::read()? {
                if key.kind == KeyEventKind::Press {
                    if key.code == KeyCode::Char('c')
                        && key.modifiers.contains(KeyModifiers::CONTROL)
                    {
                        break;
                    }
                    match key.code {
                        KeyCode::Char('q') | KeyCode::Esc => break,
                        KeyCode::Up | KeyCode::Char('k') => {
                            app.move_selection(-1);
                            app.refresh(paths, &mut sampler);
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            app.move_selection(1);
                            app.refresh(paths, &mut sampler);
                        }
                        KeyCode::Char('s') => {
                            if let Some(name) = app.selected_service_name().map(|s| s.to_string()) {
                                match ensure_daemon_running(paths).and_then(|_| {
                                    send_request(paths, &Request::Start { name: name.clone() })
                                }) {
                                    Ok(r) => app.status_msg = r.message,
                                    Err(e) => app.status_msg = format!("Start failed: {}", e),
                                }
                                app.refresh(paths, &mut sampler);
                            } else {
                                app.status_msg = "No service selected".to_string();
                            }
                        }
                        KeyCode::Char('x') => {
                            if let Some(name) = app.selected_service_name().map(|s| s.to_string()) {
                                match send_request(paths, &Request::Stop { name: name.clone() }) {
                                    Ok(r) => app.status_msg = r.message,
                                    Err(e) => app.status_msg = format!("Stop failed: {}", e),
                                }
                                app.refresh(paths, &mut sampler);
                            } else {
                                app.status_msg = "No service selected".to_string();
                            }
                        }
                        KeyCode::Char('r') => {
                            if let Some(name) = app.selected_service_name().map(|s| s.to_string()) {
                                match ensure_daemon_running(paths).and_then(|_| {
                                    send_request(paths, &Request::Restart { name: name.clone() })
                                }) {
                                    Ok(r) => app.status_msg = r.message,
                                    Err(e) => app.status_msg = format!("Restart failed: {}", e),
                                }
                                app.refresh(paths, &mut sampler);
                            } else {
                                app.status_msg = "No service selected".to_string();
                            }
                        }
                        KeyCode::Char('u') => {
                            match ensure_daemon_running(paths)
                                .and_then(|_| send_request(paths, &Request::Reload))
                            {
                                Ok(r) => app.status_msg = r.message,
                                Err(e) => app.status_msg = format!("Reload failed: {}", e),
                            }
                            app.refresh(paths, &mut sampler);
                        }
                        KeyCode::Char('U') => {
                            if app.update_busy {
                                app.status_msg = "Update already in progress...".to_string();
                            } else {
                                let (tx, rx) = mpsc::channel();
                                let paths_clone = paths.clone();
                                app.update_busy = true;
                                app.update_rx = Some(rx);
                                app.status_msg =
                                    "Checking & installing latest hakokeel release...".to_string();
                                std::thread::spawn(move || {
                                    let res = crate::update::perform_self_update(
                                        &paths_clone,
                                        None,
                                        false,
                                    )
                                    .map(|o| match o {
                                        crate::update::UpdateOutcome::AlreadyUpToDate {
                                            version,
                                        } => {
                                            format!("Already up to date ({})", version)
                                        }
                                        crate::update::UpdateOutcome::Updated {
                                            from, to, ..
                                        } => {
                                            format!(
                                                "Updated {} -> {} (binary replaced; services untouched — reopen top)",
                                                from, to
                                            )
                                        }
                                    })
                                    .map_err(|e| format!("{:#}", e));
                                    let _ = tx.send(res);
                                });
                            }
                        }
                        KeyCode::Char('p') => {
                            match toggle_proxy(paths) {
                                Ok(msg) => app.status_msg = msg,
                                Err(e) => app.status_msg = format!("Proxy toggle failed: {}", e),
                            }
                            app.refresh(paths, &mut sampler);
                        }
                        KeyCode::Char('t') => {
                            if app.tunnel_busy {
                                app.status_msg =
                                    "Tunnel operation already in progress...".to_string();
                            } else {
                                let is_running = app
                                    .services
                                    .iter()
                                    .any(|s| s.name == TUNNEL_SERVICE_NAME && s.state == "running");
                                let (tx, rx) = mpsc::channel();
                                let paths_clone = paths.clone();
                                app.tunnel_busy = true;
                                app.tunnel_rx = Some(rx);
                                app.status_msg = if is_running {
                                    "Stopping Cloudflare Tunnel...".to_string()
                                } else {
                                    "Starting Cloudflare Quick Tunnel...".to_string()
                                };
                                std::thread::spawn(move || {
                                    let res = if is_running {
                                        stop_tunnel(&paths_clone)
                                            .map(|_| "Tunnel stopped".to_string())
                                    } else {
                                        start_tunnel(&paths_clone, None, None)
                                            .map(|u| format!("Tunnel ready: {}", u))
                                    };
                                    let _ = tx.send(res.map_err(|e| format!("{:#}", e)));
                                });
                            }
                        }
                        KeyCode::PageUp => {
                            let max_scroll = app.log_lines.len().saturating_sub(1);
                            app.log_scroll_from_bottom = app
                                .log_scroll_from_bottom
                                .saturating_add(10)
                                .min(max_scroll);
                        }
                        KeyCode::PageDown => {
                            app.log_scroll_from_bottom =
                                app.log_scroll_from_bottom.saturating_sub(10);
                        }
                        KeyCode::Char('g') | KeyCode::Home => {
                            app.log_scroll_from_bottom = app.log_lines.len().saturating_sub(1);
                        }
                        KeyCode::Char('G') | KeyCode::End => {
                            app.log_scroll_from_bottom = 0;
                        }
                        _ => {}
                    }
                }
            }
        }

        if last_tick.elapsed() >= tick_interval {
            app.refresh(paths, &mut sampler);
            last_tick = Instant::now();
        }
    }

    Ok(())
}

pub fn run_top_once(paths: &StatePaths) -> Result<()> {
    let report = collect_report();
    let env_tag = if report.capabilities.emulated_root_proot || !report.has_systemd {
        "proot/container".to_string()
    } else {
        "host".to_string()
    };

    let mut sampler = ResourceSampler::new();
    let mut app = TuiApp::new(env_tag);
    app.refresh(paths, &mut sampler);
    std::thread::sleep(Duration::from_millis(200));
    app.refresh(paths, &mut sampler);

    let backend = TestBackend::new(110, 28);
    let mut terminal = Terminal::new(backend)?;
    terminal.draw(|f| draw_ui(f, &mut app))?;

    let buf = terminal.backend().buffer();
    for y in 0..buf.area.height {
        let mut line = String::new();
        for x in 0..buf.area.width {
            line.push_str(buf[(x, y)].symbol());
        }
        println!("{}", line.trim_end());
    }
    Ok(())
}

fn toggle_proxy(paths: &StatePaths) -> Result<String> {
    paths.ensure_dirs()?;
    let mut cfg = load_config(&paths.config)?;
    cfg.proxy.enabled = !cfg.proxy.enabled;
    save_config(&paths.config, &cfg)?;
    ensure_daemon_running(paths)?;
    let resp = send_request(paths, &Request::Reload)?;
    Ok(resp.message)
}

pub fn draw_ui(frame: &mut Frame, app: &mut TuiApp) {
    let area = frame.area();
    if area.width < 10 || area.height < 6 {
        return;
    }

    let header_h = if app.tunnel_url.is_some() || app.available_update.is_some() {
        3
    } else {
        2
    };
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(header_h),
            Constraint::Length(3),
            Constraint::Min(4),
            Constraint::Length(2),
        ])
        .split(area);

    draw_header(frame, chunks[0], app);
    draw_gauges(frame, chunks[1], app);
    draw_body(frame, chunks[2], app);
    draw_footer(frame, chunks[3], app);
}

fn draw_header(frame: &mut Frame, area: Rect, app: &TuiApp) {
    let daemon_span = if app.daemon_up {
        Span::styled(
            "online",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(
            "offline",
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )
    };

    let proxy_span = match &app.proxy {
        Some(p) if p.enabled && p.listening => Span::styled(
            format!("listening {} ({} routes)", p.listen, p.routes.len()),
            Style::default().fg(Color::Cyan),
        ),
        Some(p) if p.enabled => Span::styled(
            format!(
                "error ({})",
                p.last_error.as_deref().unwrap_or("bind failed")
            ),
            Style::default().fg(Color::Red),
        ),
        _ => Span::styled("off", Style::default().fg(Color::DarkGray)),
    };

    let header_spans = vec![
        Span::styled(
            format!(" hakokeel v{} ", env!("CARGO_PKG_VERSION")),
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            format!("[{}]", app.env_tag),
            Style::default().fg(Color::Yellow),
        ),
        Span::raw("  daemon: "),
        daemon_span,
        Span::raw("  proxy: "),
        proxy_span,
    ];
    let mut lines = vec![Line::from(header_spans)];

    if app.tunnel_url.is_some() || app.available_update.is_some() {
        let mut second = Vec::new();
        if let Some(ref url) = app.tunnel_url {
            second.push(Span::raw(" tunnel: "));
            second.push(Span::styled(
                url.clone(),
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::UNDERLINED),
            ));
        }
        if let Some(ref ver) = app.available_update {
            if !second.is_empty() {
                second.push(Span::raw("   "));
            } else {
                second.push(Span::raw(" "));
            }
            second.push(Span::styled(
                format!(" ⬆ {} (U:update) ", ver),
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        lines.push(Line::from(second));
    }

    let p = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::BOTTOM)
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    frame.render_widget(p, area);
}

fn draw_gauges(frame: &mut Frame, area: Rect, app: &TuiApp) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
        .split(area);

    let mem_pct = app.mem.ratio() * 100.0;
    let mem_color = usage_color(mem_pct);
    let cache_part = app
        .mem
        .cache_bytes
        .filter(|&c| c > 0)
        .map(|c| format!(" · cache {}", short_bytes(c)))
        .unwrap_or_default();
    let oom_part = app
        .mem
        .oom_kills
        .map(|o| format!(" · OOM:{}", o))
        .unwrap_or_default();
    let mem_label = format!(
        "{} / {} ({:.1}%){}{}",
        short_bytes(app.mem.used_bytes),
        short_bytes(app.mem.total_bytes),
        mem_pct,
        cache_part,
        oom_part
    );
    let mem_title = if app.mem.source == "cgroup" && app.mem.cache_bytes.is_some() {
        " Memory (cgroup working) ".to_string()
    } else {
        format!(" Memory ({}) ", app.mem.source)
    };
    let mem_gauge = Gauge::default()
        .block(Block::default().borders(Borders::ALL).title(mem_title))
        .gauge_style(Style::default().fg(mem_color).bg(Color::DarkGray))
        .ratio(app.mem.ratio())
        .label(mem_label);
    frame.render_widget(mem_gauge, cols[0]);

    let cpu_ratio = (app.cpu.percent / 100.0).clamp(0.0, 1.0);
    let cpu_color = usage_color(app.cpu.percent);
    let cpu_extra = app
        .cpu
        .nr_throttled
        .map(|t| format!(" · throttled: {}", t))
        .unwrap_or_default();
    let cpu_label = format!(
        "{:.2} / {:.2} cores ({:.1}%){}",
        app.cpu.used_cores, app.cpu.capacity_cores, app.cpu.percent, cpu_extra
    );
    let cpu_gauge = Gauge::default()
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(" CPU ({}) ", app.cpu.source)),
        )
        .gauge_style(Style::default().fg(cpu_color).bg(Color::DarkGray))
        .ratio(cpu_ratio)
        .label(cpu_label);
    frame.render_widget(cpu_gauge, cols[1]);
}

fn draw_body(frame: &mut Frame, area: Rect, app: &mut TuiApp) {
    let dir = if area.width >= 90 {
        Direction::Horizontal
    } else {
        Direction::Vertical
    };
    let panes = Layout::default()
        .direction(dir)
        .constraints([Constraint::Percentage(52), Constraint::Percentage(48)])
        .split(area);

    draw_left_pane(frame, panes[0], app);
    draw_logs_pane(frame, panes[1], app);
}

fn draw_left_pane(frame: &mut Frame, area: Rect, app: &mut TuiApp) {
    let has_routes = app
        .proxy
        .as_ref()
        .map(|p| !p.routes.is_empty())
        .unwrap_or(false);

    if has_routes && area.height >= 9 {
        let route_count = app.proxy.as_ref().map(|p| p.routes.len()).unwrap_or(0);
        let route_h = (route_count as u16 + 2).min(6).min(area.height / 2);
        let split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(4), Constraint::Length(route_h)])
            .split(area);
        draw_services_table(frame, split[0], app);
        draw_routes_panel(frame, split[1], app);
    } else {
        draw_services_table(frame, area, app);
    }
}

fn draw_services_table(frame: &mut Frame, area: Rect, app: &mut TuiApp) {
    let block = Block::default().borders(Borders::ALL).title(" Services ");
    if app.services.is_empty() {
        let msg = if app.daemon_up {
            "No services registered. Use `hakokeel run <name> -- <cmd>`."
        } else {
            "Daemon is stopped. Press 'u' to start/reload."
        };
        let p = Paragraph::new(msg)
            .style(Style::default().fg(Color::DarkGray))
            .block(block)
            .wrap(Wrap { trim: true });
        frame.render_widget(p, area);
        return;
    }

    let header = Row::new(vec!["NAME", "STATE", "PID", "UP", "RST", "MEM", "PORT"]).style(
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    );

    let rows: Vec<Row> = app
        .services
        .iter()
        .map(|s| {
            let state_style = match s.state.as_str() {
                "running" => Style::default().fg(Color::Green),
                "backoff" => Style::default().fg(Color::Yellow),
                "failed" => Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                "exited" => Style::default().fg(Color::Red),
                _ => Style::default().fg(Color::DarkGray),
            };
            let pid = s
                .pid
                .map(|p| p.to_string())
                .unwrap_or_else(|| "-".to_string());
            let up = s
                .uptime_secs
                .map(format_uptime)
                .unwrap_or_else(|| "-".to_string());
            let mem = s
                .rss_bytes
                .map(|b| format!("{:.1}M", b as f64 / (1024.0 * 1024.0)))
                .unwrap_or_else(|| "-".to_string());
            let port = s
                .health_port
                .map(|p| p.to_string())
                .unwrap_or_else(|| "-".to_string());

            Row::new(vec![
                Span::raw(s.name.clone()),
                Span::styled(s.state.clone(), state_style),
                Span::raw(pid),
                Span::raw(up),
                Span::raw(s.restarts.to_string()),
                Span::raw(mem),
                Span::raw(port),
            ])
        })
        .collect();

    let table = Table::new(
        rows,
        [
            Constraint::Min(12),
            Constraint::Length(8),
            Constraint::Length(5),
            Constraint::Length(5),
            Constraint::Length(3),
            Constraint::Length(5),
            Constraint::Length(5),
        ],
    )
    .column_spacing(1)
    .header(header)
    .block(block)
    .row_highlight_style(
        Style::default()
            .bg(Color::Blue)
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
    );

    frame.render_stateful_widget(table, area, &mut app.table_state);
}

fn draw_routes_panel(frame: &mut Frame, area: Rect, app: &TuiApp) {
    let mut lines = Vec::new();
    if let Some(ref p) = app.proxy {
        for (prefix, route) in &p.routes {
            let target = if let Some(ref u) = route.upstream {
                format!("upstream {}", u)
            } else if let Some(ref d) = route.static_dir {
                format!("static {}", d)
            } else {
                "unconfigured".to_string()
            };
            lines.push(Line::from(vec![
                Span::styled(
                    format!("{} ", prefix),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(format!("-> {}", target)),
            ]));
        }
    }
    let widget = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Proxy Routes "),
    );
    frame.render_widget(widget, area);
}

fn draw_logs_pane(frame: &mut Frame, area: Rect, app: &TuiApp) {
    let title = match app.selected_service_name() {
        Some(name) if app.log_scroll_from_bottom > 0 => {
            format!(" Logs: {} (scroll -{}) ", name, app.log_scroll_from_bottom)
        }
        Some(name) => format!(" Logs: {} (live) ", name),
        None => " Logs ".to_string(),
    };

    let block = Block::default().borders(Borders::ALL).title(title);
    let inner_height = area.height.saturating_sub(2) as usize;
    if app.log_lines.is_empty() || inner_height == 0 {
        let p = Paragraph::new("(no logs yet)")
            .style(Style::default().fg(Color::DarkGray))
            .block(block);
        frame.render_widget(p, area);
        return;
    }

    let total = app.log_lines.len();
    let end = total.saturating_sub(app.log_scroll_from_bottom);
    let start = end.saturating_sub(inner_height);

    let styled_lines: Vec<Line> = app.log_lines[start..end]
        .iter()
        .map(|l| {
            let style = if l.contains("] [err] ") {
                Style::default().fg(Color::LightRed)
            } else if l.contains("] [sys] ") {
                Style::default().fg(Color::Cyan)
            } else {
                Style::default()
            };
            Line::from(Span::styled(l.clone(), style))
        })
        .collect();

    let p = Paragraph::new(styled_lines).block(block);
    frame.render_widget(p, area);
}

fn draw_footer(frame: &mut Frame, area: Rect, app: &TuiApp) {
    let msg_line = Line::from(vec![
        Span::styled(" Status: ", Style::default().fg(Color::DarkGray)),
        Span::styled(app.status_msg.clone(), Style::default().fg(Color::White)),
    ]);
    let help_line = Line::from(Span::styled(
        " ↑/↓:Sel  s:Start  x:Stop  r:Rst  u:Up  U:Update  p:Proxy  t:Tunnel  PgUp/Dn:Logs  q:Quit",
        Style::default().fg(Color::Yellow),
    ));
    let p = Paragraph::new(vec![msg_line, help_line]);
    frame.render_widget(p, area);
}

fn usage_color(pct: f64) -> Color {
    if pct >= 90.0 {
        Color::Red
    } else if pct >= 70.0 {
        Color::Yellow
    } else {
        Color::Green
    }
}

fn short_bytes(bytes: u64) -> String {
    let _ = format_bytes; // keep import clear
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    if bytes as f64 >= GIB {
        format!("{:.2} GiB", bytes as f64 / GIB)
    } else {
        format!("{:.1} MiB", bytes as f64 / MIB)
    }
}

fn read_tail_lines(path: &std::path::Path, max_lines: usize) -> Vec<String> {
    let file = match fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return Vec::new(),
    };
    let reader = BufReader::new(file);
    let mut ring = Vec::new();
    for line in reader.lines().map_while(Result::ok) {
        ring.push(line);
    }
    let start = ring.len().saturating_sub(max_lines);
    ring.split_off(start)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RouteConfig;
    use std::collections::BTreeMap;

    #[test]
    fn test_parse_cgroup_cpu_stat() {
        let sample = "\
usage_usec 5854968
user_usec 976588
system_usec 4878380
nr_periods 692
nr_throttled 3
throttled_usec 12000
";
        assert_eq!(parse_cgroup_cpu_stat(sample), (Some(5_854_968), Some(3)));
    }

    #[test]
    fn test_parse_cgroup_oom_kills() {
        let sample = "\
low 0
high 0
max 0
oom 0
oom_kill 2
oom_group_kill 0
";
        assert_eq!(parse_cgroup_oom_kills(sample), Some(2));
    }

    #[test]
    fn test_compute_cgroup_cpu_sample() {
        // 0.25s of CPU time across 1.0s wall time on 1.25 core quota -> 20%
        let sample = compute_cgroup_cpu_sample(1_000_000, 1_250_000, 1_000_000, 1.25, Some(1));
        assert_eq!(sample.source, "cgroup");
        assert!((sample.used_cores - 0.25).abs() < 1e-6);
        assert!((sample.percent - 20.0).abs() < 1e-6);
        assert_eq!(sample.nr_throttled, Some(1));
    }

    #[test]
    fn test_draw_ui_normal_and_small_buffers() {
        let mut app = TuiApp::new("proot/container".to_string());
        app.daemon_up = true;
        app.mem = MemorySample {
            source: "cgroup",
            used_bytes: 25 * 1024 * 1024,
            total_bytes: 4 * 1024 * 1024 * 1024,
            cache_bytes: Some(512 * 1024 * 1024),
            oom_kills: Some(0),
            ..MemorySample::default()
        };
        app.available_update = Some("v0.7.0".to_string());
        app.cpu = CpuSample {
            source: "cgroup",
            used_cores: 0.12,
            capacity_cores: 1.25,
            percent: 9.6,
            nr_throttled: Some(0),
        };
        app.services.push(ServiceStatus {
            name: "demo-ai".to_string(),
            state: "running".to_string(),
            pid: Some(418),
            uptime_secs: Some(65),
            restarts: 0,
            last_exit_code: None,
            rss_bytes: Some(2 * 1024 * 1024),
            health_port: Some(19001),
            command: "perl server.pl".to_string(),
        });
        app.table_state.select(Some(0));
        let mut routes = BTreeMap::new();
        routes.insert(
            "/ai".to_string(),
            RouteConfig {
                upstream: Some("127.0.0.1:19001".to_string()),
                static_dir: None,
                strip_prefix: true,
                cors: false,
                supabase_apikey_auth: false,
            },
        );
        app.proxy = Some(ProxyStatus {
            enabled: true,
            listening: true,
            listen: "0.0.0.0:18080".to_string(),
            routes,
            last_error: None,
        });
        app.tunnel_url = Some("https://demo-test.trycloudflare.com".to_string());
        app.log_lines = vec![
            "[2026-12-25T02:30:00Z] [sys] started 'demo-ai'".to_string(),
            "[2026-12-25T02:30:01Z] [out] ai heartbeat ok".to_string(),
        ];

        // Normal terminal 100x28
        let backend = TestBackend::new(100, 28);
        let mut term = Terminal::new(backend).unwrap();
        term.draw(|f| draw_ui(f, &mut app)).unwrap();
        let buf = term.backend().buffer();
        let mut text = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                text.push_str(buf[(x, y)].symbol());
            }
            text.push('\n');
        }
        let expected_header = format!("hakokeel v{}", env!("CARGO_PKG_VERSION"));
        assert!(text.contains(&expected_header), "missing header:\n{}", text);
        assert!(text.contains("U:update"), "missing update badge:\n{}", text);
        assert!(
            text.contains("cgroup working"),
            "missing working-set title:\n{}",
            text
        );
        assert!(
            text.contains("cache 512.0 MiB"),
            "missing cache breakdown:\n{}",
            text
        );
        assert!(text.contains("4.00 GiB"), "missing memory quota:\n{}", text);
        assert!(text.contains("1.25 cores"), "missing cpu quota:\n{}", text);
        assert!(text.contains("demo-ai"), "missing service name:\n{}", text);
        assert!(text.contains("/ai"), "missing proxy route:\n{}", text);
        assert!(
            text.contains("ai heartbeat ok"),
            "missing log line:\n{}",
            text
        );

        // Small terminal 60x18 (must not panic)
        let small = TestBackend::new(60, 18);
        let mut small_term = Terminal::new(small).unwrap();
        small_term.draw(|f| draw_ui(f, &mut app)).unwrap();
    }
}
