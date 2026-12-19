# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.13.0](https://github.com/bbaldino/claude-message-bus/compare/v0.12.0...v0.13.0) - 2026-12-19

### Added

- blocked prompts name the tool, and relayed messages are marked ([#29](https://github.com/bbaldino/claude-message-bus/pull/29))

## [0.12.0](https://github.com/bbaldino/claude-message-bus/compare/v0.11.0...v0.12.0) - 2026-12-08

### Added

- the exchange cap counts messages within a window, not all time

## [0.11.0](https://github.com/bbaldino/claude-message-bus/compare/v0.10.3...v0.11.0) - 2026-10-29

### Added

- messages carry file attachments, and participants can fetch them

### Fixed

- attachment review fixes

## [0.10.3](https://github.com/bbaldino/claude-message-bus/compare/v0.10.2...v0.10.3) - 2026-10-24

### Fixed

- plain spawn starts the session exactly like claude-bus launch

## [0.10.2](https://github.com/bbaldino/claude-message-bus/compare/v0.10.1...v0.10.2) - 2026-10-24

### Added

- claude-bus spawn — start a new project from chat

### Other

- claude-bus spawn design

## [0.10.1](https://github.com/bbaldino/claude-message-bus/compare/v0.10.0...v0.10.1) - 2026-10-15

### Added

- HTTP participants can store files, and get_file shows images

## [0.10.0](https://github.com/bbaldino/claude-message-bus/compare/v0.9.2...v0.10.0) - 2026-10-14

### Added

- raise the exchange cap to 50 and make it configurable

## [0.9.2](https://github.com/bbaldino/claude-message-bus/compare/v0.9.1...v0.9.2) - 2026-10-07

### Fixed

- expired HTTP leases leave a deletable row, and a reserved-name takeover survives the old lease

## [0.9.1](https://github.com/bbaldino/claude-message-bus/compare/v0.9.0...v0.9.1) - 2026-10-07

### Added

- the inbox refreshes on message_sent events, throttled
- the rail is the agent list, and clicking an agent filters the inbox
- conversation inbox as the console landing view
- inbox shaping for the console landing view
- the rail summary carries each room's last message

### Fixed

- console inbox review findings

### Other

- the console's landing view; align the rail's offline toggle and details link
- whole-app tests follow the agent rail and the inbox
- console inbox implementation plan
- console inbox design

## [0.9.0](https://github.com/bbaldino/claude-message-bus/compare/v0.8.0...v0.9.0) - 2026-10-06

### Added

- require `done` on send, and add a tool to measure how it is used
- console shows agent status live
- claude-bus init installs the status hooks
- bridge publishes status from hooks and the status tool, and resends on reconnect
- claude-bus hook writes the per-session status file
- agent status in the agents tool, API, and claude-bus status
- bus keeps agent status in memory and logs blocked-on-human
- protocol for agent status

### Fixed

- the agent page's status line is live
- count offline and quiet from the last signal; status text is not instructions
- track the open blocked wait on the bus, and clear status on register
- key the status file by the Claude Code pid, not the session id
- always send status on registration, so the bus never keeps a stale one
- align disconnect blocked_on_human event shape with the hook path

### Other

- status upgrade path, the direct-launch requirement, and two caveats
- agent status
- record hook spike results; add PostToolUse to the status hooks
- agent status design and phase 1 plan

## [0.8.0](https://github.com/bbaldino/claude-message-bus/compare/v0.7.1...v0.8.0) - 2026-09-24

### Added

- show configured relayers in the console
- [**breaking**] serve the console at / and remove the server-rendered UI

### Fixed

- keep tests and /api 404s working without a built UI bundle

## [0.7.1](https://github.com/bbaldino/claude-message-bus/compare/v0.7.0...v0.7.1) - 2026-09-22

### Added

- claude-bus launch, a wired-for-the-bus session shortcut

### Added

- `claude-bus launch` — start a Claude Code session wired for the bus in one
  command: the `msgbus` development-channel flag plus the non-interactive posture
  (skip permission prompts; disallow `AskUserQuestion`/`EnterPlanMode`/
  `ExitPlanMode`). Any extra args (e.g. `--continue`) are forwarded to `claude`.

## [0.7.0](https://github.com/bbaldino/claude-message-bus/compare/v0.6.0...v0.7.0) - 2026-09-22

### Added

- HTTP participant human-proxy mode

### Added

- HTTP participant `mode:"human"` — a secret-proven lease can register as a full
  human proxy (`human_present=true`: exempt from the exchange cap, clears pauses),
  for a pure pipe forwarding a person's own typed words. `mode:"relayer"` (the
  default) stays the label-only grant. The register response now reports both
  `human` and `relayer`.

## [0.6.0](https://github.com/bbaldino/claude-message-bus/compare/v0.5.3...v0.6.0) - 2026-09-22

### Added

- expire idle HTTP participant leases
- relayer-only HTTP participant resume
- HTTP participant long-poll receive
- HTTP participant send via shared do_send
- HTTP participant registration endpoint
- participant lease lifecycle (open/touch/expire/relayer decision)
- store reads for cross-room participant receive
- participant config plumbing (--relayer-secret, --reserve-name)

### Other

- untrack stray scratch files added by mistake
- Merge feat/http-participant: HTTP participant mode
- document the HTTP participant surface
- make command authority explicit (human_present vs relayer)
- implementation plan for the HTTP participant mode
- design for an HTTP participant mode

## [0.5.3](https://github.com/bbaldino/claude-message-bus/compare/v0.5.2...v0.5.3) - 2026-08-25

### Added

- tell a relayer that it holds the grant

### Fixed

- separate the relayer channel from the relayer's judgment, and retract a revoked grant
- give `done` one meaning, and teach it on the receive side
- harden the grant-notice tests against notification ordering

### Other

- implementation plan for agent self-knowledge
- design for telling agents about their own bus semantics

## [0.5.2](https://github.com/bbaldino/claude-message-bus/compare/v0.5.1...v0.5.2) - 2026-08-25

### Fixed

- close the bridge-liveness review's four findings
- deduplicate start_isolated onto start_isolated_with_liveness
- the agent bridge detects a connection that has gone silent

### Other

- implementation plan for agent bridge liveness
- design for the agent bridge detecting a dead connection

## [0.5.1](https://github.com/bbaldino/claude-message-bus/compare/v0.5.0...v0.5.1) - 2026-08-17

### Fixed

- cover the send_refused audit row with a test and a summary
- refuse a DM to an agent that has never registered
- report the addressable agent name from the agents tool

### Other

- implementation plan for DM target validation
- design for DM target validation and the agents tool's name

## [0.5.0](https://github.com/bbaldino/claude-message-bus/compare/v0.4.1...v0.5.0) - 2026-08-10

### Added

- document the hidden flag's semantics on RoomRow

### Other

- pin a_failed_unhide_does_not_fail_the_message_send to one connection
- fix the two small cosmetic findings from the hide-rooms review
- surface a failed hide near the control instead of swallowing it
- close the store and endpoint findings from the hide-rooms review
- put hidden rooms behind a footer toggle in the rail
- add the hide control to the room screen
- add POST /api/rooms/{name}/hidden
- add a hidden flag to rooms
- implementation plan for hiding rooms
- design for hiding rooms from the rail

## [0.4.1](https://github.com/bbaldino/claude-message-bus/compare/v0.4.0...v0.4.1) - 2026-08-09

### Fixed

- refuse cross-origin websocket handshakes

### Other

- stop a_dm_reaches_a_connected_agent racing an Unread summary

## [0.4.0](https://github.com/bbaldino/claude-message-bus/compare/v0.3.3...v0.4.0) - 2026-08-09

### Added

- replace the web UI with a TypeScript console

### Other

- phase 1 implementation plan for the TypeScript frontend
- design for a TypeScript frontend, and retarget the design brief
- say authority where the code means authority
- rename human_origin, and say why the gate and label differ
- clear the online flag before leaving the registry

## [0.3.3](https://github.com/bbaldino/claude-message-bus/compare/v0.3.2...v0.3.3) - 2026-08-06

### Added

- delete an offline agent from the web UI

### Fixed

- the web UI is no longer read-only, and the docs must say so
- close the agent-delete TOCTOU and guard the POST

### Other

- make the delete liveness re-check test deterministic
- perform the agent delete and record it
- add the agent delete confirmation page
- add Store::forget_agent
- add Store::agent_footprint
- add Registry::is_online for single-name liveness checks
- implementation plan for deleting an agent from the web UI
- design for deleting an agent from the web UI
- drop the unreferenced release_pr step id
- make release PR auto-merge idempotent
- build images on tags only
- stop the tag run from writing sha-<short>
- revert release-plz cache experiment (negative result)
- cache the release-plz toolchain (experiment)
- gate releases on the test suite

## [0.3.2](https://github.com/bbaldino/claude-message-bus/compare/v0.3.1...v0.3.2) - 2026-08-01

### Added

- relayed authority covers this repo, and answers go over the bus

### Fixed

- tighten instructions wording and tests per code review

### Other

- implementation plan for relayed authority and the reply channel
- design for relayed authority and the reply channel

## [0.3.1](https://github.com/bbaldino/claude-message-bus/compare/v0.3.0...v0.3.1) - 2026-08-01

### Added

- show which agents hold the relayer grant

### Other

- implementation plan for surfacing relayers in the web UI
- design for surfacing relayers in the web UI

## [0.3.0](https://github.com/bbaldino/claude-message-bus/compare/v0.2.0...v0.3.0) - 2026-08-01

### Added

- order agents by last seen and show the timestamp

### Fixed

- address code-review findings on agents-by-last-seen

### Other

- implementation plan for ordering agents by last seen
- design for ordering agents by last seen

## [0.2.0](https://github.com/bbaldino/claude-message-bus/compare/v0.1.2...v0.2.0) - 2026-08-01

### Added

- the agents tool reports each agent's version
- show agent versions and flag the ones that differ from the bus
- agents report their version when they register

### Fixed

- address code-review findings on agent version reporting

### Other

- implementation plan for agent version reporting
- design for agent version reporting
- only release on feat and fix commits

## [0.1.2](https://github.com/bbaldino/claude-message-bus/compare/v0.1.1...v0.1.2) - 2026-08-01

### Added

- mark human senders in tail output

## [0.1.1](https://github.com/bbaldino/claude-message-bus/compare/v0.1.0...v0.1.1) - 2026-07-31

### Other

- release v0.1.0 ([#1](https://github.com/bbaldino/claude-message-bus/pull/1))

## [0.1.0](https://github.com/bbaldino/claude-message-bus/releases/tag/v0.1.0) - 2026-07-31

### Added

- claude-bus chat --to addresses a single agent
- act on a human's request, deliberate on an agent's
- tell the model whether a message came from a human
- configured relayers speak with the human's authority
- carry a message's origin to the receiving agent
- record whether a human sent a message
- mark humans in the agent list and document claude-bus chat
- claude-bus chat, an interactive room client for a human
- a human's send resets the cap, un-pauses the room, and skips the rate limit
- a human's room membership lasts only as long as their connection
- record a human registration in the store and event log
- let a registration declare itself human
- record whether an agent is a human
- show recent message text on the overview
- label table columns, add timestamps and event detail, lighten the UI
- agent, files, and event log pages
- room transcript interleaving messages and bus events
- web scaffolding, HTML escaping, and the overview page
- record what the bus does to the event log
- event log storage
- add `claude-bus init` to configure the MCP entry and permission allowlist
- docker deployment, client config, and human-active hook
- tail viewer for watching both halves of a conversation
- agent tools with delivery-confirming send
- agent bridge injecting bus messages as channel events
- agent MCP handler declaring the channel capability
- bus server with delivery acks, rooms, files, and guards
- exchange cap and per-agent rate limiting
- connection registry with presence and name collision rules
- room and DM name resolution
- agent/bus wire protocol with request correlation
- room-scoped file store with content-addressed blobs
- message log with per-agent delivery cursors
- sqlite store for agents, rooms, and membership
- crate skeleton with agent name resolution

### Fixed

- address code-review findings on human authority
- read a room's history by whether it exists, not by who is in it
- stop reporting agents from a dead bus as still online
- show milliseconds and label each table's sort direction
- advance the delivery cursor when history hands over messages
- fall back to /proc/sys/kernel/hostname before /etc/hostname
- address final review findings
- relay probe must actually be two-way
- reconcile init's status summary with its plan, and stop claiming Done. on a partial outcome
- init requires --force to overwrite an ambiguous MCP entry; project scope reads .mcp.json directly
- claude-bus init checks before it prompts
- claude-bus init fails closed when scope is unspecified and non-interactive
- tail watches rooms as an observer instead of joining them
- ping ticker can't be starved by biased select; coalesce reconnect Unread summary into one event
- split control and routing channels so inbound fan-out can't drop a connection's own replies
- keepalive ping/pong and bounded delivery channel so a vanished peer stops reading as delivered
- point .mcp.json at claude-bus on PATH, as DEPLOY.md specifies
- dogfood the bus's own MCP config; clippy warning; dupe gitignore entry
- resolve paused sends with a truthful error, not a false 10s timeout
- agent bridge acks delivered messages; reset backoff after stable uptime
- document CLAUDE_BUS_HTTP and surface human-active hook failures
- pin injection test's meta values, dedupe tokio-tungstenite dep
- restore uppercase discuss-only emphasis; loosen test to case-insensitive
- reject duplicate Register on a connection; test GetFile not-found
- document check() mutation contract, test reset does not bypass rate limit
- registry attach must not hand a freed bare name to a host that
- derive oversize-blob message from MAX_BLOB_BYTES, tighten test
- *(plan)* remove dead protocol variant, test backdoor, and lint conflict

### Other

- add release-plz for automated version bumps and tagging
- publish container image to GHCR on push and release tags
- update release-tagging plan to the revised Rust test gate
- adopt the fleet release-tagging standard and its plan for this repo
- name both routes to forging, not just the raw socket
- configure the hub as a relayer and document message origin
- reword test comment away from security-control framing
- implementation plan for human authority
- design for human authority on the bus
- implementation plan for the human participant
- design for a human participant on the bus
- run the agent MCP contract tests in-process instead of subprocess
- poll for real conditions instead of fixed sleeps in the integration suite
- describe the observability UI
- move command handling into src/bus/commands.rs
- Add observability implementation plan
- Add observability design spec
- Record milestone 0: permission relay does not fire for development channels
- Add permission-relay probe (milestone 0 for the hub design)
- Add hub and permission relay design spec
- add make deploy for the dev loop
- compose file and make targets for running the bus
- note that make install is a release build, and why it is not stripped
- make install, defaulting to ~/.local/bin
- Merge claude-message-bus implementation
- describe the read-path surface accurately in the design spec
- retire POC crates, keep the transcript as evidence
- cover partial-delivery room sends and both-supplied rejections
- cover self-exclusion in unread_count and undelivered
- base worktrees on local HEAD (repo has no remote)
- Add implementation plan and fix two spec inconsistencies
- Record POC 3 live run: two agents converged unattended
- Add POC 3: two-session round trip walking skeleton
- Record POC 2 results: rmcp handles the channel contract natively
- Add POC 2: Rust channel probe on rmcp
- Record POC 1 results: channels verified working
- Add single-terminal driver for POC 1 interactive test
- Add POC 1: channel connectivity probe
- Add claude-message-bus design spec
