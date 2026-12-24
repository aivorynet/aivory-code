//! `aivoryd run` and `aivoryd jobs`.

use std::io::{self, Write as _};
use std::process::ExitCode;

use aivory_protocol::work::{WorkJob, WorkLog, WorkStartParams, WorkState};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::{Endpoint, client};

fn ask<T: DeserializeOwned>(ep: &Endpoint, method: &str, params: Value) -> Result<T, String> {
    let mut answer = client::call(ep, method, params, &mut |_| {}).map_err(|e| {
        format!(
            "cannot reach the daemon at {}: {e}; start AIVory Code",
            ep.address()
        )
    })?;
    if let Some(e) = answer.get("error") {
        return Err(e["message"].as_str().unwrap_or("error").to_string());
    }
    serde_json::from_value(answer["result"].take()).map_err(|e| e.to_string())
}

/// `aivoryd run`: start the job, print its log, and end with its exit code.
pub fn run(ep: &Endpoint, params: &WorkStartParams, detach: bool) -> Result<ExitCode, String> {
    let job: WorkJob = ask(ep, "work/start", json!(params))?;
    let why = if job.why.is_empty() {
        String::new()
    } else {
        format!(" ({})", job.why)
    };
    eprintln!("job {} on {}{why}", job.id, job.node_name);
    if detach {
        return Ok(ExitCode::SUCCESS);
    }
    let (id, stop) = (job.id.clone(), ep.clone());
    std::thread::spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        if rt.block_on(tokio::signal::ctrl_c()).is_ok() {
            let _: Result<Value, String> = ask(&stop, "work/stop", json!({ "id": id }));
        }
    });
    follow(ep, &job.id, 0)
}

/// Print the log from `offset` to the end of the job.
pub fn follow(ep: &Endpoint, id: &str, offset: i64) -> Result<ExitCode, String> {
    let mut offset = offset;
    let mut told = String::new();
    let mut left_out = false;
    loop {
        let log: WorkLog = ask(
            ep,
            "work/log",
            json!({ "id": id, "offset": offset, "waitMs": 1000 }),
        )?;
        let mut out = io::stdout().lock();
        out.write_all(log.text.as_bytes())
            .and_then(|()| out.flush())
            .map_err(|e| e.to_string())?;
        drop(out);
        offset = i64::try_from(log.next).unwrap_or(i64::MAX);
        let job = &log.job;
        if !left_out && !job.left_out.is_empty() {
            left_out = true;
            eprintln!("not copied: {}", job.left_out.join("; "));
        }
        if job.state.over() && log.text.is_empty() {
            return Ok(end(job));
        }
        let now = state(job);
        if now != told && !job.state.over() {
            eprintln!("{now}");
            told = now;
        }
    }
}

fn state(job: &WorkJob) -> String {
    let note = if job.note.is_empty() {
        String::new()
    } else {
        format!(": {}", job.note)
    };
    match job.state {
        WorkState::Waiting => format!("waiting{note}"),
        WorkState::Copying => format!(
            "copying {} files, {:.1} MB to send",
            job.files,
            job.send_bytes as f64 / 1e6
        ),
        WorkState::Running => format!("running on {}", job.node_name),
        WorkState::LinkLost => format!("link lost{note}; the command runs on"),
        WorkState::Done => "done".into(),
        WorkState::Failed => format!("failed{note}"),
        WorkState::Stopped => format!("stopped{note}"),
    }
}

fn end(job: &WorkJob) -> ExitCode {
    for r in &job.results {
        match &r.saved_as {
            Some(p) => eprintln!("result: {} (the file here changed too: {p})", r.path),
            None => eprintln!("result: {}", r.path),
        }
    }
    match (job.state, job.exit_code) {
        (WorkState::Done, _) => {
            if !job.note.is_empty() {
                eprintln!("{}", job.note);
            }
            ExitCode::SUCCESS
        }
        (_, Some(code)) if code != 0 => {
            if !job.note.is_empty() {
                eprintln!("{}", job.note);
            }
            eprintln!("exit code {code}");
            ExitCode::from(u8::try_from(code).unwrap_or(1).max(1))
        }
        _ => {
            eprintln!("{}", state(job));
            ExitCode::from(1)
        }
    }
}

/// `aivoryd jobs`.
pub fn list(ep: &Endpoint) -> Result<ExitCode, String> {
    let list: aivory_protocol::work::WorkList = ask(ep, "work/list", json!({}))?;
    if list.jobs.is_empty() {
        println!("no jobs");
    }
    for job in &list.jobs {
        println!(
            "{}  {:<16}  {:<12}  {}  {}",
            job.id,
            job.node_name,
            state(job).split(':').next().unwrap_or_default(),
            job.project,
            job.command
        );
    }
    Ok(ExitCode::SUCCESS)
}

/// `aivoryd jobs stop` and `aivoryd jobs forget`.
pub fn tell(ep: &Endpoint, method: &str, id: &str) -> Result<ExitCode, String> {
    let _: Value = ask(ep, method, json!({ "id": id }))?;
    Ok(ExitCode::SUCCESS)
}
