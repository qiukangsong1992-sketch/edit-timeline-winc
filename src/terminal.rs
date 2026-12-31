//! 仅在已启用的项目中，由 Winc 内置终端里的 Codex 提交提示词时按需启动。
use crate::{config, pipe, workspace};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    env,
    fs::{self, File, TryLockError},
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
};
use tokio::sync::mpsc;
use windows_sys::Win32::{
    Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE},
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        },
        Threading::{OpenProcess, WaitForMultipleObjects, CREATE_NO_WINDOW, INFINITE},
    },
};

// Winc 的常规实例使用 app，独立实例使用进程号。便携版还带有目录哈希。
fn terminal_id() -> Option<String> {
    let address = env::var("WINC_TERMINAL").ok()?;
    let prefix = format!(r"\\.\pipe\winc-{}-", env::var("USERNAME").ok()?);
    let suffix = address.strip_prefix(&prefix)?;
    let id = if let Some((hash, id)) = suffix.split_once('-') {
        if hash.len() != 16 || !hash.bytes().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        id
    } else {
        suffix
    };
    (id == "app" || id.parse::<u32>().is_ok()).then(|| id.to_owned())
}

// 环境变量会被子进程继承，不能单凭它认定窗口仍在。仅在提交提示词时核对
// Hook → Codex → Winc 的父进程链，不读取其他进程的命令行、环境或文件。
fn owners(id: &str) -> Option<[u32; 2]> {
    // SAFETY: 只枚举进程信息；有效快照交给 OwnedHandle，退出作用域时关闭。
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if raw == INVALID_HANDLE_VALUE {
        return None;
    }
    let snapshot = unsafe { OwnedHandle::from_raw_handle(raw) };
    // SAFETY: PROCESSENTRY32W 仅含整数和定长字符数组，首个调用前还需要填好 dwSize。
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    let mut parents = HashMap::new();
    // SAFETY: entry 的大小已按 Windows API 要求初始化，快照在整个循环中有效。
    let mut found = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) };
    while found != 0 {
        let end = entry.szExeFile.iter().position(|&c| c == 0)?;
        let exe = String::from_utf16_lossy(&entry.szExeFile[..end]);
        parents.insert(
            entry.th32ProcessID,
            (
                entry.th32ParentProcessID,
                exe.eq_ignore_ascii_case("codex.exe"),
                exe.eq_ignore_ascii_case("winc.exe"),
            ),
        );
        found = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
    }
    let mut current = std::process::id();
    let mut codex = None;
    while let Some((parent, cli, editor)) = parents.remove(&current) {
        if cli && codex.is_none() {
            codex = Some(current);
        }
        if editor {
            if id != "app" && id.parse::<u32>().ok()? != current {
                return None;
            }
            return Some([codex?, current]);
        }
        current = parent;
    }
    None
}

fn enabled_root(cwd: &Path) -> Result<Option<PathBuf>> {
    if config::blocked(cwd, &config::exclusions()?) {
        return Ok(None);
    }
    for root in cwd.ancestors() {
        if workspace(root)?.join("enabled").is_file() {
            return Ok(Some(root.to_owned()));
        }
    }
    Ok(config::global_dir()?
        .join("enabled")
        .is_file()
        .then(|| cwd.to_owned()))
}

pub fn listening(dir: &Path) -> Result<bool> {
    let lock = dir.join("pipe.lock");
    if !lock.try_exists()? {
        return Ok(false);
    }
    match File::options().write(true).open(lock)?.try_lock() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

pub fn dispatch(cwd: &Path, mut event: Value) -> Result<()> {
    let Some(id) = terminal_id() else {
        return Ok(());
    };
    let Some(root) = enabled_root(cwd)? else {
        return Ok(());
    };
    let dir = workspace(&root)?;
    let prompt = event["hook_event_name"] == "UserPromptSubmit";
    if prompt {
        let Some(pair) = owners(&id) else {
            return Ok(());
        };
        event["_timelineOwners"] = json!(pair);
        if !listening(&dir)? {
            // Windows 创建子进程时，即使指定了空标准流，也可能复制原来的可继承
            // 管道句柄。先清除继承位，避免 Codex 等到采集器退出才读到 EOF。
            for handle in [
                std::io::stdin().as_raw_handle(),
                std::io::stdout().as_raw_handle(),
                std::io::stderr().as_raw_handle(),
            ] {
                if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
                    // SAFETY: 仅修改当前短生命周期 Hook 自己的标准句柄，不关闭句柄。
                    unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
                }
            }
            Command::new(env::current_exe()?)
                .arg("terminal")
                .current_dir(&root)
                .creation_flags(CREATE_NO_WINDOW)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?;
        }
    } else if !dir.join("endpoint.json").is_file() {
        return Ok(());
    }
    pipe::forward(&dir, &serde_json::to_vec(&event)?, prompt)
}

pub fn run() -> Result<()> {
    let root = env::current_dir()?.canonicalize()?;
    if terminal_id().is_none() || enabled_root(&root)?.as_ref() != Some(&root) {
        return Ok(());
    }
    let dir = workspace(&root)?;
    fs::create_dir_all(&dir)?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(pipe::listen_terminal(root, dir))
}

type Pair = [u32; 2];

// 同一目录的多个 Codex 会话共享接收端。用进程句柄等待退出，不轮询进程列表。
pub struct Sessions {
    clients: HashMap<String, Pair>,
    send: mpsc::UnboundedSender<Pair>,
    closed: mpsc::UnboundedReceiver<Pair>,
}

impl Sessions {
    pub fn new() -> Self {
        let (send, closed) = mpsc::unbounded_channel();
        Self {
            clients: HashMap::new(),
            send,
            closed,
        }
    }

    pub fn accept(&mut self, event: &Value) -> Result<bool> {
        let id = event["session_id"].as_str().context("缺少会话标识")?;
        if event["hook_event_name"] != "UserPromptSubmit" {
            return Ok(self.clients.contains_key(id));
        }
        let pair: Pair = serde_json::from_value(event["_timelineOwners"].clone())?;
        if !self.clients.values().any(|entry| *entry == pair) {
            let codex = process_handle(pair[0])?;
            let editor = process_handle(pair[1])?;
            let send = self.send.clone();
            thread::Builder::new().spawn(move || {
                let handles = [codex.as_raw_handle(), editor.as_raw_handle()];
                // SAFETY: 两个句柄归本线程所有，等待任意一方退出后一起释放。
                unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
                let _ = send.send(pair);
            })?;
        }
        self.clients.insert(id.to_owned(), pair);
        Ok(true)
    }

    pub async fn finished(&mut self) -> bool {
        if self.clients.is_empty() {
            // 启动请求被取消或握手失败时，不留下无人使用的采集器。
            tokio::time::sleep(std::time::Duration::from_secs(6)).await;
            return true;
        }
        if let Some(pair) = self.closed.recv().await {
            self.clients.retain(|_, owner| *owner != pair);
        }
        self.clients.is_empty()
    }
}

fn process_handle(pid: u32) -> Result<OwnedHandle> {
    const SYNCHRONIZE: u32 = 0x00100000;
    // SAFETY: 仅申请等待进程退出的权限，成功时将句柄所有权移入 OwnedHandle。
    let handle = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
    ensure!(!handle.is_null(), "终端会话已经结束或无法访问");
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}
