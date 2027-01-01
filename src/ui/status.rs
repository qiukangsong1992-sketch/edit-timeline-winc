use crate::{config, mcp};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    env,
    io::{BufRead, BufReader, Write},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{mpsc, Arc, OnceLock},
    time::{Duration, SystemTime},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Status {
    Legacy,
    Unavailable,
    Off,
    Excluded,
    Checking,
    Trusted,
    Pending,
    Disabled,
    Invalid,
    Unknown,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Self::Legacy => "待升级",
            Self::Unavailable => "MCP 不可用",
            Self::Off => "未开启",
            Self::Excluded => "已排除",
            Self::Checking => "检测中…",
            Self::Trusted => "已信任",
            Self::Pending => "待信任",
            Self::Disabled => "已禁用",
            Self::Invalid => "配置异常",
            Self::Unknown => "无法检测",
        }
    }

    fn indicator(self) -> Value {
        let color = match self {
            Self::Trusted => "#52BC77",
            Self::Pending | Self::Unknown | Self::Legacy => "#D9A441",
            Self::Invalid | Self::Disabled | Self::Unavailable => "#F16C70",
            Self::Checking => "#649DE6",
            Self::Off | Self::Excluded => "#9299A6",
        };
        // Winc 会给带 tone 的文本铺满底色。只给圆点着色，文字跟随编辑器主题。
        let source = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="14" height="20" viewBox="0 0 14 20">
                <circle cx="8" cy="10" r="3.5" fill="{color}"/>
            </svg>"#
        );
        json!({
            "type":"svg", "source":source, "width":14, "height":20, "alt":self.label()
        })
    }

    fn hint(self) -> Option<&'static str> {
        match self {
            Self::Legacy => Some("旧版 Hook 已停用。请在时间线设置中点击「启用 MCP」，重启 Codex 后在 /hooks 信任三项新 Hook。"),
            Self::Unavailable => {
                Some("请在 Codex 的 /mcp 中检查 edit_timeline_codex，确认已连接。")
            }
            Self::Pending => Some("请在 /hooks 中信任本插件的三项 MCP Hook"),
            Self::Disabled => Some("请在 /hooks 中启用本插件的三项 Hook"),
            Self::Invalid => Some("请检查 config.toml 和 hooks.json，重新配置 MCP 后重启 Codex。"),
            Self::Unknown => Some("请检查 Codex CLI 或在 /hooks 中核对"),
            _ => None,
        }
    }
}

pub(super) fn notice(status: Status, active: bool, show_guide: bool) -> Value {
    let summary = format!("Hook {} · 仅记录 apply_patch", status.label());
    let guide = if show_guide {
        "收起 AGENTS.md 建议"
    } else {
        "查看 AGENTS.md 建议"
    };
    let mut children = vec![json!({
        "type":"box", "direction":"row", "gap":4, "children":[
            status.indicator(),
            super::muted(&summary),
            {
                "type":"button", "id":"agents-guide", "compact":true, "subtle":true,
                "icon":"winc:info", "text":guide, "tooltip":guide
            }
        ]
    })];
    if let Some(hint) = status.hint() {
        let mut actions = vec![super::muted(hint)];
        if active {
            actions.push(json!({
                "type":"button", "id":"check-hooks", "icon":"winc:refresh",
                "compact":true, "subtle":true, "text":"重新检测", "tooltip":"重新检测 Hook"
            }));
        }
        children.push(super::row(actions));
    }
    if show_guide {
        children.push(super::muted(
            "Winc 运行时，Codex 发送消息后自动记录，无需先打开时间线。全局采集也包括未在 Winc 打开的项目。",
        ));
        children.push(super::muted(
            "手动保存或脚本写入不会单独记录。可复制以下规则到 AGENTS.md。",
        ));
        children.push(json!({
            "type":"input", "id":"agents-example", "multiline":true, "minLines":3,
            "value":"新增、修改或删除文件时，请优先使用 apply_patch。除非我明确要求，请勿用脚本直接写入源代码文件。",
            "tooltip":"选中文字后按 Ctrl+C 复制，不会自动修改文件"
        }));
    }
    json!({"type":"box","gap":4,"children":children})
}

// 同时核对服务和工具，避免误认其他插件的 apply_patch Hook。
fn classify(entry: &Value) -> Result<Status> {
    let hooks = entry["hooks"].as_array().context("未返回 Hook 列表")?;
    let mut result = Status::Trusted;
    for event in ["userPromptSubmit", "preToolUse", "postToolUse"] {
        let mut matches = hooks.iter().filter(|hook| {
            hook["source"] == "user"
                && hook["eventName"] == event
                && hook["handlerType"] == "mcpTool"
                && hook["server"] == mcp::SERVER
                && hook["tool"] == mcp::TOOL
                && (event == "userPromptSubmit" || hook["matcher"] == config::PATCH_MATCHER)
        });
        let Some(hook) = matches.next() else {
            return Ok(Status::Invalid);
        };
        if matches.next().is_some() {
            return Ok(Status::Invalid);
        }
        if !hook["enabled"].as_bool().context("缺少启用状态")? {
            result = Status::Disabled;
        }
        match hook["trustStatus"].as_str() {
            Some("trusted" | "managed") => {}
            Some("modified" | "untrusted") => {
                if result != Status::Disabled {
                    result = Status::Pending;
                }
            }
            _ => anyhow::bail!("未知信任状态"),
        }
    }
    Ok(result)
}

// 使用安装目录的绝对路径，避免在用户项目里查找或执行同名文件。
fn cli_path() -> Result<PathBuf> {
    let arch = env::consts::ARCH;
    let package = if arch == "aarch64" { "arm64" } else { "x64" };
    let vendor = format!(
        "node_modules/@openai/codex/node_modules/@openai/codex-win32-{package}/vendor/{arch}-pc-windows-msvc/bin/codex.exe"
    );
    let npm = env::var_os("APPDATA").map(|p| PathBuf::from(p).join("npm"));
    let paths = env::var_os("PATH").unwrap_or_default();
    for dir in npm.into_iter().chain(env::split_paths(&paths)) {
        if !dir.is_absolute() {
            continue;
        }
        for exe in [dir.join("codex.exe"), dir.join(&vendor)] {
            if exe.is_file() {
                return Ok(exe);
            }
        }
    }
    anyhow::bail!("未找到 Codex CLI")
}

fn query(root: &Path) -> Result<Status> {
    let exe = cli_path()?;
    let mut child = Command::new(&exe)
        .arg("app-server")
        .current_dir(exe.parent().context("无效的 CLI 路径")?)
        .creation_flags(0x08000000) // CREATE_NO_WINDOW
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;

    // 只查询状态，不启动对话。阻塞读放到单独线程，CLI 卡住或协议不兼容时仍能回收进程。
    let result = (|| -> Result<Status> {
        let input = child.stdin.as_mut().context("无法连接 Codex")?;
        for request in [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                "clientInfo":{"name":"edit_timeline_codex","version":env!("CARGO_PKG_VERSION")},
                "capabilities":{"experimentalApi":true}
            }}),
            json!({"jsonrpc":"2.0","method":"initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"hooks/list","params":{"cwds":[root]}}),
        ] {
            writeln!(input, "{request}")?;
        }
        let output = child.stdout.take().context("无法读取 Codex 响应")?;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                let Ok(message) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if message["id"] == 2 || message["id"] == 3 {
                    let last = message["id"] == 3;
                    if tx.send(message).is_err() || last {
                        break;
                    }
                }
            }
        });
        let response = rx.recv_timeout(Duration::from_secs(12))?;
        let entry = &response["result"]["data"][0];
        ensure!(entry.is_object(), "Codex 未返回项目状态");
        let status = classify(entry)?;
        if status != Status::Trusted {
            return Ok(status);
        }
        // 只探测本插件，不枚举其他 MCP 服务，也不启动模型对话。
        let request = json!({"jsonrpc":"2.0","id":3,"method":"mcpServerStatus/list",
            "params":{"serverName":mcp::SERVER,"detail":"toolsAndAuthOnly"}});
        writeln!(input, "{request}")?;
        let response = rx.recv_timeout(Duration::from_secs(10))?;
        let ready = response["result"]["data"]
            .as_array()
            .is_some_and(|servers| {
                servers
                    .iter()
                    .any(|s| s["name"] == mcp::SERVER && s["tools"].get(mcp::TOOL).is_some())
            });
        Ok(if ready {
            Status::Trusted
        } else {
            Status::Unavailable
        })
    })();
    drop(child.stdin.take());
    // 正常关闭时让 Codex 有机会完成清理。无响应时只结束本次检测启动的子进程。
    for _ in 0..20 {
        if child.try_wait()?.is_some() {
            return result;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let _ = child.kill();
    let _ = child.wait();
    result
}

// 每个窗口保留一次检测结果。切换工作区或重新检测会替换结果槽，旧响应不能覆盖新状态。
#[derive(Default)]
pub(super) struct Probe {
    slot: Option<Arc<OnceLock<Status>>>,
    stamp: Option<(SystemTime, SystemTime)>,
}

impl Probe {
    pub fn retry(&mut self) {
        if self.slot.as_ref().is_some_and(|s| s.get().is_some()) {
            self.slot = None;
        }
    }

    pub fn check(&mut self, root: &Path, tx: &mpsc::Sender<Value>) -> Status {
        // 用户 Hook 的信任保存在 config.toml。只在界面刷新时检查文件时间，不轮询。
        let Ok(path) = config::config_path() else {
            return Status::Unknown;
        };
        let modified = |path: &Path| std::fs::metadata(path)?.modified();
        let trust = match modified(&path.with_file_name("config.toml")) {
            Ok(time) => time,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Status::Pending,
            Err(_) => return Status::Unknown,
        };
        let Ok(hooks) = modified(&path) else {
            return Status::Invalid;
        };
        if self.stamp != Some((hooks, trust)) {
            self.stamp = Some((hooks, trust));
            self.slot = None;
        }
        if let Some(slot) = &self.slot {
            return slot.get().copied().unwrap_or(Status::Checking);
        }
        // 初次配置 MCP 就会创建 config.toml，此时用户可能还没有任何信任记录。
        if std::fs::read_to_string(path.with_file_name("config.toml"))
            .is_ok_and(|text| !text.contains("hooks.state"))
        {
            return Status::Pending;
        }
        let slot = Arc::new(OnceLock::new());
        self.slot = Some(slot.clone());
        let root = root.to_owned();
        let tx = tx.clone();
        std::thread::spawn(move || {
            let status = query(&root).unwrap_or(Status::Unknown);
            let _ = slot.set(status);
            let _ = tx.send(json!({"method":"hook-status-ready"}));
        });
        Status::Checking
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed() -> Value {
        let mut hooks = vec![];
        for name in ["userPromptSubmit", "preToolUse", "postToolUse"] {
            hooks.push(json!({
                "eventName":name, "handlerType":"mcpTool","server":mcp::SERVER,"tool":mcp::TOOL, "source":"user",
                "enabled":true, "trustStatus":"trusted",
                "matcher": (name != "userPromptSubmit").then_some("^apply_patch$")
            }));
        }
        json!({"hooks":hooks})
    }

    #[test]
    fn require_all_three_enabled_and_trusted() {
        let mut entry = listed();
        let status = |v: &Value| classify(v).unwrap();
        assert_eq!(status(&entry), Status::Trusted);
        entry["hooks"][0]["trustStatus"] = json!("untrusted");
        assert_eq!(status(&entry), Status::Pending);
        entry["hooks"][0]["trustStatus"] = json!("modified");
        assert_eq!(status(&entry), Status::Pending);
        entry["hooks"][1]["enabled"] = json!(false);
        assert_eq!(status(&entry), Status::Disabled);
        entry["hooks"][2]["server"] = json!("other hook");
        assert_eq!(status(&entry), Status::Invalid);
        let mut entry = listed();
        entry["hooks"][1]["matcher"] = json!(".*");
        assert_eq!(status(&entry), Status::Invalid);
        assert!(classify(&json!({})).is_err());
    }

    #[test]
    fn guide_is_opt_in_and_cannot_write_a_file() {
        let compact = notice(Status::Trusted, true, false).to_string();
        assert!(compact.contains("apply_patch") && compact.contains("AGENTS.md"));
        assert!(!compact.contains("agents-example"));
        assert!(!compact.contains("发送消息后自动记录"));
        let guide = notice(Status::Trusted, true, true);
        let reminder = guide["children"][1]["text"].as_str().unwrap();
        assert!(reminder.contains("未在 Winc 打开的项目"));
        assert!(reminder.contains("发送消息后自动记录"));
        let instructions = guide["children"][2]["text"].as_str().unwrap();
        assert!(instructions.contains("AGENTS.md"));
        let expanded = notice(Status::Pending, true, true).to_string();
        assert!(expanded.contains("agents-example") && expanded.contains("/hooks"));
        assert!(expanded.contains("脚本写入"));
    }

    #[test]
    fn status_uses_one_quiet_row_unless_attention_is_needed() {
        let normal = notice(Status::Trusted, true, false);
        let rows = normal["children"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["direction"], "row");
        let parts = &rows[0]["children"];
        assert_eq!(parts[0]["type"], "svg");
        assert_eq!(parts[1]["text"], "Hook 已信任 · 仅记录 apply_patch");
        assert_eq!(parts[1]["muted"], true);
        assert!(parts[1].get("tone").is_none());
        assert_eq!(parts[2]["icon"], "winc:info");
        assert_eq!(parts[2]["subtle"], true);
        assert!(!normal.to_string().contains("check-hooks"));
        for status in [Status::Pending, Status::Disabled, Status::Unknown] {
            let alert = notice(status, true, false);
            assert_eq!(alert["children"][1]["children"][1]["id"], "check-hooks");
        }
    }
}
