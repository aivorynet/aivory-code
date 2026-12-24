//! The machine that runs the jobs of its peers.
//!
//! Each project of each peer has a folder of its own, which stays for the next job: only the
//! changed files travel, and the build cache in it stays warm. A job runs on when the link
//! breaks. The peer then attaches again and reads the log from the place where it stopped.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use aivory_link::frame::write_frame;
use aivory_link::iroh::endpoint::{Connection, RecvStream, SendStream};
use aivory_protocol::work::{PeerRight, WorkState};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::tree::{self, Cache, Entry, Stamp, Tree};
use super::{Work, run, wire};
use crate::remote::now_ms;

/// A project folder that no job used for this time goes away.
const KEEP_FOLDER: Duration = Duration::from_secs(14 * 24 * 3600);
/// The end of a job stays readable for this time.
const KEEP_JOB: Duration = Duration::from_secs(7 * 24 * 3600);
/// Free space that stays on the disk.
const KEEP_FREE: u64 = 2 * 1024 * 1024 * 1024;
const LOG_PART: usize = 256 * 1024;
const POLL: Duration = Duration::from_millis(150);
const BEAT: Duration = Duration::from_secs(5);

/// The first byte of a frame on an attach stream.
pub const FRAME_LOG: u8 = b'L';
pub const FRAME_JSON: u8 = b'J';

/// The request that starts a job.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Start {
    pub id: String,
    /// The key of the project folder on the sending machine.
    pub project: String,
    pub name: String,
    pub root: String,
    pub command: Vec<String>,
    pub shell: Option<String>,
    pub within: Option<String>,
    pub env: Vec<String>,
    pub timeout_secs: u64,
    pub out: Vec<String>,
}

/// A result file on the machine that ran the job.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutFile {
    pub path: String,
    pub size: u64,
    pub hash: String,
    #[serde(default)]
    pub exec: bool,
}

/// The saved record of a job here.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Record {
    pub id: String,
    pub peer: String,
    pub folder: PathBuf,
    pub command: String,
    pub state: WorkState,
    pub started: i64,
    #[serde(default)]
    pub ended: Option<i64>,
    #[serde(default)]
    pub code: Option<i32>,
    #[serde(default)]
    pub note: String,
    #[serde(default)]
    pub files: Vec<OutFile>,
}

struct Slot {
    record: Record,
    stop: Arc<Mutex<Option<String>>>,
}

#[derive(Default)]
struct Inner {
    jobs: HashMap<String, Slot>,
    /// Waiting starts, oldest first: ticket and folder.
    queue: Vec<(u64, PathBuf)>,
    /// The folders of the jobs that copy or run.
    busy: HashSet<PathBuf>,
    next: u64,
    /// Stops that came before the command started.
    early: HashMap<String, Instant>,
}

pub struct Host {
    dir: PathBuf,
    inner: Mutex<Inner>,
    pub closed: AtomicBool,
}

impl std::fmt::Debug for Host {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Host")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

/// A place in the queue, then the right to use a folder. It goes back on drop.
struct Lease {
    host: Arc<Host>,
    ticket: u64,
    folder: PathBuf,
    taken: bool,
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut inner = self.host.lock();
        inner.queue.retain(|(t, _)| *t != self.ticket);
        if self.taken {
            inner.busy.remove(&self.folder);
        }
    }
}

fn key(peer: &str, id: &str) -> String {
    format!("{}-{id}", short(peer))
}

fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

/// Letters, digits, `-` and `_` only: a part of a path.
pub fn plain_name(name: &str, max: usize) -> String {
    let out: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '-'
            }
        })
        .take(max)
        .collect();
    if out.trim_matches('-').is_empty() {
        "p".into()
    } else {
        out
    }
}

impl Host {
    pub fn new(dir: PathBuf) -> Arc<Self> {
        let host = Arc::new(Self {
            dir,
            inner: Mutex::default(),
            closed: AtomicBool::new(false),
        });
        host.load();
        host
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn jobs_dir(&self) -> PathBuf {
        self.dir.join("done")
    }

    /// The folder of one project. The path is short, because some Windows programs stop at 260
    /// characters.
    fn project_dir(&self, peer: &str, start: &Start) -> PathBuf {
        self.dir.join(short(peer)).join(format!(
            "{}-{}",
            plain_name(&start.name, 24),
            plain_name(&start.project, 8)
        ))
    }

    /// Read the records of the last run. A job that ran then is lost.
    fn load(&self) {
        let Ok(dir) = std::fs::read_dir(self.jobs_dir()) else {
            return;
        };
        for file in dir.flatten().map(|e| e.path()) {
            if file.extension().is_none_or(|e| e != "json") {
                continue;
            }
            let Some(mut record) = std::fs::read_to_string(&file)
                .ok()
                .and_then(|t| serde_json::from_str::<Record>(&t).ok())
            else {
                continue;
            };
            if !record.state.over() {
                run::reap(&file.with_extension("log"));
                record.state = WorkState::Failed;
                record.ended = Some(now_ms());
                record.note = "AIVory Code started again on that computer during the job".into();
            }
            let slot = Slot {
                record,
                stop: Arc::default(),
            };
            self.lock()
                .jobs
                .insert(key(&slot.record.peer, &slot.record.id), slot);
        }
    }

    /// Remove old records and project folders that no job used for a long time.
    pub fn clean(&self) {
        let now = SystemTime::now();
        let old = |path: &Path, keep: Duration| {
            std::fs::metadata(path)
                .and_then(|m| m.modified())
                .is_ok_and(|t| now.duration_since(t).is_ok_and(|age| age > keep))
        };
        for file in std::fs::read_dir(self.jobs_dir())
            .into_iter()
            .flatten()
            .flatten()
        {
            let path = file.path();
            let stem = path.file_stem().unwrap_or_default().to_string_lossy();
            if self
                .lock()
                .jobs
                .get(&*stem)
                .is_some_and(|s| !s.record.state.over())
            {
                continue;
            }
            if old(&path, KEEP_JOB) {
                self.lock().jobs.remove(&*stem);
                let _ = std::fs::remove_file(&path);
                let _ = std::fs::remove_dir_all(self.jobs_dir().join(&*stem));
            }
        }
        for peer in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            if peer.file_name() == "done" {
                continue;
            }
            for project in std::fs::read_dir(peer.path())
                .into_iter()
                .flatten()
                .flatten()
            {
                let path = project.path();
                let busy = self.lock().busy.contains(&path);
                if !busy && old(&path.join("files"), KEEP_FOLDER) {
                    let _ = std::fs::remove_dir_all(&path);
                }
            }
        }
    }

    /// Jobs that copy, run, or wait here.
    pub fn count(&self) -> u32 {
        let inner = self.lock();
        u32::try_from(inner.busy.len() + inner.queue.len()).unwrap_or(u32::MAX)
    }

    /// The jobs of peers that run here now.
    pub fn running(&self) -> Vec<Record> {
        self.lock()
            .jobs
            .values()
            .filter(|s| !s.record.state.over())
            .map(|s| s.record.clone())
            .collect()
    }

    fn record(&self, peer: &str, id: &str) -> Option<Record> {
        self.lock()
            .jobs
            .get(&key(peer, id))
            .map(|s| s.record.clone())
    }

    fn update(&self, key: &str, change: impl FnOnce(&mut Record)) {
        let record = {
            let mut inner = self.lock();
            let Some(slot) = inner.jobs.get_mut(key) else {
                return;
            };
            change(&mut slot.record);
            slot.record.clone()
        };
        self.save(key, &record);
    }

    fn save(&self, key: &str, record: &Record) {
        let file = self.jobs_dir().join(format!("{key}.json"));
        let text = serde_json::to_string(record).unwrap_or_default();
        if let Err(e) =
            std::fs::create_dir_all(self.jobs_dir()).and_then(|()| std::fs::write(&file, text))
        {
            eprintln!("aivoryd: cannot save a job: {e}");
        }
    }

    /// Stop a job. `false`: it does not run.
    pub fn stop(&self, peer: &str, id: &str, why: &str) -> bool {
        let mut inner = self.lock();
        let key = key(peer, id);
        let Some(slot) = inner.jobs.get(&key) else {
            inner
                .early
                .retain(|_, at| at.elapsed() < Duration::from_secs(600));
            if inner.early.len() < 1000 {
                inner.early.insert(key, Instant::now());
            }
            return false;
        };
        if slot.record.state.over() {
            return false;
        }
        *slot.stop.lock().unwrap_or_else(PoisonError::into_inner) = Some(why.to_string());
        true
    }

    /// Take the folder when it is this ticket's turn. `Err`: why it waits.
    fn take(
        &self,
        lease: &mut Lease,
        max: u32,
        min_free_mb: u64,
        free_mb: u64,
    ) -> Result<(), String> {
        let mut inner = self.lock();
        if inner.busy.contains(&lease.folder) {
            return Err("another job of this project runs there".into());
        }
        if inner.busy.len() >= max as usize {
            return Err("another job runs there".into());
        }
        let earlier = inner
            .queue
            .iter()
            .take_while(|(t, _)| *t != lease.ticket)
            .any(|(_, folder)| !inner.busy.contains(folder));
        if earlier {
            return Err("another job is first there".into());
        }
        if free_mb < min_free_mb {
            return Err(format!(
                "that computer has {:.1} GB of free memory; a job starts from {} GB",
                free_mb as f64 / 1024.0,
                min_free_mb / 1024
            ));
        }
        inner.busy.insert(lease.folder.clone());
        inner.queue.retain(|(t, _)| *t != lease.ticket);
        lease.taken = true;
        Ok(())
    }

    fn ticket(self: &Arc<Self>, folder: PathBuf) -> Lease {
        let mut inner = self.lock();
        inner.next += 1;
        let ticket = inner.next;
        inner.queue.push((ticket, folder.clone()));
        Lease {
            host: Arc::clone(self),
            ticket,
            folder,
            taken: false,
        }
    }
}

/// Serve one connection of a peer: one request per stream.
pub async fn serve(work: Arc<Work>, conn: Connection) {
    let peer = conn.remote_id().to_string();
    while let Ok((mut send, mut recv)) = conn.accept_bi().await {
        if work.mesh().right_of(&peer).is_none() {
            conn.close(2u32.into(), b"peer removed");
            return;
        }
        let work = Arc::clone(&work);
        let peer = peer.clone();
        tokio::spawn(async move {
            let result = match wire::recv_json(&mut recv).await {
                Ok(Some(request)) => answer(&work, &peer, request, &mut send, &mut recv).await,
                _ => return,
            };
            if let Err(e) = result {
                let _ = wire::send_json(&mut send, &json!({ "error": e })).await;
                let _ = recv.stop(0u32.into());
            }
            if send.finish().is_ok() {
                let _ = tokio::time::timeout(Duration::from_secs(10), send.stopped()).await;
            }
        });
    }
}

async fn answer(
    work: &Arc<Work>,
    peer: &str,
    request: Value,
    send: &mut SendStream,
    recv: &mut RecvStream,
) -> Result<(), String> {
    let text = |e: io::Error| e.to_string();
    let host = Arc::clone(work.host());
    let id = request["id"].as_str().unwrap_or_default().to_string();
    // The id is a part of file names here.
    if id.is_empty() || plain_name(&id, 64) != id {
        return Err("bad job id".into());
    }
    match request["op"].as_str().unwrap_or_default() {
        "start" => {
            let start: Start =
                serde_json::from_value(request).map_err(|e| format!("bad request: {e}"))?;
            begin(work, &host, peer, start, send, recv).await
        }
        "attach" => {
            let from = request["offset"].as_u64().unwrap_or(0);
            attach(&host, peer, &id, from, send).await
        }
        "stop" => {
            let stopped = host.stop(peer, &id, "you stopped it");
            wire::send_json(send, &json!({ "ok": stopped }))
                .await
                .map_err(text)
        }
        "fetch" => {
            let record = host.record(peer, &id).ok_or(GONE)?;
            let wanted: Vec<u32> =
                serde_json::from_value(request["files"].clone()).unwrap_or_default();
            let root = host.jobs_dir().join(key(peer, &id));
            let files = wanted
                .iter()
                .filter_map(|n| {
                    let f = record.files.get(*n as usize)?;
                    Some((*n, root.join(n.to_string()), f.size))
                })
                .collect();
            wire::send_files(send, files, Arc::default())
                .await
                .map_err(text)
        }
        "forget" => {
            let key = key(peer, &id);
            let record = host.record(peer, &id);
            let over = record.as_ref().is_none_or(|r| r.state.over());
            if over && record.is_some() {
                host.lock().jobs.remove(&key);
                for end in ["json", "log"] {
                    let _ = std::fs::remove_file(host.jobs_dir().join(format!("{key}.{end}")));
                }
                let _ = std::fs::remove_dir_all(host.jobs_dir().join(&key));
            }
            wire::send_json(send, &json!({ "ok": over }))
                .await
                .map_err(text)
        }
        other => Err(format!("'{other}' is not a request for a job")),
    }
}

/// The text when a peer asks for a job that is not here.
pub const GONE: &str = "that computer does not know the job any more";

/// Start a job: the right, a free place, the folder, then the command.
async fn begin(
    work: &Arc<Work>,
    host: &Arc<Host>,
    peer: &str,
    start: Start,
    send: &mut SendStream,
    recv: &mut RecvStream,
) -> Result<(), String> {
    let text = |e: io::Error| e.to_string();
    // The link broke after the start: the job runs already.
    if host.record(peer, &start.id).is_some() {
        return wire::send_json(send, &json!({ "state": "running" }))
            .await
            .map_err(text);
    }
    let command = run::line_of(&start.command, start.shell.as_deref());
    let mut told = String::new();
    let mut lease: Option<Lease> = None;
    let folder = host.project_dir(peer, &start);
    let mut beat = Instant::now();
    loop {
        let prefs = work.prefs();
        let why = if !prefs.on {
            return Err("that computer runs no jobs (Settings, Machines)".into());
        } else if host.closed.load(Ordering::Relaxed) {
            return Err("AIVory Code stops on that computer".into());
        } else {
            match work.mesh().right_of(peer) {
                None => return Err("that computer removed this one".into()),
                Some(PeerRight::Commands) => {
                    let lease = lease.get_or_insert_with(|| host.ticket(folder.clone()));
                    let free = work.facts().mem_free_mb;
                    let min = u64::from(prefs.min_free_gb) * 1024;
                    match host.take(lease, prefs.max, min, free) {
                        Ok(()) => break,
                        Err(why) => why,
                    }
                }
                Some(PeerRight::Nothing) => {
                    return Err("that computer does not allow commands of this one".into());
                }
                Some(PeerRight::Sessions) => {
                    if work.ask_right(peer, &start.name, &command) {
                        "waits for your OK on that computer".into()
                    } else {
                        return Err("that computer said no".into());
                    }
                }
            }
        };
        if why != told || beat.elapsed() > BEAT {
            wire::send_json(send, &json!({ "state": "waiting", "note": why }))
                .await
                .map_err(text)?;
            told = why;
            beat = Instant::now();
        }
        tokio::select! {
            () = tokio::time::sleep(POLL * 2) => {}
            _ = send.stopped() => {
                work.drop_ask(peer);
                return Err("the other computer left".into());
            }
        }
    }
    let lease = lease.expect("the loop ends with a lease");
    wire::send_json(send, &json!({ "state": "ready" }))
        .await
        .map_err(text)?;

    let list = wire::recv_blob(recv).await.map_err(text)?;
    let list = String::from_utf8(list).map_err(|_| "the file list is no text")?;
    let tree = Tree::from_text(&list)?;
    if tree.root() != start.root {
        return Err("the file list is damaged".into());
    }
    let src = folder.join("src");
    let (at, wanted) = (folder.clone(), tree.clone());
    let (need, cache) = tokio::task::spawn_blocking(move || prepare(&at, &wanted))
        .await
        .map_err(|e| e.to_string())??;
    let numbers: Vec<u8> = need.iter().flat_map(|n| n.to_le_bytes()).collect();
    wire::send_blob(send, &numbers).await.map_err(text)?;
    let cache = Arc::new(Mutex::new(cache));
    let wanted: HashMap<u32, Entry> = need
        .iter()
        .map(|n| (*n, tree.entries[*n as usize].clone()))
        .collect();
    let (into, seen) = (src.clone(), Arc::clone(&cache));
    let copied = wire::recv_files(
        recv,
        Box::new(move |number, size, body| {
            let entry = wanted
                .get(&number)
                .filter(|e| e.size == size)
                .ok_or_else(|| io::Error::other("a file that nobody asked for"))?;
            let target = into.join(&entry.path);
            wire::store(&target, body, &entry.hash, entry.exec)?;
            let stamp = Stamp::of(&std::fs::metadata(&target)?);
            seen.lock().unwrap_or_else(PoisonError::into_inner).put(
                &entry.path,
                stamp,
                &entry.hash,
            );
            Ok(())
        }),
    )
    .await;
    // Keep what arrived, so that a broken copy goes on from there.
    let saved = cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .save(&folder.join("files"));
    copied.map_err(text)?;
    saved.map_err(|e| format!("cannot save the file list: {e}"))?;

    // Nobody waits for the command any more.
    if tokio::time::timeout(Duration::from_millis(1), send.stopped())
        .await
        .is_ok()
    {
        return Err("the other computer left".into());
    }
    let key = key(peer, &start.id);
    let log = host.jobs_dir().join(format!("{key}.log"));
    std::fs::create_dir_all(host.jobs_dir()).map_err(text)?;
    File::create(&log).map_err(text)?;
    let stop: Arc<Mutex<Option<String>>> = Arc::default();
    let record = Record {
        id: start.id.clone(),
        peer: peer.to_string(),
        folder: folder.clone(),
        command,
        state: WorkState::Running,
        started: now_ms(),
        ended: None,
        code: None,
        note: String::new(),
        files: Vec::new(),
    };
    {
        let mut inner = host.lock();
        if inner.early.remove(&key).is_some() {
            return Err("you stopped it".into());
        }
        let stop = Arc::clone(&stop);
        let record = record.clone();
        inner.jobs.insert(key.clone(), Slot { record, stop });
    }
    host.save(&key, &record);
    let spec = run::Spec {
        command: start.command,
        shell: start.shell,
        cwd: src.clone(),
        within: start.within,
        env: start.env,
        timeout: (start.timeout_secs > 0).then(|| Duration::from_secs(start.timeout_secs)),
        log,
    };
    let (work, host, peer) = (Arc::clone(work), Arc::clone(host), peer.to_string());
    let out = start.out;
    std::thread::Builder::new()
        .name("aivoryd-job".into())
        .spawn(move || {
            let lease = lease;
            let before = super::stamps(&src, &out);
            let end = run::run(&spec, &|| {
                if work.mesh().right_of(&peer) != Some(PeerRight::Commands) {
                    return Some("that computer took the right to run commands back".into());
                }
                if host.closed.load(Ordering::Relaxed) {
                    return Some("AIVory Code stopped on that computer".into());
                }
                stop.lock().unwrap_or_else(PoisonError::into_inner).clone()
            });
            let good = matches!(&end, Ok(e) if e.code == Some(0));
            let kept = results(&src, &out, &before, good, &host.jobs_dir().join(&key));
            // The folder is free before the peer hears of the end: its next job can start.
            drop(lease);
            host.update(&key, |r| {
                r.ended = Some(now_ms());
                let (missing, lost) = match kept {
                    Ok((files, missing)) => {
                        r.files = files;
                        (missing, None)
                    }
                    Err(e) => (None, Some(format!("cannot keep the result files: {e}"))),
                };
                match end {
                    Ok(end) => {
                        r.code = end.code;
                        r.state = match (&end.stopped, end.code) {
                            (Some(_), _) => WorkState::Stopped,
                            (None, Some(0)) if lost.is_none() => WorkState::Done,
                            _ => WorkState::Failed,
                        };
                        r.note = end.stopped.or(lost).or(missing).unwrap_or_default();
                    }
                    Err(e) => {
                        r.state = WorkState::Failed;
                        r.note = e;
                    }
                }
            });
        })
        .map_err(|e| e.to_string())?;
    wire::send_json(send, &json!({ "state": "running" }))
        .await
        .map_err(text)
}

/// At most this many result files travel, so that their list fits in one message.
const MAX_RESULTS: usize = 10_000;

/// Copy the result files into `keep`, so that the next job can change the project folder. A
/// command that failed gives only the files that it wrote (`before` has the old ones). The note
/// says when a pattern found no file.
fn results(
    root: &Path,
    out: &[String],
    before: &HashMap<String, Stamp>,
    good: bool,
    keep: &Path,
) -> Result<(Vec<OutFile>, Option<String>), String> {
    if out.is_empty() {
        return Ok((Vec::new(), None));
    }
    let found: Vec<(String, u64)> = tree::matching(root, out)?
        .into_iter()
        .filter_map(|p| {
            let meta = std::fs::metadata(root.join(&p)).ok()?;
            (good || before.get(&p) != Some(&Stamp::of(&meta))).then_some((p, meta.len()))
        })
        .collect();
    if found.len() > MAX_RESULTS {
        return Err(format!(
            "{} files match; the limit is {MAX_RESULTS}, pack them into one file",
            found.len()
        ));
    }
    let bytes: u64 = found.iter().map(|f| f.1).sum();
    let free = super::facts::disk_free(root);
    if free > 0 && free < bytes + KEEP_FREE {
        return Err(format!(
            "the disk has {:.1} GB free, and they have {:.1} GB",
            free as f64 / 1e9,
            bytes as f64 / 1e9
        ));
    }
    let mut files = Vec::with_capacity(found.len());
    if !found.is_empty() {
        std::fs::create_dir_all(keep).map_err(|e| e.to_string())?;
    }
    for (n, (path, _)) in found.into_iter().enumerate() {
        let copy = keep.join(n.to_string());
        let size = std::fs::copy(root.join(&path), &copy).map_err(|e| format!("{path}: {e}"))?;
        let hash = tree::hash_file(&copy).map_err(|e| format!("{path}: {e}"))?;
        let exec = runs(&copy);
        files.push(OutFile {
            path,
            size,
            hash,
            exec,
        });
    }
    let empty: Vec<&str> = out
        .iter()
        .filter(|p| {
            tree::globs(std::slice::from_ref(p))
                .is_ok_and(|set| !files.iter().any(|f| set.is_match(&f.path)))
        })
        .map(String::as_str)
        .collect();
    let note = (!empty.is_empty()).then(|| format!("no result file for {}", empty.join(", ")));
    Ok((files, note))
}

#[cfg(unix)]
fn runs(file: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(file).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn runs(_: &Path) -> bool {
    false
}

/// Make the folder ready for the new state: remove what is gone, make the links, and give the
/// numbers of the files that must travel.
fn prepare(folder: &Path, tree: &Tree) -> Result<(Vec<u32>, Cache), String> {
    let src = folder.join("src");
    std::fs::create_dir_all(&src).map_err(|e| format!("cannot make the folder: {e}"))?;
    let list = folder.join("files");
    let mut cache = Cache::load(&list);
    let mut need = Vec::new();
    let mut bytes = 0;
    for (n, entry) in tree.entries.iter().enumerate() {
        let full = src.join(&entry.path);
        let same = match &entry.link {
            Some(target) => std::fs::read_link(&full).is_ok_and(|t| t == Path::new(target)),
            None => std::fs::symlink_metadata(&full).is_ok_and(|meta| {
                meta.is_file()
                    && cache.hash(&entry.path, Stamp::of(&meta)) == Some(entry.hash.as_str())
            }),
        };
        if !same {
            need.push(u32::try_from(n).map_err(|_| "too many files")?);
            bytes += entry.size;
        }
    }
    let free = super::facts::disk_free(folder);
    if free > 0 && free < bytes + KEEP_FREE {
        return Err(format!(
            "the disk of that computer has {:.1} GB free; the project needs {:.1} GB more",
            free as f64 / 1e9,
            bytes as f64 / 1e9
        ));
    }
    let now: HashSet<&str> = tree.entries.iter().map(|e| e.path.as_str()).collect();
    let gone: Vec<String> = cache
        .paths()
        .filter(|p| !now.contains(p.as_str()) && tree::safe_rel(p))
        .cloned()
        .collect();
    for path in gone {
        let full = src.join(&path);
        let _ = std::fs::remove_file(&full);
        cache.remove(&path);
        // A folder that is empty now goes too.
        let mut up = full.parent();
        while let Some(dir) = up.filter(|d| *d != src && d.starts_with(&src)) {
            if std::fs::remove_dir(dir).is_err() {
                break;
            }
            up = dir.parent();
        }
    }
    #[cfg(unix)]
    for entry in tree.entries.iter().filter(|e| e.link.is_none()) {
        use std::os::unix::fs::PermissionsExt as _;
        let full = src.join(&entry.path);
        if let Ok(meta) = std::fs::metadata(&full)
            && (meta.permissions().mode() & 0o111 != 0) != entry.exec
        {
            let mode = if entry.exec { 0o755 } else { 0o644 };
            let _ = std::fs::set_permissions(&full, std::fs::Permissions::from_mode(mode));
        }
    }
    let mut files = Vec::with_capacity(need.len());
    for n in need {
        let entry = &tree.entries[n as usize];
        match &entry.link {
            None => files.push(n),
            Some(target) => {
                let full = src.join(&entry.path);
                let _ = std::fs::remove_file(&full);
                if let Some(dir) = full.parent() {
                    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
                }
                link(target, &full).map_err(|e| format!("cannot make {}: {e}", entry.path))?;
                cache.put(&entry.path, Stamp { size: 0, mtime: 0 }, &entry.hash);
            }
        }
    }
    cache
        .save(&list)
        .map_err(|e| format!("cannot save the file list: {e}"))?;
    Ok((files, cache))
}

#[cfg(unix)]
fn link(target: &str, at: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, at)
}

/// Windows needs a right for links; the sender leaves them out (`tree::fit_to`).
#[cfg(not(unix))]
fn link(_: &str, _: &Path) -> io::Result<()> {
    Err(io::Error::other("this computer makes no links"))
}

/// Read a piece of a log.
pub fn read_log(file: &Path, from: u64, max: usize) -> io::Result<Vec<u8>> {
    let mut f = File::open(file)?;
    f.seek(SeekFrom::Start(from))?;
    let mut out = Vec::new();
    f.take(max as u64).read_to_end(&mut out)?;
    Ok(out)
}

/// Send the log from `from` on, and the end of the job.
async fn attach(
    host: &Arc<Host>,
    peer: &str,
    id: &str,
    mut from: u64,
    send: &mut SendStream,
) -> Result<(), String> {
    let text = |e: io::Error| e.to_string();
    let log = host.jobs_dir().join(format!("{}.log", key(peer, id)));
    let mut beat = Instant::now();
    loop {
        // The state first: after the end, one more read finds the rest of the log.
        let record = host.record(peer, id).ok_or(GONE)?;
        let part = read_log(&log, from, LOG_PART).unwrap_or_default();
        if !part.is_empty() {
            let mut frame = Vec::with_capacity(part.len() + 9);
            frame.push(FRAME_LOG);
            frame.extend_from_slice(&from.to_le_bytes());
            frame.extend_from_slice(&part);
            from += part.len() as u64;
            write_frame(send, &frame).await.map_err(text)?;
            beat = Instant::now();
            continue;
        }
        if record.state.over() {
            return send_state(send, &record).await.map_err(text);
        }
        if beat.elapsed() > BEAT {
            send_state(send, &record).await.map_err(text)?;
            beat = Instant::now();
        }
        tokio::time::sleep(POLL).await;
    }
}

async fn send_state(send: &mut SendStream, record: &Record) -> io::Result<()> {
    let mut frame = vec![FRAME_JSON];
    let mut value = json!(record);
    if let Some(map) = value.as_object_mut() {
        map.remove("folder");
        map.remove("peer");
    }
    frame.extend_from_slice(value.to_string().as_bytes());
    write_frame(send, &frame).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_state_replaces_and_removes_files_but_keeps_the_build() {
        let from = tempfile::tempdir().unwrap();
        let to = tempfile::tempdir().unwrap();
        let write = |root: &Path, rel: &str, text: &str| {
            let f = root.join(rel);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, text).unwrap();
        };
        write(from.path(), "a.txt", "a");
        write(from.path(), "old/b.txt", "b");
        let copy = || {
            let tree = tree::scan(from.path(), &[], &mut Cache::default())
                .unwrap()
                .tree;
            let (need, mut cache) = prepare(to.path(), &tree).unwrap();
            for n in &need {
                let e = &tree.entries[*n as usize];
                let at = to.path().join("src").join(&e.path);
                let mut body = File::open(from.path().join(&e.path)).unwrap();
                wire::store(&at, &mut body, &e.hash, e.exec).unwrap();
                cache.put(
                    &e.path,
                    Stamp::of(&std::fs::metadata(&at).unwrap()),
                    &e.hash,
                );
            }
            cache.save(&to.path().join("files")).unwrap();
            need.len()
        };
        assert_eq!(copy(), 2);
        assert_eq!(copy(), 0);
        let src = to.path().join("src");
        write(&src, "target/x", "build");
        // The job changed a source file: the next copy brings it back.
        write(&src, "a.txt", "changed there");
        std::fs::remove_dir_all(from.path().join("old")).unwrap();
        assert_eq!(copy(), 1);
        assert_eq!(std::fs::read_to_string(src.join("a.txt")).unwrap(), "a");
        assert!(!src.join("old").exists());
        assert!(src.join("target/x").exists());
    }

    #[test]
    fn a_failed_command_gives_no_old_results() {
        let dir = tempfile::tempdir().unwrap();
        let (src, keep) = (dir.path().join("src"), dir.path().join("keep"));
        std::fs::create_dir_all(src.join(".git/hooks")).unwrap();
        std::fs::write(src.join("app.exe"), "old build").unwrap();
        std::fs::write(src.join(".git/hooks/pre-commit"), "x").unwrap();
        let out = vec!["**".to_string()];
        let before = super::super::stamps(&src, &out);
        assert_eq!(before.len(), 1, "no .git");
        let (files, note) = results(&src, &out, &before, false, &keep).unwrap();
        assert!(files.is_empty() && note.is_some());
        // The same file is fresh when the command says so.
        let (files, _) = results(&src, &out, &before, true, &keep).unwrap();
        assert_eq!(files[0].path, "app.exe");
        assert_eq!(
            std::fs::read_to_string(keep.join("0")).unwrap(),
            "old build"
        );
        std::fs::write(src.join("report.xml"), "new").unwrap();
        let (files, _) = results(&src, &out, &before, false, &keep).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "report.xml");
    }

    #[test]
    fn a_stop_before_the_start_is_not_lost() {
        let dir = tempfile::tempdir().unwrap();
        let host = Host::new(dir.path().to_path_buf());
        assert!(!host.stop("peer", "j1", "x"));
        assert!(host.lock().early.contains_key("peer-j1"));
    }

    #[test]
    fn one_job_at_a_time_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let host = Host::new(dir.path().to_path_buf());
        let mut a = host.ticket("a".into());
        let mut b = host.ticket("b".into());
        assert!(host.take(&mut b, 1, 0, 1).is_err(), "a is first");
        assert!(host.take(&mut a, 1, 4096, 1024).is_err(), "no memory");
        host.take(&mut a, 1, 0, 1).unwrap();
        assert!(host.take(&mut b, 1, 0, 1).is_err(), "one place");
        assert_eq!(host.count(), 2);
        drop(a);
        host.take(&mut b, 1, 0, 1).unwrap();
        let mut again = host.ticket("b".into());
        assert!(host.take(&mut again, 9, 0, 1).is_err(), "the same folder");
        drop((b, again));
        assert_eq!(host.count(), 0);
        assert_eq!(plain_name("My app (2)", 24), "My-app--2-");
    }
}
