use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const GUARD: &str = env!("CARGO_BIN_EXE_ocu-guard");

/// A fresh directory holding one test's policy, log and child record.
struct Case(PathBuf);

impl Case {
    fn new(name: &str) -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self, file: &str) -> String {
        self.0.join(file).to_str().unwrap().to_string()
    }

    fn policy(&self, policy: &str) -> String {
        std::fs::write(self.0.join("policy.json"), policy).unwrap();
        self.path("policy.json")
    }

    /// The command line that runs the fake server, recording to `record`.
    fn fake(&self, record: &str, extra: &[&str]) -> Vec<String> {
        // Examples are built beside the binaries, in `examples/`.
        let fake = Path::new(GUARD)
            .with_file_name("examples")
            .join(format!("fake_mcp{}", std::env::consts::EXE_SUFFIX));
        let mut command = vec![
            "--".into(),
            fake.to_str().unwrap().into(),
            self.path(record),
        ];
        command.extend(extra.iter().map(|s| s.to_string()));
        command
    }

    /// Runs `ocu-guard mcp`, feeding it `lines` and closing its input.
    fn mcp(&self, policy: Option<&str>, lines: &[String]) -> Output {
        let mut command = Command::new(GUARD);
        command.args(["mcp", "--log", &self.path("log.jsonl")]);
        if let Some(p) = policy {
            command.args(["--policy", &self.policy(p)]);
        }
        command.args(self.fake("record", &[]));
        feed(command, lines)
    }

    fn lines(&self, file: &str) -> Vec<Value> {
        parse(&std::fs::read(self.0.join(file)).unwrap())
    }

    /// The tool names of the calls that reached the fake server.
    fn arrived(&self) -> Vec<Value> {
        self.lines("record")
            .into_iter()
            .flat_map(|m| m.as_array().cloned().unwrap_or_else(|| vec![m]))
            .filter(|m| m["method"] == "tools/call")
            .map(|m| m["params"]["name"].clone())
            .collect()
    }
}

fn feed(mut command: Command, lines: &[String]) -> Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for line in lines {
        // A guard that refused to start has already closed the pipe.
        if writeln!(stdin, "{line}").is_err() {
            break;
        }
    }
    drop(stdin);
    child.wait_with_output().unwrap()
}

fn parse(bytes: &[u8]) -> Vec<Value> {
    std::str::from_utf8(bytes)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn request(id: u64, tool: &str, arguments: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": tool, "arguments": arguments } })
}

fn call(id: u64, tool: &str, arguments: Value) -> String {
    request(id, tool, arguments).to_string()
}

fn list() -> String {
    json!({ "jsonrpc": "2.0", "id": 100, "method": "tools/list" }).to_string()
}

fn reply(replies: &[Value], id: u64) -> &Value {
    replies
        .iter()
        .find(|r| r["id"] == id)
        .unwrap_or_else(|| panic!("no reply for id {id} in {replies:?}"))
}

fn blocked(replies: &[Value], id: u64) -> bool {
    let result = &reply(replies, id)["result"];
    result["isError"] == true
        && result["content"][0]["text"]
            .as_str()
            .is_some_and(|t| t.starts_with("blocked by ocu-guard: "))
}

fn listed(replies: &[Value]) -> Vec<&str> {
    reply(replies, 100)["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect()
}

#[test]
fn tools_list_has_only_allowed_tools() {
    let case = Case::new("list");
    let out = case.mcp(None, &[list()]);
    assert!(out.status.success());
    let expected: Vec<&str> = "start_session end_session list_sessions list_windows screenshot \
        get_ui_tree click move_mouse drag scroll type_text press_key set_value element_action \
        choose_file wait permissions phone_list phone_apps phone_start_session ios_simulator_list \
        ios_simulator_apps ios_simulator_start_session android_emulator_list android_emulator_apps \
        android_emulator_start_session batch"
        .split_whitespace()
        .collect();
    assert_eq!(listed(&parse(&out.stdout)), expected);
}

#[test]
fn denied_calls_never_reach_the_server() {
    let case = Case::new("denied");
    let unnamed = json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {} });
    let notification = json!({ "jsonrpc": "2.0", "method": "tools/call",
                               "params": { "name": "unlock_screen" } });
    let out = case.mcp(
        None,
        &[
            call(1, "unlock_screen", json!({})),
            call(2, "http_server", json!({})),
            call(3, "brand_new_tool", json!({})),
            unnamed.to_string(),
            notification.to_string(),
            list(),
        ],
    );
    let replies = parse(&out.stdout);
    for id in 1..=4 {
        assert!(blocked(&replies, id), "id {id}: {replies:?}");
    }
    assert_eq!(case.arrived(), Vec::<Value>::new());
    assert_eq!(case.lines("record").len(), 1, "only tools/list arrives");
    let log = case.lines("log.jsonl");
    assert_eq!(log.len(), 5);
    assert!(log
        .iter()
        .all(|e| e["decision"] == "deny" && e["is_error"] == true));
}

#[test]
fn allowed_call_round_trips_and_logs_an_image_hash() {
    let case = Case::new("allowed");
    let out = case.mcp(
        None,
        &[call(1, "screenshot", json!({ "session_id": "s1" }))],
    );
    let replies = parse(&out.stdout);
    let content = &reply(&replies, 1)["result"]["content"];
    assert_eq!(content[0]["text"], r#"screenshot {"session_id":"s1"}"#);
    assert_eq!(content[1]["data"], "ZmFrZSBwbmcgYnl0ZXM=");

    let log = case.lines("log.jsonl");
    assert_eq!(log.len(), 1);
    assert_eq!(log[0]["decision"], "allow");
    assert_eq!(log[0]["tool"], "screenshot");
    assert_eq!(log[0]["arguments"], json!({ "session_id": "s1" }));
    assert_eq!(log[0]["is_error"], false);
    let hex: String = Sha256::digest(b"fake png bytes")
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(
        log[0]["result"]["content"][1]["data"],
        json!({ "sha256": hex, "bytes": 14 })
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(case.0.join("log.jsonl"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

/// Starts one session per app value; returns which were blocked.
fn starts(name: &str, policy: Option<&str>, args: &[Value]) -> Vec<bool> {
    let case = Case::new(name);
    let lines: Vec<String> = args
        .iter()
        .enumerate()
        .map(|(i, a)| call(i as u64, "start_session", a.clone()))
        .collect();
    let replies = parse(&case.mcp(policy, &lines).stdout);
    let out: Vec<bool> = (0..args.len() as u64)
        .map(|i| blocked(&replies, i))
        .collect();
    assert_eq!(case.arrived().len(), out.iter().filter(|b| !**b).count());
    out
}

#[test]
fn app_rules() {
    let denied = starts(
        "deny_apps",
        None,
        &[
            json!({ "app": "Keychain Access" }),
            json!({ "app": "/System/Applications/Utilities/Keychain Access.app" }),
            json!({ "app": "com.apple.keychainaccess" }),
            json!({ "app": 5 }),
            json!({ "active_window": true }),
            json!({ "active_window": "true" }),
            json!({ "active_window": false, "app": "TextEdit" }),
            json!({ "active_window": null, "app": "TextEdit" }),
            json!({ "app": "/System/Applications/TextEdit.app" }),
            json!({ "app": "./TextEdit" }),
            json!([]),
        ],
    );
    assert_eq!(
        denied,
        [true, true, true, true, true, true, false, false, true, true, true]
    );

    let launch = starts(
        "launch_keys",
        None,
        &[
            json!({ "app": "sh", "args": ["-c", "id"] }),
            json!({ "app": "TextEdit", "env": { "DYLD_INSERT_LIBRARIES": "/tmp/x.dylib" } }),
            json!({ "app": "TextEdit", "cwd": "/tmp" }),
            json!({ "app": "TextEdit", "brand_new_option": true }),
            json!({ "app": "TextEdit", "args": [], "env": {}, "cwd": null }),
            json!({ "app": "TextEdit", "foreground": true, "new_instance": true,
                    "display": "wayland", "display_width": 800, "display_height": 600 }),
        ],
    );
    assert_eq!(launch, [true, true, true, true, false, false]);

    let launch_allowed = starts(
        "launch_allowed",
        Some(r#"{"allow_launch_args": true}"#),
        &[
            json!({ "app": "TextEdit", "args": ["a.txt"], "env": { "A": "b" }, "cwd": "/tmp" }),
            json!({ "app": "TextEdit", "brand_new_option": true }),
        ],
    );
    assert_eq!(launch_allowed, [false, true]);

    let allowed = starts(
        "allow_apps",
        Some(
            r#"{"allow_apps": ["TextEdit", "/System/Applications/Calculator.app", "com.apple.Notes"]}"#,
        ),
        &[
            json!({ "app": "TextEdit" }),
            json!({ "app": "textedit" }),
            json!({ "app": "com.apple.notes" }),
            json!({ "app": "/System/Applications/Calculator.app" }),
            json!({ "app": "/System/Applications/Calculator.app/" }),
            json!({ "app": "/System/Applications/TextEdit.app" }),
            json!({ "app": "Calculator" }),
            json!({ "app": "/tmp/TextEdit/Other.app" }),
        ],
    );
    assert_eq!(
        allowed,
        [false, false, false, false, true, true, true, true]
    );

    let case = Case::new("device_apps");
    let out = case.mcp(
        None,
        &[
            call(
                1,
                "android_emulator_start_session",
                json!({ "app": "com.android.settings/.Settings" }),
            ),
            call(
                2,
                "ios_simulator_start_session",
                json!({ "app": "com.apple.mobilesafari", "env": { "A": "b" } }),
            ),
            call(
                3,
                "phone_start_session",
                json!({ "app": "com.1password.1password" }),
            ),
        ],
    );
    let replies = parse(&out.stdout);
    assert!(!blocked(&replies, 1) && !blocked(&replies, 2) && blocked(&replies, 3));

    let deny_wins = starts(
        "deny_wins",
        Some(r#"{"allow_apps": ["Terminal"]}"#),
        &[json!({ "app": "Terminal" })],
    );
    assert_eq!(deny_wins, [true]);
}

#[test]
fn disabled_lane_is_hidden_and_blocked() {
    let case = Case::new("lane");
    let out = case.mcp(
        Some(r#"{"lanes": {"phone": false}}"#),
        &[
            list(),
            call(1, "phone_list", json!({})),
            call(2, "ios_simulator_list", json!({})),
        ],
    );
    let replies = parse(&out.stdout);
    let names = listed(&replies);
    assert_eq!(names.len(), 24);
    assert!(!names.iter().any(|n| n.starts_with("phone_")));
    assert!(blocked(&replies, 1));
    assert!(!blocked(&replies, 2));
    assert_eq!(case.arrived(), [json!("ios_simulator_list")]);
}

#[test]
fn type_text_cap_counts_characters() {
    let case = Case::new("cap");
    let out = case.mcp(
        Some(r#"{"max_type_text": 5}"#),
        &[
            call(1, "type_text", json!({ "text": "ééééé" })),
            call(2, "type_text", json!({ "text": "éééééé" })),
            call(3, "set_value", json!({ "element": "e1", "value": "ééééé" })),
            call(
                4,
                "set_value",
                json!({ "element": "e1", "value": "éééééé" }),
            ),
        ],
    );
    let replies = parse(&out.stdout);
    assert!(!blocked(&replies, 1));
    assert!(blocked(&replies, 2));
    assert!(!blocked(&replies, 3));
    assert!(blocked(&replies, 4));
    assert_eq!(case.arrived(), [json!("type_text"), json!("set_value")]);
}

#[test]
fn unparsed_lines_never_reach_the_server() {
    let case = Case::new("unparsed");
    let out = case.mcp(
        None,
        &[
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"unlock_screen"}"#
                .to_string(),
            String::new(),
            list(),
        ],
    );
    let replies = parse(&out.stdout);
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["error"]["code"], -32700);
    assert_eq!(replies[0]["id"], Value::Null);
    assert_eq!(case.lines("record").len(), 1, "only tools/list arrives");
}

#[cfg(unix)]
#[test]
fn server_runs_from_the_root_and_relative_commands_still_resolve() {
    let case = Case::new("cwd");
    let mut command = Command::new(GUARD);
    command.args(["mcp", "--log", &case.path("log.jsonl"), "--", "/bin/pwd"]);
    assert_eq!(feed(command, &[]).stdout, b"/\n");

    let fake = case.fake("record", &[]);
    let examples = Path::new(&fake[1]).parent().unwrap();
    let mut command = Command::new(GUARD);
    command.current_dir(examples);
    command.args(["mcp", "--log", &case.path("log2.jsonl"), "--", "./fake_mcp"]);
    command.arg(&fake[2]);
    let out = feed(command, &[list()]);
    assert!(out.status.success());
    assert_eq!(listed(&parse(&out.stdout)).len(), 27);
}

#[test]
fn bad_policy_never_spawns_the_server() {
    for (name, policy) in [
        ("broken", "{\"allow_tools\": ["),
        ("unknown", "{\"allow_tool\": []}"),
        ("unknown_lane", "{\"lanes\": {\"tablet\": true}}"),
        ("array", "[]"),
    ] {
        let case = Case::new(name);
        let out = case.mcp(Some(policy), &[list()]);
        assert!(!out.status.success(), "{name}");
        assert!(!case.0.join("record").exists(), "{name} spawned the server");
    }
    let case = Case::new("missing");
    let mut command = Command::new(GUARD);
    command.args(["mcp", "--log", &case.path("log.jsonl")]);
    command.args(["--policy", &case.path("nope.json")]);
    command.args(case.fake("record", &[]));
    assert!(!feed(command, &[list()]).status.success());
    assert!(!case.0.join("record").exists());
}

#[test]
fn batch_is_judged_element_by_element() {
    let case = Case::new("batch");
    let batch = json!([
        request(1, "unlock_screen", json!({})),
        request(2, "click", json!({ "session_id": "s1" })),
    ]);
    let out = case.mcp(None, &[batch.to_string()]);
    let replies = parse(&out.stdout);
    assert!(blocked(&replies, 1));
    assert_eq!(reply(&replies, 2)["result"]["isError"], false);
    assert_eq!(case.arrived(), [json!("click")]);
}

#[test]
fn server_exit_ends_the_guard_with_its_status() {
    let case = Case::new("exit");
    let mut command = Command::new(GUARD);
    command.args(["mcp", "--log", &case.path("log.jsonl")]);
    command.args(case.fake("record", &["--quit-on", "click"]));
    let mut guard = command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = guard.stdin.take().unwrap();
    writeln!(stdin, "{}", call(1, "click", json!({}))).unwrap();
    // Input stays open: only the server's exit can end the guard.
    let status = guard.wait().unwrap();
    drop(stdin);
    assert_eq!(status.code(), Some(7));
    let log = case.lines("log.jsonl");
    assert_eq!(log[0]["reason"], "no reply from the server");
}

#[test]
fn replay_substitutes_session_ids_and_fails_on_new_errors() {
    let case = Case::new("replay");
    let out = case.mcp(
        None,
        &[
            call(1, "start_session", json!({ "app": "TextEdit" })),
            call(2, "screenshot", json!({ "session_id": "s1" })),
            call(3, "unlock_screen", json!({})),
            call(4, "end_session", json!({ "session_id": "s1" })),
        ],
    );
    assert!(out.status.success());

    let replay = |record: &str, extra: &[&str], policy: Option<&str>| {
        let mut command = Command::new(GUARD);
        command.args(["replay", &case.path("log.jsonl")]);
        command.args(["--log", &case.path(&format!("{record}.jsonl"))]);
        if let Some(p) = policy {
            command.args(["--policy", &case.policy(p)]);
        }
        command.args(case.fake(record, extra));
        feed(command, &[])
    };

    let again = replay("second", &["--session", "s2"], None);
    let printed = String::from_utf8_lossy(&again.stdout).into_owned();
    assert_eq!(
        printed,
        "1 start_session ok\n2 screenshot ok image sha256 matches\n3 end_session ok\n"
    );
    assert_eq!(again.status.code(), Some(0));
    let sent: Vec<Value> = case
        .lines("second")
        .into_iter()
        .filter(|m| m["method"] == "tools/call")
        .collect();
    assert_eq!(sent.len(), 3, "the denied call is not replayed");
    assert_eq!(sent[1]["params"]["arguments"]["session_id"], "s2");
    assert_eq!(sent[2]["params"]["arguments"]["session_id"], "s2");

    let broken = replay("third", &["--session", "s3", "--fail", "screenshot"], None);
    assert!(String::from_utf8_lossy(&broken.stdout).contains("2 screenshot error"));
    assert_eq!(broken.status.code(), Some(1));

    let denied = replay("fourth", &[], Some(r#"{"allow_tools": ["start_session"]}"#));
    assert!(String::from_utf8_lossy(&denied.stdout).contains("2 screenshot denied"));
    assert_eq!(denied.status.code(), Some(1));
    assert_eq!(
        case.lines("fourth")
            .iter()
            .filter(|m| m["method"] == "tools/call")
            .count(),
        1,
        "a log cannot smuggle a denied call"
    );
}

fn batch(id: u64, steps: Value) -> String {
    call(id, "batch", json!({ "session_id": "s1", "steps": steps }))
}

fn text(replies: &[Value], id: u64) -> &str {
    reply(replies, id)["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
}

fn is_error(replies: &[Value], id: u64) -> bool {
    reply(replies, id)["result"]["isError"] == true
}

/// Replaces every step time, `<digits>ms`, with `Nms`.
fn untimed(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("ms") {
        let head = rest[..at].trim_end_matches(|c: char| c.is_ascii_digit());
        out.push_str(head);
        if head.len() < at {
            out.push('N');
        }
        out.push_str("ms");
        rest = &rest[at + 2..];
    }
    out + rest
}

impl Case {
    /// Like `mcp`, with options for the fake server.
    fn mcp_with(&self, extra: &[&str], lines: &[String]) -> Output {
        let mut command = Command::new(GUARD);
        command.args(["mcp", "--log", &self.path("log.jsonl")]);
        command.args(self.fake("record", extra));
        feed(command, lines)
    }

    /// The `(name, arguments)` of the calls that reached the fake server.
    fn sent(&self, record: &str) -> Vec<(String, Value)> {
        self.lines(record)
            .into_iter()
            .filter(|m| m["method"] == "tools/call")
            .map(|m| {
                let name = m["params"]["name"].as_str().unwrap().to_string();
                (name, m["params"]["arguments"].clone())
            })
            .collect()
    }

    fn sent_names(&self, record: &str) -> Vec<String> {
        self.sent(record).into_iter().map(|(n, _)| n).collect()
    }

    /// The elements clicked, in order.
    fn clicked(&self, record: &str) -> Vec<Value> {
        self.sent(record)
            .into_iter()
            .filter(|(n, _)| n == "click")
            .map(|(_, a)| a["element"].clone())
            .collect()
    }
}

#[test]
fn batch_listed_and_explained() {
    let init =
        json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {} }).to_string();
    let case = Case::new("explained");
    let replies = parse(&case.mcp(None, &[init.clone(), list()]).stdout);
    let instructions = reply(&replies, 0)["result"]["instructions"]
        .as_str()
        .unwrap();
    let added = instructions.strip_prefix("fake server\n\n").unwrap();
    assert!(added.contains("batch"));
    assert!(added.len() < 900, "{} characters", added.len());
    let tools = reply(&replies, 100)["result"]["tools"].as_array().unwrap();
    let batches: Vec<&Value> = tools.iter().filter(|t| t["name"] == "batch").collect();
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0]["inputSchema"]["required"], json!(["steps"]));
    assert_eq!(
        batches[0]["inputSchema"]["properties"]["steps"]["maxItems"],
        50
    );

    let case = Case::new("unexplained");
    let out = case.mcp(
        Some(r#"{"allow_tools": ["click"]}"#),
        &[init, list(), batch(1, json!([{ "tool": "click" }]))],
    );
    let replies = parse(&out.stdout);
    assert_eq!(reply(&replies, 0)["result"]["instructions"], "fake server");
    assert_eq!(listed(&replies), ["click"]);
    assert!(blocked(&replies, 1));
    let log = case.lines("log.jsonl");
    assert_eq!(log.len(), 1);
    assert_eq!(
        (&log[0]["tool"], &log[0]["decision"]),
        (&json!("batch"), &json!("deny"))
    );
    assert_eq!(case.arrived(), Vec::<Value>::new());
}

#[test]
fn batch_fills_session_quiet_and_element() {
    let case = Case::new("fills");
    let out = case.mcp(
        None,
        &[batch(
            1,
            json!([
                { "tool": "press_key", "keys": "cmd+a" },
                { "tool": "type_text", "text": "hi" },
                { "tool": "click", "find": "BUTTON desc=\"7\"" },
            ]),
        )],
    );
    let replies = parse(&out.stdout);
    let sent = case.sent("record");
    assert_eq!(
        case.sent_names("record"),
        ["press_key", "type_text", "get_ui_tree", "click"]
    );
    assert!(
        sent.iter().all(|(_, a)| a["session_id"] == "s1"),
        "{sent:?}"
    );
    for i in [0, 1, 3] {
        assert_eq!(sent[i].1["screenshot"], false, "{sent:?}");
    }
    assert_eq!(sent[3].1["element"], "e3");
    assert_eq!(
        untimed(text(&replies, 1)).lines().collect::<Vec<_>>(),
        [
            "1 press_key ok Nms",
            "2 type_text ok Nms",
            "3 click ok Nms [e3] Button desc=\"7\"",
            "total Nms",
        ]
    );

    let log = case.lines("log.jsonl");
    assert_eq!(log.len(), 4);
    for (entry, step) in log.iter().zip([1, 2, 3, 3]) {
        assert_eq!(entry["decision"], "allow");
        assert!(entry["id"].as_str().unwrap().starts_with("ocu-guard/"));
        assert_eq!(entry["batch"]["id"], 1);
        assert_eq!(entry["batch"]["step"], step);
    }
    assert_eq!(log[0]["batch"].get("find"), None);
    assert_eq!(log[2]["batch"]["find"], "BUTTON desc=\"7\"");
    assert_eq!(log[3]["batch"]["find"], "BUTTON desc=\"7\"");
}

#[test]
fn start_session_in_batch_sets_session() {
    let case = Case::new("started");
    let steps = json!([
        { "tool": "start_session", "app": "TextEdit" },
        { "tool": "click", "find": "7" },
    ]);
    let out = case.mcp_with(
        &["--session", "s9"],
        &[call(1, "batch", json!({ "steps": steps }))],
    );
    assert!(!is_error(&parse(&out.stdout), 1));
    let sent = case.sent("record");
    assert_eq!(
        case.sent_names("record"),
        ["start_session", "get_ui_tree", "click"]
    );
    assert_eq!(sent[0].1, json!({ "app": "TextEdit" }));
    assert_eq!(sent[1].1["session_id"], "s9");
    assert_eq!(sent[2].1["session_id"], "s9");
}

#[test]
fn exact_text_beats_substring() {
    let case = Case::new("exact");
    case.mcp(None, &[batch(1, json!([{ "tool": "click", "find": "7" }]))]);
    assert_eq!(case.clicked("record"), [json!("e3")]);
}

#[test]
fn format_characters_and_junk_lines() {
    let case = Case::new("junk");
    let out = case.mcp(
        None,
        &[
            batch(1, json!([{ "find": "StaticText \"0\"" }])),
            batch(2, json!([{ "find": "target:0x0", "timeout_ms": 0 }])),
            batch(3, json!([{ "find": "[root]", "timeout_ms": 0 }])),
        ],
    );
    let replies = parse(&out.stdout);
    assert!(!is_error(&replies, 1));
    assert!(
        text(&replies, 1).contains("\n[e2] StaticText \"\u{200E}0\u{200E}\""),
        "{}",
        text(&replies, 1)
    );
    for id in [2, 3] {
        assert!(is_error(&replies, id));
        assert!(text(&replies, id).contains("nothing matches"));
    }
}

#[test]
fn ambiguous_never_acts() {
    let case = Case::new("ambiguous");
    let out = case.mcp(
        None,
        &[batch(1, json!([{ "tool": "click", "find": "\"Clear\"" }]))],
    );
    let replies = parse(&out.stdout);
    assert!(is_error(&replies, 1));
    let text = text(&replies, 1);
    assert!(text.contains("2 elements match"), "{text}");
    assert!(text.contains("[e5]") && text.contains("[e6]"), "{text}");
    assert_eq!(case.clicked("record"), Vec::<Value>::new());
}

#[test]
fn refusals_before_anything_runs() {
    let press = json!({ "tool": "press_key", "keys": "a" });
    let cases: &[(&str, Option<&str>, Vec<Value>)] = &[
        (
            "find_on_type",
            None,
            vec![json!({ "tool": "type_text", "find": "x", "text": "a" })],
        ),
        (
            "find_and_element",
            None,
            vec![json!({ "tool": "click", "find": "7", "element": "e3" })],
        ),
        (
            "stale_element",
            None,
            vec![
                json!({ "find": "7" }),
                json!({ "tool": "click", "element": "e3" }),
            ],
        ),
        (
            "nested",
            None,
            vec![json!({ "tool": "batch", "steps": [] })],
        ),
        (
            "too_long",
            Some(r#"{"max_type_text": 3}"#),
            vec![json!({ "tool": "type_text", "text": "abcd" })],
        ),
        (
            "denied_app",
            None,
            vec![json!({ "tool": "start_session", "app": "Terminal" })],
        ),
        (
            "no_tree",
            Some(r#"{"allow_tools": ["batch", "press_key"]}"#),
            vec![json!({ "find": "7" })],
        ),
    ];
    for (name, policy, rest) in cases {
        let case = Case::new(&format!("refused_{name}"));
        let mut steps = vec![press.clone()];
        steps.extend(rest.clone());
        let out = case.mcp(*policy, &[batch(1, json!(steps))]);
        let replies = parse(&out.stdout);
        assert!(blocked(&replies, 1), "{name}: {replies:?}");
        assert!(
            text(&replies, 1).starts_with("blocked by ocu-guard: step "),
            "{name}: {}",
            text(&replies, 1)
        );
        assert_eq!(case.arrived(), Vec::<Value>::new(), "{name}");
        let log = case.lines("log.jsonl");
        assert_eq!(log.len(), 1, "{name}: {log:?}");
        assert_eq!(log[0]["tool"], "batch", "{name}");
        assert_eq!(log[0]["decision"], "deny", "{name}");
    }
}

#[test]
fn tree_cache_dies_with_actions() {
    let click = json!({ "tool": "click", "find": "desc=\"7\"" });
    let case = Case::new("cache_acted");
    case.mcp_with(&["--renumber"], &[batch(1, json!([click, click]))]);
    assert_eq!(
        case.sent_names("record"),
        ["get_ui_tree", "click", "get_ui_tree", "click"]
    );
    assert_eq!(case.clicked("record"), [json!("e3"), json!("e13")]);

    let case = Case::new("cache_reused");
    case.mcp_with(
        &["--renumber"],
        &[batch(1, json!([{ "find": "desc=\"7\"" }, click]))],
    );
    assert_eq!(case.sent_names("record"), ["get_ui_tree", "click"]);
}

#[test]
fn polling_gone_and_optional() {
    let case = Case::new("late");
    let out = case.mcp(
        None,
        &[batch(
            1,
            json!([{ "find": "\"Late\"", "timeout_ms": 2000 }]),
        )],
    );
    assert!(!is_error(&parse(&out.stdout), 1));
    assert_eq!(case.sent_names("record").len(), 3);

    let case = Case::new("late_no_wait");
    let out = case.mcp(
        None,
        &[batch(1, json!([{ "find": "\"Late\"", "timeout_ms": 0 }]))],
    );
    assert!(is_error(&parse(&out.stdout), 1));
    assert_eq!(case.sent_names("record").len(), 1);

    let case = Case::new("gone");
    let out = case.mcp(
        None,
        &[
            batch(
                1,
                json!([{ "find": "\"Clear\"", "gone": true, "timeout_ms": 200 }]),
            ),
            batch(2, json!([{ "find": "\"Nope\"", "gone": true }])),
        ],
    );
    let replies = parse(&out.stdout);
    assert!(is_error(&replies, 1));
    assert!(text(&replies, 1).contains("still there"));
    assert!(!is_error(&replies, 2));
    assert!(text(&replies, 2).contains("\ngone\n"));

    let case = Case::new("optional");
    let out = case.mcp(
        None,
        &[batch(
            1,
            json!([
                { "tool": "click", "find": "\"Nope\"", "optional": true, "timeout_ms": 100 },
                { "tool": "press_key", "keys": "a" },
            ]),
        )],
    );
    let replies = parse(&out.stdout);
    assert!(!is_error(&replies, 1));
    assert!(untimed(text(&replies, 1)).starts_with("1 click skipped Nms: nothing matches"));
    assert_eq!(case.clicked("record"), Vec::<Value>::new());
    assert_eq!(
        case.sent_names("record").last().map(String::as_str),
        Some("press_key")
    );
}

#[test]
fn batch_stops_on_first_error() {
    let case = Case::new("stops");
    let out = case.mcp_with(
        &["--fail", "type_text"],
        &[batch(
            1,
            json!([
                { "tool": "press_key", "keys": "a" },
                { "tool": "type_text", "text": "a" },
                { "tool": "click" },
            ]),
        )],
    );
    let replies = parse(&out.stdout);
    assert!(is_error(&replies, 1));
    assert!(text(&replies, 1).contains("2 type_text error"));
    assert!(text(&replies, 1).contains("stopped: 1 steps not run"));
    assert_eq!(case.sent_names("record"), ["press_key", "type_text"]);
}

#[test]
fn batch_budget() {
    let case = Case::new("budget");
    let press = json!({ "tool": "press_key", "keys": "a" });
    let started = std::time::Instant::now();
    let out = case.mcp_with(
        &["--delay", "300"],
        &[call(
            1,
            "batch",
            json!({ "timeout_ms": 500, "steps": [press, press, press, press, press] }),
        )],
    );
    let took = started.elapsed();
    let replies = parse(&out.stdout);
    assert!(is_error(&replies, 1));
    assert!(text(&replies, 1).contains("stopped: batch time limit 500ms"));
    let sent = case.sent_names("record").len();
    assert!((1..=3).contains(&sent), "{sent} calls");
    assert!(took.as_millis() < 1500, "{took:?}");
}

#[test]
fn cancel_stops_without_reply() {
    let press = json!({ "tool": "press_key", "keys": "a" });
    let steps = json!([press, press, press]);
    let cancel = json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
                         "params": { "requestId": 1 } });
    let case = Case::new("cancelled");
    let out = case.mcp_with(
        &["--delay", "300"],
        &[batch(1, steps.clone()), cancel.to_string()],
    );
    assert!(out.status.success());
    assert!(parse(&out.stdout).iter().all(|r| r["id"] != 1));
    assert!(case.sent_names("record").len() <= 2);

    let case = Case::new("not_cancelled");
    let out = case.mcp_with(&["--delay", "300"], &[batch(1, steps)]);
    assert!(!is_error(&parse(&out.stdout), 1));
    assert_eq!(case.sent_names("record").len(), 3);
}

#[test]
fn held_lines_keep_their_order() {
    let case = Case::new("held");
    let press = json!({ "tool": "press_key", "keys": "a" });
    let out = case.mcp_with(
        &["--delay", "200"],
        &[
            batch(1, json!([press, press])),
            call(9, "screenshot", json!({ "session_id": "s1" })),
            list(),
        ],
    );
    assert!(out.status.success());
    let order: Vec<String> = case
        .lines("record")
        .iter()
        .map(|m| {
            m["params"]["name"]
                .as_str()
                .or(m["method"].as_str())
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(
        order,
        ["press_key", "press_key", "screenshot", "tools/list"]
    );
    let replies = parse(&out.stdout);
    assert!(!is_error(&replies, 1));
    assert!(!is_error(&replies, 9));
    assert!(listed(&replies).contains(&"batch"));
}

#[test]
fn reserved_ids_and_envelope_rules() {
    let case = Case::new("reserved");
    let reserved = json!({ "jsonrpc": "2.0", "id": "ocu-guard/1.1", "method": "tools/call",
                           "params": { "name": "press_key", "arguments": {} } });
    let inner = json!({ "steps": [{ "tool": "press_key", "keys": "a" }] });
    let notification = json!({ "jsonrpc": "2.0", "method": "tools/call",
                               "params": { "name": "batch", "arguments": inner } });
    let out = case.mcp(
        None,
        &[
            reserved.to_string(),
            json!([request(2, "batch", inner.clone())]).to_string(),
            notification.to_string(),
        ],
    );
    let replies = parse(&out.stdout);
    assert_eq!(replies.len(), 2, "{replies:?}");
    assert_eq!(replies[0]["id"], "ocu-guard/1.1");
    assert_eq!(replies[0]["error"]["code"], -32600);
    assert!(blocked(&replies, 2));
    assert!(text(&replies, 2).contains("must be a request of its own"));
    assert_eq!(case.arrived(), Vec::<Value>::new());
    let log = case.lines("log.jsonl");
    assert_eq!(log.len(), 2);
    assert!(log.iter().all(|e| e["decision"] == "deny"
        && e["reason"]
            .as_str()
            .unwrap()
            .contains("must be a request of its own")));
}

#[test]
fn server_death_mid_batch() {
    let case = Case::new("death");
    let press = json!({ "tool": "press_key", "keys": "a" });
    let out = case.mcp_with(
        &["--quit-on", "click"],
        &[batch(1, json!([press, { "tool": "click" }, press]))],
    );
    assert_eq!(out.status.code(), Some(7));
    assert!(is_error(&parse(&out.stdout), 1));
    assert_eq!(case.sent_names("record"), ["press_key", "click"]);
    let log = case.lines("log.jsonl");
    let click = log.iter().find(|e| e["tool"] == "click").unwrap();
    assert_eq!(click["reason"], "no reply from the server");
    assert_eq!(click["batch"]["step"], 2);
}

#[test]
fn batch_images_pass_through() {
    let case = Case::new("images");
    let out = case.mcp(None, &[batch(1, json!([{ "tool": "screenshot" }]))]);
    let replies = parse(&out.stdout);
    assert_eq!(
        reply(&replies, 1)["result"]["content"][1]["data"],
        "ZmFrZSBwbmcgYnl0ZXM="
    );
    let log = case.lines("log.jsonl");
    let hex: String = Sha256::digest(b"fake png bytes")
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(log[0]["result"]["content"][1]["data"]["sha256"], hex);
}

#[test]
fn run_cli() {
    let steps = r#"[{"tool":"start_session","app":"TextEdit"},{"tool":"click","find":"7"}]"#;
    let run = |name: &str, source: &str, extra: &[&str], stdin: &[String]| {
        let case = Case::new(name);
        std::fs::write(case.0.join("steps.json"), steps).unwrap();
        let mut command = Command::new(GUARD);
        command.current_dir(&case.0);
        command.args(["run", source, "--log", &case.path("log.jsonl")]);
        command.args(case.fake("record", extra));
        let out = feed(command, stdin);
        let printed = untimed(&String::from_utf8_lossy(&out.stdout));
        (case, out.status.code(), printed)
    };

    let (case, code, inline) = run("run_inline", steps, &[], &[]);
    assert_eq!(code, Some(0), "{inline}");
    let lines: Vec<&str> = inline.lines().collect();
    assert!(lines[0].starts_with("1 start_session ok Nms"), "{inline}");
    assert!(
        inline.contains("\n2 click ok Nms [e3] Button desc=\"7\"\ntotal Nms\n"),
        "{inline}"
    );
    assert!(inline.ends_with("cleanup end_session s1 ok Nms\n"));
    assert_eq!(
        case.sent("record").last(),
        Some(&("end_session".to_string(), json!({ "session_id": "s1" })))
    );

    let (_, code, from_file) = run("run_file", "steps.json", &[], &[]);
    assert_eq!((code, &from_file), (Some(0), &inline));
    let (_, code, from_stdin) = run("run_stdin", "-", &[], &[steps.to_string()]);
    assert_eq!((code, &from_stdin), (Some(0), &inline));

    let (_, code, failed) = run("run_fail", steps, &["--fail", "click"], &[]);
    assert_eq!(code, Some(1));
    assert!(failed.contains("2 click error"), "{failed}");

    let (case, code, denied) = run("run_denied", r#"[{"tool":"unlock_screen"}]"#, &[], &[]);
    assert_eq!(code, Some(1));
    assert!(
        denied.starts_with("blocked by ocu-guard: step 1"),
        "{denied}"
    );
    assert_eq!(case.arrived(), Vec::<Value>::new());

    let (case, code, _) = run("run_bad_json", "[{", &[], &[]);
    assert_eq!(code, Some(2));
    assert!(!case.0.join("record").exists());
}

#[test]
fn replay_reresolves_selectors() {
    let case = Case::new("reresolve");
    case.mcp(
        None,
        &[batch(
            1,
            json!([{ "tool": "click", "find": "desc=\"7\"" }, { "find": "StaticText" }]),
        )],
    );
    assert_eq!(case.clicked("record"), [json!("e3")]);

    let replay = |record: &str, extra: &[&str], policy: Option<&str>| {
        let mut command = Command::new(GUARD);
        command.args(["replay", &case.path("log.jsonl")]);
        command.args(["--log", &case.path(&format!("{record}.jsonl"))]);
        if let Some(p) = policy {
            command.args(["--policy", &case.policy(p)]);
        }
        command.args(case.fake(record, extra));
        feed(command, &[])
    };

    let out = replay("shifted", &["--shift", "10"], None);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "1 click ok\n2 find ok\n"
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(case.clicked("shifted"), [json!("e13")]);
    assert_eq!(
        case.sent_names("shifted"),
        ["get_ui_tree", "click", "get_ui_tree"]
    );

    // A tighter policy also holds for a logged batch step.
    let out = replay("tighter", &[], Some(r#"{"allow_tools": ["get_ui_tree"]}"#));
    assert!(String::from_utf8_lossy(&out.stdout).contains("1 click denied"));
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(case.clicked("tighter"), Vec::<Value>::new());
}
