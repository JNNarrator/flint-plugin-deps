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
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Pkg {
    manager: Manager,
    name: String,
    current: String,
    latest: String,
    command: String,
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

#[derive(Debug, Default)]
struct App {
    pkgs: Vec<Pkg>,
    /// Per-manager failures ("brew 未安装", "npm 超时"). They stay on screen:
    /// a check that silently skipped pip looks like "pip is up to date".
    notes: Vec<String>,
    query: String,
    /// The active manager filter: empty means all.
    filter: String,
    status: Option<String>,
    scanned_at: Option<Instant>,
    window: Option<u64>,
    /// Any scan has finished this process: opening the window may now show
    /// cached rows instead of an empty page.
    scanned: bool,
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
        ];
        if !ALIASES
            .iter()
            .any(|alias| alias.contains(&needle) || needle.contains(alias))
        {
            return Vec::new();
        }
        let exact = ALIASES.iter().any(|alias| *alias == needle);
        let subtitle = if self.scanned {
            format!(
                "{} 个可升级 · 点开重新检查",
                self.pkgs.len()
            )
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
        let cached = if self.scanned {
            None
        } else {
            self.load_cache(reader, writer)
        };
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
            (Some(_), "scan") => self.scan(reader, writer),
            (Some(id), "copy") => self.copy_command(reader, writer, id),
            (Some(id), _) => self.copy_command(reader, writer, id),
            (None, "scan") => self.scan(reader, writer),
            (None, "copy_all") => self.copy_all(reader, writer),
            (None, "notice") => self.status = None,
            (None, other) if other.starts_with("filter:") => {
                // The chip id carries the filter, so the view can be rebuilt
                // without any extra per-chip state.
                self.filter = other["filter:".len()..].to_string();
                self.status = None;
            }
            _ => {}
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
            let covered = batch.iter().filter(|(candidate, _)| *candidate == manager).count();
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
                    Err(error) if error.contains("was not found") => continue,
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
        self.status = Some(summary.clone());
        // Keep the result for the next open (including after a restart): the
        // scan is a network query and cannot run inside open_window's budget.
        let cache = Cache {
            pkgs: self.pkgs.clone(),
            notes: self.notes.clone(),
            summary,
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

    fn count(&self, manager: Manager) -> usize {
        self.pkgs.iter().filter(|pkg| pkg.manager == manager).count()
    }

    fn copy_command(&mut self, reader: &mut impl Read, writer: &mut impl Write, id: u64) {
        let Some(pkg) = self.pkgs.iter().find(|pkg| row_id(pkg) == id) else {
            self.status = Some("这条记录已经过期，点「重新检查」".to_string());
            return;
        };
        let command = pkg.command.clone();
        match ask_host(reader, writer, "clipboard.write", json!({ "text": command })) {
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

    fn build_view(&self) -> Value {
        let needle = self.query.trim().to_lowercase();
        let filter = self.filter.as_str();
        let mut items: Vec<Value> = self
            .pkgs
            .iter()
            .filter(|pkg| filter.is_empty() || filter == pkg.manager.label())
            .filter(|pkg| {
                needle.is_empty()
                    || pkg.name.to_lowercase().contains(&needle)
                    || pkg.manager.label().contains(&needle)
                    || pkg.current.contains(&needle)
                    || pkg.latest.contains(&needle)
            })
            .take(100)
            .map(pkg_item)
            .collect();
        // Before the first check the list is empty and the only useful action
        // is the scan. Make it a row, not just a chip at the end of the bar.
        if !self.scanned {
            items.insert(
                0,
                json!({
                    "id": 1,
                    "title": "检查可升级的包",
                    "subtitle": "brew · npm · pip",
                    "icon": { "kind": "symbol", "name": "package" },
                    "actions": [
                        { "id": "scan", "title": "检查", "kind": "custom", "primary": true },
                        { "id": "scan", "title": "检查", "kind": "custom", "primary": false }
                    ],
                    "source": PLUGIN_ID
                }),
            );
        }

        let mut actions = vec![json!({
            "id": "scan",
            "title": if self.scanned { "重新检查" } else { "检查" },
            "kind": "custom",
            "primary": false
        })];
        if !self.pkgs.is_empty() {
            actions.push(json!({
                "id": "copy_all",
                "title": "复制全部命令",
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

        // Empty filters ("全部 0 / brew 0 …") read as "nothing to upgrade"
        // rather than "not checked yet", so they only appear after a scan.
        let filters: Vec<Value> = if self.scanned {
            vec![
                json!({ "id": "filter:", "label": "全部", "selected": filter.is_empty(), "count": self.pkgs.len() }),
                json!({ "id": "filter:brew", "label": "brew", "selected": filter == "brew", "count": self.count(Manager::Brew) }),
                json!({ "id": "filter:npm", "label": "npm", "selected": filter == "npm", "count": self.count(Manager::Npm) }),
                json!({ "id": "filter:pip", "label": "pip", "selected": filter == "pip", "count": self.count(Manager::Pip) }),
            ]
        } else {
            Vec::new()
        };
        json!({
            "List": {
                "items": items,
                "filters": filters,
                "actions": actions
            }
        })
    }
}

fn pkg_item(pkg: &Pkg) -> Value {
    json!({
        "id": row_id(pkg),
        "title": pkg.name,
        "caption": pkg.manager.label(),
        "subtitle": format!("{} → {}", pkg.current, pkg.latest),
        "icon": { "kind": "symbol", "name": "package" },
        "actions": [
            { "id": "copy", "title": "复制命令", "kind": "custom", "primary": true },
            { "id": "copy", "title": "复制", "kind": "custom", "primary": false }
        ],
        "source": PLUGIN_ID
    })
}

/// A stable id for one package row. The launcher only routes u64 ids back, and
/// a package is identified by manager + name; a hash keeps it stable across
/// rescans so a click cannot land on a different package after a refresh.
fn row_id(pkg: &Pkg) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    pkg.manager.label().hash(&mut hasher);
    pkg.name.hash(&mut hasher);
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
    let mut last = String::new();
    for program in &manager.programs()[skip..] {
        match shell(reader, writer, program, manager.args()) {
            Ok(stdout) => {
                return manager
                    .parse(&stdout)
                    .map_err(|error| format!("{}：{error}", manager.label()));
            }
            // The host refuses a missing program before it prompts, so trying
            // the next candidate costs nothing and covers Homebrew on both
            // architectures plus a bare name on PATH.
            Err(error) if error.contains("was not found") => last = error,
            Err(error) => return Err(format!("{}：{error}", manager.label())),
        }
    }
    Err(format!("{} 未安装（{}）", manager.label(), last))
}

/// Run one read-only command. Exit codes are deliberately not treated as
/// failure: `npm outdated` and `pip list --outdated` exit 1 when they *find*
/// something, which is the normal answer here.
fn shell(
    reader: &mut impl Read,
    writer: &mut impl Write,
    program: &str,
    args: &[&str],
) -> Result<String, String> {
    let reply = ask_host(
        reader,
        writer,
        "shell.exec",
        json!({ "program": program, "args": args }),
    )?;
    Ok(stdout_of(&reply)?.to_string())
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
        pkgs.push(Pkg {
            manager: Manager::Brew,
            name: name.to_string(),
            current,
            latest: latest.to_string(),
            command: Manager::Brew.upgrade(name, false),
        });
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
        pkgs.push(Pkg {
            manager: Manager::Brew,
            name: name.clone(),
            current,
            latest: latest.to_string(),
            command: Manager::Brew.upgrade(&name, true),
        });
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
        let current = info
            .get("current")
            .and_then(Value::as_str)
            .unwrap_or("?");
        pkgs.push(Pkg {
            manager: Manager::Npm,
            name: name.clone(),
            current: current.to_string(),
            latest: latest.to_string(),
            command: Manager::Npm.upgrade(name, false),
        });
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
    let items = value
        .as_array()
        .ok_or_else(|| "输出不是数组".to_string())?;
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
        pkgs.push(Pkg {
            manager: Manager::Pip,
            name: name.to_string(),
            current: current.to_string(),
            latest: latest.to_string(),
            command: Manager::Pip.upgrade(name, false),
        });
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
        let jq = Pkg {
            manager: Manager::Brew,
            name: "jq".into(),
            current: "1".into(),
            latest: "2".into(),
            command: "brew upgrade jq".into(),
        };
        let same = jq.clone();
        let mut other = jq.clone();
        other.manager = Manager::Npm;
        assert_eq!(row_id(&jq), row_id(&same));
        assert_ne!(row_id(&jq), row_id(&other));
    }
}
