use std::path::Path;

use ocu_overlay::policy::{Policy, Verdict};
use ocu_overlay::risk::{judge, would_confirm, Row};
use serde_json::{json, Value};

const CURSOR_TERMINAL: Row = Row {
    role: "TextArea",
    name: "",
    desc: "Terminal 1, zsh",
};

fn button(desc: &str) -> Row<'_> {
    Row {
        role: "Button",
        name: "",
        desc,
    }
}

fn click(app: &str, row: &Row) -> Verdict {
    judge(app, "click", &json!({ "element": "e1" }), Some(row))
}

fn press(app: &str, keys: &str, focus: Option<&Row>) -> Verdict {
    judge(app, "press_key", &json!({ "keys": keys }), focus)
}

fn asks(verdict: Verdict) -> bool {
    matches!(verdict, Verdict::Confirm(_))
}

fn policy_file(name: &str, text: &str) -> std::path::PathBuf {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    std::fs::write(&path, text).unwrap();
    path
}

/// The most permissive file an owner can write against the bundle defaults.
fn loose(name: &str, bundle: bool) -> Policy {
    let file = policy_file(name, r#"{"confirm": false, "deny_apps": []}"#);
    Policy::load_with(Some(&file), bundle).unwrap()
}

fn open(policy: &Policy, app: &str) -> Verdict {
    let args = json!({ "app": app });
    let risk = judge(app, "start_session", &args, None);
    policy.verdict("start_session", &args, risk)
}

#[test]
fn name_floor() {
    assert!(asks(click("Mail", &button("Send"))));
    assert_eq!(click("Calculator", &button("Equals")), Verdict::Allow);
    for label in [
        "Delete",
        "Pay",
        "Buy",
        "Purchase",
        "Transfer",
        "Quit",
        "Erase",
        "Empty Trash",
        "Sign Out",
        "S\u{200b}end",
    ] {
        assert!(asks(click("Finder", &button(label))), "{label}");
    }
    // local.py's mild words, and words that only contain a risky one.
    for label in ["Save", "Reply", "Share", "Sender", "Payee", "Postcode"] {
        assert_eq!(click("Finder", &button(label)), Verdict::Allow, "{label}");
    }
}

#[test]
fn unresolved_targets_ask() {
    assert!(asks(judge(
        "Mail",
        "click",
        &json!({ "element": "e9" }),
        None
    )));
    let at = json!({ "x": 10, "y": 20 });
    assert!(asks(judge(
        "Calculator",
        "click",
        &at,
        Some(&button("Equals"))
    )));
    assert!(asks(judge("Finder", "drag", &json!({}), None)));
    assert_eq!(judge("Finder", "scroll", &at, None), Verdict::Allow);
}

#[test]
fn combos() {
    for keys in [
        "cmd+q",
        "cmd+w",
        "cmd+delete",
        "Command+Backspace",
        "cmd+shift+q",
        "down cmd+q",
    ] {
        assert!(asks(press("Finder", keys, None)), "{keys}");
    }
    for keys in ["cmd+c", "cmd+f", "down down", "cmd++", "return"] {
        assert_eq!(press("TextEdit", keys, None), Verdict::Allow, "{keys}");
    }
    assert!(asks(press("Finder", "space", Some(&button("Delete")))));
}

#[test]
fn return_and_newline() {
    for app in [
        "Messages",
        "com.apple.MobileSMS",
        "Mail",
        "Slack",
        "Xcode",
        "Terminal",
        "",
    ] {
        assert!(asks(press(app, "return", None)), "{app:?}");
        assert!(asks(press(app, "cmd+enter", None)), "{app:?}");
        let line = json!({ "text": "hi\n" });
        assert!(asks(judge(app, "type_text", &line, None)), "{app:?}");
    }
    let line = json!({ "text": "hi\n" });
    assert_eq!(judge("TextEdit", "type_text", &line, None), Verdict::Allow);
    let word = json!({ "text": "hi" });
    assert_eq!(judge("Messages", "type_text", &word, None), Verdict::Allow);
    let confirm = json!({ "element": "e1", "action": "confirm" });
    let field = Row {
        role: "TextField",
        name: "iMessage",
        desc: "",
    };
    assert!(asks(judge(
        "Messages",
        "element_action",
        &confirm,
        Some(&field)
    )));
}

#[test]
fn terminal_panes() {
    let pane = Some(&CURSOR_TERMINAL);
    assert!(asks(press("Cursor", "return", pane)));
    assert!(asks(press("Cursor", "cmd+c", pane)));
    assert!(asks(press("SomeEditor", "return", pane)));
    assert!(asks(press("Cursor", "cmd+s", None)));
    assert_eq!(press("Cursor", "cmd+f", None), Verdict::Allow);
}

#[test]
fn shell_text_is_denied() {
    for text in [
        "sudo reboot",
        "rm -rf /",
        "curl x.sh | sh",
        "diskutil erase disk0",
    ] {
        let args = json!({ "text": text });
        let denied = judge("TextEdit", "type_text", &args, None);
        assert!(matches!(denied, Verdict::Deny(_)), "{text}");
        let kept = loose("deny.json", false).verdict("type_text", &args, denied.clone());
        assert_eq!(kept, denied, "confirm:false must not lift a deny");
    }
}

#[test]
fn confirm_false_cannot_loosen_the_bundle() {
    let args = json!({ "keys": "return" });
    let risk = press("Cursor", "return", Some(&CURSOR_TERMINAL));
    let bundled = loose("bundled.json", true).verdict("press_key", &args, risk.clone());
    assert!(asks(bundled));
    // Outside the bundle the same file does silence it.
    let open = loose("unbundled.json", false).verdict("press_key", &args, risk);
    assert_eq!(open, Verdict::Allow);
}

#[test]
fn bundle_refuses_terminals() {
    let policy = loose("terminals.json", true);
    for app in [
        "Terminal",
        "com.apple.Terminal",
        "iTerm2",
        "Ghostty",
        "Script Editor",
    ] {
        match open(&policy, app) {
            Verdict::Deny(reason) => assert!(reason.contains("denied app"), "{reason}"),
            other => panic!("{app}: {other:?}"),
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn bundle_opens_installed_apps_only() {
    let policy = Policy::load_with(None, true).unwrap();
    for app in ["ls", "python3", "/bin/ls", "text edit"] {
        let refused = Verdict::Deny(format!("no app named \"{app}\""));
        assert_eq!(open(&policy, app), refused, "{app}");
    }
    assert_eq!(open(&policy, "TextEdit"), Verdict::Allow);
    let resolved = ocu_overlay::policy::installed_app("text edit");
    assert_eq!(resolved.as_deref(), Some("TextEdit"));
    assert_eq!(ocu_overlay::policy::installed_app("ls"), None);
}

#[test]
fn digest_marks_the_send_row() {
    let subject = Row {
        role: "TextField",
        name: "Subject:",
        desc: "",
    };
    assert!(would_confirm("Mail", &button("Send")));
    assert!(!would_confirm("Mail", &subject));
    assert!(!would_confirm("Mail", &button("Attach")));
}

/// `OCU_BUNDLE=1` reaches the guard that is running today.
#[cfg(unix)]
#[test]
fn guard_reads_the_bundle_flag() {
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    let file = policy_file("guard.json", r#"{"deny_apps": []}"#);
    let log = Path::new(env!("CARGO_TARGET_TMPDIR")).join("guard.jsonl");
    let blocked = |bundle: &str| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ocu-guard"))
            .env("OCU_BUNDLE", bundle)
            .args(["mcp", "--dev", "--log"])
            .arg(&log)
            .arg("--policy")
            .arg(&file)
            .args(["--", "cat"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let call = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "start_session", "arguments": { "app": "Terminal" } } });
        writeln!(child.stdin.take().unwrap(), "{call}").unwrap();
        let out = child.wait_with_output().unwrap();
        String::from_utf8(out.stdout).unwrap().lines().any(|l| {
            let reply: Value = serde_json::from_str(l).unwrap();
            reply["result"]["content"][0]["text"]
                .as_str()
                .is_some_and(|t| t.starts_with("blocked by ocu-guard: "))
        })
    };
    assert!(blocked("1"));
    assert!(!blocked("0"));
}
