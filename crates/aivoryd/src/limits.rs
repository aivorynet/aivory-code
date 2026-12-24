//! Usage limits and interrupted sessions.
//!
//! - A turn that stops at a usage limit gives its session a [`Plan`]: the time when the
//!   provider lifts the limit, and if the daemon continues the session then.
//! - The daemon notes which sessions work. After a restart (of the daemon or the computer) the
//!   sessions of that note that no longer run are the interrupted ones.

use std::collections::{BTreeSet, HashMap};

use aivory_protocol::{LimitStop, Pane, SessionState, UnixMs, UsageWindow};
use serde::{Deserialize, Serialize};

/// The store keys of both notes (raw keys, no part of `Settings`).
pub const LIMITS_KEY: &str = "state.limits";
pub const WORKING_KEY: &str = "state.working";
pub const INTERRUPTED_KEY: &str = "state.interrupted";

/// The daemon continues this long after the reset time: the clocks differ a little.
const GRACE_MS: UnixMs = 60_000;

/// The text that continues a session (`session/resume`, and a plan of a limit).
pub const CONTINUE: &str = "Continue.";

/// The reset time from the usage windows of `provider`, when the CLI did not tell it: the
/// fullest window that is (almost) used up.
pub fn reset_from_usage(usage: &[UsageWindow], provider: &str, now: UnixMs) -> Option<UnixMs> {
    usage
        .iter()
        .filter(|w| w.provider == provider && w.pct >= 95)
        .filter_map(|w| w.resets_at.filter(|at| *at > now))
        .max()
}

/// The wait before the next try, and the number of tries, when a session cannot start.
const RETRY_MS: UnixMs = 5 * 60_000;
const TRIES: u8 = 3;

/// The limit of one session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    pub resets_at: UnixMs,
    /// The choice of the user for this session. `None`: the autopilot rule counts, as it is at
    /// the reset.
    #[serde(default)]
    pub choice: Option<bool>,
    #[serde(default)]
    pub tries: u8,
}

impl Plan {
    pub fn new(resets_at: UnixMs) -> Self {
        Self {
            resets_at,
            choice: None,
            tries: 0,
        }
    }

    /// What the clients see. `auto`: the autopilot continues sessions after a limit.
    pub fn stop(&self, auto: bool) -> LimitStop {
        LimitStop {
            resets_at: self.resets_at,
            scheduled: self.choice.unwrap_or(auto),
        }
    }

    /// The plan after a start that failed. `None` after the last try.
    pub fn retry(self, now: UnixMs) -> Option<Self> {
        (self.tries + 1 < TRIES).then_some(Self {
            resets_at: now + RETRY_MS - GRACE_MS,
            choice: self.choice,
            tries: self.tries + 1,
        })
    }
}

/// Take the plans that are due out of `limits`, and drop the limits that ended without a plan.
/// Returns the sessions to continue.
pub fn take_due(
    limits: &mut HashMap<String, Plan>,
    auto: bool,
    now: UnixMs,
) -> Vec<(String, Plan)> {
    let mut due: Vec<(String, Plan)> = limits
        .iter()
        .filter(|(_, l)| l.stop(auto).scheduled && now >= l.resets_at + GRACE_MS)
        .map(|(id, l)| (id.clone(), *l))
        .collect();
    due.sort_by(|a, b| a.0.cmp(&b.0));
    limits.retain(|_, l| {
        let grace = if l.stop(auto).scheduled { GRACE_MS } else { 0 };
        now < l.resets_at + grace
    });
    due
}

/// The sessions of this machine that are in the middle of a turn.
pub fn working<'a>(panes: impl Iterator<Item = &'a Pane>) -> BTreeSet<String> {
    panes
        .filter(|p| p.machine.is_none())
        .filter(|p| p.state == SessionState::Working || p.state == SessionState::NeedsYou)
        .map(|p| p.id.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(provider: &str, pct: u8, resets_at: Option<UnixMs>) -> UsageWindow {
        UsageWindow {
            provider: provider.into(),
            label: "5 h window".into(),
            pct,
            used: 0,
            estimate: false,
            resets_at,
        }
    }

    #[test]
    fn the_reset_comes_from_the_full_window_of_the_provider() {
        let usage = [
            window("claude", 100, Some(500)),
            window("claude", 40, Some(900)),
            window("codex", 100, Some(700)),
        ];
        assert_eq!(reset_from_usage(&usage, "claude", 100), Some(500));
        assert_eq!(reset_from_usage(&usage, "gemini", 100), None);
        // A window that ended already gives no time.
        assert_eq!(reset_from_usage(&usage, "claude", 600), None);
    }

    #[test]
    fn a_plan_is_due_once_after_the_reset() {
        let plan = |resets_at, on| Plan {
            choice: Some(on),
            ..Plan::new(resets_at)
        };
        let mut limits = HashMap::from([
            ("a".to_string(), plan(1_000, true)),
            ("b".to_string(), plan(1_000, false)),
            ("c".to_string(), plan(900_000, true)),
        ]);
        assert!(take_due(&mut limits, false, 999).is_empty());
        assert_eq!(limits.len(), 3);
        // At the reset the limit without a plan ends; the plan waits for the grace time.
        assert!(take_due(&mut limits, false, 1_000).is_empty());
        assert_eq!(limits.len(), 2);
        let due = take_due(&mut limits, false, 1_000 + GRACE_MS);
        assert_eq!(due, [("a".to_string(), plan(1_000, true))]);
        assert!(take_due(&mut limits, false, 1_000 + GRACE_MS).is_empty());
        assert!(limits.contains_key("c"));
    }

    #[test]
    fn the_autopilot_rule_counts_at_the_reset() {
        let limits = || {
            HashMap::from([
                ("open".to_string(), Plan::new(1_000)),
                (
                    "refused".to_string(),
                    Plan {
                        choice: Some(false),
                        ..Plan::new(1_000)
                    },
                ),
            ])
        };
        // The user turned the rule off after the limit: nothing starts.
        assert!(take_due(&mut limits(), false, 1_000 + GRACE_MS).is_empty());
        // The choice for one session wins over the rule.
        let due = take_due(&mut limits(), true, 1_000 + GRACE_MS);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].0, "open");
    }

    #[test]
    fn a_failed_start_gets_two_more_tries() {
        let first = Plan::new(1_000);
        let second = first.retry(100_000).unwrap();
        assert_eq!(second.resets_at + GRACE_MS, 100_000 + RETRY_MS);
        let third = second.retry(500_000).unwrap();
        assert_eq!(third.retry(900_000), None);
    }
}
