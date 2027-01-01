//! 一次 Hook 从进入路由开始计时。重选、排队、转发都不能重置这个期限。
use std::{io, time::Duration};
use windows_sys::Win32::System::SystemInformation::GetTickCount64;

const WAIT_MS: u64 = 4000;
const RESERVE_MS: u64 = 500;

fn now_ms() -> u64 {
    // SAFETY: 无参数，读取同一台 Windows 上所有进程共用的开机毫秒数。
    unsafe { GetTickCount64() }
}

#[derive(Clone, Copy)]
pub struct Deadline(u64);

impl Deadline {
    pub fn start() -> Self {
        Self(now_ms() + WAIT_MS)
    }

    pub fn to_wire(self) -> u64 {
        self.0
    }

    pub fn from_wire(ms: u64) -> io::Result<Self> {
        let deadline = Self(ms);
        deadline.check()?;
        Ok(deadline)
    }

    pub fn remaining(self) -> Duration {
        Duration::from_millis(self.0.saturating_sub(now_ms()))
    }

    // 为共享内存交接和应答留出时间。拒绝超期及超出本机等待上限的请求。
    pub fn check(self) -> io::Result<()> {
        let left = self.0.saturating_sub(now_ms());
        if left <= RESERVE_MS {
            return Err(io::ErrorKind::TimedOut.into());
        }
        if left > WAIT_MS {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn with_work_ms(ms: u64) -> Self {
        Self(now_ms() + RESERVE_MS + ms)
    }
}
