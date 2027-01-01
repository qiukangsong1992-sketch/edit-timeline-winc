//! Winc 与模拟 Hook 分属两个进程分支。共享服务、桌面端不继承 Winc 的环境或父进程。
mod common;
use serde_json::json;
use std::{
    env, fs,
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

fn send(client: &mut common::Client, home: &Path, session: &str, kind: &str, tool: &str) {
    let event = json!({
        "session_id":session, "turn_id":session, "tool_use_id":session,
        "hook_event_name":kind, "tool_name":tool, "prompt":session,
        "cwd":home.join("demo"),
        "tool_input":{"command":format!("*** Begin Patch\n*** Add File: {session}.txt\n*** End Patch")}
    });
    client.send(event);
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

fn patch(client: &mut common::Client, home: &Path, session: &str) {
    let start = Instant::now();
    send(client, home, session, "PreToolUse", "apply_patch");
    fs::write(home.join("demo").join(format!("{session}.txt")), "test").unwrap();
    send(client, home, session, "PostToolUse", "apply_patch");
    println!("session={session} patch={:?}", start.elapsed());
}

fn endpoint(dir: &Path) -> PathBuf {
    let mut endpoints = fs::read_dir(dir.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.path().join("endpoint.json"))
        .filter(|p| p.is_file());
    let first = endpoints.next().expect("missing MCP endpoint");
    assert!(endpoints.next().is_none());
    first
}

fn wait_for_exit(dir: &Path) {
    let start = Instant::now();
    while fs::read_dir(dir.parent().unwrap())
        .unwrap()
        .flatten()
        .any(|e| e.path().join("endpoint.json").exists())
    {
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
    let mut client = common::Client::start(home);
    let first = open_editor(home);
    assert!(!dir.exists());
    send(&mut client, home, "shell", "PreToolUse", "Bash");
    send(&mut client, home, "shell", "PostToolUse", "Bash");
    assert!(!dir.exists());

    let start = Instant::now();
    send(
        &mut client,
        home,
        "daemon",
        "UserPromptSubmit",
        "apply_patch",
    );
    println!("cold prompt={:?}", start.elapsed());
    let endpoint = endpoint(&dir);
    let address = fs::read(&endpoint).unwrap();
    let db = rusqlite::Connection::open(dir.join("history.sqlite")).unwrap();
    let count = || -> i64 {
        db.query_row("SELECT count(*) FROM turns", [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(count(), 0);
    patch(&mut client, home, "daemon");
    assert_eq!(count(), 1);
    let second = open_editor(home);
    close_editor(first);
    sleep(Duration::from_millis(120));
    send(
        &mut client,
        home,
        "desktop",
        "UserPromptSubmit",
        "apply_patch",
    );
    patch(&mut client, home, "desktop");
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
    send(
        &mut client,
        home,
        "closed",
        "UserPromptSubmit",
        "apply_patch",
    );
    patch(&mut client, home, "closed");
    assert!(!endpoint.exists());
    assert_eq!(count(), 2);
}

#[test]
fn first_patch_recovers_without_prompt_or_parent_link() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let dir = setup(home);
    let mut client = common::Client::start(home);
    let editor = open_editor(home);
    patch(&mut client, home, "no-prompt");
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
    let mut client = common::Client::start(home);
    let base = dir.parent().unwrap();
    send(
        &mut client,
        home,
        "closed",
        "UserPromptSubmit",
        "apply_patch",
    );
    patch(&mut client, home, "closed");
    assert!(!dir.exists());

    let editor = open_editor(home);
    fs::create_dir(base.join("excluded")).unwrap();
    let marker = base.join("excluded").join(dir.file_name().unwrap());
    fs::write(&marker, b"1").unwrap();
    send(
        &mut client,
        home,
        "excluded",
        "UserPromptSubmit",
        "apply_patch",
    );
    patch(&mut client, home, "excluded");
    assert!(!dir.exists());
    fs::remove_file(&marker).unwrap();
    fs::remove_file(base.join("global/enabled")).unwrap();
    patch(&mut client, home, "disabled");
    assert!(!dir.exists());

    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("enabled"), b"1").unwrap();
    patch(&mut client, home, "allowed");
    assert!(dir.join("history.sqlite").exists());
    close_editor(editor);
    wait_for_exit(&dir);
}
#[test]
fn concurrent_events_after_last_editor_exits_are_ignored() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let dir = setup(home);
    let editor = open_editor(home);
    let mut clients: Vec<_> = (0..3).map(|_| common::Client::start(home)).collect();
    patch(&mut clients[0], home, "live");
    close_editor(editor);
    wait_for_exit(&dir);
    let barrier = std::sync::Barrier::new(clients.len());
    std::thread::scope(|scope| {
        for client in &mut clients {
            let ready = &barrier;
            scope.spawn(move || {
                ready.wait();
                send(
                    client,
                    home,
                    "after-exit",
                    "UserPromptSubmit",
                    "apply_patch",
                );
                send(client, home, "after-exit", "PreToolUse", "apply_patch");
            });
        }
    });
    wait_for_exit(&dir);
    let db = rusqlite::Connection::open(dir.join("history.sqlite")).unwrap();
    let records: i64 = db
        .query_row("SELECT count(*) FROM turns", [], |r| r.get(0))
        .unwrap();
    assert_eq!(records, 1);
}

#[test]
fn second_connection_recovers_pending_patch_after_leader_is_killed() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let dir = setup(home);
    let editor = open_editor(home);
    let mut leader = common::Client::start(home);
    let mut next = common::Client::start(home);
    let path = home.join("demo").join("handoff.txt");
    fs::write(&path, "old content").unwrap();
    send(
        &mut leader,
        home,
        "handoff",
        "UserPromptSubmit",
        "apply_patch",
    );
    send(&mut next, home, "handoff", "PreToolUse", "apply_patch");
    let owner = || {
        serde_json::from_slice::<serde_json::Value>(&fs::read(endpoint(&dir)).unwrap()).unwrap()
            ["pid"]
            .as_u64()
            .unwrap()
    };
    assert_eq!(owner(), leader.pid() as u64);
    drop(leader);
    fs::write(&path, "new content").unwrap();
    send(&mut next, home, "handoff", "PostToolUse", "apply_patch");
    send(&mut next, home, "handoff", "PostToolUse", "apply_patch");
    assert_eq!(owner(), next.pid() as u64);
    let db = rusqlite::Connection::open(dir.join("history.sqlite")).unwrap();
    let (n, prompt, before, after): (i64, String, Vec<u8>, Vec<u8>) = db
        .query_row(
            "SELECT count(*), t.prompt, b.body, a.body FROM turns t, json_each(t.files) f
         JOIN blobs b ON b.hash=json_extract(f.value,'$.before')
         JOIN blobs a ON a.hash=json_extract(f.value,'$.after') WHERE f.key='handoff.txt'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(n, 1);
    assert_eq!(prompt, "handoff");
    assert_eq!(
        zstd::bulk::decompress(&before, 1024).unwrap(),
        b"old content"
    );
    assert_eq!(
        zstd::bulk::decompress(&after, 1024).unwrap(),
        b"new content"
    );
    close_editor(editor);
    wait_for_exit(&dir);
}

fn recover_while_contended(block_registration: bool) {
    use std::os::windows::fs::OpenOptionsExt;
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let dir = setup(home);
    let editor = open_editor(home);
    let mut leader = common::Client::start(home);
    let mut clients = [common::Client::start(home), common::Client::start(home)];
    for (client, session) in clients.iter_mut().zip(["left", "right"]) {
        send(
            &mut leader,
            home,
            session,
            "UserPromptSubmit",
            "apply_patch",
        );
        send(client, home, session, "PreToolUse", "apply_patch");
        fs::write(home.join("demo").join(format!("{session}.txt")), session).unwrap();
    }
    let registration = endpoint(&dir);
    drop(leader);
    // 分别模拟旧登记文件不允许替换、旧主锁延迟释放。两次都保留旧管道地址。
    let guard = if block_registration {
        fs::File::options()
            .read(true)
            .share_mode(3)
            .open(&registration)
            .unwrap()
    } else {
        let lock = fs::File::options()
            .write(true)
            .open(registration.with_file_name("owner.lock"))
            .unwrap();
        lock.try_lock().unwrap();
        lock
    };
    let barrier = std::sync::Barrier::new(clients.len() + 1);
    std::thread::scope(|scope| {
        for (client, session) in clients.iter_mut().zip(["left", "right"]) {
            let ready = &barrier;
            scope.spawn(move || {
                ready.wait();
                send(client, home, session, "PostToolUse", "apply_patch");
                send(client, home, session, "PostToolUse", "apply_patch");
            });
        }
        barrier.wait();
        sleep(Duration::from_millis(300));
        drop(guard);
    });
    let active: serde_json::Value =
        serde_json::from_slice(&fs::read(endpoint(&dir)).unwrap()).unwrap();
    assert!(clients.iter().any(|client| active["pid"] == client.pid()));
    let db = rusqlite::Connection::open(dir.join("history.sqlite")).unwrap();
    let (records, matching): (i64, i64) = db
        .query_row(
            "SELECT count(*), count(DISTINCT CASE WHEN f.key=t.prompt || '.txt' THEN t.prompt END)
         FROM turns t, json_each(t.files) f",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((records, matching), (2, 2));
    close_editor(editor);
    wait_for_exit(&dir);
}

#[test]
fn concurrent_takeover_waits_for_endpoint_reader() {
    recover_while_contended(true);
}

#[test]
fn concurrent_takeover_retries_delayed_owner_lock() {
    recover_while_contended(false);
}

#[test]
fn clear_between_pre_and_takeover_cannot_resurrect_a_record() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let dir = setup(home);
    let editor = open_editor(home);
    let mut leader = common::Client::start(home);
    let mut next = common::Client::start(home);
    send(&mut leader, home, "cleared", "PreToolUse", "apply_patch");
    let db = rusqlite::Connection::open(dir.join("history.sqlite")).unwrap();
    db.execute("UPDATE capture_state SET epoch=epoch+1", [])
        .unwrap();
    drop(leader);
    fs::write(home.join("demo/cleared.txt"), "after clear").unwrap();
    send(&mut next, home, "cleared", "PostToolUse", "apply_patch");
    assert_eq!(
        db.query_row("SELECT count(*) FROM turns", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
    close_editor(editor);
    wait_for_exit(&dir);
}
