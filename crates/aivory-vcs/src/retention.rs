//! Retention of the turn snapshots: what is old goes, and the disk space comes back.
//!
//! The snapshots of a session are a chain of parents, so a part of a chain frees nothing. The
//! unit here is the whole session. Only refs below [`TURN_REF_PREFIX`] go away. `git gc` removes
//! the objects with its normal grace time for unreachable objects (two weeks, or the
//! `gc.pruneExpire` of the user), so lost work of the user stays recoverable as before.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::error::{Result, VcsError};
use crate::git::GitVcs;
use crate::types::TURN_REF_PREFIX;

/// How long snapshots stay, and how much disk space they can use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionPolicy {
    /// A session goes when its latest snapshot is older than this (seconds).
    pub keep_secs: i64,
    /// The oldest sessions go while the snapshots of a repository hold more than this (bytes).
    pub max_bytes: u64,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            keep_secs: 7 * 24 * 60 * 60,
            max_bytes: 2 * 1024 * 1024 * 1024,
        }
    }
}

/// The snapshots of one session in a repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSnapshots {
    /// Session id.
    pub session: String,
    /// Ref name and commit of each snapshot.
    pub refs: Vec<(String, String)>,
    /// Time of the latest snapshot (Unix seconds).
    pub latest: i64,
}

/// What [`GitVcs::prune_snapshots`] removed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pruned {
    /// Session ids.
    pub sessions: Vec<String>,
    /// Snapshot commits that have no ref now.
    pub commits: Vec<String>,
    /// Disk space that only these snapshots held (bytes).
    pub bytes: u64,
}

impl GitVcs {
    /// The shared git folder of a checkout. All worktrees of a repository have the same one, and
    /// it stays when a worktree goes away. The methods of this module accept it as `repo`.
    pub fn common_dir(&self, workdir: &Path) -> Result<PathBuf> {
        let dir = self.text(
            workdir,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?;
        Ok(PathBuf::from(dir))
    }

    /// The sessions with snapshots, the oldest first.
    pub fn snapshot_sessions(&self, repo: &Path) -> Result<Vec<SessionSnapshots>> {
        let prefix = format!("{TURN_REF_PREFIX}/");
        let out = self.text(
            repo,
            &[
                "for-each-ref",
                "--format=%(refname) %(objectname) %(committerdate:unix)",
                &prefix,
            ],
        )?;
        let mut sessions: BTreeMap<String, SessionSnapshots> = BTreeMap::new();
        for line in out.lines() {
            let mut fields = line.split(' ');
            let (Some(name), Some(commit), Some(time)) =
                (fields.next(), fields.next(), fields.next())
            else {
                return Err(VcsError::Parse(format!("snapshot ref `{line}`")));
            };
            let Some((session, _)) = name.strip_prefix(&prefix).and_then(|r| r.split_once('/'))
            else {
                continue;
            };
            // A ref without a date is not a snapshot of this crate: it never counts as old.
            let time = time.parse().unwrap_or(i64::MAX);
            let entry = sessions
                .entry(session.to_owned())
                .or_insert_with(|| SessionSnapshots {
                    session: session.to_owned(),
                    refs: Vec::new(),
                    latest: time,
                });
            entry.refs.push((name.to_owned(), commit.to_owned()));
            entry.latest = entry.latest.max(time);
        }
        let mut sessions: Vec<_> = sessions.into_values().collect();
        sessions.sort_by(|a, b| (a.latest, &a.session).cmp(&(b.latest, &b.session)));
        Ok(sessions)
    }

    /// Disk space that only the snapshots of `sessions` hold (bytes): no other ref needs these
    /// objects. A removal of the snapshots can return this space.
    pub fn snapshot_bytes(&self, repo: &Path, sessions: &[SessionSnapshots]) -> Result<u64> {
        if sessions.is_empty() {
            return Ok(0);
        }
        let mut input = String::new();
        for (_, commit) in sessions.iter().flat_map(|s| &s.refs) {
            input.push_str(commit);
            input.push('\n');
        }
        let args = [
            "rev-list",
            "--objects",
            "--disk-usage",
            "--stdin",
            "--not",
            "--exclude=refs/aivory/turns/*",
            "--all",
        ];
        let out = self.run_env(repo, &args, &[], Some(input.as_bytes()))?;
        let text = String::from_utf8_lossy(&out);
        text.trim()
            .parse()
            .map_err(|_| VcsError::Parse(format!("disk usage `{}`", text.trim())))
    }

    /// Remove the snapshots of old sessions, then of the oldest sessions while the rest is above
    /// the size limit. `now` is the time in Unix seconds.
    pub fn prune_snapshots(
        &self,
        repo: &Path,
        now: i64,
        policy: &RetentionPolicy,
    ) -> Result<Pruned> {
        let sessions = self.snapshot_sessions(repo)?;
        if sessions.is_empty() {
            return Ok(Pruned::default());
        }
        let limit = now.saturating_sub(policy.keep_secs);
        let mut cut = sessions.partition_point(|s| s.latest < limit);
        let total = self.snapshot_bytes(repo, &sessions)?;
        let mut kept = self.snapshot_bytes(repo, &sessions[cut..])?;
        if kept > policy.max_bytes {
            // More removed sessions never hold more space, so a binary search finds the cut.
            let (mut low, mut high) = (cut, sessions.len());
            while high - low > 1 {
                let mid = low + (high - low) / 2;
                if self.snapshot_bytes(repo, &sessions[mid..])? > policy.max_bytes {
                    low = mid;
                } else {
                    high = mid;
                }
            }
            cut = high;
            kept = self.snapshot_bytes(repo, &sessions[cut..])?;
        }
        let old = &sessions[..cut];
        if old.is_empty() {
            return Ok(Pruned::default());
        }
        let mut input = String::new();
        for (name, commit) in old.iter().flat_map(|s| &s.refs) {
            // The old value makes the delete fail when somebody moved the ref.
            input.push_str(&format!("delete {name} {commit}\n"));
        }
        self.run_env(
            repo,
            &["update-ref", "--stdin"],
            &[],
            Some(input.as_bytes()),
        )?;
        Ok(Pruned {
            sessions: old.iter().map(|s| s.session.clone()).collect(),
            commits: old
                .iter()
                .flat_map(|s| s.refs.iter().map(|(_, c)| c.clone()))
                .collect(),
            bytes: total.saturating_sub(kept),
        })
    }

    /// Run `git gc` with the settings of the user and a small memory use. It can take minutes.
    /// Unreachable objects stay for the normal grace time.
    pub fn collect_garbage(&self, repo: &Path) -> Result<()> {
        self.run(
            repo,
            &[
                "-c",
                "pack.threads=2",
                "-c",
                "pack.windowMemory=256m",
                "gc",
                "--quiet",
            ],
        )
        .map(|_| ())
    }
}
