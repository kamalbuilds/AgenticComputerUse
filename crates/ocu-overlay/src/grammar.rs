//! Tandem lines v1: one statement per line, compiled to batch steps.
//!
//! ```text
//! line   = [ "?" ] stmt ;
//! target = handle | quoted | role quoted ;            e12 | "Send" | button "7"
//! open "App" [on ios|android|phone]
//! click|double|right target      set target "value"   type "text" [into target]
//! press chord { chord } | target (a click)      scroll dir [pages] [in target]
//! select "option" in target      wait target [gone] [N ms]
//! expect target [=|~ "value"]    read target          look [target]
//! shortcut "name" ["input"]      note|say|ask "text"  done ["text"]
//! ```
//!
//! Contract for whoever runs the steps:
//! - `"element": "eN"` is a guard-side handle: resolve it before the step
//!   runs. A step with `element` and no `tool` is a find-only step by handle.
//! - `"role"` beside `find` or on its own limits the match to that role.
//! - `scroll` carries `dx` and `dy` only: fill `x` and `y` from the frame of
//!   `element` or `find`, or from the window when it has neither.
//! - The steps of one line stand or fall together: when an optional step is
//!   skipped, skip the rest of that line's steps.
//!
//! Key names and chord parsing:
//! Portions derived from Freefall (MIT, Copyright (c) 2026 Freefall contributors), app/Sources/FreefallCore/Keys.swift at dc2e9f4. See third_party/freefall/LICENSE.
//! Line tolerance:
//! Portions derived from Freefall (MIT, Copyright (c) 2026 Freefall contributors), src/freefall/commands.py at dc2e9f4. See third_party/freefall/LICENSE.
//! Stream repeats:
//! Portions derived from Freefall (MIT, Copyright (c) 2026 Freefall contributors), src/freefall/brain/stream_guard.py at 67d3757. See third_party/freefall/LICENSE.

use std::collections::BTreeMap;

use serde_json::{json, Map, Value};

pub const VERBS: [&str; 18] = [
    "open", "click", "double", "right", "set", "type", "press", "scroll", "select", "wait",
    "expect", "read", "look", "shortcut", "note", "say", "ask", "done",
];
/// Words models write for a verb, and the verb to use instead.
const NEAR: [(&str, &str); 24] = [
    ("tap", "click"),
    ("doubleclick", "double"),
    ("double_click", "double"),
    ("dblclick", "double"),
    ("rightclick", "right"),
    ("right_click", "right"),
    ("enter", "type"),
    ("input", "type"),
    ("write", "type"),
    ("fill", "set"),
    ("set_value", "set"),
    ("key", "press"),
    ("hotkey", "press"),
    ("keypress", "press"),
    ("launch", "open"),
    ("start", "open"),
    ("sleep", "wait"),
    ("pause", "wait"),
    ("verify", "expect"),
    ("assert", "expect"),
    ("check", "expect"),
    ("choose", "select"),
    ("swipe", "scroll"),
    ("finish", "done"),
];
const ROLES: [&str; 26] = [
    "button",
    "link",
    "field",
    "textfield",
    "textarea",
    "checkbox",
    "radio",
    "tab",
    "menu",
    "menuitem",
    "text",
    "row",
    "cell",
    "list",
    "popup",
    "combobox",
    "slider",
    "switch",
    "image",
    "toolbar",
    "window",
    "sheet",
    "dialog",
    "table",
    "outline",
    "icon",
];

/// One scroll is this many pixels, as in the recipe runner.
const SCROLL_PX: i64 = 400;
const MAX_SCROLLS: i64 = 20;
/// The batch step limit on `timeout_ms`.
const MAX_WAIT_MS: u64 = 30_000;
/// Chunks waiting for a gap; beyond this the stream is broken.
const MAX_PENDING: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Handle(String),
    Text { role: Option<String>, text: String },
}

impl Target {
    fn put(self, step: &mut Map<String, Value>) {
        match self {
            Target::Handle(handle) => {
                step.insert("element".into(), handle.into());
            }
            Target::Text { role, text } => {
                step.insert("find".into(), text.into());
                if let Some(role) = role {
                    step.insert("role".into(), role.into());
                }
            }
        }
    }
}

/// What `expect` asks of the found element's value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Check {
    Is(String),
    Has(String),
}

impl Check {
    pub fn passes(&self, value: &str) -> bool {
        let value = visible(value);
        match self {
            Check::Is(want) => value == visible(want),
            Check::Has(want) => value.contains(&visible(want)),
        }
    }
}

/// Without the invisible format characters apps put around values.
fn visible(s: &str) -> String {
    s.chars()
        .filter(|c| {
            !matches!(c, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
        })
        .collect::<String>()
        .trim()
        .to_string()
}

#[derive(Debug, Clone, PartialEq)]
pub enum Compiled {
    /// Batch steps to run in order; `check` judges the last one's match.
    Steps {
        steps: Vec<Value>,
        check: Option<Check>,
    },
    Say(String),
    Ask(String),
    Note(String),
    Done(Option<String>),
    Look(Option<Target>),
    Shortcut {
        name: String,
        input: Option<String>,
    },
}

/// Compiles one line. `Ok(None)` is a blank or prose line; the error is the
/// reason alone, without a line number.
pub fn compile(line: &str) -> Result<Option<Compiled>, String> {
    let mut s = clean(line);
    let optional = s.starts_with('?');
    if optional {
        s = s[1..].trim_start();
    }
    let end = s
        .find(|c: char| !c.is_ascii_alphabetic() && c != '_')
        .unwrap_or(s.len());
    let (word, mut rest) = s.split_at(end);
    if word.is_empty() {
        return Ok(None);
    }
    // click("7") -> click "7"
    if let Some(inner) = rest
        .strip_prefix('(')
        .and_then(|r| r.trim_end_matches(';').strip_suffix(')'))
    {
        rest = inner;
    }
    let rest = rest.trim();
    let verb = word.to_ascii_lowercase();
    let capital = word.starts_with(|c: char| c.is_ascii_uppercase());
    if VERBS.contains(&verb.as_str()) {
        return match statement(&verb, rest, optional) {
            Ok(compiled) => Ok(Some(compiled)),
            // "Click the button to sum." is a sentence, not a command.
            Err(_) if capital => Ok(None),
            Err(e) => Err(e),
        };
    }
    if let Some((_, instead)) = NEAR.iter().find(|(near, _)| *near == verb) {
        let starts_like_target = rest.starts_with(|c: char| c.is_ascii_digit() || c == '[')
            || Lexer(rest).target().is_ok();
        return if starts_like_target {
            Err(format!("unknown verb {verb}; use {instead}"))
        } else {
            Ok(None)
        };
    }
    // "cmd+down" alone on a line is a key press with the verb left out.
    if !optional && s.contains('+') {
        if let Ok(keys) = chords(s) {
            return Ok(Some(Compiled::Steps {
                steps: vec![step(Some("press_key"), None, json!({ "keys": keys }))],
                check: None,
            }));
        }
    }
    let mut lexer = Lexer(rest);
    if !capital && lexer.target().is_ok() && lexer.end().is_ok() {
        return Err(format!("unknown verb {verb}"));
    }
    Ok(None)
}

/// Strips what models wrap around a command: a bullet, a number, backticks.
fn clean(line: &str) -> &str {
    let mut s = line.trim();
    let bullet = |c: char| matches!(c, '-' | '*' | '•' | '>');
    let numbered = s.trim_start_matches(|c: char| c.is_ascii_digit());
    if s.starts_with(bullet) {
        s = s.trim_start_matches(bullet);
    } else if numbered.len() < s.len() {
        if let Some(after) = numbered.strip_prefix(['.', ')']) {
            if after.starts_with(char::is_whitespace) {
                s = after;
            }
        }
    } else {
        s = s.trim_start_matches('`');
    }
    s.trim().trim_end_matches('`').trim()
}

fn closing(open: char) -> Option<&'static [char]> {
    match open {
        '"' | '“' | '”' | '„' => Some(&['"', '”', '“']),
        '\'' | '‘' | '’' => Some(&['\'', '’']),
        _ => None,
    }
}

/// The rest of a statement, eaten from the front.
struct Lexer<'a>(&'a str);

impl<'a> Lexer<'a> {
    /// The next bare word, up to a space, a quote, `=` or `~`.
    fn peek(&self) -> &'a str {
        let s: &'a str = self.0.trim_start();
        let end = s
            .find(|c: char| c.is_whitespace() || closing(c).is_some() || c == '=' || c == '~')
            .unwrap_or(s.len());
        &s[..end]
    }

    fn take(&mut self, len: usize) {
        self.0 = &self.0.trim_start()[len..];
    }

    fn keyword(&mut self, keyword: &str) -> bool {
        let found = self.peek().eq_ignore_ascii_case(keyword);
        if found {
            self.take(keyword.len());
        }
        found
    }

    fn symbol(&mut self, symbol: char) -> bool {
        let found = self.0.trim_start().starts_with(symbol);
        if found {
            self.take(symbol.len_utf8());
        }
        found
    }

    fn quoted(&mut self) -> Result<String, String> {
        let s = self.0.trim_start();
        let mut chars = s.char_indices();
        let close = chars
            .next()
            .and_then(|(_, c)| closing(c))
            .ok_or("needs quoted text")?;
        let mut out = String::new();
        while let Some((i, c)) = chars.next() {
            if close.contains(&c) {
                self.0 = &s[i + c.len_utf8()..];
                return Ok(out);
            }
            if c != '\\' {
                out.push(c);
                continue;
            }
            match chars.next() {
                Some((_, 'n')) => out.push('\n'),
                Some((_, 't')) => out.push('\t'),
                Some((_, e @ ('"' | '\'' | '\\'))) => out.push(e),
                Some((_, other)) => out.extend(['\\', other]),
                None => break,
            }
        }
        Err("unclosed quote".into())
    }

    fn target(&mut self) -> Result<Target, String> {
        const WANT: &str = "needs a target: e12, \"name\" or role \"name\"";
        if self.0.trim_start().starts_with(|c| closing(c).is_some()) {
            return named(None, self.quoted()?);
        }
        let word = self.peek();
        let bare = word
            .strip_prefix('[')
            .and_then(|w| w.strip_suffix(']'))
            .unwrap_or(word);
        let handle = bare
            .strip_prefix('e')
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        if handle {
            self.take(word.len());
            return Ok(Target::Handle(bare.to_string()));
        }
        self.take(word.len());
        if !self.0.trim_start().starts_with(|c| closing(c).is_some()) {
            return Err(WANT.into());
        }
        let role = word.to_ascii_lowercase();
        if !ROLES.contains(&role.as_str()) {
            return Err(format!("unknown role {word}"));
        }
        named(Some(role), self.quoted()?)
    }

    fn end(&self) -> Result<(), String> {
        match self.0.trim() {
            "" => Ok(()),
            extra => Err(format!("unexpected {extra}")),
        }
    }
}

fn named(role: Option<String>, text: String) -> Result<Target, String> {
    if visible(&text).is_empty() {
        return Err("empty target".into());
    }
    Ok(Target::Text { role, text })
}

fn step(tool: Option<&str>, target: Option<Target>, extra: Value) -> Value {
    let mut step = Map::new();
    if let Some(tool) = tool {
        step.insert("tool".into(), tool.into());
    }
    if let Some(target) = target {
        target.put(&mut step);
    }
    if let Value::Object(extra) = extra {
        step.extend(extra);
    }
    Value::Object(step)
}

fn statement(verb: &str, rest: &str, optional: bool) -> Result<Compiled, String> {
    let mut lx = Lexer(rest);
    let mut check = None;
    let need = |e: String| format!("{verb} {e}");
    let mut steps = match verb {
        "click" | "double" | "right" => {
            let target = lx.target().map_err(need)?;
            let extra = match verb {
                "double" => json!({ "count": 2 }),
                "right" => json!({ "button": "right" }),
                _ => Value::Null,
            };
            vec![step(Some("click"), Some(target), extra)]
        }
        "set" => {
            let target = lx.target().map_err(need)?;
            let value = lx.quoted().map_err(need)?;
            vec![step(
                Some("set_value"),
                Some(target),
                json!({ "value": value }),
            )]
        }
        "select" => {
            let value = lx.quoted().map_err(need)?;
            if !lx.keyword("in") {
                return Err("select needs in and a target".into());
            }
            let target = lx.target().map_err(need)?;
            vec![step(
                Some("set_value"),
                Some(target),
                json!({ "value": value }),
            )]
        }
        "type" => {
            let text = lx.quoted().map_err(need)?;
            if text.is_empty() {
                return Err("type needs text".into());
            }
            let typing = step(Some("type_text"), None, json!({ "text": text }));
            if lx.keyword("into") {
                let target = lx.target().map_err(need)?;
                let focus = step(
                    Some("element_action"),
                    Some(target),
                    json!({ "action": "focus" }),
                );
                vec![focus, typing]
            } else {
                vec![typing]
            }
        }
        "press" => match chords(lx.0) {
            Ok(keys) => {
                lx.0 = "";
                vec![step(Some("press_key"), None, json!({ "keys": keys }))]
            }
            // `press e5` and `press button "Skip"` mean the button, not a key.
            Err(why) => {
                let target = lx.target().map_err(|_| why)?;
                vec![step(Some("click"), Some(target), Value::Null)]
            }
        },
        "scroll" => {
            let direction = lx.peek().to_ascii_lowercase();
            let (x, y) = match direction.as_str() {
                "up" => (0, -1),
                "down" => (0, 1),
                "left" => (-1, 0),
                "right" => (1, 0),
                _ => return Err("scroll needs up, down, left or right".into()),
            };
            lx.take(direction.len());
            let mut pages = 1;
            if let Ok(n) = lx.peek().parse::<i64>() {
                if !(1..=MAX_SCROLLS).contains(&n) {
                    return Err(format!("scroll count must be 1 to {MAX_SCROLLS}"));
                }
                lx.take(lx.peek().len());
                pages = n;
            }
            let target = if lx.keyword("in") {
                Some(lx.target().map_err(need)?)
            } else {
                None
            };
            let px = pages * SCROLL_PX;
            vec![step(
                Some("scroll"),
                target,
                json!({ "dx": x * px, "dy": y * px }),
            )]
        }
        "wait" => {
            let target = lx.target().map_err(need)?;
            let mut extra = Map::new();
            if lx.keyword("gone") {
                extra.insert("gone".into(), true.into());
            }
            let word = lx.peek();
            if !word.is_empty() {
                lx.take(word.len());
                let number = match word.strip_suffix("ms") {
                    Some(number) => number,
                    None if lx.keyword("ms") => word,
                    // ponytail: planners write a bare "wait X 2000"; a bare integer is ms.
                    None if !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit()) => word,
                    None => return Err(format!("wait takes a time as N ms, not {word}")),
                };
                let ms = number
                    .parse::<u64>()
                    .ok()
                    .filter(|ms| *ms <= MAX_WAIT_MS)
                    .ok_or_else(|| format!("wait is at most {MAX_WAIT_MS} ms"))?;
                extra.insert("timeout_ms".into(), ms.into());
            }
            vec![step(None, Some(target), Value::Object(extra))]
        }
        "expect" => {
            let target = lx.target().map_err(need)?;
            if lx.symbol('=') {
                check = Some(Check::Is(lx.quoted().map_err(need)?));
            } else if lx.symbol('~') {
                check = Some(Check::Has(lx.quoted().map_err(need)?));
            }
            vec![step(None, Some(target), Value::Null)]
        }
        "read" => {
            let target = lx.target().map_err(need)?;
            vec![step(None, Some(target), Value::Null)]
        }
        "open" => {
            let app = lx.quoted().map_err(need)?;
            if visible(&app).is_empty() {
                return Err("open needs an app name".into());
            }
            let mut tool = "start_session";
            if lx.keyword("on") {
                let platform = lx.peek().to_ascii_lowercase();
                tool = match platform.as_str() {
                    "ios" => "ios_simulator_start_session",
                    "android" => "android_emulator_start_session",
                    "phone" => "phone_start_session",
                    _ => return Err("open runs on ios, android or phone".into()),
                };
                lx.take(platform.len());
            }
            vec![step(Some(tool), None, json!({ "app": app }))]
        }
        _ => {
            let compiled = control(verb, &mut lx)?;
            lx.end().map_err(need)?;
            return if optional {
                Err(format!("? needs a target; {verb} has none"))
            } else {
                Ok(compiled)
            };
        }
    };
    lx.end().map_err(need)?;
    if optional {
        // Only a line that names a target can be skipped for lack of it.
        let first = &mut steps[0];
        if first.get("find").is_none() && first.get("element").is_none() {
            return Err(format!("? needs a target; {verb} has none"));
        }
        first["optional"] = true.into();
    }
    Ok(Compiled::Steps { steps, check })
}

/// The statements the guard answers itself.
fn control(verb: &str, lx: &mut Lexer) -> Result<Compiled, String> {
    let need = |e: String| format!("{verb} {e}");
    Ok(match verb {
        "say" => Compiled::Say(lx.quoted().map_err(need)?),
        "ask" => Compiled::Ask(lx.quoted().map_err(need)?),
        "note" => Compiled::Note(lx.quoted().map_err(need)?),
        "done" if lx.0.trim().is_empty() => Compiled::Done(None),
        "done" => Compiled::Done(Some(lx.quoted().map_err(need)?)),
        "look" if lx.0.trim().is_empty() => Compiled::Look(None),
        "look" => Compiled::Look(Some(lx.target().map_err(need)?)),
        "shortcut" => {
            let name = lx.quoted().map_err(need)?;
            let input = if lx.0.trim().is_empty() {
                None
            } else {
                Some(lx.quoted().map_err(need)?)
            };
            Compiled::Shortcut { name, input }
        }
        _ => return Err(format!("unknown verb {verb}")),
    })
}

/// Freefall's key names that are not a single character.
const NAMED_KEYS: [&str; 40] = [
    "return",
    "tab",
    "space",
    "delete",
    "escape",
    "forwarddelete",
    "home",
    "end",
    "pageup",
    "pagedown",
    "left",
    "right",
    "down",
    "up",
    "help",
    "capslock",
    "f1",
    "f2",
    "f3",
    "f4",
    "f5",
    "f6",
    "f7",
    "f8",
    "f9",
    "f10",
    "f11",
    "f12",
    "volumeup",
    "volumedown",
    "mute",
    "cmd",
    "shift",
    "option",
    "control",
    "fn",
    "rightcmd",
    "rightshift",
    "rightoption",
    "rightcontrol",
];
/// The buttons phones and simulators add to `press_key`.
const DEVICE_KEYS: [&str; 6] = [
    "back",
    "recents",
    "power",
    "menu",
    "volume_up",
    "volume_down",
];
const CHAR_KEYS: &str = "abcdefghijklmnopqrstuvwxyz0123456789=-][';\\,/.`";
const ALIASES: [(&str, &str); 37] = [
    ("command", "cmd"),
    ("meta", "cmd"),
    ("super", "cmd"),
    ("win", "cmd"),
    ("⌘", "cmd"),
    ("alt", "option"),
    ("opt", "option"),
    ("⌥", "option"),
    ("ctrl", "control"),
    ("ctl", "control"),
    ("⌃", "control"),
    ("⇧", "shift"),
    ("enter", "return"),
    ("ret", "return"),
    ("↩", "return"),
    ("esc", "escape"),
    ("backspace", "delete"),
    ("bksp", "delete"),
    ("del", "forwarddelete"),
    ("pgup", "pageup"),
    ("pgdn", "pagedown"),
    ("page_up", "pageup"),
    ("page_down", "pagedown"),
    ("arrowleft", "left"),
    ("arrowright", "right"),
    ("arrowup", "up"),
    ("arrowdown", "down"),
    ("spacebar", "space"),
    ("minus", "-"),
    ("equal", "="),
    ("equals", "="),
    ("comma", ","),
    ("period", "."),
    ("slash", "/"),
    ("backslash", "\\"),
    ("semicolon", ";"),
    ("plus", "="),
];
const QUOTE_ALIASES: [(&str, &str); 3] = [("quote", "'"), ("backtick", "`"), ("grave", "`")];

/// A key's name as `press_key` reads it, or None when it cannot press it.
fn key_name(name: &str) -> Option<String> {
    let lower = name.to_lowercase();
    let key = ALIASES
        .iter()
        .chain(&QUOTE_ALIASES)
        .find(|(alias, _)| *alias == lower)
        .map_or(lower.as_str(), |(_, key)| key);
    let single = key.chars().count() == 1 && CHAR_KEYS.contains(key);
    if !single && !NAMED_KEYS.contains(&key) && !DEVICE_KEYS.contains(&key) {
        return None;
    }
    // The engine's "delete" is forward delete, and it has no right-hand or
    // media names.
    let engine = match key {
        "delete" => "backspace",
        "forwarddelete" => "delete",
        "rightcmd" => "cmd",
        "rightshift" => "shift",
        "rightoption" => "option",
        "rightcontrol" => "control",
        "volumeup" => "volume_up",
        "volumedown" => "volume_down",
        "fn" | "help" | "mute" => return None,
        other => other,
    };
    Some(engine.to_string())
}

/// "cmd+shift+t" in Freefall's `parseCombo` rules, as one `press_key` chord.
fn chord(combo: &str) -> Result<String, String> {
    let unknown = || format!("unknown key {combo}");
    if combo == "+" {
        return Err(unknown());
    }
    let mut parts: Vec<&str> = combo.split('+').collect();
    if combo.ends_with("++") && parts.last() == Some(&"") {
        parts.truncate(parts.len() - 2);
        parts.push("=");
    }
    let keys: Vec<String> = parts
        .iter()
        .map(|part| key_name(part).ok_or_else(unknown))
        .collect::<Result<_, _>>()?;
    let held = ["cmd", "shift", "option", "control"];
    let plain = keys.iter().filter(|k| !held.contains(&k.as_str())).count();
    if plain > 1 {
        return Err(format!("{combo} names more than one key"));
    }
    if keys.len() > 1 && keys.iter().any(|k| DEVICE_KEYS.contains(&k.as_str())) {
        return Err(format!("{combo} holds a device button"));
    }
    Ok(keys.join("+"))
}

fn chords(rest: &str) -> Result<String, String> {
    let joined = rest.replace(" + ", "+");
    let chords: Vec<String> = joined
        .split_whitespace()
        .map(chord)
        .collect::<Result<_, _>>()?;
    if chords.is_empty() {
        return Err("press needs a key".into());
    }
    Ok(chords.join(" "))
}

/// A compiled line and its 1-based number in the reply.
#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    pub number: usize,
    pub compiled: Compiled,
}

/// Turns a streamed reply into lines that each run once. The first error (a
/// rejected line or a stream that contradicts itself) ends the reply.
#[derive(Debug, Default)]
pub struct LineStream {
    /// The reply so far, contiguous from its start.
    text: String,
    /// Bytes of `text` already split into lines.
    done: usize,
    number: usize,
    /// Chunks ahead of a gap, by byte offset.
    pending: BTreeMap<usize, String>,
    stopped: bool,
}

pub type Lines = Vec<Result<Line, String>>;

impl LineStream {
    /// Takes the next piece of the reply, for a transport that gives no
    /// position: the same text twice is meant twice.
    pub fn feed(&mut self, chunk: &str) -> Lines {
        self.feed_at(self.text.len(), chunk)
    }

    /// Takes the piece starting `offset` bytes into the reply. A repeat of
    /// text already seen (a redelivered chunk, a retried turn) adds nothing,
    /// and a chunk ahead of a gap waits for it.
    pub fn feed_at(&mut self, offset: usize, chunk: &str) -> Lines {
        let mut out = Vec::new();
        if self.stopped {
            return out;
        }
        if offset > self.text.len() {
            let other = self.pending.get(&offset).is_some_and(|p| p != chunk);
            if other || self.pending.len() >= MAX_PENDING {
                self.stop("too many or conflicting chunks out of order", &mut out);
            } else {
                self.pending.insert(offset, chunk.to_string());
            }
            return out;
        }
        let mut next = Some((offset, chunk.to_string()));
        while let Some((offset, chunk)) = next {
            let seen = (self.text.len() - offset).min(chunk.len());
            if self.text.as_bytes()[offset..offset + seen] != chunk.as_bytes()[..seen] {
                self.stop("the reply changed text it had already sent", &mut out);
                return out;
            }
            self.text.push_str(&chunk[seen..]);
            next = self
                .pending
                .first_key_value()
                .is_some_and(|(o, _)| *o <= self.text.len())
                .then(|| self.pending.pop_first())
                .flatten();
        }
        while let Some(end) = self.text[self.done..].find('\n') {
            let line = self.text[self.done..self.done + end].to_string();
            self.done += end + 1;
            self.line(&line, &mut out);
        }
        out
    }

    /// Ends the reply. `cut` says it hit max_tokens, so an unfinished last
    /// line is dropped: `set e1 "640` cut short would still parse.
    pub fn finish(&mut self, cut: bool) -> Lines {
        let mut out = Vec::new();
        if !self.pending.is_empty() {
            self.stop("a piece of the reply never arrived", &mut out);
        }
        if !cut && !self.stopped {
            let line = self.text[self.done..].to_string();
            self.line(&line, &mut out);
        }
        self.stopped = true;
        out
    }

    fn line(&mut self, line: &str, out: &mut Lines) {
        if self.stopped {
            return;
        }
        self.number += 1;
        match compile(line) {
            Ok(None) => {}
            Ok(Some(compiled)) => out.push(Ok(Line {
                number: self.number,
                compiled,
            })),
            Err(e) => {
                self.stopped = true;
                out.push(Err(format!("line {}: {e}", self.number)));
            }
        }
    }

    fn stop(&mut self, why: &str, out: &mut Lines) {
        if !self.stopped {
            self.stopped = true;
            out.push(Err(why.to_string()));
        }
    }
}
