use crate::mcp::{CHANNEL, SERVER, TOOL};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;
use toml_edit::{value, Array, DocumentMut, Item, Table};

const EVENTS: [&str; 3] = ["UserPromptSubmit", "PreToolUse", "PostToolUse"];

pub(crate) const PATCH_MATCHER: &str = "^apply_patch$";

pub(crate) fn config_path() -> Result<PathBuf> {
    let home = match env::var_os("CODEX_HOME") {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(env::var_os("USERPROFILE").context("未找到用户目录")?).join(".codex"),
    };
    Ok(home.join("hooks.json"))
}

fn path_of(exe: &Path) -> Result<&str> {
    Ok(exe
        .to_str()
        .context("程序路径无效")?
        .trim_start_matches(r"\\?\"))
}

// 只用于识别升级前的本插件命令，不再生成或执行命令型 Hook。
fn legacy(item: &Value, exe: &Path) -> bool {
    let Some(cmd) = item["command"].as_str() else {
        return false;
    };
    if item["type"] != "command" {
        return false;
    }
    let matches = |p: &Path| {
        let Ok(path) = path_of(p) else { return false };
        cmd.eq_ignore_ascii_case(&format!("{path} hook"))
            || cmd.eq_ignore_ascii_case(&format!(
                "powershell.exe -NoProfile -NonInteractive -Command \"& '{}' hook\"",
                path.replace('\'', "''")
            ))
    };
    matches(exe) || alternate(exe).as_deref().is_some_and(matches)
}

fn ours(item: &Value) -> bool {
    item["type"] == "mcp_tool" && item["server"] == SERVER && item["tool"] == TOOL
}

fn handler(name: &str, key: &str) -> Value {
    let mut input = json!({
        "channel": key,
        "hook_event_name":"${hook_event_name}", "cwd":"${cwd}",
        "session_id":"${session_id}", "turn_id":"${turn_id}"
    });
    if name == "UserPromptSubmit" {
        input["prompt"] = json!("${prompt}");
    } else {
        input["tool_name"] = json!("${tool_name}");
        input["tool_use_id"] = json!("${tool_use_id}");
        if name == "PreToolUse" {
            input["tool_input"] = json!("${tool_input}");
        }
    }
    json!({"type":"mcp_tool","server":SERVER,"tool":TOOL,"input":input,"timeout":15})
}

#[derive(Clone, Copy, PartialEq)]
pub enum Setup {
    Off,
    Legacy,
    Ready,
    Broken,
}

fn inspect(file: &Value, exe: &Path, toml: &Path) -> Result<Setup> {
    let mut entries = Vec::new();
    for name in EVENTS {
        for group in file["hooks"][name].as_array().into_iter().flatten() {
            for hook in group["hooks"].as_array().into_iter().flatten() {
                if legacy(hook, exe) {
                    return Ok(Setup::Legacy);
                }
                if ours(hook) {
                    entries.push((name, group, hook));
                }
            }
        }
    }
    if entries.is_empty() {
        return Ok(Setup::Off);
    }
    if entries.len() != EVENTS.len() || !toml.try_exists()? {
        return Ok(Setup::Broken);
    }
    let doc = read_toml(&fs::read_to_string(toml)?)?;
    let Some(server) = doc.get("mcp_servers").and_then(|t| t.get(SERVER)) else {
        return Ok(Setup::Broken);
    };
    let Some(key) = channel(server, exe) else {
        return Ok(Setup::Broken);
    };
    if server.get("command").and_then(Item::as_str) != Some(path_of(exe)?)
        || server.get("enabled").and_then(Item::as_bool) == Some(false)
    {
        return Ok(Setup::Broken);
    }
    for (expected, (name, group, item)) in EVENTS.iter().zip(entries) {
        if name != *expected
            || !matcher_ok(name, group)
            || item["input"] != handler(name, key)["input"]
        {
            return Ok(Setup::Broken);
        }
    }
    Ok(Setup::Ready)
}

pub fn setup() -> Result<Setup> {
    let path = config_path()?;
    if !path.try_exists()? {
        return Ok(Setup::Off);
    }
    let raw = fs::read_to_string(&path)?;
    let file: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}'))?;
    inspect(
        &file,
        &env::current_exe()?,
        &path.with_file_name("config.toml"),
    )
}

fn matcher_ok(name: &str, group: &Value) -> bool {
    if name == "UserPromptSubmit" {
        group.get("matcher").is_none()
    } else {
        group["matcher"] == PATCH_MATCHER
    }
}

fn update(file: &mut Value, exe: &Path, key: Option<&str>) -> Result<()> {
    if key.is_none() && file.get("hooks").is_none() {
        return Ok(());
    }
    let hooks = file
        .as_object_mut()
        .context("hooks.json 必须是对象")?
        .entry("hooks")
        .or_insert(json!({}))
        .as_object_mut()
        .context("hooks 格式错误")?;
    for name in EVENTS {
        if key.is_none() && !hooks.contains_key(name) {
            continue;
        }
        let groups = hooks
            .entry(name)
            .or_insert(json!([]))
            .as_array_mut()
            .context("事件分组格式错误")?;
        let mut installed = false;
        let mut i = 0;
        while i < groups.len() {
            let group = &mut groups[i];
            let matched = matcher_ok(name, group);
            let list = group["hooks"].as_array_mut().context("Hook 列表格式错误")?;
            let count = list.len();
            let mut fix_matcher = false;
            list.retain_mut(|item| {
                if !(ours(item) || legacy(item, exe)) {
                    return true;
                }
                let Some(key) = key else { return false };
                if installed || (!matched && count > 1) {
                    return false;
                }
                // 独占一组时原位更新 matcher，尽量不改变其他 Hook 的信任位置。
                *item = handler(name, key);
                installed = true;
                fix_matcher = !matched;
                true
            });
            if count > 0 && list.is_empty() {
                groups.remove(i);
                continue;
            }
            if fix_matcher {
                if name == "UserPromptSubmit" {
                    group.as_object_mut().unwrap().remove("matcher");
                } else {
                    group["matcher"] = json!(PATCH_MATCHER);
                }
            }
            i += 1;
        }
        if let Some(key) = key.filter(|_| !installed) {
            let mut group = json!({"hooks":[handler(name,key)]});
            if name != "UserPromptSubmit" {
                group["matcher"] = json!(PATCH_MATCHER)
            }
            groups.push(group);
        }
    }
    Ok(())
}

// 本地包使用 bin，市场包使用 .winc-bin。只匹配同一插件目录下生成的两种完整命令。
fn alternate(exe: &Path) -> Option<PathBuf> {
    let folder = exe.parent()?;
    let other = match folder.file_name()?.to_str()? {
        "bin" => ".winc-bin",
        ".winc-bin" => "bin",
        _ => return None,
    };
    Some(folder.parent()?.join(other).join(exe.file_name()?))
}

// 全局标记与项目标记共用安装逻辑，关闭全局开关时保留之前单独开启的项目。
pub fn global_dir() -> Result<PathBuf> {
    Ok(crate::data_dir()?.join("global"))
}

pub type Exclusions = std::collections::BTreeSet<String>;

pub fn exclusions() -> Result<Exclusions> {
    let folder = crate::data_dir()?.join("excluded");
    if !folder.try_exists()? {
        return Ok(Exclusions::new());
    }
    let mut ids = Exclusions::new();
    for file in fs::read_dir(folder)? {
        ids.insert(file?.file_name().to_string_lossy().into_owned());
    }
    Ok(ids)
}

pub fn blocked(path: &Path, ids: &Exclusions) -> bool {
    !ids.is_empty()
        && path
            .ancestors()
            .any(|root| ids.contains(&crate::project_id(root)))
}

pub fn set_excluded(root: &Path, excluded: bool) -> Result<()> {
    let folder = crate::data_dir()?.join("excluded");
    let marker = folder.join(crate::project_id(root));
    if excluded {
        fs::create_dir_all(folder)?;
        fs::write(marker, b"1")?;
    } else if marker.try_exists()? {
        fs::remove_file(marker)?;
    }
    Ok(())
}

fn read_toml(raw: &str) -> Result<DocumentMut> {
    raw.trim_start_matches('\u{feff}')
        .parse()
        .map_err(|_| anyhow::anyhow!("config.toml 格式错误，未修改配置"))
}

fn channel<'a>(server: &'a Item, exe: &Path) -> Option<&'a str> {
    let program = server.get("command")?.as_str()?;
    let args = server.get("args")?.as_array()?;
    let matches = |p: &Path| path_of(p).is_ok_and(|path| program.eq_ignore_ascii_case(path));
    if !matches(exe) && !alternate(exe).as_deref().is_some_and(matches) {
        return None;
    }
    if args.len() != 1 || args.get(0)?.as_str()? != "mcp" {
        return None;
    }
    server
        .get("env")?
        .get(CHANNEL)?
        .as_str()
        .filter(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()))
}

fn edit_server(doc: &mut DocumentMut, exe: &Path, install: bool) -> Result<Option<String>> {
    if !doc.contains_key("mcp_servers") {
        if !install {
            return Ok(None);
        }
        let mut table = Table::new();
        table.set_implicit(true);
        doc["mcp_servers"] = Item::Table(table);
    }
    let servers = doc["mcp_servers"]
        .as_table_mut()
        .context("无法安全修改 mcp_servers 表")?;
    if let Some(old) = servers.get(SERVER) {
        let key = channel(old, exe)
            .context("MCP 名称 edit_timeline_codex 已被占用，请先核对 config.toml")?
            .to_owned();
        if !install {
            servers.remove(SERVER);
            return Ok(None);
        }
        let server = &mut servers[SERVER];
        if server.get("command").and_then(Item::as_str) != Some(path_of(exe)?) {
            server["command"] = value(path_of(exe)?);
        }
        if server.get("enabled").and_then(Item::as_bool) == Some(false) {
            server["enabled"] = value(true);
        }
        return Ok(Some(key));
    }
    if !install {
        return Ok(None);
    }
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| anyhow::anyhow!("无法生成 MCP 配对值"))?;
    let key = blake3::hash(&bytes).to_hex().to_string();
    let mut server = Table::new();
    server["command"] = value(path_of(exe)?);
    server["args"] = value(Array::from_iter(["mcp"]));
    let mut vars = toml_edit::InlineTable::new();
    vars.insert(CHANNEL, key.as_str().into());
    server["env"] = value(vars);
    servers[SERVER] = Item::Table(server);
    Ok(Some(key))
}

fn existing(path: &Path) -> Result<Option<String>> {
    if path.try_exists()? {
        Ok(Some(fs::read_to_string(path)?))
    } else {
        Ok(None)
    }
}

// 保持原子替换，并发编辑时宁可停止也不覆盖刚保存的配置。
fn replace(path: &Path, old: Option<&str>, text: &str) -> Result<()> {
    let mut temp = NamedTempFile::new_in(path.parent().context("配置目录无效")?)?;
    temp.write_all(text.as_bytes())?;
    temp.as_file().sync_all()?;
    ensure!(existing(path)?.as_deref() == old, "配置刚被修改，请重试");
    if old.is_some() {
        temp.persist(path)?;
    } else {
        temp.persist_noclobber(path)?;
    }
    Ok(())
}

fn sync_hooks(install: bool) -> Result<()> {
    let hooks = config_path()?;
    let toml = hooks.with_file_name("config.toml");
    let exe = env::current_exe()?;
    let folder = hooks.parent().context("无法定位配置目录")?;
    fs::create_dir_all(folder)?;
    let lock = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(crate::data_dir()?.join("configure.lock"))?;
    lock.try_lock().context("其他窗口正在修改配置")?;
    let original = existing(&hooks)?;
    let settings = existing(&toml)?;
    let mut doc = read_toml(settings.as_deref().unwrap_or(""))?;
    let before = doc.to_string();
    let key = edit_server(&mut doc, &exe, install)?;
    let mut file: Value = serde_json::from_str(
        original
            .as_deref()
            .unwrap_or("{}")
            .trim_start_matches('\u{feff}'),
    )?;
    let previous = file.clone();
    update(&mut file, &exe, key.as_deref())?;
    let mut next = doc.to_string();
    let changed = before != next;
    let hooks_text = serde_json::to_string_pretty(&file)? + "\n";
    if previous != file {
        if let Some(text) = &original {
            let backup = hooks.with_extension(format!(
                "json.bak-{}",
                chrono::Utc::now().timestamp_micros()
            ));
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(backup)?
                .write_all(text.as_bytes())?;
        }
    }
    // 不额外复制可能包含凭据的整份 config.toml。第二个文件保存失败时恢复本次改动。
    if changed {
        if settings
            .as_deref()
            .is_some_and(|v| v.starts_with('\u{feff}'))
        {
            next.insert(0, '\u{feff}');
        }
        if settings.as_deref().is_some_and(|v| v.contains("\r\n")) {
            next = next.replace('\n', "\r\n");
        }
        replace(&toml, settings.as_deref(), &next)?;
    }
    if previous != file {
        if let Err(error) = replace(&hooks, original.as_deref(), &hooks_text) {
            if changed && existing(&toml)?.as_deref() == Some(next.as_str()) {
                match settings {
                    Some(old) => replace(&toml, Some(&next), &old)?,
                    None => fs::remove_file(&toml)?,
                }
            }
            return Err(error);
        }
    }
    Ok(())
}

// 所有项目共用三条命令。卸载时也要关闭未打开项目的开关，
// 否则旧会话仍可能采集，重新安装后其他项目也会意外恢复监听。
pub fn uninstall() -> Result<()> {
    use std::os::windows::fs::MetadataExt;

    let mut markers = Vec::new();
    for entry in fs::read_dir(crate::data_dir()?)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let project = name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit());
        if name != "global" && !project {
            continue;
        }
        // 只处理本插件的数据目录，不跟随联接点或符号链接。
        let meta = fs::symlink_metadata(entry.path())?;
        if meta.is_dir() && meta.file_attributes() & 0x400 == 0 {
            let marker = entry.path().join("enabled");
            if marker.try_exists()? {
                markers.push(marker);
            }
        }
    }

    // 配置文件损坏或备份失败时，不改变现有项目的采集开关。
    sync_hooks(false)?;
    for marker in markers {
        fs::remove_file(marker).context("Hook 已移除，部分采集开关未关闭，请重试")?;
    }
    Ok(())
}

pub fn configure(dir: &Path, install: bool) -> Result<()> {
    if install {
        fs::create_dir_all(dir)?;
    }
    let another = fs::read_dir(crate::data_dir()?)?
        .filter_map(Result::ok)
        .any(|entry| entry.path() != dir && entry.path().join("enabled").is_file());
    if install {
        sync_hooks(true)?;
    } else if !another {
        sync_hooks(false)?;
    }
    let flag = dir.join("enabled");
    if install {
        fs::write(flag, b"1")?;
    } else if flag.exists() {
        fs::remove_file(flag)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn replace_only_owned_hooks_and_leave_other_groups_in_place() -> Result<()> {
        let exe = Path::new(r"C:\My Tools\bin\edit-timeline-winc.exe");
        let other = json!({"type":"command","command":"other","timeout":25});
        let mut file = json!({"extra":42,"hooks":{"PreToolUse":[
        {"matcher":".*","hooks":[{"type":"command","command":r"C:\My Tools\.winc-bin\edit-timeline-winc.exe hook"}]},
        {"matcher":"other","hooks":[other]}
    ],"PostToolUse":[{"matcher":PATCH_MATCHER,"hooks":[other,{"type":"command","command":r#"powershell.exe -NoProfile -NonInteractive -Command "& 'C:\My Tools\bin\edit-timeline-winc.exe' hook""#}]}]}});
        update(&mut file, exe, Some("key"))?;
        assert_eq!(file["hooks"]["PreToolUse"][1]["hooks"][0], other);
        assert_eq!(file["hooks"]["PreToolUse"][0]["matcher"], PATCH_MATCHER);
        assert_eq!(
            file["hooks"]["PreToolUse"][0]["hooks"][0]["type"],
            "mcp_tool"
        );
        assert_eq!(
            file["hooks"]["PostToolUse"][0]["hooks"][1]["type"],
            "mcp_tool"
        );
        assert_eq!(
            file["hooks"]["UserPromptSubmit"][0]["hooks"][0]["input"]["prompt"],
            "${prompt}"
        );
        let once = file.clone();
        update(&mut file, exe, Some("key"))?;
        assert_eq!(file, once);
        update(&mut file, exe, None)?;
        assert_eq!(file["extra"], 42);
        assert_eq!(file["hooks"]["PostToolUse"][0]["hooks"], json!([other]));
        assert!(!file.to_string().contains(SERVER));
        assert!(update(&mut json!({"hooks":false}), exe, Some("k")).is_err());
        Ok(())
    }
    #[test]
    fn preserve_custom_toml_and_refuse_server_collisions() -> Result<()> {
        let exe = Path::new(r"C:\用户's plugins\bin\edit-timeline-winc.exe");
        let original = "# settings\nmodel = 'abc'\n[mcp_servers.other]\ncommand = 'other.exe'\n";
        let mut doc = read_toml(original)?;
        let key = edit_server(&mut doc, exe, true)?.unwrap();
        let once = doc.to_string();
        assert_eq!(edit_server(&mut doc, exe, true)?, Some(key));
        assert_eq!(doc.to_string(), once);
        assert!(once.contains(original));
        let mut loaded = read_toml(&once)?;
        edit_server(&mut loaded, exe, false)?;
        assert_eq!(loaded.to_string(), original);
        let mut conflict = read_toml("[mcp_servers.edit_timeline_codex]\ncommand='other.exe'\n")?;
        assert!(edit_server(&mut conflict, exe, true).is_err());
        assert!(edit_server(&mut conflict, exe, false).is_err());
        assert!(conflict.to_string().contains("other.exe"));
        Ok(())
    }
}
