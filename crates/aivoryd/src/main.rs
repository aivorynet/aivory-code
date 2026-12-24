use std::io::{self, BufWriter, Write};
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use aivory_sessions::{Provider, SessionSummary, timeutil};
use aivoryd::rpc::ListFilter;
use aivoryd::{Config, Daemon, Endpoint, ResumeParams, Server, client};
use clap::{Parser, Subcommand};
use serde_json::{Value, json};

#[derive(Parser, Debug)]
#[command(
    name = "aivoryd",
    version,
    about = "AIVory Code daemon: list and resume native Claude, Codex, and Gemini sessions"
)]
struct Cli {
    /// Claude home directory (default: ~/.claude)
    #[arg(long, global = true, env = "AIVORY_CLAUDE_HOME", value_name = "DIR")]
    claude_home: Option<PathBuf>,
    /// Codex home directory (default: ~/.codex)
    #[arg(long, global = true, env = "AIVORY_CODEX_HOME", value_name = "DIR")]
    codex_home: Option<PathBuf>,
    /// Gemini home directory (default: ~/.gemini)
    #[arg(long, global = true, env = "AIVORY_GEMINI_HOME", value_name = "DIR")]
    gemini_home: Option<PathBuf>,
    /// Scan cache file (default: per-user cache directory)
    #[arg(long, global = true, value_name = "FILE", conflicts_with = "no_cache")]
    cache_file: Option<PathBuf>,
    /// Do not read or write the scan cache
    #[arg(long, global = true)]
    no_cache: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// List the native sessions on this machine, newest first
    List {
        #[arg(long)]
        provider: Option<Provider>,
        /// Only sessions in this directory or below it
        #[arg(long)]
        cwd: Option<String>,
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        json: bool,
    },
    /// Print one session as JSON
    Show {
        /// Session id or a unique id prefix
        id: String,
        #[arg(long)]
        provider: Option<Provider>,
    },
    /// Resume a session with the native CLI and print the normalised events as JSON lines
    Resume {
        /// Session id or a unique id prefix
        id: String,
        #[arg(long)]
        prompt: String,
        #[arg(long)]
        provider: Option<Provider>,
        #[arg(long)]
        model: Option<String>,
        /// Print events that the parser does not map
        #[arg(long)]
        raw: bool,
        /// Extra argument for the CLI (repeatable), for example --extra-arg=--permission-mode=acceptEdits
        #[arg(long = "extra-arg", value_name = "ARG", allow_hyphen_values = true)]
        extra_args: Vec<String>,
    },
    /// Serve JSON-RPC 2.0 (newline-delimited JSON) on a named pipe or Unix socket
    Serve {
        #[arg(long, default_value = Endpoint::DEFAULT_NAME)]
        endpoint: String,
        /// Serve the war room on the demo data of the design (no real sessions)
        #[arg(long)]
        demo: bool,
        /// Show only sessions whose cwd lies below this folder
        #[arg(long)]
        scope: Option<String>,
        /// Serve the phone app over WebSocket on this address, for example 0.0.0.0:7420
        #[arg(long)]
        remote: Option<std::net::SocketAddr>,
        /// Serve the phone app over iroh (QUIC with hole punching and a relay), also outside
        /// the LAN. Can run next to --remote and --demo
        #[arg(long)]
        iroh: bool,
        /// Listen for --iroh on this IPv4 address only, for example the address of a cable
        /// between two computers: 169.254.10.1:47420
        #[arg(long, requires = "iroh", value_name = "ADDRESS:PORT")]
        bind: Option<std::net::SocketAddr>,
        /// Relay for --iroh: a URL (setting remote.relay), `default` for the iroh relays, or
        /// `none` for direct paths only
        #[arg(long, env = "AIVORY_RELAY", value_name = "URL")]
        relay: Option<String>,
        /// URL of the push gateway for the sealed phone push, for example
        /// https://push.example.com/v1/push (setting remote.pushUrl). No URL: no push
        #[arg(long, env = "AIVORY_PUSH_URL", value_name = "URL")]
        push_url: Option<String>,
    },
    /// The sealed phone push
    Push {
        #[command(subcommand)]
        action: PushCommand,
    },
    /// Fire a scheduled task (the entry in the scheduler of the operating system runs this).
    /// Starts the daemon when it does not run.
    Fire {
        /// The schedule id
        id: String,
        /// The fire time of the entry (Unix ms): a time that fired already does nothing
        #[arg(long)]
        due: Option<i64>,
        #[arg(long, default_value = Endpoint::DEFAULT_NAME)]
        endpoint: String,
    },
    /// Call one JSON-RPC method of a running daemon and print the messages
    Call {
        method: String,
        /// JSON parameters, for example '{"provider":"codex"}'
        #[arg(long)]
        params: Option<String>,
        #[arg(long, default_value = Endpoint::DEFAULT_NAME)]
        endpoint: String,
    },
    /// Theme packages: init, add, list, diff, update, remove, check, pack, dev
    Theme {
        #[command(subcommand)]
        action: aivoryd::theme::cli::ThemeCommand,
        #[arg(long, default_value = Endpoint::DEFAULT_NAME)]
        endpoint: String,
    },
    /// Theme registries: build, add, list, remove
    Registry {
        #[command(subcommand)]
        action: aivoryd::theme::cli::RegistryCommand,
        #[arg(long, default_value = Endpoint::DEFAULT_NAME)]
        endpoint: String,
    },
    /// The machine mesh: pair this daemon with the daemons of your other machines (ADR 0026)
    Peers {
        #[command(subcommand)]
        action: PeersCommand,
        #[arg(long, default_value = Endpoint::DEFAULT_NAME)]
        endpoint: String,
    },
    /// Run a command of this project on another paired computer, or here when none is free.
    /// The project folder goes along as it is now. Example: aivoryd run -- cargo test
    Run {
        /// The computer: `auto`, `local`, its name, or its node id
        #[arg(long, default_value = "auto", value_name = "COMPUTER")]
        on: String,
        /// A result file to bring back (repeatable): a path or glob in the project
        #[arg(long, value_name = "PATH")]
        out: Vec<String>,
        /// The project folder (default: this folder)
        #[arg(long = "in", value_name = "DIR")]
        folder: Option<PathBuf>,
        /// One line for the shell of the other computer, in place of a program with arguments
        #[arg(long, value_name = "LINE", conflicts_with = "command")]
        shell: Option<String>,
        /// Run it in a container with this image (Docker or Podman there)
        #[arg(long, value_name = "IMAGE", conflicts_with = "wsl")]
        image: Option<String>,
        /// Run it in the Linux (WSL) of a Windows computer; name a distribution, or none
        #[arg(long, value_name = "DISTRO", num_args = 0..=1, require_equals = true, default_missing_value = "")]
        wsl: Option<String>,
        /// An environment variable for the command (repeatable)
        #[arg(long, value_name = "NAME=VALUE")]
        env: Vec<String>,
        /// Stop the command after this number of seconds
        #[arg(long, default_value_t = 0, value_name = "SECONDS")]
        timeout: u64,
        /// Send this file too, although it can hold a secret (repeatable)
        #[arg(long, value_name = "PATH")]
        with: Vec<String>,
        /// Send a large project over the relay too
        #[arg(long)]
        relay: bool,
        /// Do not wait for the end
        #[arg(long)]
        detach: bool,
        #[arg(long, default_value = Endpoint::DEFAULT_NAME)]
        endpoint: String,
        /// The program and its arguments, after `--`
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// The jobs of `aivoryd run`: list, log, stop, forget
    Jobs {
        #[command(subcommand)]
        action: Option<JobsCommand>,
        #[arg(long, default_value = Endpoint::DEFAULT_NAME)]
        endpoint: String,
    },
    /// Write or print the part map of a repository (.aivory/map.toml)
    Map {
        #[command(subcommand)]
        action: MapCommand,
    },
    /// Show the disk space of the turn snapshots (refs/aivory/turns) per repository. The daemon
    /// removes old ones itself
    Snapshots {
        /// Checkouts, or folders that contain checkouts
        #[arg(required = true, value_name = "DIR")]
        folders: Vec<PathBuf>,
        /// Remove the old snapshots now. This has no undo
        #[arg(long)]
        prune: bool,
        /// Snapshots of sessions without a turn for this many days are old
        #[arg(long, default_value_t = 7, value_name = "DAYS")]
        keep_days: u32,
    },
}

#[derive(Subcommand, Debug)]
enum PushCommand {
    /// Print the SHA-256 of the daemon key for the allow list of the push gateway. Creates the
    /// key file (push.key, next to iroh.key) when it is missing
    Key,
}

#[derive(Subcommand, Debug)]
enum PeersCommand {
    /// Print a one-time link (10 minutes) for `aivoryd peers join` on the other machine
    Invite,
    /// Join the mesh of another machine with its invite link
    Join {
        /// The aivory://peer link of `aivoryd peers invite`
        link: String,
    },
    /// List the paired machines with their path (direct or relay) and round-trip time
    List,
    /// Ping a paired machine now (node id or a unique prefix)
    Check { id: String },
    /// Forget a paired machine on this side
    Remove { id: String },
    /// Set what a paired machine may do on this one
    Right {
        id: String,
        /// `nothing`, `sessions` (agent sessions) or `commands` (sessions and commands)
        right: String,
    },
}

#[derive(Subcommand, Debug)]
enum JobsCommand {
    /// List the jobs, newest first
    List,
    /// Print the log of a job, and follow it to the end
    Log { id: String },
    /// Stop a job
    Stop { id: String },
    /// Remove a job that is over from the list
    Forget { id: String },
}

#[derive(Subcommand, Debug)]
enum MapCommand {
    /// Guess a first .aivory/map.toml from the top folders of a repository
    Init {
        /// Repository root
        repo: PathBuf,
        /// Replace an existing map.toml
        #[arg(long)]
        force: bool,
    },
    /// Print the parts of a repository map as JSON
    Show {
        /// Repository root
        repo: PathBuf,
    },
}

/// The probe of the real Claude limits, when the `claude` CLI is installed.
/// `AIVORY_USAGE_PROBE=0` turns it off.
fn usage_probe() -> Option<aivoryd::claude_usage::Shared> {
    if std::env::var("AIVORY_USAGE_PROBE").is_ok_and(|v| v == "0") {
        return None;
    }
    let program = aivory_agents::resolve_program(std::path::Path::new("claude")).ok()?;
    let cwd = std::env::temp_dir().join("aivory-usage-probe");
    Some(aivoryd::claude_usage::spawn(program, cwd))
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("aivoryd: {message}");
            ExitCode::from(2)
        }
    }
}

fn build_config(cli: &Cli) -> Result<Config, String> {
    let mut config = Config::from_environment()?;
    if let Some(p) = &cli.claude_home {
        config.roots.claude.clone_from(p);
    }
    if let Some(p) = &cli.codex_home {
        config.roots.codex.clone_from(p);
    }
    if let Some(p) = &cli.gemini_home {
        config.roots.gemini.clone_from(p);
    }
    if cli.no_cache {
        config.cache_file = None;
    } else if let Some(p) = &cli.cache_file {
        config.cache_file = Some(p.clone());
    }
    Ok(config)
}

fn run(cli: Cli) -> Result<ExitCode, String> {
    // `call` needs no configuration; everything else does.
    if let Command::Call {
        method,
        params,
        endpoint,
    } = &cli.command
    {
        return call(method, params.as_deref(), endpoint);
    }
    if let Command::Peers { action, endpoint } = &cli.command {
        let (method, params) = match action {
            PeersCommand::Invite => ("peers/invite", json!({})),
            PeersCommand::Join { link } => ("peers/join", json!({ "link": link })),
            PeersCommand::List => ("peers/list", json!({})),
            PeersCommand::Check { id } => ("peers/check", json!({ "id": id })),
            PeersCommand::Remove { id } => ("peers/remove", json!({ "id": id })),
            PeersCommand::Right { id, right } => {
                ("peers/right", json!({ "id": id, "right": right }))
            }
        };
        return call(method, Some(&params.to_string()), endpoint);
    }
    if let Command::Run {
        on,
        out,
        folder,
        shell,
        image,
        wsl,
        env,
        timeout,
        with,
        relay,
        detach,
        endpoint,
        command,
    } = &cli.command
    {
        let here = std::env::current_dir().map_err(|e| e.to_string())?;
        let folder = folder
            .as_ref()
            .map_or_else(|| here.clone(), |f| here.join(f));
        let params = aivory_protocol::work::WorkStartParams {
            folder: folder.to_string_lossy().into_owned(),
            command: command.clone(),
            shell: shell.clone(),
            node: Some(on.clone()),
            within: match (image, wsl.as_deref()) {
                (Some(image), _) => Some(format!("image:{image}")),
                (None, Some("")) => Some("wsl".into()),
                (None, Some(distro)) => Some(format!("wsl:{distro}")),
                (None, None) => None,
            },
            out: out.clone(),
            env: env.clone(),
            timeout_secs: *timeout,
            allow: with.clone(),
            relay_ok: *relay,
            session: None,
        };
        let endpoint = Endpoint::new(endpoint).map_err(|e| e.to_string())?;
        return aivoryd::work::cli::run(&endpoint, &params, *detach);
    }
    if let Command::Jobs { action, endpoint } = &cli.command {
        use aivoryd::work::cli;
        let endpoint = Endpoint::new(endpoint).map_err(|e| e.to_string())?;
        return match action {
            None | Some(JobsCommand::List) => cli::list(&endpoint),
            Some(JobsCommand::Log { id }) => cli::follow(&endpoint, id, 0),
            Some(JobsCommand::Stop { id }) => cli::tell(&endpoint, "work/stop", id),
            Some(JobsCommand::Forget { id }) => cli::tell(&endpoint, "work/forget", id),
        };
    }
    if let Command::Map { action } = &cli.command {
        return map(action);
    }
    if let Command::Fire { id, due, endpoint } = &cli.command {
        return fire(id, *due, endpoint);
    }
    let config = build_config(&cli)?;
    match &cli.command {
        Command::Theme { action, endpoint } => {
            return aivoryd::theme::cli::run_theme(action, endpoint, config.cache_file.as_deref());
        }
        Command::Registry { action, endpoint } => {
            return aivoryd::theme::cli::run_registry(
                action,
                endpoint,
                config.cache_file.as_deref(),
            );
        }
        _ => {}
    }
    let data_dir = config
        .cache_file
        .as_ref()
        .and_then(|f| f.parent())
        .map(std::path::Path::to_path_buf);
    let store = data_dir.as_ref().map(|dir| dir.join("aivory.db"));
    if let Command::Snapshots {
        folders,
        prune,
        keep_days,
    } = &cli.command
    {
        let policy = aivory_vcs::RetentionPolicy {
            keep_secs: i64::from(*keep_days) * 24 * 60 * 60,
            ..aivory_vcs::RetentionPolicy::default()
        };
        aivoryd::snapshots::run_cli(store.as_deref(), folders, *prune, &policy)?;
        return Ok(ExitCode::SUCCESS);
    }
    if let Command::Push {
        action: PushCommand::Key,
    } = &cli.command
    {
        let dir = data_dir.as_ref().ok_or("no data folder for the key file")?;
        let file = aivoryd::push::key_file(dir);
        let key = aivoryd::push::load_or_create_key(&file)
            .map_err(|e| format!("cannot use {}: {e}", file.display()))?;
        println!("{}", aivoryd::push::key_hash(&key));
        return Ok(ExitCode::SUCCESS);
    }
    let pairings = match &cli.command {
        Command::Serve { remote, iroh, .. } if remote.is_some() || *iroh => {
            Some(Arc::new(aivoryd::remote::Pairings::load_with(
                data_dir.as_ref().map(|dir| dir.join("devices.json")),
                remote.map(aivoryd::remote::public_addr),
            )))
        }
        _ => None,
    };
    let mesh = match &cli.command {
        Command::Serve { iroh: true, .. } => Some(aivoryd::mesh::Mesh::load(
            data_dir.as_ref().map(|dir| dir.join("peers.json")),
        )),
        _ => None,
    };
    let codex_home = config.roots.codex.clone();
    let daemon = match &cli.command {
        Command::Serve { demo: true, .. } => match &pairings {
            Some(p) => Daemon::with_demo(config).with_pairings(Arc::clone(p)),
            None => Daemon::with_demo(config),
        },
        Command::Serve { scope, .. } => Daemon::with_live(
            config,
            aivoryd::live::LiveOptions {
                scope: scope.clone(),
                store: store.clone(),
                pairings: pairings.clone(),
                usage_probe: usage_probe(),
                codex_home: Some(codex_home.clone()),
            },
        ),
        _ => Daemon::new(config),
    };
    let files = mesh.as_ref().map(|mesh| {
        let root = data_dir.as_ref().map_or_else(
            || std::env::temp_dir().join("aivory-mirrors"),
            |d| d.join("mirrors"),
        );
        aivoryd::mesh_sync::FileSync::new(Arc::clone(mesh), root)
    });
    let daemon = match (&mesh, &files) {
        (Some(mesh), Some(files)) => daemon
            .with_mesh(Arc::clone(mesh))
            .with_files(Arc::clone(files)),
        _ => daemon,
    };
    let work = mesh.as_ref().map(|mesh| {
        let root = data_dir
            .clone()
            .unwrap_or_else(|| std::env::temp_dir().join("aivory-work"));
        aivoryd::work::Work::new(root, Arc::clone(mesh))
    });
    let daemon = match &work {
        Some(work) => daemon.with_work(Arc::clone(work)),
        None => daemon,
    };
    match cli.command {
        Command::List {
            provider,
            cwd,
            limit,
            json,
        } => {
            let (sessions, _) = daemon.list(&ListFilter {
                provider,
                cwd,
                limit,
            });
            let mut out = BufWriter::new(io::stdout().lock());
            if json {
                serde_json::to_writer(&mut out, &sessions).map_err(|e| e.to_string())?;
                writeln!(out).map_err(|e| e.to_string())?;
            } else {
                print_table(&mut out, &sessions).map_err(|e| e.to_string())?;
            }
            out.flush().map_err(|e| e.to_string())?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Show { id, provider } => {
            let session = daemon.get(&id, provider).map_err(|e| e.message)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&session).map_err(|e| e.to_string())?
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::Resume {
            id,
            prompt,
            provider,
            model,
            raw,
            extra_args,
        } => {
            let params = ResumeParams {
                id,
                prompt,
                provider,
                model,
                extra_args,
                include_raw: raw,
            };
            let mut out = io::stdout().lock();
            let (_, outcome) = daemon
                .resume(&params, &mut |_, _, event| match writeln!(
                    out,
                    "{}",
                    serde_json::to_string(&event).unwrap_or_default()
                )
                .and_then(|()| out.flush())
                {
                    Ok(()) => ControlFlow::Continue(()),
                    Err(_) => ControlFlow::Break(()),
                })
                .map_err(|e| e.message)?;
            Ok(if outcome.completed {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            })
        }
        Command::Serve {
            endpoint,
            demo,
            remote,
            iroh,
            bind,
            relay,
            push_url,
            ..
        } => {
            if !demo {
                aivoryd::autostart::set_endpoint(&endpoint);
                // Write the sign-in entry again: an updated or moved install keeps a valid path.
                if aivoryd::live::saved_start_with_system(store.as_deref()) {
                    std::thread::spawn(|| {
                        if let Err(e) = aivoryd::autostart::apply(true) {
                            eprintln!("aivoryd: cannot renew the start with the system: {e}");
                        }
                    });
                }
            }
            let endpoint = Endpoint::new(&endpoint).map_err(|e| e.to_string())?;
            let daemon = Arc::new(daemon);
            let host = mesh.as_ref().map(|mesh| {
                let host = aivoryd::mesh_host::DaemonHost::new(&daemon);
                mesh.set_host(Arc::clone(&host) as Arc<dyn aivoryd::mesh::MeshHost>);
                if let Some(live) = daemon.live_backend() {
                    live.set_elsewhere(Arc::new(aivoryd::mesh_host::Away(Arc::clone(mesh))));
                }
                host
            });
            // A process that `daemon/restart` started waits for the old one to let go.
            if let (Some(addr), Some(pairings)) = (remote, pairings.clone()) {
                aivoryd::actions::retry_bind(|| {
                    aivoryd::remote::serve(Arc::clone(&daemon), Arc::clone(&pairings), addr)
                })
                .map_err(|e| format!("cannot listen on {addr}: {e}"))?;
            }
            // Keep the link alive until the server ends.
            let _iroh = match (iroh, pairings.clone()) {
                (true, Some(pairings)) => {
                    let options = aivoryd::iroh_link::IrohOptions {
                        secret_file: data_dir.as_ref().map(|dir| dir.join("iroh.key")),
                        relay: aivory_link::endpoint::RelayChoice::from_setting(
                            relay
                                .clone()
                                .or_else(|| aivoryd::live::saved_relay(store.as_deref()))
                                .as_deref(),
                        ),
                        bind,
                        mesh: mesh.clone(),
                    };
                    let link =
                        aivoryd::iroh_link::IrohLink::start(Arc::clone(&daemon), pairings, options)
                            .map_err(|e| format!("cannot start the iroh link: {e}"))?;
                    eprintln!("aivoryd iroh link on node {}", link.node_id());
                    if let Some(files) = &files {
                        files.start();
                    }
                    if let Some(work) = &work {
                        work.start();
                    }
                    if let (Some(host), Some(handle)) =
                        (&host, mesh.as_ref().and_then(|m| m.runtime()))
                    {
                        host.start_autosync(&handle);
                        if let Some(mesh) = &mesh {
                            host.start_room_mirror(mesh, &handle);
                        }
                    }
                    Some(link)
                }
                _ => None,
            };
            // Keep the push worker alive until the server ends.
            let _push = match pairings.clone() {
                Some(pairings) => Some(start_push(
                    Arc::clone(&daemon),
                    pairings,
                    data_dir.as_deref(),
                    push_url,
                )?),
                None => None,
            };
            let restart = Arc::clone(&daemon);
            let server = aivoryd::actions::retry_bind(|| {
                Server::bind(Arc::clone(&daemon), endpoint.clone())
            })
            .map_err(|e| format!("cannot listen on {}: {e}", endpoint.address()))?;
            if let Some(live) = daemon.live_backend() {
                live.take_over();
            }
            eprintln!(
                "aivoryd {} listening on {}{}",
                env!("CARGO_PKG_VERSION"),
                endpoint.address(),
                if demo { " (demo data)" } else { "" }
            );
            let served = server.run().map_err(|e| e.to_string());
            if let Some(work) = &work {
                work.close();
            }
            served?;
            if restart.is_restart_requested() {
                // Let the response of `daemon/restart` reach the client, then hand over.
                std::thread::sleep(std::time::Duration::from_millis(300));
                aivoryd::actions::spawn_restart()
                    .map_err(|e| format!("cannot start the new daemon: {e}"))?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Call { .. }
        | Command::Peers { .. }
        | Command::Run { .. }
        | Command::Jobs { .. }
        | Command::Fire { .. }
        | Command::Map { .. }
        | Command::Push { .. }
        | Command::Snapshots { .. }
        | Command::Theme { .. }
        | Command::Registry { .. } => {
            unreachable!("handled above")
        }
    }
}

/// Start the push worker for the paired phones. It sends nothing without a gateway URL.
fn start_push(
    daemon: Arc<Daemon>,
    pairings: Arc<aivoryd::remote::Pairings>,
    data_dir: Option<&std::path::Path>,
    url: Option<String>,
) -> Result<aivoryd::push::PushService, String> {
    let key = match data_dir {
        Some(dir) => aivoryd::push::load_or_create_key(&aivoryd::push::key_file(dir))
            .map_err(|e| format!("cannot use the push key file: {e}"))?,
        None => aivoryd::push::random_key(),
    };
    let sender = Arc::new(aivoryd::push::HttpSender::new(&key));
    aivoryd::push::PushService::start(
        daemon,
        pairings,
        sender,
        aivoryd::push::Options {
            url,
            ..Default::default()
        },
    )
    .map_err(|e| format!("cannot start the push worker: {e}"))
}

fn map(action: &MapCommand) -> Result<ExitCode, String> {
    match action {
        MapCommand::Init { repo, force } => {
            let file = aivory_map::init(repo);
            let path = aivory_map::write(repo, &file, *force).map_err(|e| match e {
                aivory_map::MapError::Exists { path } => {
                    format!(
                        "{} already exists; use --force to replace it",
                        path.display()
                    )
                }
                other => other.to_string(),
            })?;
            println!("wrote {} ({} parts)", path.display(), file.parts.len());
        }
        MapCommand::Show { repo } => {
            let file = aivory_map::load(repo).map_err(|e| e.to_string())?;
            println!(
                "{}",
                serde_json::to_string_pretty(&file.parts).map_err(|e| e.to_string())?
            );
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn call(method: &str, params: Option<&str>, endpoint: &str) -> Result<ExitCode, String> {
    let endpoint = Endpoint::new(endpoint).map_err(|e| e.to_string())?;
    let params: Value = match params {
        Some(text) => {
            serde_json::from_str(text).map_err(|e| format!("--params is not valid JSON: {e}"))?
        }
        None => json!({}),
    };
    let response = client::call(&endpoint, method, params, &mut |note| println!("{note}"))
        .map_err(|e| format!("cannot reach the daemon at {}: {e}", endpoint.address()))?;
    println!("{response}");
    Ok(if response.get("error").is_some() {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    })
}

/// `aivoryd fire`: call `schedules/fire`. When no daemon answers, start `aivoryd serve` in
/// the background and wait up to 60 seconds for it.
fn fire(id: &str, due: Option<i64>, endpoint: &str) -> Result<ExitCode, String> {
    let ep = Endpoint::new(endpoint).map_err(|e| e.to_string())?;
    let params = json!({ "id": id, "due": due });
    let up = |ep: &Endpoint| client::call(ep, "daemon/info", json!({}), &mut |_| {}).is_ok();
    if !up(&ep) {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut cmd = std::process::Command::new(exe);
        cmd.args(aivoryd::autostart::serve_args(endpoint))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        aivoryd::autostart::background(&mut cmd);
        cmd.spawn()
            .map_err(|e| format!("cannot start the daemon: {e}"))?;
        let begin = std::time::Instant::now();
        while !up(&ep) {
            if begin.elapsed() > std::time::Duration::from_secs(60) {
                return Err("the daemon did not start within 60 seconds".into());
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
    }
    let response = client::call(&ep, "schedules/fire", params, &mut |_| {})
        .map_err(|e| format!("cannot reach the daemon at {}: {e}", ep.address()))?;
    println!("{response}");
    Ok(if response.get("error").is_some() {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    })
}

fn print_table(out: &mut impl Write, sessions: &[SessionSummary]) -> io::Result<()> {
    for s in sessions {
        let id: String = s.id.chars().take(8).collect();
        writeln!(
            out,
            "{:<7} {:<8} {} {} {}",
            s.provider,
            id,
            timeutil::format_utc_minutes(s.updated),
            s.cwd.as_deref().unwrap_or("-"),
            s.title.as_deref().unwrap_or("")
        )?;
    }
    Ok(())
}
