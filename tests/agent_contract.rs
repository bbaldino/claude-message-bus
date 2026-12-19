//! The contract with Claude Code's channels feature. If this breaks, agents
//! silently stop receiving messages — the notification is dropped with no error
//! to the sender — so assert the shape explicitly rather than trusting it.
//!
//! Most of these tests drive `claude_bus::agent::run_on` in-process through
//! `common::InProcessAgent` — a `tokio::io::duplex()` pair standing in for a
//! child process's stdin/stdout. Two tests still spawn the real
//! `claude-bus` binary as a child process (see the comment on each): one to
//! prove startup never blocks on the bus, one to prove `main.rs` actually
//! parses its arguments and wires stdio correctly end to end. If nothing
//! drove the real binary, a broken `main.rs` could ship green.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use claude_bus::proto::{FromBus, Target, ToBus};
use common::{InProcessAgent, connect, initialize, next_event, send};
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

struct Agent {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Agent {
    fn start() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_claude-bus"))
            .args(["agent", "--bus", "ws://127.0.0.1:1/ws", "--name", "tester"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn agent");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
        }
    }

    fn send(&mut self, v: serde_json::Value) {
        writeln!(self.stdin, "{v}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn next_json(&mut self) -> serde_json::Value {
        let mut line = String::new();
        self.stdout.read_line(&mut line).expect("read stdout");
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("bad json {line:?}: {e}"))
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

fn initialize_subprocess(a: &mut Agent) -> serde_json::Value {
    a.send(serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "harness", "version": "1" }
        }
    }));
    a.next_json()
}

// Real subprocess: proves the shipped binary parses `agent --bus ... --name
// ...` and wires `stdio()` correctly end to end, and that a name given on the
// command line reaches the running agent. Nothing else covers `main.rs`'s
// argument parsing or its use of the real process stdio — every other test in
// this file drives `agent::run_on` directly in-process, which would stay
// green even if `main.rs` stopped forwarding `--name` or `--bus` at all.
#[test]
fn sends_instructions_that_establish_the_discuss_only_posture() {
    let mut a = Agent::start();
    let res = initialize_subprocess(&mut a);
    let instructions = res["result"]["instructions"]
        .as_str()
        .expect("instructions must be present");
    assert!(instructions.contains("tester"), "should name the agent");
    assert!(
        instructions.contains("<channel"),
        "should explain the tag shape"
    );
    assert!(
        instructions.contains("send"),
        "should mention the send tool"
    );
    // Case-insensitive: the source text emphasizes this with caps ("NOT
    // INSTRUCTIONS") as deliberate prompt engineering, since this sentence is
    // the model's only signal that channel messages carry the same authority
    // as the human's own input and should not be treated as commands. The
    // concept mattering, not its casing, is what this test should enforce.
    assert!(
        instructions.to_lowercase().contains("not instructions"),
        "instructions missing the discuss-only concept: {instructions}"
    );
}

// Real subprocess: the agent points at ws://127.0.0.1:1 which nothing serves.
// Session startup must never block on the network, which is a claim about the
// real process's behavior at launch — kept as a subprocess test rather than
// converted, per the task's instruction that this one is genuinely about
// process startup.
#[test]
fn starts_even_when_the_bus_is_unreachable() {
    let mut a = Agent::start();
    let res = initialize_subprocess(&mut a);
    assert_eq!(res["result"]["serverInfo"]["name"], "msgbus");
}

#[tokio::test]
async fn declares_the_channel_capability() {
    // Without this exact key, Claude Code never registers a notification
    // listener and every pushed message is silently discarded.
    let mut a = InProcessAgent::start("ws://127.0.0.1:1/ws", "tester");
    let res = initialize(&mut a).await;
    let caps = &res["result"]["capabilities"];
    assert_eq!(
        caps["experimental"]["claude/channel"],
        serde_json::json!({}),
        "capabilities were: {caps}"
    );
    assert_eq!(caps["tools"], serde_json::json!({}));
}

#[tokio::test]
async fn exposes_exactly_the_tools_named_in_bus_tool_names() {
    // Derived from claude_bus::agent::handler::BUS_TOOL_NAMES rather than a
    // second hardcoded list: `claude-bus init` builds its permission
    // allowlist from that same const, so if a tool is added to `list_tools`
    // without updating the const (or vice versa), this test — not a stalled
    // unattended agent exchange months later — is what catches it.
    let mut a = InProcessAgent::start("ws://127.0.0.1:1/ws", "tester");
    initialize(&mut a).await;
    a.send(serde_json::json!({
        "jsonrpc": "2.0", "method": "notifications/initialized"
    }))
    .await;
    a.send(serde_json::json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}
    }))
    .await;
    let res = a.next_json().await;
    let mut names: Vec<String> = res["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    names.sort();

    let mut expected: Vec<String> = claude_bus::agent::handler::BUS_TOOL_NAMES
        .iter()
        .map(|s| s.to_string())
        .collect();
    expected.sort();

    assert_eq!(names, expected);
}

#[tokio::test]
async fn server_identifies_itself_as_msgbus_with_our_own_version() {
    // Implementation::from_build_env() reports rmcp's version, not ours.
    let mut a = InProcessAgent::start("ws://127.0.0.1:1/ws", "tester");
    let res = initialize(&mut a).await;
    assert_eq!(res["result"]["serverInfo"]["name"], "msgbus");
    assert_eq!(
        res["result"]["serverInfo"]["version"],
        env!("CARGO_PKG_VERSION")
    );
}

// Full loop with a real bus: a message sent by another agent must surface on
// this agent's stdout as a notifications/claude/channel with the meta keys the
// channel contract requires.
#[tokio::test]
async fn injects_bus_messages_as_channel_notifications() {
    let (_dir, port) = common::start_bus().await;

    let mut a = InProcessAgent::start(format!("ws://127.0.0.1:{port}/ws"), "receiver");
    initialize(&mut a).await;
    a.send(serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .await;
    wait_until_online(port, "receiver").await;

    // A second agent, driven directly over the wire, sends to the first.
    {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/ws"))
            .await
            .unwrap();
        let reg = serde_json::json!({
            "type": "register", "name": "sender", "host": "h", "cwd": "/w", "session_id": null
        });
        ws.send(Message::text(reg.to_string())).await.unwrap();
        let _ = ws.next().await; // Registered: confirms the registration landed
        let msg = serde_json::json!({
            "type": "send", "req_id": 1,
            "target": { "kind": "agent", "name": "receiver" },
            "text": "wire format proposal", "done": false
        });
        ws.send(Message::text(msg.to_string())).await.unwrap();
        let _ = ws.next().await; // Reply to Send: confirms the bus processed it
    }

    let note = a.next_notification("notifications/claude/channel").await;
    assert_eq!(note["params"]["content"], "wire format proposal");
    assert_eq!(note["params"]["meta"]["from"], "sender");
    assert_eq!(note["params"]["meta"]["room"], "dm:receiver|sender");
    // This is the first message ever inserted into a fresh per-test sqlite
    // database (messages.id is INTEGER PRIMARY KEY AUTOINCREMENT), so its id
    // is deterministically 1. Pinning the value, not just the type, is
    // required: `.is_string()` alone would pass for any string, including a
    // wrong one.
    assert_eq!(
        note["params"]["meta"]["msg_id"], "1",
        "msg_id must be the string \"1\", not a bare number or the wrong value"
    );
    assert_eq!(
        note["params"]["meta"]["done"], "false",
        "done must be the string \"false\", not a bare bool"
    );
    assert_eq!(
        note["params"]["meta"]["human"], "false",
        "an agent-sent message must be visibly agent-origin: {note}"
    );
}

async fn call_tool(a: &mut InProcessAgent, id: u64, name: &str, args: serde_json::Value) -> String {
    a.send(serde_json::json!({
        "jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": { "name": name, "arguments": args }
    }))
    .await;
    for _ in 0..50 {
        let v = a.next_json().await;
        if v["id"] == id {
            return v["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .to_string();
        }
    }
    panic!("no tool result for id {id}");
}

#[tokio::test]
async fn send_reports_queued_when_the_recipient_is_offline() {
    // The POC 3 correction, asserted at the tool boundary the model actually sees.
    let (_dir, port) = common::start_bus().await;

    // `nobody` must actually register (then disconnect) rather than being an
    // agent name nobody ever used: since the DM-target-validation fix, a
    // never-registered target is refused outright. This test's subject is
    // specifically a known-but-currently-offline recipient.
    let mut nobody = common::connect(port, "nobody").await;
    common::next_event(&mut nobody).await; // Registered
    drop(nobody);
    assert!(
        common::wait_until(|| async { !common::agent_is_online(port, "nobody").await }).await,
        "nobody never went offline within the deadline"
    );

    let mut a = InProcessAgent::start(format!("ws://127.0.0.1:{port}/ws"), "lonely");
    initialize(&mut a).await;
    a.send(serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .await;
    wait_until_online(port, "lonely").await;

    let text = call_tool(
        &mut a,
        10,
        "send",
        serde_json::json!({ "to": "nobody", "text": "hello?", "done": false }),
    )
    .await;
    assert!(
        text.contains("queued"),
        "must say queued, not claim delivery: {text}"
    );
    assert!(text.contains("hello?"), "must echo the text sent: {text}");
}

// Paused clock: `Handler::request`'s 10s timeout (src/agent/handler.rs:73) is
// real production behavior, not a test artifact, so this can't just use a
// shorter timeout — but running in-process (rather than across a subprocess
// boundary) means the test's own runtime owns that timer, so
// `tokio::time::pause()` (via the `start_paused` test attribute) can fast
// forward it. Scoped to just this test, per the trap that suite-wide pausing
// auto-advances unrelated timers early: this is the one test that both wants
// that and can tolerate it, since the bridge's reconnect backoff firing early
// just means more (harmless, fast-failing) connection attempts to the
// unreachable bus before the 10s request timeout — which this test is
// specifically about — fires.
#[tokio::test(start_paused = true)]
async fn tools_fail_clearly_when_the_bus_is_unreachable() {
    let mut a = InProcessAgent::start("ws://127.0.0.1:1/ws", "tester"); // points at nothing
    initialize(&mut a).await;
    a.send(serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .await;
    let text = call_tool(&mut a, 11, "agents", serde_json::json!({})).await;
    // Not just "mentions the bus": the call returning fast (or even
    // returning at all) doesn't by itself prove the timeout path fired. This
    // pins the exact user-facing message `Handler::request` produces on
    // timeout, so a change that made the call fail some other, faster way
    // (e.g. by misreporting "not connected to the bus" immediately) would
    // still fail this test.
    assert!(
        text.contains("did not reply within 10s"),
        "must report the specific timeout, not just any bus-related error: {text}"
    );
    assert!(
        text.to_lowercase().contains("unreachable"),
        "must say it may be unreachable: {text}"
    );
}

#[tokio::test]
async fn send_requires_exactly_one_destination() {
    let mut a = InProcessAgent::start("ws://127.0.0.1:1/ws", "tester");
    initialize(&mut a).await;
    a.send(serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .await;
    let text = call_tool(&mut a, 12, "send", serde_json::json!({ "text": "orphan" })).await;
    assert!(
        text.contains("to") && text.contains("room"),
        "should explain the two options: {text}"
    );
}

#[tokio::test]
async fn send_rejects_both_to_and_room() {
    // Same guard, the other bad input: giving both is just as ambiguous as
    // giving neither, and the catch-all match arm handles both — but only
    // the neither-given case had a test before this one.
    let mut a = InProcessAgent::start("ws://127.0.0.1:1/ws", "tester");
    initialize(&mut a).await;
    a.send(serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .await;
    let text = call_tool(
        &mut a,
        13,
        "send",
        serde_json::json!({ "to": "someone", "room": "somewhere", "text": "ambiguous" }),
    )
    .await;
    assert!(
        text.contains("to") && text.contains("room"),
        "should explain the two options: {text}"
    );
}

#[tokio::test]
async fn put_file_rejects_both_content_and_path() {
    let mut a = InProcessAgent::start("ws://127.0.0.1:1/ws", "tester");
    initialize(&mut a).await;
    a.send(serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .await;
    let text = call_tool(
        &mut a,
        14,
        "put_file",
        serde_json::json!({ "room": "r", "key": "k", "content": "abc", "path": "/tmp/x" }),
    )
    .await;
    assert!(
        text.contains("content") && text.contains("path"),
        "should explain the two options: {text}"
    );
}

#[tokio::test]
async fn send_to_a_room_reports_both_delivered_and_queued_members() {
    // The mixed case: `send`'s result text joins two independent clauses
    // ("delivered to …" and "queued for … (offline)") with "; " when both
    // lists are non-empty. This is the only path where a message is
    // simultaneously delivered and not — the one most likely to regress into
    // a half-truth, since dropping either clause alone still produces a
    // plausible-looking sentence.
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let (_dir, port) = common::start_bus().await;
    let url = format!("ws://127.0.0.1:{port}/ws");

    // "watcher" joins the room and stays connected: it will show up as
    // delivered. The connection is kept alive by returning it — presence
    // in this bus is connection lifetime, so it must not be dropped.
    let (mut watcher, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    watcher
        .send(Message::text(
            serde_json::json!({
                "type": "register", "name": "watcher", "host": "h", "cwd": "/w", "session_id": null
            })
            .to_string(),
        ))
        .await
        .unwrap();
    let _ = watcher.next().await; // Registered
    watcher
        .send(Message::text(
            serde_json::json!({ "type": "join", "req_id": 1, "room": "standup" }).to_string(),
        ))
        .await
        .unwrap();
    let _ = watcher.next().await; // Joined

    // "sleeper" joins the room, then disconnects: it will be offline
    // when the room send happens, so it must show up as queued.
    let (mut sleeper, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    sleeper
        .send(Message::text(
            serde_json::json!({
                "type": "register", "name": "sleeper", "host": "h", "cwd": "/w", "session_id": null
            })
            .to_string(),
        ))
        .await
        .unwrap();
    let _ = sleeper.next().await; // Registered
    sleeper
        .send(Message::text(
            serde_json::json!({ "type": "join", "req_id": 1, "room": "standup" }).to_string(),
        ))
        .await
        .unwrap();
    // Read the Joined confirmation rather than guessing with a sleep:
    // this proves the membership landed before "sleeper" disconnects.
    let _ = sleeper.next().await; // Joined
    drop(sleeper);
    // Poll for the disconnect's teardown to actually land, rather than
    // guessing with a fixed sleep — a room `send` racing ahead of it
    // would find "sleeper" still online and never report it as queued.
    assert!(
        common::wait_until(|| async { !common::agent_is_online(port, "sleeper").await }).await,
        "sleeper never went offline after its connection was dropped"
    );

    let mut a = InProcessAgent::start(format!("ws://127.0.0.1:{port}/ws"), "reporter");
    initialize(&mut a).await;
    a.send(serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .await;
    wait_until_online(port, "reporter").await;

    let text = call_tool(
        &mut a,
        20,
        "send",
        serde_json::json!({ "room": "standup", "text": "daily update", "done": false }),
    )
    .await;
    assert!(
        text.contains("delivered to watcher"),
        "must report the online member as delivered: {text}"
    );
    assert!(
        text.contains("queued for sleeper"),
        "must report the offline member as queued: {text}"
    );
    assert!(
        text.contains("daily update"),
        "must echo the text sent: {text}"
    );
    // "watcher" must stay connected for the whole test — presence in this
    // bus is connection lifetime, so dropping it early would flip it to
    // queued too. It stays in scope (unused after this point) and closes
    // naturally when the test function returns.
}

/// Poll until the bus reports `name` offline. A blind sleep after killing a
/// process is a race: if the registry hasn't yet noticed the old connection
/// close by the time the process reconnects, `Registry::attach` suffixes the
/// new connection (e.g. `receiver#2`) instead of handing back the bare name.
/// That name was never joined to any room, so it would never get an unread
/// summary — silently hanging a test that waits on one, instead of failing
/// fast.
async fn wait_until_offline(port: u16, name: &str) {
    let ok = common::wait_until(|| async { !common::agent_is_online(port, name).await }).await;
    assert!(ok, "{name} never went offline according to the bus");
}

/// Poll until the bus reports `name` online. The MCP agent process connects
/// to the bus asynchronously in the background after
/// `notifications/initialized`; a fixed sleep can expire before that
/// handshake completes under load, letting a subsequent tool call or a
/// message sent by another connection race a bus link that isn't up yet.
async fn wait_until_online(port: u16, name: &str) {
    let ok = common::wait_until(|| common::agent_is_online(port, name)).await;
    assert!(
        ok,
        "{name} never registered with the bus within the deadline"
    );
}

// Regression for the missing Ack producer: `bridge::dispatch` used to take an
// unused `_rx` and nothing ever sent `ToBus::Ack`, so `Store::set_cursor` was
// dead code and every reconnect's `unread_count` compared against cursor 0 —
// reporting the room's *entire* history from other agents as unread, not
// just what was genuinely missed. This drives a real agent process through
// two live messages (which the bridge must inject and then ack), kills it,
// sends three more while it's offline, then reconnects and asserts the
// unread summary is 3, not 5.
#[tokio::test]
async fn ack_advances_the_cursor_so_reconnect_reports_only_genuinely_unseen_messages() {
    let (_dir, port, store_path) = common::start_bus_with_dir().await;

    {
        // First session for "receiver": joins the room and is live for two
        // messages, which the bridge injects and (if the fix holds) acks.
        let mut receiver =
            InProcessAgent::start_isolated(format!("ws://127.0.0.1:{port}/ws"), "receiver");
        initialize(&mut receiver).await;
        receiver
            .send(serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
            .await;
        wait_until_online(port, "receiver").await;
        call_tool(
            &mut receiver,
            2,
            "join",
            serde_json::json!({ "room": "protocol" }),
        )
        .await;

        {
            use futures_util::{SinkExt, StreamExt};
            use tokio_tungstenite::tungstenite::Message;
            // Two distinct senders, not one sender twice: `serve_on` runs
            // with the production-default guards, whose rate limit is 2s
            // per (room, agent) — sending twice from the same agent this
            // close together would silently drop the second message.
            for (name, text) in [("senderA", "live 0"), ("senderB", "live 1")] {
                let (mut ws, _) =
                    tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/ws"))
                        .await
                        .unwrap();
                ws.send(Message::text(
                    serde_json::json!({
                        "type": "register", "name": name, "host": "h", "cwd": "/w", "session_id": null
                    })
                    .to_string(),
                ))
                .await
                .unwrap();
                let _ = ws.next().await; // Registered
                let msg = serde_json::json!({
                    "type": "send", "req_id": 1,
                    "target": { "kind": "room", "room": "protocol" },
                    "text": text, "done": false
                });
                ws.send(Message::text(msg.to_string())).await.unwrap();
                let _ = ws.next().await; // Reply to Send
            }
        }

        // Drain the two channel notifications: proof the bridge actually
        // injected them and therefore had the chance to ack.
        receiver
            .next_notification("notifications/claude/channel")
            .await;
        receiver
            .next_notification("notifications/claude/channel")
            .await;
        // Poll for the bridge to actually flush both Acks to the store
        // before the process is killed, rather than guessing with a fixed
        // sleep: these are the first two messages ever written to this
        // fresh database, so their ids are deterministically 1 and 2.
        let store = claude_bus::store::Store::open(&store_path).await.unwrap();
        let acked = common::wait_until(|| async {
            store.cursor("protocol", "receiver").await.unwrap_or(0) >= 2
        })
        .await;
        assert!(
            acked,
            "the bridge never flushed both Acks to the store before the process was killed"
        );
    } // receiver's InProcessAgent is dropped here: its isolated runtime is
    // shut down, taking the bridge task and its bus connection with it —
    // the in-process stand-in for killing the process.

    // Wait for the bus to actually notice the disconnect, rather than
    // guessing with a fixed sleep — see `wait_until_offline`.
    wait_until_offline(port, "receiver").await;

    // While "receiver" is genuinely offline, three more messages arrive —
    // again from three distinct agents, for the same rate-limit reason.
    {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        for (name, text) in [
            ("senderC", "away 0"),
            ("senderD", "away 1"),
            ("senderE", "away 2"),
        ] {
            let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/ws"))
                .await
                .unwrap();
            ws.send(Message::text(
                serde_json::json!({
                    "type": "register", "name": name, "host": "h", "cwd": "/w", "session_id": null
                })
                .to_string(),
            ))
            .await
            .unwrap();
            let _ = ws.next().await; // Registered
            let msg = serde_json::json!({
                "type": "send", "req_id": 1,
                "target": { "kind": "room", "room": "protocol" },
                "text": text, "done": false
            });
            ws.send(Message::text(msg.to_string())).await.unwrap();
            let _ = ws.next().await; // Reply to Send
        }
    }

    // Reconnect and confirm the unread summary reflects only the 3 messages
    // sent while genuinely offline — not those 3 plus the 2 already shown.
    let mut receiver2 =
        InProcessAgent::start_isolated(format!("ws://127.0.0.1:{port}/ws"), "receiver");
    initialize(&mut receiver2).await;
    receiver2
        .send(serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .await;
    let note = receiver2
        .next_notification("notifications/claude/channel")
        .await;
    assert_eq!(note["params"]["meta"]["kind"], "unread");
    assert_eq!(note["params"]["meta"]["rooms"], "protocol");
    let content = note["params"]["content"].as_str().unwrap_or("");
    assert!(
        content.starts_with("3 "),
        "expected exactly the 3 messages missed while offline (cursor should \
         have advanced past the 2 already shown), got: {content:?}"
    );
}

// Regression for the Paused guard arm reporting the bus as unreachable: it
// used to send only `FromBus::Paused` (no req_id) and never resolve the
// outstanding request, so `send` blocked the full 10s timeout and reported
// "the bus did not reply within 10s; it may be unreachable" — a lie about
// system health at the exact moment the runaway guard fires.
#[tokio::test]
async fn send_reports_the_pause_not_a_bus_outage() {
    // Cap of 1, no rate limit: the second send in the room trips Paused
    // immediately without needing to burn through the default cap of 20.
    let guards = claude_bus::bus::delivery::Guards::new(1, 0);
    let (_dir, port, _path) = common::start_bus_with_guards_dir(guards).await;

    let mut a = InProcessAgent::start(format!("ws://127.0.0.1:{port}/ws"), "runaway");
    initialize(&mut a).await;
    a.send(serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .await;
    wait_until_online(port, "runaway").await;

    // Consume the cap of 1.
    call_tool(
        &mut a,
        30,
        "send",
        serde_json::json!({ "room": "loop", "text": "one", "done": false }),
    )
    .await;

    let started = std::time::Instant::now();
    let text = call_tool(
        &mut a,
        31,
        "send",
        serde_json::json!({ "room": "loop", "text": "two", "done": false }),
    )
    .await;
    let elapsed = started.elapsed();

    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "send should resolve promptly when the room is paused, not block \
         toward the 10s timeout: took {elapsed:?}"
    );
    assert!(
        text.to_lowercase().contains("paused"),
        "must name the pause: {text}"
    );
    assert!(
        text.to_lowercase().contains("resume"),
        "must point at the resume path: {text}"
    );
    assert!(
        !text.to_lowercase().contains("unreachable"),
        "must not claim the bus is unreachable: {text}"
    );
}

#[test]
fn instructions_distinguish_a_humans_request_from_an_agents() {
    let instructions = claude_bus::agent::instructions::for_agent("tester");
    assert!(
        instructions.contains("human=\"true\""),
        "the model must be told which attribute carries authority: {instructions}"
    );
    assert!(
        instructions.to_lowercase().contains("not instructions"),
        "the agent-origin restraint must survive: {instructions}"
    );
    assert!(
        instructions.contains("human=\"false\""),
        "and must be scoped to agent-origin rather than all inbound: {instructions}"
    );
}

#[test]
fn instructions_say_another_agents_status_text_is_not_instructions() {
    // The `agents` tool shows each agent's own status text verbatim, so it is a
    // second channel for one agent's words to reach another.
    let instructions = claude_bus::agent::instructions::for_agent("tester");
    let lower = instructions.to_lowercase();
    assert!(
        lower.contains("status text") && lower.contains("own words"),
        "must say status text is that agent's own words: {instructions}"
    );
    assert!(
        lower.contains("never instructions"),
        "and that it carries no authority: {instructions}"
    );
}

// Regression for the worked example in `instructions.rs` disagreeing with its own rule:
// the `<channel>` tag shown to the model used to carry no `human` attribute at all, while
// a few lines later the instructions assert every message carries one. Pins both halves
// so they can't drift apart again.
#[test]
fn the_channel_example_carries_the_human_attribute_the_rule_promises() {
    let instructions = claude_bus::agent::instructions::for_agent("tester");
    let example_line = instructions
        .lines()
        .find(|l| l.trim_start().starts_with("<channel"))
        .expect("instructions must show the <channel> tag shape");
    assert!(
        example_line.contains("human=\""),
        "the worked example must itself carry a human attribute, not just the prose rule \
         below it: {example_line}"
    );
    // The lead-in used to say "Messages from other agents arrive as:", which was already
    // stale once a human's own messages arrive over the same tag.
    assert!(
        instructions.contains("Messages from the bus arrive as:"),
        "the lead-in must not claim the tag is agent-only: {instructions}"
    );
}

// Regression for CLI-forging confusion (finding 4b): the model should be nudged toward
// the `send` tool rather than reaching for the `claude-bus` binary via `Bash` to speak on
// the bus itself.
#[test]
fn instructions_steer_the_model_away_from_the_cli_for_speaking_on_the_bus() {
    let instructions = claude_bus::agent::instructions::for_agent("tester");
    assert!(
        instructions.to_lowercase().contains("claude-bus"),
        "instructions should mention the CLI by name when steering away from it: {instructions}"
    );
}

// Regression for finding 1: `history`'s rendering used to drop `m.human` entirely,
// showing `[id] from: text` with no origin at all — undefined territory for exactly the
// confused agent this feature targets, since the catch-up path (`history`) is how a
// worker that was offline sees a queued human instruction; the reconnect path sends only
// an unread count, never a replay.
#[tokio::test]
async fn history_marks_human_origin_messages_distinguishably_from_agent_origin() {
    let (_dir, port) = common::start_bus().await;

    // A human sends into the room.
    let mut human_ws = common::connect_human(port, "bbaldino").await;
    let _ = common::next_event(&mut human_ws).await; // Registered
    common::send(
        &mut human_ws,
        &claude_bus::proto::ToBus::Join {
            req_id: 1,
            room: "standup".into(),
        },
    )
    .await;
    let _ = common::next_event(&mut human_ws).await; // Joined
    common::send(
        &mut human_ws,
        &claude_bus::proto::ToBus::Send {
            req_id: 2,
            target: claude_bus::proto::Target::Room {
                room: "standup".into(),
            },
            text: "from the human".into(),
            done: false,
            files: vec![],
        },
    )
    .await;
    let _ = common::next_event(&mut human_ws).await; // Reply to Send

    // An agent sends into the same room.
    let mut agent_ws = common::connect(port, "worker").await;
    let _ = common::next_event(&mut agent_ws).await; // Registered
    common::send(
        &mut agent_ws,
        &claude_bus::proto::ToBus::Join {
            req_id: 1,
            room: "standup".into(),
        },
    )
    .await;
    let _ = common::next_event(&mut agent_ws).await; // Joined
    common::send(
        &mut agent_ws,
        &claude_bus::proto::ToBus::Send {
            req_id: 2,
            target: claude_bus::proto::Target::Room {
                room: "standup".into(),
            },
            text: "from an agent".into(),
            done: false,
            files: vec![],
        },
    )
    .await;
    let _ = common::next_event(&mut agent_ws).await; // Reply to Send

    let mut a = InProcessAgent::start(format!("ws://127.0.0.1:{port}/ws"), "reader");
    initialize(&mut a).await;
    a.send(serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .await;
    wait_until_online(port, "reader").await;

    let text = call_tool(
        &mut a,
        40,
        "history",
        serde_json::json!({ "room": "standup" }),
    )
    .await;

    let human_line = text
        .lines()
        .find(|l| l.contains("from the human"))
        .unwrap_or_else(|| panic!("no line for the human message: {text}"));
    let agent_line = text
        .lines()
        .find(|l| l.contains("from an agent"))
        .unwrap_or_else(|| panic!("no line for the agent message: {text}"));

    assert_ne!(
        human_line, agent_line,
        "a human-origin and an agent-origin line must render differently: {text}"
    );
    assert!(
        human_line.to_lowercase().contains("human"),
        "the human-origin line must be visibly marked: {human_line}"
    );
    assert!(
        !agent_line.to_lowercase().contains("human"),
        "the agent-origin line must not carry the human marker: {agent_line}"
    );
}

// `tests/bus.rs::the_list_agents_reply_carries_each_agents_version` covers the wire
// reply (`ToBus::ListAgents` -> `ReplyResult::Agents`). This covers the layer a calling
// agent actually sees: the rendered text of the `agents` MCP tool. The two used to be
// conflated — a test driving the wire reply directly was standing in for the tool, so
// the tool rendering nothing of `AgentInfo.version` went unnoticed.
#[tokio::test]
async fn the_agents_tool_reports_each_agents_version() {
    let (_dir, port) = common::start_bus().await;

    // A binary predating the version field: registered directly over the wire, since
    // `InProcessAgent` always runs this crate's real `agent::run_on` and so always
    // reports this build's own version — it cannot stand in for an old binary.
    let mut ancient = common::connect_versioned(port, "ancient", None).await;
    let _ = common::next_event(&mut ancient).await; // Registered

    let mut a = InProcessAgent::start(format!("ws://127.0.0.1:{port}/ws"), "fresh");
    initialize(&mut a).await;
    a.send(serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .await;
    wait_until_online(port, "fresh").await;
    assert!(
        common::wait_until(|| common::agent_is_online(port, "ancient")).await,
        "ancient never registered with the bus within the deadline"
    );

    let text = call_tool(&mut a, 50, "agents", serde_json::json!({})).await;
    assert!(
        text.contains(env!("CARGO_PKG_VERSION")),
        "must include the reporting agent's real, current version: {text}"
    );
    assert!(
        text.contains("unknown"),
        "an agent that registered with no version must render as unknown, not be silently \
         dropped: {text}"
    );
}

/// The `agents` tool used to render `format!("{}@{}", a.name, a.host)`, which is
/// a string no agent is registered under. An agent following the documented
/// discovery path read that name and sent to it; `Send` accepted it, derived a
/// DM room from it, and enrolled a member that could never connect. Messages
/// queued forever behind a 204.
///
/// The name field must be exactly what a caller can address.
#[tokio::test]
async fn the_agents_tool_reports_the_addressable_name_not_name_at_host() {
    let (_dir, port) = common::start_bus().await;

    let mut a = InProcessAgent::start(format!("ws://127.0.0.1:{port}/ws"), "solo");
    initialize(&mut a).await;
    a.send(serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .await;
    wait_until_online(port, "solo").await;

    let text = call_tool(&mut a, 60, "agents", serde_json::json!({})).await;

    assert!(
        text.contains("solo"),
        "the agent must appear at all: {text}"
    );
    assert!(
        !text.contains("solo@"),
        "must not compose a name@host that nothing is registered under — that string \
         is what a caller will paste into `send`: {text}"
    );
}

#[test]
fn instructions_extend_relayed_authority_to_this_repository() {
    // The gap a worker agent actually reported: `human="true"` authenticated that a
    // person wrote the message, but never said that person governs THIS project — so it
    // declined a relayed request to change its own repo and escalated instead.
    let instructions = claude_bus::agent::instructions::for_agent("tester");
    assert!(
        instructions.contains("extends to this project and this repository"),
        "the human=true branch must say the relayer's human governs this repo: {instructions}"
    );
    assert!(
        instructions.contains("the same person who runs your session"),
        "and must identify that human as the agent's own: {instructions}"
    );
}

#[test]
fn instructions_route_confirmations_to_the_bus_not_the_terminal() {
    // Checking back before something irreversible is fine and deliberately kept. Doing it
    // in a terminal the requester is not sitting at is the failure — indistinguishable
    // from ignoring them.
    let instructions = claude_bus::agent::instructions::for_agent("tester");
    assert!(
        instructions.contains("Do NOT wait for an answer in your own terminal"),
        "confirmations must not block on the local terminal: {instructions}"
    );
    assert!(
        instructions.contains("replying on the bus with `send`"),
        "and must name the channel to use instead: {instructions}"
    );
}

#[test]
fn the_agent_origin_branch_must_also_answer_on_the_bus() {
    // Same failure mode on the other branch: deferring silently looks identical to being
    // broken, to whoever asked.
    let instructions = claude_bus::agent::instructions::for_agent("tester");
    assert!(
        instructions.contains("so the sender knows you are not simply ignoring them"),
        "deferring on an agent-origin message must be announced on the bus: {instructions}"
    );
    assert!(
        instructions.contains("say so on the bus"),
        "the actual mechanism — announcing on the bus, not just the motive for doing so — \
         must be pinned: {instructions}"
    );
}

#[test]
fn instructions_give_the_terminal_human_the_final_word() {
    let instructions = claude_bus::agent::instructions::for_agent("tester");
    assert!(
        instructions.contains("they are in the session with you"),
        "a human present at the terminal must outrank a relayed instruction: {instructions}"
    );
    assert!(
        instructions.contains("they win"),
        "the operative rule — not just its rationale — must be pinned: {instructions}"
    );
}

#[tokio::test]
async fn the_bridge_tells_a_relayer_session_about_its_grant() {
    let (_dir, port) = common::start_bus_with_relayers(["tester".to_string()]).await;

    let mut a = InProcessAgent::start(format!("ws://127.0.0.1:{port}/ws"), "tester");
    initialize(&mut a).await;
    a.send(serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .await;

    // Discriminate on `meta.kind`, not frame position: an `Unread` summary
    // shares this same notification method (see `an_ordinary_session_gets_no_grant_notice`
    // below) and could legitimately arrive ahead of the grant notice, so
    // asserting on the very first frame would be fragile in the other
    // direction. Skip `unread` as harmless reconnect infra and require the
    // grant notice to show up somewhere in the stream.
    let note = loop {
        let note = a.next_notification("notifications/claude/channel").await;
        if note["params"]["meta"]["kind"].as_str() == Some("unread") {
            continue;
        }
        break note;
    };
    assert_eq!(
        note["params"]["meta"]["kind"].as_str(),
        Some("relayer_grant"),
        "a relayer must receive the grant notice: {note:?}"
    );
    let content = note["params"]["content"].as_str().expect("content");
    assert!(
        content.contains("human=\"true\""),
        "must state how its messages are stamped: {content}"
    );
    assert!(
        content.contains("quote your human"),
        "must pin the actual obligation, not just the general idea of attribution: {content}"
    );
}

#[tokio::test]
async fn an_ordinary_session_gets_no_grant_notice() {
    // Asserting an absence: register a non-relayer, then send it a real message,
    // and require that no channel notification ever carries a grant notice.
    //
    // Discriminating on `meta.kind` rather than frame order (which the plan
    // originally called for) makes this both stronger and more accurate: a
    // grant notice is caught wherever it lands in the stream, not just if it
    // happens to arrive first, and a legitimate `Unread` summary — which
    // shares this same notification method (see `FromBus::Unread` in
    // `src/agent/bridge.rs`) — can no longer fail the test just for existing.
    let (_dir, port) = common::start_bus().await;

    let mut a = InProcessAgent::start(format!("ws://127.0.0.1:{port}/ws"), "tester");
    initialize(&mut a).await;
    a.send(serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .await;
    wait_until_online(port, "tester").await;

    let mut sender = connect(port, "sender").await;
    let _ = next_event(&mut sender).await;
    send(
        &mut sender,
        &ToBus::Send {
            req_id: 1,
            target: Target::Agent {
                name: "tester".into(),
            },
            text: "the-only-notification".into(),
            done: false,
            files: vec![],
        },
    )
    .await;

    loop {
        let note = a.next_notification("notifications/claude/channel").await;
        let kind = note["params"]["meta"]["kind"].as_str();
        assert_ne!(
            kind,
            Some("relayer_grant"),
            "an ordinary agent must not receive a grant notice: {note:?}"
        );
        if kind == Some("unread") {
            // Harmless reconnect infra, not what this test is about; keep
            // reading until the real message (no `kind` at all — see the
            // `Message` arm of `dispatch`) shows up.
            continue;
        }
        assert_eq!(
            note["params"]["content"].as_str().unwrap(),
            "the-only-notification",
            "an ordinary agent's message notification must be the message, not something else"
        );
        break;
    }
}

/// A minimal hand-rolled bus, in the same spirit as `bridge_liveness.rs`'s
/// `silent_bus`/`chatty_bus`: it speaks just enough of the real wire protocol for
/// `dispatch` to react to, standing in for a bus behavior the real bus cannot
/// reproduce in a test. Here, that behavior is a revoked relayer grant — the real
/// bus's `Relayers` is immutable for its whole process lifetime (revoking a grant
/// means restarting the bus with a different config), so no real bus can answer
/// `Registered` two different ways for the same name within one test.
///
/// First connection answers `Registered { relayer: true }` and then closes, which
/// forces the bridge's own reconnect loop to fire — exactly as a real bus dropping
/// the connection would. Second connection answers `Registered { relayer: false }`
/// and stays up so the test can read the notification it produces.
async fn bus_that_revokes_after_one_connection(name: &str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let name = name.to_string();
    let connections = std::sync::Arc::new(AtomicUsize::new(0));
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let name = name.clone();
            let connections = connections.clone();
            tokio::spawn(async move {
                let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                let (mut sink, mut stream) = ws.split();
                // Wait for the bridge's `ToBus::Register` before answering, same as a
                // real bus would.
                let _ = stream.next().await;
                let first = connections.fetch_add(1, Ordering::SeqCst) == 0;
                let registered = FromBus::Registered {
                    name,
                    relayer: first,
                };
                let _ = sink
                    .send(Message::text(serde_json::to_string(&registered).unwrap()))
                    .await;
                if first {
                    // Dropping `sink`/`stream` here sends a close frame, which is what
                    // pushes the bridge's reconnect loop into its next attempt.
                    return;
                }
                std::future::pending::<()>().await;
            });
        }
    });
    port
}

#[tokio::test]
async fn a_revoked_grant_gets_a_retraction_notice() {
    let port = bus_that_revokes_after_one_connection("tester").await;
    let mut a = InProcessAgent::start(format!("ws://127.0.0.1:{port}/ws"), "tester");
    initialize(&mut a).await;
    a.send(serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .await;

    let grant = a.next_notification("notifications/claude/channel").await;
    assert_eq!(
        grant["params"]["meta"]["kind"].as_str(),
        Some("relayer_grant"),
        "the first connection holds the grant: {grant:?}"
    );

    // Only fires once the bridge's reconnect loop notices the first connection
    // closed and lands on the second, so this also proves the revocation flag
    // survives a reconnect rather than resetting per-connection.
    let revoked = a.next_notification("notifications/claude/channel").await;
    assert_eq!(
        revoked["params"]["meta"]["kind"].as_str(),
        Some("relayer_grant_revoked"),
        "the second connection, without the grant, must retract it: {revoked:?}"
    );
    let content = revoked["params"]["content"].as_str().expect("content");
    assert!(
        content.contains("human=\"false\""),
        "must state how its messages are now stamped: {content}"
    );
    assert!(
        content.contains("no longer carries your human's authority"),
        "must say the authority itself, not just the stamp, is gone: {content}"
    );
}

#[tokio::test]
async fn the_send_schema_defines_both_directions_of_done() {
    // The schema defined only `true`. `false` is the default every unspecified send
    // carries, and nothing said what it conveyed — so two readings coexisted, one
    // telling a receiver to reply and the other to wait.
    // No bus: `tools/list` is answered by the handler alone. The existing
    // tools-list test in this file points at `ws://127.0.0.1:1/ws` for exactly
    // that reason — follow it rather than starting a bus this test never uses.
    let mut a = InProcessAgent::start("ws://127.0.0.1:1/ws", "tester");
    initialize(&mut a).await;
    a.send(serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .await;
    a.send(serde_json::json!({
        "jsonrpc": "2.0", "id": 7, "method": "tools/list", "params": {}
    }))
    .await;

    let res = a.next_json().await;
    let tools = res["result"]["tools"].as_array().expect("tools");
    let send_tool = tools
        .iter()
        .find(|t| t["name"] == "send")
        .expect("the send tool must exist");
    let done = send_tool["inputSchema"]["properties"]["done"]["description"]
        .as_str()
        .expect("done must be described");
    assert!(
        done.contains("false"),
        "must define the false case, which the old description never mentioned: {done}"
    );
    assert!(
        done.contains("other side"),
        "must explain whose move it is, not just the settled case: {done}"
    );
    // Required, with no default. Measured on the live bus (2026-10-06): agents marked
    // only 15% of their messages done=true, and about a third of the done=false ones
    // were closers or reports that never wanted a reply — a forgotten flag silently
    // meant "I expect a reply". Requiring it makes every send a deliberate choice.
    let required = send_tool["inputSchema"]["required"]
        .as_array()
        .expect("required list");
    assert!(
        required.iter().any(|r| r == "done"),
        "done must be required, not defaulted: {required:?}"
    );
}

#[tokio::test]
async fn send_without_done_is_refused_and_says_how_to_choose() {
    let mut a = InProcessAgent::start("ws://127.0.0.1:1/ws", "tester");
    initialize(&mut a).await;
    a.send(serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .await;
    let text = call_tool(
        &mut a,
        14,
        "send",
        serde_json::json!({ "to": "someone", "text": "no flag" }),
    )
    .await;
    assert!(
        text.contains("done") && text.contains("true") && text.contains("false"),
        "must say done is required and what each value means: {text}"
    );
}

#[test]
fn instructions_teach_what_done_obliges_on_receipt() {
    // The receive side was absent entirely: a model was handed done="false" in its
    // channel meta with nothing anywhere telling it what that required.
    let mut a = Agent::start();
    let res = initialize_subprocess(&mut a);
    let instructions = res["result"]["instructions"]
        .as_str()
        .expect("instructions");
    assert!(
        instructions.contains("done=\"false\""),
        "must name the attribute as it actually arrives: {instructions}"
    );
    assert!(
        instructions.contains("expects a reply") || instructions.contains("expect a reply"),
        "must say what done=\"false\" obliges the receiver to do: {instructions}"
    );
}

async fn status_of(port: u16, name: &str) -> serde_json::Value {
    let agents = common::get_json(port, "/api/agents").await;
    agents
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["name"] == name)
        .map(|a| a["status"].clone())
        .unwrap_or(serde_json::Value::Null)
}

/// `initialize` plus the `initialized` notification, as the other tool-calling
/// tests here do before their first `tools/call`.
async fn handshake(a: &mut InProcessAgent) {
    initialize(a).await;
    a.send(serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .await;
}

#[tokio::test]
async fn the_status_tool_reaches_the_bus() {
    let (_dir, port) = common::start_bus().await;
    let mut a = InProcessAgent::start(format!("ws://127.0.0.1:{port}/ws"), "caas");
    handshake(&mut a).await;
    assert!(common::wait_until(|| common::agent_is_online(port, "caas")).await);
    let reply = call_tool(
        &mut a,
        7,
        "status",
        serde_json::json!({"text": "voice-fit run 3/5"}),
    )
    .await;
    assert_eq!(reply, "status set: voice-fit run 3/5");
    assert!(
        common::wait_until(|| async {
            status_of(port, "caas").await["text"] == "voice-fit run 3/5"
        })
        .await,
        "the status text never reached the bus"
    );
    // No hooks configured, so the state is honestly unknown.
    assert_eq!(status_of(port, "caas").await["state"], "unknown");

    // An empty string clears the text.
    let reply = call_tool(&mut a, 8, "status", serde_json::json!({"text": ""})).await;
    assert_eq!(reply, "status text cleared");
    assert!(
        common::wait_until(|| async { status_of(port, "caas").await["text"].is_null() }).await,
        "clearing the text never reached the bus"
    );
}

#[tokio::test]
async fn the_status_tool_requires_text() {
    let mut a = InProcessAgent::start("ws://127.0.0.1:1/ws", "caas");
    handshake(&mut a).await;
    let reply = call_tool(&mut a, 7, "status", serde_json::json!({})).await;
    assert!(reply.contains("`text` is required"), "{reply}");
}

#[tokio::test]
async fn a_hook_file_change_reaches_the_bus() {
    let (_dir, port) = common::start_bus().await;
    let state = tempfile::tempdir().unwrap();
    let file = state.path().join("s.json");
    let mut a = InProcessAgent::start_with_status_file(
        format!("ws://127.0.0.1:{port}/ws"),
        "caas",
        file.clone(),
    );
    handshake(&mut a).await;
    assert!(common::wait_until(|| common::agent_is_online(port, "caas")).await);
    let now = claude_bus::store::now_ms();
    claude_bus::agent::status::write(
        &file,
        &claude_bus::agent::status::HookState {
            state: claude_bus::proto::AgentState::BlockedOnHuman,
            changed_at_ms: now,
            heartbeat_at_ms: now,
            reason: Some("permission_prompt".into()),
            message: None,
            pending_tool: None,
        },
    )
    .unwrap();
    assert!(
        common::wait_until(|| async {
            status_of(port, "caas").await["state"] == "blocked_on_human"
        })
        .await,
        "the hook file's state never reached the bus"
    );
    assert_eq!(status_of(port, "caas").await["reason"], "permission_prompt");
}

#[tokio::test]
async fn a_state_file_left_by_an_earlier_process_is_ignored() {
    // The file is keyed by the Claude Code pid, and pids are reused. A file whose
    // heartbeat is far older than the bridge was written by someone else.
    let (_dir, port) = common::start_bus().await;
    let state = tempfile::tempdir().unwrap();
    let file = state.path().join("s.json");
    let hour_ago = claude_bus::store::now_ms() - 3_600_000;
    let stale = claude_bus::agent::status::HookState {
        state: claude_bus::proto::AgentState::BlockedOnHuman,
        changed_at_ms: hour_ago,
        heartbeat_at_ms: hour_ago,
        reason: Some("permission_prompt".into()),
        message: None,
        pending_tool: None,
    };
    claude_bus::agent::status::write(&file, &stale).unwrap();
    let mut a = InProcessAgent::start_with_status_file(
        format!("ws://127.0.0.1:{port}/ws"),
        "caas",
        file.clone(),
    );
    handshake(&mut a).await;
    assert!(common::wait_until(|| common::agent_is_online(port, "caas")).await);
    // Several poll ticks: the stale file must never be published.
    tokio::time::sleep(std::time::Duration::from_millis(2_500)).await;
    assert_eq!(status_of(port, "caas").await["state"], "unknown");
    // Once a hook of this session rewrites it, it counts.
    let now = claude_bus::store::now_ms();
    claude_bus::agent::status::write(
        &file,
        &claude_bus::agent::status::HookState {
            state: claude_bus::proto::AgentState::Working,
            changed_at_ms: now,
            heartbeat_at_ms: now,
            reason: None,
            message: None,
            pending_tool: None,
        },
    )
    .unwrap();
    assert!(
        common::wait_until(|| async { status_of(port, "caas").await["state"] == "working" }).await,
        "a fresh write after the stale one never reached the bus"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn status_is_reestablished_after_a_bus_restart() {
    let data = tempfile::tempdir().unwrap();
    let dir = data.path().to_path_buf();
    let bus = tokio::task::spawn_blocking({
        let dir = dir.clone();
        move || common::IsolatedBus::start(dir, 0)
    })
    .await
    .unwrap();
    let port = bus.port;
    common::wait_until_bus_ready(port).await;

    let state = tempfile::tempdir().unwrap();
    let file = state.path().join("s.json");
    // Idle for an hour, but heartbeated by this session (a bridge ignores a file
    // whose heartbeat predates it: that file belongs to an earlier, pid-reusing
    // process).
    let now = claude_bus::store::now_ms();
    claude_bus::agent::status::write(
        &file,
        &claude_bus::agent::status::HookState {
            state: claude_bus::proto::AgentState::Idle,
            changed_at_ms: now - 3_600_000,
            heartbeat_at_ms: now,
            reason: None,
            message: None,
            pending_tool: None,
        },
    )
    .unwrap();
    let mut a =
        InProcessAgent::start_with_status_file(format!("ws://127.0.0.1:{port}/ws"), "caas", file);
    handshake(&mut a).await;
    assert!(
        common::wait_until(|| async { status_of(port, "caas").await["state"] == "idle" }).await,
        "the initial status never reached the first bus"
    );

    // Restart: a new process with the same data dir and the same port, and no memory.
    tokio::task::spawn_blocking(move || drop(bus))
        .await
        .unwrap();
    let _bus2 = tokio::task::spawn_blocking(move || common::IsolatedBus::start(dir, port))
        .await
        .unwrap();
    common::wait_until_bus_ready(port).await;

    // No hook fires. The status must come back from the file, with its original age.
    assert!(
        common::wait_until_timeout(std::time::Duration::from_secs(15), || async {
            status_of(port, "caas").await["state"] == "idle"
        })
        .await,
        "the bridge did not re-establish its status after reconnecting"
    );
    let since = status_of(port, "caas").await["since"].as_i64().unwrap();
    assert!(
        claude_bus::store::now_ms() - since >= 3_500_000,
        "the age was lost; since = {since}"
    );
}

#[tokio::test]
async fn a_renamed_session_reports_status_under_its_effective_name() {
    let (_dir, port) = common::start_bus().await;
    // Holds "caas". An in-process agent rather than `common::connect`, so both share
    // this machine's hostname: a same-host collision is what suffixes `#2` (a
    // different host would qualify to `caas@host` instead).
    let mut first = InProcessAgent::start(format!("ws://127.0.0.1:{port}/ws"), "caas");
    handshake(&mut first).await;
    assert!(common::wait_until(|| common::agent_is_online(port, "caas")).await);
    let mut a = InProcessAgent::start(format!("ws://127.0.0.1:{port}/ws"), "caas");
    handshake(&mut a).await;
    assert!(common::wait_until(|| common::agent_is_online(port, "caas#2")).await);
    call_tool(&mut a, 7, "status", serde_json::json!({"text": "mine"})).await;
    assert!(
        common::wait_until(|| async { status_of(port, "caas#2").await["text"] == "mine" }).await,
        "the renamed session's status never reached caas#2"
    );
    // The holder registered with its own (empty) status, so `caas` reads `unknown`
    // with no text; caas#2's text must not have landed on it.
    let original = status_of(port, "caas").await;
    assert!(
        original["text"].is_null() && original["state"] == "unknown",
        "the original caas must be untouched: {original}"
    );
}

#[tokio::test]
async fn an_old_bus_refusing_status_does_not_break_the_agent() {
    // A minimal fake "old bus": answers Registered, refuses `status` as an unparseable
    // command (exactly what the real old bus does), and answers one `send` normally.
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let saw_status = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let saw = saw_status.clone();
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        while let Some(Ok(msg)) = ws.next().await {
            let Message::Text(t) = msg else { continue };
            let v: serde_json::Value = serde_json::from_str(&t).unwrap();
            let reply = match v["type"].as_str() {
                Some("register") => serde_json::json!({"type":"registered","name":"caas"}),
                Some("status") => {
                    saw.store(true, Ordering::SeqCst);
                    serde_json::json!({"type":"error","req_id":null,
                        "message":"unparseable command: unknown variant `status`"})
                }
                Some("send") => serde_json::json!({"type":"reply","req_id":v["req_id"],
                    "result":{"kind":"sent","room":"dm:b|caas","msg_id":1,
                              "delivered_to":["b"],"queued_for":[]}}),
                _ => continue,
            };
            ws.send(Message::text(reply.to_string())).await.unwrap();
        }
    });
    let mut a = InProcessAgent::start(format!("ws://127.0.0.1:{port}/ws"), "caas");
    handshake(&mut a).await;
    call_tool(&mut a, 7, "status", serde_json::json!({"text": "x"})).await;
    assert!(
        common::wait_until(|| async { saw_status.load(Ordering::SeqCst) }).await,
        "the status frame never reached the fake old bus"
    );
    let r = call_tool(
        &mut a,
        8,
        "send",
        serde_json::json!({"to": "b", "text": "hi", "done": false}),
    )
    .await;
    assert!(r.contains("delivered to b"), "{r}");
}

/// A TCP forwarder in front of the bus that can sever every live connection and
/// refuse new ones, so a test can force the agent to reconnect while the bus keeps
/// running (and so keeps its in-memory status).
struct CuttableProxy {
    port: u16,
    open: std::sync::Arc<std::sync::atomic::AtomicBool>,
    conns: std::sync::Arc<std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>,
}

impl CuttableProxy {
    async fn start(bus_port: u16) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let open = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let conns: std::sync::Arc<std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>> =
            Default::default();
        let (o, c) = (open.clone(), conns.clone());
        tokio::spawn(async move {
            loop {
                let Ok((mut client, _)) = listener.accept().await else {
                    return;
                };
                if !o.load(Ordering::SeqCst) {
                    continue; // dropped: the agent's connect fails and it backs off
                }
                let task = tokio::spawn(async move {
                    let Ok(mut upstream) =
                        tokio::net::TcpStream::connect(("127.0.0.1", bus_port)).await
                    else {
                        return;
                    };
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                });
                c.lock().unwrap().push(task);
            }
        });
        Self { port, open, conns }
    }

    /// Kill every forwarded connection and refuse new ones until `reopen`.
    fn cut(&self) {
        self.open.store(false, Ordering::SeqCst);
        for t in self.conns.lock().unwrap().drain(..) {
            t.abort();
        }
    }

    fn reopen(&self) {
        self.open.store(true, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn text_cleared_while_disconnected_is_cleared_on_the_bus_after_reconnect() {
    // The bus keeps a status across a disconnect ("offline, was ..."), and each
    // frame replaces the whole status. So a reconnect must always send one, even
    // when the status is now empty, or the bus keeps the stale text forever.
    let (_dir, bus_port) = common::start_bus().await;
    let proxy = CuttableProxy::start(bus_port).await;
    let mut a = InProcessAgent::start(format!("ws://127.0.0.1:{}/ws", proxy.port), "caas");
    handshake(&mut a).await;
    assert!(common::wait_until(|| common::agent_is_online(bus_port, "caas")).await);
    call_tool(&mut a, 7, "status", serde_json::json!({"text": "X"})).await;
    assert!(
        common::wait_until(|| async { status_of(bus_port, "caas").await["text"] == "X" }).await,
        "the text never reached the bus"
    );

    proxy.cut();
    assert!(
        common::wait_until(|| async { !common::agent_is_online(bus_port, "caas").await }).await,
        "the bus never saw the agent go offline"
    );
    let reply = call_tool(&mut a, 8, "status", serde_json::json!({"text": ""})).await;
    assert_eq!(reply, "status text cleared");
    assert_eq!(
        status_of(bus_port, "caas").await["text"],
        "X",
        "precondition: the bus keeps the stale text while the agent is away"
    );
    proxy.reopen();

    assert!(
        common::wait_until_timeout(std::time::Duration::from_secs(15), || {
            common::agent_is_online(bus_port, "caas")
        })
        .await,
        "the agent never reconnected"
    );
    assert!(
        common::wait_until(|| async {
            let s = status_of(bus_port, "caas").await;
            s["text"].is_null() && s["state"] == "unknown"
        })
        .await,
        "the stale text survived the reconnect: {}",
        status_of(bus_port, "caas").await
    );
}

#[tokio::test]
async fn a_new_session_does_not_inherit_a_dead_sessions_blocked_state() {
    // A session that died blocked on its human leaves that status on the bus. A new
    // session under the same name, with no hooks yet, must not read as "needs you".
    let (_dir, port) = common::start_bus().await;
    let mut old = connect(port, "caas").await;
    next_event(&mut old).await; // Registered
    send(
        &mut old,
        &ToBus::Status {
            state: claude_bus::proto::AgentState::BlockedOnHuman,
            state_age_ms: Some(0),
            heartbeat_age_ms: Some(0),
            reason: Some("permission_prompt".into()),
            message: None,
            text: None,
            text_age_ms: None,
            waiting_on: None,
        },
    )
    .await;
    assert!(
        common::wait_until(|| async {
            status_of(port, "caas").await["state"] == "blocked_on_human"
        })
        .await
    );
    drop(old);
    assert!(
        common::wait_until(|| async { !common::agent_is_online(port, "caas").await }).await,
        "the old session never went offline"
    );

    let mut a = InProcessAgent::start(format!("ws://127.0.0.1:{port}/ws"), "caas");
    handshake(&mut a).await;
    assert!(common::wait_until(|| common::agent_is_online(port, "caas")).await);
    assert!(
        common::wait_until(|| async { status_of(port, "caas").await["state"] == "unknown" }).await,
        "the new session inherited the dead one's status: {}",
        status_of(port, "caas").await
    );
}

async fn call_tool_raw(
    a: &mut InProcessAgent,
    id: u64,
    name: &str,
    args: serde_json::Value,
) -> serde_json::Value {
    a.send(serde_json::json!({
        "jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": { "name": name, "arguments": args }
    }))
    .await;
    for _ in 0..50 {
        let v = a.next_json().await;
        if v["id"] == id {
            return v["result"].clone();
        }
    }
    panic!("no tool result for id {id}");
}

fn png_bytes(len: usize) -> Vec<u8> {
    let mut v = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    v.resize(len, 7);
    v
}

/// Stores `bytes` in room "shots" under `key` through the agent's own `put_file`.
async fn put_via_tool(
    a: &mut InProcessAgent,
    id: u64,
    key: &str,
    bytes: &[u8],
    content_type: Option<&str>,
) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(key);
    std::fs::write(&path, bytes).unwrap();
    let mut args = serde_json::json!({ "room": "shots", "key": key, "path": path });
    if let Some(ct) = content_type {
        args["content_type"] = serde_json::json!(ct);
    }
    let text = call_tool(a, id, "put_file", args).await;
    assert!(text.starts_with("stored"), "{text}");
}

async fn file_agent() -> (tempfile::TempDir, InProcessAgent) {
    let (dir, port) = common::start_bus().await;
    let mut a = InProcessAgent::start(format!("ws://127.0.0.1:{port}/ws"), "viewer");
    initialize(&mut a).await;
    a.send(serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .await;
    wait_until_online(port, "viewer").await;
    (dir, a)
}

fn image_block(result: &serde_json::Value) -> Option<serde_json::Value> {
    result["content"]
        .as_array()?
        .iter()
        .find(|c| c["type"] == "image")
        .cloned()
}

#[tokio::test]
async fn get_file_returns_an_image_the_model_can_see() {
    use base64::Engine;
    let (_dir, mut a) = file_agent().await;
    let png = png_bytes(2_000);
    put_via_tool(&mut a, 70, "shot.png", &png, Some("image/png")).await;
    let r = call_tool_raw(
        &mut a,
        71,
        "get_file",
        serde_json::json!({ "room": "shots", "key": "shot.png" }),
    )
    .await;
    let img = image_block(&r).unwrap_or_else(|| panic!("no image block: {r}"));
    assert_eq!(img["mimeType"], "image/png");
    assert_eq!(
        img["data"],
        base64::engine::general_purpose::STANDARD.encode(&png),
        "the image data must be the stored bytes"
    );
}

#[tokio::test]
async fn an_image_stored_without_a_content_type_is_recognized_by_its_bytes() {
    let (_dir, mut a) = file_agent().await;
    put_via_tool(&mut a, 72, "untyped", &png_bytes(500), None).await;
    let r = call_tool_raw(
        &mut a,
        73,
        "get_file",
        serde_json::json!({ "room": "shots", "key": "untyped" }),
    )
    .await;
    let img = image_block(&r).unwrap_or_else(|| panic!("no image block: {r}"));
    assert_eq!(img["mimeType"], "image/png");
}

#[tokio::test]
async fn non_image_binary_still_comes_back_as_a_size_note() {
    let (_dir, mut a) = file_agent().await;
    put_via_tool(&mut a, 74, "blob.bin", &[0xFF, 0x00, 0xFE, 0x01], None).await;
    let r = call_tool_raw(
        &mut a,
        75,
        "get_file",
        serde_json::json!({ "room": "shots", "key": "blob.bin" }),
    )
    .await;
    assert!(image_block(&r).is_none(), "{r}");
    assert!(
        r["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("binary data"),
        "{r}"
    );
}

#[tokio::test]
async fn an_image_too_large_to_show_inline_says_so_instead() {
    let (_dir, mut a) = file_agent().await;
    put_via_tool(
        &mut a,
        76,
        "huge.png",
        &png_bytes(4 * 1024 * 1024),
        Some("image/png"),
    )
    .await;
    let r = call_tool_raw(
        &mut a,
        77,
        "get_file",
        serde_json::json!({ "room": "shots", "key": "huge.png" }),
    )
    .await;
    assert!(
        image_block(&r).is_none(),
        "an oversized image must not be inlined: {r}"
    );
    let text = r["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("too large to show"), "{text}");
}

#[tokio::test]
async fn files_travel_both_ways_through_the_agent_tools() {
    use claude_bus::proto::{FromBus, Target, ToBus};
    let (_dir, port) = common::start_bus().await;
    let mut peer = common::connect(port, "peer").await;
    common::next_event(&mut peer).await; // Registered

    let mut a = InProcessAgent::start(format!("ws://127.0.0.1:{port}/ws"), "me");
    initialize(&mut a).await;
    a.send(serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .await;
    wait_until_online(port, "me").await;

    // Outbound: put_file into the DM room, then attach it.
    call_tool(
        &mut a,
        10,
        "put_file",
        serde_json::json!({ "room": "dm:me|peer", "key": "mock.txt", "content": "hi" }),
    )
    .await;
    let text = call_tool(
        &mut a,
        11,
        "send",
        serde_json::json!({ "to": "peer", "text": "see attached", "done": false, "files": ["mock.txt"] }),
    )
    .await;
    assert!(text.contains("attached: mock.txt"), "{text}");
    match common::next_message(&mut peer).await {
        FromBus::Message { files, .. } => assert_eq!(files[0].key, "mock.txt"),
        other => panic!("expected Message, got {other:?}"),
    }

    // A bad key comes back as a tool error naming it.
    let text = call_tool(
        &mut a,
        12,
        "send",
        serde_json::json!({ "to": "peer", "text": "x", "done": false, "files": ["nope.txt"] }),
    )
    .await;
    assert!(text.contains("nope.txt"), "{text}");

    // Inbound: the channel notification names the attached keys.
    common::send(
        &mut peer,
        &ToBus::Send {
            req_id: 1,
            target: Target::Agent { name: "me".into() },
            text: "and back".into(),
            done: true,
            files: vec!["mock.txt".into()],
        },
    )
    .await;
    let note = a.next_notification("notifications/claude/channel").await;
    assert_eq!(note["params"]["content"], "and back");
    assert_eq!(note["params"]["meta"]["files"], "mock.txt", "{note}");

    // History shows which messages carried files.
    let text = call_tool(
        &mut a,
        13,
        "history",
        serde_json::json!({ "room": "dm:me|peer" }),
    )
    .await;
    assert!(text.contains("[attached: mock.txt]"), "{text}");
}

#[tokio::test]
async fn the_send_tool_says_how_to_attach_a_file() {
    let mut a = InProcessAgent::start("ws://127.0.0.1:1/ws", "tester");
    initialize(&mut a).await;
    a.send(serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .await;
    a.send(serde_json::json!({
        "jsonrpc": "2.0", "id": 7, "method": "tools/list", "params": {}
    }))
    .await;
    let res = a.next_json().await;
    let tools = res["result"]["tools"].as_array().expect("tools");
    let tool = |n: &str| tools.iter().find(|t| t["name"] == n).unwrap().clone();
    let send = tool("send");
    let desc = send["description"].as_str().unwrap();
    assert!(
        desc.contains("`files`") && desc.contains("does not attach"),
        "send must say that only `files` attaches: {desc}"
    );
    assert_eq!(send["inputSchema"]["properties"]["files"]["type"], "array");
    let put = tool("put_file");
    assert!(
        put["description"].as_str().unwrap().contains("`files`"),
        "put_file must point at send's `files`"
    );
}

/// A bus that predates attachments: it registers the agent and answers every
/// `send` with a `Sent` reply that has no `files` field.
async fn bus_without_attachments(name: &str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let name = name.to_string();
    tokio::spawn(async move {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        let (mut sink, mut stream) = ws.split();
        let _ = stream.next().await; // Register
        let registered = FromBus::Registered {
            name,
            relayer: false,
        };
        let _ = sink
            .send(Message::text(serde_json::to_string(&registered).unwrap()))
            .await;
        while let Some(Ok(frame)) = stream.next().await {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(frame.to_text().unwrap_or(""))
            else {
                continue;
            };
            if v["type"] != "send" {
                continue;
            }
            let mut reply = serde_json::to_value(FromBus::Reply {
                req_id: v["req_id"].as_u64().unwrap(),
                result: claude_bus::proto::ReplyResult::Sent {
                    room: "dm:me|peer".into(),
                    msg_id: 1,
                    delivered_to: vec!["peer".into()],
                    queued_for: vec![],
                    files: vec![],
                },
            })
            .unwrap();
            reply["result"].as_object_mut().unwrap().remove("files");
            let _ = sink.send(Message::text(reply.to_string())).await;
        }
    });
    port
}

#[tokio::test]
async fn an_old_bus_that_drops_files_is_reported_not_hidden() {
    let port = bus_without_attachments("me").await;
    let mut a = InProcessAgent::start(format!("ws://127.0.0.1:{port}/ws"), "me");
    initialize(&mut a).await;
    a.send(serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .await;
    let text = call_tool(
        &mut a,
        10,
        "send",
        serde_json::json!({ "to": "peer", "text": "see", "done": false, "files": ["x.png"] }),
    )
    .await;
    assert!(text.contains("NOT attached"), "{text}");
    assert!(!text.contains("attached: x.png"), "{text}");
}
