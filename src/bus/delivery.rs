//! Runaway guards. Two agents replying to each other will volley indefinitely,
//! each reply triggering the other's channel. Overnight that is real money.
//!
//! The cap was originally 20, from POC 3, where a real negotiation converged in
//! eight messages (a backstop at ~2.5x observed length). Raised to 50 on
//! 2026-10-14: real relayed work threads (spec rounds, status reports, deploy
//! loops) regularly ran 20-40 messages and kept tripping it. It is still a
//! backstop, not a working limit; `serve --exchange-cap N` tunes it per bus.
//!
//! Since 2026-12-08 the cap counts agent messages within a window (30 minutes
//! by default, `serve --exchange-window M`), not since the last human input.
//! Relayed messages never reset the count, so under the all-time counter every
//! pair of agents that worked together reached 50 eventually: on the live bus
//! every pause at 50 had taken 12 hours to 40 days to accumulate, and none was
//! a loop. A loop does its 50 in minutes.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use tokio::sync::Mutex;

pub const DEFAULT_CAP: u32 = 50;
pub const DEFAULT_MIN_INTERVAL_MS: i64 = 2000;
/// The cap counts agent messages within this span, not since the room began:
/// a runaway loop sends its 50 in minutes, while two agents that work together
/// all week reach 50 only by adding up days of ordinary traffic.
pub const DEFAULT_WINDOW_MS: i64 = 30 * 60 * 1000;

/// `--exchange-window <minutes>`.
pub fn parse_exchange_window(raw: Option<&str>) -> Result<i64, String> {
    match raw {
        None => Ok(DEFAULT_WINDOW_MS),
        Some(v) => match v.parse::<i64>() {
            Ok(n) if n > 0 => Ok(n * 60 * 1000),
            _ => Err(format!(
                "--exchange-window must be a whole number of minutes, at least 1, got {v:?}"
            )),
        },
    }
}

/// The `--exchange-cap` value for `serve`: absent means `DEFAULT_CAP`. Zero and
/// non-numbers are refused rather than defaulted, so a typo cannot silently run
/// the bus with a cap nobody chose (and zero would pause every room on its first
/// agent message).
pub fn parse_exchange_cap(raw: Option<&str>) -> Result<u32, String> {
    match raw {
        None => Ok(DEFAULT_CAP),
        Some(v) => match v.parse::<u32>() {
            Ok(n) if n > 0 => Ok(n),
            _ => Err(format!(
                "--exchange-cap must be a whole number of at least 1, got {v:?}"
            )),
        },
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum GuardVerdict {
    /// `cleared_pause` says this send did not merely pass the guards, it
    /// *un-paused* the room: it was paused and a human speaking cleared it (see
    /// `check`'s `is_human` branch).
    ///
    /// It exists so the caller can append the matching `resumed` event. The
    /// guard is the only thing that knows a pause was cleared — pause state is
    /// in memory here — and the audit log is the only durable record of pause
    /// state, which `Store::room_flag` derives the operator-facing `needs_you`
    /// from. Before this, the two disagreed forever: the room resumed and the
    /// rail kept saying "needs you". The decision stays here and the write
    /// stays at the call site, so `delivery` still never touches `Store`.
    Allow {
        cleared_pause: bool,
    },
    RateLimited {
        retry_in_ms: i64,
    },
    Paused {
        count: u32,
    },
}

#[derive(Default)]
struct RoomState {
    /// When each agent message still inside the window was sent, oldest first.
    sends: VecDeque<i64>,
    /// Set when the cap is reached. Sticky: only a human (or `resume`) clears
    /// it, never the burst ageing out of the window.
    paused: bool,
    /// Last send time per agent, for the rate limit.
    last_send: HashMap<String, i64>,
}

#[derive(Clone)]
pub struct Guards {
    cap: u32,
    min_interval_ms: i64,
    window_ms: i64,
    rooms: Arc<Mutex<HashMap<String, RoomState>>>,
}

impl Default for Guards {
    fn default() -> Self {
        Self::new(DEFAULT_CAP, DEFAULT_MIN_INTERVAL_MS)
    }
}

impl Guards {
    pub fn new(cap: u32, min_interval_ms: i64) -> Self {
        Self {
            cap,
            min_interval_ms,
            window_ms: DEFAULT_WINDOW_MS,
            rooms: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn with_window_ms(mut self, window_ms: i64) -> Self {
        self.window_ms = window_ms;
        self
    }

    pub fn window_ms(&self) -> i64 {
        self.window_ms
    }

    /// `now_ms` is passed in rather than read here so the rate limit is
    /// testable without sleeping.
    ///
    /// Mutates on `Allow`: consumes one unit of the room's exchange budget
    /// and records `now_ms` as this agent's last send time. This is not a
    /// peek — call it exactly once per message actually sent. Calling it to
    /// preview a verdict, or calling it twice for one message (once to
    /// validate, once to send), will double-count and make both guards trip
    /// earlier than their configured `cap` / `min_interval_ms`. A
    /// `RateLimited` or `Paused` verdict does not mutate anything, so
    /// retrying a rejected attempt is always free.
    pub async fn check(
        &self,
        room: &str,
        agent: &str,
        now_ms: i64,
        is_human: bool,
    ) -> GuardVerdict {
        let mut rooms = self.rooms.lock().await;
        let state = rooms.entry(room.to_string()).or_default();

        // Both guards exist to stop agents talking to each other unattended. A human
        // speaking is the condition they were watching for, so it clears the counter
        // outright rather than consuming from it — which also un-pauses a room that
        // had already hit the cap. Returning early likewise skips the rate limit: a
        // person typing is not a runaway loop, and throttling someone mid-interjection
        // would be maddening.
        if is_human {
            // Read the pause *before* clearing it: a paused room is one this send
            // lifts, which the caller has to record as a `resumed` event.
            let cleared_pause = state.paused;
            state.paused = false;
            state.sends.clear();
            state.last_send.insert(agent.to_string(), now_ms);
            return GuardVerdict::Allow { cleared_pause };
        }

        if state.paused {
            return GuardVerdict::Paused {
                count: state.sends.len() as u32,
            };
        }

        if self.min_interval_ms > 0
            && let Some(last) = state.last_send.get(agent)
        {
            let elapsed = now_ms - last;
            if elapsed < self.min_interval_ms {
                return GuardVerdict::RateLimited {
                    retry_in_ms: self.min_interval_ms - elapsed,
                };
            }
        }

        while state
            .sends
            .front()
            .is_some_and(|&t| t <= now_ms - self.window_ms)
        {
            state.sends.pop_front();
        }
        state.sends.push_back(now_ms);
        // Reaching the cap pauses the room for the next send, so the message
        // that fills the window is still delivered.
        if state.sends.len() as u32 >= self.cap {
            state.paused = true;
        }
        state.last_send.insert(agent.to_string(), now_ms);
        // An agent's send never lifts a pause — reaching the cap is what
        // creates one, and it returned `Paused` above.
        GuardVerdict::Allow {
            cleared_pause: false,
        }
    }

    pub async fn reset(&self, room: &str) {
        if let Some(state) = self.rooms.lock().await.get_mut(room) {
            state.paused = false;
            state.sends.clear();
        }
    }

    /// Clear the pause and the window for each of `rooms`, returning the ones
    /// that were actually paused and are therefore now resumed.
    ///
    /// The return value is what lets the caller append one `resumed` event per
    /// genuinely lifted pause. Rooms that were merely part-way through their
    /// budget are reset silently: writing a `resumed` for a room that was never
    /// paused would put a lie in the audit log, and the human-active hook fires
    /// on every prompt the operator types.
    pub async fn reset_all_for(&self, rooms: &[String]) -> Vec<String> {
        let mut guard = self.rooms.lock().await;
        let mut resumed = Vec::new();
        for r in rooms {
            if let Some(state) = guard.get_mut(r) {
                if state.paused {
                    resumed.push(r.clone());
                }
                state.paused = false;
                state.sends.clear();
            }
        }
        resumed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn allows_normal_traffic() {
        let g = Guards::new(20, 0);
        assert!(matches!(
            g.check("r", "caas", 1000, false).await,
            GuardVerdict::Allow { .. }
        ));
    }

    #[tokio::test]
    async fn rate_limits_a_too_fast_second_message() {
        let g = Guards::new(20, 2000);
        assert!(matches!(
            g.check("r", "caas", 1000, false).await,
            GuardVerdict::Allow { .. }
        ));
        match g.check("r", "caas", 1500, false).await {
            GuardVerdict::RateLimited { retry_in_ms } => assert_eq!(retry_in_ms, 1500),
            other => panic!("expected rate limit, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rate_limit_is_per_agent_per_room() {
        let g = Guards::new(20, 2000);
        g.check("r", "caas", 1000, false).await;
        // A different agent in the same room is unaffected.
        assert!(matches!(
            g.check("r", "dashboard", 1000, false).await,
            GuardVerdict::Allow { .. }
        ));
        // The same agent in a different room is unaffected.
        assert!(matches!(
            g.check("other", "caas", 1000, false).await,
            GuardVerdict::Allow { .. }
        ));
    }

    #[tokio::test]
    async fn pauses_after_the_cap_is_reached() {
        let g = Guards::new(3, 0);
        for i in 0..3 {
            assert!(
                matches!(
                    g.check("r", "caas", i, false).await,
                    GuardVerdict::Allow { .. }
                ),
                "message {i} should pass"
            );
        }
        match g.check("r", "caas", 99, false).await {
            GuardVerdict::Paused { count } => assert_eq!(count, 3),
            other => panic!("expected pause, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_cap_counts_the_room_not_the_individual_agent() {
        let g = Guards::new(2, 0);
        assert!(matches!(
            g.check("r", "caas", 0, false).await,
            GuardVerdict::Allow { .. }
        ));
        assert!(matches!(
            g.check("r", "dashboard", 1, false).await,
            GuardVerdict::Allow { .. }
        ));
        assert!(matches!(
            g.check("r", "caas", 2, false).await,
            GuardVerdict::Paused { .. }
        ));
    }

    #[tokio::test]
    async fn reset_clears_a_pause() {
        let g = Guards::new(1, 0);
        g.check("r", "caas", 0, false).await;
        assert!(matches!(
            g.check("r", "caas", 1, false).await,
            GuardVerdict::Paused { .. }
        ));
        g.reset("r").await;
        assert!(matches!(
            g.check("r", "caas", 2, false).await,
            GuardVerdict::Allow { .. }
        ));
    }

    #[tokio::test]
    async fn reset_does_not_bypass_the_rate_limit() {
        let g = Guards::new(1, 2000);
        // Consume the cap and record caas's last send time at t=0.
        assert!(matches!(
            g.check("r", "caas", 0, false).await,
            GuardVerdict::Allow { .. }
        ));
        assert!(matches!(
            g.check("r", "caas", 100, false).await,
            GuardVerdict::Paused { .. }
        ));

        // A human resumes the room shortly after.
        g.reset("r").await;

        // caas retries immediately: the pause is lifted, but it is still
        // within min_interval_ms of its last real send, so this must be
        // rate-limited, not a free pass through Allow.
        match g.check("r", "caas", 150, false).await {
            GuardVerdict::RateLimited { retry_in_ms } => assert_eq!(retry_in_ms, 1850),
            other => panic!("expected rate limit, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn default_cap_matches_the_spec() {
        let g = Guards::default();
        for i in 0..50 {
            assert!(matches!(
                g.check("r", "a", i * 10_000, false).await,
                GuardVerdict::Allow { .. }
            ));
        }
        assert!(matches!(
            g.check("r", "a", 999_999, false).await,
            GuardVerdict::Paused { .. }
        ));
    }

    /// The verdict has to distinguish "a human spoke" from "a human spoke and
    /// that lifted a pause", because only the second is a `resumed` event. A
    /// naive `cleared_pause: true` for every human send would put a `resumed`
    /// in the log for every sentence the operator types.
    #[tokio::test]
    async fn a_human_send_reports_whether_it_lifted_a_pause() {
        let g = Guards::new(1, 0);

        // Nothing to lift yet.
        assert_eq!(
            g.check("r", "bbaldino", 0, true).await,
            GuardVerdict::Allow {
                cleared_pause: false
            },
            "a human speaking in an unpaused room has not resumed anything"
        );

        // Trip the cap.
        g.check("r", "caas", 1, false).await;
        assert!(matches!(
            g.check("r", "caas", 2, false).await,
            GuardVerdict::Paused { .. }
        ));

        assert_eq!(
            g.check("r", "bbaldino", 3, true).await,
            GuardVerdict::Allow {
                cleared_pause: true
            },
            "a human speaking into a paused room is what un-pauses it"
        );

        // And it really is cleared, so the next human send reports nothing again.
        assert_eq!(
            g.check("r", "bbaldino", 4, true).await,
            GuardVerdict::Allow {
                cleared_pause: false
            }
        );
    }

    #[tokio::test]
    async fn reset_all_for_names_only_the_rooms_that_were_paused() {
        let g = Guards::new(2, 0);
        // "paused" reaches the cap; "busy" is only part-way through its budget;
        // "never" has no state at all.
        g.check("paused", "caas", 0, false).await;
        g.check("paused", "caas", 1, false).await;
        g.check("busy", "caas", 2, false).await;

        let resumed = g
            .reset_all_for(&[
                "paused".to_string(),
                "busy".to_string(),
                "never".to_string(),
            ])
            .await;

        assert_eq!(
            resumed,
            vec!["paused".to_string()],
            "only a room that had actually hit the cap has been resumed"
        );
        // Both are nonetheless reset — the return value reports, it does not gate.
        assert!(matches!(
            g.check("paused", "caas", 3, false).await,
            GuardVerdict::Allow { .. }
        ));
    }

    /// Two agents that work together all week must never trip the cap just
    /// by adding up: only a burst inside the window counts.
    #[tokio::test]
    async fn messages_spread_wider_than_the_window_never_pause() {
        let g = Guards::new(3, 0).with_window_ms(1_000);
        for i in 0..20 {
            assert!(
                matches!(
                    g.check("r", "caas", i * 600, false).await,
                    GuardVerdict::Allow { .. }
                ),
                "message {i} at {}ms should pass: at most 2 land in any 1s",
                i * 600
            );
        }
    }

    #[tokio::test]
    async fn a_burst_inside_the_window_pauses() {
        let g = Guards::new(3, 0).with_window_ms(1_000);
        for t in [0, 100, 200] {
            assert!(matches!(
                g.check("r", "caas", t, false).await,
                GuardVerdict::Allow { .. }
            ));
        }
        assert!(matches!(
            g.check("r", "caas", 300, false).await,
            GuardVerdict::Paused { count: 3 }
        ));
    }

    /// A pause waits for a human: the burst ageing out of the window does not
    /// quietly let the agents carry on.
    #[tokio::test]
    async fn a_pause_outlives_the_window() {
        let g = Guards::new(2, 0).with_window_ms(1_000);
        g.check("r", "caas", 0, false).await;
        g.check("r", "caas", 1, false).await;
        assert!(matches!(
            g.check("r", "caas", 2, false).await,
            GuardVerdict::Paused { .. }
        ));
        assert!(matches!(
            g.check("r", "caas", 1_000_000, false).await,
            GuardVerdict::Paused { .. }
        ));
        g.reset("r").await;
        assert!(matches!(
            g.check("r", "caas", 1_000_001, false).await,
            GuardVerdict::Allow { .. }
        ));
    }

    #[tokio::test]
    async fn the_default_window_is_thirty_minutes() {
        assert_eq!(DEFAULT_WINDOW_MS, 30 * 60 * 1000);
        let g = Guards::default();
        assert_eq!(g.window_ms(), DEFAULT_WINDOW_MS);
        // A minute apart, at most 30 fall inside any 30-minute window.
        for i in 0..60 {
            assert!(
                matches!(
                    g.check("r", "a", i * 60_000, false).await,
                    GuardVerdict::Allow { .. }
                ),
                "message {i} should pass"
            );
        }
    }

    #[test]
    fn the_exchange_window_flag_defaults_and_validates() {
        assert_eq!(parse_exchange_window(None), Ok(DEFAULT_WINDOW_MS));
        assert_eq!(parse_exchange_window(Some("10")), Ok(10 * 60 * 1000));
        assert!(parse_exchange_window(Some("0")).is_err());
        assert!(parse_exchange_window(Some("soon")).is_err());
    }

    #[test]
    fn the_exchange_cap_flag_defaults_and_validates() {
        assert_eq!(parse_exchange_cap(None), Ok(DEFAULT_CAP));
        assert_eq!(parse_exchange_cap(Some("35")), Ok(35));
        // Zero would pause every room on its first agent message: never a real intent.
        assert!(parse_exchange_cap(Some("0")).is_err());
        assert!(parse_exchange_cap(Some("lots")).is_err());
        assert!(parse_exchange_cap(Some("-5")).is_err());
    }
}
