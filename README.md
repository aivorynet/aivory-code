# AIVory Code

<p align="center">
  <b>One screen for all your coding agents.</b><br>
  Claude Code, Codex CLI and Gemini CLI side by side: who works, who waits for you, who is stuck.
</p>

<p align="center">
  <img src="docs/images/looks.jpg" alt="AIVory Code in its eight looks: Minimal, Bridge, Operator, Holo, Neon, Navigator, Tactical and Command" width="100%">
</p>

<p align="center">
  <a href="#install"><b>Install</b></a> ·
  <a href="#write-your-own-look">Write your own look</a> ·
  <a href="docs/roadmap.md">Roadmap</a> ·
  <a href="https://github.com/aivorynet/aivory-code/issues">Issues</a> ·
  <a href="#buy-me-a-coffee">Buy Paul a coffee</a>
</p>

<p align="center">
  <a href="https://aivory.net/coffee/"><img src="docs/images/coffee-mug.svg" width="64" height="64" alt="Buy Paul a coffee"></a>
</p>

AIVory Code is a local-first control room for coding agents. It shows the sessions of Claude Code,
Codex CLI, and Gemini CLI on one screen. You see which agent works, which agent waits for an
answer, and which agent has an error. You answer from the desktop app. A phone app is coming soon.
The app can start with the system and stay in the tray. It tells you when an agent needs you.

A Rust daemon (`aivoryd`) reads the native session stores and runs the agent CLIs that you
already have. The desktop app is a client of this daemon.

Status: first public version. See [docs/roadmap.md](docs/roadmap.md).
Windows 11 is the supported platform. The macOS and Linux builds are a preview: they build in CI,
but nobody has tested them yet.

## Install

**Windows** (Microsoft Store, recommended): [AIVory Code in the Microsoft Store](https://apps.microsoft.com/detail/9NG19Z8T9XR6).
Microsoft signs the Store build, and the Store installs the updates. From a terminal:

```powershell
winget install 9NG19Z8T9XR6 --source msstore
```

**macOS and Linux** (Homebrew):

```sh
brew install aivorynet/tap/aivory-code
```

**macOS and Linux** (script, no package manager):

```sh
curl -fsSL https://github.com/aivorynet/aivory-code/releases/latest/download/install.sh | sh
```

**Linux packages:** the `.deb` and the `.AppImage` on the
[releases page](https://github.com/aivorynet/aivory-code/releases).

All of them install `aivory` (the desktop app) and `aivoryd` (the daemon). Start the app with `aivory`.

The builds outside the Microsoft Store have no code signature yet. Homebrew formulas do not get the macOS quarantine flag.
If you download the installer or the archive from the
[releases page](https://github.com/aivorynet/aivory-code/releases) yourself, Windows SmartScreen
shows a warning at the first start ("More info" > "Run anyway"). On macOS, right-click the app
and select "Open".

## Buy me a coffee

AIVory Code is free and open source (MIT). If it saves you time, you can buy me a coffee:

<p>
  <a href="https://aivory.net/coffee/"><img src="docs/images/coffee-mug.svg" width="96" height="96" alt="Buy Paul a coffee"></a><br>
  <a href="https://aivory.net/coffee/"><b>Buy Paul a coffee</b></a>
</p>

The link opens the coffee page, and its button opens a Stripe payment page. The coffee is a
thank-you: it buys no license, no support contract, and no extra features. A
<a href="https://github.com/aivorynet/aivory-code">star</a> on GitHub helps too.

<p align="center">
  Everybody is welcome: <a href="https://github.com/aivorynet/aivory-code/issues/new?labels=bug">report a bug</a>, <a href="https://github.com/aivorynet/aivory-code/issues/new?labels=feature">ask for a feature</a>, <a href="https://github.com/aivorynet/aivory-code/pulls">open a pull request</a>, or <a href="#write-your-own-look">write your own look</a>.
</p>

## Join in

This project grows with the people who use it. You don't need permission to help:

- **Found a bug?** [Open an issue](https://github.com/aivorynet/aivory-code/issues/new?labels=bug). A screenshot and the steps to repeat it are perfect.
- **Missing something?** [Ask for a feature](https://github.com/aivorynet/aivory-code/issues/new?labels=feature). Tell us what you want to do, not only how.
- **Want to code?** Pick an issue, or bring your own idea, and [open a pull request](https://github.com/aivorynet/aivory-code/pulls). Small PRs are welcome. See [CONTRIBUTING.md](CONTRIBUTING.md).
- **Like it?** [Buy me a coffee](#buy-me-a-coffee), give a star, or write a short review. It helps a lot.

### Write your own look

The app has looks (themes) that change the whole screen: Minimal, Bridge, Operator, Neon,
Navigator, Holo, Tactical and Command (a pixel-art building game where your agents construct your
features). Make your own and share it:

- A theme is a GitHub repo with plain data files: colors, fonts, and screen layouts. No code runs.
  Start with `aivoryd theme init my-theme`, and check it with `aivoryd theme check my-theme`.
- Install one in Settings > Display: paste the GitHub link, confirm, select. Or run
  `aivoryd theme add github:<owner>/<repo>`.
- The format is in [ADR 0024](docs/adr/0024-theme-packages.md). Your feedback is welcome.
- Use original art, or art with a free license, and put the license file next to it.
- Show it to others: [open an issue](https://github.com/aivorynet/aivory-code/issues/new) with the link of your repo.

## Several computers

Run agents and commands on another of your computers, without SSH. A new session has the choice
**Run on**; a command takes one line:
`aivoryd run -- cargo test`. See [docs/computers.md](docs/computers.md).

## Parts

| Folder | What | Language |
|---|---|---|
| `crates/aivory-protocol` | The contract between daemon and clients: data types, JSON-RPC methods, layout helpers, demo data | Rust |
| `crates/aivory-sessions` | Read-only index of the native session stores; transcripts, session state, spans | Rust |
| `crates/aivory-agents` | Detects the agent CLIs and runs them; maps their output to events | Rust |
| `crates/aivory-map` | Reads and writes the part map of a codebase (the file `.aivory/map.toml` in that codebase) | Rust |
| `crates/aivory-engine` | SQLite store, activity sampler, usage estimate, autopilot planner | Rust |
| `crates/aivory-syntax` | Syntax layer: tree-sitter parse, highlight, stubs, outline, syntax errors (19 languages) | Rust |
| `crates/aivory-index` | Symbol index per repo: stub store, segments, session deltas, definition and references | Rust |
| `crates/aivory-diag` | Diagnostics: rule packs, linters, LSP pool, SARIF per turn | Rust |
| `crates/aivory-vcs` | `Vcs` trait and Git backend, turn snapshots, turn ledger, blame by prompt | Rust |
| `crates/aivory-coord` | Local coordination: claims, conflict radar, mailbox | Rust |
| `crates/aivory-link` | Remote link to the phone: iroh endpoint, device keys, sealed push payloads | Rust |
| `crates/aivoryd` | The daemon and its command line | Rust |
| `apps/desktop` | The desktop app (GPUI), binary `aivory` | Rust |
| `proto/` | JSON fixtures and the JSON Schema of the protocol | JSON |
| `docs/` | Design, decision records (ADR), roadmap | Markdown |

These folders hold only a README. They are placeholders for later work: `grammars/`,
`packs/`, `templates/`, `plugins/genie/`.

## Build and run

Install Rust 1.88 or newer. The first desktop build takes
several minutes.

Run the desktop app on the demo data. No agent and no daemon are needed:

```
cargo run -p aivory-desktop -- --demo
```

Run the desktop app on the real sessions of this machine. Use two terminals:

```
cargo run -p aivoryd -- serve
cargo run -p aivory-desktop
```

Add `--scope <folder>` to `serve` to show only the sessions below one folder.

Run the stress check (40 live panes, frame rate in the log):

```
cargo run --release -p aivory-desktop -- --demo --stress 40 --fps
```

Use the daemon command line without the apps:

```
cargo run -p aivoryd -- --help
cargo run -p aivoryd -- list
cargo run -p aivoryd -- map init <repo>
```

## Test

```
cargo test
cargo test --workspace
```

- `cargo test` tests the crates. It leaves out the desktop app.
- `cargo test --workspace` adds the desktop app. The build is slow.

Run these checks before you finish a change:

```
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
```

`cargo deny check` checks the dependency licenses. It needs `cargo install cargo-deny`.

## Privacy rules

- The native stores (`~/.claude`, `~/.codex`, `~/.gemini`) are read-only. The code never
  writes to them.
- The daemon runs `claude`, `codex`, and `gemini` with the login of the user.
- No code reads, stores, or proxies a login token.
- The daemon keeps its own data (tasks, settings, devices) in a per-user folder.
  On Windows this is `%LOCALAPPDATA%\aivory\code`.
- Tests use synthetic fixtures. No test reads a real session.
- The phone link works in the local network only. It has no TLS yet
  ([ADR 0021](docs/adr/0021-lan-websocket-link.md)).

## Documents

- [AGENTS.md](AGENTS.md): rules for coding agents and contributors.
- [docs/design/screens/README.md](docs/design/screens/README.md): the accepted design.
- [docs/design/00-vision.md](docs/design/00-vision.md): vision, principles, and glossary.
- [docs/adr/](docs/adr/): decision records.
- [docs/roadmap.md](docs/roadmap.md): steps and status.

## License

MIT. Everyone can use, change, and share AIVory Code for free, also at work. See [LICENSE](LICENSE).
The phone and watch apps have their own license and are not part of this repository.
There is no paid tier ([ADR 0025](docs/adr/0025-free-for-everyone.md)).
The bundled fonts use the SIL Open Font License. The license files are in
`apps/desktop/assets/fonts`.
