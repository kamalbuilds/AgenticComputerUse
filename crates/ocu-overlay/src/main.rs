//! ocu-guard: an MCP stdio proxy that judges every tool call against a
//! policy and logs it, and replays such a log.

mod policy;

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context as _, Result};
use base64::Engine as _;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use policy::Policy;

const USAGE: &str = "\
ocu-guard: a policy-enforcing, logging MCP proxy

USAGE:
    ocu-guard mcp [--policy FILE] [--log FILE] [-- CMD ARGS...]
    ocu-guard replay LOG [--policy FILE] [--log FILE] [-- CMD ARGS...]
    ocu-guard --version

CMD defaults to `opencomputeruse mcp`.";

/// How long a server may stay silent once its input is closed.
const CLOSE_GRACE: Duration = Duration::from_secs(30);
/// How long one replayed request may take.
const REPLY_TIMEOUT: Duration = Duration::from_secs(300);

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
        "mcp" | "replay" => {}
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
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .map(PathBuf::from)
                .ok_or_else(|| anyhow!("{arg} needs a value"))
        };
        match arg.as_str() {
            "--policy" => policy = Some(value()?),
            "--log" => log = Some(value()?),
            "--" => {
                child = args.by_ref().collect();
                if child.is_empty() {
                    bail!("no command after --");
                }
            }
            _ if command == "replay" && source.is_none() && !arg.starts_with('-') => {
                source = Some(PathBuf::from(arg));
            }
            _ => bail!("unexpected argument \"{arg}\"\n\n{USAGE}"),
        }
    }
    // The policy loads before anything is spawned: never run unguarded.
    let policy = Policy::load(policy.as_deref())?;
    if child.is_empty() {
        child = vec![default_server()?, "mcp".into()];
    }
    if command == "mcp" {
        proxy(Guard::new(policy, Log::open(log)?), &child)
    } else {
        let source = source.ok_or_else(|| anyhow!("replay needs a LOG\n\n{USAGE}"))?;
        // Read before opening the new log, which may be the same file.
        let steps = read_steps(&source)?;
        replay(Guard::new(policy, Log::open(log)?), &child, steps)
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
}

struct Log(File);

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
        Ok(Self(file))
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
        let mut line = serde_json::to_vec(&json!({
            "ts": now_ms() as u64,
            "id": call.id,
            "tool": call.tool,
            "arguments": call.arguments,
            "decision": decision,
            "reason": reason,
            "is_error": is_error,
            "result": result,
        }))?;
        line.push(b'\n');
        self.0.write_all(&line).context("writing the log")?;
        self.0.flush().context("writing the log")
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
}

impl Guard {
    fn new(policy: Policy, log: Log) -> Self {
        Self {
            policy,
            log,
            pending: HashMap::new(),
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
        let mut call = None;
        if method == "tools/call" {
            let params = &msg["params"];
            let judged = Call {
                id: id.cloned().unwrap_or(Value::Null),
                tool: params["name"].clone(),
                arguments: params.get("arguments").cloned().unwrap_or(json!({})),
            };
            if let Err(reason) = self.policy.judge(&judged.tool, &judged.arguments) {
                let result = json!({
                    "content": [{ "type": "text", "text": format!("blocked by ocu-guard: {reason}") }],
                    "isError": true,
                });
                self.log
                    .record(&judged, "deny", &reason, true, result.clone())?;
                if let Some(id) = id {
                    replies.push(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
                }
                return Ok(false);
            }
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
        // Only tools/list answers carry `tools`; filtering every one of them
        // holds even when a client reuses ids.
        let Some(tools) = msg
            .pointer_mut("/result/tools")
            .and_then(Value::as_array_mut)
        else {
            return Ok(false);
        };
        let before = tools.len();
        tools.retain(|t| {
            t["name"]
                .as_str()
                .is_some_and(|n| self.policy.allows_tool(n))
        });
        Ok(tools.len() != before)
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
struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    events: Receiver<Event>,
    sender: Sender<Event>,
}

impl Server {
    fn spawn(command: &[String]) -> Result<Self> {
        let program = if command[0].contains(['/', '\\']) {
            std::fs::canonicalize(&command[0]).with_context(|| format!("finding {}", command[0]))?
        } else {
            PathBuf::from(&command[0])
        };
        // The server resolves a bare app name against its working directory
        // first; the root holds nothing a client could have put there.
        let mut child = Command::new(program)
            .args(&command[1..])
            .current_dir(if cfg!(windows) { "C:\\" } else { "/" })
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .with_context(|| format!("starting {}", command[0]))?;
        let (sender, events) = channel();
        let stdout = child.stdout.take().context("the server has no stdout")?;
        pump(stdout, sender.clone(), Event::Server);
        Ok(Self {
            stdin: child.stdin.take(),
            child,
            events,
            sender,
        })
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
        match server.events.recv_timeout(Duration::from_millis(100)) {
            Ok(Event::Client(Some(line))) => {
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
                let exited = server.child.try_wait()?.is_some()
                    && heard.elapsed() > Duration::from_millis(500);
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
    tool: Value,
    arguments: Value,
    is_error: bool,
    result: Value,
}

/// The allowed calls of a log, in order.
fn read_steps(path: &Path) -> Result<Vec<Step>> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading log {}", path.display()))?;
    let mut steps = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let mut entry: Value = serde_json::from_str(line)
            .with_context(|| format!("{} line {}", path.display(), i + 1))?;
        if entry["decision"] != "allow" {
            continue;
        }
        steps.push(Step {
            tool: entry["tool"].take(),
            arguments: entry["arguments"].take(),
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
    server.send(&forward.context("nothing to send")?)?;
    let deadline = Instant::now() + REPLY_TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match server.events.recv_timeout(left) {
            Ok(Event::Server(Some(line))) => {
                let reply: Value = serde_json::from_slice(&guard.server_line(line)?)
                    .context("the server sent a line that is not JSON")?;
                if reply.get("method").is_none() && reply["id"] == msg["id"] {
                    return Ok(reply);
                }
            }
            Err(RecvTimeoutError::Timeout) => bail!("no reply within {REPLY_TIMEOUT:?}"),
            _ => bail!("the server closed before replying"),
        }
    }
}

fn replay(mut guard: Guard, command: &[String], steps: Vec<Step>) -> Result<i32> {
    let mut server = Server::spawn(command)?;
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
    let reply = request(&mut server, &mut guard, &hello)?;
    if reply.get("result").is_none() {
        bail!("initialize failed: {}", reply["error"]);
    }
    server.send(&line_of(
        &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
    )?)?;

    let mut sessions: HashMap<String, String> = HashMap::new();
    let mut failed = false;
    for (i, step) in steps.into_iter().enumerate() {
        let n = i + 1;
        let tool = step.tool.as_str().unwrap_or("?");
        let mut arguments = step.arguments;
        if let Some(new) = arguments["session_id"]
            .as_str()
            .and_then(|old| sessions.get(old))
        {
            arguments["session_id"] = json!(new);
        }
        if let Err(reason) = guard.policy.judge(&step.tool, &arguments) {
            println!("{n} {tool} denied: {reason}");
            failed = true;
        }
        // A denied step still goes through the guard, which blocks and logs it.
        let msg = json!({
            "jsonrpc": "2.0",
            "id": n,
            "method": "tools/call",
            "params": { "name": step.tool, "arguments": arguments },
        });
        let reply = request(&mut server, &mut guard, &msg)?;
        let mut result = reply.get("result").cloned().unwrap_or(Value::Null);
        let is_error = reply.get("result").is_none() || result["isError"] == true;
        if tool.ends_with("start_session") {
            if let (Some(old), Some(new)) = (session_id(&step.result), session_id(&result)) {
                sessions.insert(old, new);
            }
        }
        hash_images(&mut result);
        let mut line = format!("{n} {tool} {}", if is_error { "error" } else { "ok" });
        let (now, logged) = (image_hashes(&result), image_hashes(&step.result));
        if !now.is_empty() || !logged.is_empty() {
            line.push_str(if now == logged {
                " image sha256 matches"
            } else {
                " image sha256 differs"
            });
        }
        println!("{line}");
        failed |= is_error && !step.is_error;
    }
    server.close()?;
    Ok(i32::from(failed))
}
