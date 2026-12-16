//! The size guard of a snapshot: which untracked files stay out of it.
//!
//! A snapshot takes every tracked file. Untracked files are often build or render output that
//! nobody added to `.gitignore`, and one folder of it can fill the disk. So the guard leaves out
//! - an untracked file above [`SnapshotLimits::file_bytes`],
//! - an untracked file with the Git LFS filter (the filter copies the content to `.git/lfs`, and
//!   no Git command removes it there),
//! - a nested repository,
//! - folders of untracked files, the heaviest first, while the rest is above
//!   [`SnapshotLimits::total_bytes`] or [`SnapshotLimits::total_files`].
//!
//! The snapshot commit names what it left out ([`SKIPPED_TRAILER`]). A restore needs the list: a
//! file that the snapshot does not hold can be new, or it can be older than the snapshot.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Prefix of the message lines that name a skipped path.
const SKIPPED_TRAILER: &str = "AIVory-Skipped: ";

/// Limits for the untracked files of a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotLimits {
    /// Largest untracked file, in bytes.
    pub file_bytes: u64,
    /// Largest sum of all untracked files, in bytes.
    pub total_bytes: u64,
    /// Largest number of untracked files.
    pub total_files: usize,
}

impl Default for SnapshotLimits {
    fn default() -> Self {
        Self {
            file_bytes: 10 * 1024 * 1024,
            total_bytes: 100 * 1024 * 1024,
            total_files: 5_000,
        }
    }
}

/// Paths that a snapshot left out, relative to the repository root with `/` separators.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SkipSet {
    /// Files, and folders with all that is below them.
    paths: BTreeSet<String>,
    /// Folders. Only the files directly in the folder are out. The root is the empty string.
    dirs: BTreeSet<String>,
}

fn parent_dir(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// The folders above a path, the nearest first, without the root.
fn parents(path: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(path.rsplit_once('/').map(|(d, _)| d), |p| {
        p.rsplit_once('/').map(|(d, _)| d)
    })
}

impl SkipSet {
    pub(crate) fn add_path(&mut self, path: &str) {
        self.paths.insert(path.trim_end_matches('/').to_owned());
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.paths.is_empty() && self.dirs.is_empty()
    }

    /// True when the snapshot left `path` out.
    pub(crate) fn contains(&self, path: &str) -> bool {
        self.dirs.contains(parent_dir(path))
            || self.paths.contains(path)
            || parents(path).any(|d| self.paths.contains(d))
    }

    /// The message lines for the snapshot commit. A folder ends with `/`.
    pub(crate) fn to_message(&self) -> String {
        let line = |path: &str, end: &str| {
            let path = path.replace('\\', "\\\\").replace('\n', "\\n");
            format!("{SKIPPED_TRAILER}{path}{end}\n")
        };
        self.paths
            .iter()
            .map(|p| line(p, ""))
            .chain(self.dirs.iter().map(|d| line(d, "/")))
            .collect()
    }

    /// Read the lines of [`Self::to_message`] from a commit message.
    pub(crate) fn from_message(message: &str) -> Self {
        let mut out = Self::default();
        for raw in message
            .lines()
            .filter_map(|l| l.strip_prefix(SKIPPED_TRAILER))
        {
            let mut path = String::with_capacity(raw.len());
            let mut chars = raw.chars();
            while let Some(c) = chars.next() {
                match c {
                    '\\' if chars.next() == Some('n') => path.push('\n'),
                    c => path.push(c),
                }
            }
            match path.strip_suffix('/') {
                Some(dir) => out.dirs.insert(dir.to_owned()),
                None => out.paths.insert(path),
            };
        }
        out
    }
}

/// True when the untracked files (path and size) need no choice of folders.
pub(crate) fn fits(files: &[(String, u64)], limits: &SnapshotLimits) -> bool {
    let small = files.iter().filter(|(_, size)| *size <= limits.file_bytes);
    let (bytes, count) = small.fold((0, 0), |(b, n), (_, size)| (b + size, n + 1));
    bytes <= limits.total_bytes && count <= limits.total_files
}

/// The files of a folder: bytes and number.
#[derive(Debug, Clone, Copy, Default)]
struct Load {
    bytes: u64,
    files: usize,
}

impl Load {
    fn add(&mut self, other: Self) {
        self.bytes += other.bytes;
        self.files += other.files;
    }

    fn remove(&mut self, other: Self) {
        self.bytes = self.bytes.saturating_sub(other.bytes);
        self.files = self.files.saturating_sub(other.files);
    }

    /// The share in the limits.
    fn weight(self, limits: &SnapshotLimits) -> f64 {
        self.bytes as f64 / limits.total_bytes.max(1) as f64
            + self.files as f64 / limits.total_files.max(1) as f64
    }
}

/// Split untracked files (path and size) into the files for the snapshot and the skipped rest.
///
/// `untracked` has the top folders without a tracked file. Such a folder can go as a whole. The
/// guard looks for the part of it that holds most of the data, so `lab/run-1/` goes and
/// `lab/script.py` stays. In a folder with tracked files, only the files directly in it can go.
pub(crate) fn select(
    files: Vec<(String, u64)>,
    limits: &SnapshotLimits,
    untracked: &BTreeSet<String>,
    skipped: &mut SkipSet,
) -> Vec<String> {
    let mut kept = Vec::with_capacity(files.len());
    let mut total = Load::default();
    // Untracked folders with all that is below them, and their direct subfolders.
    let mut whole: HashMap<String, Load> = HashMap::new();
    let mut children: HashMap<String, BTreeSet<String>> = HashMap::new();
    // Folders with tracked files: only the files directly in the folder.
    let mut direct: BTreeMap<String, Load> = BTreeMap::new();
    for (path, size) in files {
        if size > limits.file_bytes {
            skipped.add_path(&path);
            continue;
        }
        let load = Load {
            bytes: size,
            files: 1,
        };
        total.add(load);
        let chain: Vec<&str> = parents(&path).collect();
        match chain.iter().rposition(|d| untracked.contains(*d)) {
            Some(top) => {
                for (i, dir) in chain[..=top].iter().enumerate() {
                    whole.entry((*dir).to_owned()).or_default().add(load);
                    if i < top {
                        let up = children.entry(chain[i + 1].to_owned()).or_default();
                        if !up.contains(*dir) {
                            up.insert((*dir).to_owned());
                        }
                    }
                }
            }
            None => direct
                .entry(parent_dir(&path).to_owned())
                .or_default()
                .add(load),
        }
        kept.push(path);
    }
    let mut folders: HashSet<String> = HashSet::new();
    while total.bytes > limits.total_bytes || total.files > limits.total_files {
        let weight = |dir: &str| whole.get(dir).map_or(0.0, |l| l.weight(limits));
        // The order of the names makes the choice stable for equal folders.
        let tracked = heaviest(direct.iter().map(|(d, l)| (d.as_str(), l.weight(limits))));
        let Some((mut dir, mut w)) = heaviest(untracked.iter().map(|d| (d.as_str(), weight(d))))
            .filter(|(_, w)| tracked.is_none_or(|(_, t)| *w >= t))
        else {
            let Some(dir) = tracked.map(|(d, _)| d.to_owned()) else {
                break;
            };
            total.remove(direct.remove(&dir).unwrap_or_default());
            skipped.dirs.insert(dir);
            continue;
        };
        if w <= 0.0 {
            break;
        }
        // Go down while one subfolder holds more than half.
        while let Some(subs) = children.get(dir)
            && let Some((sub, sw)) = heaviest(subs.iter().map(|d| (d.as_str(), weight(d))))
            && sw > w / 2.0
        {
            (dir, w) = (sub, sw);
        }
        let dir = dir.to_owned();
        let gone = whole.remove(&dir).unwrap_or_default();
        total.remove(gone);
        for up in parents(&dir) {
            if let Some(load) = whole.get_mut(up) {
                load.remove(gone);
            }
        }
        folders.insert(dir);
    }
    if !folders.is_empty() {
        // A folder replaces all that is below it.
        let below = |p: &str| parents(p).any(|d| folders.contains(d));
        kept.retain(|p| !below(p));
        skipped.paths.retain(|p| !below(p));
        let tops: Vec<String> = folders.iter().filter(|d| !below(d)).cloned().collect();
        skipped.paths.extend(tops);
    }
    kept.retain(|p| !skipped.dirs.contains(parent_dir(p)));
    kept
}

/// The first entry with the highest weight.
fn heaviest<'a>(items: impl Iterator<Item = (&'a str, f64)>) -> Option<(&'a str, f64)> {
    items.fold(None, |best, item| match best {
        Some((_, w)) if w >= item.1 => best,
        _ => Some(item),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMITS: SnapshotLimits = SnapshotLimits {
        file_bytes: 100,
        total_bytes: 250,
        total_files: 4,
    };

    fn files(list: &[(&str, u64)]) -> Vec<(String, u64)> {
        list.iter().map(|(p, s)| ((*p).to_owned(), *s)).collect()
    }

    #[test]
    fn small_sets_pass_and_large_files_do_not() {
        let mut skipped = SkipSet::default();
        let kept = select(
            files(&[("a.rs", 10), ("out/film.mp4", 101), ("out/note.md", 100)]),
            &LIMITS,
            &BTreeSet::new(),
            &mut skipped,
        );
        assert_eq!(kept, ["a.rs", "out/note.md"]);
        assert!(skipped.contains("out/film.mp4"));
        assert!(!skipped.contains("out/note.md"));
    }

    #[test]
    fn the_heaviest_folder_goes_first() {
        let mut skipped = SkipSet::default();
        let kept = select(
            files(&[
                ("new.rs", 10),
                ("out/f1.png", 90),
                ("out/f2.png", 90),
                ("out/f3.png", 90),
                ("out/sub/x.txt", 1),
            ]),
            &LIMITS,
            &BTreeSet::new(),
            &mut skipped,
        );
        assert_eq!(kept, ["new.rs", "out/sub/x.txt"]);
        assert!(skipped.contains("out/f1.png") && skipped.contains("out/f9.png"));
        assert!(!skipped.contains("out/sub/y.txt") && !skipped.contains("new.rs"));
    }

    fn set(list: &[&str]) -> BTreeSet<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn the_part_with_most_data_goes_and_the_rest_of_the_folder_stays() {
        let mut skipped = SkipSet::default();
        let kept = select(
            files(&[
                ("lab/run.py", 5),
                ("lab/take-1/a/1.png", 90),
                ("lab/take-1/b/2.png", 90),
                ("lab/take-1/film.mp4", 500),
                ("lab/take-2/3.png", 80),
                ("src/new.rs", 5),
            ]),
            &LIMITS,
            &set(&["lab"]),
            &mut skipped,
        );
        assert_eq!(kept, ["lab/run.py", "lab/take-2/3.png", "src/new.rs"]);
        assert_eq!(skipped.paths, set(&["lab/take-1"]));
        assert!(skipped.dirs.is_empty());
        assert!(skipped.contains("lab/take-1/new/file.png"));
    }

    #[test]
    fn a_folder_with_tracked_files_loses_only_its_direct_files() {
        let mut skipped = SkipSet::default();
        let many: Vec<(String, u64)> = (0..6)
            .map(|i| (format!("src/{i}.txt"), 1))
            .chain([("src/sub/x.rs".to_owned(), 1)])
            .collect();
        assert!(!fits(&many, &LIMITS));
        let kept = select(many, &LIMITS, &BTreeSet::new(), &mut skipped);
        assert_eq!(kept, ["src/sub/x.rs"]);
        assert_eq!(skipped.dirs, set(&["src"]));
    }

    #[test]
    fn the_message_keeps_the_set() {
        let mut set = SkipSet::default();
        set.add_path("a b/ü.bin");
        set.add_path("odd\\n\nname");
        set.add_path("nested/repo/");
        set.dirs.insert("out/frames".into());
        set.dirs.insert(String::new());
        let message = format!("aivory turn S/1\n\nAIVory-Turn: 1\n{}", set.to_message());
        let read = SkipSet::from_message(&message);
        assert_eq!(read, set);
        assert!(read.contains("nested/repo/src/main.rs"));
        assert!(!read.contains("nested/repository.txt"));
        assert!(read.contains("root.txt"));
        assert!(SkipSet::from_message("aivory turn S/1\n").is_empty());
    }
}
