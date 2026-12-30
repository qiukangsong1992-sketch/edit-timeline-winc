use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

const EVENTS: [&str; 3] = ["UserPromptSubmit", "PreToolUse", "PostToolUse"];

pub(crate) const PATCH_MATCHER: &str = "^apply_patch$";

pub(crate) fn config_path() -> Result<PathBuf> {
    let home = match env::var_os("CODEX_HOME") {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(env::var_os("USERPROFILE").context("未找到用户目录")?).join(".codex"),
    };
    Ok(home.join("hooks.json"))
}

fn program_path(exe: &Path) -> Result<&str> {
    let path = exe
        .to_str()
        .context("程序路径无效")?
        .trim_start_matches(r"\\?\");
    ensure!(
        !path.contains(['"', '%', '\n', '\r']),
        "请使用不含特殊字符的安装目录"
    );
    Ok(path)
}

fn wrapped(path: &str) -> String {
    format!(
        "powershell.exe -NoProfile -NonInteractive -Command \"& '{}' hook\"",
        path.replace('\'', "''")
    )
}

pub(crate) fn command(exe: &Path) -> Result<String> {
    let path = program_path(exe)?;
    // 普通路径可以直接交给 Codex 当前的命令解释器。含空格的路径在
    // cmd 和 PowerShell 中调用语法不同，保留已兼容两者的旧写法。
    if path
        .chars()
        .all(|c| c.is_alphanumeric() || r":\/._-".contains(c))
    {
        Ok(format!("{path} hook"))
    } else {
        Ok(wrapped(path))
    }
}

pub fn configured() -> Result<bool> {
    let path = config_path()?;
    if !path.exists() {
        return Ok(false);
    }
    let data = fs::read_to_string(path)?;
    let file: Value = serde_json::from_str(data.trim_start_matches('\u{feff}'))?;
    let cmd = command(&env::current_exe()?)?;
    Ok(EVENTS.iter().all(|name| {
        file["hooks"][*name].as_array().is_some_and(|groups| {
            groups.iter().any(|group| {
                (*name == "UserPromptSubmit" || group["matcher"] == PATCH_MATCHER)
                    && group["hooks"].as_array().is_some_and(|list| {
                        list.iter()
                            .any(|item| item["type"] == "command" && item["command"] == cmd)
                    })
            })
        })
    }))
}

#[derive(Clone, Copy, PartialEq)]
enum Change {
    Install,
    Remove,
    Migrate,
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

fn update(file: &mut Value, exe: &Path, change: Change) -> Result<()> {
    let cmd = command(exe)?;
    // 只迁移本插件同一安装目录的旧命令，保留其他插件或用户手写的 Hook。
    let mut owned = vec![cmd.clone(), wrapped(program_path(exe)?)];
    if let Some(other) = alternate(exe) {
        owned.push(command(&other)?);
        owned.push(wrapped(program_path(&other)?));
    }
    if change != Change::Install && file.get("hooks").is_none() {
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
        // 自动迁移不新增事件，也不重新开启用户已删除的 Hook。
        if change != Change::Install && !hooks.contains_key(name) {
            continue;
        }
        let groups = hooks
            .entry(name)
            .or_insert(json!([]))
            .as_array_mut()
            .context("事件分组格式错误")?;
        let mut found = false;
        let mut separate = None;
        let mut i = 0;
        while i < groups.len() {
            let needs_matcher = name != "UserPromptSubmit" && groups[i]["matcher"] != PATCH_MATCHER;
            let list = groups[i]["hooks"]
                .as_array_mut()
                .context("命令列表格式错误")?;
            let count = list.len();
            list.retain_mut(|item| {
                let Some(value) = item["command"].as_str() else {
                    return true;
                };
                if item["type"] != "command"
                    || !owned.iter().any(|entry| value.eq_ignore_ascii_case(entry))
                {
                    return true;
                }
                if change == Change::Remove || found {
                    return false;
                }
                item["command"] = json!(cmd);
                found = true;
                // 同组可能还有别的插件。需要收窄范围时只移动本插件的命令，保留它原来的超时等设置。
                if needs_matcher {
                    separate = Some(item.clone());
                    return false;
                }
                true
            });
            if count > 0 && list.is_empty() {
                groups.remove(i);
            } else {
                i += 1;
            }
        }
        if change == Change::Install && !found {
            separate = Some(json!({"type":"command","command":cmd,"timeout":15}));
        }
        if let Some(item) = separate {
            let mut group = json!({"hooks":[item]});
            if name != "UserPromptSubmit" {
                group["matcher"] = json!(PATCH_MATCHER);
            }
            groups.push(group);
        }
    }
    Ok(())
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

// 用户主动配置和升级迁移共用备份与原子替换，返回配置是否实际改变。
fn sync_hooks(change: Change) -> Result<bool> {
    let path = config_path()?;
    let parent = path.parent().context("无法定位配置目录")?;
    let original = if path.try_exists()? {
        Some(fs::read_to_string(&path)?)
    } else if change != Change::Install {
        return Ok(false);
    } else {
        fs::create_dir_all(parent)?;
        None
    };
    let mut file: Value = serde_json::from_str(
        original
            .as_deref()
            .unwrap_or("{}")
            .trim_start_matches('\u{feff}'),
    )?;
    let previous = file.clone();
    update(&mut file, &env::current_exe()?, change)?;
    if previous == file {
        return Ok(false);
    }
    let mut temp = NamedTempFile::new_in(parent)?;
    writeln!(temp, "{}", serde_json::to_string_pretty(&file)?)?;
    temp.as_file().sync_all()?;
    if let Some(text) = original {
        ensure!(fs::read_to_string(&path)? == text, "配置刚被修改，请重试");
        let backup = path.with_extension(format!(
            "json.bak-{}",
            chrono::Utc::now().timestamp_micros()
        ));
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(backup)?
            .write_all(text.as_bytes())?;
        temp.persist(&path)?;
    } else {
        temp.persist_noclobber(&path)?;
    }
    Ok(true)
}

pub fn migrate() -> Result<bool> {
    sync_hooks(Change::Migrate)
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
    sync_hooks(Change::Remove)?;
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
        sync_hooks(Change::Install)?;
    } else if !another {
        sync_hooks(Change::Remove)?;
    }
    let flag = dir.join("enabled");
    if install {
        fs::write(flag, b"1")?;
    } else if flag.exists() {
        fs::remove_file(flag)?;
    }
    Ok(())
}

#[test]
fn preserve_other_hooks() {
    let exe = Path::new(r"C:\demo\bin\edit-timeline-winc.exe");
    let mut file = json!({"hooks":{"PreToolUse":[{"hooks":[{"command":"other"}]}]},"extra":1});
    update(&mut file, exe, Change::Install).unwrap();
    assert!(file["hooks"]["UserPromptSubmit"][0]
        .get("matcher")
        .is_none());
    assert_eq!(file["hooks"]["PreToolUse"][1]["matcher"], "^apply_patch$");
    assert_eq!(file["hooks"]["PostToolUse"][0]["matcher"], "^apply_patch$");
    let installed = file.clone();
    update(&mut file, exe, Change::Install).unwrap();
    assert_eq!(installed, file);
    update(&mut file, exe, Change::Remove).unwrap();
    assert_eq!(
        file["hooks"]["PreToolUse"][0]["hooks"][0]["command"],
        "other"
    );
    assert_eq!(file["extra"], 1);
    assert!(update(&mut json!({"hooks":false}), exe, Change::Install).is_err());
}

#[test]
fn migrate_wrapped_command_without_losing_user_options() -> Result<()> {
    let exe = Path::new(r"C:\插件\bin\edit-timeline-winc.exe");
    let direct = command(exe)?;
    assert_eq!(direct, r"C:\插件\bin\edit-timeline-winc.exe hook");
    let old = wrapped(program_path(exe)?);
    let mut file = json!({"hooks":{"PostToolUse":[{"matcher":PATCH_MATCHER,"hooks":[
        {"type":"command","command":old,"timeout":19},
        {"type":"command","command":direct},
        {"type":"command","command":"other"}
    ]}]}});
    update(&mut file, exe, Change::Migrate)?;
    let list = &file["hooks"]["PostToolUse"][0]["hooks"];
    assert_eq!(
        list,
        &json!([
            {"type":"command","command":direct,"timeout":19},
            {"type":"command","command":"other"}
        ])
    );
    assert!(file["hooks"].get("PreToolUse").is_none());
    let spaced = Path::new(r"C:\My Plugins\bin\edit-timeline-winc.exe");
    assert_eq!(command(spaced)?, wrapped(program_path(spaced)?));
    Ok(())
}

#[test]
fn migrate_and_deduplicate_only_this_installation() -> Result<()> {
    let local = Path::new(r"C:\用户's plugins\bin\edit-timeline-winc.exe");
    let market = Path::new(r"C:\用户's plugins\.winc-bin\edit-timeline-winc.exe");
    let other = command(Path::new(r"D:\other\bin\edit-timeline-winc.exe"))?;
    for (from, to) in [(market, local), (local, market)] {
        let old = command(from)?;
        let current = command(to)?;
        let unrelated = json!({"type":"command","command":other});
        let mut config = json!({"hooks":{"PreToolUse":[
            {"hooks":[unrelated,{"type":"command","command":old,"timeout":20}]},
            {"hooks":[{"type":"command","command":current}]}
        ]}});
        update(&mut config, to, Change::Migrate)?;
        assert_eq!(
            config,
            json!({"hooks":{"PreToolUse":[
                {"hooks":[unrelated]},
                {"matcher":PATCH_MATCHER,"hooks":[{"type":"command","command":current,"timeout":20}]}
            ]}})
        );
        let once = config.clone();
        update(&mut config, to, Change::Migrate)?;
        assert_eq!(config, once);
        update(&mut config, from, Change::Remove)?;
        assert_eq!(
            config["hooks"]["PreToolUse"],
            json!([{"hooks":[unrelated]}])
        );
    }
    Ok(())
}
