# Work on several computers

Pair your computers, and run a command or an agent on the one that is free. You need no Git remote,
no SSH, no account and no server of ours for this.

| What | How | The repo |
|---|---|---|
| An agent session or a task | New session > **Run on** | must be on the other computer |
| A command (build, tests) | Ctrl K > Commands, or `aivoryd run` | goes along as it is now, also without a commit |

## Pair two computers

1. Install the same version of AIVory Code on both. Start it.
2. On one computer: Settings > Computers > Invite a computer. This copies a link. Send it to the
   other computer.
3. On the other computer: copy the link, then Settings > Computers > Join with the copied link. The
   link works once, for 10 minutes.

## Run an agent on another computer

- **New session** and the task board have the choice **Run on**: this computer, Automatic (the
  computer with the most free places), or one computer by its name.
- The other computer needs the same repo and the agent (`claude`, `codex` or `gemini`), logged in
  there. The app compares the repos, so the folder can have another name.
- The session shows in your war room with the name of its computer. You answer it here.
- A queued task for another computer starts when a place is free there and the autopilot is on.

In the terminal: `aivoryd peers invite` and `aivoryd peers join <link>`.

## Allow commands

A paired computer can start agent sessions, but no commands. You allow commands on the computer that
runs them: the list Computers, or Settings, or `aivoryd peers right <computer> commands`. When the
other computer asks first, the question is in the Inbox of the computer that runs them.

**A command has the rights of your user account there.** It is not in a sandbox. Give the right only
to computers that are yours.

| Right | Agent sessions | Commands |
|---|---|---|
| Nothing | no | no |
| Sessions (default) | yes | no, it asks |
| Commands | yes | yes |

## Run a command

```
aivoryd run -- cargo test                       # the best free computer, or here
aivoryd run --on STUDIO --out target/release/app.exe -- cargo build --release
aivoryd run --shell "npm ci && npm test"        # one line for the shell there
aivoryd run --image rust:1 -- cargo test        # in a container (Docker or Podman there)
aivoryd run --wsl -- cargo test                 # in the Linux of a Windows computer
aivoryd jobs                                    # all jobs; also: log, stop, forget
```

Put the options before `--`: `aivoryd run --out dist -- npm run build`.
The log comes at once, and the exit code is the exit code of the command. Ctrl C stops it there too.
The app shows them in the list Commands (Ctrl K). An agent has the tool `run_on` for this; it asks like
a shell command.

- **Automatic** takes a computer that is online, has the same system, the program and the free
  memory, and has a free place. With `--image` and `--wsl` the system can be another one. When no other computer fits, the command runs here, and the job says why.
- **What goes along:** all files of the folder but the ones that Git ignores, `.git` itself, and
  `.aivoryignore`. The second run sends only what changed.
- **What stays here:** files that can hold a secret by their name (`.env`, keys, credentials). The
  job lists them. `--with <file>` sends one.
- **What comes back:** the files that you name with `--out`. A file that you changed in the meantime
  stays; the result gets a name such as `report.from-STUDIO.xml`.
- **The link breaks?** The command runs on. The app connects again and gets the rest of the log.

## Limits on the computer that runs them

Settings > Computers > Commands of other computers: on or off, how many at the same time
(1), and the free memory that a command needs (4 GB). A command has a low priority. The copies are in
the data folder of AIVory Code and go away 14 days after the last use.

## Good to know

- The command gets no `.git` folder. A build that reads the commit needs it as a variable (`--env`).
- The command finds the programs that are installed there. AIVory Code installs none.
- The computers connect directly in the same network, also over a cable between them. Without a
  direct path a relay passes the encrypted data; a large project needs `--relay` then.
- Windows, macOS and Linux can work together. A program for Windows still builds on Windows only.
  macOS is a preview: we tested it only on build servers.
- To keep the link on one network, start the daemon with its address there, for example
  `aivoryd serve --iroh --relay none --bind 169.254.10.1:47420` for a cable. Without a relay a
  fixed port matters: after a restart the other computer finds this one only at the same port.
- `--wsl` works on the Windows disk, which is slow for many small files. For daily work, install
  AIVory Code inside WSL and pair it as its own computer.
