//! All sessions in one list, over any screen of any look (Ctrl K, or L outside a text field).
//! Search, a filter per state, and every control that a session has. A look whose own list has
//! no room for all sessions opens it too.

use aivory_protocol::{Pane, SessionState};
use gpui::prelude::*;
use gpui::{
    App, Context, Div, Entity, EventEmitter, Global, ScrollHandle, SharedString, Stateful,
    Subscription, Window, div, px,
};
use gpui_base::input::{InputEvent, InputState};

use crate::model::Model;
use crate::overlay_style as os;
use crate::ui;

/// What the list shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum View {
    #[default]
    Sessions,
    /// The computers of the user (`computers.rs`).
    Computers,
    /// The commands on other computers (`computers.rs`).
    Jobs,
}

/// A look asks the shell to open the list.
#[derive(Default)]
pub struct Request(pub Option<View>);

impl Global for Request {}

/// Open the list at the next frame. For "+N more" lines of the looks.
pub fn open(cx: &mut App) {
    open_view(View::Sessions, cx);
}

/// Open the list at the next frame, on one of its parts.
pub fn open_view(view: View, cx: &mut App) {
    cx.set_global(Request(Some(view)));
    cx.refresh_windows();
}

/// The "+N more" line of a look: a click opens the list.
pub fn more(id: &'static str, line: Div) -> Stateful<Div> {
    line.id(id)
        .cursor_pointer()
        .hover(|s| s.underline())
        .tooltip(ui::tip("All sessions (Ctrl K)"))
        .on_click(|_, _, cx| open(cx))
}

pub enum RosterEvent {
    Open(String),
    /// Open the settings of the paired computers.
    Machines,
    Close,
}

pub struct Roster {
    pub(crate) model: Entity<Model>,
    pub(crate) view: View,
    /// The command for a new job.
    pub(crate) command: Entity<InputState>,
    /// The project, the computer (`None`: automatic) of a new job.
    pub(crate) folder: Option<String>,
    pub(crate) node: Option<String>,
    pub(crate) job: Option<String>,
    pub(crate) peer: Option<String>,
    /// The end of the log: job id, text.
    pub(crate) log: (String, String),
    pub(crate) log_done: bool,
    pub(crate) error: Option<String>,
    pub(crate) look_task: Option<gpui::Task<()>>,
    input: Entity<InputState>,
    filter: Option<SessionState>,
    /// Show the parked and the finished sessions too. A search or a filter shows them anyway.
    all: bool,
    selected: Option<String>,
    pub(crate) scroll: ScrollHandle,
    _events: Subscription,
    _command: Subscription,
    _model: Subscription,
}

impl EventEmitter<RosterEvent> for Roster {}

/// Waiting first (the longest wait on top), then errors, then the rest, newest first.
fn order(p: &Pane) -> (u8, i64) {
    match p.state {
        SessionState::NeedsYou => (0, p.since),
        SessionState::Error => (1, -p.since),
        SessionState::Working => (2, -p.since),
        SessionState::Idle => (3, -p.since),
        SessionState::Parked => (4, -p.since),
        SessionState::Done => (5, -p.since),
    }
}

/// The sessions that match, and how many parked and finished ones are folded away.
fn pick<'a>(
    sessions: &'a [Pane],
    query: &str,
    filter: Option<SessionState>,
    all: bool,
) -> (Vec<&'a Pane>, usize) {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let mut found: Vec<&Pane> = sessions
        .iter()
        .filter(|p| filter.is_none_or(|f| p.state == f))
        .filter(|p| {
            let hay = format!(
                "{} {} {} {} {} {}",
                p.title,
                p.codebase,
                p.part,
                p.provider,
                p.model,
                p.machine.as_deref().unwrap_or_default()
            )
            .to_lowercase();
            words.iter().all(|w| hay.contains(w.as_str()))
        })
        .collect();
    found.sort_by_key(|p| order(p));
    if all || filter.is_some() || !words.is_empty() {
        return (found, 0);
    }
    let live = found.iter().filter(|p| p.state.is_live()).count();
    let folded = found.len() - live;
    found.truncate(live);
    (found, folded)
}

/// `needs you 6 min`: the state and how long it lasts.
fn age(p: &Pane, now: i64) -> String {
    let minutes = p.minutes(now);
    let time = match minutes {
        0..=89 => format!("{minutes} min"),
        90..=2879 => format!("{} h", minutes / 60),
        _ => format!("{} d", minutes / 1440),
    };
    format!("{} {time}", p.state.label())
}

impl Roster {
    pub fn new(
        model: Entity<Model>,
        view: View,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Search sessions, repos, parts, agents")
        });
        input.update(cx, |s, cx| s.focus(window, cx));
        let events = cx.subscribe(&input, |this, _, event: &InputEvent, cx| match event {
            InputEvent::PressEnter { .. } if this.view == View::Sessions => {
                this.open_selected(cx);
            }
            InputEvent::Change => {
                this.selected = None;
                cx.notify();
            }
            _ => {}
        });
        let command = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("A command for another computer, for example cargo test")
        });
        let commands = cx.subscribe_in(
            &command,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.run(window, cx);
                }
            },
        );
        let mut this = Self {
            _model: cx.observe(&model, |_, _, cx| cx.notify()),
            model,
            view: View::Sessions,
            command,
            folder: None,
            node: None,
            job: None,
            peer: None,
            log: Default::default(),
            log_done: false,
            error: None,
            look_task: None,
            _command: commands,
            input,
            filter: None,
            all: false,
            selected: None,
            scroll: ScrollHandle::new(),
            _events: events,
        };
        if view != View::Sessions {
            this.show(view, window, cx);
        }
        this
    }

    /// Show one part of the list.
    pub(crate) fn show(&mut self, view: View, window: &mut Window, cx: &mut Context<Self>) {
        self.view = view;
        self.error = None;
        let field = if view == View::Jobs {
            &self.command
        } else {
            &self.input
        };
        field.update(cx, |s, cx| s.focus(window, cx));
        if self.look_task.is_none() && view != View::Sessions {
            self.watch(cx);
        }
        cx.notify();
    }

    /// The scroll box of the rows.
    pub(crate) fn list(&self) -> Stateful<Div> {
        div()
            .id("roster-list")
            .flex_1()
            .min_h(px(0.))
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .flex()
            .flex_col()
    }

    /// The ids on screen, in their order.
    fn ids(&self, cx: &App) -> Vec<String> {
        let query = self.input.read(cx).value().to_string();
        let model = self.model.read(cx);
        let sessions = model.war.as_ref().map_or(&[][..], |w| &w.sessions);
        pick(sessions, &query, self.filter, self.all)
            .0
            .iter()
            .map(|p| p.id.clone())
            .collect()
    }

    fn at(&self, ids: &[String]) -> usize {
        self.selected
            .as_ref()
            .and_then(|s| ids.iter().position(|id| id == s))
            .unwrap_or(0)
    }

    /// The arrow keys: the shell passes them, because the search field has the focus.
    pub fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.view != View::Sessions {
            return self.step_fleet(delta, cx);
        }
        let ids = self.ids(cx);
        if ids.is_empty() {
            return;
        }
        let at = self
            .at(&ids)
            .saturating_add_signed(delta)
            .min(ids.len() - 1);
        self.selected = Some(ids[at].clone());
        self.scroll.scroll_to_item(at);
        cx.notify();
    }

    fn open_selected(&mut self, cx: &mut Context<Self>) {
        let ids = self.ids(cx);
        if let Some(id) = ids.get(self.at(&ids)) {
            cx.emit(RosterEvent::Open(id.clone()));
        }
    }

    fn filters(&self, sessions: &[Pane], cx: &mut Context<Self>) -> impl IntoElement {
        let mut row = div().flex_none().flex().flex_wrap().gap(px(6.));
        let states = std::iter::once(None).chain(SessionState::ALL.into_iter().map(Some));
        for state in states {
            let n = sessions
                .iter()
                .filter(|p| state.is_none_or(|s| p.state == s))
                .count();
            if n == 0 && state.is_some() && state != self.filter {
                continue;
            }
            let name = state.map_or("all", SessionState::label);
            row = row.child(
                os::chip(
                    div()
                        .id(SharedString::from(format!("roster-f-{name}")))
                        .min_h(ui::sw(26.))
                        .px(px(10.))
                        .flex()
                        .items_center()
                        .cursor_pointer(),
                    self.filter == state,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.filter = state;
                    this.selected = None;
                    cx.notify();
                }))
                .child(SharedString::from(os::caps_text(&format!("{name} {n}")))),
            );
        }
        row
    }
}

impl Render for Roster {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let st = os::style();
        let query = self.input.read(cx).value().to_string();
        let (sessions, now) = {
            let model = self.model.read(cx);
            match &model.war {
                Some(war) => (war.sessions.clone(), war.now),
                None => (Vec::new(), 0),
            }
        };
        let (shown, folded) = pick(&sessions, &query, self.filter, self.all);
        let ids: Vec<String> = shown.iter().map(|p| p.id.clone()).collect();
        let at = self.at(&ids);
        let mut list = self.list();
        for (i, p) in shown.iter().enumerate() {
            let id = p.id.clone();
            let mut meta = format!("{} / {} · {} {}", p.codebase, p.part, p.provider, p.model);
            if let Some(machine) = &p.machine {
                meta.push_str(&format!(" · {machine}"));
            }
            list = list.child(
                os::menu_row(
                    div()
                        .id(SharedString::from(format!("roster-{id}")))
                        .flex_none()
                        .px(px(12.))
                        .py(px(6.))
                        .flex()
                        .items_center()
                        .gap(px(12.))
                        .cursor_pointer(),
                    i == at,
                )
                .when(i == at, |d| {
                    d.bg(os::color(st.sel_bg))
                        .text_color(os::color(st.sel_text))
                })
                // One click picks the session, so its controls show; two clicks open it.
                .on_click(cx.listener(move |this, e: &gpui::ClickEvent, _, cx| {
                    if e.click_count() > 1 {
                        cx.emit(RosterEvent::Open(id.clone()));
                    } else {
                        this.selected = Some(id.clone());
                        cx.notify();
                    }
                }))
                .child(ui::state_dot(p.state, 9.))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .flex()
                        .flex_col()
                        .child(div().truncate().child(p.title.clone()))
                        .child(
                            div()
                                .truncate()
                                .text_size(ui::ts(crate::theme::T_CAPTION))
                                .opacity(0.7)
                                .child(meta),
                        ),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(ui::ts(crate::theme::T_CAPTION))
                        .opacity(0.85)
                        .child(SharedString::from(os::caps_text(&age(p, now)))),
                ),
            );
        }
        if shown.is_empty() {
            list = list.child(
                div()
                    .p(px(12.))
                    .text_color(os::color(st.muted))
                    .child("No session matches."),
            );
        }
        if folded > 0 || (self.all && query.trim().is_empty() && self.filter.is_none()) {
            let text = if self.all {
                "Hide the parked and finished sessions".to_string()
            } else {
                format!("{folded} parked and finished")
            };
            list = list.child(
                os::menu_row(
                    div()
                        .id("roster-fold")
                        .flex_none()
                        .px(px(12.))
                        .py(px(8.))
                        .cursor_pointer(),
                    false,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.all = !this.all;
                    cx.notify();
                }))
                .child(text),
            );
        }
        let button = |id: String, label: &str, primary: bool| {
            os::button(
                div()
                    .id(SharedString::from(id))
                    .min_h(ui::sw(30.))
                    .px(px(14.))
                    .flex()
                    .items_center()
                    .cursor_pointer(),
                primary,
            )
            .child(SharedString::from(os::caps_text(label)))
        };
        let mut foot = div()
            .flex_none()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.));
        if let Some(p) = shown.get(at) {
            foot = foot
                .child(
                    button("roster-open".into(), "Open  ↵", true)
                        .on_click(cx.listener(|this, _, _, cx| this.open_selected(cx))),
                )
                .children(crate::actions::key_buttons(
                    &self.model,
                    p,
                    "roster",
                    cx,
                    |id, label| button(id, label, false),
                ));
        }
        let vp = window.viewport_size();
        let (w, h) = (f32::from(vp.width), f32::from(vp.height));
        let factor = ui::factor().max(1.);
        let tabs = self.tabs(cx);
        let search = os::field_box(
            div()
                .flex_none()
                .min_h(ui::sw(40.))
                .px(px(12.))
                .flex()
                .items_center(),
        )
        .child(self.input.clone());
        let parts: Vec<gpui::AnyElement> = match self.view {
            View::Sessions => vec![
                search.into_any_element(),
                self.filters(&sessions, cx).into_any_element(),
                list.into_any_element(),
                foot.into_any_element(),
            ],
            View::Computers => {
                let (list, foot) = self.computers(cx);
                vec![list.into_any_element(), foot.into_any_element()]
            }
            View::Jobs => {
                let (start, list, foot) = self.jobs(cx);
                vec![
                    start.into_any_element(),
                    list.into_any_element(),
                    foot.into_any_element(),
                ]
            }
        };
        div()
            .absolute()
            .size_full()
            .top_0()
            .left_0()
            .flex()
            .justify_center()
            .items_center()
            // The scrim has an alpha byte always; `color` would read black as blue.
            .bg(gpui::rgba(st.scrim))
            .child(
                os::menu_frame()
                    .id("roster")
                    .occlude()
                    .w(px((760. * factor).min(w - 32.)))
                    .h(px((640. * factor).min(h - 64.)))
                    .p(px(16.))
                    .gap(px(12.))
                    .text_size(ui::ts(crate::theme::T_BODY))
                    .on_mouse_down_out(cx.listener(|_, _, _, cx| cx.emit(RosterEvent::Close)))
                    .children(tabs)
                    .children(parts),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aivory_protocol::demo::Demo;

    /// The demo sessions, copied until there are `n`.
    fn sessions(n: usize) -> Vec<Pane> {
        let seed = Demo::new().war_room.sessions;
        (0..n)
            .map(|i| {
                let mut p = seed[i % seed.len()].clone();
                p.id = format!("{}-{i}", p.id);
                p
            })
            .collect()
    }

    #[test]
    fn every_session_is_in_the_list_at_any_count() {
        for n in [0, 1, 6, 30, 200] {
            let all = sessions(n);
            let (shown, folded) = pick(&all, "", None, false);
            assert_eq!(shown.len() + folded, n);
            assert!(shown.iter().all(|p| p.state.is_live()));
            assert_eq!(pick(&all, "", None, true).0.len(), n);
        }
    }

    #[test]
    fn the_longest_wait_is_on_top() {
        let all = sessions(30);
        let (shown, _) = pick(&all, "", None, true);
        assert!(shown.windows(2).all(|w| order(w[0]) <= order(w[1])));
        let waits: Vec<_> = shown
            .iter()
            .take_while(|p| p.state == SessionState::NeedsYou)
            .collect();
        assert!(waits.len() > 1);
        assert!(waits.windows(2).all(|w| w[0].since <= w[1].since));
    }

    #[test]
    fn a_search_and_a_filter_show_the_folded_sessions() {
        let all = sessions(30);
        let (done, folded) = pick(&all, "", Some(SessionState::Done), false);
        assert!(!done.is_empty() && folded == 0);
        let word = done[0].title.split_whitespace().next().unwrap();
        assert!(
            pick(&all, word, None, false)
                .0
                .iter()
                .any(|p| p.id == done[0].id)
        );
        assert!(pick(&all, "no-such-word-at-all", None, false).0.is_empty());
    }
}
