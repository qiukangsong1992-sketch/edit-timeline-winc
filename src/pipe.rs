//! 同一用户、同一安装的 MCP 连接共享一把主锁和一条命名管道。
//! 主进程直接在内存中投递事件，其他连接经管道转发。一个线程负责排序、快照和提交。
use crate::{
    capture, config, data_dir,
    handoff::{self, Journal, Projects},
    history,
    retention::Limits,
    terminal,
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs::{self, File, TryLockError},
    io::{self, ErrorKind, Write},
    os::windows::io::OwnedHandle,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};
use tempfile::NamedTempFile;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions},
    runtime::{Builder, Runtime},
    sync::mpsc as queue,
    time::{sleep, timeout},
};

pub const MAX_INPUT: usize = 8 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Endpoint {
    pid: u32,
    name: [u8; 16],
    server: [u8; 32],
    client: [u8; 32],
}

impl Endpoint {
    fn new() -> Result<Self> {
        let mut ep = Self {
            pid: std::process::id(),
            name: [0; 16],
            server: [0; 32],
            client: [0; 32],
        };
        for bytes in [&mut ep.name[..], &mut ep.server[..], &mut ep.client[..]] {
            getrandom::fill(bytes).map_err(|e| anyhow::anyhow!("无法生成管道凭据 · {e}"))?;
        }
        Ok(ep)
    }

    fn path(&self) -> String {
        format!(
            r"\\.\pipe\edit-timeline-codex-{:032x}",
            u128::from_le_bytes(self.name)
        )
    }
}

pub struct Router {
    dir: PathBuf,
    mapping: Arc<OwnedHandle>,
    runtime: Runtime,
    leader: Option<Receiver>,
}

impl Router {
    pub fn new(channel: &str) -> Result<Self> {
        let login = terminal::logon_id().context("无法确认登录会话")?;
        let base = data_dir()?;
        let scope = capture::digest(
            format!("v1\0{login:?}\0{}\0{channel}", crate::project_id(&base)).as_bytes(),
        );
        Ok(Self {
            dir: base.join(format!("mcp-{scope}")),
            mapping: Arc::new(handoff::open(&scope)?),
            runtime: Builder::new_current_thread().enable_all().build()?,
            leader: None,
        })
    }

    fn elect(&mut self, root: &Path, deadline: Instant) -> Result<bool> {
        // Winc 退出后多个连接仍可能同时收到事件。此时没有服务端，不能把
        // 其他连接短暂持有的选举锁当成已就绪的接收器。
        let endpoint = self.dir.join("endpoint.json");
        if !endpoint.is_file()
            && !crate::project_open(&crate::workspace(root)?)?
            && terminal::running_editor().is_none()
        {
            return Ok(false);
        }
        if self
            .leader
            .as_ref()
            .is_some_and(|l| !l.worker.is_finished())
        {
            return Ok(true);
        }
        self.leader = None;
        fs::create_dir_all(&self.dir)?;
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir.join("owner.lock"))?;
        match file.try_lock() {
            Err(TryLockError::WouldBlock) => return Ok(true),
            Err(TryLockError::Error(e)) => return Err(e.into()),
            Ok(()) => {}
        }
        let editor = terminal::running_editor();
        if editor.is_none() && !crate::project_open(&crate::workspace(root)?)? {
            // 上一位主进程异常结束，同时 Winc 已退出，不能跨窗口恢复旧补丁。
            Journal::attach(&self.mapping, file)?.clear();
            let _ = fs::remove_file(endpoint);
            return Ok(false);
        }
        self.leader = Some(Receiver::start(
            self.dir.clone(),
            file,
            self.mapping.clone(),
            editor,
            deadline,
        )?);
        Ok(true)
    }

    pub fn dispatch(&mut self, event: Value) -> Result<()> {
        let path = Path::new(event["cwd"].as_str().context("缺少 cwd")?);
        ensure!(path.is_absolute(), "工作目录必须为绝对路径");
        let cwd = path.canonicalize()?;
        let Some(root) = terminal::enabled_root(&cwd)? else {
            return Ok(());
        };
        // 一次 Hook 只用一个等待期限。旧管道失效时，锁可能还在释放，
        // 也可能有别的连接刚抢到锁、尚未发布自己的管道。
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut payload = None;
        loop {
            if !self.elect(&root, deadline)? {
                return Ok(());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::from(ErrorKind::TimedOut).into());
            }
            let result = if let Some(leader) = &self.leader {
                let result = leader.submit(event.clone(), remaining);
                // 已交给存活的本地接收器时，直接返回采集结果，不重试业务错误。
                if !leader.sender.is_closed() {
                    return result;
                }
                result
            } else {
                let data = match &payload {
                    Some(data) => data,
                    None => {
                        let data = serde_json::to_vec(&event)?;
                        ensure!(data.len() <= MAX_INPUT, "Hook 输入过大");
                        payload.insert(data)
                    }
                };
                self.runtime.block_on(forward(&self.dir, data, remaining))
            };
            let Err(error) = result else { return Ok(()) };
            // 身份校验、事件处理等错误不能重发。主进程在应答前退出时，
            // 重选后重发同一个事件，已提交的操作由 done 表去重。
            if !error
                .downcast_ref::<io::Error>()
                .is_some_and(transient_pipe_error)
                || Instant::now() >= deadline
            {
                if !crate::project_open(&crate::workspace(&root)?)?
                    && terminal::running_editor().is_none()
                {
                    return Ok(());
                }
                return Err(error);
            }
            thread::sleep(
                Duration::from_millis(8).min(deadline.saturating_duration_since(Instant::now())),
            );
        }
    }
}

fn transient_pipe_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::BrokenPipe
            | ErrorKind::UnexpectedEof
            | ErrorKind::NotFound
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
    ) || matches!(error.raw_os_error(), Some(32 | 33 | 231 | 232 | 233))
}

async fn forward(dir: &Path, data: &[u8], remaining: Duration) -> Result<()> {
    timeout(remaining, async {
        let ep: Endpoint = serde_json::from_slice(&fs::read(dir.join("endpoint.json"))?)?;
        let mut pipe = ClientOptions::new().open(ep.path())?;
        let mut greeting = [0; 32];
        pipe.read_exact(&mut greeting).await?;
        ensure!(greeting == ep.server, "接收端身份不匹配");
        pipe.write_all(&ep.client).await?;
        pipe.write_u32_le(data.len() as u32).await?;
        pipe.write_all(data).await?;
        // PreToolUse 必须等到旧内容就绪，Codex 才能继续修改文件。
        let ok = pipe.read_u8().await?;
        // 已收到明确结果后，即使对端在最后的确认前退出也无需再次投递。
        let _ = pipe.write_u8(1).await;
        ensure!(ok == 1, "本次采集未完成");
        Ok(())
    })
    .await
    .context("等待时间线响应超时")?
}

async fn receive(pipe: &mut NamedPipeServer, ep: &Endpoint) -> Result<Value> {
    pipe.write_all(&ep.server).await?;
    let mut token = [0; 32];
    pipe.read_exact(&mut token).await?;
    ensure!(token == ep.client, "管道凭据无效");
    let len = pipe.read_u32_le().await? as usize;
    ensure!(len <= MAX_INPUT, "Hook 输入过大");
    let mut raw = vec![0; len];
    pipe.read_exact(&mut raw).await?;
    Ok(serde_json::from_slice(&raw)?)
}

// 每个项目独立一个 Collector。共享进程最多缓存 64 MiB 压缩正文，
// 优先释放已经入库的历史正文，未完成的补丁不能被逐出。
struct Hub {
    projects: Projects,
    connections: BTreeMap<String, rusqlite::Connection>,
    stopped: Arc<AtomicBool>,
    manual_only: bool,
}

impl Hub {
    fn handle(&mut self, event: &Value) -> Result<()> {
        if !capture::accepts(event) || self.stopped.load(Ordering::Relaxed) {
            return Ok(());
        }
        let cwd = Path::new(event["cwd"].as_str().context("缺少 cwd")?).canonicalize()?;
        let Some(root) = terminal::enabled_root(&cwd)? else {
            return Ok(());
        };
        let key = crate::project_id(&root);
        let dir = data_dir()?.join(&key);
        if self.manual_only && !crate::project_open(&dir)? {
            return Ok(());
        }
        // 没有起点的结束事件不打开数据库或生成记录。
        if event["hook_event_name"] == "PostToolUse" && !self.projects.contains_key(&key) {
            return Ok(());
        }
        if !self.connections.contains_key(&key) {
            self.connections.insert(key.clone(), history::open(&dir)?);
        }
        let db = self.connections.get_mut(&key).unwrap();
        let excluded = config::exclusions()?;
        let limits = Limits::load(&data_dir()?)?;
        if self.projects.values().map(|p| p.memory()).sum::<usize>() > 48 * capture::LIMIT {
            for project in self.projects.values_mut() {
                project.trim_recent();
            }
        }
        let other_bytes = self
            .projects
            .iter()
            .filter(|(id, _)| **id != key)
            .map(|(_, project)| project.memory())
            .sum();
        let collector = self.projects.entry(key.clone()).or_default();
        collector.stopped = self.stopped.clone();
        collector.other_bytes = other_bytes;
        if collector.record(db, &root, &cwd, event, &excluded, limits)? {
            fs::write(dir.join("updated"), b"1")?;
        }
        Ok(())
    }

    fn expire(&mut self) -> Result<()> {
        for (key, collector) in &mut self.projects {
            if let Some(db) = self.connections.get(key) {
                collector.expire(db)?;
            } else {
                collector.expire_memory();
            }
        }
        self.projects.retain(|_, c| c.has_cached_data());
        self.connections
            .retain(|key, _| self.projects.contains_key(key));
        Ok(())
    }
}

struct Registration(PathBuf);

struct Request {
    event: Value,
    reply: mpsc::Sender<Result<()>>,
}

impl Registration {
    async fn publish(dir: &Path, ep: &Endpoint, deadline: Instant) -> Result<Self> {
        let path = dir.join("endpoint.json");
        let mut file = NamedTempFile::new_in(dir)?;
        file.write_all(&serde_json::to_vec(ep)?)?;
        loop {
            match file.persist(&path) {
                Ok(_) => return Ok(Self(path)),
                // Windows 上旧登记文件可能仍被读取，替换会短暂返回
                // ACCESS_DENIED / SHARING_VIOLATION / LOCK_VIOLATION。
                Err(err)
                    if matches!(err.error.raw_os_error(), Some(5 | 32 | 33))
                        && Instant::now() < deadline =>
                {
                    // 保留主锁和同一份临时文件，避免重选、重建管道或暴露半份凭据。
                    file = err.file;
                    sleep(Duration::from_millis(15)).await;
                }
                Err(err) => return Err(err.error).context("发布时间线管道失败"),
            }
        }
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

async fn listen(
    dir: PathBuf,
    owner: File,
    mapping: Arc<OwnedHandle>,
    editor: Option<OwnedHandle>,
    stopped: Arc<AtomicBool>,
    ready: mpsc::Sender<Result<()>>,
    mut local: queue::UnboundedReceiver<Request>,
    deadline: Instant,
) -> Result<()> {
    let mut journal = Journal::attach(&mapping, owner)?;
    let mut projects = journal.load().context("恢复进行中的补丁失败")?;
    for state in projects.values_mut() {
        state.expire_memory();
    }
    let manual_only = editor.is_none();
    let mut hub = Hub {
        projects,
        connections: BTreeMap::new(),
        stopped: stopped.clone(),
        manual_only,
    };
    let ep = Endpoint::new()?;
    let mut pipe = ServerOptions::new()
        .first_pipe_instance(true)
        .reject_remote_clients(true)
        .max_instances(1)
        .create(ep.path())?;
    let _registration = Registration::publish(&dir, &ep, deadline).await?;
    let closed = editor
        .map(|editor| terminal::watch_editor(editor, stopped))
        .transpose()?;
    let mut exit = Box::pin(async move {
        match closed {
            Some(rx) => {
                let _ = rx.await;
            }
            None => std::future::pending::<()>().await,
        }
    });
    if ready.send(Ok(())).is_err() {
        return Ok(());
    }

    let mut cleanup = tokio::time::interval(Duration::from_secs(60));
    cleanup.tick().await;
    loop {
        tokio::select! {
            _ = &mut exit => {
                journal.clear();
                return Ok(());
            }
            request = local.recv() => {
                // 标准输入关闭时不清除交接区，其他连接可能还在等待 PostToolUse。
                let Some(request) = request else { return Ok(()) };
                let result = hub.handle(&request.event).and_then(|_| journal.save(&hub.projects));
                let _ = request.reply.send(result);
                continue;
            }
            _ = cleanup.tick(), if !hub.projects.is_empty() => {
                hub.expire()?;
                journal.save(&hub.projects)?;
                continue;
            }
            connected = pipe.connect() => connected?,
        }
        if let Ok(Ok(event)) = timeout(Duration::from_secs(2), receive(&mut pipe, &ep)).await {
            let result = hub.handle(&event).and_then(|_| journal.save(&hub.projects));
            if let Err(e) = &result {
                eprintln!("edit-timeline-codex · {e:#}");
            }
            let _ = timeout(Duration::from_secs(1), async {
                pipe.write_u8(u8::from(result.is_ok())).await?;
                pipe.read_u8().await
            })
            .await;
        }
        let _ = pipe.disconnect();
    }
}

struct Receiver {
    sender: queue::UnboundedSender<Request>,
    worker: thread::JoinHandle<()>,
}

impl Receiver {
    fn submit(&self, event: Value, remaining: Duration) -> Result<()> {
        let (reply, result) = mpsc::channel();
        self.sender
            .send(Request { event, reply })
            .map_err(|_| io::Error::from(ErrorKind::BrokenPipe))?;
        result.recv_timeout(remaining).map_err(|err| match err {
            mpsc::RecvTimeoutError::Timeout => io::Error::from(ErrorKind::TimedOut),
            mpsc::RecvTimeoutError::Disconnected => io::Error::from(ErrorKind::BrokenPipe),
        })?
    }

    fn start(
        dir: PathBuf,
        owner: File,
        mapping: Arc<OwnedHandle>,
        editor: Option<OwnedHandle>,
        deadline: Instant,
    ) -> Result<Self> {
        let (send, ready) = mpsc::channel();
        let (sender, local) = queue::unbounded_channel();
        let stopped = Arc::new(AtomicBool::new(false));
        let runtime = Builder::new_current_thread().enable_all().build()?;
        let worker = thread::spawn(move || {
            let result = runtime.block_on(listen(
                dir,
                owner,
                mapping,
                editor,
                stopped,
                send.clone(),
                local,
                deadline,
            ));
            if let Err(error) = result {
                let _ = send.send(Err(error));
            }
        });
        ready.recv_timeout(deadline.saturating_duration_since(Instant::now()))??;
        Ok(Self { sender, worker })
    }
}
