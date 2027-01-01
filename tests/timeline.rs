mod common;
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{ChildStdout, Command, Stdio},
};

fn plugin(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_edit-timeline-winc"));
    cmd.env("USERPROFILE", home)
        .env("CODEX_HOME", home.join(".codex"));
    cmd
}

fn hook(client: &mut common::Client, root: &Path, event: &str, call: &str) {
    send_hook(client, root, event, call, "apply_patch");
}

fn send_hook(client: &mut common::Client, root: &Path, event: &str, call: &str, tool: &str) {
    let data = json!({"hook_event_name":event,"session_id":"s","turn_id":"t","tool_use_id":call,
        "cwd":root,"tool_name":tool,"prompt":"更新中文文件",
        "tool_input":{"command":"*** Begin Patch\n*** Update File: 中文.js\n*** Update File: other.js\n*** End Patch"}});
    client.send(data);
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
        assert_ne!(msg["method"], "winc/setStatus");
        if msg["method"] == "winc/notify" && target != "winc/notify" {
            assert!(
                msg["params"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("/hooks"),
                "{msg}"
            );
        }
        if msg["method"] == target {
            return msg["params"].clone();
        }
    }
}

#[test]
fn timeline_scrolls_without_page_controls_and_searches_unloaded_turns() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let root = home.join("project");
    fs::create_dir(&root).unwrap();
    let mut child = plugin(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let page = json!({"page":"timeline","tab":42});
    let near = json!({"page":"timeline","tab":42,"nearEnd":true});
    send(
        &mut input,
        "winc/initialize",
        json!({
            "workspace":{"path":root},
            "capabilities":{"events":["winc/scrolled"]}
        }),
    );
    send(&mut input, "winc/pageOpened", page.clone());
    reply(&mut reader, "winc/render");

    let key = root
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .to_lowercase();
    let dir = home
        .join("AppData/Local/edit-timeline-winc")
        .join(blake3::hash(key.as_bytes()).to_hex().as_str());
    let db = rusqlite::Connection::open(dir.join("history.sqlite")).unwrap();
    let insert = |start, end| {
        db.execute(
            "WITH RECURSIVE seq(i) AS (SELECT ?1 UNION ALL SELECT i+1 FROM seq WHERE i < ?2)
             INSERT INTO turns(id, time, prompt, files)
             SELECT printf('t%04d',i), 100000-i, printf('任务%04d',i),
                    json_object(printf('src/File%04d.vue',i),json_object('before',NULL,'after',NULL))
             FROM seq", [start,end]).unwrap();
    };
    let visible = |reader: &mut BufReader<ChildStdout>, first: usize, last: usize| {
        let result = reply(reader, "winc/render");
        let text = result.to_string();
        assert!(!text.contains("下一页") && !text.contains("上一页"));
        assert!(!text.contains("载入更早记录"));
        let ids: Vec<_> = result["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|node| node["children"].as_array())
            .flatten()
            .flat_map(|row| {
                let tree = if row["type"] == "tree" {
                    row
                } else {
                    &row["children"][0]
                };
                tree["items"].as_array().into_iter().flatten()
            })
            .filter_map(|item| item["id"].as_str())
            .filter(|id| id.starts_with("open:t"))
            .map(str::to_owned)
            .collect();
        let expected: Vec<_> = (first..=last).map(|i| format!("open:t{i:04}")).collect();
        assert_eq!(ids, expected);
        text
    };
    insert(1, 100);
    send(&mut input, "winc/click", json!({"id":"reload"}));
    visible(&mut reader, 1, 100);
    // 已到末尾时不应因宿主重新布局而进入不断刷新的循环。
    send(&mut input, "winc/scrolled", near.clone());
    insert(101, 357);
    send(&mut input, "winc/click", json!({"id":"reload"}));
    visible(&mut reader, 1, 100);
    for ignored in [
        json!({"page":"timeline","tab":42,"nearEnd":false}),
        json!({"page":"timeline","tab":7,"nearEnd":true}),
        json!({"page":"settings","tab":42,"nearEnd":true}),
    ] {
        send(&mut input, "winc/scrolled", ignored);
    }
    send(
        &mut input,
        "winc/change",
        json!({"id":"row:open:t0082","property":"expanded","item":"open:t0082","value":true}),
    );
    assert!(visible(&mut reader, 1, 100).contains("File0082.vue"));
    for last in [150, 200, 250, 300] {
        send(&mut input, "winc/scrolled", near.clone());
        assert!(visible(&mut reader, 1, last).contains("File0082.vue"));
    }
    send(&mut input, "winc/scrolled", near.clone());
    assert!(visible(&mut reader, 1, 350).contains("row:archive:open:t0301"));
    send(&mut input, "winc/scrolled", near.clone());
    visible(&mut reader, 1, 357);
    send(&mut input, "winc/scrolled", near.clone());
    send(
        &mut input,
        "winc/change",
        json!({
            "id":"row:archive:open:t0301","property":"expanded","item":"open:t0321","value":true
        }),
    );
    let expanded = visible(&mut reader, 1, 357);
    assert!(expanded.contains("File0321.vue"));
    assert!(expanded.contains("restore:open:t0321"));
    assert!(expanded.contains("File0082.vue"));

    send(
        &mut input,
        "winc/input",
        json!({"id":"query","value":"FILE0357"}),
    );
    visible(&mut reader, 357, 357);
    send(
        &mut input,
        "winc/input",
        json!({"id":"query","value":"任务0"}),
    );
    visible(&mut reader, 1, 100);
    send(&mut input, "winc/scrolled", near);
    visible(&mut reader, 1, 150);
    send(&mut input, "winc/exit", json!({}));
    assert!(child.wait().unwrap().success());
}

#[test]
fn sidebar_and_hooks() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let mut client = common::Client::start(home);
    let root = home.join("demo");
    fs::create_dir(&root).unwrap();
    let path = root.join("中文.js");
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
    // 未配置时保留快捷入口，但设置详情必须随按钮切换，展开不能写入配置。
    let initial = reply(&mut reader, "winc/render");
    assert!(initial.to_string().contains("为本项目配置 MCP"));
    assert!(initial.to_string().contains("apply_patch"));
    assert!(initial.to_string().contains("查看 AGENTS.md 建议"));
    send(&mut input, "winc/click", json!({"id":"agents-guide"}));
    let guide = reply(&mut reader, "winc/render").to_string();
    assert!(guide.contains("请优先使用 apply_patch"));
    assert!(!root.join("AGENTS.md").exists());
    send(&mut input, "winc/click", json!({"id":"agents-guide"}));
    assert_eq!(reply(&mut reader, "winc/render"), initial);
    assert!(!initial.to_string().contains("收起设置"));
    send(&mut input, "winc/click", json!({"id":"settings"}));
    let opened = reply(&mut reader, "winc/render");
    let checkbox = &opened["nodes"][2]["children"][1];
    assert_eq!(checkbox["type"], "checkbox");
    assert_eq!(checkbox["id"], "global");
    assert_eq!(checkbox["value"], false);
    assert!(checkbox.get("toggle").is_none());
    assert!(opened.to_string().contains("收起设置"));
    assert!(opened.to_string().contains("Hook 未开启"));
    send(&mut input, "winc/click", json!({"id":"reload"}));
    assert_eq!(reply(&mut reader, "winc/render"), opened);
    send(&mut input, "winc/click", json!({"id":"settings"}));
    assert_eq!(reply(&mut reader, "winc/render"), initial);
    assert!(!home.join(".codex/hooks.json").exists());

    send(&mut input, "winc/click", json!({"id":"install"}));
    let configured = reply(&mut reader, "winc/render");
    assert!(home.join(".codex/hooks.json").exists());
    send(&mut input, "winc/click", json!({"id":"settings"}));
    let details = reply(&mut reader, "winc/render").to_string();
    assert!(details.contains("Hook 待信任"));
    assert!(details.contains("/hooks"));
    assert!(details.contains("重新检测"));
    send(&mut input, "winc/click", json!({"id":"check-hooks"}));
    assert_eq!(reply(&mut reader, "winc/render").to_string(), details);
    assert!(details.contains("重新配置 MCP"));
    assert!(details.contains("停用本项目采集"));
    send(&mut input, "winc/click", json!({"id":"settings"}));
    assert_eq!(reply(&mut reader, "winc/render"), configured);

    let other = root.join("other.js");
    fs::write(&other, "unchanged").unwrap();
    fs::write(&path, "A").unwrap();
    hook(&mut client, &root, "UserPromptSubmit", "1");
    for (call, body) in [("1", "B"), ("2", "C")] {
        hook(&mut client, &root, "PreToolUse", call);
        fs::write(&path, body).unwrap();
        fs::write(&other, "new content").unwrap();
        hook(&mut client, &root, "PostToolUse", call);
        hook(&mut client, &root, "PostToolUse", call);
    }
    send(&mut input, "winc/click", json!({"id":"reload"}));
    let page = reply(&mut reader, "winc/render");
    let page_text = page.to_string();
    assert!(page_text.contains("更新中文文件"));
    assert!(!page_text.contains("置顶"));
    let rows = &page["nodes"].as_array().unwrap().last().unwrap()["children"];
    let day = &rows[0]["items"][0];
    assert_eq!(day["text"], "今天");
    let turn = &rows[1]["children"][0];
    assert_eq!(turn["items"][0]["expanded"], true);
    assert_eq!(turn["items"][0]["count"], 2);
    let files = rows[2]["children"].as_array().unwrap();
    let actions = &files
        .iter()
        .find(|row| row["children"][0]["items"][0]["text"] == "中文.js")
        .unwrap()["children"];
    let file = &actions[0]["items"][0];
    assert_eq!(file["mark"], "modified");
    assert!(rows[2].get("style").is_none());
    assert!(!page_text.contains("winc:diff"));
    assert_eq!(actions[1]["type"], "svg");
    assert_eq!(actions[1]["alt"], "+1 -1");
    assert_eq!(actions[2]["icon"], "winc:restart");
    let restore = json!({"id":actions[2]["id"]});
    let yes = json!({"id":format!("yes:{}",file["id"].as_str().unwrap())});

    // 点文件名和增删行数应打开同一个 Diff。
    let click = json!({"id":actions[0]["id"],"item":file["id"]});
    send(&mut input, "winc/click", click);
    let diff = reply(&mut reader, "winc/showDiff");
    assert_eq!(diff["left"]["title"], "修改前 / 中文.js");
    assert_eq!(diff["right"]["title"], "修改后 / 中文.js");
    assert_eq!(diff["left"]["text"], "A");
    assert_eq!(diff["right"]["text"], "C");
    send(
        &mut input,
        "winc/click",
        json!({"id":actions[1]["hotspots"][0]["id"]}),
    );
    assert_eq!(reply(&mut reader, "winc/showDiff"), diff);

    // 切到整回合操作后，过期的单文件确认不能误恢复整回合。
    send(&mut input, "winc/click", restore.clone());
    send(
        &mut input,
        "winc/click",
        json!({"id":rows[1]["children"][1]["id"]}),
    );
    send(&mut input, "winc/click", yes.clone());
    send(
        &mut input,
        "winc/input",
        json!({"id":"query","value":"nothing-matches"}),
    );
    loop {
        let response = reply(&mut reader, "winc/render");
        if response.to_string().contains("没有匹配的记录") {
            assert!(!response.to_string().contains("恢复本回合"));
            break;
        }
    }
    assert_eq!(fs::read_to_string(&path).unwrap(), "C");
    assert_eq!(fs::read_to_string(&other).unwrap(), "new content");
    send(
        &mut input,
        "winc/input",
        json!({"id":"query","value":"中文.js"}),
    );
    let results = reply(&mut reader, "winc/render");
    assert!(results.to_string().contains("更新中文文件"));

    // 未选中文件时直接点回转箭头，不需要先打开差异。
    send(&mut input, "winc/click", restore.clone());
    let confirmation = reply(&mut reader, "winc/render");
    assert!(confirmation
        .to_string()
        .contains("仅将 中文.js 恢复到本回合修改前"));
    assert!(confirmation
        .to_string()
        .contains(yes["id"].as_str().unwrap()));
    send(&mut input, "winc/click", json!({"id":"cancel"}));
    assert!(!reply(&mut reader, "winc/render")
        .to_string()
        .contains("确认撤销"));
    assert_eq!(fs::read_to_string(&path).unwrap(), "C");
    send(&mut input, "winc/click", restore);
    send(&mut input, "winc/click", yes);
    reply(&mut reader, "winc/notify");
    assert_eq!(fs::read_to_string(&path).unwrap(), "A");
    assert_eq!(fs::read_to_string(&other).unwrap(), "new content");
    send(&mut input, "winc/exit", json!({}));
    assert!(child.wait().unwrap().success());
}

#[test]
fn global_scope_exclusion_and_closed_window() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let mut client = common::Client::start(home);
    let one = home.join("first");
    let two = home.join("second");
    for root in [&one, &two] {
        fs::create_dir(root).unwrap();
        fs::write(root.join("中文.js"), "A").unwrap();
    }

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
        json!({"workspace":{"path":one}}),
    );
    send(
        &mut input,
        "winc/pageOpened",
        json!({"page":"timeline","tab":42}),
    );
    reply(&mut reader, "winc/render");

    let mut click = |id: &str| {
        send(&mut input, "winc/click", json!({"id":id}));
        reply(&mut reader, "winc/render").to_string()
    };
    assert!(click("settings").contains("一键配置所有项目"));
    send(
        &mut input,
        "winc/change",
        json!({"id":"global","property":"value","value":true}),
    );
    assert!(reply(&mut reader, "winc/render")
        .to_string()
        .contains("关闭全局采集"));
    let config = fs::read(home.join(".codex/hooks.json")).unwrap();

    send(
        &mut input,
        "winc/workspaceChanged",
        json!({"workspace":{"path":two}}),
    );
    reply(&mut reader, "winc/render");
    send(&mut input, "winc/click", json!({"id":"settings"}));
    assert!(reply(&mut reader, "winc/render")
        .to_string()
        .contains("Hook 待信任"));
    send(&mut input, "winc/click", json!({"id":"exclude"}));
    assert!(reply(&mut reader, "winc/render")
        .to_string()
        .contains("Hook 已排除"));

    let mut change = |root: &Path, id: &str, content: &str| {
        hook(&mut client, root, "PreToolUse", id);
        fs::write(root.join("中文.js"), content).unwrap();
        hook(&mut client, root, "PostToolUse", id);
    };
    change(&one, "switched", "B");
    change(&two, "blocked", "B");
    send(&mut input, "winc/click", json!({"id":"include"}));
    assert!(reply(&mut reader, "winc/render")
        .to_string()
        .contains("0 条记录"));
    assert_eq!(config, fs::read(home.join(".codex/hooks.json")).unwrap());
    change(&two, "enabled", "C");
    send(&mut input, "winc/click", json!({"id":"reload"}));
    assert!(reply(&mut reader, "winc/render")
        .to_string()
        .contains("1 条记录"));
    send(&mut input, "winc/exit", json!({}));
    assert!(child.wait().unwrap().success());

    // 退出后仍可模拟 Codex 回调，但时间线数据库不得发生变化。
    let data = home.join("AppData/Local/edit-timeline-winc");
    let counts = || {
        let mut totals = Vec::new();
        for entry in fs::read_dir(&data).unwrap() {
            let path = entry.unwrap().path().join("history.sqlite");
            if path.is_file() {
                let db = rusqlite::Connection::open(path).unwrap();
                totals.push(
                    db.query_row("SELECT count(*) FROM done", [], |r| r.get::<_, i64>(0))
                        .unwrap(),
                );
            }
        }
        totals.sort();
        totals
    };
    assert_eq!(counts(), vec![0, 1]);
    change(&two, "closed", "D");
    assert_eq!(counts(), vec![0, 1]);
}

#[test]
fn remove_hooks_for_all_projects_and_reinstall_locally() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let mut client = common::Client::start(home);
    let root = home.join("project");
    let data = home.join("AppData/Local/edit-timeline-winc");
    let config = home.join(".codex/hooks.json");
    fs::create_dir(&root).unwrap();
    fs::create_dir(home.join(".codex")).unwrap();
    let other = json!({"type":"command","command":"other-plugin","timeout":9});
    let original = json!({"hooks":{"PreToolUse":[{"hooks":[other]}]},"extra":42});
    fs::write(&config, original.to_string()).unwrap();

    let open_settings = || {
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
        send(&mut input, "winc/click", json!({"id":"settings"}));
        (child, input, reader)
    };
    let (mut child, mut input, mut reader) = open_settings();
    assert!(reply(&mut reader, "winc/render")
        .to_string()
        .contains("启用 MCP"));
    for id in ["install", "global"] {
        send(&mut input, "winc/click", json!({"id":id}));
        reply(&mut reader, "winc/render");
    }
    let file = root.join("中文.js");
    fs::write(&file, "A").unwrap();
    hook(&mut client, &root, "PreToolUse", "record");
    fs::write(&file, "B").unwrap();
    hook(&mut client, &root, "PostToolUse", "record");
    // 重新打开插件读取已保存的历史，避免保存时的异步刷新与后续确认事件交错。
    send(&mut input, "winc/exit", json!({}));
    assert!(child.wait().unwrap().success());

    // 加入已关闭项目和排除标记，并模拟另一个插件与时间线共用一组 Hook。
    let closed = data.join("a".repeat(64));
    fs::create_dir(&closed).unwrap();
    fs::write(closed.join("enabled"), "1").unwrap();
    fs::create_dir_all(data.join("excluded")).unwrap();
    let excluded = data.join("excluded").join("b".repeat(64));
    fs::write(&excluded, "1").unwrap();
    let mut mixed: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    mixed["hooks"]["PostToolUse"][0]["hooks"]
        .as_array_mut()
        .unwrap()
        .push(other.clone());
    assert_eq!(
        mixed["hooks"]["PostToolUse"][0]["hooks"][0]["type"],
        "mcp_tool"
    );
    let toml = home.join(".codex/config.toml");
    assert!(fs::read_to_string(&toml)
        .unwrap()
        .contains("edit_timeline_codex"));
    let installed = mixed.to_string();
    fs::write(&config, &installed).unwrap();

    let (mut child, mut input, mut reader) = open_settings();
    assert!(reply(&mut reader, "winc/render")
        .to_string()
        .contains("1 条记录"));
    let mut click = |id: &str| {
        send(&mut input, "winc/click", json!({"id":id}));
        reply(&mut reader, "winc/render").to_string()
    };
    assert!(click("remove-hooks").contains("确认移除"));
    click("cancel-remove");
    click("confirm-remove");
    assert_eq!(fs::read_to_string(&config).unwrap(), installed);
    assert!(click("remove-hooks").contains("确认移除"));
    send(&mut input, "winc/click", json!({"id":"confirm-remove"}));
    assert!(reply(&mut reader, "winc/notify")
        .to_string()
        .contains("已移除"));
    let panel = reply(&mut reader, "winc/render").to_string();
    assert!(panel.contains("Hook 未开启") && panel.contains("1 条记录"));
    let remaining: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    assert!(!fs::read_to_string(&toml)
        .unwrap()
        .contains("edit_timeline_codex"));
    assert!(!remaining.to_string().contains("edit_timeline_codex"));
    assert_eq!(remaining["extra"], 42);
    assert_eq!(
        remaining["hooks"]["PreToolUse"],
        original["hooks"]["PreToolUse"]
    );
    assert_eq!(
        remaining["hooks"]["PostToolUse"][0]["hooks"],
        json!([other])
    );
    assert!(!remaining.to_string().contains("edit-timeline-winc"));
    assert!(fs::read_dir(config.parent().unwrap())
        .unwrap()
        .flatten()
        .any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("hooks.json.bak-")
                && fs::read_to_string(entry.path()).unwrap() == installed
        }));
    assert!(excluded.is_file());
    assert!(fs::read_dir(&data)
        .unwrap()
        .flatten()
        .all(|entry| !entry.path().join("enabled").exists()));

    // 已运行的 Codex 可能仍发送旧命令。确认移除后它们不能写入新快照。
    hook(&mut client, &root, "PreToolUse", "stale");
    fs::write(&file, "C").unwrap();
    hook(&mut client, &root, "PostToolUse", "stale");
    let db = fs::read_dir(&data)
        .unwrap()
        .flatten()
        .map(|entry| entry.path().join("history.sqlite"))
        .find(|path| path.is_file())
        .unwrap();
    let db = rusqlite::Connection::open(db).unwrap();
    let done: i64 = db
        .query_row("SELECT count(*) FROM done", [], |row| row.get(0))
        .unwrap();
    assert_eq!(done, 1);
    send(&mut input, "winc/click", json!({"id":"install"}));
    assert!(reply(&mut reader, "winc/render")
        .to_string()
        .contains("Hook 待信任"));
    assert!(!closed.join("enabled").exists());
    assert!(!data.join("global/enabled").exists());
    send(&mut input, "winc/exit", json!({}));
    assert!(child.wait().unwrap().success());
}

#[test]
fn retention_settings_and_confirmed_clear() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let root = home.join("demo");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("source.txt"), "keep").unwrap();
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
    let base = home.join("AppData/Local/edit-timeline-winc");
    let file = base.join("retention.json");
    let db = fs::read_dir(&base)
        .unwrap()
        .flatten()
        .map(|entry| entry.path().join("history.sqlite"))
        .find(|path| path.is_file())
        .unwrap();
    let db = rusqlite::Connection::open(db).unwrap();
    db.execute(
        "INSERT INTO turns(id,time,prompt) VALUES('old',1,'private')",
        [],
    )
    .unwrap();
    let count = || {
        db.query_row("SELECT count(*) FROM turns", [], |row| row.get::<_, i64>(0))
            .unwrap()
    };

    send(&mut input, "winc/click", json!({"id":"settings"}));
    let form = reply(&mut reader, "winc/render").to_string();
    assert!(form.contains("清空当前项目") && form.contains("清空所有项目"));
    assert!(form.contains("快照保留") && !form.contains("搜索提示词"));
    for (id, value) in [("days", "0"), ("turns", "6")] {
        send(&mut input, "winc/input", json!({"id":id,"value":value}));
        reply(&mut reader, "winc/render");
    }
    send(&mut input, "winc/click", json!({"id":"save-limits"}));
    assert!(reply(&mut reader, "winc/notify")
        .to_string()
        .contains("大于 0"));
    assert!(!file.exists());
    send(&mut input, "winc/input", json!({"id":"days","value":"7"}));
    reply(&mut reader, "winc/render");
    send(&mut input, "winc/click", json!({"id":"save-limits"}));
    assert!(reply(&mut reader, "winc/render")
        .to_string()
        .contains("已保存"));
    let saved: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(saved, json!({"days":7,"turns":6}));

    // 未确认、按错范围或取消后重复点击都不能删数据。
    for id in [
        "confirm-all",
        "clear-current",
        "confirm-all",
        "clear-all",
        "cancel-clear",
        "confirm-all",
    ] {
        send(&mut input, "winc/click", json!({"id":id}));
        let response = reply(&mut reader, "winc/render").to_string();
        if id.starts_with("clear-") {
            assert!(response.contains("无法撤销"));
        }
        assert_eq!(count(), 1);
    }
    for id in ["clear-current", "confirm-current"] {
        send(&mut input, "winc/click", json!({"id":id}));
        reply(&mut reader, "winc/render");
    }
    assert!(reply(&mut reader, "winc/notify")
        .to_string()
        .contains("已清空 1 个项目"));
    reply(&mut reader, "winc/render");
    assert_eq!(count(), 0);
    assert_eq!(fs::read_to_string(root.join("source.txt")).unwrap(), "keep");
    assert!(file.is_file());
    send(&mut input, "winc/exit", json!({}));
    assert!(child.wait().unwrap().success());
}

#[test]
fn shared_mcp_persists_only_changes_across_ui_windows() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    let mut client = common::Client::start(home);
    let root = home.join("demo");
    fs::create_dir(&root).unwrap();
    let open = || {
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
        (child, input, reader)
    };
    let (mut first, mut input, mut reader) = open();
    send(&mut input, "winc/click", json!({"id":"install"}));
    reply(&mut reader, "winc/render");
    let (mut second, mut second_input, _reader) = open();
    let dir = home.join("AppData/Local/edit-timeline-winc").join(
        blake3::hash(
            root.canonicalize()
                .unwrap()
                .to_string_lossy()
                .to_lowercase()
                .as_bytes(),
        )
        .to_hex()
        .as_str(),
    );
    let db = rusqlite::Connection::open(dir.join("history.sqlite")).unwrap();
    let count = || {
        db.query_row(
        "SELECT (SELECT count(*) FROM blobs),(SELECT count(*) FROM pending),(SELECT count(*) FROM turns WHERE files!='{}')",
        [],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,i64>(2)?))).unwrap()
    };
    let size = || {
        ["history.sqlite", "history.sqlite-wal"]
            .iter()
            .filter_map(|file| dir.join(file).metadata().ok())
            .map(|m| m.len())
            .sum::<u64>()
    };

    for i in 0..897 {
        fs::write(
            root.join(format!("{i}.txt")),
            format!("file {i} {}", "test data".repeat(80)),
        )
        .unwrap();
    }
    fs::write(root.join("中文.js"), "old").unwrap();
    fs::write(root.join("other.js"), "other").unwrap();
    let baseline = size();
    send_hook(&mut client, &root, "PreToolUse", "read", "Bash");
    assert_eq!(count(), (0, 0, 0));
    // 即使终端命令改了目标文件，也必须忽略整个工具调用。
    fs::write(root.join("中文.js"), "shell edit").unwrap();
    send_hook(&mut client, &root, "PostToolUse", "read", "Bash");
    assert_eq!(count(), (0, 0, 0));
    assert_eq!(size(), baseline);
    println!(
        "unrelated shell change: {} bytes database growth",
        size() - baseline
    );
    hook(&mut client, &root, "PreToolUse", "write");
    fs::write(root.join("中文.js"), "only one change").unwrap();
    fs::write(root.join("5.txt"), "not part of the patch").unwrap();
    hook(&mut client, &root, "PostToolUse", "write");
    assert_eq!(count(), (2, 0, 1));
    println!(
        "897 unrelated files, one edit: {} bytes growth, 2 snapshots",
        size() - baseline
    );

    // 第一个界面关闭不影响同一 MCP 进程中的缓存；没有实际变化时不入库。
    hook(&mut client, &root, "PreToolUse", "interrupted");
    send(&mut input, "winc/exit", json!({}));
    assert!(first.wait().unwrap().success());
    hook(&mut client, &root, "PostToolUse", "interrupted");
    assert_eq!(count(), (2, 0, 1));
    hook(&mut client, &root, "PreToolUse", "next");
    fs::write(root.join("other.js"), "second edit").unwrap();
    hook(&mut client, &root, "PostToolUse", "next");
    assert_eq!(count(), (4, 0, 1));
    send(&mut second_input, "winc/exit", json!({}));
    assert!(second.wait().unwrap().success());
    assert!(!dir.join("endpoint.json").exists());
    hook(&mut client, &root, "PreToolUse", "closed");
    assert_eq!(count(), (4, 0, 1));
}
