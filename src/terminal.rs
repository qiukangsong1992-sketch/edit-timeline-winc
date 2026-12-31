//! 仅在已启用的项目中，由 Winc 内置终端里的 Codex 提交提示词时按需启动。
use crate::{config, pipe, workspace};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    env,
    fs::{self, File, TryLockError},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr::null,
    thread,
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::mpsc;
use windows_sys::Win32::{
    Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        },
        Threading::{
            CreateProcessW, OpenProcess, WaitForMultipleObjects, CREATE_NO_WINDOW, INFINITE,
            PROCESS_INFORMATION, STARTUPINFOW,
        },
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

// 部分命令解释器会过滤环境变量。缺少标记时要求命中完整的
// Hook → Codex → winc-pty → Winc 进程链，不能仅凭系统里有 Winc 就采集。
fn owners(id: Option<&str>) -> Option<[u32; 2]> {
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
                exe.eq_ignore_ascii_case("winc-pty.exe"),
                exe.eq_ignore_ascii_case("winc.exe"),
            ),
        );
        found = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
    }
    let mut current = std::process::id();
    let mut codex = None;
    let mut in_terminal = false;
    while let Some((parent, cli, pty, editor)) = parents.remove(&current) {
        if cli && codex.is_none() {
            codex = Some(current);
        }
        if pty && codex.is_some() {
            in_terminal = true;
        }
        if editor {
            match id {
                None if !in_terminal => return None,
                Some(id) if id != "app" && id.parse::<u32>().ok()? != current => return None,
                _ => {}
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

fn launch(root: &Path) -> Result<()> {
    // 只清理 stdin/stdout/stderr 不足以处理外层 shell 复制的管道句柄。
    // 创建接收器时关闭全部句柄继承，避免 Hook 结束后 Codex 仍等不到 EOF。
    let exe: Vec<u16> = env::current_exe()?
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect();
    let cwd: Vec<u16> = root.as_os_str().encode_wide().chain([0]).collect();
    let mut args: Vec<u16> = "edit-timeline-winc.exe terminal\0".encode_utf16().collect();
    // SAFETY: 初始化 Win32 输入及输出结构，路径以零结束，命令行使用可写缓冲区。
    let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut process: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        CreateProcessW(
            exe.as_ptr(),
            args.as_mut_ptr(),
            null(),
            null(),
            0,
            CREATE_NO_WINDOW,
            null(),
            cwd.as_ptr(),
            &startup,
            &mut process,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: 成功后两个句柄属于本进程，接收器自行等待终端结束。
    unsafe {
        CloseHandle(process.hThread);
        CloseHandle(process.hProcess);
    }
    Ok(())
}

// 仅保留三类事件各自最后一次的时序。不写提示词、文件内容或项目路径。
pub fn trace(dir: &Path, event: &Value, stage: &str, started: Instant) {
    let kind = match event["hook_event_name"].as_str() {
        Some("UserPromptSubmit") => "prompt",
        Some("PreToolUse") => "pre",
        Some("PostToolUse") => "post",
        _ => return,
    };
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let line = format!(
        "{} {stage} {}ms\n",
        stamp.as_secs(),
        started.elapsed().as_millis()
    );
    let _ = fs::write(dir.join(format!("hook-{kind}.log")), line);
}

pub fn dispatch(cwd: &Path, mut event: Value) -> Result<()> {
    let started = Instant::now();
    let Some(root) = enabled_root(cwd)? else {
        return Ok(());
    };
    let dir = workspace(&root)?;
    let marker = terminal_id();
    let Some(pair) = owners(marker.as_deref()) else {
        return Ok(());
    };
    // 首条消息可能超时或未收到，补丁开始时仍可独立登记会话、保存修改前快照。
    // 只有结束事件时不能补造修改前的内容。
    let can_start = event["hook_event_name"] != "PostToolUse";
    if can_start {
        event["_timelineOwners"] = json!(pair);
    }
    let starting = !listening(&dir)?;
    if starting && !can_start {
        trace(&dir, &event, "receiver-missing", started);
        return Ok(());
    }
    if starting {
        fs::create_dir_all(&dir)?;
        trace(&dir, &event, "starting", started);
        launch(&root)?;
    }
    let result = pipe::forward(&dir, &serde_json::to_vec(&event)?, starting);
    let stage = match (&result, starting) {
        (Ok(()), true) => "started",
        (Ok(()), false) => "delivered",
        (Err(_), _) => "delivery-failed",
    };
    trace(&dir, &event, stage, started);
    result
}

pub fn run() -> Result<()> {
    let root = env::current_dir()?.canonicalize()?;
    if owners(terminal_id().as_deref()).is_none() || enabled_root(&root)?.as_ref() != Some(&root) {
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
        if event["hook_event_name"] == "PostToolUse" {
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
