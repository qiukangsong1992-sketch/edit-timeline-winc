mod capture;
mod config;
mod history;
mod ui;

use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

fn data_dir() -> Result<PathBuf> {
    let home = std::env::var_os("USERPROFILE").context("无法定位 Windows 用户目录")?;
    Ok(PathBuf::from(home).join("AppData/Local/edit-timeline-winc"))
}

fn workspace(root: &Path) -> Result<PathBuf> {
    let id = blake3::hash(root.to_string_lossy().to_lowercase().as_bytes());
    Ok(data_dir()?.join(id.to_hex().as_str()))
}

fn hook() -> Result<()> {
    let mut body = Vec::new();
    io::stdin()
        .take(8 * 1024 * 1024 + 1)
        .read_to_end(&mut body)?;
    ensure!(body.len() <= 8 * 1024 * 1024, "Hook 输入过大");
    let event: Value = serde_json::from_slice(&body)?;
    let cwd = Path::new(event["cwd"].as_str().context("缺少 cwd")?).canonicalize()?;

    // 只采集用户在侧栏明确开启的项目。子目录调用归入最近的项目。
    for root in cwd.ancestors() {
        let dir = workspace(root)?;
        if dir.join("enabled").is_file() {
            let mut db = history::open(&dir)?;
            capture::record(&mut db, root, &cwd, &event)?;
            if event["hook_event_name"] == "PostToolUse" {
                std::fs::write(dir.join("updated"), b"1")?;
            }
            break;
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    if std::env::args().nth(1).as_deref() == Some("hook") {
        // 记录失败不能阻止 Codex 的编辑。标准输出留给 Hook 协议。
        if let Err(error) = hook() {
            eprintln!("Edit Timeline: {error:#}");
        }
        return Ok(());
    }
    ui::run()
}
