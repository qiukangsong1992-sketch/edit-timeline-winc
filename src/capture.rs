use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io::Read, path::{Component, Path, PathBuf}, time::Instant,
};
use walkdir::WalkDir;
use crate::history::{self, Change, Changes};

pub const LIMIT:usize=1024*1024;
type Index=BTreeMap<String,String>;

pub fn digest(data:&[u8])->String { blake3::hash(data).to_hex().to_string() }

fn excluded(name:&str)->bool {
    let lower=name.to_lowercase();
    matches!(lower.as_str(),".git"|".svn"|".codex"|".winc"|".ssh"|"node_modules"|"dist"|"build"|
        ".next"|"target"|"out"|".venv"|"venv"|"__pycache__"|".cache"|"coverage"|".npmrc"|".netrc"|"id_rsa"|"id_ed25519") ||
        lower.starts_with(".env") || lower.ends_with(".pem") || lower.ends_with(".key") || lower.ends_with(".pfx")
}

fn link(meta:&fs::Metadata)->bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    { meta.is_symlink() }
}

// 采集和恢复共用路径检查，防止借助父目录、符号链接、联接点或 NTFS 数据流越界。
pub fn safe_path(root:&Path,name:&Path)->Result<PathBuf> {
    let mut path=root.to_path_buf();
    ensure!(!name.as_os_str().is_empty(),"空路径");
    for part in name.components() {
        let Component::Normal(value)=part else {anyhow::bail!("路径不在项目内")};
        let s=value.to_str().context("路径无法编码")?;
        ensure!(!excluded(s) && !s.contains(':') && !s.ends_with(['.',' ']),"已排除路径");
        path.push(value);
        match fs::symlink_metadata(&path) {
            Ok(meta)=>ensure!(!link(&meta),"不处理链接"),
            Err(e) if e.kind()==std::io::ErrorKind::NotFound=>{},
            Err(e)=>return Err(e.into()),
        }
    }
    Ok(path)
}

pub fn read_text(path:&Path)->Result<Option<Vec<u8>>> {
    let file=match fs::File::open(path) {
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>return Ok(None),
        result=>result?,
    };
    let meta=file.metadata()?;
    ensure!(meta.is_file() && meta.len()<=LIMIT as u64,"文件过大或非常规文件");
    let mut bytes=Vec::new();
    file.take(LIMIT as u64+1).read_to_end(&mut bytes)?;
    ensure!(bytes.len()<=LIMIT && !bytes.contains(&0) && std::str::from_utf8(&bytes).is_ok(),"非 UTF-8 文本或超限");
    Ok(Some(bytes))
}

fn targets(event:&Value,root:&Path,cwd:&Path)->Option<BTreeSet<String>> {
    if event["tool_name"]!="apply_patch" {return None;}
    let command=event["tool_input"]["command"].as_str()?;
    if !command.contains("*** End Patch") {return None;}
    let mut names=BTreeSet::new();
    for line in command.lines() {
        if !line.starts_with("*** ") || matches!(line,"*** Begin Patch"|"*** End Patch"|"*** End of File") {continue;}
        let name=["*** Update File: ","*** Add File: ","*** Delete File: ","*** Move to: "]
            .iter().find_map(|prefix|line.strip_prefix(prefix))?;
        let path=cwd.join(name.trim());
        let relative=path.strip_prefix(root).ok()?;
        if relative.components().any(|p|!matches!(p,Component::Normal(_))) {return None;}
        names.insert(relative.to_str()?.replace('/',"\\"));
    }
    if names.is_empty() { None } else { Some(names) }
}

fn scan(db:&Connection, root:&Path, selected:Option<BTreeSet<String>>, pre:bool, old:&Index)->Result<Index> {
    let start=Instant::now();
    let mut index=Index::new();
    let mut size=0usize;
    let mut visit=|name:String,bytes:Vec<u8>| -> Result<()> {
        ensure!(start.elapsed().as_secs()<9,"扫描超时，已放弃本次记录");
        ensure!(bytes.len()<=LIMIT,"文件超过大小限制");
        size+=bytes.len();
        ensure!(size<=256*1024*1024,"本次工作区扫描超过 256 MiB");
        let hash=digest(&bytes);
        if pre || old.get(&name)!=Some(&hash) {history::snapshot(db,&hash,&bytes)?;}
        index.insert(name,hash);
        Ok(())
    };
    if let Some(names)=selected {
        for name in names {
            if let Ok(path)=safe_path(root,Path::new(&name)) {
                if let Some(data)=read_text(&path)? {visit(name,data)?;}
            } else {
                ensure!(!old.contains_key(&name),"目标路径已变更");
            }
        }
    } else {
        let entries=WalkDir::new(root).follow_links(false).into_iter()
            .filter_entry(|e| e.depth()==0 || (!excluded(&e.file_name().to_string_lossy()) && e.metadata().is_ok_and(|m|!link(&m))));
        for entry in entries {
            let entry=entry?;
            if !entry.file_type().is_file() {continue;}
            let path=entry.path();
            let name=path.strip_prefix(root)?.to_str().context("路径无法编码")?.to_owned();
            let meta=entry.metadata()?;
            if meta.len()>LIMIT as u64 {
                ensure!(!old.contains_key(&name),"文件变为超限大小");
                continue;
            }
            let file=fs::File::open(path)?;
            let mut bytes=Vec::new();
            file.take(LIMIT as u64+1).read_to_end(&mut bytes)?;
            ensure!(start.elapsed().as_secs()<9,"扫描超时");
            if bytes.contains(&0) || std::str::from_utf8(&bytes).is_err() {
                ensure!(!old.contains_key(&name),"文件变为二进制");
                continue;
            }
            visit(name,bytes)?;
        }
    }
    Ok(index)
}

pub fn record(db:&mut Connection,root:&Path,cwd:&Path,event:&Value)->Result<()> {
    let field=|key:&str| event[key].as_str().filter(|s|!s.is_empty()).context("缺少事件标识");
    let id=digest(format!("{}\0{}",field("session_id")?,field("turn_id")?).as_bytes());
    let tx=db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if event["hook_event_name"]=="UserPromptSubmit" {
        let prompt:String=event["prompt"].as_str().unwrap_or_default().chars().take(4096).collect();
        tx.execute("INSERT INTO turns(id,time,prompt) VALUES(?,unixepoch()*1000,?)
                    ON CONFLICT(id) DO UPDATE SET prompt=excluded.prompt",params![id,prompt])?;
        history::cleanup(&tx)?;
    } else {
        let tool=format!("{id}:{}",field("tool_use_id")?);
        if tx.query_row("SELECT EXISTS(SELECT 1 FROM done WHERE id=?)",[&tool],|r|r.get::<_,bool>(0))? {return Ok(());}
        let pre=event["hook_event_name"]=="PreToolUse";
        let pending:Option<String>=tx.query_row("SELECT files FROM pending WHERE id=?",[&tool],|r|r.get(0)).optional()?;
        if pre && pending.is_some() {return Ok(());}
        if !pre && (pending.is_none() || event["hook_event_name"]!="PostToolUse") {return Ok(());}
        let (before,selected):(Index,Option<BTreeSet<String>>)=match pending {
            Some(raw)=>serde_json::from_str(&raw)?,
            None=>(Index::new(),targets(event,root,cwd)),
        };
        let after=scan(&tx,root,selected.clone(),pre,&before)?;
        if pre {
            tx.execute("INSERT INTO pending VALUES(?,unixepoch(),?)",params![tool,serde_json::to_string(&(after,selected))?])?;
        } else {
            let mut changes=Changes::new();
            for key in before.keys().chain(after.keys()) {
                if before.get(key)!=after.get(key) {
                    changes.insert(key.clone(),Change{before:before.get(key).cloned(),after:after.get(key).cloned()});
                }
            }
            if !changes.is_empty() {history::save(&tx,&id,changes)?;}
            tx.execute("DELETE FROM pending WHERE id=?",[&tool])?;
            tx.execute("INSERT INTO done VALUES(?,unixepoch())",[&tool])?;
            history::cleanup(&tx)?;
        }
    }
    tx.commit()?;
    Ok(())
}
