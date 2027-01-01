use crate::config::{self, Exclusions};
use crate::deadline::Deadline;
use crate::history::{self, Change, Changes};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime},
};

pub const LIMIT: usize = 1024 * 1024;
type Index = BTreeMap<String, String>;

pub fn digest(data: &[u8]) -> String {
    blake3::hash(data).to_hex().to_string()
}

fn excluded(name: &str) -> bool {
    let lower = name.to_lowercase();
    matches!(
        lower.as_str(),
        ".git"
            | ".svn"
            | ".codex"
            | ".winc"
            | ".ssh"
            | "node_modules"
            | "dist"
            | "build"
            | ".next"
            | "target"
            | "out"
            | ".venv"
            | "venv"
            | "__pycache__"
            | ".cache"
            | "coverage"
            | ".npmrc"
            | ".netrc"
            | "secrets.json"
            | "credentials.json"
            | "id_rsa"
            | "id_dsa"
            | "id_ecdsa"
            | "id_ecdsa_sk"
            | "id_ed25519"
            | "id_ed25519_sk"
    ) || lower.starts_with(".env")
        || lower.ends_with(".pem")
        || lower.ends_with(".key")
        || lower.ends_with(".pfx")
        || lower.ends_with(".p12")
}

fn link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        meta.is_symlink()
    }
}

// 采集和恢复共用路径检查，防止借助父目录、符号链接、联接点或 NTFS 数据流越界。
pub fn safe_path(root: &Path, name: &Path) -> Result<PathBuf> {
    let mut path = root.to_path_buf();
    ensure!(!name.as_os_str().is_empty(), "空路径");
    for part in name.components() {
        let Component::Normal(value) = part else {
            anyhow::bail!("路径不在项目内")
        };
        let s = value.to_str().context("路径无法编码")?;
        ensure!(
            !excluded(s) && !s.contains(':') && !s.ends_with(['.', ' ']),
            "已排除路径"
        );
        path.push(value);
        match fs::symlink_metadata(&path) {
            Ok(meta) => ensure!(!link(&meta), "不处理链接"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(path)
}

pub fn read_text(path: &Path) -> Result<Option<Vec<u8>>> {
    let file = match fs::File::open(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= LIMIT as u64,
        "文件过大或非常规文件"
    );
    let mut bytes = Vec::new();
    file.take(LIMIT as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= LIMIT && !bytes.contains(&0) && std::str::from_utf8(&bytes).is_ok(),
        "非 UTF-8 文本或超限"
    );
    Ok(Some(bytes))
}

// 提示词仅用于关联回合，工具事件只接收 Codex 的原生补丁。
pub fn accepts(event: &Value) -> bool {
    match event["hook_event_name"].as_str() {
        Some("UserPromptSubmit") => true,
        Some("PreToolUse" | "PostToolUse") => event["tool_name"] == "apply_patch",
        _ => false,
    }
}

fn targets(event: &Value, root: &Path, cwd: &Path) -> Option<BTreeSet<String>> {
    let command = event["tool_input"]["command"].as_str()?.trim();
    if command.lines().next()? != "*** Begin Patch" || command.lines().last()? != "*** End Patch" {
        return None;
    }
    let mut names = BTreeSet::new();
    let mut update = None;
    for line in command.lines() {
        if !line.starts_with("*** ")
            || matches!(
                line,
                "*** Begin Patch" | "*** End Patch" | "*** End of File"
            )
        {
            continue;
        }
        let name = [
            "*** Update File: ",
            "*** Add File: ",
            "*** Delete File: ",
            "*** Move to: ",
        ]
        .iter()
        .find_map(|prefix| line.strip_prefix(prefix))?;
        // canonicalize 会在 Windows 路径前添加长路径前缀，补丁里的绝对路径通常没有。
        if name.trim().is_empty() {
            return None;
        }
        let path = cwd.join(name.trim().replace('/', "\\"));
        let plain_root = root.to_str()?.trim_start_matches(r"\\?\");
        let relative = path
            .strip_prefix(root)
            .or_else(|_| path.strip_prefix(plain_root))
            .ok()?;
        if relative
            .components()
            .any(|p| !matches!(p, Component::Normal(_)))
        {
            return None;
        }
        let name = relative.to_str()?.replace('/', "\\");
        if line.starts_with("*** Move to: ") {
            // 改名时两端可能含有相同的密钥，任一端被排除就跳过这次移动。
            let source: String = update.take()?;
            if source.split('\\').chain(name.split('\\')).any(excluded) {
                names.remove(&source);
                continue;
            }
        }
        update = line.starts_with("*** Update File: ").then(|| name.clone());
        names.insert(name);
    }
    if names.is_empty() {
        None
    } else {
        Some(names)
    }
}

// 只读取补丁声明的路径。文件名、长度和时间戳相同也可能是不同内容，必须重新校验正文。
fn read_targets(
    cache: &mut Collector,
    root: &Path,
    selected: &BTreeSet<String>,
    old: &Index,
    exclusions: &Exclusions,
    deadline: Deadline,
) -> Result<Index> {
    deadline.check()?;
    let mut index = Index::new();
    let mut size = 0usize;
    let mut compressor = None;
    for name in selected {
        ensure!(!cache.stopped.load(Ordering::Relaxed), "项目已关闭");
        deadline.check()?;
        let Ok(path) = safe_path(root, Path::new(name)) else {
            ensure!(!old.contains_key(name), "目标路径已变更");
            continue;
        };
        if config::blocked(&path, exclusions) {
            continue;
        }
        deadline.check()?;
        let content = read_text(&path)?;
        #[cfg(test)]
        if let Some(after_read) = cache.after_read {
            after_read(name);
        }
        // 同步读取可能阻塞到 Hook 返回之后，最后一个文件和不存在的文件也要检查。
        deadline.check()?;
        let Some(bytes) = content else {
            continue;
        };
        size += bytes.len();
        ensure!(size <= 256 * LIMIT, "本次补丁超过 256 MiB");

        let hash = digest(&bytes);
        if !cache.bodies.contains_key(&hash) {
            if compressor.is_none() {
                compressor = Some(zstd::bulk::Compressor::new(1)?);
            }
            let body = compressor
                .as_mut()
                .unwrap()
                .compress(&bytes)?
                .into_boxed_slice();
            // 限额优先留给正在处理的补丁，不让可复用缓存挤占本次需要的空间。
            if cache.other_bytes + cache.bytes + body.len() > 64 * LIMIT && !cache.recent.is_empty()
            {
                cache.recent.clear();
                let keep: BTreeSet<_> = index.values().chain(old.values()).collect();
                cache.release_except(&keep);
            }
            ensure!(
                cache.other_bytes + cache.bytes + body.len() <= 64 * LIMIT,
                "临时快照超过 64 MiB，已放弃本次记录"
            );
            cache.bytes += body.len();
            cache.bodies.insert(hash.clone(), body);
        }
        index.insert(name.clone(), hash);
    }
    deadline.check()?;
    Ok(index)
}

#[derive(Serialize, Deserialize)]
struct Pending {
    created: SystemTime,
    before: Index,
    selected: BTreeSet<String>,
    exclusions: Exclusions,
}

// 每个项目单独保存事件和正文，跨项目只共享内存额度。
#[derive(Default, Serialize, Deserialize)]
pub struct Collector {
    #[cfg(test)]
    #[serde(skip)]
    after_read: Option<fn(&str)>,
    pending: BTreeMap<String, Pending>,
    #[serde(skip)]
    bodies: BTreeMap<String, Box<[u8]>>,
    // 只给最近补丁的结束状态续期。索引和进行中的补丁共用 bodies，不复制正文。
    #[serde(skip)]
    recent: VecDeque<(String, Instant)>,
    prompts: BTreeMap<String, (String, SystemTime)>,
    #[serde(skip)]
    bytes: usize,
    #[serde(skip)]
    pub other_bytes: usize,
    epoch: i64,
    #[serde(skip)]
    pub stopped: Arc<AtomicBool>,
}

impl Collector {
    // 接管只需正在修改的文件和还没落库的提示词，已提交的正文由 SQLite 保存。
    pub fn in_flight(&self) -> bool {
        !self.pending.is_empty() || !self.prompts.is_empty()
    }

    pub fn pending_hashes(&self) -> BTreeSet<String> {
        self.pending
            .values()
            .flat_map(|p| p.before.values().cloned())
            .collect()
    }

    pub fn compressed(&self, hash: &str) -> &[u8] {
        &self.bodies[hash]
    }

    pub fn recover(&mut self, hash: String, body: &[u8]) -> Result<()> {
        let plain = zstd::bulk::decompress(body, LIMIT)?;
        ensure!(digest(&plain) == hash, "接管快照校验失败");
        self.bytes += body.len();
        self.bodies.insert(hash, body.into());
        Ok(())
    }

    pub fn trim_recent(&mut self) {
        self.recent.clear();
        self.release_except(&BTreeSet::new());
    }

    pub fn memory(&self) -> usize {
        self.bytes
    }

    fn release_except(&mut self, in_use: &BTreeSet<&String>) {
        let keep: BTreeSet<_> = self
            .pending
            .values()
            .flat_map(|p| p.before.values())
            .chain(self.recent.iter().map(|(hash, _)| hash))
            .collect();
        self.bodies
            .retain(|hash, _| keep.contains(hash) || in_use.contains(hash));
        self.bytes = self.bodies.values().map(|body| body.len()).sum();
    }

    // 保留最近使用的 128 份压缩正文，合计最多 8 MiB，计入 64 MiB 总上限。
    fn remember(&mut self, after: &Index) {
        let now = Instant::now();
        for hash in after.values() {
            self.recent.retain(|(key, _)| key != hash);
            self.recent.push_back((hash.clone(), now));
            if self.recent.len() > 128 {
                self.recent.pop_front();
            }
        }
        let mut size: usize = self
            .recent
            .iter()
            .map(|(key, _)| self.bodies[key].len())
            .sum();
        while size > 8 * LIMIT {
            let (key, _) = self.recent.pop_front().unwrap();
            size -= self.bodies[&key].len();
        }
    }

    pub fn has_cached_data(&self) -> bool {
        !self.pending.is_empty() || !self.recent.is_empty() || !self.prompts.is_empty()
    }

    pub fn expire(&mut self, db: &Connection) -> Result<()> {
        let epoch = history::epoch(db)?;
        if self.epoch != epoch {
            self.pending.clear();
            self.recent.clear();
            self.prompts.clear();
            self.epoch = epoch;
        }
        self.expire_memory();
        Ok(())
    }

    pub fn expire_memory(&mut self) {
        self.recent
            .retain(|(_, at)| at.elapsed() < Duration::from_secs(300));
        self.prompts.retain(|_, (_, at)| {
            at.elapsed()
                .is_ok_and(|age| age < Duration::from_secs(1800))
        });
        self.pending.retain(|_, p| {
            p.created
                .elapsed()
                .is_ok_and(|age| age < Duration::from_secs(1800))
        });
        self.release_except(&BTreeSet::new());
    }

    pub fn record(
        &mut self,
        db: &mut Connection,
        root: &Path,
        cwd: &Path,
        event: &Value,
        exclusions: &Exclusions,
        limits: crate::retention::Limits,
        deadline: Deadline,
    ) -> Result<bool> {
        deadline.check()?;
        if !accepts(event) {
            return Ok(false);
        }
        self.expire(db)?;
        deadline.check()?;
        let field = |key: &str| {
            event[key]
                .as_str()
                .filter(|s| !s.is_empty())
                .context("缺少事件标识")
        };
        let id = digest(format!("{}\0{}", field("session_id")?, field("turn_id")?).as_bytes());
        if event["hook_event_name"] == "UserPromptSubmit" {
            let prompt: String = event["prompt"]
                .as_str()
                .unwrap_or_default()
                .chars()
                .take(4096)
                .collect();
            // 等待写锁也消耗同一次请求的时间。事务超时回滚，不缓存过期提示词。
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            deadline.check()?;
            history::cleanup(&tx, limits)?;
            deadline.check()?;
            tx.commit()?;
            // 没有实际文件修改的回合不写入提示词。
            self.prompts.insert(id, (prompt, SystemTime::now()));
            if self.prompts.len() > 64 {
                let oldest = self
                    .prompts
                    .iter()
                    .min_by_key(|(_, (_, at))| *at)
                    .unwrap()
                    .0
                    .clone();
                self.prompts.remove(&oldest);
            }
            return Ok(false);
        }
        let tool = format!("{id}:{}", field("tool_use_id")?);
        let result = match event["hook_event_name"].as_str() {
            Some("PreToolUse") => {
                let done = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM done WHERE id=?)",
                    [&tool],
                    |r| r.get::<_, bool>(0),
                )?;
                if done || self.pending.contains_key(&tool) {
                    return Ok(false);
                }
                ensure!(self.pending.len() < 32, "等待中的工具调用过多");
                // 补丁不完整或包含越界路径时跳过，绝不回退到遍历整个项目。
                let Some(selected) = targets(event, root, cwd) else {
                    return Ok(false);
                };
                read_targets(self, root, &selected, &Index::new(), exclusions, deadline).and_then(
                    |before| {
                        deadline.check()?;
                        self.pending.insert(
                            tool,
                            Pending {
                                created: SystemTime::now(),
                                before,
                                selected,
                                exclusions: exclusions.clone(),
                            },
                        );
                        Ok(false)
                    },
                )
            }
            Some("PostToolUse") => self.finish(db, root, &id, &tool, exclusions, limits, deadline),
            _ => Ok(false),
        };
        // 成功、超时、读取出错都要释放本次不再引用的内容。
        self.release_except(&BTreeSet::new());
        result
    }

    fn finish(
        &mut self,
        db: &mut Connection,
        root: &Path,
        id: &str,
        tool: &str,
        exclusions: &Exclusions,
        limits: crate::retention::Limits,
        deadline: Deadline,
    ) -> Result<bool> {
        deadline.check()?;
        let Some(pending) = self.pending.remove(tool) else {
            return Ok(false);
        };
        if &pending.exclusions != exclusions {
            return Ok(false);
        }
        let before = pending.before;
        let after = read_targets(self, root, &pending.selected, &before, exclusions, deadline)?;
        self.remember(&after);
        let mut changes = Changes::new();
        for key in before.keys().chain(after.keys()) {
            if before.get(key) != after.get(key) {
                changes.insert(
                    key.clone(),
                    Change {
                        before: before.get(key).cloned(),
                        after: after.get(key).cloned(),
                    },
                );
            }
        }
        if changes.is_empty() || self.stopped.load(Ordering::Relaxed) {
            return Ok(false);
        }

        // 读取补丁期间不占写锁。清空历史和提交在同一个写事务边界上核对，防止旧内容重新出现。
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        deadline.check()?;
        if self.epoch != history::epoch(&tx)? {
            return Ok(false);
        }
        // 上个主进程可能已提交数据库，但还没确认回调就退出了。
        if tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM done WHERE id=?)",
            [tool],
            |row| row.get::<_, bool>(0),
        )? {
            self.prompts.remove(id);
            return Ok(false);
        }
        for change in changes.values() {
            for hash in change.before.iter().chain(change.after.iter()) {
                deadline.check()?;
                history::snapshot(&tx, hash, &self.bodies[hash])?;
            }
        }
        history::save(&tx, id, changes)?;
        if let Some((prompt, _)) = self.prompts.get(id) {
            tx.execute("UPDATE turns SET prompt=? WHERE id=?", params![prompt, id])?;
        }
        tx.execute("INSERT INTO done VALUES(?,unixepoch())", [tool])?;
        history::cleanup(&tx, limits)?;
        if self.stopped.load(Ordering::Relaxed) {
            return Ok(false);
        }
        deadline.check()?;
        tx.commit()?;
        self.prompts.remove(id);
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn timing_event() -> Value {
        json!({
            "hook_event_name":"PreToolUse", "session_id":"s", "turn_id":"t",
            "tool_use_id":"slow", "tool_name":"apply_patch",
            "tool_input":{"command":"*** Begin Patch\n*** Update File: a.txt\n*** Update File: b.txt\n*** End Patch"}
        })
    }

    fn pause_on_last_file(name: &str) {
        if name == "b.txt" {
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    #[test]
    fn slow_final_read_discards_entire_pre_and_allows_next_patch() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let mut db = history::open(&root.join("db"))?;
        let mut collector = Collector::default();
        let mut event = timing_event();
        let limits = crate::retention::Limits::default();
        let exclusions = Exclusions::new();
        fs::write(root.join("a.txt"), "original")?;
        fs::write(root.join("b.txt"), "original")?;
        collector.after_read = Some(pause_on_last_file);
        let error = collector
            .record(
                &mut db,
                root,
                root,
                &event,
                &exclusions,
                limits,
                Deadline::with_work_ms(180),
            )
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::TimedOut
        );
        assert!(collector.pending.is_empty() && collector.bodies.is_empty());
        assert_eq!(collector.bytes, 0);

        collector.after_read = None;
        fs::write(root.join("a.txt"), "changed after timeout")?;
        event["hook_event_name"] = json!("PostToolUse");
        assert!(!collector.record(
            &mut db,
            root,
            root,
            &event,
            &exclusions,
            limits,
            Deadline::start()
        )?);
        assert_eq!(history::count(&db)?, 0);

        event["tool_use_id"] = json!("fresh");
        event["hook_event_name"] = json!("PreToolUse");
        collector.record(
            &mut db,
            root,
            root,
            &event,
            &exclusions,
            limits,
            Deadline::start(),
        )?;
        fs::write(root.join("a.txt"), "new")?;
        event["hook_event_name"] = json!("PostToolUse");
        assert!(collector.record(
            &mut db,
            root,
            root,
            &event,
            &exclusions,
            limits,
            Deadline::start()
        )?);
        let rows = history::list(&db)?;
        assert_eq!(rows.len(), 1);
        let change = &rows[0].files["a.txt"];
        assert_eq!(history::text(&db, &change.before)?, "changed after timeout");
        assert_eq!(history::text(&db, &change.after)?, "new");
        Ok(())
    }

    #[test]
    fn slow_post_and_late_write_lock_do_not_commit() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let dir = root.join("db");
        let mut db = history::open(&dir)?;
        let mut collector = Collector::default();
        let limits = crate::retention::Limits::default();
        let exclusions = Exclusions::new();
        for test in ["read", "lock"] {
            let mut event = timing_event();
            event["tool_use_id"] = json!(test);
            collector.after_read = None;
            fs::write(root.join("a.txt"), "before")?;
            collector.record(
                &mut db,
                root,
                root,
                &event,
                &exclusions,
                limits,
                Deadline::start(),
            )?;
            fs::write(root.join("a.txt"), "after")?;
            event["hook_event_name"] = json!("PostToolUse");
            let holder = if test == "lock" {
                let lock = history::open(&dir)?;
                lock.execute_batch("BEGIN IMMEDIATE")?;
                Some(std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(300));
                    lock.execute_batch("ROLLBACK").unwrap();
                }))
            } else {
                // b.txt 不存在，读到“文件不存在”也可能在截止时间之后。
                collector.after_read = Some(pause_on_last_file);
                None
            };
            let err = collector
                .record(
                    &mut db,
                    root,
                    root,
                    &event,
                    &exclusions,
                    limits,
                    Deadline::with_work_ms(180),
                )
                .unwrap_err();
            if let Some(thread) = holder {
                thread.join().unwrap();
            }
            assert_eq!(
                err.downcast_ref::<std::io::Error>().unwrap().kind(),
                std::io::ErrorKind::TimedOut
            );
            assert!(collector.pending.is_empty());
            assert_eq!(history::count(&db)?, 0);
            assert_eq!(
                db.query_row("SELECT count(*) FROM done", [], |r| r.get::<_, i64>(0))?,
                0
            );
        }
        Ok(())
    }

    #[test]
    fn skips_unsafe_paths_and_private_files() {
        let temp = tempfile::tempdir().unwrap();
        for name in [
            "../outside",
            "C:\\outside",
            ".env.local",
            "nested/Secrets.JSON",
            "credentials.json",
            "certs/client.P12",
            "id_ecdsa",
            "id_ecdsa_sk",
            "id_dsa",
            "id_ed25519_sk",
            "id_ed25519",
            "a.txt:ads",
        ] {
            assert!(safe_path(temp.path(), Path::new(name)).is_err());
        }
    }

    #[test]
    fn mixed_patch_skips_sensitive_contents_before_cache_and_storage() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("demo");
        fs::create_dir(&root)?;
        let mut db = history::open(&tmp.path().join("db"))?;
        let mut collector = Collector::default();
        let limits = crate::retention::Limits::default();
        let exclusions = Exclusions::new();
        let mut event = json!({
            "hook_event_name":"PreToolUse", "session_id":"s", "turn_id":"t",
            "tool_use_id":"mixed", "tool_name":"apply_patch",
            "tool_input":{"command":concat!(
                "*** Begin Patch\n*** Update File: Secrets.JSON\n",
                "*** Add File: credentials.json\n*** Delete File: id_ecdsa\n",
                "*** Add File: cert.p12\n*** Add File: secrets.example.json\n*** End Patch"
            )}
        });
        fs::write(root.join("Secrets.JSON"), "before")?;
        fs::write(root.join("id_ecdsa"), "private")?;
        collector.record(
            &mut db,
            &root,
            &root,
            &event,
            &exclusions,
            limits,
            Deadline::start(),
        )?;
        assert!(collector.bodies.is_empty());

        fs::write(root.join("Secrets.JSON"), "after")?;
        fs::write(root.join("credentials.json"), "credentials")?;
        fs::remove_file(root.join("id_ecdsa"))?;
        fs::write(root.join("cert.p12"), "certificate")?;
        fs::write(root.join("secrets.example.json"), "example")?;
        event["hook_event_name"] = json!("PostToolUse");
        assert!(collector.record(
            &mut db,
            &root,
            &root,
            &event,
            &exclusions,
            limits,
            Deadline::start()
        )?);
        let turns = history::list(&db)?;
        assert_eq!(turns[0].files.len(), 1);
        assert!(turns[0].files.contains_key("secrets.example.json"));
        let count: i64 = db.query_row("SELECT count(*) FROM blobs", [], |row| row.get(0))?;
        assert_eq!(count, 1);
        assert_eq!(collector.bodies.len(), 1);
        Ok(())
    }

    #[test]
    fn moves_with_a_sensitive_endpoint_skip_both_paths() {
        let root = Path::new(r"D:\demo");
        let event = json!({"tool_input":{"command":concat!(
            "*** Begin Patch\n*** Update File: config/secrets.json\n*** Move to: new.json\n",
            "*** Update File: old.json\n*** Move to: Credentials.JSON\n",
            "*** Update File: keep.txt\n*** End Patch"
        )}});
        assert_eq!(
            targets(&event, root, root).unwrap(),
            BTreeSet::from(["keep.txt".into()])
        );
    }

    #[test]
    fn patch_and_restore_add_delete_with_conflict() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("demo");
        fs::create_dir(&root)?;
        let dir = tmp.path().join("db");
        let mut db = history::open(&dir)?;
        let mut collector = Collector::default();
        let limits = crate::retention::Limits::default();
        let mut event = json!({
            "hook_event_name":"PreToolUse", "session_id":"session", "turn_id":"turn",
            "tool_use_id":"tool", "tool_name":"apply_patch",
            "tool_input":{"command":"*** Begin Patch\n*** Delete File: removed\n*** Update File: edited\n*** Add File: added\n*** End Patch"}
        });
        fs::write(root.join("removed"), "old")?;
        fs::write(root.join("edited"), "original")?;
        collector.record(
            &mut db,
            &root,
            &root,
            &event,
            &Exclusions::new(),
            limits,
            Deadline::start(),
        )?;
        history::cleanup(&db, limits)?;
        fs::remove_file(root.join("removed"))?;
        fs::write(root.join("added"), "new")?;
        fs::write(root.join("edited"), "tool")?;
        fs::write(root.join(".env"), "ignored")?;
        event["hook_event_name"] = json!("PostToolUse");
        collector.record(
            &mut db,
            &root,
            &root,
            &event,
            &Exclusions::new(),
            limits,
            Deadline::start(),
        )?;
        let turns = history::list(&db)?;
        assert_eq!(turns[0].files.len(), 3);
        fs::write(root.join("edited"), "manual")?;
        history::restore(&mut db, &root, &turns[0], None, limits)?;
        assert_eq!(fs::read_to_string(root.join("edited"))?, "manual");
        assert_eq!(fs::read_to_string(root.join("removed"))?, "old");
        assert!(!root.join("added").exists());

        let undo = history::list(&db)?
            .into_iter()
            .find(|t| t.id.starts_with("restore-"))
            .unwrap();
        assert_eq!(undo.files.len(), 2);
        history::restore(&mut db, &root, &undo, None, limits)?;
        assert_eq!(fs::read_to_string(root.join("added"))?, "new");
        assert!(!root.join("removed").exists());
        Ok(())
    }

    #[test]
    fn pending_memory_is_shared_and_invalidated_on_clear() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("demo");
        fs::create_dir(&root)?;
        let dir = tmp.path().join("db");
        let mut db = history::open(&dir)?;
        let mut cache = Collector::default();
        let excluded = Exclusions::new();
        let limits = crate::retention::Limits::default();
        fs::write(root.join("one.txt"), "same")?;
        fs::write(root.join("two.txt"), "same")?;
        let mut event = json!({
            "hook_event_name":"PreToolUse", "session_id":"s","turn_id":"t",
            "tool_use_id":"call1","tool_name":"apply_patch",
            "tool_input":{"command":"*** Begin Patch\n*** Update File: one.txt\n*** Update File: two.txt\n*** End Patch"}
        });
        cache.record(
            &mut db,
            &root,
            &root,
            &event,
            &excluded,
            limits,
            Deadline::start(),
        )?;
        event["tool_use_id"] = json!("call2");
        cache.record(
            &mut db,
            &root,
            &root,
            &event,
            &excluded,
            limits,
            Deadline::start(),
        )?;
        assert_eq!(cache.pending.len(), 2);
        assert_eq!(cache.bodies.len(), 1);
        assert!(cache.bytes > 0);
        for p in cache.pending.values_mut() {
            p.created -= Duration::from_secs(1801);
        }
        cache.expire(&db)?;
        assert!(!cache.has_cached_data());
        assert_eq!(cache.bytes, 0);

        cache.record(
            &mut db,
            &root,
            &root,
            &event,
            &excluded,
            limits,
            Deadline::start(),
        )?;
        crate::retention::clear(tmp.path(), &dir, crate::retention::Scope::Current)?;
        fs::write(root.join("one.txt"), "changed after clear")?;
        event["hook_event_name"] = json!("PostToolUse");
        assert!(!cache.record(
            &mut db,
            &root,
            &root,
            &event,
            &excluded,
            limits,
            Deadline::start()
        )?);
        assert_eq!(cache.bytes, 0);
        assert_eq!(history::count(&db)?, 0);
        Ok(())
    }

    #[test]
    fn unrelated_events_and_invalid_patches_have_no_fallback() -> Result<()> {
        let home = tempfile::tempdir()?;
        let root = home.path().join("demo");
        fs::create_dir(&root)?;
        fs::write(root.join("unrelated"), "unchanged")?;
        let mut db = history::open(&home.path().join("db"))?;
        let mut cache = Collector::default();
        let mut event = json!({
            "hook_event_name":"PreToolUse", "session_id":"s", "turn_id":"t", "tool_use_id":"a",
            "tool_name":"Bash", "tool_input":{"command":"*** Begin Patch\n*** Update File: unrelated\n*** End Patch"}
        });
        let limits = crate::retention::Limits::default();
        let excluded = Exclusions::new();
        for tool in ["Bash", "exec_command", "mcp__tool", "apply_patch_extra"] {
            event["tool_name"] = json!(tool);
            assert!(!accepts(&event));
            cache.record(
                &mut db,
                &root,
                &root,
                &event,
                &excluded,
                limits,
                Deadline::start(),
            )?;
        }
        event["tool_name"] = json!("apply_patch");
        for cmd in [
            "pwd",
            "*** Begin Patch\n*** Update File: unrelated",
            "*** Begin Patch\n*** Unknown: unrelated\n*** End Patch",
            "*** Begin Patch\n*** End Patch",
        ] {
            event["tool_input"]["command"] = json!(cmd);
            cache.record(
                &mut db,
                &root,
                &root,
                &event,
                &excluded,
                limits,
                Deadline::start(),
            )?;
        }
        assert!(!cache.has_cached_data());
        assert!(cache.bodies.is_empty());
        assert_eq!(history::count(&db)?, 0);
        Ok(())
    }

    #[test]
    fn cache_reuses_verified_contents_and_detects_equal_size_manual_edits() -> Result<()> {
        let home = tempfile::tempdir()?;
        let root = home.path().join("demo");
        fs::create_dir(&root)?;
        let file = root.join("a.txt");
        fs::write(&file, "old")?;
        let mut db = history::open(&home.path().join("db"))?;
        let mut cache = Collector::default();
        let limits = crate::retention::Limits::default();
        let excluded = Exclusions::new();
        let mut event = json!({
            "hook_event_name":"UserPromptSubmit","prompt":"first","session_id":"s","turn_id":"t1","tool_use_id":"1",
            "tool_name":"apply_patch", "tool_input":{"command":"*** Begin Patch\n*** Update File: a.txt\n*** End Patch"}
        });
        cache.record(
            &mut db,
            &root,
            &root,
            &event,
            &excluded,
            limits,
            Deadline::start(),
        )?;
        assert_eq!(
            db.query_row("SELECT count(*) FROM turns", [], |r| r.get::<_, i64>(0))?,
            0
        );
        event["hook_event_name"] = json!("PreToolUse");
        cache.record(
            &mut db,
            &root,
            &root,
            &event,
            &excluded,
            limits,
            Deadline::start(),
        )?;
        fs::write(&file, "new")?;
        event["hook_event_name"] = json!("PostToolUse");
        cache.record(
            &mut db,
            &root,
            &root,
            &event,
            &excluded,
            limits,
            Deadline::start(),
        )?;
        assert_eq!(history::list(&db)?[0].prompt, "first");
        let hash = digest(b"new");
        let cached = cache.bodies[&hash].as_ptr();

        event["tool_use_id"] = json!("2");
        event["hook_event_name"] = json!("PreToolUse");
        cache.record(
            &mut db,
            &root,
            &root,
            &event,
            &excluded,
            limits,
            Deadline::start(),
        )?;
        assert_eq!(cache.bodies[&hash].as_ptr(), cached);
        event["hook_event_name"] = json!("PostToolUse");
        assert!(!cache.record(
            &mut db,
            &root,
            &root,
            &event,
            &excluded,
            limits,
            Deadline::start()
        )?);

        let modified = fs::metadata(&file)?.modified()?;
        fs::write(&file, "alt")?;
        fs::File::options()
            .write(true)
            .open(&file)?
            .set_modified(modified)?;
        event["turn_id"] = json!("t2");
        event["tool_use_id"] = json!("3");
        event["hook_event_name"] = json!("PreToolUse");
        cache.record(
            &mut db,
            &root,
            &root,
            &event,
            &excluded,
            limits,
            Deadline::start(),
        )?;
        fs::write(&file, "end")?;
        event["hook_event_name"] = json!("PostToolUse");
        cache.record(
            &mut db,
            &root,
            &root,
            &event,
            &excluded,
            limits,
            Deadline::start(),
        )?;
        let turns = history::list(&db)?;
        assert_eq!(history::text(&db, &turns[0].files["a.txt"].before)?, "alt");
        for (_, at) in &mut cache.recent {
            *at -= Duration::from_secs(301);
        }
        cache.expire(&db)?;
        assert_eq!(cache.bytes, 0);
        Ok(())
    }

    #[test]
    fn move_includes_both_paths() {
        let event = json!({"tool_name":"apply_patch","tool_input":{"command":
            "*** Begin Patch\n*** Update File: old.txt\n*** Move to: nested/new.txt\n*** End Patch"
        }});
        let root = Path::new(r"D:\demo");
        let paths = targets(&event, root, root).unwrap();
        assert_eq!(
            paths,
            BTreeSet::from(["old.txt".into(), r"nested\new.txt".into()])
        );
    }
}
