//! The Tandem task loop: one warm process that holds the engine, keeps its
//! sessions, runs one task at a time and answers with a short receipt.
//!
//! Three doors lead here: `ocu-guard do` and the `tandem_do` MCP tool over
//! `control.sock`, and Tandem.app over stdio JSONL. The model sees the prompt
//! in `prompt.txt`, the task and a digest, and writes Tandem lines; every line
//! is compiled, re-resolved against a fresh tree, judged and then run through
//! the same `exec` as a batch step.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context as _, Result};
use ocu_overlay::digest::{Context, Table};
use ocu_overlay::grammar::{compile, Check, Compiled, Line, LineStream, VERBS};
use ocu_overlay::model::{self, Pool, TurnEvent, Usage};
use ocu_overlay::policy::{self, Policy, Verdict};
use ocu_overlay::risk;
use serde_json::{json, Value};

use super::{
    connect, default_server, element, exec, matches, norm, now_ms, open_app, quiet, send_call,
    Guard, Log, Outcome, Run, Server, Step, FIND_MS, OPEN_TIMEOUT, POLL_GAP,
};

/// The planner's system prompts, fixed per release.
pub const PROMPT: &str = include_str!("prompt.txt");
pub const PROMPT_JSON: &str = include_str!("prompt-json.txt");

const MAX_TURNS: u32 = 6;
const BUDGET: Duration = Duration::from_secs(120);
/// How long an id's receipt is replayed instead of running again.
const REPLAY_FOR: Duration = Duration::from_secs(600);
const CONFIRM_WAIT: Duration = Duration::from_secs(20);
/// A pause nobody ends would hold the single flight for ever.
const PAUSE_MAX: Duration = Duration::from_secs(60);
/// The context the next turn may not be added to.
const CONTEXT_TOKENS: u64 = 3_000;
/// How long a finished reply has to report its token counts.
const USAGE_WAIT: Duration = Duration::from_secs(2);
const STEPS_PER_PROCESS: usize = 10;
const HISTORY: usize = 12;
/// Unused resume tokens kept.
const RESUMES: usize = 32;
/// Characters of one step's result that reach the model.
const RESULT_CHARS: usize = 500;
/// About 300 tokens.
const RECEIPT_CHARS: usize = 1_000;
/// Characters of a model reply that reach the log.
const REPLY_CHARS: usize = 2_000;
/// How the engine's proxy reports that the engine died under a call, which the
/// app does on Esc twice before its `kill` message arrives.
const ENGINE_GONE: &str = "app quit or restarted";
const SLICE: Duration = Duration::from_millis(10);

const TANDEM_TOOL: &str = r#"{"name":"tandem_do","description":"Do one task on this Mac's apps, such as \"7 plus 1 in Calculator\", and get a short receipt. One task runs at a time.","inputSchema":{"type":"object","required":["goal"],"properties":{"goal":{"type":"string","description":"The task in plain words, or Tandem command lines."},"app":{"type":"string","description":"The installed app to use."},"id":{"type":"string","description":"Your id for this call. The same id within 10 minutes returns the first receipt and runs nothing."},"resume":{"type":"string","description":"Token from a receipt, to continue that task."},"answer":{"type":"string","description":"Your answer to an ask receipt, with resume."}}}}"#;

/// The model behind the loop.
pub trait Planner: Send {
    /// Sends one user message; the reply arrives as the model writes it.
    fn turn(&mut self, user: &str) -> Receiver<TurnEvent>;
    /// Stops a running turn and gives the next one a process with no history.
    fn reset(&mut self);
}

/// The warm claude pool as the loop's planner.
pub struct Warm {
    pool: Pool,
    /// The process whose transcript is no longer empty.
    used: Option<u32>,
}

impl Warm {
    pub fn new(pool: Pool) -> Self {
        Self { pool, used: None }
    }
}

impl Planner for Warm {
    fn turn(&mut self, user: &str) -> Receiver<TurnEvent> {
        let turn = self.pool.turn(user);
        self.used = turn.pid();
        turn.events
    }

    fn reset(&mut self) {
        // A process that failed is gone already, and one that never took a
        // turn is as clean as the spare: swapping either wastes a warm one.
        let used = self.used.take();
        if used.is_some() && used == self.pool.pids().active {
            self.pool.swap();
        }
    }
}

/// What the planner model writes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Format {
    /// Tandem lines, each run as soon as it is written.
    #[default]
    Lines,
    /// One `{"steps":[...]}` object of batch steps, run when it is complete.
    BatchJson,
}

impl Format {
    /// From `OCU_PLANNER_FORMAT`.
    pub fn parse(value: Option<&str>) -> Result<Self> {
        match value {
            None | Some("" | "lines") => Ok(Format::Lines),
            Some("batch-json") => Ok(Format::BatchJson),
            Some(other) => bail!("OCU_PLANNER_FORMAT is lines or batch-json, not \"{other}\""),
        }
    }

    pub fn prompt(self) -> &'static str {
        match self {
            Format::Lines => PROMPT,
            Format::BatchJson => PROMPT_JSON,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Request {
    pub goal: String,
    pub app: Option<String>,
    pub id: Option<String>,
    pub resume: Option<String>,
    pub answer: Option<String>,
    /// Typed or spoken by the owner, not sent by another program.
    pub owner: bool,
}

impl Request {
    fn parse(msg: &Value) -> Self {
        let text = |key: &str| {
            msg[key]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        Self {
            goal: text("goal").unwrap_or_default(),
            app: text("app"),
            id: text("id"),
            resume: text("resume"),
            answer: text("answer"),
            owner: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Ok,
    Unverified,
    Fail,
    Busy,
    Ask,
}

impl Status {
    fn word(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Unverified => "ran",
            Status::Fail => "fail",
            Status::Busy => "busy",
            Status::Ask => "ask",
        }
    }

    fn exit_code(status: &str) -> i32 {
        match status {
            "ok" => 0,
            "busy" => 3,
            "ask" => 4,
            _ => 1,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Reply {
    pub status: Status,
    pub text: String,
}

struct Running {
    ticket: u64,
    task: String,
    goal: String,
    step: usize,
    total: usize,
}

#[derive(Default)]
struct State {
    running: Option<Running>,
    tickets: u64,
    receipts: Vec<(String, Instant, Reply)>,
}

type Sink = Box<dyn FnMut(&Value) + Send>;

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    cancel: Arc<AtomicBool>,
    paused: AtomicBool,
    /// What the owner said while a task was running.
    owner_says: Mutex<Option<String>>,
    /// The confirm on the pill and its answer.
    confirm: Mutex<Option<(String, Option<bool>)>>,
    answered: Condvar,
    /// Where messages for Tandem.app go; none without the app.
    app: Mutex<Option<Sink>>,
}

impl Shared {
    /// Takes the single flight for a task and returns its ticket.
    fn claim(&self, state: &mut State, goal: &str) -> u64 {
        state.tickets += 1;
        let ticket = state.tickets;
        state.running = Some(Running {
            ticket,
            task: format!("t_{ticket}"),
            goal: goal.to_string(),
            step: 0,
            total: 0,
        });
        self.cancel.store(false, Ordering::SeqCst);
        self.paused.store(false, Ordering::SeqCst);
        ticket
    }
}

/// A lock whose holder panicked still holds usable data here.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

enum Job {
    Task(Request, Sender<Reply>),
    Quit,
}

/// What callers hold: submits tasks to the one worker and interrupts it.
#[derive(Clone)]
pub struct Front {
    shared: Arc<Shared>,
    jobs: Sender<Job>,
}

impl Front {
    /// Queues a task, or answers at once: a replayed id, or busy. The ticket
    /// names the task for [`Front::cancel`].
    pub fn submit(&self, request: Request) -> (Option<u64>, Receiver<Reply>) {
        self.submit_locked(lock(&self.shared.state), request)
    }

    fn submit_locked(
        &self,
        mut state: MutexGuard<'_, State>,
        request: Request,
    ) -> (Option<u64>, Receiver<Reply>) {
        let (answer, reply) = channel();
        state.receipts.retain(|r| r.1.elapsed() < REPLAY_FOR);
        if let Some(id) = &request.id {
            if let Some(stored) = state.receipts.iter().find(|r| r.0 == *id) {
                // The receiver is in hand, so this cannot fail.
                let _ = answer.send(stored.2.clone());
                return (None, reply);
            }
        }
        if let Some(running) = &state.running {
            let _ = answer.send(Reply {
                status: Status::Busy,
                text: format!(
                    "busy  task {} \"{}\" step {}/{}  retry after it ends",
                    running.task,
                    clip(&running.goal, 60),
                    running.step,
                    running.total
                ),
            });
            return (None, reply);
        }
        let ticket = self.shared.claim(&mut state, &request.goal);
        // The worker is gone only when the process is ending.
        let _ = self.jobs.send(Job::Task(request, answer));
        (Some(ticket), reply)
    }

    /// Kills the running task, or only the one `ticket` names.
    pub fn cancel(&self, ticket: Option<u64>) {
        let state = lock(&self.shared.state);
        let running = state.running.as_ref().map(|r| r.ticket);
        if running.is_some() && (ticket.is_none() || ticket == running) {
            self.shared.cancel.store(true, Ordering::SeqCst);
            self.shared.answered.notify_all();
        }
    }

    pub fn quit(&self) {
        let _ = self.jobs.send(Job::Quit);
    }

    /// Where `guard -> app` messages go. Without it every confirm is denied.
    pub fn connect_app(&self, sink: impl FnMut(&Value) + Send + 'static) {
        *lock(&self.shared.app) = Some(Box::new(sink));
    }

    /// One `app -> guard` message.
    pub fn app_message(&self, msg: &Value) {
        match msg["t"].as_str().unwrap_or_default() {
            "text" | "final" => {
                let text = msg["text"].as_str().unwrap_or_default().trim();
                if !text.is_empty() {
                    self.owner(text);
                }
            }
            "ptt_down" | "pause" => self.shared.paused.store(true, Ordering::SeqCst),
            "resume" => self.shared.paused.store(false, Ordering::SeqCst),
            "kill" => self.cancel(None),
            "confirm" => {
                let mut slot = lock(&self.shared.confirm);
                if let Some((id, answer)) = slot.as_mut() {
                    if msg["id"] == id.as_str() {
                        *answer = Some(msg["ok"] == true);
                        self.shared.answered.notify_all();
                    }
                }
            }
            _ => {}
        }
    }

    /// The owner is never refused: a running task takes the words at its next
    /// step boundary.
    fn owner(&self, text: &str) {
        let request = Request {
            goal: text.to_string(),
            owner: true,
            ..Request::default()
        };
        // One lock for the check and the hand-over, so no words are stranded.
        let state = lock(&self.shared.state);
        if state.running.is_none() {
            // The worker sends the receipt to the app itself.
            drop(self.submit_locked(state, request));
            return;
        }
        let mut says = lock(&self.shared.owner_says);
        match says.as_mut() {
            Some(said) => {
                said.push(' ');
                said.push_str(text);
            }
            None => *says = Some(text.to_string()),
        }
        self.shared.paused.store(false, Ordering::SeqCst);
    }
}

struct Session {
    id: String,
    table: Table,
    /// The tree the model's latest digest or delta was made from.
    seen: String,
    /// Handles the model has been shown, with the names shown.
    shown: BTreeMap<u32, String>,
    /// Whether this task's model has seen this window.
    told: bool,
}

/// What a resume token continues.
struct Saved {
    task: Task,
    asked: Option<String>,
}

#[derive(Clone, Default)]
struct Task {
    id: String,
    goal: String,
    owner: bool,
    app: Option<String>,
    /// The lines still to run of a goal that is command lines itself.
    program: Option<VecDeque<(Line, String)>>,
    history: Vec<String>,
    notes: Vec<String>,
    corrections: Vec<String>,
    /// Steps finished, from 1.
    posted: Vec<usize>,
    /// The step that was in flight when the engine was stopped.
    may: Option<usize>,
    step: usize,
    total: usize,
    turns: u32,
    /// An action ran, and no `expect` has passed since.
    unchecked: bool,
    acted: bool,
    /// Input posted and apps opened, to tell a reply that did something.
    acts: usize,
    observed: bool,
    /// A key or text was sent, so the cursor is where the task left it.
    placed: bool,
    expected: bool,
    report: Vec<String>,
}

/// Why a line did not finish.
enum Stop {
    /// The model may try another way.
    Failed(String),
    /// Declined, blocked or interrupted: the program ends.
    Ended(String),
    /// Killed; `sent` when the call had reached the engine.
    Cancelled { sent: bool },
    /// The owner spoke during their own task.
    Corrected(String),
}

/// How a reply or a program ran out.
enum End {
    Done(Option<String>),
    Ask(String),
    Exhausted,
    Stopped(Stop, String),
    Planner(String),
}

/// The lines of one turn, or of a goal that is lines itself.
struct Source {
    queue: VecDeque<(Result<Line, String>, String)>,
    events: Option<Receiver<TurnEvent>>,
    stream: LineStream,
    format: Format,
    text: String,
    usage: Option<Usage>,
    /// The model finished its reply.
    complete: bool,
}

impl Source {
    fn of(events: Receiver<TurnEvent>, format: Format) -> Self {
        Self {
            queue: VecDeque::new(),
            events: Some(events),
            stream: LineStream::default(),
            format,
            text: String::new(),
            usage: None,
            complete: false,
        }
    }

    fn program(lines: VecDeque<(Line, String)>) -> Self {
        Self {
            queue: lines.into_iter().map(|(l, t)| (Ok(l), t)).collect(),
            events: None,
            stream: LineStream::default(),
            format: Format::Lines,
            text: String::new(),
            usage: None,
            complete: true,
        }
    }

    fn push(&mut self, lines: Vec<Result<Line, String>>) {
        for line in lines {
            let raw = match &line {
                Ok(line) => self.text.lines().nth(line.number - 1).unwrap_or_default(),
                Err(_) => "",
            };
            let raw = raw
                .trim()
                .trim_start_matches(|c: char| !c.is_ascii_alphabetic() && c != '?')
                .trim_end_matches('`')
                .to_string();
            self.queue.push_back((line, raw));
        }
    }

    /// Takes one event; an error when the model failed.
    fn take(&mut self, event: TurnEvent) -> Result<(), String> {
        match event {
            TurnEvent::Text(text) => {
                self.text.push_str(&text);
                if self.format == Format::Lines {
                    let lines = self.stream.feed(&text);
                    self.push(lines);
                }
            }
            TurnEvent::Usage(usage) => self.usage = Some(usage),
            TurnEvent::Done { cut } => {
                match self.format {
                    Format::Lines => {
                        let lines = self.stream.finish(cut);
                        self.push(lines);
                    }
                    Format::BatchJson => self.queue.extend(batch(&self.text, cut)),
                }
                self.complete = true;
                self.events = None;
            }
            TurnEvent::Failed(why) => {
                self.events = None;
                return Err(why);
            }
        }
        Ok(())
    }

    /// Takes what arrives within `wait`, until the turn ends.
    fn drain(&mut self, wait: Duration) {
        let deadline = Instant::now() + wait;
        while let Some(events) = &self.events {
            let left = deadline.saturating_duration_since(Instant::now());
            match events.recv_timeout(left) {
                Ok(event) => {
                    // The turn is over either way.
                    let _ = self.take(event);
                }
                Err(_) => break,
            }
        }
    }
}

/// A batch-json reply as the lines it stands for, so its steps meet the same
/// checks. Like a reply in lines, it ends at its first bad step.
fn batch(reply: &str, cut: bool) -> Vec<(Result<Line, String>, String)> {
    let bad = |why: String| (Err(why), String::new());
    if cut {
        return vec![bad("the JSON reply was cut short".into())];
    }
    // Whatever surrounds the object, such as a code fence, is not part of it.
    let object = reply.find('{').and_then(|at| {
        serde_json::Deserializer::from_str(&reply[at..])
            .into_iter::<Value>()
            .next()?
            .ok()
    });
    let Some(steps) = object.as_ref().and_then(|o| o["steps"].as_array()) else {
        return vec![bad("reply with one JSON object {\"steps\":[...]}".into())];
    };
    let mut out = Vec::new();
    for (i, step) in steps.iter().enumerate() {
        let number = i + 1;
        match batch_step(step) {
            Ok((compiled, raw)) => out.push((Ok(Line { number, compiled }), raw)),
            Err(why) => {
                out.push(bad(format!("line {number}: {why}")));
                break;
            }
        }
    }
    out
}

/// One batch step as the compiled line and its text. Strings are compiled as
/// placeholders, so no quote inside one can end it.
fn batch_step(step: &Value) -> Result<(Compiled, String), String> {
    let map = step.as_object().ok_or("a step is not an object")?;
    let tool = step["tool"].as_str().unwrap_or_default();
    let allowed: &[&str] = match tool {
        "" => &[
            "element",
            "find",
            "role",
            "optional",
            "gone",
            "timeout_ms",
            "value",
            "contains",
            "expect",
            "read",
        ],
        "click" => &["element", "find", "role", "optional", "count", "button"],
        "set_value" => &["element", "find", "role", "optional", "value"],
        "element_action" => &["element", "find", "role", "optional", "action"],
        "type_text" | "done" | "ask" | "say" | "note" => &["text"],
        "press_key" => &["keys"],
        "scroll" => &["element", "find", "role", "optional", "dx", "dy"],
        "start_session"
        | "ios_simulator_start_session"
        | "android_emulator_start_session"
        | "phone_start_session" => &["app"],
        other => return Err(format!("unknown tool {other}")),
    };
    if let Some(key) = map
        .keys()
        .find(|k| *k != "tool" && !allowed.contains(&k.as_str()))
    {
        return Err(format!("unknown key {key}"));
    }
    let mut strings: Vec<String> = Vec::new();
    let mut quote = |key: &str| -> Result<String, String> {
        let text = step[key]
            .as_str()
            .filter(|s| !s.trim().is_empty() || key == "value" || key == "contains")
            .ok_or_else(|| format!("needs {key}"))?;
        strings.push(text.to_string());
        Ok(format!("\"\u{1}{}\"", strings.len() - 1))
    };
    let target = match (map.get("element"), map.get("find")) {
        (Some(_), Some(_)) => return Err("element and find cannot both be set".into()),
        (Some(element), None) => {
            let handle = element.as_str().unwrap_or_default();
            let digits = handle.strip_prefix('e').unwrap_or_default();
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!("{element} is not an id"));
            }
            Some(handle.to_string())
        }
        (None, Some(_)) => {
            let name = quote("find")?;
            Some(match step["role"].as_str() {
                Some(role) if role.bytes().all(|b| b.is_ascii_alphabetic()) => {
                    format!("{role} {name}")
                }
                Some(role) => return Err(format!("unknown role {role}")),
                None => name,
            })
        }
        (None, None) => None,
    };
    let need = || target.clone().ok_or("needs element or find");
    let mut line = match tool {
        "click" => {
            let verb = match (step["count"].as_u64(), step["button"].as_str()) {
                (None | Some(1), None | Some("left")) => "click",
                (Some(2), None | Some("left")) => "double",
                (None | Some(1), Some("right")) => "right",
                _ => return Err("click takes count 2 or button right".into()),
            };
            format!("{verb} {}", need()?)
        }
        "set_value" => format!("set {} {}", need()?, quote("value")?),
        // Compiled as a click for its target, then renamed below.
        "element_action" if step["action"] == "focus" => format!("click {}", need()?),
        "element_action" => return Err("element_action takes action focus".into()),
        "type_text" => format!("type {}", quote("text")?),
        "press_key" => format!("press {}", step["keys"].as_str().ok_or("needs keys")?),
        "scroll" => {
            let by = |key: &str| step[key].as_i64().unwrap_or(0);
            let (direction, pixels) = match (by("dx"), by("dy")) {
                (0, y) if y < 0 => ("up", y),
                (0, y) if y > 0 => ("down", y),
                (x, 0) if x < 0 => ("left", x),
                (x, 0) if x > 0 => ("right", x),
                _ => return Err("scroll takes dx or dy".into()),
            };
            let pages = pixels.unsigned_abs().div_ceil(400);
            match &target {
                Some(target) => format!("scroll {direction} {pages} in {target}"),
                None => format!("scroll {direction} {pages}"),
            }
        }
        "done" if map.get("text").is_none() => "done".into(),
        "done" | "ask" | "say" | "note" => format!("{tool} {}", quote("text")?),
        "" => {
            let target = need()?;
            if let Some(key) = ["value", "contains"]
                .into_iter()
                .find(|k| map.contains_key(*k))
            {
                let sign = if key == "value" { '=' } else { '~' };
                format!("expect {target} {sign} {}", quote(key)?)
            } else if step["expect"] == true {
                format!("expect {target}")
            } else if step["read"] == true {
                format!("read {target}")
            } else {
                let gone = if step["gone"] == true { " gone" } else { "" };
                let time = step["timeout_ms"]
                    .as_u64()
                    .map_or_else(String::new, |ms| format!(" {ms} ms"));
                format!("wait {target}{gone}{time}")
            }
        }
        _ => {
            let on = match tool {
                "ios_simulator_start_session" => " on ios",
                "android_emulator_start_session" => " on android",
                "phone_start_session" => " on phone",
                _ => "",
            };
            format!("open {}{on}", quote("app")?)
        }
    };
    if step["optional"] == true {
        line.insert_str(0, "? ");
    }
    let mut compiled = compile(&line)?.ok_or("not a step")?;
    let put = |text: &mut String| {
        let index = text
            .strip_prefix('\u{1}')
            .and_then(|n| n.parse::<usize>().ok());
        if let Some(real) = index.and_then(|i| strings.get(i)) {
            text.clone_from(real);
        }
    };
    match &mut compiled {
        Compiled::Steps { steps, check } => {
            for value in steps
                .iter_mut()
                .filter_map(Value::as_object_mut)
                .flat_map(|s| s.values_mut())
            {
                if let Value::String(text) = value {
                    put(text);
                }
            }
            if let Some(Check::Is(want) | Check::Has(want)) = check {
                put(want);
            }
            if tool == "element_action" {
                steps[0]["tool"] = json!("element_action");
                steps[0]["action"] = json!("focus");
                line = line.replacen("click", "focus", 1);
            }
        }
        Compiled::Say(text)
        | Compiled::Ask(text)
        | Compiled::Note(text)
        | Compiled::Done(Some(text)) => put(text),
        _ => {}
    }
    for (i, real) in strings.iter().enumerate() {
        let shown = real
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n");
        line = line.replace(&format!("\u{1}{i}"), &shown);
    }
    Ok((compiled, line))
}

type Opener = Box<dyn Fn(&str) -> Result<()> + Send>;

pub struct Agent {
    shared: Arc<Shared>,
    jobs: Receiver<Job>,
    command: Vec<String>,
    guard: Guard,
    server: Option<Server>,
    run: Run,
    sessions: HashMap<String, Session>,
    resumes: VecDeque<(String, Saved)>,
    pub planner: Option<Box<dyn Planner>>,
    pub format: Format,
    /// Whether an app of this name is running.
    pub running: Box<dyn Fn(&str) -> bool + Send>,
    /// Opens an app in the background, so the session leaves it open.
    pub opener: Opener,
    pub confirm_wait: Duration,
    stamps: BTreeMap<&'static str, u64>,
    confirms: u64,
    /// A window of this task held a secure field.
    secure: bool,
}

impl Agent {
    pub fn new(
        policy: Policy,
        log: Option<PathBuf>,
        command: Vec<String>,
    ) -> Result<(Self, Front)> {
        let shared = Arc::new(Shared::default());
        let (jobs, queue) = channel();
        let front = Front {
            shared: Arc::clone(&shared),
            jobs,
        };
        let agent = Self {
            shared,
            jobs: queue,
            command,
            guard: Guard::new(policy, Log::open(log)?),
            server: None,
            run: Run::new(0, Duration::from_secs(365 * 24 * 3600), None),
            sessions: HashMap::new(),
            resumes: VecDeque::new(),
            planner: None,
            format: Format::default(),
            running: Box::new(app_running),
            opener: Box::new(open_app),
            confirm_wait: CONFIRM_WAIT,
            stamps: BTreeMap::new(),
            confirms: 0,
            secure: false,
        };
        Ok((agent, front))
    }

    /// Runs tasks until told to quit.
    pub fn work(&mut self) {
        while let Ok(Job::Task(request, answer)) = self.jobs.recv() {
            let mut next = self.job(request, &answer);
            // Words that arrived too late for the task they interrupted.
            while let Some(request) = next {
                next = self.job(request, &channel().0);
            }
        }
        self.drop_engine();
    }

    /// Runs one task; returns the owner's next one when words are waiting.
    fn job(&mut self, request: Request, answer: &Sender<Reply>) -> Option<Request> {
        self.stamps.clear();
        self.secure = false;
        self.stamp("text_in");
        for session in self.sessions.values_mut() {
            session.told = false;
        }
        let reply = self.task(&request);
        self.stamp("done");
        // The next task starts on a process with no transcript of this one.
        self.reset();
        if self.shared.cancel.load(Ordering::SeqCst) {
            // Nothing may post from a process that is gone.
            self.drop_engine();
        }
        self.app(json!({ "t": "done", "ok": reply.status == Status::Ok, "receipt": reply.text }));
        let mut state = lock(&self.shared.state);
        if let Some(id) = request.id {
            state.receipts.push((id, Instant::now(), reply.clone()));
        }
        state.running = None;
        let next = lock(&self.shared.owner_says).take().map(|goal| {
            self.shared.claim(&mut state, &goal);
            Request {
                goal,
                owner: true,
                ..Request::default()
            }
        });
        drop(state);
        // A caller that is gone reads it again by id.
        let _ = answer.send(reply);
        next
    }

    fn app(&self, msg: Value) {
        if let Some(sink) = lock(&self.shared.app).as_mut() {
            sink(&msg);
        }
    }

    fn stamp(&mut self, name: &'static str) {
        let ns = uptime_ns();
        if !self.stamps.contains_key(name) {
            self.stamps.insert(name, ns);
            self.app(json!({ "t": "stage", "name": name, "ts_ns": ns }));
        }
    }

    fn cancelled(&self) -> bool {
        self.shared.cancel.load(Ordering::SeqCst)
    }

    fn progress(&self, task: &Task) {
        if let Some(running) = lock(&self.shared.state).running.as_mut() {
            running.task.clone_from(&task.id);
            running.goal.clone_from(&task.goal);
            running.step = task.step;
            running.total = task.total;
        }
    }

    fn task(&mut self, request: &Request) -> Reply {
        let started = Instant::now();
        let running = lock(&self.shared.state)
            .running
            .as_ref()
            .map_or_else(String::new, |r| r.task.clone());
        let (mut task, resumed) = match &request.resume {
            Some(token) => match self
                .resumes
                .iter()
                .position(|(t, _)| t == token)
                .and_then(|i| self.resumes.remove(i))
            {
                Some((_, mut saved)) => {
                    if let Some(answer) = &request.answer {
                        let asked = saved.asked.take().unwrap_or_default();
                        saved.task.history.push(format!(
                            "asked \"{}\", answer: {}",
                            clip(&asked, 120),
                            clip(answer, RESULT_CHARS)
                        ));
                    } else if let Some(asked) = saved.asked.clone() {
                        let text = format!("ask \"{}\"  resume={token}", clip(&asked, 300));
                        self.save(token.clone(), saved);
                        return Reply {
                            status: Status::Ask,
                            text,
                        };
                    }
                    saved.task.owner = request.owner;
                    (saved.task, true)
                }
                None => return fail("fail  unknown or used resume token"),
            },
            None => {
                if request.goal.trim().is_empty() {
                    return fail("fail  no task given");
                }
                let task = Task {
                    id: running,
                    goal: request.goal.clone(),
                    owner: request.owner,
                    program: program(&request.goal),
                    ..Task::default()
                };
                (task, false)
            }
        };
        if let Some(name) = &request.app {
            match policy::installed_app(name) {
                Some(app) => task.app = Some(app),
                None => return fail(&format!("fail  no app named \"{}\"", clip(name, 80))),
            }
        }
        if task.program.is_some() {
            if !resumed {
                task.total = task.program.as_ref().map_or(0, |p| {
                    p.iter().filter(|(l, _)| is_step(&l.compiled)).count()
                });
            }
            self.run_program(task, started)
        } else {
            self.run_model(task, started)
        }
    }

    /// A goal that is command lines: no model.
    fn run_program(&mut self, mut task: Task, started: Instant) -> Reply {
        self.progress(&task);
        let lines = task.program.clone().unwrap_or_default();
        let opens = lines.iter().any(|(l, _)| opens_an_app(&l.compiled));
        if !opens {
            let Some(app) = task.app.clone() else {
                return fail("fail  no app: start with open \"Name\" or pass app");
            };
            if let Err(stop) = self.open(&app, &task, "start_session") {
                return self.stopped(task, stop, "open", started);
            }
        }
        let mut source = Source::program(lines);
        let end = self.play(&mut source, &mut task, started);
        self.log_turn(&task, None);
        match end {
            End::Done(said) => self.finish(task, said, started),
            End::Exhausted => self.finish(task, None, started),
            End::Ask(question) => self.ask(task, question),
            End::Planner(why) => fail(&format!("fail  {why}")),
            End::Stopped(stop, line) => self.stopped(task, stop, &line, started),
        }
    }

    fn run_model(&mut self, mut task: Task, started: Instant) -> Reply {
        if self.planner.is_none() {
            return fail(
                "fail  no planner model is connected; give command lines (open \"App\", click \"Name\", expect e1)",
            );
        }
        if task.app.is_none() {
            task.app = named_app(&task.goal);
        }
        self.progress(&task);
        // An app that runs is read before turn 1; one that must launch is
        // read while the model writes turn 1.
        let mut launch = None;
        let mut screen = match task.app.clone() {
            Some(app) if self.sessions.contains_key(&app) || (self.running)(&app) => {
                match self.look(&app, &task, None) {
                    Ok(digest) => digest,
                    Err(stop) => return self.stopped(task, stop, "open", started),
                }
            }
            Some(app) => {
                let text = format!("{app} is opening; use names in quotes");
                launch = Some(app);
                text
            }
            None => format!("apps: {}", running_apps().join(", ")),
        };
        let mut feedback = String::new();
        // A reply that looked and left out done has been asked about it.
        let mut nudged = false;
        let (mut refused, mut repeats, mut steps_here) = (0, 0, 0);
        let mut last: Option<String> = None;
        let mut failure: Option<(Stop, String)> = None;
        loop {
            if task.turns >= MAX_TURNS || started.elapsed() > BUDGET {
                if failure.is_none() && task.expected && !task.unchecked {
                    return self.finish(task, None, started);
                }
                let why = format!("stuck: {} turns without finishing", task.turns);
                let (stop, line) =
                    failure.unwrap_or_else(|| (Stop::Ended(why), "turn limit".into()));
                return self.stopped(task, stop, &line, started);
            }
            task.turns += 1;
            let message = message(&task, &feedback, &screen);
            self.stamp("digest_ready");
            let Some(planner) = self.planner.as_mut() else {
                return fail("fail  no planner model is connected");
            };
            let mut source = Source::of(planner.turn(&message), self.format);
            if let Some(app) = launch.take() {
                // Opened, not looked at: turn 1 went out without this screen.
                if let Err(stop) = self.open(&app, &task, "start_session") {
                    source.drain(if self.cancelled() {
                        Duration::ZERO
                    } else {
                        USAGE_WAIT
                    });
                    self.log_turn(&task, Some(&source));
                    self.reset();
                    return self.stopped(task, stop, &format!("open \"{app}\""), started);
                }
            }
            let (before, acts, known) = (task.step, task.acts, task.history.len());
            let end = self.play(&mut source, &mut task, started);
            // The token counts follow the last line of a reply.
            let ended = matches!(end, End::Done(_) | End::Ask(_));
            source.drain(if ended { USAGE_WAIT } else { Duration::ZERO });
            steps_here += task.step - before;
            self.log_turn(&task, Some(&source));
            let complete = source.complete;
            // Done right after reading what the reply had just changed: the
            // model has not seen what it read, so it is shown first.
            let blind = !nudged
                && task.unchecked
                && task.history[known..]
                    .last()
                    .and_then(|h| h.split_once(' '))
                    .is_some_and(|h| h.1.starts_with("read "));
            // A sheet or alert that came up since the model last looked may
            // be the app asking something: it is shown before the task ends.
            let asked = matches!(end, End::Done(_) | End::Exhausted)
                && task.acts > acts
                && self.unseen_dialog(&task);
            match end {
                End::Done(_) | End::Exhausted if asked => {
                    failure = None;
                    feedback = "A dialog opened that you have not seen. If the task is \
                                complete, reply done; if not, write the next steps."
                        .into();
                }
                End::Done(_) if blind => {
                    nudged = true;
                    failure = None;
                    feedback = "You said done before seeing what you read. If the task is \
                                complete, reply done; if not, write the next steps."
                        .into();
                }
                // Nothing done and nothing answered: a task that wanted an
                // action was only looked at.
                End::Done(None) if !nudged && !task.acted && task.observed => {
                    nudged = true;
                    failure = None;
                    feedback = "You only looked. If the task calls for an action, write it; \
                                if not, reply done with the answer."
                        .into();
                }
                End::Done(said) => return self.finish(task, said, started),
                End::Ask(question) => return self.ask(task, question),
                End::Planner(why) => {
                    return match failure {
                        Some((stop, line)) => self.stopped(task, stop, &line, started),
                        None => self.stopped(task, Stop::Ended(why), "model", started),
                    };
                }
                End::Exhausted => {
                    let checked = task.expected && !task.unchecked;
                    let only_looked = !task.acted && task.observed;
                    let only_spoke =
                        !task.acted && task.report.iter().any(|r| r.starts_with("say "));
                    // Without done the model may be waiting to see what a
                    // step did or read; asked once, a reply that only looks
                    // again has nothing left to do.
                    let looked = checked || only_looked;
                    if only_spoke || (looked && nudged && task.acts == acts) {
                        return self.finish(task, None, started);
                    }
                    let json = self.format == Format::BatchJson;
                    if looked {
                        nudged = true;
                        feedback = "No done yet. If the task is complete, reply done; \
                                    if not, write the next steps."
                            .into();
                    } else if task.step == before {
                        refused += 1;
                        feedback = if json {
                            "Your reply had no steps. Reply with one JSON object of steps.".into()
                        } else {
                            "Your reply had no command. Reply with command lines.".into()
                        };
                    } else {
                        feedback =
                            "Those steps ran. Check the result with expect, then done.".into();
                    }
                    failure = None;
                }
                End::Stopped(Stop::Failed(why), line) => {
                    if why.starts_with("refused") || why.starts_with("line ") {
                        refused += 1;
                    }
                    feedback = format!(
                        "failed: {line}: {}. {} of {} done; do not repeat steps that ran.",
                        clip(&why, RESULT_CHARS),
                        task.posted.len(),
                        task.total
                    );
                    failure = Some((Stop::Failed(why), line));
                }
                End::Stopped(Stop::Corrected(words), _) => {
                    task.corrections.push(words);
                    feedback = "The user corrected the task.".into();
                    failure = None;
                }
                End::Stopped(stop, line) => {
                    if !complete {
                        self.reset();
                    }
                    return self.stopped(task, stop, &line, started);
                }
            }
            // The same lines again on an unchanged screen lead nowhere.
            let now = format!("{}\n{}", source.text.trim(), self.seen(&task));
            repeats = if last.as_ref() == Some(&now) {
                repeats + 1
            } else {
                0
            };
            last = Some(now);
            if refused >= 3 || repeats >= 2 {
                let (stop, line) = failure
                    .unwrap_or_else(|| (Stop::Ended("stuck".into()), "same reply again".into()));
                return self.stopped(task, stop, &line, started);
            }
            if repeats == 1 {
                feedback.push_str(" You sent these lines before and nothing changed.");
            }
            let context = source
                .usage
                .map_or(0, |u| u.input + u.cache_read + u.cache_creation);
            // An unfinished reply was interrupted: that process is never reused.
            let fresh = !complete || context > CONTEXT_TOKENS || steps_here >= STEPS_PER_PROCESS;
            if fresh {
                self.reset();
                steps_here = 0;
            }
            let Some(app) = task.app.clone() else {
                screen = format!("apps: {}", running_apps().join(", "));
                continue;
            };
            let step = task.history.last().cloned().unwrap_or_default();
            screen = match self.look(&app, &task, (!fresh).then_some(step.as_str())) {
                Ok(digest) => digest,
                Err(stop) => return self.stopped(task, stop, "read", started),
            };
        }
    }

    /// Whether the window now holds a dialog the model's screen did not.
    fn unseen_dialog(&mut self, task: &Task) -> bool {
        let Some(app) = task.app.clone() else {
            return false;
        };
        let seen = self.seen(task);
        let before = dialogs(&seen);
        self.tree(&app, task).is_ok_and(|now| {
            dialogs(&now)
                .iter()
                .any(|(says, _)| !before.iter().any(|(b, _)| b == says))
        })
    }

    fn reset(&mut self) {
        if let Some(planner) = self.planner.as_mut() {
            planner.reset();
        }
    }

    fn seen(&self, task: &Task) -> String {
        task.app
            .as_ref()
            .and_then(|app| self.sessions.get(app))
            .map_or_else(String::new, |s| s.seen.clone())
    }

    /// `turn` is the model's reply; a goal of command lines has none.
    fn log_turn(&mut self, task: &Task, turn: Option<&Source>) {
        let mut entry = json!({
            "ts": now_ms() as u64,
            "decision": "turn",
            "task": task.id,
            "turn": task.turns,
            "stages_ns": self.stamps,
        });
        if let Some(source) = turn {
            entry["reply"] = json!(clip(&loggable(&source.text, self.secure), REPLY_CHARS));
            let u = source.usage.unwrap_or_default();
            entry["usage"] = json!({
                "input": u.input,
                "cache_read": u.cache_read,
                "cache_creation": u.cache_creation,
                "output": u.output,
            });
            // The reply did not finish, so more was spent than is counted.
            if source.usage.is_none() || !source.complete {
                entry["usage_partial"] = json!(true);
            }
        }
        entry["stages_ns"]["done"] = json!(uptime_ns());
        if let Err(e) = self.guard.log.note(&entry) {
            eprintln!("ocu-guard: {e:#}");
        }
    }

    /// Runs the lines of one source until one fails or they run out.
    fn play(&mut self, source: &mut Source, task: &mut Task, started: Instant) -> End {
        let deadline = started + BUDGET;
        loop {
            if self.cancelled() {
                return End::Stopped(Stop::Cancelled { sent: false }, "waiting".into());
            }
            if Instant::now() > deadline {
                return End::Stopped(Stop::Ended("time limit".into()), "waiting".into());
            }
            let Some((line, raw)) = source.queue.pop_front() else {
                let Some(events) = &source.events else {
                    return if source.complete {
                        End::Exhausted
                    } else {
                        End::Planner("the model stopped without finishing".into())
                    };
                };
                match events.recv_timeout(SLICE) {
                    Ok(event) => {
                        if matches!(event, TurnEvent::Text(_)) {
                            self.stamp("first_token");
                        }
                        if let Err(why) = source.take(event) {
                            return End::Planner(format!("model: {}", clip(&why, 200)));
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => source.events = None,
                }
                continue;
            };
            self.stamp("first_line");
            let line = match line {
                Ok(line) => line,
                Err(why) => return End::Stopped(Stop::Failed(why), "reply".into()),
            };
            if is_step(&line.compiled) {
                task.step += 1;
                task.total = task.total.max(task.step);
                self.progress(task);
            }
            if let Err(stop) = self.boundary(task) {
                return End::Stopped(stop, raw);
            }
            match line.compiled {
                Compiled::Done(said) => return End::Done(said),
                Compiled::Ask(question) => return End::Ask(question),
                Compiled::Say(text) => {
                    self.app(json!({ "t": "say", "text": text }));
                    task.report.push(format!("say \"{}\"", clip(&text, 200)));
                }
                Compiled::Note(note) => {
                    if task.notes.len() < 3 {
                        task.notes.push(clip(&note, 120));
                    }
                }
                Compiled::Look(_) => {
                    let why = "look is not available; use read".to_string();
                    return End::Stopped(Stop::Failed(why), raw);
                }
                Compiled::Shortcut { .. } => {
                    let why = "shortcut is not available".to_string();
                    return End::Stopped(Stop::Failed(why), raw);
                }
                Compiled::Steps { steps, check } => {
                    let sent = Instant::now();
                    let reported = task.report.len();
                    let outcome = self.line(task, &steps, check.as_ref(), &raw);
                    let ms = sent.elapsed().as_secs_f64() * 1000.0;
                    let n = task.step;
                    let tool = steps.last().and_then(|s| s["tool"].as_str());
                    self.app(json!({ "t": "step", "n": n, "tool": tool.unwrap_or("find"),
                                     "ms": ms, "line": raw }));
                    match outcome {
                        Ok(skipped) => {
                            let word = if skipped { "skipped" } else { "ok" };
                            // What `read` saw is the model's only view of it.
                            let read = task.report[reported..]
                                .first()
                                .filter(|_| raw.trim_start_matches(['?', ' ']).starts_with("read"));
                            task.history.push(match read {
                                Some(read) => format!("{n} {}", read.replace('\n', "\\n")),
                                None => format!("{n} {}: {word}", clip(&raw, 60)),
                            });
                            task.posted.push(n);
                        }
                        Err(stop) => {
                            if matches!(stop, Stop::Cancelled { sent: true }) {
                                task.may = Some(n);
                            }
                            task.history.push(format!("{n} {}: failed", clip(&raw, 60)));
                            return End::Stopped(stop, raw);
                        }
                    }
                }
            }
        }
    }

    /// Between two lines: kill, the owner's words, and a pause.
    fn boundary(&mut self, task: &Task) -> Result<(), Stop> {
        let paused = Instant::now();
        loop {
            if self.cancelled() {
                return Err(Stop::Cancelled { sent: false });
            }
            if let Some(words) = lock(&self.shared.owner_says).clone() {
                // A lines task has no model to replan: the words run next.
                if !task.owner || task.program.is_some() {
                    return Err(Stop::Ended("paused by owner".into()));
                }
                lock(&self.shared.owner_says).take();
                return Err(Stop::Corrected(words));
            }
            if !self.shared.paused.load(Ordering::SeqCst) {
                return Ok(());
            }
            if paused.elapsed() > PAUSE_MAX {
                return Err(Stop::Ended("paused by owner".into()));
            }
            std::thread::sleep(SLICE);
        }
    }

    /// Runs the steps of one line. `Ok(true)` when an optional target was absent.
    fn line(
        &mut self,
        task: &mut Task,
        steps: &[Value],
        check: Option<&Check>,
        raw: &str,
    ) -> Result<bool, Stop> {
        let verb = raw
            .trim_start_matches('?')
            .split(|c: char| !c.is_ascii_alphabetic())
            .find(|w| !w.is_empty())
            .unwrap_or_default()
            .to_ascii_lowercase();
        for step in steps {
            let tool = step["tool"].as_str();
            if let Some(tool) = tool.filter(|t| t.ends_with("start_session")) {
                let name = step["app"].as_str().unwrap_or_default();
                let app = if tool == "start_session" {
                    policy::installed_app(name)
                        .ok_or_else(|| Stop::Failed(format!("no app named \"{name}\"")))?
                } else {
                    name.to_string()
                };
                if !self.sessions.contains_key(&app) {
                    task.acted = true;
                    task.acts += 1;
                    task.unchecked = true;
                }
                self.open(&app, task, tool)?;
                task.app = Some(app);
                continue;
            }
            let Some(app) = task.app.clone() else {
                return Err(Stop::Failed("no app is open; open \"Name\" first".into()));
            };
            if !self.sessions.contains_key(&app) {
                self.open(&app, task, "start_session")?;
            }
            match tool {
                None => {
                    if !self.observe(task, &app, step, check, &verb)? {
                        return Ok(true);
                    }
                }
                Some(tool) => {
                    // The model cannot see the cursor. A new line typed into
                    // text nothing has moved in yet is meant for its end.
                    let new_line = step["text"].as_str().is_some_and(|t| t.starts_with('\n'));
                    if tool == "type_text" && new_line && !task.placed {
                        let tree = self.tree(&app, task)?;
                        let filled = El::focused(&tree)
                            .is_some_and(|el| el.role == "TextArea" && !el.value.is_empty());
                        if filled {
                            let end = json!({ "tool": "press_key", "keys": "cmd+down" });
                            self.act(task, &app, "press_key", &end, raw)?;
                        }
                    }
                    if !self.act(task, &app, tool, step, raw)? {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }

    /// `wait`, `expect` and `read`. False when an optional target was absent.
    fn observe(
        &mut self,
        task: &mut Task,
        app: &str,
        step: &Value,
        check: Option<&Check>,
        verb: &str,
    ) -> Result<bool, Stop> {
        let gone = step["gone"] == true;
        let timeout = Duration::from_millis(step["timeout_ms"].as_u64().unwrap_or(FIND_MS));
        let deadline = Instant::now() + timeout;
        let name = step["element"]
            .as_str()
            .map_or_else(|| format!("\"{}\"", text_of_find(step)), str::to_string);
        loop {
            let tree = self.tree(app, task)?;
            // A wait asks only whether the target is there.
            let found = self.find(app, &tree, step, false, verb == "wait");
            let problem = match found {
                Ok(Some(_)) if gone => format!("{name} still there"),
                Ok(None) if gone => break,
                Ok(Some(id)) => {
                    let el = El::of(&tree, &id);
                    if el.secure() && verb != "wait" {
                        return Err(Stop::Failed(format!("{name} is a secure field")));
                    }
                    let value = el.shown_value();
                    match check {
                        Some(check) if !check.passes(&value) => {
                            format!("expect failed: {name} is \"{}\"", clip(&value, 80))
                        }
                        _ => {
                            if verb != "wait" {
                                task.report
                                    .push(format!("read {name} \"{}\"", clip(&value, 120)));
                            }
                            break;
                        }
                    }
                }
                Ok(None) => format!("nothing matches {name}"),
                Err(why) => why,
            };
            if Instant::now() >= deadline {
                if step["optional"] == true {
                    return Ok(false);
                }
                self.log_find(step, Err(&problem));
                return Err(Stop::Failed(problem));
            }
            if self.cancelled() {
                return Err(Stop::Cancelled { sent: false });
            }
            std::thread::sleep(POLL_GAP);
        }
        self.log_find(step, Ok(()));
        match verb {
            "expect" => {
                task.expected = true;
                task.unchecked = false;
                task.observed = true;
                task.report.push("expect passed".into());
            }
            "read" => task.observed = true,
            _ => {}
        }
        Ok(true)
    }

    fn log_find(&mut self, step: &Value, outcome: Result<(), &str>) {
        let entry = json!({
            "ts": now_ms() as u64,
            "tool": "find",
            "arguments": step,
            "decision": if outcome.is_ok() { "found" } else { "stopped" },
            "reason": outcome.err().unwrap_or("guard step"),
        });
        if let Err(e) = self.guard.log.note(&entry) {
            eprintln!("ocu-guard: {e:#}");
        }
    }

    /// The engine id a step's target has in `tree`: `None` when it is not
    /// there, an error when it is ambiguous or no longer what it was.
    fn find(
        &self,
        app: &str,
        tree: &str,
        step: &Value,
        acting: bool,
        any: bool,
    ) -> Result<Option<String>, String> {
        let session = self.sessions.get(app).ok_or("no session")?;
        if let Some(handle) = step["element"].as_str() {
            return match session.table.resolve(handle, tree) {
                Ok(id) => {
                    if acting {
                        let now = El::of(tree, &id);
                        let was = session.table.resolve(handle, &session.seen).ok();
                        let was = was.map(|id| El::of(&session.seen, &id));
                        if was.is_some_and(|was| now.actionable() && was.label() != now.label()) {
                            return Err(format!("refused: {handle} changed"));
                        }
                    }
                    Ok(Some(id))
                }
                Err(ocu_overlay::digest::Refusal::Missing) if !acting => Ok(None),
                Err(why) => Err(format!("refused: {handle} {why}")),
            };
        }
        let find = text_of_find(step);
        let role = step["role"].as_str();
        let hits = matches(tree, &find, acting, role);
        match hits[..] {
            [] => Ok(None),
            [one] => Ok(element(one).map(|(id, _)| id.to_string())),
            [first, ..] if any => Ok(element(first).map(|(id, _)| id.to_string())),
            _ => Err(format!(
                "{} elements match \"{find}\"; use an id",
                hits.len()
            )),
        }
    }

    /// The handle of the one actionable row the model saw under this name.
    fn seen_handle(&self, app: &str, step: &Value) -> Option<String> {
        let session = self.sessions.get(app).filter(|s| s.told)?;
        let want = norm(step["find"].as_str()?);
        let role = step["role"].as_str();
        let mut found = session
            .shown
            .iter()
            .filter(|(_, name)| {
                let name = norm(name);
                name == want
                    || name
                        .strip_suffix('…')
                        .is_some_and(|cut| want.starts_with(cut))
            })
            .filter_map(|(handle, _)| {
                let handle = format!("e{handle}");
                let id = session.table.resolve(&handle, &session.seen).ok()?;
                let el = El::of(&session.seen, &id);
                (el.actionable()
                    && role.is_none_or(|r| super::role_is(r, &el.role))
                    && norm(&el.label()) == want)
                    .then_some(handle)
            });
        let one = found.next()?;
        found.next().is_none().then_some(one)
    }

    /// One engine action. False when an optional target was absent.
    fn act(
        &mut self,
        task: &mut Task,
        app: &str,
        tool: &str,
        step: &Value,
        raw: &str,
    ) -> Result<bool, Stop> {
        let mut step = step.clone();
        if let Some(handle) = self.seen_handle(app, &step) {
            if let Some(map) = step.as_object_mut() {
                map.remove("find");
                map.remove("role");
                map.insert("element".into(), handle.into());
            }
        }
        let targeted = step.get("element").is_some() || step.get("find").is_some();
        let timeout = Duration::from_millis(step["timeout_ms"].as_u64().unwrap_or(FIND_MS));
        let deadline = Instant::now() + timeout;
        let mut arguments = step.clone();
        let map = arguments
            .as_object_mut()
            .ok_or_else(|| Stop::Failed("a step is not an object".into()))?;
        for key in ["tool", "element", "find", "role", "optional", "timeout_ms"] {
            map.remove(key);
        }
        // Keys and typing go to the focus, so the judge needs it too.
        let keyed = matches!(tool, "press_key" | "type_text");
        let (tree, id) = loop {
            let tree = if targeted || keyed || tool == "scroll" {
                self.tree(app, task)?
            } else {
                String::new()
            };
            if !targeted {
                break (tree, None);
            }
            match self.find(app, &tree, &step, true, false) {
                Ok(Some(id)) => break (tree, Some(id)),
                Ok(None) if Instant::now() < deadline => {}
                Ok(None) if step["optional"] == true => return Ok(false),
                Ok(None) => {
                    let why = format!("nothing matches \"{}\"", text_of_find(&step));
                    self.log_find(&step, Err(&why));
                    return Err(Stop::Failed(why));
                }
                Err(why) => {
                    self.log_find(&step, Err(&why));
                    return Err(Stop::Failed(why));
                }
            }
            if self.cancelled() {
                return Err(Stop::Cancelled { sent: false });
            }
            std::thread::sleep(POLL_GAP);
        };
        // A sheet takes the window over. Input aimed behind one the model has
        // not seen would land in the document it covers.
        if id
            .as_ref()
            .is_some_and(|id| covered(&self.seen(task), &tree, id))
        {
            let why = "refused: a sheet opened over that; use what is in it".to_string();
            self.log_find(&step, Err(&why));
            return Err(Stop::Failed(why));
        }
        let target = id.as_ref().map(|id| El::of(&tree, id));
        if tool == "scroll" {
            let frame = target.as_ref().and_then(|t| t.frame).or_else(|| {
                tree.lines()
                    .filter_map(element)
                    .find_map(|(_, body)| frame_of(body))
            });
            let (x, y, w, h) = frame.ok_or_else(|| Stop::Failed("nothing to scroll".into()))?;
            arguments["x"] = json!(x + w / 2.0);
            arguments["y"] = json!(y + h / 2.0);
        } else if let Some(id) = &id {
            arguments["element"] = json!(id);
        }
        let row = match (&target, keyed) {
            (Some(target), _) => Some(target.clone()),
            (None, true) => El::focused(&tree),
            (None, false) => None,
        };
        let row = row.as_ref().map(El::row);
        arguments["session_id"] = json!(self.sessions.get(app).map(|s| s.id.clone()));
        quiet(tool, &mut arguments);
        let risk = risk::judge(app, tool, &arguments, row.as_ref());
        match self.guard.policy.verdict(tool, &arguments, risk) {
            Verdict::Allow => {}
            Verdict::Deny(why) => return Err(Stop::Ended(format!("blocked: {why}"))),
            Verdict::Confirm(why) => self.confirm(&format!("{raw}: {why}"))?,
        }
        if self.cancelled() {
            return Err(Stop::Cancelled { sent: false });
        }
        self.stamp("first_action");
        task.acted = true;
        task.acts += 1;
        task.placed |= keyed;
        task.unchecked = true;
        let meta = json!({ "id": task.id, "step": task.step });
        let call = Step {
            tool: tool.to_string(),
            arguments,
            find: None,
            timeout_ms: FIND_MS,
            gone: false,
            optional: false,
            keep_open: false,
        };
        let own_id = self.run.next_id();
        let server = self
            .server
            .as_mut()
            .ok_or_else(|| Stop::Failed("the engine is gone".into()))?;
        let outcome = exec(server, &mut self.guard, &mut self.run, &call, own_id, meta);
        let lost = server.closed();
        match outcome {
            Outcome::Done { result, .. } if result["isError"] != true => Ok(true),
            _ if self.cancelled() => Err(Stop::Cancelled { sent: true }),
            Outcome::Done { result, .. } => {
                let why = clip(super::text_of(&result), RESULT_CHARS);
                if lost || why.contains(ENGINE_GONE) {
                    task.may = Some(task.step);
                    self.drop_engine();
                    Err(Stop::Ended(format!("the engine stopped: {why}")))
                } else {
                    Err(Stop::Failed(why))
                }
            }
            Outcome::Skipped(why) => Err(Stop::Failed(why)),
            Outcome::Abandoned(why) => Err(Stop::Ended(why.into())),
        }
    }

    /// Asks on the pill. Only Tandem.app can say yes.
    fn confirm(&mut self, what: &str) -> Result<(), Stop> {
        if lock(&self.shared.app).is_none() {
            return Err(Stop::Ended(format!(
                "confirm denied, no Tandem pill to ask: {}",
                clip(what, 120)
            )));
        }
        self.confirms += 1;
        let id = format!("c{}", self.confirms);
        *lock(&self.shared.confirm) = Some((id.clone(), None));
        self.app(json!({ "t": "confirm", "id": id, "what": clip(what, 200) }));
        let deadline = Instant::now() + self.confirm_wait;
        let mut slot = lock(&self.shared.confirm);
        let answer = loop {
            let answer = slot.as_ref().and_then(|s| s.1);
            if answer.is_some() || self.cancelled() || Instant::now() >= deadline {
                break answer;
            }
            slot = self
                .shared
                .answered
                .wait_timeout(slot, SLICE)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        };
        *slot = None;
        drop(slot);
        match answer {
            _ if self.cancelled() => Err(Stop::Cancelled { sent: false }),
            Some(true) => Ok(()),
            Some(false) => Err(Stop::Ended("confirm declined by user".into())),
            None => Err(Stop::Ended("confirm timed out".into())),
        }
    }

    fn engine(&mut self) -> Result<&mut Server, Stop> {
        let dead = self.server.as_mut().is_some_and(|s| {
            s.closed() || s.child.try_wait().map_or(true, |status| status.is_some())
        });
        if dead {
            self.drop_engine();
        }
        if self.server.is_none() {
            let stop = |e: anyhow::Error| Stop::Ended(format!("engine: {e:#}"));
            let mut server = Server::spawn(&self.command).map_err(stop)?;
            server.cancel = Some(Arc::clone(&self.shared.cancel));
            connect(&mut server, &mut self.guard).map_err(stop)?;
            self.server = Some(server);
        }
        self.server
            .as_mut()
            .ok_or_else(|| Stop::Ended("the engine is gone".into()))
    }

    /// Kills the engine child; its sessions end with it.
    fn drop_engine(&mut self) {
        if let Err(e) = self.guard.log_unanswered() {
            eprintln!("ocu-guard: {e:#}");
        }
        self.server = None;
        self.sessions.clear();
    }

    fn call(&mut self, tool: &str, arguments: Value, task: &Task) -> Result<Value, Stop> {
        let meta = json!({ "id": task.id, "step": task.step });
        let id = self.run.next_id();
        self.engine()?;
        let server = self
            .server
            .as_mut()
            .ok_or_else(|| Stop::Ended("the engine is gone".into()))?;
        let result = send_call(server, &mut self.guard, meta, id, tool, arguments);
        if self.cancelled() {
            return Err(Stop::Cancelled { sent: false });
        }
        Ok(result)
    }

    /// A fresh tree of the app's window.
    fn tree(&mut self, app: &str, task: &Task) -> Result<String, Stop> {
        let session = self.sessions.get(app).map(|s| s.id.clone());
        let result = self.call("get_ui_tree", json!({ "session_id": session }), task)?;
        if result["isError"] == true {
            // The app quit or the engine restarted: the next line reopens it.
            self.sessions.remove(app);
            return Err(Stop::Failed(format!(
                "cannot read {app}: {}",
                clip(super::text_of(&result), 200)
            )));
        }
        let tree = super::text_of(&result);
        self.secure |= holds_secure(tree);
        Ok(tree.to_string())
    }

    /// Opens a session on `app` and waits for its window in 50 ms slices.
    /// Returns the first digest when the session is new.
    fn open(&mut self, app: &str, task: &Task, tool: &str) -> Result<Option<String>, Stop> {
        if self.sessions.contains_key(app) {
            return Ok(None);
        }
        let desktop = tool == "start_session";
        let mut arguments = json!({ "app": app });
        if desktop {
            arguments["wait"] = json!(false);
        }
        self.guard
            .policy
            .judge(&json!(tool), &arguments)
            .map_err(|why| Stop::Ended(format!("blocked: {why}")))?;
        let launches = desktop && !(self.running)(app);
        if launches {
            // Opened here, the session joins it and never quits it.
            (self.opener)(app).map_err(|e| Stop::Failed(format!("{e:#}")))?;
        }
        if self.cancelled() {
            return Err(Stop::Cancelled { sent: false });
        }
        let result = self.call(tool, arguments, task)?;
        let text = super::text_of(&result);
        if result["isError"] == true {
            return Err(Stop::Failed(clip(text, RESULT_CHARS)));
        }
        let out: Value = serde_json::from_str(text).unwrap_or(Value::Null);
        let id = out["session_id"]
            .as_str()
            .ok_or_else(|| Stop::Failed("the engine gave no session".into()))?
            .to_string();
        if launches && out.pointer("/session/details/attached").is_none() {
            return Err(Stop::Failed(format!(
                "the engine started its own copy of {app}, which would quit with its session"
            )));
        }
        self.app(json!({ "t": "session", "app": app, "pid": out["session"]["pid"].as_i64().unwrap_or(0) }));
        let deadline = Instant::now() + OPEN_TIMEOUT;
        loop {
            let result = self.call("get_ui_tree", json!({ "session_id": id }), task)?;
            let tree = super::text_of(&result);
            if result["isError"] != true && tree.lines().any(|l| element(l).is_some()) {
                self.secure |= holds_secure(tree);
                let mut session = Session {
                    id,
                    table: Table::default(),
                    seen: String::new(),
                    shown: BTreeMap::new(),
                    told: false,
                };
                let digest = remember(&mut session, app, tree, None);
                self.sessions.insert(app.to_string(), session);
                return Ok(Some(digest));
            }
            if Instant::now() > deadline {
                return Err(Stop::Failed(format!("{app} did not open a window")));
            }
            if self.cancelled() {
                return Err(Stop::Cancelled { sent: false });
            }
            std::thread::sleep(POLL_GAP);
        }
    }

    /// The screen block for the model: a full digest, or what changed since
    /// `step` when the same model process asks again.
    fn look(&mut self, app: &str, task: &Task, step: Option<&str>) -> Result<String, Stop> {
        let mut digest = self.open(app, task, "start_session")?;
        if digest.is_none() {
            digest = match self.tree(app, task) {
                Ok(tree) => {
                    let session = self.session(app)?;
                    // A delta means nothing to a model that never saw the window.
                    let step = step.filter(|_| session.told);
                    Some(remember(session, app, &tree, step))
                }
                // A session left from an earlier task may be dead.
                Err(Stop::Failed(_)) => self.open(app, task, "start_session")?,
                Err(stop) => return Err(stop),
            };
        }
        self.session(app)?.told = true;
        digest.ok_or_else(|| Stop::Failed(format!("cannot read {app}")))
    }

    fn session(&mut self, app: &str) -> Result<&mut Session, Stop> {
        self.sessions
            .get_mut(app)
            .ok_or_else(|| Stop::Failed(format!("no session on {app}")))
    }

    fn ask(&mut self, task: Task, question: String) -> Reply {
        let token = token();
        let text = format!("ask \"{}\"  resume={token}", clip(&question, 300));
        if task.owner {
            self.app(json!({ "t": "say", "text": question }));
        }
        self.save(
            token,
            Saved {
                task,
                asked: Some(question),
            },
        );
        Reply {
            status: Status::Ask,
            text,
        }
    }

    fn save(&mut self, token: String, saved: Saved) {
        if self.resumes.len() >= RESUMES {
            self.resumes.pop_front();
        }
        self.resumes.push_back((token, saved));
    }

    fn finish(&mut self, mut task: Task, said: Option<String>, started: Instant) -> Reply {
        let verified = (task.expected && !task.unchecked) || (!task.acted && task.observed);
        if !verified {
            if let Some(app) = task.app.clone() {
                if self.sessions.contains_key(&app) {
                    let focused = self.tree(&app, &task).ok().and_then(|t| El::focused(&t));
                    if let Some(el) = focused.filter(|el| !el.secure()) {
                        task.report.push(format!(
                            "read focused {} \"{}\"",
                            el.role,
                            clip(&el.shown_value(), 120)
                        ));
                    }
                }
            }
        }
        if let Some(said) = said {
            task.report.push(format!("done \"{}\"", clip(&said, 300)));
        }
        let status = if verified {
            Status::Ok
        } else {
            Status::Unverified
        };
        let mut text = format!(
            "{}  {}  {} turn{}  {} step{}  {:.2} s",
            status.word(),
            clip(&task.goal.replace('\n', " / "), 60),
            task.turns,
            if task.turns == 1 { "" } else { "s" },
            task.posted.len(),
            if task.posted.len() == 1 { "" } else { "s" },
            started.elapsed().as_secs_f64()
        );
        if !task.report.is_empty() {
            let from = task.report.len().saturating_sub(6);
            text.push('\n');
            text.push_str(&task.report[from..].join("   "));
        }
        Reply {
            status,
            text: clip(&text, RECEIPT_CHARS),
        }
    }

    /// The fail receipt, and the token that continues from the first step
    /// that did not post.
    fn stopped(&mut self, mut task: Task, stop: Stop, line: &str, started: Instant) -> Reply {
        let why = match stop {
            Stop::Failed(why) | Stop::Ended(why) => why,
            Stop::Cancelled { .. } => "killed".into(),
            Stop::Corrected(_) => "paused by owner".into(),
        };
        let at = match task.may {
            Some(n) => n,
            None => (task.posted.last().copied().unwrap_or(0) + 1).min(task.total.max(1)),
        };
        let mut text = format!(
            "fail step {at}/{} {}: {}",
            task.total.max(at),
            clip(line, 60),
            clip(&why, 300)
        );
        if !task.posted.is_empty() {
            text.push_str(&format!("  posted: {}", ranges(&task.posted)));
        }
        if let Some(n) = task.may {
            text.push_str(&format!("  may have posted: {n}"));
        }
        let from = task
            .may
            .map_or_else(|| task.posted.last().copied().unwrap_or(0) + 1, |n| n + 1);
        if from <= task.total {
            let left: Vec<usize> = (from..=task.total).collect();
            text.push_str(&format!("  not run: {}", ranges(&left)));
        }
        if started.elapsed() > BUDGET {
            text.push_str("  (time limit)");
        }
        let token = token();
        text.push_str(&format!("  resume={token}"));
        if let Some(program) = &mut task.program {
            // Lines before the first unposted step have run; a step in flight
            // is never sent again.
            let done = from - 1;
            let mut seen = 0;
            let mut keep = VecDeque::new();
            for (line, raw) in program.drain(..) {
                seen += usize::from(is_step(&line.compiled));
                if seen > done || (seen == done && !is_step(&line.compiled)) {
                    keep.push_back((line, raw));
                }
            }
            *program = keep;
        }
        task.step = from - 1;
        if task.program.is_none() {
            task.total = task.step;
        }
        task.may = None;
        task.turns = 0;
        self.save(token, Saved { task, asked: None });
        Reply {
            status: Status::Fail,
            text: clip_receipt(&text),
        }
    }
}

/// Rebinds the session's handles to `tree` and records what the model is told.
fn remember(session: &mut Session, app: &str, tree: &str, step: Option<&str>) -> String {
    let cx = Context {
        app,
        window: "w1",
        gated,
    };
    let text = match step {
        Some(step) => session.table.after(&cx, tree, step),
        None => session.table.full(&cx, tree),
    };
    session.seen = tree.to_string();
    // A full digest starts with "vN App", a delta with "vN after".
    if text.split_whitespace().nth(1).is_none_or(|w| w != "after") {
        session.shown.clear();
    }
    for line in text.lines() {
        if let Some(gone) = line.strip_prefix("- e").and_then(|n| n.parse::<u32>().ok()) {
            session.shown.remove(&gone);
        }
        for entry in line.split("[e").skip(1) {
            let Some((id, rest)) = entry.split_once(']') else {
                continue;
            };
            let digits = id.trim_end_matches(['*', '!', '-']);
            let name = rest.split_once('"').and_then(|(_, r)| r.split_once('"'));
            if let (Ok(handle), Some((name, _))) = (digits.parse(), name) {
                session.shown.insert(handle, name.to_string());
            }
        }
    }
    text
}

/// Whether the digest marks a row of this name `!`.
fn gated(name: &str) -> bool {
    risk::would_confirm(
        "",
        &risk::Row {
            role: "Button",
            name,
            desc: "",
        },
    )
}

/// One element line of the engine's tree.
#[derive(Clone)]
struct El {
    role: String,
    title: String,
    value: String,
    desc: String,
    /// The text inside an unnamed control.
    inner: String,
    frame: Option<(f64, f64, f64, f64)>,
    presses: bool,
    focused: bool,
}

/// Takes ` key="..."` off the front of `rest`, keeping the printer's escapes.
fn quoted<'a>(rest: &mut &'a str, key: &str) -> Option<&'a str> {
    let text = rest.strip_prefix(key)?.strip_prefix('"')?;
    let bytes = text.as_bytes();
    let end = (0..bytes.len()).find(|&i| bytes[i] == b'"' && (i == 0 || bytes[i - 1] != b'\\'))?;
    *rest = &text[end + 1..];
    Some(&text[..end])
}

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

/// A quoted string of the tree without the printer's escapes.
fn unescaped(s: &str) -> String {
    visible(&s.replace("\\n", "\n").replace("\\\"", "\""))
}

fn frame_of(body: &str) -> Option<(f64, f64, f64, f64)> {
    let after = &body[body.rfind('"').map_or(0, |i| i + 1)..];
    let (_, rest) = after.split_once(" @(")?;
    let (frame, _) = rest.split_once(')')?;
    let v: Vec<f64> = frame
        .split([',', ' ', 'x'])
        .filter_map(|p| p.parse().ok())
        .collect();
    match v[..] {
        [x, y, w, h] => Some((x, y, w, h)),
        _ => None,
    }
}

impl El {
    fn parse(body: &str) -> Self {
        let mut body = body.trim_end();
        let focused = body.ends_with(" focused");
        body = body.strip_suffix(" focused").unwrap_or(body);
        body = body.strip_suffix(" disabled").unwrap_or(body);
        let split = body.find(' ').unwrap_or(body.len());
        let mut rest = &body[split..];
        let title = quoted(&mut rest, " ").map(unescaped).unwrap_or_default();
        let value = quoted(&mut rest, " value=")
            .map(unescaped)
            .unwrap_or_default();
        let desc = quoted(&mut rest, " desc=")
            .map(unescaped)
            .unwrap_or_default();
        let presses = rest.split_once(" actions=").is_some_and(|(_, actions)| {
            actions
                .split(',')
                .any(|a| matches!(a, "press" | "confirm" | "pick" | "showmenu" | "open"))
        });
        Self {
            role: body[..split].to_string(),
            title,
            value,
            desc,
            inner: String::new(),
            frame: frame_of(body),
            presses,
            focused,
        }
    }

    /// The element `id` in `tree`; empty when it is not there.
    fn of(tree: &str, id: &str) -> Self {
        let indent = |l: &str| l.len() - l.trim_start_matches(' ').len();
        let mut lines = tree.lines();
        while let Some(line) = lines.next() {
            let Some((_, body)) = element(line).filter(|(found, _)| *found == id) else {
                continue;
            };
            let mut el = Self::parse(body);
            if el.title.is_empty() && el.desc.is_empty() {
                let depth = indent(line);
                let inner: Vec<String> = lines
                    .take_while(|l| element(l).is_none() || indent(l) > depth)
                    .filter_map(element)
                    .map(|(_, body)| Self::parse(body))
                    .filter(|child| child.role == "StaticText")
                    .map(|child| child.title)
                    .collect();
                el.inner = inner.join(" ");
            }
            return el;
        }
        Self::parse("")
    }

    /// The focused field, else the only focused element.
    fn focused(tree: &str) -> Option<Self> {
        let mut focused: Vec<Self> = tree
            .lines()
            .filter_map(element)
            .map(|(_, body)| Self::parse(body))
            .filter(|el| el.focused)
            .collect();
        match focused.iter().position(|el| el.role.starts_with("Text")) {
            Some(i) => Some(focused.swap_remove(i)),
            None => (focused.len() == 1).then(|| focused.remove(0)),
        }
    }

    fn label(&self) -> String {
        [&self.title, &self.desc, &self.inner]
            .into_iter()
            .find(|s| !s.is_empty())
            .cloned()
            .unwrap_or_default()
    }

    fn shown_value(&self) -> String {
        let field = matches!(
            self.role.as_str(),
            "TextField" | "TextArea" | "ComboBox" | "SearchField"
        );
        if self.value.is_empty() && !field {
            self.label()
        } else {
            self.value.clone()
        }
    }

    fn actionable(&self) -> bool {
        self.presses
            || matches!(
                self.role.as_str(),
                "Button"
                    | "CheckBox"
                    | "RadioButton"
                    | "PopUpButton"
                    | "MenuButton"
                    | "MenuItem"
                    | "Slider"
                    | "Link"
                    | "Tab"
                    | "Switch"
                    | "Cell"
            )
    }

    fn secure(&self) -> bool {
        self.role.contains("Secure")
            || self.role.contains("Password")
            || (!self.value.is_empty() && self.value.chars().all(|c| matches!(c, '•' | '●')))
    }

    fn row(&self) -> risk::Row<'_> {
        let name = if self.title.is_empty() {
            &self.inner
        } else {
            &self.title
        };
        risk::Row {
            role: &self.role,
            name,
            desc: &self.desc,
        }
    }
}

/// Each sheet or alert of a tree: what it says, and the ids inside it.
fn dialogs(tree: &str) -> Vec<(String, Vec<&str>)> {
    let indent = |l: &str| l.len() - l.trim_start_matches(' ').len();
    let lines: Vec<&str> = tree.lines().collect();
    let mut out = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let Some((id, el)) = element(line)
            .map(|(id, body)| (id, El::parse(body)))
            .filter(|(_, el)| ["Sheet", "Dialog", "Alert"].contains(&el.role.as_str()))
        else {
            continue;
        };
        let (mut says, mut ids) = (format!("{} {}", el.role, el.label()), vec![id]);
        let inside = lines[i + 1..]
            .iter()
            .take_while(|l| element(l).is_none() || indent(l) > indent(line));
        for (id, body) in inside.filter_map(|l| element(l)) {
            let child = El::parse(body);
            ids.push(id);
            if child.role == "StaticText" {
                says.push(' ');
                says.push_str(&child.title);
            }
        }
        out.push((says, ids));
    }
    out
}

/// Whether `tree` has a sheet that `seen` did not, and `id` is not in one.
fn covered(seen: &str, tree: &str, id: &str) -> bool {
    let now = dialogs(tree);
    let sheets = || now.iter().filter(|(says, _)| says.starts_with("Sheet "));
    let before = dialogs(seen);
    sheets().any(|(says, _)| !before.iter().any(|(b, _)| b == says))
        && !sheets().any(|(_, ids)| ids.contains(&id))
}

fn holds_secure(tree: &str) -> bool {
    tree.lines()
        .filter_map(element)
        .any(|(_, body)| El::parse(body).secure())
}

/// A reply as the log keeps it. With a secure field in the window any text in
/// it may be that field's value, so only verbs and ids are kept.
fn loggable(reply: &str, secure: bool) -> String {
    const TOOLS: [&str; 4] = ["set_value", "type_text", "press_key", "element_action"];
    if !secure {
        return reply.to_string();
    }
    let kept = |word: &&str| {
        let id = word.strip_prefix('e');
        VERBS.contains(word)
            || TOOLS.contains(word)
            || id.is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
    };
    let lines: Vec<String> = reply
        .lines()
        .map(|line| {
            let words = line.split(|c: char| !c.is_ascii_alphanumeric() && c != '_');
            words.filter(kept).collect::<Vec<_>>().join(" ")
        })
        .collect();
    format!(
        "secure field in the window, verbs and ids only:\n{}",
        lines.join("\n")
    )
}

fn text_of_find(step: &Value) -> String {
    step["find"].as_str().unwrap_or_default().to_string()
}

fn is_step(compiled: &Compiled) -> bool {
    matches!(
        compiled,
        Compiled::Steps { .. } | Compiled::Look(_) | Compiled::Shortcut { .. }
    )
}

fn opens_an_app(compiled: &Compiled) -> bool {
    matches!(compiled, Compiled::Steps { steps, .. }
        if steps.iter().any(|s| s["tool"].as_str().is_some_and(|t| t.ends_with("start_session"))))
}

/// The lines of a goal that parses fully as commands.
fn program(goal: &str) -> Option<VecDeque<(Line, String)>> {
    let mut source = Source::of(channel().1, Format::Lines);
    source.take(TurnEvent::Text(goal.to_string())).ok()?;
    source.take(TurnEvent::Done { cut: false }).ok()?;
    let lines: VecDeque<(Line, String)> = source
        .queue
        .into_iter()
        .map(|(line, raw)| line.ok().map(|l| (l, raw)))
        .collect::<Option<_>>()?;
    let written = goal.lines().filter(|l| !l.trim().is_empty()).count();
    (!lines.is_empty() && lines.len() == written).then_some(lines)
}

/// The installed app a task names: "in Calculator", "open text edit".
fn named_app(task: &str) -> Option<String> {
    let words: Vec<&str> = task
        .split(|c: char| !c.is_alphanumeric() && c != '.')
        .map(|w| w.trim_matches('.'))
        .filter(|w| !w.is_empty())
        .collect();
    let mut found: Vec<(bool, bool, String)> = Vec::new();
    let mut i = 0;
    while i < words.len() {
        let longest = (1..=4.min(words.len() - i))
            .rev()
            .find_map(|n| policy::installed_app(&words[i..i + n].join(" ")).map(|app| (n, app)));
        let Some((n, app)) = longest else {
            i += 1;
            continue;
        };
        let cued = i > 0
            && ["in", "open", "on", "using", "with", "into"]
                .contains(&words[i - 1].to_lowercase().as_str());
        let capital = words[i].starts_with(char::is_uppercase);
        found.push((cued, capital, app));
        i += n;
    }
    // "in X" beats a capitalised word, which beats a lone plain one.
    let pick = |f: &dyn Fn(&(bool, bool, String)) -> bool| {
        found.iter().rev().find(|x| f(x)).map(|x| x.2.clone())
    };
    pick(&|x| x.0)
        .or_else(|| pick(&|x| x.1))
        .or_else(|| (found.len() == 1).then(|| found[0].2.clone()))
}

fn app_paths() -> String {
    let mut ps = Command::new("ps");
    ps.args(["-Axo", "comm="])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    model::spawn(&mut ps)
        .and_then(std::process::Child::wait_with_output)
        .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
        .unwrap_or_default()
}

fn app_running(app: &str) -> bool {
    let bundle = format!("/{}.app/contents/macos/", app.to_lowercase());
    app_paths().to_lowercase().contains(&bundle)
}

/// Apps with a window the owner could mean, for a task that names none.
fn running_apps() -> Vec<String> {
    let mut apps: Vec<String> = app_paths()
        .lines()
        .filter(|l| l.starts_with("/Applications/") || l.starts_with("/System/Applications/"))
        .filter_map(|l| {
            let bundle = l.split_once(".app/Contents/MacOS/")?.0;
            Some(bundle.rsplit('/').next()?.to_string())
        })
        .collect();
    apps.sort();
    apps.dedup();
    apps.truncate(20);
    apps
}

/// The task block and the screen block; the prompt is the planner's own.
fn message(task: &Task, feedback: &str, screen: &str) -> String {
    let mut out = format!("task: {}\n", clip(&task.goal, 600));
    if !task.notes.is_empty() {
        out.push_str(&format!("notes: {}\n", task.notes.join("; ")));
    }
    for words in &task.corrections {
        out.push_str(&format!("correction: {}\n", clip(words, 300)));
    }
    if !task.history.is_empty() {
        let from = task.history.len().saturating_sub(HISTORY);
        out.push_str(&format!("so far:\n{}\n", task.history[from..].join("\n")));
    }
    if !feedback.is_empty() {
        out.push_str(&format!("{}\n", feedback.trim()));
    }
    out.push_str(&format!("screen:\n{}", screen.trim_end()));
    out
}

/// `1-4` or `1, 3-4`.
fn ranges(steps: &[usize]) -> String {
    let mut out: Vec<(usize, usize)> = Vec::new();
    for &n in steps {
        match out.last_mut() {
            Some((_, end)) if *end + 1 == n => *end = n,
            _ => out.push((n, n)),
        }
    }
    out.iter()
        .map(|&(a, b)| {
            if a == b {
                a.to_string()
            } else {
                format!("{a}-{b}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max - 1).collect();
    format!("{cut}…")
}

/// The resume token is last and must survive the cut.
fn clip_receipt(text: &str) -> String {
    match text.rsplit_once("  resume=") {
        Some((head, token)) if text.chars().count() > RECEIPT_CHARS => {
            format!("{}  resume={token}", clip(head, RECEIPT_CHARS - 20))
        }
        _ => text.to_string(),
    }
}

fn fail(text: &str) -> Reply {
    Reply {
        status: Status::Fail,
        text: text.to_string(),
    }
}

/// Unguessable enough that one caller does not continue another's task.
fn token() -> String {
    use std::hash::{BuildHasher as _, Hasher as _};
    let random = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    format!("r_{:08x}", random as u32)
}

/// Nanoseconds on the clock Tandem.app stamps with.
#[cfg(target_os = "macos")]
fn uptime_ns() -> u64 {
    extern "C" {
        fn clock_gettime_nsec_np(clock: u32) -> u64;
    }
    const CLOCK_UPTIME_RAW: u32 = 8;
    // SAFETY: takes a clock id by value and returns a number.
    unsafe { clock_gettime_nsec_np(CLOCK_UPTIME_RAW) }
}

#[cfg(not(target_os = "macos"))]
fn uptime_ns() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

/// `~/Library/Application Support/Tandem`, or `TANDEM_SUPPORT_DIR`.
pub fn support_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("TANDEM_SUPPORT_DIR") {
        return Ok(PathBuf::from(dir));
    }
    let home = std::env::var_os("HOME").ok_or_else(|| anyhow!("HOME is not set"))?;
    Ok(Path::new(&home).join("Library/Application Support/Tandem"))
}

/// Takes `control.sock` in `dir` (0700, socket 0600). The lock keeps a second
/// agent from unlinking the first one's socket.
pub fn listen(dir: &Path) -> Result<(UnixListener, std::fs::File)> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    let lock = std::fs::File::options()
        .create(true)
        .append(true)
        .open(dir.join("agent.lock"))?;
    lock.try_lock()
        .map_err(|_| anyhow!("another agent is running"))?;
    let path = dir.join("control.sock");
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    let listener =
        UnixListener::bind(&path).with_context(|| format!("binding {}", path.display()))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    Ok((listener, lock))
}

/// Answers `control.sock` callers, one thread each, so busy is immediate.
/// `headless` agents quit when the app's own agent asks them to.
pub fn serve(listener: UnixListener, front: Front, headless: bool) {
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let front = front.clone();
        std::thread::spawn(move || {
            if let Err(e) = answer(stream, &front, headless) {
                eprintln!("ocu-guard: control: {e:#}");
            }
        });
    }
}

fn answer(mut stream: UnixStream, front: &Front, headless: bool) -> Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(());
    }
    let msg: Value = serde_json::from_str(&line).context("not a request")?;
    let out = match msg["t"].as_str() {
        Some("task") => {
            let (ticket, reply) = front.submit(Request::parse(&msg));
            let answered = Arc::new(AtomicBool::new(false));
            if let Some(ticket) = ticket {
                // A caller that hangs up no longer wants its task to act.
                let (front, answered) = (front.clone(), Arc::clone(&answered));
                std::thread::spawn(move || {
                    let mut rest = String::new();
                    while matches!(reader.read_line(&mut rest), Ok(n) if n > 0) {}
                    if !answered.load(Ordering::SeqCst) {
                        front.cancel(Some(ticket));
                    }
                });
            }
            let reply = reply.recv().context("the agent stopped")?;
            answered.store(true, Ordering::SeqCst);
            json!({ "t": "receipt", "status": reply.status.word(), "receipt": reply.text })
        }
        Some("kill") => {
            front.cancel(None);
            json!({ "t": "ok" })
        }
        Some("quit") if headless => {
            front.quit();
            json!({ "t": "ok" })
        }
        _ => json!({ "t": "refused" }),
    };
    writeln!(stream, "{out}")?;
    stream.shutdown(std::net::Shutdown::Both).ok();
    Ok(())
}

/// What `do` and the MCP server pass to an agent they start.
#[derive(Default)]
struct Start {
    policy: Option<PathBuf>,
    log: Option<PathBuf>,
    command: Vec<String>,
}

impl Start {
    fn is_default(&self) -> bool {
        self.policy.is_none() && self.log.is_none() && self.command.is_empty()
    }

    fn args(&self) -> Vec<std::ffi::OsString> {
        let mut args: Vec<std::ffi::OsString> = vec!["agent".into(), "--headless".into()];
        for (flag, path) in [("--policy", &self.policy), ("--log", &self.log)] {
            if let Some(path) = path {
                args.extend([flag.into(), path.into()]);
            }
        }
        if !self.command.is_empty() {
            args.push("--".into());
            args.extend(self.command.iter().map(Into::into));
        }
        args
    }
}

/// Connects to the agent, starting a headless one if none listens.
fn dial(start: &Start) -> Result<UnixStream> {
    let dir = support_dir()?;
    let path = dir.join("control.sock");
    if let Ok(stream) = UnixStream::connect(&path) {
        if !start.is_default() {
            bail!("an agent is already running with its own policy, log and server");
        }
        return Ok(stream);
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let errors = std::fs::File::options()
        .create(true)
        .append(true)
        .open(dir.join("agent.log"))?;
    let mut child = Command::new(std::env::current_exe()?)
        .args(start.args())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(errors)
        // Ctrl-C in the caller's terminal is not for the agent.
        .process_group(0)
        .spawn()
        .context("starting the agent")?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut exited = None;
    loop {
        if let Ok(stream) = UnixStream::connect(&path) {
            return Ok(stream);
        }
        // Another caller's agent may win the lock; then its socket appears
        // shortly after ours has exited.
        if exited.is_none() && child.try_wait()?.is_some() {
            exited = Some(Instant::now() + Duration::from_secs(1));
        }
        if Instant::now() > exited.unwrap_or(deadline) {
            let log = std::fs::read_to_string(dir.join("agent.log")).unwrap_or_default();
            bail!(
                "the agent did not start: {}",
                log.lines().last().unwrap_or("see agent.log")
            );
        }
        std::thread::sleep(SLICE);
    }
}

fn exchange(mut stream: UnixStream, request: &Value) -> Result<Value> {
    writeln!(stream, "{request}")?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    serde_json::from_str(&line).context("the agent sent no receipt")
}

/// `ocu-guard do "task"`.
pub fn do_command(mut args: impl Iterator<Item = String>) -> Result<i32> {
    let mut start = Start::default();
    let mut request = json!({ "t": "task" });
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| anyhow!("{arg} needs a value"));
        match arg.as_str() {
            "--app" | "--id" | "--resume" | "--answer" => {
                let value = value()?;
                request[&arg[2..]] = json!(value);
            }
            "--policy" => start.policy = Some(std::path::absolute(value()?)?),
            "--log" => start.log = Some(std::path::absolute(value()?)?),
            "--" => start.command = args.by_ref().collect(),
            _ if request.get("goal").is_none() && !arg.starts_with("--") => {
                request["goal"] = json!(arg);
            }
            _ => bail!("unexpected argument \"{arg}\""),
        }
    }
    if request.get("goal").is_none() && request.get("resume").is_none() {
        bail!("do needs a task");
    }
    let out = exchange(dial(&start)?, &request)?;
    println!("{}", out["receipt"].as_str().unwrap_or("no receipt"));
    Ok(Status::exit_code(
        out["status"].as_str().unwrap_or_default(),
    ))
}

/// `ocu-guard agent`: with Tandem.app on stdio, or `--headless`.
pub fn agent_command(mut args: impl Iterator<Item = String>) -> Result<i32> {
    let mut start = Start::default();
    let mut headless = false;
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .map(PathBuf::from)
                .ok_or_else(|| anyhow!("{arg} needs a value"))
        };
        match arg.as_str() {
            "--headless" => headless = true,
            "--policy" => start.policy = Some(value()?),
            "--log" => start.log = Some(value()?),
            "--" => start.command = args.by_ref().collect(),
            _ => bail!("unexpected argument \"{arg}\""),
        }
    }
    let policy = Policy::load(start.policy.as_deref())?;
    let format = Format::parse(std::env::var("OCU_PLANNER_FORMAT").ok().as_deref())?;
    if start.command.is_empty() {
        start.command = vec![default_server()?, "mcp".into()];
    }
    let dir = support_dir()?;
    let (listener, _held) = match listen(&dir) {
        Ok(taken) => taken,
        // The app's agent takes over from one a command line started.
        Err(e) if !headless => {
            let stream = UnixStream::connect(dir.join("control.sock")).map_err(|_| e)?;
            if exchange(stream, &json!({ "t": "quit" }))?["t"] != "ok" {
                bail!("another Tandem agent is running");
            }
            let deadline = Instant::now() + BUDGET;
            loop {
                match listen(&dir) {
                    Ok(taken) => break taken,
                    Err(e) if Instant::now() > deadline => return Err(e),
                    Err(_) => std::thread::sleep(POLL_GAP),
                }
            }
        }
        Err(e) => return Err(e),
    };
    let (mut agent, front) = Agent::new(policy, start.log, start.command)?;
    // Warm before the first task. Without claude, command-line goals still run.
    match Pool::new(model::Config::new(format.prompt()).with_overrides()) {
        Ok(pool) => agent.planner = Some(Box::new(Warm::new(pool))),
        Err(e) => eprintln!("ocu-guard: no planner model: starting claude: {e}"),
    }
    agent.format = format;
    if !headless {
        front.connect_app(|msg| {
            let mut out = std::io::stdout().lock();
            // An app that is gone closes stdin too, which ends the agent.
            let _ = writeln!(out, "{msg}").and_then(|()| out.flush());
        });
        let app = front.clone();
        std::thread::spawn(move || {
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                if let Ok(msg) = serde_json::from_str::<Value>(&line) {
                    app.app_message(&msg);
                }
            }
            app.cancel(None);
            app.quit();
        });
    }
    let callers = front.clone();
    std::thread::spawn(move || serve(listener, callers, headless));
    agent.work();
    // Connection threads may still be writing the last receipt.
    std::thread::sleep(Duration::from_millis(200));
    Ok(0)
}

/// One `tandem_do` call in progress.
#[derive(Default)]
struct Calling {
    stream: Option<UnixStream>,
    cancelled: bool,
}

/// The bundle's MCP server: one tool, `tandem_do`, passed to the agent.
pub fn tandem_mcp(policy: Option<PathBuf>, log: Option<PathBuf>) -> Result<i32> {
    let start = Arc::new(Start {
        policy,
        log,
        command: Vec::new(),
    });
    let out = Arc::new(Mutex::new(std::io::stdout()));
    let send = |out: &Mutex<std::io::Stdout>, msg: Value| {
        let mut out = lock(out);
        // A client that is gone ends the server at its closed input.
        let _ = writeln!(out, "{msg}").and_then(|()| out.flush());
    };
    // Calls in progress by request id.
    let calls: Arc<Mutex<HashMap<String, Calling>>> = Arc::default();
    let mut threads = Vec::new();
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let method = msg["method"].as_str().unwrap_or_default();
        if method == "notifications/cancelled" {
            let id = msg["params"]["requestId"].to_string();
            if let Some(call) = lock(&calls).get_mut(&id) {
                call.cancelled = true;
                if let Some(stream) = &call.stream {
                    stream.shutdown(std::net::Shutdown::Both).ok();
                }
            }
            continue;
        }
        let Some(id) = msg.get("id").cloned() else {
            continue;
        };
        let reply = |result: Value| json!({ "jsonrpc": "2.0", "id": id, "result": result });
        match method {
            "initialize" => send(
                &out,
                reply(json!({
                    "protocolVersion": "2025-06-18",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "tandem", "version": env!("CARGO_PKG_VERSION") },
                })),
            ),
            "ping" => send(&out, reply(json!({}))),
            "tools/list" => {
                let tool: Value = serde_json::from_str(TANDEM_TOOL)?;
                send(&out, reply(json!({ "tools": [tool] })));
            }
            "tools/call" => {
                let name = msg["params"]["name"].as_str().unwrap_or_default();
                if name != "tandem_do" {
                    let text = format!("unknown tool \"{name}\"");
                    send(&out, reply(super::failure(&text)));
                    continue;
                }
                let mut request = msg["params"]["arguments"].clone();
                if !request.is_object() {
                    request = json!({});
                }
                request["t"] = json!("task");
                let (out, calls, start) =
                    (Arc::clone(&out), Arc::clone(&calls), Arc::clone(&start));
                let key = id.to_string();
                lock(&calls).insert(key.clone(), Calling::default());
                threads.push(std::thread::spawn(move || {
                    let outcome = dial(&start).and_then(|stream| {
                        if let Some(call) = lock(&calls).get_mut(&key) {
                            if call.cancelled {
                                bail!("cancelled before the task was sent");
                            }
                            call.stream = Some(stream.try_clone()?);
                        }
                        exchange(stream, &request)
                    });
                    // A cancelled call is owed no reply.
                    if lock(&calls).remove(&key).is_some_and(|c| c.cancelled) {
                        return;
                    }
                    let result = match outcome {
                        Ok(receipt) => {
                            let failed =
                                matches!(receipt["status"].as_str(), Some("fail" | "busy"));
                            json!({
                                "content": [{ "type": "text", "text": receipt["receipt"] }],
                                "isError": failed,
                            })
                        }
                        Err(e) => super::failure(&format!("{e:#}")),
                    };
                    send(
                        &out,
                        json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                    );
                }));
            }
            _ => send(
                &out,
                json!({ "jsonrpc": "2.0", "id": id,
                        "error": { "code": -32601, "message": "unknown method" } }),
            ),
        }
    }
    for thread in threads {
        thread.join().map_err(|_| anyhow!("a call panicked"))?;
    }
    Ok(0)
}
