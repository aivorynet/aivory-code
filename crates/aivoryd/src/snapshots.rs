//! The cleanup service of the turn snapshots.
//!
//! The ledger writes a hidden commit at each turn end ([`crate::ledger`]). One thread removes old
//! ones: shortly after the daemon start and then every [`EVERY`], for each repository that the
//! daemon knows. The rules are in [`RetentionPolicy`]. When the removed snapshots held much data,
//! the thread also runs `git gc`, because Git alone does not start it for a few large files.
//!
//! The table `snapshot_repo` of `aivory.db` keeps the repositories, so that a repository gets its
//! cleanup also when no session works in it any more.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

use aivory_vcs::{GitVcs, Pruned, RetentionPolicy};
use rusqlite::{Connection, OptionalExtension, params};

use crate::ledger::{now_secs, open, with_ledger};

const FIRST_AFTER: Duration = Duration::from_secs(5 * 60);
const EVERY: Duration = Duration::from_secs(6 * 60 * 60);
const DAY: i64 = 24 * 60 * 60;
/// Less removed data than this waits for the automatic `git gc` of Git.
const GC_MIN_BYTES: i64 = 50 * 1024 * 1024;
/// Time between two runs of `git gc` in a repository.
const GC_EVERY_SECS: i64 = 7 * DAY;
/// Git keeps unreachable objects for two weeks. A `git gc` after this time removes the last ones.
const GC_GRACE_SECS: i64 = 15 * DAY;

/// Start the service. Send a checkout folder to add its repository. The thread ends when every
/// sender is gone.
pub fn start(db: PathBuf) -> Sender<PathBuf> {
    let (tx, rx) = channel::<PathBuf>();
    let spawned = thread::Builder::new()
        .name("aivoryd-snapshots".into())
        .spawn(move || serve(&db, &rx));
    if let Err(e) = spawned {
        eprintln!("aivoryd: cannot start the snapshot cleanup thread: {e}");
    }
    tx
}

fn serve(db: &Path, rx: &Receiver<PathBuf>) {
    let vcs = GitVcs::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut next = Instant::now() + FIRST_AFTER;
    loop {
        match rx.recv_timeout(next.saturating_duration_since(Instant::now())) {
            Ok(workdir) => {
                if seen.insert(workdir.clone())
                    && let Err(e) = note_repo(db, &vcs, &workdir)
                {
                    eprintln!("aivoryd: snapshots: {}: {e}", workdir.display());
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                clean_all(db, &vcs);
                next = Instant::now() + EVERY;
            }
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn open_state(db: &Path) -> Result<Connection, String> {
    let conn = open(db)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS snapshot_repo (
           git_dir TEXT PRIMARY KEY,
           pending_bytes INTEGER NOT NULL DEFAULT 0,
           pruned_at INTEGER NOT NULL DEFAULT 0,
           gc_at INTEGER NOT NULL DEFAULT 0
         )",
    )
    .map_err(|e| e.to_string())?;
    Ok(conn)
}

/// Add the repository of a checkout to the table. All worktrees of a repository are one entry.
pub fn note_repo(db: &Path, vcs: &GitVcs, workdir: &Path) -> Result<PathBuf, String> {
    let dir = vcs.common_dir(workdir).map_err(|e| e.to_string())?;
    open_state(db)?
        .execute(
            "INSERT OR IGNORE INTO snapshot_repo (git_dir) VALUES (?1)",
            [dir.to_string_lossy()],
        )
        .map_err(|e| e.to_string())?;
    Ok(dir)
}

fn clean_all(db: &Path, vcs: &GitVcs) {
    let dirs = open_state(db).and_then(|conn| {
        let mut stmt = conn
            .prepare("SELECT git_dir FROM snapshot_repo ORDER BY git_dir")
            .map_err(|e| e.to_string())?;
        stmt.query_map([], |r| r.get::<_, String>(0))
            .and_then(Iterator::collect::<rusqlite::Result<Vec<_>>>)
            .map_err(|e| e.to_string())
    });
    let dirs = match dirs {
        Ok(dirs) => dirs,
        Err(e) => {
            eprintln!("aivoryd: snapshots: {e}");
            return;
        }
    };
    for dir in dirs {
        match clean_repo(
            db,
            vcs,
            Path::new(&dir),
            now_secs(),
            &RetentionPolicy::default(),
        ) {
            Ok(p) if !p.sessions.is_empty() => eprintln!(
                "aivoryd: snapshots: {dir}: removed {} old sessions ({} MB)",
                p.sessions.len(),
                p.bytes / (1024 * 1024)
            ),
            Ok(_) => {}
            Err(e) => eprintln!("aivoryd: snapshots: {dir}: {e}"),
        }
    }
}

/// Remove the old snapshots of one repository, and run `git gc` when it is due.
pub fn clean_repo(
    db: &Path,
    vcs: &GitVcs,
    git_dir: &Path,
    now: i64,
    policy: &RetentionPolicy,
) -> Result<Pruned, String> {
    let conn = open_state(db)?;
    let key = git_dir.to_string_lossy();
    if !git_dir.is_dir() {
        conn.execute("DELETE FROM snapshot_repo WHERE git_dir = ?1", [&key])
            .map_err(|e| e.to_string())?;
        return Ok(Pruned::default());
    }
    let pruned = vcs
        .prune_snapshots(git_dir, now, policy)
        .map_err(|e| e.to_string())?;
    if !pruned.sessions.is_empty() {
        with_ledger(db, |l| {
            l.forget_snapshots(&pruned.commits)
                .map_err(|e| e.to_string())
        })?;
        conn.execute(
            "INSERT INTO snapshot_repo (git_dir, pending_bytes, pruned_at) VALUES (?1, ?2, ?3) \
             ON CONFLICT (git_dir) DO UPDATE SET \
             pending_bytes = pending_bytes + excluded.pending_bytes, pruned_at = excluded.pruned_at",
            params![key, i64::try_from(pruned.bytes).unwrap_or(i64::MAX / 2), now],
        )
        .map_err(|e| e.to_string())?;
    }
    let state: Option<(i64, i64, i64)> = conn
        .query_row(
            "SELECT pending_bytes, pruned_at, gc_at FROM snapshot_repo WHERE git_dir = ?1",
            [&key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    if let Some((pending, pruned_at, gc_at)) = state
        && pending >= GC_MIN_BYTES
        && now - gc_at >= GC_EVERY_SECS
    {
        // The time goes in first: a `git gc` that fails does not run again at once.
        let left = if now - pruned_at >= GC_GRACE_SECS {
            0
        } else {
            pending
        };
        conn.execute(
            "UPDATE snapshot_repo SET gc_at = ?2, pending_bytes = ?3 WHERE git_dir = ?1",
            params![key, now, left],
        )
        .map_err(|e| e.to_string())?;
        drop(conn);
        vcs.collect_garbage(git_dir).map_err(|e| e.to_string())?;
    }
    Ok(pruned)
}

/// `aivoryd snapshots`: print what the snapshots below `folders` hold, and remove the old ones
/// when `prune` is set. A folder is a checkout, or a folder of checkouts.
pub fn run_cli(
    db: Option<&Path>,
    folders: &[PathBuf],
    prune: bool,
    policy: &RetentionPolicy,
) -> Result<(), String> {
    let vcs = GitVcs::new();
    let now = now_secs();
    let mut dirs: Vec<PathBuf> = Vec::new();
    for folder in folders {
        let checkouts = if folder.join(".git").exists() {
            vec![folder.clone()]
        } else {
            std::fs::read_dir(folder)
                .map_err(|e| format!("{}: {e}", folder.display()))?
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.join(".git").exists())
                .collect()
        };
        // A broken checkout has no common folder: skip it.
        dirs.extend(checkouts.iter().filter_map(|c| vcs.common_dir(c).ok()));
    }
    dirs.sort();
    dirs.dedup();
    println!(
        "{:>8} {:>9} {:>8} {:>9}  repository",
        "sessions", "MB", "old", "old MB"
    );
    for dir in dirs {
        let report = || -> Result<Option<String>, aivory_vcs::VcsError> {
            let sessions = vcs.snapshot_sessions(&dir)?;
            if sessions.is_empty() {
                return Ok(None);
            }
            let old = sessions.partition_point(|s| s.latest < now - policy.keep_secs);
            let total = vcs.snapshot_bytes(&dir, &sessions)?;
            let kept = vcs.snapshot_bytes(&dir, &sessions[old..])?;
            let mb = |b: u64| b / (1024 * 1024);
            Ok(Some(format!(
                "{:>8} {:>9} {:>8} {:>9}  {}",
                sessions.len(),
                mb(total),
                old,
                mb(total.saturating_sub(kept)),
                dir.display()
            )))
        };
        match report() {
            Ok(Some(line)) => println!("{line}"),
            Ok(None) => continue,
            Err(e) => {
                eprintln!("aivoryd: {}: {e}", dir.display());
                continue;
            }
        }
        if prune {
            let db = db.ok_or("no data folder for the ledger")?;
            match clean_repo(db, &vcs, &dir, now, policy) {
                Ok(p) => println!("{:>38}removed {} sessions", "", p.sessions.len()),
                Err(e) => eprintln!("aivoryd: {}: {e}", dir.display()),
            }
        }
    }
    Ok(())
}
