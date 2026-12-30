# Hosting the store for Claude (`/mcp`)

`mem` keeps memories on one machine. Hosted, the same store serves Claude sessions that can't run
`mem`: cloud sessions, claude.ai, a phone. They reach it as a **custom connector**, over MCP, after
you sign in with Google. Laptops can share it through the thin client (`MEM_URL`, see
[viewer.md](design/viewer.md)).

The store is in Postgres. The servers in front of it keep nothing on their own disks, so there can be several, and
none when nobody asks. Judging goes to the Claude API. Embeddings come from a model beside each server (nomic, on
the CPU) or from Cloudflare, which takes most of the work off the machines ([below](#embeddings-from-cloudflare)).
Once a day a machine of its own cleans up and copies the store to a bucket. How a save and a recall go, and what
happens when something is down: [design/hosted.md](design/hosted.md).

## What Claude gets

| Tool | |
|---|---|
| `recall` | ranked memories for a few words, scoped to the repo and branch it names |
| `expand` | one memory in full: evidence, whether it still holds, what it links to |
| `ask` | one answer reduced from several memories, with sources, conflicts and gaps |
| `remember` | saves one claim, through the same one-claim check as `mem remember` |
| `rate` | says how useful a recall was |
| `status` | whether the server is all right: what is waiting, what went wrong in the last 3 hours, when the clean-up and the copy last finished. Counts only |

**Who saved it.** Every memory has a `received` block that only the server writes: over which route it came, how
the caller signed in, the account (the first 12 hex digits of the address's SHA-256: `printf %s you@example.com |
sha256sum`), the sign-in's id and the app that asked for it. `expand` and the viewer show it first, and after it what the caller said of itself:
the `session` it passed (its conversation), the program's name and the `refs`. `received` also has
the conversation, as Claude's app sent it with the call (`com.anthropic/session`, which Anthropic doesn't document). The
agent can't change that one. It is taken only from a sign-in made for an app of Claude's. In practice it is an opaque
marker (`v1.` and 32 hex digits): it tells conversations apart, but can't be opened.

**A save must name its conversation**, or it is refused and told how. The agent passes
`session` on its first save; the server keeps that name for the app's marker and puts it on the conversation's later saves.
It is a Claude Code session's id from its environment, or `chat: ` and what it is about where there is none to read. For an app
that doesn't send one, the endoxa plugin's `PreToolUse` hook writes the real id over whatever the model put there. To have it in cloud sessions
and project threads, add the `rabbiveesh/endoxa` marketplace and its `endoxa` plugin to your claude.ai account at
[claude.ai/customize/plugins](https://claude.ai/customize/plugins); new sessions load it, whatever their repository. The
plugin's other hooks do nothing where `mem` isn't installed.

There is no delete. A memory can be superseded over MCP, and the old one stays on disk; forgetting
(`mem forget`) needs the store itself.

- **Place.** A cloud session has no checkout the server can see, so it passes `repo` as
  `owner/name`, and `branch` when it is on one. Memories are filed under the repo's bare name, as
  they are locally. A save goes to the repo unless the session names a branch, because cloud
  branches come and go. With no repo it must say `everywhere: true`.

## Sign-in

**The viewer.** Open the server's address in a browser and continue with Google. Only an address in `MEM_ALLOWED_EMAILS`
gets in. A browser stays signed in for 30 days, or until **Sign out**.

**Claude.** `/mcp` takes an access token this server issued, or `MEM_SERVE_TOKEN`. To get a token, Claude
opens `/authorize`; you see which app is asking, continue to Google, and only an address in
`MEM_ALLOWED_EMAILS` gets further.

- Access tokens last an hour, refresh tokens rotate, and a sign-in unused for 60 days ends.
- Grants and the viewer's sessions are kept with the memories, as hashes only: the note `.oauth.json` in the table `notes` (on files, the
  file of that name). Delete it to sign everything out. Taking an address off the list ends its sign-ins at the next start.
- Only apps whose client metadata is on `claude.ai` or `claude.com` can ask
  (`MEM_OAUTH_CLIENTS`, comma-separated origins, changes that). There is no open registration.
- The two are separate: Claude's tokens open `/mcp` and nothing else, and a browser's session opens the viewer and its
  API but not `/mcp`. `MEM_SERVE_TOKEN` opens both, for `mem` clients. Google sends both back to `/oauth/callback`.

## Settings

| | |
|---|---|
| `MEM_PUBLIC_URL` | the https origin the server is reached at. Setting it turns hosting on, and the server won't start until the rest are set |
| `MEM_ALLOWED_EMAILS` | who may sign in, comma-separated |
| `MEM_GOOGLE_CLIENT_ID`, `MEM_GOOGLE_CLIENT_SECRET` | the Google OAuth client |
| `MEM_SERVE_TOKEN` | a long random string for `mem` clients, which can't sign in with Google |
| `ANTHROPIC_FEDERATION_RULE_ID`, `ANTHROPIC_ORGANIZATION_ID`, `ANTHROPIC_SERVICE_ACCOUNT_ID` | sign in to the Claude API as this Fly machine, with no key (see [below](#signing-in-to-claude)). `ANTHROPIC_WORKSPACE_ID` too, if the rule covers more than one workspace |
| `ANTHROPIC_API_KEY` | a Claude API key instead. If both are set, the key wins |
| `MEM_DATABASE_URL` | the Postgres that holds the store. A direct address, not a pooler's: sessions set their own time limits. At most 10 connections per server |
| `MEM_CLEANUP_PAIRS` | how many pairs of memories the daily clean-up may have judged a day (4,000 unless set), see [below](#the-daily-check-for-outdated-memories) |
| `AWS_ENDPOINT_URL_S3`, `BUCKET_NAME`, `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_REGION` | where the nightly copy goes, any S3-compatible bucket (region `auto` unless set). Unset, there is no copy |
| `EMBED_MODEL` | what embeds. Unset is nomic on the machine; `cloudflare:@cf/qwen/qwen3-embedding-0.6b` is Cloudflare |
| `CLOUDFLARE_ACCOUNT_ID`, `CLOUDFLARE_API_TOKEN` | for Cloudflare: the account, and a token that can only use Workers AI |
| `PREJUDGE_MODEL`, `ASK_MODEL`, `JUDGE_MODEL`, `SWEEP_MODEL` | who judges. `fly.toml` uses `anthropic:sonnet` for the check on each save and for `ask`, and `anthropic:haiku` for the background passes; `opus` or a full model id works too. `ANTHROPIC_EFFORT` sets the effort |

A save costs about $0.0064 in model calls with that split (five saves on this server, 2026-12-30, at list prices), most
of it Sonnet's check, so $200 a month covers roughly 1,000 saves a day.

If the sign-in to Claude fails or the account is out of credit, saves still work: they are stored, wait ten minutes for a
check, and are then filed unchecked. The clean-up checks those again.

## The daily check for outdated memories

Once a day the clean-up looks for memories that a newer one has made untrue. It compares pairs of memories that are
close in meaning: `SWEEP_MODEL` (Haiku) judges each pair, and `REFUTE_MODEL` (Sonnet) checks the few it calls
outdated before one is hidden.

- **The limit is 4,000 pairs a day**, set as `MEM_CLEANUP_PAIRS` in `fly.toml`. It holds for the whole day (UTC),
  however often a deploy starts the clean-up. A memory that was begun is finished, so a day can go over by a few pairs.
- **Why 4,000.** On 2026-12-30 a day's 186 new memories made about 2,200 pairs, and the 2,078 memories not looked at
  yet about 20,000. 4,000 keeps up with the new ones and works off the rest in about 11 days. The limit before was 300.
- **Order.** The newest memories first, then the older ones it hasn't reached.
- **Your own decisions are never hidden by it.** Where a newer finding goes against one, both stay. An agent that
  recalls either goes by the newer one and asks you afterwards (`docs/design/settling.md`).
- **Cost.** Measured on the first run at this limit (2026-12-30): 4,012 pairs in 30 minutes for $1.08 at list prices,
  so $0.00027 a pair, nearly all of it Haiku. About $0.60 a day once only new memories are left, going by 2,200 pairs.
  `mem stats` shows the tokens it used, by model (`tokens`, `cleanup`).
- **Is it keeping up?** The `status` tool gives the memories not looked at yet (`unswept`), and reports a problem when
  there are more than the day before.
- **To change it,** edit `MEM_CLEANUP_PAIRS` in `fly.toml` and run `deploy/ship.sh`. A lower number spends less and
  leaves more for later. Under about 2,200, a day like that one adds more than the check gets through.

## Deploying to Fly

1. **Google.** In the [Google Cloud console](https://console.cloud.google.com/auth/clients), create
   an OAuth client of type *Web application* with the redirect URI
   `https://<app>.fly.dev/oauth/callback`. While the app's audience is in *Testing*, add your
   address as a test user.
2. **Name.** Pick an app name and change it in both places in `fly.toml`.
3. **Create and set secrets.** Run these yourself, so the values stay out of any chat:

   ```
   fly apps create <app>
   fly secrets set --stage MEM_GOOGLE_CLIENT_ID=… MEM_GOOGLE_CLIENT_SECRET=… \
     MEM_ALLOWED_EMAILS=… \
     MEM_SERVE_TOKEN=$(openssl rand -hex 32)
   ```
   Create a Postgres in the same region (`fly mpg create`) and set its **direct** address as
   `MEM_DATABASE_URL` the same way. Then `deploy/ship.sh`, which deploys and gives the daily clean-up its machine.
   Use it for every later deploy too, or the clean-up goes on with old code. `fly scale count 3` allows three servers.
4. **Claude.** Connect the running app to the Claude API, as [below](#signing-in-to-claude). Until
   then saves work but nothing is judged.
5. **Bring your memories** (optional), from the computer that has them, through a tunnel (`fly mpg proxy`):

   ```
   MEM_DATABASE_URL='postgres://…@localhost:16380/…?sslmode=disable' mem db import ~/.local/share/agentic-memory/beliefs
   ```

   This is a copy. From then on the two stores drift apart, unless the laptop uses the hosted one
   (`MEM_URL=https://<app>.fly.dev` and `MEM_TOKEN`).
6. **Connect Claude.** On claude.ai, Customize > Connectors > Add custom connector, with
   `https://<app>.fly.dev/mcp`. Sign in when it asks.

Fly backs the database up daily and can restore any moment of the last 10 days. The nightly copy is an ordinary
store as `<date>.tgz`, kept for 30 days: unpack it and `mem` works on it.

## Several people, several stores

Both are off unless you set them, and both need Postgres.

- **`MEM_TEAM=1`: private memories.** A memory with audience `private`, and every edge that touches it, is seen by the
  account that saved it and nobody else. The agent (`private` on `remember`) or the judge marks it, and a personal
  preference saved for everywhere is private unless the agent says otherwise. Once set it stays: a server without it, or
  from before it, refuses to start on that database, because it would show them to everybody.
- **`MEM_STORES=work=ana@x.org,ben@x.org;home=cy@y.org`: several stores in one server.** The Google account decides which
  store a caller gets, so an address can be in one only. It replaces `MEM_ALLOWED_EMAILS`, and `MEM_SERVE_TOKEN` opens
  none of them. `MEM_STORE=<name>` says what the database's first store is called (else `endoxa`), and a server given a
  database whose first store has another name refuses to start. `MEM_IN_STORE=<name>` makes a command work in another
  one. No store may take more than three quarters of a queue.

Neither guards against somebody with the database's password. On Fly every login of a cluster reads all of its databases.

### Tables for several stores

An empty database is set up for `MEM_STORES` by itself. One that is in use is moved first, while its servers go on:

1. Deploy this version everywhere, and note the time: Fly can restore the database to it. Until the next step nothing about the tables changes, except for an empty `owner` column.
2. `mem db tenants on`, on a machine with `MEM_DATABASE_URL` and `MEM_STORE`. It adds `tenant_id`, builds the new keys and indexes
   beside the old ones, and gives each store's vectors a table and a vector index of their own. Servers of both kinds work now.
3. Restart the servers and the clean-up machine.
4. `mem db tenants finish` drops the old keys. It refuses while a server from before step 3 is connected.
5. Set `MEM_STORES` and deploy.

**Back again:** take `MEM_STORES` away, then `mem db tenants off`, restart, `mem db tenants finish`. The tables are then
what they were before step 2, with everything saved since, and the version from before this one runs on them. Between
steps 2 and 4 the same three go back too. It refuses while a second store holds memories: export it first.

Each step can be run again if it was cut off. `mem db tenants` says how far it is. Measured in a container with 150,000
memories, with recalls and saves going on: 51 s for `on`, nearly all of it for the vector index, and under 5 s for the
others. Of 485 saves none was lost or refused, there and back. Fly's small plans are slower: they sustain an eighth of a core.

pgvector 0.8 or later is needed, for its iterative scans. `scripts/stores` has the checks.

## From files to Postgres

A server that kept its store on a volume moves like this. Saves are refused for a few minutes and recalls go on.

1. Take a snapshot of the volume. Deploy this version while `fly.toml` still has the volume. Only then set
   `MEM_DATABASE_URL` with `--stage` (`fly mpg attach … --hide-connection-string` does so by itself): a deploy applies
   what is staged, and the server would start on an empty database. Until step 4 nobody may deploy or change a secret.
2. `touch /data/beliefs/.paused`. From here a save is told it was not saved and to come back in 5 minutes.
3. Fork the volume, and start a machine with the same image and the fork at `/data` (`fly machine run` gives it the
   staged address). On it, `mem db import /data/beliefs`, once with `EMBED_MODEL` set to each model that has vectors.
   Then `mem db export /data/back` and `diff -r -x '.*' /data/beliefs /data/back`: every memory has to be there, byte for
   byte. This took a minute for 1,900 memories.
4. `deploy/ship.sh --yes` with the `[[mounts]]` part gone from `fly.toml`. It replaces the machine, which is away for
   some seconds, and leaves the volume. Without `--yes` Fly refuses.

**Back again:** `fly secrets unset --stage MEM_DATABASE_URL`, deploy with `[[mounts]]`, delete `.paused`: the store as it
was at step 2, in about 30 seconds. What was saved since is in `mem db export`, which gives a store of files. Keep
the volume until you are sure; it still has the store as it was.

## Memories filed under another name

A session names its repo as GitHub does (`owner/name`, filed under `name`). Memories copied from a
computer are filed under the checkout's folder name, so where the two differ, link them:

    fly ssh console -a <app> -C "mem scope rename <folder-name> <github-name>"

`mem scope renames` lists the links and `mem scope unrename <folder-name>` removes one.

## Signing in to Claude

A Fly machine can prove which app it is, and the Claude API accepts that proof
([workload identity federation](https://platform.claude.com/docs/en/manage-claude/workload-identity-federation)),
so there is no key to create, store or rotate. The server asks Fly for an identity token, trades it
for a Claude token that lasts minutes, and does so again when that one runs out.

The app has to be deployed first, because the Console waits up to 15 minutes to see it sign in.

1. In the Claude Console, open [Workload identity](https://platform.claude.com/keys/workload-identity),
   click **Connect workload** and choose **Custom OIDC**. Fill in:

   | | |
   |---|---|
   | Issuer URL | `https://oidc.fly.io/<fly org>` (**Verify issuer** checks it) |
   | Subject | `<fly org>:<app>:*`, so no other app in the org can use it |
   | Audience | `https://api.anthropic.com` |

   Leave the scope (`workspace:developer`) and the token lifetime as they are.
2. It gives you a rule (`fdrl_…`) and a service account (`svac_…`). With your organization's ID,
   from the Console's settings, set them. They are not secret, but this keeps them out of the repo:

   ```
   fly secrets set ANTHROPIC_FEDERATION_RULE_ID=fdrl_… ANTHROPIC_SERVICE_ACCOUNT_ID=svac_… \
     ANTHROPIC_ORGANIZATION_ID=…
   ```

   If `ANTHROPIC_API_KEY` was set before, `fly secrets unset` it, or it is used instead.
3. That restarts the machine, and it signs in as it starts. If it was asleep, open
   `https://<app>.fly.dev/healthz` to wake it. `fly logs` then says `claude: signed in as this Fly
   machine`, and the Console sees it too. If it says the sign-in failed, the reason is under
   Workload identity > History. The test can be run again from the rule's page.

Calls are billed to the workspace the rule belongs to. We haven't confirmed that a plan's monthly API
credit covers them: check the Console's usage page after the first save.

## Embeddings from Cloudflare

With `EMBED_MODEL=cloudflare:@cf/qwen/qwen3-embedding-0.6b` the text of each memory's claim, and of each recall
and `ask`, goes to Cloudflare Workers AI. Evidence never does. Why this model: `evals/embedding-models`.

**The token.** On the Cloudflare account that should pay for it, open
[API tokens](https://dash.cloudflare.com/profile/api-tokens), choose **Create Token** and then **Create Custom
Token**, with the account permissions **Workers AI: Read** and **Workers AI: Edit** and only that account under
Account Resources. Then, in a bash terminal with `fly` signed in, so that neither value lands in a chat or in the shell's history:

```
read -rp 'Account ID: ' id && read -rsp 'Token (hidden): ' t && echo && \
  printf 'CLOUDFLARE_ACCOUNT_ID=%s\nCLOUDFLARE_API_TOKEN=%s\n' "$id" "$t" | fly secrets import -a <app>; unset t
```

This restarts the machine and changes nothing else yet.

**The switch.** Vectors are kept per model, so the new ones are made beside the old ones while the server still
uses nomic (open `https://<app>.fly.dev/healthz` first if it is asleep):

```
fly ssh console -a <app> -C "env EMBED_MODEL=cloudflare:@cf/qwen/qwen3-embedding-0.6b mem embed"
fly ssh console -a <app> -C "env EMBED_MODEL=cloudflare:@cf/qwen/qwen3-embedding-0.6b mem recall 'something you know is there'"
fly secrets set -a <app> EMBED_MODEL=cloudflare:@cf/qwen/qwen3-embedding-0.6b
```

`fly secrets unset -a <app> EMBED_MODEL` goes back, with nomic's vectors as they were. Whatever was saved in
between is embedded when the server starts.

**When Cloudflare can't answer**, saves work as before and are embedded later, and a recall matches on words and
says so. A call gets 3 s for a recall and 20 s for saved memories. After a rate limit, a used-up allowance or three
failures in a row, the server stops asking for a while (2 s to 5 min) instead of making each caller wait. `mem stats`
counts these on its `embedder` line.

**Limits.** The free allowance is 10,000 neurons a day, about 9 million tokens of this model; a claim is around 50.
On the free plan calls then fail until midnight UTC. Claims and questions are cut at 2,000 characters.

## Sleeping when idle

The machine only runs while it is used. After 5 minutes without a request (`MEM_IDLE_EXIT_SECS` in
`fly.toml`) the server finishes the jobs that are left, and exits.
Fly then stops the machine, and starts it again at the next request.

- **Why the server decides.** Fly's own autostop
  [looks only at requests](https://docs.fly.io/blueprints/long-running-tasks), so it would cut off
  judging halfway. A pass that is cut off anyway, by a deploy say, runs again: it counts as done
  only at the end, and drawing the same edge twice changes nothing.
- **The first call after a sleep waits** for the machine to start and the model to load. The "Hosted
  image" check measures our part on every change: 1.3 s on a GitHub runner. Fly's own start comes on
  top. Claude allows
  [240 s for a tool call](https://claude.com/docs/connectors/building) and
  [10 s for sign-in requests](https://claude.com/docs/connectors/building/authentication).
- **Sign-ins survive**, a half-finished one too, because they are in the database.
- **What counts as use.** Any request the server answers, except health checks and refused ones.
  Someone probing the address wakes it for 5 minutes. `mem stats` shows how often it slept and how
  long it was awake.
- To keep it always on, delete `MEM_IDLE_EXIT_SECS` and set `min_machines_running = 1`.

Awake, a machine costs about 1 cent an hour. The database runs all the time: $38 a month for Fly's Basic plan,
and $0.28 per GB.

## Speed and size

Measured with nomic (F16) in ollama 0.40.26 on a 2.8 GHz Xeon, not on Fly:

| | 1 core | 2 cores | CPU time |
|---|---|---|---|
| a recall's query | 73 ms | 42 ms | 73–84 ms |
| a saved claim (about 50 tokens) | 178 ms | 96 ms | 178–191 ms |

ollama and the model hold about 350 MB. Fly's shared CPUs burst to full speed and are throttled to
[6.25% per vCPU](https://docs.fly.io/machines/cpu-performance) once a burst balance runs out. On
`shared-cpu-2x` that makes a recall's embedding about 0.7 s at worst, and it takes more than 5,000
recalls an hour to stay there.

**Many sessions at once**, with Postgres: [design/hosted.md](design/hosted.md#rehearsal). The rest of this section is a store of
files. A server stores a save first and embeds it afterwards, one memory at a time,
giving way to recalls; what is left to embed is whatever has no vector, so a restart picks it up. A call that
can't get a turn within 2 s is told the server is busy and whether its save was stored. The same memory saved
again (a retry) is answered with the one on file. A recall that waits 3 s for its query's vector matches on
words instead and says so.

`scripts/load-hosted.py <mem binary>` replays 44 sessions with 1,900 memories on file, under the CPU quota
of a throttled `shared-cpu-2x`, with stand-ins for nomic (0.3 CPU seconds a text) and the judge (2.5 s):

| | save p50 / p95 / max | recall p50 / p95 / max | |
|---|---|---|---|
| 589 saves, 304 recalls in 21 minutes | 3.0 / 4.2 / 4.9 s | 3.4 / 4.2 / 4.7 s | none turned away, lost or stored twice |
| 3 s between calls instead of 25 | 3.5 / 6.0 / 6.9 s | 1.9 / 6.4 / 7.2 s | 11 turned away, all saved on retry |
| server killed half way | 3.1 / 4.2 / 4.7 s | 3.4 / 4.5 / 5.3 s | no accepted save lost |

What it costs: while throttled, 85% of those recalls matched on words only. The script lists what it doesn't cover.

**With Cloudflare** the machine has little left to do. The same test with `--cloudflare`, which puts a stand-in
for its API (`scripts/cloudflare-standin.py`) outside the quota, answering in about 0.33 s:

| 44 sessions, 182 saves and 100 recalls in about 75 s (`--quick --pace 3`) | save p50 / max | recall p50 / max | |
|---|---|---|---|
| Cloudflare is fine | 2.7 / 4.0 s | 0.4 / 0.5 s | no recall by words only, every memory embedded by the end |
| 1 call in 20 hangs, and 60 calls a minute allowed | 2.9 / 4.0 s | 0.0 / 3.0 s | 62 recalls by words, 124 memories still to embed |
| the day's allowance is used up | 2.9 / 4.0 s | 0.0 / 0.0 s | every recall by words, embedding waits |

None was turned away, lost or stored twice, and the CPU quota never bit. Most of a save is its judge (2.5 s).

## Trying it locally

```
MEM_SERVE_TOKEN=x mem serve
claude mcp add --transport http endoxa http://127.0.0.1:7316/mcp --header "Authorization: Bearer x"
```

Without `MEM_SERVE_TOKEN` a loopback server's `/mcp` is open, like the viewer beside it.

## What is logged

Calls over MCP are ordinary `recall`, `expand`, `ask`, `remember` and `rate` events with `via: mcp`,
in the store's log (the table `lines`, or `.events.jsonl` on files). `session` is the client's MCP session, or a stand-in made from
the sign-in, repo and branch when the client's protocol has none. A refused call is an `mcp` event
(`tool`, `refused`: `repo` or `no_place`); a sign-in is a `signin` event (`ok`, `why`), with `via: viewer` for a
browser, whose sign-out is `signout`. `mem stats` sums them on its `mcp` and `viewer` lines. A call turned away because the server was busy has `busy: true`, and
background embedding is an `embed` event (`embedder`, `embedded`, `refused`, `failed`, `why`); `mem stats` sums both on its `load` line, which
is where an overload shows first. The server's own sign-in to Claude at startup is a `claude_signin` event (`ok`).

## Protocol

`/mcp` is Streamable HTTP answering with single JSON objects. It serves the stateless 2026-07-28
revision and the `initialize` revisions before it (2025-03-26 to 2025-11-25). OAuth is
`crates/memory-cli/src/serve/oauth.rs`, the tools are `serve/mcp.rs`.
