//! Jobs on another machine, in one process: two daemons with the iroh link on localhost.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aivory_link::endpoint::RelayChoice;
use aivory_protocol::work::{PeerRight, WorkJob, WorkLogParams, WorkStartParams, WorkState};
use aivory_sessions::StoreRoots;
use aivoryd::iroh_link::{IrohLink, IrohOptions};
use aivoryd::mesh::{Mesh, MeshHost};
use aivoryd::remote::Pairings;
use aivoryd::work::Work;
use aivoryd::{Config, Daemon};
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(40);

struct Machine {
    dir: tempfile::TempDir,
    mesh: Arc<Mesh>,
    work: Arc<Work>,
    daemon: Arc<Daemon>,
    _host: Arc<aivoryd::mesh_host::DaemonHost>,
    _link: IrohLink,
}

impl Machine {
    fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("none");
        let config = Config {
            roots: StoreRoots {
                claude: empty.clone(),
                codex: empty.clone(),
                gemini: empty,
            },
            cache_file: None,
        };
        let pairings = Arc::new(Pairings::load_with(None, None));
        let mesh = Mesh::load(Some(dir.path().join("peers.json")));
        let work = Work::new(dir.path().join("data"), Arc::clone(&mesh));
        let daemon = Arc::new(
            Daemon::with_live(config, aivoryd::live::LiveOptions::default())
                .with_pairings(Arc::clone(&pairings))
                .with_mesh(Arc::clone(&mesh))
                .with_work(Arc::clone(&work)),
        );
        // The machine of the test can have little free memory.
        let mut prefs = work.prefs();
        prefs.min_free_gb = 0;
        work.set_prefs(prefs);
        let host = aivoryd::mesh_host::DaemonHost::new(&daemon);
        mesh.set_host(Arc::clone(&host) as Arc<dyn MeshHost>);
        let link = IrohLink::start(
            Arc::clone(&daemon),
            pairings,
            IrohOptions {
                secret_file: None,
                relay: RelayChoice::Disabled,
                bind: Some("127.0.0.1:0".parse().unwrap()),
                mesh: Some(Arc::clone(&mesh)),
            },
        )
        .expect("the iroh link starts");
        work.start();
        Self {
            dir,
            mesh,
            work,
            daemon,
            _host: host,
            _link: link,
        }
    }

    fn call(&self, method: &str, params: Value) -> Value {
        let line = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let (out, _rx) = aivoryd::Outbox::new(64);
        self.daemon.handle_line(&line.to_string(), &out).unwrap()
    }

    fn job(&self, p: WorkStartParams) -> WorkJob {
        let job = self.work.begin(p).unwrap();
        self.end(&job.id)
    }

    fn end(&self, id: &str) -> WorkJob {
        self.until(id, |j| j.state.over())
    }

    fn until(&self, id: &str, ok: impl Fn(&WorkJob) -> bool) -> WorkJob {
        let begin = Instant::now();
        loop {
            let job = self.work.get(id).unwrap();
            if ok(&job) {
                return job;
            }
            assert!(begin.elapsed() < WAIT, "the job stays: {job:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn log(&self, id: &str) -> String {
        self.work
            .log(&WorkLogParams {
                id: id.into(),
                offset: 0,
                wait_ms: 0,
            })
            .unwrap()
            .text
    }
}

/// Two paired machines: the second one lets the first one do `right`.
fn pair(right: PeerRight) -> (Machine, Machine) {
    let (a, b) = (Machine::start(), Machine::start());
    let invite = b.mesh.invite().unwrap();
    a.mesh.join(&invite.url).unwrap();
    b.mesh.set_right(&a.mesh.node(), right).unwrap();
    let begin = Instant::now();
    while !a.mesh.list().peers.iter().any(|p| p.online) {
        assert!(begin.elapsed() < WAIT, "the machines find each other");
        std::thread::sleep(Duration::from_millis(50));
    }
    (a, b)
}

fn write(root: &Path, rel: &str, text: &str) {
    let file = root.join(rel);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, text).unwrap();
}

fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.txt", "alpha\n");
    write(dir.path(), "sub/b.txt", "beta\n");
    write(dir.path(), ".env", "PASSWORD=1");
    write(dir.path(), ".gitignore", "out/\n");
    dir
}

fn shell(folder: &Path, b: &Machine, line: &str) -> WorkStartParams {
    WorkStartParams {
        folder: folder.to_string_lossy().into_owned(),
        shell: Some(line.into()),
        node: Some(b.mesh.node()),
        ..WorkStartParams::default()
    }
}

const SHOW: &str = if cfg!(windows) { "type" } else { "cat" };
const SLOW: &str = if cfg!(windows) {
    "echo begin&& ping -n 60 127.0.0.1 >nul"
} else {
    "echo begin; sleep 60"
};

fn src_of(b: &Machine) -> PathBuf {
    let peer = std::fs::read_dir(b.dir.path().join("data/w"))
        .unwrap()
        .flatten()
        .find(|e| e.file_name() != "done")
        .unwrap()
        .path();
    std::fs::read_dir(peer)
        .unwrap()
        .flatten()
        .next()
        .unwrap()
        .path()
        .join("src")
}

#[test]
fn a_command_runs_on_the_other_machine_with_the_present_files() {
    let (a, b) = pair(PeerRight::Commands);
    let dir = project();
    let line = format!(
        "{SHOW} a.txt&& mkdir out&& echo made> out{0}r.txt",
        std::path::MAIN_SEPARATOR
    );
    let mut p = shell(dir.path(), &b, &line);
    p.out = vec!["out/*.txt".into()];
    let job = a.job(p.clone());
    assert_eq!(job.state, WorkState::Done, "{job:?} {}", a.log(&job.id));
    assert_eq!(job.exit_code, Some(0));
    assert!(a.log(&job.id).contains("alpha"));
    assert_eq!(job.files, 3);
    assert!(job.left_out.iter().any(|l| l.starts_with(".env ")));
    assert!(!src_of(&b).join(".env").exists());
    // The result came back. The command itself changed nothing here.
    let result = std::fs::read_to_string(dir.path().join("out/r.txt")).unwrap();
    assert_eq!(result.trim(), "made");
    assert_eq!(job.results.len(), 1);

    // The second job sends only what changed, and the build folder there stays.
    write(dir.path(), "a.txt", "gamma, not alpha\n");
    std::fs::remove_file(dir.path().join("sub/b.txt")).unwrap();
    let job = a.job(shell(dir.path(), &b, &format!("{SHOW} a.txt")));
    assert_eq!(job.state, WorkState::Done, "{job:?}");
    assert_eq!(job.send_bytes, "gamma, not alpha\n".len() as u64);
    assert!(a.log(&job.id).contains("gamma"));
    assert!(!src_of(&b).join("sub").exists());
    assert!(src_of(&b).join("out/r.txt").exists());

    // A result does not replace a file that changed here during the job.
    let mut p = shell(dir.path(), &b, &format!("echo there> a.txt&& {}", pause(2)));
    p.out = vec!["a.txt".into()];
    let job = a.work.begin(p).unwrap();
    a.until(&job.id, |j| j.state == WorkState::Running);
    write(dir.path(), "a.txt", "my new text\n");
    let job = a.end(&job.id);
    assert_eq!(job.state, WorkState::Done, "{job:?}");
    let beside = job.results[0].saved_as.clone().expect("a conflict file");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
        "my new text\n"
    );
    let there = std::fs::read_to_string(dir.path().join(beside)).unwrap();
    assert_eq!(there.trim(), "there");
}

fn pause(secs: u32) -> String {
    if cfg!(windows) {
        format!("ping -n {} 127.0.0.1 >nul", secs + 1)
    } else {
        format!("sleep {secs}")
    }
}

#[test]
fn exit_codes_stops_and_the_list() {
    let (a, b) = pair(PeerRight::Commands);
    let dir = project();
    let job = a.job(shell(dir.path(), &b, "exit 7"));
    assert_eq!((job.state, job.exit_code), (WorkState::Failed, Some(7)));

    let job = a.work.begin(shell(dir.path(), &b, SLOW)).unwrap();
    a.until(&job.id, |j| j.last_line == "begin");
    assert_eq!(b.work.hosted().len(), 1);
    // The next job of the project waits for this one.
    let next = a.work.begin(shell(dir.path(), &b, "echo next")).unwrap();
    a.until(&next.id, |j| {
        j.state == WorkState::Waiting && !j.note.is_empty()
    });
    let answer = a.call("work/stop", json!({ "id": job.id }));
    assert!(answer.get("error").is_none(), "{answer}");
    assert_eq!(a.end(&job.id).state, WorkState::Stopped);
    assert_eq!(a.end(&next.id).state, WorkState::Done);
    assert!(b.work.hosted().is_empty());

    let list = a.call("work/list", json!({}));
    assert_eq!(list["result"]["jobs"].as_array().unwrap().len(), 3);
    assert_eq!(list["result"]["jobs"][0]["id"], json!(next.id));
    let gone = a.call("work/forget", json!({ "id": next.id }));
    assert!(gone.get("error").is_none(), "{gone}");
    assert!(a.work.get(&next.id).is_err());

    // The other machine takes the right back: the command ends.
    let job = a.work.begin(shell(dir.path(), &b, SLOW)).unwrap();
    a.until(&job.id, |j| j.last_line == "begin");
    b.mesh
        .set_right(&a.mesh.node(), PeerRight::Sessions)
        .unwrap();
    let job = a.end(&job.id);
    assert_eq!(job.state, WorkState::Stopped, "{job:?}");
    assert!(job.note.contains("right"), "{}", job.note);
}

#[test]
fn a_machine_without_the_right_asks_the_user_there() {
    let (a, b) = pair(PeerRight::Sessions);
    let dir = project();
    // A peer cannot give itself the right, and it cannot answer the question.
    for method in ["peers/right", "inbox/answer", "work/start", "settings/set"] {
        assert!(a.mesh.call(&b.mesh.node(), method, json!({})).is_err());
    }
    // Automatic never picks a machine that did not allow it.
    let auto = a.work.pick(&shell(dir.path(), &b, "echo hi"));
    assert!(auto.0.is_none());

    let job = a.work.begin(shell(dir.path(), &b, "echo hi")).unwrap();
    a.until(&job.id, |j| j.note.contains("your OK"));
    let inbox = b.call("inbox/list", json!({}));
    let item = &inbox["result"]["items"][0];
    assert_eq!(item["kind"], "permission", "{inbox}");
    assert!(item["text"].as_str().unwrap().contains("echo hi"));
    let id = item["id"].clone();
    let no = b.call("inbox/answer", json!({ "id": id, "option": "Deny" }));
    assert!(no.get("error").is_none(), "{no}");
    let job = a.end(&job.id);
    assert_eq!(job.state, WorkState::Failed);
    assert!(job.note.contains("said no"), "{}", job.note);
    assert_eq!(b.mesh.right_of(&a.mesh.node()), Some(PeerRight::Sessions));

    let (a, b) = pair(PeerRight::Sessions);
    let job = a.work.begin(shell(dir.path(), &b, "echo hi")).unwrap();
    a.until(&job.id, |j| j.note.contains("your OK"));
    let inbox = b.call("inbox/list", json!({}));
    let id = inbox["result"]["items"][0]["id"].clone();
    b.call("inbox/answer", json!({ "id": id, "option": "Allow" }));
    assert_eq!(a.end(&job.id).state, WorkState::Done);
    let inbox = b.call("inbox/list", json!({}));
    assert!(inbox["result"]["items"].as_array().unwrap().is_empty());
}

#[test]
fn a_job_here_runs_in_the_folder_itself() {
    let a = Machine::start();
    let dir = project();
    let p = WorkStartParams {
        folder: dir.path().to_string_lossy().into_owned(),
        shell: Some("echo x> made.txt".into()),
        ..WorkStartParams::default()
    };
    let job = a.job(p);
    assert_eq!(job.state, WorkState::Done, "{job:?}");
    assert_eq!(job.node, "local");
    assert!(!job.why.is_empty());
    assert!(dir.path().join("made.txt").exists());
}
