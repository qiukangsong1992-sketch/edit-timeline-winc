mod capture;
mod config;
mod history;
mod pipe;
mod retention;
mod terminal;
mod ui;

use anyhow::{Context, Result};
use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

fn data_dir() -> Result<PathBuf> {
    let home = std::env::var_os("USERPROFILE").context("无法定位 Windows 用户目录")?;
    Ok(PathBuf::from(home).join("AppData/Local/edit-timeline-winc"))
}

fn project_id(root: &Path) -> String {
    blake3::hash(root.to_string_lossy().to_lowercase().as_bytes())
        .to_hex()
        .to_string()
}

fn workspace(root: &Path) -> Result<PathBuf> {
    Ok(data_dir()?.join(project_id(root)))
}

// 每个 Winc 窗口持有一把共享锁。最后一个窗口退出或崩溃时，系统自动释放锁。
fn hold_project(dir: &Path) -> Result<File> {
    let path = dir.join("winc.lock");
    if !path.try_exists()? {
        match File::create_new(&path) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.into()),
        }
    }
    // FILE_SHARE_READ 允许多个窗口同时持有只读句柄，但不允许写入句柄。
    Ok(OpenOptions::new().read(true).share_mode(1).open(path)?)
}

fn project_open(dir: &Path) -> Result<bool> {
    // 只申请写入句柄，不改动文件。并发 Hook 互不阻塞，只有窗口持锁才返回共享冲突。
    match OpenOptions::new().write(true).open(dir.join("winc.lock")) {
        Ok(_) => Ok(false),
        Err(e) if e.raw_os_error() == Some(32) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

#[test]
fn last_window_releases_project() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let first = hold_project(dir.path())?;
    let second = hold_project(dir.path())?;
    drop(first);
    assert!(project_open(dir.path())?);
    drop(second);
    assert!(!project_open(dir.path())?);
    Ok(())
}

fn hook() -> Result<()> {
    // 每次 Hook 只接收一个 JSON 对象。读到对象末尾即可处理，不等待调用方关掉 stdin。
    let input = io::BufReader::new(io::stdin().lock().take(pipe::MAX_INPUT as u64));
    let event = serde_json::Deserializer::from_reader(input)
        .into_iter::<Value>()
        .next()
        .context("缺少 Hook 数据")??;
    // 旧 Codex 会话可能还持有升级前的宽匹配配置，直接跳过无关事件。
    if !capture::accepts(&event) {
        return Ok(());
    }
    let cwd = Path::new(event["cwd"].as_str().context("缺少 cwd")?).canonicalize()?;

    // 已打开的时间线仍可接收桌面端和外部终端的事件，不要求它们来自 Winc。
    for root in cwd.ancestors() {
        let dir = workspace(root)?;
        if !project_open(&dir)? {
            continue;
        }
        if !dir.join("enabled").is_file() && !config::global_dir()?.join("enabled").is_file() {
            return Ok(());
        }
        let exclusions = config::exclusions()?;
        if config::blocked(&cwd, &exclusions) {
            return Ok(());
        }
        return pipe::forward(&dir, &serde_json::to_vec(&event)?, false);
    }
    terminal::dispatch(&cwd, event)
}

fn main() -> Result<()> {
    if std::env::args().nth(1).as_deref() == Some("terminal") {
        return terminal::run();
    }
    if std::env::args().nth(1).as_deref() == Some("hook") {
        // 记录失败不能阻止 Codex 的编辑。标准输出留给 Hook 协议。
        if let Err(error) = hook() {
            eprintln!("edit-timeline-codex: {error:#}");
        }
        return Ok(());
    }
    ui::run()
}
