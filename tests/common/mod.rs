use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

// 模拟 Codex 的 stdio 连接。在同一个 MCP 进程中逐条请求，等待应答后再改文件。
pub struct Client {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Client {
    #[allow(dead_code)]
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn start(home: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_edit-timeline-winc"))
            .arg("mcp")
            .env("EDIT_TIMELINE_CHANNEL", "isolated-test")
            .env_remove("WINC_TERMINAL")
            .env("USERPROFILE", home)
            .env("CODEX_HOME", home.join(".codex"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let mut client = Self {
            child,
            input,
            output,
        };
        let init = client.request("initialize", json!({"protocolVersion":"2025-06-18"}));
        assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
        client
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let msg = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
        writeln!(self.input, "{msg}").unwrap();
        self.input.flush().unwrap();
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], 1);
        reply
    }

    pub fn send(&mut self, mut event: Value) {
        event["channel"] = json!("isolated-test");
        let tool =
            event["tool_name"] == "apply_patch" || event["hook_event_name"] == "UserPromptSubmit";
        let reply = self.request(
            "tools/call",
            json!({"name":"record_patch_event","arguments":event}),
        );
        if tool {
            assert_eq!(reply["result"]["content"][0]["text"], "{}", "{reply}");
        } else {
            assert_eq!(reply["error"]["code"], -32602);
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
