//! ocu-guard: an MCP stdio proxy that judges every tool call against a
//! policy and logs it, and replays such a log.

#[cfg(unix)]
pub(crate) mod agent;

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context as _, Result};
use base64::Engine as _;
use ocu_overlay::model;
use ocu_overlay::policy::Policy;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const USAGE: &str = "\
ocu-guard: a policy-enforcing, logging MCP proxy

USAGE:
    ocu-guard mcp [--policy FILE] [--log FILE] [-- CMD ARGS...]
    ocu-guard replay LOG [--policy FILE] [--log FILE] [-- CMD ARGS...]
    ocu-guard run STEPS [--policy FILE] [--log FILE] [-- CMD ARGS...]
    ocu-guard do TASK [--app APP] [--id ID] [--resume TOKEN] [--answer TEXT]
                      [--policy FILE] [--log FILE] [-- CMD ARGS...]
    ocu-guard agent [--headless] [--policy FILE] [--log FILE] [-- CMD ARGS...]
    ocu-guard --version

STEPS is a file, `-` for stdin, or inline JSON.
CMD defaults to `opencomputeruse mcp`.
OCU_PLANNER_FORMAT sets what the planner model writes: lines (default) or batch-json.
With OCU_BUNDLE=1, `mcp` serves one tool, tandem_do, unless --dev is given.";

/// How long a server may stay silent once its input is closed.
const CLOSE_GRACE: Duration = Duration::from_secs(30);
/// How long an exited server's output must stay silent to count as over.
const EXIT_QUIET: Duration = Duration::from_millis(500);
/// How long one request of the guard's own may take.
const REPLY_TIMEOUT: Duration = Duration::from_secs(300);

const MAX_STEPS: usize = 50;
const BATCH_MS: u64 = 120_000;
const FIND_MS: u64 = 2_000;
const MAX_FIND_MS: u64 = 30_000;
/// How long `open` may take to launch an app.
const OPEN_TIMEOUT: Duration = Duration::from_secs(30);
const POLL_GAP: Duration = Duration::from_millis(50);
const FIND_LINES: usize = 20;
const TEXT_CHARS: usize = 20_000;
const ERROR_CHARS: usize = 500;

/// Actions that return a screenshot unless told not to.
const QUIET: &[&str] = &[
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

const BATCH_TOOL: &str = r#"{"name":"batch","description":"Run up to 50 desktop steps in order in one call and get one short line per step with its milliseconds. A step is a tool's own arguments plus \"tool\". session_id comes from the batch or from an earlier start_session step. Action steps default to screenshot:false. \"find\" picks the element for click, set_value or element_action from a fresh accessibility tree: text equal to a name, desc or value (e.g. Equals), else any text from one tree line (e.g. Button desc=\"7\"), case-insensitive. A step with \"find\" and no \"tool\" waits until it appears (or, with gone:true, disappears) and returns the matching lines. Several matches is an error, never a guess. The batch stops at the first failed step; with optional:true a step whose find never matches is skipped instead.","inputSchema":{"type":"object","required":["steps"],"properties":{"session_id":{"type":"string","description":"Filled into every step that takes a session and has none."},"timeout_ms":{"type":"integer","minimum":100,"maximum":120000,"default":120000,"description":"Budget for the whole batch; no step or tree read starts after it."},"steps":{"type":"array","minItems":1,"maxItems":50,"items":{"type":"object","additionalProperties":true,"properties":{"tool":{"type":"string","description":"Any listed tool except batch. Omit it for a wait/read step."},"find":{"type":"string","description":"Text equal to an element's name, desc or value, or a piece of one tree line without its [eN] prefix, e.g. Button desc=\"Equals\"."},"timeout_ms":{"type":"integer","minimum":0,"maximum":30000,"default":2000,"description":"How long find keeps re-reading the tree."},"gone":{"type":"boolean","default":false,"description":"Find-only step: wait until nothing matches."},"optional":{"type":"boolean","default":false,"description":"With find: skip the step instead of failing when nothing matches."},"keep_open":{"type":"boolean","default":false,"description":"start_session step, macOS: leave the app open when the session ends."}}}}}}}"#;

const GUARD_INSTRUCTIONS: &str = "ocu-guard: only the listed tools work, and a policy judges and logs every call. Use batch: one call runs up to 50 steps in order and returns one line per step with its milliseconds. A step is a tool's arguments plus \"tool\"; session_id comes from the batch or an earlier start_session step; actions default to screenshot:false. Target elements with find or element ids, never x/y coordinates: a coordinate click costs about 300 ms more. find takes an element's name, desc or value (Equals), or text from one tree line (Button desc=\"7\"). Ids read before a batch are void once it uses find. Put text into fields with set_value; type_text sends one key at a time. Send several keys in one press_key, separated by spaces. Do not ask for screenshots unless the task needs pixels. End a batch with a find-only step to read the result; it waits, and takes gone:true or optional:true.";

fn main() {
    match run() {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("ocu-guard: {e:#}");
            std::process::exit(2);
        }
    }
}

fn run() -> Result<i32> {
    let mut args = std::env::args().skip(1);
    let command = args.next().unwrap_or_default();
    match command.as_str() {
        "mcp" | "replay" | "run" => {}
        #[cfg(unix)]
        "do" => return agent::do_command(args),
        #[cfg(unix)]
        "agent" => return agent::agent_command(args),
        "--version" => {
            println!("ocu-guard {}", env!("CARGO_PKG_VERSION"));
            return Ok(0);
        }
        "--help" | "-h" => {
            println!("{USAGE}");
            return Ok(0);
        }
        _ => bail!("{USAGE}"),
    }
    let (mut policy, mut log, mut source, mut child) = (None, None, None, Vec::new());
    let mut dev = false;
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .map(PathBuf::from)
                .ok_or_else(|| anyhow!("{arg} needs a value"))
        };
        match arg.as_str() {
            "--policy" => policy = Some(value()?),
            "--log" => log = Some(value()?),
            "--dev" if command == "mcp" => dev = true,
            "--" => {
                child = args.by_ref().collect();
                if child.is_empty() {
                    bail!("no command after --");
                }
            }
            _ if command != "mcp" && source.is_none() && (arg == "-" || !arg.starts_with('-')) => {
                source = Some(arg);
            }
            _ => bail!("unexpected argument \"{arg}\"\n\n{USAGE}"),
        }
    }
    #[cfg(unix)]
    if command == "mcp" && !dev && std::env::var_os("OCU_BUNDLE").is_some_and(|v| v == "1") {
        if !child.is_empty() {
            bail!("the bundle's server takes no command");
        }
        return agent::tandem_mcp(policy, log);
    }
    // The policy loads before anything is spawned: never run unguarded.
    let policy = Policy::load(policy.as_deref())?;
    if child.is_empty() {
        child = vec![default_server()?, "mcp".into()];
    }
    match command.as_str() {
        "mcp" => proxy(Guard::new(policy, Log::open(log)?), &child),
        "replay" => {
            let source = source.ok_or_else(|| anyhow!("replay needs a LOG\n\n{USAGE}"))?;
            // Read before opening the new log, which may be the same file.
            let steps = read_steps(Path::new(&source))?;
            replay(Guard::new(policy, Log::open(log)?), &child, steps)
        }
        _ => {
            let source = source.ok_or_else(|| anyhow!("run needs STEPS\n\n{USAGE}"))?;
            let text = if source == "-" {
                std::io::read_to_string(std::io::stdin()).context("reading STEPS from stdin")?
            } else if source.starts_with(['[', '{']) {
                source
            } else {
                std::fs::read_to_string(&source).with_context(|| format!("reading {source}"))?
            };
            let mut batch: Value = serde_json::from_str(&text).context("parsing STEPS")?;
            if batch.is_array() {
                batch = json!({ "steps": batch });
            }
            run_steps(Guard::new(policy, Log::open(log)?), &child, &batch)
        }
    }
}

/// `opencomputeruse` from PATH, else from beside this executable.
fn default_server() -> Result<String> {
    let name = format!("opencomputeruse{}", std::env::consts::EXE_SUFFIX);
    let on_path = std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(&name).is_file()));
    if on_path {
        return Ok(name);
    }
    let sibling = std::env::current_exe()?.with_file_name(&name);
    if !sibling.is_file() {
        bail!("{name} is neither on PATH nor beside ocu-guard");
    }
    Ok(sibling.to_string_lossy().into_owned())
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis())
}

struct Call {
    id: Value,
    tool: Value,
    arguments: Value,
    /// Set for a call that a batch made.
    batch: Option<Value>,
}

struct Log {
    file: File,
    failed: bool,
}

impl Log {
    fn open(path: Option<PathBuf>) -> Result<Self> {
        let path = match path {
            Some(path) => path,
            None => {
                let home = std::env::var_os("HOME")
                    .ok_or_else(|| anyhow!("HOME is not set; pass --log"))?;
                let dir = Path::new(&home).join(".local/state/ocu-guard");
                std::fs::create_dir_all(&dir)
                    .with_context(|| format!("creating {}", dir.display()))?;
                dir.join(format!("{}-{}.jsonl", now_ms() / 1000, std::process::id()))
            }
        };
        let mut options = File::options();
        options.create(true).append(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options
            .open(&path)
            .with_context(|| format!("opening log {}", path.display()))?;
        // The mode above applies to new files only.
        #[cfg(unix)]
        if file.metadata()?.is_file() {
            use std::os::unix::fs::PermissionsExt as _;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(Self {
            file,
            failed: false,
        })
    }

    fn record(
        &mut self,
        call: &Call,
        decision: &str,
        reason: &str,
        is_error: bool,
        mut result: Value,
    ) -> Result<()> {
        hash_images(&mut result);
        let mut entry = json!({
            "ts": now_ms() as u64,
            "id": call.id,
            "tool": call.tool,
            "arguments": call.arguments,
            "decision": decision,
            "reason": reason,
            "is_error": is_error,
            "result": result,
        });
        if let Some(batch) = &call.batch {
            entry["batch"] = batch.clone();
        }
        let line = line_of(&entry)?;
        let wrote = self.file.write_all(&line).and_then(|()| self.file.flush());
        self.failed |= wrote.is_err();
        wrote.context("writing the log")
    }

    /// A line that is not a call: a model turn, or a find the agent ran.
    fn note(&mut self, entry: &Value) -> Result<()> {
        let line = line_of(entry)?;
        let wrote = self.file.write_all(&line).and_then(|()| self.file.flush());
        self.failed |= wrote.is_err();
        wrote.context("writing the log")
    }
}

/// Replaces each image block's base64 with the hash of its bytes.
fn hash_images(result: &mut Value) {
    let Some(content) = result.get_mut("content").and_then(Value::as_array_mut) else {
        return;
    };
    for block in content {
        if block["type"] != "image" {
            continue;
        }
        let Some(data) = block["data"].as_str() else {
            continue;
        };
        block["data"] = match base64::engine::general_purpose::STANDARD.decode(data) {
            Ok(bytes) => {
                let hex: String = Sha256::digest(&bytes)
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                json!({ "sha256": hex, "bytes": bytes.len() })
            }
            Err(e) => json!({ "undecodable": e.to_string() }),
        };
    }
}

fn line_of(v: &Value) -> Result<Vec<u8>> {
    let mut line = serde_json::to_vec(v)?;
    line.push(b'\n');
    Ok(line)
}

struct Guard {
    policy: Policy,
    log: Log,
    /// Requests awaiting a reply, by id; `Some` for tool calls. The server
    /// answers in order, so a reused id still pairs up.
    pending: HashMap<String, VecDeque<Option<Call>>>,
    /// The batch step behind the guard's next own request.
    step: Option<Value>,
    batches: u64,
}

impl Guard {
    fn new(policy: Policy, log: Log) -> Self {
        Self {
            policy,
            log,
            pending: HashMap::new(),
            step: None,
            batches: 0,
        }
    }

    /// What to forward to the server for one client line, and the replies
    /// the guard owes the client itself.
    fn client_line(&mut self, line: &[u8]) -> Result<(Option<Vec<u8>>, Vec<Value>)> {
        let mut replies = Vec::new();
        // The server only ever sees what the guard parsed and judged.
        let msg = match serde_json::from_slice::<Value>(line) {
            Ok(msg) => msg,
            Err(e) => {
                if !line.iter().all(u8::is_ascii_whitespace) {
                    replies.push(json!({
                        "jsonrpc": "2.0",
                        "id": null,
                        "error": { "code": -32700, "message": e.to_string() },
                    }));
                }
                return Ok((None, replies));
            }
        };
        let forward = match msg {
            Value::Array(items) => {
                let empty = items.is_empty();
                let mut kept = Vec::new();
                for item in items {
                    if self.admit(&item, &mut replies)? {
                        kept.push(item);
                    }
                }
                (empty || !kept.is_empty()).then_some(Value::Array(kept))
            }
            single => self.admit(&single, &mut replies)?.then_some(single),
        };
        Ok((forward.as_ref().map(line_of).transpose()?, replies))
    }

    fn admit(&mut self, msg: &Value, replies: &mut Vec<Value>) -> Result<bool> {
        let Some(method) = msg["method"].as_str() else {
            return Ok(true);
        };
        let id = msg.get("id");
        if self.step.is_none() && id.is_some_and(reserved) {
            let reason = "request ids starting with ocu-guard/ are reserved";
            if method == "tools/call" {
                let call = Call {
                    id: json!(id),
                    tool: msg["params"]["name"].clone(),
                    arguments: msg["params"]["arguments"].clone(),
                    batch: None,
                };
                self.log.record(&call, "deny", reason, true, Value::Null)?;
            }
            replies.push(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32600, "message": reason },
            }));
            return Ok(false);
        }
        let mut call = None;
        if method == "tools/call" {
            let params = &msg["params"];
            let judged = Call {
                id: id.cloned().unwrap_or(Value::Null),
                tool: params["name"].clone(),
                arguments: params.get("arguments").cloned().unwrap_or(json!({})),
                batch: self.step.take(),
            };
            let verdict = self
                .policy
                .judge(&judged.tool, &judged.arguments)
                .and_then(|()| match (judged.tool == "batch", &judged.batch) {
                    (false, _) => Ok(()),
                    (true, Some(_)) => Err("a batch step cannot be a batch".into()),
                    (true, None) => Err("batch must be a request of its own, with an id".into()),
                });
            if let Err(reason) = verdict {
                let result = failure(&format!("blocked by ocu-guard: {reason}"));
                self.log
                    .record(&judged, "deny", &reason, true, result.clone())?;
                if let Some(id) = id {
                    replies.push(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
                }
                return Ok(false);
            }
            // Logged before it is sent: a call the guard does not live to see
            // answered, or cannot log, never runs unrecorded.
            self.log
                .record(&judged, "sent", "allowed by policy", false, Value::Null)?;
            call = Some(judged);
        }
        if let Some(id) = id {
            self.pending
                .entry(id.to_string())
                .or_default()
                .push_back(call);
        }
        Ok(true)
    }

    /// The line to pass to the client for one server line.
    fn server_line(&mut self, line: Vec<u8>) -> Result<Vec<u8>> {
        let Ok(mut msg) = serde_json::from_slice::<Value>(&line) else {
            return Ok(line);
        };
        let changed = match &mut msg {
            Value::Array(items) => {
                let mut changed = false;
                for item in items {
                    changed |= self.reply(item)?;
                }
                changed
            }
            single => self.reply(single)?,
        };
        if changed {
            line_of(&msg)
        } else {
            Ok(line)
        }
    }

    /// Logs a tool call's reply and filters a tool list; true if edited.
    fn reply(&mut self, msg: &mut Value) -> Result<bool> {
        if msg.get("method").is_some()
            || (msg.get("result").is_none() && msg.get("error").is_none())
        {
            return Ok(false);
        }
        let call = msg
            .get("id")
            .and_then(|id| self.pending.get_mut(&id.to_string()))
            .and_then(VecDeque::pop_front)
            .flatten();
        if let Some(call) = call {
            let (result, is_error) = match msg.get("result") {
                Some(r) => (r.clone(), r["isError"] == true),
                None => (msg["error"].clone(), true),
            };
            self.log
                .record(&call, "allow", "allowed by policy", is_error, result)?;
        }
        let batch = self.policy.allows_tool("batch");
        let mut changed = false;
        if batch
            && msg
                .pointer("/result/protocolVersion")
                .is_some_and(Value::is_string)
        {
            let instructions = match msg["result"]["instructions"].as_str() {
                Some(own) => format!("{own}\n\n{GUARD_INSTRUCTIONS}"),
                None => GUARD_INSTRUCTIONS.to_string(),
            };
            msg["result"]["instructions"] = json!(instructions);
            changed = true;
        }
        let more = msg
            .pointer("/result/nextCursor")
            .is_some_and(|c| !c.is_null());
        // Only tools/list answers carry `tools`; filtering every one of them
        // holds even when a client reuses ids.
        let Some(tools) = msg
            .pointer_mut("/result/tools")
            .and_then(Value::as_array_mut)
        else {
            return Ok(changed);
        };
        let before = tools.len();
        tools.retain(|t| {
            t["name"]
                .as_str()
                .is_some_and(|n| n != "batch" && self.policy.allows_tool(n))
        });
        changed |= tools.len() != before;
        if batch && !more {
            tools.push(serde_json::from_str(BATCH_TOOL)?);
            changed = true;
        }
        Ok(changed)
    }

    /// Calls the server never answered may still have run.
    fn log_unanswered(&mut self) -> Result<()> {
        for call in std::mem::take(&mut self.pending)
            .into_values()
            .flatten()
            .flatten()
        {
            self.log.record(
                &call,
                "allow",
                "no reply from the server",
                true,
                Value::Null,
            )?;
        }
        Ok(())
    }
}

enum Event {
    Client(Option<Vec<u8>>),
    Server(Option<Vec<u8>>),
}

/// Sends each line of `from` as an event, then `None` at its end.
fn pump(
    from: impl Read + Send + 'static,
    events: Sender<Event>,
    event: fn(Option<Vec<u8>>) -> Event,
) {
    std::thread::spawn(move || {
        let mut from = BufReader::new(from);
        loop {
            let mut line = Vec::new();
            match from.read_until(b'\n', &mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if events.send(event(Some(line))).is_err() {
                        return;
                    }
                }
                Err(e) => {
                    eprintln!("ocu-guard: read failed: {e}");
                    break;
                }
            }
        }
        // The receiver is gone only when the process is ending.
        let _ = events.send(event(None));
    });
}

/// The child server. Dropping it kills it if it is still running.
pub(crate) struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    events: Receiver<Event>,
    sender: Sender<Event>,
    /// Lines that arrived while the guard waited for its own reply.
    held: VecDeque<Event>,
    /// Set to stop waiting on the server and kill it.
    cancel: Option<Arc<AtomicBool>>,
    /// The process that started the guard: the client.
    #[cfg(unix)]
    parent: u32,
}

impl Server {
    /// For the test that looks at what the engine inherited.
    #[allow(dead_code)]
    pub(crate) fn id(&self) -> u32 {
        self.child.id()
    }

    pub(crate) fn spawn(command: &[String]) -> Result<Self> {
        let program = if command[0].contains(['/', '\\']) {
            std::fs::canonicalize(&command[0]).with_context(|| format!("finding {}", command[0]))?
        } else {
            PathBuf::from(&command[0])
        };
        // The server resolves a bare app name against its working directory
        // first; the root holds nothing a client could have put there.
        let mut engine = Command::new(program);
        engine
            .args(&command[1..])
            .current_dir(if cfg!(windows) { "C:\\" } else { "/" })
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut child =
            model::spawn(&mut engine).with_context(|| format!("starting {}", command[0]))?;
        let (sender, events) = channel();
        let stdout = child.stdout.take().context("the server has no stdout")?;
        pump(stdout, sender.clone(), Event::Server);
        Ok(Self {
            stdin: child.stdin.take(),
            child,
            events,
            sender,
            held: VecDeque::new(),
            cancel: None,
            #[cfg(unix)]
            parent: std::os::unix::process::parent_id(),
        })
    }

    fn closed(&self) -> bool {
        self.held.iter().any(|e| matches!(e, Event::Server(None)))
    }

    /// Why the client no longer wants the batch it sent as `id`, if so.
    fn abandoned(&self, id: &Value) -> Option<&'static str> {
        let cancelled = self.held.iter().any(|e| {
            matches!(e, Event::Client(Some(line)) if serde_json::from_slice::<Value>(line)
                .is_ok_and(|m| m["method"] == "notifications/cancelled"
                    && m["params"]["requestId"] == *id))
        });
        if cancelled {
            return Some("cancelled by the client");
        }
        // Closed input alone is a client with no more requests, still owed
        // its replies; one that also lost its process is gone.
        #[cfg(unix)]
        if self.held.iter().any(|e| matches!(e, Event::Client(None)))
            && std::os::unix::process::parent_id() != self.parent
        {
            return Some("the client is gone");
        }
        None
    }

    fn send(&mut self, line: &[u8]) -> std::io::Result<()> {
        let stdin = self.stdin.as_mut().ok_or(std::io::ErrorKind::BrokenPipe)?;
        stdin.write_all(line)?;
        stdin.flush()
    }

    /// Closes the server's input and waits for it, killing it if it stays.
    fn close(&mut self) -> Result<ExitStatus> {
        self.stdin = None;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait()? {
                return Ok(status);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        self.child.kill()?;
        Ok(self.child.wait()?)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            if let Err(e) = self.child.kill().and_then(|()| self.child.wait().map(drop)) {
                eprintln!("ocu-guard: could not stop the server: {e}");
            }
        }
    }
}

fn exit_code(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return 128 + signal;
    }
    status.code().unwrap_or(1)
}

/// Writes to the client; false once it has gone away.
fn to_client(line: &[u8]) -> bool {
    let mut out = std::io::stdout().lock();
    out.write_all(line).and_then(|()| out.flush()).is_ok()
}

fn proxy(mut guard: Guard, command: &[String]) -> Result<i32> {
    let mut server = Server::spawn(command)?;
    pump(std::io::stdin(), server.sender.clone(), Event::Client);
    let mut heard = Instant::now();
    loop {
        let event = match server.held.pop_front() {
            Some(event) => Ok(event),
            None => server.events.recv_timeout(Duration::from_millis(100)),
        };
        match event {
            Ok(Event::Client(Some(line))) => {
                let batch = serde_json::from_slice::<Value>(&line).ok().filter(|m| {
                    guard.policy.allows_tool("batch")
                        && m["method"] == "tools/call"
                        && m["params"]["name"] == "batch"
                        && m.get("id").is_some_and(|id| !id.is_null() && !reserved(id))
                });
                if let Some(msg) = batch {
                    let args = msg["params"].get("arguments").cloned().unwrap_or(json!({}));
                    if let Some((result, _)) = run_batch(&mut server, &mut guard, &msg["id"], &args)
                    {
                        let reply = json!({ "jsonrpc": "2.0", "id": msg["id"], "result": result });
                        if !to_client(&line_of(&reply)?) {
                            server.stdin = None;
                        }
                    }
                    heard = Instant::now();
                    continue;
                }
                let (forward, replies) = guard.client_line(&line)?;
                for reply in replies {
                    if !to_client(&line_of(&reply)?) {
                        server.stdin = None;
                    }
                }
                if let Some(forward) = forward {
                    if let Err(e) = server.send(&forward) {
                        eprintln!("ocu-guard: the server stopped taking input: {e}");
                        server.stdin = None;
                    }
                    heard = Instant::now();
                }
            }
            Ok(Event::Client(None)) => {
                server.stdin = None;
                heard = Instant::now();
            }
            Ok(Event::Server(Some(line))) => {
                if !to_client(&guard.server_line(line)?) {
                    server.stdin = None;
                }
                heard = Instant::now();
            }
            Ok(Event::Server(None)) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {
                // Something the server started may hold its stdout open.
                let exited = server.child.try_wait()?.is_some() && heard.elapsed() > EXIT_QUIET;
                if exited || (server.stdin.is_none() && heard.elapsed() > CLOSE_GRACE) {
                    break;
                }
            }
        }
    }
    let status = server.close()?;
    guard.log_unanswered()?;
    Ok(exit_code(status))
}

struct Step {
    /// "find" for a step that only reads the tree.
    tool: String,
    arguments: Value,
    find: Option<String>,
    timeout_ms: u64,
    gone: bool,
    optional: bool,
    /// Open the app first, so that the session joins it and leaves it open.
    keep_open: bool,
}

/// A tool's own name, from the `mcp__<server>__<tool>` a client shows.
fn bare(tool: String) -> String {
    match tool.strip_prefix("mcp__").and_then(|t| t.rsplit_once("__")) {
        Some((_, name)) => name.to_string(),
        None => tool,
    }
}

fn parse_batch(args: &Value) -> Result<(Vec<Step>, u64), String> {
    let args = args.as_object().ok_or("arguments are not an object")?;
    let budget = match args.get("timeout_ms") {
        None => BATCH_MS,
        Some(t) => t
            .as_u64()
            .filter(|t| (100..=BATCH_MS).contains(t))
            .ok_or_else(|| format!("timeout_ms must be an integer from 100 to {BATCH_MS}"))?,
    };
    let list = args
        .get("steps")
        .and_then(Value::as_array)
        .filter(|s| (1..=MAX_STEPS).contains(&s.len()))
        .ok_or_else(|| format!("steps must be an array of 1 to {MAX_STEPS} steps"))?;
    let mut steps = Vec::new();
    let mut read_at = None;
    for (i, step) in list.iter().enumerate() {
        let n = i + 1;
        let err = |reason: &str| format!("step {n}: {reason}");
        let mut arguments = step
            .as_object()
            .ok_or_else(|| err("not an object"))?
            .clone();
        let tool = match arguments.shift_remove("tool") {
            None => None,
            Some(Value::String(tool)) => Some(bare(tool)),
            Some(_) => return Err(err("tool is not a string")),
        };
        let find = arguments.shift_remove("find");
        let timeout = arguments.shift_remove("timeout_ms");
        let gone = arguments.shift_remove("gone");
        let optional = arguments.shift_remove("optional");
        let keep_open = arguments.shift_remove("keep_open");
        if tool.is_none() && find.is_none() {
            return Err(err("needs a tool or a find"));
        }
        if tool.as_deref() == Some("batch") {
            return Err(err("a batch step cannot be a batch"));
        }
        let find = match find {
            None => None,
            Some(Value::String(find)) if !norm(&find).is_empty() => Some(find),
            Some(_) => return Err(err("find must be a non-empty string")),
        };
        if let (Some(tool), Some(_)) = (&tool, &find) {
            if !["click", "set_value", "element_action"].contains(&tool.as_str()) {
                return Err(err(
                    "find works only with click, set_value or element_action",
                ));
            }
            if arguments.contains_key("element") {
                return Err(err("find and element cannot both be set"));
            }
        }
        if tool.is_some() && gone.is_some() {
            return Err(err("gone works only on a step without a tool"));
        }
        if find.is_none() && (optional.is_some() || timeout.is_some()) {
            return Err(err("optional and timeout_ms need find"));
        }
        let timeout_ms = match timeout {
            None => FIND_MS,
            Some(t) => t
                .as_u64()
                .filter(|t| *t <= MAX_FIND_MS)
                .ok_or_else(|| err("timeout_ms must be an integer up to 30000"))?,
        };
        let flag = |value: Option<Value>| match value {
            None => Ok(false),
            Some(Value::Bool(b)) => Ok(b),
            Some(_) => Err(err("gone, optional and keep_open are booleans")),
        };
        let (gone, optional, keep_open) = (flag(gone)?, flag(optional)?, flag(keep_open)?);
        let opens = ["new_instance", "active_window", "args", "env", "cwd"]
            .iter()
            .all(|key| !arguments.contains_key(*key))
            && arguments.get("app").is_some_and(Value::is_string);
        if keep_open && !(cfg!(target_os = "macos") && opens) {
            return Err(err(
                "keep_open needs macOS and an app, without new_instance, active_window, args, env or cwd",
            ));
        }
        if keep_open && tool.as_deref() != Some("start_session") {
            return Err(err("keep_open works only with start_session"));
        }
        if let (Some(element), Some(k)) = (arguments.get("element"), read_at) {
            return Err(err(&format!(
                "element {element} is stale after step {k} reads the tree; use find"
            )));
        }
        if find.is_some()
            || tool.as_deref() == Some("get_ui_tree")
            || arguments.get("ui_tree") == Some(&Value::Bool(true))
        {
            read_at.get_or_insert(n);
        }
        steps.push(Step {
            tool: tool.unwrap_or_else(|| "find".into()),
            arguments: Value::Object(arguments),
            find,
            timeout_ms,
            gone,
            optional,
            keep_open,
        });
    }
    Ok((steps, budget))
}

/// An element line's id and the text after it.
fn element(line: &str) -> Option<(&str, &str)> {
    let line = line.trim_start_matches(' ');
    let (digits, body) = line.strip_prefix("[e")?.split_once("] ")?;
    let numbered = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
    numbered.then(|| (&line[1..digits.len() + 2], body))
}

/// Lower case, without the invisible format characters apps put in names.
fn norm(s: &str) -> String {
    s.chars()
        .filter(|c| {
            !matches!(c, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
        })
        .collect::<String>()
        .to_lowercase()
        .trim()
        .to_string()
}

/// A line's text without its frame, whose digits would match any number.
fn unframed(body: &str) -> String {
    let quoted = body.rfind('"').map_or(0, |i| i + 1);
    let Some(start) = body[quoted..].find(" @(").map(|i| quoted + i) else {
        return body.to_string();
    };
    let end = body[start..]
        .find(')')
        .map_or(body.len(), |i| start + i + 1);
    format!("{}{}", &body[..start], &body[end..])
}

/// The tree roles a line's role word means.
fn role_is(word: &str, role: &str) -> bool {
    let roles: &[&str] = match word {
        "button" => &["Button"],
        "link" => &["Link"],
        "field" | "textfield" => &["TextField", "TextArea", "ComboBox", "SearchField"],
        "textarea" => &["TextArea"],
        "checkbox" => &["CheckBox"],
        "radio" => &["RadioButton"],
        "tab" => &["Tab", "RadioButton"],
        "menu" => &["Menu", "MenuButton", "MenuBarItem"],
        "menuitem" => &["MenuItem"],
        "text" => &["StaticText", "Heading", "TextView"],
        "popup" => &["PopUpButton"],
        "combobox" => &["ComboBox"],
        "radiobutton" => &["RadioButton"],
        "icon" => &["Image"],
        _ => return role.eq_ignore_ascii_case(word),
    };
    roles.contains(&role)
}

/// Whether a tree line can be pressed.
fn pressable(line: &str) -> bool {
    let after = &line[line.rfind('"').map_or(0, |i| i + 1)..];
    after.split_once(" actions=").is_some_and(|(_, actions)| {
        actions
            .split([',', ' '])
            .any(|a| matches!(a, "press" | "confirm" | "pick" | "showmenu"))
    })
}

/// The element lines whose name, value or desc equal `find`, else those that
/// contain it, limited to `role` when given. Among several, an action takes
/// the pressable ones and a read the others. Frames count only for a `find`
/// that spells one out.
fn matches<'a>(tree: &'a str, find: &str, acting: bool, role: Option<&str>) -> Vec<&'a str> {
    let find = norm(find);
    // The printer's own escaping of names.
    let exact = format!("\"{}\"", find.replace('\n', "\\n").replace('"', "\\\""));
    let lines: Vec<(&str, String)> = tree
        .lines()
        .filter_map(|l| element(l).map(|(_, body)| (l.trim(), body)))
        .filter(|(_, body)| {
            role.is_none_or(|r| role_is(r, body.split(' ').next().unwrap_or_default()))
        })
        .map(|(line, body)| (line, norm(body)))
        .collect();
    let having = |text: &str| -> Vec<&'a str> {
        lines
            .iter()
            .filter(|(_, body)| {
                body.contains(text) && (text.contains("@(") || unframed(body).contains(text))
            })
            .map(|(line, _)| *line)
            .collect()
    };
    let equal = having(&exact);
    let hits = if equal.is_empty() {
        having(&find)
    } else {
        equal
    };
    if hits.len() < 2 {
        return hits;
    }
    let preferred: Vec<&str> = hits
        .iter()
        .copied()
        .filter(|line| pressable(line) == acting)
        .collect();
    if preferred.is_empty() {
        hits
    } else {
        preferred
    }
}

/// What one batch, run or replay carries between its steps.
struct Run {
    seq: u64,
    k: u64,
    /// The last tree read and its `[session_id, window_id]`; kept only while
    /// no step has acted since.
    tree: Option<(Value, String)>,
    deadline: Instant,
    session: Option<String>,
    /// Sessions started and not ended.
    open: Vec<String>,
}

impl Run {
    fn new(seq: u64, budget: Duration, session: Option<String>) -> Self {
        Self {
            seq,
            k: 0,
            tree: None,
            deadline: Instant::now() + budget,
            session,
            open: Vec::new(),
        }
    }

    fn next_id(&mut self) -> Value {
        self.k += 1;
        json!(format!("ocu-guard/{}.{}", self.seq, self.k))
    }
}

enum Outcome {
    Done {
        result: Value,
        /// The tree line `find` resolved to.
        line: Option<String>,
    },
    Skipped(String),
    /// The client gave the batch up, and why.
    Abandoned(&'static str),
}

fn reserved(id: &Value) -> bool {
    id.as_str().is_some_and(|id| id.starts_with("ocu-guard/"))
}

fn failure(text: &str) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": true })
}

fn text_of(result: &Value) -> &str {
    result["content"][0]["text"].as_str().unwrap_or_default()
}

/// Opens an app in the background. A session on a running app leaves it open.
fn open_app(app: &str) -> Result<()> {
    let mut error = String::new();
    for by in ["-b", "-a"] {
        let mut open = Command::new("open");
        open.args(["-g", by, app])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = model::spawn(&mut open).context("running open")?;
        let deadline = Instant::now() + OPEN_TIMEOUT;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() > deadline {
                child.kill()?;
                child.wait()?;
                bail!("{app} did not open within {}s", OPEN_TIMEOUT.as_secs());
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        if status.success() {
            return Ok(());
        }
        error.clear();
        if let Some(mut stderr) = child.stderr.take() {
            stderr.read_to_string(&mut error)?;
        }
    }
    bail!("could not open {app}: {}", error.trim())
}

fn tree_key(arguments: &Value) -> Value {
    json!([arguments["session_id"], arguments["window_id"]])
}

fn quiet(tool: &str, arguments: &mut Value) {
    if let Some(map) = arguments.as_object_mut() {
        if QUIET.contains(&tool) {
            map.entry("screenshot").or_insert(Value::Bool(false));
        }
    }
}

/// One tool call of the guard's own, through the same admit and log path as a
/// client's; returns its `{content, isError}`.
fn send_call(
    server: &mut Server,
    guard: &mut Guard,
    meta: Value,
    id: Value,
    tool: &str,
    arguments: Value,
) -> Value {
    guard.step = (!meta.is_null()).then_some(meta);
    let msg = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": { "name": tool, "arguments": arguments },
    });
    match request(server, guard, &msg) {
        Ok(mut reply) => match reply.get_mut("result") {
            Some(result) => result.take(),
            None => failure(&reply["error"].to_string()),
        },
        Err(e) => failure(&format!("{e:#}")),
    }
}

/// Runs one step, for batch, run and replay alike.
fn exec(
    server: &mut Server,
    guard: &mut Guard,
    run: &mut Run,
    step: &Step,
    own_id: Value,
    meta: Value,
) -> Outcome {
    let tool = step.tool.as_str();
    let mut arguments = step.arguments.clone();
    let mut line = None;
    // Logs a step that ends before its own call is sent.
    let stopped = |guard: &mut Guard, reason: &str| {
        let call = Call {
            id: own_id.clone(),
            tool: json!(tool),
            arguments: step.arguments.clone(),
            batch: Some(meta.clone()),
        };
        guard
            .log
            .record(&call, "stopped", reason, true, Value::Null)
            .err()
            .map(|e| failure(&format!("{reason}\n{e:#}")))
    };
    if let Some(find) = &step.find {
        let mut scope = json!({});
        for key in ["session_id", "window_id"] {
            if let Some(value) = arguments.get(key) {
                scope[key] = value.clone();
            }
        }
        let key = tree_key(&scope);
        let find_only = tool == "find";
        let deadline = (Instant::now() + Duration::from_millis(step.timeout_ms)).min(run.deadline);
        let mut cached = run
            .tree
            .as_ref()
            .filter(|(of, _)| *of == key)
            .map(|(_, text)| text.clone());
        let mut reads = 0;
        let found: Result<Vec<String>, String> = loop {
            let fresh = cached.is_none();
            let text = match cached.take() {
                Some(text) => text,
                None => {
                    let id = run.next_id();
                    let result = send_call(
                        server,
                        guard,
                        meta.clone(),
                        id,
                        "get_ui_tree",
                        scope.clone(),
                    );
                    reads += 1;
                    if result["isError"] == true {
                        break Err(format!("tree read failed: {}", text_of(&result)));
                    }
                    let text = text_of(&result).to_string();
                    run.tree = Some((key.clone(), text.clone()));
                    text
                }
            };
            if let Some(reason) = server.abandoned(&meta["id"]) {
                return Outcome::Abandoned(reason);
            }
            let hits = matches(&text, find, !find_only, None);
            if find_only {
                if hits.is_empty() == step.gone {
                    break Ok(hits.into_iter().map(String::from).collect());
                }
            } else if hits.len() == 1 {
                break Ok(vec![hits[0].to_string()]);
            } else if hits.len() > 1 {
                break Err(format!(
                    "{} elements match \"{find}\": {}; use text from one line",
                    hits.len(),
                    hits[..hits.len().min(5)].join(" | ")
                ));
            }
            // A miss in the cached tree always earns one fresh read.
            if !fresh || Instant::now() < deadline {
                if fresh {
                    std::thread::sleep(POLL_GAP);
                }
                if Instant::now() < run.deadline {
                    continue;
                }
            }
            let reason = if step.gone {
                format!("\"{find}\" still there")
            } else {
                format!("nothing matches \"{find}\"")
            };
            if step.optional {
                return match stopped(guard, &reason) {
                    Some(result) => Outcome::Done { result, line },
                    None => Outcome::Skipped(reason),
                };
            }
            let mut reason = format!("{reason} after {}ms", step.timeout_ms);
            if !step.gone {
                reason.push_str(&format!(" ({reads} tree reads)"));
            }
            break Err(reason);
        };
        if find_only {
            let mut result = match found {
                Err(e) => failure(&e),
                Ok(lines) => {
                    let mut text = if step.gone {
                        "gone".to_string()
                    } else {
                        lines[..lines.len().min(FIND_LINES)].join("\n")
                    };
                    if lines.len() > FIND_LINES {
                        text.push_str(&format!("\n… {} more", lines.len() - FIND_LINES));
                    }
                    json!({ "content": [{ "type": "text", "text": text }], "isError": false })
                }
            };
            let call = Call {
                id: run.next_id(),
                tool: json!("find"),
                arguments: scope,
                batch: Some(meta),
            };
            let is_error = result["isError"] == true;
            if let Err(e) = guard
                .log
                .record(&call, "allow", "guard step", is_error, result.clone())
            {
                result = failure(&format!("{e:#}"));
            }
            return Outcome::Done { result, line };
        }
        let found = found.and_then(|lines| {
            if Instant::now() >= run.deadline {
                return Err(format!("batch time limit reached before the {tool}"));
            }
            Ok(lines)
        });
        match found {
            Err(e) => {
                return Outcome::Done {
                    result: stopped(guard, &e).unwrap_or_else(|| failure(&e)),
                    line,
                }
            }
            Ok(lines) => line = lines.into_iter().next(),
        }
        if let (Some((id, _)), Some(map)) =
            (line.as_deref().and_then(element), arguments.as_object_mut())
        {
            map.insert("element".into(), json!(id));
        }
    }
    // Judged here too: a replay sends denied steps on to be blocked.
    let keep_open = step.keep_open && guard.policy.judge(&json!(tool), &arguments).is_ok();
    if let (true, Some(app)) = (keep_open, arguments["app"].as_str()) {
        if let Err(e) = open_app(app) {
            let e = format!("{e:#}");
            let result = stopped(guard, &e).unwrap_or_else(|| failure(&e));
            return Outcome::Done { result, line };
        }
    }
    let keeps_tree = arguments["ui_tree"] != true
        && ([
            "get_ui_tree",
            "list_windows",
            "list_sessions",
            "permissions",
            "screenshot",
        ]
        .contains(&tool)
            || tool.ends_with("_list")
            || tool.ends_with("_apps"));
    if !keeps_tree {
        run.tree = None;
    }
    let mut result = send_call(server, guard, meta, own_id, tool, arguments.clone());
    if result["isError"] != true {
        if tool == "get_ui_tree" {
            // A cut tree could hide a second match from a later find.
            let whole = ["max_nodes", "max_depth"]
                .iter()
                .all(|key| arguments.get(key).is_none());
            run.tree = whole.then(|| (tree_key(&arguments), text_of(&result).to_string()));
        } else if tool.ends_with("start_session") {
            if let Some(id) = session_id(&result) {
                run.open.push(id.clone());
                run.session = Some(id);
            }
            let attached = serde_json::from_str::<Value>(text_of(&result))
                .is_ok_and(|out| out.pointer("/session/details/attached").is_some());
            if keep_open && !attached {
                result = failure("keep_open failed: the server started its own copy of the app, which quits with its session");
            }
        } else if tool == "end_session" {
            if let Some(id) = arguments["session_id"].as_str() {
                run.open.retain(|open| open != id);
                if run.session.as_deref() == Some(id) {
                    run.session = None;
                }
            }
        }
    }
    Outcome::Done { result, line }
}

/// Runs a batch. `None` means the client cancelled it; otherwise the result
/// and the sessions it left open.
fn run_batch(
    server: &mut Server,
    guard: &mut Guard,
    client_id: &Value,
    args: &Value,
) -> Option<(Value, Vec<String>)> {
    guard.batches += 1;
    let seq = guard.batches;
    // All or nothing: a step the policy denies stops the batch before any
    // step runs. Each call is judged again, on its final arguments, when sent.
    let checked = guard
        .policy
        .allows_tool("batch")
        .then_some(())
        .ok_or_else(|| "tool \"batch\" is not allowed by policy".to_string())
        .and_then(|()| parse_batch(args))
        .and_then(|(steps, budget)| {
            for (i, step) in steps.iter().enumerate() {
                let mut verdict = Ok(());
                if step.tool != "find" || step.find.is_none() {
                    let mut arguments = step.arguments.clone();
                    quiet(&step.tool, &mut arguments);
                    verdict = guard.policy.judge(&json!(step.tool), &arguments);
                }
                if step.find.is_some() {
                    verdict = verdict
                        .and_then(|()| guard.policy.judge(&json!("get_ui_tree"), &json!({})));
                }
                verdict.map_err(|reason| format!("step {}: {reason}", i + 1))?;
            }
            Ok((steps, budget))
        });
    let (steps, budget) = match checked {
        Ok(checked) => checked,
        Err(reason) => {
            let call = Call {
                id: client_id.clone(),
                tool: json!("batch"),
                arguments: args.clone(),
                batch: None,
            };
            let result = failure(&format!("blocked by ocu-guard: {reason}"));
            let logged = guard
                .log
                .record(&call, "deny", &reason, true, result.clone());
            let result = match logged {
                Ok(()) => result,
                Err(e) => failure(&format!("blocked by ocu-guard: {reason}\n{e:#}")),
            };
            return Some((result, Vec::new()));
        }
    };

    let start = Instant::now();
    let session = args["session_id"].as_str().map(str::to_string);
    let mut run = Run::new(seq, Duration::from_millis(budget), session);
    let (mut lines, mut images, mut failed) = (Vec::new(), Vec::new(), false);
    let total = steps.len();
    // Why steps were left unrun, when no step's own log entry says so.
    let mut cut = None;
    let mut abandoned = false;
    for (i, mut step) in steps.into_iter().enumerate() {
        let (n, left) = (i + 1, total - i);
        if Instant::now() >= run.deadline {
            cut = Some(format!("batch time limit {budget}ms, {left} steps not run"));
            break;
        }
        if let Some(reason) = server.abandoned(client_id) {
            cut = Some(format!("{reason}, {left} steps not run"));
            abandoned = true;
            break;
        }
        if server.closed() {
            cut = Some(format!("the server closed, {left} steps not run"));
            break;
        }

        let tool = step.tool.clone();
        let takes_session = !(tool.ends_with("start_session")
            || tool.ends_with("_list")
            || tool.ends_with("_apps")
            || tool == "list_sessions"
            || tool == "permissions");
        if let (true, Some(session), Some(map)) =
            (takes_session, &run.session, step.arguments.as_object_mut())
        {
            map.entry("session_id").or_insert_with(|| json!(session));
        }
        quiet(&tool, &mut step.arguments);
        let mut meta = json!({ "id": client_id, "step": n });
        if let Some(find) = &step.find {
            meta["find"] = json!(find);
        }
        if step.timeout_ms != FIND_MS {
            meta["timeout_ms"] = json!(step.timeout_ms);
        }
        if step.gone {
            meta["gone"] = json!(true);
        }
        if step.optional {
            meta["optional"] = json!(true);
        }
        if step.keep_open {
            meta["keep_open"] = json!(true);
        }

        let own_id = run.next_id();
        let sent = Instant::now();
        let outcome = exec(server, guard, &mut run, &step, own_id, meta);
        let ms = sent.elapsed().as_millis();
        match outcome {
            Outcome::Abandoned(reason) => {
                cut = Some(format!("{reason}, {left} steps not run"));
                abandoned = true;
                break;
            }
            Outcome::Skipped(reason) => {
                lines.push(format!("{n} {tool} skipped {ms}ms: {reason}"));
            }
            Outcome::Done { mut result, line } => {
                if let Some(content) = result["content"].as_array() {
                    images.extend(content.iter().filter(|b| b["type"] == "image").cloned());
                }
                let text = text_of(&result);
                if result["isError"] == true {
                    let text: String = text.chars().take(ERROR_CHARS).collect();
                    lines.push(format!("{n} {tool} error {ms}ms: {text}"));
                    failed = true;
                    if left > 1 {
                        lines.push(format!("stopped: {} steps not run", left - 1));
                    }
                    break;
                }
                let mut report = format!("{n} {tool} ok {ms}ms");
                if let Some(line) = line {
                    report.push(' ');
                    report.push_str(&line);
                }
                if !text.is_empty() && !text.starts_with("Done: ") {
                    report.push('\n');
                    report.extend(text.chars().take(TEXT_CHARS));
                    let more = text.chars().count().saturating_sub(TEXT_CHARS);
                    if more > 0 {
                        report.push_str(&format!("… ({more} more chars)"));
                    }
                }
                lines.push(report);
                result.take();
            }
        }
    }
    if let Some(reason) = cut {
        let call = Call {
            id: client_id.clone(),
            tool: json!("batch"),
            arguments: args.clone(),
            batch: None,
        };
        let logged = guard
            .log
            .record(&call, "stopped", &reason, true, Value::Null);
        if abandoned {
            return None;
        }
        lines.push(format!("stopped: {reason}"));
        if let Err(e) = logged {
            lines.push(format!("{e:#}"));
        }
        failed = true;
    }
    lines.push(format!("total {}ms", start.elapsed().as_millis()));
    let mut content = vec![json!({ "type": "text", "text": lines.join("\n") })];
    content.extend(images);
    Some((json!({ "content": content, "isError": failed }), run.open))
}

struct Logged {
    step: Step,
    meta: Value,
    is_error: bool,
    result: Value,
}

/// The allowed calls of a log, in order.
fn read_steps(path: &Path) -> Result<Vec<Logged>> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading log {}", path.display()))?;
    let mut steps = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let mut entry: Value = serde_json::from_str(line)
            .with_context(|| format!("{} line {}", path.display(), i + 1))?;
        if entry["decision"] != "allow" {
            continue;
        }
        let meta = entry["batch"].take();
        let tool = entry["tool"].as_str().unwrap_or("?").to_string();
        let find = meta["find"].as_str().map(str::to_string);
        // A selector's own reads: the step that replays it reads again.
        if tool == "get_ui_tree" && find.is_some() {
            continue;
        }
        steps.push(Logged {
            step: Step {
                tool,
                arguments: entry["arguments"].take(),
                find,
                timeout_ms: meta["timeout_ms"]
                    .as_u64()
                    .map_or(FIND_MS, |t| t.min(MAX_FIND_MS)),
                gone: meta["gone"] == true,
                optional: meta["optional"] == true,
                keep_open: meta["keep_open"] == true,
            },
            meta,
            is_error: entry["is_error"] == true,
            result: entry["result"].take(),
        });
    }
    Ok(steps)
}

/// The session id a start-session result reports.
fn session_id(result: &Value) -> Option<String> {
    let text = result["content"][0]["text"].as_str()?;
    let out: Value = serde_json::from_str(text).ok()?;
    out["session_id"].as_str().map(str::to_string)
}

fn image_hashes(result: &Value) -> Vec<&Value> {
    result["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["type"] == "image")
        .map(|b| &b["data"]["sha256"])
        .collect()
}

/// Sends a request and waits for its reply.
fn request(server: &mut Server, guard: &mut Guard, msg: &Value) -> Result<Value> {
    let (forward, mut replies) = guard.client_line(&line_of(msg)?)?;
    if let Some(reply) = replies.pop() {
        return Ok(reply);
    }
    let cancelled = |server: &Server| {
        server
            .cancel
            .as_ref()
            .is_some_and(|c| c.load(Ordering::SeqCst))
    };
    if cancelled(server) {
        bail!("cancelled before the call was sent");
    }
    server.send(&forward.context("nothing to send")?)?;
    // A kill must not wait for a slow reply.
    let slice = Duration::from_millis(if server.cancel.is_some() { 10 } else { 100 });
    let deadline = Instant::now() + REPLY_TIMEOUT;
    let mut heard = Instant::now();
    loop {
        if cancelled(server) {
            server.child.kill().context("killing the server")?;
            server.held.push_back(Event::Server(None));
            bail!("cancelled; the server was killed");
        }
        let event = server.events.recv_timeout(slice);
        match event {
            Ok(Event::Server(Some(line))) => {
                let ours = serde_json::from_slice::<Value>(&line)
                    .is_ok_and(|r| r.get("method").is_none() && r["id"] == msg["id"]);
                if ours {
                    return serde_json::from_slice(&guard.server_line(line)?)
                        .context("parsing the server's reply");
                }
                server.held.push_back(Event::Server(Some(line)));
            }
            Ok(event @ Event::Client(_)) => server.held.push_back(event),
            Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => {
                // Something the server started may hold its stdout open.
                if server.child.try_wait()?.is_some() && heard.elapsed() > EXIT_QUIET {
                    server.held.push_back(Event::Server(None));
                    bail!("the server closed before replying");
                }
                continue;
            }
            Err(RecvTimeoutError::Timeout) => {
                // A call that may still run must not overlap a later one.
                server.child.kill().context("stopping a silent server")?;
                server.held.push_back(Event::Server(None));
                bail!(
                    "no reply within {}s; the server was stopped",
                    REPLY_TIMEOUT.as_secs()
                );
            }
            Ok(Event::Server(None)) | Err(RecvTimeoutError::Disconnected) => {
                server.held.push_back(Event::Server(None));
                bail!("the server closed before replying");
            }
        }
        heard = Instant::now();
    }
}

fn connect(server: &mut Server, guard: &mut Guard) -> Result<()> {
    let hello = json!({
        "jsonrpc": "2.0",
        "id": 0,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "ocu-guard", "version": env!("CARGO_PKG_VERSION") },
        },
    });
    let reply = request(server, guard, &hello)?;
    if reply.get("result").is_none() {
        bail!("initialize failed: {}", reply["error"]);
    }
    server.send(&line_of(
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    )?)?;
    Ok(())
}

fn run_steps(mut guard: Guard, command: &[String], batch: &Value) -> Result<i32> {
    let mut server = Server::spawn(command)?;
    connect(&mut server, &mut guard)?;
    let (result, open) = run_batch(&mut server, &mut guard, &json!("run"), batch)
        .context("the run was cancelled")?;
    println!("{}", text_of(&result));
    for (i, id) in open.iter().enumerate() {
        let sent = Instant::now();
        let ended = send_call(
            &mut server,
            &mut guard,
            Value::Null,
            json!(format!("cleanup-{i}")),
            "end_session",
            json!({ "session_id": id }),
        );
        let outcome = if ended["isError"] == true {
            "error"
        } else {
            "ok"
        };
        println!(
            "cleanup end_session {id} {outcome} {}ms",
            sent.elapsed().as_millis()
        );
    }
    guard.log_unanswered()?;
    server.close()?;
    Ok(if guard.log.failed {
        2
    } else {
        i32::from(result["isError"] == true)
    })
}

fn replay(mut guard: Guard, command: &[String], steps: Vec<Logged>) -> Result<i32> {
    let mut server = Server::spawn(command)?;
    connect(&mut server, &mut guard)?;
    // A log has no batch budget.
    let mut run = Run::new(0, Duration::from_secs(365 * 24 * 3600), None);

    let mut sessions: HashMap<String, String> = HashMap::new();
    let mut failed = false;
    for (i, logged) in steps.into_iter().enumerate() {
        let n = i + 1;
        let mut step = logged.step;
        let tool = step.tool.clone();
        if let Some(new) = step.arguments["session_id"]
            .as_str()
            .and_then(|old| sessions.get(old))
        {
            step.arguments["session_id"] = json!(new);
        }
        // A find step is the guard's own; its reads are judged as they are sent.
        if tool != "find" {
            if let Err(reason) = guard.policy.judge(&json!(tool), &step.arguments) {
                println!("{n} {tool} denied: {reason}");
                failed = true;
            }
        }
        // A denied step still goes through the guard, which blocks and logs it.
        let outcome = exec(
            &mut server,
            &mut guard,
            &mut run,
            &step,
            json!(n),
            logged.meta,
        );
        let Outcome::Done { mut result, .. } = outcome else {
            println!("{n} {tool} skipped");
            continue;
        };
        let is_error = result["isError"] == true;
        if tool.ends_with("start_session") {
            if let (Some(old), Some(new)) = (session_id(&logged.result), session_id(&result)) {
                sessions.insert(old, new);
            }
        }
        hash_images(&mut result);
        let mut line = format!("{n} {tool} {}", if is_error { "error" } else { "ok" });
        let (now, was) = (image_hashes(&result), image_hashes(&logged.result));
        if !now.is_empty() || !was.is_empty() {
            line.push_str(if now == was {
                " image sha256 matches"
            } else {
                " image sha256 differs"
            });
        }
        println!("{line}");
        failed |= is_error && !logged.is_error;
    }
    server.close()?;
    Ok(i32::from(failed))
}
