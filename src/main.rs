//! 依赖体检: which globally installed packages have a newer version.
//!
//! Three package managers are checked with `shell.exec`: Homebrew, npm and
//! pip. The commands are read-only (`outdated` / `list --outdated`), and the
//! host asks once for the capability ("always allow" makes it permanent).
//!
//! # Why the window does not scan on open
//!
//! `open_window` has a three second budget, and the first `shell.exec` waits
//! for a human at the permission prompt; a network-bound `npm outdated` can
//! take longer than that on its own. So opening shows the last result (or an
//! invitation) and the scan runs from the 检查 action, which has the host's
//! 40 second patient budget.
//!
//! # Upgrades are copied, not run
//!
//! The window hands over the exact command (`brew upgrade foo`,
//! `npm install -g foo@latest`, `pip3 install -U foo`) to paste into a
//! terminal. A plugin that silently upgraded packages whenever a prompt had
//! been answered once would be a plugin nobody can trust.
//!
//! # Uninstalls run, after a second click
//!
//! Deleting a package is the one thing that cannot be copied: `pip3
//! uninstall foo` and `npm uninstall -g foo` prompt, so the paste would stall.
//! It is a per-row action with its own confirmation: the first click only
//! shows the exact command on the status line, and the second click (on the
//! row, or on the status line) runs it. The host's standing "always allow" for
//! `shell.exec` - granted for the read-only scan - does not count as an answer
//! to that question, which is why the confirmation lives here.
//!
//! # Caches are the second mode
//!
//! The same three managers leave old versions and downloads behind, so the
//! window has a second mode rather than a second plugin: one chip switches
//! between "what can be upgraded" and "what can be cleaned". Measuring is
//! read-only (`brew --cache` + `du -sk`, `npm config get cache` + `du -sk`,
//! `pip3 cache dir` + `du -sk`); cleaning runs only after the same second
//! click an uninstall uses, and the commands only remove caches, never
//! installed packages.
//!
//! Two things make the numbers honest. `brew cleanup` on its own keeps the
//! current version of every installed formula (by design: reinstalling should
//! not re-download), so it frees almost nothing on a cache full of bottles;
//! `--prune=all` is the flag that empties the download cache. And npm's clean
//! only removes `_cacache`, not the whole `~/.npm`, so that is what is
//! measured. After a successful clean the size is measured again straight
//! away, and the row shows the drop (`820 MB → 12 MB`) instead of leaving the
//! old number next to "刚刚清理".

use std::io::{Read, Write};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const PLUGIN_ID: &str = "dev.flint.deps";

#[derive(Debug, Deserialize)]
struct Request {
    id: u64,
    method: String,
    #[serde(default)]
    params: Value,
}

fn main() -> std::io::Result<()> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();
    let mut app = App::default();

    while let Some(request) = read_frame(&mut reader)? {
        let response = match request.method.as_str() {
            "query" => {
                let text = request
                    .params
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                json!({ "id": request.id, "result": { "items": app.query(text) } })
            }
            "open_window" => json!({
                "id": request.id,
                "result": app.open_window(&mut reader, &mut writer)
            }),
            "window_event" => json!({
                "id": request.id,
                "result": app.window_event(&request.params, &mut reader, &mut writer)
            }),
            "close_window" => {
                app.window = None;
                json!({ "id": request.id, "result": {} })
            }
            "detail" => json!({ "id": request.id, "result": {} }),
            other => json!({ "id": request.id, "error": format!("unknown method {other}") }),
        };
        write_frame(&mut writer, &response)?;
    }
    Ok(())
}

fn read_frame(reader: &mut impl Read) -> std::io::Result<Option<Request>> {
    let Some(value) = read_raw(reader)? else {
        return Ok(None);
    };
    let request: Request = serde_json::from_value(value)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    Ok(Some(request))
}

fn read_raw(reader: &mut impl Read) -> std::io::Result<Option<Value>> {
    let mut header = [0u8; 4];
    if reader.read_exact(&mut header).is_err() {
        return Ok(None);
    }
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 || len > 16 * 1024 * 1024 {
        return Ok(None);
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    let value: Value = serde_json::from_slice(&payload)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    Ok(Some(value))
}

fn write_frame(writer: &mut impl Write, value: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(value)?;
    writer.write_all(&(body.len() as u32).to_be_bytes())?;
    writer.write_all(&body)?;
    writer.flush()?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Data
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Manager {
    Brew,
    Npm,
    Pip,
}

impl Manager {
    fn label(self) -> &'static str {
        match self {
            Manager::Brew => "brew",
            Manager::Npm => "npm",
            Manager::Pip => "pip",
        }
    }

    /// The package managers live in different places depending on how they
    /// were installed. The host's `which` uses the launcher's PATH, which for
    /// a Finder-launched app is short and has no `/opt/homebrew/bin`; trying
    /// absolute paths first is what makes the plugin work outside a terminal.
    fn programs(self) -> &'static [&'static str] {
        match self {
            Manager::Brew => &["/opt/homebrew/bin/brew", "/usr/local/bin/brew", "brew"],
            Manager::Npm => &["/opt/homebrew/bin/npm", "/usr/local/bin/npm", "npm"],
            Manager::Pip => &[
                "/opt/homebrew/bin/pip3",
                "/usr/local/bin/pip3",
                "/usr/bin/pip3",
                "pip3",
            ],
        }
    }

    fn args(self) -> &'static [&'static str] {
        match self {
            Manager::Brew => &["outdated", "--json=v2"],
            Manager::Npm => &["outdated", "-g", "--json"],
            // `--disable-pip-version-check` keeps the "new pip is available"
            // notice off stdout; it is not JSON and would break the parse.
            Manager::Pip => &[
                "list",
                "--outdated",
                "--format=json",
                "--disable-pip-version-check",
            ],
        }
    }

    fn parse(self, text: &str) -> Result<Vec<Pkg>, String> {
        match self {
            Manager::Brew => parse_brew(text),
            Manager::Npm => parse_npm(text),
            Manager::Pip => parse_pip(text),
        }
    }

    fn upgrade(self, name: &str, cask: bool) -> String {
        match self {
            Manager::Brew if cask => format!("brew upgrade --cask {name}"),
            Manager::Brew => format!("brew upgrade {name}"),
            Manager::Npm => format!("npm install -g {name}@latest"),
            Manager::Pip => format!("pip3 install -U {name}"),
        }
    }

    /// The command that removes a package: the program and its argv.
    ///
    /// `-y` keeps pip from asking; the host runs every command with stdin
    /// closed, so an interactive prompt would sit until the 30 second timeout.
    /// brew and npm remove a single package and leave dependents in place
    /// (brew refuses outright when something depends on the formula).
    fn uninstall(self, name: &str, cask: bool) -> Vec<String> {
        let args: Vec<&str> = match self {
            Manager::Brew if cask => vec!["uninstall", "--cask", name],
            Manager::Brew => vec!["uninstall", name],
            Manager::Npm => vec!["uninstall", "-g", name],
            Manager::Pip => vec!["uninstall", "-y", name],
        };
        args.into_iter().map(str::to_string).collect()
    }

    /// The name a person would type for this manager.
    fn program_name(self) -> &'static str {
        match self {
            Manager::Brew => "brew",
            Manager::Npm => "npm",
            Manager::Pip => "pip3",
        }
    }

    /// The read-only command that prints where this manager keeps its cache.
    fn cache_dir_args(self) -> &'static [&'static str] {
        match self {
            Manager::Brew => &["--cache"],
            Manager::Npm => &["config", "get", "cache"],
            Manager::Pip => &["cache", "dir"],
        }
    }

    /// The argv that empties this manager's cache.
    ///
    /// None of these touch installed packages: `brew cleanup --prune=all`
    /// removes every downloaded bottle and old version (plain `cleanup` keeps
    /// the current version of each installed formula, which on a full cache
    /// frees almost nothing), `npm cache clean` the tarball cache, `pip3 cache
    /// purge` the wheel cache. npm 7+ refuses `cache clean` without `--force`,
    /// which is why it is there.
    fn clean_args(self) -> Vec<String> {
        let args: Vec<&str> = match self {
            Manager::Brew => vec!["cleanup", "--prune=all"],
            Manager::Npm => vec!["cache", "clean", "--force"],
            Manager::Pip => vec!["cache", "purge"],
        };
        args.into_iter().map(str::to_string).collect()
    }

    /// What a clean deletes, for the confirmation line. The wording says
    /// what is kept (installed packages) and, for brew, what is lost (the
    /// downloaded bottles come back on the next install or upgrade).
    fn clean_note(self) -> &'static str {
        match self {
            Manager::Brew => {
                "清掉已下载的安装包缓存与旧版本，已安装的包不动；下次安装或升级会重新下载"
            }
            Manager::Npm => "只删 npm 的下载缓存，已安装的包不动",
            Manager::Pip => "只删 pip 的 wheel 缓存，已安装的包不动",
        }
    }

    fn clean_text(self) -> String {
        format!("{} {}", self.program_name(), self.clean_args().join(" "))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Pkg {
    manager: Manager,
    name: String,
    current: String,
    latest: String,
    command: String,
    /// Homebrew formulas and casks are both `Manager::Brew`, but they are
    /// removed with different commands. Defaults to false so a cache written
    /// before the field existed still loads.
    #[serde(default)]
    cask: bool,
}

impl Pkg {
    fn new(manager: Manager, name: String, current: String, latest: String, cask: bool) -> Self {
        Self {
            command: manager.upgrade(&name, cask),
            manager,
            name,
            current,
            latest,
            cask,
        }
    }

    /// The exact command the uninstall runs, for the confirmation text.
    fn uninstall_args(&self) -> Vec<String> {
        self.manager.uninstall(&self.name, self.cask)
    }

    /// The exact command the uninstall runs, for the confirmation text. The
    /// program is the resolved path (the first candidate that exists), so the
    /// text names what actually runs, not what a terminal would find.
    fn uninstall_text(&self) -> String {
        format!("{} {}", self.program(), self.uninstall_args().join(" "))
    }

    /// The resolved program path for this package's manager, or the bare
    /// name when no candidate exists (Windows).
    fn program(&self) -> String {
        resolve(self.manager.programs())
            .unwrap_or(self.manager.program_name())
            .to_string()
    }
}

/// The last scan, kept in `storage.kv` so reopening the window (or restarting
/// the launcher) shows results instead of an empty page. The scan itself is a
/// network query and cannot run inside `open_window`'s three seconds.
#[derive(Debug, Serialize, Deserialize)]
struct Cache {
    pkgs: Vec<Pkg>,
    notes: Vec<String>,
    summary: String,
}

/// Which half of the window is showing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Mode {
    /// What can be upgraded (the original job).
    #[default]
    Updates,
    /// What can be cleaned: one row per manager's cache directory.
    Caches,
}

/// One manager's cache directory, as the last measurement found it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct ManagerCache {
    manager: Manager,
    dir: String,
    /// Bytes on disk. `None` when the size could not be measured (no `du` on
    /// Windows, or a path the size command refused).
    #[serde(default)]
    bytes: Option<u64>,
    /// Set after a clean that could not be measured again: the size on screen
    /// is stale, and the row says so instead of pretending.
    #[serde(default)]
    cleaned: bool,
    /// The size from before a successful clean, so the row can show the drop
    /// (`820 MB → 12 MB`) until the next scan replaces both. `None` until a
    /// clean has happened; an older cache has no field and loads as `None`.
    #[serde(default)]
    before: Option<u64>,
}

impl ManagerCache {
    fn subtitle(&self) -> String {
        if self.cleaned {
            return match self.before {
                Some(before) => format!(
                    "刚刚清理（清理前 {}）· 点「重新检查」重新测量",
                    human_bytes(before)
                ),
                None => "刚刚清理 · 点「重新检查」重新测量".to_string(),
            };
        }
        match (self.before, self.bytes) {
            (Some(before), Some(after)) => {
                format!("{} → {}（已清理）", human_bytes(before), human_bytes(after))
            }
            (_, Some(bytes)) => human_bytes(bytes),
            (_, None) => "大小未知".to_string(),
        }
    }

    fn title(&self) -> String {
        format!("{} 缓存", self.manager.label())
    }
}

/// The last cache measurement, kept under its own key so a cache scan does not
/// overwrite the upgrade list (or the other way round).
#[derive(Debug, Serialize, Deserialize)]
struct CacheReport {
    caches: Vec<ManagerCache>,
    notes: Vec<String>,
    summary: String,
}

#[derive(Debug, Default)]
struct App {
    pkgs: Vec<Pkg>,
    /// Per-manager failures ("brew 未安装", "npm 超时"). They stay on screen:
    /// a check that silently skipped pip looks like "pip is up to date".
    notes: Vec<String>,
    query: String,
    /// The active manager filter: empty means all.
    filter: String,
    mode: Mode,
    caches: Vec<ManagerCache>,
    cache_notes: Vec<String>,
    status: Option<String>,
    scanned_at: Option<Instant>,
    window: Option<u64>,
    /// The row whose uninstall is waiting for the second click. The first
    /// click only names the command on the status line.
    pending_uninstall: Option<u64>,
    /// The cache row waiting for its second click, same rule.
    pending_cleanup: Option<u64>,
    /// Any scan has finished this process: opening the window may now show
    /// cached rows instead of an empty page.
    scanned: bool,
    /// A cache measurement has finished this process, for the same reason.
    caches_scanned: bool,
}

impl App {
    fn query(&self, text: &str) -> Vec<Value> {
        let needle = text.trim().to_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        const ALIASES: &[&str] = &[
            "依赖",
            "依赖体检",
            "可升级",
            "升级检查",
            "outdated",
            "deps",
            "upgrade",
            "缓存",
            "cache",
        ];
        if !ALIASES
            .iter()
            .any(|alias| alias.contains(&needle) || needle.contains(alias))
        {
            return Vec::new();
        }
        let exact = ALIASES.iter().any(|alias| *alias == needle);
        let subtitle = if self.scanned {
            format!("{} 个可升级 · 点开重新检查", self.pkgs.len())
        } else {
            "检查 brew / npm / pip 的可升级包".to_string()
        };
        vec![json!({
            "id": 0,
            "title": "依赖体检",
            "subtitle": subtitle,
            "icon": { "kind": "symbol", "name": "package" },
            "actions": [{ "id": "open", "title": "打开", "kind": "open_window", "primary": true }],
            "score": if exact { 1000.0 } else { 700.0 },
            "source": PLUGIN_ID
        })]
    }

    fn open_window(&mut self, reader: &mut impl Read, writer: &mut impl Write) -> Value {
        self.query.clear();
        self.window = None;
        self.pending_uninstall = None;
        self.pending_cleanup = None;
        // Always open on the upgrade list: that is the job the plugin is
        // named after, and the cache mode is one chip away.
        self.mode = Mode::Updates;
        let cached = if self.scanned {
            None
        } else {
            self.load_cache(reader, writer)
        };
        if !self.caches_scanned {
            self.load_caches(reader, writer);
        }
        self.status = Some(match cached {
            Some(summary) => format!("上次检查：{summary} · 点「重新检查」刷新"),
            None if self.scanned => "上次检查的结果 · 点「重新检查」刷新".to_string(),
            None => "点「检查」读取 brew / npm / pip 的可升级包（首次会请求运行命令）".to_string(),
        });
        json!({
            "title": "依赖体检",
            "icon": { "kind": "symbol", "name": "package" },
            "input_label": "过滤包名 / 管理器",
            "input": "",
            "view": self.build_view(),
            "retention": "Session",
            "size_hint": [760, 480]
        })
    }

    fn window_event(
        &mut self,
        params: &Value,
        reader: &mut impl Read,
        writer: &mut impl Write,
    ) -> Value {
        if let Some(window) = params.get("window").and_then(Value::as_u64) {
            self.window = Some(window);
        }
        let text = params.get("text").and_then(Value::as_str).unwrap_or("");
        let kind = params
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("Input");

        match kind {
            "Input" | "Submit" => self.query = text.to_string(),
            "Action" => {
                let action = params
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let item = params.get("item").and_then(Value::as_u64);
                self.handle_action(reader, writer, item, &action);
            }
            "Close" => {
                self.window = None;
                self.status = None;
                self.pending_uninstall = None;
                self.pending_cleanup = None;
            }
            // A refresh from the host (e.g. a clipboard change) has nothing
            // to add here; answering with the current view keeps the window.
            _ => {}
        }

        json!({ "view": self.build_view() })
    }

    fn handle_action(
        &mut self,
        reader: &mut impl Read,
        writer: &mut impl Write,
        item: Option<u64>,
        action: &str,
    ) {
        match (item, action) {
            // The first-run row is one big target for the scan: the toolbar
            // chip sits at the end of a row of filters and is easy to miss.
            (Some(_), "scan") => self.scan_mode(reader, writer),
            (Some(id), "delete") => self.confirm_uninstall(id),
            (Some(id), "delete_confirm") => self.uninstall(reader, writer, id),
            (Some(id), "copy") => self.copy_command(reader, writer, id),
            (Some(id), "copy_clean") => self.copy_clean_command(reader, writer, id),
            (Some(id), "clean") => self.confirm_clean(id),
            (Some(id), "clean_confirm") => self.clean(reader, writer, id),
            (Some(id), _) => self.copy_command(reader, writer, id),
            (None, "scan") => self.scan_mode(reader, writer),
            (None, "copy_all") => match self.mode {
                Mode::Updates => self.copy_all(reader, writer),
                Mode::Caches => self.copy_all_clean(reader, writer),
            },
            (None, "delete_cancel") => {
                self.pending_uninstall = None;
                self.status = Some("已取消卸载".to_string());
            }
            (None, "delete_confirm") => {
                if let Some(id) = self.pending_uninstall {
                    self.uninstall(reader, writer, id);
                }
            }
            (None, "clean_cancel") => {
                self.pending_cleanup = None;
                self.status = Some("已取消清理".to_string());
            }
            (None, "clean_confirm") => {
                if let Some(id) = self.pending_cleanup {
                    self.clean(reader, writer, id);
                }
            }
            (None, "notice") => {
                self.status = None;
                self.pending_uninstall = None;
                self.pending_cleanup = None;
            }
            (None, other) if other.starts_with("filter:") => {
                // The chip id carries the filter, so the view can be rebuilt
                // without any extra per-chip state.
                self.apply_filter(&other["filter:".len()..]);
                self.status = None;
            }
            _ => {}
        }
    }

    /// The two mode chips and the manager chips share one filter row, so the
    /// id says which kind it is. Manager filters only mean something in the
    /// upgrade mode.
    fn apply_filter(&mut self, value: &str) {
        match value {
            "updates" => {
                self.mode = Mode::Updates;
                self.filter.clear();
            }
            "caches" => {
                self.mode = Mode::Caches;
                self.filter.clear();
            }
            manager => self.filter = manager.to_string(),
        }
    }

    fn scan_mode(&mut self, reader: &mut impl Read, writer: &mut impl Write) {
        match self.mode {
            Mode::Updates => self.scan(reader, writer),
            Mode::Caches => self.scan_caches(reader, writer),
        }
    }

    fn scan(&mut self, reader: &mut impl Read, writer: &mut impl Write) {
        // The absolute candidates go out together, so brew / npm / pip run at
        // the same time instead of one after another. Pip has four places to
        // look, brew and npm two each: 8 calls, the host's in-flight cap.
        let mut batch: Vec<(Manager, &'static str)> = Vec::new();
        for manager in [Manager::Brew, Manager::Npm] {
            for program in &manager.programs()[..2] {
                batch.push((manager, program));
            }
        }
        for program in Manager::Pip.programs() {
            batch.push((Manager::Pip, program));
        }
        let calls: Vec<(&str, Value)> = batch
            .iter()
            .map(|(manager, program)| {
                (
                    "shell.exec",
                    json!({ "program": program, "args": manager.args() }),
                )
            })
            .collect();
        let replies = ask_host_many(reader, writer, &calls);

        let mut pkgs = Vec::new();
        let mut notes = Vec::new();
        for manager in [Manager::Brew, Manager::Npm, Manager::Pip] {
            let covered = batch
                .iter()
                .filter(|(candidate, _)| *candidate == manager)
                .count();
            let mut handled = false;
            for (index, (candidate, _program)) in batch.iter().enumerate() {
                if *candidate != manager {
                    continue;
                }
                match &replies[index] {
                    Ok(reply) => {
                        match stdout_of(reply) {
                            Ok(stdout) => match manager.parse(stdout) {
                                Ok(mut found) => pkgs.append(&mut found),
                                Err(error) => {
                                    notes.push(format!("{}：{error}", manager.label()));
                                }
                            },
                            Err(note) => notes.push(format!("{}：{note}", manager.label())),
                        }
                        handled = true;
                        break;
                    }
                    Err(error) if is_missing(error) => continue,
                    Err(error) => {
                        notes.push(format!("{}：{error}", manager.label()));
                        handled = true;
                        break;
                    }
                }
            }
            if !handled {
                // A PATH-only install the absolute paths missed; this is the
                // only case that still pays a sequential round trip.
                match run_manager_from(manager, covered, reader, writer) {
                    Ok(mut found) => pkgs.append(&mut found),
                    Err(note) => notes.push(note),
                }
            }
        }
        self.pkgs = pkgs;
        self.notes = notes;
        self.scanned = true;
        self.scanned_at = Some(Instant::now());
        self.status = Some(self.summary());
        // Keep the result for the next open (including after a restart): the
        // scan is a network query and cannot run inside open_window's budget.
        self.save_check(reader, writer);
    }

    /// Measure what each manager's cache takes on disk.
    ///
    /// Two rounds, each parallel: the manager prints where its cache lives
    /// (read-only), then the size is measured on that directory. The second
    /// round is what costs time - `du` walks the tree - so it must not be
    /// mixed with the first.
    fn scan_caches(&mut self, reader: &mut impl Read, writer: &mut impl Write) {
        let mut notes = Vec::new();
        let mut dirs: Vec<(Manager, &'static str)> = Vec::new();
        for manager in [Manager::Brew, Manager::Npm, Manager::Pip] {
            match resolve(manager.programs()) {
                Some(program) => dirs.push((manager, program)),
                None => notes.push(format!("{} 未安装", manager.label())),
            }
        }
        let calls: Vec<(&str, Value)> = dirs
            .iter()
            .map(|(manager, program)| {
                (
                    "shell.exec",
                    json!({ "program": program, "args": manager.cache_dir_args() }),
                )
            })
            .collect();
        let replies = ask_host_many(reader, writer, &calls);

        let mut found: Vec<(Manager, String)> = Vec::new();
        for ((manager, _), reply) in dirs.iter().zip(&replies) {
            match reply {
                Ok(answer) => match stdout_of(answer) {
                    Ok(stdout) => {
                        let dir = stdout.trim().to_string();
                        if dir.is_empty() {
                            notes.push(format!("{}：没有报告缓存目录", manager.label()));
                        } else {
                            found.push((*manager, measure_dir(*manager, &dir)));
                        }
                    }
                    Err(note) => notes.push(format!("{}：{note}", manager.label())),
                },
                Err(error) => notes.push(format!("{}：{error}", manager.label())),
            }
        }

        // Sizes in one batch: a 2 GB cache takes `du` a few seconds, and the
        // three managers should pay that time once, not three times.
        let size_calls: Vec<(&str, Value)> = found
            .iter()
            .map(|(_, dir)| {
                let (program, args) = size_command(dir);
                ("shell.exec", json!({ "program": program, "args": args }))
            })
            .collect();
        let size_replies = ask_host_many(reader, writer, &size_calls);

        let mut caches = Vec::new();
        for ((manager, dir), reply) in found.iter().zip(&size_replies) {
            let bytes = match reply {
                Ok(answer) => match stdout_of(answer) {
                    Ok(stdout) => parse_size(stdout),
                    Err(note) => {
                        notes.push(format!("{}：{note}", manager.label()));
                        None
                    }
                },
                Err(error) => {
                    notes.push(format!("{}：{error}", manager.label()));
                    None
                }
            };
            caches.push(ManagerCache {
                manager: *manager,
                dir: dir.clone(),
                bytes,
                cleaned: false,
                before: None,
            });
        }
        self.caches = caches;
        self.cache_notes = notes;
        self.caches_scanned = true;
        self.status = Some(self.cache_summary());
        self.save_report(reader, writer);
    }

    /// Write the current upgrade rows to `storage.kv`. A failure here is
    /// silent: the rows are already on screen, and the next open just shows
    /// the invitation again.
    fn save_check(&self, reader: &mut impl Read, writer: &mut impl Write) {
        let cache = Cache {
            pkgs: self.pkgs.clone(),
            notes: self.notes.clone(),
            summary: self.summary(),
        };
        if let Ok(value) = serde_json::to_value(&cache) {
            let _ = ask_host(
                reader,
                writer,
                "storage.kv",
                json!({ "op": "set", "key": "deps-last", "value": value }),
            );
        }
    }

    /// The cache measurement lives under its own key: a cache scan must not
    /// overwrite the upgrade list, and the other way round.
    fn save_report(&self, reader: &mut impl Read, writer: &mut impl Write) {
        let report = CacheReport {
            caches: self.caches.clone(),
            notes: self.cache_notes.clone(),
            summary: self.cache_summary(),
        };
        if let Ok(value) = serde_json::to_value(&report) {
            let _ = ask_host(
                reader,
                writer,
                "storage.kv",
                json!({ "op": "set", "key": "cache-last", "value": value }),
            );
        }
    }

    fn cache_summary(&self) -> String {
        let known: Vec<&ManagerCache> = self
            .caches
            .iter()
            .filter(|cache| cache.bytes.is_some())
            .collect();
        let mut summary = if known.is_empty() {
            format!("{} 个缓存 · 大小未知", self.caches.len())
        } else {
            let total: u64 = known.iter().filter_map(|cache| cache.bytes).sum();
            let parts: Vec<String> = self
                .caches
                .iter()
                .map(|cache| {
                    format!(
                        "{} {}",
                        cache.manager.label(),
                        match cache.bytes {
                            Some(bytes) => human_bytes(bytes),
                            None => "未知".to_string(),
                        }
                    )
                })
                .collect();
            format!(
                "{} 个缓存 · 共 {}（{}）",
                self.caches.len(),
                human_bytes(total),
                parts.join(" · ")
            )
        };
        if !self.cache_notes.is_empty() {
            summary.push('；');
            summary.push_str(&self.cache_notes.join("；"));
        }
        summary
    }

    fn summary(&self) -> String {
        let mut summary = format!(
            "{} 个可升级（brew {} · npm {} · pip {}）",
            self.pkgs.len(),
            self.count(Manager::Brew),
            self.count(Manager::Npm),
            self.count(Manager::Pip)
        );
        if !self.notes.is_empty() {
            summary.push('；');
            summary.push_str(&self.notes.join("；"));
        }
        summary
    }

    /// The last scan, if this plugin has one. Returns its summary so the
    /// status can say how old the rows are; the rows themselves are already
    /// in the view.
    fn load_cache(&mut self, reader: &mut impl Read, writer: &mut impl Write) -> Option<String> {
        let reply = ask_host(
            reader,
            writer,
            "storage.kv",
            json!({ "op": "get", "key": "deps-last" }),
        )
        .ok()?;
        let value = reply.get("value")?;
        if value.is_null() {
            return None;
        }
        let cache: Cache = serde_json::from_value(value.clone()).ok()?;
        self.pkgs = cache.pkgs;
        self.notes = cache.notes;
        self.scanned = true;
        Some(cache.summary)
    }

    /// The last cache measurement, if there is one. Nothing is returned: the
    /// rows are the result, and the chip count already says how many there are.
    fn load_caches(&mut self, reader: &mut impl Read, writer: &mut impl Write) {
        let reply = ask_host(
            reader,
            writer,
            "storage.kv",
            json!({ "op": "get", "key": "cache-last" }),
        );
        let Ok(reply) = reply else {
            return;
        };
        let Some(value) = reply.get("value") else {
            return;
        };
        if value.is_null() {
            return;
        }
        let Ok(report) = serde_json::from_value::<CacheReport>(value.clone()) else {
            return;
        };
        self.caches = report.caches;
        self.cache_notes = report.notes;
        self.caches_scanned = true;
    }

    fn count(&self, manager: Manager) -> usize {
        self.pkgs
            .iter()
            .filter(|pkg| pkg.manager == manager)
            .count()
    }

    /// First click on 删除: name the exact command, run nothing.
    fn confirm_uninstall(&mut self, id: u64) {
        let Some(pkg) = self.pkgs.iter().find(|pkg| row_id(pkg) == id) else {
            self.status = Some("这条记录已经过期，点「重新检查」".to_string());
            return;
        };
        // Refuse before asking when the manager is not installed at all; a
        // question whose answer cannot run is just noise.
        if resolve(pkg.manager.programs()).is_none() {
            self.pending_uninstall = None;
            self.status = Some(format!("未找到 {}，无法卸载", pkg.manager.program_name()));
            return;
        }
        let text = pkg.uninstall_text();
        self.pending_uninstall = Some(id);
        self.status = Some(format!(
            "再点一次「确认卸载」运行：{text}（只删这一个包，依赖它的包会保留）"
        ));
    }

    /// Second click: run the removal and drop the row. The scan itself is not
    /// repeated - a second network round trip would spend the event's whole
    /// budget - so the remaining rows are what the last check found.
    fn uninstall(&mut self, reader: &mut impl Read, writer: &mut impl Write, id: u64) {
        let Some(pkg) = self.pkgs.iter().find(|pkg| row_id(pkg) == id).cloned() else {
            self.pending_uninstall = None;
            self.status = Some("这条记录已经过期，点「重新检查」".to_string());
            return;
        };
        self.pending_uninstall = None;
        let args = pkg.uninstall_args();
        let argv: Vec<&str> = args.iter().map(String::as_str).collect();
        let text = pkg.uninstall_text();
        match exec(reader, writer, &pkg.program(), &argv) {
            Ok(reply) => {
                if reply
                    .get("timed_out")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    self.status =
                        Some(format!("{text}：超时（30 秒），点「重新检查」看是否已卸载"));
                    return;
                }
                if reply.get("code").and_then(Value::as_i64).unwrap_or(0) == 0 {
                    self.pkgs.retain(|candidate| row_id(candidate) != id);
                    // The saved result is dropped, not patched: the removed
                    // package may have taken dependencies with it, and a list
                    // that quietly shrinks by one would claim a scan it never
                    // did.
                    self.drop_check(reader, writer);
                    self.status = Some(format!(
                        "已卸载 {} · 其余包的记录来自上次检查，点「重新检查」刷新",
                        pkg.name
                    ));
                } else {
                    self.status = Some(format!(
                        "{} 没有成功，包可能仍在：{}",
                        text,
                        failure_text(&reply)
                    ));
                }
            }
            Err(error) => {
                self.status = Some(format!("{text}：{error}"));
            }
        }
    }

    /// Forget the last scan, so the next open asks for a fresh check instead
    /// of showing rows the removal may have changed.
    fn drop_check(&self, reader: &mut impl Read, writer: &mut impl Write) {
        let _ = ask_host(
            reader,
            writer,
            "storage.kv",
            json!({ "op": "set", "key": "deps-last", "value": Value::Null }),
        );
    }

    fn copy_command(&mut self, reader: &mut impl Read, writer: &mut impl Write, id: u64) {
        let Some(pkg) = self.pkgs.iter().find(|pkg| row_id(pkg) == id) else {
            self.status = Some("这条记录已经过期，点「重新检查」".to_string());
            return;
        };
        let command = pkg.command.clone();
        match ask_host(
            reader,
            writer,
            "clipboard.write",
            json!({ "text": command }),
        ) {
            Ok(_) => self.status = Some(format!("已复制：{command}")),
            Err(error) => self.status = Some(format!("复制失败：{error}")),
        }
    }

    fn copy_all(&mut self, reader: &mut impl Read, writer: &mut impl Write) {
        if self.pkgs.is_empty() {
            self.status = Some("还没有可升级的包".to_string());
            return;
        }
        let text = self
            .pkgs
            .iter()
            .map(|pkg| pkg.command.clone())
            .collect::<Vec<_>>()
            .join("\n");
        match ask_host(reader, writer, "clipboard.write", json!({ "text": text })) {
            Ok(_) => self.status = Some(format!("已复制 {} 条升级命令", self.pkgs.len())),
            Err(error) => self.status = Some(format!("复制失败：{error}")),
        }
    }

    fn copy_all_clean(&mut self, reader: &mut impl Read, writer: &mut impl Write) {
        if self.caches.is_empty() {
            self.status = Some("还没有测量过缓存".to_string());
            return;
        }
        let text = self
            .caches
            .iter()
            .map(|cache| cache.manager.clean_text())
            .collect::<Vec<_>>()
            .join("\n");
        match ask_host(reader, writer, "clipboard.write", json!({ "text": text })) {
            Ok(_) => self.status = Some(format!("已复制 {} 条清理命令", self.caches.len())),
            Err(error) => self.status = Some(format!("复制失败：{error}")),
        }
    }

    fn copy_clean_command(&mut self, reader: &mut impl Read, writer: &mut impl Write, id: u64) {
        let Some(cache) = self
            .caches
            .iter()
            .find(|cache| cache_row_id(cache.manager) == id)
        else {
            self.status = Some("这条记录已经过期，点「重新检查」".to_string());
            return;
        };
        let command = cache.manager.clean_text();
        match ask_host(
            reader,
            writer,
            "clipboard.write",
            json!({ "text": command }),
        ) {
            Ok(_) => self.status = Some(format!("已复制：{command}")),
            Err(error) => self.status = Some(format!("复制失败：{error}")),
        }
    }

    /// First click on 清理: name the exact command and the directory, run
    /// nothing.
    fn confirm_clean(&mut self, id: u64) {
        let Some(cache) = self
            .caches
            .iter()
            .find(|cache| cache_row_id(cache.manager) == id)
        else {
            self.status = Some("这条记录已经过期，点「重新检查」".to_string());
            return;
        };
        if resolve(cache.manager.programs()).is_none() {
            self.pending_cleanup = None;
            self.status = Some(format!("未找到 {}，无法清理", cache.manager.program_name()));
            return;
        }
        self.pending_cleanup = Some(id);
        self.status = Some(format!(
            "再点一次「确认清理」运行：{}（{}，{}）",
            cache.manager.clean_text(),
            cache.dir,
            cache.manager.clean_note()
        ));
    }

    /// Second click: run the cleanup, then measure the directory again so the
    /// row shows what was actually freed. A clean that cannot be measured
    /// leaves the row marked stale rather than pretending the old size holds.
    fn clean(&mut self, reader: &mut impl Read, writer: &mut impl Write, id: u64) {
        let Some((manager, dir, old_bytes)) = self
            .caches
            .iter()
            .find(|cache| cache_row_id(cache.manager) == id)
            .map(|cache| (cache.manager, cache.dir.clone(), cache.bytes))
        else {
            self.pending_cleanup = None;
            self.status = Some("这条记录已经过期，点「重新检查」".to_string());
            return;
        };
        self.pending_cleanup = None;
        let args = manager.clean_args();
        let argv: Vec<&str> = args.iter().map(String::as_str).collect();
        let text = manager.clean_text();
        let program = resolve(manager.programs()).unwrap_or(manager.program_name());
        match exec(reader, writer, program, &argv) {
            Ok(reply) => {
                if reply
                    .get("timed_out")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    self.status = Some(format!("{text}：超时（30 秒），点「重新检查」看结果"));
                    return;
                }
                if reply.get("code").and_then(Value::as_i64).unwrap_or(0) == 0 {
                    // Measure before reporting: the point of 清理 is that the
                    // number goes down, and leaving the old size beside
                    // "刚刚清理" reads as if nothing happened.
                    let after = measure_again(reader, writer, &dir);
                    if let Some(cache) = self
                        .caches
                        .iter_mut()
                        .find(|cache| cache_row_id(cache.manager) == id)
                    {
                        cache.before = old_bytes;
                        match after {
                            Some(bytes) => {
                                cache.bytes = Some(bytes);
                                cache.cleaned = false;
                            }
                            None => cache.cleaned = true,
                        }
                    }
                    self.save_report(reader, writer);
                    self.status = Some(match (old_bytes, after) {
                        (Some(before), Some(after)) => format!(
                            "已清理 {} 缓存：{} → {}",
                            manager.label(),
                            human_bytes(before),
                            human_bytes(after)
                        ),
                        (None, Some(after)) => {
                            format!("已清理 {} 缓存：{}", manager.label(), human_bytes(after))
                        }
                        _ => format!("已清理 {} 缓存 · 点「重新检查」重新测量", manager.label()),
                    });
                } else {
                    self.status = Some(format!("{} 没有成功：{}", text, failure_text(&reply)));
                }
            }
            Err(error) => {
                self.status = Some(format!("{text}：{error}"));
            }
        }
    }

    fn build_view(&self) -> Value {
        let needle = self.query.trim().to_lowercase();
        let items = match self.mode {
            Mode::Updates => self.update_items(&needle),
            Mode::Caches => self.cache_items(&needle),
        };

        let scanned = match self.mode {
            Mode::Updates => self.scanned,
            Mode::Caches => self.caches_scanned,
        };
        let mut actions = vec![json!({
            "id": "scan",
            "title": if scanned { "重新检查" } else { "检查" },
            "kind": "custom",
            "primary": false
        })];
        let copyable = match self.mode {
            Mode::Updates => !self.pkgs.is_empty(),
            Mode::Caches => !self.caches.is_empty(),
        };
        if copyable {
            actions.push(json!({
                "id": "copy_all",
                "title": match self.mode {
                    Mode::Updates => "复制全部命令",
                    Mode::Caches => "复制全部清理命令",
                },
                "kind": "custom",
                "primary": false
            }));
        }
        if let Some(status) = &self.status {
            actions.push(json!({
                "id": "notice",
                "title": status,
                "kind": "custom",
                "primary": false
            }));
        }
        // The second click lands on the row; the toolbar repeats it so the
        // answer is visible without hunting for the row (and so a filtered
        // list cannot hide the question entirely).
        if self.mode == Mode::Updates
            && let Some(id) = self.pending_uninstall
            && let Some(pkg) = self.visible_pkg(&items, id)
        {
            actions.push(json!({
                "id": "delete_confirm",
                "title": format!("确认卸载 {}", pkg.name),
                "kind": "custom",
                "primary": false
            }));
            actions.push(json!({
                "id": "delete_cancel",
                "title": "取消",
                "kind": "custom",
                "primary": false
            }));
        }
        if self.mode == Mode::Caches
            && let Some(id) = self.pending_cleanup
            && let Some(cache) = self.visible_cache(&items, id)
        {
            actions.push(json!({
                "id": "clean_confirm",
                "title": format!("确认清理 {} 缓存", cache.manager.label()),
                "kind": "custom",
                "primary": false
            }));
            actions.push(json!({
                "id": "clean_cancel",
                "title": "取消",
                "kind": "custom",
                "primary": false
            }));
        }

        let filters = self.chips();
        json!({
            "List": {
                "items": items,
                "filters": filters,
                "actions": actions
            }
        })
    }

    /// Rows of the upgrade list, plus the first-run invitation.
    fn update_items(&self, needle: &str) -> Vec<Value> {
        let filter = self.filter.as_str();
        let mut items: Vec<Value> = self
            .pkgs
            .iter()
            .filter(|pkg| filter.is_empty() || filter == pkg.manager.label())
            .filter(|pkg| {
                needle.is_empty()
                    || pkg.name.to_lowercase().contains(needle)
                    || pkg.manager.label().contains(needle)
                    || pkg.current.contains(needle)
                    || pkg.latest.contains(needle)
            })
            .take(100)
            .map(|pkg| pkg_item(pkg, self.pending_uninstall == Some(row_id(pkg))))
            .collect();
        // Before the first check the list is empty and the only useful action
        // is the scan. Make it a row, not just a chip at the end of the bar.
        if !self.scanned {
            items.insert(0, first_run("检查可升级的包", "brew · npm · pip"));
        }
        items
    }

    /// Rows of the cache list, one per manager that was measured.
    fn cache_items(&self, needle: &str) -> Vec<Value> {
        let mut items: Vec<Value> = self
            .caches
            .iter()
            .filter(|cache| {
                needle.is_empty()
                    || cache.manager.label().contains(needle)
                    || cache.dir.to_lowercase().contains(needle)
            })
            .map(|cache| {
                cache_item(
                    cache,
                    self.pending_cleanup == Some(cache_row_id(cache.manager)),
                )
            })
            .collect();
        if !self.caches_scanned {
            items.insert(0, first_run("测量缓存大小", "brew · npm · pip 的缓存目录"));
        }
        items
    }

    /// The filter row: the two mode chips always, the manager chips only in
    /// the upgrade mode (a cache row has no manager filter worth having).
    fn chips(&self) -> Vec<Value> {
        // `group: "mode"` asks the host to draw these on their own row, as a
        // segmented control: switching one replaces the rows, so they are not
        // filters, and sharing the chip row made that row change length from
        // one mode to the other. A host that predates the field draws them
        // inline, which is what 0.3.0 did.
        let mut chips = vec![
            json!({
                "id": "filter:updates",
                "label": "可升级",
                "selected": self.mode == Mode::Updates,
                "count": if self.scanned { Some(self.pkgs.len()) } else { None },
                "group": "mode"
            }),
            json!({
                "id": "filter:caches",
                "label": "缓存",
                "selected": self.mode == Mode::Caches,
                "count": if self.caches_scanned { Some(self.caches.len()) } else { None },
                "group": "mode"
            }),
        ];
        // Empty manager chips ("全部 0 / brew 0 …") read as "nothing to
        // upgrade" rather than "not checked yet", so they wait for a scan.
        if self.mode == Mode::Updates && self.scanned {
            let filter = self.filter.as_str();
            chips.extend([
                json!({ "id": "filter:", "label": "全部", "selected": filter.is_empty(), "count": self.pkgs.len() }),
                json!({ "id": "filter:brew", "label": "brew", "selected": filter == "brew", "count": self.count(Manager::Brew) }),
                json!({ "id": "filter:npm", "label": "npm", "selected": filter == "npm", "count": self.count(Manager::Npm) }),
                json!({ "id": "filter:pip", "label": "pip", "selected": filter == "pip", "count": self.count(Manager::Pip) }),
            ]);
        }
        chips
    }

    /// The package a pending uninstall belongs to, but only while its row is
    /// on screen: a question about a row the filter hid is just confusing.
    fn visible_pkg<'a>(&'a self, items: &[Value], id: u64) -> Option<&'a Pkg> {
        let shown = items
            .iter()
            .any(|item| item.get("id").and_then(Value::as_u64) == Some(id));
        shown.then(|| self.pkgs.iter().find(|pkg| row_id(pkg) == id))?
    }

    fn visible_cache<'a>(&'a self, items: &[Value], id: u64) -> Option<&'a ManagerCache> {
        let shown = items
            .iter()
            .any(|item| item.get("id").and_then(Value::as_u64) == Some(id));
        shown.then(|| {
            self.caches
                .iter()
                .find(|cache| cache_row_id(cache.manager) == id)
        })?
    }
}

/// The first-run row: one big target for the scan, because the toolbar chip
/// at the end of a row of filters is easy to miss.
fn first_run(title: &str, subtitle: &str) -> Value {
    json!({
        "id": 1,
        "title": title,
        "subtitle": subtitle,
        "icon": { "kind": "symbol", "name": "package" },
        "actions": [
            { "id": "scan", "title": "检查", "kind": "custom", "primary": true },
            { "id": "scan", "title": "检查", "kind": "custom", "primary": false }
        ],
        "source": PLUGIN_ID
    })
}

fn cache_item(cache: &ManagerCache, pending: bool) -> Value {
    // Same two-step rule as the uninstall: the first click only asks.
    let clean = if pending {
        json!({ "id": "clean_confirm", "title": "确认清理", "kind": "custom", "primary": false })
    } else {
        json!({ "id": "clean", "title": "清理", "kind": "custom", "primary": false })
    };
    json!({
        "id": cache_row_id(cache.manager),
        "title": cache.title(),
        "subtitle": cache.subtitle(),
        "icon": { "kind": "symbol", "name": "trash" },
        "actions": [
            { "id": "copy_clean", "title": "复制命令", "kind": "custom", "primary": true },
            { "id": "copy_clean", "title": "复制", "kind": "custom", "primary": false },
            clean
        ],
        "source": PLUGIN_ID
    })
}

fn pkg_item(pkg: &Pkg, pending: bool) -> Value {
    // The first click asks; the second runs. A row that has been asked shows
    // the confirming label so the action is not mistaken for a repeat of the
    // question.
    let delete = if pending {
        json!({ "id": "delete_confirm", "title": "确认卸载", "kind": "custom", "primary": false })
    } else {
        json!({ "id": "delete", "title": "删除", "kind": "custom", "primary": false })
    };
    json!({
        "id": row_id(pkg),
        "title": pkg.name,
        "caption": pkg.manager.label(),
        "subtitle": format!("{} → {}", pkg.current, pkg.latest),
        "icon": { "kind": "symbol", "name": "package" },
        "actions": [
            { "id": "copy", "title": "复制命令", "kind": "custom", "primary": true },
            { "id": "copy", "title": "复制", "kind": "custom", "primary": false },
            delete
        ],
        "source": PLUGIN_ID
    })
}

/// A stable id for one package row. The launcher only routes u64 ids back, and
/// a package is identified by manager + name; a hash keeps it stable across
/// rescans so a click cannot land on a different package after a refresh.
fn row_id(pkg: &Pkg) -> u64 {
    row_key(pkg.manager, &pkg.name)
}

/// One cache row per manager, so a click always lands on the same row.
///
/// The name is prefixed with a NUL, which no package name can contain: an npm
/// package really is called `cache`, and it must not share an id with the
/// cache row that points at npm's cache directory.
fn cache_row_id(manager: Manager) -> u64 {
    row_key(manager, "\0cache")
}

fn row_key(manager: Manager, name: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    manager.label().hash(&mut hasher);
    name.hash(&mut hasher);
    hasher.finish()
}

// ---------------------------------------------------------------------------
// Scanning
// ---------------------------------------------------------------------------

/// Try the candidates a pipeline did not cover (the PATH name, when the
/// absolute paths were missing). Kept for the rare install the pipeline missed.
fn run_manager_from(
    manager: Manager,
    skip: usize,
    reader: &mut impl Read,
    writer: &mut impl Write,
) -> Result<Vec<Pkg>, String> {
    let stdout = exec_where(reader, writer, &manager.programs()[skip..], manager.args())?;
    manager
        .parse(stdout_of(&stdout)?)
        .map_err(|error| format!("{}：{error}", manager.label()))
}

/// The program that will actually run.
///
/// The absolute candidates exist because a Finder-launched app has no
/// `/opt/homebrew/bin` on its PATH. On Windows those macOS paths never exist,
/// and the managers are reached by their bare names on PATH, so the list's
/// last entry is the answer there. On macOS, nothing found means nothing
/// installed: falling back to `brew` would only produce a "not found" later.
fn resolve(candidates: &[&'static str]) -> Option<&'static str> {
    if let Some(found) = candidates.iter().copied().find(|program| {
        let path = std::path::Path::new(program);
        path.is_absolute() && path.is_file()
    }) {
        return Some(found);
    }
    let has_absolute = candidates
        .iter()
        .any(|program| std::path::Path::new(program).is_absolute());
    if !has_absolute || cfg!(windows) {
        return candidates.last().copied();
    }
    None
}

/// A size on disk in the shortest form that is still honest: "4.2 GB",
/// "512 MB", "12 KB".
fn human_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    let value = bytes as f64;
    if value >= KB * KB * KB {
        format!("{:.1} GB", value / (KB * KB * KB))
    } else if value >= KB * KB {
        format!("{:.0} MB", value / (KB * KB))
    } else if value >= KB {
        format!("{:.0} KB", value / KB)
    } else {
        format!("{bytes} B")
    }
}

/// `du -sk` prints "<KB>\t<path>"; PowerShell prints a bare byte count. One
/// parser for both, because the shape is unambiguous: a second field means
/// kilobytes.
fn parse_size(text: &str) -> Option<u64> {
    let mut parts = text.split_whitespace();
    let value: u64 = parts.next()?.parse().ok()?;
    Some(if parts.next().is_some() {
        value * 1024
    } else {
        value
    })
}

/// The directory a clean actually empties, which is not always the one the
/// manager reports. `npm config get cache` names the whole `~/.npm`, but
/// `npm cache clean` only removes `_cacache` (logs and `_npx` stay), so
/// measuring the parent would show the same size before and after cleaning.
/// brew and pip report the directory their clean empties.
fn measure_dir(manager: Manager, reported: &str) -> String {
    if manager == Manager::Npm {
        let cache = std::path::Path::new(reported).join("_cacache");
        if cache.is_dir() {
            return cache.to_string_lossy().into_owned();
        }
    }
    reported.to_string()
}

/// Measure one directory again right after a clean. Best effort: the clean
/// already succeeded, so a failure here only leaves the row marked stale.
fn measure_again(reader: &mut impl Read, writer: &mut impl Write, dir: &str) -> Option<u64> {
    let (program, args) = size_command(dir);
    let argv: Vec<&str> = args.iter().map(String::as_str).collect();
    let reply = exec(reader, writer, program, &argv).ok()?;
    stdout_of(&reply).ok().and_then(parse_size)
}

/// The command that measures a directory, as (program, argv).
///
/// `du -sk` is on every Mac. Windows has no `du`, so PowerShell walks the
/// tree; it is slower but read-only and available on a clean install.
fn size_command(dir: &str) -> (&'static str, Vec<String>) {
    #[cfg(windows)]
    {
        let script = format!(
            "(Get-ChildItem -LiteralPath '{}' -Recurse -File -Force -ErrorAction SilentlyContinue | Measure-Object -Sum Length).Sum",
            dir.replace('\'', "''")
        );
        (
            "powershell",
            vec!["-NoProfile".to_string(), "-Command".to_string(), script],
        )
    }
    #[cfg(not(windows))]
    {
        ("du", vec!["-sk".to_string(), dir.to_string()])
    }
}

/// Whether a `shell.exec` error means "that path is not this program" rather
/// than "the command failed". The host refuses a missing program before it
/// prompts, so trying the next candidate costs nothing.
fn is_missing(error: &str) -> bool {
    error.contains("was not found")
}

/// Run the first of `candidates` that the host can find, and return its
/// answer.
///
/// The candidates are absolute paths first and the bare name last (see
/// `Manager::programs`): a Finder-launched app has no `/opt/homebrew/bin` on
/// its PATH, so the bare name alone would miss Homebrew on most Macs. The
/// returned reply is the raw `shell.exec` answer, because the callers differ
/// on what a non-zero exit means - `npm outdated` exits 1 when it *finds*
/// something, while an uninstall that exits 1 did not remove anything.
fn exec_where(
    reader: &mut impl Read,
    writer: &mut impl Write,
    candidates: &[&'static str],
    args: &[&str],
) -> Result<Value, String> {
    let mut last = String::new();
    for program in candidates {
        match exec(reader, writer, program, args) {
            Ok(reply) => return Ok(reply),
            Err(error) if is_missing(&error) => last = error,
            Err(error) => return Err(error),
        }
    }
    Err(format!(
        "未找到 {}（{}）",
        candidates.first().copied().unwrap_or(""),
        last
    ))
}

fn exec(
    reader: &mut impl Read,
    writer: &mut impl Write,
    program: &str,
    args: &[&str],
) -> Result<Value, String> {
    ask_host(
        reader,
        writer,
        "shell.exec",
        json!({ "program": program, "args": args }),
    )
}

/// One line from a failed command's stderr, for the status line.
fn failure_text(reply: &Value) -> String {
    let stderr = reply.get("stderr").and_then(Value::as_str).unwrap_or("");
    let stdout = reply.get("stdout").and_then(Value::as_str).unwrap_or("");
    let text = if stderr.trim().is_empty() {
        stdout
    } else {
        stderr
    };
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    if line.is_empty() {
        format!(
            "退出码 {}",
            reply.get("code").and_then(Value::as_i64).unwrap_or(-1)
        )
    } else {
        line.to_string()
    }
}

/// The stdout of a `shell.exec` answer. Exit codes are not a verdict here (see
/// `shell`); a timeout is.
fn stdout_of(reply: &Value) -> Result<&str, String> {
    if reply
        .get("timed_out")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Err("命令超时".to_string());
    }
    Ok(reply.get("stdout").and_then(Value::as_str).unwrap_or(""))
}

fn parse_brew(text: &str) -> Result<Vec<Pkg>, String> {
    let value: Value =
        serde_json::from_str(text.trim()).map_err(|error| format!("无法解析输出：{error}"))?;
    let mut pkgs = Vec::new();
    for formula in array_at(&value, "formulae") {
        let name = formula.get("name").and_then(Value::as_str).unwrap_or("");
        if name.is_empty() {
            continue;
        }
        let current = last_string(formula.get("installed_versions"));
        let latest = formula
            .get("current_version")
            .and_then(Value::as_str)
            .unwrap_or("?");
        pkgs.push(Pkg::new(
            Manager::Brew,
            name.to_string(),
            current,
            latest.to_string(),
            false,
        ));
    }
    for cask in array_at(&value, "casks") {
        let name = cask_name(cask);
        if name.is_empty() {
            continue;
        }
        let current = last_string(cask.get("installed_versions"));
        let latest = cask
            .get("current_version")
            .and_then(Value::as_str)
            .unwrap_or("?");
        pkgs.push(Pkg::new(
            Manager::Brew,
            name.clone(),
            current,
            latest.to_string(),
            true,
        ));
    }
    Ok(pkgs)
}

fn parse_npm(text: &str) -> Result<Vec<Pkg>, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed == "{}" {
        return Ok(Vec::new());
    }
    let value: Value =
        serde_json::from_str(trimmed).map_err(|error| format!("无法解析输出：{error}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "输出不是包名到版本的映射".to_string())?;
    let mut pkgs = Vec::new();
    for (name, info) in object {
        // npm includes error objects for a failed lookup; only entries with a
        // latest version are outdated packages.
        let Some(latest) = info.get("latest").and_then(Value::as_str) else {
            continue;
        };
        let current = info.get("current").and_then(Value::as_str).unwrap_or("?");
        pkgs.push(Pkg::new(
            Manager::Npm,
            name.clone(),
            current.to_string(),
            latest.to_string(),
            false,
        ));
    }
    Ok(pkgs)
}

fn parse_pip(text: &str) -> Result<Vec<Pkg>, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let value: Value =
        serde_json::from_str(trimmed).map_err(|error| format!("无法解析输出：{error}"))?;
    let items = value.as_array().ok_or_else(|| "输出不是数组".to_string())?;
    let mut pkgs = Vec::new();
    for item in items {
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            continue;
        };
        let current = item.get("version").and_then(Value::as_str).unwrap_or("?");
        let latest = item
            .get("latest_version")
            .and_then(Value::as_str)
            .unwrap_or("?");
        pkgs.push(Pkg::new(
            Manager::Pip,
            name.to_string(),
            current.to_string(),
            latest.to_string(),
            false,
        ));
    }
    Ok(pkgs)
}

fn array_at<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn last_string(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_array)
        .and_then(|items| items.last())
        .and_then(Value::as_str)
        .unwrap_or("?")
        .to_string()
}

/// Homebrew casks print `name` as a string in some versions and as a one
/// element array in others.
fn cask_name(cask: &Value) -> String {
    match cask.get("name") {
        Some(Value::String(name)) => name.clone(),
        Some(Value::Array(items)) => items
            .first()
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        _ => cask
            .get("token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    }
}

// ---------------------------------------------------------------------------
// Host calls
// ---------------------------------------------------------------------------

fn next_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn ask_host(
    reader: &mut impl Read,
    writer: &mut impl Write,
    capability: &str,
    args: Value,
) -> Result<Value, String> {
    let id = next_id();
    let request = json!({
        "id": id,
        "method": "host",
        "params": { "capability": capability, "args": args }
    });
    write_frame(writer, &request).map_err(|error| error.to_string())?;
    loop {
        let Some(value) = read_raw(reader).map_err(|error| error.to_string())? else {
            return Err("host closed the pipe".to_string());
        };
        if value.get("id").and_then(Value::as_u64) != Some(id) || value.get("method").is_some() {
            continue;
        }
        if let Some(error) = value.get("error") {
            return Err(error
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| error.to_string()));
        }
        return Ok(value.get("result").cloned().unwrap_or(Value::Null));
    }
}

/// Send several host calls before reading any answer. The host handles each
/// one on its own thread, so brew, npm and pip overlap instead of adding up:
/// the sequential scan took ~9 s, the pipeline is bounded by the slowest
/// manager (~5 s for `pip list --outdated`).
fn ask_host_many(
    reader: &mut impl Read,
    writer: &mut impl Write,
    calls: &[(&str, Value)],
) -> Vec<Result<Value, String>> {
    let ids: Vec<u64> = calls.iter().map(|_| next_id()).collect();
    for (id, (capability, args)) in ids.iter().zip(calls) {
        let request = json!({
            "id": id,
            "method": "host",
            "params": { "capability": capability, "args": args }
        });
        if let Err(error) = write_frame(writer, &request) {
            return calls.iter().map(|_| Err(error.to_string())).collect();
        }
    }
    let mut results: Vec<Option<Result<Value, String>>> = vec![None; calls.len()];
    let mut remaining = calls.len();
    while remaining > 0 {
        let value = match read_raw(reader) {
            Ok(Some(value)) => value,
            Ok(None) => break,
            Err(error) => {
                return calls.iter().map(|_| Err(error.to_string())).collect();
            }
        };
        // A request from the host (it carries `method`) is not an answer; a
        // window event cannot arrive while this event is being processed.
        let Some(id) = value.get("id").and_then(Value::as_u64) else {
            continue;
        };
        if value.get("method").is_some() {
            continue;
        }
        let Some(index) = ids.iter().position(|candidate| *candidate == id) else {
            continue;
        };
        let result = if let Some(error) = value.get("error") {
            Err(error
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| error.to_string()))
        } else {
            Ok(value.get("result").cloned().unwrap_or(Value::Null))
        };
        results[index] = Some(result);
        remaining -= 1;
    }
    results
        .into_iter()
        .map(|result| result.unwrap_or_else(|| Err("host closed the pipe".to_string())))
        .collect()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brew_formulae_and_casks_are_both_listed() {
        let json = r#"{
          "formulae": [
            {"name":"jq","installed_versions":["1.7.1"],"current_version":"1.8.0"},
            {"name":"fd","installed_versions":["10.1.0"],"current_version":"10.2.0"}
          ],
          "casks": [
            {"name":"raycast","installed_versions":["1.0"],"current_version":"1.1"}
          ]
        }"#;
        let pkgs = parse_brew(json).unwrap();
        assert_eq!(pkgs.len(), 3);
        assert_eq!(pkgs[0].name, "jq");
        assert_eq!(pkgs[0].current, "1.7.1");
        assert_eq!(pkgs[0].latest, "1.8.0");
        assert_eq!(pkgs[0].command, "brew upgrade jq");
        assert_eq!(pkgs[2].command, "brew upgrade --cask raycast");
    }

    #[test]
    fn brew_cask_names_accept_a_one_element_array() {
        let json = r#"{"formulae":[],"casks":[{"name":["iterm2"],"installed_versions":["3.5"],"current_version":"3.6"}]}"#;
        let pkgs = parse_brew(json).unwrap();
        assert_eq!(pkgs[0].name, "iterm2");
        assert_eq!(pkgs[0].command, "brew upgrade --cask iterm2");
    }

    #[test]
    fn npm_outdated_is_a_name_to_version_map() {
        let json = r#"{"typescript":{"current":"5.4.0","wanted":"5.6.0","latest":"5.6.0"}}"#;
        let pkgs = parse_npm(json).unwrap();
        assert_eq!(pkgs.len(), 1);
        assert_eq!(pkgs[0].command, "npm install -g typescript@latest");
    }

    #[test]
    fn npm_empty_and_error_entries_are_skipped() {
        assert!(parse_npm("").unwrap().is_empty());
        assert!(parse_npm("{}").unwrap().is_empty());
        let json = r#"{"problem":{"error":{"code":"E404"}}}"#;
        assert!(parse_npm(json).unwrap().is_empty());
    }

    #[test]
    fn pip_outdated_is_an_array() {
        let json = r#"[{"name":"requests","version":"2.31.0","latest_version":"2.32.0"}]"#;
        let pkgs = parse_pip(json).unwrap();
        assert_eq!(pkgs.len(), 1);
        assert_eq!(pkgs[0].current, "2.31.0");
        assert_eq!(pkgs[0].command, "pip3 install -U requests");
    }

    #[test]
    fn a_bad_payload_is_an_error_not_an_empty_list() {
        // An unparseable answer must not read as "everything is up to date".
        let error = Manager::Npm.parse("not json").unwrap_err();
        assert!(error.contains("无法解析"), "{error}");
    }

    #[test]
    fn row_ids_are_stable_and_distinct_per_manager() {
        let jq = Pkg::new(Manager::Brew, "jq".into(), "1".into(), "2".into(), false);
        let same = jq.clone();
        let mut other = jq.clone();
        other.manager = Manager::Npm;
        assert_eq!(row_id(&jq), row_id(&same));
        assert_ne!(row_id(&jq), row_id(&other));
    }

    #[test]
    fn uninstall_commands_match_each_manager() {
        let formula = Pkg::new(Manager::Brew, "xz".into(), "1".into(), "2".into(), false);
        assert_eq!(formula.uninstall_args(), ["uninstall", "xz"]);
        let cask = Pkg::new(
            Manager::Brew,
            "raycast".into(),
            "1".into(),
            "2".into(),
            true,
        );
        assert_eq!(cask.uninstall_args(), ["uninstall", "--cask", "raycast"]);
        let npm = Pkg::new(
            Manager::Npm,
            "typescript".into(),
            "1".into(),
            "2".into(),
            false,
        );
        assert_eq!(npm.uninstall_args(), ["uninstall", "-g", "typescript"]);
        let pip = Pkg::new(
            Manager::Pip,
            "requests".into(),
            "1".into(),
            "2".into(),
            false,
        );
        // `-y` matters: the host runs commands with stdin closed.
        assert_eq!(pip.uninstall_args(), ["uninstall", "-y", "requests"]);
    }

    #[test]
    fn a_cache_without_cask_still_loads() {
        // A cache written by 0.1.x has no `cask`; loading it must not fail.
        let old = r#"{
          "pkgs": [{
            "manager": "Brew",
            "name": "xz",
            "current": "5.4",
            "latest": "5.6",
            "command": "brew upgrade xz"
          }],
          "notes": [],
          "summary": "1 个可升级"
        }"#;
        let cache: Cache = serde_json::from_str(old).unwrap();
        assert_eq!(cache.pkgs.len(), 1);
        assert!(!cache.pkgs[0].cask);
    }

    #[test]
    fn a_missing_program_is_not_a_failed_command() {
        assert!(is_missing("/opt/homebrew/bin/brew was not found"));
        assert!(!is_missing("brew：命令超时"));
    }

    #[test]
    fn resolve_prefers_the_absolute_path_that_exists() {
        // A bare-only list (Windows) has nothing to check on disk.
        assert_eq!(resolve(&["brew"]), Some("brew"));
        // On this Mac the absolute Homebrew path exists; on a Mac without it
        // the function must not fall back to a name that is not on PATH.
        let programs = Manager::Brew.programs();
        let resolved = resolve(programs);
        if std::path::Path::new("/opt/homebrew/bin/brew").is_file() {
            assert_eq!(resolved, Some("/opt/homebrew/bin/brew"));
        } else if std::path::Path::new("/usr/local/bin/brew").is_file() {
            assert_eq!(resolved, Some("/usr/local/bin/brew"));
        }
    }

    #[test]
    fn cache_commands_match_each_manager() {
        // Plain `brew cleanup` keeps the current version of every installed
        // formula, so a cache full of bottles barely shrinks; `--prune=all`
        // is what actually empties it. Installed packages are still untouched.
        assert_eq!(Manager::Brew.clean_args(), ["cleanup", "--prune=all"]);
        assert_eq!(Manager::Brew.clean_text(), "brew cleanup --prune=all");
        assert!(Manager::Brew.clean_note().contains("重新下载"));
        // npm 7+ refuses `cache clean` without --force.
        assert_eq!(Manager::Npm.clean_args(), ["cache", "clean", "--force"]);
        assert_eq!(Manager::Npm.clean_text(), "npm cache clean --force");
        assert_eq!(Manager::Pip.clean_args(), ["cache", "purge"]);
        assert_eq!(Manager::Pip.clean_text(), "pip3 cache purge");
        assert_eq!(Manager::Brew.cache_dir_args(), ["--cache"]);
        assert_eq!(Manager::Npm.cache_dir_args(), ["config", "get", "cache"]);
        assert_eq!(Manager::Pip.cache_dir_args(), ["cache", "dir"]);
    }

    #[test]
    fn human_bytes_keeps_one_decimal_for_gigabytes() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(999), "999 B");
        assert_eq!(human_bytes(12 * 1024), "12 KB");
        assert_eq!(human_bytes(512 * 1024 * 1024), "512 MB");
        assert_eq!(
            human_bytes(4 * 1024 * 1024 * 1024 + 300 * 1024 * 1024),
            "4.3 GB"
        );
    }

    #[test]
    fn parse_size_reads_du_kilobytes_and_bare_bytes() {
        // `du -sk` output, with the path after a tab.
        assert_eq!(
            parse_size("1234\t/opt/homebrew/Cellar\n"),
            Some(1234 * 1024)
        );
        // PowerShell prints a bare byte count.
        assert_eq!(parse_size("1234"), Some(1234));
        assert_eq!(parse_size("  "), None);
        assert_eq!(parse_size("not a number"), None);
    }

    #[test]
    fn the_mode_chips_switch_mode_and_clear_the_manager_filter() {
        let mut app = App::default();
        app.apply_filter("brew");
        assert_eq!(app.filter, "brew");
        assert_eq!(app.mode, Mode::Updates);
        app.apply_filter("caches");
        assert_eq!(app.mode, Mode::Caches);
        assert!(
            app.filter.is_empty(),
            "a manager filter is meaningless here"
        );
        app.apply_filter("pip");
        assert_eq!(
            app.mode,
            Mode::Caches,
            "a manager chip does not switch back"
        );
        assert_eq!(app.filter, "pip");
        app.apply_filter("updates");
        assert_eq!(app.mode, Mode::Updates);
        assert!(app.filter.is_empty());
    }

    #[test]
    fn mode_chips_ask_for_their_own_row() {
        // Without the group the host draws them among the filter chips, which
        // is what made the bar change length between modes.
        let chips = App::default().chips();
        assert_eq!(chips.len(), 2);
        for chip in &chips {
            assert_eq!(chip["group"], "mode", "{chip}");
        }
    }

    #[test]
    fn cache_row_ids_are_stable_and_distinct() {
        assert_eq!(cache_row_id(Manager::Brew), cache_row_id(Manager::Brew));
        assert_ne!(cache_row_id(Manager::Brew), cache_row_id(Manager::Npm));
        // A cache row and a package row never collide for the same name.
        let pkg = Pkg::new(Manager::Brew, "cache".into(), "1".into(), "2".into(), false);
        assert_ne!(cache_row_id(Manager::Brew), row_id(&pkg));
    }

    #[test]
    fn a_cache_report_without_optional_fields_still_loads() {
        let old = r#"{
          "caches": [{"manager": "Brew", "dir": "/opt/homebrew/Cellar"}],
          "notes": [],
          "summary": "1 个缓存"
        }"#;
        let report: CacheReport = serde_json::from_str(old).unwrap();
        assert_eq!(report.caches.len(), 1);
        assert_eq!(report.caches[0].bytes, None);
        assert!(!report.caches[0].cleaned);
        assert_eq!(report.caches[0].subtitle(), "大小未知");
    }

    #[test]
    fn a_cleaned_row_shows_the_drop_until_the_next_scan() {
        let mut cache = ManagerCache {
            manager: Manager::Brew,
            dir: "/opt/homebrew/Cellar".into(),
            bytes: Some(820 * 1024 * 1024),
            cleaned: false,
            before: None,
        };
        assert_eq!(cache.subtitle(), "820 MB");
        // Clean succeeded and was measured again: the row shows before → after.
        cache.before = Some(820 * 1024 * 1024);
        cache.bytes = Some(12 * 1024 * 1024);
        assert_eq!(cache.subtitle(), "820 MB → 12 MB（已清理）");
        // Clean succeeded but the second measurement did not: say it is stale
        // and keep the old size for context, rather than showing it as current.
        cache.cleaned = true;
        assert_eq!(
            cache.subtitle(),
            "刚刚清理（清理前 820 MB）· 点「重新检查」重新测量"
        );
        // A fresh scan builds a row with no `before`, so the arrow disappears.
        cache.cleaned = false;
        cache.before = None;
        cache.bytes = Some(11 * 1024 * 1024);
        assert_eq!(cache.subtitle(), "11 MB");
    }

    #[test]
    fn npm_is_measured_at_the_cacache_directory_it_actually_cleans() {
        let root = std::env::temp_dir().join(format!("flint-deps-measure-{}", std::process::id()));
        let cache = root.join("_cacache");
        std::fs::create_dir_all(&cache).unwrap();
        let reported = root.to_string_lossy().into_owned();
        // `npm cache clean` only removes _cacache; measuring the parent would
        // show the same size before and after.
        assert_eq!(
            measure_dir(Manager::Npm, &reported),
            cache.to_string_lossy()
        );
        assert_eq!(measure_dir(Manager::Brew, &reported), reported);
        // No _cacache yet: keep what the manager reported.
        std::fs::remove_dir_all(&cache).unwrap();
        assert_eq!(measure_dir(Manager::Npm, &reported), reported);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn failure_text_prefers_the_first_stderr_line() {
        let reply = json!({ "code": 1, "stdout": "", "stderr": "Error: No such keg: /opt/homebrew/Cellar/xz\n" });
        assert_eq!(
            failure_text(&reply),
            "Error: No such keg: /opt/homebrew/Cellar/xz"
        );
        let empty = json!({ "code": 2, "stdout": "", "stderr": "" });
        assert_eq!(failure_text(&empty), "退出码 2");
    }
}
