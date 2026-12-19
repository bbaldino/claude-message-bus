//! The bus server. Owns the registry, rooms, message log, and file store.
//! Knows nothing about MCP — it speaks only the `proto` wire types.

pub(crate) mod commands;
pub mod delivery;
pub mod participant;
pub mod registry;
pub mod rooms;
pub(crate) mod status;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Router, routing::get};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio::sync::mpsc;

use crate::proto::{FromBus, ReplyResult, RoomUnread, ToBus};
use crate::store::Store;
use delivery::Guards;
use participant::{Leases, ParticipantConfig};
use registry::Registry;

/// How often the bus pings each connected client, and how long it waits for
/// a pong before deciding the peer is gone.
///
/// Nothing on either side sent a `Ping` before this fix, so a peer whose
/// host vanished hard (lid closed, cable pulled, NAT black-holing) stayed
/// "online" — and kept being reported as `delivered` — until TCP itself
/// noticed, which is minutes away by default and can be indefinite behind a
/// black-holing NAT. This is what closes that gap.
///
/// `ping_interval` = 30s / `pong_timeout` = 90s (3 missed pings) for the
/// production default: frequent enough that a vanished peer is caught well
/// within a human's patience for "is this thing on", generous enough
/// (3 full cycles, not 1) that a busy-but-alive agent — one whose task is
/// momentarily starving the executor that would otherwise answer a ping —
/// is never mistaken for a dead one. `tokio-tungstenite` (both the axum
/// server side and the `tokio-tungstenite` client side used by
/// `agent::bridge` and `tail`) answers `Ping` with `Pong` automatically as
/// long as something keeps polling the stream, which both clients already
/// do in their main read loops — no client-side change was needed for pongs
/// to happen.
///
/// The timeout is only *re-checked* once per `ping_interval` (see
/// `timeout_ticker` in `connection`), not the instant `pong_timeout`
/// elapses, so the worst-case time to detect a vanished peer is
/// `pong_timeout + ping_interval` — up to ~120s at the production default,
/// not 90s.
#[derive(Clone, Copy)]
pub struct Keepalive {
    pub ping_interval: Duration,
    pub pong_timeout: Duration,
}

impl Default for Keepalive {
    fn default() -> Self {
        Self {
            ping_interval: Duration::from_secs(30),
            pong_timeout: Duration::from_secs(90),
        }
    }
}

impl Keepalive {
    pub fn new(ping_interval: Duration, pong_timeout: Duration) -> Self {
        Self {
            ping_interval,
            pong_timeout,
        }
    }
}

/// Capacity of a connection's *control* channel — the queue for replies to
/// this connection's own commands (`Reply`, `Error`, `Registered`, `Unread`,
/// `Paused`), as opposed to `registry::CHANNEL_CAPACITY`, which bounds the
/// *routing* channel other connections fan messages into via
/// `Registry::send_to`.
///
/// These used to be the same channel. That let pressure on an agent as a
/// *recipient* (other agents' room fan-out filling its routing queue) starve
/// replies to that same agent's own outstanding requests as a *sender* —
/// the tool call would then time out after 10s and misreport the bus as
/// unreachable, exactly the lie the delivered/queued split exists to
/// prevent. Splitting the two channels means routing pressure can never
/// drop a reply.
///
/// Control traffic is strictly request/response: in the steady state there
/// is at most one outstanding reply per in-flight command, plus at most two
/// events for a single `Send` that trips the pause guard (`Paused` then its
/// resolving `Error`, sent back to back with nothing draining between
/// them). 16 comfortably covers Register + Registered, the single coalesced
/// reconnect `Unread` summary (see `send_unread_summaries` — one event for
/// the whole connection, not one per room), plus several commands pipelined
/// ahead of their replies, without ever growing unbounded — control traffic
/// originates from this connection's own actions, so it can't be driven
/// past that by another agent the way the routing queue can.
const CONTROL_CHANNEL_CAPACITY: usize = 16;

/// Agents whose sends are stamped as carrying the human's authority.
///
/// The hub case: the human types in one agent's terminal, so that agent's `send` is
/// agent-origin and a worker would defer — the behavior this feature exists to fix.
/// Naming it here rather than letting a sender claim relay status per message is the
/// point: no agent can opt itself in, and a confused relayer cannot opt others in.
///
/// Empty by default, so a bus nobody configured behaves exactly as it did before.
#[derive(Clone, Debug, Default)]
pub struct Relayers(std::collections::HashSet<String>);

impl Relayers {
    pub fn new(names: impl IntoIterator<Item = String>) -> Self {
        Self(names.into_iter().collect())
    }

    /// Matched against the connection's *effective* name — the one that appears as
    /// `from`. A second connection claiming a relayer's name while the real one is live
    /// is renamed by `Registry::attach` and so gets no authority, which fails closed.
    pub fn contains(&self, name: &str) -> bool {
        self.0.contains(name)
    }

    /// Names in the set, sorted for stable output. Exists so `serve` can log the
    /// resolved grant at startup without making the inner field public — a mistyped
    /// `--relayer` flag (e.g. the equals form) otherwise yields an empty set with
    /// nothing in the logs to show for it.
    pub fn names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.0.iter().map(String::as_str).collect();
        names.sort_unstable();
        names
    }
}

#[derive(Clone)]
pub(crate) struct App {
    pub(crate) store: Arc<Store>,
    pub(crate) registry: Registry,
    pub(crate) guards: Guards,
    pub(crate) keepalive: Keepalive,
    pub(crate) relayers: Relayers,
    pub(crate) participants: Leases,
    pub(crate) statuses: status::Statuses,
}

pub async fn serve(
    port: u16,
    data_dir: PathBuf,
    relayers: Relayers,
    participants: ParticipantConfig,
    exchange_cap: u32,
    exchange_window_ms: i64,
) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
    eprintln!("claude-bus listening on 0.0.0.0:{port}");
    // Auditable through `make bus-logs`: a mistyped `--relayer` (e.g. the equals form,
    // which this binary does not parse) yields an empty set with no error anywhere
    // else, and the only visible symptom would otherwise be "workers ignore the hub
    // again" — indistinguishable from a regression.
    let names = relayers.names();
    if names.is_empty() {
        eprintln!("relayers: (none)");
    } else {
        eprintln!("relayers: {}", names.join(", "));
    }
    // Logged for the same reason as the relayers: the running value is otherwise
    // invisible, and "rooms pause at the wrong count" has no other trace.
    eprintln!(
        "exchange cap: {exchange_cap} agent messages per {} min",
        exchange_window_ms / 60_000
    );
    serve_on_full(
        listener,
        data_dir,
        Guards::new(exchange_cap, delivery::DEFAULT_MIN_INTERVAL_MS)
            .with_window_ms(exchange_window_ms),
        Keepalive::default(),
        Registry::new(),
        relayers,
        participants,
    )
    .await
}

/// Split out so tests can bind port 0 and learn the assigned port.
pub async fn serve_on(listener: tokio::net::TcpListener, data_dir: PathBuf) -> anyhow::Result<()> {
    serve_on_with(listener, data_dir, Guards::default()).await
}

/// Guards are injected rather than read from configuration so tests can disable
/// the rate limit without the production path branching on a test-only signal.
pub async fn serve_on_with(
    listener: tokio::net::TcpListener,
    data_dir: PathBuf,
    guards: Guards,
) -> anyhow::Result<()> {
    serve_on_with_keepalive(listener, data_dir, guards, Keepalive::default()).await
}

/// Keepalive is injected the same way `Guards` is: production gets the real
/// 30s/90s cadence, tests get millisecond-scale intervals so the "a vanished
/// peer stops being reported as online" behavior is testable without
/// sleeping for the production timeout.
pub async fn serve_on_with_keepalive(
    listener: tokio::net::TcpListener,
    data_dir: PathBuf,
    guards: Guards,
    keepalive: Keepalive,
) -> anyhow::Result<()> {
    serve_on_full(
        listener,
        data_dir,
        guards,
        keepalive,
        Registry::new(),
        Relayers::default(),
        ParticipantConfig::default(),
    )
    .await
}

/// `Registry` is injected for the same reason `Guards` and `Keepalive` are:
/// it lets a test reach in and call `Registry::send_to` directly against a
/// connection the running bus has live, without needing to win a race over
/// the wire against the writer task that's draining it. That is what proves
/// a full *routing* queue (other connections' fan-out) can never starve the
/// same connection's own *control*-channel replies.
pub async fn serve_on_full(
    listener: tokio::net::TcpListener,
    data_dir: PathBuf,
    guards: Guards,
    keepalive: Keepalive,
    registry: Registry,
    relayers: Relayers,
    participants: ParticipantConfig,
) -> anyhow::Result<()> {
    let store = Store::open(&data_dir).await?;
    // A bus that is only now starting has no live connections, so any row left claiming
    // `online` is a ghost from a process that died without running its teardown.
    // Reconcile before serving rather than letting the stale rows be read as truth.
    store.mark_all_offline().await?;
    // The same reconciliation, for pauses. `Guards` keeps its exchange counters in
    // memory, so this process starts with nothing paused, while every `room_paused`
    // row it inherits is still the latest word in the log — which is what
    // `Store::room_flag` derives the operator-facing `needs_you` from. Without this,
    // every room that was ever paused comes back flagged after a restart and nothing
    // a human does can clear it, because as far as the guards are concerned there is
    // no pause left to lift.
    for room in store.paused_rooms().await.unwrap_or_default() {
        if let Err(e) = store
            .append_event(
                "resumed",
                None,
                Some(&room),
                json!({ "via": "bus_restart" }),
            )
            .await
        {
            eprintln!("could not record the restart resume for {room}: {e}");
        }
    }
    let app = App {
        store: Arc::new(store),
        registry,
        guards,
        keepalive,
        relayers,
        participants: Leases::new(participants),
        statuses: status::Statuses::default(),
    };
    // Events reach observers through the store's broadcast channel, so every
    // append is fanned out regardless of which call site produced it.
    {
        // The registry, NOT the whole `App`. `App` holds the `Store`, and the
        // `Store` owns the broadcast sender this task is waiting on — so cloning
        // `App` here would mean the task keeps alive the very sender whose drop is
        // the only thing that can ever end it. `Closed` would be unreachable in
        // production (contradicting the comment below), and every bus would leak
        // this task plus an `App`, a `Store` and its `SqlitePool` for the life of
        // the process; the test suites start hundreds of buses in one process. The
        // task only ever touches `.registry`, which is `Clone` in its own right.
        let registry_for_events = app.registry.clone();
        let mut rx = app.store.subscribe_events();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(e) => {
                        let room = e.room.clone();
                        registry_for_events
                            .notify_event(
                                room.as_deref(),
                                FromBus::Event {
                                    id: e.id,
                                    kind: e.kind,
                                    agent: e.agent,
                                    room: e.room,
                                    detail: e.detail,
                                    created_at: e.created_at,
                                },
                            )
                            .await;
                    }
                    // `Lagged` and `Closed` are not the same failure and must
                    // not be handled identically — a bare `while let Ok(e) =
                    // rx.recv().await` treats a recoverable lag as a reason to
                    // exit forever, which silently stops relaying events to
                    // every observer for the rest of the process's life. Log
                    // and keep going on `Lagged` (dropping the missed tail is
                    // acceptable); only `Closed` — the store dropping its
                    // sender, i.e. shutdown — actually ends the relay.
                    // `event_relay_keep_going` isolates that decision so it
                    // can be unit-tested without a live channel; resist
                    // "simplifying" this back into a `while let`.
                    Err(e) => {
                        if let tokio::sync::broadcast::error::RecvError::Lagged(n) = &e {
                            eprintln!(
                                "event relay lagged; {n} events were not delivered to observers"
                            );
                        }
                        if !event_relay_keep_going(&e) {
                            break;
                        }
                    }
                }
            }
        });
    }

    // Sweep expired HTTP participant leases. An HTTP participant has no socket
    // whose close signals departure, so a lease that stops polling is how it goes
    // away — detached from the registry (so `send_to` starts reporting `queued`)
    // and recorded as disconnected, with the same registry-is-authority model the
    // WS teardown uses. Only a genuine expiry fires an event; renewals are silent,
    // so the console dot and the audit log don't flap on the poll cadence.
    {
        let registry = app.registry.clone();
        let store = app.store.clone();
        let leases = app.participants.clone();
        let ttl = leases.cfg().lease_ttl;
        tokio::spawn(async move {
            let mut tick = tokio::time::interval((ttl / 4).max(Duration::from_millis(25)));
            loop {
                tick.tick().await;
                for (_token, name) in leases.expired().await {
                    // Clear the persisted flag BEFORE leaving the registry, exactly
                    // as the websocket teardown does (see `connection`): the two
                    // must never disagree in the "online" direction, or
                    // `forget_agent`'s `online = 0` guard refuses a delete the
                    // registry has already approved — leaving an offline HTTP
                    // participant's row undeletable.
                    if let Err(e) = store.set_online(&name, false).await {
                        eprintln!("could not mark {name} offline on lease expiry: {e}");
                    }
                    registry.detach(&name).await;
                    registry
                        .notify_presence(FromBus::Presence {
                            name: name.clone(),
                            host: "http".into(),
                            online: false,
                            last_seen: crate::store::now_ms(),
                        })
                        .await;
                    let _ = store
                        .append_event(
                            "agent_disconnected",
                            Some(&name),
                            None,
                            json!({ "reason": "lease_expired" }),
                        )
                        .await;
                }
            }
        });
    }

    let router = Router::new()
        .route("/ws", get(upgrade))
        .route("/human-active", axum::routing::post(human_active))
        .merge(crate::web::routes())
        .with_state(app);
    axum::serve(listener, router).await?;
    Ok(())
}

#[derive(serde::Deserialize)]
struct HumanActiveQuery {
    agent: String,
}

/// Called by the optional UserPromptSubmit hook. The human typing is the only
/// accurate signal that a conversation is still supervised.
async fn human_active(
    State(app): State<App>,
    axum::extract::Query(q): axum::extract::Query<HumanActiveQuery>,
) -> &'static str {
    let rooms: Vec<String> = app
        .store
        .rooms()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.members.contains(&q.agent))
        .map(|r| r.name)
        .collect();
    // One `resumed` event per room this actually un-paused. This hook is the
    // *usual* way a pause clears — `contrib/human-active-hook.sh` is the standard
    // deployment documented in DEPLOY.md, and it fires on every prompt the operator
    // types — so a pause cleared here and never recorded left `Store::room_flag`
    // deriving "needs you" from a half-written log forever. `reset_all_for` returns
    // only the rooms that had genuinely hit the cap, so the ordinary case (the
    // operator typing in a room that was never paused) writes nothing at all.
    for room in app.guards.reset_all_for(&rooms).await {
        let _ = app
            .store
            .append_event(
                "resumed",
                Some(&q.agent),
                Some(&room),
                json!({ "via": "human_active" }),
            )
            .await;
    }
    "ok"
}

/// The same cross-origin guard the agent delete carries, applied to the
/// websocket handshake — see `web::origin_matches_host`, which this reuses so
/// the two paths cannot drift.
///
/// It matters here for a reason it did not before the web console existed. A
/// websocket handshake is not subject to CORS: any page a browser loads can open
/// one to any address it can reach, including `127.0.0.1`, and read and write the
/// stream. Once the console made a browser a first-class *writer* — registering
/// with `human: true` and sending — that turned "anything that can reach the
/// port" into "anything the operator's browser will load". A hostile page needs
/// no network route to this bus at all; it only needs the operator to visit it.
///
/// The asymmetry that makes this work: a browser is *required* to send `Origin`
/// on a websocket handshake, while a non-browser client does not send one at all.
/// So a request with **no** `Origin` is allowed — that is `claude-bus agent`,
/// `chat`, `tail`, and the test harness, all of which could already reach the
/// port directly, so refusing them would buy nothing and break every agent. A
/// request *with* an `Origin` is a browser, and it must be a page this bus
/// served.
fn origin_permitted(headers: &HeaderMap) -> bool {
    let get = |h: header::HeaderName| headers.get(h).and_then(|v| v.to_str().ok());
    match get(header::ORIGIN) {
        None => true,
        Some(origin) => {
            crate::web::origin_matches_host(origin, get(header::HOST).unwrap_or_default())
        }
    }
}

async fn upgrade(ws: WebSocketUpgrade, headers: HeaderMap, State(app): State<App>) -> Response {
    if !origin_permitted(&headers) {
        // 403 rather than a failed upgrade: the handshake is well-formed, and
        // the browser's `onerror` says nothing either way, so the status is for
        // whoever reads the logs.
        return (StatusCode::FORBIDDEN, "cross-origin websocket refused").into_response();
    }
    ws.on_upgrade(move |socket| connection(socket, app))
}

async fn connection(socket: WebSocket, app: App) {
    let (mut sink, mut stream) = socket.split();

    // Two separate queues, not one. `routing_tx` is what `Registry` hands
    // out to *other* connections via `send_to` — it carries fan-out
    // `Message` events addressed to this agent. `control_tx` is used only
    // by this connection's own read loop below, for replies to this
    // connection's own commands. Keeping them apart means a flood of
    // inbound routing traffic (this agent being a popular recipient) can
    // never fill the queue a reply to this agent's *own* request needs to
    // land in — see `CONTROL_CHANNEL_CAPACITY` for why that matters.
    let (routing_tx, mut routing_rx) = mpsc::channel::<FromBus>(registry::CHANNEL_CAPACITY);
    let (control_tx, mut control_rx) = mpsc::channel::<FromBus>(CONTROL_CHANNEL_CAPACITY);

    // The writer task owns the sink for the connection's whole lifetime, so
    // it — not the read loop below — is the one that actually emits `Ping`
    // frames on a timer, interleaved with real `FromBus` events drained from
    // both queues. Control traffic is preferred over routing traffic when
    // both are ready: a reply that unblocks a waiting tool call matters more
    // than another routed message, and briefly starving routing traffic is
    // harmless — `Registry::send_to`'s boolean already reports that
    // honestly as `queued`.
    let ping_interval = app.keepalive.ping_interval;
    let writer = tokio::spawn(async move {
        let mut ping_ticker = tokio::time::interval(ping_interval);
        ping_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ping_ticker.tick().await; // the first tick fires immediately; skip it
        loop {
            // `ping_ticker` goes first in this `biased` order even though
            // it's the *least* important branch to service. Under `biased`,
            // an earlier arm being (usually) `Pending` is what lets later
            // arms run at all — polling the near-always-`Pending` timer
            // first costs nothing, whereas putting a channel first would
            // mean: on a connection with sustained fan-out and no idle gap,
            // `control_rx`/`routing_rx` are *always* ready, so the ticker
            // arm would never even get polled, its timer would never fire,
            // no `Ping` would ever go out, no `Pong` would ever come back,
            // and `timeout_ticker` in the read loop below would eventually
            // tear down a connection that was alive and merely busy. Control
            // is still preferred over routing whenever both have data —
            // that ordering is unaffected, since the timer arm is a no-op
            // the overwhelming majority of the time it's polled.
            let event = tokio::select! {
                biased;
                _ = ping_ticker.tick() => {
                    if sink.send(Message::Ping(Vec::new().into())).await.is_err() {
                        break;
                    }
                    continue;
                }
                event = control_rx.recv() => event,
                event = routing_rx.recv() => event,
            };
            let Some(event) = event else { break };
            let Ok(json) = serde_json::to_string(&event) else {
                continue;
            };
            if sink.send(Message::Text(json.into())).await.is_err() {
                break;
            }
        }
    });

    let mut me: Option<String> = None;
    // Set once, at Register, and read by the teardown (to decide whether room
    // membership was ephemeral) and by every send (to decide whether the guards
    // apply). A connection registers exactly once, so this never changes after.
    //
    // The initializer has to exist so the variable is definitely assigned on
    // every path, including a connection that never registers — the teardown
    // below only reads it when `me` is `Some`, which is exactly when it was
    // actually set.
    let mut is_human = false;
    // Set instead of `me` when this connection identified via `Observe`
    // rather than `Register`. The two are mutually exclusive for the
    // connection's whole lifetime — see the guards in the `Register` and
    // `Observe` handling below. Kept as an opaque `ObserverId`, not a name:
    // `handle_observer` never needs a display string, only the registry
    // token that `watch`/`notify_watchers` key off of.
    let mut observer: Option<registry::ObserverId> = None;

    // A peer that stops answering pings must not be allowed to keep the read
    // loop parked in `stream.next().await` forever — on a black-holed
    // connection that read may never return on its own, TCP alone can take
    // ~15 minutes to notice by default, and indefinitely behind a
    // black-holing NAT. `timeout_ticker` fires independently of whatever
    // `stream.next()` is doing, so the peer is judged solely on whether a
    // pong actually arrived, not on whether the socket happens to wake up.
    let mut last_pong = tokio::time::Instant::now();
    let mut timeout_ticker = tokio::time::interval(app.keepalive.ping_interval);
    timeout_ticker.tick().await; // skip the immediate first tick

    // Which of the two ways out of the loop below actually happened, for the
    // `agent_disconnected` event at teardown. Defaults to the ordinary case
    // (the socket closing); the keepalive-timeout branch overwrites it right
    // before its own `break` so a ghost agent (one whose socket vanished
    // without closing) is distinguishable in the log from a clean hangup.
    let mut disconnect_reason: &'static str = "socket_closed";

    loop {
        tokio::select! {
            incoming = stream.next() => {
                let Some(Ok(msg)) = incoming else { break };
                let text = match msg {
                    Message::Pong(_) => {
                        last_pong = tokio::time::Instant::now();
                        continue;
                    }
                    Message::Text(text) => text,
                    _ => continue,
                };

                let cmd: ToBus = match serde_json::from_str(&text) {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = control_tx.try_send(FromBus::Error {
                            req_id: None,
                            message: format!("unparseable command: {e}"),
                        });
                        continue;
                    }
                };

                if let ToBus::Register {
                    name,
                    host,
                    cwd,
                    session_id,
                    human,
                    version,
                } = &cmd
                {
                    // A connection registers exactly once. Accepting a second
                    // Register would mint a fresh effective name via `attach` (e.g.
                    // `caas#2`) while leaving the original identity's connection
                    // entry in the registry untouched — that first name would never
                    // be detached, so it would stay "online" forever, silently
                    // swallowing anything addressed to it after this socket closes.
                    if let Some(existing) = &me {
                        let _ = control_tx.try_send(FromBus::Error {
                            req_id: None,
                            message: format!(
                                "already registered as {existing}; a connection may only register once"
                            ),
                        });
                        continue;
                    }
                    if observer.is_some() {
                        let _ = control_tx.try_send(FromBus::Error {
                            req_id: None,
                            message:
                                "already identified as an observer; a connection may only \
                                 identify once"
                                    .into(),
                        });
                        continue;
                    }

                    // `Registry` only ever needs the routing sender: it is
                    // what other connections use to fan messages in, never
                    // to answer this connection's own commands.
                    let effective = app.registry.attach(name, host, routing_tx.clone()).await;
                    is_human = *human;
                    let _ = app
                        .store
                        .upsert_agent(
                            &effective,
                            host,
                            cwd,
                            session_id.as_deref(),
                            is_human,
                            version.as_deref(),
                        )
                        .await;
                    let _ = app
                        .store
                        .append_event(
                            "agent_registered",
                            Some(&effective),
                            None,
                            json!({
                                "requested_name": name,
                                "effective_name": &effective,
                                "host": host,
                                "session_id": session_id,
                                "is_human": is_human,
                                "version": version,
                            }),
                        )
                        .await;
                    // Before `Registered`, so this can never wipe the status frame
                    // the new bridge sends once it sees `Registered`.
                    clear_status_on_register(&app, &effective).await;
                    me = Some(effective.clone());
                    let _ = control_tx.try_send(FromBus::Registered {
                        name: effective.clone(),
                        relayer: app.relayers.contains(&effective),
                    });
                    send_unread_summaries(&app, &effective, &control_tx).await;
                    app.registry
                        .notify_presence(FromBus::Presence {
                            name: effective.clone(),
                            host: host.clone(),
                            online: true,
                            last_seen: crate::store::now_ms(),
                        })
                        .await;
                    continue;
                }

                // A viewer is not a participant: `Observe` gives a connection
                // an identity for its lifetime (satisfying "register before
                // sending commands" below) without ever calling `Store` or
                // `Registry::attach` — no `agents` row, no name that could
                // collide with or consume a suffix meant for a real agent.
                // See `ObserverId` and `Registry::attach_observer`.
                if let ToBus::Observe { name } = &cmd {
                    if let Some(existing) = &me {
                        let _ = control_tx.try_send(FromBus::Error {
                            req_id: None,
                            message: format!(
                                "already registered as {existing}; a connection may only \
                                 identify once"
                            ),
                        });
                        continue;
                    }
                    if observer.is_some() {
                        let _ = control_tx.try_send(FromBus::Error {
                            req_id: None,
                            message:
                                "already identified as an observer; a connection may only \
                                 identify once"
                                    .into(),
                        });
                        continue;
                    }

                    let id = app.registry.attach_observer(routing_tx.clone()).await;
                    observer = Some(id);
                    eprintln!("observer connected: {name}");
                    let _ = control_tx.try_send(FromBus::Observing { name: name.clone() });
                    continue;
                }

                let Some(name) = me.clone() else {
                    if let Some(id) = observer {
                        handle_observer(&app, id, cmd, &control_tx).await;
                        continue;
                    }
                    let _ = control_tx.try_send(FromBus::Error {
                        req_id: None,
                        message: "register before sending commands".into(),
                    });
                    continue;
                };

                commands::handle(
                    &app,
                    &name,
                    cmd,
                    &control_tx,
                    commands::Authority {
                        human_present: is_human,
                        relayer: false,
                        relayed: false,
                    },
                )
                .await;
            }
            _ = timeout_ticker.tick() => {
                if last_pong.elapsed() > app.keepalive.pong_timeout {
                    if let Some(name) = &me {
                        eprintln!(
                            "keepalive timeout: no pong from {name} within {:?}, closing",
                            app.keepalive.pong_timeout
                        );
                    }
                    disconnect_reason = "keepalive_timeout";
                    break;
                }
            }
        }
    }

    if let Some(name) = me {
        // Clear the persisted flag BEFORE leaving the registry, so the two
        // never disagree in the dangerous direction. The registry is the
        // authority on liveness; if it dropped the name first, there would be a
        // window where it reads offline while `agents.online` still reads 1 —
        // and `forget_agent`'s `AND online = 0` guard would reject a delete the
        // registry had already approved, failing with a store error rather than
        // the honest "it is online" refusal. Ordered this way the window says
        // "still online", which is the answer that refuses cleanly.
        //
        // Logged rather than discarded: if this write fails the row keeps
        // claiming to be online, and that guard then makes the row permanently
        // undeletable — the one state this feature exists to clear.
        if let Err(e) = app.store.set_online(&name, false).await {
            eprintln!("could not mark {name} offline on disconnect: {e}");
        }
        // Read before `detach` drops the entry: the registry still knows this
        // connection's host here, and an offline push carrying an empty host is a
        // field that is sometimes a lie — which every consumer would then have to
        // write defensive code around.
        let host = app.registry.host_of(&name).await.unwrap_or_default();
        app.registry.detach(&name).await;
        app.registry
            .notify_presence(FromBus::Presence {
                name: name.clone(),
                host,
                online: false,
                last_seen: crate::store::now_ms(),
            })
            .await;
        // A session that dies while blocked on the human is no longer blocked: close the
        // event the way a resolved prompt would, so the log never shows a wait that
        // stayed open forever. The status itself stays, so readers see "offline, was
        // blocked".
        if app.statuses.close_wait(&name).await {
            log_wait_closed(&app, &name, "disconnect").await;
        }
        if is_human {
            // Ephemeral by design — see `leave_all_rooms`.
            let _ = app.store.leave_all_rooms(&name).await;
        }
        let _ = app
            .store
            .append_event(
                "agent_disconnected",
                Some(&name),
                None,
                json!({ "reason": disconnect_reason }),
            )
            .await;
        eprintln!("disconnected: {name}");
    } else if let Some(id) = observer {
        // No `Store` state was ever created for an observer (see
        // `Registry::attach_observer`), so unlike an agent's teardown above
        // there is nothing to mark offline anywhere — dropping the in-memory
        // registry entry is the whole story. Nothing in `agents` or
        // `room_members` ever mentioned this connection to begin with.
        app.registry.detach_observer(id).await;
        eprintln!("observer disconnected");
    }
    writer.abort();
}

/// A name that registers starts with no status. Without this, an agent binary that
/// predates status (it never sends a frame) or an HTTP participant would inherit
/// whatever the name's previous holder left; a current bridge re-establishes its own
/// status right after `Registered`. A wait still open is closed in the log, so it
/// never reads as open forever.
pub(crate) async fn clear_status_on_register(app: &App, name: &str) {
    if app.statuses.remove(name).await {
        log_wait_closed(app, name, "reregister").await;
    }
}

/// The `entered: false` half of a `blocked_on_human` wait that ended for a reason
/// other than the hook (which logs its own, with a reason).
pub(crate) async fn log_wait_closed(app: &App, name: &str, via: &str) {
    let _ = app
        .store
        .append_event(
            "blocked_on_human",
            Some(name),
            None,
            json!({ "entered": false, "reason": null, "via": via }),
        )
        .await;
}

/// On reconnect an agent gets counts, never the backlog: replaying yesterday's
/// conversation into a fresh session wastes context and derails whatever the
/// human actually sat down to do.
async fn send_unread_summaries(app: &App, name: &str, control_tx: &registry::Sender) {
    let Ok(rooms) = app.store.rooms().await else {
        return;
    };
    // One event for the whole connection, not one per room: an agent that
    // belongs to many rooms with unread messages must not be able to
    // exhaust its own control-plane queue at Register time just by having
    // joined a lot of rooms — the exact defect this round fixed, via a
    // different trigger. See `RoomUnread` / `FromBus::Unread`.
    let mut unread = Vec::new();
    for room in rooms {
        if !room.members.iter().any(|m| m == name) {
            continue;
        }
        if let Ok(count) = app.store.unread_count(&room.name, name).await
            && count > 0
        {
            unread.push(RoomUnread {
                room: room.name.clone(),
                count,
            });
        }
    }
    if !unread.is_empty() {
        let _ = control_tx.try_send(FromBus::Unread { rooms: unread });
    }
}

/// The observer counterpart to `handle`. Deliberately a much smaller surface:
/// an observer may watch rooms and read (`History`, `ListRooms`) but cannot
/// join, send, or do anything else that would create or imply membership —
/// see the module doc on `Observe`/`Watch` for why. Every other `ToBus`
/// variant is rejected here rather than silently accepted and ignored, so a
/// future new command doesn't accidentally become observer-usable just by
/// falling through.
async fn handle_observer(
    app: &App,
    id: registry::ObserverId,
    cmd: ToBus,
    control_tx: &registry::Sender,
) {
    match cmd {
        ToBus::Watch { req_id, room } => {
            app.registry.watch(id, &room).await;
            let _ = control_tx.try_send(FromBus::Reply {
                req_id,
                result: ReplyResult::Watching { room },
            });
        }

        ToBus::Unwatch { req_id, room } => {
            app.registry.unwatch(id, &room).await;
            let _ = control_tx.try_send(FromBus::Reply {
                req_id,
                result: ReplyResult::Watching { room },
            });
        }

        ToBus::History {
            req_id,
            room,
            limit,
        } => {
            // An observer has no cursor of its own — `reply_history`
            // deliberately never moves one, so the returned max id is
            // discarded here rather than fed to `set_cursor` the way the
            // registered-agent `ToBus::History` arm in `commands::handle`
            // does.
            let _ = commands::reply_history(app, control_tx, req_id, &room, limit).await;
        }

        ToBus::ListRooms { req_id } => commands::reply_list_rooms(app, control_tx, req_id).await,

        ToBus::ListAgents { req_id } => commands::reply_list_agents(app, control_tx, req_id).await,

        ToBus::WatchPresence { req_id } => {
            app.registry.watch_presence(id).await;
            let _ = control_tx.try_send(FromBus::Reply {
                req_id,
                result: ReplyResult::Watching {
                    room: "<presence>".to_string(),
                },
            });
        }

        ToBus::WatchEvents { req_id, room } => {
            app.registry.watch_events(id, room.clone()).await;
            let _ = control_tx.try_send(FromBus::Reply {
                req_id,
                result: ReplyResult::Watching {
                    room: room.unwrap_or_else(|| "<all>".to_string()),
                },
            });
        }

        other => {
            let _ = control_tx.try_send(FromBus::Error {
                req_id: req_id_of(&other),
                message: "observers may only watch, list_rooms, list_agents, or history — a \
                          viewer is not a participant"
                    .into(),
            });
        }
    }
}

/// Best-effort `req_id` extraction for commands an observer is not allowed to
/// issue, purely so the rejection in `handle_observer` can still correlate
/// back to the caller's request where the variant carries one.
fn req_id_of(cmd: &ToBus) -> Option<u64> {
    match cmd {
        ToBus::Join { req_id, .. }
        | ToBus::Send { req_id, .. }
        | ToBus::History { req_id, .. }
        | ToBus::ListRooms { req_id }
        | ToBus::ListAgents { req_id }
        | ToBus::PutFile { req_id, .. }
        | ToBus::GetFile { req_id, .. }
        | ToBus::ListFiles { req_id, .. }
        | ToBus::Resume { req_id, .. }
        | ToBus::Watch { req_id, .. }
        | ToBus::Unwatch { req_id, .. }
        | ToBus::WatchPresence { req_id }
        | ToBus::WatchEvents { req_id, .. } => Some(*req_id),
        ToBus::Register { .. }
        | ToBus::Observe { .. }
        | ToBus::Ack { .. }
        | ToBus::Status { .. } => None,
    }
}

/// Whether the event relay task (spawned in `serve_on_full`) should keep
/// running after `rx.recv()` on the store's broadcast channel returns `err`.
///
/// `Lagged` is recoverable — the relay merely missed some events because it
/// fell behind the channel's capacity — and must return `true`. `Closed`
/// means the store dropped its sender (process shutdown) and must return
/// `false`. Pulled out as its own function so this decision is unit-testable
/// without standing up a live broadcast channel and actually forcing a lag.
fn event_relay_keep_going(err: &tokio::sync::broadcast::error::RecvError) -> bool {
    matches!(err, tokio::sync::broadcast::error::RecvError::Lagged(_))
}

#[cfg(test)]
mod event_relay_tests {
    use super::*;
    use tokio::sync::broadcast::error::RecvError;

    #[test]
    fn a_lag_is_recoverable_but_closed_stops_the_relay() {
        // This is the regression the fix targets: a bare `while let Ok(e) =
        // rx.recv().await` treats every `Err` the same way, so `Lagged` —
        // which just means some events were skipped, not that anything is
        // wrong — would silently and permanently stop the relay on its first
        // burst of traffic. Sabotage check: `matches!(err, _)` (always true)
        // would pass the first assertion here but fail the second.
        assert!(
            event_relay_keep_going(&RecvError::Lagged(5)),
            "a lag must not stop the relay — it must log and keep receiving"
        );
        assert!(
            !event_relay_keep_going(&RecvError::Closed),
            "a closed channel (store dropped, i.e. shutdown) must stop the relay"
        );
    }
}

#[cfg(test)]
mod origin_guard_tests {
    use super::*;

    fn headers(pairs: &[(header::HeaderName, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(k.clone(), v.parse().unwrap());
        }
        h
    }

    #[test]
    fn a_client_that_sends_no_origin_is_allowed() {
        // Every CLI client lands here: `agent`, `chat`, `tail`, and the test
        // harness. Non-browser websocket clients do not send `Origin`, and
        // refusing them would break every agent on the bus while buying
        // nothing — they could already reach the port directly.
        assert!(origin_permitted(&headers(&[(header::HOST, "nas:7777")])));
        assert!(origin_permitted(&HeaderMap::new()));
    }

    #[test]
    fn the_consoles_own_page_is_allowed() {
        assert!(origin_permitted(&headers(&[
            (header::ORIGIN, "http://nas:7777"),
            (header::HOST, "nas:7777"),
        ])));
    }

    #[test]
    fn a_page_from_somewhere_else_is_refused() {
        // The attack this guard exists for: a websocket handshake is not
        // subject to CORS, so any page the operator loads can open one to a
        // bus on 127.0.0.1 and send with human authority. A browser always
        // sends `Origin`, which is what makes it distinguishable here.
        assert!(!origin_permitted(&headers(&[
            (header::ORIGIN, "https://evil.example"),
            (header::HOST, "127.0.0.1:7777"),
        ])));
        assert!(!origin_permitted(&headers(&[
            (header::ORIGIN, "http://127.0.0.1:9999"),
            (header::HOST, "127.0.0.1:7777"),
        ])));
    }

    #[test]
    fn a_sandboxed_frames_null_origin_is_refused() {
        // `null` is what a sandboxed iframe sends. It is not an http(s) origin
        // and must never match, whatever the host happens to be.
        assert!(!origin_permitted(&headers(&[
            (header::ORIGIN, "null"),
            (header::HOST, "nas:7777"),
        ])));
    }
}
