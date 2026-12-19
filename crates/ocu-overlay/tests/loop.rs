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

use guard::agent::{self, Agent, Front, Planner, Reply, Request, Status};
use ocu_overlay::grammar::{compile, Compiled};
use ocu_overlay::model::{TurnEvent, Usage};
use ocu_overlay::policy::Policy;
use serde_json::{json, Value};

const CALC: &str = include_str!("fixtures/calc-tree.txt");

type Shared<T> = Arc<Mutex<T>>;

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
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            fake: Vec::new(),
            turns: Vec::new(),
            running: true,
            confirm_wait: Duration::from_secs(5),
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
            turns: vec![reply(
                "click e9\nclick e20\nclick e17\nclick e24\nexpect e4 = \"8\"\ndone \"8\"",
            )],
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
    assert!(turn.get("usage").is_some());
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
    assert_eq!(*rig.resets.lock().unwrap(), 2, "task start and the failure");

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
            turns: vec![reply("ask \"Which account?\""), reply("expect e4\ndone")],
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
