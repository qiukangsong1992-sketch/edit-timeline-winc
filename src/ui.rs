mod settings;
mod status;
mod tree;

use crate::retention::{self, Limits, Scope};
use settings::{Confirmation, Settings};
use status::{Probe, Status};

use crate::{config, history, workspace};
use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Local};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::{
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
    sync::mpsc::{self, Sender},
};

fn receive(reader: &mut impl BufRead) -> Result<Option<Value>> {
    let mut length = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        if line.trim().is_empty() {
            break;
        }
        if let Some((name, n)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("Content-Length") {
                length = Some(n.trim().parse::<usize>()?);
            }
        }
    }
    let n = length.context("缺少消息长度")?;
    ensure!(n <= 16 * 1024 * 1024, "消息过大");
    let mut data = vec![0; n];
    reader.read_exact(&mut data)?;
    Ok(Some(serde_json::from_slice(&data)?))
}

fn send(method: &str, params: Value, id: Option<u64>) -> Result<()> {
    send_with_limit(method, params, id, 1024 * 1024)
}

fn send_with_limit(method: &str, params: Value, id: Option<u64>, limit: usize) -> Result<()> {
    let mut value = json!({"jsonrpc":"2.0","method":method,"params":params});
    if let Some(id) = id {
        value["id"] = json!(id);
    }
    let body = serde_json::to_vec(&value)?;
    ensure!(
        body.len() <= limit,
        "内容超过 Winc 单次消息上限，无法显示完整内容"
    );
    let mut out = io::stdout().lock();
    write!(out, "Content-Length: {}\r\n\r\n", body.len())?;
    out.write_all(&body)?;
    out.flush()?;
    Ok(())
}

fn button(id: &str, label: &str) -> Value {
    json!({"type":"button","id":id,"text":label})
}
fn muted(label: &str) -> Value {
    json!({"type":"text","text":label,"muted":true})
}
fn row(children: Vec<Value>) -> Value {
    json!({"type":"box","direction":"row","children":children})
}
fn brief(s: &str, len: usize) -> String {
    let mut text = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((end, _)) = text.char_indices().nth(len) {
        text.truncate(end);
        text.push('…');
    }
    text
}

struct Project {
    root: PathBuf,
    dir: PathBuf,
    db: Connection,
    _watch: RecommendedWatcher,
    _window: std::fs::File,
}

impl Project {
    fn open(path: &str, tx: Sender<Value>) -> Result<Self> {
        let root = Path::new(path).canonicalize()?;
        let dir = workspace(&root)?;
        let db = history::open(&dir)?;
        let window = crate::hold_project(&dir)?;
        // 只监听本插件的更新信号，空闲时不轮询项目和数据库。
        let shared = crate::data_dir()?.join("updated");
        let mut watch =
            notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
                if let Ok(event) = result {
                    if event.paths.iter().any(|path| {
                        if path == &shared {
                            // Windows 可能在创建或截断文件时就发出通知，等写入进程号再刷新其他窗口。
                            return std::fs::read_to_string(path)
                                .ok()
                                .and_then(|pid| pid.parse::<u32>().ok())
                                .is_some_and(|pid| pid != std::process::id());
                        }
                        path.ends_with("updated")
                    }) {
                        let _ = tx.send(json!({"method":"refresh"}));
                    }
                }
            })?;
        watch.watch(&dir, RecursiveMode::NonRecursive)?;
        watch.watch(&crate::data_dir()?, RecursiveMode::NonRecursive)?;
        Ok(Self {
            root,
            dir,
            db,
            _watch: watch,
            _window: window,
        })
    }
}

#[derive(Default)]
struct View {
    project: Option<Project>,
    page: Option<Value>,
    turns: Vec<history::Turn>,
    query: String,
    manual_scroll: bool,
    render_limit: Option<usize>,
    reveal_request: Option<u64>,
    tree: tree::Tree,
    probe: Probe,
    show_guide: bool,
    // 设置的展开状态与恢复确认分开，刷新记录时保留用户的选择。
    settings: Option<Settings>,
    clearing: bool,
    request: u64,
}

fn notify_windows() -> Result<()> {
    std::fs::write(
        crate::data_dir()?.join("updated"),
        std::process::id().to_string(),
    )?;
    Ok(())
}

impl View {
    fn render(&mut self, tx: &Sender<Value>) -> Result<()> {
        let Some(page) = &self.page else {
            return Ok(());
        };
        let mut nodes = vec![];
        if let Some(p) = &self.project {
            let count = history::count(&p.db)?;
            if self.settings.is_some() {
                self.turns.clear();
            }
            let global = config::global_dir()?.join("enabled").is_file();
            let local = p.dir.join("enabled").is_file();
            let excluded = config::exclusions()?;
            let blocked = config::blocked(&p.root, &excluded);
            let enabled = (global || local) && !blocked;
            let configured = config::setup();
            let installed = matches!(configured, Ok(config::Setup::Ready));
            let legacy = matches!(configured, Ok(config::Setup::Legacy));
            let active = enabled && installed;
            if !active {
                self.probe = Probe::default();
            }
            let status = if blocked {
                Status::Excluded
            } else if legacy {
                Status::Legacy
            } else if configured.is_err() || (enabled && !installed) {
                Status::Invalid
            } else if !enabled {
                Status::Off
            } else {
                self.probe.check(&p.root, tx)
            };
            let label = status.label();
            let info = status::notice(status, active, self.show_guide);
            if let Some(panel) = &self.settings {
                let mut controls = vec![json!({
                    "type":"checkbox","id":"global","label":"自动采集所有项目",
                    "value":global,
                    "tooltip":if global {"关闭全局采集，保留单独开启的项目"} else {"一键配置所有项目"}
                })];
                if blocked {
                    if excluded.contains(&crate::project_id(&p.root)) {
                        controls.push(button("include", "取消排除本项目"));
                    } else {
                        controls.push(muted("父项目已排除，请在父项目中取消排除。"));
                    }
                } else {
                    let mut local_actions = vec![];
                    if local {
                        local_actions.push(button(
                            "disable",
                            if global {
                                "取消单独开启"
                            } else {
                                "停用本项目采集"
                            },
                        ));
                    }
                    local_actions.push(button("exclude", "排除本项目"));
                    controls.push(row(local_actions));
                }
                if panel.confirm == Some(Confirmation::RemoveHooks) {
                    controls.push(json!({
                        "type":"text", "tone":"warning",
                        "text":"移除本插件的 MCP 和 Hook，停止所有项目采集？保留历史快照和其他插件的配置。"
                    }));
                    controls.push(row(vec![
                        button("cancel-remove", "取消"),
                        button("confirm-remove", "确认移除"),
                    ]));
                } else {
                    let mut actions = vec![];
                    // 配置按钮沿用已选的采集范围，不自动扩大到所有项目。
                    if global || !blocked {
                        let id = if global { "repair" } else { "install" };
                        let text = if installed && (global || local) {
                            "重新配置 MCP"
                        } else {
                            "启用 MCP"
                        };
                        actions.push(button(id, text));
                    }
                    actions.push(button("remove-hooks", "移除 MCP 和 Hook"));
                    controls.push(row(actions));
                }
                nodes = panel.render(p, info, count, controls, self.clearing);
            } else {
                let toolbar = row(vec![
                    // 横排里的输入框默认只有 200 像素。外层容器让它填满两个图标左侧的空间。
                    json!({
                        "type":"box", "children":[{
                            "type":"input", "id":"query", "value":self.query,
                            "placeholder":"搜索提示词或路径"
                        }]
                    }),
                    json!({
                        "type":"button","id":"reload","icon":"winc:refresh","compact":true,
                        "subtle":true, "text":"刷新","tooltip":format!("刷新时间线并重新检测 Hook · {count} 条记录")
                    }),
                    json!({
                        "type":"button","id":"settings","icon":"winc:settings","compact":true,
                        "subtle":true, "text":"设置","tooltip":format!("设置 · {label}")
                    }),
                ]);
                nodes.push(json!({"type":"box", "gap":4, "children":[toolbar, info]}));
                if !blocked && global && !installed {
                    nodes.push(button("repair", "为全局采集配置 MCP"));
                } else if !blocked && !active {
                    nodes.push(muted("仅记录本项目，提示词和文件快照保存在本机。"));
                    nodes.push(button("install", "为本项目配置 MCP"));
                }
                // 多读一条判断是否还有记录。更早的回合不参与本次渲染或行数统计。
                let window = &mut self.tree.window;
                self.turns = history::list_range(&p.db, &self.query, window.start, window.len + 1)?;
                if self.turns.is_empty() && window.start != 0 {
                    // 另一个窗口清理历史后，原来的位置可能已经不存在。
                    *window = tree::Window::default();
                    self.turns = history::list_range(&p.db, &self.query, 0, window.len + 1)?;
                }
                window.more = self.turns.len() > window.len;
                self.turns.truncate(window.len);
                if self.turns.is_empty() {
                    self.tree = tree::Tree::default();
                    nodes.push(muted(if count == 0 {
                        "暂无记录"
                    } else {
                        "没有匹配的记录"
                    }));
                } else {
                    if window.start > 0 {
                        nodes.push(button("newer", "载入较新记录"));
                    }
                    let visible: Vec<_> = self.turns.iter().collect();
                    nodes.push(self.tree.render(&p.db, &visible)?);
                    if self.manual_scroll && self.tree.window.more {
                        nodes.push(button("older", "载入更早记录"));
                    }
                }
            }
        } else {
            nodes.push(muted("请先在 Winc 中打开本机项目文件夹。"));
        }
        send_with_limit(
            "winc/render",
            json!({"page":page["page"],"tab":page["tab"],"nodes":nodes}),
            None,
            self.render_limit.unwrap_or(1024 * 1024),
        )
    }

    fn click(&mut self, id: &str, item: &str, tx: Sender<Value>) -> Result<()> {
        let Some(p) = &mut self.project else {
            return Ok(());
        };
        let pending = self.tree.confirming.take();
        let confirmation = self
            .settings
            .as_mut()
            .and_then(|panel| panel.confirm.take());
        match id {
            "agents-guide" => self.show_guide = !self.show_guide,
            "check-hooks" | "reload" => self.probe.retry(),
            "settings" => {
                self.settings = if self.settings.is_some() {
                    None
                } else {
                    Some(Settings::open()?)
                };
            }
            "save-limits" => {
                if let Some(panel) = &mut self.settings {
                    panel.save()?;
                    notify_windows()?;
                }
            }
            "remove-hooks" => {
                if let Some(panel) = &mut self.settings {
                    panel.confirm = Some(Confirmation::RemoveHooks);
                }
            }
            "confirm-remove" if confirmation == Some(Confirmation::RemoveHooks) => {
                config::uninstall()?;
                notify_windows()?;
                send(
                    "winc/notify",
                    json!({"message":"已移除本插件的 MCP 和 Hook。请重启 Codex，在 /hooks 核对其他命令的信任状态。"}),
                    None,
                )?;
            }
            "clear-current" | "clear-all" if !self.clearing => {
                if let Some(panel) = &mut self.settings {
                    panel.confirm = Some(Confirmation::Clear(if id == "clear-all" {
                        Scope::All
                    } else {
                        Scope::Current
                    }));
                }
            }
            "confirm-current" | "confirm-all" if !self.clearing => {
                let scope = if id == "confirm-all" {
                    Scope::All
                } else {
                    Scope::Current
                };
                if confirmation == Some(Confirmation::Clear(scope)) {
                    let base = crate::data_dir()?;
                    let current = p.dir.clone();
                    self.clearing = true;
                    self.tree = tree::Tree::default();
                    let tx = tx.clone();
                    // 回收多个 SQLite 库的空间可能需要几秒。工作线程只持有确认时的项目目录。
                    std::thread::spawn(move || {
                        let message = retention::clear(&base, &current, scope)
                            .unwrap_or_else(|e| format!("清理未完成 · {e:#}"));
                        let _ = tx.send(json!({"method":"cleared","message":message}));
                    });
                }
            }
            "include" | "exclude" => {
                config::set_excluded(&p.root, id == "exclude")?;
                notify_windows()?;
            }
            "install" | "disable" | "global" | "repair" => {
                let global = config::global_dir()?;
                let all = matches!(id, "global" | "repair");
                let install = match id {
                    "global" => !global.join("enabled").is_file(),
                    "disable" => false,
                    _ => true,
                };
                config::configure(if all { &global } else { &p.dir }, install)?;
                self.probe = Probe::default();
                notify_windows()?;
                let notice = if install {
                    "已配置 MCP。请重启 Codex，在 /hooks 核对并信任本插件的三项 Hook。"
                } else if !all && global.join("enabled").is_file() {
                    "已取消单独开启，当前仍按全局设置采集"
                } else if all {
                    "已关闭全局采集，保留单独开启的项目"
                } else {
                    "已停用本项目采集，历史记录已保留"
                };
                send("winc/notify", json!({"message":notice}), None)?;
            }
            "older" if self.tree.window.more => self.tree.window.older(),
            "newer" => self.tree.window.newer(),
            _ if id.starts_with("later:") || id.starts_with("earlier:") => {
                self.tree.switch_files(id);
            }
            _ if id.starts_with("row:") || id.starts_with("diff:") => {
                // 原生树发 item，行尾的增删行数直接带文件标识。两条入口共用同一份只读快照。
                let key = id.strip_prefix("diff:").unwrap_or(item);
                let Some(tree::Target {
                    turn: turn_id,
                    file: Some(path),
                }) = self.tree.target(key)
                else {
                    return Ok(());
                };
                let turn = self
                    .turns
                    .iter()
                    .find(|t| t.id == *turn_id)
                    .context("请重新选择记录")?;
                let change = &turn.files[path];
                let left = history::text(&p.db, &change.before)?;
                let right = history::text(&p.db, &change.after)?;
                let stamp = DateTime::from_timestamp_millis(turn.time)
                    .context("时间无效")?
                    .with_timezone(&Local);
                let name = tree::diff_name(path);
                self.request += 1;
                send(
                    "winc/showDiff",
                    json!({
                        "id":key, "title":format!("{} · {name}",stamp.format("%m-%d %H:%M:%S")),
                        "left":{"title":format!("修改前 / {name}"),"text":left},
                        "right":{"title":format!("修改后 / {name}"),"text":right}
                    }),
                    Some(self.request),
                )?;
                if self.tree.selected == key && pending.is_none() {
                    return Ok(());
                }
                self.tree.selected = key.to_owned();
            }
            _ if id.starts_with("restore:") => {
                let key = &id["restore:".len()..];
                if self.tree.target(key).is_some() {
                    self.tree.selected = key.to_owned();
                    self.tree.confirming = Some(key.to_owned());
                }
            }
            _ if id.starts_with("yes:") => {
                // 确认按钮绑定到原行，过期点击不能用于刚选中的另一份文件或整个回合。
                let key = &id["yes:".len()..];
                if pending.as_deref() == Some(key) {
                    let target = self.tree.target(key).context("请重新选择记录")?;
                    let turn = self
                        .turns
                        .iter()
                        .find(|t| t.id == target.turn)
                        .context("请重新选择记录")?;
                    let message = history::restore(
                        &mut p.db,
                        &p.root,
                        turn,
                        target.file.as_deref(),
                        Limits::load(&crate::data_dir()?)?,
                    )?;
                    send("winc/notify", json!({"message":message}), None)?;
                }
            }
            _ => {}
        }
        self.render(&tx)
    }

    fn handle(&mut self, msg: Value, tx: Sender<Value>) -> Result<()> {
        if self.reveal_request.is_some() && msg["id"].as_u64() == self.reveal_request {
            self.reveal_request = None;
            if msg.get("error").is_some() && self.tree.window.waiting_for_scroll {
                // 侧栏没有焦点时 Winc 可能拒绝定位，回到原范围，避免跳过记录。
                self.tree.window.newer();
                self.manual_scroll = true;
                return self.render(&tx);
            }
            return Ok(());
        }
        if let Some(error) = msg["error"]["message"].as_str() {
            return send("winc/notify", json!({"message":error}), None);
        }
        let args = &msg["params"];
        match msg["method"].as_str().unwrap_or_default() {
            "winc/initialize" | "winc/workspaceChanged" => {
                let page = self.page.take();
                // 老版本若明确列出的事件中没有滚动通知，仍要能访问更早的记录。
                let manual_scroll = args["capabilities"]["events"]
                    .as_array()
                    .map(|events| !events.iter().any(|event| event == "winc/scrolled"))
                    .unwrap_or(self.manual_scroll);
                // 只有宿主明确允许的大消息才能超过 1 MiB，Diff 等其他请求仍沿用原限制。
                let caps = &args["capabilities"];
                let render_limit = if msg["method"] == "winc/initialize" {
                    caps["largeMessages"]
                        .as_array()
                        .filter(|names| names.iter().any(|name| name == "winc/render"))
                        .and_then(|_| caps["limits"]["message"].as_u64())
                        .map(|bytes| bytes.min(4 * 1024 * 1024) as usize)
                } else {
                    self.render_limit
                };
                *self = Self {
                    page,
                    manual_scroll,
                    render_limit,
                    clearing: self.clearing,
                    ..Self::default()
                };
                if let Some(path) = args["workspace"]["path"].as_str() {
                    self.project = Some(Project::open(path, tx.clone())?);
                }
            }
            "winc/pageOpened" => {
                self.page = Some(args.clone());
                self.probe.retry();
            }
            "winc/pageResized" | "winc/pageMoved" => {
                if let Some(page) = &mut self.page {
                    if args["page"] == page["page"] && args["tab"] == page["tab"] {
                        page["height"] = args["height"].clone();
                    }
                }
                return Ok(());
            }
            "winc/scrolled" => {
                // Winc 首次布局和追加后也会报告位置。非当前侧栏、设置页和末尾不再刷屏。
                let Some(page) = &self.page else {
                    return Ok(());
                };
                if args["page"] != page["page"]
                    || args["tab"] != page["tab"]
                    || self.manual_scroll
                    || self.settings.is_some()
                {
                    return Ok(());
                }
                if args["nearEnd"] == false {
                    self.tree.window.waiting_for_scroll = false;
                    return Ok(());
                }
                if args["nearEnd"] != true || !self.tree.window.more || self.tree.window.waiting_for_scroll {
                    return Ok(());
                }
                let previous = self.tree.window.start;
                self.tree.window.older();
                // 快速滚动时 Winc 暂停自动锚定。等长替换后如果不校正，
                // 同一个滚轮动作会连续收到 nearEnd，直接跳过多批记录。
                if self.tree.window.start != previous {
                    let anchor = self.tree.scroll_anchor(page["height"].as_f64().unwrap_or(700.0));
                    self.render(&tx)?;
                    if let Some(key) = anchor.filter(|key| self.tree.contains_row(key)) {
                        self.tree.window.waiting_for_scroll = true;
                        self.request += 1;
                        self.reveal_request = Some(self.request);
                        send("winc/reveal", json!({
                            "page":args["page"],"tab":args["tab"],"id":format!("row:{key}")
                        }), Some(self.request))?;
                    }
                    return Ok(());
                }
            }
            "winc/pageClosed" => {
                self.page = None;
                self.reveal_request = None;
                self.turns.clear();
                self.tree.window = tree::Window::default();
                self.tree.selected.clear();
                self.settings = None;
                self.show_guide = false;
                self.tree.confirming = None;
            }
            "winc/input" | "winc/submit"
                if matches!(args["id"].as_str(), Some("days" | "turns")) =>
            {
                if let Some(panel) = &mut self.settings {
                    let field = args["id"].as_str().unwrap();
                    let value = args["value"].as_str().context("缺少输入内容")?;
                    panel.edit(field, value);
                    if msg["method"] == "winc/submit" {
                        return self.click("save-limits", "", tx);
                    }
                }
            }
            "winc/change" if args["id"] == "global" && args["property"] == "value" => {
                let enabled = args["value"].as_bool().context("缺少采集开关状态")?;
                if self.settings.is_some()
                    && enabled != config::global_dir()?.join("enabled").is_file()
                {
                    return self.click("global", "", tx);
                }
            }
            "winc/input" | "winc/submit" if args["id"] == "query" => {
                self.query = args["value"]
                    .as_str()
                    .or_else(|| args["text"].as_str())
                    .unwrap_or_default()
                    .into();
                self.tree = tree::Tree::default();
            }
            "winc/change"
                if self.settings.is_none()
                    && args["id"].as_str().is_some_and(|id| id.starts_with("row:")) =>
            {
                match args["property"].as_str() {
                    Some("expanded") => {
                        let key = args["item"].as_str().context("缺少折叠项")?;
                        let open = args["value"].as_bool().context("缺少展开状态")?;
                        self.tree.expanded.insert(key.to_owned(), open);
                    }
                    Some("selected") => {
                        self.tree.selected = args["value"].as_str().unwrap_or_default().into();
                    }
                    _ => return Ok(()),
                }
                self.tree.confirming = None;
            }
            "winc/click" => {
                return self.click(
                    args["id"].as_str().unwrap_or_default(),
                    args["item"].as_str().unwrap_or_default(),
                    tx,
                )
            }
            "cleared" => {
                self.clearing = false;
                self.tree = tree::Tree::default();
                self.turns.clear();
                send("winc/notify", json!({"message":msg["message"]}), None)?;
                notify_windows()?;
            }
            "hook-status-ready" => {}
            "refresh" => {
                self.tree.confirming = None;
                if let Some(panel) = &mut self.settings {
                    panel.refresh()?;
                }
            }
            _ => return Ok(()),
        }
        self.render(&tx)
    }
}

pub fn run() -> Result<()> {
    let (tx, rx) = mpsc::channel();
    let input = tx.clone();
    std::thread::spawn(move || {
        let stdin = io::stdin();
        let mut reader = stdin.lock();
        while let Ok(Some(msg)) = receive(&mut reader) {
            if input.send(msg).is_err() {
                return;
            }
        }
        let _ = input.send(json!({"method":"winc/exit"}));
    });
    let mut view = View::default();
    for msg in rx {
        if msg["method"] == "winc/exit" {
            break;
        }
        if let Err(e) = view.handle(msg, tx.clone()) {
            send(
                "winc/notify",
                json!({"message":format!("时间线 · {e:#}")}),
                None,
            )?;
        }
    }
    Ok(())
}
