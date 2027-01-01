//! Codex 通过 stdio 复用当前进程。每行一个 JSON-RPC 消息，stdout 只输出协议响应。
use anyhow::{ensure, Result};
use serde_json::{json, Value};
use std::io::{BufRead, Read, Write};

pub const SERVER: &str = "edit_timeline_codex";
pub const TOOL: &str = "record_patch_event";
pub const CHANNEL: &str = "EDIT_TIMELINE_CHANNEL";

fn tool() -> Value {
    json!({
        "name": TOOL,
        "description": "Internal Codex lifecycle hook. Do not invoke as an agent tool.",
        "inputSchema": {
            "type":"object",
            "required":["channel","hook_event_name","cwd","session_id","turn_id"],
            "properties":{
                "channel":{"type":"string"},
                "hook_event_name":{"type":"string","enum":["UserPromptSubmit","PreToolUse","PostToolUse"]},
                "cwd":{"type":"string"},
                "session_id":{"type":"string"},
                "turn_id":{"type":"string"},
                "prompt":{"type":"string"},
                "tool_name":{"type":"string"},
                "tool_use_id":{"type":"string"},
                "tool_input":{"type":"object"}
            }
        }
    })
}

fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

fn reply(mut request: Value, channel: &str, router: &mut crate::pipe::Router) -> Option<Value> {
    let id = request.get("id")?.clone();
    let result = match request["method"].as_str()? {
        "initialize" => {
            let version = match request["params"]["protocolVersion"].as_str() {
                Some(v @ ("2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25")) => v,
                _ => "2025-11-25",
            };
            json!({
                "protocolVersion":version,
                "capabilities":{"tools":{}},
                "serverInfo":{"name":SERVER,"version":env!("CARGO_PKG_VERSION")}
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({"tools":[tool()]}),
        "resources/list" => json!({"resources":[]}),
        "resources/templates/list" => json!({"resourceTemplates":[]}),
        "prompts/list" => json!({"prompts":[]}),
        "tools/call" => {
            let params = &mut request["params"];
            // 服务仅接受安装时配对的事件。工具列表不公开配对值，也不提供读取或恢复接口。
            if params["name"] != TOOL || params["arguments"]["channel"] != channel {
                return Some(error(&id, -32602, "无效的时间线调用"));
            }
            let mut event = params["arguments"].take();
            event.as_object_mut()?.remove("channel");
            if !crate::capture::accepts(&event) {
                return Some(error(&id, -32602, "不支持的事件"));
            }
            // 同步返回，确保 PreToolUse 已采集旧内容。错误不回显原始输入或本地路径。
            if let Err(err) = router.dispatch(event) {
                // 仅记录错误类别，便于区分 Windows 资源占用与接管超时。
                if let Some(io) = err.downcast_ref::<std::io::Error>() {
                    eprintln!(
                        "edit-timeline-codex · {:?} · OS {:?}",
                        io.kind(),
                        io.raw_os_error()
                    );
                } else if err.is::<std::sync::mpsc::RecvTimeoutError>()
                    || err.is::<tokio::time::error::Elapsed>()
                {
                    eprintln!("edit-timeline-codex · 等待接收器失败");
                }
                json!({"isError":true,"content":[{"type":"text","text":"时间线采集失败，请检查 Winc 和 Hook 设置"}]})
            } else {
                json!({"content":[{"type":"text","text":"{}"}]})
            }
        }
        _ => return Some(error(&id, -32601, "Method not found")),
    };
    Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
}

pub fn serve(mut input: impl BufRead, mut output: impl Write) -> Result<()> {
    let channel = std::env::var(CHANNEL)?;
    ensure!(!channel.is_empty(), "缺少 MCP 配对配置");
    let mut router = crate::pipe::Router::new(&channel)?;
    let mut line = Vec::new();
    loop {
        line.clear();
        // 协议外层还有方法名和参数，给实际 Hook 的输入上限留出空间。
        let limit = crate::pipe::MAX_INPUT + 8192;
        if input
            .by_ref()
            .take(limit as u64 + 1)
            .read_until(b'\n', &mut line)?
            == 0
        {
            return Ok(());
        }
        ensure!(line.len() <= limit, "MCP 消息过大");
        let response = match serde_json::from_slice(&line) {
            Ok(request) => reply(request, &channel, &mut router),
            Err(_) => Some(error(&Value::Null, -32700, "Parse error")),
        };
        if let Some(response) = response {
            serde_json::to_writer(&mut output, &response)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
    }
}

#[test]
fn rejects_unknown_calls_and_does_not_advertise_channel_value() {
    let mut router = crate::pipe::Router::new("lab-only").unwrap();
    let list = reply(
        json!({"method":"tools/list","id":1}),
        "lab-only",
        &mut router,
    )
    .unwrap();
    assert_eq!(list["result"]["tools"][0]["name"], TOOL);
    assert!(!list.to_string().contains("lab-only"));
    assert!(reply(
        json!({"method":"notifications/initialized"}),
        "lab-only",
        &mut router
    )
    .is_none());
    for (name, key) in [(TOOL, "other"), ("restore", "lab-only")] {
        let call = json!({"method":"tools/call","id":3,"params":{
            "name":name,"arguments":{"channel":key,"hook_event_name":"UserPromptSubmit"}
        }});
        assert_eq!(
            reply(call, "lab-only", &mut router).unwrap()["error"]["code"],
            -32602
        );
    }
}
