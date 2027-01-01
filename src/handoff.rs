//! 每个 MCP 连接持有同一个 Windows 内存区的句柄。只有拿到主锁的进程
//! 映射和读写内容。所有 MCP 连接都关闭时，系统自动释放这份临时数据。
use crate::capture::{Collector, LIMIT};
use anyhow::{ensure, Context, Result};
use std::{
    collections::BTreeMap,
    fs::File,
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::null,
    sync::atomic::{AtomicU32, Ordering},
};
use windows_sys::Win32::{
    Foundation::INVALID_HANDLE_VALUE,
    System::Memory::{
        CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, VirtualAlloc, FILE_MAP_WRITE,
        MEMORY_MAPPED_VIEW_ADDRESS, MEM_COMMIT, PAGE_READWRITE, SEC_RESERVE,
    },
};

pub type Projects = BTreeMap<String, Collector>;

// 两个槽交替发布。写入进程突然退出时，另一槽仍有上一次已确认的完整状态。
// 预留地址空间，不预先分配整块内存。只有主进程写入的部分实际提交。
const HEADER: usize = 4096;
const SLOT: usize = 72 * LIMIT;
const SIZE: usize = HEADER + 2 * SLOT;
const SECOND: u32 = 1 << 31;

pub fn open(name: &str) -> Result<OwnedHandle> {
    let wide: Vec<u16> = format!(r"Local\edit-timeline-{name}")
        .encode_utf16()
        .chain([0])
        .collect();
    // SAFETY: 区域由系统提供，不关联项目文件，名称以零结尾。
    let raw = unsafe {
        CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            null(),
            PAGE_READWRITE | SEC_RESERVE,
            0,
            SIZE as u32,
            wide.as_ptr(),
        )
    };
    if raw.is_null() {
        return Err(io::Error::last_os_error().into());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

pub struct Journal {
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    // 持有锁直到映射被释放。跟随者只有句柄，不访问共享内容。
    _owner: File,
}

impl Drop for Journal {
    fn drop(&mut self) {
        unsafe { UnmapViewOfFile(self.view) };
    }
}

impl Journal {
    pub fn attach(mapping: &OwnedHandle, owner: File) -> Result<Self> {
        let view = unsafe { MapViewOfFile(mapping.as_raw_handle(), FILE_MAP_WRITE, 0, 0, SIZE) };
        if view.Value.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        let journal = Self {
            view,
            _owner: owner,
        };
        journal.commit(0, HEADER)?;
        Ok(journal)
    }

    fn commit(&self, offset: usize, len: usize) -> Result<()> {
        ensure!(offset <= SIZE && len <= SIZE - offset, "接管内存越界");
        // SAFETY: 映射大小与上面的边界一致，Windows 允许对已提交的页再次提交。
        let addr = unsafe { self.view.Value.cast::<u8>().add(offset) };
        if unsafe { VirtualAlloc(addr.cast(), len, MEM_COMMIT, PAGE_READWRITE) }.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    }

    fn header(&self) -> &AtomicU32 {
        // SAFETY: 视图基址按页对齐，头部已提交，首字是槽号和已写的字节数。
        unsafe { &*self.view.Value.cast::<AtomicU32>() }
    }

    fn slot(&mut self, tag: u32) -> Result<&mut [u8]> {
        let len = (tag & !SECOND) as usize;
        ensure!(len <= SLOT, "接管数据超过上限");
        if len == 0 {
            return Ok(&mut []);
        }
        let offset = if tag & SECOND == 0 {
            HEADER
        } else {
            HEADER + SLOT
        };
        self.commit(offset, len)?;
        // SAFETY: 只有主锁持有者能获取可变视图，且数据与头部不重叠。
        Ok(
            unsafe {
                std::slice::from_raw_parts_mut(self.view.Value.cast::<u8>().add(offset), len)
            },
        )
    }

    pub fn clear(&mut self) {
        let prev = self.header().swap(0, Ordering::AcqRel);
        if let Ok(bytes) = self.slot(prev) {
            bytes.fill(0)
        }
    }

    pub fn save(&mut self, projects: &Projects) -> Result<()> {
        let active: BTreeMap<_, _> = projects.iter().filter(|(_, c)| c.in_flight()).collect();
        if active.is_empty() {
            self.clear();
            return Ok(());
        }
        // 正文已压缩，按有序哈希各写一次，不把字节数组转成 JSON。
        let meta = serde_json::to_vec(&active)?;
        let mut parts = vec![meta.as_slice()];
        for collector in active.values() {
            for hash in collector.pending_hashes() {
                parts.push(collector.compressed(&hash));
            }
        }
        let len: usize = parts.iter().map(|p| p.len() + 4).sum();
        ensure!(len <= SLOT, "进行中的补丁超过接管容量");
        let prev = self.header().load(Ordering::Acquire);
        let next = (!prev & SECOND) | len as u32;
        let mut buf = self.slot(next)?;
        for part in parts {
            buf[..4].copy_from_slice(&(part.len() as u32).to_le_bytes());
            buf[4..4 + part.len()].copy_from_slice(part);
            buf = &mut buf[4 + part.len()..];
        }
        self.header().store(next, Ordering::Release);
        self.slot(prev)?.fill(0);
        Ok(())
    }

    pub fn load(&mut self) -> Result<Projects> {
        let tag = self.header().load(Ordering::Acquire);
        let mut buf: &[u8] = self.slot(tag)?;
        if buf.is_empty() {
            return Ok(Projects::new());
        }
        let mut projects: Projects = serde_json::from_slice(take(&mut buf)?)?;
        for (project, collector) in &mut projects {
            ensure!(
                project.len() == 64 && project.bytes().all(|c| c.is_ascii_hexdigit()),
                "无效项目标识"
            );
            for hash in collector.pending_hashes() {
                collector.recover(hash, take(&mut buf)?)?;
            }
        }
        ensure!(buf.is_empty(), "接管数据长度不匹配");
        Ok(projects)
    }
}

fn take<'a>(buf: &mut &'a [u8]) -> Result<&'a [u8]> {
    let size = buf.split_off(..4).context("接管数据不完整")?;
    let len = u32::from_le_bytes(size.try_into()?) as usize;
    buf.split_off(..len).context("接管数据不完整")
}
