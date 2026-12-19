//! The MCP server the tests put behind ocu-guard. It records every line it
//! receives to RECORD.
//!
//! fake_mcp RECORD [--session ID] [--fail TOOL] [--quit-on TOOL]
//!     [--shift N] [--renumber] [--delay MS] [--frames] [--orphan]
//!     [--attached-if FILE] [--rows N]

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
    "batch",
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
    let number = |flag: &str| option(flag).map_or(0, |n| n.parse().expect("a number"));
    let session = option("--session").unwrap_or("s1");
    let shift = number("--shift");
    let renumber = args.iter().any(|a| a == "--renumber");
    let frames = args.iter().any(|a| a == "--frames");
    let delay = std::time::Duration::from_millis(number("--delay"));
    let (mut clicks, mut reads) = (0u64, 0u64);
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
                // A child that outlives the server and holds its pipes open.
                if args.iter().any(|a| a == "--orphan") {
                    #[allow(clippy::zombie_processes)]
                    std::process::Command::new("sleep")
                        .arg("8")
                        .stderr(std::process::Stdio::null())
                        .spawn()
                        .expect("start sleep");
                }
                std::process::exit(7);
            }
            let arguments = &msg["params"]["arguments"];
            let result = match msg["method"].as_str() {
                Some("initialize") => json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "fake" },
                    "instructions": "fake server",
                }),
                Some("tools/list") => json!({
                    "tools": TOOLS.iter().map(|n| json!({ "name": n })).collect::<Vec<_>>()
                }),
                Some("tools/call") => {
                    std::thread::sleep(delay);
                    let mut result = call(tool, arguments, session, option("--fail"));
                    if result["isError"] == false && tool == "click" {
                        clicks += 1;
                    }
                    if result["isError"] == false && tool == "get_ui_tree" {
                        reads += 1;
                        let ids = shift + if renumber { clicks * 10 } else { 0 };
                        let cut = ["max_nodes", "max_depth"]
                            .iter()
                            .find_map(|key| arguments[key].as_u64());
                        let most = cut.unwrap_or(1500);
                        let text = tree(ids, clicks, reads, frames, most);
                        let rows = (0..number("--rows"))
                            .map(|n| format!("  [e{}] Row \"row {n}\"\n", n + 1000));
                        result["content"][0]["text"] = json!(text + &rows.collect::<String>());
                    }
                    // The real server says when a session joined a running app.
                    let attached =
                        option("--attached-if").is_some_and(|f| std::path::Path::new(f).exists());
                    if attached && tool == "start_session" {
                        let text = json!({ "session_id": session, "session": { "details": { "attached": "already running" } } });
                        result["content"][0]["text"] = json!(text.to_string());
                    }
                    result
                }
                _ => json!({}),
            };
            println!(
                "{}",
                json!({ "jsonrpc": "2.0", "id": id, "result": result })
            );
        }
    }
}

/// A calculator window: `ids` is added to every element number, the display
/// shows `clicks`, and "Late" appears on the third read. Elements from number
/// `most` on are left out, standing in for max_nodes and max_depth.
fn tree(ids: u64, clicks: u64, reads: u64, frames: bool, most: u64) -> String {
    let element = |n: u64, text: &str| {
        let frame = if frames {
            format!(" @(10,{n}0 5x5) actions=press")
        } else {
            String::new()
        };
        if n < most {
            format!("  [e{}] {text}{frame}\n", n + ids)
        } else {
            String::new()
        }
    };
    let mut out = format!("[e{ids}] Window \"Calc\"\n");
    out += &element(1, "ScrollArea desc=\"Edit field\"");
    out += "target:0x0\nselector:(null)\n";
    out += &element(2, &format!("StaticText \"\u{200E}{clicks}\u{200E}\""));
    out += &element(3, "Button desc=\"7\"");
    out += &element(4, "Button desc=\"Equals\"");
    out += &element(5, "Button \"Clear\"");
    out += &element(6, "Button \"Clear\"");
    out += &element(8, "Button desc=\"77\"");
    if reads >= 3 {
        out += &element(7, "Button \"Late\"");
    }
    out + "[root] AXWindow\n"
}

fn call(tool: &str, arguments: &Value, session: &str, fail: Option<&str>) -> Value {
    let stale = arguments["session_id"]
        .as_str()
        .is_some_and(|id| id != session);
    if stale || fail == Some(tool) {
        return json!({ "content": [{ "type": "text", "text": "Error: failed" }], "isError": true });
    }
    // The real server acknowledges an action with "Done: <tool>."
    let acts = [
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
    ];
    let text = if tool.ends_with("start_session") {
        json!({ "session_id": session }).to_string()
    } else if acts.contains(&tool) {
        format!("Done: {tool}.")
    } else {
        format!("{tool} {arguments}")
    };
    let mut content = vec![json!({ "type": "text", "text": text })];
    if tool == "screenshot" {
        content.push(json!({ "type": "image", "data": IMAGE, "mimeType": "image/png" }));
    }
    json!({ "content": content, "isError": false })
}
