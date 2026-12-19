//! The task loop against the fake engine, with model turns fed by channel.
//! The guard binary's sources are compiled in, so policy, exec, the log and
//! the engine pipe are the real ones.
#![cfg(target_os = "macos")]

#[allow(dead_code)]
#[path = "../src/main.rs"]
mod guard;

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use guard::agent::{self, Agent, Format, Front, Planner, Reply, Request, Status, Warm};
use ocu_overlay::grammar::{compile, Compiled};
use ocu_overlay::model::{Config, Pool, TurnEvent, Usage};
use ocu_overlay::policy::Policy;
use serde_json::{json, Value};

const CALC: &str = include_str!("fixtures/calc-tree.txt");

type Shared<T> = Arc<Mutex<T>>;

const USED: Usage = Usage {
    input: 2,
    cache_read: 964,
    cache_creation: 894,
    output: 39,
};

/// Recorded turns, handed out one per call.
struct Script {
    turns: VecDeque<Vec<TurnEvent>>,
    /// Kept so a reply without `Done` stays open.
    open: Vec<Sender<TurnEvent>>,
    seen: Shared<Vec<String>>,
    resets: Shared<usize>,
    /// The record file, and whether a session had started at each turn.
    record: PathBuf,
    started: Shared<Vec<bool>>,
}

impl Planner for Script {
    fn turn(&mut self, user: &str) -> Receiver<TurnEvent> {
        self.seen.lock().unwrap().push(user.to_string());
        let record = std::fs::read_to_string(&self.record).unwrap_or_default();
        self.started
            .lock()
            .unwrap()
            .push(record.contains("start_session"));
        let (send, receive) = channel();
        let events = self
            .turns
            .pop_front()
            .unwrap_or_else(|| vec![TurnEvent::Failed("no more turns".into())]);
        for event in events {
            send.send(event).unwrap();
        }
        self.open.push(send);
        receive
    }

    fn reset(&mut self) {
        *self.resets.lock().unwrap() += 1;
    }
}

/// A finished reply.
fn reply(lines: &str) -> Vec<TurnEvent> {
    vec![
        TurnEvent::Text(lines.into()),
        TurnEvent::Done { cut: false },
    ]
}

/// A reply the model is still writing.
fn streaming(lines: &str) -> Vec<TurnEvent> {
    vec![TurnEvent::Text(format!("{lines}\n"))]
}

fn dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("loop_{name}"));
    if dir.exists() {
        std::fs::remove_dir_all(&dir).unwrap();
    }
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct Rig {
    dir: PathBuf,
    front: Front,
    worker: Option<std::thread::JoinHandle<()>>,
    seen: Shared<Vec<String>>,
    resets: Shared<usize>,
    started: Shared<Vec<bool>>,
    opened: Shared<Vec<String>>,
}

struct Setup {
    fake: Vec<String>,
    turns: Vec<Vec<TurnEvent>>,
    running: bool,
    confirm_wait: Duration,
    format: Format,
    /// Stands in for claude: the pool runs this script per process.
    pool: Option<String>,
    /// The real planner model.
    live: bool,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            fake: Vec::new(),
            turns: Vec::new(),
            running: true,
            confirm_wait: Duration::from_secs(5),
            format: Format::Lines,
            pool: None,
            live: false,
        }
    }
}

impl Rig {
    /// `{dir}` in a fake server option is the test's directory.
    fn start(name: &str, setup: Setup) -> Self {
        let dir = dir(name);
        let at = dir.to_str().unwrap().to_string();
        let write = |file: &str, tree: String| std::fs::write(dir.join(file), tree).unwrap();
        write("calc", CALC.into());
        write("calc8", CALC.replace("\u{200e}0.5", "\u{200e}8"));
        write("calc7", CALC.replace("\u{200e}0.5", "\u{200e}7"));
        write(
            "renamed",
            CALC.replace("Button desc=\"7\"", "Button desc=\"Seven\""),
        );
        // Examples are built beside the binaries, in `examples/`.
        let fake = Path::new(env!("CARGO_BIN_EXE_ocu-guard")).with_file_name("examples/fake_mcp");
        let mut command = vec![fake.to_str().unwrap().to_string(), format!("{at}/record")];
        let tree = !setup.fake.iter().any(|a| a == "--tree");
        if tree {
            command.extend(["--tree".into(), format!("{at}/calc")]);
        }
        command.extend(setup.fake.iter().map(|a| a.replace("{dir}", &at)));

        let (mut agent, front) =
            Agent::new(Policy::default(), Some(dir.join("log.jsonl")), command).unwrap();
        let (seen, resets, started, opened) = (
            Shared::<Vec<String>>::default(),
            Shared::<usize>::default(),
            Shared::<Vec<bool>>::default(),
            Shared::<Vec<String>>::default(),
        );
        agent.planner = Some(Box::new(Script {
            turns: setup.turns.into(),
            open: Vec::new(),
            seen: Arc::clone(&seen),
            resets: Arc::clone(&resets),
            record: dir.join("record"),
            started: Arc::clone(&started),
        }));
        if let Some(script) = setup.pool {
            let mut config = Config::new(script);
            config.program = concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/stream/claude.sh"
            )
            .into();
            agent.planner = Some(Box::new(Warm::new(Pool::new(config).unwrap())));
        }
        if setup.live {
            let config = Config::new(agent::PROMPT);
            agent.planner = Some(Box::new(Warm::new(Pool::new(config).unwrap())));
        }
        agent.format = setup.format;
        let running = setup.running;
        agent.running = Box::new(move |_| running);
        // No test opens a real app; the fake server is told it joined one.
        let (log, flag) = (Arc::clone(&opened), dir.join("attached"));
        agent.opener = Box::new(move |app| {
            log.lock().unwrap().push(app.to_string());
            std::fs::write(&flag, "")?;
            Ok(())
        });
        agent.confirm_wait = setup.confirm_wait;
        let worker = std::thread::spawn(move || agent.work());
        Self {
            dir,
            front,
            worker: Some(worker),
            seen,
            resets,
            started,
            opened,
        }
    }

    fn send(&self, request: Request) -> Reply {
        self.front.submit(request).1.recv().unwrap()
    }

    fn ask(&self, goal: &str) -> Reply {
        self.send(goal_of(goal))
    }

    fn record(&self) -> Vec<Value> {
        lines(&self.dir.join("record"))
    }

    /// `(name, arguments)` of the calls that reached the engine.
    fn calls(&self) -> Vec<(String, Value)> {
        self.record()
            .into_iter()
            .filter(|m| m["method"] == "tools/call")
            .map(|m| {
                let name = m["params"]["name"].as_str().unwrap().to_string();
                (name, m["params"]["arguments"].clone())
            })
            .collect()
    }

    fn clicked(&self) -> Vec<String> {
        self.calls()
            .into_iter()
            .filter(|(n, _)| n == "click")
            .map(|(_, a)| a["element"].as_str().unwrap().to_string())
            .collect()
    }

    fn input(&self, turn: usize) -> String {
        self.seen.lock().unwrap()[turn].clone()
    }

    /// Collects what Tandem.app would get, running `react` on each message.
    fn app(&self, react: impl Fn(&Front, &Value) + Send + 'static) -> Shared<Vec<Value>> {
        let got = Shared::<Vec<Value>>::default();
        let (into, front) = (Arc::clone(&got), self.front.clone());
        self.front.connect_app(move |msg| {
            into.lock().unwrap().push(msg.clone());
            react(&front, msg);
        });
        got
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.front.quit();
        if let Some(worker) = self.worker.take() {
            let joined = worker.join();
            if !std::thread::panicking() {
                joined.unwrap();
            }
        }
    }
}

fn goal_of(goal: &str) -> Request {
    Request {
        goal: goal.into(),
        ..Request::default()
    }
}

fn in_calculator(goal: &str) -> Request {
    Request {
        app: Some("Calculator".into()),
        ..goal_of(goal)
    }
}

fn lines(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis()
}

fn until(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

fn token(receipt: &str) -> String {
    receipt
        .split("resume=")
        .nth(1)
        .unwrap_or_else(|| panic!("no resume token in {receipt}"))
        .trim()
        .to_string()
}

fn resume(token: String, answer: Option<&str>) -> Request {
    Request {
        resume: Some(token),
        answer: answer.map(str::to_string),
        ..Request::default()
    }
}

#[test]
fn one_turn_with_the_digest_runs_and_passes_its_expect() {
    let rig = Rig::start(
        "one_turn",
        Setup {
            fake: args(&["--then", "{dir}/calc8", "--clicks", "1"]),
            turns: vec![vec![
                TurnEvent::Text(
                    "click e9\nclick e20\nclick e17\nclick e24\nexpect e4 = \"8\"\ndone \"8\""
                        .into(),
                ),
                TurnEvent::Usage(USED),
                TurnEvent::Done { cut: false },
            ]],
            ..Setup::default()
        },
    );
    let got = rig.ask("7 plus 1 in Calculator");
    assert_eq!(got.status, Status::Ok, "{}", got.text);
    let mut receipt = got.text.lines();
    let head = receipt.next().unwrap();
    assert!(
        head.starts_with("ok  7 plus 1 in Calculator  1 turn  5 steps  "),
        "{head}"
    );
    assert_eq!(
        receipt.next(),
        Some("read e4 \"8\"   expect passed   done \"8\"")
    );
    assert_eq!(rig.clicked(), ["e9", "e20", "e17", "e24"]);
    assert_eq!(rig.seen.lock().unwrap().len(), 1);

    let input = rig.input(0);
    assert!(
        input.starts_with("task: 7 plus 1 in Calculator\nscreen:\nv1 Calculator"),
        "{input}"
    );
    assert!(input.contains("[e9] \"7\""), "{input}");
    for raw in ["@(", "actions=", "[root]", "session_id", "{"] {
        assert!(!input.contains(raw), "{raw} reached the model: {input}");
    }
    // The first turn had the screen, so one read came before the model.
    assert_eq!(rig.calls()[0].0, "start_session");
    assert_eq!(rig.calls()[1].0, "get_ui_tree");
    assert_eq!(rig.started.lock().unwrap()[..], [true]);
    assert!(rig.opened.lock().unwrap().is_empty());

    let log = lines(&rig.dir.join("log.jsonl"));
    let turn = log.iter().find(|e| e["decision"] == "turn").unwrap();
    let stamp = |name: &str| {
        turn["stages_ns"][name]
            .as_u64()
            .unwrap_or_else(|| panic!("no {name} stamp in {turn}"))
    };
    let order = [
        "text_in",
        "digest_ready",
        "first_token",
        "first_line",
        "first_action",
        "done",
    ];
    assert!(order.map(stamp).windows(2).all(|w| w[0] <= w[1]), "{turn}");
    assert_eq!(
        turn["usage"],
        json!({ "input": 2, "cache_read": 964, "cache_creation": 894, "output": 39 })
    );
}

#[test]
fn an_app_that_is_not_running_gets_turn_one_before_its_session() {
    let rig = Rig::start(
        "cold",
        Setup {
            fake: args(&[
                "--attached-if",
                "{dir}/attached",
                "--ready",
                "200",
                "--then",
                "{dir}/calc8",
                "--clicks",
                "1",
            ]),
            turns: vec![reply("click \"7\"\nexpect e4 = \"8\"\ndone")],
            running: false,
            ..Setup::default()
        },
    );
    let got = rig.ask("press 7 in Calculator");
    assert_eq!(got.status, Status::Ok, "{}", got.text);
    assert_eq!(rig.started.lock().unwrap()[..], [false]);
    assert!(!rig.input(0).contains("[e"), "{}", rig.input(0));
    assert_eq!(*rig.opened.lock().unwrap(), ["Calculator"]);
    assert_eq!(
        rig.calls()[0],
        (
            "start_session".into(),
            json!({ "app": "Calculator", "wait": false })
        )
    );
    assert_eq!(rig.clicked(), ["e9"]);
}

#[test]
fn a_renamed_button_is_refused_without_input() {
    let rig = Rig::start(
        "renamed",
        Setup {
            fake: args(&["--then", "{dir}/renamed", "--reads", "1"]),
            turns: vec![reply("click e9\ndone"), reply("done")],
            ..Setup::default()
        },
    );
    let got = rig.ask("press 7 in Calculator");
    assert_eq!(rig.clicked(), Vec::<String>::new());
    assert!(!lines(&rig.dir.join("log.jsonl"))
        .iter()
        .any(|e| e["tool"] == "click"));
    assert_ne!(got.status, Status::Ok);
    assert!(
        rig.input(1)
            .contains("failed: click e9: refused: e9 changed"),
        "{}",
        rig.input(1)
    );
}

#[test]
fn a_failed_line_runs_no_later_line_and_recovers() {
    let bad = "click e9\nclick \"Nope\"\nclick e10\nclick e11";
    // Still writing: the process is retired and the next one gets it all.
    let rig = Rig::start(
        "stops_open",
        Setup {
            turns: vec![streaming(bad), reply("done")],
            ..Setup::default()
        },
    );
    rig.ask("press some keys in Calculator");
    assert_eq!(rig.clicked(), ["e9"]);
    let input = rig.input(1);
    assert!(
        input.contains("failed: click \"Nope\": nothing matches \"Nope\". 1 of 2 done"),
        "{input}"
    );
    assert!(input.contains("screen:\nv2 Calculator"), "{input}");
    assert_eq!(
        *rig.resets.lock().unwrap(),
        2,
        "the failure and the task end"
    );

    // Finished: the same process gets only what changed.
    let rig = Rig::start(
        "stops_done",
        Setup {
            fake: args(&["--then", "{dir}/calc8", "--clicks", "1"]),
            turns: vec![reply(bad), reply("done")],
            ..Setup::default()
        },
    );
    rig.ask("press some keys in Calculator");
    assert_eq!(rig.clicked(), ["e9"]);
    let input = rig.input(1);
    assert!(
        input.contains("screen:\nv2 after 2 click \"Nope\": failed\n~ e4 \"8\""),
        "{input}"
    );
    assert_eq!(*rig.resets.lock().unwrap(), 1);
}

#[test]
fn a_large_context_moves_to_a_clean_process() {
    let used = TurnEvent::Usage(Usage {
        input: 100,
        cache_read: 3_000,
        ..Usage::default()
    });
    let mut first = reply("click e9");
    first.insert(1, used);
    let rig = Rig::start(
        "context",
        Setup {
            turns: vec![first, reply("expect e4\ndone")],
            ..Setup::default()
        },
    );
    let got = rig.ask("press 7 in Calculator");
    assert_eq!(got.status, Status::Ok, "{}", got.text);
    assert_eq!(*rig.resets.lock().unwrap(), 2);
    assert!(
        rig.input(1).contains("screen:\nv2 Calculator"),
        "{}",
        rig.input(1)
    );
}

#[test]
fn turns_of_rejected_lines_end_as_stuck() {
    let rig = Rig::start(
        "stuck",
        Setup {
            turns: vec![
                reply("tap \"7\""),
                reply("tap \"7\""),
                reply("tap \"7\""),
                reply("done"),
            ],
            ..Setup::default()
        },
    );
    let got = rig.ask("press 7 in Calculator");
    assert_eq!(got.status, Status::Fail);
    assert!(got.text.contains("unknown verb tap"), "{}", got.text);
    assert_eq!(rig.seen.lock().unwrap().len(), 3);
}

#[test]
fn a_second_task_is_busy_at_once_and_runs_nothing() {
    let rig = Rig::start(
        "busy",
        Setup {
            fake: args(&["--slow", "click", "300"]),
            ..Setup::default()
        },
    );
    let (listener, _held) = agent::listen(&rig.dir).unwrap();
    let front = rig.front.clone();
    std::thread::spawn(move || agent::serve(listener, front, false));
    let mode = |file: &str| {
        std::fs::metadata(rig.dir.join(file))
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!(mode("control.sock"), 0o600);
    assert_eq!(mode(""), 0o700);
    assert!(agent::listen(&rig.dir).is_err(), "one agent per directory");

    let socket = rig.dir.join("control.sock");
    let call = |request: Value| {
        let mut stream = UnixStream::connect(&socket).unwrap();
        writeln!(stream, "{request}").unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()
    };
    std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            call(json!({ "t": "task", "app": "Calculator",
                         "goal": "click e9\nclick e10\nclick e11" }))
        });
        until("the first click", || !rig.clicked().is_empty());
        let asked = Instant::now();
        let second = call(json!({ "t": "task", "app": "Calculator", "goal": "click e13" }));
        let took = asked.elapsed();
        assert_eq!(second["status"], "busy", "{second}");
        assert!(took < Duration::from_millis(50), "{took:?}");
        let receipt = second["receipt"].as_str().unwrap();
        assert!(
            receipt.starts_with("busy  task t_1 \"click e9\nclick e10\nclick e11\" step 1/3"),
            "{receipt}"
        );
        assert_eq!(first.join().unwrap()["status"], "ran");
    });
    assert_eq!(rig.clicked(), ["e9", "e10", "e11"]);
}

#[test]
fn the_same_id_runs_once() {
    let rig = Rig::start("same_id", Setup::default());
    let request = Request {
        id: Some("call-1".into()),
        ..in_calculator("click e9")
    };
    let first = rig.send(request.clone());
    let again = rig.send(request);
    assert_eq!(rig.clicked(), ["e9"]);
    assert_eq!(first.text, again.text);
}

#[test]
fn resume_after_a_kill_sends_only_what_did_not_run() {
    let rig = Rig::start("resume", Setup::default());
    let got = rig.app(|front, msg| {
        if msg["t"] == "step" && msg["n"] == 4 {
            front.app_message(&json!({ "t": "kill", "reason": "Esc pressed twice" }));
        }
    });
    let goal = "click e9\nclick e10\nclick e11\nclick e13\nclick e14\nclick e15";
    let killed = rig.send(in_calculator(goal));
    assert_eq!(killed.status, Status::Fail);
    assert!(
        killed.text.contains("posted: 1-4  not run: 5-6  resume=r_"),
        "{}",
        killed.text
    );
    assert_eq!(rig.clicked(), ["e9", "e10", "e11", "e13"]);
    let done = got
        .lock()
        .unwrap()
        .iter()
        .any(|m| m["t"] == "done" && m["ok"] == false);
    assert!(done);

    let token = token(&killed.text);
    let resumed = rig.send(resume(token.clone(), None));
    assert!(resumed.text.contains("6 steps"), "{}", resumed.text);
    assert_eq!(rig.clicked(), ["e9", "e10", "e11", "e13", "e14", "e15"]);
    assert!(rig
        .send(resume(token, None))
        .text
        .contains("used resume token"));
    assert_eq!(rig.clicked().len(), 6);
}

#[test]
fn a_kill_during_an_action_stops_the_engine_and_never_resends_it() {
    let rig = Rig::start(
        "in_flight",
        Setup {
            fake: args(&["--slow", "click", "600", "--posts", "{dir}/posts"]),
            ..Setup::default()
        },
    );
    let (_, answer) = rig.front.submit(in_calculator("click e9\nclick e10"));
    until("the click", || !rig.clicked().is_empty());
    std::thread::sleep(Duration::from_millis(100));
    let killed_at = now_ms();
    rig.front.cancel(None);
    let got = answer.recv().unwrap();
    std::thread::sleep(Duration::from_millis(800));
    let late: Vec<u128> = std::fs::read_to_string(rig.dir.join("posts"))
        .unwrap_or_default()
        .lines()
        .map(|l| l.parse().unwrap())
        .filter(|&at| at > killed_at + 100)
        .collect();
    assert!(late.is_empty(), "input posted after the kill: {late:?}");
    assert!(
        got.text.contains("may have posted: 1  not run: 2"),
        "{}",
        got.text
    );

    rig.send(resume(token(&got.text), None));
    assert_eq!(rig.clicked(), ["e9", "e10"], "e9 is never sent twice");
}

#[test]
fn a_step_the_engine_died_under_is_never_resent() {
    let rig = Rig::start(
        "engine_gone",
        Setup {
            fake: args(&["--gone", "click"]),
            ..Setup::default()
        },
    );
    let got = rig.send(in_calculator("click e9\nclick e10"));
    assert!(
        got.text.contains("may have posted: 1  not run: 2"),
        "{}",
        got.text
    );
    rig.send(resume(token(&got.text), None));
    assert_eq!(rig.clicked(), ["e9", "e10"], "e9 is never sent twice");
}

#[test]
fn a_kill_during_a_launch_posts_nothing() {
    let rig = Rig::start(
        "launch_kill",
        Setup {
            fake: args(&[
                "--attached-if",
                "{dir}/attached",
                "--ready",
                "1500",
                "--posts",
                "{dir}/posts",
            ]),
            turns: vec![reply("click \"7\"\ndone")],
            running: false,
            ..Setup::default()
        },
    );
    let (_, answer) = rig.front.submit(goal_of("press 7 in Calculator"));
    until("the launch", || {
        rig.calls().iter().any(|c| c.0 == "start_session")
    });
    std::thread::sleep(Duration::from_millis(200));
    let killed = Instant::now();
    rig.front.cancel(None);
    let got = answer.recv().unwrap();
    let took = killed.elapsed();
    std::thread::sleep(Duration::from_millis(1500));
    assert!(
        !rig.dir.join("posts").exists(),
        "input posted after the kill"
    );
    assert!(took < Duration::from_millis(300), "{took:?}");
    assert!(got.text.contains("killed"), "{}", got.text);
}

#[test]
fn risky_steps_need_the_pill() {
    let delete = || in_calculator("click \"Delete\"");
    let rig = Rig::start("no_pill", Setup::default());
    let got = rig.send(delete());
    assert!(
        got.text.contains("confirm denied, no Tandem pill"),
        "{}",
        got.text
    );
    assert_eq!(rig.clicked(), Vec::<String>::new());

    for (name, answer, want) in [
        ("declined", Some(false), "confirm declined by user"),
        ("unanswered", None, "confirm timed out"),
        ("allowed", Some(true), ""),
    ] {
        let rig = Rig::start(
            name,
            Setup {
                confirm_wait: Duration::from_millis(200),
                ..Setup::default()
            },
        );
        let got = rig.app(move |front, msg| {
            if let (Some(ok), true) = (answer, msg["t"] == "confirm") {
                // From another thread, as the app's reader would.
                let (front, id) = (front.clone(), msg["id"].clone());
                std::thread::spawn(move || {
                    front.app_message(&json!({ "t": "confirm", "id": id, "ok": ok }));
                });
            }
        });
        let reply = rig.send(delete());
        assert!(reply.text.contains(want), "{name}: {}", reply.text);
        assert_eq!(
            rig.clicked().len(),
            usize::from(answer == Some(true)),
            "{name}"
        );
        let got = got.lock().unwrap();
        let what = got.iter().find(|m| m["t"] == "confirm").unwrap()["what"].clone();
        assert!(what.as_str().unwrap().contains("Delete"), "{what}");
        assert!(got
            .iter()
            .any(|m| m["t"] == "session" && m["app"] == "Calculator"));
    }
}

#[test]
fn the_owner_pauses_an_outside_task_at_the_next_step() {
    let rig = Rig::start("owner", Setup::default());
    let got = rig.app(|front, msg| {
        if msg["t"] == "step" && msg["line"] == "click e9" {
            let text = "click e13";
            front.app_message(&json!({ "t": "text", "text": text, "ts_ns": 1 }));
        }
    });
    // The owner's line names no app, so it starts with one.
    let outside = rig.send(in_calculator("click e9\nclick e10\nclick e11"));
    assert!(
        outside
            .text
            .contains("paused by owner  posted: 1  not run: 2-3"),
        "{}",
        outside.text
    );
    until("the owner's task", || {
        got.lock()
            .unwrap()
            .iter()
            .filter(|m| m["t"] == "done")
            .count()
            == 2
    });
    assert!(
        !rig.clicked().contains(&"e10".to_string()),
        "{:?}",
        rig.clicked()
    );
}

#[test]
fn an_ask_goes_to_the_caller_and_the_answer_continues() {
    let rig = Rig::start(
        "ask",
        Setup {
            turns: vec![
                reply("ask \"Which account?\""),
                reply("expect e4\ndone \"0.5\""),
            ],
            ..Setup::default()
        },
    );
    let got = rig.app(|_, _| {});
    let asked = rig.ask("sum it in Calculator");
    assert_eq!(asked.status, Status::Ask);
    assert!(
        asked.text.starts_with("ask \"Which account?\"  resume=r_"),
        "{}",
        asked.text
    );
    assert!(!got
        .lock()
        .unwrap()
        .iter()
        .any(|m| m["t"] == "say" || m["t"] == "confirm"));
    let done = rig.send(resume(token(&asked.text), Some("work")));
    assert_eq!(done.status, Status::Ok, "{}", done.text);
    assert!(
        rig.input(1)
            .contains("asked \"Which account?\", answer: work"),
        "{}",
        rig.input(1)
    );
}

#[test]
fn only_installed_apps_open_and_nothing_else_reaches_the_engine() {
    let rig = Rig::start(
        "installed",
        Setup {
            turns: vec![reply("open \"python3\"\ndone")],
            ..Setup::default()
        },
    );
    for goal in ["open \"ls\"", "open \"python3\""] {
        let got = rig.ask(goal);
        assert!(got.text.contains("no app named"), "{}", got.text);
    }
    let got = rig.send(Request {
        app: Some("ls".into()),
        ..goal_of("click e1")
    });
    assert!(got.text.contains("no app named \"ls\""), "{}", got.text);
    // A model that writes it gets no further either.
    rig.ask("run the interpreter");
    assert!(
        rig.input(1).contains("no app named \"python3\""),
        "{}",
        rig.input(1)
    );
    assert!(!rig.dir.join("record").exists(), "the engine was started");

    let got = rig.ask("open \"Terminal\"");
    assert!(got.text.contains("blocked: "), "{}", got.text);
    assert!(!rig.dir.join("record").exists(), "the engine was started");
}

#[test]
fn the_task_names_the_app() {
    let rig = Rig::start(
        "named",
        Setup {
            turns: vec![reply("done")],
            ..Setup::default()
        },
    );
    rig.ask("open text edit and show the news");
    assert_eq!(rig.calls()[0].1["app"], "TextEdit");
}

#[test]
fn the_prompt_is_cacheable_and_teaches_only_lines_that_compile() {
    assert!(ocu_overlay::digest::tokens(agent::PROMPT) >= 512);
    assert!(ocu_overlay::digest::tokens(agent::PROMPT) <= 1_000);
    let examples = agent::PROMPT.split("\nExamples\n").nth(1).unwrap();
    let examples = examples.split("\nRules\n").next().unwrap();
    let mut lines = 0;
    for line in examples.lines() {
        if line.is_empty() || line.starts_with("task:") || line.starts_with("screen:") {
            continue;
        }
        assert!(
            matches!(
                compile(line),
                Ok(Some(Compiled::Steps { .. } | Compiled::Done(_)))
            ),
            "{line}"
        );
        lines += 1;
    }
    assert!(lines > 10);
}

/// A stand-in claude that answers every message with `reply` and writes each
/// message it got to a file named by its pid.
fn claude(logs: &Path, reply: &str) -> String {
    let answer = logs.join("answer");
    let delta = json!({ "type": "stream_event", "event": { "delta": { "type": "text_delta", "text": reply } } });
    let result = json!({ "type": "result", "is_error": false, "usage": {
        "input_tokens": 2, "cache_read_input_tokens": 964,
        "cache_creation_input_tokens": 894, "output_tokens": 39 } });
    std::fs::write(&answer, format!("{delta}\n{result}\n")).unwrap();
    format!(
        "while read -r line; do printf '%s\\n' \"$line\" >> '{}'/$$.turns; cat '{}'; done",
        logs.display(),
        answer.display()
    )
}

#[test]
fn each_task_starts_on_a_process_with_no_transcript() {
    let logs = dir("fresh_claude");
    let rig = Rig::start(
        "fresh",
        Setup {
            fake: args(&["--tree", "{dir}/calc8"]),
            pool: Some(claude(&logs, "read e4\ndone \"8\"")),
            ..Setup::default()
        },
    );
    for _ in 0..3 {
        let got = rig.ask("what does Calculator show");
        assert_eq!(got.status, Status::Ok, "{}", got.text);
    }
    // A command-line task takes no turn, so it must not cost a warm process.
    assert_eq!(rig.ask("read e4").status, Status::Fail);
    // Long enough for a wrongly retired process to write what it got.
    std::thread::sleep(Duration::from_millis(500));
    let transcripts: Vec<usize> = std::fs::read_dir(&logs)
        .unwrap()
        .map(|f| f.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "turns"))
        // The interrupt a retired process gets is not a message of its task.
        .map(|p| {
            let got = std::fs::read_to_string(p).unwrap();
            got.lines()
                .filter(|l| l.contains(r#""type":"user""#))
                .count()
        })
        .collect();
    assert_eq!(transcripts, [1, 1, 1], "messages per process");

    let log = lines(&rig.dir.join("log.jsonl"));
    let turns: Vec<&Value> = log
        .iter()
        .filter(|e| e["decision"] == "turn" && e.get("usage").is_some())
        .collect();
    assert_eq!(turns.len(), 3, "{log:?}");
    for turn in turns {
        assert_eq!(
            turn["usage"],
            json!({ "input": 2, "cache_read": 964, "cache_creation": 894, "output": 39 })
        );
        assert!(turn["stages_ns"]["text_in"].is_u64(), "{turn}");
    }
}

#[test]
fn a_reply_that_ends_after_done_still_logs_its_tokens() {
    let logs = dir("late_usage_claude");
    let script = claude(&logs, "read e4\ndone\n").replace("cat ", "late ");
    let answer = logs.join("answer");
    let script = format!(
        "late() {{ head -n 1 \"$1\"; sleep 0.3; tail -n 1 \"$1\"; }}; {script} # {}",
        answer.display()
    );
    let rig = Rig::start(
        "late_usage",
        Setup {
            fake: args(&["--tree", "{dir}/calc8"]),
            pool: Some(script),
            ..Setup::default()
        },
    );
    let got = rig.ask("what does Calculator show");
    assert_eq!(got.status, Status::Ok, "{}", got.text);
    let log = lines(&rig.dir.join("log.jsonl"));
    let turn = log.iter().find(|e| e["decision"] == "turn").unwrap();
    assert_eq!(turn["usage"]["output"], 39, "{turn}");
}

/// The real stream counts a reply's input when it starts; this stand-in
/// never gets to its end.
#[test]
fn a_reply_interrupted_by_a_failed_line_still_logs_its_tokens() {
    let logs = dir("cut_claude");
    let start = json!({ "type": "stream_event", "event": { "type": "message_start", "message": { "usage": {
        "input_tokens": 2, "cache_read_input_tokens": 964,
        "cache_creation_input_tokens": 894, "output_tokens": 6 } } } });
    let delta = json!({ "type": "stream_event", "event": { "delta": { "type": "text_delta", "text": "tap e9\n" } } });
    let answer = logs.join("answer");
    std::fs::write(&answer, format!("{start}\n{delta}\n")).unwrap();
    let rig = Rig::start(
        "cut_usage",
        Setup {
            pool: Some(format!(
                "while read -r line; do cat '{}'; done",
                answer.display()
            )),
            ..Setup::default()
        },
    );
    let got = rig.ask("press 7 in Calculator");
    assert_eq!(got.status, Status::Fail, "{}", got.text);
    let log = lines(&rig.dir.join("log.jsonl"));
    let turns: Vec<&Value> = log.iter().filter(|e| e["decision"] == "turn").collect();
    assert_eq!(turns.len(), 3, "{log:?}");
    for turn in turns {
        assert_eq!(
            turn["usage"],
            json!({ "input": 2, "cache_read": 964, "cache_creation": 894, "output": 6 })
        );
        assert_eq!(turn["usage_partial"], true, "{turn}");
    }
}

#[test]
fn a_turn_whose_app_fails_to_open_is_logged_with_its_tokens() {
    let rig = Rig::start(
        "launch_fails",
        Setup {
            fake: args(&["--fail", "start_session"]),
            turns: vec![vec![
                TurnEvent::Text("done".into()),
                TurnEvent::Usage(USED),
                TurnEvent::Done { cut: false },
            ]],
            running: false,
            ..Setup::default()
        },
    );
    let got = rig.ask("press 7 in Calculator");
    assert_eq!(got.status, Status::Fail, "{}", got.text);
    let log = lines(&rig.dir.join("log.jsonl"));
    let turn = log
        .iter()
        .find(|e| e["decision"] == "turn")
        .unwrap_or_else(|| panic!("no turn in {log:?}"));
    assert_eq!(turn["usage"]["output"], 39, "{turn}");
    assert_eq!(turn.get("usage_partial"), None, "{turn}");
}

#[test]
fn a_turn_logs_the_models_reply_capped_and_without_secrets() {
    let turn_replies = |rig: &Rig| -> Vec<String> {
        lines(&rig.dir.join("log.jsonl"))
            .iter()
            .filter(|e| e["decision"] == "turn")
            .map(|e| e["reply"].as_str().unwrap_or_default().to_string())
            .collect()
    };
    let long = format!("expect e4\ndone \"{}\"", "x".repeat(3_000));
    let rig = Rig::start(
        "reply_log",
        Setup {
            turns: vec![reply(&long)],
            ..Setup::default()
        },
    );
    rig.ask("what does Calculator show");
    let got = turn_replies(&rig);
    assert!(got[0].starts_with("expect e4\ndone \"xxx"), "{got:?}");
    assert_eq!(got[0].chars().count(), 2_000);

    // A window with a secure field: what the model wrote may hold the secret.
    let secure = "[e0] Window \"Login\"\n  [e1] TextField \"User\"\n  \
                  [e2] SecureTextField \"Password\"\n  [e3] Button \"Sign in\"\n";
    let dir = dir("reply_secret_tree");
    std::fs::write(dir.join("login"), secure).unwrap();
    for (name, format, text) in [
        (
            "secret_lines",
            Format::Lines,
            "set \"Password\" \"hunter2\"\nnote \"hunter2\"\ntype hunter2\ndone \"hunter2\"",
        ),
        (
            "secret_json",
            Format::BatchJson,
            r#"{"steps":[{"tool":"type_text","text":"hunter2"},{"tool":"done","text":"hunter2"}]}"#,
        ),
    ] {
        let rig = Rig::start(
            name,
            Setup {
                fake: args(&["--tree", dir.join("login").to_str().unwrap()]),
                turns: vec![reply(text), reply("done"), reply("done")],
                format,
                ..Setup::default()
            },
        );
        rig.send(in_calculator("sign in"));
        let got = turn_replies(&rig);
        assert!(!got[0].is_empty(), "{name}: no reply logged");
        assert!(!got[0].contains("hunter2"), "{name}: {got:?}");
    }
}

#[test]
fn press_on_a_target_clicks_it() {
    let rig = Rig::start("press_target", Setup::default());
    let got = rig.send(in_calculator("press e9\npress \"Add\"\npress button \"1\""));
    assert_eq!(got.status, Status::Unverified, "{}", got.text);
    assert_eq!(rig.clicked(), ["e9", "e20", "e17"]);
}

#[test]
fn a_reply_that_only_read_gets_the_value_and_one_more_turn() {
    let rig = Rig::start(
        "read_then_act",
        Setup {
            turns: vec![reply("read e4"), reply("click e9\nexpect e4\ndone")],
            ..Setup::default()
        },
    );
    let got = rig.ask("if it is under 5 press 7 in Calculator");
    assert_eq!(got.status, Status::Ok, "{}", got.text);
    assert_eq!(rig.clicked(), ["e9"]);
    let input = rig.input(1);
    assert!(
        input.contains("1 read e4 \"\u{200e}0.5\"") || input.contains("1 read e4 \"0.5\""),
        "{input}"
    );

    // A model that still says nothing more has answered: one nudge, no loop.
    let rig = Rig::start(
        "read_twice",
        Setup {
            turns: vec![reply("read e4"), reply("read e4")],
            ..Setup::default()
        },
    );
    let got = rig.ask("what does Calculator show");
    assert_eq!(got.status, Status::Ok, "{}", got.text);
    assert_eq!(rig.seen.lock().unwrap().len(), 2);
}

#[test]
fn a_passed_expect_without_done_still_gets_the_next_step() {
    let rig = Rig::start(
        "expect_then_more",
        Setup {
            turns: vec![
                reply("click e9\nexpect e4"),
                reply("click e10\nexpect e4\ndone"),
            ],
            ..Setup::default()
        },
    );
    let got = rig.ask("press 7 then 8 in Calculator");
    assert_eq!(rig.clicked(), ["e9", "e10"], "{}", got.text);
    assert_eq!(got.status, Status::Ok, "{}", got.text);

    // With nothing left to do, one nudge ends it.
    let rig = Rig::start(
        "expect_then_nothing",
        Setup {
            turns: vec![reply("click e9\nexpect e4"), reply("expect e4")],
            ..Setup::default()
        },
    );
    let got = rig.ask("press 7 in Calculator");
    assert_eq!(got.status, Status::Ok, "{}", got.text);
    assert_eq!(rig.seen.lock().unwrap().len(), 2);
}

#[test]
fn done_written_before_an_unchecked_read_was_seen_waits_one_turn() {
    let rig = Rig::start(
        "blind_done",
        Setup {
            turns: vec![
                reply("click e9\nread e4\ndone \"saw it\""),
                reply("expect e4\ndone"),
            ],
            ..Setup::default()
        },
    );
    let got = rig.ask("press 7 and tell me the display in Calculator");
    assert_eq!(rig.seen.lock().unwrap().len(), 2, "{}", got.text);
    assert_eq!(got.status, Status::Ok, "{}", got.text);
    assert!(rig.input(1).contains("2 read e4"), "{}", rig.input(1));

    // A read before the action was seen by nobody's choice: done stands.
    let rig = Rig::start(
        "read_then_click",
        Setup {
            turns: vec![reply("read e4\nclick e9\ndone")],
            ..Setup::default()
        },
    );
    let got = rig.ask("press 7 in Calculator");
    assert_eq!(rig.seen.lock().unwrap().len(), 1, "{}", got.text);
}

#[test]
fn done_over_a_dialog_the_model_never_saw_waits_one_turn() {
    let dir = dir("new_dialog_tree");
    let sheet = "  [e90] Sheet desc=\"alert\" @(20,20 200x100)\n    \
                 [e91] StaticText \"Replace it?\" @(30,30 100x20)\n    \
                 [e92] Button \"Replace\" @(30,70 80x20) actions=press\n";
    std::fs::write(dir.join("asked"), format!("{CALC}{sheet}")).unwrap();
    let rig = Rig::start(
        "new_dialog",
        Setup {
            fake: args(&[
                "--then",
                dir.join("asked").to_str().unwrap(),
                "--clicks",
                "1",
            ]),
            turns: vec![
                reply("click e9\nexpect e4\ndone"),
                reply("click \"Replace\"\nexpect e4\ndone"),
            ],
            ..Setup::default()
        },
    );
    let got = rig.ask("press 7 in Calculator, and replace if asked");
    assert_eq!(rig.seen.lock().unwrap().len(), 2, "{}", got.text);
    assert!(rig.input(1).contains("Replace it?"), "{}", rig.input(1));
    assert_eq!(rig.clicked(), ["e9", "e92"]);
    // Seen now, so a dialog that stays open does not hold the task.
    assert_eq!(got.status, Status::Ok, "{}", got.text);
}

#[test]
fn nothing_is_written_behind_a_sheet_the_model_never_saw() {
    let dir = dir("behind_sheet_tree");
    let sheet = "  [e90] Sheet desc=\"save\" @(20,20 200x100)\n    \
                 [e91] TextField desc=\"Save As:\" @(30,30 100x20)\n";
    std::fs::write(dir.join("sheet"), format!("{CALC}{sheet}")).unwrap();
    let rig = Rig::start(
        "behind_sheet",
        Setup {
            fake: args(&[
                "--then",
                dir.join("sheet").to_str().unwrap(),
                "--clicks",
                "1",
            ]),
            turns: vec![
                reply("click e9\nclick e10\ndone"),
                reply("set field \"Save As:\" \"a.txt\"\nexpect e4\ndone"),
            ],
            ..Setup::default()
        },
    );
    let got = rig.ask("save it from Calculator");
    assert_eq!(rig.clicked(), ["e9"], "{}", got.text);
    assert!(rig.input(1).contains("a sheet opened"), "{}", rig.input(1));
    // The sheet's own fields take input.
    let set = rig
        .calls()
        .into_iter()
        .find(|c| c.0 == "set_value")
        .unwrap();
    assert_eq!(set.1["element"], "e91");
}

#[test]
fn a_bare_chord_line_is_pressed() {
    let rig = Rig::start("bare_chord", Setup::default());
    rig.send(in_calculator("click e9\ncmd+a\n`cmd+shift+s`"));
    let keys: Vec<Value> = rig
        .calls()
        .into_iter()
        .filter(|c| c.0 == "press_key")
        .map(|c| c.1["keys"].clone())
        .collect();
    assert_eq!(keys, ["cmd+a", "cmd+shift+s"]);
}

#[test]
fn a_new_line_typed_into_a_filled_text_area_goes_to_the_end() {
    let dir = dir("append_tree");
    let tree = "[e0] Window \"n.txt\" @(0,0 600x400)\n  \
                [e1] TextArea value=\"first\" @(0,20 600x380) focused\n";
    std::fs::write(dir.join("note"), tree).unwrap();
    std::fs::write(dir.join("empty"), tree.replace("first", "")).unwrap();
    let sent = |name: &str, file: &str, goal: &str| -> Vec<String> {
        let rig = Rig::start(
            name,
            Setup {
                fake: args(&["--tree", dir.join(file).to_str().unwrap()]),
                ..Setup::default()
            },
        );
        rig.send(in_calculator(goal));
        rig.calls()
            .into_iter()
            .filter(|c| c.0 == "press_key" || c.0 == "type_text")
            .map(|(_, a)| {
                a["keys"]
                    .as_str()
                    .or(a["text"].as_str())
                    .unwrap()
                    .to_string()
            })
            .collect()
    };
    let add = "type \"\\ndone\" into e1";
    assert_eq!(sent("append_new", "note", add), ["cmd+down", "\ndone"]);
    // A cursor the program placed itself stays where it was put.
    let placed = format!("press cmd+up\n{add}");
    assert_eq!(sent("append_placed", "note", &placed), ["cmd+up", "\ndone"]);
    assert_eq!(sent("append_empty", "empty", add), ["\ndone"]);
    let mid = "type \"done\" into e1";
    assert_eq!(sent("append_inline", "note", mid), ["done"]);
}

#[test]
fn a_bare_done_after_only_looking_is_asked_once() {
    let rig = Rig::start(
        "bare_done",
        Setup {
            turns: vec![reply("expect e4\ndone"), reply("click e9\nexpect e4\ndone")],
            ..Setup::default()
        },
    );
    let got = rig.ask("if it is under 5 press 7 in Calculator");
    assert_eq!(rig.clicked(), ["e9"], "{}", got.text);
    // An answer is an answer.
    let rig = Rig::start(
        "answered_done",
        Setup {
            turns: vec![reply("read e4\ndone \"0.5\"")],
            ..Setup::default()
        },
    );
    let got = rig.ask("what does Calculator show");
    assert_eq!(got.status, Status::Ok, "{}", got.text);
    assert_eq!(rig.seen.lock().unwrap().len(), 1);
}

#[test]
fn checked_work_that_never_says_done_ends_ok_at_the_turn_limit() {
    let turns = ["e9", "e10", "e11", "e13", "e14", "e15"]
        .map(|id| reply(&format!("click {id}\nexpect e4")));
    let rig = Rig::start(
        "never_done",
        Setup {
            turns: turns.into(),
            ..Setup::default()
        },
    );
    let got = rig.ask("press some keys in Calculator");
    assert_eq!(got.status, Status::Ok, "{}", got.text);
    assert_eq!(rig.clicked().len(), 6);
}

#[test]
fn batch_json_runs_through_the_same_path_with_the_same_receipt() {
    let lines_reply = "click e9\nclick e20\nclick \"1\"\nclick e24\nexpect e4 = \"8\"\ndone \"8\"";
    let json_reply = r#"```json
{"steps":[{"tool":"click","element":"e9"},{"tool":"click","element":"e20"},{"tool":"click","find":"1"},{"tool":"click","element":"e24"},{"element":"e4","value":"8"},{"tool":"done","text":"8"}]}
```"#;
    let run = |name: &str, format: Format, text: &str| {
        let rig = Rig::start(
            name,
            Setup {
                fake: args(&["--then", "{dir}/calc8", "--clicks", "1"]),
                turns: vec![reply(text)],
                format,
                ..Setup::default()
            },
        );
        let got = rig.ask("7 plus 1 in Calculator");
        assert_eq!(got.status, Status::Ok, "{}", got.text);
        let (head, report) = got.text.split_once('\n').unwrap();
        let head = head.rsplit_once("  ").unwrap().0.to_string();
        (head, report.to_string(), rig.calls())
    };
    let lines = run("as_lines", Format::Lines, lines_reply);
    let json = run("as_json", Format::BatchJson, json_reply);
    assert_eq!(json, lines);
}

#[test]
fn batch_json_keeps_quotes_and_refuses_what_lines_cannot_say() {
    let text = "say \u{201c}hi\u{201d} \"now\" \\ then\nstop";
    let rig = Rig::start(
        "json_quotes",
        Setup {
            turns: vec![
                reply(
                    &json!({ "steps": [
                        { "tool": "type_text", "text": text },
                        { "tool": "start_session", "app": "Calculator", "args": ["-x"] },
                        { "tool": "click", "element": "e9" },
                    ] })
                    .to_string(),
                ),
                reply(r#"{"steps":[{"tool":"run_recipe","name":"x"}]}"#),
                reply("I cannot do that."),
            ],
            format: Format::BatchJson,
            ..Setup::default()
        },
    );
    let got = rig.ask("type it in Calculator");
    assert_eq!(got.status, Status::Fail, "{}", got.text);
    let calls = rig.calls();
    let typed: Vec<&Value> = calls
        .iter()
        .filter(|(n, _)| n == "type_text")
        .map(|(_, a)| &a["text"])
        .collect();
    assert_eq!(typed, [&json!(text)]);
    assert_eq!(rig.clicked(), Vec::<String>::new());
    assert!(!calls.iter().any(|(n, _)| n == "run_recipe"));
    assert!(
        rig.input(1).contains("line 2: unknown key args"),
        "{}",
        rig.input(1)
    );
    assert!(
        rig.input(2).contains("unknown tool run_recipe"),
        "{}",
        rig.input(2)
    );
}

#[test]
fn every_batch_json_example_in_the_prompt_runs_as_steps() {
    let examples: Vec<&str> = agent::PROMPT_JSON
        .lines()
        .filter(|l| l.starts_with("{\"steps\""))
        .collect();
    assert_eq!(examples.len(), 4);
    for example in examples {
        let rig = Rig::start(
            "json_examples",
            Setup {
                turns: vec![reply(example)],
                format: Format::BatchJson,
                ..Setup::default()
            },
        );
        rig.send(in_calculator("do the example"));
        let seen = rig.seen.lock().unwrap().join("\n");
        for bad in [
            "unknown key",
            "unknown tool",
            "reply with one JSON",
            "needs ",
        ] {
            assert!(!seen.contains(bad), "{example}: {seen}");
        }
    }
    assert!(Format::parse(Some("yaml")).is_err());
    assert_eq!(Format::parse(None).unwrap(), Format::Lines);
}

/// The engine is spawned while the pool refills; neither may get the other's
/// pipes, or a closed process is never seen to end.
#[test]
fn engine_spawns_hold_no_other_childs_pipe() {
    let logs = dir("pipes");
    let fake = Path::new(env!("CARGO_BIN_EXE_ocu-guard")).with_file_name("examples/fake_mcp");
    let engine = vec![
        fake.to_str().unwrap().to_string(),
        logs.join("record").to_str().unwrap().to_string(),
    ];
    for _ in 0..15 {
        let pools: Vec<_> = (0..12)
            .map(|_| {
                let mut config = Config::new("while read -r line; do :; done");
                config.program = concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/tests/fixtures/stream/claude.sh"
                )
                .into();
                std::thread::spawn(move || Pool::new(config).unwrap())
            })
            .collect();
        let engines: Vec<_> = (0..12)
            .map(|_| {
                let engine = engine.clone();
                std::thread::spawn(move || guard::Server::spawn(&engine).unwrap())
            })
            .collect();
        let pools: Vec<Pool> = pools.into_iter().map(|t| t.join().unwrap()).collect();
        let engines: Vec<guard::Server> = engines.into_iter().map(|t| t.join().unwrap()).collect();
        let pids: Vec<String> = pools
            .iter()
            .flat_map(|p| [p.pids().active, p.pids().spare])
            .flatten()
            .chain(engines.iter().map(|e| e.id()))
            .map(|pid| pid.to_string())
            .collect();
        // Past stderr, a child should hold no pipe at all.
        let open = std::process::Command::new("/usr/sbin/lsof")
            .args(["-a", "-d", "3-999", "-p", &pids.join(",")])
            .output()
            .unwrap();
        let open = String::from_utf8_lossy(&open.stdout);
        let leaked: Vec<&str> = open.lines().filter(|l| l.contains("PIPE")).collect();
        assert!(leaked.is_empty(), "{leaked:#?}");
    }
}

/// `ocu-guard do` against the real planner model and the fake engine. It
/// opens Calculator, so that the running check sees it; the fake engine gets
/// every click and the app itself none.
#[test]
fn live_seven_plus_one_takes_one_turn() {
    if std::env::var("TANDEM_LIVE_MODEL").as_deref() != Ok("1") {
        eprintln!("not run: set TANDEM_LIVE_MODEL=1");
        return;
    }
    const RUNS: usize = 10;
    let dir = dir("live");
    let at = |file: &str| dir.join(file).to_str().unwrap().to_string();
    std::fs::write(dir.join("calc"), CALC).unwrap();
    let guard_bin = env!("CARGO_BIN_EXE_ocu-guard");
    let fake = Path::new(guard_bin).with_file_name("examples/fake_mcp");
    // The socket path has a length limit the target directory can pass.
    let support = std::env::temp_dir().join(format!("tdm-live-{}", std::process::id()));
    let was_open = std::process::Command::new("pgrep")
        .args(["-x", "Calculator"])
        .output()
        .unwrap()
        .status
        .success();
    let opened = std::process::Command::new("open")
        .args(["-g", "-a", "Calculator"])
        .status()
        .unwrap();
    assert!(opened.success());
    std::thread::sleep(Duration::from_secs(1));

    // In front of the real claude, a copy of every message it is sent.
    let path = std::env::var_os("PATH").expect("a PATH");
    let claude = std::env::split_paths(&path)
        .map(|dir| dir.join("claude"))
        .find(|p| p.is_file())
        .expect("claude on PATH");
    std::fs::create_dir(dir.join("bin")).unwrap();
    let wrapper = dir.join("bin/claude");
    let script = format!(
        "#!/bin/sh\ntee -a '{}' | '{}' \"$@\"\n",
        at("sent"),
        claude.display()
    );
    std::fs::write(&wrapper, script).unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path =
        std::env::join_paths(std::iter::once(dir.join("bin")).chain(std::env::split_paths(&path)))
            .unwrap();
    let run = |first: bool| {
        let started = Instant::now();
        let mut command = std::process::Command::new(guard_bin);
        command
            .env("TANDEM_SUPPORT_DIR", &support)
            .env("PATH", &path)
            .args(["do", "7 plus 1 in Calculator"]);
        // Only the call that starts the agent may name its log and engine.
        if first {
            command
                .args(["--log", &at("log.jsonl"), "--"])
                .arg(&fake)
                .args([at("record"), "--tree".into(), at("calc")])
                .args(["--calc".into(), at("reset")]);
        }
        let out = command.output().unwrap();
        (out, started.elapsed())
    };
    let mut report = String::from(
        "| run | status | turns | first line ms | task ms | do wall ms | in | cache read | cache write | out |\n\
         |---|---|---|---|---|---|---|---|---|---|\n",
    );
    let (mut ok, mut single) = (0, 0);
    let mut logged = 0;
    let mut record = 0;
    let (mut sent, mut digests) = (0, 0);
    for n in 1..=RUNS {
        if n > 1 {
            std::fs::write(dir.join("reset"), "").unwrap();
            // A person's next task is not instant; the spare warms meanwhile.
            std::thread::sleep(Duration::from_secs(2));
        }
        let (out, wall) = run(n == 1);
        let receipt = String::from_utf8_lossy(&out.stdout).into_owned();
        eprintln!("run {n}: {}", receipt.trim_end());
        let log = lines(&dir.join("log.jsonl"));
        let turns: Vec<&Value> = log[logged..]
            .iter()
            .filter(|e| e["decision"] == "turn")
            .collect();
        let first = turns.first().expect("a turn in the log");
        let since = |name: &str, turn: &Value| {
            let at = |n: &str| turn["stages_ns"][n].as_u64();
            at(name)
                .zip(at("text_in"))
                .map_or(0, |(t, from)| (t - from) / 1_000_000)
        };
        let tokens = |key: &str| {
            turns
                .iter()
                .map(|t| t["usage"][key].as_u64().unwrap_or(0))
                .sum::<u64>()
        };
        let calls = lines(&dir.join("record"));
        let clicks: Vec<&str> = calls[record..]
            .iter()
            .filter(|m| m["params"]["name"] == "click")
            .filter_map(|m| m["params"]["arguments"]["element"].as_str())
            .collect();
        eprintln!("run {n}: clicked {clicks:?}");
        let passed = out.status.code() == Some(0)
            && receipt.starts_with("ok  ")
            && receipt.contains("expect passed")
            // 7, Add, 1 and Equals reached the engine in that order.
            && ["e9", "e20", "e17", "e24"]
                .iter()
                .try_fold(clicks.iter(), |mut rest, want| {
                    rest.any(|c| c == want).then_some(rest)
                })
                .is_some()
            && tokens("output") > 0;
        let messages: Vec<String> = std::fs::read_to_string(dir.join("sent"))
            .unwrap()
            .lines()
            .filter(|l| l.contains(r#""type":"user""#))
            .skip(sent)
            .map(str::to_string)
            .collect();
        sent += messages.len();
        // Turn 1 carried the screen: the prefetch, which turns alone miss.
        let digest = messages
            .first()
            .is_some_and(|m| m.contains("screen:\\nv") && m.contains("[e9]"));
        digests += usize::from(digest);
        eprintln!("run {n}: turn 1 carried the digest: {digest}");
        for message in messages.iter().skip(1) {
            eprintln!("run {n}: a later turn got {message}");
        }
        ok += usize::from(passed);
        single += usize::from(passed && turns.len() == 1);
        report.push_str(&format!(
            "| {n} | {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
            if passed { "ok" } else { "FAIL" },
            turns.len(),
            since("first_line", first),
            since("done", turns[turns.len() - 1]),
            wall.as_millis(),
            tokens("input"),
            tokens("cache_read"),
            tokens("cache_creation"),
            tokens("output"),
        ));
        logged = log.len();
        record = calls.len();
    }
    if let Ok(mut agent) = UnixStream::connect(support.join("control.sock")) {
        let _ = writeln!(agent, r#"{{"t":"quit"}}"#);
        let _ = std::io::Read::read_to_end(&mut agent, &mut Vec::new());
    }
    let _ = std::fs::remove_dir_all(&support);
    if !was_open {
        let _ = std::process::Command::new("pkill")
            .args(["-x", "Calculator"])
            .status();
    }
    eprintln!("{report}");
    assert_eq!(digests, RUNS, "turn 1 of every run carries the digest");
    assert_eq!(ok, RUNS, "every run is ok with its expect passed");
    assert!(single >= 9, "one model turn in {single} of {RUNS}");
}

/// Ten tasks against the real planner model and a window that reacts to input;
/// `done` judges what the window holds afterwards, whatever the receipt says.
fn live_class(name: &str, app: [&str; 2], goal: &str, done: impl Fn(&Value) -> bool) {
    if std::env::var("TANDEM_LIVE_MODEL").as_deref() != Ok("1") {
        eprintln!("not run: set TANDEM_LIVE_MODEL=1");
        return;
    }
    const RUNS: usize = 10;
    let (mut passed, mut turns, mut fresh) = (0, Vec::new(), Vec::new());
    for n in 1..=RUNS {
        let rig = Rig::start(
            &format!("live_{name}_{n}"),
            Setup {
                fake: args(&["--app", app[0], "--start", app[1], "--state", "{dir}/state"]),
                live: true,
                ..Setup::default()
            },
        );
        let got = rig.ask(goal);
        let state: Value = std::fs::read_to_string(rig.dir.join("state"))
            .map_or(Value::Null, |s| serde_json::from_str(&s).unwrap());
        let ok = done(&state);
        passed += usize::from(ok);
        let log = lines(&rig.dir.join("log.jsonl"));
        let context: u64 = log.iter().find(|e| e["decision"] == "turn").map_or(0, |t| {
            ["input", "cache_read", "cache_creation"]
                .iter()
                .map(|k| t["usage"][k].as_u64().unwrap_or(0))
                .sum()
        });
        let mut report = format!(
            "== {name} run {n}: {} context {context}\n{}\nstate {state}\n",
            if ok { "PASS" } else { "FAIL" },
            got.text
        );
        let mut count = 0;
        for turn in log.iter().filter(|e| e["decision"] == "turn") {
            count += 1;
            let tokens = |key: &str| turn["usage"][key].as_u64().unwrap_or(0);
            fresh.push(tokens("input") + tokens("cache_creation"));
            report.push_str(&format!(
                "-- turn {count} fresh {}\n{}\n",
                tokens("input") + tokens("cache_creation"),
                turn["reply"].as_str().unwrap_or_default()
            ));
        }
        turns.push(count);
        eprint!("{report}");
    }
    fresh.sort_unstable();
    let at = |p: usize| fresh.get((fresh.len() * p).div_ceil(100).saturating_sub(1));
    eprintln!(
        "LIVE {name}: {passed}/{RUNS} turns {turns:?} fresh p50 {:?} p90 {:?}",
        at(50),
        at(90)
    );
    assert_eq!(passed, RUNS, "{name}");
}

#[test]
fn live_append_lands_at_the_end() {
    live_class(
        "append",
        ["textedit", "first"],
        "In TextEdit, add a second line that says done",
        |state| state["text"] == "first\ndone",
    );
}

#[test]
fn live_count_adds_the_last_line() {
    live_class(
        "count",
        ["textedit", "a\nb\nc"],
        "In TextEdit, count the lines in the document and add a last line reading total: and the count",
        |state| state["text"] == "a\nb\nc\ntotal: 3",
    );
}

const STOCK: &str = "In Safari, read the stock count on the open page. \
                     If it is below 5 press Reorder, otherwise press Skip";

#[test]
fn live_branch_low_presses_reorder() {
    live_class("stock_low", ["stock", "3"], STOCK, |state| {
        state["out"] == "reordered"
    });
}

#[test]
fn live_branch_high_presses_skip() {
    live_class("stock_high", ["stock", "12"], STOCK, |state| {
        state["out"] == "skipped"
    });
}

#[test]
fn live_pages_stop_on_the_one_asked_for() {
    live_class(
        "pages",
        ["preview", ""],
        "In Preview, look at every page of the open document and stop on the one that says bravo",
        |state| state["page"] == 2,
    );
}

const SAVE: &str = "In TextEdit, save the open document as report.txt in the same folder. \
                    If asked to replace a file, replace it";

fn saved(state: &Value) -> bool {
    state["title"] == "report.txt" && state["files"]["report.txt"] == "new content"
}

#[test]
fn live_save_as_a_new_name() {
    live_class("save_fresh", ["textedit", "new content"], SAVE, saved);
}

#[test]
fn live_save_as_over_a_file() {
    live_class(
        "save_replace",
        ["textedit-replace", "new content"],
        SAVE,
        saved,
    );
}
