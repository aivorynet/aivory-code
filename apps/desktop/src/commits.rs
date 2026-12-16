//! The recent commits of a codebase, for the Repos screen of every look. The daemon sends them
//! with `repos/get` (subject only, 8 at most). The store asks again at most once per 30 s.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use aivory_protocol::rpc::{CodebaseRef, method};
use aivory_protocol::{CommitInfo, UnixMs};
use gpui::Context;

use crate::model::Model;

const REFRESH: Duration = Duration::from_secs(30);

#[derive(Default)]
struct Entry {
    at: Option<Instant>,
    busy: bool,
    list: Vec<CommitInfo>,
}

/// The commits per codebase id.
#[derive(Default)]
pub struct CommitStore {
    map: HashMap<String, Entry>,
}

impl Model {
    /// The cached commits of a codebase. Starts a refresh when the list is older than 30 s.
    /// A screen calls this in `render`; the refresh notifies the model when it ends.
    pub fn commits_of(&mut self, id: &str, cx: &mut Context<Self>) -> Vec<CommitInfo> {
        let e = self.commits.map.entry(id.to_string()).or_default();
        let stale = e.at.is_none_or(|t| t.elapsed() > REFRESH);
        if stale && !e.busy {
            e.busy = true;
            let task = self.call::<method::ReposGet>(CodebaseRef { id: id.to_string() }, cx);
            let id = id.to_string();
            cx.spawn(async move |this, cx| {
                let result = task.await;
                let _ = this.update(cx, |this, cx| {
                    let e = this.commits.map.entry(id).or_default();
                    e.busy = false;
                    e.at = Some(Instant::now());
                    match result {
                        Ok(detail) => e.list = detail.recent_commits,
                        Err(err) => eprintln!("aivory: repos/get failed: {err:#}"),
                    }
                    cx.notify();
                });
            })
            .detach();
        }
        self.commits
            .map
            .get(id)
            .map(|e| e.list.clone())
            .unwrap_or_default()
    }
}

/// `14 min`, `3 h`, `2 d`: the age of a commit in short form.
pub fn age(now: UnixMs, at: UnixMs) -> String {
    let minutes = (now - at).max(0) / 60_000;
    match minutes {
        0 => "now".to_string(),
        1..=59 => format!("{minutes} min"),
        60..=1439 => format!("{} h", minutes / 60),
        _ => format!("{} d", minutes / 1440),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_read_short() {
        assert_eq!(age(0, 0), "now");
        assert_eq!(age(14 * 60_000, 0), "14 min");
        assert_eq!(age(3 * 3_600_000, 0), "3 h");
        assert_eq!(age(2 * 86_400_000, 0), "2 d");
    }
}
