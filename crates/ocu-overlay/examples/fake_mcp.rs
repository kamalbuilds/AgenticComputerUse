//! The MCP server the tests put behind ocu-guard. It records every line it
//! receives to RECORD.
//!
//! fake_mcp RECORD [--session ID] [--fail TOOL] [--quit-on TOOL]
//!     [--shift N] [--renumber] [--delay MS] [--frames] [--orphan]
//!     [--attached-if FILE] [--rows N] [--tree FILE [--then FILE] [--reads N]
//!     [--clicks N]] [--ready MS] [--slow TOOL MS] [--posts FILE]
//!     [--gone TOOL] [--calc RESET]
//!
//! `--tree` serves that file as the window; `--then` replaces it once more
//! than `--reads` trees were read or `--clicks` clicks made. `--ready` makes
//! trees fail until that long after start_session. `--gone` makes that tool
//! report that the app behind the server died under the call. `--posts` appends the unix
//! time in ms when an action takes effect, after any delay. `--calc` makes
//! clicks on the buttons of a `--tree` Calculator change its readout, and
//! starts it over at the first tree read after the file RESET appears.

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

const ACTS: &[&str] = &[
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
    let ready = std::time::Duration::from_millis(number("--ready"));
    let slow = args.iter().position(|a| a == "--slow").map(|i| {
        let ms = args[i + 2].parse().expect("a number");
        (args[i + 1].as_str(), std::time::Duration::from_millis(ms))
    });
    let mut started = None;
    let mut calc = Calc::default();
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
                    if let Some((_, time)) = slow.filter(|s| s.0 == tool) {
                        std::thread::sleep(time);
                    }
                    let mut result = call(tool, arguments, session, option("--fail"));
                    if option("--gone") == Some(tool) {
                        result = json!({ "content": [{ "type": "text", "text": "Error: the OpenComputerUse app quit or restarted; its sessions ended with it" }], "isError": true });
                    }
                    if tool.ends_with("start_session") {
                        started = Some(std::time::Instant::now());
                    }
                    if ACTS.contains(&tool) && result["isError"] == false {
                        if let Some(posts) = option("--posts") {
                            post(posts);
                        }
                    }
                    if result["isError"] == false && tool == "click" {
                        clicks += 1;
                        if let Some(file) = option("--tree").filter(|_| option("--calc").is_some())
                        {
                            let tree = std::fs::read_to_string(file).expect("the tree file");
                            let id = arguments["element"].as_str().unwrap_or_default();
                            let row = format!("[{id}] Button desc=\"");
                            if let Some((_, rest)) = tree.split_once(&row) {
                                calc.press(rest.split('"').next().unwrap_or_default());
                            }
                        }
                    }
                    if result["isError"] == false && tool == "get_ui_tree" {
                        reads += 1;
                        let ids = shift + if renumber { clicks * 10 } else { 0 };
                        let cut = ["max_nodes", "max_depth"]
                            .iter()
                            .find_map(|key| arguments[key].as_u64());
                        let most = cut.unwrap_or(1500);
                        let then = option("--then").filter(|_| {
                            option("--reads").is_some_and(|_| reads > number("--reads"))
                                || option("--clicks").is_some_and(|_| clicks >= number("--clicks"))
                        });
                        let mut text = match then.or(option("--tree")) {
                            Some(file) => std::fs::read_to_string(file).expect("the tree file"),
                            None => tree(ids, clicks, reads, frames, most),
                        };
                        if let Some(reset) = option("--calc") {
                            if std::fs::remove_file(reset).is_ok() {
                                calc = Calc::default();
                            }
                            text =
                                text.replace("\u{200E}0.5", &format!("\u{200E}{}", calc.shown()));
                        }
                        let rows = (0..number("--rows"))
                            .map(|n| format!("  [e{}] Row \"row {n}\"\n", n + 1000));
                        result["content"][0]["text"] = json!(text + &rows.collect::<String>());
                    }
                    if tool == "get_ui_tree" && started.is_some_and(|at| at.elapsed() < ready) {
                        result = json!({ "content": [{ "type": "text", "text": "Error: no window yet" }], "isError": true });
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

/// The readout of the `--tree` Calculator: left to right, like the app's
/// basic mode. A digit after a result starts a new number.
#[derive(Default)]
struct Calc {
    entry: Option<String>,
    /// Digits are still being added to `entry`.
    typing: bool,
    pending: Option<(f64, char)>,
}

impl Calc {
    /// The fixture's own readout until something is pressed.
    fn shown(&self) -> &str {
        self.entry.as_deref().unwrap_or("0.5")
    }

    fn press(&mut self, key: &str) {
        match key {
            "All Clear" => {
                *self = Calc {
                    entry: Some("0".into()),
                    ..Calc::default()
                };
            }
            "Add" | "Subtract" | "Multiply" | "Divide" => {
                self.apply();
                let value = self.shown().parse().unwrap_or(0.0);
                self.pending = Some((value, key.chars().next().unwrap_or('A')));
                self.typing = false;
            }
            "Equals" => {
                self.apply();
                self.typing = false;
            }
            "Point" | "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" => {
                let key = if key == "Point" { "." } else { key };
                let mut entry = match &self.entry {
                    Some(entry) if self.typing && entry != "0" => entry.clone(),
                    _ => String::new(),
                };
                entry.push_str(key);
                self.entry = Some(entry);
                self.typing = true;
            }
            _ => {}
        }
    }

    fn apply(&mut self) {
        let Some((left, op)) = self.pending.take() else {
            return;
        };
        let right: f64 = self.shown().parse().unwrap_or(0.0);
        let result = match op {
            'A' => left + right,
            'S' => left - right,
            'M' => left * right,
            _ => left / right,
        };
        self.entry = Some(result.to_string());
    }
}

fn post(file: &str) {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("a clock after 1970")
        .as_millis();
    let mut file = std::fs::File::options()
        .create(true)
        .append(true)
        .open(file)
        .expect("open the posts file");
    writeln!(file, "{ms}").expect("write the posts file");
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
    let text = if tool.ends_with("start_session") {
        json!({ "session_id": session }).to_string()
    } else if ACTS.contains(&tool) {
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
