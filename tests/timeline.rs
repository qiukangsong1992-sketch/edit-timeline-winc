use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Command, Stdio},
};

fn plugin(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_edit-timeline-winc"));
    cmd.env("USERPROFILE", home)
        .env("CODEX_HOME", home.join(".codex"));
    cmd
}

fn hook(home: &Path, root: &Path, event: &str, call: &str) {
    let mut child = plugin(home)
        .arg("hook")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let data = json!({"hook_event_name":event,"session_id":"s","turn_id":"t","tool_use_id":call,
        "cwd":root,"tool_name":"apply_patch","prompt":"更新中文文件",
        "tool_input":{"command":"*** Begin Patch\n*** Update File: 中文.txt\n*** End Patch"}});
    child
        .stdin
        .take()
        .unwrap()
        .write_all(data.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success() && output.stderr.is_empty(),
        "{:?}",
        output
    );
}

fn send(input: &mut impl Write, method: &str, args: Value) {
    let msg = json!({"jsonrpc":"2.0","method":method,"params":args}).to_string();
    write!(input, "Content-Length: {}\r\n\r\n{}", msg.len(), msg).unwrap();
    input.flush().unwrap();
}

fn reply(reader: &mut impl BufRead, target: &str) -> Value {
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).unwrap();
        let len = header
            .trim()
            .strip_prefix("Content-Length: ")
            .unwrap()
            .parse()
            .unwrap();
        reader.read_line(&mut header).unwrap();
        let mut data = vec![0; len];
        reader.read_exact(&mut data).unwrap();
        let msg: Value = serde_json::from_slice(&data).unwrap();
        if msg["method"] == "winc/notify" && target != "winc/notify" {
            assert!(msg["params"]["message"].as_str().unwrap().contains("/hooks"), "{msg}");
        }
        if msg["method"] == target {
            return msg["params"].clone();
        }
    }
}

#[test]
fn sidebar_and_hooks() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let root = home.join("demo");
    fs::create_dir(&root).unwrap();
    let path = root.join("中文.txt");
    let mut child = plugin(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    send(
        &mut input,
        "winc/initialize",
        json!({"workspace":{"path":root}}),
    );
    send(
        &mut input,
        "winc/pageOpened",
        json!({"page":"timeline","tab":42}),
    );
    reply(&mut reader, "winc/render");
    send(&mut input, "winc/click", json!({"id":"install"}));
    reply(&mut reader, "winc/render");
    assert!(home.join(".codex/hooks.json").exists());
    fs::write(&path, "A").unwrap();
    hook(home, &root, "UserPromptSubmit", "1");
    for (call, body) in [("1", "B"), ("2", "C")] {
        hook(home, &root, "PreToolUse", call);
        fs::write(&path, body).unwrap();
        hook(home, &root, "PostToolUse", call);
        hook(home, &root, "PostToolUse", call);
    }
    send(&mut input, "winc/click", json!({"id":"reload"}));
    let page = reply(&mut reader, "winc/render");
    let page_text = page.to_string();
    assert!(page_text.contains("更新中文文件"));
    let id = page_text
        .split("open:")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap();
    send(&mut input, "winc/click", json!({"id":format!("open:{id}")}));
    send(&mut input, "winc/click", json!({"id":"diff:0"}));
    let diff = reply(&mut reader, "winc/showDiff");
    assert_eq!(diff["left"]["text"], "A");
    assert_eq!(diff["right"]["text"], "C");
    send(&mut input, "winc/click", json!({"id":"restore"}));
    send(&mut input, "winc/click", json!({"id":"yes"}));
    reply(&mut reader, "winc/notify");
    assert_eq!(fs::read_to_string(&path).unwrap(), "A");
    send(&mut input, "winc/exit", json!({}));
    assert!(child.wait().unwrap().success());
}
