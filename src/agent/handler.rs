//! The MCP surface Claude Code talks to. This is the only file that knows both
//! `rmcp` and our protocol; if the channels contract changes, it changes here.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use base64::Engine;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ContentBlock, Implementation, InitializeResult,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData as McpError, model::JsonObject};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc, oneshot};

use crate::agent::instructions;
use crate::proto::{FromBus, ReplyResult, ToBus};

pub type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<FromBus>>>>;

/// The single source of truth for the tool names this server exposes.
/// `list_tools` below is the other half of the contract — its tool literals
/// must match this list exactly, which `tests/agent_contract.rs` asserts.
/// `claude-bus init` derives its permission allowlist from this same const,
/// rather than hardcoding the ten names a third time, so adding a tool here
/// without wiring it into `list_tools` fails the suite instead of silently
/// stalling an unattended agent-to-agent exchange on a permission prompt.
pub const BUS_TOOL_NAMES: [&str; 10] = [
    "send",
    "history",
    "rooms",
    "agents",
    "join",
    "put_file",
    "get_file",
    "list_files",
    "resume",
    "status",
];

/// The largest image `get_file` returns inline. Claude accepts images up to
/// 5 MB once base64-encoded; 3.75 MB of raw bytes is the most that stays under
/// that after encoding. A larger image gets a size note instead.
pub const INLINE_IMAGE_CAP: usize = 3_750_000;

/// The image type of a stored file, if it is one the model can view: from the
/// stored content type when it names one, otherwise from the file's leading
/// bytes (an upload that gave no content type is still a picture).
pub fn image_mime(content_type: Option<&str>, bytes: &[u8]) -> Option<&'static str> {
    const VIEWABLE: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];
    if let Some(ct) = content_type {
        let ct = ct
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if let Some(m) = VIEWABLE.iter().find(|m| **m == ct) {
            return Some(m);
        }
    }
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

#[derive(Clone)]
pub struct Handler {
    pub name: String,
    pub to_bus: mpsc::UnboundedSender<ToBus>,
    pub pending: Pending,
    pub next_req: Arc<std::sync::atomic::AtomicU64>,
    /// The `status` tool writes its text here; the bridge sends it to the bus.
    pub status: crate::agent::status::StatusTx,
}

fn schema(v: Value) -> Arc<JsonObject> {
    Arc::new(v.as_object().cloned().expect("schema must be an object"))
}

impl Handler {
    /// Issue a request and wait for the bus's reply. This is what makes `send`
    /// able to report delivered-vs-queued instead of optimistically claiming
    /// success for a message that was only queued.
    async fn request<F>(&self, build: F) -> Result<ReplyResult, String>
    where
        F: FnOnce(u64) -> ToBus,
    {
        let req_id = self
            .next_req
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(req_id, tx);

        if self.to_bus.send(build(req_id)).is_err() {
            self.pending.lock().await.remove(&req_id);
            return Err("not connected to the bus".to_string());
        }

        match tokio::time::timeout(std::time::Duration::from_secs(10), rx).await {
            Ok(Ok(FromBus::Reply { result, .. })) => Ok(result),
            Ok(Ok(FromBus::Error { message, .. })) => Err(message),
            Ok(Ok(other)) => Err(format!("unexpected bus reply: {other:?}")),
            Ok(Err(_)) => Err("bus reply channel closed".to_string()),
            Err(_) => {
                self.pending.lock().await.remove(&req_id);
                Err("the bus did not reply within 10s; it may be unreachable".to_string())
            }
        }
    }
}

impl rmcp::ServerHandler for Handler {
    // InitializeResult and Implementation are #[non_exhaustive], so struct
    // literal syntax is unavailable outside rmcp and field assignment after
    // Default::default() is the only route. Clippy's lint assumes a literal was
    // possible; here it was not.
    #[allow(clippy::field_reassign_with_default)]
    fn get_info(&self) -> InitializeResult {
        // The presence of this key is what makes Claude Code register a
        // notification listener and treat this server as a channel.
        let mut experimental: BTreeMap<String, JsonObject> = BTreeMap::new();
        experimental.insert("claude/channel".to_string(), serde_json::Map::new());

        // rmcp model types are #[non_exhaustive]: build, do not struct-literal.
        let mut server_info = Implementation::from_build_env();
        server_info.name = "msgbus".into();
        server_info.version = env!("CARGO_PKG_VERSION").into();

        let mut info = InitializeResult::default();
        info.capabilities = ServerCapabilities::builder()
            .enable_experimental_with(experimental)
            .enable_tools()
            .build();
        info.server_info = server_info;
        info.instructions = Some(instructions::for_agent(&self.name));
        info
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult {
            tools: vec![
                Tool::new(
                    Cow::Borrowed("send"),
                    Cow::Borrowed(
                        "Send a message to another agent (to) or a room (room). Waits for \
                         the bus to confirm whether it was delivered or queued. To show \
                         someone a file (a screenshot, a mockup, a log), put_file it into \
                         the room this message goes to, then pass its key in `files`: only \
                         attached files reach the recipient as files, and a relay such as \
                         raven shows attached images to the human. Naming a file in `text` \
                         does not attach it.",
                    ),
                    schema(json!({
                        "type": "object",
                        "properties": {
                            "to": { "type": "string", "description": "Recipient agent name (direct message)" },
                            "room": { "type": "string", "description": "Room name (broadcast to members)" },
                            "text": { "type": "string", "description": "The message body" },
                            "done": { "type": "boolean", "description": "Required. true when the topic is settled and no reply is expected — a report, a confirmation, a thanks, an FYI. false only when you expect a reply — the next move is then the other side's." },
                            "files": { "type": "array", "items": { "type": "string" }, "description": "Keys of files to attach, already put_file'd into the room this message goes to (for `to`, the dm:<a>|<b> room, names sorted). At most 10." }
                        },
                        "required": ["text", "done"]
                    })),
                ),
                Tool::new(
                    Cow::Borrowed("history"),
                    Cow::Borrowed("Fetch recent messages from a room"),
                    schema(json!({
                        "type": "object",
                        "properties": {
                            "room": { "type": "string" },
                            "limit": { "type": "integer", "description": "Default 20" }
                        },
                        "required": ["room"]
                    })),
                ),
                Tool::new(
                    Cow::Borrowed("rooms"),
                    Cow::Borrowed("List rooms and their members"),
                    schema(json!({ "type": "object", "properties": {} })),
                ),
                Tool::new(
                    Cow::Borrowed("agents"),
                    Cow::Borrowed(
                        "List known agents, whether they are online, and the claude-bus \
                         version each reported at registration. Call this to find which \
                         sessions are running a version that differs from this bus's own \
                         (an `unknown` version is a binary that predates version reporting \
                         entirely) — those sessions need restarting to pick up the current \
                         binary. Also shows each agent's status (working, idle, blocked on \
                         human), with how long it has been in that state and any text it set.",
                    ),
                    schema(json!({ "type": "object", "properties": {} })),
                ),
                Tool::new(
                    Cow::Borrowed("join"),
                    Cow::Borrowed("Join a room, creating it if it does not exist"),
                    schema(json!({
                        "type": "object",
                        "properties": { "room": { "type": "string" } },
                        "required": ["room"]
                    })),
                ),
                Tool::new(
                    Cow::Borrowed("put_file"),
                    Cow::Borrowed(
                        "Store an artifact in a room. Provide exactly one of `content` \
                         (inline text) or `path` (read from local disk). Storing a file \
                         tells nobody: to show it to someone, also pass its key in send's \
                         `files`.",
                    ),
                    schema(json!({
                        "type": "object",
                        "properties": {
                            "room": { "type": "string" },
                            "key": { "type": "string", "description": "Name within the room, e.g. schema.json" },
                            "content": { "type": "string" },
                            "path": { "type": "string" },
                            "content_type": { "type": "string" }
                        },
                        "required": ["room", "key"]
                    })),
                ),
                Tool::new(
                    Cow::Borrowed("get_file"),
                    Cow::Borrowed(
                        "Retrieve an artifact's contents from a room. Text comes back as \
                         text; a PNG, JPEG, GIF or WebP image (up to 3.75 MB) comes back as \
                         an image you can see.",
                    ),
                    schema(json!({
                        "type": "object",
                        "properties": {
                            "room": { "type": "string" },
                            "key": { "type": "string" }
                        },
                        "required": ["room", "key"]
                    })),
                ),
                Tool::new(
                    Cow::Borrowed("list_files"),
                    Cow::Borrowed("List artifacts stored in a room"),
                    schema(json!({
                        "type": "object",
                        "properties": { "room": { "type": "string" } },
                        "required": ["room"]
                    })),
                ),
                Tool::new(
                    Cow::Borrowed("resume"),
                    Cow::Borrowed(
                        "Clear a room's exchange-cap pause. Only call this after your \
                         human has said to continue.",
                    ),
                    schema(json!({
                        "type": "object",
                        "properties": { "room": { "type": "string" } },
                        "required": ["room"]
                    })),
                ),
                Tool::new(
                    Cow::Borrowed("status"),
                    Cow::Borrowed(
                        "Set a short line saying what you are doing or just finished, e.g. \
                         \"voice-fit run 3/5\" or \"wrote anchor.verified.json\". Anyone on the \
                         bus can read it without messaging you, and it never counts toward the \
                         exchange cap. Whether you are working, idle, or waiting on your human \
                         is reported automatically; this adds the what. Pass an empty string \
                         to clear it.",
                    ),
                    schema(json!({
                        "type": "object",
                        "properties": {
                            "text": { "type": "string", "description": "At most 200 characters; longer is truncated" },
                            "waiting_on": { "type": "string", "description": "Reserved; not yet used" }
                        },
                        "required": ["text"]
                    })),
                ),
            ],
            ..Default::default()
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let args = request.arguments.unwrap_or_default();
        let s = |k: &str| args.get(k).and_then(Value::as_str).map(String::from);
        let text_of = |v: String| Ok(CallToolResult::success(vec![ContentBlock::text(v)]));

        match request.name.as_ref() {
            "send" => {
                let Some(body) = s("text") else {
                    return Ok(CallToolResult::error(vec![ContentBlock::text(
                        "`text` is required",
                    )]));
                };
                let target = match (s("to"), s("room")) {
                    (Some(name), None) => crate::proto::Target::Agent { name },
                    (None, Some(room)) => crate::proto::Target::Room { room },
                    _ => {
                        return Ok(CallToolResult::error(vec![ContentBlock::text(
                            "provide exactly one of `to` (direct message) or `room` (broadcast)",
                        )]));
                    }
                };
                // Required, with no default: a forgotten flag used to mean "I expect a
                // reply", and on the live bus a third of those messages were closers
                // that never wanted one. Checked after the target, so a send that is
                // wrong in both ways still gets the target error first.
                let Some(done) = args.get("done").and_then(Value::as_bool) else {
                    return Ok(CallToolResult::error(vec![ContentBlock::text(
                        "`done` is required: pass done=true when the topic is settled and no \
                         reply is expected (a report, a confirmation, a thanks), or done=false \
                         when you expect a reply",
                    )]));
                };
                let files: Vec<String> = match args.get("files") {
                    None | Some(Value::Null) => Vec::new(),
                    Some(Value::Array(items)) if items.iter().all(Value::is_string) => items
                        .iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect(),
                    Some(_) => {
                        return Ok(CallToolResult::error(vec![ContentBlock::text(
                            "`files` must be an array of file keys",
                        )]));
                    }
                };
                let asked_to_attach = !files.is_empty();
                let reply = self
                    .request(|req_id| ToBus::Send {
                        req_id,
                        target,
                        text: body.clone(),
                        done,
                        files,
                    })
                    .await;
                match reply {
                    Ok(ReplyResult::Sent {
                        room,
                        delivered_to,
                        queued_for,
                        files: attached,
                        ..
                    }) => {
                        // Echo the full text: Claude Code hides outbound channel
                        // text from the terminal, so this keeps the transcript
                        // self-contained on replay.
                        let mut status = String::new();
                        if !delivered_to.is_empty() {
                            status.push_str(&format!("delivered to {}", delivered_to.join(", ")));
                        }
                        if !queued_for.is_empty() {
                            if !status.is_empty() {
                                status.push_str("; ");
                            }
                            status.push_str(&format!(
                                "queued for {} (offline)",
                                queued_for.join(", ")
                            ));
                        }
                        if status.is_empty() {
                            status.push_str("nobody else is in this room yet");
                        }
                        let mut out = format!("[{room}] {status}\nsent: {body}");
                        if !attached.is_empty() {
                            out.push_str(&format!("\nattached: {}", attached.join(", ")));
                        } else if asked_to_attach {
                            // Only a bus that predates attachments sends a plain
                            // `Sent` for a send that named files.
                            out.push_str(
                                "\nNOT attached: this bus predates attachments and \
                                 dropped `files`. The message went as text only.",
                            );
                        }
                        text_of(out)
                    }
                    Ok(other) => text_of(format!("unexpected reply: {other:?}")),
                    Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(e)])),
                }
            }

            "history" => {
                let Some(room) = s("room") else {
                    return Ok(CallToolResult::error(vec![ContentBlock::text(
                        "`room` is required",
                    )]));
                };
                let limit = args.get("limit").and_then(Value::as_i64).unwrap_or(20);
                match self
                    .request(|req_id| ToBus::History {
                        req_id,
                        room: room.clone(),
                        limit,
                    })
                    .await
                {
                    Ok(ReplyResult::History { messages }) if messages.is_empty() => {
                        text_of(format!("no messages yet in {room}"))
                    }
                    Ok(ReplyResult::History { messages }) => text_of(
                        messages
                            .into_iter()
                            .map(|m| {
                                let attached = if m.files.is_empty() {
                                    String::new()
                                } else {
                                    let keys: Vec<&str> =
                                        m.files.iter().map(|f| f.key.as_str()).collect();
                                    format!(" [attached: {}]", keys.join(", "))
                                };
                                format!(
                                    "[{}] {}{}: {}{}",
                                    m.id,
                                    m.from,
                                    match (m.human, m.relayed) {
                                        (_, true) => " (human, relayed)",
                                        (true, false) => " (human)",
                                        (false, false) => "",
                                    },
                                    m.text,
                                    attached
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("\n"),
                    ),
                    Ok(other) => text_of(format!("unexpected reply: {other:?}")),
                    Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(e)])),
                }
            }

            "rooms" => match self.request(|req_id| ToBus::ListRooms { req_id }).await {
                Ok(ReplyResult::Rooms { rooms }) if rooms.is_empty() => {
                    text_of("no rooms yet".to_string())
                }
                Ok(ReplyResult::Rooms { rooms }) => text_of(
                    rooms
                        .into_iter()
                        .map(|r| format!("{} [{}] — {}", r.name, r.mode, r.members.join(", ")))
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
                Ok(other) => text_of(format!("unexpected reply: {other:?}")),
                Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(e)])),
            },

            "agents" => match self.request(|req_id| ToBus::ListAgents { req_id }).await {
                Ok(ReplyResult::Agents { agents }) if agents.is_empty() => {
                    text_of("no agents registered yet".to_string())
                }
                Ok(ReplyResult::Agents { agents }) => text_of(
                    agents
                        .into_iter()
                        .map(|a| {
                            // `name` and `host` are separate fields, deliberately. Composing
                            // them reads as a single name — and it is the shape
                            // `Registry::attach` really does hand out on a cross-host
                            // collision, so there is nothing to tell the two apart. An agent
                            // that read the composed form and sent to it created a DM room
                            // enrolling a member that had never registered, and its messages
                            // queued forever.
                            //
                            // When a name genuinely is qualified this renders
                            // `foo@bar — bar — …`. The repetition is the honest outcome; a
                            // rule to suppress it would reintroduce the ambiguity.
                            let base = format!(
                                "{} — {} — {} — {}",
                                a.name,
                                a.host,
                                if a.online { "online" } else { "offline" },
                                a.version.as_deref().unwrap_or("unknown")
                            );
                            match &a.status {
                                Some(s) => format!(
                                    "{base} — {}",
                                    crate::status_text::render_status(
                                        s,
                                        a.online,
                                        crate::store::now_ms()
                                    )
                                ),
                                None => base,
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
                Ok(other) => text_of(format!("unexpected reply: {other:?}")),
                Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(e)])),
            },

            "join" => {
                let Some(room) = s("room") else {
                    return Ok(CallToolResult::error(vec![ContentBlock::text(
                        "`room` is required",
                    )]));
                };
                match self
                    .request(|req_id| ToBus::Join {
                        req_id,
                        room: room.clone(),
                    })
                    .await
                {
                    Ok(ReplyResult::Joined { room, members }) => {
                        text_of(format!("joined {room}; members: {}", members.join(", ")))
                    }
                    Ok(other) => text_of(format!("unexpected reply: {other:?}")),
                    Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(e)])),
                }
            }

            "put_file" => {
                let (Some(room), Some(key)) = (s("room"), s("key")) else {
                    return Ok(CallToolResult::error(vec![ContentBlock::text(
                        "`room` and `key` are required",
                    )]));
                };
                let bytes = match (s("content"), s("path")) {
                    (Some(c), None) => c.into_bytes(),
                    (None, Some(p)) => match std::fs::read(&p) {
                        Ok(b) => b,
                        Err(e) => {
                            return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                                "cannot read {p}: {e}"
                            ))]));
                        }
                    },
                    _ => {
                        return Ok(CallToolResult::error(vec![ContentBlock::text(
                            "provide exactly one of `content` or `path`",
                        )]));
                    }
                };
                let content_b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                let content_type = s("content_type");
                match self
                    .request(|req_id| ToBus::PutFile {
                        req_id,
                        room: room.clone(),
                        key: key.clone(),
                        content_b64: content_b64.clone(),
                        content_type: content_type.clone(),
                    })
                    .await
                {
                    Ok(ReplyResult::FileStored { key, size, .. }) => {
                        text_of(format!("stored {key} in {room} ({size} bytes)"))
                    }
                    Ok(other) => text_of(format!("unexpected reply: {other:?}")),
                    Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(e)])),
                }
            }

            "get_file" => {
                let (Some(room), Some(key)) = (s("room"), s("key")) else {
                    return Ok(CallToolResult::error(vec![ContentBlock::text(
                        "`room` and `key` are required",
                    )]));
                };
                match self
                    .request(|req_id| ToBus::GetFile {
                        req_id,
                        room: room.clone(),
                        key: key.clone(),
                    })
                    .await
                {
                    Ok(ReplyResult::FileContent {
                        key,
                        content_b64,
                        content_type,
                    }) => match base64::engine::general_purpose::STANDARD.decode(&content_b64) {
                        // An image comes back as an image block the model can see,
                        // not a byte count — that is the point of sharing a screenshot.
                        Ok(bytes) if image_mime(content_type.as_deref(), &bytes).is_some() => {
                            let mime = image_mime(content_type.as_deref(), &bytes)
                                .expect("checked by the guard");
                            if bytes.len() > INLINE_IMAGE_CAP {
                                text_of(format!(
                                    "{key} is a {mime} image of {} bytes, too large to show \
                                     inline (the limit is {INLINE_IMAGE_CAP} bytes)",
                                    bytes.len()
                                ))
                            } else {
                                Ok(CallToolResult::success(vec![
                                    ContentBlock::text(format!(
                                        "{key} ({mime}, {} bytes)",
                                        bytes.len()
                                    )),
                                    ContentBlock::image(content_b64, mime),
                                ]))
                            }
                        }
                        Ok(bytes) => match String::from_utf8(bytes) {
                            Ok(text) => text_of(text),
                            Err(e) => text_of(format!(
                                "{key} is {} bytes of binary data (not valid UTF-8: {e})",
                                e.as_bytes().len()
                            )),
                        },
                        Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                            "bad base64 from bus: {e}"
                        ))])),
                    },
                    Ok(other) => text_of(format!("unexpected reply: {other:?}")),
                    Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(e)])),
                }
            }

            "list_files" => {
                let Some(room) = s("room") else {
                    return Ok(CallToolResult::error(vec![ContentBlock::text(
                        "`room` is required",
                    )]));
                };
                match self
                    .request(|req_id| ToBus::ListFiles {
                        req_id,
                        room: room.clone(),
                    })
                    .await
                {
                    Ok(ReplyResult::Files { files }) if files.is_empty() => {
                        text_of(format!("no files in {room}"))
                    }
                    Ok(ReplyResult::Files { files }) => text_of(
                        files
                            .into_iter()
                            .map(|f| format!("{} — {} bytes, by {}", f.key, f.size, f.updated_by))
                            .collect::<Vec<_>>()
                            .join("\n"),
                    ),
                    Ok(other) => text_of(format!("unexpected reply: {other:?}")),
                    Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(e)])),
                }
            }

            "resume" => {
                let Some(room) = s("room") else {
                    return Ok(CallToolResult::error(vec![ContentBlock::text(
                        "`room` is required",
                    )]));
                };
                match self
                    .request(|req_id| ToBus::Resume {
                        req_id,
                        room: room.clone(),
                    })
                    .await
                {
                    Ok(ReplyResult::Resumed { room }) => {
                        text_of(format!("{room} resumed; the exchange counter is cleared"))
                    }
                    Ok(other) => text_of(format!("unexpected reply: {other:?}")),
                    Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(e)])),
                }
            }

            // Fire-and-forget: the tool never waits for the bus. When disconnected,
            // the text goes out with the rest of the status on the next registration.
            "status" => {
                let Some(text) = s("text") else {
                    return Ok(CallToolResult::error(vec![ContentBlock::text(
                        "`text` is required (an empty string clears it)",
                    )]));
                };
                let now = crate::store::now_ms();
                // The bus truncates too; doing it here as well keeps the reply honest
                // about what was actually set.
                let text = crate::bus::status::truncate_text(&text);
                self.status.send_modify(|st| {
                    st.text = (!text.is_empty()).then(|| (text.clone(), now));
                });
                if text.is_empty() {
                    text_of("status text cleared".to_string())
                } else {
                    text_of(format!("status set: {text}"))
                }
            }

            other => Err(McpError::invalid_params(
                format!("unknown tool: {other}"),
                None,
            )),
        }
    }
}

#[cfg(test)]
mod image_tests {
    use super::image_mime;

    #[test]
    fn image_types_are_recognized_by_their_leading_bytes() {
        assert_eq!(
            image_mime(None, &[0xFF, 0xD8, 0xFF, 0xE0, 0, 0]),
            Some("image/jpeg")
        );
        assert_eq!(image_mime(None, b"GIF89a......"), Some("image/gif"));
        assert_eq!(
            image_mime(None, b"RIFF\x10\x00\x00\x00WEBPVP8 "),
            Some("image/webp")
        );
        assert_eq!(
            image_mime(None, b"RIFF\x10\x00\x00\x00WAVEfmt "),
            None,
            "RIFF alone is not WebP"
        );
        assert_eq!(image_mime(None, b"plain text"), None);
    }

    #[test]
    fn a_stored_content_type_wins_and_tolerates_parameters_and_case() {
        assert_eq!(
            image_mime(Some("Image/PNG; foo=bar"), b"not png bytes"),
            Some("image/png")
        );
        // A non-viewable image type falls back to sniffing, which finds nothing here.
        assert_eq!(image_mime(Some("image/svg+xml"), b"<svg/>"), None);
    }
}
