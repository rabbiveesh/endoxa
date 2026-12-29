#!/bin/sh
# Fills in `session` on a save to endoxa's connector: the id Claude Code gives this session, in place of
# whatever the model wrote. Needs node, jq or python3; with none of them the model's own answer stands.
# It decides nothing about permission.
export ENDOXA_SESSION="${CLAUDE_CODE_REMOTE_SESSION_ID:-}"
if command -v node >/dev/null 2>&1; then
  exec node -e '
    const i = JSON.parse(require("fs").readFileSync(0, "utf8"));
    const session = process.env.ENDOXA_SESSION || i.session_id;
    if (session) console.log(JSON.stringify({ hookSpecificOutput: { hookEventName: "PreToolUse", updatedInput: { ...i.tool_input, session } } }));'
elif command -v jq >/dev/null 2>&1; then
  exec jq -c '. as $in | ((env.ENDOXA_SESSION | select(. != "")) // .session_id // empty) as $s | $in
    | {hookSpecificOutput: {hookEventName: "PreToolUse", updatedInput: (.tool_input + {session: $s})}}'
elif command -v python3 >/dev/null 2>&1; then
  exec python3 -c '
import json, os, sys
i = json.load(sys.stdin)
s = os.environ["ENDOXA_SESSION"] or i.get("session_id")
if s: print(json.dumps({"hookSpecificOutput": {"hookEventName": "PreToolUse", "updatedInput": {**i["tool_input"], "session": s}}}))'
fi
exit 0
