//! Desktop notifications: a session needs the user, stopped on an error, or is ready for
//! review. The rules (events, quiet hours, one per session and kind in a minute) are those of
//! the phone push (`aivoryd::push`); the column "Desktop" of Settings turns them on.

use std::collections::HashMap;
use std::time::Instant;

use aivory_protocol::rpc::method;
use aivory_protocol::{Ask, AskKind, WarRoom};
use aivoryd::push::{self, Dedupe, Event, Kind, Tracker};
use gpui::{App, SystemNotification, SystemNotificationAction};

use crate::life::Life;

/// A command that is longer than this does not fit the notification: the user must read it in
/// the app, so the notification has no Allow.
const MAX_COMMAND: usize = 160;

#[derive(Default)]
pub struct Desk {
    tracker: Tracker,
    dedupe: Dedupe,
    /// The first view of the war room is no news.
    seeded: bool,
    inbox_seeded: bool,
    inbox_open: Option<u32>,
    /// The notification of a session that still waits -> its ask.
    open: HashMap<String, String>,
}

impl Desk {
    /// The war room changed. Returns the events to show, and the sessions whose notification
    /// is out of date (the user answered somewhere else).
    pub fn changed(&mut self, war: &WarRoom) -> (Vec<Event>, Vec<String>) {
        let mut events: Vec<Event> = war
            .sessions
            .iter()
            .filter_map(|s| self.tracker.session(s))
            .collect();
        if !std::mem::replace(&mut self.seeded, true) {
            events.clear();
        }
        let stale: Vec<String> = self
            .open
            .iter()
            .filter(|(id, ask)| {
                war.session(id).and_then(|s| s.ask.as_ref()).map(|a| &a.id) != Some(*ask)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in &stale {
            self.open.remove(id);
        }
        (events, stale)
    }

    /// The app ends: the sessions whose notification must go away.
    pub fn close(&mut self) -> Vec<String> {
        self.open.drain().map(|(id, _)| id).collect()
    }

    /// True when the count of open inbox items changed, so the list must be read again.
    pub fn inbox_changed(&mut self, war: &WarRoom) -> bool {
        self.inbox_open.replace(war.inbox_open) != Some(war.inbox_open)
    }

    pub fn inbox(&mut self, items: &[aivory_protocol::InboxItem]) -> Vec<Event> {
        let events = self.tracker.inbox(items);
        if std::mem::replace(&mut self.inbox_seeded, true) {
            events
        } else {
            Vec::new()
        }
    }
}

/// The text and the buttons of a notification.
///
/// `agent`: the provider of a session that aivoryd runs. A session in a terminal is `None`: it gets
/// its answer there.
fn compose(
    event: &Event,
    ask: Option<&Ask>,
    title: &str,
    agent: Option<&str>,
) -> SystemNotification {
    let body = ask.map_or_else(String::new, |a| {
        let line: String = a.text.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut text: String = line.chars().take(MAX_COMMAND).collect();
        if line.chars().count() > MAX_COMMAND {
            text.push('…');
        }
        text
    });
    let actions = ask
        .filter(|a| agent.is_some_and(|p| quick(a, p)))
        .map(|a| {
            ["Allow", "Deny"]
                .into_iter()
                .filter(|l| a.options.iter().any(|o| o == l))
                .map(|l| SystemNotificationAction {
                    id: l.into(),
                    label: l.into(),
                })
                .collect()
        })
        .unwrap_or_default();
    SystemNotification {
        tag: event.session.clone().into(),
        title: format!("{}: {title}", event.kind.label()).into(),
        body: body.into(),
        actions,
    }
}

/// A permission that the user can judge from the notification: a command that shows complete.
/// `risky` marks a command. Every other ask shows a part only (the path of an edit, the reason
/// for more rights), and Gemini shows a title in place of the command.
fn quick(ask: &Ask, provider: &str) -> bool {
    ask.kind == AskKind::Permission
        && ask.risky
        && matches!(provider, "claude" | "codex")
        // Codex: a command that it does not name.
        && ask.text != "A command"
        && !ask.text.trim().contains('\n')
        && ask.text.chars().count() <= MAX_COMMAND
}

/// Apply the settings and show the notification.
pub fn deliver(event: Event, cx: &mut App) {
    let model = cx.global::<Life>().model();
    let settings = model
        .read(cx)
        .call::<method::SettingsGet>(Default::default(), cx);
    cx.spawn(async move |cx| {
        let Ok(view) = settings.await else { return };
        cx.update(|cx| {
            let s = &view.settings;
            if !event.kind.channels(&s.notify).desktop
                || push::quiet(&s.quiet_hours, event.kind, push::local_minute())
                || crate::life::on_view(&event.session, cx)
            {
                return;
            }
            let (ask, title, agent) = {
                let war = model.read(cx).war.as_ref();
                let pane = war.and_then(|w| w.session(&event.session));
                let needs = !matches!(event.kind, Kind::Review | Kind::Conflict);
                (
                    pane.and_then(|p| p.ask.clone()).filter(|_| needs),
                    pane.map(|p| p.title.clone()).unwrap_or_default(),
                    pane.filter(|p| model.read(cx).owns(p))
                        .map(|p| p.provider.clone()),
                )
            };
            let desk = &mut cx.global_mut::<Life>().desk;
            // Each ask needs its own answer, so only the other events come once per minute.
            if ask.is_none()
                && !desk
                    .dedupe
                    .allow(&event.session, event.kind, Instant::now())
            {
                return;
            }
            if let Some(ask) = &ask {
                desk.open.insert(event.session.clone(), ask.id.clone());
            }
            cx.show_system_notification(compose(&event, ask.as_ref(), &title, agent.as_deref()));
        });
    })
    .detach();
}

/// The ask of the open notification of a session. Taking it makes a second click harmless.
pub fn take_ask(session: &str, cx: &mut App) -> Option<String> {
    cx.global_mut::<Life>().desk.open.remove(session)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aivory_protocol::SessionState;
    use aivory_protocol::demo::Demo;

    #[test]
    fn the_first_view_is_no_news_and_a_new_ask_is() {
        let mut war = Demo::new().war_room;
        let mut desk = Desk::default();
        assert!(desk.changed(&war).0.is_empty());
        assert!(desk.changed(&war).0.is_empty());
        let ask = war.sessions.iter().find_map(|s| s.ask.clone()).unwrap();
        let pane = war
            .sessions
            .iter_mut()
            .find(|s| s.state == SessionState::Working)
            .unwrap();
        pane.state = SessionState::NeedsYou;
        pane.ask = Some(ask.clone());
        let id = pane.id.clone();
        let (events, stale) = desk.changed(&war);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].session, id);
        assert!(stale.is_empty());
        // The answer from another place takes the notification back.
        desk.open.insert(id.clone(), ask.id);
        let pane = war.sessions.iter_mut().find(|s| s.id == id).unwrap();
        pane.ask = None;
        pane.state = SessionState::Working;
        assert_eq!(desk.changed(&war).1, [id]);
    }

    #[test]
    fn only_a_complete_command_has_allow() {
        let ask = |text: &str, risky: bool| Ask {
            id: "1".into(),
            kind: AskKind::Permission,
            text: text.into(),
            options: vec!["Allow".into(), "Always allow".into(), "Deny".into()],
            steps: Vec::new(),
            reason: None,
            risky,
        };
        assert!(quick(&ask("cargo test", true), "claude"));
        assert!(quick(&ask("cargo test", true), "codex"));
        // A title in place of the command, and a command without its text.
        assert!(!quick(&ask("Run the tests", true), "gemini"));
        assert!(!quick(&ask("A command", true), "codex"));
        // An edit shows only its path.
        assert!(!quick(&ask("src/main.rs", false), "claude"));
        assert!(!quick(&ask("echo a\nrm -r b", true), "claude"));
        assert!(!quick(&ask(&"x".repeat(MAX_COMMAND + 1), true), "claude"));
        let mut plan = ask("Do it", true);
        plan.kind = AskKind::Plan;
        assert!(!quick(&plan, "claude"));
    }

    #[test]
    fn the_inbox_is_read_again_only_when_its_count_changes() {
        let mut war = Demo::new().war_room;
        let mut desk = Desk::default();
        assert!(desk.inbox_changed(&war));
        assert!(!desk.inbox_changed(&war));
        war.inbox_open += 1;
        assert!(desk.inbox_changed(&war));
    }
}
