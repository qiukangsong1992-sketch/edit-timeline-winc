//! 检查当前登录会话的 Winc 生命周期，不启动子进程。
use crate::{config, workspace};
use anyhow::Result;
use std::{
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    path::{Path, PathBuf},
    ptr::null_mut,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
};
use tokio::sync::oneshot;
use windows_sys::Win32::{
    Foundation::{HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    Security::{GetTokenInformation, TokenStatistics, TOKEN_QUERY, TOKEN_STATISTICS},
    System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        },
        Threading::{
            GetCurrentProcess, OpenProcess, OpenProcessToken, WaitForSingleObject, INFINITE,
            PROCESS_QUERY_LIMITED_INFORMATION,
        },
    },
};

pub fn logon_id() -> Option<(i32, u32)> {
    logon(unsafe { GetCurrentProcess() })
}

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
pub fn running_editor() -> Option<OwnedHandle> {
    const SYNCHRONIZE: u32 = 0x00100000;
    let user = logon_id()?;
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

pub fn enabled_root(cwd: &Path) -> Result<Option<PathBuf>> {
    if config::blocked(cwd, &config::exclusions()?) {
        return Ok(None);
    }
    // 活跃窗口的项目优先，确保从子目录发起的补丁仍归入当前工作区。
    for root in cwd.ancestors() {
        let dir = workspace(root)?;
        if crate::project_open(&dir)? {
            let enabled =
                dir.join("enabled").is_file() || config::global_dir()?.join("enabled").is_file();
            return Ok(enabled.then(|| root.to_owned()));
        }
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

// 进程句柄在目标退出后由 Windows 唤醒。多个 Winc 实例只需等待其中一个，
// 它退出后再查一次，直到最后一个实例结束。Codex 共享服务的寿命与此无关。
pub fn watch_editor(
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
