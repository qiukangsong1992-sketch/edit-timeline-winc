use anyhow::{ensure, Context, Result};
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, io::Write, path::Path, time::Duration};
use tempfile::NamedTempFile;

use crate::capture::{digest, read_text, safe_path, LIMIT};
use crate::retention::Limits;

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
    pub files: Changes,
}

pub fn open(dir: &Path) -> Result<Connection> {
    fs::create_dir_all(dir)?;
    let mut db = Connection::open(dir.join("history.sqlite"))?;
    db.busy_timeout(Duration::from_secs(3))?;
    db.execute_batch(
        "
        PRAGMA journal_mode = WAL;
        PRAGMA wal_autocheckpoint = 128;
        PRAGMA journal_size_limit = 524288;
        CREATE TABLE IF NOT EXISTS capture_state (id INTEGER PRIMARY KEY, epoch INTEGER NOT NULL);
        INSERT OR IGNORE INTO capture_state VALUES(1, 0);
        CREATE TABLE IF NOT EXISTS turns (
            id TEXT PRIMARY KEY, time INTEGER NOT NULL, prompt TEXT NOT NULL DEFAULT '',
            pinned INTEGER NOT NULL DEFAULT 0, files TEXT NOT NULL DEFAULT '{}'
        );
        -- 直接按时间和 rowid 倒序读取当前区间，避免每次滚动都临时排序整个历史。
        CREATE INDEX IF NOT EXISTS turns_visible_time ON turns(time) WHERE files!='{}';
        CREATE TABLE IF NOT EXISTS blobs (hash TEXT PRIMARY KEY, body BLOB NOT NULL);
        CREATE TABLE IF NOT EXISTS pending (id TEXT PRIMARY KEY, time INTEGER, files TEXT);
        CREATE TABLE IF NOT EXISTS done (id TEXT PRIMARY KEY, time INTEGER);
    ",
    )?;
    // 旧版将整个工作区的临时正文写入 pending。升级只释放不再被正式历史引用的数据。
    if db.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))? == 0 {
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM pending", [])?;
        let removed = prune_blobs(&tx)?;
        tx.pragma_update(None, "user_version", 1)?;
        tx.commit()?;
        if removed > 0 {
            // 占用中的库可以稍后再回收空间，不影响已有历史的读取。
            let _ = db.execute_batch("VACUUM");
        }
        // 原版本可能遗留数 MiB 写入日志。只在迁移时尝试截断，普通采集依靠 SQLite 自动回收。
        let _ = db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
    }
    Ok(db)
}

pub fn epoch(db: &Connection) -> Result<i64> {
    Ok(
        db.query_row("SELECT epoch FROM capture_state WHERE id=1", [], |row| {
            row.get(0)
        })?,
    )
}

pub fn snapshot(db: &Connection, hash: &str, compressed: &[u8]) -> Result<()> {
    db.execute(
        "INSERT OR IGNORE INTO blobs VALUES(?,?)",
        params![hash, compressed],
    )?;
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

pub fn count(db: &Connection) -> Result<usize> {
    Ok(
        db.query_row("SELECT count(*) FROM turns WHERE files!='{}'", [], |row| {
            row.get(0)
        })?,
    )
}

#[cfg(test)]
pub fn list(db: &Connection) -> Result<Vec<Turn>> {
    list_range(db, "", 0, i64::MAX as usize)
}

// 普通浏览只解析当前范围。搜索仍匹配完整提示词和解码后的路径，
// 避免把 JSON 中的转义字符或快照哈希误当成文件名。
pub fn list_range(db: &Connection, query: &str, start: usize, limit: usize) -> Result<Vec<Turn>> {
    let key = query.trim().to_lowercase();
    let (take, offset) = if key.is_empty() {
        (limit as i64, start as i64)
    } else {
        (-1, 0)
    };
    let mut stmt = db.prepare(
        "SELECT id,time,prompt,files FROM turns WHERE files!='{}'
         ORDER BY time DESC,rowid DESC LIMIT ?1 OFFSET ?2",
    )?;
    let mut rows = stmt.query([take, offset])?;
    let mut result = vec![];
    let mut skipped = 0;
    while let Some(row) = rows.next()? {
        let turn = Turn {
            id: row.get(0)?,
            time: row.get(1)?,
            prompt: row.get(2)?,
            files: serde_json::from_str(row.get_ref(3)?.as_str()?)?,
        };
        if !key.is_empty() {
            if !turn.prompt.to_lowercase().contains(&key)
                && !turn
                    .files
                    .keys()
                    .any(|path| path.to_lowercase().contains(&key))
            {
                continue;
            }
            if skipped < start {
                skipped += 1;
                continue;
            }
        }
        result.push(turn);
        if result.len() == limit {
            break;
        }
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

// pinned 只用于兼容旧库，避免升级后清理掉用户曾要求长期保留的记录。

pub fn cleanup(db: &Connection, limits: Limits) -> Result<()> {
    db.execute_batch(
        "
        DELETE FROM done WHERE time < unixepoch()-86400;
    ",
    )?;
    db.execute(
        "DELETE FROM turns WHERE pinned=0 AND time < (unixepoch()-?1*86400)*1000",
        [limits.days],
    )?;
    db.execute(
        "DELETE FROM turns WHERE id IN (
            SELECT id FROM turns WHERE pinned=0 AND files!='{}'
            ORDER BY time DESC,rowid DESC LIMIT -1 OFFSET ?1
        )",
        [limits.turns],
    )?;
    prune_blobs(db)?;
    Ok(())
}

fn prune_blobs(db: &Connection) -> Result<usize> {
    Ok(db.execute(
        "DELETE FROM blobs WHERE hash NOT IN (
            SELECT j.value FROM turns t,json_tree(t.files) j WHERE j.type='text'
        )",
        [],
    )?)
}

pub fn restore(
    db: &mut Connection,
    root: &Path,
    turn: &Turn,
    only: Option<&str>,
    limits: Limits,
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
        cleanup(&tx, limits)?;
    }
    tx.commit()?;
    Ok(format!(
        "已恢复 {count} 个文件，跳过 {} 个。{}",
        skipped.len(),
        skipped.first().cloned().unwrap_or_default()
    ))
}

#[test]
fn legacy_records_keep_snapshots_without_changing_order() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(dir.path()).unwrap();
    let hash = digest(b"before");
    snapshot(&db, &hash, &zstd::bulk::compress(b"before", 1).unwrap()).unwrap();
    let files = serde_json::json!({"app.js":{"before":hash,"after":null}}).to_string();
    db.execute(
        "INSERT INTO turns(id,time,pinned,files) VALUES
            ('old',1,1,?1), ('new',unixepoch()*1000,0,?2), ('expired',2,0,?1)",
        [
            files,
            serde_json::json!({"app.js":{"before":null,"after":"new"}}).to_string(),
        ],
    )
    .unwrap();

    cleanup(&db, Limits::default()).unwrap();
    let turns = list(&db).unwrap();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].id, "new");
    assert_eq!(turns[1].id, "old");
    assert_eq!(
        text(&db, &turns[1].files["app.js"].before).unwrap(),
        "before"
    );
}

#[test]
fn migration_keeps_history_and_releases_legacy_staging() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let db = open(dir.path())?;
    let hash = digest(b"kept");
    snapshot(&db, &hash, &zstd::bulk::compress(b"kept", 1)?)?;
    let files = serde_json::json!({"app.js":{"before":hash,"after":null}}).to_string();
    db.execute(
        "INSERT INTO turns(id,time,files) VALUES('keep',1,?)",
        [files],
    )?;
    db.execute_batch(
        "
        INSERT INTO blobs(hash,body) VALUES('temporary',zeroblob(1048576));
        INSERT INTO pending VALUES('tool',unixepoch(),'[{\"temp\":\"temporary\"}]');
        PRAGMA user_version=0;
    ",
    )?;
    drop(db);
    let size = || {
        fs::metadata(dir.path().join("history.sqlite"))
            .unwrap()
            .len()
    };
    let before = size();
    let db = open(dir.path())?;
    let turns = list(&db)?;
    assert_eq!(turns.len(), 1);
    assert_eq!(text(&db, &turns[0].files["app.js"].before)?, "kept");
    assert_eq!(
        db.query_row("SELECT count(*) FROM pending", [], |r| r.get::<_, u32>(0))?,
        0
    );
    assert_eq!(
        db.query_row("SELECT count(*) FROM blobs", [], |r| r.get::<_, u32>(0))?,
        1
    );
    assert!(size() < before);
    Ok(())
}
