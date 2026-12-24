//! Run a command of a project on another machine of the mesh (`work/*`).
//!
//! - [`tree`]: the state of the project folder, with a hash for each file.
//! - [`wire`]: the bytes on the link.
//! - [`host`]: the machine that runs the job.
//! - [`run`]: one command, its log, and its end.
//! - [`facts`]: what a machine has, for the choice "Automatic".
//! - [`tool`]: the agent tool `run_on`.
//!
//! This file is the machine that starts the job. It keeps the list of its jobs, copies the
//! folder, follows the log (also after a lost link), and brings the result files back.

pub mod cli;
pub mod facts;
pub mod host;
pub mod run;
pub mod tool;
pub mod tree;
pub mod wire;

use std::collections::HashMap;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use aivory_link::frame::read_frame;
use aivory_link::iroh::endpoint::{Connection, RecvStream};
use aivory_protocol::mesh::{NodeState, Peer};
use aivory_protocol::work::{
    JobPrefs, NodeFacts, PeerRight, WorkJob, WorkList, WorkLog, WorkLogParams, WorkResult,
    WorkStartParams, WorkState,
};
use aivory_protocol::{InboxItem, InboxKind};
use serde_json::{Value, json};
use tokio::time::timeout;

use crate::mesh::Mesh;
use crate::remote::{now_ms, random_hex};
use host::{Host, OutFile};
use tree::{Cache, Scan, Stamp};

/// The mark of an inbox item in which a peer asks for the right to run commands.
pub const ASK_PREFIX: &str = "peer-right:";
/// The node name of this machine in a job.
pub const LOCAL: &str = "local";

/// Jobs in the list.
const KEEP: usize = 100;
const LOG_PAGE: usize = 256 * 1024;
/// A silent link counts as lost after this time (the host sends a beat each 5 s).
const SILENT: Duration = Duration::from_secs(20);
const LINK_RETRIES: u32 = 5;
/// A folder with more bytes than this goes over the relay only with `relayOk`.
const RELAY_LIMIT: u64 = 50 * 1024 * 1024;
/// After a "Deny" a peer cannot ask again for this time.
const QUIET: Duration = Duration::from_secs(600);

struct Entry {
    job: WorkJob,
    /// The reason of a stop, for the task that drives the job.
    stop: Arc<Mutex<Option<String>>>,
    params: WorkStartParams,
}

struct Ask {
    item: InboxItem,
    denied: Option<Instant>,
}

#[derive(Default)]
struct Inner {
    jobs: Vec<Entry>,
    /// Peer id -> its open or refused question.
    asks: HashMap<String, Ask>,
}

type AskSink = Box<dyn Fn(Vec<InboxItem>) + Send + Sync>;

/// The jobs of this machine, on both sides.
pub struct Work {
    dir: PathBuf,
    mesh: Arc<Mesh>,
    host: Arc<Host>,
    facts: facts::Facts,
    inner: Mutex<Inner>,
    changed: Condvar,
    prefs: Mutex<JobPrefs>,
    /// One writer of `jobs.json` at a time.
    saving: Mutex<()>,
    /// Shows the questions of peers in the inbox.
    inbox: Mutex<Option<AskSink>>,
}

impl std::fmt::Debug for Work {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Work")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

/// How one round with the machine ended.
enum Fail {
    /// The link broke: try again.
    Link(String),
    /// A file changed during the copy: read the folder again.
    Changed,
    /// It cannot work.
    End(String),
    Stopped(String),
}

impl Work {
    pub fn new(dir: PathBuf, mesh: Arc<Mesh>) -> Arc<Self> {
        let work = Arc::new(Self {
            host: Host::new(dir.join("w")),
            facts: facts::Facts::new(dir.clone()),
            dir: dir.join("jobs"),
            mesh: Arc::clone(&mesh),
            inner: Mutex::default(),
            changed: Condvar::new(),
            prefs: Mutex::default(),
            saving: Mutex::default(),
            inbox: Mutex::new(None),
        });
        work.load();
        mesh.set_work(&work);
        work
    }

    pub fn mesh(&self) -> &Arc<Mesh> {
        &self.mesh
    }

    pub fn host(&self) -> &Arc<Host> {
        &self.host
    }

    pub fn facts(&self) -> NodeFacts {
        self.facts.get()
    }

    pub fn prefs(&self) -> JobPrefs {
        self.prefs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn set_prefs(&self, prefs: JobPrefs) {
        *self.prefs.lock().unwrap_or_else(PoisonError::into_inner) = prefs;
    }

    /// Give the inbox a way to show the questions of peers.
    pub fn set_inbox(&self, sink: AskSink) {
        *self.inbox.lock().unwrap_or_else(PoisonError::into_inner) = Some(sink);
    }

    /// Follow the jobs of the last run, and clean old folders each day. Call it after
    /// [`Mesh::attach`].
    pub fn start(self: &Arc<Self>) {
        let Some(handle) = self.mesh.runtime() else {
            return;
        };
        let open: Vec<String> = self
            .lock()
            .jobs
            .iter()
            .filter(|e| !e.job.state.over())
            .map(|e| e.job.id.clone())
            .collect();
        for id in open {
            let me = Arc::clone(self);
            handle.spawn(async move { me.follow(&id).await });
        }
        let host = Arc::clone(&self.host);
        handle.spawn(async move {
            loop {
                let host = Arc::clone(&host);
                let _ = tokio::task::spawn_blocking(move || host.clean()).await;
                tokio::time::sleep(Duration::from_secs(24 * 3600)).await;
            }
        });
        // The first look for programs takes a moment: do it before somebody asks.
        let me = Arc::clone(self);
        handle.spawn_blocking(move || me.facts.get());
    }

    /// The daemon ends: the commands that run here end too.
    pub fn close(&self) {
        self.host.closed.store(true, Ordering::Relaxed);
        let end = Instant::now() + Duration::from_secs(3);
        let here = || {
            self.lock()
                .jobs
                .iter()
                .any(|e| e.job.node == LOCAL && !e.job.state.over())
        };
        while Instant::now() < end && (here() || !self.host.running().is_empty()) {
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Add what this machine offers to its state for the peers.
    pub fn describe(&self, state: &mut NodeState) {
        let prefs = self.prefs();
        state.caps = vec![aivory_protocol::work::CAP_WORK.to_string()];
        state.facts = Some(self.facts());
        state.jobs = self.host.count();
        state.max_jobs = if prefs.on { prefs.max } else { 0 };
        state.min_free_mb = u64::from(prefs.min_free_gb) * 1024;
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // ---- the questions of peers ----

    /// A peer without the right wants to run a command. `false`: the user said no.
    pub fn ask_right(&self, peer: &str, project: &str, command: &str) -> bool {
        let mut inner = self.lock();
        if let Some(ask) = inner.asks.get(peer) {
            match ask.denied {
                None => return true,
                Some(at) if at.elapsed() < QUIET => return false,
                Some(_) => {}
            }
        }
        let name = self
            .mesh
            .peer_info(peer)
            .map_or_else(|| short(peer).to_string(), |p| p.name);
        let text = format!(
            "{name} wants to run commands on this computer, with your rights. The first one: {command}"
        );
        let item = InboxItem {
            id: format!("{ASK_PREFIX}{peer}"),
            kind: InboxKind::Permission,
            session: String::new(),
            ask: Some(format!("{ASK_PREFIX}{peer}")),
            title: format!("{name} wants to run commands on this computer"),
            codebase: project.to_string(),
            part: String::new(),
            agents: Vec::new(),
            since: now_ms(),
            cost: 0.0,
            context_pct: 0,
            preview: command.chars().take(120).collect(),
            text,
            options: vec!["Allow".into(), "Deny".into()],
            steps: Vec::new(),
            gates: Vec::new(),
            sides: Vec::new(),
            prompt: String::new(),
            files: Vec::new(),
            tail: Vec::new(),
            result: None,
        };
        inner
            .asks
            .insert(peer.to_string(), Ask { item, denied: None });
        self.show_asks(inner);
        true
    }

    /// The peer does not wait any more.
    pub fn drop_ask(&self, peer: &str) {
        let mut inner = self.lock();
        if inner.asks.get(peer).is_some_and(|a| a.denied.is_none()) {
            inner.asks.remove(peer);
            self.show_asks(inner);
        }
    }

    /// The answer of the user to a question of a peer.
    pub fn answer_ask(&self, id: &str, option: Option<&str>) -> Result<InboxItem, String> {
        let peer = id.strip_prefix(ASK_PREFIX).unwrap_or(id);
        let mut inner = self.lock();
        let ask = inner
            .asks
            .get_mut(peer)
            .filter(|a| a.denied.is_none())
            .ok_or("the item is not open any more")?;
        let mut item = ask.item.clone();
        let allow = option == Some("Allow");
        item.result = Some(if allow { "Allow" } else { "Deny" }.to_string());
        if allow {
            inner.asks.remove(peer);
        } else {
            ask.denied = Some(Instant::now());
        }
        self.show_asks(inner);
        if allow {
            self.mesh.set_right(peer, PeerRight::Commands)?;
        }
        Ok(item)
    }

    fn show_asks(&self, inner: MutexGuard<'_, Inner>) {
        let open: Vec<InboxItem> = inner
            .asks
            .values()
            .filter(|a| a.denied.is_none())
            .map(|a| a.item.clone())
            .collect();
        drop(inner);
        if let Some(sink) = &*self.inbox.lock().unwrap_or_else(PoisonError::into_inner) {
            sink(open);
        }
    }

    // ---- the list of jobs ----

    fn load(&self) {
        let jobs: Vec<(WorkJob, WorkStartParams)> =
            std::fs::read_to_string(self.dir.join("jobs.json"))
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_default();
        let mut inner = self.lock();
        for (mut job, params) in jobs {
            // A command on another machine runs on. Everything else ended with the daemon.
            let there =
                job.node != LOCAL && matches!(job.state, WorkState::Running | WorkState::LinkLost);
            if there {
                job.state = WorkState::LinkLost;
            } else if !job.state.over() {
                run::reap(&self.log_file(&job.id));
                job.state = WorkState::Failed;
                job.ended = Some(now_ms());
                job.note = "AIVory Code started again during the job".into();
            }
            inner.jobs.push(Entry {
                job,
                stop: Arc::default(),
                params,
            });
        }
    }

    fn save(&self) {
        let _one = self.saving.lock().unwrap_or_else(PoisonError::into_inner);
        let list: Vec<(WorkJob, WorkStartParams)> = self
            .lock()
            .jobs
            .iter()
            .map(|e| (e.job.clone(), e.params.clone()))
            .collect();
        let file = self.dir.join("jobs.json");
        let part = self.dir.join("jobs.part");
        let text = serde_json::to_string(&list).unwrap_or_default();
        if let Err(e) = std::fs::create_dir_all(&self.dir)
            .and_then(|()| std::fs::write(&part, text))
            .and_then(|()| std::fs::rename(&part, &file))
        {
            eprintln!("aivoryd: cannot save the jobs: {e}");
        }
    }

    pub fn list(&self) -> WorkList {
        WorkList {
            jobs: self
                .lock()
                .jobs
                .iter()
                .rev()
                .map(|e| e.job.clone())
                .collect(),
        }
    }

    /// The jobs of peers that run on this machine.
    pub fn hosted(&self) -> Vec<host::Record> {
        self.host.running()
    }

    fn find(&self, id: &str) -> Result<String, String> {
        let inner = self.lock();
        let hits: Vec<&str> = inner
            .jobs
            .iter()
            .map(|e| e.job.id.as_str())
            .filter(|j| j.starts_with(id))
            .collect();
        match hits.as_slice() {
            [one] if !id.is_empty() => Ok((*one).to_string()),
            [] | [_] => Err(format!("no job '{id}'")),
            _ => Err(format!("'{id}' names more than one job")),
        }
    }

    pub fn get(&self, id: &str) -> Result<WorkJob, String> {
        let id = self.find(id)?;
        self.job(&id).ok_or_else(|| format!("no job '{id}'"))
    }

    fn job(&self, id: &str) -> Option<WorkJob> {
        self.lock()
            .jobs
            .iter()
            .find(|e| e.job.id == id)
            .map(|e| e.job.clone())
    }

    fn change(&self, id: &str, change: impl FnOnce(&mut WorkJob)) {
        {
            let mut inner = self.lock();
            let Some(entry) = inner.jobs.iter_mut().find(|e| e.job.id == id) else {
                return;
            };
            let before = entry.job.state;
            change(&mut entry.job);
            self.changed.notify_all();
            if entry.job.state == before {
                return;
            }
        }
        self.save();
    }

    fn finish(&self, id: &str, state: WorkState, note: String) {
        self.change(id, |j| {
            j.state = state;
            j.note = note;
            j.ended.get_or_insert_with(now_ms);
        });
    }

    fn log_file(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.log"))
    }

    /// `work/log`.
    pub fn log(&self, p: &WorkLogParams) -> Result<WorkLog, String> {
        let id = self.find(&p.id)?;
        let file = self.log_file(&id);
        let end = Instant::now() + Duration::from_millis(p.wait_ms.min(60_000));
        let mut inner = self.lock();
        loop {
            let job = inner
                .jobs
                .iter()
                .find(|e| e.job.id == id)
                .map(|e| e.job.clone())
                .ok_or_else(|| format!("no job '{id}'"))?;
            let size = std::fs::metadata(&file).map_or(0, |m| m.len());
            let offset = if p.offset < 0 {
                size.saturating_sub(p.offset.unsigned_abs())
            } else {
                p.offset.unsigned_abs()
            };
            let left = end.saturating_duration_since(Instant::now());
            if size > offset || job.state.over() || left.is_zero() {
                drop(inner);
                let mut bytes = host::read_log(&file, offset, LOG_PAGE).unwrap_or_default();
                if !job.state.over() || bytes.len() == LOG_PAGE {
                    bytes.truncate(whole_chars(&bytes));
                }
                return Ok(WorkLog {
                    offset,
                    next: offset + bytes.len() as u64,
                    text: String::from_utf8_lossy(&bytes).into_owned(),
                    job,
                });
            }
            // A local command writes its log itself: look again after a short time.
            inner = self
                .changed
                .wait_timeout(inner, left.min(Duration::from_millis(200)))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// `work/stop`.
    pub fn stop(&self, id: &str) -> Result<WorkJob, String> {
        let id = self.find(id)?;
        {
            let inner = self.lock();
            if let Some(entry) = inner.jobs.iter().find(|e| e.job.id == id)
                && !entry.job.state.over()
            {
                *entry.stop.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some("you stopped it".into());
            }
            self.changed.notify_all();
        }
        self.get(&id)
    }

    /// `work/forget`.
    pub fn forget(&self, id: &str) -> Result<(), String> {
        let id = self.find(id)?;
        {
            let mut inner = self.lock();
            if inner
                .jobs
                .iter()
                .any(|e| e.job.id == id && !e.job.state.over())
            {
                return Err("the job runs; stop it first".into());
            }
            inner.jobs.retain(|e| e.job.id != id);
        }
        let _ = std::fs::remove_file(self.log_file(&id));
        self.save();
        Ok(())
    }

    fn stopped(&self, id: &str) -> Option<String> {
        self.lock()
            .jobs
            .iter()
            .find(|e| e.job.id == id)
            .map_or_else(
                || Some("the job is gone".into()),
                |e| {
                    e.stop
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clone()
                },
            )
    }

    /// Wait until somebody stops the job.
    async fn stop_of(&self, id: &str) -> String {
        loop {
            if let Some(why) = self.stopped(id) {
                return why;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    // ---- the choice of the machine ----

    /// The machine for a command, and why. `None`: this machine.
    pub fn pick(&self, params: &WorkStartParams) -> (Option<Peer>, String) {
        let project = self.project_key(&params.folder);
        let last = self
            .lock()
            .jobs
            .iter()
            .rev()
            .find(|e| e.job.node != LOCAL && self.project_key(&e.job.folder) == project)
            .map(|e| e.job.node.clone());
        let tool = facts::needed_tool(&params.command, params.shell.as_deref());
        let (os, tools) = facts::needs(params.within.as_deref(), tool);
        choose(&self.mesh.list().peers, os, &tools, last.as_deref())
    }

    /// The key of a project folder on the other machines.
    fn project_key(&self, folder: &str) -> String {
        let folder = if cfg!(windows) {
            folder.to_lowercase().replace('/', "\\")
        } else {
            folder.to_string()
        };
        let folder = folder.trim_end_matches(['/', '\\']);
        blake3::hash(folder.as_bytes()).to_hex()[..16].to_string()
    }

    /// `work/start`.
    pub fn begin(self: &Arc<Self>, params: WorkStartParams) -> Result<WorkJob, String> {
        let folder = PathBuf::from(&params.folder);
        if !folder.is_absolute() || !folder.is_dir() {
            return Err(format!(
                "'{}' is not a folder on this computer",
                params.folder
            ));
        }
        if params.command.is_empty() && params.shell.as_deref().is_none_or(|s| s.trim().is_empty())
        {
            return Err("give a command".into());
        }
        tree::globs(&params.out)?;
        run::Within::parse(params.within.as_deref())?;
        let (peer, why) = match params.node.as_deref().map(str::trim) {
            None | Some("" | "auto") => self.pick(&params),
            Some(LOCAL | "here") => (None, String::new()),
            Some(name) => {
                let id = self.mesh.find_peer(name)?;
                let peer = self.mesh.peer_info(&id).ok_or("the peer is gone")?;
                if !peer.online {
                    return Err(format!("{} is offline", peer.name));
                }
                if peer.state.as_ref().is_some_and(|s| s.caps.is_empty()) {
                    return Err(format!(
                        "{} has an older AIVory Code; update it to run commands there",
                        peer.name
                    ));
                }
                (Some(peer), String::new())
            }
        };
        let handle = self
            .mesh
            .runtime()
            .ok_or("the daemon runs without the link (`aivoryd serve --iroh`)")?;
        let id = format!("j{}", random_hex(5));
        let job = WorkJob {
            id: id.clone(),
            command: run::line_of(&params.command, params.shell.as_deref()),
            project: folder
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            folder: params.folder.clone(),
            node: peer.as_ref().map_or_else(|| LOCAL.into(), |p| p.id.clone()),
            node_name: peer
                .as_ref()
                .map_or_else(crate::actions::host_name, |p| p.name.clone()),
            why,
            state: WorkState::Waiting,
            created: now_ms(),
            started: None,
            ended: None,
            exit_code: None,
            note: String::new(),
            root: String::new(),
            files: 0,
            send_bytes: 0,
            sent_bytes: 0,
            left_out: Vec::new(),
            last_line: String::new(),
            log_bytes: 0,
            results: Vec::new(),
            session: params.session.clone(),
        };
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        std::fs::File::create(self.log_file(&id)).map_err(|e| e.to_string())?;
        let old: Vec<String> = {
            let mut inner = self.lock();
            inner.jobs.push(Entry {
                job: job.clone(),
                stop: Arc::default(),
                params: params.clone(),
            });
            let extra = inner.jobs.len().saturating_sub(KEEP);
            let old: Vec<String> = inner
                .jobs
                .iter()
                .filter(|e| e.job.state.over())
                .take(extra)
                .map(|e| e.job.id.clone())
                .collect();
            inner.jobs.retain(|e| !old.contains(&e.job.id));
            old
        };
        for id in old {
            let _ = std::fs::remove_file(self.log_file(&id));
        }
        self.save();
        let me = Arc::clone(self);
        match peer {
            Some(peer) => {
                handle.spawn(async move { me.drive(&id, &peer, params).await });
            }
            None => {
                std::thread::Builder::new()
                    .name("aivoryd-job".into())
                    .spawn(move || me.run_here(&id, &params))
                    .map_err(|e| e.to_string())?;
            }
        }
        Ok(job)
    }

    /// Run the command in the folder itself, on this machine.
    fn run_here(&self, id: &str, p: &WorkStartParams) {
        let log = self.log_file(id);
        let spec = run::Spec {
            command: p.command.clone(),
            shell: p.shell.clone(),
            cwd: PathBuf::from(&p.folder),
            within: p.within.clone(),
            env: p.env.clone(),
            timeout: (p.timeout_secs > 0).then(|| Duration::from_secs(p.timeout_secs)),
            log: log.clone(),
        };
        self.change(id, |j| {
            j.state = WorkState::Running;
            j.started = Some(now_ms());
        });
        let seen = Mutex::new(0u64);
        let end = run::run(&spec, &|| {
            let size = std::fs::metadata(&log).map_or(0, |m| m.len());
            let mut seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
            if size != *seen {
                *seen = size;
                self.note_log(id, size);
            }
            if self.host.closed.load(Ordering::Relaxed) {
                return Some("AIVory Code stopped".into());
            }
            self.stopped(id)
        });
        self.note_log(id, std::fs::metadata(&log).map_or(0, |m| m.len()));
        match end {
            Ok(end) => {
                self.change(id, |j| j.exit_code = end.code);
                let state = match (&end.stopped, end.code) {
                    (Some(_), _) => WorkState::Stopped,
                    (None, Some(0)) => WorkState::Done,
                    _ => WorkState::Failed,
                };
                self.finish(id, state, end.stopped.unwrap_or_default());
            }
            Err(e) => self.finish(id, WorkState::Failed, e),
        }
    }

    /// The log has `size` bytes now.
    fn note_log(&self, id: &str, size: u64) {
        let tail = host::read_log(&self.log_file(id), size.saturating_sub(2048), 2048);
        let line = tail.ok().and_then(|t| run::last_line(&t));
        self.change(id, |j| {
            j.log_bytes = size;
            if let Some(line) = line {
                j.last_line = line;
            }
        });
    }

    // ---- a job on another machine ----

    /// Copy the folder, start the command, and follow it.
    async fn drive(self: Arc<Self>, id: &str, peer: &Peer, params: WorkStartParams) {
        let os = peer.os.clone();
        let mut links = 0;
        let asked = AtomicBool::new(false);
        let mut scans = 0;
        let before = {
            let (folder, out) = (PathBuf::from(&params.folder), params.out.clone());
            tokio::task::spawn_blocking(move || stamps(&folder, &out))
                .await
                .unwrap_or_default()
        };
        let scan = loop {
            let scan = match self.scan(&params, &os).await {
                Ok(scan) => scan,
                Err(e) => return self.finish(id, WorkState::Failed, e),
            };
            self.change(id, |j| {
                j.root = scan.tree.root();
                j.files = u32::try_from(scan.tree.entries.len()).unwrap_or(u32::MAX);
                j.left_out = scan.left_out.clone();
            });
            let result = loop {
                let round = tokio::select! {
                    r = self.send(id, peer, &params, &scan, &asked) => r,
                    why = self.stop_of(id) => Err(Fail::Stopped(why)),
                };
                match round {
                    Err(Fail::Link(e)) if links < LINK_RETRIES => {
                        links += 1;
                        self.change(id, |j| {
                            j.state = WorkState::LinkLost;
                            j.note = e;
                        });
                        tokio::time::sleep(Duration::from_secs(u64::from(links) * 2)).await;
                    }
                    other => break other,
                }
            };
            match result {
                Ok(()) => break scan,
                Err(Fail::Changed) if scans < 3 => scans += 1,
                Err(Fail::Changed) => {
                    let note = "the files change all the time; try again later".to_string();
                    return self.finish(id, WorkState::Failed, note);
                }
                // Only the last answer got lost: the command can run there.
                Err(Fail::Link(_)) if asked.load(Ordering::Relaxed) => break scan,
                Err(Fail::Link(e) | Fail::End(e)) => {
                    return self.finish(id, WorkState::Failed, e);
                }
                Err(Fail::Stopped(why)) => {
                    // The command can run already when the answer got lost.
                    let note = self.stop_there(&peer.id, id).await.err().unwrap_or(why);
                    return self.finish(id, WorkState::Stopped, note);
                }
            }
        };
        self.follow_with(id, Some((scan, before))).await;
    }

    async fn scan(&self, params: &WorkStartParams, os: &str) -> Result<Scan, String> {
        let file = self
            .dir
            .join(format!("{}.files", self.project_key(&params.folder)));
        let (folder, allow, os) = (
            PathBuf::from(&params.folder),
            params.allow.clone(),
            os.to_string(),
        );
        tokio::task::spawn_blocking(move || {
            let mut cache = Cache::load(&file);
            let mut scan = tree::scan(&folder, &allow, &mut cache)?;
            if let Err(e) = cache.save(&file) {
                eprintln!("aivoryd: cannot save the file list: {e}");
            }
            tree::fit_to(&os, &mut scan);
            Ok(scan)
        })
        .await
        .map_err(|e| e.to_string())?
    }

    /// One round of the start: until the command runs.
    async fn send(
        &self,
        id: &str,
        peer: &Peer,
        params: &WorkStartParams,
        scan: &Scan,
        asked: &AtomicBool,
    ) -> Result<(), Fail> {
        let conn = self.mesh.dial_work(&peer.id).await.map_err(Fail::Link)?;
        let _close = Closer(conn.clone());
        let round = self.send_on(&conn, id, peer, params, scan, asked).await;
        round.map_err(|e| refused(&conn, e))
    }

    async fn send_on(
        &self,
        conn: &Connection,
        id: &str,
        peer: &Peer,
        params: &WorkStartParams,
        scan: &Scan,
        asked: &AtomicBool,
    ) -> Result<(), Fail> {
        let link = |e: io::Error| Fail::Link(format!("lost the link to {}: {e}", peer.name));
        let (mut send, mut recv) = conn
            .open_bi()
            .await
            .map_err(|e| Fail::Link(e.to_string()))?;
        let start = host::Start {
            id: id.to_string(),
            project: self.project_key(&params.folder),
            name: Path::new(&params.folder)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            root: scan.tree.root(),
            command: params.command.clone(),
            shell: params.shell.clone(),
            within: params.within.clone(),
            env: params.env.clone(),
            timeout_secs: params.timeout_secs,
            out: params.out.clone(),
        };
        let mut request = json!(start);
        request["op"] = json!("start");
        wire::send_json(&mut send, &request).await.map_err(link)?;
        loop {
            let reply = reply(&mut recv, SILENT).await?;
            match reply["state"].as_str() {
                Some("waiting") => {
                    let note = reply["note"].as_str().unwrap_or_default().to_string();
                    self.change(id, |j| {
                        j.state = WorkState::Waiting;
                        j.note = note;
                    });
                }
                Some("running") => {
                    self.running(id);
                    return Ok(());
                }
                _ => break,
            }
        }
        self.change(id, |j| {
            j.state = WorkState::Copying;
            j.note = String::new();
        });
        wire::send_blob(&mut send, scan.tree.to_text().as_bytes())
            .await
            .map_err(link)?;
        let need = match wire::recv_blob(&mut recv).await {
            Ok(need) => need,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                return Err(Fail::End(e.to_string()));
            }
            Err(e) => return Err(Fail::Link(e.to_string())),
        };
        let need: Vec<u32> = need
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        let root = PathBuf::from(&params.folder);
        let files: Vec<(u32, PathBuf, u64)> = need
            .iter()
            .filter_map(|n| {
                let e = scan.tree.entries.get(*n as usize)?;
                Some((*n, root.join(&e.path), e.size))
            })
            .collect();
        let bytes: u64 = files.iter().map(|f| f.2).sum();
        self.change(id, |j| {
            j.send_bytes = bytes;
            j.sent_bytes = 0;
        });
        if bytes > RELAY_LIMIT && !params.relay_ok && !direct(conn).await {
            return Err(Fail::End(format!(
                "there is no direct link to {}, and the copy has {} MB; put both computers in one network, or allow the relay (--relay)",
                peer.name,
                bytes / 1_000_000
            )));
        }
        let sent = Arc::new(AtomicU64::new(0));
        let copy = wire::send_files(&mut send, files, Arc::clone(&sent));
        tokio::pin!(copy);
        let copied = loop {
            tokio::select! {
                r = &mut copy => break r,
                () = tokio::time::sleep(Duration::from_millis(300)) => {
                    let sent = sent.load(Ordering::Relaxed);
                    self.change(id, |j| j.sent_bytes = sent);
                }
            }
        };
        self.change(id, |j| j.sent_bytes = sent.load(Ordering::Relaxed));
        if let Err(e) = copied {
            if e.to_string().contains(wire::CHANGED) || e.kind() == io::ErrorKind::NotFound {
                return Err(Fail::Changed);
            }
            // The other side stopped the copy: its answer says why.
            return Err(match reply(&mut recv, Duration::from_secs(5)).await {
                Err(Fail::Link(_)) | Ok(_) => link(e),
                Err(fail) => fail,
            });
        }
        asked.store(true, Ordering::Relaxed);
        reply(&mut recv, Duration::from_secs(300)).await?;
        self.running(id);
        Ok(())
    }

    fn running(&self, id: &str) {
        self.change(id, |j| {
            j.state = WorkState::Running;
            j.note = String::new();
            j.started.get_or_insert_with(now_ms);
        });
    }

    async fn follow(self: Arc<Self>, id: &str) {
        self.follow_with(id, None).await;
    }

    /// Read the log until the job ends, also over a broken link, then get the result files.
    async fn follow_with(&self, id: &str, start: Option<(Scan, HashMap<String, Stamp>)>) {
        let Some((node, folder)) = self
            .job(id)
            .map(|j| (j.node.clone(), PathBuf::from(&j.folder)))
        else {
            return;
        };
        let out = self
            .lock()
            .jobs
            .iter()
            .find(|e| e.job.id == id)
            .map(|e| e.params.out.clone())
            .unwrap_or_default();
        let mut wait = 1;
        let mut stopping = false;
        let end = loop {
            if !stopping && self.stopped(id).is_some() {
                if let Err(note) = self.stop_there(&node, id).await {
                    return self.finish(id, WorkState::Stopped, note);
                }
                stopping = true;
            }
            let round = tokio::select! {
                r = self.attach(id, &node) => r,
                _ = self.stop_of(id), if !stopping => continue,
            };
            match round {
                Ok(end) => break end,
                Err(Fail::Link(e)) => {
                    if self.mesh.right_of(&node).is_none() {
                        let note = "you removed that computer".to_string();
                        return self.finish(id, WorkState::Failed, note);
                    }
                    self.change(id, |j| {
                        j.state = WorkState::LinkLost;
                        j.note = e;
                    });
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                    wait = (wait * 2).min(15);
                }
                Err(Fail::End(e) | Fail::Stopped(e)) => {
                    return self.finish(id, WorkState::Failed, e);
                }
                Err(Fail::Changed) => {}
            }
        };
        let (mut note, mut state) = (end.note.clone(), end.state);
        let mut complete = true;
        let mut tries = 0;
        while !end.files.is_empty() {
            let start = start.as_ref();
            match self
                .fetch(id, &node, &folder, &out, &end.files, start)
                .await
            {
                Ok(results) => {
                    self.change(id, |j| j.results = results);
                    break;
                }
                Err(_) if tries < LINK_RETRIES && self.mesh.right_of(&node).is_some() => {
                    tries += 1;
                    tokio::time::sleep(Duration::from_secs(u64::from(tries) * 2)).await;
                }
                Err(e) => {
                    note = format!("cannot get the result files: {e}");
                    complete = false;
                    if state == WorkState::Done {
                        state = WorkState::Failed;
                    }
                    break;
                }
            }
        }
        self.change(id, |j| {
            j.exit_code = end.code;
            j.started = Some(started_here(now_ms(), end.started, end.ended));
        });
        self.finish(id, state, note);
        if complete {
            let _ = self.tell(&node, "forget", id).await;
        }
    }

    /// Stop the command on the other computer. `Err`: nobody knows if it still runs there.
    async fn stop_there(&self, node: &str, id: &str) -> Result<(), String> {
        for wait in [1, 3, 0] {
            if self.mesh.right_of(node).is_none() {
                return Err("you removed that computer; the command can still run there".into());
            }
            if self.tell(node, "stop", id).await.is_ok() {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_secs(wait)).await;
        }
        Err(
            "you stopped it, but that computer does not answer; the command can still run there"
                .into(),
        )
    }

    /// One small request about a job.
    async fn tell(&self, node: &str, op: &str, id: &str) -> Result<Value, String> {
        let work = async {
            let conn = self.mesh.dial_work(node).await?;
            let _close = Closer(conn.clone());
            let (mut send, mut recv) = conn.open_bi().await.map_err(|e| e.to_string())?;
            wire::send_json(&mut send, &json!({ "op": op, "id": id }))
                .await
                .map_err(|e| e.to_string())?;
            wire::recv_json(&mut recv)
                .await
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "no answer".to_string())
        };
        timeout(SILENT, work)
            .await
            .map_err(|_| "no answer".to_string())?
    }

    /// Follow the log until the job ends or the link breaks.
    async fn attach(&self, id: &str, node: &str) -> Result<host::Record, Fail> {
        let conn = self.mesh.dial_work(node).await.map_err(Fail::Link)?;
        let _close = Closer(conn.clone());
        let round = self.attach_on(&conn, id, node).await;
        round.map_err(|e| refused(&conn, e))
    }

    async fn attach_on(
        &self,
        conn: &Connection,
        id: &str,
        node: &str,
    ) -> Result<host::Record, Fail> {
        let link = |e: io::Error| Fail::Link(format!("lost the link: {e}"));
        let (mut send, mut recv) = conn
            .open_bi()
            .await
            .map_err(|e| Fail::Link(e.to_string()))?;
        let file = self.log_file(id);
        let mut have = std::fs::metadata(&file).map_or(0, |m| m.len());
        wire::send_json(
            &mut send,
            &json!({ "op": "attach", "id": id, "offset": have }),
        )
        .await
        .map_err(link)?;
        let mut log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&file)
            .map_err(|e| Fail::End(format!("cannot write the log: {e}")))?;
        loop {
            let frame = timeout(SILENT, read_frame(&mut recv))
                .await
                .map_err(|_| Fail::Link("the other computer does not answer".into()))?
                .map_err(link)?
                .ok_or_else(|| Fail::Link("the link ended".into()))?;
            self.running(id);
            match frame.split_first() {
                Some((&host::FRAME_LOG, rest)) if rest.len() > 8 => {
                    let (_, data) = rest.split_at(8);
                    log.write_all(data)
                        .map_err(|e| Fail::End(format!("cannot write the log: {e}")))?;
                    have += data.len() as u64;
                    self.note_log(id, have);
                }
                Some((&host::FRAME_JSON, rest)) => {
                    let mut value: Value = serde_json::from_slice(rest)
                        .map_err(|e| Fail::Link(format!("a damaged answer: {e}")))?;
                    value["folder"] = json!("");
                    value["peer"] = json!(node);
                    let record: host::Record = serde_json::from_value(value)
                        .map_err(|e| Fail::Link(format!("a damaged answer: {e}")))?;
                    if record.state.over() {
                        return Ok(record);
                    }
                }
                // A frame without the mark is the error of the other side.
                _ => {
                    let value: Value = serde_json::from_slice(&frame).unwrap_or(Value::Null);
                    let error = value["error"].as_str().unwrap_or("a damaged answer");
                    return Err(Fail::End(error.to_string()));
                }
            }
        }
    }

    /// Bring the result files back. A file here that changed since the start stays, and the
    /// result goes next to it.
    async fn fetch(
        &self,
        id: &str,
        node: &str,
        folder: &Path,
        out: &[String],
        files: &[OutFile],
        start: Option<&(Scan, HashMap<String, Stamp>)>,
    ) -> Result<Vec<WorkResult>, String> {
        let set = tree::globs(out)?;
        let name = self.job(id).map(|j| j.node_name).unwrap_or_default();
        let mut results = Vec::new();
        let mut want: HashMap<u32, (PathBuf, OutFile)> = HashMap::new();
        for (n, file) in files.iter().enumerate() {
            if !tree::safe_rel(&file.path) || !set.is_match(&file.path) || tree::in_vcs(&file.path)
            {
                return Err(format!("a file that nobody asked for: {}", file.path));
            }
            let target = folder.join(&file.path);
            let mut saved_as = None;
            if let Ok(meta) = std::fs::symlink_metadata(&target) {
                let here = tree::hash_file(&target).unwrap_or_default();
                if here == file.hash {
                    results.push(result(file, None));
                    continue;
                }
                let same = start.is_some_and(|(scan, stamps)| {
                    stamps.get(&file.path) == Some(&Stamp::of(&meta))
                        || scan
                            .tree
                            .entries
                            .binary_search_by(|e| e.path.as_str().cmp(&file.path))
                            .is_ok_and(|n| scan.tree.entries[n].hash == here)
                });
                if !same {
                    let (to, there) = free_name(folder, &file.path, &name, &file.hash);
                    saved_as = Some(to);
                    if there {
                        results.push(result(file, saved_as));
                        continue;
                    }
                }
            }
            let to = saved_as.as_ref().map_or(target, |p| folder.join(p));
            want.insert(
                u32::try_from(n).map_err(|_| "too many files")?,
                (to, file.clone()),
            );
            results.push(result(file, saved_as));
        }
        if want.is_empty() {
            return Ok(results);
        }
        let numbers: Vec<u32> = want.keys().copied().collect();
        let conn = self.mesh.dial_work(node).await?;
        let _close = Closer(conn.clone());
        let (mut send, mut recv) = conn.open_bi().await.map_err(|e| e.to_string())?;
        wire::send_json(
            &mut send,
            &json!({ "op": "fetch", "id": id, "files": numbers }),
        )
        .await
        .map_err(|e| e.to_string())?;
        wire::recv_files(
            &mut recv,
            Box::new(move |n, size, body| {
                let (to, file) = want
                    .get(&n)
                    .filter(|(_, f)| f.size == size)
                    .ok_or_else(|| io::Error::other("a file that nobody asked for"))?;
                wire::store(to, body, &file.hash, file.exec)
            }),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(results)
    }
}

fn result(file: &OutFile, saved_as: Option<String>) -> WorkResult {
    WorkResult {
        path: file.path.clone(),
        bytes: file.size,
        saved_as,
    }
}

/// `report/a.xml` from `MINI` → `report/a.from-MINI.xml`.
fn beside(path: &str, node: &str) -> String {
    let node = host::plain_name(node, 24);
    let (dir, name) = path
        .rsplit_once('/')
        .map_or(("", path), |(dir, name)| (dir, name));
    let name = match name.rsplit_once('.') {
        Some((stem, end)) if !stem.is_empty() => format!("{stem}.from-{node}.{end}"),
        _ => format!("{name}.from-{node}"),
    };
    if dir.is_empty() {
        name
    } else {
        format!("{dir}/{name}")
    }
}

/// A name next to `path` that no other file has. `true`: the result is there already.
fn free_name(folder: &Path, path: &str, node: &str, hash: &str) -> (String, bool) {
    let node = host::plain_name(node, 16);
    let mut name = beside(path, &node);
    let mut n = 2;
    while std::fs::symlink_metadata(folder.join(&name)).is_ok() {
        if tree::hash_file(&folder.join(&name)).is_ok_and(|h| h == hash) {
            return (name, true);
        }
        name = beside(path, &format!("{node}-{n}"));
        n += 1;
    }
    (name, false)
}

/// The other side does not know this computer any more: another try does not help.
fn refused(conn: &Connection, fail: Fail) -> Fail {
    let gone = conn.close_reason().is_some_and(|r| {
        let r = r.to_string();
        r.contains("not paired") || r.contains("peer removed")
    });
    if gone {
        Fail::End("that computer removed this one".into())
    } else {
        fail
    }
}

/// Size and time of the files that match `out` now.
fn stamps(folder: &Path, out: &[String]) -> HashMap<String, Stamp> {
    tree::matching(folder, out)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|p| {
            let meta = std::fs::metadata(folder.join(&p)).ok()?;
            Some((p, Stamp::of(&meta)))
        })
        .collect()
}

/// The next answer of the other side on a start stream.
async fn reply(recv: &mut RecvStream, wait: Duration) -> Result<Value, Fail> {
    let value = timeout(wait, wire::recv_json(recv))
        .await
        .map_err(|_| Fail::Link("the other computer does not answer".into()))?
        .map_err(|e| Fail::Link(e.to_string()))?
        .ok_or_else(|| Fail::Link("the link ended".into()))?;
    match value["error"].as_str() {
        Some(e) if e.contains(wire::CHANGED) => Err(Fail::Changed),
        Some(e) => Err(Fail::End(e.to_string())),
        None => Ok(value),
    }
}

/// The link has a direct path, now or in the next seconds.
async fn direct(conn: &Connection) -> bool {
    for _ in 0..20 {
        if aivory_link::path_of(conn).kind == aivory_link::PathKind::Direct {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    false
}

struct Closer(Connection);

impl Drop for Closer {
    fn drop(&mut self) {
        self.0.close(0u32.into(), b"done");
    }
}

/// The length without a cut character at the end.
fn whole_chars(bytes: &[u8]) -> usize {
    match std::str::from_utf8(bytes) {
        Err(e) if e.error_len().is_none() && bytes.len() - e.valid_up_to() < 4 => e.valid_up_to(),
        _ => bytes.len(),
    }
}

fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

/// "Automatic": a machine that is online, allows commands, has the program, the memory, and a
/// free place. The machine with the last copy of the project wins when it is as free.
pub fn choose(
    peers: &[Peer],
    os: Option<&str>,
    tools: &[String],
    last: Option<&str>,
) -> (Option<Peer>, String) {
    let mut best: Option<(i64, &Peer, u64)> = None;
    let mut why_not = String::new();
    for peer in peers {
        let Some(state) = peer
            .state
            .as_ref()
            .filter(|s| peer.online && s.runs_commands())
        else {
            continue;
        };
        let Some(facts) = &state.facts else { continue };
        if os.is_some_and(|os| facts.os != os) {
            why_not = format!("{} has another system", peer.name);
            continue;
        }
        if !tools.is_empty() && !tools.iter().any(|t| facts.tools.contains(t)) {
            why_not = format!("{} has no {}", peer.name, tools.join(" or "));
            continue;
        }
        if state.jobs >= state.max_jobs {
            why_not = format!("{} is busy", peer.name);
            continue;
        }
        if facts.mem_free_mb < state.min_free_mb {
            why_not = format!("{} has too little free memory", peer.name);
            continue;
        }
        let idle = i64::from(facts.cores) * i64::from(100 - facts.load_pct.min(100));
        let near = i64::from(last == Some(peer.id.as_str())) * 400;
        let score = idle + near;
        if best.is_none_or(|(s, ..)| score > s) {
            best = Some((score, peer, facts.mem_free_mb));
        }
    }
    match best {
        Some((_, peer, free)) => (
            Some(peer.clone()),
            format!("free, {:.0} GB of memory", free as f64 / 1024.0),
        ),
        None if why_not.is_empty() => (None, "no other computer runs commands now".into()),
        None => (None, why_not),
    }
}

/// The start of a job that is over, on the clock of this computer. The clock of the other computer
/// can be wrong, but the time between its two stamps is right.
fn started_here(now: i64, started: i64, ended: Option<i64>) -> i64 {
    now - ended.map_or(0, |e| (e - started).max(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wrong_clock_does_not_change_the_length_of_a_job() {
        assert_eq!(started_here(1_000_000, 1_066_000, Some(1_070_000)), 996_000);
        assert_eq!(started_here(1_000_000, 5, None), 1_000_000);
    }

    #[test]
    fn a_conflict_name_keeps_the_ending() {
        assert_eq!(beside("a/b.xml", "MINI PC"), "a/b.from-MINI-PC.xml");
        assert_eq!(beside(".env", "x"), ".env.from-x");
        assert_eq!(beside("LICENSE", "x"), "LICENSE.from-x");
        // A name that is in use stays with its file.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("r.from-x.xml"), "mine").unwrap();
        assert_eq!(
            free_name(dir.path(), "r.xml", "x", "h"),
            ("r.from-x-2.xml".to_string(), false)
        );
        let hash = tree::hash_file(&dir.path().join("r.from-x.xml")).unwrap();
        assert!(free_name(dir.path(), "r.xml", "x", &hash).1);
    }

    #[test]
    fn a_page_of_a_log_ends_at_a_whole_character() {
        let text = "aé".as_bytes();
        assert_eq!(whole_chars(text), 3);
        assert_eq!(whole_chars(&text[..2]), 1);
        assert_eq!(whole_chars(b"\xff\xfe"), 2);
    }

    #[test]
    fn automatic_takes_a_free_machine_with_the_program() {
        let peer = |id: &str, tools: &[&str], jobs: u32, load: u8| {
            serde_json::from_value::<Peer>(json!({
                "id": id, "name": id, "pairedAt": 0, "online": true,
                "state": {
                    "running": 0, "maxRunning": 1, "queued": 0, "providers": [], "codebases": [],
                    "caps": ["work/1"], "jobs": jobs, "maxJobs": 1, "minFreeMb": 4096,
                    "accepts": "commands",
                    "facts": {
                        "os": "windows", "arch": "x86_64", "cores": 8, "memTotalMb": 32000,
                        "memFreeMb": 12000, "loadPct": load, "tools": tools,
                    },
                },
            }))
            .unwrap()
        };
        let peers = [
            peer("a", &["cargo"], 0, 60),
            peer("b", &["cargo"], 0, 10),
            peer("c", &["node"], 0, 0),
            peer("d", &["cargo"], 1, 0),
        ];
        let pick = |peers: &[Peer], tool: &str, last: Option<&str>| {
            choose(peers, Some("windows"), &[tool.to_string()], last)
        };
        let id = |r: (Option<Peer>, String)| r.0.map(|p| p.id);
        assert_eq!(id(pick(&peers, "cargo", None)).as_deref(), Some("b"));
        // The copy on `a` is worth more than the lower load of `b`.
        assert_eq!(id(pick(&peers, "cargo", Some("a"))).as_deref(), Some("a"));
        assert_eq!(pick(&peers, "zig", None).0, None);
        // A project of Linux does not go to Windows by itself.
        let linux = choose(&peers, Some("linux"), &["cargo".into()], None);
        assert!(linux.0.is_none() && linux.1.contains("another system"));
        let (none, why) = pick(&peers[3..], "cargo", None);
        assert!(none.is_none() && why.contains("busy"), "{why}");
        let mut off = peers.to_vec();
        for p in &mut off {
            p.state.as_mut().unwrap().accepts = PeerRight::Sessions;
        }
        assert_eq!(choose(&off, None, &[], None).0, None);
    }
}
