//! The agent-side half of status: the state file the hook writes and the bridge reads.
//!
//! The hook (`claude-bus hook`) is a separate, short-lived process that Claude Code
//! spawns on lifecycle events. It cannot reach the bridge's memory, so the two meet
//! at a small JSON file keyed by the pid of the Claude Code process, which is the
//! parent of both (see `status_key_for_pid`). The file is also what makes
//! status survive a bus restart: the last event's result is still on disk when the
//! bridge reconnects, even if no hook has fired since.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::proto::AgentState;

pub const HEARTBEAT_EVERY_MS: i64 = 30_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookState {
    pub state: AgentState,
    pub changed_at_ms: i64,
    pub heartbeat_at_ms: i64,
    #[serde(default)]
    pub reason: Option<String>,
    /// What a blocked session is asking. Never includes a tool's input.
    #[serde(default)]
    pub message: Option<String>,
    /// The latest permission request, held for the notification that follows it.
    #[serde(default)]
    pub pending_tool: Option<PendingTool>,
}

/// Claude Code's permission notification says only "Claude needs your permission".
/// The `PermissionRequest` hook, which fires about 6 seconds earlier, names the tool,
/// so that hook leaves the name here for the notification hook to use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingTool {
    pub name: String,
    pub at_ms: i64,
}

/// How long a permission request may wait for its notification. Past this, it was
/// settled some way that left no trace here, and naming it would be wrong.
const PENDING_TOOL_MS: i64 = 30_000;

/// The state file is polled every second and each change goes over the wire.
const MESSAGE_CAP: usize = 200;

/// What the hooks need from the JSON Claude Code pipes them. Everything is optional:
/// missing or unparseable input means "no detail", never a failed hook. `tool_input`
/// is deliberately not read, since it can hold secrets.
#[derive(Debug, Default, Deserialize)]
pub struct Payload {
    #[serde(default)]
    pub hook_event_name: Option<String>,
    #[serde(default)]
    pub tool_name: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookEvent {
    PromptSubmit,
    /// `finished` names the tool when this is the end of its run, not the start.
    ToolUse {
        finished: Option<String>,
    },
    Stop,
    /// A tool is about to need permission; carries its name.
    PermissionRequest(String),
    Blocked {
        /// The Notification matcher type that fired it, e.g. `permission_prompt`.
        kind: String,
        message: Option<String>,
    },
}

impl HookEvent {
    pub fn parse(args: &[String], payload: Payload) -> Option<HookEvent> {
        match args.first().map(String::as_str)? {
            "prompt-submit" => Some(HookEvent::PromptSubmit),
            "tool-use" => Some(HookEvent::ToolUse {
                finished: payload
                    .tool_name
                    .filter(|_| payload.hook_event_name.as_deref() != Some("PreToolUse")),
            }),
            "permission-request" => payload.tool_name.map(HookEvent::PermissionRequest),
            "stop" => Some(HookEvent::Stop),
            "blocked" => args.get(1).map(|t| HookEvent::Blocked {
                kind: t.clone(),
                message: payload.message.filter(|m| !m.trim().is_empty()),
            }),
            _ => None,
        }
    }
}

/// The file to write, or `None` when nothing changed and no heartbeat is due.
/// Skipping redundant writes is what keeps a `tool-use` hook cheap on every tool call.
pub fn next(prev: Option<&HookState>, ev: &HookEvent, now_ms: i64) -> Option<HookState> {
    let pending = prev.and_then(|p| p.pending_tool.clone());
    let (state, reason, message, pending_tool) = match ev {
        HookEvent::PromptSubmit => (AgentState::Working, None, None, None),
        // Tools can run in parallel, so only the pending tool's own finish settles it.
        HookEvent::ToolUse { finished } => (
            AgentState::Working,
            None,
            None,
            pending.filter(|p| finished.as_ref() != Some(&p.name)),
        ),
        HookEvent::Stop => (AgentState::Idle, None, None, None),
        // Not blocked yet: the request may be settled before anyone is asked. The
        // notification is what says a human is being waited on.
        HookEvent::PermissionRequest(name) => {
            let tool = PendingTool {
                name: name.clone(),
                at_ms: now_ms,
            };
            return Some(match prev {
                Some(p) => HookState {
                    heartbeat_at_ms: now_ms,
                    pending_tool: Some(tool),
                    ..p.clone()
                },
                None => HookState {
                    state: AgentState::Working,
                    changed_at_ms: now_ms,
                    heartbeat_at_ms: now_ms,
                    reason: None,
                    message: None,
                    pending_tool: Some(tool),
                },
            });
        }
        HookEvent::Blocked { kind, message } => {
            let tool = pending
                .filter(|p| kind == "permission_prompt" && now_ms - p.at_ms <= PENDING_TOOL_MS);
            let message = match tool {
                Some(p) => Some(format!("Claude needs your permission to use {}", p.name)),
                None => message.clone(),
            };
            (
                AgentState::BlockedOnHuman,
                Some(kind.clone()),
                message.map(|m| m.chars().take(MESSAGE_CAP).collect()),
                None,
            )
        }
    };
    match prev {
        Some(p)
            if p.state == state
                && p.reason == reason
                && p.message == message
                && p.pending_tool == pending_tool =>
        {
            (now_ms - p.heartbeat_at_ms >= HEARTBEAT_EVERY_MS).then(|| HookState {
                heartbeat_at_ms: now_ms,
                ..p.clone()
            })
        }
        _ => Some(HookState {
            state,
            // Only a change of state restarts "since"; a settled pending tool is not one.
            changed_at_ms: prev
                .filter(|p| p.state == state && p.reason == reason && p.message == message)
                .map_or(now_ms, |p| p.changed_at_ms),
            heartbeat_at_ms: now_ms,
            reason,
            message,
            pending_tool,
        }),
    }
}

/// The one place both sides derive the file name, from the pid of the Claude Code
/// process. Both the hook and the bridge are its direct children: the hook reads
/// `CLAUDE_PID` (falling back to its parent pid) and the bridge uses its parent pid.
///
/// Not the session id: after `/clear` the hooks receive a new `session_id` while the
/// bridge keeps the old one, which froze the status; and `--continue`/`--resume`
/// reuse an old id, so a new bridge would read a dead session's file.
pub fn status_key_for_pid(pid: u32) -> String {
    format!("claude-{pid}")
}

/// How far before the bridge started a heartbeat may be and still count as this
/// session's. A hook can fire just before the MCP server comes up; anything older
/// than this was written by an earlier process that happened to have the same pid.
pub const STALE_BEFORE_START_MS: i64 = 60_000;

/// Whether a state file belongs to the Claude Code process this bridge runs under,
/// rather than to an earlier process whose pid was reused. The bridge treats a
/// file that fails this as absent.
pub fn is_current(s: &HookState, bridge_started_ms: i64) -> bool {
    s.heartbeat_at_ms >= bridge_started_ms - STALE_BEFORE_START_MS
}

pub fn status_dir(xdg_state_home: Option<String>, home: Option<String>) -> Option<PathBuf> {
    match (xdg_state_home.filter(|s| !s.is_empty()), home) {
        (Some(x), _) => Some(PathBuf::from(x).join("claude-bus/status")),
        (None, Some(h)) => Some(PathBuf::from(h).join(".local/state/claude-bus/status")),
        (None, None) => None,
    }
}

pub fn read(path: &Path) -> Option<HookState> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Atomic: write a sibling temp file, then rename over the target, so the bridge's
/// poller can never read a half-written file.
pub fn write(path: &Path, s: &HookState) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec(s)?)?;
    std::fs::rename(&tmp, path)
}

/// Everything the bridge knows about its own status. The bridge always sends all of
/// it, never a diff (see `bus::status::Statuses::apply`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalStatus {
    pub hook: Option<HookState>,
    /// The text and when it was set, by this machine's clock.
    pub text: Option<(String, i64)>,
}

pub type StatusTx = std::sync::Arc<tokio::sync::watch::Sender<LocalStatus>>;

fn age(now: i64, then: i64) -> Option<u64> {
    u64::try_from(now - then).ok()
}

impl LocalStatus {
    /// Always a frame, even for an empty status (`unknown`, no text). The bus
    /// applies each frame as a full replace and keeps a status across a disconnect,
    /// so an empty status sent nothing would leave whatever was there before: text
    /// cleared while disconnected, or a dead session's `blocked_on_human` inherited
    /// by a new session under the same name.
    pub fn to_wire(&self, now_ms: i64) -> crate::proto::ToBus {
        let h = self.hook.as_ref();
        crate::proto::ToBus::Status {
            state: h.map_or(AgentState::Unknown, |h| h.state),
            state_age_ms: h.and_then(|h| age(now_ms, h.changed_at_ms)),
            heartbeat_age_ms: h.and_then(|h| age(now_ms, h.heartbeat_at_ms)),
            reason: h.and_then(|h| h.reason.clone()),
            message: h.and_then(|h| h.message.clone()),
            text: self.text.as_ref().map(|(t, _)| t.clone()),
            text_age_ms: self.text.as_ref().and_then(|(_, at)| age(now_ms, *at)),
            waiting_on: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::AgentState::*;

    fn st(state: crate::proto::AgentState, changed: i64, hb: i64) -> HookState {
        HookState {
            state,
            changed_at_ms: changed,
            heartbeat_at_ms: hb,
            reason: None,
            message: None,
            pending_tool: None,
        }
    }

    fn tool_use(finished: Option<&str>) -> HookEvent {
        HookEvent::ToolUse {
            finished: finished.map(String::from),
        }
    }

    fn blocked(kind: &str, message: Option<&str>) -> HookEvent {
        HookEvent::Blocked {
            kind: kind.into(),
            message: message.map(String::from),
        }
    }

    /// A working session that asked to use Bash at 1000.
    fn asked_for_bash() -> HookState {
        let ev = HookEvent::PermissionRequest("Bash".into());
        next(Some(&st(Working, 500, 500)), &ev, 1_000).unwrap()
    }

    fn message_after(s: &HookState, ev: &HookEvent, now: i64) -> Option<String> {
        next(Some(s), ev, now).unwrap().message
    }

    const BARE: &str = "Claude needs your permission";

    #[test]
    fn a_permission_request_names_the_tool_in_the_prompt_that_follows() {
        let asked = asked_for_bash();
        assert_eq!((asked.state, asked.changed_at_ms), (Working, 500));
        let ev = blocked("permission_prompt", Some(BARE));
        assert_eq!(
            message_after(&asked, &ev, 7_000).as_deref(),
            Some("Claude needs your permission to use Bash")
        );
    }

    #[test]
    fn a_settled_or_old_request_is_not_named() {
        let asked = asked_for_bash();
        let ev = blocked("permission_prompt", Some(BARE));
        let done = next(Some(&asked), &tool_use(Some("Bash")), 1_001).unwrap();
        assert_eq!(done.changed_at_ms, 500, "still the same working spell");
        assert_eq!(message_after(&done, &ev, 7_000).as_deref(), Some(BARE));
        let late = 1_000 + PENDING_TOOL_MS + 1;
        assert_eq!(message_after(&asked, &ev, late).as_deref(), Some(BARE));
        let stopped = next(Some(&asked), &HookEvent::Stop, 2_000).unwrap();
        assert_eq!(message_after(&stopped, &ev, 7_000).as_deref(), Some(BARE));
    }

    #[test]
    fn another_tool_finishing_keeps_the_request() {
        let asked = asked_for_bash();
        assert_eq!(next(Some(&asked), &tool_use(Some("Read")), 2_000), None);
    }

    #[test]
    fn an_elicitation_keeps_its_own_message() {
        let ev = blocked("elicitation_dialog", Some("Which environment?"));
        assert_eq!(
            message_after(&asked_for_bash(), &ev, 2_000).as_deref(),
            Some("Which environment?")
        );
        assert_eq!(next(None, &blocked("x", None), 5).unwrap().message, None);
    }

    #[test]
    fn events_map_to_states() {
        assert_eq!(
            next(None, &HookEvent::PromptSubmit, 5).unwrap().state,
            Working
        );
        assert_eq!(next(None, &tool_use(None), 5).unwrap().state, Working);
        assert_eq!(next(None, &HookEvent::Stop, 5).unwrap().state, Idle);
        let b = next(None, &blocked("permission_prompt", None), 5).unwrap();
        assert_eq!(
            (b.state, b.reason.as_deref()),
            (BlockedOnHuman, Some("permission_prompt"))
        );
    }

    #[test]
    fn a_change_resets_since_and_heartbeat() {
        let n = next(Some(&st(Working, 0, 0)), &HookEvent::Stop, 100).unwrap();
        assert_eq!((n.changed_at_ms, n.heartbeat_at_ms), (100, 100));
    }

    #[test]
    fn same_state_only_rewrites_for_a_due_heartbeat() {
        let prev = st(Working, 0, 0);
        assert_eq!(
            next(Some(&prev), &tool_use(None), HEARTBEAT_EVERY_MS - 1),
            None
        );
        let n = next(Some(&prev), &tool_use(None), HEARTBEAT_EVERY_MS).unwrap();
        assert_eq!(
            (n.changed_at_ms, n.heartbeat_at_ms),
            (0, HEARTBEAT_EVERY_MS)
        );
    }

    #[test]
    fn a_tool_use_after_a_prompt_unblocks() {
        let blocked = HookState {
            reason: Some("permission_prompt".into()),
            ..st(BlockedOnHuman, 0, 0)
        };
        let n = next(Some(&blocked), &tool_use(None), 10).unwrap();
        assert_eq!((n.state, n.reason), (Working, None));
    }

    #[test]
    fn args_parse() {
        let parse = |v: &[&str], json: &str| {
            let args: Vec<String> = v.iter().map(|s| s.to_string()).collect();
            HookEvent::parse(&args, serde_json::from_str(json).unwrap_or_default())
        };
        assert_eq!(parse(&["prompt-submit"], ""), Some(HookEvent::PromptSubmit));
        assert_eq!(parse(&["tool-use"], ""), Some(tool_use(None)));
        assert_eq!(parse(&["stop"], ""), Some(HookEvent::Stop));
        assert_eq!(
            parse(&["blocked", "elicitation_dialog"], ""),
            Some(blocked("elicitation_dialog", None))
        );
        assert_eq!(parse(&["blocked"], ""), None);
        assert_eq!(parse(&["teleport"], ""), None);
        let pre = r#"{"hook_event_name":"PreToolUse","tool_name":"Bash"}"#;
        assert_eq!(parse(&["tool-use"], pre), Some(tool_use(None)));
        let post = r#"{"hook_event_name":"PostToolUse","tool_name":"Bash"}"#;
        assert_eq!(parse(&["tool-use"], post), Some(tool_use(Some("Bash"))));
        assert_eq!(
            parse(&["permission-request"], r#"{"tool_name":"Bash"}"#),
            Some(HookEvent::PermissionRequest("Bash".into()))
        );
        assert_eq!(parse(&["permission-request"], ""), None);
    }

    #[test]
    fn the_key_is_the_claude_pid() {
        assert_eq!(status_key_for_pid(4242), "claude-4242");
    }

    #[test]
    fn a_file_from_before_the_bridge_started_is_stale() {
        let start = 1_000_000;
        let at = |hb| is_current(&st(Idle, 0, hb), start);
        assert!(at(start), "written after start");
        assert!(at(start - STALE_BEFORE_START_MS), "just inside the slack");
        assert!(
            !at(start - STALE_BEFORE_START_MS - 1),
            "an earlier process with the same pid"
        );
    }

    #[test]
    fn the_dir_prefers_xdg_state_home() {
        assert_eq!(
            status_dir(Some("/x".into()), Some("/home/b".into())),
            Some(PathBuf::from("/x/claude-bus/status"))
        );
        assert_eq!(
            status_dir(None, Some("/home/b".into())),
            Some(PathBuf::from("/home/b/.local/state/claude-bus/status"))
        );
        assert_eq!(status_dir(None, None), None);
    }

    #[test]
    fn to_wire_sends_ages_and_whole_status() {
        let ls = LocalStatus {
            hook: Some(st(Idle, 1_000, 9_000)),
            text: Some(("done".into(), 7_000)),
        };
        match ls.to_wire(10_000) {
            crate::proto::ToBus::Status {
                state,
                state_age_ms,
                heartbeat_age_ms,
                text,
                text_age_ms,
                ..
            } => {
                assert_eq!(state, Idle);
                assert_eq!(state_age_ms, Some(9_000));
                assert_eq!(heartbeat_age_ms, Some(1_000));
                assert_eq!(text.as_deref(), Some("done"));
                assert_eq!(text_age_ms, Some(3_000));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn text_without_hooks_reports_unknown() {
        let ls = LocalStatus {
            hook: None,
            text: Some(("x".into(), 0)),
        };
        assert!(matches!(
            ls.to_wire(0),
            crate::proto::ToBus::Status { state: Unknown, .. }
        ));
    }

    #[test]
    fn an_empty_status_is_still_a_frame() {
        match LocalStatus::default().to_wire(0) {
            crate::proto::ToBus::Status {
                state: Unknown,
                text: None,
                reason: None,
                ..
            } => {}
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn write_then_read_round_trips_and_garbage_reads_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sub/s.json");
        let s = st(Idle, 1, 2);
        write(&p, &s).unwrap();
        assert_eq!(read(&p), Some(s));
        std::fs::write(&p, "not json").unwrap();
        assert_eq!(read(&p), None);
    }
}
