//! The MCP server the tests put behind ocu-guard. It records every line it
//! receives to RECORD.
//!
//! fake_mcp RECORD [--session ID] [--fail TOOL] [--quit-on TOOL]
//!     [--shift N] [--renumber] [--delay MS] [--frames] [--orphan]
//!     [--attached-if FILE] [--rows N] [--tree FILE [--then FILE] [--reads N]
//!     [--clicks N]] [--ready MS] [--slow TOOL MS] [--posts FILE]
//!     [--gone TOOL] [--calc RESET] [--app KIND --start TEXT --state FILE]
//!
//! `--tree` serves that file as the window; `--then` replaces it once more
//! than `--reads` trees were read or `--clicks` clicks made. `--ready` makes
//! trees fail until that long after start_session. `--gone` makes that tool
//! report that the app behind the server died under the call. `--posts` appends the unix
//! time in ms when an action takes effect, after any delay. `--calc` makes
//! clicks on the buttons of a `--tree` Calculator change its readout, and
//! starts it over at the first tree read after the file RESET appears. `--app`
//! serves a window that reacts to input (see `App`) and writes it to `--state`.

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
    let mut app = option("--app").map(|kind| App::new(kind, option("--start").unwrap_or_default()));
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
                    if let Some(app) = app.as_mut().filter(|_| result["isError"] == false) {
                        if tool == "get_ui_tree" {
                            result["content"][0]["text"] = json!(app.tree());
                        } else if ACTS.contains(&tool) {
                            app.act(tool, arguments);
                        }
                        if let Some(file) = option("--state") {
                            std::fs::write(file, app.state().to_string()).expect("write the state");
                        }
                    } else if result["isError"] == false && tool == "get_ui_tree" {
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

/// `--app`: a window that reacts the way the macOS app it stands for does,
/// with what it holds written to `--state` for the test to judge.
struct App {
    kind: String,
    title: String,
    text: String,
    /// The caret, in characters. A document opens with it at the top.
    caret: usize,
    selected: bool,
    /// The sheet over the document, and the name typed in it.
    sheet: Sheet,
    name: String,
    files: serde_json::Map<String, Value>,
    /// What the web page says it did.
    out: String,
    /// How far the PDF is scrolled, in points.
    offset: i64,
}

#[derive(PartialEq)]
enum Sheet {
    None,
    SaveAs,
    Replace,
}

const PAGE: i64 = 1690;

impl App {
    /// `textedit TEXT`, `textedit-replace TEXT`, `stock COUNT` or `preview`.
    fn new(kind: &str, start: &str) -> Self {
        let mut files = serde_json::Map::new();
        if kind.starts_with("textedit") {
            files.insert("note.txt".into(), start.into());
        }
        if kind == "textedit-replace" {
            files.insert("report.txt".into(), "old content".into());
        }
        Self {
            kind: kind.into(),
            title: "note.txt".into(),
            text: start.into(),
            caret: 0,
            selected: false,
            sheet: Sheet::None,
            name: String::new(),
            files,
            out: "waiting".into(),
            offset: 0,
        }
    }

    fn page(&self) -> i64 {
        (self.offset + 360) / PAGE + 1
    }

    fn state(&self) -> Value {
        json!({ "title": self.title, "text": self.text, "files": self.files,
                "out": self.out, "page": self.page() })
    }

    fn tree(&self) -> String {
        let escaped = |s: &str| s.replace('"', "\\\"").replace('\n', "\\n");
        match self.kind.as_str() {
            "stock" => format!(
                "[e0] Window \"bench\" @(0,33 1388x817) actions=raise\n\
                 \x20 [e1] TabGroup @(0,33 1388x817)\n\
                 \x20   [e2] ScrollArea @(0,85 1388x765)\n\
                 \x20     [e3] WebArea desc=\"bench\" @(0,85 1388x765)\n\
                 \x20       [e4] StaticText \"Stock: {}\" @(8,93 60x18)\n\
                 \x20       [e5] Button \"Reorder\" @(8,127 70x20) actions=press\n\
                 \x20       [e6] Button \"Skip\" @(82,127 44x20) actions=press\n\
                 \x20       [e7] StaticText \"{}\" @(8,160 80x18)\n\
                 \x20 [e8] Toolbar @(0,33 1388x52)\n\
                 \x20   [e9] Button desc=\"Back\" @(80,45 28x28) actions=press disabled\n\
                 \x20   [e10] TextField value=\"bench\" desc=\"smart search field\" @(400,45 590x28) actions=confirm\n\
                 \x20   [e11] Button desc=\"Share\" @(1300,45 28x28) actions=press\n",
                self.text, self.out
            ),
            "preview" => {
                let mut out = format!(
                    "[e0] Window \"book.pdf\" @(4,37 1302x773) actions=raise\n\
                     \x20 [e1] Toolbar @(4,37 1302x52)\n\
                     \x20   [e2] StaticText \"book.pdf\" @(90,45 70x18)\n\
                     \x20   [e47] StaticText \"Page {} of 3\" @(90,65 80x14)\n\
                     \x20   [e3] Button desc=\"Zoom Out\" @(900,49 28x28) actions=press\n\
                     \x20   [e4] Button desc=\"Zoom In\" @(932,49 28x28) actions=press\n\
                     \x20   [e5] Button desc=\"Share\" @(980,49 28x28) actions=press\n\
                     \x20   [e6] Button desc=\"Markup\" @(1020,49 28x28) actions=press\n\
                     \x20   [e7] TextField desc=\"Search\" @(1120,49 170x28) actions=confirm\n\
                     \x20 [e10] ScrollArea @(4,89 1302x721) actions=scrollupbypage,scrolldownbypage\n",
                    self.page()
                );
                // The text of pages off screen is in the tree all the same.
                for (i, word) in ["alpha", "bravo", "charlie"].iter().enumerate() {
                    let y = 150 + i as i64 * PAGE - self.offset;
                    out.push_str(&format!(
                        "    [e{}] StaticText \"{word} page\" @(560,{y} 190x40)\n",
                        12 + i
                    ));
                }
                out
            }
            _ => {
                let focus = if self.sheet == Sheet::None { " focused" } else { "" };
                let mut out = format!(
                    "[e0] Window \"{title}\" @(146,71 656x422) actions=raise\n\
                     \x20 [e1] ScrollArea @(146,103 656x390)\n\
                     \x20   [e2] TextArea value=\"{}\" @(146,103 656x390) actions=showmenu{focus}\n\
                     \x20 [e3] StaticText \"{title}\" @(430,79 90x16)\n",
                    escaped(&self.text),
                    title = self.title
                );
                let name = escaped(&self.name);
                match self.sheet {
                    Sheet::None => {}
                    Sheet::SaveAs => out.push_str(&format!(
                        "  [e10] Sheet desc=\"save\" @(250,103 448x200)\n\
                         \x20   [e11] StaticText \"Save As:\" @(280,130 60x16)\n\
                         \x20   [e12] TextField value=\"{name}\" desc=\"Save As:\" @(345,128 280x22) actions=confirm focused\n\
                         \x20   [e13] PopUpButton value=\"Documents\" desc=\"Where:\" @(345,160 280x22) actions=press\n\
                         \x20   [e14] Button \"Cancel\" @(500,260 80x24) actions=press\n\
                         \x20   [e15] Button \"Save\" @(590,260 80x24) actions=press\n"
                    )),
                    Sheet::Replace => out.push_str(&format!(
                        "  [e20] Sheet desc=\"alert\" @(280,103 390x170)\n\
                         \x20   [e21] StaticText \"\u{201c}{name}\u{201d} already exists. Do you want to replace it?\" @(300,130 350x40)\n\
                         \x20   [e22] Button \"Cancel\" @(420,220 100x24) actions=press\n\
                         \x20   [e23] Button \"Replace\" @(530,220 100x24) actions=press\n"
                    )),
                }
                out
            }
        }
    }

    fn save(&mut self) {
        self.files
            .insert(self.name.clone(), self.text.clone().into());
        self.title.clone_from(&self.name);
        self.sheet = Sheet::None;
    }

    fn submit(&mut self) {
        if self.sheet == Sheet::SaveAs
            && self.files.contains_key(&self.name)
            && self.name != self.title
        {
            self.sheet = Sheet::Replace;
        } else {
            self.save();
        }
    }

    fn insert(&mut self, new: &str) {
        if self.sheet != Sheet::None {
            if self.selected {
                self.name.clear();
                self.selected = false;
            }
            self.name.push_str(new);
            return;
        }
        if self.selected {
            (self.text, self.caret, self.selected) = (String::new(), 0, false);
        }
        let at = self
            .text
            .char_indices()
            .nth(self.caret)
            .map_or(self.text.len(), |c| c.0);
        self.text.insert_str(at, new);
        self.caret += new.chars().count();
    }

    fn key(&mut self, chord: &str) {
        let mut parts: Vec<&str> = chord.split('+').collect();
        let key = parts.pop().unwrap_or_default();
        parts.sort_unstable();
        let held = parts.join("+");
        if self.kind == "preview" {
            match (held.as_str(), key) {
                ("option", "down") => self.offset = self.page() * PAGE,
                ("option", "up") => self.offset = (self.page() - 2) * PAGE,
                ("", "pagedown" | "space") => self.offset += 700,
                ("", "pageup") => self.offset -= 700,
                ("", "down") => self.offset += 40,
                ("", "up") => self.offset -= 40,
                ("", "home") => self.offset = 0,
                ("", "end") => self.offset = 2 * PAGE,
                _ => {}
            }
            self.offset = self.offset.clamp(0, 2 * PAGE);
            return;
        }
        if !self.kind.starts_with("textedit") {
            return;
        }
        let chars: Vec<char> = self.text.chars().collect();
        let end = chars.len();
        let line_start = chars[..self.caret]
            .iter()
            .rposition(|&c| c == '\n')
            .map_or(0, |i| i + 1);
        let line_end = chars[self.caret..]
            .iter()
            .position(|&c| c == '\n')
            .map_or(end, |i| self.caret + i);
        let saved_as = self.sheet == Sheet::None && held == "cmd+option+shift" && key == "s";
        match (held.as_str(), key) {
            _ if saved_as => {
                (self.sheet, self.selected) = (Sheet::SaveAs, true);
                self.name.clone_from(&self.title);
            }
            ("cmd", "s") if self.sheet == Sheet::None => {
                self.files
                    .insert(self.title.clone(), self.text.clone().into());
            }
            ("cmd", "a") => self.selected = true,
            ("", "return") if self.sheet == Sheet::Replace => self.sheet = Sheet::SaveAs,
            ("", "return") if self.sheet != Sheet::None => self.submit(),
            ("", "return") => self.insert("\n"),
            ("", "escape") => self.sheet = Sheet::None,
            ("", "backspace") if self.selected => self.insert(""),
            ("", "backspace") if self.sheet == Sheet::None && self.caret > 0 => {
                self.caret -= 1;
                let at = self.text.char_indices().nth(self.caret).map_or(0, |c| c.0);
                self.text.remove(at);
            }
            _ if self.sheet != Sheet::None => {}
            _ => {
                self.caret = match (held.as_str(), key) {
                    // End and Home only scroll a Mac text view.
                    ("cmd", "down") => end,
                    ("cmd", "up") => 0,
                    ("cmd", "right") => line_end,
                    ("cmd", "left") => line_start,
                    ("", "right") => (self.caret + 1).min(end),
                    ("", "left") => self.caret.saturating_sub(1),
                    ("", "down") => (line_end + 1 + self.caret - line_start).min(end),
                    ("", "up") => line_start.saturating_sub(1),
                    _ => return,
                };
                self.selected = false;
            }
        }
    }

    fn act(&mut self, tool: &str, arguments: &Value) {
        let text = |key: &str| arguments[key].as_str().unwrap_or_default();
        let element = text("element");
        match tool {
            "type_text" => self.insert(text("text")),
            "press_key" => {
                for chord in text("keys").split_whitespace() {
                    self.key(chord);
                }
            }
            "set_value" if element == "e2" => {
                self.text = text("value").into();
                (self.caret, self.selected) = (0, false);
            }
            "set_value" if element == "e12" => {
                self.name = text("value").into();
                self.selected = false;
            }
            "scroll" if self.kind == "preview" => {
                let by = arguments["dy"].as_i64().unwrap_or(0);
                self.offset = (self.offset + by).clamp(0, 2 * PAGE);
            }
            "click" => match element {
                "e5" if self.kind == "stock" => self.out = "reordered".into(),
                "e6" if self.kind == "stock" => self.out = "skipped".into(),
                "e14" => self.sheet = Sheet::None,
                "e15" => self.submit(),
                "e22" => self.sheet = Sheet::SaveAs,
                "e23" => self.save(),
                _ => {}
            },
            _ => {}
        }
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
