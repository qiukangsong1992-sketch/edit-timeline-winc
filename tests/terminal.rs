//! 在隔离目录中用测试程序模拟 Winc → Codex 的进程树。运行正式 Hook，不绕过进程检查。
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

fn fixture(home: &Path, program: &str, session: &str) -> Command {
    let mut cmd = Command::new(home.join(program));
    cmd.args(["--exact", "terminal_process", "--nocapture"])
        .env("TIMELINE_TEST_SESSION", session)
        .env("USERNAME", "timeline-test")
        .env("WINC_TERMINAL", r"\\.\pipe\winc-timeline-test-app");
    if session == "no-prompt" || session == "no-marker" {
        cmd.env_remove("WINC_TERMINAL");
    }
    cmd
}

#[test]
fn terminal_process() {
    let Ok(session) = env::var("TIMELINE_TEST_SESSION") else {
        return;
    };
    let exe = env::current_exe().unwrap();
    let home = exe.parent().unwrap();
    if exe.ends_with("winc.exe") || exe.ends_with("winc-pty.exe") {
        let next = if exe.ends_with("winc.exe") && session == "no-prompt" {
            "winc-pty.exe"
        } else {
            "codex.exe"
        };
        let status = fixture(home, next, &session).status().unwrap();
        assert!(status.success());
        return;
    }
    assert!(exe.ends_with("codex.exe"));
    let start = Instant::now();
    if session != "no-prompt" {
        send(home, &session, "UserPromptSubmit", "apply_patch");
    }
    let prompt = start.elapsed();
    let start = Instant::now();
    send(home, &session, "PreToolUse", "apply_patch");
    fs::write(home.join("demo").join(format!("{session}.txt")), "test").unwrap();
    send(home, &session, "PostToolUse", "apply_patch");
    println!(
        "session={session} prompt={prompt:?} patch={:?}",
        start.elapsed()
    );
    fs::write(home.join(format!("{session}.ready")), b"done").unwrap();
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line).unwrap();
}

fn wait_for(mut check: impl FnMut() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(start.elapsed() < Duration::from_secs(12), "timeout");
        sleep(Duration::from_millis(40));
    }
}

fn setup(home: &Path) -> PathBuf {
    let root = home.join("demo");
    fs::create_dir(&root).unwrap();
    for exe in ["winc.exe", "winc-pty.exe", "codex.exe"] {
        fs::copy(env::current_exe().unwrap(), home.join(exe)).unwrap();
    }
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

fn launch(home: &Path, session: &str) -> Child {
    let mut child = fixture(home, "winc.exe", session)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while !home.join(format!("{session}.ready")).exists() {
        assert!(child.try_wait().unwrap().is_none(), "fixture exited");
        if start.elapsed() > Duration::from_secs(10) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("Hook did not complete in session {session}");
        }
        sleep(Duration::from_millis(40));
    }
    child
}

#[test]
fn automatic_capture_shares_one_receiver_and_releases_it() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let dir = setup(home);
    let endpoint = dir.join("endpoint.json");
    let mut first = launch(home, "one");
    let address = fs::read(&endpoint).unwrap();
    let mut second = launch(home, "two");
    assert_eq!(fs::read(&endpoint).unwrap(), address);
    let db = rusqlite::Connection::open(dir.join("history.sqlite")).unwrap();
    let count = |prompt: &str| -> i64 {
        db.query_row("SELECT count(*) FROM turns WHERE prompt=?", [prompt], |r| {
            r.get(0)
        })
        .unwrap()
    };
    assert_eq!(count("one"), 1);
    assert_eq!(count("two"), 1);
    send(home, "outside", "UserPromptSubmit", "apply_patch");
    assert_eq!(count("outside"), 0);
    drop(first.stdin.take());
    assert!(first.wait().unwrap().success());
    assert_eq!(fs::read(&endpoint).unwrap(), address);
    // 窗口先退出，Codex 仍有打开的 stdin，此时接收端也必须退出。
    second.kill().unwrap();
    second.wait().unwrap();
    wait_for(|| !endpoint.exists());
    drop(second.stdin.take());
}

#[test]
fn first_patch_can_start_capture_without_prompt_or_terminal_variable() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let dir = setup(home);
    let mut window = launch(home, "no-prompt");
    let db = rusqlite::Connection::open(dir.join("history.sqlite")).unwrap();
    let changes: String = db
        .query_row("SELECT files FROM turns", [], |row| row.get(0))
        .unwrap();
    assert!(changes.contains("no-prompt.txt"));
    assert!(!dir.join("hook-prompt.log").exists());
    assert!(fs::read_to_string(dir.join("hook-pre.log"))
        .unwrap()
        .contains("started"));
    drop(window.stdin.take());
    assert!(window.wait().unwrap().success());
    wait_for(|| !dir.join("endpoint.json").exists());
}

#[test]
fn marker_alone_exclusion_and_disabled_capture_never_start_a_receiver() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let dir = setup(home);
    let base = dir.parent().unwrap();
    let status = fixture(home, "codex.exe", "no-editor")
        .stdin(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());
    assert!(!dir.exists());
    // 只有一个同名编辑器祖先进程，缺少终端进程和环境标记时仍应拒绝。
    let mut invalid = launch(home, "no-marker");
    drop(invalid.stdin.take());
    assert!(invalid.wait().unwrap().success());
    assert!(!dir.exists());
    fs::create_dir(base.join("excluded")).unwrap();
    let marker = base.join("excluded").join(dir.file_name().unwrap());
    fs::write(&marker, b"1").unwrap();
    for session in ["excluded", "disabled"] {
        let mut window = launch(home, session);
        drop(window.stdin.take());
        assert!(window.wait().unwrap().success());
        assert!(!dir.exists());
        if session == "excluded" {
            fs::remove_file(&marker).unwrap();
            fs::remove_file(base.join("global/enabled")).unwrap();
        }
    }
}
