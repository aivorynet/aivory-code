//! Jobs on another machine of the mesh (`work/*`): send a project folder with its uncommitted
//! changes, run one command there, read the log, and get result files back.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::UnixMs;

/// The ability that a daemon names in `NodeState.caps` when it can run jobs of peers.
pub const CAP_WORK: &str = "work/1";

/// What a paired machine may do on this machine.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "camelCase")]
pub enum PeerRight {
    /// Nothing: the machine stays paired, but it starts no work here.
    Nothing,
    /// Agent sessions and tasks (the state of every pair before this setting existed).
    #[default]
    Sessions,
    /// Agent sessions, and commands with the rights of the user.
    Commands,
}

/// Params of `peers/right`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct PeerRightParams {
    /// The node id of the peer, or a unique prefix.
    pub id: String,
    pub right: PeerRight,
}

/// What a machine is and has. It goes with each `mesh/ping`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct NodeFacts {
    /// `windows`, `macos`, `linux`.
    pub os: String,
    /// `x86_64`, `aarch64`.
    pub arch: String,
    pub cores: u32,
    pub mem_total_mb: u64,
    pub mem_free_mb: u64,
    /// The processor load of the last seconds, 0 to 100.
    #[serde(default)]
    pub load_pct: u8,
    /// Free space on the disk of the job folders.
    #[serde(default)]
    pub disk_free_mb: u64,
    /// The name of the graphics card. Empty: none found.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub gpu: String,
    /// The programs found on the machine, for example `cargo`, `node`, `docker`.
    #[serde(default)]
    pub tools: Vec<String>,
}

/// The limits of this machine for jobs (settings key `jobs`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct JobPrefs {
    /// Run jobs of paired machines. Off: no machine can run a command here.
    pub on: bool,
    /// Jobs at the same time.
    pub max: u32,
    /// A job starts only when this much memory is free (GB).
    pub min_free_gb: u32,
}

impl Default for JobPrefs {
    fn default() -> Self {
        Self {
            on: true,
            max: 1,
            min_free_gb: 4,
        }
    }
}

impl JobPrefs {
    /// Keep the numbers in their range.
    pub fn clamp(&mut self) {
        self.max = self.max.clamp(1, 16);
        self.min_free_gb = self.min_free_gb.min(256);
    }
}

/// The state of a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum WorkState {
    /// The machine has no free place for the job yet.
    Waiting,
    /// The project folder travels.
    Copying,
    Running,
    /// The link is lost. The command runs on.
    LinkLost,
    /// The command ended with the exit code 0.
    Done,
    /// The command ended with another exit code, or the job could not start.
    Failed,
    /// The user or the agent stopped it.
    Stopped,
}

impl WorkState {
    /// The job is over.
    pub fn over(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Stopped)
    }
}

/// Params of `work/start`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", default)]
pub struct WorkStartParams {
    /// The project folder (absolute). Its present state goes to the machine.
    pub folder: String,
    /// The program and its arguments.
    pub command: Vec<String>,
    /// One line for the shell of the machine, in place of `command`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
    /// `auto` (default), `local`, or a node id, its prefix, or the name of a peer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
    /// Run it in a Linux of the machine: `image:NAME` (a container of Docker or Podman), `wsl`,
    /// or `wsl:DISTRO` (Windows only). Default: the machine itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub within: Option<String>,
    /// The files to bring back: paths or globs relative to `folder`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub out: Vec<String>,
    /// Extra environment variables, `NAME=value`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<String>,
    /// Stop the command after this time. 0: no limit.
    pub timeout_secs: u64,
    /// Files that are left out because they can hold secrets, but go along this time.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allow: Vec<String>,
    /// Send a large folder over the relay too.
    pub relay_ok: bool,
    /// The session that starts the job, when an agent starts it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}

/// One job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WorkJob {
    pub id: String,
    /// The command as one line.
    pub command: String,
    pub folder: String,
    /// The name of the project folder.
    pub project: String,
    /// The node id of the machine. `local`: this machine.
    pub node: String,
    pub node_name: String,
    /// Why Automatic took this machine, for example `12 GB free`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub why: String,
    pub state: WorkState,
    pub created: UnixMs,
    /// When the command started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<UnixMs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<UnixMs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Why the job waits, failed, or stopped.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    /// The id of the folder state that the command saw.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub root: String,
    /// Files in the folder state.
    #[serde(default)]
    pub files: u32,
    /// Bytes to send, and bytes sent.
    #[serde(default)]
    pub send_bytes: u64,
    #[serde(default)]
    pub sent_bytes: u64,
    /// Files that did not go along, with the reason.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_out: Vec<String>,
    /// The last line of the log.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_line: String,
    /// The bytes of the log so far.
    #[serde(default)]
    pub log_bytes: u64,
    /// The result files that came back, relative to `folder`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub results: Vec<WorkResult>,
    /// The session of the agent that started the job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}

/// One result file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WorkResult {
    /// The path that the command wrote.
    pub path: String,
    pub bytes: u64,
    /// The file here changed too, so the result is next to it under this name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved_as: Option<String>,
}

/// Result of `work/list`: the newest job first.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WorkList {
    pub jobs: Vec<WorkJob>,
}

/// Params of `work/get`, `work/stop` and `work/forget`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WorkRef {
    /// The id of the job, or a unique prefix.
    pub id: String,
}

/// Params of `work/log`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WorkLogParams {
    pub id: String,
    /// The first byte to read. Negative: this many bytes from the end.
    #[serde(default)]
    pub offset: i64,
    /// Wait up to this time for new text or for the end of the job (at most 60 s).
    #[serde(default)]
    pub wait_ms: u64,
}

/// Result of `work/log`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WorkLog {
    /// The first byte of `text` in the log.
    pub offset: u64,
    /// The offset for the next call.
    pub next: u64,
    pub text: String,
    pub job: WorkJob,
}
