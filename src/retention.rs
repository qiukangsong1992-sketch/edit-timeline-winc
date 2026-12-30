use anyhow::{ensure, Context, Result};
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{ErrorKind, Write},
    os::windows::fs::MetadataExt,
    path::Path,
    time::Duration,
};
use tempfile::NamedTempFile;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub struct Limits {
    pub days: u32,
    pub turns: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            days: 2,
            turns: 100,
        }
    }
}

impl Limits {
    pub fn validate(self) -> Result<Self> {
        ensure!(self.days > 0, "保留天数必须大于 0");
        ensure!(self.turns > 0, "回合上限必须大于 0");
        Ok(self)
    }

    pub fn load(base: &Path) -> Result<Self> {
        match fs::read(base.join("retention.json")) {
            Ok(bytes) => serde_json::from_slice::<Self>(&bytes)
                .context("快照设置损坏，请重新保存")?
                .validate(),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn save(self, base: &Path) -> Result<()> {
        self.validate()?;
        // Hook 与多个窗口都要读设置，用同目录临时文件替换，避免读到半份 JSON。
        let mut file = NamedTempFile::new_in(base)?;
        file.write_all(&serde_json::to_vec(&self)?)?;
        file.as_file().sync_all()?;
        file.persist(base.join("retention.json"))?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Current,
    All,
}

const REPARSE_POINT: u32 = 0x400;

fn clear_project(dir: &Path) -> Result<bool> {
    let path = dir.join("history.sqlite");
    let meta = fs::symlink_metadata(&path)?;
    ensure!(
        meta.is_file() && meta.file_attributes() & REPARSE_POINT == 0,
        "快照库路径异常"
    );
    let mut db = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    db.busy_timeout(Duration::from_millis(750))?;
    // 不能直接删除数据库文件，其他窗口可能仍然持有连接。
    // 同步更新代数，让其他窗口清理前的内存快照立即失效。未打开过的旧版库还没有这张表。
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS capture_state (id INTEGER PRIMARY KEY, epoch INTEGER NOT NULL);
        INSERT INTO capture_state VALUES(1, 1) ON CONFLICT(id) DO UPDATE SET epoch=epoch+1;
        DELETE FROM pending;
        DELETE FROM done;
        DELETE FROM turns;
        DELETE FROM blobs;
    ",
    )?;
    tx.commit()?;

    // 删除已提交。其他窗口占用时，区分空间未回收和清理失败。
    if db.execute_batch("VACUUM").is_err() {
        return Ok(false);
    }
    let busy = db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
        row.get::<_, i32>(0)
    });
    Ok(matches!(busy, Ok(0)))
}

pub fn clear(base: &Path, current: &Path, scope: Scope) -> Result<String> {
    let mut dirs = vec![];
    match scope {
        Scope::Current => dirs.push(current.to_owned()),
        Scope::All => {
            // 只处理插件用项目路径生成的 64 位目录，跳过 global、excluded 和目录联接。
            for entry in fs::read_dir(base)? {
                let entry = entry?;
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.len() == 64
                    && name.bytes().all(|b| b.is_ascii_hexdigit())
                    && entry.file_type()?.is_dir()
                    && entry.path().join("history.sqlite").try_exists()?
                {
                    dirs.push(entry.path());
                }
            }
        }
    }

    let mut cleared = 0;
    let mut pending = 0;
    let mut failures = vec![];
    for dir in dirs {
        let meta = fs::symlink_metadata(&dir)?;
        if !meta.is_dir() || meta.file_attributes() & REPARSE_POINT != 0 {
            continue;
        }
        match clear_project(&dir) {
            Ok(compacted) => {
                cleared += 1;
                if !compacted {
                    pending += 1;
                }
            }
            Err(e) => failures.push(e.to_string()),
        }
    }
    let mut message = format!("已清空 {cleared} 个项目的快照");
    if pending > 0 {
        message.push_str(&format!("，{pending} 个项目的磁盘空间尚未完全回收"));
    }
    if let Some(reason) = failures.first() {
        message.push_str(&format!("，{} 个项目清理失败（{reason}）", failures.len()));
    }
    Ok(message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history;

    #[test]
    fn limits_persist_and_reject_zero() -> Result<()> {
        let base = tempfile::tempdir()?;
        let limits = Limits::load(base.path())?;
        assert_eq!((limits.days, limits.turns), (2, 100));
        let custom = Limits {
            days: 14,
            turns: 250,
        };
        custom.save(base.path())?;
        assert!(Limits { days: 0, ..custom }.save(base.path()).is_err());
        assert!(Limits { turns: 0, ..custom }.save(base.path()).is_err());
        assert_eq!(Limits::load(base.path())?, custom);
        fs::write(base.path().join("retention.json"), b"invalid")?;
        assert!(Limits::load(base.path()).is_err());
        Ok(())
    }

    #[test]
    fn limits_apply_by_age_and_count_including_ties() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = history::open(dir.path())?;
        db.execute_batch(
            "
            WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i<101)
            INSERT INTO turns(id,time,files)
            SELECT i,unixepoch()*1000,'{\"file\":{\"before\":null,\"after\":\"h\"}}' FROM seq;
        ",
        )?;
        history::cleanup(&db, Limits::default())?;
        let kept = history::list(&db)?;
        assert_eq!(kept.len(), 100);
        assert_eq!(kept.last().unwrap().id, "2");
        db.execute(
            "UPDATE turns SET time=(unixepoch()-3*86400)*1000 WHERE id='2'",
            [],
        )?;
        history::cleanup(&db, Limits::default())?;
        assert_eq!(history::list(&db)?.len(), 99);
        db.execute(
            "UPDATE turns SET time=(unixepoch()-36*3600)*1000 WHERE id='101'",
            [],
        )?;
        history::cleanup(
            &db,
            Limits {
                days: 1,
                turns: 120,
            },
        )?;
        assert_eq!(history::list(&db)?.len(), 98);
        history::cleanup(&db, Limits { days: 1, turns: 1 })?;
        let kept = history::list(&db)?;
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].id, "100");
        Ok(())
    }

    #[test]
    fn manual_clear_reclaims_space_and_preserves_configuration() -> Result<()> {
        let home = tempfile::tempdir()?;
        let base = home.path();
        let a = base.join("a".repeat(64));
        let b = base.join("b".repeat(64));
        let unrelated = base.join("excluded");
        for dir in [&a, &b, &unrelated] {
            let db = history::open(dir)?;
            db.execute_batch(
                "
                INSERT INTO turns(id,time,pinned) VALUES('protected',1,1);
                INSERT INTO pending VALUES('call',unixepoch(),'[]');
                INSERT INTO done VALUES('complete',unixepoch());
                INSERT INTO blobs VALUES('hash',zeroblob(1048576));
            ",
            )?;
            fs::write(dir.join("enabled"), "yes")?;
        }
        let remaining = |db: &Connection| {
            db.query_row(
                "SELECT (SELECT count(*) FROM turns)+(SELECT count(*) FROM blobs)
                +(SELECT count(*) FROM pending)+(SELECT count(*) FROM done)",
                [],
                |row| row.get::<_, i32>(0),
            )
        };
        let open_window = history::open(&a)?;
        let size = || fs::metadata(a.join("history.sqlite")).unwrap().len();
        let before = size();
        assert_eq!(clear(base, &a, Scope::Current)?, "已清空 1 个项目的快照");
        assert_eq!(remaining(&open_window)?, 0);
        assert!(size() < before);
        assert_eq!(remaining(&history::open(&b)?)?, 4);
        assert_eq!(clear(base, &a, Scope::All)?, "已清空 2 个项目的快照");
        assert_eq!(remaining(&history::open(&b)?)?, 0);
        assert_eq!(remaining(&history::open(&unrelated)?)?, 4);
        assert!(a.join("enabled").is_file() && b.join("enabled").is_file());
        Ok(())
    }
}
