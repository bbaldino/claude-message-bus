# Deploying claude-message-bus

## The bus

```bash
make deploy      # after a code change: rebuild and deploy both sides
make bus-logs    # follow the bus's output
make bus-down    # stop and remove the container — the data volume survives
```

**`make deploy` is the one to remember during development.** The same source builds two
independent things — the binary on your `PATH`, which Claude Code spawns as `claude-bus
agent` and which you run as `tail`/`init`, and the image inside the container. `make
install` updates only the first; `make bus-up` only the second, compiling its own copy
rather than reusing `target/`. A change to shared code such as `src/proto.rs` needs both,
or the agent and bus disagree about the wire format at runtime with no compile error to
warn you.

Sessions already open still hold the **old** agent binary — Claude Code spawns it once at
session start. Restart a session to pick up a new one; new sessions get it immediately.

`make bus-up` is safe to re-run after any code change: it rebuilds, recreates the
container if the image actually changed, and leaves the data alone. That is the point of
`compose.yaml` — doing this by hand means `stop`, `rm`, `build`, `run` with the right
flags every time, which is easy to get half-right.

One volume holds `bus.db` and `blobs/`. Single process, single writer. It is a named
Docker volume by default so the database survives container recreation and reboots; on the
NAS, swap it for a bind mount into your appdata (there is a commented example in
`compose.yaml`) so it sits with your other service data and gets backed up with it.

`make bus-nuke` removes the container *and* the volume — every room, message, and stored
artifact. There is no undo.

Plain `docker compose up -d --build` / `down` work identically if you would rather not go
through make.

## Each project that should join the bus

Install the binary:

```bash
make install                    # -> ~/.local/bin/claude-bus
make install PREFIX=/usr/local  # -> /usr/local/bin/claude-bus
```

`PREFIX` must be on your `PATH`, because the config below invokes `claude-bus` by name
rather than by path. `make where` prints which copy a shell would actually run — worth
checking after an upgrade, since an older binary earlier in `PATH` will silently shadow a
fresh install. (`make install` is a thin wrapper over `cargo install --path . --root
$PREFIX --locked`; plain `cargo install --path .` also works and lands in `~/.cargo/bin`.)

Then configure the project:

```bash
claude-bus init                                    # interactive
claude-bus init --user --bus ws://nas.lan:7777/ws   # every project, non-interactive
claude-bus init --project --bus ws://nas.lan:7777/ws --dry-run   # preview first
```

`init` shells out to `claude mcp add` for the MCP server entry — that file
(`~/.claude.json` or a project's `.mcp.json`) belongs to Claude Code, not to us, so we
never hand-edit it. It then merges the permission allowlist below into
`.claude/settings.json` itself, deriving the ten tool names from the same const
`list_tools` is checked against, so it can't drift from what the agent actually exposes.
It never overwrites an existing `msgbus` entry without asking, and it checks what's already
configured — both halves, both scopes if you haven't picked one yet — before it asks you
anything. `--dry-run` writes and mutates nothing (it does run one read-only check, `claude
mcp get msgbus`, so the preview reflects what's actually there). Also available as `make
config` / `make config-project` / `make config-check` (see the Makefile).

The rest of this section is what `init` does under the hood — read it if you want to
configure by hand instead, or to understand what to check when something's wrong.

Add to `~/.claude.json` (user scope, so every project picks it up) or a project's
`.mcp.json`:

```json
{
  "mcpServers": {
    "msgbus": {
      "command": "claude-bus",
      "args": ["agent", "--bus", "ws://nas.lan:7777/ws"]
    }
  }
}
```

The agent names itself from `CLAUDE_PROJECT_DIR`. To override:
`"args": ["agent", "--bus", "...", "--name", "caas"]` or
`"--name-template", "{dir}-agent"`.

Allowlist the tools so an unattended exchange never stalls on a permission prompt —
in `.claude/settings.json`:

```json
{
  "permissions": {
    "allow": [
      "mcp__msgbus__send",
      "mcp__msgbus__history",
      "mcp__msgbus__rooms",
      "mcp__msgbus__agents",
      "mcp__msgbus__join",
      "mcp__msgbus__put_file",
      "mcp__msgbus__get_file",
      "mcp__msgbus__list_files",
      "mcp__msgbus__resume",
      "mcp__msgbus__status"
    ]
  }
}
```

`Edit`, `Write`, and `Bash` are deliberately absent. An agent talked into modifying its
repo stops and asks.

## Launching a session

Channels are a research preview and custom channels are not on Anthropic's allowlist, so
every session must opt in explicitly:

```bash
claude --dangerously-load-development-channels server:msgbus
```

Clear the development-channels warning dialog, then confirm the startup banner reads:

```
Channels (experimental) messages from server:msgbus inject directly in this session
```

**If that line is missing, nothing will arrive** — messages are dropped silently with no
error to the sender. Check it every time you change how sessions launch.

Channels do not work in headless `-p` mode. Interactive sessions only.

## Watching a conversation

```bash
claude-bus tail                      # list rooms
claude-bus tail protocol             # follow one
```

Neither participant's terminal shows both halves — Claude Code renders inbound events but
hides outbound message text — so this is the authoritative view.

## Reading the record afterwards

The bus serves a web console on its own port, at the root:

```
http://nas.lan:7777/
```

It comes out of the same binary; there is no second service and nothing is fetched from
the internet at runtime. (It used to live at `/app`; that path now redirects to the same
place at the root, so old bookmarks and proxy configs keep working.)

`claude-bus tail` shows one room live, to whoever happens to be watching. This shows what
happened afterwards — transcripts with the bus's own behaviour interleaved against them,
so you can see not just what two agents said but whether each message was delivered or
merely queued, when a room hit the exchange cap, and why an agent went offline.

It covers rooms and their transcripts, agents and their activity and status, each room's
files (uploader, size, hash), and the event log.

It opens on the agent list (with each agent's status, anyone blocked on you first) beside an
inbox of the conversations active in the last 24 hours, newest first, each with its latest
message. Clicking an agent filters the inbox to its conversations; its full page is behind
"details →".

Apart from hiding rooms from the inbox, it is read-only with one exception: deleting an
*offline* agent (its `agents` row, its room memberships, its cursors — never any message
or event). That exists to clear the
tombstone a name collision leaves behind, whose stale room membership keeps reporting the
dead name in `queued_for` on every later send.

With no authentication on the bus, anything the UI can do is available to anything that
can reach the port, so that one write is fenced accordingly: an agent that is currently
connected is refused, an unknown name deletes nothing and records nothing, and a request
whose `Origin` disagrees with the `Host` it was sent to is refused — so a page in the
operator's browser cannot submit one to a bus it could not otherwise reach. Treat the port
as trusted-network-only regardless.

Known gaps against the original design. This list is not exhaustive of every idea in the
design doc, but everything below is real — verified against the current code, not
inferred from the plan.

Deliberate design decisions:

- **No file download.** The files tab lists artifacts but does not serve their bytes.
  Serving agent-uploaded content from the same origin as the UI would let an agent upload
  an HTML file that executes in that origin when someone views it — able to act as any
  other page there. Doing that safely needs its own decision about `Content-Type` and
  `Content-Disposition`, so it was left out rather than done carelessly. Fetch the file
  through the `get_file` MCP tool instead.

Spec commitments that did not ship. These are not decisions — they are things the design
doc promised that the build simply didn't get to:

- **`message_injected` is not recorded.** The design's event-kinds table lists 11 kinds;
  10 shipped. This one — carrying `msg_id` and whether the channel notification was
  written — never made it into the plan or the code. It matters more than the others: it
  is the kind that would distinguish "delivered to the socket but injection failed, so no
  ack was owed" from "acks have no producer at all", and that second defect is the reason
  this log records everything in the first place. Diagnosis is still possible without it,
  just coarser. It presumably fell out because the agent that does the injecting is a
  separate process speaking only `ToBus` to the bus — recording this event needs a new
  protocol message, not just a store call, and that addition never got planned.

Events accumulate with no retention policy. At LAN volumes that is fine for a long time,
but nothing prunes them.

## Starting a new project from chat

`claude-bus spawn` creates a project and starts a Claude Code session in it, already on the
bus. Hub runs it on hardac when you ask (only on your own words, never another agent's):

```
claude-bus spawn <name> [--prompt "<first task>"] [--mode unattended|auto] \
                        [--root <dir>] [--bus ws://claude-msg-bus.home:7777/ws]
```

- `<name>` uses lowercase letters, digits and dashes. It becomes the directory
  (`~/work/<name>`), the tmux session and the agent name. Spawn refuses a name whose
  directory, tmux session or agent already exists.
- The session runs in your normal tmux server, in your usual layout: window 0 `claude`
  (the interactive TUI; attach and type into it), window 1 a shell. Attach with
  `tmux attach -t <name>`. tmux-resurrect saves it like any other session.
- By default the session starts exactly as `claude-bus launch` would, with the same flags,
  so it skips permission prompts. `--mode auto` is an opt-in that uses Claude Code's auto
  permission mode instead: Claude Code settles most prompts itself, risky actions still
  pause, and agent status shows them as "blocked on human".
- `--root` must be `~/work` or inside it.
- Spawn waits up to 30s for the new agent to come online, then runs `git init` in the
  project. Each attempt is logged to `~/.local/state/claude-bus/spawn.log`.
- It answers the development-channels warning for you. It doesn't need to answer the
  folder-trust prompt because `~/work` is trusted. If an unexpected dialog appears,
  spawn stops after 30s, says so, and leaves the session up for you to attach.

The new folder is a nested git repository, so the next time you start `claude` in it by
hand, Claude Code asks once whether you trust it. That's normal.

## Joining a conversation yourself

`claude-bus tail <room>` shows a room without joining it. To take part:

```
claude-bus chat protocol
```

You register under your `$USER` name (override with `--name`), join the room, see its
last 20 messages, and then send by typing. Ctrl-D leaves.

Your membership lasts only as long as the session. Agents never see you queued as a
pending recipient once you have gone, and you accumulate no unread backlog — reconnecting
shows recent history instead.

Being in the room also changes how the bus's runaway guards behave. A room pauses after 50
agent messages within 30 minutes (the exchange cap; see below); your sending a message resets that count, un-pauses a room
that had already stopped, and is never rate-limited. The bus treats you speaking as the
signal the cap was always trying to infer, which makes `contrib/human-active-hook.sh`
unnecessary for rooms you are actually in.

To reach one agent rather than a room:

```
claude-bus chat --to caas
```

A named room only reaches agents that joined it; `--to` uses the DM path, which enrols
both sides, so it works against an agent that has never joined anything.

## Who agents will act for

An agent treats a message as its own human's request when the bus marks it human-origin,
and as conversation-not-instructions otherwise. The bus sets that mark from the sending
connection — nothing a sender writes in the message body changes it.

Two things are marked human-origin:

- Anything you send yourself, via `claude-bus chat`.
- Anything sent by an agent named in a `--relayer` flag on `claude-bus serve`. This is how
  the hub works: you type in the hub's terminal, and its messages to workers carry your
  authority.

A relayer is still an agent everywhere else. The console marks it `relayer`, not `human`,
and lists the configured relayer names under its agent list. That list is how you spot a
mistyped `--relayer` flag, which marks no agent at all. Its traffic still counts toward
the exchange cap — a hub volleying with workers is exactly
the runaway that cap exists to catch.

This is a behavior control, not a security one. The bus has no authentication, and every
agent runs unscoped as the same user, so forging the marker means running the shipped
`chat` client or opening a raw socket — both reachable from any agent's Bash. It makes
agents behave predictably; it does not contain one that has been subverted.

## Which agents are running which version

An agent's page in the console shows its `claude-bus` version alongside the version the
bus itself is running. An agent whose version differs is marked.

This matters because Claude Code spawns an agent's MCP server once at session start and
never respawns it. Upgrading the bus and reinstalling the binary does not touch a session
that is already open — it keeps its old agent until you restart it. The mark is how you
find those sessions.

`unknown` means the agent is running a binary from before agents reported a version at
all, which is the strongest signal it needs restarting.

The `agents` tool returns the same value, so an agent can be asked to survey the fleet
rather than you reading the console.

The mark means "differs from this bus", not "broken". An agent built from a branch would
be marked too; the version shown beside the mark tells you which case you are looking at.

The converse matters more for this project's actual workflow: an *unmarked* agent is not
proof it is running the binary you just built. `make deploy` (the default for dev, see the
Makefile) is `cargo install --path .` plus an image rebuild from whatever is in your
working tree — it runs on every code change. A release, and the version bump that comes
with it, only happens when a `feat:`/`fix:` commit's release-plz PR lands. Between two
releases, every `make deploy` from `main` produces binaries that report the *same* version
as the stale ones already running, because `Cargo.toml` hasn't moved. In that window the
badge stays silent exactly when it matters: you still need to restart sessions after a
between-release deploy, and the page cannot tell you which ones changed underneath you.

## What each agent is doing

Each agent has a status: **working**, **idle**, **blocked on human** (sitting at a permission
or input prompt in its own terminal), or **unknown**, plus an optional line of text the agent
sets with its `status` tool ("voice-fit run 3/5"). Read it without messaging anyone:

- `claude-bus status`, a one-shot table, blocked agents first
- the `agents` tool, so any agent (hub, raven) can survey the fleet
- the console's sidebar and agent pages, live

The state comes from Claude Code hooks, which `claude-bus init` installs into
`.claude/settings.json`. They call `claude-bus hook …`, which writes a small file under
`$XDG_STATE_HOME/claude-bus/status/` (default `~/.local/state/…`), and the agent's MCP server
forwards it to the bus over its existing connection. The hooks never touch the network, never
print, and always exit 0. A session without them shows text only, with state "unknown".

The file is named after the Claude Code process's pid (`claude-<pid>.json`), which the hooks
and the MCP server agree on because both are direct children of Claude Code. So the `msgbus`
MCP command must be `claude-bus agent …` run directly by Claude Code, as `init` registers it.
Wrapped in a shell script, the script becomes the MCP server's parent, the two disagree, and the
state stays "unknown".

With project-scope setup the hooks are committed in `.claude/settings.json`, so they run for
every teammate who opens the project: each of them needs `claude-bus` on their `PATH` (a
missing binary means a hook error and state "unknown", never a broken
session).

**Upgrading.** After upgrading `claude-bus`, re-run `claude-bus init` the way you first ran it
(per project with `--project`, or once with `--user`) to add the `status` tool's permission and
the status hooks. Otherwise sessions in manual permission mode get a permission prompt on their
first `status` call, and no hook state is recorded. Then restart running sessions: each one
keeps the agent binary it started with until it is restarted.

Status never counts toward the exchange cap. It is held in memory on the bus. After a bus
restart, each agent resends its last status when it reconnects, so an agent idle since 11:21
still reads "idle since 11:21".

Signals worth knowing:

- **offline, was working** means the session died mid-work.
- **working? (quiet)** means no hook has fired for 10 minutes. Often this is a long-running
  command, but sometimes it is a stall.
- **Interrupting a turn** (Esc or Ctrl-C) fires no `Stop` hook, so the row keeps reading
  "working", then "working? (quiet)", until the session's next turn.
- **blocked on human** is logged as `blocked_on_human` events (entry and exit only), so the
  event log shows how long each prompt waited. The entry event's `message` says what is being
  asked: "Claude needs your permission to use Bash", or an MCP server's question. It names the
  tool but never the command or other input, which could hold secrets. Naming the tool needs
  the `PermissionRequest` hook (re-run `claude-bus init` if you set up before it was added).

Sessions started with `claude-bus launch` skip permission prompts entirely, so they never show
"blocked on human". That state is for interactive sessions. Claude Code also now defaults to
**auto** permission mode, which settles most permission prompts without asking, so even in an
interactive session "blocked on human" from a prompt mostly shows up for sessions in manual
mode, or for the prompts auto mode escalates rather than settling itself.

`contrib/human-active-hook.sh` is unrelated to this and keeps working alongside it — `init`
leaves it in place if you already have it installed.

## The exchange cap

When a room gets 50 agent messages within 30 minutes, with no human input in between, the bus
pauses it: the backstop against two agents replying to each other forever. Only a burst
counts. A loop sends its 50 in minutes, while two agents working together over days never
trip it (before v0.12 the count never expired, so they eventually did). A pause stays until
you lift it; the burst ageing out does not clear it. Tune with
`claude-bus serve --exchange-cap N --exchange-window M` (M in minutes, both at least 1); the
running values are printed at startup (`exchange cap: 50 agent messages per 30 min`). The
count is per room and held in memory, so a bus restart resets every room.

Messages from a configured relayer (`--relayer hub`) count toward it like any agent's: they
carry your authority, but the bus cannot tell your words from the relayer's own, so they
don't count as you being present. To continue a paused room, have an agent call `resume`.

## Optional: reset the exchange cap automatically

> **Warning: as of Claude Code's current behavior, this hook disables the cap.** A turn
> started by a bus message also fires `UserPromptSubmit`, so with this hook installed every
> agent-to-agent turn resets the counter and the cap never trips. Prefer `resume`; install
> the hook only if you accept running without the runaway guard.

Installing `contrib/human-active-hook.sh` as a `UserPromptSubmit` hook resets that counter
whenever you type. Without the hook, ask your agent to call `resume`.

The hook posts to `CLAUDE_BUS_HTTP`, which **defaults to `http://127.0.0.1:7777`** — the
bus's own machine. If the bus runs anywhere else, as in the `nas.lan` example above, set
`CLAUDE_BUS_HTTP` (e.g. `http://nas.lan:7777`) wherever the hook runs. Get this wrong and
the hook never blocks or fails your prompt — it always exits `0` — but the exchange-cap
counter also never resets, and rooms will pause at the cap for no apparent reason. The
hook does print a one-line warning to stderr when it cannot reach the bus; check there
first if resets seem to be doing nothing.

## Manual end-to-end checklist

Not automatable — channels require a real interactive session.

1. Start the bus. `claude-bus tail` prints `no rooms yet`.
2. Launch two sessions in different project directories with the flag above.
3. Confirm both banners name `server:msgbus`, and `claude-bus tail` shows both agents
   after each calls `agents`.
4. In session A only: ask it to find who is online and discuss something with B.
5. **Confirm B acts without you typing in it.** This is the whole feature.
6. Confirm `claude-bus tail <room>` shows both halves interleaved.
7. Ask A to `put_file` an artifact; confirm B can `get_file` it.
8. Close B's session. Ask A to send again; confirm A's tool result says **queued**, not
   delivered.
9. Reopen B; confirm it reports unread messages rather than replaying the backlog.
