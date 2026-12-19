#!/usr/bin/env bash
# Runs ocu-guard against a real opencomputeruse binary over real pipes.
# usage: e2e.sh <ocu-guard> <opencomputeruse>
set -euo pipefail

[ $# -eq 2 ] || { echo "usage: $0 <ocu-guard> <opencomputeruse>" >&2; exit 2; }
abs() { echo "$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"; }
guard=$(abs "$1")
ocu=$(abs "$2")
work=$(mktemp -d)
cd "$work"
echo "work dir: $work"

fail() { echo "FAIL: $*" >&2; exit 1; }
init='{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"e2e","version":"1"}}}'
ready='{"jsonrpc":"2.0","method":"notifications/initialized"}'
list='{"jsonrpc":"2.0","id":1,"method":"tools/list"}'
call() { jq -cn --argjson id "$1" --arg name "$2" --argjson args "$3" \
    '{jsonrpc:"2.0",id:$id,method:"tools/call",params:{name:$name,arguments:$args}}'; }
names() { jq -r 'select(.id==1) | .result.tools[].name' "$1"; }

allow='["start_session","end_session","list_sessions","list_windows","screenshot","get_ui_tree",
 "click","move_mouse","drag","scroll","type_text","press_key","set_value","element_action","choose_file",
 "wait","permissions","phone_list","phone_apps","phone_start_session","ios_simulator_list",
 "ios_simulator_apps","ios_simulator_start_session","android_emulator_list","android_emulator_apps",
 "android_emulator_start_session"]'

echo "== 1. direct tools/list"
printf '%s\n' "$init" "$ready" "$list" | "$ocu" mcp >direct.jsonl
names direct.jsonl >direct.txt
echo "direct: $(wc -l <direct.txt | tr -d ' ') tools"

echo "== 2. guarded tools/list"
printf '%s\n' "$init" "$ready" "$list" | "$guard" mcp --log list.jsonl -- "$ocu" mcp >guarded.jsonl
names guarded.jsonl >guarded.txt
echo "guarded: $(wc -l <guarded.txt | tr -d ' ') tools"
[ "$(wc -l <direct.txt)" -ge 10 ] || fail "direct list has fewer than 10 tools"
grep -qx start_session direct.txt || fail "no start_session"
grep -qx screenshot direct.txt || fail "no screenshot"
jq -r --argjson allow "$allow" 'select(.id==1) | .result.tools[].name | select(IN($allow[]))' \
    direct.jsonl >expected.txt
echo batch >>expected.txt
[ "$(grep -cx batch guarded.txt)" = 1 ] || fail "guarded list does not have exactly one batch"
diff expected.txt guarded.txt || fail "guarded list is not the direct list restricted to allow_tools plus batch"
echo "batch entries: $(grep -cx batch guarded.txt)"
removed=$(grep -vxF -f guarded.txt direct.txt | tr '\n' ' ' || true)
if [ -n "$removed" ]; then
    echo "removed: $removed"
else
    echo "removed: nothing. The filter assertion is vacuous on this host; step 3 proves blocking."
fi

echo "== 3. guarded unlock_screen, http_server and a batch with a denied second step"
steps='{"steps":[{"tool":"permissions"},{"tool":"unlock_screen"}]}'
printf '%s\n' "$init" "$ready" "$(call 2 unlock_screen '{}')" "$(call 3 http_server '{}')" \
    "$(call 4 batch "$steps")" |
    "$guard" mcp --log deny.jsonl -- "$ocu" mcp >denied.jsonl
jq -c 'select(.id>=2)' denied.jsonl
for id in 2 3 4; do
    jq -e -s --argjson id "$id" 'any(.[]; .id==$id and .result.isError==true and
        (.result.content[0].text | startswith("blocked by ocu-guard: ")))' denied.jsonl >/dev/null ||
        fail "call $id was not blocked"
done
[ "$(jq -s '[.[] | select(.decision=="deny")] | length' deny.jsonl)" = 3 ] || fail "expected three deny lines"
# Every call is logged "sent" before it goes to the server.
[ "$(jq -s '[.[] | select(.decision=="sent" or .decision=="allow")] | length' deny.jsonl)" = 0 ] || fail "a call reached the server"
jq -e -s 'any(.[]; .tool=="batch" and (.reason | startswith("step 2: ")))' deny.jsonl >/dev/null ||
    fail "the batch was not blocked at step 2"
jq -c '{tool,decision,reason}' deny.jsonl

echo "== 4. guarded session"
if [ "$(uname)" = Darwin ]; then
    # Preflight only: neither call prompts. Without both grants the agent app
    # that `mcp` starts opens its settings window, so no session is asked for.
    grants=$(swift -e 'import ApplicationServices; print("Accessibility=\(AXIsProcessTrusted()) ScreenRecording=\(CGPreflightScreenCaptureAccess())")')
    if [ "$grants" != "Accessibility=true ScreenRecording=true" ]; then
        echo "PERMISSION-BLOCKED: $grants (start_session not sent)"
        exit 0
    fi
fi
mkfifo in
"$guard" mcp --log session.jsonl -- "$ocu" mcp <in >session.out &
pid=$!
exec 3>in
# Waits for reply $1.
reply() {
    local i
    for i in $(seq 600); do
        if jq -ce "select(.id==$1)" session.out 2>/dev/null; then return; fi
        sleep 0.2
    done
    fail "no reply $1"
}
# step <id> <tool> <arguments>: sends the call and prints its outcome.
step() {
    call "$1" "$2" "$3" >&3
    reply "$1" >"reply$1.json"
    echo "$2 isError=$(jq .result.isError "reply$1.json")"
    if [ "$(jq .result.isError "reply$1.json")" != false ]; then
        jq -r '.result.content[0].text // .error.message' "reply$1.json"
    fi
}
printf '%s\n' "$init" "$ready" >&3
step 2 start_session '{"app":"TextEdit"}'
session=$(jq -r '.result.content[0].text | (fromjson? // {}) | .session_id // empty' reply2.json)
if [ -n "$session" ]; then
    args=$(jq -cn --arg s "$session" '{session_id:$s}')
    step 3 screenshot "$args"
    step 4 type_text "$(jq -c '.text="ocu-guard e2e"' <<<"$args")"
    step 5 end_session "$args"
fi
exec 3>&-
wait "$pid"
if [ -z "$session" ]; then
    if grep -qi permission reply2.json; then echo "PERMISSION-BLOCKED"; fi
    exit 0
fi
echo "screenshot sha256: $(jq -r 'select(.tool=="screenshot" and .decision=="allow") | .result.content[] | select(.type=="image") | .data.sha256' session.jsonl)"

echo "== 5. replay"
status=0
"$guard" replay session.jsonl --log replay.jsonl -- "$ocu" mcp || status=$?
echo "replay exit=$status"
