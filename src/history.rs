use anyhow::{ensure, Context, Result};
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, io::Write, path::Path, time::Duration};
use tempfile::NamedTempFile;

use crate::capture::{digest, read_text, safe_path, LIMIT};

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct Change {
    pub before: Option<String>,
    pub after: Option<String>,
}

pub type Changes = BTreeMap<String, Change>;

pub struct Turn {
    pub id: String,
    pub time: i64,
    pub prompt: String,
    pub pinned: bool,
    pub files: Changes,
}

pub fn open(dir: &Path) -> Result<Connection> {
    fs::create_dir_all(dir)?;
    let db = Connection::open(dir.join("history.sqlite"))?;
    db.busy_timeout(Duration::from_secs(3))?;
    db.execute_batch(
        "
        PRAGMA journal_mode = WAL;
        CREATE TABLE IF NOT EXISTS turns (
            id TEXT PRIMARY KEY, time INTEGER NOT NULL, prompt TEXT NOT NULL DEFAULT '',
            pinned INTEGER NOT NULL DEFAULT 0, files TEXT NOT NULL DEFAULT '{}'
        );
        CREATE TABLE IF NOT EXISTS blobs (hash TEXT PRIMARY KEY, body BLOB NOT NULL);
        CREATE TABLE IF NOT EXISTS pending (id TEXT PRIMARY KEY, time INTEGER, files TEXT);
        CREATE TABLE IF NOT EXISTS done (id TEXT PRIMARY KEY, time INTEGER);
    ",
    )?;
    Ok(db)
}

pub fn snapshot(db: &Connection, hash: &str, body: &[u8]) -> Result<()> {
    if !db.query_row(
        "SELECT EXISTS(SELECT 1 FROM blobs WHERE hash=?)",
        [hash],
        |r| r.get::<_, bool>(0),
    )? {
        db.execute(
            "INSERT OR IGNORE INTO blobs VALUES(?,?)",
            params![hash, zstd::bulk::compress(body, 1)?],
        )?;
    }
    Ok(())
}

pub fn text(db: &Connection, key: &Option<String>) -> Result<String> {
    let Some(hash) = key else {
        return Ok(String::new());
    };
    let bytes: Vec<u8> = db
        .query_row("SELECT body FROM blobs WHERE hash=?", [hash], |r| r.get(0))
        .context("快照不存在")?;
    let plain = zstd::bulk::decompress(&bytes, LIMIT)?;
    ensure!(digest(&plain) == *hash, "快照校验失败");
    Ok(String::from_utf8(plain)?)
}

pub fn list(db: &Connection) -> Result<Vec<Turn>> {
    let mut stmt = db.prepare("SELECT id,time,prompt,pinned,files FROM turns WHERE files!='{}' ORDER BY pinned DESC,time DESC,rowid DESC")?;
    let mut rows = stmt.query([])?;
    let mut result = vec![];
    while let Some(row) = rows.next()? {
        result.push(Turn {
            id: row.get(0)?,
            time: row.get(1)?,
            prompt: row.get(2)?,
            pinned: row.get(3)?,
            files: serde_json::from_str(row.get_ref(4)?.as_str()?)?,
        });
    }
    Ok(result)
}

pub fn save(db: &Connection, id: &str, changes: Changes) -> Result<()> {
    let raw: Option<String> = db
        .query_row("SELECT files FROM turns WHERE id=?", [id], |r| r.get(0))
        .optional()?;
    let mut files: Changes = serde_json::from_str(raw.as_deref().unwrap_or("{}"))?;
    for (name, change) in changes {
        // 同一回合内多次修改同一个文件，只保留第一次的起点和最近一次的终点。
        let entry = files.entry(name).or_insert_with(|| change.clone());
        entry.after = change.after;
    }
    files.retain(|_, c| c.before != c.after);
    db.execute(
        "INSERT INTO turns(id,time,files) VALUES(?,?,?)
                ON CONFLICT(id) DO UPDATE SET time=excluded.time,files=excluded.files",
        params![
            id,
            Utc::now().timestamp_millis(),
            serde_json::to_string(&files)?
        ],
    )?;
    Ok(())
}

// 未结束的工具调用也持有快照，清理时必须保留。
pub fn cleanup(db: &Connection) -> Result<()> {
    db.execute_batch("
        DELETE FROM done WHERE time < unixepoch()-86400;
        DELETE FROM pending WHERE time < unixepoch()-86400;
        DELETE FROM turns WHERE pinned=0 AND time < (unixepoch()-2592000)*1000;
        DELETE FROM turns WHERE id IN (
            SELECT id FROM turns WHERE pinned=0 AND files!='{}' ORDER BY time DESC LIMIT -1 OFFSET 500
        );
        DELETE FROM blobs WHERE hash NOT IN (
            SELECT j.value FROM pending p, json_each(p.files,'$[0]') j WHERE j.type='text'
            UNION SELECT j.value FROM turns t,json_tree(t.files) j WHERE j.type='text'
        );
    ")?;
    Ok(())
}

pub fn restore(
    db: &mut Connection,
    root: &Path,
    turn: &Turn,
    only: Option<&str>,
) -> Result<String> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let current: String = tx.query_row("SELECT files FROM turns WHERE id=?", [&turn.id], |r| {
        r.get(0)
    })?;
    ensure!(
        serde_json::from_str::<Changes>(&current)? == turn.files,
        "记录已更新，请刷新重试"
    );
    let mut undo = Changes::new();
    let mut skipped = Vec::new();
    for (name, change) in &turn.files {
        if only.is_some_and(|target| target != name) {
            continue;
        }
        let result = (|| -> Result<()> {
            let path = safe_path(root, Path::new(name))?;
            let before = text(&tx, &change.before)?;
            // 恢复会把原来的终点用作撤销依据，先确认这份快照同样完整。
            text(&tx, &change.after)?;
            let current = read_text(&path)?;
            ensure!(current.as_deref().map(digest) == change.after, "文件已变化");
            if change.before.is_some() {
                let parent = path.parent().context("目录不存在")?;
                fs::create_dir_all(parent)?;
                let mut temp = NamedTempFile::new_in(parent)?;
                temp.write_all(before.as_bytes())?;
                temp.as_file().sync_all()?;
                if change.after.is_none() {
                    temp.persist_noclobber(path)?;
                } else {
                    ensure!(read_text(&path)? == current, "写入前文件已更新");
                    temp.persist(path)?;
                }
            } else {
                fs::remove_file(path)?;
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                undo.insert(
                    name.clone(),
                    Change {
                        before: change.after.clone(),
                        after: change.before.clone(),
                    },
                );
            }
            Err(e) => skipped.push(format!("{name} ({e})")),
        }
    }
    let count = undo.len();
    if count > 0 {
        let now = Utc::now();
        let id = format!("restore-{}", now.timestamp_micros());
        tx.execute(
            "INSERT INTO turns(id,time,prompt) VALUES(?,?,?)",
            params![
                id,
                now.timestamp_millis(),
                format!(
                    "恢复 · {}",
                    turn.prompt.chars().take(80).collect::<String>()
                )
            ],
        )?;
        save(&tx, &id, undo)?;
    }
    tx.commit()?;
    Ok(format!(
        "已恢复 {count} 个文件，跳过 {} 个。{}",
        skipped.len(),
        skipped.first().cloned().unwrap_or_default()
    ))
}
