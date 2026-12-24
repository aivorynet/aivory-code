//! "While you were away": one card with what happened since the user last looked at the app,
//! and the sessions that a restart of the computer stopped. It closes with one click.

use std::path::PathBuf;

use aivory_protocol::rpc::{SessionRef, method};
use aivory_protocol::{SessionState, UnixMs, WarRoom};
use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, App, Context, Entity, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};

use crate::life::Life;
use crate::model::Model;
use crate::overlay_style as os;
use crate::shell::{Screen, Shell};

/// The card shows after this time without the app.
const AWAY_MS: UnixMs = 4 * 60 * 60 * 1000;
/// Rows per group; the rest is one line.
const ROWS: usize = 5;

type Row = (String, SharedString);

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Away {
    pub since: Option<UnixMs>,
    pub waiting: Vec<Row>,
    /// Stopped by a restart of the computer or the daemon.
    pub interrupted: Vec<Row>,
    pub failed: Vec<Row>,
    pub finished: Vec<Row>,
}

impl Away {
    /// What the user must know. `since`: the user was away from then on (`None`: not long).
    fn of(war: &WarRoom, since: Option<UnixMs>, interrupted: &[String]) -> Self {
        let rows = |keep: &dyn Fn(&aivory_protocol::Pane) -> bool| -> Vec<Row> {
            let mut list: Vec<_> = war.sessions.iter().filter(|s| keep(s)).collect();
            list.sort_by_key(|s| s.since);
            list.into_iter()
                .map(|s| (s.id.clone(), s.title.clone().into()))
                .collect()
        };
        let stopped = |id: &String| interrupted.contains(id);
        Self {
            since,
            interrupted: rows(&|s| stopped(&s.id)),
            waiting: rows(&|s| {
                since.is_some() && s.state == SessionState::NeedsYou && !stopped(&s.id)
            }),
            failed: rows(&|s| {
                since.is_some_and(|t| s.since >= t)
                    && s.state == SessionState::Error
                    && !stopped(&s.id)
            }),
            finished: rows(&|s| {
                since.is_some_and(|t| s.since >= t)
                    && matches!(s.state, SessionState::Done | SessionState::Idle)
                    && !stopped(&s.id)
            }),
        }
    }

    fn is_empty(&self) -> bool {
        [
            &self.waiting,
            &self.interrupted,
            &self.failed,
            &self.finished,
        ]
        .iter()
        .all(|g| g.is_empty())
    }
}

fn file() -> PathBuf {
    crate::compose::cache_base().join("last-seen")
}

/// The user saw the app until now.
pub fn seen(real: bool) {
    if real {
        let _ = std::fs::write(file(), chrono::Utc::now().timestamp_millis().to_string());
    }
}

/// The time that the user was last here, when that is long ago.
fn away_since() -> Option<UnixMs> {
    let at: UnixMs = std::fs::read_to_string(file()).ok()?.trim().parse().ok()?;
    (chrono::Utc::now().timestamp_millis() - at >= AWAY_MS).then_some(at)
}

/// The window came to the front or left it.
pub fn activation(active: bool, cx: &mut App) {
    if !cx.global::<Life>().real() {
        return;
    }
    if !active {
        seen(true);
    } else if cx.global::<Life>().checked_away() {
        check(away_since(), cx);
    }
}

/// The first data after the window opened.
pub fn first_view(cx: &mut App) {
    if cx.global_mut::<Life>().take_away_check() {
        check(away_since(), cx);
    }
}

/// Read the interrupted sessions and show the card when there is something to say.
fn check(since: Option<UnixMs>, cx: &mut App) {
    seen(true);
    let model = cx.global::<Life>().model();
    let call = model
        .read(cx)
        .call::<method::SessionInterrupted>(Default::default(), cx);
    cx.spawn(async move |cx| {
        let ids = call.await.map(|r| r.ids).unwrap_or_default();
        cx.update(|cx| {
            model.update(cx, |m, cx| {
                let Some(war) = &m.war else { return };
                let away = Away::of(war, since, &ids);
                // The card of a long break stays until the user closes it.
                let long = m.away.as_ref().is_some_and(|a| a.since.is_some());
                if !away.is_empty() && (since.is_some() || !long) {
                    m.away = Some(away);
                    cx.notify();
                }
            });
        });
    })
    .detach();
}

/// Close the card. The stopped sessions stay in the war room, but the app names them no more.
fn close(model: &Entity<Model>, cx: &mut App) {
    model.update(cx, |m, cx| {
        if m.away.take().is_some_and(|a| !a.interrupted.is_empty()) {
            m.send::<method::SessionInterruptedClear>(Default::default(), cx);
        }
        cx.notify();
    });
}

/// The card over the screen, in the style of the look.
pub fn card(model: &Entity<Model>, cx: &mut Context<Shell>) -> Option<AnyElement> {
    let away = model.read(cx).away.clone()?;
    let st = os::style();
    let head = match away.since {
        Some(at) => format!("While you were away, since {}", model.read(cx).clock(at)),
        None => "A restart stopped these sessions".to_string(),
    };
    let button = |id: &'static str, label: &str, primary: bool| {
        os::button(
            div()
                .id(id)
                .h(px(30.))
                .px(px(14.))
                .flex()
                .items_center()
                .cursor_pointer(),
            primary,
        )
        .child(SharedString::from(os::caps_text(label)))
    };
    let mut body = div()
        .id("away-list")
        .max_h(px(420.))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(12.));
    for (name, rows) in [
        ("Wait for you", &away.waiting),
        ("Stopped by the restart", &away.interrupted),
        ("Stopped on an error", &away.failed),
        ("Finished", &away.finished),
    ] {
        if rows.is_empty() {
            continue;
        }
        let mut group = div().flex().flex_col().child(
            div()
                .px(px(8.))
                .pb(px(2.))
                .text_size(crate::ui::ts(crate::theme::T_CAPTION))
                .text_color(os::color(st.muted))
                .child(SharedString::from(os::caps_text(&format!(
                    "{name}  {}",
                    rows.len()
                )))),
        );
        for (id, title) in rows.iter().take(ROWS) {
            let target = id.clone();
            group = group.child(
                os::menu_row(
                    div()
                        .id(SharedString::from(format!("away-{id}")))
                        .h(px(28.))
                        .px(px(8.))
                        .flex()
                        .items_center()
                        .cursor_pointer(),
                    false,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    let model = this.model_entity();
                    close(&model, cx);
                    this.show_screen(Screen::Session(target.clone()), cx);
                }))
                .child(div().min_w(px(0.)).truncate().child(title.clone())),
            );
        }
        if rows.len() > ROWS {
            group = group.child(
                os::menu_row(
                    div()
                        .id(SharedString::from(format!("away-more-{name}")))
                        .h(px(28.))
                        .px(px(8.))
                        .flex()
                        .items_center()
                        .cursor_pointer(),
                    false,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    let model = this.model_entity();
                    close(&model, cx);
                    this.show_screen(Screen::WarRoom, cx);
                }))
                .child(SharedString::from(format!("{} more", rows.len() - ROWS))),
            );
        }
        body = body.child(group);
    }
    let resume: Vec<String> = away.interrupted.iter().map(|r| r.0.clone()).collect();
    let panel = os::menu_frame()
        .occlude()
        .w(px(440.))
        .p(px(16.))
        .gap(px(14.))
        .shadow(crate::ui::popover_shadow())
        .text_size(crate::ui::ts(crate::theme::T_BODY))
        .child(
            div()
                .text_color(os::color(st.bright))
                .text_size(crate::ui::ts(crate::theme::T_TITLE))
                .child(SharedString::from(os::caps_text(&head))),
        )
        .child(body)
        .child(
            div()
                .flex()
                .justify_end()
                .gap(px(8.))
                .child(
                    button("away-close", "Close", resume.is_empty()).on_click(cx.listener(
                        |this, _, _, cx| {
                            let model = this.model_entity();
                            close(&model, cx);
                        },
                    )),
                )
                .when(!resume.is_empty(), |d| {
                    let label = match resume.len() {
                        1 => "Resume".to_string(),
                        n => format!("Resume all {n}"),
                    };
                    d.child(button("away-resume", &label, true).on_click(cx.listener(
                        move |this, _, _, cx| {
                            let model = this.model_entity();
                            for id in &resume {
                                let session = SessionRef { id: id.clone() };
                                model.read(cx).send::<method::SessionResume>(session, cx);
                            }
                            // The daemon takes a resumed session off its list itself; a
                            // failed one stays there for the next look.
                            model.update(cx, |m, cx| {
                                m.away = None;
                                cx.notify();
                            });
                        },
                    )))
                }),
        );
    Some(
        div()
            .absolute()
            .size_full()
            .top_0()
            .left_0()
            .flex()
            .items_center()
            .justify_center()
            .child(panel)
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use aivory_protocol::demo::Demo;

    #[test]
    fn a_short_break_shows_only_the_stopped_sessions() {
        let war = Demo::new().war_room;
        assert!(Away::of(&war, None, &[]).is_empty());
        let id = war.sessions[0].id.clone();
        let away = Away::of(&war, None, std::slice::from_ref(&id));
        assert_eq!(away.interrupted.len(), 1);
        assert_eq!(away.interrupted[0].0, id);
        assert!(away.waiting.is_empty() && away.finished.is_empty());
    }

    #[test]
    fn a_long_break_shows_each_session_once() {
        let war = Demo::new().war_room;
        let waits = war
            .sessions
            .iter()
            .find(|s| s.state == SessionState::NeedsYou)
            .unwrap()
            .id
            .clone();
        let away = Away::of(&war, Some(0), std::slice::from_ref(&waits));
        assert!(away.waiting.iter().all(|r| r.0 != waits));
        assert!(!away.finished.is_empty());
        // Nothing changed since now, except the sessions that still wait.
        let away = Away::of(&war, Some(UnixMs::MAX), &[]);
        assert!(away.finished.is_empty() && away.failed.is_empty());
        assert!(!away.waiting.is_empty());
    }
}
