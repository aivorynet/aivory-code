//! The Holo Focus screen: one session with its code. A title with readouts on top, then two
//! glass panels. The left panel is what you act on: the session menu, the chat, the open ask
//! and the field. The right panel holds the details: the diff, the files, the tests. Every
//! control goes through `act`. It follows the structure of the Bridge Focus screen.

use std::time::Instant;

use crate::fleet::Place as _;
use crate::ui;
use aivory_protocol::Pane;
use aivory_protocol::rpc::{SessionRef, method};
use aivory_protocol::session::{DiffFile, DiffLineKind, SessionDiff};
use gpui::prelude::*;
use gpui::{
    AnyElement, Context, Div, Entity, EventEmitter, Focusable, ScrollHandle, SharedString,
    Subscription, Window, div, px, rgb,
};
use gpui_base::input::{InputEvent, InputState};

use crate::actions::{Action, act};
use crate::compose::{self, Tools};
use crate::compose_controls::{ControlStyle, Controls};
use crate::console::display;
use crate::holo_kit::*;
use crate::media::{self, MediaStyle};
use crate::model::Model;
use crate::session_console::{ConsoleEvent, ConsoleLook, SessionConsole};
use crate::theme::PaneTheme;
use crate::warroom::bridge_data::{provider_name, test_lines, tests_of, turn_of, wait_text};

/// How old a diff gets before the view asks again.
const TTL: std::time::Duration = std::time::Duration::from_secs(8);
/// How long the charts take to grow in.
const GROW_MS: f32 = 700.;
/// The chat shows this many items at most.
const CHAT_ITEMS: usize = 120;
/// The diff shows this many lines at most.
const DIFF_LINES: usize = 120;

#[derive(Debug, Clone)]
pub enum HoloFocusEvent {
    /// Show another session.
    Open(String),
    /// Open a file of the session in the code lens.
    OpenFile { session: String, path: String },
}

impl EventEmitter<HoloFocusEvent> for HoloFocus {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Diff,
    Files,
    Tests,
    Console,
}

pub struct HoloFocus {
    model: Entity<Model>,
    id: String,
    input: Entity<InputState>,
    controls: Controls,
    tools: Tools,
    console: Entity<SessionConsole>,
    diff: Option<(Option<SessionDiff>, Instant)>,
    busy: bool,
    side: Side,
    /// Narrow window: the chat tab is on. Else the details tabs show.
    chat_tab: bool,
    /// The path of the file that the diff shows. The first file when `None`.
    file: Option<String>,
    scroll: ScrollHandle,
    /// The session and item count that the chat was last scrolled to the end for.
    scrolled: String,
    snap: u8,
    opened: Instant,
    _subs: Vec<Subscription>,
}

impl HoloFocus {
    pub fn new(
        model: Entity<Model>,
        id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let observe = cx.observe(&model, |_, _, cx| cx.notify());
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(""));
        let events = cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.send(window, cx);
            }
        });
        crate::complete::attach(
            &input,
            model.clone(),
            {
                let weak = cx.entity().downgrade();
                move |cx| weak.upgrade().map(|v| v.read(cx).id.clone())
            },
            |_| (None, None),
            cx,
        );
        let console = cx.new(|cx| SessionConsole::new(model.clone(), id.clone(), cx));
        console.update(cx, |c, _| c.set_look(console_look()));
        let opened = cx.subscribe(&console, |_, _, e: &ConsoleEvent, cx| {
            let ConsoleEvent::OpenFile { session, path } = e;
            cx.emit(HoloFocusEvent::OpenFile {
                session: session.clone(),
                path: path.clone(),
            });
        });
        let _ = crate::session_console::take_want_code(&id);
        Self {
            model,
            id,
            input,
            console,
            controls: Controls::default(),
            tools: Tools::default(),
            diff: None,
            busy: false,
            side: Side::Diff,
            chat_tab: true,
            file: None,
            scroll: ScrollHandle::new(),
            scrolled: String::new(),
            snap: 0,
            opened: Instant::now(),
            _subs: vec![observe, events, opened],
        }
    }

    #[allow(dead_code)]
    pub fn session(&self) -> &str {
        &self.id
    }

    /// Show another session: the data resets and the charts grow in again.
    pub fn show(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.id != id {
            self.id = id.to_string();
            self.console.update(cx, |c, cx| c.show(id, cx));
            if crate::session_console::take_want_code(id) {
                self.side = Side::Diff;
            }
            self.diff = None;
            self.file = None;
            self.controls = Controls::default();
            self.tools = Tools::default();
            self.scrolled.clear();
            self.opened = Instant::now();
            cx.notify();
        }
    }

    fn pane(&self, cx: &gpui::App) -> Option<Pane> {
        self.model
            .read(cx)
            .war
            .as_ref()
            .and_then(|w| w.session(&self.id))
            .cloned()
    }

    /// Send the field: an answer to the open ask, else a message to the agent.
    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self.input.read(cx).value().trim().to_string();
        let Some(pane) = self.pane(cx) else {
            return;
        };
        let images = self.tools.images();
        let text = self.tools.message(&typed, None);
        if text.trim().is_empty() && images.is_empty() {
            return;
        }
        let action = match &pane.ask {
            Some(ask) => Action::Answer {
                id: pane.id.clone(),
                ask: ask.id.clone(),
                option: None,
                text: Some(self.tools.answer(text)),
            },
            _ => {
                let prefs = self.controls.current(&pane);
                crate::compose_controls::submit(&self.model, &pane, text, images, prefs, cx);
                self.tools.sent();
                self.input.update(cx, |s, cx| s.clean(window, cx));
                return;
            }
        };
        act(&self.model, action, cx);
        self.tools.sent();
        self.input.update(cx, |s, cx| s.clean(window, cx));
    }

    /// Read the diff again when the last read is old.
    fn ensure(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.diff.as_ref().is_some_and(|(_, t)| t.elapsed() <= TTL) {
            return;
        }
        self.busy = true;
        let id = self.id.clone();
        let task = self
            .model
            .read(cx)
            .call::<method::SessionDiffMethod>(SessionRef { id: id.clone() }, cx);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                if this.id == id {
                    this.diff = Some((result.ok(), Instant::now()));
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

/// A lighter muted tone for chat rows and the composer: readable on the glass.
const SOFT: u32 = 0xB4D8EE;

/// The console in the colors of the glass: no fill, light cyan text.
fn console_look() -> ConsoleLook {
    let theme = PaneTheme {
        bg: 0x00000000,
        top: 0x00000000,
        text: (TXT << 8) | 0xFF,
        dim: (SOFT << 8) | 0xFF,
        accent: (PK << 8) | 0xFF,
        ..PaneTheme::NAVY
    };
    ConsoleLook {
        theme: Some(theme),
        size: 13.,
        pad_x: 4.,
        max_w: None,
    }
}

/// The last tool calls of the session, in mono on a dim glass inset: the content of a side panel
/// that has no diff yet (R3: code looks different from the text).
fn recent_steps(tail: &[aivory_protocol::Line]) -> Div {
    let steps: Vec<display::DLine> = display::steps(tail, 40)
        .into_iter()
        .filter(|d| d.kind == display::DKind::Tool)
        .collect();
    let skip = steps.len().saturating_sub(6);
    let mut inset = div()
        .flex_1()
        .min_h(px(200.))
        .overflow_hidden()
        .flex()
        .flex_col()
        .gap(px(6.))
        .p(px(16.))
        .rounded(px(8.))
        .bg(ink(0x010A18, 0.6))
        .border_1()
        .border_color(ink(PK, 0.22))
        .border_l_2()
        .border_color(ink(PK, 0.5));
    if steps.is_empty() {
        inset = inset
            .child(
                div()
                    .font_family(CODE)
                    .text_size(ui::ts(S_CODE))
                    .text_color(rgb(MUTED))
                    .child("$ no tool call yet"),
            )
            .child(
                div()
                    .font_family(CODE)
                    .text_size(ui::ts(S_CODE))
                    .text_color(ink(MUTED, 0.6))
                    .child("  the next call of the agent shows here"),
            );
    } else {
        for d in &steps[skip..] {
            inset = inset.child(
                div()
                    .flex()
                    .gap(px(10.))
                    .font_family(CODE)
                    .text_size(ui::ts(S_CODE))
                    .child(
                        div()
                            .flex_none()
                            .text_color(rgb(PK))
                            .child(d.label.as_deref().unwrap_or("tool").to_lowercase()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .text_color(rgb(PA))
                            .child(d.text.clone()),
                    ),
            );
        }
    }
    div()
        .flex_1()
        .min_h(px(240.))
        .flex()
        .flex_col()
        .gap(px(8.))
        .pt(px(12.))
        .child(th("Latest tool calls"))
        .child(inset)
}

/// The facts of a session that has no edit yet: six glass tiles that fill the detail panel.
fn facts_block(p: &aivory_protocol::Pane, mins: impl std::fmt::Display) -> Div {
    let tile = |label: &str, value: String, accent: u32| {
        div()
            .flex_1()
            .min_w(px(0.))
            .h(px(78.))
            .flex()
            .flex_col()
            .justify_center()
            .gap(px(4.))
            .px(px(16.))
            .rounded(px(10.))
            .border_1()
            .border_color(ink(accent, 0.45))
            .bg(gpui::linear_gradient(
                160.,
                gpui::linear_color_stop(ink(0xBFEFFF, 0.14), 0.),
                gpui::linear_color_stop(ink(0x1A5E92, 0.10), 1.),
            ))
            .shadow(vec![gpui::BoxShadow {
                color: ink(accent, 0.12),
                offset: gpui::point(px(0.), px(0.)),
                blur_radius: px(14.),
                spread_radius: px(0.),
                inset: true,
            }])
            .child(th(label.to_string()))
            .child(
                div()
                    .truncate()
                    .font_family(LABEL)
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_size(ui::ts(S_BIG))
                    .text_color(rgb(PA))
                    .child(value),
            )
    };
    div()
        .flex_none()
        .flex()
        .flex_col()
        .gap(px(10.))
        .pt(px(16.))
        .child(th("This session"))
        .child(
            div()
                .flex()
                .gap(px(10.))
                .child(tile("Provider", p.provider.clone(), PK))
                .child(tile("Project", p.place(), PK)),
        )
        .child(
            div()
                .flex()
                .gap(px(10.))
                .child(tile("Running", format!("{mins:.0} min"), PK))
                .child(tile("Cost", format!("${:.2}", p.cost), OR)),
        )
        .child(
            div()
                .flex()
                .gap(px(10.))
                .child(tile("Agents", format!("{}", p.agents()), PK))
                .child(tile("Context", format!("{}%", p.context_pct), PE)),
        )
}

/// A scroll box that fills the rest of its parent.
fn scroll_box(id: &'static str) -> gpui::Stateful<Div> {
    div()
        .id(id)
        .flex_1()
        .min_h(px(0.))
        .overflow_y_scroll()
        .flex()
        .flex_col()
}

impl Render for HoloFocus {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let art = Art::of(window);
        let vw = f32::from(window.viewport_size().width);
        let vh = f32::from(window.viewport_size().height);
        let narrow = vw < 1100.;
        let Some(p) = self.pane(cx) else {
            return island(
                art,
                Island {
                    stats: Vec::new(),
                    left_title: "Session",
                    left_color: PK,
                    left_tabs: Vec::new(),
                    left: big("This session is gone").into_any_element(),
                    right_title: "Changes".into(),
                    right_tabs: Vec::new(),
                    right: div().into_any_element(),
                },
            );
        };
        self.ensure(cx);
        let now = self.model.read(cx).war.as_ref().map_or(0, |w| w.now);
        let mins = p.minutes(now);
        let waits = p.ask.is_some();
        let grow = ease(self.opened.elapsed(), GROW_MS);
        if grow < 1. {
            window.request_animation_frame();
        }

        // ---- stats -------------------------------------------------------------------------
        let state_word = match p.state {
            aivory_protocol::SessionState::Error => "Error",
            aivory_protocol::SessionState::Working => "Working",
            aivory_protocol::SessionState::Idle => "Idle",
            aivory_protocol::SessionState::NeedsYou => "Waits",
            aivory_protocol::SessionState::Parked => "Parked",
            aivory_protocol::SessionState::Done => "Done",
        };
        let stats = vec![
            ("State".to_string(), state_word.to_string(), state_color(&p)),
            ("Agent".to_string(), provider_name(&p.provider), TXT),
            ("Context".to_string(), format!("{}%", p.context_pct), TXT),
            (
                if waits { "Waits" } else { "In state" }.to_string(),
                wait_text(mins),
                if waits { OR } else { TXT },
            ),
        ];

        // ---- left: the session column and the chat ------------------------------------------
        let mut left_tabs: Vec<AnyElement> = Vec::new();
        let sessions: Vec<(String, String, u32, String)> = self
            .model
            .read(cx)
            .war
            .as_ref()
            .map(|w| {
                order(w)
                    .iter()
                    .map(|s| {
                        let name = if s.title.is_empty() { &s.id } else { &s.title };
                        // A tab shows at most 24 characters; a long title (a whole prompt)
                        // would run out of the panel. The full title shows on hover.
                        let short = if name.chars().count() > 24 {
                            let cut: String = name.chars().take(23).collect();
                            format!("{}…", cut.trim_end())
                        } else {
                            name.clone()
                        };
                        (s.id.clone(), short, state_color(s), name.clone())
                    })
                    .collect()
            })
            .unwrap_or_default();
        // Full names only: as many tabs as the menu holds, the open session always among
        // them, and a "+N" tab for the rest.
        let menu_w = 0.46 * (vw - 2. * MARGIN - GAP) - 2. * PAD;
        let width_of = |name: &str| name.chars().count() as f32 * 8.5 + 28.;
        let mut shown: Vec<usize> = Vec::new();
        let mut used = 0.;
        for (k, (_, name, _, _)) in sessions.iter().enumerate() {
            let w = width_of(name);
            if used + w + width_of("+99") > menu_w && !shown.is_empty() {
                break;
            }
            used += w;
            shown.push(k);
        }
        let open_at = sessions.iter().position(|(sid, _, _, _)| *sid == self.id);
        if let Some(at) = open_at
            && !shown.contains(&at)
            && let Some(last) = shown.last_mut()
        {
            *last = at;
        }
        for &k in &shown {
            let (sid, name, c, full) = &sessions[k];
            let sid = sid.clone();
            left_tabs.push(
                tab(format!("lf-s-{k}"), name, *c, *sid == self.id)
                    .tooltip(ui::tip(full.clone()))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(HoloFocusEvent::Open(sid.clone()));
                    }))
                    .into_any_element(),
            );
        }
        let more = sessions.len().saturating_sub(shown.len());
        if more > 0 {
            left_tabs.push(
                tab("lf-s-more", &format!("+{more}"), PK, false)
                    .on_click(|_, _, cx| crate::roster::open(cx))
                    .into_any_element(),
            );
        }

        let lines = p.tail.clone();
        let shown = display::last(&lines, CHAT_ITEMS);
        let key = format!("{}:{}", p.id, shown.len());
        if self.scrolled != key {
            self.scroll.scroll_to_bottom();
            if self.opened.elapsed() > std::time::Duration::from_millis(1200) {
                self.scrolled = key;
                self.snap = 4;
            }
            window.request_animation_frame();
        } else if self.snap > 0 {
            self.snap -= 1;
            crate::ui::snap_rows(&self.scroll);
            window.request_animation_frame();
        }
        let mut chat = scroll_box("lf-chat")
            .min_h(px(96.))
            .track_scroll(&self.scroll)
            .gap(px(2.))
            .pr(px(16.))
            .pb(px(34.));
        if shown.is_empty() {
            chat = chat.child(th("No rows yet"));
        }
        let media_style = MediaStyle {
            card: ink(PK, 0.08).into(),
            text: gpui::rgb(TXT),
            muted: gpui::rgb(SOFT),
            radius: 8.,
        };
        for (n, d) in shown.iter().enumerate() {
            if d.kind == display::DKind::Meta {
                let found = lines
                    .iter()
                    .rev()
                    .find(|l| l.media.is_some() && l.text.trim_end() == d.text);
                if let Some(m) = found.and_then(|l| l.media.as_ref()) {
                    chat = chat.child(
                        div()
                            .flex_none()
                            .pl(px(84.))
                            .py(px(4.))
                            .child(media::preview(m, ("lf-media", n), media_style)),
                    );
                }
                continue;
            }
            chat = chat.children(display_rows(std::slice::from_ref(d)));
        }

        let mut meta = provider_name(&p.provider);
        if !p.model.is_empty() {
            meta.push_str(&format!(" · {}", p.model));
        }
        meta.push_str(&format!(" · {}", p.place()));
        if let Some(t) = turn_of(&p) {
            meta.push_str(&format!(" · turn {t:02}"));
        }

        let keys = crate::actions::key_buttons(&self.model, &p, "lf-key", cx, |id, label| {
            pill(id, GY, label)
        });
        let head = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(8.))
            .child(th(meta).flex_1().min_w(px(120.)))
            .children(keys);

        let ask_card = p.ask.as_ref().map(|ask| {
            let mut buttons = div().flex().flex_wrap().gap(px(8.));
            if p.controlled {
                let n = ask.options.len();
                for (k, option) in ask.options.iter().enumerate() {
                    let (sid, aid, opt) = (p.id.clone(), ask.id.clone(), option.clone());
                    buttons = buttons.child(
                        pill(
                            format!("lf-answer-{k}"),
                            option_color(k, n),
                            &option_text(k, option),
                        )
                        .px(px(18.))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            act(
                                &this.model,
                                Action::Answer {
                                    id: sid.clone(),
                                    ask: aid.clone(),
                                    option: Some(opt.clone()),
                                    text: None,
                                },
                                cx,
                            );
                        })),
                    );
                }
            } else {
                buttons = buttons.child(th("Answer it in its terminal"));
            }
            div()
                .id("lf-ask")
                .flex_none()
                .max_h(px((vh * 0.22).clamp(96., 300.)))
                .overflow_y_scroll()
                .border_1()
                .border_color(ink(OR, 0.45))
                .bg(ink(OR, 0.08))
                .p(px(20.))
                .flex()
                .flex_col()
                .gap(px(14.))
                .child(
                    div()
                        .font_family(CODE)
                        .text_size(ui::ts(S_BODY))
                        .line_height(ui::ts(24.))
                        .text_color(rgb(WARM))
                        .child(ask.text.clone()),
                )
                .child(buttons)
        });

        let palette = compose::Palette {
            text: TXT << 8 | 0xFF,
            dim: SOFT << 8 | 0xFF,
            line: PK << 8 | 0x66,
            chip_bg: PK << 8 | 0x14,
            hover: PK << 8 | 0x33,
            fail: RD << 8 | 0xFF,
            ok: PK << 8 | 0xFF,
        };
        let chips = compose::chips(&self.tools, "lf", palette, |i| {
            Box::new(cx.listener(move |this, _, _, cx| {
                this.tools.remove(i);
                cx.notify();
            }))
        });
        // The input is one piece of see-through glass: a translucent gradient over the rings,
        // a bright top and left edge, an inner glow and a cyan bloom on focus. Attach and Send
        // are glass pills inside it.
        let glass_pill = |id: &'static str, label: &str, hot: bool| {
            div()
                .id(id)
                .flex_none()
                .h(px(34.))
                .px(px(16.))
                .flex()
                .items_center()
                .rounded_full()
                .border_1()
                .border_color(if hot { ink(PK, 0.9) } else { ink(PA, 0.4) })
                .bg(ink(PK, if hot { 0.30 } else { 0.10 }))
                .font_family(LABEL)
                .font_weight(gpui::FontWeight::BOLD)
                .text_size(ui::ts(S_SMALL))
                .text_color(rgb(if hot { 0xFFFFFF } else { PA }))
                .cursor_pointer()
                .hover(|s| s.bg(ink(PK, 0.4)))
                .child(label.to_uppercase())
        };
        let typing = self.input.focus_handle(cx).is_focused(window);
        let field = div()
            .relative()
            .flex_none()
            .min_h(px(54.))
            .flex()
            .items_center()
            .gap(px(8.))
            .pl(px(20.))
            .pr(px(10.))
            .rounded(px(12.))
            .border_1()
            .border_color(if typing { ink(PK, 1.0) } else { ink(PA, 0.7) })
            .bg(gpui::linear_gradient(
                160.,
                gpui::linear_color_stop(ink(0xBFEFFF, if typing { 0.24 } else { 0.17 }), 0.),
                gpui::linear_color_stop(ink(0x0A2846, 0.55), 1.),
            ))
            .shadow(vec![
                gpui::BoxShadow {
                    color: ink(PK, if typing { 0.6 } else { 0.22 }),
                    offset: gpui::point(px(0.), px(0.)),
                    blur_radius: px(if typing { 26. } else { 14. }),
                    spread_radius: px(if typing { 2. } else { 0. }),
                    inset: false,
                },
                gpui::BoxShadow {
                    color: ink(0xFFFFFF, 0.16),
                    offset: gpui::point(px(0.), px(0.)),
                    blur_radius: px(18.),
                    spread_radius: px(0.),
                    inset: true,
                },
            ])
            .font_family(BODY)
            .text_size(ui::ts(S_BODY))
            .text_color(rgb(TXT))
            // The light edge: a bright hairline along the top and one along the left.
            .child(
                div()
                    .absolute()
                    .top(px(0.))
                    .left(px(14.))
                    .right(px(14.))
                    .h(px(2.))
                    .bg(ink(0xFFFFFF, 0.85)),
            )
            .child(
                div()
                    .absolute()
                    .left(px(0.))
                    .top(px(12.))
                    .bottom(px(12.))
                    .w(px(2.))
                    .bg(ink(0xFFFFFF, 0.6)),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_w(px(80.))
                    .child(self.input.clone())
                    // The placeholder is our own text: bright enough on the glass.
                    .children(self.input.read(cx).value().is_empty().then(|| {
                        div()
                            .absolute()
                            .left(px(12.))
                            .right_0()
                            .top_0()
                            .bottom_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .flex()
                            .items_center()
                            .text_color(rgb(0xDCF2FF))
                            .child("Tell the agent what to do")
                    })),
            )
            .child(
                glass_pill("lf-attach", "Attach", false).on_click(cx.listener(
                    |_, _, window, cx| {
                        compose::attach(|this: &mut Self| Some(&mut this.tools), window, cx)
                    },
                )),
            )
            .child(
                glass_pill("lf-send", "Send", true)
                    .on_click(cx.listener(|this, _, window, cx| this.send(window, cx))),
            );

        self.controls.sync(&p);
        let providers = self.model.read(cx).providers.clone();
        // See-through glass: faint cyan fills, light text, a dark glass menu.
        let style = ControlStyle {
            pill: gpui::rgba(0x4FD8FF14),
            pill_hover: gpui::rgba(0x4FD8FF2E),
            pill_text: rgb(TXT),
            on: gpui::rgba(0x4FD8FF4D),
            on_text: rgb(PA),
            menu: gpui::rgba(0x03172AE6),
            menu_text: rgb(TXT),
            menu_hover: gpui::rgba(0x4FD8FF33),
            font: Some(BODY.into()),
            radius: None,
            text: Some(S_SMALL),
        };
        let composer = div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(8.))
            .pt(px(12.))
            .child(th("Mode and model"))
            .child(self.controls.row(
                "lf-ctl",
                &p,
                &providers,
                &style,
                |this: &mut Self| &mut this.controls,
                cx,
            ))
            .children(chips)
            .child(field);

        let left = div()
            .size_full()
            .flex()
            .flex_col()
            .gap(px(20.))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(
                        div()
                            .truncate()
                            .font_family(BODY)
                            .text_size(ui::ts(S_BIG))
                            .line_height(ui::ts(36.))
                            .text_color(rgb(TXT))
                            .child(p.title.clone()),
                    )
                    .child(head),
            )
            .child(ui::with_thumb(
                chat,
                &self.scroll,
                gpui::rgba(0x4FD8FF8C),
                4.,
            ))
            .children(ask_card)
            .child(composer);
        let left = compose::media_target(left, |this: &mut Self| Some(&mut this.tools), cx);

        // ---- right: the details -------------------------------------------------------------
        let files: Vec<DiffFile> = self
            .diff
            .as_ref()
            .and_then(|(d, _)| d.as_ref())
            .map(|d| d.files.clone())
            .unwrap_or_default();
        let (add, del) = files
            .iter()
            .fold((0, 0), |(a, d), f| (a + f.added, d + f.removed));
        let current: Option<&DiffFile> = self
            .file
            .as_ref()
            .and_then(|path| files.iter().find(|f| &f.path == path))
            .or(files.first());

        let mut right = div().size_full().flex().flex_col().gap(px(16.));
        match self.side {
            Side::Diff => {
                right = right.child(match current {
                    Some(f) => div()
                        .flex_none()
                        .flex()
                        .flex_col()
                        .gap(px(4.))
                        .child(
                            div()
                                .truncate()
                                .font_family(CODE)
                                .text_size(ui::ts(S_CODE))
                                .text_color(rgb(TXT))
                                .child(f.path.clone()),
                        )
                        .child(th(format!(
                            "+{} −{} · file {} of {} · the Files tab picks another",
                            f.added,
                            f.removed,
                            files
                                .iter()
                                .position(|x| x.path == f.path)
                                .map_or(1, |i| i + 1),
                            files.len()
                        ))),
                    None => div().child(th("No edits yet. Edits of this session appear here.")),
                });
                if let Some(f) = current {
                    let mut lines_box = scroll_box("lf-diff").pr(px(8.));
                    let key = format!("diff:{}", f.path);
                    for l in f.lines.iter().take(crate::whole::cap(&key, DIFF_LINES, cx)) {
                        let (mark, c) = match l.kind {
                            DiffLineKind::Added => ('+', PK),
                            DiffLineKind::Removed => ('−', PE),
                            DiffLineKind::Hunk => ('@', MUTED),
                            DiffLineKind::Context => (' ', MUTED),
                        };
                        let text = if l.kind == DiffLineKind::Hunk {
                            l.text.clone()
                        } else {
                            format!("{mark} {}", l.text.trim_end())
                        };
                        lines_box = lines_box.child(
                            div()
                                .flex_none()
                                .truncate()
                                .font_family(CODE)
                                .text_size(ui::ts(S_CODE))
                                .line_height(ui::ts(24.))
                                .text_color(rgb(c))
                                .child(text),
                        );
                    }
                    lines_box = lines_box.children(
                        crate::whole::more(&key, DIFF_LINES, f.lines.len(), cx)
                            .map(|d| d.text_color(rgb(PK))),
                    );
                    right = right.child(lines_box);
                } else {
                    right = right
                        .child(facts_block(&p, mins))
                        .child(recent_steps(&p.tail));
                }
            }
            Side::Files => {
                right = right.child(sec(format!(
                    "Files changed · {} · +{add} −{del}",
                    files.len()
                )));
                let widest = files
                    .iter()
                    .map(|f| f.added.max(f.removed))
                    .max()
                    .unwrap_or(1)
                    .max(1) as f32;
                let mut list = scroll_box("lf-files");
                for (k, f) in files.iter().enumerate() {
                    let path = f.path.clone();
                    let (name, dir) = match f.path.rsplit_once('/') {
                        Some((d, n)) => (n.to_string(), d.to_string()),
                        None => (f.path.clone(), String::new()),
                    };
                    let on = current.is_some_and(|c| c.path == f.path);
                    let w_add = f.added as f32 / widest * 160. * grow;
                    let w_del = f.removed as f32 / widest * 160. * grow;
                    list = list.child(
                        div()
                            .flex_none()
                            .child(
                                row(
                                    format!("lf-f-{k}"),
                                    &format!("{:02}", k + 1),
                                    PK,
                                    &name,
                                    &dir,
                                    &format!("+{} −{}", f.added, f.removed),
                                    MUTED,
                                    on,
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.file = Some(path.clone());
                                        this.side = Side::Diff;
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(
                                div()
                                    .flex()
                                    .gap(px(4.))
                                    .pb(px(6.))
                                    .child(div().h(px(6.)).w(px(w_add)).bg(rgb(PK)))
                                    .child(div().h(px(6.)).w(px(w_del)).bg(rgb(SA))),
                            ),
                    );
                }
                if files.is_empty() {
                    list = list.child(th("No edits yet")).child(recent_steps(&p.tail));
                }
                right = right.child(list);
            }
            Side::Console => {
                right = right.child(
                    div()
                        .flex_1()
                        .min_h(px(0.))
                        .w_full()
                        .child(self.console.clone()),
                );
            }
            Side::Tests => {
                let counts = tests_of(&lines);
                let label = match counts {
                    Some((ok, bad)) => format!("{ok} of {} pass", ok + bad),
                    None => "No run yet".to_string(),
                };
                right = right.child(sec(label));
                if let Some((ok, bad)) = counts {
                    let total = (ok + bad).max(1) as usize;
                    let on = ((ok as usize * 12 / total) as f32 * grow).round() as usize;
                    let mut blocks = div().flex_none().flex().gap(px(4.)).h(px(18.));
                    for k in 0..12 {
                        blocks = blocks.child(div().flex_1().h_full().bg(rgb(if k < on {
                            PE
                        } else if bad > 0 && grow >= 1. {
                            RD
                        } else {
                            RULE
                        })));
                    }
                    right = right.child(blocks);
                    for l in test_lines(&lines, 6) {
                        right = right.child(
                            div()
                                .flex_none()
                                .truncate()
                                .font_family(CODE)
                                .text_size(ui::ts(S_CODE))
                                .line_height(ui::ts(24.))
                                .text_color(rgb(MUTED))
                                .child(l),
                        );
                    }
                }
            }
        }

        let side_tab = |id: &'static str, label: &str, side: Side, cx: &mut Context<Self>| {
            tab(id, label, PE, self.side == side)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.side = side;
                    cx.notify();
                }))
                .into_any_element()
        };
        let sid = p.id.clone();
        let open_path = current.map(|f| f.path.clone());
        let right_tabs = vec![
            side_tab("lf-diff-tab", "Diff", Side::Diff, cx),
            side_tab("lf-files-tab", "Files", Side::Files, cx),
            side_tab("lf-tests-tab", "Tests", Side::Tests, cx),
            side_tab("lf-console-tab", "Console", Side::Console, cx),
            link(SharedString::from("lf-lens"), "Open in Lens ›", PK)
                .ml_auto()
                .on_click(cx.listener(move |_, _, _, cx| {
                    if let Some(path) = &open_path {
                        cx.emit(HoloFocusEvent::OpenFile {
                            session: sid.clone(),
                            path: path.clone(),
                        });
                    }
                }))
                .into_any_element(),
        ];

        let right_title = if files.is_empty() {
            "Changes".to_string()
        } else {
            format!("Changes · {}", files.len())
        };
        let color = if waits { RD } else { PK };
        if narrow {
            // One panel: the chat and the details are tabs of the same column.
            let on_chat = self.chat_tab;
            let mut tabs: Vec<AnyElement> = vec![
                tab("lf-chat-tab", "Chat", PE, on_chat)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.chat_tab = true;
                        cx.notify();
                    }))
                    .into_any_element(),
            ];
            for t in right_tabs {
                tabs.push(t);
            }
            // A click on a details tab also leaves the chat.
            let tabs = tabs
                .into_iter()
                .enumerate()
                .map(|(k, t)| {
                    if k == 0 {
                        t
                    } else {
                        div()
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener(|this, _, _, _| this.chat_tab = false),
                            )
                            .child(t)
                            .into_any_element()
                    }
                })
                .collect();
            return island_with(
                art,
                Island {
                    stats,
                    left_title: "Session",
                    left_color: color,
                    left_tabs: tabs,
                    left: if on_chat {
                        left.into_any_element()
                    } else {
                        right.into_any_element()
                    },
                    right_title,
                    right_tabs: Vec::new(),
                    right: div().into_any_element(),
                },
                true,
            );
        }
        island(
            art,
            Island {
                stats,
                left_title: "Session",
                left_color: color,
                left_tabs,
                left: left.into_any_element(),
                right_title,
                right_tabs,
                right: right.into_any_element(),
            },
        )
    }
}
