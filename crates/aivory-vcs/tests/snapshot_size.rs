//! The size guard and the retention of the turn snapshots, on temporary Git repositories
//! (synthetic data only).

use std::fs;
use std::path::Path;
use std::process::Command;

use aivory_vcs::{
    ChangeStatus, GitSync, GitVcs, Ledger, RetentionPolicy, SnapshotLimits, SnapshotRequest,
    SyncVcs, Turn, Vcs, WipRef, finish_turn, revert_turn,
};
use rusqlite::Connection;
use tempfile::TempDir;

const DAY: i64 = 24 * 60 * 60;
const NOW: i64 = 2_000_000_000;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A repository on `main` without a commit.
fn empty_repo() -> TempDir {
    let tmp = tempfile::tempdir().expect("temp dir");
    let d = tmp.path();
    git(d, &["init", "-q", "-b", "main", "."]);
    for (key, value) in [
        ("user.name", "Test User"),
        ("user.email", "test@example.invalid"),
        ("core.autocrlf", "false"),
        ("commit.gpgsign", "false"),
    ] {
        git(d, &["config", key, value]);
    }
    tmp
}

/// A repository with one commit: `src/main.rs` and a large tracked file.
fn repo() -> TempDir {
    let tmp = empty_repo();
    let d = tmp.path();
    write(d, "src/main.rs", b"fn main() {}\n");
    write(d, "assets/big.bin", &[1; 2_000]);
    git(d, &["add", "-A"]);
    git(d, &["commit", "-q", "-m", "base"]);
    tmp
}

fn write(dir: &Path, rel: &str, content: &[u8]) {
    let path = dir.join(rel);
    fs::create_dir_all(path.parent().expect("parent")).expect("create dirs");
    fs::write(path, content).expect("write file");
}

fn small() -> GitVcs {
    GitVcs::new().with_limits(SnapshotLimits {
        file_bytes: 1_000,
        total_bytes: 3_000,
        total_files: 10,
    })
}

fn snap(vcs: &GitVcs, dir: &Path, session: &str, n: u32, time: i64) -> String {
    let req = SnapshotRequest {
        session: session.to_owned(),
        n,
        provider: "claude".to_owned(),
        time: Some(time),
        ..SnapshotRequest::default()
    };
    vcs.snapshot(dir, &req)
        .expect("snapshot")
        .expect("a change")
        .commit
}

fn files(dir: &Path, rev: &str) -> Vec<String> {
    git(dir, &["ls-tree", "-r", "--name-only", rev])
        .lines()
        .map(str::to_owned)
        .collect()
}

fn turn(session: &str, n: u32) -> Turn {
    Turn {
        session_id: session.to_owned(),
        n,
        provider: "claude".to_owned(),
        prompt_source: "human".to_owned(),
        ended_at: NOW + i64::from(n),
        ..Turn::default()
    }
}

#[test]
fn large_untracked_data_stays_out_and_tracked_files_stay_in() {
    let tmp = repo();
    let d = tmp.path();
    write(d, "assets/big.bin", &[2; 2_500]);
    write(d, "src/new.rs", b"// new\n");
    write(d, "film.mp4", &[3; 1_001]);
    for i in 0..20 {
        write(d, &format!("out/frames/{i}.png"), &[i; 50]);
    }
    let commit = snap(&small(), d, "S-1", 0, NOW);
    assert_eq!(
        files(d, &commit),
        ["assets/big.bin", "src/main.rs", "src/new.rs"]
    );
    let size = git(d, &["cat-file", "-s", &format!("{commit}:assets/big.bin")]);
    assert_eq!(size, "2500", "the snapshot has the new content");
}

#[test]
fn a_repository_without_a_commit_has_the_guard_too() {
    let tmp = empty_repo();
    let d = tmp.path();
    write(d, "a.txt", b"a");
    write(d, "model.gguf", &[1; 5_000]);
    let commit = snap(&small(), d, "S-1", 0, NOW);
    assert_eq!(files(d, &commit), ["a.txt"]);
}

#[test]
fn a_lost_index_keeps_the_tracked_files() {
    let tmp = repo();
    let d = tmp.path();
    fs::remove_file(d.join(".git/index")).expect("remove the index");
    write(d, "src/new.rs", b"// new\n");
    let commit = snap(&small(), d, "S-1", 0, NOW);
    assert_eq!(
        files(d, &commit),
        ["assets/big.bin", "src/main.rs", "src/new.rs"]
    );
}

#[test]
fn a_nested_repository_stays_out() {
    let tmp = repo();
    let d = tmp.path();
    write(d, "nested/file.txt", b"x");
    git(&d.join("nested"), &["init", "-q", "."]);
    write(d, "src/new.rs", b"// new\n");
    let vcs = small();
    let commit = snap(&vcs, d, "S-1", 0, NOW);
    assert!(!files(d, &commit).iter().any(|f| f.starts_with("nested")));
    // The folder is a normal folder now. A restore must not remove it.
    fs::remove_dir_all(d.join("nested/.git")).expect("remove .git");
    vcs.restore(d, &commit).expect("restore");
    assert!(d.join("nested/file.txt").exists());
}

#[test]
fn an_untracked_lfs_file_never_reaches_the_lfs_store() {
    let tmp = repo();
    let d = tmp.path();
    // A filter that leaves a mark when it runs. The test needs no git-lfs.
    git(d, &["config", "filter.lfs.clean", "tee -a .git/filter-ran"]);
    git(d, &["config", "filter.lfs.smudge", "cat"]);
    write(d, ".gitattributes", b"*.psd filter=lfs\n");
    write(d, "art.psd", b"pixels");
    let commit = snap(&small(), d, "S-1", 0, NOW);
    assert!(!files(d, &commit).contains(&"art.psd".to_owned()));
    assert!(files(d, &commit).contains(&".gitattributes".to_owned()));
    assert!(!d.join(".git/filter-ran").exists());
    // A tracked file still uses the filter, so it compares equal to the commit.
    git(d, &["add", "art.psd"]);
    let commit = snap(&small(), d, "S-1", 1, NOW);
    assert!(files(d, &commit).contains(&"art.psd".to_owned()));
}

#[test]
fn a_revert_never_deletes_a_file_that_the_snapshot_left_out() {
    let tmp = repo();
    let d = tmp.path();
    let conn = Connection::open_in_memory().expect("sqlite");
    let ledger = Ledger::new(&conn).expect("ledger");
    let vcs = small();
    write(d, "notes.txt", &[1; 1_500]);
    for i in 0..20 {
        write(d, &format!("out/{i}.png"), &[i; 10]);
    }
    finish_turn(&vcs, &ledger, d, turn("S-1", 0)).expect("baseline");
    // Both fall below the limits now, so the next snapshot takes them.
    write(d, "notes.txt", &[1; 100]);
    for i in 5..20 {
        fs::remove_file(d.join(format!("out/{i}.png"))).expect("remove");
    }
    write(d, "src/main.rs", b"fn main() { run(); }\n");
    write(d, "src/new.rs", b"// new\n");
    let done = finish_turn(&vcs, &ledger, d, turn("S-1", 1)).expect("turn");
    let paths: Vec<&str> = done.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, ["src/main.rs", "src/new.rs"], "only real changes");

    revert_turn(&vcs, &ledger, d, "S-1", 1, NOW).expect("revert");
    assert!(d.join("notes.txt").exists() && d.join("out/0.png").exists());
    assert!(!d.join("src/new.rs").exists(), "a new file goes away");
    assert_eq!(
        fs::read(d.join("src/main.rs")).expect("read"),
        b"fn main() {}\n"
    );
}

#[test]
fn a_file_that_grows_over_the_limit_is_not_a_delete() {
    let tmp = repo();
    let d = tmp.path();
    let vcs = small();
    write(d, "log.txt", b"short");
    let before = snap(&vcs, d, "S-1", 0, NOW);
    write(d, "log.txt", &[1; 4_000]);
    write(d, "src/new.rs", b"// new\n");
    let workdir = vcs.diff_workdir(d, &before).expect("diff");
    let after = snap(&vcs, d, "S-1", 1, NOW);
    let trees = vcs.diff_trees(d, Some(&before), &after).expect("diff");
    for changes in [workdir, trees] {
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].path, "src/new.rs");
        assert_eq!(changes[0].status, ChangeStatus::Added);
    }
    // The snapshot has the old text, so a restore brings it back.
    vcs.restore(d, &before).expect("restore");
    assert_eq!(fs::read(d.join("log.txt")).expect("read"), b"short");
}

#[test]
fn old_sessions_go_and_everything_else_stays() {
    let tmp = repo();
    let d = tmp.path();
    let vcs = GitVcs::new();
    let conn = Connection::open_in_memory().expect("sqlite");
    let ledger = Ledger::new(&conn).expect("ledger");
    write(d, "one.txt", b"1");
    let old = snap(&vcs, d, "old", 0, NOW - 20 * DAY);
    // A long session: its first snapshot is old, its latest is not.
    write(d, "two.txt", b"2");
    snap(&vcs, d, "long", 0, NOW - 20 * DAY);
    write(d, "three.txt", b"3");
    snap(&vcs, d, "long", 1, NOW - DAY);
    ledger
        .record_turn(&Turn {
            snapshot_ref: Some(old.clone()),
            ..turn("old", 1)
        })
        .expect("record");
    git(d, &["update-ref", "refs/aivory/wip/node/old", &old]);
    git(d, &["tag", "keep"]);
    let others = |d: &Path| {
        let all = git(d, &["for-each-ref"]);
        all.lines()
            .filter(|l| !l.contains("refs/aivory/turns/"))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let refs_before = others(d);
    let status_before = git(d, &["status", "--porcelain"]);

    let repo_dir = vcs.common_dir(d).expect("common dir");
    let policy = RetentionPolicy::default();
    let pruned = vcs.prune_snapshots(&repo_dir, NOW, &policy).expect("prune");
    assert_eq!(pruned.sessions, ["old"]);
    assert_eq!(pruned.commits, [old]);
    assert!(vcs.list_snapshots(d, "old").expect("list").is_empty());
    assert_eq!(vcs.list_snapshots(d, "long").expect("list").len(), 2);
    assert_eq!(others(d), refs_before);
    assert_eq!(git(d, &["status", "--porcelain"]), status_before);

    ledger.forget_snapshots(&pruned.commits).expect("forget");
    let kept = ledger.get_turn("old", 1).expect("read").expect("the turn");
    assert_eq!(kept.snapshot_ref, None);

    let again = vcs.prune_snapshots(&repo_dir, NOW, &policy).expect("prune");
    assert!(again.sessions.is_empty());
}

#[test]
fn the_size_limit_removes_the_oldest_sessions_first() {
    let tmp = repo();
    let d = tmp.path();
    let vcs = GitVcs::new();
    // Bytes that do not compress: each session holds about 20 kB.
    let mut x = 1_u32;
    for i in 0..5 {
        let noise: Vec<u8> = (0..20_000)
            .map(|_| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (x >> 24) as u8
            })
            .collect();
        write(d, "noise.bin", &noise);
        snap(&vcs, d, &format!("S-{i}"), 0, NOW - 100 + i);
    }
    let policy = RetentionPolicy {
        max_bytes: 50_000,
        ..RetentionPolicy::default()
    };
    let pruned = vcs.prune_snapshots(d, NOW, &policy).expect("prune");
    assert_eq!(pruned.sessions, ["S-0", "S-1", "S-2"]);
    assert!(pruned.bytes > 50_000);
    let left = vcs.snapshot_sessions(d).expect("sessions");
    assert!(vcs.snapshot_bytes(d, &left).expect("bytes") <= policy.max_bytes);
}

#[test]
fn data_that_another_hidden_ref_keeps_does_not_count() {
    let tmp = repo();
    let d = tmp.path();
    let vcs = GitVcs::new();
    write(d, "render.bin", &[7; 5_000]);
    let commit = snap(&vcs, d, "old", 0, NOW - 20 * DAY);
    git(d, &["update-ref", "refs/hold/models", &commit]);
    let pruned = vcs
        .prune_snapshots(d, NOW, &RetentionPolicy::default())
        .expect("prune");
    assert_eq!(pruned.sessions, ["old"]);
    assert_eq!(pruned.bytes, 0, "the other ref still needs the data");
    assert_eq!(git(d, &["rev-parse", "refs/hold/models"]), commit);
}

#[test]
fn garbage_collection_returns_the_space_after_the_grace_time() {
    let tmp = repo();
    let d = tmp.path();
    let vcs = GitVcs::new();
    write(d, "render.bin", &[7; 5_000]);
    let commit = snap(&vcs, d, "old", 0, NOW - 20 * DAY);
    let blob = git(d, &["rev-parse", &format!("{commit}:render.bin")]);
    vcs.prune_snapshots(d, NOW, &RetentionPolicy::default())
        .expect("prune");
    let exists = || {
        Command::new("git")
            .current_dir(d)
            .args(["cat-file", "-e", &blob])
            .output()
            .expect("run git")
            .status
            .success()
    };
    let file = d.join(".git/objects").join(&blob[..2]).join(&blob[2..]);
    let loose = fs::read(&file).expect("the loose object");
    vcs.collect_garbage(d).expect("gc");
    assert!(exists(), "a new object stays for the grace time");
    git(d, &["config", "gc.pruneExpire", "now"]);
    vcs.collect_garbage(d).expect("gc");
    assert!(!exists(), "the object is gone");
    // An object that is older than the grace time goes at the first run.
    git(d, &["config", "--unset", "gc.pruneExpire"]);
    fs::create_dir_all(file.parent().expect("parent")).expect("create dirs");
    fs::write(&file, loose).expect("write the object");
    assert!(exists());
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(15 * 24 * 60 * 60);
    fs::File::options()
        .write(true)
        .open(&file)
        .and_then(|f| f.set_modified(old))
        .expect("set the time");
    vcs.collect_garbage(d).expect("gc");
    assert!(!exists(), "the old object is gone");
    assert!(d.join("render.bin").exists());
    git(d, &["fsck", "--strict"]);
}

#[test]
fn the_wip_state_has_the_guard_and_keeps_local_large_files() {
    let tmp = repo();
    let d = tmp.path();
    write(d, "src/new.rs", b"// new\n");
    write(d, "film.mp4", &vec![1; 11 * 1024 * 1024]);
    let wip = WipRef {
        node: "n1".into(),
        session: "s1".into(),
    };
    let sync = GitSync::new();
    let commit = sync.commit_wip(d, &wip, "wip").expect("wip").expect("id");
    assert_eq!(
        files(d, &commit),
        ["assets/big.bin", "src/main.rs", "src/new.rs"]
    );
    write(d, "src/later.rs", b"// later\n");
    sync.apply_wip(d, &wip).expect("apply");
    assert!(d.join("film.mp4").exists());
    assert!(!d.join("src/later.rs").exists());
}
