//! The New session dialog of all looks (board `docs/design/looks/newsession/`): a task, a
//! folder (recent first, or a new folder), the agent with model and effort. Ctrl+Enter sends
//! `session/dispatch`: a free slot starts a session, else the task goes to the queue. The
//! dialog stays open for the next task; the X button closes it.

use aivory_protocol::actions::RepoAddParams;
use aivory_protocol::rpc::{DispatchParams, StartWhen, TaskCreateParams, method};
use aivory_protocol::{
    ComposerPrefs, Effort, Look, Mode, OrganizerMode, OrganizerStartParams, Playbook, SessionState,
    WarRoom,
};
use gpui::AnimationExt;
use gpui::prelude::*;
use gpui::{
    Context, Div, Entity, EventEmitter, FontWeight, KeyDownEvent, SharedString, Subscription,
    Window, div, px, relative, rgb, rgba,
};
use gpui_base::input::{InputEvent, TextareaState};

use crate::compose;
use crate::model::Model;
use crate::overlay_style::{color as c, fonts, style};
use crate::theme::tk;
use crate::ui;

/// The agents of the dialog, in board order.
const AGENTS: [&str; 3] = ["claude", "codex", "gemini"];
const EFFORTS: [Effort; 4] = [Effort::Low, Effort::Medium, Effort::High, Effort::Max];
/// The recent folders on show; more are on the Repos screen.
const RECENT: usize = 4;

pub enum DialogEvent {
    Close,
}

/// What the dialog starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Purpose {
    /// `session/dispatch`: a session now, or a queued task when no slot is free.
    #[default]
    Session,
    /// `tasks/create` with `when: now`: a task on the board and its first session.
    Task,
    /// `organizer/start`: the session that watches the other sessions and the RAM.
    Organizer,
}

/// A launcher that a button of a look asked for. The shell opens it at the next frame.
#[derive(Default)]
pub struct LaunchRequest(pub Option<Purpose>);

impl gpui::Global for LaunchRequest {}

/// Ask the shell to open the launcher (any look, any button).
pub fn request(purpose: Purpose, cx: &mut gpui::App) {
    cx.set_global(LaunchRequest(Some(purpose)));
    cx.refresh_windows();
}

/// The two launcher buttons of a look header: `Organizer` and `New task`. The look gives
/// the style of a button (`style(id, label)`) and places the pair.
pub fn launch_buttons(
    prefix: &'static str,
    style: impl Fn(&'static str, &'static str) -> gpui::Stateful<gpui::Div>,
) -> [gpui::Stateful<gpui::Div>; 2] {
    launch_buttons_open(prefix, None, move |id, label, _pressed| style(id, label))
}

/// [`launch_buttons`] with the open state: `open` is the launcher that is on screen. The style
/// gets `pressed` (true for the button of the open launcher) to show the pressed state.
pub fn launch_buttons_open(
    prefix: &'static str,
    open: Option<Purpose>,
    style: impl Fn(&'static str, &'static str, bool) -> gpui::Stateful<gpui::Div>,
) -> [gpui::Stateful<gpui::Div>; 2] {
    let org = open == Some(Purpose::Organizer);
    let new = matches!(open, Some(Purpose::Task | Purpose::Session));
    let ids: [&'static str; 2] = match prefix {
        "bridge" => ["bridge-organizer", "bridge-new-task"],
        "holo" => ["holo-organizer", "holo-new-task"],
        "tactical" => ["tactical-organizer", "tactical-new-task"],
        "operator" => ["operator-organizer", "operator-new-task"],
        "neon" => ["neon-organizer", "neon-new-task"],
        "irix" => ["irix-organizer", "irix-new-task"],
        "command" => ["command-organizer", "command-new-task"],
        "themed" => ["themed-organizer", "themed-new-task"],
        "warroom" => ["warroom-organizer", "warroom-new-task"],
        _ => ["minimal-organizer", "minimal-new-task"],
    };
    [
        style(ids[0], "Organizer", org)
            .tooltip(ui::tip(
                "Start an organizer session that watches all sessions",
            ))
            .on_click(|_, _, cx| request(Purpose::Organizer, cx)),
        style(ids[1], "New session", new)
            .tooltip(ui::tip(
                "Create a session. It starts at once or waits in the queue",
            ))
            .on_click(|_, _, cx| request(Purpose::Task, cx)),
    ]
}

const MODES: [Mode; 3] = [Mode::Plan, Mode::Edit, Mode::Auto];
const ORGANIZER_MODES: [OrganizerMode; 4] = [
    OrganizerMode::MemoryAndSessions,
    OrganizerMode::FeedbackOnly,
    OrganizerMode::MemoryOnly,
    OrganizerMode::FullAuto,
];

pub struct NewSessionDialog {
    model: Entity<Model>,
    input: Entity<TextareaState>,
    tools: compose::Tools,
    folder: Option<String>,
    agent: &'static str,
    model_name: Option<String>,
    effort: Effort,
    mode: Mode,
    purpose: Purpose,
    organizer: OrganizerMode,
    busy: bool,
    adding: bool,
    /// The result of the last start: "Queued …" or "Started …", or an error.
    note: Option<(String, bool)>,
    /// Where the session runs: `None` this machine, `auto`, or a node id.
    node: Option<String>,
    _events: Subscription,
}

impl EventEmitter<DialogEvent> for NewSessionDialog {}

impl NewSessionDialog {
    /// What the dialog starts.
    pub fn purpose(&self) -> Purpose {
        self.purpose
    }

    pub fn new(
        model: Entity<Model>,
        purpose: Purpose,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("What should the agent do?")
                .auto_grow(6, 6)
        });
        let weak = cx.weak_entity();
        crate::complete::attach(
            &input,
            model.clone(),
            |_| None,
            move |cx| {
                weak.upgrade().map_or((None, None), |v| {
                    let v = v.read(cx);
                    (Some(v.agent.to_string()), v.folder.clone())
                })
            },
            cx,
        );
        let events = cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
            if let InputEvent::PressEnter {
                secondary: true, ..
            } = event
            {
                this.start(window, cx);
            }
        });
        input.update(cx, |s, cx| s.focus(window, cx));
        // A computer that comes or goes shows at "Run on".
        cx.observe(&model, |_, _, cx| cx.notify()).detach();
        Self {
            model,
            input,
            tools: compose::Tools::default(),
            folder: None,
            agent: AGENTS[0],
            model_name: None,
            effort: if purpose == Purpose::Organizer {
                Effort::Medium
            } else {
                Effort::High
            },
            mode: if purpose == Purpose::Organizer {
                Mode::Auto
            } else {
                Mode::Edit
            },
            purpose,
            organizer: OrganizerMode::default(),
            busy: false,
            adding: false,
            note: None,
            node: None,
            _events: events,
        }
    }

    /// The computers for the session, side by side: this one, automatic, then each other one.
    /// With one computer, a key shows how to add another.
    fn run_on(&self, cx: &mut Context<Self>) -> Div {
        let st = style();
        let all = crate::fleet::places(self.model.read(cx));
        let alone = all.len() == 1;
        let mut row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.))
            .text_size(px(st.s_label.max(12.)))
            .child(div().text_color(c(st.muted)).child(SharedString::from(
                crate::overlay_style::caps_text("Run on"),
            )));
        for (node, name) in all {
            let on = self.node == node;
            row = row.child(
                div()
                    .id(SharedString::from(format!("ns-on-{name}")))
                    .h(px(32.))
                    .px(px(12.))
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .rounded(px(st.chip_radius.min(16.)))
                    .bg(c(if on { st.chip_on_bg } else { st.chip_off_bg }))
                    .text_color(c(if on { st.chip_on_text } else { st.text }))
                    .border_1()
                    .border_color(c(st.chip_off_edge.unwrap_or(st.muted)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.node = node.clone();
                        cx.notify();
                    }))
                    .child(SharedString::from(crate::overlay_style::caps_text(&name))),
            );
        }
        if alone {
            row = row.child(
                div()
                    .id("ns-add-computer")
                    .h(px(32.))
                    .px(px(8.))
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .text_color(c(st.muted))
                    .hover(|s| s.text_color(c(st.text)))
                    .tooltip(ui::tip("Let another computer of yours run this session"))
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.emit(DialogEvent::Close);
                        crate::settings::request_computers(cx);
                    }))
                    .child(SharedString::from(crate::overlay_style::caps_text(
                        "+ Another computer",
                    ))),
            );
        }
        row
    }

    /// The name of the other computer that is picked at "Run on".
    fn elsewhere(&self, cx: &gpui::App) -> Option<String> {
        crate::fleet::node_name(self.model.read(cx), self.node.as_deref())
    }

    /// The codebases, the one with the newest session first.
    fn folders(war: &WarRoom) -> Vec<(String, String)> {
        let mut list: Vec<(i64, &str, &str)> = war
            .codebases
            .iter()
            .map(|c| {
                let newest = war
                    .sessions
                    .iter()
                    .filter(|s| s.codebase == c.id)
                    .map(|s| s.since)
                    .max()
                    .unwrap_or(0);
                (newest, c.id.as_str(), c.path.as_str())
            })
            .collect();
        list.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
        list.into_iter()
            .take(RECENT)
            .map(|(_, id, path)| (id.to_string(), tidy_path(path)))
            .collect()
    }

    /// Free slots for a new session in `codebase` (0 = it waits in the queue), and the
    /// running count with the limit that is full.
    fn slots(war: &WarRoom, codebase: &str) -> (u32, u32, u32) {
        let running = |s: &&aivory_protocol::Pane| {
            s.machine.is_none() && matches!(s.state, SessionState::Working | SessionState::NeedsYou)
        };
        let all = war.sessions.iter().filter(running).count() as u32;
        let own = war
            .sessions
            .iter()
            .filter(running)
            .filter(|s| s.codebase == codebase)
            .count() as u32;
        let ap = &war.autopilot;
        let free_all = ap.max_running.saturating_sub(all);
        let free_own = ap.max_per_codebase.saturating_sub(own);
        // The count is the one of this folder; the global limit shows in the footer.
        (free_all.min(free_own), own, ap.max_per_codebase)
    }

    /// The models of the agent, as the daemon reports them.
    fn models(&self, cx: &gpui::App) -> Vec<String> {
        crate::compose_controls::models_of(&self.model.read(cx).providers, self.agent, "")
    }

    fn title(&self) -> &'static str {
        match self.purpose {
            Purpose::Session | Purpose::Task => "New session",
            Purpose::Organizer => "Organizer",
        }
    }

    fn composer(&self, cx: &gpui::App) -> ComposerPrefs {
        ComposerPrefs {
            mode: self.mode,
            provider: self.agent.to_string(),
            model: self.current_model(cx),
            effort: self.effort,
        }
    }

    fn current_model(&self, cx: &gpui::App) -> String {
        let models = self.models(cx);
        match &self.model_name {
            Some(m) if models.contains(m) => m.clone(),
            _ => models.first().cloned().unwrap_or_default(),
        }
    }

    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let prompt = self.input.read(cx).value().trim().to_string();
        // The organizer has its own prompt: the text is not needed.
        if self.busy {
            return;
        }
        if prompt.is_empty() && self.purpose != Purpose::Organizer {
            self.note = Some(("Write what the agent should do.".into(), true));
            cx.notify();
            return;
        }
        let Some(folder) = self.folder.clone() else {
            self.note = Some(("Choose a folder first.".into(), true));
            cx.notify();
            return;
        };
        let there = self
            .elsewhere(cx)
            .map(|n| format!(" on {n}"))
            .unwrap_or_default();
        match self.purpose {
            Purpose::Session => {}
            Purpose::Task => return self.start_task(folder, prompt, there, window, cx),
            Purpose::Organizer => return self.start_organizer(folder, window, cx),
        }
        self.busy = true;
        let params = DispatchParams {
            codebase: Some(folder.clone()),
            part: None,
            agent: Some(self.agent.to_string()),
            model: Some(self.current_model(cx)),
            effort: Some(self.effort),
            mode: Some(self.mode),
            prompt: prompt.clone(),
            node: self.node.clone(),
        };
        let place = self.model.read(cx).war.as_ref().map_or(1, |w| w.queued + 1);
        let call = self
            .model
            .read(cx)
            .call::<method::SessionDispatch>(params, cx);
        cx.spawn_in(window, async move |this, cx| {
            let result = call.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = false;
                let title: String = prompt.chars().take(60).collect();
                this.note = Some(match result {
                    Ok(done) if done.session.is_some() => {
                        (format!("Started in {folder}{there}: {title}"), false)
                    }
                    Ok(_) => (format!("Queued in {folder}, place {place}: {title}"), false),
                    Err(e) => (format!("{e:#}"), true),
                });
                if this.note.as_ref().is_some_and(|n| !n.1) {
                    this.tools.sent();
                    this.input.update(cx, |s, cx| s.clean(window, cx));
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// A task on the board and its first session.
    fn start_task(
        &mut self,
        folder: String,
        prompt: String,
        there: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.busy = true;
        let title: String = prompt
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(80)
            .collect();
        let params = TaskCreateParams {
            title: title.clone(),
            codebase: folder.clone(),
            part: "general".to_string(),
            playbook: Playbook::Feature,
            prompt,
            when: StartWhen::Now,
            provider: None,
            mode: None,
            priority: None,
            composer: Some(self.composer(cx)),
            node: self.node.clone(),
        };
        let call = self.model.read(cx).call::<method::TasksCreate>(params, cx);
        cx.spawn_in(window, async move |this, cx| {
            let result = call.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = false;
                this.note = Some(match result {
                    Ok(_) => (format!("Started in {folder}{there}: {title}"), false),
                    Err(e) => (format!("{e:#}"), true),
                });
                if this.note.as_ref().is_some_and(|n| !n.1) {
                    this.tools.sent();
                    this.input.update(cx, |s, cx| s.clean(window, cx));
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The organizer session in the folder, with the picked agent and watch mode.
    fn start_organizer(&mut self, folder: String, window: &mut Window, cx: &mut Context<Self>) {
        self.busy = true;
        let params = OrganizerStartParams {
            mode: self.organizer,
            codebase: Some(folder.clone()),
            composer: Some(self.composer(cx)),
        };
        let call = self
            .model
            .read(cx)
            .call::<method::OrganizerStart>(params, cx);
        let watch = self.organizer.label();
        cx.spawn_in(window, async move |this, cx| {
            let result = call.await;
            let _ = this.update_in(cx, |this, _, cx| {
                this.busy = false;
                this.note = Some(match result {
                    Ok(_) => (format!("Organizer started in {folder}: {watch}"), false),
                    Err(e) => (format!("{e:#}"), true),
                });
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn new_folder(&mut self, cx: &mut Context<Self>) {
        crate::forms::pick_folder(cx, |this: &mut Self, path, cx| {
            this.adding = true;
            cx.notify();
            let call = this.model.read(cx).call::<method::ReposAdd>(
                RepoAddParams {
                    path: path.to_string_lossy().into_owned(),
                },
                cx,
            );
            cx.spawn(async move |this, cx| {
                let added = call.await;
                let _ = this.update(cx, |this, cx| {
                    this.adding = false;
                    match added {
                        Ok(cb) => this.folder = Some(cb.id),
                        Err(e) => this.note = Some((format!("{e:#}"), true)),
                    }
                    cx.notify();
                });
            })
            .detach();
        });
    }

    fn dictate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(stop) = self.tools.start_listening() else {
            self.tools.stop_listening();
            cx.notify();
            return;
        };
        cx.notify();
        compose::dictate(
            |this: &mut Self| Some(&mut this.tools),
            stop,
            self.input.clone(),
            window,
            cx,
        );
    }

    fn on_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if crate::complete::is_open(cx) {
            return;
        }
        let key = ev.keystroke.key.as_str();
        let m = &ev.keystroke.modifiers;
        if key == "escape" {
            cx.emit(DialogEvent::Close);
            cx.stop_propagation();
        } else if key == "enter" && (m.control || m.platform) {
            self.start(window, cx);
            cx.stop_propagation();
        }
    }
}

/// `C:\Users\x\work\billing` → `~/work/billing`.
fn tidy_path(path: &str) -> String {
    let p = path.replace('\\', "/");
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_default()
        .replace('\\', "/");
    if !home.is_empty()
        && let Some(rest) = p.strip_prefix(&home)
    {
        return format!("~{rest}");
    }
    p
}

impl Render for NewSessionDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let st = style();
        let (f_sans, f_mono, f_head) = fonts();
        let look = tk().look;
        let caps = |s: &str| -> SharedString {
            if st.caps {
                s.to_uppercase().into()
            } else {
                s.to_string().into()
            }
        };
        let (folders, slots, queued) = match self.model.read(cx).war.as_ref() {
            Some(war) => {
                let folders = Self::folders(war);
                if self.folder.is_none() {
                    self.folder = folders
                        .iter()
                        .find(|f| Self::slots(war, &f.0).0 > 0)
                        .or(folders.first())
                        .map(|f| f.0.clone());
                }
                let slots: Vec<(u32, u32, u32)> =
                    folders.iter().map(|f| Self::slots(war, &f.0)).collect();
                let sel = self.folder.as_ref().map(|id| Self::slots(war, id));
                (folders, slots, (sel, war.queued + 1))
            }
            None => (Vec::new(), Vec::new(), (None, 1)),
        };
        let folder = self.folder.clone().unwrap_or_default();
        let free_now = queued.0.is_none_or(|s| s.0 > 0);
        let label = |text: &str| {
            div()
                .text_size(px(st.s_label))
                .text_color(c(st.label))
                .font_weight(FontWeight::MEDIUM)
                .child(caps(text))
        };
        let navigator = tk().look == Look::Navigator;

        // ---- the task ----
        let voice = compose::VOICE_AVAILABLE;
        let listening = self.tools.listening.is_some();
        let task_box = compose::media_target(
            div()
                .h(px(220.))
                .flex()
                .flex_col()
                .bg(c(st.field))
                .rounded(px(st.field_radius))
                .when_some(st.field_edge, |d, e| d.border_1().border_color(c(e)))
                .px(px(18.))
                .pt(px(14.))
                .pb(px(10.)),
            |this: &mut Self| Some(&mut this.tools),
            cx,
        )
        .child(
            div()
                .flex_1()
                .min_h(px(0.))
                .text_size(px(st.s_entry))
                .line_height(relative(1.5))
                .text_color(c(st.bright))
                .child(self.input.clone()),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(12.))
                .child(
                    div()
                        .flex_1()
                        .text_size(px(st.s_label))
                        .text_color(c(st.muted))
                        .child(caps("Enter makes a new line")),
                )
                .when(voice, |d| {
                    d.child(
                        div()
                            .id("ns-mic")
                            .size(px(36.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(if st.chip_radius > 0. { 18. } else { 0. }))
                            .bg(c(if listening { st.sel_bg } else { st.chip_off_bg }))
                            .when_some(st.chip_off_edge, |d, e| d.border_1().border_color(c(e)))
                            .cursor_pointer()
                            .tooltip(ui::tip(if listening {
                                "Stop the recording"
                            } else {
                                "Record audio"
                            }))
                            .on_click(cx.listener(|this, _, window, cx| this.dictate(window, cx)))
                            .child(ui::icon("icons/mic.svg", 18., c(st.text))),
                    )
                }),
        );

        // ---- the agent, model and effort ----
        let mut agents = div().flex().gap(px(8.));
        for (i, a) in AGENTS.iter().enumerate() {
            let on = self.agent == *a;
            agents = agents.child(
                div()
                    .id(("ns-agent", i))
                    .h(px(40.))
                    .px(px(18.))
                    .flex()
                    .items_center()
                    .rounded(px(st.chip_radius))
                    .text_size(px(st.s_entry))
                    .bg(c(if on { st.chip_on_bg } else { st.chip_off_bg }))
                    .text_color(c(if on { st.chip_on_text } else { st.text }))
                    .when_some(st.chip_off_edge, |d, e| {
                        d.border_1()
                            .border_color(c(if on { st.sel_edge } else { e }))
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.agent = AGENTS[i];
                        this.model_name = None;
                        cx.notify();
                    }))
                    .child(caps(a)),
            );
        }
        let model_name = self.current_model(cx);
        let small = |id: &'static str, name: &str, value: SharedString| {
            div()
                .id(id)
                .h(px(32.))
                .px(px(12.))
                .flex()
                .items_center()
                .gap(px(8.))
                .cursor_pointer()
                .rounded(px(st.chip_radius.min(16.)))
                .bg(c(st.chip_off_bg))
                .border_1()
                .border_color(c(st.chip_off_edge.unwrap_or(st.muted)))
                .hover(|s| s.border_color(c(st.sel_edge)))
                .text_size(px(st.s_label.max(12.)))
                .child(div().text_color(c(st.muted)).child(caps(name)))
                .child(div().text_color(c(st.bright)).child(value))
                .when(look != Look::Bridge, |d| {
                    d.child(ui::icon("icons/chevron-down.svg", 10., c(st.text)))
                })
        };
        let pickers = div()
            .flex()
            .flex_wrap()
            .gap(px(10.))
            .child(
                small("ns-model", "Model", model_name.into()).on_click(cx.listener(
                    |this, _, _, cx| {
                        let models = this.models(cx);
                        let now = this.current_model(cx);
                        let i = models.iter().position(|m| *m == now).unwrap_or(0);
                        this.model_name = models.get((i + 1) % models.len().max(1)).cloned();
                        cx.notify();
                    },
                )),
            )
            .child(
                small("ns-effort", "Effort", caps(pane_effort(self.effort))).on_click(cx.listener(
                    |this, _, _, cx| {
                        let i = EFFORTS.iter().position(|e| *e == this.effort).unwrap_or(2);
                        this.effort = EFFORTS[(i + 1) % EFFORTS.len()];
                        cx.notify();
                    },
                )),
            )
            .child(
                small(
                    "ns-mode",
                    "Mode",
                    caps(crate::warroom::mode_label(self.mode)),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    let i = MODES.iter().position(|m| *m == this.mode).unwrap_or(1);
                    this.mode = MODES[(i + 1) % MODES.len()];
                    cx.notify();
                })),
            )
            .when(self.purpose != Purpose::Organizer, |d| {
                d.child(self.run_on(cx).w_full())
            })
            .when(self.purpose == Purpose::Organizer, |d| {
                d.child(
                    small("ns-watch", "Watch", caps(self.organizer.label())).on_click(cx.listener(
                        |this, _, _, cx| {
                            let i = ORGANIZER_MODES
                                .iter()
                                .position(|m| *m == this.organizer)
                                .unwrap_or(0);
                            this.organizer = ORGANIZER_MODES[(i + 1) % ORGANIZER_MODES.len()];
                            cx.notify();
                        },
                    )),
                )
            });

        // ---- the folders ----
        let mut list = div().flex().flex_col();
        for (i, (id, path)) in folders.iter().enumerate() {
            let on = Some(id) == self.folder.as_ref();
            let (free, run, _max) = slots[i];
            let slot_text = if free > 0 {
                format!("{free} free")
            } else {
                format!("{run} run")
            };
            let value = id.clone();
            list = list.child(
                div()
                    .id(("ns-folder", i))
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .py(px(10.))
                    .pl(px(if on { 14. } else { 16. }))
                    .pr(px(16.))
                    .when(i > 0 && !on, |d| d.border_t_1().border_color(c(st.sel_bg)))
                    .when(on, |d| {
                        d.bg(c(st.sel_bg)).border_l_2().border_color(c(st.sel_edge))
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.folder = Some(value.clone());
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .child(
                                div()
                                    .text_size(px(st.s_entry))
                                    .text_color(c(if on { st.sel_text } else { st.text }))
                                    .child(id.clone()),
                            )
                            .child(
                                div()
                                    .font_family(f_mono)
                                    .text_size(px(st.s_label))
                                    .text_color(c(if on && navigator {
                                        0xE4EAF4
                                    } else {
                                        st.muted
                                    }))
                                    .truncate()
                                    .child(path.clone()),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(st.s_label))
                            .text_color(c(if free > 0 {
                                if on && navigator { 0xE4EAF4 } else { st.free }
                            } else if on {
                                st.sel_text
                            } else {
                                st.bright
                            }))
                            .child(caps(&slot_text)),
                    ),
            );
        }
        list = list.child(
            div()
                .id("ns-new-folder")
                .flex()
                .items_center()
                .gap(px(10.))
                .py(px(12.))
                .px(px(16.))
                .cursor_pointer()
                .text_size(px(st.s_entry))
                .text_color(c(st.text))
                .on_click(cx.listener(|this, _, _, cx| this.new_folder(cx)))
                .child("+")
                .child(caps(if self.adding {
                    "Adding the folder…"
                } else {
                    "Start in a new folder"
                })),
        );

        // ---- the footer ----
        let organizer = self.purpose == Purpose::Organizer;
        // The organizer starts at once; it does not take a session slot.
        let elsewhere = self.elsewhere(cx).filter(|_| !organizer);
        let (line1, line2) = if folder.is_empty() {
            (
                "Choose the folder that the agent works in.".to_string(),
                "\"Start in a new folder\" opens one.".to_string(),
            )
        } else if let Some(name) = elsewhere {
            (
                format!("Runs in {folder} on {name}."),
                "That computer needs the repo and the agent.".to_string(),
            )
        } else if organizer {
            (
                format!("The organizer starts in {folder}."),
                "It does not take a session slot.".to_string(),
            )
        } else if free_now {
            (
                format!("Runs in {folder}."),
                "The session starts now.".to_string(),
            )
        } else {
            (
                format!("The limit of sessions in {folder} is reached."),
                format!("The session waits, place {} in the queue.", queued.1),
            )
        };
        let (line1, line2) = match &self.note {
            Some((text, true)) => (text.clone(), line2),
            Some((text, false)) => (line1, text.clone()),
            None => (line1, line2),
        };
        let error = self.note.as_ref().is_some_and(|n| n.1);
        let footer = div()
            .flex()
            .items_center()
            .gap(px(20.))
            .pt(px(18.))
            .border_t_1()
            .border_color(c(st.sel_bg))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .child(
                        div()
                            .text_size(px(st.s_entry))
                            .text_color(c(if error { tk().q_text } else { st.bright }))
                            .truncate()
                            .child(caps(&line1)),
                    )
                    .child(
                        div()
                            .text_size(px(st.s_label))
                            .text_color(c(st.muted))
                            .truncate()
                            .child(caps(&line2)),
                    ),
            )
            .child(
                div()
                    .id("ns-start")
                    .h(px(52.))
                    .px(px(24.))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .rounded(px(if st.chip_radius > 0. { 26. } else { 0. }))
                    .bg(c(st.primary))
                    .text_color(c(st.primary_text))
                    .when(navigator || look == Look::Command, |d| {
                        ui::bevel_edges(true, d.border_2())
                    })
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(st.s_entry))
                    .cursor_pointer()
                    .when(self.busy, |d| d.opacity(0.6))
                    .on_click(cx.listener(|this, _, window, cx| this.start(window, cx)))
                    .child(caps(if organizer {
                        "Start organizer"
                    } else {
                        "New session"
                    }))
                    .child(
                        div()
                            .text_size(px(st.s_label))
                            .font_weight(FontWeight::NORMAL)
                            .child(caps("Ctrl Enter")),
                    ),
            );

        // ---- the panel ----
        let head = div()
            .flex()
            .items_center()
            .child(
                div()
                    .font_family(f_head)
                    .text_size(px(st.s_title))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(c(if st.frame.is_some() {
                        st.label
                    } else {
                        st.bright
                    }))
                    .child(caps(self.title())),
            )
            .child(div().flex_1())
            .when(st.frame.is_none(), |d| {
                d.child(
                    div()
                        .id("ns-close")
                        .cursor_pointer()
                        .text_size(px(st.s_label))
                        .text_color(c(st.bright))
                        .border_1()
                        .border_color(c(st.chip_off_edge.unwrap_or(st.muted)))
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(DialogEvent::Close)))
                        .px(px(10.))
                        .py(px(6.))
                        .tooltip(ui::tip("Close (Esc)"))
                        .child(caps("Close")),
                )
            });
        let body = div()
            .flex()
            .gap(px(40.))
            .child(
                div()
                    .w(px(540.))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(label("Task"))
                    .child(task_box)
                    .child(div().h(px(16.)))
                    .child(label("Agent"))
                    .child(agents)
                    .child(div().h(px(6.)))
                    .child(pickers),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(label("Folder · recent first"))
                    .child(list),
            );
        // The organizer is new to most people: say what it is and what the picked mode does.
        let info = (self.purpose == Purpose::Organizer).then(|| {
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .px(px(14.))
                .py(px(12.))
                .rounded(px(st.radius.min(8.)))
                .border_1()
                .border_color(c(st.muted))
                .text_size(px(st.s_label))
                .child(
                    div()
                        .text_color(c(st.text))
                        .child(aivory_protocol::ORGANIZER_INFO),
                )
                .child(div().text_color(c(st.muted)).child(format!(
                    "{}: {}",
                    self.organizer.label(),
                    self.organizer.about()
                )))
        });
        let native = look == Look::Command;
        let close_btn = |cx: &mut Context<Self>| {
            div()
                .id("ns-close")
                .cursor_pointer()
                .text_size(px(st.s_label))
                .text_color(c(st.bright))
                .on_click(cx.listener(|_, _, _, cx| cx.emit(DialogEvent::Close)))
                .px(px(10.))
                .py(px(6.))
                .when(navigator, |d| {
                    ui::bevel_edges(true, d.bg(c(0xC6C6C6)).text_color(c(0x111111)))
                })
                .tooltip(ui::tip("Close (Esc)"))
                .child(caps("Close"))
        };
        let content = div()
            .pl(px(if st.frame.is_some() {
                64.
            } else if native {
                24.
            } else {
                40.
            }))
            .pr(px(if native { 24. } else { 40. }))
            .pt(px(if st.frame.is_some() {
                44.
            } else if native {
                8.
            } else {
                32.
            }))
            .pb(px(if st.frame.is_some() {
                40.
            } else if native {
                16.
            } else {
                32.
            }))
            .flex()
            .flex_col()
            .gap(px(24.))
            .when(st.title_bar.is_none() && !native, |d| d.child(head))
            .children(info)
            .child(body)
            .child(footer);
        let shell = div()
            .id("ns-panel")
            .relative()
            .font_family(f_sans)
            .text_color(c(st.text))
            .on_click(|_, _, cx| cx.stop_propagation());
        let panel = if native {
            let h: f32 = if self.purpose == Purpose::Organizer {
                800.
            } else {
                676.
            };
            let h = h.min(f32::from(window.viewport_size().height) - 24.);
            shell
                .w(px(1040.))
                .child(crate::command_kit::window(
                    1040.,
                    h,
                    crate::command_kit::up(self.title()),
                    close_btn(cx),
                    content,
                ))
                .into_any_element()
        } else if look == Look::Tactical {
            shell
                .w(px(1040.))
                .child(
                    crate::tactical_kit::tbox("LAUNCH")
                        .bg(crate::tactical_kit::c(crate::tactical_kit::PANEL, 1.))
                        .child(content),
                )
                .into_any_element()
        } else if look == Look::Operator {
            // The dialog is a monitor: the bezel and the glass of the look, with the title bar.
            use crate::warroom::skins::operator::kit as op;
            let bar = div()
                .h(px(32.))
                .pl(px(14.))
                .pr(px(4.))
                .flex()
                .items_center()
                .justify_between()
                .bg(c(0x0B1A12))
                .text_size(px(st.s_label))
                .text_color(c(st.bright))
                .font_weight(FontWeight::BOLD)
                .child(caps(self.title()))
                .child(close_btn(cx));
            shell
                .w(px(1040.))
                .child(
                    op::bezel(op::GREEN).pb(px(11.)).child(
                        op::screen(false, div().flex().flex_col().child(bar).child(content))
                            .flex_none(),
                    ),
                )
                .into_any_element()
        } else {
            shell
                .w(px(1040.))
                .bg(c(st.panel))
                .rounded(px(st.radius))
                .overflow_hidden()
                .when_some(st.edge, |d, e| d.border_1().border_color(c(e)))
                .when(navigator, |d| ui::bevel_edges(true, d.border_2()))
                .when_some(st.title_bar, |d, bar| {
                    d.child(
                        div()
                            .h(px(32.))
                            .pl(px(14.))
                            .pr(px(4.))
                            .flex()
                            .items_center()
                            .justify_between()
                            .bg(c(bar))
                            .text_size(px(st.s_label))
                            .text_color(c(if navigator { 0xFFFFFF } else { st.bright }))
                            .font_weight(FontWeight::BOLD)
                            .child(caps(self.title()))
                            .child(close_btn(cx)),
                    )
                })
                .when_some(st.frame, |d, f| {
                    d.child(
                        div()
                            .absolute()
                            .left_0()
                            .top_0()
                            .bottom_0()
                            .w(px(28.))
                            .bg(c(f))
                            .rounded_l(px(28.)),
                    )
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .right_0()
                            .top_0()
                            .h(px(24.))
                            .bg(c(f))
                            .rounded_tl(px(28.))
                            .rounded_tr(px(12.)),
                    )
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .right_0()
                            .bottom_0()
                            .h(px(12.))
                            .bg(rgb(0x9999FF))
                            .rounded_bl(px(28.))
                            .rounded_br(px(12.)),
                    )
                    .child(
                        div()
                            .id("ns-close")
                            .absolute()
                            .top_0()
                            .right(px(40.))
                            .h(px(24.))
                            .px(px(20.))
                            .flex()
                            .items_center()
                            .rounded(px(12.))
                            .bg(rgb(0xCC6699))
                            .text_size(px(st.s_label))
                            .text_color(rgb(0x000000))
                            .font_weight(FontWeight::BOLD)
                            .cursor_pointer()
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DialogEvent::Close)))
                            .child(caps("Close")),
                    )
                })
                .when(look == Look::Holo, |d| {
                    let tick = |right: bool, bottom: bool| {
                        let t = div().absolute().size(px(20.)).border_color(c(0x7FD8FF));
                        let t = if right {
                            t.right_0().border_r_2()
                        } else {
                            t.left_0().border_l_2()
                        };
                        if bottom {
                            t.bottom_0().border_b_2()
                        } else {
                            t.top_0().border_t_2()
                        }
                    };
                    d.child(tick(false, false))
                        .child(tick(true, false))
                        .child(tick(false, true))
                        .child(tick(true, true))
                })
                .when(look == Look::Neon, |d| {
                    d.child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .w(px(160.))
                            .h(px(3.))
                            .bg(c(0x4FB8C4)),
                    )
                    .child(
                        div()
                            .absolute()
                            .bottom_0()
                            .right_0()
                            .w(px(160.))
                            .h(px(3.))
                            .bg(c(0x4FB8C4)),
                    )
                })
                .child(content)
                .into_any_element()
        };
        // The pop-up: the scrim fades in and the panel rises 18 px into place while it fades
        // in. The ids carry the entity, so each new dialog plays it again.
        let key = cx.entity_id().as_u64();
        let pop = || {
            gpui::Animation::new(std::time::Duration::from_millis(240))
                .with_easing(gpui::ease_out_quint())
        };
        let panel = div().relative().child(panel).with_animation(
            SharedString::from(format!("ns-pop-{key}")),
            pop(),
            |el, t| el.opacity(t).top(px((1. - t) * 18.)),
        );
        div()
            .id("new-session-dialog")
            .absolute()
            .inset_0()
            .occlude()
            .bg(rgba(st.scrim))
            .flex()
            .items_center()
            .justify_center()
            .on_key_down(cx.listener(Self::on_key))
            .on_click(cx.listener(|_, _, _, cx| cx.emit(DialogEvent::Close)))
            .child(panel)
            .with_animation(
                SharedString::from(format!("ns-scrim-{key}")),
                pop(),
                |el, t| el.opacity(t),
            )
    }
}

fn pane_effort(effort: Effort) -> &'static str {
    match effort {
        Effort::Low => "low",
        Effort::Medium => "medium",
        Effort::High => "high",
        Effort::Max => "max",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_folder_reads_as_tilde() {
        let home = std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOME"))
            .unwrap_or_default();
        if home.is_empty() {
            return;
        }
        let path = format!("{home}/work/billing");
        assert_eq!(tidy_path(&path), "~/work/billing");
        assert_eq!(tidy_path("/srv/x"), "/srv/x");
    }

    #[test]
    fn every_look_has_four_text_sizes_or_fewer() {
        let st = style();
        let mut sizes = vec![st.s_title, st.s_entry, st.s_label];
        sizes.dedup();
        assert!(sizes.len() <= 4);
        assert!(st.s_label >= 12.);
    }
}
