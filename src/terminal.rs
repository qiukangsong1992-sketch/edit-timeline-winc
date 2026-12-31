//! Codex 可能在共享服务里运行 Hook。只在项目允许、同一登录会话有 Winc 时按需采集。
use crate::{config, pipe, workspace};
use anyhow::Result;
use serde_json::Value;
use std::{
    env,
    fs::{self, File, TryLockError},
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::oneshot;
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    Security::{GetTokenInformation, TokenStatistics, TOKEN_QUERY, TOKEN_STATISTICS},
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        },
        Threading::{
            CreateProcessW, GetCurrentProcess, OpenProcess, OpenProcessToken, WaitForSingleObject,
            CREATE_NO_WINDOW, INFINITE, PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
            STARTUPINFOW,
        },
    },
};

// AuthenticationId 标识当前登录会话。不能让其他登录用户运行的 Winc 触发本用户的采集。
fn logon(process: HANDLE) -> Option<(i32, u32)> {
    let mut token = null_mut();
    // SAFETY: 调用方在查询期间持有进程句柄，只请求读取令牌统计信息。
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
        return None;
    }
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut stats = std::mem::MaybeUninit::<TOKEN_STATISTICS>::uninit();
    let mut size = 0;
    // SAFETY: 输出缓冲区与 TokenStatistics 类型及大小匹配，仅在查询成功时读取。
    let ok = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenStatistics,
            stats.as_mut_ptr().cast(),
            std::mem::size_of::<TOKEN_STATISTICS>() as u32,
            &mut size,
        )
    };
    if ok == 0 {
        return None;
    }
    let id = unsafe { stats.assume_init() }.AuthenticationId;
    Some((id.HighPart, id.LowPart))
}

// 仅在需要首次启动或当前实例退出时查找，已连接的补丁回调无需遍历进程。
fn running_editor() -> Option<OwnedHandle> {
    const SYNCHRONIZE: u32 = 0x00100000;
    let user = logon(unsafe { GetCurrentProcess() })?;
    // SAFETY: 快照句柄由 OwnedHandle 释放，枚举只读取进程名与进程号。
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if raw == INVALID_HANDLE_VALUE {
        return None;
    }
    let snapshot = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    let mut found = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) };
    while found != 0 {
        let name = &entry.szExeFile;
        if name.get(8) == Some(&0)
            && String::from_utf16_lossy(&name[..8]).eq_ignore_ascii_case("winc.exe")
        {
            // SAFETY: 仅查询身份并等待退出，不读写其他进程内存。
            let raw = unsafe {
                OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE,
                    0,
                    entry.th32ProcessID,
                )
            };
            if !raw.is_null() {
                let editor = unsafe { OwnedHandle::from_raw_handle(raw) };
                if logon(editor.as_raw_handle()) == Some(user)
                    && unsafe { WaitForSingleObject(editor.as_raw_handle(), 0) } == WAIT_TIMEOUT
                {
                    return Some(editor);
                }
            }
        }
        found = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) };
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

pub fn dispatch(cwd: &Path, event: Value) -> Result<()> {
    let started = Instant::now();
    let Some(root) = enabled_root(cwd)? else {
        return Ok(());
    };
    let dir = workspace(&root)?;
    let starting = !listening(&dir)?;
    if starting {
        // 结束事件没有修改前的快照，不能单独启动采集或补造历史。
        if event["hook_event_name"] == "PostToolUse" || running_editor().is_none() {
            return Ok(());
        }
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

// 进程句柄在目标退出后由 Windows 唤醒。多个 Winc 实例只需等待其中一个，
// 它退出后再查一次，直到最后一个实例结束。Codex 共享服务的寿命与此无关。
fn watch_editor(
    mut editor: OwnedHandle,
    stopped: Arc<AtomicBool>,
) -> Result<oneshot::Receiver<()>> {
    let (send, exit) = oneshot::channel();
    thread::Builder::new().spawn(move || {
        // SAFETY: 线程持有有效的进程句柄，等待期间不会关闭或替换它。
        while unsafe { WaitForSingleObject(editor.as_raw_handle(), INFINITE) } == WAIT_OBJECT_0 {
            let Some(next) = running_editor() else {
                break;
            };
            editor = next;
        }
        stopped.store(true, Ordering::Relaxed);
        let _ = send.send(());
    })?;
    Ok(exit)
}

pub fn run() -> Result<()> {
    let root = env::current_dir()?.canonicalize()?;
    if enabled_root(&root)?.as_ref() != Some(&root) {
        return Ok(());
    }
    // Hook 发起启动与子进程就绪之间可能刚好关掉 Winc。
    let Some(editor) = running_editor() else {
        return Ok(());
    };
    let dir = workspace(&root)?;
    let stopped = Arc::new(AtomicBool::new(false));
    let exit = watch_editor(editor, stopped.clone())?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            tokio::select! {
                _ = exit => Ok(()),
                result = pipe::listen_terminal(root, dir, stopped) => result,
            }
        })
}
