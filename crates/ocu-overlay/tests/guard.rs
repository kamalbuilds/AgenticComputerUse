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
        android_emulator_start_session"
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
    assert_eq!(names.len(), 23);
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
    assert_eq!(listed(&parse(&out.stdout)).len(), 26);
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
