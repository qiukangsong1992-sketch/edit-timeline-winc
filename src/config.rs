use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

const EVENTS: [&str; 3] = ["UserPromptSubmit", "PreToolUse", "PostToolUse"];

fn config_path() -> Result<PathBuf> {
    let home = match env::var_os("CODEX_HOME") {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(env::var_os("USERPROFILE").context("未找到用户目录")?).join(".codex"),
    };
    Ok(home.join("hooks.json"))
}

fn command() -> Result<String> {
    let exe = env::current_exe()?;
    let path = exe
        .to_str()
        .context("程序路径无效")?
        .trim_start_matches(r"\\?\");
    ensure!(
        !path.contains(['"', '%', '\n', '\r']),
        "请使用不含特殊字符的安装目录"
    );
    Ok(format!(
        "powershell.exe -NoProfile -NonInteractive -Command \"& '{}' hook\"",
        path.replace('\'', "''")
    ))
}

pub fn configured() -> Result<bool> {
    let path = config_path()?;
    if !path.exists() {
        return Ok(false);
    }
    let data = fs::read_to_string(path)?;
    let file: Value = serde_json::from_str(data.trim_start_matches('\u{feff}'))?;
    let cmd = command()?;
    Ok(EVENTS.iter().all(|name| {
        file["hooks"][*name].as_array().is_some_and(|groups| {
            groups.iter().any(|group| {
                group["hooks"]
                    .as_array()
                    .is_some_and(|list| list.iter().any(|item| item["command"] == cmd))
            })
        })
    }))
}

// 不接管其他插件的命令或 Codex 的信任设置。结构异常时保持原文件不变。
fn update(file: &mut Value, cmd: &str, install: bool) -> Result<()> {
    let hooks = file
        .as_object_mut()
        .context("hooks.json 必须是对象")?
        .entry("hooks")
        .or_insert(json!({}))
        .as_object_mut()
        .context("hooks 格式错误")?;
    for name in EVENTS {
        let groups = hooks
            .entry(name)
            .or_insert(json!([]))
            .as_array_mut()
            .context("事件分组格式错误")?;
        for i in (0..groups.len()).rev() {
            let list = groups[i]["hooks"]
                .as_array_mut()
                .context("命令列表格式错误")?;
            let count = list.len();
            list.retain(|item| !(item["type"] == "command" && item["command"] == cmd));
            if count > 0 && list.is_empty() {
                groups.remove(i);
            }
        }
        if install {
            groups.push(json!({"hooks":[{"type":"command","command":cmd,"timeout":15}]}));
        }
    }
    Ok(())
}

pub fn configure(dir: &Path, install: bool) -> Result<()> {
    let path = config_path()?;
    let parent = path.parent().context("无法定位配置目录")?;
    fs::create_dir_all(parent)?;
    let original = if path.try_exists()? {
        Some(fs::read_to_string(&path)?)
    } else {
        None
    };
    let mut file: Value = serde_json::from_str(
        original
            .as_deref()
            .unwrap_or("{}")
            .trim_start_matches('\u{feff}'),
    )?;
    let previous = file.clone();
    let another = fs::read_dir(crate::data_dir()?)?
        .filter_map(Result::ok)
        .any(|entry| entry.path() != dir && entry.path().join("enabled").is_file());
    if install || !another {
        update(&mut file, &command()?, install)?;
        if previous != file && (install || original.is_some()) {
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
        }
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
    let mut file = json!({"hooks":{"PreToolUse":[{"hooks":[{"command":"other"}]}]},"extra":1});
    update(&mut file, "test", true).unwrap();
    let installed = file.clone();
    update(&mut file, "test", true).unwrap();
    assert_eq!(installed, file);
    update(&mut file, "test", false).unwrap();
    assert_eq!(
        file["hooks"]["PreToolUse"][0]["hooks"][0]["command"],
        "other"
    );
    assert_eq!(file["extra"], 1);
    assert!(update(&mut json!({"hooks":false}), "test", true).is_err());
}
