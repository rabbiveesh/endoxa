# Settling: the reader who finds a memory wrong puts it right

2026-12-29. Built, not yet measured.

**Why.** Across the live stores, conflicts were noted and then left: 28 of 32 on the hosted store were still open, and
6 of 8 on the XPS, those at a median age of four months. Agents hid 79 memories on purpose, only 7 of them over a day
old. Of 29 hosted memories that readers rated stale, 16 were never hidden: a rating reached `mem stats` and nothing
else. And the local instructions said "Don't look up or update old memories".

**What happens now.** The agent that just checked a memory is the one that knows, so it is asked there and then.

- `rate` hands back each memory called `stale` or `wrong` that still stands, with how to save what is true now.
- A recall that shows contested memories says how to settle them: `supersedes` for the wrong one, or `both_hold` (`--both-hold`)
  with both when they don't really clash. About half of the 32 hosted conflicts read that way.
- `both_hold` takes back the `attacks` edge in the name of the new memory, which says how both hold. If that memory is
  later forgotten the conflict shows again: `defeated()` no longer lets a verdict outlive a verdict on the belief that gave it.
- The instructions, hosted and local, say to replace a memory found untrue at once. The local ones are the same in both arms of the
  surface test, so installing this in the middle of it changes both alike.

**What it must not become:** an easier way to hide a true memory (the poison test; who may overturn what is still
undecided).

- A rating hides nothing. Replacing is the same save as before, with its writer on record.
- Over the hosted `/mcp`, a save that replaces something is refused without `evidence` or `refs`. The evidence isn't checked: this puts
  a reason on record, it doesn't prove one. The command and `mem mcp` ask for it and don't insist.
- The wording sends decisions, rules and preferences to the user, and says not to go by which is newer or sounds surer.
- `both_hold` can hide nothing, but a misled agent can use it to take the mark off a true conflict. That is on record and undone by forgetting its memory.

**How we'll know.** `mem stats` has a `settling` line, and `scripts/belief-shape.py` gives the before and after: conflicts
settled at all (4 of 32), agents replacing memories over a day old (7 of 79), and stale-rated memories since
hidden (13 of 29). If those haven't moved after a month of normal use, the framing isn't earning its keep.
