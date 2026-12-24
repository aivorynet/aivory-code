//! The life of the app outside its window: one instance, the tray, the global key, the
//! notifications, and the computer that stays awake. The window comes and goes; the [`Model`]
//! and its daemon link stay until the user quits.

use std::io::{BufRead, Write};
use std::time::Duration;

use aivory_protocol::rpc::{AnswerParams, AutopilotPatch, SettingsSetParams, method};
use aivory_protocol::{AppPrefs, SessionState};
use aivoryd::Endpoint;
use aivoryd::endpoint::{self, Listener};
use futures::StreamExt;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use gpui::{
    App, AppContext, Bounds, Entity, Global, SystemNotification, Window, WindowBounds,
    WindowHandle, WindowOptions, px, size,
};

use crate::model::{Link, Model};
use crate::notice::Draft;
use crate::shell::{Screen, Shell};
use crate::{away, notify, tray};

/// The tag of the hint of the first close. A session id cannot have this form.
const HINT_TAG: &str = "aivory:tray";

/// What the tray, the global key, a notification or a second start asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wake {
    Show,
    New,
    Inbox,
    Session(String),
    /// The global key: the session that waits the longest.
    Next,
    Autopilot,
    StartWithSystem,
    Quit,
}

#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// The app of the user, not a demo and not a screenshot run.
    pub real: bool,
    pub offscreen: bool,
    pub fps: bool,
}

pub struct Life {
    model: Entity<Model>,
    options: Options,
    window: Option<WindowHandle<Shell>>,
    /// Where the last window was, and what it showed.
    bounds: Option<WindowBounds>,
    screen: Option<Screen>,
    /// The close button was used and the app stays.
    keep: bool,
    tray: Option<tray::Tray>,
    keys: Option<GlobalHotKeyManager>,
    key: Option<HotKey>,
    /// The text of the setting that `key` stands for.
    key_text: Option<String>,
    awake: Option<keepawake::KeepAwake>,
    pub desk: notify::Desk,
    /// The start with the system, as the Store package has it.
    store_start: Option<bool>,
    asked: bool,
    /// The card "while you were away" was checked for this window.
    away_checked: bool,
}

impl Global for Life {}

impl Life {
    pub fn model(&self) -> Entity<Model> {
        self.model.clone()
    }

    pub fn real(&self) -> bool {
        self.options.real
    }

    pub fn checked_away(&self) -> bool {
        self.away_checked
    }

    /// True one time per window, when the window is open.
    pub fn take_away_check(&mut self) -> bool {
        self.window.is_some() && !std::mem::replace(&mut self.away_checked, true)
    }
}

/// The answer of [`single`].
pub enum Single {
    First(Listener),
    /// Another app of this user runs; it got the request to show its window.
    Second,
    /// No guard is possible: start without it.
    Unknown,
}

/// Allow one app per daemon endpoint. The second one asks the first to show its window.
pub fn single(name: &str, background: bool) -> Single {
    let Ok(ep) = Endpoint::new(&format!("app-{name}")) else {
        return Single::Unknown;
    };
    if let Ok(listener) = Listener::bind(&ep) {
        return Single::First(listener);
    }
    let ask = || -> std::io::Result<()> {
        let mut c = endpoint::connect(&ep)?;
        c.writer
            .write_all(if background { b"stay\n" } else { b"show\n" })?;
        c.writer.flush()?;
        // The first app answers, so the line is not lost when this process ends.
        c.reader.read_line(&mut String::new()).map(|_| ())
    };
    match ask() {
        Ok(()) => Single::Second,
        Err(e) => {
            eprintln!("aivory: the running app does not answer: {e}");
            Single::Unknown
        }
    }
}

/// Wait for the requests of a second start.
fn listen(mut listener: Listener, wake: UnboundedSender<Wake>) {
    let _ = std::thread::Builder::new()
        .name("aivory-single".into())
        .spawn(move || {
            loop {
                let Ok(mut c) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(200));
                    continue;
                };
                let mut line = String::new();
                if c.reader.read_line(&mut line).is_err() {
                    continue;
                }
                let _ = c.writer.write_all(b"ok\n");
                let _ = c.writer.flush();
                if line.trim() == "show" && wake.unbounded_send(Wake::Show).is_err() {
                    return;
                }
            }
        });
}

/// Set up everything that lives without a window.
pub fn start(model: Entity<Model>, options: Options, guard: Option<Listener>, cx: &mut App) {
    let (wake, mut wakes) = unbounded::<Wake>();
    let mut life = Life {
        model: model.clone(),
        options,
        window: None,
        bounds: None,
        screen: None,
        keep: false,
        tray: None,
        keys: None,
        key: None,
        key_text: None,
        awake: None,
        desk: Default::default(),
        store_start: None,
        asked: false,
        away_checked: false,
    };
    if options.real {
        cx.set_app_identity("net.aivory.code", "AIVory Code");
        match tray::Tray::new(&wake) {
            Ok(t) => life.tray = Some(t),
            Err(e) => eprintln!("aivory: no tray icon: {e:#}"),
        }
        let keys = wake.clone();
        GlobalHotKeyEvent::set_event_handler(Some(move |e: GlobalHotKeyEvent| {
            if e.state() == HotKeyState::Pressed {
                let _ = keys.unbounded_send(Wake::Next);
            }
        }));
        // Wayland has no global keys for an app.
        if std::env::var_os("WAYLAND_DISPLAY").is_none() || !cfg!(target_os = "linux") {
            life.keys = GlobalHotKeyManager::new()
                .map_err(|e| eprintln!("aivory: no global key: {e}"))
                .ok();
        }
        if let Some(listener) = guard {
            listen(listener, wake.clone());
        }
        cx.on_system_notification_response(|r, cx| {
            if r.tag.as_ref() == HINT_TAG {
                show(cx);
                return;
            }
            let ask = notify::take_ask(&r.tag, cx);
            match (r.action_id, ask) {
                (Some(option), Some(ask)) => {
                    let params = AnswerParams {
                        id: r.tag.to_string(),
                        ask,
                        option: Some(option.to_string()),
                        text: None,
                    };
                    let model = cx.global::<Life>().model();
                    model.read(cx).send::<method::SessionAnswer>(params, cx);
                }
                // The ask is gone, or a click on the text: show the session.
                _ => handle(Wake::Session(r.tag.to_string()), cx),
            }
        });
    }
    cx.set_global(life);
    cx.on_window_closed(|cx, _| {
        if !cx.windows().is_empty() {
            return;
        }
        let life = cx.global_mut::<Life>();
        life.window = None;
        life.away_checked = false;
        if std::mem::take(&mut life.keep) {
            hint(cx);
        } else {
            cx.quit();
        }
    })
    .detach();
    cx.on_app_quit(|cx| {
        // With no window the user left when it closed, and `closing` noted that time.
        let life = cx.global::<Life>();
        if life.window.is_some() {
            away::seen(life.options.real);
        }
        // A click on a notification does nothing when the app is gone.
        for id in cx.global_mut::<Life>().desk.close() {
            cx.dismiss_system_notification(&id);
        }
        async {}
    })
    .detach();
    cx.observe(&model, |_, cx| changed(cx)).detach();
    cx.spawn(async move |cx| {
        while let Some(wake) = wakes.next().await {
            cx.update(|cx| handle(wake, cx));
        }
    })
    .detach();
}

/// Change a setting of the daemon and read the settings again.
pub fn set(key: &str, value: serde_json::Value, model: &Entity<Model>, cx: &mut App) {
    let call = model.read(cx).call_notify::<method::SettingsSet>(
        SettingsSetParams {
            key: key.into(),
            value,
        },
        cx,
    );
    let model = model.clone();
    cx.spawn(async move |cx| {
        if call.await.is_some() {
            cx.update(|cx| model.update(cx, |m, cx| m.refresh_display(cx)));
        }
    })
    .detach();
}

/// Show the window: open it, or bring it to the front.
pub fn show(cx: &mut App) {
    let (window, options) = {
        let life = cx.global::<Life>();
        (life.window, life.options)
    };
    if let Some(window) = window
        && window
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
    {
        cx.activate(true);
        return;
    }
    open(cx);
    if !options.offscreen {
        cx.activate(true);
    }
}

fn open(cx: &mut App) {
    let life = cx.global::<Life>();
    let (model, options, screen) = (life.model(), life.options, life.screen.clone());
    // `AIVORY_WINDOW=900x640`: another window size for screenshot runs.
    let (w, h) = std::env::var("AIVORY_WINDOW")
        .ok()
        .and_then(|v| {
            let (w, h) = v.split_once('x')?;
            Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
        })
        .unwrap_or((1440., 900.));
    // `--offscreen`: the window opens without focus; a screenshot script moves it out of the
    // screen at once. A window must start with its center on a display, or it gets a default
    // size.
    let bounds = life
        .bounds
        .unwrap_or_else(|| WindowBounds::Windowed(Bounds::centered(None, size(px(w), px(h)), cx)));
    let window_options = WindowOptions {
        window_bounds: Some(bounds),
        focus: !options.offscreen,
        window_min_size: Some(size(px(360.), px(640.))),
        app_id: Some("aivory-code".into()),
        // `--fps` measures the real frame rate, also while the window is not focused.
        inactive_frame_interval: if options.fps {
            None
        } else {
            WindowOptions::default().inactive_frame_interval
        },
        ..Default::default()
    };
    let opened = cx.open_window(window_options, |window, cx| {
        window.on_window_should_close(cx, |window, cx| {
            closing(window, cx);
            true
        });
        cx.new(|cx| {
            let mut shell = Shell::new(model, cx);
            if let Some(screen) = screen {
                shell.show_screen(screen, cx);
            }
            cx.observe_window_activation(window, |_, window, cx| {
                let active = window.is_window_active();
                cx.defer(move |cx| away::activation(active, cx));
            })
            .detach();
            shell
        })
    });
    match opened {
        Ok(window) => {
            cx.global_mut::<Life>().window = Some(window);
            // The data may be here already (a window from the tray).
            cx.defer(changed);
        }
        Err(e) => {
            eprintln!("aivory: cannot open the window: {e:#}");
            // Without a tray nothing could open it again.
            if cx.global::<Life>().tray.is_none() {
                cx.quit();
            }
        }
    }
}

/// The user closes the window. The app stays in the tray when the setting says so and a tray
/// is there.
fn closing(window: &mut Window, cx: &mut App) {
    let bounds = window.window_bounds();
    // Not through the window handle: the window is in an update now.
    let screen = window
        .root::<Shell>()
        .flatten()
        .map(|s| s.read(cx).screen());
    let life = cx.global::<Life>();
    let real = life.options.real;
    let wanted = life
        .model
        .read(cx)
        .app
        .as_ref()
        .is_none_or(|a| a.close_to_tray);
    let keep = real && wanted && life.tray.is_some() && tray::host();
    away::seen(real);
    let life = cx.global_mut::<Life>();
    life.keep = keep;
    life.bounds = Some(bounds);
    life.screen = screen;
}

/// The first close tells where the app is.
fn hint(cx: &mut App) {
    let model = cx.global::<Life>().model();
    if model.read(cx).app.as_ref().is_none_or(|a| a.tray_hinted) {
        return;
    }
    set("app.trayHinted", true.into(), &model, cx);
    cx.show_system_notification(SystemNotification {
        tag: HINT_TAG.into(),
        title: "AIVory Code still runs in the tray".into(),
        body: "It tells you when a session needs you. Settings can turn this off.".into(),
        actions: Vec::new(),
    });
}

fn handle(wake: Wake, cx: &mut App) {
    let model = cx.global::<Life>().model();
    match wake {
        Wake::Show => show(cx),
        Wake::New => on_shell(cx, Shell::show_new_session),
        Wake::Inbox => on_shell(cx, |s, cx| s.show_screen(Screen::Inbox, cx)),
        Wake::Session(id) => on_shell(cx, move |s, cx| s.show_screen(Screen::Session(id), cx)),
        Wake::Next => {
            let on_view = shell(cx).and_then(|s| match s.read(cx).screen() {
                Screen::Session(id) => Some(id),
                _ => None,
            });
            let next = model.read(cx).war.as_ref().and_then(|war| {
                let ids: Vec<&str> = tray::waiting(war).iter().map(|s| s.id.as_str()).collect();
                next_waiting(&ids, on_view.as_deref())
            });
            match next {
                Some(id) => handle(Wake::Session(id), cx),
                None => show(cx),
            }
        }
        Wake::Autopilot => {
            let on = model.read(cx).war.as_ref().is_some_and(|w| w.autopilot.on);
            let patch = AutopilotPatch {
                on: Some(!on),
                ..Default::default()
            };
            model.read(cx).send::<method::AutopilotSet>(patch, cx);
        }
        Wake::StartWithSystem => {
            let on = model.read(cx).start_with_system;
            set("startWithSystem", (!on).into(), &model, cx);
        }
        Wake::Quit => cx.quit(),
    }
}

/// The session after the one on view, so that the key walks through all that wait.
fn next_waiting(ids: &[&str], on_view: Option<&str>) -> Option<String> {
    let at = on_view.and_then(|v| ids.iter().position(|id| *id == v));
    let next = at.map_or(0, |i| (i + 1) % ids.len());
    ids.get(next).map(|id| (*id).to_string())
}

fn shell(cx: &App) -> Option<Entity<Shell>> {
    cx.global::<Life>().window?.entity(cx).ok()
}

fn on_shell(cx: &mut App, f: impl FnOnce(&mut Shell, &mut gpui::Context<Shell>)) {
    show(cx);
    if let Some(shell) = shell(cx) {
        shell.update(cx, f);
    }
}

/// True when the user looks at this session now: the app is in front and shows the session, or
/// a screen with all sessions that wait.
pub fn on_view(session: &str, cx: &mut App) -> bool {
    let Some(window) = cx.global::<Life>().window else {
        return false;
    };
    window
        .update(cx, |shell, window, _| {
            window.is_window_active()
                && match shell.screen() {
                    Screen::Session(id) => id == session,
                    Screen::WarRoom | Screen::Inbox => true,
                    _ => false,
                }
        })
        .unwrap_or(false)
}

/// The model changed: bring the tray, the key, the awake state and the notifications in line.
fn changed(cx: &mut App) {
    let life = cx.global::<Life>();
    if !life.options.real {
        return;
    }
    let model = life.model();
    let m = model.read(cx);
    let online = m.link == Link::Running;
    let view = tray::View::of(m.war.as_ref(), online, m.start_with_system);
    let prefs = m.app.clone();
    let start = m.start_with_system;
    let works = online
        && m.war.as_ref().is_some_and(|w| {
            w.sessions
                .iter()
                .any(|s| s.state == SessionState::Working && s.machine.is_none())
        });
    // A copy only when the count of waiting items needs the list again.
    let war = m.war.clone().filter(|_| online);
    let life = cx.global_mut::<Life>();
    if let Some(tray) = &mut life.tray {
        tray.show(view);
    }
    if let Some(war) = &war {
        let (events, stale) = life.desk.changed(war);
        let inbox = life.desk.inbox_changed(war);
        for id in stale {
            cx.dismiss_system_notification(&id);
        }
        for event in events {
            notify::deliver(event, cx);
        }
        if inbox {
            read_inbox(&model, cx);
        }
        away::first_view(cx);
    }
    if let Some(prefs) = prefs {
        apply_prefs(&prefs, start, works, &model, cx);
    }
}

fn read_inbox(model: &Entity<Model>, cx: &mut App) {
    let list = model
        .read(cx)
        .call::<method::InboxListMethod>(Default::default(), cx);
    cx.spawn(async move |cx| {
        if let Ok(list) = list.await {
            cx.update(|cx| {
                let events = cx.global_mut::<Life>().desk.inbox(&list.items);
                for event in events {
                    notify::deliver(event, cx);
                }
            });
        }
    })
    .detach();
}

fn apply_prefs(prefs: &AppPrefs, start: bool, works: bool, model: &Entity<Model>, cx: &mut App) {
    let life = cx.global_mut::<Life>();
    let mut trouble = None;
    // The global key.
    if life.key_text.as_deref() != Some(prefs.jump_key.as_str())
        && let Some(keys) = &life.keys
    {
        if let Some(old) = life.key.take() {
            let _ = keys.unregister(old);
        }
        life.key_text = Some(prefs.jump_key.clone());
        if !prefs.jump_key.trim().is_empty() {
            match prefs
                .jump_key
                .parse::<HotKey>()
                .map_err(|e| e.to_string())
                .and_then(|k| keys.register(k).map(|()| k).map_err(|e| e.to_string()))
            {
                Ok(k) => life.key = Some(k),
                Err(e) => {
                    eprintln!("aivory: the global key {}: {e}", prefs.jump_key);
                    trouble = Some(format!(
                        "The key {} is not free. Choose another one in Settings.",
                        key_label(&prefs.jump_key)
                    ));
                }
            }
        }
    }
    // The computer stays awake while an agent works.
    let want = prefs.keep_awake && works;
    if want && life.awake.is_none() {
        life.awake = keepawake::Builder::default()
            .idle(true)
            .reason("Agents work")
            .app_name("AIVory Code")
            .app_reverse_domain("net.aivory.code")
            .create()
            .map_err(|e| eprintln!("aivory: cannot keep the computer awake: {e}"))
            .ok();
    } else if !want {
        life.awake = None;
    }
    // The Store package starts through its own startup task.
    if crate::review::store_build() && life.store_start != Some(start) {
        let first = life.store_start.replace(start).is_none();
        store_start(start, first, model, cx);
    }
    // The question about the start: once, and only while the user can see it.
    let life = cx.global_mut::<Life>();
    if !life.asked && !prefs.start_asked && !start && life.window.is_some() {
        life.asked = true;
        set("app.startAsked", true.into(), model, cx);
        model.update(cx, |m, cx| {
            m.notify_user(crate::notice::start_with_system(), cx)
        });
    }
    if let Some(text) = trouble {
        model.update(cx, |m, cx| m.notify_user(Draft::failure(text), cx));
    }
}

/// `alt+shift+a` as `Alt+Shift+A`.
pub fn key_label(key: &str) -> String {
    key.split('+')
        .map(|part| {
            let mut c = part.trim().chars();
            c.next()
                .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join("+")
}

/// Bring the startup task of the Store package in line with the setting. The user can change
/// the task in the Windows settings too, so the `first` time after the start of the app a
/// choice made there wins.
fn store_start(on: bool, first: bool, model: &Entity<Model>, cx: &mut App) {
    #[cfg(windows)]
    {
        use windows::ApplicationModel::{StartupTask, StartupTaskState as S};
        enum End {
            Done,
            /// Windows has the other state: the setting follows.
            Take(bool),
            Blocked,
        }
        let task = cx.background_executor().spawn(async move {
            let run = || -> windows::core::Result<End> {
                let task = StartupTask::GetAsync(&"AIVoryCodeStart".into())?.join()?;
                let state = task.State()?;
                let enabled = state == S::Enabled || state == S::EnabledByPolicy;
                if first && !on && enabled {
                    return Ok(End::Take(true));
                }
                if first && on && state == S::DisabledByUser {
                    return Ok(End::Take(false));
                }
                if !on {
                    if enabled {
                        task.Disable()?;
                    }
                    return Ok(End::Done);
                }
                let state = task.RequestEnableAsync()?.join()?;
                Ok(if state == S::Enabled || state == S::EnabledByPolicy {
                    End::Done
                } else {
                    End::Blocked
                })
            };
            run()
        });
        let model = model.clone();
        cx.spawn(async move |cx| {
            let text = match task.await {
                Ok(End::Done) => return,
                Ok(End::Take(now)) => {
                    cx.update(|cx| {
                        cx.global_mut::<Life>().store_start = Some(now);
                        set("startWithSystem", now.into(), &model, cx);
                    });
                    return;
                }
                Ok(End::Blocked) => {
                    "Windows blocks the start at sign-in. Turn AIVory Code on in Windows Settings, Apps, Startup."
                }
                Err(e) => {
                    eprintln!("aivory: the startup task of the package: {e}");
                    return;
                }
            };
            cx.update(|cx| model.update(cx, |m, cx| m.notify_user(Draft::failure(text), cx)));
        })
        .detach();
    }
    #[cfg(not(windows))]
    let _ = (on, first, model, cx);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_walks_through_the_waiting_sessions() {
        assert_eq!(next_waiting(&[], None), None);
        assert_eq!(next_waiting(&[], Some("x")), None);
        let ids = ["a", "b"];
        assert_eq!(next_waiting(&ids, None).as_deref(), Some("a"));
        assert_eq!(next_waiting(&ids, Some("a")).as_deref(), Some("b"));
        assert_eq!(next_waiting(&ids, Some("b")).as_deref(), Some("a"));
        assert_eq!(next_waiting(&ids, Some("z")).as_deref(), Some("a"));
    }

    #[test]
    fn the_default_key_is_valid() {
        assert!(AppPrefs::JUMP_KEY.parse::<HotKey>().is_ok());
        assert_eq!(key_label(AppPrefs::JUMP_KEY), "Alt+Shift+A");
    }

    #[test]
    fn a_second_start_wakes_the_first() {
        let name = format!("life-test-{}", std::process::id());
        let Single::First(listener) = single(&name, false) else {
            panic!("the first start gets the guard");
        };
        let (wake, mut wakes) = unbounded();
        listen(listener, wake);
        assert!(matches!(single(&name, true), Single::Second));
        assert!(matches!(single(&name, false), Single::Second));
        let got = futures::executor::block_on(wakes.next());
        assert_eq!(got, Some(Wake::Show));
        // The background start asked for no window.
        assert!(wakes.try_recv().is_err());
    }
}
