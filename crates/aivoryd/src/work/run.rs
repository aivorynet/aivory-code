//! Run one command of a job: its output goes to a log file, and a stop ends the whole tree of
//! programs (a job object on Windows, a process group elsewhere).

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use process_wrap::std::CommandWrap;
#[cfg(windows)]
use process_wrap::std::JobObject;
#[cfg(unix)]
use process_wrap::std::ProcessGroup;
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

const TICK: Duration = Duration::from_millis(100);
const CHECK: Duration = Duration::from_secs(2);
/// A job stops when the machine has less free memory than this for three checks.
const LAST_MEMORY_MB: u64 = 512;
/// A job stops when its log is larger than this.
const MAX_LOG: u64 = 1024 * 1024 * 1024;

#[derive(Debug, Clone, Default)]
pub struct Spec {
    pub command: Vec<String>,
    /// One line for the shell, in place of `command`.
    pub shell: Option<String>,
    pub cwd: PathBuf,
    /// See [`Within`].
    pub within: Option<String>,
    /// `NAME=value`.
    pub env: Vec<String>,
    pub timeout: Option<Duration>,
    pub log: PathBuf,
}

/// How the command ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct End {
    pub code: Option<i32>,
    /// Why this program ended the command. `None`: the command ended itself.
    pub stopped: Option<String>,
}

fn pid_file(log: &Path) -> PathBuf {
    log.with_extension("pid")
}

/// Remember the process of a job next to its log, for [`reap`].
fn remember(log: &Path, pid: u32) {
    let id = Pid::from_u32(pid);
    let mut sys = System::new();
    sys.refresh_processes_specifics(ProcessesToUpdate::Some(&[id]), ProcessRefreshKind::new());
    if let Some(p) = sys.process(id) {
        let _ = std::fs::write(pid_file(log), format!("{pid} {}", p.start_time()));
    }
}

/// End the command of a job that the last run of this program left behind (a crash, a kill).
pub fn reap(log: &Path) {
    let file = pid_file(log);
    let Ok(text) = std::fs::read_to_string(&file) else {
        return;
    };
    let _ = std::fs::remove_file(&file);
    let mut parts = text.split(' ').map(str::parse::<u64>);
    let (Some(Ok(pid)), Some(Ok(start))) = (parts.next(), parts.next()) else {
        return;
    };
    let Ok(pid) = u32::try_from(pid) else { return };
    let root = Pid::from_u32(pid);
    let mut sys = System::new();
    sys.refresh_processes_specifics(ProcessesToUpdate::All, ProcessRefreshKind::new());
    // Another program has the number now.
    if sys.process(root).is_some_and(|p| p.start_time() != start) {
        return;
    }
    let mut tree = vec![root];
    let mut at = 0;
    while at < tree.len() {
        for (id, p) in sys.processes() {
            if p.parent() == Some(tree[at]) && p.start_time() >= start && !tree.contains(id) {
                tree.push(*id);
            }
        }
        at += 1;
    }
    #[cfg(unix)]
    let _ = std::process::Command::new("kill")
        .args(["-KILL", "--", &format!("-{pid}")])
        .stderr(Stdio::null())
        .status();
    for id in tree {
        if let Some(p) = sys.process(id) {
            p.kill();
        }
    }
}

/// The command as one line, for people.
pub fn line_of(command: &[String], shell: Option<&str>) -> String {
    shell.map_or_else(
        || {
            command
                .iter()
                .map(|a| {
                    if a.is_empty() || a.contains([' ', '"']) {
                        format!("\"{}\"", a.replace('"', "\\\""))
                    } else {
                        a.clone()
                    }
                })
                .collect::<Vec<_>>()
                .join(" ")
        },
        str::to_string,
    )
}

/// Folders with programs that a service does not have in its PATH (macOS, Linux).
fn wide_path() -> Option<std::ffi::OsString> {
    if cfg!(windows) {
        return None;
    }
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let more = [
        home.as_ref().map(|h| h.join(".cargo/bin")),
        home.as_ref().map(|h| h.join(".local/bin")),
        Some(PathBuf::from("/opt/homebrew/bin")),
        Some(PathBuf::from("/usr/local/bin")),
    ];
    for dir in more.into_iter().flatten() {
        if dir.is_dir() && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    std::env::join_paths(dirs).ok()
}

/// Find a program for a job, also in the folders of [`wide_path`].
pub fn find_program(name: &str, cwd: &Path) -> Option<PathBuf> {
    let path = Path::new(name);
    if path.components().count() > 1 {
        let full = if path.is_absolute() {
            path.to_path_buf()
        } else {
            cwd.join(path)
        };
        let exts: &[&str] = if cfg!(windows) {
            &["", ".exe", ".cmd", ".bat"]
        } else {
            &[""]
        };
        return exts
            .iter()
            .map(|e| {
                let mut p = full.clone().into_os_string();
                p.push(e);
                PathBuf::from(p)
            })
            .find(|p| p.is_file());
    }
    if let Ok(found) = aivory_agents::resolve_program(path) {
        return Some(found);
    }
    wide_path().and_then(|dirs| {
        std::env::split_paths(&dirs)
            .map(|d| d.join(name))
            .find(|p| p.is_file())
    })
}

/// A Linux in this machine that runs the command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Within {
    Image(String),
    /// The name of the distribution. `None`: the default one.
    Wsl(Option<String>),
}

impl Within {
    pub fn parse(text: Option<&str>) -> Result<Option<Self>, String> {
        let Some(text) = text else { return Ok(None) };
        let plain =
            |s: &str| !s.is_empty() && !s.starts_with('-') && !s.contains(char::is_whitespace);
        match text.split_once(':') {
            Some(("image", name)) if plain(name) => Ok(Some(Self::Image(name.into()))),
            Some(("wsl", name)) if plain(name) => Ok(Some(Self::Wsl(Some(name.into())))),
            None if text == "wsl" => Ok(Some(Self::Wsl(None))),
            _ => Err(format!("'{text}' is not an image or a WSL distribution")),
        }
    }

    /// The program and its arguments for the command of the job. `mark` names the job.
    fn command(&self, spec: &Spec, mark: &str) -> Result<(PathBuf, Vec<String>), String> {
        let find = |name: &str| find_program(name, &spec.cwd);
        let inner: Vec<String> = match &spec.shell {
            Some(line) => vec!["sh".into(), "-lc".into(), line.clone()],
            None => spec.command.clone(),
        };
        match self {
            Self::Image(image) => {
                let program = find("docker")
                    .or_else(|| find("podman"))
                    .ok_or("this computer has no Docker and no Podman")?;
                let mut args: Vec<String> =
                    ["run", "--rm", "--init", "--name", mark, "-w", "/work"]
                        .map(String::from)
                        .to_vec();
                args.push("-v".into());
                args.push(format!("{}:/work", spec.cwd.display()));
                #[cfg(unix)]
                if let Ok(meta) = std::fs::metadata(&spec.cwd) {
                    use std::os::unix::fs::MetadataExt as _;
                    args.push("--user".into());
                    args.push(format!("{}:{}", meta.uid(), meta.gid()));
                }
                for pair in &spec.env {
                    args.push("-e".into());
                    args.push(pair.clone());
                }
                args.push(image.clone());
                args.extend(inner);
                Ok((program, args))
            }
            Self::Wsl(distro) => {
                let program = find("wsl").ok_or("this computer has no WSL")?;
                let mut args = Vec::new();
                if let Some(d) = distro {
                    args.extend(["-d".into(), d.clone()]);
                }
                args.extend(["--cd".into(), spec.cwd.display().to_string()]);
                args.extend(["--exec".into(), "env".into(), format!("AIVORY_JOB={mark}")]);
                args.extend(spec.env.iter().cloned());
                args.extend(inner);
                Ok((program, args))
            }
        }
    }

    /// End the programs of the job inside. The program outside does not take them along.
    fn end(&self, spec: &Spec, mark: &str) {
        let (name, args): (&str, Vec<String>) = match self {
            Self::Image(_) => {
                let name = if find_program("docker", &spec.cwd).is_some() {
                    "docker"
                } else {
                    "podman"
                };
                (name, vec!["kill".into(), mark.into()])
            }
            Self::Wsl(distro) => {
                let mut args = Vec::new();
                if let Some(d) = distro {
                    args.extend(["-d".into(), d.clone()]);
                }
                let line = format!(
                    "for p in /proc/[0-9]*; do tr '\\0' '\\n' < $p/environ 2>/dev/null | grep -qx AIVORY_JOB={mark} && kill -9 ${{p#/proc/}}; done"
                );
                args.extend(["--exec".into(), "sh".into(), "-c".into(), line]);
                ("wsl", args)
            }
        };
        if let Some(program) = find_program(name, &spec.cwd) {
            let _ = std::process::Command::new(program)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

/// The name of the job inside a container or WSL: the name of its log file.
fn mark_of(log: &Path) -> String {
    let stem = log.file_stem().unwrap_or_default().to_string_lossy();
    format!("aivory-{}", super::host::plain_name(&stem, 60))
}

fn build(spec: &Spec) -> Result<CommandWrap, String> {
    let log = || {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&spec.log)
            .map_err(|e| format!("cannot write the log: {e}"))
    };
    let (out, err) = (log()?, log()?);
    let within = Within::parse(spec.within.as_deref())?;
    let mut wrap = match &spec.shell {
        _ if within.is_some() => {
            let within = within.as_ref().ok_or("no Linux")?;
            let (program, args) = within.command(spec, &mark_of(&spec.log))?;
            CommandWrap::with_new(program, |c| {
                // The messages of `wsl` itself as UTF-8, like the output of the command.
                c.args(args).env("WSL_UTF8", "1");
            })
        }
        #[cfg(windows)]
        Some(line) => {
            use std::os::windows::process::CommandExt as _;
            CommandWrap::with_new("cmd.exe", |c| {
                c.raw_arg("/d /s /c").raw_arg(format!("\"{line}\""));
            })
        }
        #[cfg(not(windows))]
        Some(line) => {
            let shell = std::env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into());
            CommandWrap::with_new(shell, |c| {
                c.args(["-lc", line]);
            })
        }
        None => {
            let (name, args) = spec.command.split_first().ok_or("no command")?;
            let program = find_program(name, &spec.cwd)
                .ok_or_else(|| format!("the program '{name}' is not on this computer"))?;
            CommandWrap::with_new(program, |c| {
                c.args(args);
            })
        }
    };
    let command = wrap.command_mut();
    command
        .current_dir(&spec.cwd)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err);
    if let Some(path) = wide_path() {
        command.env("PATH", path);
    }
    for pair in &spec.env {
        let (name, value) = pair
            .split_once('=')
            .filter(|(n, _)| !n.is_empty())
            .ok_or_else(|| format!("'{pair}' is not NAME=value"))?;
        if within.is_none() {
            command.env(name, value);
        }
    }
    #[cfg(windows)]
    wrap.wrap(JobObject);
    #[cfg(unix)]
    wrap.wrap(ProcessGroup::leader());
    Ok(wrap)
}

/// Run the command to its end. `stop` gives the reason when somebody wants it to end.
pub fn run(spec: &Spec, stop: &dyn Fn() -> Option<String>) -> Result<End, String> {
    let end = run_to_end(spec, stop);
    if let Ok(Some(within)) = Within::parse(spec.within.as_deref())
        && !matches!(&end, Ok(e) if e.stopped.is_none())
    {
        within.end(spec, &mark_of(&spec.log));
    }
    let _ = std::fs::remove_file(pid_file(&spec.log));
    end
}

fn run_to_end(spec: &Spec, stop: &dyn Fn() -> Option<String>) -> Result<End, String> {
    let mut child = build(spec)?
        .spawn()
        .map_err(|e| format!("cannot start the command: {e}"))?;
    remember(&spec.log, child.id());
    // The computer does not go to sleep while the command runs.
    let _awake = keepawake::Builder::default()
        .idle(true)
        .reason("A job runs")
        .app_name("AIVory Code")
        .app_reverse_domain("net.aivory.code")
        .create();
    let started = Instant::now();
    let mut checked = Instant::now();
    let mut low = 0;
    let mut sys = System::new();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // Programs that the command left behind would hold files of the folder.
                let _ = child.start_kill();
                return Ok(End {
                    code: status.code(),
                    stopped: None,
                });
            }
            Ok(None) => {}
            Err(e) => {
                let _ = child.start_kill();
                return Err(format!("lost the command: {e}"));
            }
        }
        let mut why = stop();
        if why.is_none() && spec.timeout.is_some_and(|t| started.elapsed() >= t) {
            why = Some("the time limit is over".into());
        }
        if why.is_none() && checked.elapsed() >= CHECK {
            checked = Instant::now();
            sys.refresh_memory();
            let free = sys.available_memory() / 1024 / 1024;
            low = if free > 0 && free < LAST_MEMORY_MB {
                low + 1
            } else {
                0
            };
            if low >= 3 {
                why = Some("the computer had almost no free memory".into());
            } else if std::fs::metadata(&spec.log).is_ok_and(|m| m.len() > MAX_LOG) {
                why = Some("the log is larger than 1 GB".into());
            }
        }
        if let Some(why) = why {
            let _ = child.start_kill();
            for _ in 0..50 {
                if !matches!(child.try_wait(), Ok(None)) {
                    break;
                }
                std::thread::sleep(TICK);
            }
            return Ok(End {
                code: None,
                stopped: Some(why),
            });
        }
        std::thread::sleep(TICK);
    }
}

/// The last line with text in a piece of the log, without terminal codes.
pub fn last_line(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    text.lines()
        .rev()
        .map(plain)
        .find(|l| !l.is_empty())
        .map(|l| l.chars().take(160).collect())
}

fn plain(line: &str) -> String {
    let mut out = String::new();
    let mut chars = line.rsplit('\r').next().unwrap_or(line).chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.next_if_eq(&'[').is_some() {
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
        } else if !c.is_control() {
            out.push(c);
        }
    }
    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(dir: &Path, shell: &str) -> Spec {
        Spec {
            shell: Some(shell.into()),
            cwd: dir.to_path_buf(),
            log: dir.join("log"),
            ..Spec::default()
        }
    }

    #[test]
    fn a_command_writes_its_log_and_its_exit_code() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = spec(dir.path(), "echo out && echo err 1>&2 && exit 3");
        s.env = vec!["A=b".into()];
        let end = run(&s, &|| None).unwrap();
        assert_eq!(end.code, Some(3));
        let log = std::fs::read(dir.path().join("log")).unwrap();
        let text = String::from_utf8_lossy(&log).into_owned();
        assert!(text.contains("out") && text.contains("err"), "{text}");
        assert_eq!(last_line(&log).as_deref(), Some("err"));
    }

    #[test]
    fn a_stop_ends_the_programs_that_the_command_started() {
        let dir = tempfile::tempdir().unwrap();
        // The child writes a file after 3 s, when it still lives.
        let line = if cfg!(windows) {
            "cmd /c \"ping -n 4 127.0.0.1 >nul & echo x> late.txt\""
        } else {
            "sh -c 'sleep 3; echo x > late.txt'; true"
        };
        let begin = Instant::now();
        let end = run(&spec(dir.path(), line), &|| {
            (begin.elapsed() > Duration::from_millis(600)).then(|| "you stopped it".to_string())
        })
        .unwrap();
        assert_eq!(end.stopped.as_deref(), Some("you stopped it"));
        std::thread::sleep(Duration::from_secs(4));
        assert!(!dir.path().join("late.txt").exists());
    }

    #[test]
    fn a_job_can_run_in_a_linux_of_the_machine() {
        assert_eq!(Within::parse(None), Ok(None));
        assert_eq!(
            Within::parse(Some("image:rust:1.90")),
            Ok(Some(Within::Image("rust:1.90".into())))
        );
        assert_eq!(Within::parse(Some("wsl")), Ok(Some(Within::Wsl(None))));
        for bad in ["", "image:", "image:--privileged", "wsl:a b", "vm:x"] {
            assert!(Within::parse(Some(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_command_of_the_last_run_ends() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let (program, args): (_, &[&str]) = if cfg!(windows) {
            ("ping", &["-n", "20", "127.0.0.1"])
        } else {
            ("sleep", &["20"])
        };
        let mut child = std::process::Command::new(program)
            .args(args)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        // A number that another program has now: nothing happens.
        std::fs::write(pid_file(&log), format!("{} 1", child.id())).unwrap();
        reap(&log);
        assert!(child.try_wait().unwrap().is_none());
        remember(&log, child.id());
        reap(&log);
        let begin = Instant::now();
        while child.try_wait().unwrap().is_none() {
            assert!(begin.elapsed() < Duration::from_secs(5), "it still runs");
            std::thread::sleep(TICK);
        }
        assert!(!pid_file(&log).exists());
    }

    #[test]
    fn a_missing_program_and_a_time_limit_say_so() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Spec {
            command: vec!["no-such-program-here".into()],
            ..spec(dir.path(), "")
        };
        s.shell = None;
        assert!(run(&s, &|| None).unwrap_err().contains("no-such-program"));
        let wait = if cfg!(windows) {
            "ping -n 10 127.0.0.1 >nul"
        } else {
            "sleep 10"
        };
        let mut s = spec(dir.path(), wait);
        s.timeout = Some(Duration::from_millis(300));
        assert!(run(&s, &|| None).unwrap().stopped.is_some());
    }

    #[test]
    fn the_last_line_has_no_terminal_codes() {
        assert_eq!(
            last_line(b"a\n\x1b[32mBuilding\x1b[0m 3\r\x1b[32mBuilding\x1b[0m 4\n\n").as_deref(),
            Some("Building 4")
        );
        assert_eq!(last_line(b"\n\n"), None);
        assert_eq!(line_of(&["a b".into(), "c".into()], None), "\"a b\" c");
    }
}
