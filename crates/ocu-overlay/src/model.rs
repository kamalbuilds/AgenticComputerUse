//! The planner model: warm claude processes speaking stream-json, with no
//! tools, that write Tandem lines.

/// What a running model turn reports, in order.
#[derive(Debug, Clone, PartialEq)]
pub enum TurnEvent {
    /// Text the model just wrote; one line may span several deltas.
    Text(String),
    /// Token counts for the turn, as the API reported them: once as the reply
    /// starts and again with its final figures. The last one stands.
    Usage(Usage),
    /// The turn ended; `cut` when it stopped at its token limit.
    Done { cut: bool },
    /// The process failed or went silent; the turn is over.
    Failed(String),
}

/// Tokens one turn used.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub input: u64,
    pub cache_read: u64,
    pub cache_creation: u64,
    pub output: u64,
}

use std::io::{self, BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

/// How long a retired process gets to act on its interrupt before it is killed.
const CANCEL_GRACE: Duration = Duration::from_millis(300);

/// What the pool starts its processes with.
#[derive(Debug, Clone)]
pub struct Config {
    pub program: PathBuf,
    pub model: String,
    pub escalation_model: String,
    /// The cached prefix: grammar card, examples and rules.
    pub system_prompt: String,
    pub extra_args: Vec<String>,
    /// A turn fails after this long without a line of output.
    pub silence: Duration,
    /// The draft slot is not filled once a warm process is bigger than this.
    pub draft_rss_cap_kb: u64,
}

impl Config {
    pub fn new(system_prompt: impl Into<String>) -> Self {
        Self {
            program: "claude".into(),
            model: "haiku".into(),
            escalation_model: "sonnet".into(),
            system_prompt: system_prompt.into(),
            extra_args: Vec::new(),
            silence: Duration::from_secs(30),
            draft_rss_cap_kb: 250 * 1024,
        }
    }

    /// The planner from OCU_PLANNER_PROGRAM and OCU_PLANNER_MODEL, else from
    /// `program=` and `model=` lines in ~/.config/ocu/planner.conf. The model
    /// replaces the escalation model too: another vendor has no haiku/sonnet pair.
    pub fn with_overrides(mut self) -> Self {
        let file = std::env::var_os("HOME")
            .and_then(|home| {
                std::fs::read_to_string(PathBuf::from(home).join(".config/ocu/planner.conf")).ok()
            })
            .unwrap_or_default();
        self.apply(
            |key| std::env::var(format!("OCU_PLANNER_{}", key.to_uppercase())).ok(),
            &file,
        );
        self
    }

    fn apply(&mut self, env: impl Fn(&str) -> Option<String>, file: &str) {
        let get = |key: &str| {
            env(key)
                .or_else(|| {
                    file.lines().find_map(|line| {
                        let value = line.trim().strip_prefix(key)?.trim_start().strip_prefix('=')?;
                        Some(value.trim().to_string())
                    })
                })
                .filter(|value| !value.is_empty())
        };
        if let Some(program) = get("program") {
            self.program = program.into();
        }
        if let Some(model) = get("model") {
            self.escalation_model = model.clone();
            self.model = model;
        }
    }
}

#[cfg(test)]
mod overrides {
    use super::Config;

    #[test]
    fn env_beats_file_and_model_sets_both() {
        let file = "# planner\nprogram = /bin/planner\nmodel=subq/subq-savant-latest\n";
        let mut config = Config::new("");
        config.apply(|key| (key == "program").then(|| "/env/planner".to_string()), file);
        assert_eq!(config.program.to_str(), Some("/env/planner"));
        assert_eq!(config.model, "subq/subq-savant-latest");
        assert_eq!(config.escalation_model, "subq/subq-savant-latest");

        let mut plain = Config::new("");
        plain.apply(|_| None, "");
        assert_eq!((plain.program.to_str(), plain.model.as_str()), (Some("claude"), "haiku"));
        assert_eq!(plain.escalation_model, "sonnet");
    }
}

/// The process in each slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pids {
    pub active: Option<u32>,
    pub spare: Option<u32>,
    pub draft: Option<u32>,
}

/// macOS marks a new pipe close-on-exec only after making it, so two spawns at
/// once can hand one child the other's pipe, which then never reaches its end.
static SPAWNING: Mutex<()> = Mutex::new(());

/// Every spawn of a process that may run beside the pool goes through here.
pub fn spawn(command: &mut Command) -> io::Result<Child> {
    let _one = SPAWNING.lock().unwrap_or_else(PoisonError::into_inner);
    command.spawn()
}

/// Resident memory of a process, if `ps` can tell.
pub fn rss_kb(pid: u32) -> Option<u64> {
    let mut ps = Command::new("ps");
    ps.args(["-o", "rss=", "-p", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let out = spawn(&mut ps).ok()?.wait_with_output().ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

struct Worker {
    pid: u32,
    child: Mutex<Child>,
    stdin: Mutex<Option<ChildStdin>>,
    lines: Mutex<Receiver<String>>,
    retired: AtomicBool,
}

impl Worker {
    fn write(&self, message: &Value) -> io::Result<()> {
        match self.stdin.lock().unwrap().as_mut() {
            Some(stdin) => stdin.write_all(format!("{message}\n").as_bytes()),
            None => Err(io::ErrorKind::BrokenPipe.into()),
        }
    }

    fn kill(&self) {
        let mut child = self.child.lock().unwrap();
        let _ = child.kill();
        let _ = child.wait();
    }

    /// Interrupts and ends the process; it never takes another turn.
    fn retire(self: Arc<Self>) {
        if self.retired.swap(true, Ordering::SeqCst) {
            return;
        }
        // Best effort: a dead process has nothing left to interrupt.
        let _ = self.write(&json!({
            "type": "control_request",
            "request_id": "abort",
            "request": {"subtype": "interrupt"},
        }));
        self.stdin.lock().unwrap().take();
        thread::spawn(move || {
            thread::sleep(CANCEL_GRACE);
            self.kill();
        });
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.kill();
    }
}

#[derive(Default)]
struct Slots {
    active: Option<Arc<Worker>>,
    spare: Option<Arc<Worker>>,
    draft: Option<Arc<Worker>>,
    voice: bool,
    drafted: bool,
    closed: bool,
}

struct Shared {
    config: Config,
    slots: Mutex<Slots>,
}

impl Shared {
    fn spawn(&self, model: &str) -> io::Result<Arc<Worker>> {
        let mut command = Command::new(&self.config.program);
        command
            .args(["-p", "--verbose", "--include-partial-messages"])
            .args(["--input-format", "stream-json"])
            .args(["--output-format", "stream-json"])
            .args(["--model", model, "--effort", "low", "--tools", ""])
            .args([
                "--strict-mcp-config",
                "--mcp-config",
                r#"{"mcpServers":{}}"#,
            ])
            .args(["--setting-sources", "", "--disable-slash-commands"])
            .arg("--no-session-persistence")
            .args(["--system-prompt", &self.config.system_prompt])
            .args(&self.config.extra_args)
            // Away from any project, so no project context reaches the model.
            .current_dir(std::env::temp_dir())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = spawn(&mut command)?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("stdout is piped");
        let (send, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Arc::new(Worker {
            pid: child.id(),
            child: Mutex::new(child),
            stdin: Mutex::new(stdin),
            lines: Mutex::new(lines),
            retired: AtomicBool::new(false),
        }))
    }

    /// Retires `worker` and, if it was the planner, promotes the clean spare.
    fn discard(self: &Arc<Self>, worker: &Arc<Worker>) {
        {
            let mut slots = self.slots.lock().unwrap();
            let held =
                |slot: &Option<Arc<Worker>>| slot.as_ref().is_some_and(|w| Arc::ptr_eq(w, worker));
            if held(&slots.active) {
                slots.active = slots.spare.take();
            } else if held(&slots.spare) {
                slots.spare = None;
            } else if held(&slots.draft) {
                slots.draft = None;
                slots.drafted = false;
            }
        }
        worker.clone().retire();
        self.refill();
    }

    fn refill(self: &Arc<Self>) {
        let shared = Arc::downgrade(self);
        thread::spawn(move || {
            if let Some(shared) = shared.upgrade() {
                shared.fill();
            }
        });
    }

    /// Starts whatever idle process is missing. Spawns outside the lock, so
    /// a swap never waits for one.
    fn fill(&self) {
        let wants_spare = |s: &Slots| !s.closed && s.spare.is_none();
        let wants_draft = |s: &Slots| !s.closed && s.voice && s.draft.is_none();
        if wants_spare(&self.slots.lock().unwrap()) {
            // A failed spawn leaves the slot empty; the next turn reports it.
            let worker = self.spawn(&self.config.model).ok();
            let mut slots = self.slots.lock().unwrap();
            if wants_spare(&slots) {
                slots.spare = worker;
            }
        }
        let warm: Option<Vec<u32>> = {
            let s = self.slots.lock().unwrap();
            wants_draft(&s).then(|| {
                [&s.active, &s.spare]
                    .into_iter()
                    .flatten()
                    .map(|w| w.pid)
                    .collect()
            })
        };
        // `ps` runs outside the lock too.
        let cap = self.config.draft_rss_cap_kb;
        if warm.is_some_and(|pids| {
            !pids
                .into_iter()
                .any(|p| rss_kb(p).is_some_and(|kb| kb > cap))
        }) {
            let worker = self.spawn(&self.config.model).ok();
            let mut slots = self.slots.lock().unwrap();
            if wants_draft(&slots) {
                slots.draft = worker;
            }
        }
    }

    fn send(self: &Arc<Self>, worker: Arc<Worker>, user: &str) -> Turn {
        let (send, events) = mpsc::channel();
        let message = json!({"type": "user", "message": {"role": "user", "content": user}});
        match worker.write(&message) {
            Ok(()) => {
                let (shared, worker) = (Arc::downgrade(self), worker.clone());
                let silence = self.config.silence;
                thread::spawn(move || pump(&shared, &worker, silence, &send));
            }
            Err(error) => {
                let _ = send.send(TurnEvent::Failed(format!("write to claude: {error}")));
                self.discard(&worker);
            }
        }
        Turn {
            events,
            worker: Some(worker),
            shared: Arc::downgrade(self),
        }
    }
}

/// Turns one process's output into one turn's events.
fn pump(shared: &Weak<Shared>, worker: &Arc<Worker>, silence: Duration, send: &Sender<TurnEvent>) {
    let lines = worker.lines.lock().unwrap();
    loop {
        let events = match lines.recv_timeout(silence) {
            Ok(line) => parse(&line),
            Err(RecvTimeoutError::Timeout) => vec![TurnEvent::Failed(format!(
                "claude was silent for {silence:?}"
            ))],
            Err(RecvTimeoutError::Disconnected) => vec![TurnEvent::Failed("claude exited".into())],
        };
        if worker.retired.load(Ordering::SeqCst) {
            return;
        }
        for event in events {
            let end = matches!(event, TurnEvent::Done { .. } | TurnEvent::Failed(_));
            // A cut turn makes the CLI ask the model to go on, which would
            // write the same steps again, so that process is finished too.
            let spent = matches!(event, TurnEvent::Done { cut: true } | TurnEvent::Failed(_));
            // Sent after the swap, so a turn started on seeing it lands on the
            // next process.
            if spent {
                if let Some(shared) = shared.upgrade() {
                    shared.discard(worker);
                }
            }
            // A dropped receiver still has its turn read to the end.
            let _ = send.send(event);
            if end {
                return;
            }
        }
    }
}

/// The events one line of stream-json stands for.
fn parse(line: &str) -> Vec<TurnEvent> {
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return Vec::new();
    };
    let usage = |u: &Value| {
        let n = |key: &str| u[key].as_u64().unwrap_or(0);
        TurnEvent::Usage(Usage {
            input: n("input_tokens"),
            cache_read: n("cache_read_input_tokens"),
            cache_creation: n("cache_creation_input_tokens"),
            output: n("output_tokens"),
        })
    };
    match value["type"].as_str() {
        Some("stream_event") => {
            let event = &value["event"];
            // Counted at the start too: a turn that is interrupted never
            // reports again.
            if event["type"] == "message_start" {
                return vec![usage(&event["message"]["usage"])];
            }
            match event["delta"]["text"].as_str() {
                Some(text) if event["delta"]["type"] == "text_delta" => {
                    vec![TurnEvent::Text(text.into())]
                }
                _ if event["delta"]["stop_reason"] == "max_tokens" => {
                    vec![usage(&event["usage"]), TurnEvent::Done { cut: true }]
                }
                _ => Vec::new(),
            }
        }
        Some("result") if value["is_error"] == true => {
            let why = value["result"].as_str().or(value["subtype"].as_str());
            vec![TurnEvent::Failed(why.unwrap_or("claude failed").into())]
        }
        Some("result") => vec![
            usage(&value["usage"]),
            TurnEvent::Done {
                cut: value["stop_reason"] == "max_tokens",
            },
        ],
        _ => Vec::new(),
    }
}

/// One running model turn.
pub struct Turn {
    pub events: Receiver<TurnEvent>,
    worker: Option<Arc<Worker>>,
    shared: Weak<Shared>,
}

impl Turn {
    /// The process this turn runs on; none if it could not be started.
    pub fn pid(&self) -> Option<u32> {
        self.worker.as_ref().map(|w| w.pid)
    }

    /// Interrupts the model and retires its process. An interrupted process
    /// keeps the cut turn in its transcript, so it is never used again.
    pub fn abort(&self) {
        if let (Some(shared), Some(worker)) = (self.shared.upgrade(), &self.worker) {
            shared.discard(worker);
        }
    }
}

/// Warm planner processes: the planner, a clean spare, a draft while voice is
/// on, and a cold escalation when asked. One turn at a time on each.
pub struct Pool {
    shared: Arc<Shared>,
}

impl Pool {
    pub fn new(config: Config) -> io::Result<Self> {
        let shared = Arc::new(Shared {
            config,
            slots: Mutex::default(),
        });
        let active = shared.spawn(&shared.config.model)?;
        let spare = shared.spawn(&shared.config.model)?;
        let mut slots = shared.slots.lock().unwrap();
        slots.active = Some(active);
        slots.spare = Some(spare);
        drop(slots);
        Ok(Self { shared })
    }

    /// Sends `user` to the planner.
    pub fn turn(&mut self, user: &str) -> Turn {
        let worker = {
            let mut slots = self.shared.slots.lock().unwrap();
            if slots.active.is_none() {
                slots.active = slots.spare.take();
            }
            match &slots.active {
                Some(worker) => Ok(worker.clone()),
                // Both processes were lost faster than they could be replaced.
                None => self.shared.spawn(&self.shared.config.model).inspect(|w| {
                    slots.active = Some(w.clone());
                }),
            }
        };
        self.shared.refill();
        match worker {
            Ok(worker) => self.shared.send(worker, user),
            Err(error) => {
                let (send, events) = mpsc::channel();
                let _ = send.send(TurnEvent::Failed(format!("start claude: {error}")));
                Turn {
                    events,
                    worker: None,
                    shared: Weak::new(),
                }
            }
        }
    }

    /// Retires the planner so the next turn starts on a clean process: at the
    /// end of every task, after a failed line, and at the context cap.
    pub fn swap(&mut self) {
        let active = self.shared.slots.lock().unwrap().active.clone();
        if let Some(worker) = active {
            self.shared.discard(&worker);
        }
    }

    /// Puts a cold escalation model in the planner slot until the next swap.
    /// The clean spare stays as it is.
    pub fn escalate(&mut self) -> io::Result<()> {
        let worker = self.shared.spawn(&self.shared.config.escalation_model)?;
        let old = self.shared.slots.lock().unwrap().active.replace(worker);
        if let Some(old) = old {
            old.retire();
        }
        Ok(())
    }

    /// Keeps a draft process warm while voice is on.
    pub fn set_voice(&mut self, on: bool) {
        let dropped = {
            let mut slots = self.shared.slots.lock().unwrap();
            slots.voice = on;
            if on {
                None
            } else {
                slots.drafted = false;
                slots.draft.take()
            }
        };
        if let Some(worker) = dropped {
            worker.retire();
        }
        self.shared.fill();
    }

    /// Sends a partial utterance to the draft process. None when there is no
    /// draft slot, or it already holds a draft.
    pub fn draft(&mut self, user: &str) -> Option<Turn> {
        let worker = {
            let mut slots = self.shared.slots.lock().unwrap();
            if slots.drafted {
                return None;
            }
            let worker = slots.draft.clone()?;
            slots.drafted = true;
            worker
        };
        Some(self.shared.send(worker, user))
    }

    /// The draft matched: its process becomes the planner.
    pub fn commit_draft(&mut self) {
        let old = {
            let mut slots = self.shared.slots.lock().unwrap();
            if !slots.drafted {
                return;
            }
            slots.drafted = false;
            let draft = slots.draft.take();
            std::mem::replace(&mut slots.active, draft)
        };
        if let Some(old) = old {
            old.retire();
        }
        self.shared.refill();
    }

    /// The draft missed: its process is killed and replaced.
    pub fn discard_draft(&mut self) {
        let worker = {
            let slots = self.shared.slots.lock().unwrap();
            slots.draft.clone().filter(|_| slots.drafted)
        };
        if let Some(worker) = worker {
            self.shared.discard(&worker);
        }
    }

    pub fn pids(&self) -> Pids {
        let slots = self.shared.slots.lock().unwrap();
        let pid = |slot: &Option<Arc<Worker>>| slot.as_ref().map(|w| w.pid);
        Pids {
            active: pid(&slots.active),
            spare: pid(&slots.spare),
            draft: pid(&slots.draft),
        }
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        let mut slots = self.shared.slots.lock().unwrap();
        slots.closed = true;
        let all = [slots.active.take(), slots.spare.take(), slots.draft.take()];
        drop(slots);
        for worker in all.into_iter().flatten() {
            worker.kill();
        }
    }
}
