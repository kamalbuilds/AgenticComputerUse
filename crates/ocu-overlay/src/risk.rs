//! The risk judge: whether one call runs, asks the user first, or is refused.
//! Words and rules only, no model.
//!
//! Portions derived from Freefall (MIT, Copyright (c) 2026 Freefall contributors), src/freefall/safety/gate.py at dc2e9f4. See third_party/freefall/LICENSE.
//! Portions derived from Freefall (MIT, Copyright (c) 2026 Freefall contributors), src/freefall/decide/local.py at dc2e9f4. See third_party/freefall/LICENSE.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Value};

use crate::policy::{normalize, Verdict, TERMINALS};

static DENY_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)(rm\s+-[a-z]*r[a-z]*f|rm\s+-[a-z]*f[a-z]*r|\bsudo\b|\bmkfs\b|\bdd\s+if=|:\(\)\s*\{|",
        r"curl[^|]*\|\s*(ba|z)?sh|wget[^|]*\|\s*(ba|z)?sh|\bdiskutil\s+erase|csrutil\s+disable)",
    ))
    .expect("DENY_TEXT")
});

// local.py's MILD words are not listed: Freefall scores them below its confirm
// threshold. Only `quit`, one of them, is added here as part of the name floor.
static RISKY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\b(send|sent|delete|remove|erase|trash|buy|purchase|pay|payment|checkout|order|",
        r"transfer|wire|publish|post|tweet|submit|confirm|unsubscribe|uninstall|format|",
        r"sudo|rm\s+-rf|drop\s+table|reset|sign\s*out|log\s*out|empty\s+trash|permanently|quit)\b",
    ))
    .expect("RISKY")
});

/// cmd+w is ours; the rest are Freefall's.
const CONFIRM_COMBOS: &[&[&str]] = &[
    &["cmd", "delete"],
    &["cmd", "q"],
    &["cmd", "w"],
    &["cmd", "option", "escape"],
    &["cmd", "control", "q"],
];
const SAFE_KEYS: &[&str] = &[
    "up", "down", "left", "right", "tab", "escape", "pageup", "pagedown", "home", "end", "space",
];
/// Navigation, clipboard and view combos that cannot send, delete or buy.
const SAFE_COMBOS: &[&[&str]] = &[
    &["cmd", "l"],
    &["cmd", "t"],
    &["cmd", "f"],
    &["cmd", "c"],
    &["cmd", "a"],
    &["cmd", "z"],
    &["cmd", "space"],
    &["cmd", "tab"],
    &["cmd", "shift", "t"],
    &["cmd", "r"],
    &["cmd", "["],
    &["cmd", "]"],
    &["cmd", "="],
    &["cmd", "-"],
    &["shift", "tab"],
    &["cmd", "shift", "tab"],
    &["control", "tab"],
];

/// Apps where return sends: names and bundle ids, normalized.
const SEND_APPS: &[&str] = &[
    "messages",
    "comapplemobilesms",
    "mail",
    "comapplemail",
    "slack",
    "comtinyspeckslackmacgap",
    "discord",
    "comhncdiscord",
    "whatsapp",
    "netwhatsappwhatsapp",
    "comwhatsapp",
    "telegram",
    "rukeepcodertelegram",
    "signal",
    "orgwhisperssystemssignaldesktop",
    "microsoftteams",
    "commicrosoftteams2",
    "microsoftoutlook",
    "commicrosoftoutlook",
    "messenger",
    "skype",
    "spark",
    "comreaddlesparkdesktop",
    "superhuman",
    "comgoogleandroidgm",
    "comgoogleandroidappsmessaging",
];

/// Apps with a terminal inside, matched whole.
const IDES: &[&str] = &[
    "xcode",
    "comappledtxcode",
    "cursor",
    "comtodesktop230313mzl4w4u92",
    "zed",
    "devzedzed",
    "code",
    "commicrosoftvscode",
    "vscodium",
    "windsurf",
    "rider",
];
/// The same, matched by how the name starts (editions add a suffix).
const IDE_PREFIXES: &[&str] = &[
    "visualstudiocode",
    "androidstudio",
    "comgoogleandroidstudio",
    "comjetbrains",
    "intellij",
    "pycharm",
    "webstorm",
    "goland",
    "clion",
    "phpstorm",
    "rubymine",
    "rustrover",
    "datagrip",
];

/// The element a call acts on: the one clicked, or for keys and typing the
/// focused one.
#[derive(Clone, Copy, Debug)]
pub struct Row<'a> {
    pub role: &'a str,
    pub name: &'a str,
    pub desc: &'a str,
}

impl Row<'_> {
    fn is_terminal(&self) -> bool {
        [self.role, self.name, self.desc].iter().any(|s| {
            s.split(|c: char| !c.is_alphanumeric())
                .any(|w| w.eq_ignore_ascii_case("terminal"))
        })
    }

    /// The label that puts this element on the name floor.
    fn risky(&self) -> Option<&str> {
        [self.name, self.desc].into_iter().find(|label| {
            // Invisible characters would split a word the user reads as whole.
            let seen: String = label
                .chars()
                .filter(|c| {
                    !matches!(c, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
                        | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
                })
                .collect();
            RISKY.is_match(&seen)
        })
    }
}

#[derive(Clone, Copy)]
struct App {
    send: bool,
    ide: bool,
    terminal: bool,
    unknown: bool,
}

impl App {
    /// `app` is a name, bundle id or `.app` path.
    fn of(app: &str) -> Self {
        let file = app.trim_end_matches('/').rsplit('/').next().unwrap_or(app);
        let id = normalize(file.strip_suffix(".app").unwrap_or(file));
        Self {
            send: SEND_APPS.contains(&id.as_str()),
            ide: IDES.contains(&id.as_str()) || IDE_PREFIXES.iter().any(|p| id.starts_with(p)),
            terminal: TERMINALS.iter().any(|t| id.contains(&normalize(t))),
            unknown: id.is_empty(),
        }
    }

    /// Whether a return here can send or run something.
    fn return_acts(self) -> bool {
        self.send || self.ide || self.terminal || self.unknown
    }
}

fn confirm(reason: impl Into<String>) -> Verdict {
    Verdict::Confirm(reason.into())
}

/// Judges one call on its final arguments. `target` is `None` when the element
/// could not be resolved, or for keys and typing when the focus is not known.
pub fn judge(app: &str, tool: &str, arguments: &Value, target: Option<&Row>) -> Verdict {
    let app = App::of(app);
    let terminal = app.terminal || target.is_some_and(Row::is_terminal);
    match tool {
        "press_key" => press(app, terminal, arguments["keys"].as_str(), target),
        "type_text" => typed(app, terminal, arguments["text"].as_str()),
        "set_value" => {
            let text = typed(app, terminal, arguments["value"].as_str());
            match (text, target) {
                (Verdict::Allow, None) => confirm("unknown target"),
                // A field's name describes its content; a checkbox's, its effect.
                (Verdict::Allow, Some(row)) if !row.role.starts_with("Text") => named(row),
                (verdict, _) => verdict,
            }
        }
        "click" | "element_action" | "choose_file" => {
            if arguments.get("x").is_some() || arguments.get("y").is_some() {
                return confirm("a click at coordinates");
            }
            if tool == "element_action" {
                let action = arguments["action"].as_str().unwrap_or("press");
                match action.to_ascii_lowercase().as_str() {
                    "focus" | "showmenu" | "increment" | "decrement" | "cancel" | "raise" => {
                        return Verdict::Allow
                    }
                    "confirm" if app.return_acts() || terminal => {
                        return confirm("confirm submits the field")
                    }
                    _ => {}
                }
            }
            target.map_or_else(|| confirm("unknown target"), named)
        }
        "drag" => confirm("drag"),
        _ => Verdict::Allow,
    }
}

/// Whether the digest marks this row `!`.
pub fn would_confirm(app: &str, row: &Row) -> bool {
    judge(app, "click", &json!({}), Some(row)) != Verdict::Allow
}

fn named(row: &Row) -> Verdict {
    match row.risky() {
        Some(label) => confirm(format!("\"{label}\" may be irreversible")),
        None => Verdict::Allow,
    }
}

fn typed(app: App, terminal: bool, text: Option<&str>) -> Verdict {
    let Some(text) = text else {
        return confirm("no text to judge");
    };
    if DENY_TEXT.is_match(text) {
        return Verdict::Deny("dangerous shell text".into());
    }
    if text.contains(['\n', '\r']) && (app.return_acts() || terminal) {
        return confirm("a newline can send or run this");
    }
    Verdict::Allow
}

fn press(app: App, terminal: bool, keys: Option<&str>, target: Option<&Row>) -> Verdict {
    let Some(keys) = keys else {
        return confirm("no keys to judge");
    };
    for chord in keys.split_whitespace() {
        let held = chord_keys(chord);
        let has = |key: &str| held.iter().any(|k| k == key);
        let is = |combo: &[&str]| combo.len() == held.len() && combo.iter().all(|k| has(k));
        if CONFIRM_COMBOS.iter().any(|c| c.iter().all(|k| has(k))) {
            return confirm(format!("key combo {chord}"));
        }
        if terminal {
            return confirm(format!("{chord} in a terminal"));
        }
        if has("return") && app.return_acts() {
            return confirm("return can send or run this");
        }
        // Return and space press whatever has the focus.
        if has("return") || has("space") {
            if let Some(verdict @ Verdict::Confirm(_)) = target.map(named) {
                return verdict;
            }
        }
        // With the focus unknown, an IDE's may be its terminal.
        let safe = held.iter().all(|k| SAFE_KEYS.contains(&k.as_str()))
            || SAFE_COMBOS.iter().any(|c| is(c));
        if target.is_none() && (app.ide || app.unknown) && !safe {
            return confirm(format!("{chord} with the focus unknown"));
        }
    }
    Verdict::Allow
}

/// A chord's keys under one spelling each, as ocu-core's parser reads them.
fn chord_keys(chord: &str) -> Vec<String> {
    chord
        .split('+')
        .filter(|k| !k.is_empty())
        .map(|k| {
            let k = k.to_lowercase();
            match k.as_str() {
                "command" | "meta" | "super" | "win" | "windows" => "cmd",
                "ctrl" => "control",
                "alt" | "opt" => "option",
                "enter" | "ret" => "return",
                "backspace" | "back_space" | "del" | "forwarddelete" => "delete",
                "esc" => "escape",
                "spacebar" => "space",
                "arrowup" | "uparrow" => "up",
                "arrowdown" | "downarrow" => "down",
                "arrowleft" | "leftarrow" => "left",
                "arrowright" | "rightarrow" => "right",
                "page_up" | "pgup" | "prior" => "pageup",
                "page_down" | "pgdn" | "next" => "pagedown",
                other => other,
            }
            .to_string()
        })
        .collect()
}
