//! AIVory Code desktop app (GPUI). It talks to `aivoryd` over the daemon endpoint.
//! `aivory --demo` serves the demo data of the design in this process.

// No console window, also in debug builds; aivoryd keeps the logs.
#![windows_subsystem = "windows"]
// GPUI views hold entity and task handles without a Debug impl.
#![allow(missing_debug_implementations)]

mod actions;
mod assets;
mod away;
mod block;
mod bridge_focus;
mod bridge_kit;
mod bridge_lens;
mod bridge_screens;
mod coffee;
mod command_inbox;
mod command_kit;
mod command_screens;
mod commits;
mod complete;
mod compose;
mod compose_controls;
mod computers;
mod console;
mod daemon;
mod fleet;
mod focus;
mod forms;
mod holo_focus;
mod holo_kit;
mod holo_lens;
mod holo_screens;
mod inbox;
mod lens;
mod life;
mod look;
mod media;
mod model;
mod new_session;
mod notice;
mod notify;
mod overlay_style;
mod radar;
mod repos;
mod review;
mod roster;
mod rts;
mod session_console;
mod settings;
mod shell;
mod speech;
mod tactical_focus;
mod tactical_kit;
mod tactical_lens;
mod tactical_screens;
mod tasks;
mod terminal;
mod theme;
mod themed;
mod tray;
mod ui;
mod vtext;
mod warroom;
mod whole;

use std::process::ExitCode;

use aivoryd::Endpoint;
use clap::Parser;
use gpui::{App, AppContext};

#[derive(Parser, Debug)]
#[command(name = "aivory", version, about = "AIVory Code desktop app")]
struct Cli {
    /// The daemon endpoint name
    #[arg(long, default_value = Endpoint::DEFAULT_NAME)]
    endpoint: String,
    /// Serve the demo data of the design in this process (no daemon needed)
    #[arg(long)]
    demo: bool,
    /// Copy live sessions until this many are live (performance checks)
    #[arg(long, default_value_t = 0)]
    stress: usize,
    /// Redraw every frame and log the frame rate to stderr
    #[arg(long)]
    fps: bool,
    /// Start in the tray, with no window (the entry at sign-in uses it)
    #[arg(long)]
    background: bool,
    /// Open the window without focus, outside all monitors (screenshot runs that must not
    /// disturb the user). Use it with `--demo`.
    #[arg(long)]
    offscreen: bool,
    /// With `--demo`: show sample transcripts with markdown, diffs, colors and todos
    #[arg(long)]
    demo_rich: bool,
    /// Scroll the war room to this row at start (1 is the first group of panes; screenshot runs)
    #[arg(long)]
    scroll_row: Option<usize>,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    // A demo and a screenshot run must not touch the app that the user works with: they have
    // no tray, no notifications and no single instance.
    let real = !cli.demo && !cli.offscreen;
    let guard = match real.then(|| life::single(&cli.endpoint, cli.background)) {
        Some(life::Single::Second) => return ExitCode::SUCCESS,
        Some(life::Single::First(listener)) => Some(listener),
        Some(life::Single::Unknown) | None => None,
    };
    let endpoint = match if cli.demo {
        daemon::start_demo()
    } else {
        Endpoint::new(&cli.endpoint).map_err(anyhow::Error::from)
    } {
        Ok(endpoint) => {
            if !cli.demo {
                daemon::ensure_daemon(cli.endpoint.clone(), endpoint.clone());
            }
            endpoint
        }
        Err(e) => {
            eprintln!("aivory: {e:#}");
            return ExitCode::FAILURE;
        }
    };
    let app = gpui_platform::application()
        .with_assets(assets::Assets)
        // The window can close while the app stays in the tray.
        .with_quit_mode(gpui::QuitMode::Explicit);
    // A click on the Dock icon of a Mac.
    app.on_reopen(life::show);
    app.run(move |cx: &mut App| {
        if let Err(e) = assets::load_fonts(cx) {
            eprintln!("aivory: cannot load the bundled fonts: {e:#}");
        }
        // The text fields of the composers.
        gpui_base::init(cx);
        complete::init(cx);
        let model = cx.new(|cx| {
            model::Model::new(
                endpoint,
                cli.stress,
                cli.fps,
                cli.demo_rich,
                cli.scroll_row,
                cx,
            )
        });
        life::start(
            model,
            life::Options {
                real,
                offscreen: cli.offscreen,
                fps: cli.fps,
            },
            guard,
            cx,
        );
        if !(real && cli.background) {
            life::show(cx);
        }
    });
    ExitCode::SUCCESS
}
