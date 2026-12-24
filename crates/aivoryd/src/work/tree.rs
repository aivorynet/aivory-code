//! The state of a project folder: which files go to another machine, with a hash for each.
//!
//! The walk follows the ignore files of the VCS and `.aivoryignore`, and works without the
//! `git` program. VCS folders, build folders and files that can hold secrets stay here. The
//! root hash names the state: two folders with the same root have the same files.

use std::collections::{BTreeMap, HashMap};
use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

/// The own ignore file of a project, with the rules of `.gitignore`.
pub const IGNORE_FILE: &str = ".aivoryignore";
/// The most files of one folder state.
pub const MAX_FILES: usize = 1_000_000;

/// Folders that never travel, at every depth.
const SKIP_DIRS: &[&str] = &[".git", ".hg", ".svn", ".jj", "node_modules", ".gradle"];

/// One file or link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Relative, with `/`.
    pub path: String,
    pub size: u64,
    /// BLAKE3 of the content, or of the target of a link (64 hex characters).
    pub hash: String,
    pub exec: bool,
    /// The target of a symbolic link.
    pub link: Option<String>,
}

/// The state of a folder.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tree {
    /// Sorted by path.
    pub entries: Vec<Entry>,
}

/// What a scan found.
#[derive(Debug, Clone, Default)]
pub struct Scan {
    pub tree: Tree,
    /// Files that did not go along, `path (reason)`.
    pub left_out: Vec<String>,
}

/// Size and time of a file when its hash was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    pub size: u64,
    pub mtime: u128,
}

impl Stamp {
    pub fn of(meta: &Metadata) -> Self {
        Self {
            size: meta.len(),
            mtime: meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos()),
        }
    }
}

/// The hashes of the last scan. A file with the same size and time keeps its hash.
#[derive(Debug, Clone, Default)]
pub struct Cache {
    files: HashMap<String, (Stamp, String)>,
}

impl Cache {
    /// One line per file: hash, size, time, path.
    pub fn load(file: &Path) -> Self {
        let mut files = HashMap::new();
        for line in std::fs::read_to_string(file).unwrap_or_default().lines() {
            let mut p = line.splitn(4, ' ');
            if let (Some(hash), Some(size), Some(mtime), Some(path)) =
                (p.next(), p.next(), p.next(), p.next())
                && let (Ok(size), Ok(mtime)) = (size.parse(), mtime.parse())
                && hash.len() == 64
            {
                files.insert(path.to_string(), (Stamp { size, mtime }, hash.to_string()));
            }
        }
        Self { files }
    }

    pub fn save(&self, file: &Path) -> io::Result<()> {
        let mut text = String::with_capacity(self.files.len() * 120);
        for (path, (stamp, hash)) in &self.files {
            // A line break in a name would break the file. Such a file gets a new hash each time.
            if !path.contains('\n') {
                text.push_str(&format!("{hash} {} {} {path}\n", stamp.size, stamp.mtime));
            }
        }
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let part = file.with_extension("part");
        std::fs::write(&part, text)?;
        std::fs::rename(&part, file)
    }

    pub fn hash(&self, path: &str, stamp: Stamp) -> Option<&str> {
        self.files
            .get(path)
            .filter(|(s, _)| *s == stamp)
            .map(|(_, h)| h.as_str())
    }

    pub fn put(&mut self, path: &str, stamp: Stamp, hash: &str) {
        self.files
            .insert(path.to_string(), (stamp, hash.to_string()));
    }

    pub fn remove(&mut self, path: &str) {
        self.files.remove(path);
    }

    pub fn paths(&self) -> impl Iterator<Item = &String> {
        self.files.keys()
    }
}

impl Tree {
    pub fn bytes(&self) -> u64 {
        self.entries.iter().map(|e| e.size).sum()
    }

    /// The id of the state (32 hex characters).
    pub fn root(&self) -> String {
        let mut h = blake3::Hasher::new();
        for e in &self.entries {
            h.update(e.line().as_bytes());
        }
        h.finalize().to_hex()[..32].to_string()
    }

    /// The text form for the other machine: one line per entry.
    pub fn to_text(&self) -> String {
        self.entries.iter().map(Entry::line).collect()
    }

    /// Read the text form. It refuses a path that leaves the folder.
    pub fn from_text(text: &str) -> Result<Self, String> {
        let mut entries = Vec::new();
        for line in text.split_terminator('\0') {
            let mut p = line.splitn(5, '\t');
            let (Some(kind), Some(size), Some(hash), Some(link), Some(path)) =
                (p.next(), p.next(), p.next(), p.next(), p.next())
            else {
                return Err("the file list is damaged".into());
            };
            if !safe_rel(path) || hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(format!("the file list has a bad entry: {path}"));
            }
            entries.push(Entry {
                path: path.to_string(),
                size: size.parse().map_err(|_| "bad size in the file list")?,
                hash: hash.to_string(),
                exec: kind == "x",
                link: (kind == "l").then(|| link.to_string()),
            });
            if entries.len() > MAX_FILES {
                return Err("too many files".into());
            }
        }
        Ok(Self { entries })
    }
}

impl Entry {
    fn line(&self) -> String {
        let kind = match (&self.link, self.exec) {
            (Some(_), _) => "l",
            (None, true) => "x",
            (None, false) => "f",
        };
        format!(
            "{kind}\t{}\t{}\t{}\t{}\0",
            self.size,
            self.hash,
            self.link.as_deref().unwrap_or_default(),
            self.path
        )
    }
}

/// A relative path with `/` and plain names only: it cannot leave its folder.
pub fn safe_rel(path: &str) -> bool {
    if path.is_empty() || path.starts_with('/') || path.contains(['\\', '\0']) {
        return false;
    }
    if cfg!(windows) && path.contains(':') {
        return false;
    }
    path.split('/')
        .all(|p| !p.is_empty() && p != "." && p != "..")
        && Path::new(path)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

/// A link target that stays in the folder.
fn safe_link(path: &str, target: &str) -> bool {
    if target.contains(['\\', '\0', '\t']) || target.starts_with('/') || target.contains(':') {
        return false;
    }
    let mut depth = path.split('/').count() as i64 - 1;
    for part in target.split('/') {
        match part {
            ".." => depth -= 1,
            "" | "." => {}
            _ => depth += 1,
        }
        if depth < 0 {
            return false;
        }
    }
    true
}

/// The file can hold a password or a key, by its name.
pub fn secret(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    let example = ["example", "sample", "template", "dist"]
        .iter()
        .any(|w| name.ends_with(w));
    if name == ".env" || name.starts_with(".env.") || name.ends_with(".env") {
        return !example;
    }
    let ending = [
        ".pem",
        ".key",
        ".p8",
        ".p12",
        ".pfx",
        ".jks",
        ".keystore",
        ".ppk",
        ".kdbx",
    ];
    ending.iter().any(|e| name.ends_with(e))
        || matches!(
            name.as_str(),
            ".npmrc" | ".netrc" | "_netrc" | ".pypirc" | ".git-credentials" | "credentials"
        )
        || (name.starts_with("id_")
            && ["rsa", "dsa", "ecdsa", "ed25519"]
                .iter()
                .any(|k| name[3..] == **k))
        || (name.ends_with(".json")
            && (name.starts_with("credentials") || name.starts_with("service-account")))
}

/// Why Windows cannot store the path. `None`: it can.
pub fn bad_on_windows(path: &str) -> Option<&'static str> {
    for part in path.split('/') {
        if part.ends_with(['.', ' ']) {
            return Some("Windows allows no point or space at the end of a name");
        }
        if part.contains(['<', '>', ':', '"', '|', '?', '*']) || part.chars().any(|c| c < ' ') {
            return Some("Windows does not allow a character of the name");
        }
        let stem = part.split('.').next().unwrap_or(part).to_ascii_uppercase();
        let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || (stem.len() == 4
                && (stem.starts_with("COM") || stem.starts_with("LPT"))
                && stem.ends_with(|c: char| c.is_ascii_digit() && c != '0'));
        if device {
            return Some("the name is reserved on Windows");
        }
    }
    None
}

/// Remove what the system `os` cannot store, and say so. Windows and macOS see `A.txt` and
/// `a.txt` as one file.
pub fn fit_to(os: &str, scan: &mut Scan) {
    let mut seen: HashMap<String, String> = HashMap::new();
    let (windows, folds) = (os == "windows", os == "windows" || os == "macos");
    let left = &mut scan.left_out;
    scan.tree.entries.retain(|e| {
        if windows && let Some(why) = bad_on_windows(&e.path) {
            left.push(format!("{} ({why})", e.path));
            return false;
        }
        if windows && e.link.is_some() {
            left.push(format!(
                "{} (a link; Windows needs extra rights for it)",
                e.path
            ));
            return false;
        }
        if folds && let Some(other) = seen.insert(e.path.to_lowercase(), e.path.clone()) {
            left.push(format!("{} (the same name as {other} there)", e.path));
            return false;
        }
        true
    });
}

/// `target` is a build folder when cargo or maven made it. A source folder can have that name.
fn build_dir(dir: &Path) -> bool {
    dir.join("CACHEDIR.TAG").exists()
        || dir.parent().is_some_and(|p| {
            p.join("Cargo.toml").exists()
                || p.join("pom.xml").exists()
                || p.join("build.sbt").exists()
        })
}

/// The files that git tracks although an ignore rule names them. Without git: none.
fn tracked_but_ignored(root: &Path) -> Vec<String> {
    if !root.ancestors().any(|d| d.join(".git").exists()) {
        return Vec::new();
    }
    let mut cmd = Command::new("git");
    cmd.args(["ls-files", "-z", "-c", "-i", "--exclude-standard"])
        .current_dir(root);
    cmd.output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            o.stdout
                .split(|b| *b == 0)
                .filter_map(|p| std::str::from_utf8(p).ok())
                .filter(|p| safe_rel(p))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(unix)]
fn executable(meta: &Metadata, _: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    meta.permissions().mode() & 0o111 != 0
}

/// Windows has no such bit: a script with `#!` gets it on the other machine.
#[cfg(not(unix))]
fn executable(meta: &Metadata, path: &Path) -> bool {
    let mut head = [0u8; 2];
    meta.len() > 2
        && path
            .extension()
            .is_none_or(|e| e == "sh" || e == "py" || e == "pl")
        && File::open(path)
            .and_then(|mut f| f.read_exact(&mut head))
            .is_ok()
        && head == *b"#!"
}

pub fn hash_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        match file.read(&mut buf)? {
            0 => return Ok(h.finalize().to_hex().to_string()),
            n => h.update(&buf[..n]),
        };
    }
}

fn now_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos())
}

/// Read the state of `root`. `allow` names secret files that go along. The cache keeps the
/// hashes for the next scan.
pub fn scan(root: &Path, allow: &[String], cache: &mut Cache) -> Result<Scan, String> {
    if !root.is_dir() {
        return Err(format!("'{}' is not a folder", root.display()));
    }
    let mut paths: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut left_out = Vec::new();
    let walk = ignore::WalkBuilder::new(root)
        .hidden(false)
        .require_git(false)
        .follow_links(false)
        .add_custom_ignore_filename(IGNORE_FILE)
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            if e.depth() == 0 {
                return true;
            }
            !(SKIP_DIRS.contains(&name.as_ref())
                || (name == "target" && e.path().is_dir() && build_dir(e.path())))
        })
        .build();
    for item in walk {
        let item = match item {
            Ok(item) => item,
            Err(e) => {
                left_out.push(format!("{e} (not readable)"));
                continue;
            }
        };
        if item.file_type().is_none_or(|t| t.is_dir()) {
            continue;
        }
        let Ok(rel) = item.path().strip_prefix(root) else {
            continue;
        };
        match rel.to_str() {
            Some(text) => {
                paths.insert(text.replace('\\', "/"), item.into_path());
            }
            None => left_out.push(format!("{} (the name is no text)", rel.display())),
        }
        if paths.len() > MAX_FILES {
            return Err(format!("the folder has more than {MAX_FILES} files"));
        }
    }
    for rel in tracked_but_ignored(root) {
        let full = root.join(&rel);
        let skipped = rel.split('/').any(|p| SKIP_DIRS.contains(&p));
        if !skipped && full.is_file() {
            paths.entry(rel).or_insert(full);
        }
    }
    paths.retain(|rel, _| {
        let stays = secret(rel) && !allow.iter().any(|a| a.replace('\\', "/") == *rel);
        if stays {
            left_out.push(format!("{rel} (can hold a secret)"));
        }
        !stays && !rel.contains(['\t', '\n'])
    });

    let list: Vec<(String, PathBuf)> = paths.into_iter().collect();
    let next = AtomicUsize::new(0);
    let found: Mutex<Vec<(Entry, Option<Stamp>)>> = Mutex::new(Vec::with_capacity(list.len()));
    let bad: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get().min(8));
    let old: &Cache = cache;
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                let (mut mine, mut failed) = (Vec::new(), Vec::new());
                while let Some((rel, full)) = list.get(next.fetch_add(1, Ordering::Relaxed)) {
                    match read_entry(rel, full, old) {
                        Ok(Some(e)) => mine.push(e),
                        Ok(None) => {}
                        Err(e) => failed.push(format!("{rel} ({e})")),
                    }
                }
                found
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .extend(mine);
                bad.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .extend(failed);
            });
        }
    });
    left_out.extend(bad.into_inner().unwrap_or_default());
    let mut found = found.into_inner().unwrap_or_default();
    found.sort_by(|a, b| a.0.path.cmp(&b.0.path));
    let mut fresh = Cache::default();
    let mut entries = Vec::with_capacity(found.len());
    // A file that changed in the last moments can change again with the same time stamp: its
    // hash is good for this scan only (the "racy clean" rule of git).
    let safe = now_ns().saturating_sub(2_000_000_000);
    for (entry, stamp) in found {
        if let Some(stamp) = stamp.filter(|s| s.mtime < safe) {
            fresh.put(&entry.path, stamp, &entry.hash);
        }
        entries.push(entry);
    }
    *cache = fresh;
    left_out.sort();
    Ok(Scan {
        tree: Tree { entries },
        left_out,
    })
}

/// One file. `None`: it is gone, or it is a folder link.
fn read_entry(
    rel: &str,
    full: &Path,
    old: &Cache,
) -> Result<Option<(Entry, Option<Stamp>)>, String> {
    let Ok(meta) = std::fs::symlink_metadata(full) else {
        return Ok(None);
    };
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(full).map_err(|e| e.to_string())?;
        let target = target
            .to_str()
            .ok_or("a link to a name that is no text")?
            .replace('\\', "/");
        if !safe_link(rel, &target) {
            return Err("a link to a place outside the folder".into());
        }
        let entry = Entry {
            path: rel.to_string(),
            size: 0,
            hash: blake3::hash(target.as_bytes()).to_hex().to_string(),
            exec: false,
            link: Some(target),
        };
        return Ok(Some((entry, None)));
    }
    if !meta.is_file() {
        return Ok(None);
    }
    let mut stamp = Stamp::of(&meta);
    let mut hash = old.hash(rel, stamp).map(str::to_string);
    // Read a file again while something writes it.
    for _ in 0..5 {
        if hash.is_some() {
            break;
        }
        let new = hash_file(full).map_err(|e| e.to_string())?;
        let after = std::fs::metadata(full).map_err(|e| e.to_string())?;
        if Stamp::of(&after) == stamp {
            hash = Some(new);
        } else {
            stamp = Stamp::of(&after);
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    let hash = hash.ok_or("the file changes all the time")?;
    let entry = Entry {
        path: rel.to_string(),
        size: stamp.size,
        hash,
        exec: executable(&meta, full),
        link: None,
    };
    Ok(Some((entry, Some(stamp))))
}

/// The matcher for the result files (`out`). A folder name brings all files below it.
pub fn globs(patterns: &[String]) -> Result<GlobSet, String> {
    let mut set = GlobSetBuilder::new();
    for p in patterns {
        let p = p.replace('\\', "/");
        let p = p.trim_start_matches("./").trim_end_matches('/');
        let bare = p.replace(['*', '?', '[', ']', '{', '}'], "x");
        if !safe_rel(&bare) {
            return Err(format!("'{p}' is not a path in the project"));
        }
        for p in [p.to_string(), format!("{p}/**")] {
            set.add(
                GlobBuilder::new(&p)
                    .literal_separator(true)
                    .build()
                    .map_err(|e| e.to_string())?,
            );
        }
    }
    set.build().map_err(|e| e.to_string())
}

/// The folder of a version control system.
fn vcs(name: &str) -> bool {
    [".git", ".hg", ".svn", ".jj"]
        .iter()
        .any(|v| name.eq_ignore_ascii_case(v))
}

/// A result never goes into the folder of a version control system: a hook there is a program.
pub fn in_vcs(path: &str) -> bool {
    path.split(['/', '\\']).any(vcs)
}

/// The files below `root` that match. It starts at the fixed part of each pattern, so that a
/// large build folder is not read for one file.
pub fn matching(root: &Path, patterns: &[String]) -> Result<Vec<String>, String> {
    let set = globs(patterns)?;
    let mut out = std::collections::BTreeSet::new();
    for p in patterns {
        let p = p.replace('\\', "/");
        let fixed: Vec<&str> = p
            .trim_start_matches("./")
            .split('/')
            .take_while(|part| !part.contains(['*', '?', '[', '{']))
            .filter(|part| !part.is_empty())
            .collect();
        let start = root.join(fixed.join("/"));
        let mut stack = vec![start];
        while let Some(at) = stack.pop() {
            let Ok(meta) = std::fs::symlink_metadata(&at) else {
                continue;
            };
            if meta.is_dir() {
                if at.file_name().is_some_and(|n| vcs(&n.to_string_lossy())) {
                    continue;
                }
                if let Ok(dir) = std::fs::read_dir(&at) {
                    stack.extend(dir.flatten().map(|e| e.path()));
                }
            } else if meta.is_file()
                && let Some(rel) = at.strip_prefix(root).ok().and_then(Path::to_str)
            {
                let rel = rel.replace('\\', "/");
                if set.is_match(&rel) {
                    out.insert(rel);
                }
            }
        }
    }
    Ok(out.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, rel: &str, text: &str) {
        let file = root.join(rel);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }

    fn names(scan: &Scan) -> Vec<&str> {
        scan.tree.entries.iter().map(|e| e.path.as_str()).collect()
    }

    #[test]
    fn a_scan_takes_the_source_and_leaves_secrets_and_builds() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "Cargo.toml", "[package]");
        write(root, "src/main.rs", "fn main() {}");
        write(
            root,
            "src/target/mod.rs",
            "// a source folder with this name",
        );
        write(root, "target/debug/app", "x");
        write(root, "web/node_modules/a/index.js", "x");
        write(root, "notes.log", "x");
        write(root, ".gitignore", "*.log\n");
        write(root, ".env", "PASSWORD=1");
        write(root, ".env.example", "PASSWORD=");
        write(root, "cert/server.key", "x");
        write(root, ".git/config", "x");
        write(root, ".github/ci.yml", "x");
        let scan = scan(root, &[], &mut Cache::default()).unwrap();
        assert_eq!(
            names(&scan),
            [
                ".env.example",
                ".github/ci.yml",
                ".gitignore",
                "Cargo.toml",
                "src/main.rs",
                "src/target/mod.rs"
            ]
        );
        assert_eq!(scan.left_out.len(), 2, "{:?}", scan.left_out);
        let with = super::scan(root, &[".env".into()], &mut Cache::default()).unwrap();
        assert!(names(&with).contains(&".env"));
    }

    #[test]
    fn the_root_names_the_state() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.txt", "one");
        let mut cache = Cache::default();
        let one = scan(dir.path(), &[], &mut cache).unwrap().tree;
        assert_eq!(
            one.root(),
            scan(dir.path(), &[], &mut cache).unwrap().tree.root()
        );
        // The same size, right after the first scan.
        write(dir.path(), "a.txt", "two");
        let two = scan(dir.path(), &[], &mut cache).unwrap().tree;
        assert_ne!(one.root(), two.root());
        assert_eq!(Tree::from_text(&two.to_text()).unwrap(), two);
    }

    #[test]
    fn a_file_list_cannot_leave_the_folder() {
        let hash = "0".repeat(64);
        for path in ["../a", "/a", "a/../../b", "a//b", ""] {
            assert!(
                Tree::from_text(&format!("f\t1\t{hash}\t\t{path}\0")).is_err(),
                "{path}"
            );
        }
        assert!(Tree::from_text(&format!("f\t1\t{hash}\t\ta/b\0")).is_ok());
        assert!(safe_link("a/b", "../c"));
        assert!(!safe_link("a/b", "../../c"));
        assert!(!safe_link("a", "/etc/passwd"));
    }

    #[test]
    fn names_that_the_other_system_cannot_store_stay_here() {
        let entry = |path: &str| Entry {
            path: path.into(),
            size: 1,
            hash: "0".repeat(64),
            exec: false,
            link: None,
        };
        let full = Scan {
            tree: Tree {
                entries: ["A.txt", "a.txt", "aux.rs", "dir/what?.md", "ok.rs"]
                    .map(entry)
                    .to_vec(),
            },
            left_out: Vec::new(),
        };
        let mut windows = full.clone();
        fit_to("windows", &mut windows);
        assert_eq!(names(&windows), ["A.txt", "ok.rs"]);
        assert_eq!(windows.left_out.len(), 3);
        let mut linux = full.clone();
        fit_to("linux", &mut linux);
        assert_eq!(names(&linux).len(), 5);
        let mut mac = full;
        fit_to("macos", &mut mac);
        assert_eq!(names(&mac).len(), 4);
    }

    #[test]
    fn results_match_a_file_a_folder_and_a_glob() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "target/release/app.exe", "x");
        write(root, "target/release/deps/a.rlib", "x");
        write(root, "report/a/b.html", "x");
        write(root, "report/c.xml", "x");
        let find = |p: &[&str]| {
            matching(root, &p.iter().map(ToString::to_string).collect::<Vec<_>>()).unwrap()
        };
        assert_eq!(
            find(&["target/release/app.exe"]),
            ["target/release/app.exe"]
        );
        assert_eq!(find(&["report"]), ["report/a/b.html", "report/c.xml"]);
        assert_eq!(find(&["report/*.xml"]), ["report/c.xml"]);
        assert_eq!(find(&["target/release/*.exe"]), ["target/release/app.exe"]);
        assert!(matching(root, &["../x".into()]).is_err());
    }
}
