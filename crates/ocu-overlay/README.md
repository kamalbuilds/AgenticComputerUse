# ocu-guard

The Tandem agent and a policy-enforcing, logging MCP proxy for `opencomputeruse mcp`. Every tool call, from a model, a person or another program, is judged against an allowlist before the server sees it.

- `ocu-guard do "task"` runs one task and prints a short receipt.

- A blocked call never reaches the server. The client gets a tool result with `isError: true` and the text `blocked by ocu-guard: <reason>`.
- `tools/list` shows only the tools the policy allows. A tool added by a later server version stays hidden and blocked until the policy names it.
- Every call is written to a JSONL log before the server gets it, and again with its result. Screenshots are stored as SHA-256 hashes.
- A log can be replayed against a fresh server under the same policy.

## Commands

```sh
ocu-guard mcp [--policy FILE] [--log FILE] [-- CMD ARGS...]
ocu-guard replay LOG [--policy FILE] [--log FILE] [-- CMD ARGS...]
ocu-guard run STEPS [--policy FILE] [--log FILE] [-- CMD ARGS...]
ocu-guard do TASK [--app APP] [--id ID] [--resume TOKEN] [--answer TEXT]
                  [--policy FILE] [--log FILE] [-- CMD ARGS...]
ocu-guard agent [--headless] [--policy FILE] [--log FILE] [-- CMD ARGS...]
ocu-guard --version
```

`CMD` is the server to run. It defaults to `opencomputeruse mcp`, found on `PATH` or beside the `ocu-guard` executable.

`mcp` proxies JSON-RPC between the client and the server and exits with the server's status.

`replay` starts a fresh server and re-sends the allowed calls of `LOG` in order, carrying new session ids into later calls. It prints one line per step, says whether each image hash matches the logged one, and exits 1 when a step that succeeded before now fails or the policy denies a step. A step that a batch picked with `find` is picked again from a fresh accessibility tree, so it lands on the right element after ids change.

`run` executes one batch from the shell.

## Agent and do

`ocu-guard do` sends a task to the agent over `control.sock` and prints the receipt. It starts a headless agent when none is listening. The agent holds the engine, keeps its sessions between tasks, and runs one task at a time.

```sh
ocu-guard do 'open "Calculator"
click "7"
click "Add"
click "1"
click "Equals"
expect text "8"'
```

A goal made of command lines runs with no model. A goal in plain words goes to the planner model, which gets a compact digest of the app's window and answers in the same command lines. The app is the one the task names among the installed apps, or `--app`. A running app is read before the first turn. An app that has to launch is opened in the background while the model writes, and stays open afterwards.

| Command | What it does |
|---|---|
| `open "App"` | Starts or joins an installed app. Command names and paths are refused. |
| `click`, `double`, `right` | Presses a target. |
| `set TARGET "value"`, `select "option" in TARGET` | Writes a value. |
| `type "text" [into TARGET]`, `press CHORD` | Sends keystrokes. A chord alone on a line, such as `cmd+down`, is pressed; `press` with a target clicks it. |
| `scroll up\|down\|left\|right [N] [in TARGET]` | Scrolls. |
| `wait TARGET [gone] [N ms]`, `read TARGET` | Waits for or reads an element. |
| `expect TARGET [= "value" or ~ "part"]` | Checks the result. A passed check is what makes a receipt `ok`. |
| `note`, `say`, `ask`, `done` | Keeps a fact, tells the user, asks the caller, ends. |

A target is an id from the digest (`e9`), a name in quotes, or a role and a name (`button "7"`). A `?` before a line skips it when the target is absent. When several elements share a name, an action takes the one that can be pressed and a read takes the other.

### When a task ends

A task ends on `done`. The model gets one more turn first when:

- its reply checked or read something and left out `done`, so a value it read can steer the next step;
- it wrote `done` right after reading something its own reply had changed;
- it wrote a bare `done` after only looking;
- a sheet or alert opened that was not on the screen it was given.

Input aimed behind a sheet the model has not seen is refused, so it never lands in the document underneath. A new line typed into a text area that has text, before any key of the task's own has moved the cursor, goes to the end of the text.

### The planner model

The agent keeps warm `claude` processes (Haiku, no tools, no settings, no project context) that write the command lines. Each task starts on a process with no earlier transcript, and a long task moves to a clean one with a fresh brief. `claude` is found on `PATH` and uses its own sign-in.

| `OCU_PLANNER_FORMAT` | The model writes | Steps run |
|---|---|---|
| `lines` (default) | Command lines | Each as soon as it is written |
| `batch-json` | One `{"steps":[...]}` object of batch steps | Once the object is complete |

Both formats go through the same target check, policy, confirm and log, and give the same receipts. The agent reads the variable when it starts.

The log gets one `turn` entry per model turn, with the model's text in `reply` (up to 2,000 characters; verbs and ids only when the window held a secure field), the stage times in `stages_ns` and the tokens in `usage` (`input`, `cache_read`, `cache_creation`, `output`). `usage_partial` marks a reply that was stopped early, whose count covers its start.

The live tests run against the real model with a stand-in engine. One runs `ocu-guard do "7 plus 1 in Calculator"` ten times. The others give it a window that reacts to input (a text document, a web page, a PDF) and judge what the window holds after ten tasks each: appending text, branching on a value, paging through a document and saving under a new name.

```sh
TANDEM_LIVE_MODEL=1 cargo test -p ocu-overlay --test loop live_ -- --nocapture
```

Each line runs as soon as it is complete. Its target is found again in a fresh tree first: an element that is missing, ambiguous, renamed or of another role is refused and gets no input. The first line that fails ends that reply, and the model gets the failure with what changed. A task ends as stuck after 6 turns or 120 s.

### Receipts

```
ok  7 plus 1 in Calculator  1 turn  5 steps  1.62 s
read e4 "8"   expect passed
```

| Receipt | Meaning | Exit |
|---|---|---|
| `ok` | The last check passed, or the task only read. | 0 |
| `ran` | Every step posted, and the program ended on a step rather than an `expect` or `read` line. | 1 |
| `fail step 4/6 ...` | Names the step that stopped the task, gives every step's state, and carries a `resume=` token that picks the task up from there. | 1 |
| `busy` | Another task is running. Nothing is queued. | 3 |
| `ask "..."` | The planner needs an answer: send `--resume TOKEN --answer TEXT`. | 4 |

`--resume` continues from the first step that did not post. A step that may have posted is never sent again. A call with an `--id` seen in the last 10 minutes returns the stored receipt and runs nothing.

### Confirms, pause and kill

A step the risk judge marks, such as pressing Send or Delete, or return in a mail or chat app, waits for the owner on the Tandem pill. No answer in 20 s declines it, and without the app it is declined at once. Policy refusals and declined confirms end the task. No session may drive Tandem itself.

Typed or spoken input from the owner is never refused: an outside task stops at the next step as `paused by owner`, and the owner's own task takes the words as a correction. A kill stops the engine child, so no further input can post, and marks the step in flight as `may have posted`. A caller that disconnects kills its own task.

### With Tandem.app

`ocu-guard agent` speaks JSON Lines on stdin and stdout, one object per line tagged by `t`. It reads `text`, `final`, `ptt_down`, `pause`, `resume`, `kill` and `confirm`, and writes `stage`, `step`, `session`, `confirm`, `say` and `done`. It takes over from a headless agent that is already running, and exits when its input closes.

`control.sock` and the agent's lock are in `~/Library/Application Support/Tandem` (mode 0700, socket 0600). `TANDEM_SUPPORT_DIR` moves them. The agent log also gets one `turn` line per model turn, with token usage and stage times in nanoseconds of `CLOCK_UPTIME_RAW`.

`scripts/ocu "task"` is `ocu-guard do` from `dist/`.

## Batch and run

`batch` is a tool ocu-guard adds to `tools/list`. One call runs up to 50 desktop steps in order and returns one line per step with its milliseconds, so a task costs one model turn instead of one per action. The `initialize` instructions tell the model how to use it.

A step is a tool's own arguments plus `tool`, given as `click` or with the prefix an MCP client shows, `mcp__<server>__click`; the policy judges the bare name. `session_id` comes from the batch or from an earlier `start_session` step, and action steps default to `screenshot: false`.

| Step form | What it does |
|---|---|
| `{"tool": "press_key", "keys": "cmd+a"}` | Calls the tool. |
| `{"tool": "click", "find": "Equals"}` | Picks the element from a fresh accessibility tree and clicks it. `find` also works with `set_value` and `element_action`. |
| `{"find": "StaticText \"8\""}` | Waits until a line matches and returns the matching lines. |
| `{"find": "Saving", "gone": true}` | Waits until nothing matches. |
| `{"tool": "click", "find": "Not now", "optional": true}` | Skips the step when nothing matches. |
| `{"tool": "start_session", "app": "TextEdit", "keep_open": true}` | Starts a session that leaves the app open when it ends (macOS). |

`find` is an element's exact name, `desc` or value, or else any text from one tree line, ignoring case. When more than one line matches, an action keeps the ones that can be pressed and a wait step keeps the others. An element's frame counts only when `find` spells it out, as in `"Clear" @(64,133`, which tells two equal buttons apart. When several elements match, the step stops with their lines instead of picking one. `timeout_ms` on a step sets how long `find` keeps reading the tree.

The policy judges every step before the first one runs, so a batch with one blocked step does nothing at all. Each call the batch then makes, tree reads included, is judged again on its final arguments and logged with the batch id and step number. The text given to `find` stays in ocu-guard: the server receives an element id. A batch stops at its first failed step. It also stops, without acting again, when the client cancels it or the client's process ends, even in the middle of a wait.

A session quits the app it launched. With `keep_open`, ocu-guard first opens the app in the background, so the session joins a running app and the app stays open after `end_session`, after the runner exits and after the client disconnects. The step takes an app name or bundle id, under the same app rules, and fails if the session did not join that app.

```sh
ocu-guard run '[{"tool":"start_session","app":"TextEdit","keep_open":true}]'
```

Worked example, `7 + 1` in Calculator from the shell:

```sh
ocu-guard run '[{"tool":"start_session","app":"Calculator"},
  {"tool":"click","find":"All Clear","optional":true,"timeout_ms":0},
  {"tool":"click","find":"7"},{"tool":"click","find":"Add"},
  {"tool":"click","find":"1"},{"tool":"click","find":"Equals"},
  {"find":"StaticText"},{"tool":"end_session"}]'
```

Output of a run on an Apple silicon MacBook (macOS 26.4), with the session details of step 1 shortened:

```
1 start_session ok 888ms
{ "session_id": "s2-ac648592649c2a25810ab5b31", ... }
2 click ok 122ms [e6] Button desc="All Clear" @(64,133 48x48) actions=press
3 click ok 53ms [e7] Button desc="7" @(10,187 48x48) actions=press
4 click ok 58ms [e18] Button desc="Add" @(172,295 48x48) actions=press
5 click ok 33ms [e15] Button desc="1" @(10,295 48x48) actions=press
6 click ok 48ms [e22] Button desc="Equals" @(172,349 48x48) actions=press
7 find ok 22ms
[e2] StaticText "7+1" @(186,59 34x26)
[e4] StaticText "8" @(201,89 19x36)
8 end_session ok 55ms
Session ended.
total 1281ms
```

The five clicks and the read take 336 ms together. The same clicks with a screenshot after each one, the server's default for single calls, take 2889 ms.

`ocu-guard run` takes the same steps as a file, as `-` for stdin, or as inline JSON; a bare array is the list of steps. It starts the server, runs the batch, ends any session the batch left open, and exits 0 when every step succeeds, 1 on a blocked or failed step, and 2 on a usage, parse, start or log error.

```sh
ocu-guard run '[{"tool":"start_session","app":"Calculator"},{"tool":"click","find":"7"}]'
```

| Limit | Value |
|---|---|
| Steps in a batch | 50 |
| Time for one batch (`timeout_ms`) | 100 to 120000 ms, default 120000 |
| Time for one `find` (step `timeout_ms`) | up to 30000 ms, default 2000 |
| Time between tree reads | 50 ms |
| Time for one server call | 300 s, then the server is stopped |
| Lines a waiting step returns | 20 |
| Text of one step | 20000 characters, errors 500 |

## Policy

A JSON object. A field that is left out takes its default. A file that is missing, does not parse, or has an unknown field stops ocu-guard before the server starts.

```json
{
  "allow_tools": ["start_session", "screenshot", "click", "end_session"],
  "lanes": { "desktop": true, "phone": false, "ios_simulator": false, "android_emulator": false },
  "deny_apps": ["Keychain Access", "Terminal"],
  "allow_apps": ["TextEdit"],
  "allow_active_window": false,
  "allow_launch_args": false,
  "max_type_text": 4000
}
```

| Field | Meaning | Default |
|---|---|---|
| `allow_tools` | Exact names of the tools that pass. Leaving out `batch` turns it off. | The batch, session, input, screenshot, accessibility tree and device tools. Excludes `unlock_screen`, `run_recipe`, `extract`, `http_server`, `list_devices`, `generate_skill`, `regenerate_key` and `remove_device`. |
| `lanes` | Switches a family of tools by name prefix: `phone_`, `ios_simulator_`, `android_emulator_`; every other tool is `desktop`, including the tools that drive a session. `batch` is in no lane: each step is judged by its own. | All on |
| `deny_apps` | Apps no session may start. Matched against the name, path or bundle id, ignoring case and punctuation. | Password managers, system settings, terminals, Script Editor, Automator, Shortcuts |
| `allow_apps` | When not empty, the only apps a session may start: names and bundle ids match ignoring case and punctuation, and a desktop path passes only when it is listed character for character. `deny_apps` still wins. | Empty |
| `allow_active_window` | Lets `start_session` attach to the window in front. | `false` |
| `allow_launch_args` | Lets a desktop `start_session` carry `args`, `env` and `cwd` for the process it starts. | `false` |
| `max_type_text` | Most characters one `type_text` or `set_value` call may send. | `4000` |

A desktop `start_session` names its app by name or bundle id. Paths, launch arguments and options ocu-guard has not seen before are blocked, so a session starts an app, never a command line. The server runs from the filesystem root, where a bare app name cannot pick up a file from the client's working directory.

To pin agents to a fixed set of apps, list them:

```json
{ "allow_apps": ["TextEdit", "Safari", "com.apple.Notes"] }
```

## Log

`--log FILE` sets the file. The default is `~/.local/state/ocu-guard/<unix-seconds>-<pid>.jsonl`. It is readable by its owner only, and holds call arguments, typed text included.

One JSON object per line:

```json
{"ts": 1766140000000, "id": 3, "tool": "screenshot", "arguments": {"session_id": "s1"},
 "decision": "allow", "reason": "allowed by policy", "is_error": false,
 "result": {"content": [{"type": "image", "data": {"sha256": "…", "bytes": 81234}, "mimeType": "image/png"}], "isError": false}}
```

A call a batch made also has `"batch": {"id": 7, "step": 2, "find": "Equals"}`, and a waiting step is logged as the tool `find`.

| `decision` | Written |
|---|---|
| `sent` | Before an allowed call goes to the server. A call whose `sent` entry cannot be written is not made. |
| `allow` | When the server answers, with the result. |
| `deny` | When the policy blocks a call or a batch. |
| `stopped` | When a step ends before its call, such as a `find` with no single match or a skipped `optional` step, and when a batch is cancelled, loses its client or server, or reaches its time limit. |

`replay` re-sends the `allow` entries.

## Use it from an MCP client

With `OCU_BUNDLE=1`, as in Tandem.app, `ocu-guard mcp` serves one tool, `tandem_do`, with `goal`, `app`, `id`, `resume` and `answer`, and answers with the receipt. Every other tool name is unknown. Confirms still go to the owner's pill.

```json
{
  "mcpServers": {
    "tandem": {
      "command": "/path/to/ocu-guard",
      "args": ["mcp"],
      "env": { "OCU_BUNDLE": "1" }
    }
  }
}
```

Without it, or with `--dev`, `mcp` proxies the server's tools and `batch` for engine work:

```json
{
  "mcpServers": {
    "opencomputeruse": {
      "command": "/path/to/ocu-guard",
      "args": ["mcp", "--policy", "/path/to/policy.json", "--", "/path/to/opencomputeruse", "mcp"]
    }
  }
}
```

With Claude Code:

```sh
claude mcp add opencomputeruse -- /path/to/ocu-guard mcp
```

## Test

```sh
cargo test -p ocu-overlay
crates/ocu-overlay/scripts/e2e.sh <ocu-guard> <opencomputeruse>
```
