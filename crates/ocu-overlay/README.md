# ocu-guard

A policy-enforcing, logging MCP proxy for `opencomputeruse mcp`. The MCP client talks to ocu-guard over stdio, ocu-guard talks to the server, and every tool call is judged against an allowlist before the server sees it.

- A blocked call never reaches the server. The client gets a tool result with `isError: true` and the text `blocked by ocu-guard: <reason>`.
- `tools/list` shows only the tools the policy allows. A tool added by a later server version stays hidden and blocked until the policy names it.
- Every allowed and blocked call is written to a JSONL log, with screenshots stored as SHA-256 hashes.
- A log can be replayed against a fresh server under the same policy.

## Commands

```sh
ocu-guard mcp [--policy FILE] [--log FILE] [-- CMD ARGS...]
ocu-guard replay LOG [--policy FILE] [--log FILE] [-- CMD ARGS...]
ocu-guard --version
```

`CMD` is the server to run. It defaults to `opencomputeruse mcp`, found on `PATH` or beside the `ocu-guard` executable.

`mcp` proxies JSON-RPC between the client and the server and exits with the server's status.

`replay` starts a fresh server and re-sends the allowed calls of `LOG` in order, carrying new session ids into later calls. It prints one line per step, says whether each image hash matches the logged one, and exits 1 when a step that succeeded before now fails or the policy denies a step.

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
| `allow_tools` | Exact names of the tools that pass. | The session, input, screenshot, accessibility tree and device tools. Excludes `unlock_screen`, `run_recipe`, `extract`, `http_server`, `list_devices`, `generate_skill`, `regenerate_key` and `remove_device`. |
| `lanes` | Switches a family of tools by name prefix: `phone_`, `ios_simulator_`, `android_emulator_`; every other tool is `desktop`, including the tools that drive a session. | All on |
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

A blocked call is written at once with `"decision": "deny"`. An allowed call is written when the server answers, so the entry carries the result.

## Use it from an MCP client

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
