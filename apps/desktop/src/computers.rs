//! The computers and the jobs in the shared list ([`crate::roster::Roster`]): what each computer
//! is and may do here, the jobs with their log, and a line that starts a command on another
//! computer. The list opens over any screen of any look.

use std::time::Duration;

use aivory_protocol::SessionState;
use aivory_protocol::mesh::{Peer, PeerPathKind};
use aivory_protocol::rpc::method;
use aivory_protocol::work::{
    PeerRight, PeerRightParams, WorkJob, WorkLogParams, WorkRef, WorkStartParams, WorkState,
};
use gpui::prelude::*;
use gpui::{Context, Div, SharedString, Stateful, div, px};

use crate::fleet;
use crate::model::Model;
use crate::overlay_style as os;
use crate::roster::{Roster, RosterEvent, View};
use crate::ui;

/// The lines of the log under the jobs.
const LOG_LINES: usize = 9;

/// The mark of a job, in the colors that each look has for the sessions.
fn mark(state: WorkState) -> SessionState {
    match state {
        WorkState::Waiting | WorkState::Copying => SessionState::Idle,
        WorkState::Running => SessionState::Working,
        WorkState::LinkLost => SessionState::NeedsYou,
        WorkState::Done => SessionState::Done,
        WorkState::Failed => SessionState::Error,
        WorkState::Stopped => SessionState::Parked,
    }
}

fn time(ms: i64) -> String {
    match (ms / 1000).max(0) {
        s @ 0..=99 => format!("{s} s"),
        s @ 100..=5399 => format!("{} min", s / 60),
        s => format!("{} h", s / 3600),
    }
}

/// `running 5 min`, `exit code 1`, `link lost · runs on`.
fn job_state(j: &WorkJob, now: i64) -> String {
    let run = j
        .started
        .map(|s| time(j.ended.unwrap_or(now) - s))
        .unwrap_or_default();
    match j.state {
        WorkState::Waiting => "waiting".into(),
        WorkState::Copying if j.send_bytes > 0 => {
            format!("copying {} %", j.sent_bytes * 100 / j.send_bytes)
        }
        WorkState::Copying => "copying".into(),
        WorkState::Running => format!("running {run}"),
        WorkState::LinkLost => "link lost · runs on".into(),
        WorkState::Done => format!("done in {run}"),
        WorkState::Failed => j
            .exit_code
            .map_or_else(|| "failed".into(), |c| format!("exit code {c}")),
        WorkState::Stopped => "stopped".into(),
    }
}

/// The state of a computer at the right of its row.
fn peer_state(p: &Peer) -> (SessionState, String) {
    if !p.online {
        return (SessionState::Parked, "offline".into());
    }
    let jobs = p.state.as_ref().map_or(0, |s| s.jobs);
    let way = if p.path == PeerPathKind::Relay {
        " · by relay"
    } else {
        ""
    };
    match jobs {
        0 => (SessionState::Idle, format!("free{way}")),
        1 => (SessionState::Working, format!("1 command{way}")),
        n => (SessionState::Working, format!("{n} commands{way}")),
    }
}

/// What the other computer lets this one do, as one sentence.
fn gives(p: &Peer) -> String {
    let name = fleet::name(p);
    match p.state.as_ref() {
        Some(s) if s.caps.is_empty() => {
            format!("{name} has an older AIVory Code. Update it to run commands there.")
        }
        Some(s) if s.runs_commands() => {
            format!("On {name} this computer may run sessions and commands.")
        }
        Some(_) => format!("{name} asks there before it runs a command from here."),
        None => format!("{name} was not online since the start."),
    }
}

fn row(id: String, on: bool) -> Stateful<Div> {
    let st = os::style();
    os::menu_row(
        div()
            .id(SharedString::from(id))
            .flex_none()
            .px(px(12.))
            .py(px(6.))
            .flex()
            .items_center()
            .gap(px(12.))
            .cursor_pointer(),
        on,
    )
    .when(on, |d| {
        d.bg(os::color(st.sel_bg))
            .text_color(os::color(st.sel_text))
    })
}

fn body(title: String, meta: String) -> Div {
    div()
        .flex_1()
        .min_w(px(0.))
        .flex()
        .flex_col()
        .child(div().truncate().child(title))
        .child(
            div()
                .truncate()
                .text_size(ui::ts(crate::theme::T_CAPTION))
                .opacity(0.7)
                .child(meta),
        )
}

fn right(text: &str) -> Div {
    div()
        .flex_none()
        .text_size(ui::ts(crate::theme::T_CAPTION))
        .opacity(0.85)
        .child(SharedString::from(os::caps_text(text)))
}

fn button(id: &'static str, label: &str, primary: bool) -> Stateful<Div> {
    os::button(
        div()
            .id(id)
            .min_h(ui::sw(30.))
            .px(px(14.))
            .flex()
            .items_center()
            .cursor_pointer(),
        primary,
    )
    .child(SharedString::from(os::caps_text(label)))
}

fn chip(id: String, label: &str, on: bool) -> Stateful<Div> {
    os::chip(
        div()
            .id(SharedString::from(id))
            .min_h(ui::sw(26.))
            .px(px(10.))
            .flex()
            .items_center()
            .cursor_pointer(),
        on,
    )
    .child(SharedString::from(os::caps_text(label)))
}

fn hint(text: String) -> Div {
    div()
        .text_size(ui::ts(crate::theme::T_CAPTION))
        .text_color(os::color(os::style().muted))
        .child(text)
}

impl Roster {
    /// The parts of the list. The commands show with the first other computer.
    pub(crate) fn tabs(&self, cx: &mut Context<Self>) -> Option<Div> {
        let fleet = &self.model.read(cx).fleet;
        let alone = fleet.label().is_none();
        let mut names = vec![
            (View::Sessions, "Sessions".to_string()),
            (
                View::Computers,
                if alone {
                    "Computers".to_string()
                } else {
                    format!("Computers {}", fleet.count())
                },
            ),
        ];
        if !alone || !fleet.jobs.is_empty() {
            names.push((
                View::Jobs,
                match fleet.running() {
                    0 => "Commands".to_string(),
                    n => format!("Commands {n}"),
                },
            ));
        }
        let mut out = div().flex_none().flex().flex_wrap().gap(px(6.));
        for (view, name) in names {
            out = out.child(
                chip(format!("roster-v-{view:?}"), &name, self.view == view).on_click(cx.listener(
                    move |this, _, window, cx| {
                        this.show(view, window, cx);
                    },
                )),
            );
        }
        Some(out)
    }

    /// Look at the computers each second while the list shows them.
    pub(crate) fn watch(&mut self, cx: &mut Context<Self>) {
        self.look_task = Some(cx.spawn(async move |this, cx| {
            loop {
                let go = this.update(cx, |this, cx| {
                    if this.view != View::Sessions {
                        this.model.update(cx, fleet::refresh);
                        this.read_log(cx);
                    }
                });
                if go.is_err() {
                    return;
                }
                cx.background_executor().timer(Duration::from_secs(1)).await;
            }
        }));
    }

    fn job(&self, cx: &gpui::App) -> Option<WorkJob> {
        let jobs = &self.model.read(cx).fleet.jobs;
        self.job
            .as_ref()
            .and_then(|id| jobs.iter().find(|j| j.id == *id))
            .or_else(|| jobs.first())
            .cloned()
    }

    fn peer(&self, cx: &gpui::App) -> Option<Peer> {
        let peers = &self.model.read(cx).fleet.peers;
        self.peer
            .as_ref()
            .and_then(|id| peers.iter().find(|p| p.id == *id))
            .or_else(|| peers.first())
            .cloned()
    }

    fn read_log(&mut self, cx: &mut Context<Self>) {
        let Some(job) = self.job(cx).filter(|_| self.view == View::Jobs) else {
            return;
        };
        if self.model.read(cx).demo {
            self.log = (
                job.id,
                "   Compiling shop-core v2.1.0\n   Compiling shop v2.1.0\n    Finished `test` profile in 2m 41s\n     Running tests/checkout.rs\ntest checkout::pays_once ... ok\n".into(),
            );
            return;
        }
        // A finished log does not change.
        if job.state.over() && self.log.0 == job.id && self.log_done {
            return;
        }
        let over = job.state.over();
        let call = self.model.read(cx).call::<method::WorkLog>(
            WorkLogParams {
                id: job.id.clone(),
                offset: -4000,
                wait_ms: 0,
            },
            cx,
        );
        cx.spawn(async move |this, cx| {
            if let Ok(log) = call.await {
                let _ = this.update(cx, |this, cx| {
                    this.log_done = over;
                    if this.log != (job.id.clone(), log.text.clone()) {
                        this.log = (job.id, log.text);
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    /// The arrow keys in the two lists.
    pub(crate) fn step_fleet(&mut self, delta: isize, cx: &mut Context<Self>) {
        let fleet = &self.model.read(cx).fleet;
        let (ids, at) = if self.view == View::Jobs {
            let ids: Vec<String> = fleet.jobs.iter().map(|j| j.id.clone()).collect();
            (ids, self.job(cx).map(|j| j.id))
        } else {
            let ids: Vec<String> = fleet.peers.iter().map(|p| p.id.clone()).collect();
            (ids, self.peer(cx).map(|p| p.id))
        };
        if ids.is_empty() {
            return;
        }
        let at = at.and_then(|id| ids.iter().position(|i| *i == id));
        let next = at
            .unwrap_or(0)
            .saturating_add_signed(delta)
            .min(ids.len() - 1);
        self.scroll.scroll_to_item(next);
        if self.view == View::Jobs {
            self.job = Some(ids[next].clone());
            self.read_log(cx);
        } else {
            self.peer = Some(ids[next].clone());
        }
        cx.notify();
    }

    /// The computers: this one first.
    pub(crate) fn computers(&self, cx: &mut Context<Self>) -> (Stateful<Div>, Div) {
        let peers = self.model.read(cx).fleet.peers.clone();
        let here = self
            .model
            .read(cx)
            .info
            .as_ref()
            .map(|i| i.host.clone())
            .unwrap_or_default();
        let selected = self.peer(cx).map(|p| p.id);
        let mut list = self.list();
        for p in &peers {
            let (state, text) = peer_state(p);
            let id = p.id.clone();
            let on = selected.as_ref() == Some(&p.id);
            list = list.child(
                row(format!("roster-pc-{id}"), on)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.peer = Some(id.clone());
                        cx.notify();
                    }))
                    .child(ui::state_dot(state, 9.))
                    .child(body(fleet::name(p), fleet::facts(p)))
                    .child(right(&text)),
            );
        }
        list = list.child(
            div()
                .flex_none()
                .px(px(12.))
                .py(px(6.))
                .flex()
                .items_center()
                .gap(px(12.))
                .child(ui::state_dot(SessionState::Idle, 9.))
                .child(body(
                    if here.is_empty() {
                        "This computer".into()
                    } else {
                        here
                    },
                    "this computer".into(),
                )),
        );
        if peers.is_empty() {
            list = list.child(
                div()
                    .flex_none()
                    .px(px(12.))
                    .py(px(14.))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(div().child("Let another computer of yours do part of the work."))
                    .children(fleet::HOW_TO_PAIR.iter().enumerate().map(|(i, text)| {
                        div()
                            .flex()
                            .gap(px(10.))
                            .child(hint(format!("{}", i + 1)))
                            .child(hint((*text).into()).flex_1().min_w(px(0.)))
                    }))
                    .child(hint(
                        "Then you pick the computer at \"Run on\" for a new session, or run a \
                         command there, for example a build or the tests."
                            .into(),
                    )),
            );
        }
        let mut foot = div().flex_none().flex().flex_col().gap(px(8.));
        if let Some(p) = self.peer(cx) {
            let name = fleet::name(&p);
            let mut rights = div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(6.))
                .child(hint(format!("{name} may start here:")));
            for (right, label) in [
                (PeerRight::Nothing, "nothing"),
                (PeerRight::Sessions, "agent sessions"),
                (PeerRight::Commands, "sessions and commands"),
            ] {
                let id = p.id.clone();
                rights = rights.child(
                    chip(format!("roster-right-{label}"), label, p.right == right).on_click(
                        cx.listener(move |this, _, _, cx| this.set_right(id.clone(), right, cx)),
                    ),
                );
            }
            foot = foot.child(rights).child(hint(format!(
                "{} A command has the rights of your user account.",
                gives(&p)
            )));
        }
        foot = foot.child(
            div().flex().child(
                button("roster-pair", "Add a computer", peers.is_empty())
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(RosterEvent::Machines))),
            ),
        );
        (list, foot)
    }

    fn set_right(&mut self, id: String, right: PeerRight, cx: &mut Context<Self>) {
        let call = self
            .model
            .read(cx)
            .call::<method::PeersRight>(PeerRightParams { id, right }, cx);
        self.after(call, cx);
    }

    /// Show the error of a call, and read the state again.
    fn after<T: Send + 'static>(
        &mut self,
        call: gpui::Task<anyhow::Result<T>>,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let result = call.await;
            let _ = this.update(cx, |this, cx| {
                this.error = result.err().map(|e| format!("{e:#}"));
                this.model.update(cx, fleet::refresh);
                cx.notify();
            });
        })
        .detach();
    }

    /// The projects for a command: the codebases of this computer.
    fn projects(model: &Model) -> Vec<(String, String)> {
        let Some(war) = &model.war else {
            return Vec::new();
        };
        let mut list: Vec<(i64, String, String)> = war
            .codebases
            .iter()
            .map(|c| {
                let newest = war
                    .sessions
                    .iter()
                    .filter(|s| s.codebase == c.id && s.machine.is_none())
                    .map(|s| s.since)
                    .max()
                    .unwrap_or(0);
                (newest, c.id.clone(), c.path.clone())
            })
            .collect();
        list.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        list.into_iter().map(|(_, id, path)| (id, path)).collect()
    }

    fn project(&self, model: &Model) -> Option<(String, String)> {
        let list = Self::projects(model);
        self.folder
            .as_ref()
            .and_then(|id| list.iter().find(|(i, _)| i == id))
            .or_else(|| list.first())
            .cloned()
    }

    /// Start the command of the field.
    pub(crate) fn run(&mut self, window: &mut gpui::Window, cx: &mut Context<Self>) {
        if self.model.read(cx).demo {
            return;
        }
        let line = self.command.read(cx).value().trim().to_string();
        let Some((_, folder)) = self
            .project(self.model.read(cx))
            .filter(|_| !line.is_empty())
        else {
            return;
        };
        let params = WorkStartParams {
            folder,
            shell: Some(line),
            node: self.node.clone(),
            ..WorkStartParams::default()
        };
        let call = self.model.read(cx).call::<method::WorkStart>(params, cx);
        self.command.update(cx, |s, cx| s.set_value("", window, cx));
        cx.spawn(async move |this, cx| {
            let result = call.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(job) => {
                        this.job = Some(job.id);
                        this.error = None;
                    }
                    Err(e) => this.error = Some(format!("{e:#}")),
                }
                this.model.update(cx, fleet::refresh);
                cx.notify();
            });
        })
        .detach();
    }

    fn start_line(&self, cx: &mut Context<Self>) -> Div {
        let model = self.model.read(cx);
        let project = self
            .project(model)
            .map_or_else(|| "no repo".to_string(), |(id, _)| id);
        let mut all: Vec<(Option<String>, String)> = vec![(None, "Automatic".into())];
        all.extend(
            model
                .fleet
                .peers
                .iter()
                .filter(|p| p.online)
                .map(|p| (Some(p.id.clone()), fleet::name(p))),
        );
        all.push((Some("local".into()), "This computer".into()));
        let places: Vec<Stateful<Div>> = all
            .into_iter()
            .map(|(node, name)| {
                let on = self.node == node;
                chip(format!("roster-on-{name}"), &name, on).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.node = node.clone();
                        cx.notify();
                    },
                ))
            })
            .collect();
        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                os::field_box(
                    div()
                        .flex_none()
                        .min_h(ui::sw(40.))
                        .px(px(12.))
                        .flex()
                        .items_center(),
                )
                .child(self.command.clone()),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(6.))
                    .child(hint("Repo".into()))
                    .child(
                        chip("roster-project".into(), &format!("{project}  ▾"), false)
                            .tooltip(ui::tip("The next repo"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                let list = Self::projects(this.model.read(cx));
                                let now = this.project(this.model.read(cx));
                                let at = list
                                    .iter()
                                    .position(|p| Some(p) == now.as_ref())
                                    .unwrap_or(0);
                                this.folder =
                                    list.get((at + 1) % list.len().max(1)).map(|p| p.0.clone());
                                cx.notify();
                            })),
                    )
                    .child(hint("Run on".into()))
                    .children(places)
                    .child(div().flex_1())
                    .child(
                        button("roster-run", "Run  ↵", true)
                            .on_click(cx.listener(|this, _, window, cx| this.run(window, cx))),
                    ),
            )
    }

    /// The jobs: the line for a new one, the list, the log of the selected one.
    pub(crate) fn jobs(&self, cx: &mut Context<Self>) -> (Div, Stateful<Div>, Div) {
        let jobs = self.model.read(cx).fleet.jobs.clone();
        let now = self
            .model
            .read(cx)
            .war
            .as_ref()
            .filter(|_| self.model.read(cx).demo)
            .map_or_else(|| chrono::Utc::now().timestamp_millis(), |w| w.now);
        let selected = self.job(cx);
        let mut list = self.list();
        for j in &jobs {
            let id = j.id.clone();
            let on = selected.as_ref().is_some_and(|s| s.id == j.id);
            let mut meta = format!("{} · {}", j.project, j.node_name);
            for text in [&j.note, &j.last_line] {
                if !text.is_empty() {
                    meta.push_str(&format!(" · {text}"));
                    break;
                }
            }
            list = list.child(
                row(format!("roster-job-{id}"), on)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.job = Some(id.clone());
                        this.read_log(cx);
                        cx.notify();
                    }))
                    .child(ui::state_dot(mark(j.state), 9.))
                    .child(body(j.command.clone(), meta))
                    .child(right(&job_state(j, now))),
            );
        }
        if jobs.is_empty() {
            list = list.child(div().p(px(12.)).child(hint(
                "No commands yet. Type one above, for example cargo test. The other computer gets the \
                 repo as it is now; you need no commit."
                    .into(),
            )));
        }
        let st = os::style();
        let mut foot = div().flex_none().flex().flex_col().gap(px(8.));
        if let Some(e) = &self.error {
            foot = foot.child(
                div()
                    .text_color(gpui::rgb(crate::theme::tk().e_text))
                    .child(e.clone()),
            );
        }
        if let Some(j) = selected {
            if self.log.0 == j.id && !self.log.1.trim().is_empty() {
                let lines: Vec<&str> = self.log.1.trim_end().lines().collect();
                let mut log = div()
                    .flex()
                    .flex_col()
                    .p(px(10.))
                    .bg(os::color(st.field))
                    .text_color(os::color(st.text))
                    .font_family(os::fonts().1)
                    .text_size(ui::ts(crate::theme::T_CAPTION))
                    .overflow_hidden();
                for line in &lines[lines.len().saturating_sub(LOG_LINES)..] {
                    log = log.child(div().truncate().child(SharedString::from(clean(line))));
                }
                foot = foot.child(log);
            }
            let mut keys = div().flex().flex_wrap().items_center().gap(px(8.));
            let id = j.id.clone();
            keys = if j.state.over() {
                keys.child(
                    button("roster-forget", "Remove from the list", false).on_click(cx.listener(
                        move |this, _, _, cx| {
                            let r = WorkRef { id: id.clone() };
                            let call = this.model.read(cx).call::<method::WorkForget>(r, cx);
                            this.after(call, cx);
                        },
                    )),
                )
            } else {
                keys.child(button("roster-stop", "Stop", false).on_click(cx.listener(
                    move |this, _, _, cx| {
                        let r = WorkRef { id: id.clone() };
                        let call = this.model.read(cx).call::<method::WorkStop>(r, cx);
                        this.after(call, cx);
                    },
                )))
            };
            let mut more = Vec::new();
            if !j.left_out.is_empty() {
                more.push(format!("{} files stayed here", j.left_out.len()));
            }
            if !j.results.is_empty() {
                more.push(format!("{} result files", j.results.len()));
            }
            if j.node == "local" && !j.why.is_empty() {
                more.push(format!("here, because {}", j.why));
            }
            let tip = j.left_out.join("\n");
            foot = foot.child(
                keys.child(
                    hint(more.join(" · "))
                        .id("roster-more")
                        .when(!tip.is_empty(), |d| d.tooltip(ui::tip(tip))),
                ),
            );
        }
        (self.start_line(cx), list, foot)
    }
}

/// A line of the log without terminal codes.
fn clean(line: &str) -> String {
    let mut out = String::new();
    let mut chars = line
        .trim_end_matches('\r')
        .rsplit('\r')
        .next()
        .unwrap_or(line)
        .chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else if c == '\t' {
            out.push_str("    ");
        } else if !c.is_control() {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_says_how_it_goes() {
        let mut j: WorkJob = serde_json::from_value(serde_json::json!({
            "id": "j1", "command": "x", "folder": "/p", "project": "p", "node": "n",
            "nodeName": "N", "state": "running", "created": 0, "started": 0,
        }))
        .unwrap();
        assert_eq!(job_state(&j, 300_000), "running 5 min");
        j.state = WorkState::Copying;
        (j.send_bytes, j.sent_bytes) = (200, 50);
        assert_eq!(job_state(&j, 0), "copying 25 %");
        j.state = WorkState::Failed;
        assert_eq!(job_state(&j, 0), "failed");
        j.exit_code = Some(3);
        assert_eq!(job_state(&j, 0), "exit code 3");
        assert_eq!(clean("a\rb\r"), "b");
        assert_eq!(clean("\u{1b}[32mok\u{1b}[0m\tdone"), "ok    done");
    }
}
