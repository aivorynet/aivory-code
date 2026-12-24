# Changelog

## 2026.3.1

- Fixed: on a Windows PC without the Visual C++ runtime the app did not start. The programs now
  bring it.
- Fixed: directly after the pairing, work for the other computer could fail with "is offline".
- Hand off works for a session on another computer. A fork or a hand-off there opens at once.
- Automatic does not pick a computer that lets this one start nothing.
- A queued task that another computer refuses does not block the tasks behind it, and a computer
  that does not answer does not stop the session list.
- Fixed: a task could start twice when you and the autopilot started it at the same moment.
- Fixed: a paired computer could start a task of yours that belongs to a third computer.
- A task that does not start leaves no second card on the board.
- A picture for a session on another computer: the app says that it cannot go there yet.
- The guide for work on several computers is part of the public repo.
- Bridge: the planet shows no gold crosshair.

## 2026.3.0

**Several computers**

- Run on: a new session or a task can run on another of your computers. Choose it by its name, or
  Automatic. The session shows in your war room, and the task board follows it.
- Run a command there: `aivoryd run -- cargo test`, or the list Commands in the app (Ctrl K). The repo
  goes along as it is now, without a commit and without SSH. The log, the exit code and the result
  files that you name come back.
- Add a computer in Settings > Computers with a link that works once. You decide what it may start
  here: nothing, agent sessions, or commands too. The first command asks in the Inbox.
- Agents have the tool `run_on` for the same work.
- The Inbox answers questions of sessions on other computers, and a paired phone opens these sessions.
- Computers find each other over a cable between them, also without a router.
- An invite link and a phone code stop after 5 wrong tries.
- Guide: [docs/computers.md](docs/computers.md)

**Easier to understand**

- The first start says what to do. An empty task board and an empty list of computers explain
  themselves.
- Settings has Computers and Phones in place of Devices and pairing.
- The app says "computer" and "background service" in place of machine, daemon and aivoryd.
- New session says what is missing: the text, or the folder.
- Fixed: sessions of other computers used up the session limit of this one.
- Messages name what failed in plain words, in place of the name of the internal call.
- Fixed: a day without costs showed $-0.00.
- Fixed: the background service could end when several copies of the app started at the same time,
  and the app did not try again.

**Always there**

- The app runs in the tray. The close button keeps it there; Settings > Start and tray changes this.
  The icon shows if an agent works, waits for you, or stopped on an error, and the menu lists the
  sessions that wait. Quit ends the app; the background
  service and the agents go on.
- Start with the system now starts the app too, in the tray. The app asks once. In the Microsoft
  Store build the switch uses the Windows startup list.
- A second start of the app shows the window of the first one.
- Desktop notifications for a decision, an error, a review and a conflict, with the switches and the
  quiet hours of Settings > Notifications. Allow or deny a simple permission in the notification.
- Alt+Shift+A opens the session that waits longest, from any program. You can change the key.
- While you were away: after 4 hours a card shows what finished, what waits, and what stopped.
- A restart stopped your agents? One click resumes them.

**Everything in every look**

- Ctrl K (or L) opens all sessions in every look: search, filters, and the keys Focus, Pause, Park,
  Stop and Resume. Each "+N more" line, the counts in Bridge and Holo, and Sessions in Navigator
  open it too.
- Every session screen has Pause, Park, Stop and Resume.
- Bridge, Holo, Neon and Operator open the full Inbox, Tasks and Repos, as Tactical and Command do.
- Lists scroll to the end, all answers show, and a cut diff says so and shows the rest.
- All looks say when the background service does not answer.

**Agents**

- Continue after a usage limit: a session that stopped at a limit shows the reset time and can
  go on by itself. Off by default (Settings > Autopilot).
- Keep the computer awake while an agent works. Off by default.
- Fixed: Resume did nothing for real sessions.
- Fixed: a session from a terminal that you continue in the app now has the keys Pause, Park and Stop.
- Fixed: a picture in the answer to a question was lost.
- Fixed: a computer that you remove from the paired computers loses its access at once.

## 2026.2.3

- Turn snapshots no longer fill `.git` with large data. A snapshot skips untracked files over 10 MB,
  the largest untracked folders when the untracked files hold more than 100 MB or 5,000 files, and
  untracked Git LFS files. A restore never deletes a file that the snapshot skipped.
- The daemon removes old turn snapshots every 6 hours: older than 7 days, and the oldest ones when a
  repository has more than 2 GB of them. Commits, branches, prompts, and costs stay.
- `aivoryd snapshots <folder>` shows how much space the snapshots use. `--prune` removes the old ones.
- Windows: the daemon no longer opens console windows when it runs git or another program.
- Repos: each look shows the recent commits of a repository.

## 2026.2.2

- Bridge session screen on a large window: the chat scroll bar stays in its track and no longer
  runs behind Attach and Send.
- Plan, Edit, Auto and the model pickers: the pills grow with the text size, so large text stays
  inside them.
- Settings > Start with the system: the help text wraps, and the switch keeps its place.

## 2026.2.1

- Pair a phone from every look: a "Pair a phone" key in the settings of Bridge, Holo, Neon, Operator,
  Tactical and Command opens the pairing card with a fresh code. Settings > "Devices and pairing"
  shows the pairing card first.
- First start: the window says "Starting aivoryd…" while the app starts the daemon, without error
  messages, and connects within a second.
- The coffee mug of aivory.net/coffee next to "Buy Paul a coffee".

## 2026.2.0

- Start with the system: a switch in Settings > Daemons and devices starts aivoryd when you sign in
  (Task Scheduler, LaunchAgent, or systemd). The app still starts aivoryd when it finds none.
- Microsoft Store package: the daemon has a fixed path (app execution alias), so the sign-in task
  and scheduled tasks keep working after a Store update.
- Machine mesh: daemons on your other computers link up, share sessions, and sync files.
- Theme sync between the desktop and the phone.
- Reworked looks: Operator, Bridge, Neon, Holo, Tactical, Command, Navigator, and Minimal fill wide
  screens, and each look has its own session, inbox, and settings screens.

## 2026.1.0 (first public version)

- A control room for Claude Code, Codex CLI, and Gemini CLI sessions: desktop app, daemon, phone app.
- Eight looks: Minimal, Bridge, Operator, Neon, Navigator, Holo, Tactical, Command.
- Theme packages: install a theme from a GitHub link.
- Free for everyone under the MIT license.
