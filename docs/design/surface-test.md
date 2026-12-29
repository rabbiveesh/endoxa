# MCP tools or the `mem` command: the surface test

Does Claude use its memory more when endoxa is a set of MCP tools than when it is a command? Each Claude Code session
on a machine gets one or the other, and the event log says how often it went to memory.

## The arms

`[analytics] experiment = "surface"` puts each session in arm `cli` or `mcp`, by a hash of its id.

| | `cli` | `mcp` |
|---|---|---|
| Reaches endoxa through | `mem` in Bash | tools from `mem mcp`, a process on the same machine with no port |
| Instructions | at session and subagent start, naming commands | the same words, naming tools |
| Hook nudges, hints in results | name commands | name tools |

`mem mcp` runs the same `mem` for each call, in the session's current folder. Scoping, ranking, the prejudge, the
background worker and the text of the answer are therefore the same, and only the route differs. In the `cli` arm the
server still starts, but it offers no tools. `mem` keeps working in the `mcp` arm; using it is counted as taking the
other route. `mem plan` and `mem scope` have no tool, so both arms use the command for those.

The instructions come from the plugin (`route::instructions`), because CLAUDE.md can't differ by session. **Take the
memory section out of the global CLAUDE.md for the test**, or the `mcp` arm is told to use both.

A resumed session keeps its arm, and so does the one a `/clear` starts: Claude Code goes on with the same server, so the
hooks tie the new id to the old (`hooks::follow`). A fork is a new session with a new arm and an old history, so it isn't counted.

## Reading it

`mem stats --by arm` ends with the test. It counts new sessions that called a tool other than endoxa's own, and shows
the comparison once 110 are in. The rule was set beforehand (2026-12-29):

- **MCP wins** if its sessions recall at least 1.5 times as often, the 95% interval of that ratio is above 1, and hits
  rated used or relevant per session don't drop.
- Otherwise the CLI stays.

The ratio is of geometric means, so one very busy session can't decide it; a session without a recall counts as half a
recall. 110 sessions give about an 80% chance of seeing a true 1.5 times. "Did it recall at all" can't be the measure: in
the nine days before, all 47 new working sessions on the Mac did, because CLAUDE.md says never to skip it.

## Turning it on

1. Install `mem` and the plugin (0.3.0 or later).
2. `claude mcp add-json --scope user endoxa '{"type":"stdio","command":"mem","args":["mcp"],"alwaysLoad":true}'`.
   Without `alwaysLoad` the tools wait behind tool search, among every other server's. An app that doesn't have your
   shell's `PATH` needs the full path of `mem` as the command.
3. Take the memory section out of `~/.claude/CLAUDE.md`, and keep a copy.
4. Set `experiment = "surface"`. Only one experiment runs at a time, so this ends the hooks one. The nudges then speak in every session.

To end it: put the CLAUDE.md section back, clear `experiment`, and `claude mcp remove --scope user endoxa` unless MCP won.
Without an experiment, `mem mcp` offers its tools to every session and carries the instructions itself.

## What was checked

Claude Code 2.1.358 was run in both arms against a scripted stand-in for the model. The tools were loaded up front in
`mcp` and absent in `cli`; a subagent got its arm's instructions and tools; resuming, forking and `/clear` behaved as
above. Not checked: a real model's choices, the desktop app, and what auto mode makes of the tools.
