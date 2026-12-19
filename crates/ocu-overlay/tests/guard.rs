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

    let decisions: Vec<Value> = case
        .lines("log.jsonl")
        .iter()
        .map(|e| e["decision"].clone())
        .collect();
    assert_eq!(decisions, ["sent", "allow"]);
    let log = case.logged("allow");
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
    let log = case.logged("allow");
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

    assert_eq!(case.lines("log.jsonl").len(), 8, "sent and allow for each");
    let log = case.logged("allow");
    assert_eq!(log.len(), 4);
    for (entry, step) in log.iter().zip([1, 2, 3, 3]) {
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
    let out = case.mcp_with(
        &["--delay", "300"],
        &[call(
            1,
            "batch",
            json!({ "timeout_ms": 500, "steps": [press, press, press, press, press] }),
        )],
    );
    let replies = parse(&out.stdout);
    assert!(is_error(&replies, 1));
    assert!(text(&replies, 1).contains("stopped: batch time limit 500ms"));
    let sent = case.sent_names("record").len();
    assert!((1..=3).contains(&sent), "{sent} calls");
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
    assert_eq!(log.len(), 3);
    assert!(log.iter().all(|e| e["decision"] == "deny"));
    let reasons: Vec<&str> = log.iter().map(|e| e["reason"].as_str().unwrap()).collect();
    assert!(reasons[0].contains("are reserved"), "{reasons:?}");
    assert!(reasons[1].contains("must be a request of its own"));
    assert!(reasons[2].contains("must be a request of its own"));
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
    let log = case.logged("allow");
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
    let log = case.logged("allow");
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

/// Waits until `ready` holds, for at most ten seconds.
fn until(what: &str, ready: impl Fn() -> bool) {
    let start = std::time::Instant::now();
    while !ready() {
        assert!(start.elapsed().as_secs() < 10, "timed out: {what}");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

impl Case {
    /// Starts `ocu-guard mcp` with its input left open.
    fn live(&self, extra: &[&str]) -> (std::process::Child, std::process::ChildStdin) {
        let mut guard = Command::new(GUARD)
            .args(["mcp", "--log", &self.path("log.jsonl")])
            .args(self.fake("record", extra))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = guard.stdin.take().unwrap();
        (guard, stdin)
    }

    /// Whether the fake server has received a call of `tool`.
    fn received(&self, tool: &str) -> bool {
        std::fs::read_to_string(self.0.join("record"))
            .is_ok_and(|r| r.contains(&format!("\"name\":\"{tool}\"")))
    }

    /// The log entries with this decision.
    fn logged(&self, decision: &str) -> Vec<Value> {
        let mut log = self.lines("log.jsonl");
        log.retain(|e| e["decision"] == decision);
        log
    }
}

fn cancel(id: u64) -> String {
    json!({ "jsonrpc": "2.0", "method": "notifications/cancelled",
            "params": { "requestId": id } })
    .to_string()
}

#[test]
fn prefixed_step_tools_are_judged_by_their_bare_name() {
    let case = Case::new("prefix_allowed");
    let out = case.mcp(
        None,
        &[call(
            1,
            "batch",
            json!({ "steps": [
                { "tool": "mcp__ocu__start_session", "app": "TextEdit" },
                { "tool": "mcp__plugin_my__server__click", "find": "7" },
                { "tool": "mcp__ocu__press_key", "keys": "a" },
            ] }),
        )],
    );
    let replies = parse(&out.stdout);
    assert!(!is_error(&replies, 1), "{replies:?}");
    assert!(text(&replies, 1).contains("\n2 click ok "));
    let sent = case.sent("record");
    assert_eq!(
        case.sent_names("record"),
        ["start_session", "get_ui_tree", "click", "press_key"]
    );
    assert_eq!(sent[2].1["session_id"], "s1");
    assert_eq!(sent[2].1["screenshot"], false);
    assert_eq!(case.clicked("record"), [json!("e3")]);

    for (i, (step, reason)) in [
        (
            json!({ "tool": "mcp__ocu__unlock_screen" }),
            "tool \"unlock_screen\" is not allowed",
        ),
        (
            json!({ "tool": "mcp__click__run_recipe" }),
            "tool \"run_recipe\" is not allowed",
        ),
        (
            json!({ "tool": "mcp__ocu__start_session", "app": "Terminal" }),
            "denied app",
        ),
        (
            json!({ "tool": "mcp__ocu__start_session", "app": "TextEdit", "args": ["x"] }),
            "\"args\" is not allowed",
        ),
        (
            json!({ "tool": "mcp__ocu__type_text", "text": "a".repeat(4001) }),
            "over the limit",
        ),
        (
            json!({ "tool": "mcp__ocu__phone_list" }),
            "tool \"phone_list\" is not allowed",
        ),
        (
            json!({ "tool": "mcp__ocu__batch", "steps": [] }),
            "cannot be a batch",
        ),
        (json!({ "tool": "mcp__ocu__" }), "tool \"\" is not allowed"),
        (
            json!({ "tool": "mcp__click" }),
            "tool \"mcp__click\" is not allowed",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let case = Case::new(&format!("prefix_denied_{i}"));
        let first = json!({ "tool": "mcp__ocu__press_key", "keys": "a" });
        let out = case.mcp(
            Some(r#"{"lanes": {"phone": false}}"#),
            &[batch(1, json!([first, step]))],
        );
        let replies = parse(&out.stdout);
        assert!(blocked(&replies, 1), "{step}: {replies:?}");
        let text = text(&replies, 1);
        assert!(
            text.contains("step 2: ") && text.contains(reason),
            "{step}: {text}"
        );
        assert_eq!(case.arrived(), Vec::<Value>::new(), "{step}");
    }
}

#[test]
fn cancel_during_a_find_wait_never_acts() {
    let steps = json!([{ "tool": "click", "find": "\"Late\"", "timeout_ms": 5000 }]);
    let case = Case::new("cancel_wait");
    let (guard, mut stdin) = case.live(&["--delay", "200"]);
    writeln!(stdin, "{}", batch(1, steps.clone())).unwrap();
    until("the first tree read", || case.received("get_ui_tree"));
    writeln!(stdin, "{}\n{}", cancel(1), list()).unwrap();
    drop(stdin);
    let replies = parse(&guard.wait_with_output().unwrap().stdout);
    assert!(replies.iter().all(|r| r["id"] != 1), "{replies:?}");
    assert!(
        listed(&replies).contains(&"batch"),
        "the guard still serves"
    );
    assert_eq!(case.clicked("record"), Vec::<Value>::new());
    assert!(case.sent_names("record").len() < 3, "the wait went on");

    // Left alone, the same wait ends in a click.
    let case = Case::new("uncancelled_wait");
    case.mcp_with(&["--delay", "200"], &[batch(1, steps)]);
    assert_eq!(case.clicked("record"), [json!("e7")]);
}

#[cfg(unix)]
#[test]
fn a_dead_client_stops_its_batch() {
    let case = Case::new("orphaned");
    let mut client = Command::new("/bin/sh");
    // The shell stands in for the client: the guard's parent, killed below.
    client.args(["-c", "exec 3<&0; \"$0\" \"$@\" <&3 & exec sleep 30"]);
    client.args([GUARD, "mcp", "--log", &case.path("log.jsonl")]);
    client.args(case.fake("record", &["--delay", "200"]));
    let mut client = client
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = client.stdin.take().unwrap();
    let press = json!({ "tool": "press_key", "keys": "a" });
    writeln!(stdin, "{}", batch(1, json!(vec![press; 12]))).unwrap();
    until("the first step", || case.received("press_key"));
    client.kill().unwrap();
    client.wait().unwrap();
    drop(stdin);
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let ran = case.sent_names("record").len();
    assert!(ran <= 3, "{ran} steps ran for a client that is gone");
    assert!(case.logged("stopped")[0]["reason"]
        .as_str()
        .unwrap()
        .contains("client is gone"));
}

#[test]
fn steps_that_end_without_a_call_are_logged() {
    let click = |find: &str| json!({ "tool": "click", "find": find, "timeout_ms": 0 });
    let case = Case::new("stopped_steps");
    case.mcp(
        None,
        &[
            batch(1, json!([click("\"Clear\"")])),
            batch(2, json!([click("Nope")])),
            batch(
                3,
                json!([
                    { "tool": "click", "find": "Nope", "optional": true, "timeout_ms": 0 },
                    { "find": "Nope", "optional": true, "timeout_ms": 0 },
                ]),
            ),
        ],
    );
    let found: Vec<(Value, Value, Value, String)> = case
        .logged("stopped")
        .into_iter()
        .map(|e| {
            let reason = e["reason"].as_str().unwrap().to_string();
            (
                e["batch"]["id"].clone(),
                e["batch"]["step"].clone(),
                e["tool"].clone(),
                reason,
            )
        })
        .collect();
    let expected = [
        (1, 1, "click", "2 elements match"),
        (2, 1, "click", "nothing matches"),
        (3, 1, "click", "nothing matches"),
        (3, 2, "find", "nothing matches"),
    ];
    assert_eq!(found.len(), expected.len(), "{found:?}");
    for ((id, step, tool, reason), want) in found.iter().zip(expected) {
        assert_eq!(
            (id, step, tool),
            (&json!(want.0), &json!(want.1), &json!(want.2))
        );
        assert!(reason.contains(want.3), "{reason}");
    }
    assert_eq!(case.clicked("record"), Vec::<Value>::new());

    // A replay of that log repeats none of them.
    let mut command = Command::new(GUARD);
    command.args([
        "replay",
        &case.path("log.jsonl"),
        "--log",
        &case.path("again.jsonl"),
    ]);
    command.args(case.fake("again", &[]));
    let out = feed(command, &[]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    assert_eq!(out.status.code(), Some(0));

    let press = json!({ "tool": "press_key", "keys": "a" });
    let steps = json!([press, press, press]);
    let case = Case::new("stopped_cancel");
    case.mcp_with(&["--delay", "300"], &[batch(1, steps.clone()), cancel(1)]);
    let log = case.logged("stopped");
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!(
        (&log[0]["id"], &log[0]["tool"]),
        (&json!(1), &json!("batch"))
    );
    assert_eq!(log[0]["arguments"]["steps"], steps);
    assert!(log[0]["reason"]
        .as_str()
        .unwrap()
        .starts_with("cancelled by the client"));

    let case = Case::new("stopped_limit");
    let arguments = json!({ "timeout_ms": 100, "steps": steps });
    case.mcp_with(&["--delay", "300"], &[call(1, "batch", arguments)]);
    let log = case.logged("stopped");
    assert_eq!(log.len(), 1, "{log:?}");
    assert!(log[0]["reason"].as_str().unwrap().contains("time limit"));
}

#[test]
fn a_call_is_logged_before_it_runs() {
    let case = Case::new("killed");
    let (mut guard, mut stdin) = case.live(&["--delay", "2000"]);
    let steps = json!([{ "tool": "press_key", "keys": "cmd+s" }]);
    writeln!(stdin, "{}", batch(1, steps)).unwrap();
    until("the step", || case.received("press_key"));
    guard.kill().unwrap();
    guard.wait().unwrap();
    let log = case.logged("sent");
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!(log[0]["tool"], "press_key");
    assert_eq!(log[0]["arguments"]["keys"], "cmd+s");
    assert_eq!(log[0]["batch"], json!({ "id": 1, "step": 1 }));
}

#[cfg(unix)]
#[test]
fn nothing_runs_once_the_log_fails() {
    let case = Case::new("log_fails");
    let fifo = case.path("log.jsonl");
    assert!(Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap()
        .success());
    let (guard, mut stdin) = case.live(&[]);
    // Opening waits for the guard; closing again breaks the log.
    drop(std::fs::File::open(&fifo).unwrap());
    let press = json!([{ "tool": "press_key", "keys": "a" }]);
    for line in [batch(1, press.clone()), batch(2, press)] {
        if writeln!(stdin, "{line}").is_err() {
            break;
        }
    }
    drop(stdin);
    let replies = parse(&guard.wait_with_output().unwrap().stdout);
    assert!(is_error(&replies, 1));
    assert!(text(&replies, 1).contains("writing the log"), "{replies:?}");
    assert_eq!(case.arrived(), Vec::<Value>::new());
}

#[test]
fn a_cut_tree_never_hides_a_duplicate() {
    for cut in ["max_nodes", "max_depth"] {
        let case = Case::new(&format!("cut_{cut}"));
        let mut read = json!({ "tool": "get_ui_tree" });
        read[cut] = json!(6);
        let out = case.mcp(
            None,
            &[batch(
                1,
                json!([read, { "tool": "click", "find": "\"Clear\"" }]),
            )],
        );
        let replies = parse(&out.stdout);
        assert!(text(&replies, 1).contains("[e5] Button \"Clear\""));
        assert!(
            text(&replies, 1).contains("2 elements match"),
            "{replies:?}"
        );
        assert_eq!(case.clicked("record"), Vec::<Value>::new());
    }
}

#[test]
fn find_ignores_frames_unless_it_names_one() {
    let case = Case::new("frames");
    let out = case.mcp_with(
        &["--frames"],
        &[
            batch(
                1,
                json!([{ "tool": "click", "find": "30", "timeout_ms": 0 }]),
            ),
            batch(
                2,
                json!([{ "tool": "click", "find": "\"Clear\" @(10,60 5x5)" }]),
            ),
            batch(3, json!([{ "find": "actions=press" }])),
        ],
    );
    let replies = parse(&out.stdout);
    assert!(
        text(&replies, 1).contains("nothing matches \"30\""),
        "{replies:?}"
    );
    assert!(!is_error(&replies, 2), "{replies:?}");
    assert!(!is_error(&replies, 3), "{replies:?}");
    assert_eq!(case.clicked("record"), [json!("e6")]);
}

#[test]
fn no_action_follows_a_tree_read_past_the_batch_limit() {
    let case = Case::new("late_action");
    let steps = json!([{ "tool": "click", "find": "desc=\"7\"" }]);
    let out = case.mcp_with(
        &["--delay", "300"],
        &[call(
            1,
            "batch",
            json!({ "timeout_ms": 100, "steps": steps }),
        )],
    );
    let replies = parse(&out.stdout);
    assert!(is_error(&replies, 1));
    assert!(
        text(&replies, 1).contains("batch time limit"),
        "{replies:?}"
    );
    assert_eq!(case.sent_names("record"), ["get_ui_tree"]);
}

#[cfg(unix)]
#[test]
fn server_death_is_seen_while_its_pipes_stay_open() {
    let case = Case::new("orphan");
    let steps = json!([{ "tool": "start_session", "app": "TextEdit" }, { "tool": "click" }]);
    let mut command = Command::new(GUARD);
    command.args(["run", &steps.to_string(), "--log", &case.path("log.jsonl")]);
    command.args(case.fake("record", &["--quit-on", "click", "--orphan"]));
    let started = std::time::Instant::now();
    let out = feed(command, &[]);
    let took = started.elapsed();
    let printed = String::from_utf8_lossy(&out.stdout).into_owned();
    assert_eq!(out.status.code(), Some(1), "{printed}");
    assert!(printed.contains("2 click error"), "{printed}");
    assert!(
        printed.contains("cleanup end_session s1 error"),
        "{printed}"
    );
    assert!(took.as_secs() < 4, "{took:?}");
}

/// `run` with an `open` on PATH that fails for bundle ids and for `broken`.
#[cfg(target_os = "macos")]
fn run_open(case: &Case, args: &[&str], record: &str, extra: &[&str]) -> (Option<i32>, String) {
    use std::os::unix::fs::PermissionsExt as _;
    let script = format!(
        "#!/bin/sh\n[ \"$2\" = -a ] || exit 1\n[ \"$3\" != Broken ] || {{ echo no such app >&2; exit 1; }}\necho \"$@\" >>'{}'\n",
        case.path("opened")
    );
    std::fs::write(case.0.join("open"), script).unwrap();
    std::fs::set_permissions(case.0.join("open"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut command = Command::new(GUARD);
    command.args(args);
    command.args(["--log", &case.path(&format!("{record}.jsonl"))]);
    command.env("PATH", format!("{}:/usr/bin:/bin", case.0.display()));
    command.args(case.fake(record, extra));
    let out = feed(command, &[]);
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

#[cfg(target_os = "macos")]
#[test]
fn keep_open_opens_the_app_before_the_session() {
    let case = Case::new("kept");
    let opened = case.path("opened");
    let attached = ["--attached-if", opened.as_str()];
    let steps = r#"[{"tool":"start_session","app":"TextEdit","keep_open":true},{"tool":"click","find":"7"}]"#;
    let (code, printed) = run_open(&case, &["run", steps], "log", &attached);
    assert_eq!(code, Some(0), "{printed}");
    assert_eq!(
        std::fs::read_to_string(&opened).unwrap(),
        "-g -a TextEdit\n"
    );
    assert_eq!(
        case.sent("log")[0],
        ("start_session".to_string(), json!({ "app": "TextEdit" }))
    );
    assert!(printed.contains("cleanup end_session s1 ok"), "{printed}");
    assert_eq!(case.logged("allow")[0]["batch"]["keep_open"], true);

    // A replay keeps it open too, and opens nothing the policy denies.
    let log = case.path("log.jsonl");
    std::fs::remove_file(&opened).unwrap();
    let (code, printed) = run_open(&case, &["replay", &log], "again", &attached);
    assert_eq!(code, Some(0), "{printed}");
    assert_eq!(
        std::fs::read_to_string(&opened).unwrap(),
        "-g -a TextEdit\n"
    );
    std::fs::remove_file(&opened).unwrap();
    let policy = case.policy(r#"{"allow_apps": ["Safari"]}"#);
    let (code, printed) = run_open(
        &case,
        &["replay", &log, "--policy", &policy],
        "denied",
        &attached,
    );
    assert_eq!(code, Some(1), "{printed}");
    assert!(!Path::new(&opened).exists());

    let case = Case::new("not_kept");
    let steps = r#"[{"tool":"start_session","app":"TextEdit"}]"#;
    let (code, _) = run_open(&case, &["run", steps], "log", &[]);
    assert_eq!(code, Some(0));
    assert!(
        !case.0.join("opened").exists(),
        "only keep_open opens an app"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn keep_open_fails_loudly() {
    let run = |name: &str, step: Value| {
        let case = Case::new(name);
        let steps = json!([step]).to_string();
        let (code, printed) = run_open(&case, &["run", &steps], "log", &[]);
        assert_eq!(code, Some(1), "{name}: {printed}");
        (case, printed)
    };
    // The server started a copy of its own, which will quit with the session.
    let (case, printed) = run(
        "own_copy",
        json!({ "tool": "start_session", "app": "TextEdit", "keep_open": true }),
    );
    assert!(printed.contains("quits with its session"), "{printed}");
    assert!(printed.contains("cleanup end_session s1 ok"), "{printed}");
    assert_eq!(case.sent_names("log"), ["start_session", "end_session"]);

    let (case, printed) = run(
        "no_app",
        json!({ "tool": "start_session", "app": "Broken", "keep_open": true }),
    );
    assert!(printed.contains("no such app"), "{printed}");
    assert_eq!(case.arrived_in("log"), 0);
    assert_eq!(case.logged("stopped")[0]["tool"], "start_session");

    for (name, step) in [
        (
            "terminal",
            json!({ "tool": "start_session", "app": "Terminal", "keep_open": true }),
        ),
        (
            "path",
            json!({ "tool": "start_session", "app": "/tmp/X.app", "keep_open": true }),
        ),
        (
            "instance",
            json!({ "tool": "start_session", "app": "TextEdit", "new_instance": true, "keep_open": true }),
        ),
        (
            "window",
            json!({ "tool": "start_session", "active_window": false, "keep_open": true }),
        ),
        (
            "click",
            json!({ "tool": "click", "app": "TextEdit", "keep_open": true }),
        ),
        (
            "string",
            json!({ "tool": "start_session", "app": "TextEdit", "keep_open": "yes" }),
        ),
    ] {
        let (case, printed) = run(&format!("keep_{name}"), step);
        assert!(
            printed.starts_with("blocked by ocu-guard: step 1: "),
            "{printed}"
        );
        assert_eq!(case.arrived_in("log"), 0, "{name}");
        assert!(!case.0.join("opened").exists(), "{name} opened an app");
    }
}

impl Case {
    fn arrived_in(&self, record: &str) -> usize {
        self.sent_names(record).len()
    }
}

#[test]
fn malformed_batches_are_refused_for_their_own_reason() {
    let press = json!({ "tool": "press_key", "keys": "a" });
    let click = json!({ "tool": "click", "element": "e3" });
    let steps = |list: Value| json!({ "steps": list });
    let cases = [
        (
            steps(json!([{ "tool": "get_ui_tree" }, click])),
            "stale after step 1",
        ),
        (
            steps(json!([{ "tool": "press_key", "keys": "a", "ui_tree": true }, click])),
            "stale after step 1",
        ),
        (
            steps(json!([{ "tool": "click", "find": "7", "gone": true }])),
            "gone works only",
        ),
        (
            steps(json!([{ "find": "7", "timeout_ms": 30001 }])),
            "integer up to 30000",
        ),
        (
            steps(json!([{ "tool": "click", "optional": true }])),
            "need find",
        ),
        (steps(json!([{ "find": "\u{200B} " }])), "non-empty"),
        (steps(json!([])), "1 to 50 steps"),
        (steps(json!(vec![press.clone(); 51])), "1 to 50 steps"),
        (
            json!({ "steps": [press], "timeout_ms": 99 }),
            "from 100 to 120000",
        ),
        (
            json!({ "steps": [press], "timeout_ms": 120001 }),
            "from 100 to 120000",
        ),
    ];
    let case = Case::new("malformed");
    let lines: Vec<String> = cases
        .iter()
        .enumerate()
        .map(|(i, (arguments, _))| call(i as u64, "batch", arguments.clone()))
        .collect();
    let replies = parse(&case.mcp(None, &lines).stdout);
    for (i, (_, reason)) in cases.iter().enumerate() {
        let i = i as u64;
        assert!(blocked(&replies, i), "{i}: {replies:?}");
        assert!(text(&replies, i).contains(reason), "{}", text(&replies, i));
    }
    assert_eq!(case.arrived(), Vec::<Value>::new());
}

#[test]
fn a_find_reads_its_own_window_afresh() {
    let find = json!({ "tool": "click", "find": "desc=\"7\"", "window_id": 2 });
    let case = Case::new("windows");
    case.mcp(
        None,
        &[batch(
            1,
            json!([{ "tool": "get_ui_tree", "window_id": 1 }, find]),
        )],
    );
    let windows: Vec<Value> = case
        .sent("record")
        .into_iter()
        .map(|(_, a)| a["window_id"].clone())
        .collect();
    assert_eq!(windows, [1, 2, 2]);

    // ui_tree:true renumbers the elements, so the tree read before is void.
    let case = Case::new("renumbered");
    let shot = json!({ "tool": "screenshot", "ui_tree": true });
    let steps = json!([{ "find": "Equals" }, shot, { "tool": "click", "find": "Equals" }]);
    case.mcp(None, &[batch(1, steps)]);
    assert_eq!(
        case.sent_names("record"),
        ["get_ui_tree", "screenshot", "get_ui_tree", "click"]
    );
}

#[test]
fn an_ended_session_is_neither_reused_nor_ended_again() {
    let case = Case::new("ended");
    let steps = json!([
        { "tool": "start_session", "app": "TextEdit" },
        { "tool": "end_session" },
        { "tool": "press_key", "keys": "a" },
    ]);
    let mut command = Command::new(GUARD);
    command.args(["run", &steps.to_string(), "--log", &case.path("log.jsonl")]);
    command.args(case.fake("record", &[]));
    feed(command, &[]);
    assert_eq!(
        case.sent_names("record"),
        ["start_session", "end_session", "press_key"]
    );
    assert_eq!(case.sent("record")[2].1.get("session_id"), None);
}

#[test]
fn long_results_are_cut() {
    let case = Case::new("long");
    let out = case.mcp_with(
        &["--rows", "2000"],
        &[
            batch(1, json!([{ "find": "row " }])),
            batch(2, json!([{ "tool": "get_ui_tree" }])),
        ],
    );
    let replies = parse(&out.stdout);
    let found = text(&replies, 1);
    assert_eq!(found.matches("Row \"").count(), 20);
    assert!(found.contains("\n… 1980 more\n"), "{found}");
    let tree = text(&replies, 2);
    assert!(tree.contains(" more chars)"));
    assert!((20_000..20_200).contains(&tree.chars().count()));
}

#[cfg(unix)]
#[test]
fn an_existing_log_becomes_private() {
    use std::os::unix::fs::PermissionsExt as _;
    let case = Case::new("log_mode");
    let log = case.0.join("log.jsonl");
    std::fs::write(&log, "").unwrap();
    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();
    case.mcp(None, &[list()]);
    let mode = std::fs::metadata(&log).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}

/// The calculator fixture with its readout showing `7`, like the button.
fn calc7(case: &Case) -> String {
    let tree = include_str!("fixtures/calc-tree.txt").replace("\u{200e}0.5", "\u{200e}7");
    std::fs::write(case.0.join("calc7"), tree).unwrap();
    case.path("calc7")
}

#[test]
fn an_action_takes_the_button_and_a_read_the_readout() {
    let case = Case::new("roles");
    let tree = calc7(&case);
    let out = case.mcp_with(
        &["--tree", &tree],
        &[batch(
            1,
            json!([{ "find": "7" }, { "tool": "click", "find": "7" }]),
        )],
    );
    let replies = parse(&out.stdout);
    assert!(!is_error(&replies, 1), "{replies:?}");
    let text = text(&replies, 1);
    assert!(text.contains("[e4] StaticText"), "{text}");
    assert!(!text.contains("1 find ok Nms [e9]"), "{text}");
    assert_eq!(case.clicked("record"), [json!("e9")]);
}

/// `ocu-guard mcp` as the app bundle runs it.
fn bundled(case: &Case, extra: &[&str], lines: &[String]) -> Output {
    let mut command = Command::new(GUARD);
    command.env("OCU_BUNDLE", "1");
    command.env("TANDEM_SUPPORT_DIR", case.path("as"));
    command.args(["mcp", "--log", &case.path("log.jsonl")]);
    command.args(extra);
    feed(command, lines)
}

#[cfg(unix)]
#[test]
fn the_bundle_serves_one_tool() {
    let case = Case::new("bundle");
    let init =
        json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {} }).to_string();
    let out = bundled(
        &case,
        &[],
        &[
            init,
            list(),
            call(1, "click", json!({ "session_id": "s1" })),
            call(2, "batch", json!({ "steps": [] })),
        ],
    );
    assert!(out.status.success());
    let replies = parse(&out.stdout);
    assert_eq!(listed(&replies), ["tandem_do"]);
    for id in [1, 2] {
        assert!(is_error(&replies, id), "{replies:?}");
        assert!(
            text(&replies, id).starts_with("unknown tool"),
            "{replies:?}"
        );
    }
    assert!(!case.0.join("as").exists(), "no agent is needed to refuse");

    let case = Case::new("bundle_dev");
    let mut dev = vec!["--dev".to_string()];
    dev.extend(case.fake("record", &[]));
    let dev: Vec<&str> = dev.iter().map(String::as_str).collect();
    let replies = parse(&bundled(&case, &dev, &[list()]).stdout);
    assert_eq!(listed(&replies).len(), 27);
    assert!(listed(&replies).contains(&"batch"));
}

/// An agent `do` started, told to quit when the test ends.
#[cfg(unix)]
struct Quit(PathBuf);

#[cfg(unix)]
impl Drop for Quit {
    fn drop(&mut self) {
        use std::io::Read as _;
        if let Ok(mut stream) = std::os::unix::net::UnixStream::connect(&self.0) {
            // Nothing is left to do when the agent is already leaving.
            let _ = writeln!(stream, r#"{{"t":"quit"}}"#);
            let _ = stream.read_to_end(&mut Vec::new());
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn do_starts_the_agent_and_a_command_on_path_is_no_app() {
    let case = Case::new("do");
    let dir = case.path("as");
    let _quit = Quit(case.0.join("as/control.sock"));
    let run = |args: &[&str], tail: &[String]| {
        let mut command = Command::new(GUARD);
        command.env("TANDEM_SUPPORT_DIR", &dir);
        command.arg("do").args(args).args(tail);
        command.output().unwrap()
    };
    let mut fake = case.fake("record", &[]);
    fake.splice(0..0, ["--log".to_string(), case.path("log.jsonl")]);
    let first = run(&["open \"ls\""], &fake);
    let said = String::from_utf8_lossy(&first.stdout).into_owned();
    assert_eq!(first.status.code(), Some(1), "{said}");
    assert!(said.contains("no app named \"ls\""), "{said}");
    // The second goes to the same agent.
    let second = run(&["open \"python3\""], &[]);
    assert!(String::from_utf8_lossy(&second.stdout).contains("no app named \"python3\""));
    assert!(!case.0.join("record").exists(), "the engine was started");
    let third = run(&["open \"ls\""], &fake);
    assert_eq!(third.status.code(), Some(2), "its policy would be ignored");

    use std::os::unix::fs::PermissionsExt as _;
    let mode = |file: &str| {
        std::fs::metadata(Path::new(&dir).join(file))
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!((mode(""), mode("control.sock")), (0o700, 0o600));
}

#[test]
fn tandem_is_never_driven_and_a_launch_may_return_early() {
    let out = starts(
        "tandem",
        Some(r#"{"deny_apps": []}"#),
        &[
            json!({ "app": "Tandem" }),
            json!({ "app": "/Applications/Tandem.app" }),
            json!({ "app": "dev.tandem.Tandem" }),
            json!({ "app": "TextEdit", "wait": false }),
        ],
    );
    assert_eq!(out, [true, true, true, false]);
}
