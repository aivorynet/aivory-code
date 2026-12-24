//! The tray icon (the menu bar on a Mac): the state of all sessions at a glance, and a menu
//! with the sessions that wait. `life.rs` owns it and gets its events.

use aivory_protocol::{SessionState, WarRoom};
use futures::channel::mpsc::UnboundedSender;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

use crate::life::Wake;

/// At most this many waiting sessions are in the menu; the rest is behind one item.
const MAX_WAITING: usize = 8;
const MAX_LABEL: usize = 48;

/// The most urgent state of all sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Light {
    #[default]
    Idle,
    Working,
    Waits,
    Error,
}

/// What the tray shows. The icon and the menu change only when this value changes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct View {
    pub light: Light,
    pub tip: String,
    /// `(session id, label)`, the longest wait first.
    pub waiting: Vec<(String, String)>,
    pub more: usize,
    /// `None`: no data of the daemon.
    pub autopilot: Option<bool>,
    pub start: bool,
}

impl View {
    pub fn of(war: Option<&WarRoom>, online: bool, start: bool) -> Self {
        let Some(war) = war.filter(|_| online) else {
            return Self {
                tip: "AIVory Code: the background service does not answer".into(),
                start,
                ..Self::default()
            };
        };
        let count = |state| war.sessions.iter().filter(|s| s.state == state).count();
        let waits = waiting(war);
        let (working, errors) = (count(SessionState::Working), count(SessionState::Error));
        let light = if !waits.is_empty() {
            Light::Waits
        } else if errors > 0 {
            Light::Error
        } else if working > 0 {
            Light::Working
        } else {
            Light::Idle
        };
        let mut parts = Vec::new();
        for (n, one, many) in [
            (waits.len(), "waits for you", "wait for you"),
            (errors, "stopped on an error", "stopped on an error"),
            (working, "works", "work"),
        ] {
            if n > 0 {
                parts.push(format!("{n} {}", if n == 1 { one } else { many }));
            }
        }
        if parts.is_empty() {
            parts.push("no session works".into());
        }
        Self {
            light,
            tip: format!("AIVory Code: {}", parts.join(", ")),
            more: waits.len().saturating_sub(MAX_WAITING),
            waiting: waits
                .into_iter()
                .take(MAX_WAITING)
                .map(|s| (s.id.clone(), label(&s.title)))
                .collect(),
            autopilot: Some(war.autopilot.on),
            start,
        }
    }
}

/// The sessions that wait for an answer, the longest wait first.
pub fn waiting(war: &WarRoom) -> Vec<&aivory_protocol::Pane> {
    let mut list: Vec<_> = war
        .sessions
        .iter()
        .filter(|s| s.state == SessionState::NeedsYou && s.ask.is_some())
        .collect();
    list.sort_by_key(|s| s.since);
    list
}

/// A menu label: one short line. `&` marks a shortcut in a menu, so it doubles.
fn label(title: &str) -> String {
    let line = title.lines().next().unwrap_or_default();
    let mut text: String = line.chars().take(MAX_LABEL).collect();
    if line.chars().count() > MAX_LABEL {
        text.push('…');
    }
    text.replace('&', "&&")
}

pub struct Tray {
    icon: TrayIcon,
    view: View,
}

impl Tray {
    pub fn new(wake: &UnboundedSender<Wake>) -> anyhow::Result<Self> {
        let clicks = wake.clone();
        TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = e
            {
                let _ = clicks.unbounded_send(Wake::Show);
            }
        }));
        let picks = wake.clone();
        MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |e: MenuEvent| {
            if let Some(wake) = pick(e.id.as_ref()) {
                let _ = picks.unbounded_send(wake);
            }
        })));
        let view = View::default();
        let icon = TrayIconBuilder::new()
            .with_id("aivory-code")
            .with_tooltip("AIVory Code")
            .with_menu(Box::new(menu(&view)?))
            // On a Mac a click on a menu bar item opens its menu.
            .with_menu_on_left_click(cfg!(target_os = "macos"))
            .with_icon(icon(view.light)?)
            .build()?;
        Ok(Self { icon, view })
    }

    pub fn show(&mut self, view: View) {
        if self.view == view {
            return;
        }
        if self.view.light != view.light
            && let Ok(icon) = icon(view.light)
        {
            let _ = self.icon.set_icon(Some(icon));
        }
        if self.view.tip != view.tip {
            let _ = self.icon.set_tooltip(Some(&view.tip));
        }
        if let Ok(menu) = menu(&view) {
            self.icon.set_menu(Some(Box::new(menu)));
        }
        self.view = view;
    }
}

/// The action of a menu item.
fn pick(id: &str) -> Option<Wake> {
    Some(match id {
        "open" => Wake::Show,
        "new" => Wake::New,
        "inbox" => Wake::Inbox,
        "autopilot" => Wake::Autopilot,
        "start" => Wake::StartWithSystem,
        "quit" => Wake::Quit,
        other => Wake::Session(other.strip_prefix("s:")?.to_string()),
    })
}

fn menu(view: &View) -> anyhow::Result<Menu> {
    let menu = Menu::new();
    let item = |id: &str, text: &str| MenuItem::with_id(id, text, true, None);
    if !view.waiting.is_empty() {
        menu.append(&MenuItem::new("Waits for you", false, None))?;
        for (id, title) in &view.waiting {
            menu.append(&item(&format!("s:{id}"), title))?;
        }
        if view.more > 0 {
            menu.append(&item("inbox", &format!("{} more in the Inbox", view.more)))?;
        }
        menu.append(&PredefinedMenuItem::separator())?;
    }
    menu.append(&item("open", "Open AIVory Code"))?;
    menu.append(&item("new", "New session"))?;
    menu.append(&PredefinedMenuItem::separator())?;
    if let Some(on) = view.autopilot {
        menu.append(&CheckMenuItem::with_id(
            "autopilot",
            "Autopilot",
            true,
            on,
            None,
        ))?;
        menu.append(&CheckMenuItem::with_id(
            "start",
            "Start with the system",
            true,
            view.start,
            None,
        ))?;
        menu.append(&PredefinedMenuItem::separator())?;
    }
    menu.append(&item("quit", "Quit (the agents continue)"))?;
    Ok(menu)
}

/// The app icon with a dot for the state: red waits, orange error, green works.
fn icon(light: Light) -> anyhow::Result<Icon> {
    let mut image =
        image::load_from_memory(include_bytes!("../packaging/icons/32x32.png"))?.into_rgba8();
    let (w, h) = image.dimensions();
    let color = match light {
        Light::Idle => None,
        Light::Working => Some([0x1E, 0x9E, 0x5A, 0xFF]),
        Light::Waits => Some([0xD2, 0x00, 0x25, 0xFF]),
        Light::Error => Some([0xE8, 0x7A, 0x1D, 0xFF]),
    };
    if let Some(color) = color {
        // A clear ring keeps the dot apart from the logo on any taskbar color.
        const DOT: f32 = 7.;
        const RING: f32 = 9.5;
        let (cx, cy) = (w as f32 - DOT - 0.5, h as f32 - DOT - 0.5);
        for (x, y, px) in image.enumerate_pixels_mut() {
            let d = (x as f32 - cx).hypot(y as f32 - cy);
            if d <= DOT {
                px.0 = color;
            } else if d <= RING {
                px.0[3] = 0;
            }
        }
    }
    Ok(Icon::from_rgba(image.into_raw(), w, h)?)
}

/// Can the user reach a tray icon? Linux desktops without a tray host show none.
pub fn host() -> bool {
    #[cfg(target_os = "linux")]
    {
        let ask = || -> zbus::Result<bool> {
            let bus = zbus::blocking::Connection::session()?;
            zbus::blocking::Proxy::new(
                &bus,
                "org.kde.StatusNotifierWatcher",
                "/StatusNotifierWatcher",
                "org.kde.StatusNotifierWatcher",
            )?
            .get_property("IsStatusNotifierHostRegistered")
        };
        ask().unwrap_or(false)
    }
    #[cfg(not(target_os = "linux"))]
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use aivory_protocol::demo::Demo;

    #[test]
    fn the_tray_shows_the_waiting_sessions_oldest_first() {
        let war = Demo::new().war_room;
        let view = View::of(Some(&war), true, false);
        assert_eq!(view.light, Light::Waits);
        let waits = waiting(&war);
        assert!(waits.windows(2).all(|w| w[0].since <= w[1].since));
        assert_eq!(view.waiting.len() + view.more, waits.len());
        assert_eq!(
            pick(&format!("s:{}", view.waiting[0].0)),
            Some(Wake::Session(waits[0].id.clone()))
        );
        assert!(view.tip.contains("wait"));
    }

    #[test]
    fn without_a_daemon_the_tray_says_offline() {
        let war = Demo::new().war_room;
        let view = View::of(Some(&war), false, true);
        assert_eq!(view.light, Light::Idle);
        assert!(view.waiting.is_empty() && view.autopilot.is_none());
        assert!(view.tip.contains("does not answer"));
    }

    #[test]
    fn a_label_is_one_short_line() {
        assert_eq!(label("a & b\nc"), "a && b");
        assert_eq!(label(&"x".repeat(80)).chars().count(), MAX_LABEL + 1);
        assert_eq!(pick("nothing"), None);
        for light in [Light::Idle, Light::Working, Light::Waits, Light::Error] {
            assert!(icon(light).is_ok());
        }
    }
}
