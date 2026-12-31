//! Winc 与模拟 Hook 分属两个进程分支。共享服务、桌面端不继承 Winc 的环境或父进程。
use serde_json::json;
use std::{
    env, fs,
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

fn send(home: &Path, session: &str, kind: &str, tool: &str) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_edit-timeline-winc"))
        .arg("hook")
        .env_remove("WINC_TERMINAL")
        .env("USERPROFILE", home)
        .env("CODEX_HOME", home.join(".codex"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let event = json!({
        "session_id":session, "turn_id":session, "tool_use_id":session,
        "hook_event_name":kind, "tool_name":tool, "prompt":session,
        "cwd":home.join("demo"),
        "tool_input":{"command":format!("*** Begin Patch\n*** Add File: {session}.txt\n*** End Patch")}
    });
    let mut input = child.stdin.take().unwrap();
    write!(input, "{event}").unwrap();
    if session == "no-prompt" {
        // 模拟外层命令解释器写完一个 JSON 后，仍保留 stdin 的写端。
        let start = Instant::now();
        while child.try_wait().unwrap().is_none() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "waiting for stdin EOF"
            );
            sleep(Duration::from_millis(10));
        }
    }
    drop(input);
    println!("sent {session} {kind}");
    let out = child.wait_with_output().unwrap();
    println!("completed {session} {kind}");
    assert!(
        out.status.success() && out.stdout.is_empty() && out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// 这个子进程只模拟一个正在运行的编辑器。它不会加载插件、打开侧栏或调用 Hook。
#[test]
fn editor_fixture() {
    let exe = env::current_exe().unwrap();
    if !exe.ends_with("winc.exe") {
        return;
    }
    println!("editor ready");
    io::stdout().flush().unwrap();
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line).unwrap();
}

fn open_editor(home: &Path) -> Child {
    let mut child = Command::new(home.join("winc.exe"))
        .args(["--exact", "editor_fixture", "--nocapture"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = io::BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    while !line.contains("editor ready") {
        assert_ne!(output.read_line(&mut line).unwrap(), 0);
    }
    // 保留输出管道，测试进程结束时还会打印测试摘要。
    child.stdout = Some(output.into_inner());
    child
}

fn close_editor(mut child: Child) {
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
}

fn patch(home: &Path, session: &str) {
    let start = Instant::now();
    send(home, session, "PreToolUse", "apply_patch");
    fs::write(home.join("demo").join(format!("{session}.txt")), "test").unwrap();
    send(home, session, "PostToolUse", "apply_patch");
    println!("session={session} patch={:?}", start.elapsed());
}

fn wait_for_exit(dir: &Path) {
    let start = Instant::now();
    while dir.join("endpoint.json").exists() {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "collector still running"
        );
        sleep(Duration::from_millis(40));
    }
}

fn setup(home: &Path) -> PathBuf {
    let root = home.join("demo");
    fs::create_dir(&root).unwrap();
    fs::copy(env::current_exe().unwrap(), home.join("winc.exe")).unwrap();
    let base = home.join("AppData/Local/edit-timeline-winc");
    fs::create_dir_all(base.join("global")).unwrap();
    fs::write(base.join("global/enabled"), b"1").unwrap();
    let path = root
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .to_lowercase();
    base.join(blake3::hash(path.as_bytes()).to_hex().as_str())
}

#[test]
fn shared_service_activates_only_on_demand_and_reuses_receiver() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let dir = setup(home);
    let first = open_editor(home);
    assert!(!dir.exists());
    send(home, "shell", "PreToolUse", "Bash");
    send(home, "shell", "PostToolUse", "Bash");
    assert!(!dir.exists());

    let start = Instant::now();
    send(home, "daemon", "UserPromptSubmit", "apply_patch");
    println!("cold prompt={:?}", start.elapsed());
    let endpoint = dir.join("endpoint.json");
    let address = fs::read(&endpoint).unwrap();
    let db = rusqlite::Connection::open(dir.join("history.sqlite")).unwrap();
    let count = || -> i64 {
        db.query_row("SELECT count(*) FROM turns", [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(count(), 0);
    patch(home, "daemon");
    assert_eq!(count(), 1);
    let second = open_editor(home);
    close_editor(first);
    sleep(Duration::from_millis(120));
    send(home, "desktop", "UserPromptSubmit", "apply_patch");
    patch(home, "desktop");
    assert_eq!(count(), 2);
    let matches: i64 = db
        .query_row(
            "SELECT count(*) FROM turns WHERE prompt IN ('daemon','desktop')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(matches, 2);
    assert_eq!(fs::read(&endpoint).unwrap(), address);
    close_editor(second);
    wait_for_exit(&dir);
    // 模拟共享服务在 Winc 退出后继续执行补丁。
    send(home, "closed", "UserPromptSubmit", "apply_patch");
    patch(home, "closed");
    assert!(!endpoint.exists());
    assert_eq!(count(), 2);
}

#[test]
fn first_patch_recovers_without_prompt_or_parent_link() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let dir = setup(home);
    let editor = open_editor(home);
    patch(home, "no-prompt");
    let db = rusqlite::Connection::open(dir.join("history.sqlite")).unwrap();
    let changes: String = db
        .query_row("SELECT files FROM turns", [], |row| row.get(0))
        .unwrap();
    assert!(changes.contains("no-prompt.txt"));
    assert!(!dir.join("hook-prompt.log").exists());
    close_editor(editor);
    wait_for_exit(&dir);
}

#[test]
fn no_editor_or_excluded_or_disabled_project_does_not_start() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let dir = setup(home);
    let base = dir.parent().unwrap();
    send(home, "closed", "UserPromptSubmit", "apply_patch");
    patch(home, "closed");
    assert!(!dir.exists());

    let editor = open_editor(home);
    fs::create_dir(base.join("excluded")).unwrap();
    let marker = base.join("excluded").join(dir.file_name().unwrap());
    fs::write(&marker, b"1").unwrap();
    send(home, "excluded", "UserPromptSubmit", "apply_patch");
    patch(home, "excluded");
    assert!(!dir.exists());
    fs::remove_file(&marker).unwrap();
    fs::remove_file(base.join("global/enabled")).unwrap();
    patch(home, "disabled");
    assert!(!dir.exists());

    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("enabled"), b"1").unwrap();
    patch(home, "allowed");
    assert!(dir.join("history.sqlite").exists());
    close_editor(editor);
    wait_for_exit(&dir);
}
