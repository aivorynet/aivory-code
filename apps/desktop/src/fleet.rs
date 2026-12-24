//! The computers of the user and their jobs (`peers/list`, `work/list`), for every look.
//!
//! A user with one computer sees nothing of this: [`Fleet::label`] is `None` until another
//! computer is paired.

use std::time::Duration;

use aivory_protocol::Pane;
use aivory_protocol::mesh::Peer;
use aivory_protocol::rpc::{Empty, method};
use aivory_protocol::work::{WorkJob, WorkState};
use gpui::prelude::*;
use gpui::{Context, Div, SharedString, Stateful, Task};

use crate::model::Model;
use crate::roster::View;
use crate::ui;

/// How to add a computer, in the order of the steps.
pub const HOW_TO_PAIR: [&str; 3] = [
    "Install AIVory Code on the other computer and start it.",
    "Here: Settings > Computers > Invite a computer. This copies a link. Send it to the other \
     computer.",
    "There: copy the link, then Settings > Computers > Join with the copied link.",
];

/// How often the app looks, with and without paired computers.
const EVERY: Duration = Duration::from_secs(4);
const RARE: Duration = Duration::from_secs(30);
/// Until this time (ms) a new computer can join: the app looks more often.
static EXPECTS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

/// An invite is open: show the new computer soon after it joins.
pub fn expect_peer() {
    EXPECTS.store(
        chrono::Utc::now().timestamp_millis() + 10 * 60 * 1000,
        std::sync::atomic::Ordering::Release,
    );
}

fn expects() -> bool {
    chrono::Utc::now().timestamp_millis() < EXPECTS.load(std::sync::atomic::Ordering::Acquire)
}

/// The choices of "Run on": this computer, then automatic and each computer that is online.
/// Only this computer: no other one is online.
pub fn places(model: &Model) -> Vec<(Option<String>, String)> {
    let mut all = vec![(None, "This computer".to_string())];
    let online: Vec<&Peer> = model.fleet.peers.iter().filter(|p| p.online).collect();
    if !online.is_empty() {
        all.push((Some("auto".into()), "Automatic".into()));
    }
    all.extend(online.iter().map(|p| (Some(p.id.clone()), name(p))));
    all
}

/// The words for the computer of a task (`auto`, a node id, or its start). `None`: this one.
pub fn node_name(model: &Model, node: Option<&str>) -> Option<String> {
    let node = node?;
    if node == "auto" {
        return Some("the best free computer".into());
    }
    Some(
        model
            .fleet
            .peers
            .iter()
            .find(|p| p.id.starts_with(node))
            .map_or_else(|| "another computer".to_string(), name),
    )
}
/// A failed job shows this long, in ms.
const NEWS: i64 = 10 * 60 * 1000;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Fleet {
    pub peers: Vec<Peer>,
    pub jobs: Vec<WorkJob>,
}

impl Fleet {
    /// The other computers, and this one.
    pub fn count(&self) -> usize {
        self.peers.len() + 1
    }

    pub fn running(&self) -> usize {
        self.jobs.iter().filter(|j| !j.state.over()).count()
    }

    /// A command failed in the last minutes.
    fn failed(&self) -> bool {
        let now = chrono::Utc::now().timestamp_millis();
        self.jobs.iter().any(|j| {
            j.state == WorkState::Failed && j.ended.is_some_and(|t| (0..NEWS).contains(&(now - t)))
        })
    }

    /// `office-pc · 1 command`, or `3 computers · 1 command` with more of them. `None`: no other computer
    /// is paired.
    pub fn label(&self) -> Option<String> {
        let who = self.who()?;
        Some(match self.news() {
            Some(news) => format!("{who} · {news}"),
            None => who,
        })
    }

    /// The label for a narrow bar: the news, or the computers when there is none.
    pub fn short(&self) -> Option<String> {
        let who = self.who()?;
        Some(self.news().unwrap_or_else(|| cut(&who, 14)))
    }

    fn who(&self) -> Option<String> {
        match self.peers.as_slice() {
            [] => None,
            [one] => Some(name(one)),
            _ => Some(format!("{} computers", self.count())),
        }
    }

    fn news(&self) -> Option<String> {
        let jobs = self.running();
        let lost = self
            .jobs
            .iter()
            .filter(|j| j.state == WorkState::LinkLost)
            .count();
        let off = self.peers.iter().filter(|p| !p.online).count();
        if self.failed() {
            Some("command failed".into())
        } else if lost > 0 {
            Some("link lost".into())
        } else if jobs > 0 {
            Some(format!(
                "{jobs} command{}",
                if jobs == 1 { "" } else { "s" }
            ))
        } else if off > 0 {
            Some(if self.peers.len() == 1 {
                "offline".into()
            } else {
                format!("{off} offline")
            })
        } else {
            None
        }
    }
}

/// The first characters of a name, with `…` when some are missing.
fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.into();
    }
    let head: String = text.chars().take(max - 1).collect();
    format!("{head}…")
}

/// The entry of a look: its own element with the count. A click shows the jobs while one runs,
/// and the computers at other times.
pub fn entry(
    id: &'static str,
    model: &Model,
    look: impl FnOnce(String) -> Div,
) -> Option<Stateful<Div>> {
    button(id, model, model.fleet.label()?, look)
}

/// The same entry for a bar with little room.
pub fn entry_short(
    id: &'static str,
    model: &Model,
    look: impl FnOnce(String) -> Div,
) -> Option<Stateful<Div>> {
    button(id, model, model.fleet.short()?, look)
}

fn button(
    id: &'static str,
    model: &Model,
    text: String,
    look: impl FnOnce(String) -> Div,
) -> Option<Stateful<Div>> {
    let view = if model.fleet.running() > 0 {
        View::Jobs
    } else {
        View::Computers
    };
    Some(
        look(text)
            .id(SharedString::from(id))
            .cursor_pointer()
            .tooltip(ui::tip("Your computers and the commands on them"))
            .on_click(move |_, _, cx| crate::roster::open_view(view, cx)),
    )
}

/// Read the computers and the jobs again and again.
pub fn watch(cx: &mut Context<Model>) -> Task<()> {
    cx.spawn(async move |this, cx| {
        let mut left = Duration::ZERO;
        loop {
            if !left.is_zero() && !expects() {
                let step = left.min(Duration::from_secs(2));
                cx.background_executor().timer(step).await;
                left -= step;
                continue;
            }
            let Ok(wait) = this.update(cx, |m, cx| {
                refresh(m, cx);
                if m.fleet.peers.is_empty() {
                    RARE
                } else {
                    EVERY
                }
            }) else {
                return;
            };
            // The first answer comes after the link is up.
            let wait = if this.read_with(cx, |m, _| m.info.is_none()).unwrap_or(false) {
                Duration::from_secs(1)
            } else {
                wait
            };
            left = wait;
            if expects() {
                cx.background_executor().timer(Duration::from_secs(2)).await;
            }
        }
    })
}

/// Read the computers and the jobs now.
pub fn refresh(model: &mut Model, cx: &mut Context<Model>) {
    if model.demo || model.info.is_none() {
        if model.demo && model.fleet.peers.is_empty() && demo_on() {
            model.fleet = demo(model.war.as_ref().map_or(0, |w| w.now));
            // One session works on the other computer.
            let there = model.war.as_mut().and_then(|w| {
                w.sessions
                    .iter_mut()
                    .find(|s| s.state == aivory_protocol::SessionState::Working)
            });
            if let Some(s) = there {
                s.machine = Some("STUDIO".into());
            }
            cx.notify();
        }
        return;
    }
    let peers = model.call::<method::PeersList>(Empty {}, cx);
    let jobs = model.call::<method::WorkList>(Empty {}, cx);
    cx.spawn(async move |this, cx| {
        // An error is the state of a daemon without the link: no other computer.
        let peers = peers.await.map(|l| l.peers).unwrap_or_default();
        let jobs = jobs.await.map(|l| l.jobs).unwrap_or_default();
        let next = Fleet { peers, jobs };
        let _ = this.update(cx, |m, cx| {
            if m.fleet != next {
                m.fleet = next;
                cx.notify();
            }
        });
    })
    .detach();
}

/// `AIVORY_DEMO_COMPUTERS=1`: the demo shows other computers (screenshot runs).
fn demo_on() -> bool {
    std::env::var("AIVORY_DEMO_COMPUTERS").is_ok_and(|v| !v.is_empty() && v != "0")
}

fn demo(now: i64) -> Fleet {
    let state = |os: &str, cores: u32, total: u64, free: u64, jobs: u32, tools: &[&str]| {
        serde_json::json!({
            "running": 0, "maxRunning": 4, "queued": 0,
            "providers": ["claude", "codex"], "codebases": [],
            "caps": ["work/1"], "accepts": "commands", "jobs": jobs, "maxJobs": 1,
            "minFreeMb": 4096,
            "facts": { "os": os, "arch": "x86_64", "cores": cores, "memTotalMb": total * 1024,
                "memFreeMb": free * 1024, "loadPct": 12, "diskFreeMb": 314_000, "tools": tools },
        })
    };
    let min = 60_000;
    let value = serde_json::json!({
        "peers": [
            { "id": "a1".repeat(32), "name": "STUDIO", "os": "windows", "version": "2026.4.0",
              "pairedAt": 0, "online": true, "path": "direct", "rttMs": 1, "right": "commands",
              "state": state("windows", 16, 32, 19, 1, &["cargo", "docker", "git", "java", "node"]) },
            { "id": "b2".repeat(32), "name": "attic-server", "os": "linux", "version": "2026.4.0",
              "pairedAt": 0, "online": false, "right": "sessions", "lastSeen": now - 95 * min,
              "state": state("linux", 8, 16, 11, 0, &["cargo", "docker", "git"]) },
        ],
        "jobs": [
            { "id": "j7d02", "command": "cargo test --workspace", "folder": "C:/work/shop",
              "project": "shop", "node": "a1".repeat(32), "nodeName": "STUDIO", "state": "running",
              "created": now - 6 * min, "started": now - 5 * min, "files": 812, "sendBytes": 48_200,
              "sentBytes": 48_200, "lastLine": "test checkout::pays_once ... ok", "logBytes": 48_120 },
            { "id": "j5c11", "command": "npm run build", "folder": "C:/work/shop",
              "project": "shop", "node": "a1".repeat(32), "nodeName": "STUDIO", "state": "done",
              "created": now - 41 * min, "started": now - 40 * min, "ended": now - 38 * min,
              "exitCode": 0, "lastLine": "built in 1m 52s",
              "results": [{ "path": "dist/app.js", "bytes": 412_880 }] },
            { "id": "j4a90", "command": "gradle test", "folder": "C:/work/plugin",
              "project": "plugin", "node": "local", "nodeName": "this computer", "state": "failed",
              "why": "STUDIO is busy", "created": now - 130 * min, "started": now - 130 * min,
              "ended": now - 121 * min, "exitCode": 1, "lastLine": "3 tests failed" },
        ],
    });
    Fleet {
        peers: serde_json::from_value(value["peers"].clone()).unwrap_or_default(),
        jobs: serde_json::from_value(value["jobs"].clone()).unwrap_or_default(),
    }
}

/// Where a session works: the codebase, and the computer when it is another one.
pub trait Place {
    /// `shop`, or `shop on office-pc`.
    fn place(&self) -> String;
}

impl Place for Pane {
    fn place(&self) -> String {
        match &self.machine {
            Some(machine) => format!("{} on {machine}", self.codebase),
            None => self.codebase.clone(),
        }
    }
}

/// The name of a peer, or the start of its id.
pub fn name(p: &Peer) -> String {
    if p.name.is_empty() {
        p.id.chars().take(8).collect()
    } else {
        p.name.clone()
    }
}

/// `windows · 16 cores · 19 of 32 GB free · cargo, node`.
pub fn facts(p: &Peer) -> String {
    let Some(f) = p.state.as_ref().and_then(|s| s.facts.as_ref()) else {
        return if p.os.is_empty() {
            "unknown system".into()
        } else {
            p.os.clone()
        };
    };
    let mut parts = vec![
        f.os.clone(),
        format!("{} cores", f.cores),
        format!(
            "{} of {} GB free",
            f.mem_free_mb / 1024,
            f.mem_total_mb.div_ceil(1024)
        ),
    ];
    if !f.tools.is_empty() {
        parts.push(f.tools.join(", "));
    }
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_computer_shows_nothing() {
        assert_eq!(Fleet::default().label(), None);
    }

    #[test]
    fn the_label_names_the_most_important_thing() {
        let mut f = demo(1_000_000_000);
        assert_eq!(f.peers.len(), 2);
        assert_eq!(f.jobs.len(), 3);
        assert_eq!(f.label().as_deref(), Some("3 computers · 1 command"));
        assert_eq!(f.short().as_deref(), Some("1 command"));
        assert_eq!(cut("a-very-long-computer", 14), "a-very-long-c…");
        f.jobs[0].state = WorkState::LinkLost;
        assert_eq!(f.label().as_deref(), Some("3 computers · link lost"));
        f.jobs[0].state = WorkState::Failed;
        f.jobs[0].ended = Some(chrono::Utc::now().timestamp_millis() - 1000);
        assert_eq!(f.label().as_deref(), Some("3 computers · command failed"));
        f.jobs.clear();
        assert_eq!(f.label().as_deref(), Some("3 computers · 1 offline"));
        f.peers.remove(0);
        assert_eq!(f.label().as_deref(), Some("attic-server · offline"));
        f = demo(1_000_000_000);
        assert!(facts(&f.peers[0]).starts_with("windows · 16 cores · 19 of 32 GB free"));
    }
}
