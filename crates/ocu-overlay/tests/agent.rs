use std::path::Path;
use std::process::Command;

use ocu_overlay::grammar::{compile, Check, Compiled, Line, LineStream, Lines, Target};
use serde_json::{json, Value};

/// A compiled line as JSON: its steps (then its value check), or its control.
fn rendered(line: Line) -> Vec<Value> {
    let target = |t: Option<Target>| match t {
        None => Value::Null,
        Some(Target::Handle(h)) => json!(h),
        Some(Target::Text { text, .. }) => json!(text),
    };
    match line.compiled {
        Compiled::Steps { mut steps, check } => {
            match check {
                Some(Check::Is(v)) => steps.push(json!({"is": v})),
                Some(Check::Has(v)) => steps.push(json!({"has": v})),
                None => {}
            }
            steps
        }
        Compiled::Say(t) => vec![json!({"say": t})],
        Compiled::Ask(t) => vec![json!({"ask": t})],
        Compiled::Note(t) => vec![json!({"note": t})],
        Compiled::Done(t) => vec![json!({"done": t})],
        Compiled::Look(t) => vec![json!({"look": target(t)})],
        Compiled::Shortcut { name, input } => vec![json!({"shortcut": name, "input": input})],
    }
}

fn json_of(lines: Lines) -> Vec<Value> {
    lines
        .into_iter()
        .flat_map(|l| match l {
            Ok(line) => rendered(line),
            Err(e) => vec![json!({"error": e})],
        })
        .collect()
}

fn run(program: &str) -> Vec<Value> {
    let mut stream = LineStream::default();
    let mut lines = stream.feed(program);
    lines.extend(stream.finish(false));
    json_of(lines)
}

fn click(find: &str) -> Value {
    json!({"tool": "click", "find": find})
}

fn press(keys: &str) -> Value {
    json!({"tool": "press_key", "keys": keys})
}

fn typing(text: &str) -> Value {
    json!({"tool": "type_text", "text": text})
}

/// "a op b" in Calculator, ending with the check of the readout.
fn sum(a: &[&str], op: &str, b: &[&str], answer: &str) -> (String, Vec<Value>) {
    let keys: Vec<&str> = [&["All Clear"], a, &[op], b, &["Equals"]].concat();
    let mut program: String = keys.iter().map(|k| format!("click \"{k}\"\n")).collect();
    program.push_str(&format!("expect e4 = \"{answer}\"\ndone \"{answer}\"\n"));
    let mut steps: Vec<Value> = keys.iter().map(|k| click(k)).collect();
    steps.extend([
        json!({"element": "e4"}),
        json!({"is": answer}),
        json!({"done": answer}),
    ]);
    (program, steps)
}

#[test]
fn utterances_compile_to_batch_steps() {
    let sums = [
        sum(&["7"], "Add", &["7"], "14"),
        sum(&["1"], "Add", &["1"], "2"),
        sum(&["1", "1"], "Add", &["1"], "12"),
    ];
    let rows: Vec<(&str, Vec<Value>)> = vec![
        // TextEdit: set and type.
        (
            "open \"TextEdit\"\nset textarea \"First Text View\" \"Dear Ann,\"\nexpect textarea \"First Text View\" ~ \"Ann\"",
            vec![
                json!({"tool": "start_session", "app": "TextEdit"}),
                json!({"tool": "set_value", "find": "First Text View", "role": "textarea", "value": "Dear Ann,"}),
                json!({"find": "First Text View", "role": "textarea"}),
                json!({"has": "Ann"}),
            ],
        ),
        (
            "open \"TextEdit\"\nclick button \"New Document\"\ntype \"hello world\"\npress cmd+s\nwait \"Save\" 3000 ms",
            vec![
                json!({"tool": "start_session", "app": "TextEdit"}),
                json!({"tool": "click", "find": "New Document", "role": "button"}),
                typing("hello world"),
                press("cmd+s"),
                json!({"find": "Save", "timeout_ms": 3000}),
            ],
        ),
        (
            "type \"ann@example.com\" into field \"To\"",
            vec![
                json!({"tool": "element_action", "find": "To", "role": "field", "action": "focus"}),
                typing("ann@example.com"),
            ],
        ),
        (
            "type \"x\" into e7",
            vec![
                json!({"tool": "element_action", "element": "e7", "action": "focus"}),
                typing("x"),
            ],
        ),
        ("set e7 \"ann\"", vec![json!({"tool": "set_value", "element": "e7", "value": "ann"})]),
        ("set e7 \"\"", vec![json!({"tool": "set_value", "element": "e7", "value": ""})]),
        (
            r#"type "she said \"hi\"\nbye""#,
            vec![typing("she said \"hi\"\nbye")],
        ),
        // Clicks.
        ("click e12", vec![json!({"tool": "click", "element": "e12"})]),
        ("click [e12]", vec![json!({"tool": "click", "element": "e12"})]),
        ("click \"Send\"", vec![click("Send")]),
        ("double \"notes.txt\"", vec![json!({"tool": "click", "find": "notes.txt", "count": 2})]),
        ("right e3", vec![json!({"tool": "click", "element": "e3", "button": "right"})]),
        // Scroll, both directions and sideways.
        ("scroll down", vec![json!({"tool": "scroll", "dx": 0, "dy": 400})]),
        ("scroll up", vec![json!({"tool": "scroll", "dx": 0, "dy": -400})]),
        ("scroll down 3", vec![json!({"tool": "scroll", "dx": 0, "dy": 1200})]),
        ("scroll up 2 in e40", vec![json!({"tool": "scroll", "element": "e40", "dx": 0, "dy": -800})]),
        ("scroll down in list \"Inbox\"", vec![json!({"tool": "scroll", "find": "Inbox", "role": "list", "dx": 0, "dy": 400})]),
        ("scroll left", vec![json!({"tool": "scroll", "dx": -400, "dy": 0})]),
        ("scroll right 2", vec![json!({"tool": "scroll", "dx": 800, "dy": 0})]),
        // Chords.
        ("press cmd+shift+t return", vec![press("cmd+shift+t return")]),
        ("press Command+A cmd+c", vec![press("cmd+a cmd+c")]),
        ("press ctrl+alt+delete", vec![press("control+option+backspace")]),
        ("press backspace del esc enter", vec![press("backspace delete escape return")]),
        ("press cmd++ cmd+minus", vec![press("cmd+= cmd+-")]),
        ("press cmd + w", vec![press("cmd+w")]),
        ("press ⌘+pgdn arrowup f5", vec![press("cmd+pagedown up f5")]),
        ("press back", vec![press("back")]),
        ("press volumeup rightcmd+q", vec![press("volume_up cmd+q")]),
        // Waits.
        ("wait \"Loading\" gone 5000 ms", vec![json!({"find": "Loading", "gone": true, "timeout_ms": 5000})]),
        ("wait \"Spinner\" gone", vec![json!({"find": "Spinner", "gone": true})]),
        ("wait button \"OK\" 250ms", vec![json!({"find": "OK", "role": "button", "timeout_ms": 250})]),
        ("wait e9", vec![json!({"element": "e9"})]),
        ("wait e4 2000", vec![json!({"element": "e4", "timeout_ms": 2000})]),
        // Expect and read.
        ("expect \"Saved\"", vec![json!({"find": "Saved"})]),
        ("expect e4 = \"8\"", vec![json!({"element": "e4"}), json!({"is": "8"})]),
        ("expect e4=\"8\"", vec![json!({"element": "e4"}), json!({"is": "8"})]),
        ("expect text \"Status\" ~ \"Sent\"", vec![json!({"find": "Status", "role": "text"}), json!({"has": "Sent"})]),
        ("read e4", vec![json!({"element": "e4"})]),
        ("read \"Total\"", vec![json!({"find": "Total"})]),
        // Optional lines.
        ("? click \"Not Now\"", vec![json!({"tool": "click", "find": "Not Now", "optional": true})]),
        ("?click button \"Allow\"", vec![json!({"tool": "click", "find": "Allow", "role": "button", "optional": true})]),
        ("? wait \"Welcome\" gone", vec![json!({"find": "Welcome", "gone": true, "optional": true})]),
        (
            "? type \"no\" into \"Coupon\"",
            vec![
                json!({"tool": "element_action", "find": "Coupon", "action": "focus", "optional": true}),
                typing("no"),
            ],
        ),
        // Dropdowns.
        ("select \"Large\" in popup \"Size\"", vec![json!({"tool": "set_value", "find": "Size", "role": "popup", "value": "Large"})]),
        ("select \"PDF\" in e8", vec![json!({"tool": "set_value", "element": "e8", "value": "PDF"})]),
        // Open.
        ("open \"Calculator\"", vec![json!({"tool": "start_session", "app": "Calculator"})]),
        ("open \"com.apple.Preferences\" on ios", vec![json!({"tool": "ios_simulator_start_session", "app": "com.apple.Preferences"})]),
        ("open \"com.android.settings\" on android", vec![json!({"tool": "android_emulator_start_session", "app": "com.android.settings"})]),
        ("open \"com.android.chrome\" on phone", vec![json!({"tool": "phone_start_session", "app": "com.android.chrome"})]),
        // Control.
        ("say \"Opening it now\"", vec![json!({"say": "Opening it now"})]),
        ("ask \"Which Ann?\"", vec![json!({"ask": "Which Ann?"})]),
        ("note \"invoice 42 is unpaid\"", vec![json!({"note": "invoice 42 is unpaid"})]),
        ("done", vec![json!({"done": null})]),
        ("look", vec![json!({"look": null})]),
        ("look e6", vec![json!({"look": "e6"})]),
        ("shortcut \"Resize\" \"a.png\"", vec![json!({"shortcut": "Resize", "input": "a.png"})]),
        // What models wrap around lines.
        ("```text\n- click e1\n2. click e2\n`click e3`\n> click(\"OK\")\n```",
         vec![
            json!({"tool": "click", "element": "e1"}),
            json!({"tool": "click", "element": "e2"}),
            json!({"tool": "click", "element": "e3"}),
            click("OK"),
        ]),
        ("click “Don’t Save”", vec![click("Don’t Save")]),
    ];
    let mut table: Vec<(String, Vec<Value>)> = sums.into();
    table.extend(rows.into_iter().map(|(p, s)| (p.to_string(), s)));
    assert_eq!(table.len(), 61);
    let wrong: Vec<String> = table
        .iter()
        .filter(|(program, want)| run(program) != *want)
        .map(|(program, want)| format!("{program:?}\n  want {want:?}\n  got  {:?}", run(program)))
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn a_rejected_line_stops_the_reply() {
    assert_eq!(
        run("tap 7\nclick e1\n"),
        [json!({"error": "line 1: unknown verb tap; use click"})]
    );
    assert_eq!(
        run("click e1\n\ntap \"7\"\nclick e2"),
        [
            json!({"tool": "click", "element": "e1"}),
            json!({"error": "line 3: unknown verb tap; use click"}),
        ]
    );
    for (line, reason) in [
        ("frobnicate e1", "unknown verb frobnicate"),
        (
            "click 7",
            "click needs a target: e12, \"name\" or role \"name\"",
        ),
        ("click the \"7\"", "click unknown role the"),
        ("click big \"7\"", "click unknown role big"),
        ("click \"7", "click unclosed quote"),
        ("click \"\"", "click empty target"),
        ("click \"a\" \"b\"", "click unexpected \"b\""),
        ("press cmd+banana", "unknown key cmd+banana"),
        ("press fn+f", "unknown key fn+f"),
        ("press a+b", "a+b names more than one key"),
        ("scroll sideways", "scroll needs up, down, left or right"),
        ("scroll down 400", "scroll count must be 1 to 20"),
        ("wait e1 60000 ms", "wait is at most 30000 ms"),
        ("? press escape", "? needs a target; press has none"),
        ("? done", "? needs a target; done has none"),
    ] {
        assert_eq!(compile(line), Err(reason.to_string()), "{line}");
    }
}

#[test]
fn prose_lines_are_ignored() {
    assert_eq!(
        run("I'll add the numbers.\nClick the Add button to sum.\nDone! The result is 8.\n# note\nTap on it\nclick e1"),
        [json!({"tool": "click", "element": "e1"})]
    );
}

#[test]
fn a_cut_last_line_is_dropped() {
    let mut stream = LineStream::default();
    let first = json_of(stream.feed("click e1\nset e2 \"640\""));
    assert_eq!(first, [json!({"tool": "click", "element": "e1"})]);
    assert_eq!(stream.finish(true), []);

    let mut whole = LineStream::default();
    whole.feed("set e2 \"640\"");
    assert_eq!(whole.finish(false).len(), 1);
}

#[test]
fn a_repeated_chunk_runs_once() {
    let mut stream = LineStream::default();
    let mut lines = Vec::new();
    for (at, chunk) in [
        (0, "click \"1\"\ncli"),
        (0, "click \"1\"\ncli"), // redelivered
        (18, "dd\"\n"),          // ahead of its turn
        (13, "ck \"A"),
    ] {
        lines.extend(stream.feed_at(at, chunk));
    }
    // A retried turn sends the whole reply again, then more of it.
    lines.extend(stream.feed_at(0, "click \"1\"\nclick \"Add\"\nclick e1\n"));
    lines.extend(stream.finish(false));
    assert_eq!(
        json_of(lines),
        [
            click("1"),
            click("Add"),
            json!({"tool": "click", "element": "e1"}),
        ]
    );
}

#[test]
fn a_line_meant_twice_runs_twice() {
    let mut stream = LineStream::default();
    let mut lines = stream.feed("click \"1\"\n");
    lines.extend(stream.feed("click \"1\"\n"));
    assert_eq!(json_of(lines), [click("1"), click("1")]);
}

#[test]
fn a_reply_that_changes_or_loses_text_stops() {
    let mut stream = LineStream::default();
    stream.feed_at(0, "click e1\n");
    assert_eq!(
        json_of(stream.feed_at(0, "click e9\n")),
        [json!({"error": "the reply changed text it had already sent"})]
    );
    assert_eq!(stream.feed("click e2\n"), []);

    let mut gap = LineStream::default();
    gap.feed_at(0, "click e1");
    gap.feed_at(20, "\n");
    assert_eq!(
        json_of(gap.finish(false)),
        [json!({"error": "a piece of the reply never arrived"})]
    );
}

#[test]
fn checks_read_past_invisible_marks() {
    assert!(Check::Is("8".into()).passes("\u{200e}8\u{200e}"));
    assert!(!Check::Is("8".into()).passes("18"));
    assert!(Check::Has("8".into()).passes("18"));
    assert!(!Check::Has("9".into()).passes("18"));
}

/// The steps are what the guard's real batch parser and executor accept.
#[test]
fn the_guard_runs_the_steps() {
    let steps: Vec<Value> = run("click button \"7\"\nwait \"Equals\"\nclick \"Equals\"\n");
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("grammar_steps");
    std::fs::create_dir_all(&dir).unwrap();
    let guard = env!("CARGO_BIN_EXE_ocu-guard");
    let fake = Path::new(guard)
        .with_file_name("examples")
        .join(format!("fake_mcp{}", std::env::consts::EXE_SUFFIX));
    let out = Command::new(guard)
        .args(["run", &Value::Array(steps).to_string(), "--log"])
        .arg(dir.join("log.jsonl"))
        .arg("--")
        .arg(fake)
        .arg(dir.join("record"))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}");
    for line in ["1 click ok", "2 find ok", "3 click ok"] {
        assert!(text.contains(line), "{text}");
    }
}
