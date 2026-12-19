//! HTTP participant endpoints, under `/api/participants`.
//!
//! A participant that can only make outbound HTTP requests (a WASM/`wasi:http`
//! plugin) joins here instead of over `/ws`: register to open a lease, long-poll
//! to receive, POST to send/resume. The heavy lifting is reused — sends go
//! through `bus::commands`, presence and delivered-vs-queued through `Registry`,
//! the guards through `Guards` — so this module is transport, not a second bus.
//!
//! Every endpoint carries the same-origin guard the WS handshake and the
//! hide/delete writes do: the bus binds `0.0.0.0` with no auth, so a
//! state-changing request a browser can forge must at least come from a page
//! this bus served. Non-browser callers (raven's bridge, curl) send no `Origin`
//! and are allowed, exactly as elsewhere.

use std::time::Duration;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};

use crate::bus::App;
use crate::bus::commands::{Authority, SendOutcome, do_send, store_file};
use crate::bus::participant::{LeaseHandle, RelayerDecision};
use crate::proto::Target;
use crate::store::MessageRow;

/// The lease behind an `X-Participant-Token`, renewing it, or `None` when the
/// header is missing or the token is unknown/expired.
pub(crate) async fn token_lease(app: &App, headers: &HeaderMap) -> Option<LeaseHandle> {
    let token = headers
        .get("x-participant-token")
        .and_then(|v| v.to_str().ok())?;
    app.participants.touch(token).await
}

/// No `Origin` (a non-browser client) is allowed; a browser `Origin` must name
/// this bus. Mirrors `bus::origin_permitted` and `web::api`'s delete guard.
pub(crate) fn origin_ok(headers: &HeaderMap) -> bool {
    let get = |k: &str| headers.get(k).and_then(|v| v.to_str().ok());
    match get("origin") {
        None => true,
        Some(origin) => crate::web::origin_matches_host(origin, get("host").unwrap_or_default()),
    }
}

#[derive(serde::Deserialize)]
pub(crate) struct RegisterRequest {
    name: String,
    /// `"human"` (full human proxy) or `"relayer"` (label only). Honored only
    /// with a valid secret; ignored otherwise. Absent defaults to `"relayer"`,
    /// preserving the original secret-proven behavior.
    #[serde(default)]
    mode: Option<String>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RegisterResponse {
    name: String,
    token: String,
    /// True when the lease carries full human semantics (cap-exempt, clears
    /// pauses). A caller that asked for `mode:"human"` should check this — a
    /// missing/invalid secret yields `false` here rather than a hard failure.
    human: bool,
    /// True when the lease carries the relayer label (authority, but still
    /// guard-bound).
    relayer: bool,
    lease_ttl_ms: u64,
}

/// `POST /api/participants` — open a lease.
///
/// A correct `X-Relayer-Secret` grants authority (session-level), shaped by
/// `mode`: `"human"` is a full human proxy (cap-exempt, clears pauses — for a
/// pure pipe forwarding a person's own words), `"relayer"` (the default) is the
/// label-only grant. A wrong secret is refused, not downgraded. A reserved name
/// may be claimed only by an authorized lease, and an existing holder of it is
/// detached first so the returned name is the bare reserved one, not a `#2`.
pub(crate) async fn register(
    State(app): State<App>,
    headers: HeaderMap,
    Json(body): Json<RegisterRequest>,
) -> Response {
    if !origin_ok(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let secret = headers
        .get("x-relayer-secret")
        .and_then(|v| v.to_str().ok());
    // `mode` is only consulted with a valid secret; without one the lease is a
    // plain bot regardless of what was asked, so raven can detect it didn't get
    // authority by reading `human`/`relayer` in the response.
    let (human_present, relayer) = match app.participants.decide_relayer(secret) {
        RelayerDecision::Plain => (false, false),
        RelayerDecision::Refused => return StatusCode::FORBIDDEN.into_response(),
        RelayerDecision::Relayer => match body.mode.as_deref() {
            None | Some("relayer") => (false, true),
            Some("human") => (true, false),
            Some(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    "mode must be \"human\" or \"relayer\"",
                )
                    .into_response();
            }
        },
    };
    let authorized = human_present || relayer;
    if app.participants.is_reserved(&body.name) && !authorized {
        return StatusCode::FORBIDDEN.into_response();
    }

    // Reserved + authorized: take over any existing holder so the bare reserved
    // name is kept rather than suffixed. `detach` drops the prior holder's routing
    // entry; `revoke_name` drops its lease too. Leaving that lease to lapse on its
    // own let the sweeper, which detaches by name, later detach *this* new holder.
    if app.participants.is_reserved(&body.name) {
        app.participants.revoke_name(&body.name).await;
        if app.registry.is_online(&body.name).await {
            app.registry.detach(&body.name).await;
        }
    }

    let already = app.registry.is_online(&body.name).await;
    let (tx, rx) = tokio::sync::mpsc::channel(crate::bus::registry::CHANNEL_CAPACITY);
    let name = app.registry.attach(&body.name, "http", tx).await;
    // A human proxy stores `is_human=true` so the console badges it as the person
    // it stands in for; a relayer/plain lease stays a bot in the roster.
    let _ = app
        .store
        .upsert_agent(&name, "http", "", None, human_present, None)
        .await;

    // Presence + the registration event fire only on a genuine online
    // transition, so a lease renewal (a fresh register for a name already live)
    // does not flap the console dot or spam the audit log.
    if !already {
        // Only on a genuine registration: a lease renewal is the same holder.
        crate::bus::clear_status_on_register(&app, &name).await;
        let _ = app
            .store
            .append_event(
                "agent_registered",
                Some(&name),
                None,
                serde_json::json!({
                    "requested_name": body.name,
                    "effective_name": &name,
                    "host": "http",
                    "transport": "http",
                    "is_human": human_present,
                }),
            )
            .await;
        app.registry
            .notify_presence(crate::proto::FromBus::Presence {
                name: name.clone(),
                host: "http".into(),
                online: true,
                last_seen: crate::store::now_ms(),
            })
            .await;
    }

    let token = app
        .participants
        .open(name.clone(), human_present, relayer, rx)
        .await;
    Json(RegisterResponse {
        name,
        token,
        human: human_present,
        relayer,
        lease_ttl_ms: app.participants.cfg().lease_ttl.as_millis() as u64,
    })
    .into_response()
}

#[derive(serde::Deserialize)]
pub(crate) struct SendRequest {
    target: Target,
    text: String,
    #[serde(default)]
    done: bool,
    /// Keys of files already in the target room to attach. See `ToBus::Send`.
    #[serde(default)]
    files: Vec<String>,
}

/// The wire form of `commands::SendOutcome`'s deliverable cases. camelCase
/// fields, discriminated by `outcome`. `UnknownAgent`/`Error` are not here —
/// they become a 422 with the message, not a normal outcome.
#[derive(serde::Serialize)]
#[serde(
    tag = "outcome",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub(crate) enum SendOutcomeDto {
    Sent {
        room: String,
        msg_id: i64,
        delivered_to: Vec<String>,
        queued_for: Vec<String>,
        files: Vec<String>,
    },
    RateLimited {
        retry_in_ms: i64,
    },
    Paused {
        room: String,
        count: u32,
        reason: String,
    },
}

/// `POST /api/participants/send` — send as this lease's identity.
///
/// Authority is the lease's (session-level): `human_present` is always false for
/// an HTTP participant, `relayer` is the lease's bit. So a relayer lease's
/// message is labeled with human authority but still runs the guards — hence it
/// can come back `paused`/`rate_limited` like anyone.
pub(crate) async fn send(
    State(app): State<App>,
    headers: HeaderMap,
    Json(body): Json<SendRequest>,
) -> Response {
    if !origin_ok(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(lease) = token_lease(&app, &headers).await else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let authority = Authority {
        human_present: lease.human_present,
        relayer: lease.relayer,
        relayed: lease.human_present,
    };
    match do_send(
        &app,
        &lease.name,
        body.target,
        body.text,
        body.done,
        body.files,
        authority,
    )
    .await
    {
        SendOutcome::Sent {
            room,
            msg_id,
            delivered_to,
            queued_for,
            files,
        } => Json(SendOutcomeDto::Sent {
            room,
            msg_id,
            delivered_to,
            queued_for,
            files,
        })
        .into_response(),
        SendOutcome::RateLimited { retry_in_ms } => {
            Json(SendOutcomeDto::RateLimited { retry_in_ms }).into_response()
        }
        SendOutcome::Paused {
            room,
            count,
            reason,
        } => Json(SendOutcomeDto::Paused {
            room,
            count,
            reason,
        })
        .into_response(),
        SendOutcome::UnknownAgent { message }
        | SendOutcome::BadAttachment { message }
        | SendOutcome::Error { message } => {
            (StatusCode::UNPROCESSABLE_ENTITY, message).into_response()
        }
    }
}

#[derive(serde::Deserialize)]
pub(crate) struct ReceiveQuery {
    after: Option<i64>,
    limit: Option<i64>,
    timeout: Option<u64>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MessageDto {
    id: i64,
    room: String,
    from: String,
    body: String,
    done: bool,
    human: bool,
    /// See `FromBus::Message::relayed`.
    relayed: bool,
    created_at: i64,
    /// Always present, empty when the message carries nothing, so a client can
    /// iterate it without a presence check.
    /// Fetch one's bytes with `GET /api/participants/files?room&key&sha256`.
    files: Vec<crate::web::api::MessageFile>,
}

impl From<MessageRow> for MessageDto {
    fn from(m: MessageRow) -> Self {
        Self {
            id: m.id,
            room: m.room,
            from: m.from_agent,
            body: m.body,
            done: m.done,
            human: m.human,
            relayed: m.relayed,
            created_at: m.created_at,
            files: m.files.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReceiveResponse {
    messages: Vec<MessageDto>,
    cursor: i64,
}

/// `GET /api/participants/receive` — long-poll for messages across every room
/// this lease is a member of.
///
/// `after` is both the wire cursor and the ack: before reading, every member
/// room's durable cursor is advanced to `after` (monotonic `MAX`), so a single
/// global offset fans onto the per-`(room, name)` cursors. The store is the
/// source of truth; the lease's mpsc is only the wakeup, drained after it fires
/// so a burst that overflowed it still gets caught up by the re-read.
pub(crate) async fn receive(
    State(app): State<App>,
    headers: HeaderMap,
    Query(q): Query<ReceiveQuery>,
) -> Response {
    if !origin_ok(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(lease) = token_lease(&app, &headers).await else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let after = q.after.unwrap_or(0);
    let limit = q.limit.unwrap_or(100).clamp(1, 1000);
    let timeout = Duration::from_secs(q.timeout.unwrap_or(30).clamp(1, 50));

    // The ack. Everything <= after was returned by an earlier poll (a contiguous
    // id-ordered prefix of the union), so advancing every member room to `after`
    // can't skip an unreturned message.
    for room in app
        .store
        .member_rooms(&lease.name)
        .await
        .unwrap_or_default()
    {
        let _ = app.store.set_cursor(&room, &lease.name, after).await;
    }

    let mut msgs = app
        .store
        .undelivered_for_participant(&lease.name, limit)
        .await
        .unwrap_or_default();

    if msgs.is_empty() {
        let mut rx = lease.rx.lock().await;
        if tokio::time::timeout(timeout, rx.recv()).await.is_ok() {
            // Drain the wakeup buffer; the store, not these frames, is what we
            // actually return, so their content doesn't matter — only that
            // something arrived.
            while rx.try_recv().is_ok() {}
            drop(rx);
            msgs = app
                .store
                .undelivered_for_participant(&lease.name, limit)
                .await
                .unwrap_or_default();
        }
    }

    let cursor = msgs.last().map(|m| m.id).unwrap_or(after);
    Json(ReceiveResponse {
        messages: msgs.into_iter().map(MessageDto::from).collect(),
        cursor,
    })
    .into_response()
}

#[derive(serde::Deserialize)]
pub(crate) struct ResumeRequest {
    room: String,
}

/// `POST /api/participants/resume` — clear a room's exchange-cap pause.
///
/// Relayer leases only: a plain (bot) lease gets 403. `ToBus::Resume` is ungated
/// over WS only because every WS agent has a human behind it to authorise
/// "continue"; an HTTP bot has none, so letting it resume would make the exchange
/// cap toothless. Resets only the exchange counter, not the per-agent rate limit.
pub(crate) async fn resume(
    State(app): State<App>,
    headers: HeaderMap,
    Json(body): Json<ResumeRequest>,
) -> Response {
    if !origin_ok(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(lease) = token_lease(&app, &headers).await else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    // Any authority-bearing lease may resume — a human proxy rarely needs to
    // (its own messages clear pauses), but a relayer does.
    if !(lease.relayer || lease.human_present) {
        return StatusCode::FORBIDDEN.into_response();
    }
    app.guards.reset(&body.room).await;
    let _ = app
        .store
        .append_event(
            "resumed",
            Some(&lease.name),
            Some(&body.room),
            serde_json::json!({ "via": "participant_resume" }),
        )
        .await;
    StatusCode::NO_CONTENT.into_response()
}

#[derive(serde::Deserialize)]
pub(crate) struct FileRequest {
    room: String,
    key: String,
    /// The file's bytes, base64 — the same encoding the websocket `PutFile` uses.
    content_b64: String,
    #[serde(default)]
    content_type: Option<String>,
}

#[derive(serde::Serialize)]
pub(crate) struct FileStoredDto {
    key: String,
    size: i64,
    sha256: String,
}

/// The request body limit for `store_file`: the store's blob cap as base64
/// (4/3 of it) plus room for the JSON around it. axum's default (2 MB) would
/// refuse an ordinary screenshot once encoded.
pub(crate) const UPLOAD_BODY_LIMIT: usize = crate::store::MAX_BLOB_BYTES / 3 * 4 + 1024 * 1024;

/// `POST /api/participants/files` — store a file in a room: the HTTP
/// counterpart of the `put_file` tool, so a participant like raven can share a
/// screenshot. Same lease and same-origin rules as `send`; the store, its 50 MB
/// cap and the `file_stored` audit event are shared with the websocket path.
pub(crate) async fn store_file_http(
    State(app): State<App>,
    headers: HeaderMap,
    Json(body): Json<FileRequest>,
) -> Response {
    if !origin_ok(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(lease) = token_lease(&app, &headers).await else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    use base64::Engine;
    let bytes = match base64::engine::general_purpose::STANDARD.decode(&body.content_b64) {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("content_b64 is not valid base64: {e}"),
            )
                .into_response();
        }
    };
    if bytes.len() > crate::store::MAX_BLOB_BYTES {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "file is {} bytes; the limit is {} bytes",
                bytes.len(),
                crate::store::MAX_BLOB_BYTES
            ),
        )
            .into_response();
    }
    match store_file(
        &app,
        &lease.name,
        &body.room,
        &body.key,
        &bytes,
        body.content_type.as_deref(),
    )
    .await
    {
        Ok(f) => Json(FileStoredDto {
            key: f.key,
            size: f.size,
            sha256: f.sha256,
        })
        .into_response(),
        Err(e) => {
            eprintln!("POST /api/participants/files could not store it: {e}");
            (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()
        }
    }
}

#[derive(serde::Deserialize)]
pub(crate) struct FetchFileQuery {
    room: String,
    key: String,
    sha256: Option<String>,
}

/// `GET /api/participants/files?room&key[&sha256]` — a room file's bytes, for
/// a participant that received an attachment. The HTTP counterpart of the
/// `get_file` tool.
///
/// Only rooms the lease is a member of (403 otherwise), since the attachments
/// it is for always arrive in its own rooms. This is scoping, not a security
/// boundary: sending to a room joins it, and any agent can already `get_file`.
/// `sha256`, when given, must still match: 409 means the key was overwritten
/// after the message that attached it was sent.
pub(crate) async fn fetch_file(
    State(app): State<App>,
    headers: HeaderMap,
    Query(q): Query<FetchFileQuery>,
) -> Response {
    if !origin_ok(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let Some(lease) = token_lease(&app, &headers).await else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    match app.store.member_rooms(&lease.name).await {
        Ok(rooms) if rooms.contains(&q.room) => {}
        Ok(_) => {
            return (StatusCode::FORBIDDEN, "not a member of that room").into_response();
        }
        Err(e) => {
            eprintln!("GET /api/participants/files could not read memberships: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    }
    let (row, bytes) = match app.store.get_file(&q.room, &q.key).await {
        Ok(Some(found)) => found,
        Ok(None) => return (StatusCode::NOT_FOUND, "no such file").into_response(),
        Err(e) => {
            eprintln!("GET /api/participants/files could not read it: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    if q.sha256.as_ref().is_some_and(|want| *want != row.sha256) {
        return (
            StatusCode::CONFLICT,
            "the file under that key has changed since it was attached",
        )
            .into_response();
    }
    // Whatever the uploader claimed, unvalidated on both upload paths. A value
    // that is not a legal header must not make the file unfetchable.
    let content_type = row
        .content_type
        .and_then(|ct| axum::http::HeaderValue::from_str(&ct).ok())
        .unwrap_or_else(|| axum::http::HeaderValue::from_static("application/octet-stream"));
    // The type is whatever the uploader claimed; nosniff keeps a browser from
    // second-guessing it into something executable.
    (
        [
            (axum::http::header::CONTENT_TYPE, content_type),
            (
                axum::http::header::X_CONTENT_TYPE_OPTIONS,
                axum::http::HeaderValue::from_static("nosniff"),
            ),
        ],
        bytes,
    )
        .into_response()
}
