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
    let mut value = json!({"jsonrpc":"2.0","method":method,"params":params});
    if let Some(id) = id {
        value["id"] = json!(id);
    }
    let body = serde_json::to_vec(&value)?;
    ensure!(
        body.len() <= 1024 * 1024,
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
}

impl Project {
    fn open(path: &str, tx: Sender<Value>) -> Result<Self> {
        let root = Path::new(path).canonicalize()?;
        let dir = workspace(&root)?;
        let db = history::open(&dir)?;
        // 只监听本插件的更新信号，空闲时不轮询项目和数据库。
        let mut watch =
            notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
                if let Ok(event) = result {
                    if event.paths.iter().any(|path| path.ends_with("updated")) {
                        let _ = tx.send(json!({"method":"refresh"}));
                    }
                }
            })?;
        watch.watch(&dir, RecursiveMode::NonRecursive)?;
        Ok(Self {
            root,
            dir,
            db,
            _watch: watch,
        })
    }
}

#[derive(Default)]
struct View {
    project: Option<Project>,
    page: Option<Value>,
    turns: Vec<history::Turn>,
    query: String,
    expanded: String,
    page_no: usize,
    file_page: usize,
    pinned: bool,
    confirmation: String,
    request: u64,
}

impl View {
    fn render(&mut self) -> Result<()> {
        let Some(page) = &self.page else {
            return Ok(());
        };
        let mut nodes = vec![];
        if let Some(p) = &self.project {
            self.turns = history::list(&p.db)?;
            let active = p.dir.join("enabled").is_file() && config::configured().unwrap_or(false);
            let count = self.turns.len();
            let label = if active { "已开启" } else { "未配置" };
            send(
                "winc/setStatus",
                json!({"id":"timeline","text":format!("Codex · {count}"),"tooltip":format!("编辑时间线 · {label}")}),
                None,
            )?;
            nodes.push(muted(&format!(
                "{}  ·  {count} 条记录",
                p.root.file_name().unwrap_or_default().to_string_lossy()
            )));
            nodes.push(row(vec![
                button("reload", "刷新"),
                button("filter", if self.pinned { "全部" } else { "仅置顶" }),
                button("settings", "设置"),
            ]));
            if !active || self.confirmation == "settings" {
                nodes.push(muted("仅记录本项目。提示词和文本快照保存在本机。配置后重启 Codex，在 /hooks 信任三项命令。"));
                nodes.push(button(
                    "install",
                    if active {
                        "重新配置 Hook"
                    } else {
                        "为本项目配置 Hook"
                    },
                ));
                if p.dir.join("enabled").exists() {
                    nodes.push(button("disable", "停用本项目采集"));
                }
                if active {
                    nodes.push(button("cancel", "收起设置"));
                }
            }
            nodes.push(json!({"type":"input","id":"query","placeholder":"搜索提示词或文件路径","value":self.query}));
            let key = self.query.to_lowercase();
            let filtered: Vec<_> = self
                .turns
                .iter()
                .filter(|t| {
                    (!self.pinned || t.pinned)
                        && (key.is_empty()
                            || t.prompt.to_lowercase().contains(&key)
                            || t.files.keys().any(|n| n.to_lowercase().contains(&key)))
                })
                .collect();
            if filtered.is_empty() {
                nodes.push(muted(if count == 0 {
                    "暂无记录。用 Codex 编辑项目文件后，回合会显示在这里。"
                } else {
                    "没有匹配的记录"
                }));
            }
            self.page_no = self.page_no.min(filtered.len().saturating_sub(1) / 12);
            for t in filtered.iter().skip(self.page_no * 12).take(12) {
                let date = DateTime::from_timestamp_millis(t.time)
                    .context("时间无效")?
                    .with_timezone(&Local);
                let prefix = if t.pinned { "置顶 · " } else { "" };
                let title = if t.prompt.is_empty() {
                    "未捕获提示词"
                } else {
                    &t.prompt
                };
                let open = self.expanded == t.id;
                let mut card = vec![
                    muted(&format!(
                        "{prefix}{}  ·  {} 个文件",
                        date.format("%m-%d %H:%M"),
                        t.files.len()
                    )),
                    json!({"type":"link","id":format!("open:{}",t.id),"text":brief(title,if open {500}else{65})}),
                ];
                if open {
                    card.push(row(vec![
                        button("pin", if t.pinned { "取消置顶" } else { "置顶" }),
                        button("restore", "恢复本回合"),
                    ]));
                    if self.confirmation == "restore" {
                        confirm(&mut card);
                    }
                    for (i, (name, c)) in t
                        .files
                        .iter()
                        .enumerate()
                        .skip(self.file_page * 15)
                        .take(15)
                    {
                        let kind = if c.before.is_none() {
                            "新增"
                        } else if c.after.is_none() {
                            "删除"
                        } else {
                            "修改"
                        };
                        card.push(json!({"type":"link","id":format!("diff:{i}"),"text":format!("{kind}  {name}")}));
                        let id = format!("restore:{i}");
                        if self.confirmation == id {
                            confirm(&mut card);
                        } else {
                            card.push(button(&id, "恢复此文件"));
                        }
                    }
                    if self.file_page > 0 {
                        card.push(button("earlier", "上一组文件"));
                    }
                    if t.files.len() > (self.file_page + 1) * 15 {
                        card.push(button("later", "下一组文件"));
                    }
                }
                nodes.push(json!({"type":"box","style":"card","selected":open,"children":card}));
            }
            if self.page_no > 0 {
                nodes.push(button("prev", "上一页"));
            }
            if filtered.len() > (self.page_no + 1) * 12 {
                nodes.push(button("next", "下一页"));
            }
        } else {
            nodes.push(muted("请先在 Winc 中打开本机项目文件夹。"));
        }
        send(
            "winc/render",
            json!({"page":page["page"],"tab":page["tab"],"nodes":nodes}),
            None,
        )
    }

    fn click(&mut self, id: &str) -> Result<()> {
        let Some(p) = &mut self.project else {
            return Ok(());
        };
        let pending = std::mem::take(&mut self.confirmation);
        match id {
            "settings" => self.confirmation = "settings".into(),
            "install" | "disable" => {
                config::configure(&p.dir, id == "install")?;
                let notice = if id == "install" {
                    "重启 Codex 后通过 /hooks 检查并信任三个 Hook"
                } else {
                    "已停用本项目采集，历史记录已保留"
                };
                send("winc/notify", json!({"message":notice}), None)?;
            }
            "next" => self.page_no += 1,
            "prev" => self.page_no = self.page_no.saturating_sub(1),
            "later" => self.file_page += 1,
            "earlier" => self.file_page = self.file_page.saturating_sub(1),
            "filter" => {
                self.pinned = !self.pinned;
                self.page_no = 0;
            }
            "cancel" | "reload" => {}
            _ if id.starts_with("open:") => {
                let key = &id[5..];
                self.expanded = if self.expanded == key {
                    String::new()
                } else {
                    key.to_owned()
                };
                self.file_page = 0;
            }
            _ => {
                let turn = self
                    .turns
                    .iter()
                    .find(|t| t.id == self.expanded)
                    .context("请重新选择记录")?;
                if id == "pin" {
                    p.db.execute("UPDATE turns SET pinned=1-pinned WHERE id=?", [&turn.id])?;
                } else if id.starts_with("diff:") {
                    let (name, change) = turn
                        .files
                        .iter()
                        .nth(id[5..].parse()?)
                        .context("文件不存在")?;
                    let left = history::text(&p.db, &change.before)?;
                    let right = history::text(&p.db, &change.after)?;
                    self.request += 1;
                    let stamp = DateTime::from_timestamp_millis(turn.time)
                        .context("时间无效")?.with_timezone(&Local);
                    return send(
                        "winc/showDiff",
                        json!({"title":format!("{} · {}",name,stamp.format("%m-%d %H:%M:%S")),
                        "left":{"title":"修改前","text":left},"right":{"title":"修改后","text":right}}),
                        Some(self.request),
                    );
                } else if id == "restore" || id.starts_with("restore:") {
                    self.confirmation = id.to_owned();
                } else if id == "yes" && pending.starts_with("restore") {
                    let file = if let Some(index) = pending.strip_prefix("restore:") {
                        Some(
                            turn.files
                                .keys()
                                .nth(index.parse()?)
                                .context("记录已变化")?
                                .as_str(),
                        )
                    } else {
                        None
                    };
                    let message = history::restore(&mut p.db, &p.root, turn, file)?;
                    send("winc/notify", json!({"message":message}), None)?;
                }
            }
        }
        self.render()
    }

    fn handle(&mut self, msg: Value, tx: Sender<Value>) -> Result<()> {
        if let Some(error) = msg["error"]["message"].as_str() {
            return send("winc/notify", json!({"message":error}), None);
        }
        let args = &msg["params"];
        match msg["method"].as_str().unwrap_or_default() {
            "winc/initialize" | "winc/workspaceChanged" => {
                let page = self.page.take();
                *self = Self {
                    page,
                    ..Self::default()
                };
                if let Some(path) = args["workspace"]["path"].as_str() {
                    self.project = Some(Project::open(path, tx)?);
                }
            }
            "winc/pageOpened" => self.page = Some(args.clone()),
            "winc/pageClosed" => {
                self.page = None;
                self.confirmation.clear();
            }
            "winc/input" | "winc/submit" if args["id"] == "query" => {
                self.query = args["value"]
                    .as_str()
                    .or_else(|| args["text"].as_str())
                    .unwrap_or_default()
                    .into();
                self.page_no = 0;
                self.confirmation.clear();
            }
            "winc/click" => return self.click(args["id"].as_str().unwrap_or_default()),
            "refresh" | "winc/statusClicked" => {
                self.confirmation.clear();
            }
            _ => return Ok(()),
        }
        self.render()
    }
}

fn confirm(card: &mut Vec<Value>) {
    card.push(muted(
        "确认恢复到修改前？新增文件将删除。请先保存编辑器里的修改，磁盘内容已变化的文件会跳过。",
    ));
    card.push(row(vec![
        button("yes", "确认恢复"),
        button("cancel", "取消"),
    ]));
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
