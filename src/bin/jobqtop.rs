//! jobqtop - htop-style terminal UI for jobque.
use std::collections::HashSet;
use std::io::{stdout, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::Parser;
use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyModifiers, MouseButton,
    MouseEvent, MouseEventKind,
};
use crossterm::style::{Attribute, Color, Print, ResetColor, SetAttribute, SetForegroundColor};
use crossterm::terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{execute, queue};

use jobque_core::config::TopArgs;
use jobque_core::control;
use jobque_core::db::Db;
use jobque_core::model::*;
use jobque_core::policy::SecurityPolicy;
use jobque_core::util::{epoch_now, home_expand, iso_to, parse_memory, resolve_logical, validate_id};
use jobque_core::{catalog, deps, inspect, uds, yaml};
use jobque_core::submit::{self, SubmitOpts};

/// Resource bounds: the TUI never loads or displays an unbounded list.
const MAX_TUI_JOBS: usize = 1000;
const MAX_TUI_DEFS: usize = 256;
const MAX_TUI_CLASSES: usize = 64;

fn main() {
    let args = TopArgs::parse();
    if !(1..=100).contains(&args.delay) {
        die(&format!("-d/--delay must be in 1..100 (got {})", args.delay));
    }
    // A control subcommand runs the former jobqctl operation and exits; with
    // no subcommand the same binary starts the TUI.
    if let Some(cmd) = &args.cmd {
        match control::run(&args, cmd) {
            Ok(lines) => {
                for l in lines {
                    println!("{}", l);
                }
            }
            Err(e) => {
                eprintln!("jobqtop: {}", e);
                std::process::exit(1);
            }
        }
        return;
    }
    let policy = match control::build_policy(&args) { Ok(p) => p, Err(e) => die(&e) };
    let db = match Db::open(&args.db, 5000) { Ok(d) => d, Err(e) => die(&e) };
    if !args.readonly {
        if let Err(e) = db.init_schema() { die(&e); }
        if let Err(e) = catalog::ensure_catalog(&args.catalog_dir) { die(&e); }
        if let Err(e) = catalog::rescan(&db, &args.catalog_dir, None) { eprintln!("catalog rescan: {}", e); }
    }

    let mut app = App::new(db, args, policy);
    let result = app.run();
    let _ = terminal::disable_raw_mode();
    let _ = execute!(stdout(), LeaveAlternateScreen, DisableMouseCapture, ResetColor, Show);
    // Opening and closing a job terminal (F12 -> a, docker attach) can leave
    // the cursor mid-line on the screen beneath the TUI. Start the shell
    // prompt on a fresh line when jobqtop exits.
    let _ = execute!(stdout(), Print("\r\n"));
    if let Err(e) = result { eprintln!("jobqtop: {}", e); std::process::exit(1); }
}

fn die(msg: &str) -> ! { eprintln!("jobqtop: {}", msg); std::process::exit(1); }

#[derive(Clone, Copy, PartialEq)]
enum SortCol { Id, Name, Class, State, Pri, Cpu, Mem, Time, Owner, Retry }
impl SortCol {
    fn next(self) -> Self {
        match self { Self::Id => Self::Name, Self::Name => Self::Class, Self::Class => Self::State,
            Self::State => Self::Pri, Self::Pri => Self::Cpu, Self::Cpu => Self::Mem, Self::Mem => Self::Time,
            Self::Time => Self::Owner, Self::Owner => Self::Retry, Self::Retry => Self::Id }
    }
    fn label(self) -> &'static str {
        match self { Self::Id => "ID", Self::Name => "JOB_NAME", Self::Class => "CLASS", Self::State => "ST",
            Self::Pri => "PRI", Self::Cpu => "CPU", Self::Mem => "MEM", Self::Time => "TIME",
            Self::Owner => "OWNER", Self::Retry => "RETRY" }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Screen { Main, Help, Setup, Defs, Detail, Menu, Control }

#[derive(Clone, Copy, PartialEq)]
enum ViewMode { All, Class, Tree }
impl ViewMode {
    fn next(self) -> Self {
        match self { Self::All => Self::Class, Self::Class => Self::Tree, Self::Tree => Self::All }
    }
    fn label(self) -> &'static str {
        match self { Self::All => "all", Self::Class => "class", Self::Tree => "tree" }
    }
}

struct App {
    db: Db,
    args: TopArgs,
    policy: Arc<SecurityPolicy>,
    jobs: Vec<Job>,
    queues: Vec<Queue>,
    defs: Vec<JobDefinition>,
    stuck: HashSet<String>,
    class_idx: usize,
    view_mode: ViewMode,
    cursor: usize,
    top: usize,
    list_y: u16,
    list_rows: usize,
    tags: HashSet<String>,
    anchor: Option<String>,
    filter: String,
    search: String,
    sort: SortCol,
    reverse: bool,
    screen: Screen,
    detail_job: Option<String>,
    detail_pane: usize,
    detail_scroll: usize,
    detail_follow: bool,
    detail_probes: Vec<String>,
    menu_sel: usize,
    def_cursor: usize,
    def_top: usize,
    def_rows: usize,
    pending_def_delete: Option<String>,
    setup_cursor: usize,
    pending_confirm: Option<(usize, Vec<String>)>,
    ctl_sel: usize,
    ctl_output: Vec<String>,
    pending_ctl_restore: Option<String>,
    prompt: Option<(String, String)>,
    prompt_action: String,
    status: String,
    paused: bool,
    started: Instant,
    last_refresh: Instant,
    /// Terminal size sampled at the start of the current frame. Every write
    /// is clipped to it so no line can wrap into the next row.
    scr_w: u16,
    scr_h: u16,
}

impl App {
    fn new(db: Db, args: TopArgs, policy: Arc<SecurityPolicy>) -> Self {
        Self { db, args, policy, jobs: vec![], queues: vec![], defs: vec![], stuck: HashSet::new(), class_idx: 0,
            view_mode: ViewMode::All, cursor: 0, top: 0, list_y: 0, list_rows: 0,
            tags: HashSet::new(), anchor: None, filter: String::new(), search: String::new(),
            sort: SortCol::Id, reverse: false, screen: Screen::Main, detail_job: None, detail_pane: 0,
            detail_scroll: 0, detail_follow: true, detail_probes: vec![], menu_sel: 0, def_cursor: 0,
            def_top: 0, def_rows: 10, pending_def_delete: None,
            setup_cursor: 0, pending_confirm: None, ctl_sel: 0, ctl_output: vec![],
            pending_ctl_restore: None, prompt: None, prompt_action: String::new(),
            status: "ready".into(), paused: false, started: Instant::now(),
            last_refresh: Instant::now() - Duration::from_secs(10), scr_w: 100, scr_h: 30 }
    }

    fn run(&mut self) -> Result<(), String> {
        terminal::enable_raw_mode().map_err(|e| e.to_string())?;
        let mut out = stdout();
        execute!(out, EnterAlternateScreen, Hide, Clear(ClearType::All), EnableMouseCapture)
            .map_err(|e| e.to_string())?;
        let delay = (self.args.delay as u64) * 100;
        loop {
            self.refresh()?;
            self.draw(&mut out)?;
            if event::poll(Duration::from_millis(delay)).map_err(|e| e.to_string())? {
                let ev = event::read().map_err(|e| e.to_string())?;
                if self.handle_event(ev)? { break; }
            }
        }
        Ok(())
    }

    fn refresh(&mut self) -> Result<(), String> {
        if self.paused && self.last_refresh.elapsed() < Duration::from_secs(3600) { return Ok(()); }
        self.jobs = self.db.list_jobs(None, None)?.into_iter().take(MAX_TUI_JOBS).collect();
        self.queues = self.db.list_queues()?.into_iter().take(MAX_TUI_CLASSES).collect();
        self.defs = self.db.list_definitions()?.into_iter().take(MAX_TUI_DEFS).collect();
        // Dependency-stuck marker: refresh from the same diagnosis the daemon
        // uses, so a `Q!` row means a blocked edge or a wait-for cycle.
        let mut stuck = HashSet::new();
        if let Ok(d) = deps::diagnose(&self.db) {
            for w in &d.waiting {
                if w.edges.iter().any(|e| e.state.is_blocking()) {
                    stuck.insert(w.job_id.clone());
                }
            }
            for c in &d.cycles {
                for id in c {
                    stuck.insert(id.clone());
                }
            }
        }
        self.stuck = stuck;
        self.clamp_def_cursor();
        if self.class_idx >= self.queues.len() + 1 { self.class_idx = 0; }
        if self.setup_cursor >= self.queues.len() {
            self.setup_cursor = self.queues.len().saturating_sub(1);
        }
        self.last_refresh = Instant::now();
        Ok(())
    }

    /// Keep the definition cursor/top inside the freshly loaded catalog.
    fn clamp_def_cursor(&mut self) {
        if self.def_cursor >= self.defs.len() {
            self.def_cursor = self.defs.len().saturating_sub(1);
        }
        if self.def_top > self.def_cursor { self.def_top = self.def_cursor; }
    }

    /// Attach the selected job's container to the real terminal: the TUI
    /// leaves the alternate screen, `docker attach` inherits stdin/stdout and
    /// blocks, and the TUI is restored when the client exits (Ctrl-P Ctrl-Q
    /// detaches without stopping the job).
    fn start_attach_fullscreen(&mut self, id: &str) {
        if self.args.readonly {
            self.status = "readonly: attach disabled".into();
            return;
        }
        let job = match self.db.get_job(id) {
            Ok(Some(j)) => j,
            _ => { self.status = "attach: no such job".into(); return; }
        };
        if !job.state.is_running() {
            self.status = format!("attach: {} is state {}", id, job.state.code());
            return;
        }
        let container = match &job.container_id {
            Some(c) => c.clone(),
            None => {
                self.status = format!("attach: {} has no container (service job required)", id);
                return;
            }
        };
        let docker = std::env::var("JOBQUE_DOCKER").unwrap_or_else(|_| "docker".into());
        // Hand the terminal over. Raw mode stays on because an interactive
        // client wants it; docker attach saves and restores the termios state.
        let _ = execute!(stdout(), LeaveAlternateScreen, DisableMouseCapture, ResetColor, Show,
            Clear(ClearType::All));
        let status = Command::new(&docker)
            .arg("attach")
            .arg(&container)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .status();
        // Whatever happened (detach, container exit, spawn error), put the TUI
        // screen back so the user lands on the job list, not a blank terminal.
        let _ = terminal::enable_raw_mode();
        let _ = execute!(stdout(), EnterAlternateScreen, EnableMouseCapture, Hide,
            Clear(ClearType::All));
        self.last_refresh = Instant::now() - Duration::from_secs(3601);
        self.status = match status {
            Ok(s) if s.success() => format!("attach {} detached — back to jobqtop", id),
            Ok(s) => format!("attach {} ended (exit {}) — back to jobqtop", id, s.code().unwrap_or(-1)),
            Err(e) => format!("attach {}: {}", id, e),
        };
    }

    fn def_id_at(&self) -> Option<String> {
        self.defs.get(self.def_cursor).map(|d| d.def_id.clone())
    }

    fn move_def_cursor(&mut self, delta: i32) {
        if self.defs.is_empty() { self.def_cursor = 0; self.def_top = 0; return; }
        let last = self.defs.len() - 1;
        self.def_cursor = if delta > 0 {
            (self.def_cursor + delta as usize).min(last)
        } else {
            self.def_cursor.saturating_sub((-delta) as usize)
        };
        let rows = self.def_rows.max(1);
        if self.def_cursor < self.def_top { self.def_top = self.def_cursor; }
        if self.def_cursor >= self.def_top + rows { self.def_top = self.def_cursor + 1 - rows; }
    }

    /// Read the definition from the catalog file, not the DB cache, so an
    /// external edit is honoured without an explicit rescan (parity with C).
    fn def_text(&self, d: &jobque_core::model::JobDefinition) -> Result<String, String> {
        catalog::read_bounded(&d.path, catalog::MAX_DEF_BYTES)
            .map_err(|e| format!("{}: {}", d.def_id, e))
    }

    fn parse_def(&self, id: &str, text: &str) -> std::result::Result<JobSpec, String> {
        yaml::parse_with_extends(text, id, &self.args.catalog_dir, Some(&self.db),
            allowed_root_opt(&self.args)).map_err(|e| e.to_string())
    }

    fn force_refresh(&mut self) {
        self.last_refresh = Instant::now() - Duration::from_secs(3601);
        if let Err(e) = self.refresh() { self.status = e; } else { self.status = "refreshed".into(); }
    }

    fn visible(&self) -> Vec<usize> {
        let cls = if self.class_idx == 0 { None } else {
            self.queues.get(self.class_idx - 1).map(|q| q.class.as_str())
        };
        let mut idx: Vec<usize> = self.jobs.iter().enumerate()
            .filter(|(_, j)| cls.map(|c| c == j.class).unwrap_or(true))
            .filter(|(_, j)| self.filter.is_empty() || job_matches(j, &self.filter))
            .filter(|(_, j)| self.search.is_empty() || job_matches(j, &self.search))
            .map(|(i, _)| i).collect();
        idx.sort_by(|&a, &b| {
            let ja = &self.jobs[a]; let jb = &self.jobs[b];
            let group = match self.view_mode {
                ViewMode::All => ja.class.cmp(&jb.class),
                ViewMode::Class => ja.class.cmp(&jb.class),
                ViewMode::Tree => ja.class.cmp(&jb.class).then(ja.state.code().cmp(jb.state.code())),
            };
            let ord = if self.view_mode == ViewMode::All {
                self.cmp_jobs(ja, jb)
            } else {
                group.then_with(|| self.cmp_jobs(ja, jb))
            };
            if self.reverse { ord.reverse() } else { ord }
        });
        idx
    }

    fn cmp_jobs(&self, ja: &Job, jb: &Job) -> std::cmp::Ordering {
        match self.sort {
            SortCol::Id => ja.seq.cmp(&jb.seq), SortCol::Name => ja.job_name.cmp(&jb.job_name),
            SortCol::Class => ja.class.cmp(&jb.class), SortCol::State => ja.state.code().cmp(jb.state.code()),
            SortCol::Pri => ja.priority.cmp(&jb.priority), SortCol::Cpu => ja.resources_cpu.cmp(&jb.resources_cpu),
            SortCol::Mem => ja.resources_memory.cmp(&jb.resources_memory),
            SortCol::Time => ja.submitted_at.cmp(&jb.submitted_at), SortCol::Owner => ja.owner.cmp(&jb.owner),
            SortCol::Retry => (ja.attempt, ja.retry_limit).cmp(&(jb.attempt, jb.retry_limit)),
        }
    }

    fn selected_ids(&self) -> Vec<String> {
        if self.tags.is_empty() {
            let v = self.visible();
            v.get(self.cursor).map(|&i| vec![self.jobs[i].job_id.clone()]).unwrap_or_default()
        } else { self.tags.iter().cloned().collect() }
    }

    fn draw(&mut self, out: &mut std::io::Stdout) -> Result<(), String> {
        let (w, h) = terminal::size().unwrap_or((100, 30));
        self.scr_w = w;
        self.scr_h = h;
        queue!(out, MoveTo(0, 0), Clear(ClearType::All)).map_err(|e| e.to_string())?;
        let uptime = format!("{:02}:{:02}:{:02}", self.started.elapsed().as_secs() / 3600,
            (self.started.elapsed().as_secs() / 60) % 60, self.started.elapsed().as_secs() % 60);
        let running = self.jobs.iter().filter(|j| j.state.is_running()).count();
        let fail = self.jobs.iter().filter(|j| j.state == JobState::A && j.exit_status.unwrap_or(0) != 0).count();
        let retry = self.jobs.iter().filter(|j| j.state == JobState::T).count();
        let held = self.jobs.iter().filter(|j| j.state == JobState::H).count();
        let err = self.jobs.iter().filter(|j| j.state == JobState::E).count();
        let stuck = self.stuck.len();
        let ncpu = std::thread::available_parallelism().map(|n| n.get() as i64).unwrap_or(1).max(1);
        let load = running as f32 / ncpu as f32;
        // L4: a daemon that stopped publishing a fresh heartbeat is "stale".
        let ds = self.db.meta_get("daemon_status");
        let hb = self.db.meta_get("daemon_heartbeat").and_then(|s| iso_to(&s));
        let daemon = match (ds, hb) {
            (Some(s), Some(t)) if epoch_now() - t <= 15 => s,
            (Some(_), _) => "stale".into(),
            (None, _) => "offline".into(),
        };
        let l0 = format!(
            "jobque {} up {} {} workers load {:.2} jobs {} total, {} run, {} fail, {} retry, {} held, {} err, {} stuck daemon {}",
            VERSION, uptime, running, load, self.jobs.len(), running, fail, retry, held, err, stuck, daemon);
        let _ = self.text(out, 0, &l0, Color::White, true);

        // M23: CPU/MEM bars come from the resources of running jobs.
        let cpu_used: i64 = self.jobs.iter().filter(|j| j.state.is_running())
            .map(|j| j.resources_cpu).sum();
        let mem_used: i64 = self.jobs.iter().filter(|j| j.state.is_running())
            .filter_map(|j| j.resources_memory.as_deref().and_then(parse_memory)).sum();
        let slots: i64 = self.queues.iter().map(|q| q.max_concurrent).sum();
        let mem_total = total_memory_bytes();
        let slots_line = format!(
            "CPU[{}] MEM[{}] SLOTS[{} {}/{}] cpu {}c mem {}M/{}M",
            bar(cpu_used as f32 / ncpu as f32, 10, w),
            bar(mem_used as f32 / mem_total as f32, 10, w),
            bar(if slots > 0 { running as f32 / slots as f32 } else { 0.0 }, 10, w),
            running, slots, cpu_used, mem_used / (1024 * 1024), mem_total / (1024 * 1024));
        let _ = self.text(out, 1, &slots_line, Color::Cyan, false);
        // Classes sit side by side on one row so the job list starts higher.
        let classes = class_gauge_line(&self.queues, &self.jobs, w);
        let _ = self.text(out, 2, &classes, Color::Yellow, false);
        let mut y = 3;
        let tabs = self.class_tabs();
        let _ = self.text(out, y, &tabs, Color::White, true);
        y += 1;

        match self.screen {
            Screen::Main => { let _ = self.draw_main(out, y, w, h)?; }
            Screen::Help => { self.draw_help(out, y, w); }
            Screen::Setup => { self.draw_setup(out, y, w); }
            Screen::Defs => { self.draw_defs(out, y, w, h); }
            Screen::Detail => { self.draw_detail(out, y, w, h)?; }
            Screen::Menu => { self.draw_menu(out, y, w, h); }
            Screen::Control => { self.draw_control(out, y, w, h); }
        }
        let status_y = h.saturating_sub(2);
        let _ = self.text(out, status_y, &self.status_line(), Color::White, false);
        let _ = self.draw_fbar(out, h.saturating_sub(1), w);
        if let Some((label, buf)) = &self.prompt {
            let _ = self.text(out, status_y, &format!("{} {}", label, buf), Color::Green, true);
        }
        out.flush().map_err(|e| e.to_string())?;
        Ok(())
    }

    fn class_tabs(&self) -> String {
        let mut s = String::from("[0]All ");
        for (i, q) in self.queues.iter().enumerate() { s.push_str(&format!("[{}]{} ", i + 1, q.class)); }
        s
    }

    fn draw_main(&mut self, out: &mut std::io::Stdout, mut y: u16, w: u16, h: u16) -> Result<u16, String> {
        let narrow = w < 100; // L3: drop low-priority columns on narrow terminals
        let hdr = if narrow {
            format!("{:<1} {:<7} {:<10.10} {:<7.7} {:<3} {:<4} {:<4} {:<6}",
                "", "ID", "JOB_NAME", "CLASS", "ST", "PRI", "CPU", "STATE")
        } else {
            format!("{:<1} {:<7} {:<22} {:<10} {:<3} {:<4} {:<5} {:<4} {:<9} {:<8} {:<6}",
                "", "ID", "JOB_NAME", "CLASS", "ST", "PRI", "RETRY", "CPU", "TIME", "OWNER", "STATE")
        };
        let _ = self.text(out, y, &hdr, Color::DarkGrey, true);
        y += 1;
        self.list_y = y;
        let view = self.visible();
        let maxrows = h.saturating_sub(y + 2) as usize;
        self.list_rows = maxrows;
        if self.cursor >= view.len() { self.cursor = view.len().saturating_sub(1); }
        if self.cursor < self.top { self.top = self.cursor; }
        if self.cursor >= self.top + maxrows { self.top = self.cursor + 1 - maxrows; }
        for (row, &idx) in view.iter().skip(self.top).take(maxrows).enumerate() {
            let j = &self.jobs[idx];
            let marker = if self.tags.contains(&j.job_id) { '*' } else if row + self.top == self.cursor { '>' } else { ' ' };
            let st = if self.stuck.contains(&j.job_id) {
                format!("{}!", j.state.code())
            } else {
                j.state.code().to_string()
            };
            let time = j.started_at.as_deref().and_then(iso_to).map(|t| (epoch_now() - t).max(0))
                .map(|s| format!("{:02}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60))
                .unwrap_or_else(|| "--:--:--".into());
            let line = if narrow {
                format!("{:<1} {:<7} {:<10.10} {:<7.7} {:<3} {:<4} {:<4} {:<6}",
                    marker, j.seq, j.job_name, j.class, st, j.priority, j.resources_cpu, j.state.name())
            } else {
                format!("{:<1} {:<7} {:<22.22} {:<10.10} {:<3} {:<4} {:>2}/{} {:<4} {:<9} {:<8.8} {:<6}",
                    marker, j.seq, j.job_name, j.class, st, j.priority, j.attempt - 1, j.retry_limit,
                    j.resources_cpu, time, j.owner, j.state.name())
            };
            let (color, bold) = state_style(j.state, self.args.no_color);
            let _ = self.text(out, y + row as u16, &line, color, bold);
        }
        Ok(y + maxrows as u16)
    }

    /// Bottom function-key legend. Reverse video keeps it legible on both dark
    /// and light themes; the previous black foreground vanished on dark ones.
    fn draw_fbar(&self, out: &mut std::io::Stdout, y: u16, w: u16) -> Result<(), String> {
        let keys = ["F1Help", "F2Setup", "F3Find", "F4Filter", "F5View", "F6Sort",
                    "F7Pri+", "F8Pri-", "F9Actions", "F10Defs", "cControl", "F12Info"];
        let short = ["F1Help", "F2Set", "F3Find", "F4Filt", "F5View", "F6Sort",
                     "F7Pri+", "F8Pri-", "F9Act", "F10Def", "cCtrl", "F12Info"];
        let wide = keys.join(" | ");
        let compact = short.join(" ");
        let bar = if wide.chars().count() <= w as usize { wide } else { compact };
        // One column of margin on the right: writing the very last cell of the
        // last row makes eager-wrap hosts scroll the screen by a line.
        let bar = fit_cols(&bar, w.saturating_sub(1) as usize);
        queue!(out, MoveTo(0, y), SetAttribute(Attribute::Reverse)).map_err(|e| e.to_string())?;
        queue!(out, Print(bar), ResetColor, SetAttribute(Attribute::Reset)).map_err(|e| e.to_string())?;
        Ok(())
    }

    fn draw_help(&self, out: &mut std::io::Stdout, y: u16, _w: u16) {
        let lines = [
            "Keys: q quit | arrows/PgUp/PgDn/Home/End move | Space tag+anchor | v range | a all | i invert | U clear",
            "F1 help | F2 class setup | F3/f find (F for previous) | F4 filter (space/|/comma, Esc clears) | F6 sort",
            "F7/] priority+ | F8/[ priority- | F9/k job actions | F10/n definitions or quick submit | F12/l detail",
            "F5/t view all/class/tree | Shift-Tab class back | r refresh | P/M/T sort | I invert | p pause | Esc reset",
            "States: Q Queued  W Waiting  H Held  R Running  S Suspended  E Exiting  T Retrying  C Completed  A Archived",
            "F9 actions: 1 hold 2 release 3 rerun 4 delete(y/N) 5 suspend 6 resume 7 terminate(y/N) 8 rerun failed indices",
            "c control panel (former jobqctl): 1 explain 2 dry-run 3 backup 4 restore 5 job history 6 def history 7 queues",
        ];
        for (i, l) in lines.iter().enumerate() { let _ = self.text(out, y + i as u16, l, Color::White, false); }
    }

    fn draw_setup(&self, out: &mut std::io::Stdout, y: u16, _w: u16) {
        let _ = self.text(out, y,
            "F2 Setup - classes (arrows select | a add | c max_concurrent | w weight | d delete | Enter edit max | Esc back)",
            Color::Cyan, true);
        for (i, q) in self.queues.iter().enumerate() {
            let mark = if i == self.setup_cursor { ">" } else { " " };
            let _ = self.text(out, y + 1 + i as u16,
                &format!("{} {:<12} max_concurrent={:<3} weight={} {}",
                    mark, q.class, q.max_concurrent, q.weight, q.description.as_deref().unwrap_or("")),
                if i == self.setup_cursor { Color::Yellow } else { Color::White }, i == self.setup_cursor);
        }
        if self.args.readonly {
            let _ = self.text(out, y + 2 + self.queues.len() as u16,
                "READONLY: class changes disabled", Color::Red, true);
        }
    }

    fn draw_defs(&mut self, out: &mut std::io::Stdout, mut y: u16, _w: u16, h: u16) {
        let _ = self.text(out, y, &format!("jobque {}  YAML definitions  {}   {} definitions  [Enter]manual [s]schedule [p]pause [a]add [e]edit [d]delete [v]validate [r]rescan [Esc]back", VERSION, home_expand(&self.args.catalog_dir), self.defs.len()), Color::Cyan, true);
        y += 1;
        let _ = self.text(out, y, &format!("{:<1} {:<22} {:<20} {:<10} {:<28} {:<10} {:<12} {:<6} {:<6}", "", "ID", "NAME", "CLASS", "SCHEDULE", "STATUS", "NEXT RUN", "VALID", "RUNS"), Color::DarkGrey, true);
        y += 1;
        let max = h.saturating_sub(y + 3) as usize;
        self.def_rows = max.max(1);
        if self.def_top > self.def_cursor { self.def_top = self.def_cursor; }
        for (i, d) in self.defs.iter().skip(self.def_top).take(max).enumerate() {
            let row = self.def_top + i;
            let spec = if d.source.len() as u64 <= catalog::MAX_DEF_BYTES {
                yaml::parse_definition(&d.source, Some(&self.db), None).ok()
            } else { None };
            let sched = self.db.get_schedule(&d.def_id).ok().flatten();
            let (cls, name) = spec.as_ref().map(|s| (s.class.clone(), s.name.clone())).unwrap_or(("-".into(), d.def_id.clone()));
            let (sched_txt, status, next) = sched.as_ref().map(|s| (format!("{} {} {}", s.freq.as_str(), s.time_of_day, s.timezone), s.status.clone(), s.next_run_at.clone()))
                .unwrap_or(("-".into(), "-".into(), "-".into()));
            let runs = sched.as_ref().map(|s| match s.max_runs { Some(m) => format!("{}/{}", s.run_count, m), None => s.run_count.to_string() }).unwrap_or_else(|| "0".into());
            let line = format!("{:<1} {:<22.22} {:<20.20} {:<10.10} {:<28.28} {:<10.10} {:<12.12} {:<6} {:<6}",
                if row == self.def_cursor { ">" } else { "" }, d.def_id, name, cls, sched_txt, status,
                &next[..next.len().min(12)], if d.valid { "OK" } else { "ERR" }, runs);
            let color = if d.valid { Color::White } else { Color::Red };
            let _ = self.text(out, y + i as u16, &line, color, row == self.def_cursor);
        }
        let detail_y = h.saturating_sub(4);
        if let Some(d) = self.defs.get(self.def_cursor) {
            let msg = d.validation_error.clone().unwrap_or_else(|| format!("apiVersion=jobque/v1 kind=Job source_hash={}", &d.source_hash[..d.source_hash.len().min(12)]));
            let _ = self.text(out, detail_y, &msg, Color::Yellow, false);
        }
    }

    fn draw_detail(&mut self, out: &mut std::io::Stdout, y: u16, w: u16, h: u16) -> Result<(), String> {
        let id = self.detail_job.clone().unwrap_or_default();
        let j = match self.db.get_job(&id)? { Some(j) => j, None => { self.screen = Screen::Main; return Ok(()); } };
        let _ = self.text(out, y,
            &format!("Job {}  {}  class={} state={} attempt={} resume={}", j.job_id, j.job_name, j.class, j.state.code(), j.attempt, j.resume_step),
            Color::Cyan, true);

        let holds = if j.hold_types.is_empty() { "-".into() } else { j.hold_types.join(",") };
        let root = allowed_root(&self.args);
        let mut paths: Vec<String> = Vec::new();
        for s in &j.steps {
            for ds in s.inputs.iter().chain(s.outputs.iter()) {
                if !ds.dsn.is_empty() && !paths.contains(&ds.dsn) { paths.push(ds.dsn.clone()); }
            }
        }
        if let Some(p) = &j.output_path { if !p.is_empty() && !paths.contains(p) { paths.push(p.clone()); } }
        if let Some(p) = &j.error_path { if !p.is_empty() && !paths.contains(p) { paths.push(p.clone()); } }

        let mut info: Vec<String> = vec![
            format!("Owner: {} ({})   Priority: {}   Retry: {}/{}   Trigger: {}",
                j.owner, j.owner_uid, j.priority, j.attempt - 1, j.retry_limit, j.trigger.as_str()),
            format!("Submitted: {}   queued: {}   started: {}", j.submitted_at, j.queued_at, j.started_at.as_deref().unwrap_or("-")),
            format!("Definition: {}   schedule_run: {}   array: {}/{}",
                j.definition_id.as_deref().unwrap_or("-"),
                j.schedule_run.map(|n| n.to_string()).unwrap_or_else(|| "-".into()),
                j.array_index.map(|n| n.to_string()).unwrap_or_else(|| "-".into()),
                j.array_id.as_deref().unwrap_or("-")),
            format!("hold_types: {}   rerunable: {}", holds, j.rerunable),
            format!("resources: cpu={} mem={} gpu={} workdir={}",
                j.resources_cpu, j.resources_memory.as_deref().unwrap_or("-"), j.resources_gpu, j.working_dir),
            format!("limits: timeout={}s/step  maxRuntime={}s/job",
                j.timeout_seconds.map(|n| format!("{n}")).unwrap_or_else(|| "unlimited".into()),
                j.max_runtime_seconds.map(|n| format!("{n}")).unwrap_or_else(|| "unlimited".into())),
        ];
        if !paths.is_empty() {
            info.push(format!("resolved dsn paths (allowed-root = {})", if root.is_empty() { "-" } else { root }));
            for p in &paths {
                let resolved = if root.is_empty() { p.clone() } else {
                    match resolve_logical(root, p) { Ok(r) => r.display().to_string(), Err(e) => format!("<{}>", e) }
                };
                info.push(format!("  {} -> {}", p, resolved));
            }
        }
        let endpoints: Vec<String> = j.steps.iter().flat_map(|s| s.ports.iter()).map(|p| {
            let bind = if p.bind.is_empty() { "127.0.0.1".to_string() } else { p.bind.clone() };
            format!("http://{}:{} -> container {}/{}", bind, p.host, p.container, p.protocol)
        }).collect();
        if !endpoints.is_empty() {
            info.push("web service endpoints:".into());
            for e in &endpoints { info.push(format!("  {}", e)); }
        }
        if j.state.is_running() {
            if let Some(cid) = &j.container_id {
                info.push(format!(
                    "docker attach: job {} (container {}) — press a for full-screen attach; Ctrl-P Ctrl-Q returns",
                    j.job_id, cid));
            }
        }
        for probe in &self.detail_probes { info.push(format!("  {}", probe)); }

        let max_info = h.saturating_sub(y + 6) as usize;
        let mut yy = y + 1;
        for l in info.iter().take(max_info) {
            let _ = self.text(out, yy, l, Color::White, false);
            yy += 1;
        }

        let pane_y = yy.max(y + 1);
        let pane_title = if self.detail_pane == 0 {
            "--- log tail (last 20 lines) ---"
        } else {
            "--- state transitions ---"
        };
        let _ = self.text(out, pane_y, pane_title, Color::DarkGrey, true);
        let content_y = pane_y + 1;
        let maxrows = h.saturating_sub(content_y.saturating_add(3)) as usize;
        let content = if self.detail_pane == 0 {
            let mut lines: Vec<String> = Vec::new();
            if paths.is_empty() {
                lines.push("(no output/error paths configured)".into());
            } else {
                for p in &paths {
                    lines.push(format!("{}:", p));
                    match inspect::log_tail(root, p, 20) {
                        Ok(t) => { for l in t.lines() { lines.push(format!("  {}", l)); } }
                        Err(e) => lines.push(format!("  [warning: {}]", e)),
                    }
                }
            }
            lines.join("\n")
        } else {
            inspect::job_transitions(&self.db, &j.job_id).unwrap_or_default().iter()
                .map(|r| format!("{} | {} | {} | {}", r.at, r.actor, r.action, r.detail))
                .collect::<Vec<_>>().join("\n")
        };
        let lines: Vec<&str> = content.lines().collect();
        let tail = lines.len().saturating_sub(maxrows);
        let start = tail.saturating_sub(if self.detail_follow { 0 } else { self.detail_scroll });
        for (k, l) in lines.iter().skip(start).take(maxrows).enumerate() {
            let _ = self.text(out, content_y + k as u16,
                &fit_cols(l, w as usize), Color::Grey, false);
        }
        let _ = self.text(out, h.saturating_sub(3),
            "l log | t transitions | Tab switch | j/k scroll | End follow | a attach | Esc back", Color::Yellow, false);
        Ok(())
    }

    fn draw_menu(&self, out: &mut std::io::Stdout, y: u16, _w: u16, _h: u16) {
        let items = [
            "1  Hold (state -> H)              [DB]",
            "2  Release (H -> Q)               [DB]",
            "3  Rerun (state -> Q, attempt+1)  [DB]",
            "4  Delete                         [DB]  (confirm y/N)",
            "5  Suspend running (PAUSE)        [UDS]",
            "6  Resume suspended (RESUME)      [UDS]",
            "7  Terminate running (KILL)       [UDS]  (confirm y/N)",
            "8  Rerun failed array indices     [DB]",
            "Esc / q  cancel",
        ];
        let _ = self.text(out, y, "F9 Job actions (j/k to move, Enter or number to apply)", Color::Cyan, true);
        for (i, it) in items.iter().enumerate() {
            let _ = self.text(out, y + 1 + i as u16, &format!("  {}", it), Color::White, i == self.menu_sel);
        }
        if self.args.readonly {
            let _ = self.text(out, y + 11, "READONLY: mutations disabled", Color::Red, true);
        }
    }

    /// The former jobqctl operations, now driven from a TUI panel.
    fn draw_control(&self, out: &mut std::io::Stdout, mut y: u16, w: u16, h: u16) {
        const ITEMS: [&str; 7] = [
            "1  Explain job (selected or prompt)        [read]",
            "2  Dry-run definition (selected or prompt)  [read]",
            "3  Backup DB (default path if empty)        [write]",
            "4  Restore backup (jobqd must be stopped)   [write]",
            "5  History: job transitions                 [read]",
            "6  History: definition                      [read]",
            "7  Queues / class limits                    [read]",
        ];
        let _ = self.text(out, y,
            &format!("jobque {}  Control (former jobqctl)  j/k move | number or Enter apply | Esc/q back", VERSION),
            Color::Cyan, true);
        y += 1;
        for (i, it) in ITEMS.iter().enumerate() {
            let _ = self.text(out, y + i as u16, &format!("  {}", it),
                Color::White, i == self.ctl_sel);
        }
        let out_y = y + ITEMS.len() as u16 + 1;
        let _ = self.text(out, out_y, "--- output ---", Color::DarkGrey, true);
        if self.ctl_output.is_empty() {
            let _ = self.text(out, out_y + 1, "(no operation run yet)", Color::Grey, false);
        }
        let max = h.saturating_sub(out_y + 4) as usize;
        for (k, l) in self.ctl_output.iter().take(max).enumerate() {
            let _ = self.text(out, out_y + 1 + k as u16,
                &fit_cols(l, w as usize), Color::Grey, false);
        }
        if self.args.readonly {
            let _ = self.text(out, h.saturating_sub(4),
                "READONLY: all changes disabled", Color::Red, true);
        }
    }

    /// Write one line. The text is clipped to the sampled terminal width (and
    /// to width-1 on the last row, so the bottom-right cell is never written:
    /// hosts that wrap eagerly scroll the whole screen when it is). Nothing is
    /// drawn below the screen.
    fn text(&self, out: &mut std::io::Stdout, y: u16, s: &str, color: Color, bold: bool) -> Result<(), String> {
        if y >= self.scr_h.max(1) { return Ok(()); }
        let max = if y + 1 >= self.scr_h { self.scr_w.saturating_sub(1) } else { self.scr_w };
        let s = fit_cols(s, max as usize);
        queue!(out, MoveTo(0, y), SetForegroundColor(color)).map_err(|e| e.to_string())?;
        if bold { queue!(out, SetAttribute(Attribute::Bold)).map_err(|e| e.to_string())?; }
        queue!(out, Print(s), ResetColor, SetAttribute(Attribute::Reset)).map_err(|e| e.to_string())?;
        Ok(())
    }

    fn status_line(&self) -> String {
        let tags = self.tags.len();
        let base = if tags > 0 { format!("[TAG {}] ", tags) } else { String::new() };
        format!("{}sort={}{} view={} filter={} search={} class={} {}", base,
            self.sort.label(), if self.reverse { "!" } else { "" }, self.view_mode.label(),
            if self.filter.is_empty() { "-" } else { &self.filter },
            if self.search.is_empty() { "-" } else { &self.search },
            self.class_idx, self.status)
    }

    fn handle_event(&mut self, ev: Event) -> Result<bool, String> {
        let key = match ev {
            Event::Key(k) => k,
            Event::Mouse(me) => {
                if self.pending_confirm.is_some() || self.pending_def_delete.is_some() {
                    self.pending_confirm = None;
                    self.pending_def_delete = None;
                    self.status = "cancelled".into();
                } else if self.screen == Screen::Defs {
                    match me.kind {
                        MouseEventKind::ScrollUp => self.move_def_cursor(-1),
                        MouseEventKind::ScrollDown => self.move_def_cursor(1),
                        _ => {}
                    }
                } else {
                    self.handle_mouse(me)?;
                }
                return Ok(false);
            }
            _ => return Ok(false),
        };
        if let Some((_, buf)) = &mut self.prompt {
            match key.code {
                KeyCode::Char(c) => buf.push(c),
                KeyCode::Backspace => { buf.pop(); }
                KeyCode::Esc => { self.prompt = None; }
                KeyCode::Enter => {
                    let (label, value) = self.prompt.take().unwrap();
                    self.commit_prompt(&label, value)?;
                }
                _ => {}
            }
            return Ok(false);
        }
        // Confirmation for definition deletion: only 'y' deletes.
        if let Some(id) = self.pending_def_delete.take() {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => self.do_def_delete(&id),
                _ => self.status = "cancelled".into(),
            }
            return Ok(false);
        }
        // Confirmation for destructive F9 actions: only 'y' performs the action.
        if let Some((n, ids)) = self.pending_confirm.take() {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => self.perform_menu(n, ids)?,
                _ => self.status = "cancelled".into(),
            }
            return Ok(false);
        }
        // Restore replaces the live DB: require an explicit y/N.
        if let Some(path) = self.pending_ctl_restore.take() {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => self.run_control(4, path),
                _ => self.status = "cancelled".into(),
            }
            return Ok(false);
        }
        if self.screen == Screen::Control {
            match key.code {
                KeyCode::Char('j') | KeyCode::Down => self.ctl_sel = (self.ctl_sel + 1) % 7,
                KeyCode::Char('k') | KeyCode::Up => self.ctl_sel = (self.ctl_sel + 6) % 7,
                KeyCode::Esc => { self.screen = Screen::Main; self.status = "back to main".into(); }
                KeyCode::Enter => self.apply_control(self.ctl_sel + 1),
                KeyCode::Char(c) if ('1'..='7').contains(&c) => {
                    self.apply_control(c.to_digit(10).unwrap() as usize)
                }
                _ => {}
            }
            return Ok(false);
        }
        if self.screen == Screen::Menu {
            match key.code {
                KeyCode::Char('j') | KeyCode::Down => self.menu_sel = (self.menu_sel + 1) % 9,
                KeyCode::Char('k') | KeyCode::Up => self.menu_sel = (self.menu_sel + 8) % 9,
                KeyCode::Esc => self.screen = Screen::Main,
                KeyCode::Enter => {
                    if self.menu_sel == 8 {
                        self.screen = Screen::Main;
                        self.status = "cancelled".into();
                    } else {
                        self.apply_menu(self.menu_sel + 1)?;
                    }
                }
                KeyCode::Char(c) if ('1'..='8').contains(&c) => { self.apply_menu(c.to_digit(10).unwrap() as usize)?; }
                _ => {}
            }
            return Ok(false);
        }
        // M8: only 'q' on the main screen quits; elsewhere it is "back".
        if key.code == KeyCode::Char('q') || key.code == KeyCode::Char('Q') {
            if self.screen == Screen::Main { return Ok(true); }
            self.screen = Screen::Main;
            self.status = "back to main".into();
            return Ok(false);
        }
        if self.screen == Screen::Defs {
            match key.code {
                KeyCode::Up => self.move_def_cursor(-1),
                KeyCode::Down => self.move_def_cursor(1),
                KeyCode::PageUp => self.move_def_cursor(-10),
                KeyCode::PageDown => self.move_def_cursor(10),
                KeyCode::Home => { self.def_cursor = 0; self.def_top = 0; }
                KeyCode::End => { self.def_cursor = self.defs.len().saturating_sub(1); self.clamp_def_cursor(); }
                KeyCode::Esc => { self.screen = Screen::Main; self.status = "back to main".into(); }
                KeyCode::Char('e') => self.def_edit(),
                KeyCode::Char('d') => self.def_delete(),
                KeyCode::Enter => self.def_submit(),
                KeyCode::Char('s') => self.start_prompt(
                    "schedule (daily HH:MM [TZ] | weekly Mon,Fri HH:MM [TZ] | monthly 1,15 HH:MM [TZ]):", "schedule"),
                KeyCode::Char('v') => self.def_validate(),
                KeyCode::Char('r') => self.rescan_defs(),
                KeyCode::Char('a') => {
                    if self.args.readonly { self.status = "readonly: add disabled".into(); }
                    else { self.start_prompt("new def id:", "adddef"); }
                }
                KeyCode::Char('p') => {
                    if let Some(id) = self.def_id_at() { self.def_toggle(&id); }
                    else { self.status = "No definition selected".into(); }
                }
                _ => {}
            }
            // The definition screen owns its key space: never let main-screen
            // shortcuts move or mutate the job list while it is open.
            return Ok(false);
        }
        if self.screen == Screen::Detail {
            let handled = match key.code {
                KeyCode::Char('l') => { self.detail_pane = 0; true }
                KeyCode::Char('t') => { self.detail_pane = 1; true }
                KeyCode::Tab | KeyCode::BackTab => {
                    self.detail_pane = 1 - self.detail_pane;
                    true
                }
                KeyCode::Char('a') | KeyCode::Char('A') => {
                    if let Some(id) = self.selected_ids().first() {
                        self.start_attach_fullscreen(id);
                    } else {
                        self.status = "select a running job first".into();
                    }
                    true
                }
                KeyCode::Char('j') => { self.detail_scroll = self.detail_scroll.saturating_sub(1); self.detail_follow = false; true }
                KeyCode::Char('k') => { self.detail_scroll += 1; self.detail_follow = false; true }
                KeyCode::End => { self.detail_scroll = 0; self.detail_follow = true; self.status = "following tail".into(); true }
                KeyCode::Esc => {
                    self.filter.clear();
                    self.search.clear();
                    self.anchor = None;
                    self.screen = Screen::Main;
                    true
                }
                KeyCode::Char(_c) => false,
                _ => false,
            };
            if handled { return Ok(false); }
        }
        if self.screen == Screen::Setup {
            let handled = match key.code {
                KeyCode::Up => { self.setup_cursor = self.setup_cursor.saturating_sub(1); true }
                KeyCode::Down => {
                    if !self.queues.is_empty() { self.setup_cursor = (self.setup_cursor + 1).min(self.queues.len() - 1); }
                    true
                }
                KeyCode::Char('a') => {
                    if self.args.readonly { self.status = "readonly: class changes disabled".into(); }
                    else { self.start_prompt("new class name:", "addclass"); }
                    true
                }
                KeyCode::Char('c') | KeyCode::Enter => {
                    if self.args.readonly { self.status = "readonly: class changes disabled".into(); }
                    else if self.queues.is_empty() { self.status = "no class selected".into(); }
                    else { self.start_prompt("max_concurrent:", "classmax"); }
                    true
                }
                KeyCode::Char('w') => {
                    if self.args.readonly { self.status = "readonly: class changes disabled".into(); }
                    else if self.queues.is_empty() { self.status = "no class selected".into(); }
                    else { self.start_prompt("weight:", "classweight"); }
                    true
                }
                KeyCode::Char('d') => { self.setup_delete_class(); true }
                _ => false,
            };
            if handled { return Ok(false); }
        }
        match key.code {
            KeyCode::F(1) | KeyCode::Char('h') | KeyCode::Char('?') => self.screen = Screen::Help,
            KeyCode::F(2) | KeyCode::Char('S') => { self.setup_cursor = 0; self.screen = Screen::Setup; }
            KeyCode::F(3) | KeyCode::Char('f') => {
                if self.search.is_empty() { self.start_prompt("Find:", "search"); }
                else { self.find_next(false); }
            }
            KeyCode::Char('F') => self.find_next(true),
            KeyCode::F(4) => self.start_prompt("Filter:", "filter"),
            KeyCode::F(5) | KeyCode::Char('t') => {
                self.view_mode = self.view_mode.next();
                self.anchor = None;
                self.status = format!("View: {}", self.view_mode.label());
            }
            KeyCode::F(6) => self.sort = self.sort.next(),
            KeyCode::F(7) | KeyCode::Char(']') => self.change_priority(1)?,
            KeyCode::F(8) | KeyCode::Char('[') => self.change_priority(-1)?,
            KeyCode::F(9) | KeyCode::Char('k') => { self.menu_sel = 0; self.screen = Screen::Menu; }
            KeyCode::F(10) | KeyCode::Char('n') => {
                if self.args.file.is_some() { self.quick_submit(); }
                else { self.screen = Screen::Defs; self.status = "definition screen: p means pause schedule".into(); }
            }
            // Plain ASCII: Windows Terminal consumes F11 for fullscreen before
            // it ever reaches the PTY, so the panel deliberately has no F-key.
            KeyCode::Char('c') => {
                self.screen = Screen::Control;
                self.status = "control panel: former jobqctl operations".into();
            }
            KeyCode::F(12) | KeyCode::Char('l') => {
                if self.screen == Screen::Detail { self.detail_pane = 1 - self.detail_pane; }
                else if let Some(id) = self.selected_ids().first() {
                    self.detail_job = Some(id.clone());
                    self.detail_pane = 0;
                    self.detail_scroll = 0;
                    self.detail_follow = true;
                    self.compute_detail_probes();
                    self.screen = Screen::Detail;
                }
            }
            KeyCode::Esc => {
                self.filter.clear();
                self.search.clear();
                self.anchor = None;
                if self.screen != Screen::Main { self.screen = Screen::Main; }
            }
            KeyCode::Tab => { self.cycle_class(1); }
            KeyCode::BackTab => { self.cycle_class(self.queues.len() + 1); }
            KeyCode::Up => self.move_cursor(-1),
            KeyCode::Down => self.move_cursor(1),
            KeyCode::PageUp => self.move_cursor(-10),
            KeyCode::PageDown => self.move_cursor(10),
            KeyCode::Home => { self.cursor = 0; self.top = 0; }
            KeyCode::End => { self.cursor = self.visible().len().saturating_sub(1); }
            KeyCode::Char(' ') => {
                let view = self.visible();
                if let Some(&vi) = view.get(self.cursor) {
                    let id = self.jobs[vi].job_id.clone();
                    self.toggle_tag(&id);
                    self.anchor = Some(id);
                }
            }
            KeyCode::Char('a') => {
                let view = self.visible();
                let ids: Vec<String> = view.iter().map(|&i| self.jobs[i].job_id.clone()).collect();
                let all = !ids.is_empty() && ids.iter().all(|id| self.tags.contains(id));
                if all {
                    for id in &ids { self.tags.remove(id); }
                    self.status = format!("cleared {} visible tags", ids.len());
                } else {
                    for id in ids { self.tags.insert(id); }
                    self.status = format!("tagged {} visible", self.tags.len());
                }
            }
            KeyCode::Char('i') => {
                let view = self.visible();
                for &vi in &view { let id = self.jobs[vi].job_id.clone(); self.toggle_tag(&id); }
                self.status = format!("inverted {} visible rows, {} tagged total", view.len(), self.tags.len());
            }
            KeyCode::Char('U') => { self.tags.clear(); self.anchor = None; }
            KeyCode::Char('p') => { self.paused = !self.paused; self.status = if self.paused { "drawing paused" } else { "drawing resumed" }.into(); }
            KeyCode::Char('v') => {
                let view = self.visible();
                let a = self.anchor.as_deref()
                    .and_then(|anchor| view.iter().position(|&i| self.jobs[i].job_id == anchor));
                match a {
                    None => {
                        if let Some(&vi) = view.get(self.cursor) {
                            self.anchor = Some(self.jobs[vi].job_id.clone());
                            self.status = "range anchor set".into();
                        }
                    }
                    Some(a) => { self.apply_range(a, self.cursor, true); self.anchor = None; }
                }
            }
            KeyCode::Char('r') if self.screen == Screen::Main => self.force_refresh(),
            KeyCode::Char('P') => self.sort = SortCol::Pri,
            KeyCode::Char('M') => self.sort = SortCol::Mem,
            KeyCode::Char('T') => self.sort = SortCol::Time,
            KeyCode::Char('I') => self.reverse = !self.reverse,
            KeyCode::Char('/') => self.start_prompt("Find:", "search"),
            _ => {
                if let KeyCode::Char(c) = key.code {
                    if let Some(d) = c.to_digit(10) {
                        let idx = d as usize;
                        if idx <= self.queues.len() {
                            self.class_idx = idx;
                            self.cursor = 0; self.top = 0; self.anchor = None;
                            self.status = if idx == 0 { "Class: all".into() } else {
                                format!("Class: {}", self.queues[idx - 1].class)
                            };
                        }
                    }
                }
            }
        }
        Ok(false)
    }

    fn cycle_class(&mut self, step: usize) {
        let n = self.queues.len() + 1;
        self.class_idx = (self.class_idx + step) % n;
        self.cursor = 0;
        self.top = 0;
        self.anchor = None;
    }

    fn handle_mouse(&mut self, me: MouseEvent) -> Result<(), String> {
        if self.screen != Screen::Main { return Ok(()); }
        match me.kind {
            MouseEventKind::ScrollUp => self.move_cursor(-1),
            MouseEventKind::ScrollDown => self.move_cursor(1),
            MouseEventKind::Down(MouseButton::Left) => {
                let view = self.visible();
                let rel = me.row.saturating_sub(self.list_y) as usize;
                let idx = self.top + rel;
                if idx >= view.len() { return Ok(()); }
                if me.modifiers.contains(KeyModifiers::SHIFT) {
                    let anchor = self.anchor_row(&view).unwrap_or(self.cursor);
                    self.apply_range(anchor, idx, true);
                    self.anchor = None;
                } else if me.modifiers.contains(KeyModifiers::CONTROL) {
                    let anchor = self.anchor_row(&view).unwrap_or(self.cursor);
                    self.apply_range(anchor, idx, true);
                    self.anchor = Some(self.jobs[view[idx]].job_id.clone());
                }
                self.cursor = idx;
                if self.cursor < self.top { self.top = self.cursor; }
                if self.cursor >= self.top + self.list_rows {
                    self.top = self.cursor + 1 - self.list_rows;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn anchor_row(&self, view: &[usize]) -> Option<usize> {
        let a = self.anchor.as_deref()?;
        view.iter().position(|&i| self.jobs[i].job_id == a)
    }

    fn apply_range(&mut self, a: usize, b: usize, set: bool) {
        let view = self.visible();
        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
        let mut n = 0;
        for &vi in view.iter().skip(lo).take(hi - lo + 1) {
            let id = self.jobs[vi].job_id.clone();
            if set { self.tags.insert(id); } else { self.tags.remove(&id); }
            n += 1;
        }
        self.status = format!("Range {}: {} job(s), {} tagged total",
            if set { "tagged" } else { "cleared" }, n, self.tags.len());
    }

    fn compute_detail_probes(&mut self) {
        let mut probes = Vec::new();
        if let Some(id) = &self.detail_job {
            if let Ok(Some(j)) = self.db.get_job(id) {
                for s in &j.steps {
                    for p in &s.ports {
                        let host = if p.bind.is_empty() { "127.0.0.1".to_string() } else { p.bind.clone() };
                        match inspect::http_probe(&host, p.host, "/") {
                            Ok(r) => probes.push(format!("service probe {}:{} -> {}", host, p.host, r)),
                            Err(e) => probes.push(format!("service probe {}:{} -> no response ({})", host, p.host, e)),
                        }
                    }
                }
            }
        }
        self.detail_probes = probes;
    }

    fn apply_control(&mut self, n: usize) {
        match n {
            1 => {
                let id = self.selected_ids().first().cloned().unwrap_or_default();
                self.start_prompt_with("Explain job id:", "ctl_explain", &id);
            }
            2 => {
                let path = self.defs.get(self.def_cursor)
                    .map(|d| d.path.clone()).unwrap_or_default();
                self.start_prompt_with("Dry-run YAML path:", "ctl_dryrun", &path);
            }
            3 => {
                if self.args.readonly { self.ctl_output = vec!["readonly: backup disabled".into()]; }
                else { self.start_prompt_with("Backup path (empty = default):", "ctl_backup", ""); }
            }
            4 => {
                if self.args.readonly { self.ctl_output = vec!["readonly: restore disabled".into()]; }
                else { self.start_prompt_with("Restore backup path:", "ctl_restore", ""); }
            }
            5 => {
                let id = self.selected_ids().first().cloned().unwrap_or_default();
                self.start_prompt_with("History job id:", "ctl_history_job", &id);
            }
            6 => {
                let id = self.def_id_at().unwrap_or_default();
                self.start_prompt_with("History definition id:", "ctl_history_def", &id);
            }
            7 => self.run_control(7, String::new()),
            _ => {}
        }
    }

    fn control_ctx(&self) -> control::Ctx<'_> {
        control::Ctx {
            db: &self.db,
            catalog_dir: &self.args.catalog_dir,
            root: allowed_root_opt(&self.args),
            policy: &self.policy,
        }
    }

    /// Run one control operation. The same functions serve the CLI path, so
    /// what the panel prints is identical to `jobqtop <subcommand>`.
    fn run_control(&mut self, n: usize, value: String) {
        let v = value.trim().to_string();
        let result = match n {
            1 => control::explain(&self.db, &v),
            2 => {
                let c = self.control_ctx();
                control::dry_run(&c, &v)
            }
            3 => control::backup(&self.db, if v.is_empty() { None } else { Some(&v) })
                .map(|s| vec![s]),
            4 => control::restore(&self.args.db, &self.args.socket, &v).map(|s| vec![s]),
            5 => control::history(&self.db, &v, false),
            6 => control::history(&self.db, &v, true),
            7 => control::queues(&self.db),
            _ => Ok(vec![]),
        };
        match result {
            Ok(lines) => {
                self.ctl_output = lines;
                self.status = format!("control {} done", n);
                if n == 4 {
                    // The live DB was replaced; drop every cached view.
                    self.last_refresh = Instant::now() - Duration::from_secs(3601);
                    let _ = self.refresh();
                }
            }
            Err(e) => {
                self.ctl_output = e.lines().map(|l| l.to_string()).collect();
                self.status = e.lines().next().unwrap_or("error").to_string();
            }
        }
    }

    fn start_prompt(&mut self, label: &str, action: &str) {
        self.start_prompt_with(label, action, "");
    }

    fn start_prompt_with(&mut self, label: &str, action: &str, initial: &str) {
        self.prompt = Some((label.to_string(), initial.to_string()));
        self.prompt_action = action.to_string();
    }

    fn commit_prompt(&mut self, label: &str, value: String) -> Result<(), String> {
        let _ = label;
        match self.prompt_action.as_str() {
            "search" => { self.search = value; self.cursor = 0; }
            "filter" => { self.filter = value; self.cursor = 0; }
            "adddef" => {
                if self.args.readonly {
                    self.status = "readonly: add disabled".into();
                } else if let Err(e) = validate_id(&value) {
                    self.status = format!("invalid definition id: {}", e);
                } else if Path::new(&format!("{}/{}.yaml",
                        home_expand(&self.args.catalog_dir).trim_end_matches('/'), value)).exists()
                    || Path::new(&format!("{}/{}.yml",
                        home_expand(&self.args.catalog_dir).trim_end_matches('/'), value)).exists() {
                    self.status = format!("Definition {} already exists", value);
                } else {
                    let path = format!("{}/{}.yaml",
                        home_expand(&self.args.catalog_dir).trim_end_matches('/'), value);
                    let stub = format!("apiVersion: jobque/v1\nkind: Job\nmetadata:\n  name: {}\nspec:\n  class: batch\n  steps:\n    - name: main\n      image: alpine:3.20\n      command: [\"/bin/echo\", \"hello\"]\n", value);
                    if let Err(e) = catalog::save_definition(&self.db, &self.args.catalog_dir, &value, &stub,
                            allowed_root_opt(&self.args)) {
                        self.status = format!("error: {}", e);
                    } else {
                        self.edit_file(&path);
                        let _ = self.refresh();
                        self.validate_and_rescan(&path);
                    }
                }
            }
            "schedule" => {
                if let Some(d) = self.defs.get(self.def_cursor) { let id = d.def_id.clone(); self.def_schedule(&id, &value); }
            }
            "addclass" => self.setup_add_class(value),
            "classmax" => self.setup_set_field("max_concurrent", value),
            "classweight" => self.setup_set_field("weight", value),
            "ctl_explain" => self.run_control(1, value),
            "ctl_dryrun" => self.run_control(2, value),
            "ctl_backup" => self.run_control(3, value),
            "ctl_restore" => {
                let v = value.trim().to_string();
                if v.is_empty() {
                    self.status = "restore needs a backup path".into();
                } else {
                    self.status = format!("Restore {}? y/N (jobqd must be stopped)", v);
                    self.pending_ctl_restore = Some(v);
                }
            }
            "ctl_history_job" => self.run_control(5, value),
            "ctl_history_def" => self.run_control(6, value),
            _ => {}
        }
        self.prompt_action.clear();
        Ok(())
    }

    fn move_cursor(&mut self, d: i32) {
        let n = self.visible().len();
        if n == 0 { return; }
        self.cursor = (self.cursor as i32 + d).clamp(0, n as i32 - 1) as usize;
    }

    fn find_next(&mut self, prev: bool) {
        let v = self.visible();
        if v.is_empty() { return; }
        let n = v.len();
        for k in 1..=n {
            let i = if prev { (self.cursor + n - k) % n } else { (self.cursor + k) % n };
            if job_matches(&self.jobs[v[i]], &self.search) { self.cursor = i; return; }
        }
    }

    fn toggle_tag(&mut self, id: &str) {
        if !self.tags.remove(id) { self.tags.insert(id.to_string()); }
    }

    fn change_priority(&mut self, delta: i64) -> Result<(), String> {
        if self.args.readonly { self.status = "readonly: priority disabled".into(); return Ok(()); }
        let path = home_expand(&self.args.socket);
        for id in self.selected_ids() {
            match uds::send(&path, &format!("PRIO {} {}", id, delta)) {
                Ok(r) => self.status = r,
                Err(e) => self.status = format!("UDS: {}", e),
            }
        }
        Ok(())
    }

    fn apply_menu(&mut self, n: usize) -> Result<(), String> {
        let ids = self.selected_ids();
        if ids.is_empty() { self.screen = Screen::Main; return Ok(()); }
        if self.args.readonly { self.status = "readonly: action disabled".into(); self.screen = Screen::Main; return Ok(()); }
        if n == 4 || n == 7 {
            let label = if n == 4 { "delete" } else { "terminate" };
            let len = ids.len();
            self.pending_confirm = Some((n, ids));
            self.status = format!("Confirm {} of {} job(s)? y/N", label, len);
            self.screen = Screen::Main;
            return Ok(());
        }
        self.perform_menu(n, ids)
    }

    fn perform_menu(&mut self, n: usize, ids: Vec<String>) -> Result<(), String> {
        if self.args.readonly { self.status = "readonly: action disabled".into(); self.screen = Screen::Main; return Ok(()); }
        let path = home_expand(&self.args.socket);
        let db_op = matches!(n, 1 | 2 | 3 | 4 | 8);
        for id in &ids {
            let result = match n {
                1 => submit::hold_job(&self.db, id, "user", true).map(|_| "held".to_string()),
                2 => submit::hold_job(&self.db, id, "user", false).map(|_| "released".to_string()),
                3 => submit::rerun_job(&self.db, id, "user").map(|_| "rerun".to_string()),
                4 => match deps::delete_block(&self.db, id) {
                    Ok(Some(msg)) => Err(msg),
                    Ok(None) => self.db.delete_job(id).map(|_| "deleted".to_string()),
                    Err(e) => Err(e),
                },
                5 => uds::send(&path, &format!("PAUSE {}", id)),
                6 => uds::send(&path, &format!("RESUME {}", id)),
                7 => uds::send(&path, &format!("KILL {}", id)),
                8 => {
                    let aid = self.db.get_job(id)?.and_then(|j| j.array_id).unwrap_or_default();
                    submit::rerun_failed_indices(&self.db, &aid, "user").map(|n| format!("{} indices rerun", n))
                }
                _ => Ok("cancelled".to_string()),
            };
            self.status = match result { Ok(r) => r, Err(e) => e };
        }
        // M10: wake the daemon immediately after any DB mutation.
        if db_op { let _ = uds::send(&path, "WAKE"); }
        self.screen = Screen::Main;
        self.tags.clear();
        self.last_refresh = Instant::now() - Duration::from_secs(3601);
        let _ = self.refresh();
        Ok(())
    }

    fn quick_submit(&mut self) {
        if self.args.readonly { self.status = "readonly: submit disabled".into(); return; }
        let path = match &self.args.file { Some(p) => p.clone(), None => { self.screen = Screen::Defs; return; } };
        let text = match catalog::read_bounded(&home_expand(&path), catalog::MAX_DEF_BYTES) {
            Ok(t) => t,
            Err(e) => { self.status = format!("{}: {}", path, e); return; }
        };
        let def_id = Path::new(&path).file_stem().and_then(|s| s.to_str())
            .unwrap_or("quick").to_string();
        if let Err(e) = validate_id(&def_id) {
            self.status = format!("invalid definition id: {}", e);
            return;
        }
        let spec = match yaml::parse_with_extends(&text, &def_id, &self.args.catalog_dir,
            Some(&self.db), allowed_root_opt(&self.args)) {
            Ok(s) => s,
            Err(e) => { self.status = format!("INVALID: {}", e); return; }
        };
        if let Err(e) = self.policy.validate_spec(&spec, &self.extra_images()) {
            self.status = format!("INVALID: {}", e);
            return;
        }
        let actor = submit::whoami();
        let opts = SubmitOpts { definition_id: Some(&def_id), trigger: Trigger::Manual,
            schedule_run: None, actor: &actor, sched_overlap_hold: false, allow_dead_deps: false };
        match submit::submit_spec(&self.db, &spec, &opts) {
            Ok(ids) => {
                self.status = format!("submitted {}", ids.join(", "));
                self.last_refresh = Instant::now() - Duration::from_secs(3601);
                let _ = self.refresh();
            }
            Err(e) => self.status = e,
        }
    }

    fn def_edit(&mut self) {
        if self.args.readonly { self.status = "readonly: edit disabled".into(); return; }
        let path = match self.defs.get(self.def_cursor) {
            Some(d) => d.path.clone(), None => { self.status = "No definition selected".into(); return; }
        };
        self.edit_file(&path);
        self.validate_and_rescan(&path);
    }

    fn edit_file(&self, path: &str) {
        let editor = std::env::var("EDITOR").unwrap_or_else(|_| "vi".into());
        let _ = terminal::disable_raw_mode();
        let _ = execute!(stdout(), LeaveAlternateScreen, Show);
        let _ = std::process::Command::new(&editor).arg(path).status();
        let _ = terminal::enable_raw_mode();
        let _ = execute!(stdout(), EnterAlternateScreen, Hide);
    }

    /// Validate the file the user just edited, then reconcile the catalog.
    /// Kept as one path for both `a` (add) and `e` (edit), like C's
    /// validate_and_rescan(), so a bad YAML never leaves a silent ERR row.
    fn validate_and_rescan(&mut self, path: &str) {
        let id = Path::new(path).file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string();
        let text = match catalog::read_bounded(path, catalog::MAX_DEF_BYTES) {
            Ok(t) => t,
            Err(e) => { self.status = format!("YAML error: {}", e); return; }
        };
        if !self.args.readonly {
            if let Err(e) = catalog::rescan(&self.db, &self.args.catalog_dir, allowed_root_opt(&self.args)) {
                self.status = format!("Rescan error: {}", e);
                return;
            }
        }
        self.status = match self.parse_def(&id, &text) {
            Ok(_) => format!("Definition valid ({})", id),
            Err(e) => format!("Validation error: {}", e),
        };
        let _ = self.refresh();
    }

    fn rescan_defs(&mut self) {
        if self.args.readonly { self.status = "readonly: rescan disabled".into(); return; }
        match catalog::rescan(&self.db, &self.args.catalog_dir, allowed_root_opt(&self.args)) {
            Ok(()) => self.status = "Catalog rescanned".into(),
            Err(e) => self.status = format!("Rescan error: {}", e),
        }
        let _ = self.refresh();
    }

    fn def_delete(&mut self) {
        if self.args.readonly { self.status = "readonly: delete disabled".into(); return; }
        match self.def_id_at() {
            Some(id) => {
                self.status = format!("Delete {} (generated jobs are kept)? y/N", id);
                self.pending_def_delete = Some(id);
            }
            None => self.status = "No definition selected".into(),
        }
    }

    fn do_def_delete(&mut self, id: &str) {
        match catalog::delete_definition(&self.db, &self.args.catalog_dir, id) {
            Ok(()) => self.status = format!("Definition {} deleted", id),
            Err(e) => self.status = format!("Delete error: {}", e),
        }
        let _ = catalog::rescan(&self.db, &self.args.catalog_dir, None);
        let _ = self.refresh();
    }

    /// User-added allowlist entries stored in the DB by `jobqtop image add`.
    /// Empty under `--no-user-images` or when the read fails (the daemon
    /// still re-checks at execution time).
    fn extra_images(&self) -> Vec<String> {
        if self.args.no_user_images {
            return Vec::new();
        }
        self.db.list_allowed_images().unwrap_or_default()
    }

    fn def_submit(&mut self) {
        if self.args.readonly { self.status = "readonly: submit disabled".into(); return; }
        let d = match self.defs.get(self.def_cursor) {
            Some(d) => d.clone(), None => { self.status = "No definition selected".into(); return; }
        };
        // C reads the YAML file at submit time; the DB `source` is only a
        // cache that may be stale after an external edit.
        let text = match self.def_text(&d) { Ok(t) => t, Err(e) => { self.status = e; return; } };
        let spec = match self.parse_def(&d.def_id, &text) {
            Ok(s) => s, Err(e) => { self.status = format!("Submit error: {}", e); return; }
        };
        if let Err(e) = self.policy.validate_spec(&spec, &self.extra_images()) {
            self.status = format!("Submit error: {}", e);
            return;
        }
        let actor = submit::whoami();
        let opts = SubmitOpts { definition_id: Some(&d.def_id), trigger: Trigger::Manual,
            schedule_run: None, actor: &actor, sched_overlap_hold: false, allow_dead_deps: false };
        match submit::submit_spec(&self.db, &spec, &opts) {
            Ok(ids) => {
                self.status = format!("Submitted job {}", ids.join(", "));
                self.last_refresh = Instant::now() - Duration::from_secs(3601);
                let _ = self.refresh();
                // A successful manual submit returns to the job list so the new
                // job is visible; failures stay on the definition screen so the
                // error and the selection are not lost.
                self.screen = Screen::Main;
            }
            Err(e) => self.status = format!("Submit error: {}", e),
        }
    }

    fn def_validate(&mut self) {
        let d = match self.defs.get(self.def_cursor) {
            Some(d) => d.clone(), None => { self.status = "No definition selected".into(); return; }
        };
        let text = match self.def_text(&d) { Ok(t) => t, Err(e) => { self.status = e; return; } };
        self.status = match self.parse_def(&d.def_id, &text) {
            Ok(_) => format!("{}: VALID", d.def_id),
            Err(e) => format!("{}: INVALID - {}", d.def_id, e),
        };
    }

    fn def_toggle(&mut self, id: &str) {
        if self.args.readonly { self.status = "readonly: pause disabled".into(); return; }
        let was_paused = self.db.get_schedule(id).ok().flatten()
            .map(|s| !s.enabled || s.status == "paused").unwrap_or(false);
        match catalog::toggle_schedule(&self.db, id) {
            Ok(()) => self.status = format!("Schedule {} {}", id, if was_paused { "resumed" } else { "paused" }),
            Err(e) => self.status = format!("Pause error: {}", e),
        }
        let _ = self.refresh();
    }

    fn def_schedule(&mut self, id: &str, value: &str) {
        if self.args.readonly { self.status = "readonly: schedule disabled".into(); return; }
        let parts: Vec<&str> = value.split_whitespace().collect();
        if parts.is_empty() { self.status = "Invalid schedule".into(); return; }
        let freq = match Freq::from_str(parts[0]) {
            Some(f) => f, None => { self.status = "freq must be daily|weekly|monthly".into(); return; }
        };
        let (days, tod, tz) = match freq {
            Freq::Daily => ("", parts.get(1).copied(), parts.get(2).copied()),
            _ => (parts.get(1).copied().unwrap_or(""), parts.get(2).copied(), parts.get(3).copied()),
        };
        let tod = match tod { Some(t) => t, None => { self.status = "Invalid schedule: HH:MM required".into(); return; } };
        if jobque_core::util::parse_hhmm(tod).is_none() {
            self.status = "Invalid time (use HH:MM)".into(); return;
        }
        let tz = tz.filter(|s| !s.is_empty()).map(|s| s.to_string())
            .unwrap_or_else(|| jobque_core::util::tz_name_or_local(""));
        if !jobque_core::util::tz_valid(&tz) {
            self.status = format!("Unknown timezone: {}", tz); return;
        }
        let mut extra = String::new();
        for token in days.split(|c| c == ',' || c == '|' || c == ' ').filter(|s| !s.is_empty()) {
            match freq {
                Freq::Weekly => {
                    if jobque_core::util::weekday_name(token).is_none() {
                        self.status = format!("Invalid weekday: {}", token); return;
                    }
                    if !extra.is_empty() { extra.push(','); }
                    extra.push_str(&token.to_ascii_lowercase());
                }
                Freq::Monthly => {
                    let n: i64 = match token.parse() { Ok(n) => n, Err(_) => { self.status = format!("Invalid month day: {}", token); return; } };
                    if !(1..=31).contains(&n) { self.status = format!("Invalid month day: {}", token); return; }
                    if !extra.is_empty() { extra.push(','); }
                    extra.push_str(token);
                }
                Freq::Daily => {}
            }
        }
        let d = match self.defs.get(self.def_cursor) {
            Some(d) => d.clone(), None => { self.status = "No definition selected".into(); return; }
        };
        let text = match self.def_text(&d) { Ok(t) => t, Err(e) => { self.status = e; return; } };
        let mut out = strip_schedule_block(&text);
        let insert_at = match out.find("spec:") {
            Some(p) => out[p..].find('\n').map(|n| p + n + 1).unwrap_or(out.len()),
            None => out.len(),
        };
        let mut block = format!("  schedule:\n    enabled: true\n    timezone: \"{}\"\n    freq: {}\n    time: \"{}\"\n",
            tz, freq.as_str(), tod);
        if !extra.is_empty() && freq == Freq::Weekly { block.push_str(&format!("    byweekday: [{}]\n", extra)); }
        if !extra.is_empty() && freq == Freq::Monthly { block.push_str(&format!("    bymonthday: [{}]\n", extra)); }
        out.insert_str(insert_at, &block);
        match catalog::save_definition(&self.db, &self.args.catalog_dir, id, &out,
                allowed_root_opt(&self.args)) {
            Ok(()) => {
                self.status = format!("Schedule set for {} ({} {} {})", id, freq.as_str(), tod, tz);
                let _ = self.refresh();
            }
            Err(e) => self.status = format!("Write error: {}", e),
        }
    }

    fn setup_add_class(&mut self, name: String) {
        if self.args.readonly { self.status = "readonly: class changes disabled".into(); return; }
        let name = name.trim().to_string();
        if name.is_empty() { self.status = "class name required".into(); return; }
        if self.queues.len() >= MAX_TUI_CLASSES {
            self.status = format!("class limit reached ({})", MAX_TUI_CLASSES).into();
            return;
        }
        if let Err(e) = validate_id(&name) { self.status = format!("invalid class name: {}", e); return; }
        let q = Queue { class: name.clone(), max_concurrent: 1, weight: 1, description: None };
        match self.db.set_queue(&q) {
            Ok(()) => { self.setup_reload(); self.status = format!("class {} added", name); }
            Err(e) => self.status = e,
        }
    }
    fn setup_set_field(&mut self, field: &str, value: String) {
        if self.args.readonly { self.status = "readonly: class changes disabled".into(); return; }
        let mut q = match self.queues.get(self.setup_cursor) { Some(q) => q.clone(), None => { self.status = "no class selected".into(); return; } };
        let v: i64 = match value.trim().parse() {
            Ok(v) if (0..=100000).contains(&v) => v,
            _ => { self.status = "value must be in 0..100000".into(); return; }
        };
        if field == "weight" { q.weight = v; } else { q.max_concurrent = v; }
        match self.db.set_queue(&q) {
            Ok(()) => { self.setup_reload(); self.status = format!("class {} updated: {}={}", q.class, field, v); }
            Err(e) => self.status = e,
        }
    }
    fn setup_delete_class(&mut self) {
        if self.args.readonly { self.status = "readonly: class changes disabled".into(); return; }
        let cls = match self.queues.get(self.setup_cursor) { Some(q) => q.class.clone(), None => { self.status = "no class selected".into(); return; } };
        match self.db.delete_queue(&cls) {
            Ok(()) => { self.status = format!("class {} deleted", cls); self.setup_reload(); }
            Err(e) => self.status = e,
        }
    }
    fn setup_reload(&mut self) {
        match self.db.list_queues() {
            Ok(qs) => {
                self.queues = qs;
                if self.setup_cursor >= self.queues.len() {
                    self.setup_cursor = self.queues.len().saturating_sub(1);
                }
            }
            Err(e) => self.status = e,
        }
    }
}

/// Remove an existing two-space-indented `schedule:` block so `s` replaces
/// it instead of appending a second one (spec 4.7.3, parity with C).
fn strip_schedule_block(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut skipping = false;
    let mut done = false;
    for line in text.split_inclusive('\n') {
        if !done && !skipping && line.starts_with("  schedule:") {
            skipping = true;
            continue;
        }
        if skipping {
            let indent = line.bytes().take_while(|&b| b == b' ').count();
            if line.trim().is_empty() || indent > 2 { continue; }
            skipping = false;
            done = true;
        }
        out.push_str(line);
    }
    out
}

fn allowed_root_opt(args: &TopArgs) -> Option<&str> {
    args.allowed_root.first().map(|s| s.as_str()).filter(|s| !s.is_empty())
}

fn allowed_root(args: &TopArgs) -> &str {
    args.allowed_root.first().map(|s| s.as_str()).unwrap_or("")
}

/// Filter grammar: space and `|` separate AND terms; `,` gives OR alternatives
/// within a term (`state=Q,R owner=alice class=batch`, or free text).
fn job_matches(j: &Job, f: &str) -> bool {
    if f.is_empty() { return true; }
    f.split(|c: char| c == ' ' || c == '|').filter(|t| !t.is_empty()).all(|term| {
        if let Some(v) = term.strip_prefix("state=") {
            v.split(',').any(|x| j.state.code().eq_ignore_ascii_case(x.trim()))
        } else if let Some(v) = term.strip_prefix("owner=") {
            v.split(',').any(|x| !x.trim().is_empty() && j.owner.to_lowercase().contains(&x.trim().to_lowercase()))
        } else if let Some(v) = term.strip_prefix("class=") {
            v.split(',').any(|x| !x.trim().is_empty() && j.class.to_lowercase().contains(&x.trim().to_lowercase()))
        } else {
            term.split(',').map(|x| x.trim()).filter(|x| !x.is_empty()).any(|x| {
                j.job_id.contains(x) || j.job_name.contains(x) || j.class.contains(x)
                    || j.owner.contains(x) || j.state.code().eq_ignore_ascii_case(x)
            })
        }
    })
}

fn total_memory_bytes() -> i64 {
    if let Ok(s) = std::fs::read_to_string("/proc/meminfo") {
        for l in s.lines() {
            if let Some(rest) = l.strip_prefix("MemTotal:") {
                if let Some(kb) = rest.split_whitespace().next().and_then(|v| v.parse::<i64>().ok()) {
                    return kb.saturating_mul(1024).max(1);
                }
            }
        }
    }
    16 * 1024 * 1024 * 1024
}

fn state_style(s: JobState, mono: bool) -> (Color, bool) {
    if mono {
        match s { JobState::H | JobState::R | JobState::S | JobState::E | JobState::T => (Color::White, true),
            JobState::C | JobState::A => (Color::DarkGrey, false), _ => (Color::White, false) }
    } else {
        match s {
            JobState::Q => (Color::Cyan, false), JobState::W => (Color::Blue, false),
            JobState::H => (Color::Magenta, false), JobState::R => (Color::Green, true),
            JobState::S => (Color::Yellow, true), JobState::E => (Color::Red, true),
            JobState::T => (Color::DarkYellow, true), JobState::C => (Color::DarkGrey, false),
            JobState::A => (Color::DarkGrey, false),
        }
    }
}

#[cfg(test)]
mod chrome_tests {
    use super::*;

    fn q(class: &str, max: i64) -> Queue {
        Queue { class: class.into(), max_concurrent: max, weight: 1, description: None }
    }

    #[test]
    fn class_gauges_share_one_line() {
        let qs = vec![q("batch", 4), q("urgent", 2)];
        let line = class_gauge_line(&qs, &[], 120);
        assert!(!line.contains('\n'), "{}", line);
        assert!(line.contains("batch [..........] 0/4"), "{}", line);
        assert!(line.contains("urgent [..........] 0/2"), "{}", line);
        assert!(line.find("batch").unwrap() < line.find("urgent").unwrap(), "{}", line);
    }

    #[test]
    fn class_gauge_line_truncates_to_terminal_width() {
        let qs = vec![q("batch", 4), q("urgent", 2), q("low", 2)];
        assert_eq!(class_gauge_line(&qs, &[], 20).chars().count(), 20);
    }

    #[test]
    fn fit_cols_counts_display_columns() {
        assert_eq!(fit_cols("abcdef", 3), "abc");
        assert_eq!(fit_cols("日本語", 5), "日本");
        assert_eq!(fit_cols("日本語", 6), "日本語");
        assert_eq!(fit_cols("a日b", 3), "a日");
        assert_eq!(fit_cols("e\u{301}x", 1), "e\u{301}");
        assert_eq!(fit_cols("a\tb", 3), "a b");
        assert_eq!(fit_cols("abc", 0), "");
    }

    #[test]
    fn class_gauge_line_truncates_by_display_columns() {
        let qs = vec![q("日本語", 4), q("あいう", 4), q("batch", 4)];
        let line = class_gauge_line(&qs, &[], 20);
        assert!(disp_width(&line) <= 20, "{:?} width={}", line, disp_width(&line));
        assert!(line.starts_with("日本語 ["), "{:?}", line);
    }
}

fn bar(frac: f32, width: usize, _w: u16) -> String {
    let n = (frac.clamp(0.0, 1.0) * width as f32) as usize;
    format!("{}{}", "|".repeat(n), ".".repeat(width - n))
}

/// One horizontal row of class gauges: `<name> [bar] running/max` segments,
/// separated by two spaces and truncated to the terminal width.
fn class_gauge_line(queues: &[Queue], jobs: &[Job], width: u16) -> String {
    let mut line = String::new();
    for q in queues.iter().take(8) {
        let n = jobs.iter().filter(|j| j.class == q.class && j.state.is_running()).count();
        if !line.is_empty() { line.push_str("  "); }
        line.push_str(&format!("{} [{}] {}/{}", q.class,
            bar(n as f32 / q.max_concurrent.max(1) as f32, 10, width), n, q.max_concurrent));
    }
    fit_cols(&line, width as usize)
}

/// Display width of one character in terminal cells: combining marks are
/// zero, East Asian wide and emoji are two, everything else is one.
fn char_cols(c: char) -> usize {
    let u = c as u32;
    match u {
        0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF
        | 0xFE20..=0xFE2F => 0,
        0x1100..=0x115F | 0x2E80..=0x303E | 0x3041..=0x33FF | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF | 0xA000..=0xA4CF | 0xA960..=0xA97F | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF | 0xFE10..=0xFE19 | 0xFE30..=0xFE6F | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6 | 0x1F000..=0x1F02F | 0x1F0A0..=0x1F0FF
        | 0x1F100..=0x1F1AD | 0x1F200..=0x1F2FF | 0x1F300..=0x1F64F
        | 0x1F900..=0x1F9FF | 0x20000..=0x3FFFD => 2,
        _ => 1,
    }
}

/// Truncate `s` to at most `max` terminal cells. Control characters are
/// rendered as spaces so a status message cannot break the layout.
fn fit_cols(s: &str, max: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let (c, w) = if c.is_control() { (' ', 1) } else { (c, char_cols(c)) };
        if used + w > max { break; }
        used += w;
        out.push(c);
    }
    out
}

#[cfg(test)]
fn disp_width(s: &str) -> usize {
    s.chars().map(char_cols).sum()
}
