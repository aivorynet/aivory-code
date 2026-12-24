//! The agent tool `run_on`: an agent runs a command of its project on another machine.
//!
//! The start of a command asks the user, like each shell command. The log, the state and the
//! stop of a job do not ask. The tool shows only while a paired machine allows commands.

use std::path::Path;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use aivory_agents::mcp::AgentTools;
use aivory_protocol::work::{WorkJob, WorkLogParams, WorkStartParams, WorkState};
use serde_json::{Value, json};

use super::Work;

pub const RUN_ON: &str = "run_on";
/// One call waits at most this long for the end of the job.
const WAIT: Duration = Duration::from_secs(50);
/// The end of the log in an answer.
const TAIL: i64 = 6000;

/// The tools of the daemon with `run_on`.
pub struct WithJobs {
    inner: Arc<dyn AgentTools>,
    work: Weak<Work>,
}

impl std::fmt::Debug for WithJobs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WithJobs").finish_non_exhaustive()
    }
}

impl WithJobs {
    pub fn new(inner: Arc<dyn AgentTools>, work: &Arc<Work>) -> Self {
        Self {
            inner,
            work: Arc::downgrade(work),
        }
    }

    fn machines(&self) -> Vec<String> {
        self.work.upgrade().map_or_else(Vec::new, |work| {
            work.mesh()
                .list()
                .peers
                .iter()
                .filter(|p| p.state.as_ref().is_some_and(|s| s.runs_commands()))
                .map(|p| {
                    let facts = p.state.as_ref().and_then(|s| s.facts.as_ref());
                    let what = facts.map_or_else(String::new, |f| {
                        format!(
                            " ({}, {} cores, {} GB)",
                            f.os,
                            f.cores,
                            f.mem_total_mb / 1024
                        )
                    });
                    format!("{}{what}", p.name)
                })
                .collect()
        })
    }
}

impl AgentTools for WithJobs {
    fn call(&self, tool: &str, args: &Value, cwd: Option<&Path>) -> Result<String, String> {
        self.call_as(tool, args, cwd, None)
    }

    fn call_as(
        &self,
        tool: &str,
        args: &Value,
        cwd: Option<&Path>,
        session: Option<&str>,
    ) -> Result<String, String> {
        if tool != RUN_ON {
            return self.inner.call_as(tool, args, cwd, session);
        }
        let work = self.work.upgrade().ok_or("the daemon stops")?;
        run_on(&work, args, cwd, session)
    }

    fn extra_tools(&self) -> Vec<Value> {
        self.inner.extra_tools()
    }

    fn guarded_tools(&self) -> Vec<Value> {
        let machines = self.machines();
        if machines.is_empty() {
            return Vec::new();
        }
        vec![definition(&machines.join(", "))]
    }
}

fn definition(machines: &str) -> Value {
    json!({
        "name": RUN_ON,
        "description": format!("Run a command of this project on another computer of the user: {machines}. Use it for long builds, test runs and other heavy commands, so that this computer stays free. The present state of the project folder goes along with its uncommitted changes, without the ignored files, build folders, `.git` and files with secrets. Changes that the command makes to files stay there; name the files that you need back in `out`. A call waits up to 50 seconds. When the job runs longer, the answer has its id: call again with `action: wait`."),
        "inputSchema": {
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["start", "wait", "log", "stop"], "description": "Default: `start`. `wait` waits up to 50 seconds for the end of `job`. `log` reads the end of the log. `stop` ends the job." },
                "command": { "type": "string", "description": "For `start`: one line for the shell of the other computer (cmd on Windows, sh on macOS and Linux)." },
                "folder": { "type": "string", "description": "The project folder. Default: your working folder." },
                "on": { "type": "string", "description": "The name of the computer. Default: automatic. With automatic, the command runs on this computer when no other one is free." },
                "image": { "type": "string", "description": "Run it in a container with this image, for a Linux command on another system." },
                "out": { "type": "array", "items": { "type": "string" }, "description": "Result files to bring back: paths or globs relative to the folder." },
                "timeout_secs": { "type": "integer", "minimum": 0 },
                "job": { "type": "string", "description": "The id of the job, for the other actions." },
            },
        },
    })
}

fn run_on(
    work: &Arc<Work>,
    args: &Value,
    cwd: Option<&Path>,
    session: Option<&str>,
) -> Result<String, String> {
    let text = |name: &str| args.get(name).and_then(Value::as_str).map(str::to_string);
    let id = || text("job").ok_or_else(|| "give the id in `job`".to_string());
    let job = match text("action").as_deref() {
        None | Some("start") => {
            let within = text("image").map(|i| format!("image:{i}"));
            let folder = text("folder")
                .or_else(|| cwd.map(|c| c.to_string_lossy().into_owned()))
                .ok_or("give the `folder`")?;
            let job = work.begin(WorkStartParams {
                folder,
                shell: Some(text("command").ok_or("give the `command`")?),
                node: text("on"),
                within,
                out: args["out"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default(),
                timeout_secs: args["timeout_secs"].as_u64().unwrap_or(0),
                session: session.map(str::to_string),
                ..WorkStartParams::default()
            })?;
            wait(work, &job.id)?
        }
        Some("wait") => wait(work, &id()?)?,
        Some("log") => work.get(&id()?)?,
        Some("stop") => {
            work.stop(&id()?)?;
            wait(work, &id()?)?
        }
        Some(other) => return Err(format!("unknown action `{other}`")),
    };
    let log = work.log(&WorkLogParams {
        id: job.id.clone(),
        offset: -TAIL,
        wait_ms: 0,
    })?;
    Ok(report(&job, &log.text))
}

fn wait(work: &Work, id: &str) -> Result<WorkJob, String> {
    let end = Instant::now() + WAIT;
    loop {
        let job = work.get(id)?;
        if job.state.over() || Instant::now() >= end {
            return Ok(job);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn report(job: &WorkJob, log: &str) -> String {
    let mut out = match job.state {
        WorkState::Done => format!("job {} on {}: done, exit code 0", job.id, job.node_name),
        WorkState::Failed => match job.exit_code {
            Some(code) => format!("job {} on {}: exit code {code}", job.id, job.node_name),
            None => format!("job {} on {}: failed", job.id, job.node_name),
        },
        WorkState::Stopped => format!("job {} on {}: stopped", job.id, job.node_name),
        WorkState::LinkLost => format!(
            "job {} on {}: the link is lost, the command runs on; use `wait`",
            job.id, job.node_name
        ),
        _ => format!(
            "job {} on {}: not over yet; use `wait` with this id",
            job.id, job.node_name
        ),
    };
    for text in [&job.why, &job.note] {
        if !text.is_empty() {
            out.push_str(&format!("\n{text}"));
        }
    }
    for r in &job.results {
        let place = r.saved_as.as_ref().map_or_else(String::new, |p| {
            format!(" (the file here changed too, so it is in {p})")
        });
        out.push_str(&format!("\nresult: {}{place}", r.path));
    }
    if !job.left_out.is_empty() {
        out.push_str(&format!(
            "\nnot copied: {}",
            job.left_out
                .iter()
                .take(10)
                .cloned()
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }
    if !log.trim().is_empty() {
        out.push_str("\n--- end of the log\n");
        out.push_str(log.trim_end());
    }
    out
}
