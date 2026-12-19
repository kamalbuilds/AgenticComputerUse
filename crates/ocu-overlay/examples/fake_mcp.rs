//! The MCP server the tests put behind ocu-guard. It records every line it
//! receives to RECORD.
//!
//! fake_mcp RECORD [--session ID] [--fail TOOL] [--quit-on TOOL]

use std::io::{BufRead, Write};

use serde_json::{json, Value};

const TOOLS: &[&str] = &[
    "start_session",
    "end_session",
    "list_sessions",
    "list_windows",
    "screenshot",
    "get_ui_tree",
    "click",
    "move_mouse",
    "drag",
    "scroll",
    "type_text",
    "press_key",
    "set_value",
    "element_action",
    "choose_file",
    "wait",
    "permissions",
    "phone_list",
    "phone_apps",
    "phone_start_session",
    "ios_simulator_list",
    "ios_simulator_apps",
    "ios_simulator_start_session",
    "android_emulator_list",
    "android_emulator_apps",
    "android_emulator_start_session",
    "unlock_screen",
    "run_recipe",
    "extract",
    "http_server",
    "generate_skill",
    "brand_new_tool",
];

/// base64 of the bytes "fake png bytes".
const IMAGE: &str = "ZmFrZSBwbmcgYnl0ZXM=";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let option = |flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .map(String::as_str)
    };
    let session = option("--session").unwrap_or("s1");
    let mut record = std::fs::File::options()
        .create(true)
        .append(true)
        .open(&args[0])
        .expect("open the record file");

    for line in std::io::stdin().lock().lines() {
        let line = line.expect("read stdin");
        writeln!(record, "{line}").expect("write the record file");
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            println!(r#"{{"jsonrpc":"2.0","id":null,"error":{{"code":-32700}}}}"#);
            continue;
        };
        let messages = match msg {
            Value::Array(items) => items,
            single => vec![single],
        };
        for msg in messages {
            let Some(id) = msg.get("id") else { continue };
            let tool = msg["params"]["name"].as_str().unwrap_or_default();
            if option("--quit-on") == Some(tool) {
                std::process::exit(7);
            }
            let arguments = &msg["params"]["arguments"];
            let result = match msg["method"].as_str() {
                Some("tools/list") => json!({
                    "tools": TOOLS.iter().map(|n| json!({ "name": n })).collect::<Vec<_>>()
                }),
                Some("tools/call") => call(tool, arguments, session, option("--fail")),
                _ => json!({}),
            };
            println!(
                "{}",
                json!({ "jsonrpc": "2.0", "id": id, "result": result })
            );
        }
    }
}

fn call(tool: &str, arguments: &Value, session: &str, fail: Option<&str>) -> Value {
    let stale = arguments["session_id"]
        .as_str()
        .is_some_and(|id| id != session);
    if stale || fail == Some(tool) {
        return json!({ "content": [{ "type": "text", "text": "Error: failed" }], "isError": true });
    }
    let text = if tool.ends_with("start_session") {
        json!({ "session_id": session }).to_string()
    } else {
        format!("{tool} {arguments}")
    };
    let mut content = vec![json!({ "type": "text", "text": text })];
    if tool == "screenshot" {
        content.push(json!({ "type": "image", "data": IMAGE, "mimeType": "image/png" }));
    }
    json!({ "content": content, "isError": false })
}
