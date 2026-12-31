use crate::{capture::Collector, config, data_dir, history, retention::Limits};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs::{self, File, TryLockError},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::Duration,
};
use tempfile::NamedTempFile;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions},
    runtime::Builder,
    sync::oneshot,
    time::{sleep, timeout},
};

pub const MAX_INPUT: usize = 8 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Endpoint {
    name: [u8; 16],
    server: [u8; 32],
    client: [u8; 32],
}

impl Endpoint {
    fn new() -> Result<Self> {
        let mut ep = Self {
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

// Hook 只向当前用户目录登记的本机管道发送数据，双方核对本次启动的随机凭据。
pub fn forward(dir: &Path, data: &[u8], starting: bool) -> Result<()> {
    ensure!(data.len() <= MAX_INPUT, "Hook 输入过大");
    let runtime = Builder::new_current_thread().enable_all().build()?;
    runtime.block_on(async {
        // 预留 Codex 启动命令解释器、回收进程的时间。超时后插件放弃本次回调。
        timeout(Duration::from_secs(4), async {
            let mut attempts = 0;
            let (mut pipe, ep) = loop {
                let registered = fs::read(dir.join("endpoint.json"));
                if let Ok(raw) = registered {
                    let ep: Endpoint = serde_json::from_slice(&raw)?;
                    match ClientOptions::new().open(ep.path()) {
                        Ok(pipe) => break (pipe, ep),
                        Err(e)
                            if e.kind() == ErrorKind::NotFound || e.raw_os_error() == Some(231) => {
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
                // 主窗口刚关闭或前一次扫描尚未完成，给接管窗口留出时间。
                attempts += 1;
                ensure!(attempts <= 50, "接收端未能及时启动");
                if !starting && !crate::project_open(dir)? && !crate::terminal::listening(dir)? {
                    return Ok(());
                }
                sleep(Duration::from_millis(30)).await;
            };
            let mut greeting = [0; 32];
            pipe.read_exact(&mut greeting).await?;
            ensure!(greeting == ep.server, "接收端身份不匹配");
            pipe.write_all(&ep.client).await?;
            pipe.write_u32_le(data.len() as u32).await?;
            pipe.write_all(data).await?;
            // PreToolUse 必须等到旧内容就绪，Codex 才能继续修改文件。
            let ok = pipe.read_u8().await?;
            pipe.write_u8(1).await?;
            ensure!(ok == 1, "本次采集未完成");
            Ok(())
        })
        .await
        .context("等待时间线响应超时")?
    })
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

fn handle(
    collector: &mut Collector,
    db: &mut rusqlite::Connection,
    root: &Path,
    dir: &Path,
    event: &Value,
) -> Result<()> {
    if !crate::capture::accepts(event) {
        return Ok(());
    }
    let cwd = Path::new(event["cwd"].as_str().context("缺少 cwd")?).canonicalize()?;
    ensure!(cwd.starts_with(root), "事件不属于当前项目");
    let excluded = config::exclusions()?;
    if config::blocked(&cwd, &excluded)
        || (!dir.join("enabled").is_file() && !config::global_dir()?.join("enabled").is_file())
    {
        return Ok(());
    }
    let limits = Limits::load(&data_dir()?)?;
    if collector.record(db, root, &cwd, event, &excluded, limits)? {
        fs::write(dir.join("updated"), b"1")?;
    }
    Ok(())
}

struct Registration(PathBuf);

impl Drop for Registration {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub async fn listen_terminal(root: PathBuf, dir: PathBuf) -> Result<()> {
    listen(root, dir, Arc::new(AtomicBool::new(false)), None).await
}

async fn listen(
    root: PathBuf,
    dir: PathBuf,
    stopped: Arc<AtomicBool>,
    ready: Option<mpsc::Sender<Result<()>>>,
) -> Result<()> {
    let owner = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("pipe.lock"))?;
    let automatic = ready.is_none();
    let mut ready = ready;
    loop {
        match owner.try_lock() {
            Ok(()) => break,
            // 首条消息并发到达时，只允许一个自动采集器持有项目的管道。
            Err(TryLockError::WouldBlock) if automatic => return Ok(()),
            Err(TryLockError::WouldBlock) => {
                if let Some(sender) = ready.take() {
                    let _ = sender.send(Ok(()));
                }
                sleep(Duration::from_millis(400)).await;
            }
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
    }

    // 同项目的多个窗口共用一个接收端，避免前后两次回调分发给不同的内存缓存。
    let mut db = history::open(&dir)?;
    let mut collector = Collector::default();
    collector.stopped = stopped;
    let mut sessions = crate::terminal::Sessions::new();
    let ep = Endpoint::new()?;
    let mut pipe = ServerOptions::new()
        .first_pipe_instance(true)
        .reject_remote_clients(true)
        .max_instances(1)
        .create(ep.path())?;
    let mut file = NamedTempFile::new_in(&dir)?;
    file.write_all(&serde_json::to_vec(&ep)?)?;
    let path = dir.join("endpoint.json");
    file.persist(&path)?;
    let _registration = Registration(path);
    if let Some(sender) = ready {
        let _ = sender.send(Ok(()));
    }

    loop {
        tokio::select! {
            connected = pipe.connect() => connected?,
            done = sessions.finished(), if automatic => {
                if done {
                    return Ok(());
                }
                continue;
            },
            _ = sleep(Duration::from_secs(60)), if collector.has_cached_data() => {
                collector.expire(&db)?;
                continue;
            }
        }
        if let Ok(Ok(event)) = timeout(Duration::from_secs(2), receive(&mut pipe, &ep)).await {
            let result = (|| {
                // 界面打开后可继续接收桌面端事件。仅自动运行时只认已登记的终端会话。
                if automatic && !crate::project_open(&dir)? && !sessions.accept(&event)? {
                    return Ok(());
                }
                handle(&mut collector, &mut db, &root, &dir, &event)
            })();
            if let Err(e) = &result {
                eprintln!("edit-timeline-codex · {e:#}");
            }
            // 客户端确认收到响应后再断开，否则 Windows 可能丢掉尚未读取的字节。
            let _ = timeout(Duration::from_secs(1), async {
                pipe.write_u8(u8::from(result.is_ok())).await?;
                pipe.read_u8().await
            })
            .await;
        }
        let _ = pipe.disconnect();
    }
}

pub struct Receiver {
    stopped: Arc<AtomicBool>,
    stop: Option<oneshot::Sender<()>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Receiver {
    pub fn start(root: &Path, dir: &Path) -> Result<Self> {
        let root = root.to_owned();
        let dir = dir.to_owned();
        let (send, ready) = mpsc::channel();
        let (stop, exit) = oneshot::channel();
        let stopped = Arc::new(AtomicBool::new(false));
        let flag = stopped.clone();
        let runtime = Builder::new_current_thread().enable_all().build()?;
        let worker = thread::spawn(move || {
            runtime.block_on(async {
                tokio::select! {
                    _ = exit => {},
                    result = listen(root,dir,flag,Some(send.clone())) => {
                        if let Err(error) = result {
                            eprintln!("edit-timeline-codex · 接收端已停止 · {error:#}");
                            let _ = send.send(Err(error));
                        }
                    }
                }
            });
        });
        ready.recv()??;
        Ok(Self {
            stopped,
            stop: Some(stop),
            worker: Some(worker),
        })
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
