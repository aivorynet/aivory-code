//! What this machine is and has, for the choice of a machine ([`NodeFacts`]).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use aivory_protocol::work::NodeFacts;
use sysinfo::{Disks, System};

const EVERY: Duration = Duration::from_secs(3);
const MB: u64 = 1024 * 1024;

/// The programs that a job can need.
pub const TOOLS: &[&str] = &[
    "bash",
    "bun",
    "cargo",
    "clang",
    "claude",
    "cmake",
    "codex",
    "deno",
    "docker",
    "dotnet",
    "flutter",
    "gcc",
    "gemini",
    "git",
    "go",
    "gradle",
    "java",
    "make",
    "mix",
    "mvn",
    "node",
    "npm",
    "php",
    "pnpm",
    "podman",
    "powershell",
    "pwsh",
    "python",
    "python3",
    "ruby",
    "swift",
    "uv",
    "wsl",
    "yarn",
    "zig",
];

/// The facts, new at most each 3 s.
#[derive(Debug)]
pub struct Facts {
    /// The folder of the job files: its disk counts.
    dir: PathBuf,
    fixed: OnceLock<(Vec<String>, String)>,
    now: Mutex<Option<(Instant, System, NodeFacts)>>,
}

impl Facts {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            fixed: OnceLock::new(),
            now: Mutex::new(None),
        }
    }

    pub fn get(&self) -> NodeFacts {
        let (tools, gpu) = self.fixed.get_or_init(|| (tools(), gpu()));
        let mut now = self.now.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((at, _, facts)) = &*now
            && at.elapsed() < EVERY
        {
            return facts.clone();
        }
        let mut sys = now.take().map_or_else(
            || {
                // The load is the difference between two readings.
                let mut sys = System::new();
                sys.refresh_cpu_usage();
                std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
                sys
            },
            |(_, sys, _)| sys,
        );
        sys.refresh_memory();
        sys.refresh_cpu_usage();
        let facts = NodeFacts {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            cores: std::thread::available_parallelism()
                .map_or(1, |n| u32::try_from(n.get()).unwrap_or(1)),
            mem_total_mb: sys.total_memory() / MB,
            mem_free_mb: sys.available_memory() / MB,
            load_pct: sys.global_cpu_usage().clamp(0.0, 100.0) as u8,
            disk_free_mb: disk_free(&self.dir) / MB,
            gpu: gpu.clone(),
            tools: tools.clone(),
        };
        *now = Some((Instant::now(), sys, facts.clone()));
        facts
    }
}

fn tools() -> Vec<String> {
    TOOLS
        .iter()
        .filter(|t| {
            super::run::find_program(t, Path::new(".")).is_some_and(|p| {
                // Windows has a `python` that only opens the Store.
                !p.components().any(|c| c.as_os_str() == "WindowsApps")
            })
        })
        .map(ToString::to_string)
        .collect()
}

fn gpu() -> String {
    Command::new("nvidia-smi")
        .args(["--query-gpu=name", "--format=csv,noheader"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .next()
                .map(|l| l.trim().to_string())
        })
        .unwrap_or_default()
}

/// The free bytes on the disk of `dir`. 0: unknown.
pub fn disk_free(dir: &Path) -> u64 {
    let disks = Disks::new_with_refreshed_list();
    disks
        .iter()
        .filter(|d| dir.starts_with(d.mount_point()))
        .max_by_key(|d| d.mount_point().components().count())
        .map_or(0, |d| d.available_space())
}

/// The system and the program that a machine needs for a command in `within`. A project of
/// Windows does not build on Linux by itself, so the plain command needs the same system.
pub fn needs(within: Option<&str>, tool: Option<String>) -> (Option<&'static str>, Vec<String>) {
    match within {
        None => (Some(std::env::consts::OS), tool.into_iter().collect()),
        Some(w) if w.starts_with("image:") => (None, vec!["docker".into(), "podman".into()]),
        Some(_) => (Some("windows"), vec!["wsl".into()]),
    }
}

/// The program that a command needs from the list of [`TOOLS`]. `None`: a file of the project,
/// or a program that the list does not know.
pub fn needed_tool(command: &[String], shell: Option<&str>) -> Option<String> {
    let first = match shell {
        Some(line) => line.split_whitespace().next()?.to_string(),
        None => command.first()?.clone(),
    };
    let name = first.to_ascii_lowercase();
    let name = [".exe", ".cmd", ".bat"]
        .iter()
        .find_map(|e| name.strip_suffix(e))
        .unwrap_or(&name)
        .to_string();
    TOOLS.contains(&name.as_str()).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_machine_has_facts() {
        let f = Facts::new(std::env::temp_dir()).get();
        assert!(f.cores > 0 && f.mem_total_mb > 0 && f.mem_free_mb > 0);
        assert!(f.tools.iter().any(|t| t == "cargo"), "{:?}", f.tools);
    }

    #[test]
    fn the_needed_tool_comes_from_the_first_word() {
        let c = |s: &str| vec![s.to_string()];
        assert_eq!(needed_tool(&c("cargo"), None).as_deref(), Some("cargo"));
        assert_eq!(needed_tool(&c("npm.cmd"), None).as_deref(), Some("npm"));
        assert_eq!(needed_tool(&c("./build.sh"), None), None);
        assert_eq!(
            needed_tool(&[], Some("go test ./...")).as_deref(),
            Some("go")
        );
    }
}
