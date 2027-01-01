//! `--background`: run the bar's sessions, tray and shortcuts without a window.
//!
//! A mapped bar is a normal toplevel, so it can take focus and the compositor's close shortcut.
//! Here the window exists only while someone asks for it, and closing it returns here. Sessions
//! live in the driver task, so they carry on across both.
use std::{
    cell::RefCell,
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use eframe::egui;
use tokio::{runtime::Handle, sync::oneshot};
use wayland_client::Connection;

use super::{BarAction, BarEvent, BarState, Host, is_wayland_window_session, open_window};
use crate::{
    auth::SignInProgress,
    ink::Tone,
    pill::{Pill, View},
    session::ConnectionState,
    tray::TrayCommand,
};

const NOTICE_DURATION: Duration = Duration::from_secs(6);
/// A failed session can report its error just after it disconnects.
const NOTICE_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, PartialEq, Eq)]
enum Next {
    OpenWindow,
    Quit,
}

/// Keeps the reason a session failed on screen for a moment. Problems outside a session stay quiet.
#[derive(Default)]
struct Notice {
    active: bool,
    ended: Option<Instant>,
    seen: String,
    shown: Option<(String, Instant)>,
}

impl Notice {
    fn observe(&mut self, state: &BarState, now: Instant) {
        if state.is_active() {
            self.active = true;
            self.shown = None;
            self.seen.clear();
            return;
        }
        if std::mem::take(&mut self.active) {
            self.ended = Some(now);
        }
        let failed = matches!(state.status_tone, Tone::Warning | Tone::Error);
        if failed
            && state.status_line != self.seen
            && self
                .ended
                .is_some_and(|at| now.saturating_duration_since(at) < NOTICE_GRACE)
        {
            self.seen.clone_from(&state.status_line);
            self.shown = Some((state.status_line.clone(), now + NOTICE_DURATION));
        }
        if self.shown.as_ref().is_some_and(|(_, until)| *until <= now) {
            self.shown = None;
        }
    }
}

fn view(state: &BarState, notice: &Notice) -> View {
    match state.connection {
        ConnectionState::Connecting => View::Connecting,
        ConnectionState::Connected => View::Live {
            level: state.mic_wave_active().then_some(state.mic_level),
        },
        ConnectionState::Disconnected | ConnectionState::Demo => match &notice.shown {
            Some((text, _)) => View::Notice(text.clone()),
            None => View::Hidden,
        },
    }
}

impl Host {
    fn apply(&mut self, event: BarEvent) -> Option<Next> {
        let effect = self.state.apply_bar_event(event)?;
        if let Some(action) = effect.action {
            let _ = self.actions.send(action);
        }
        if effect.quit {
            Some(Next::Quit)
        } else {
            (effect.visibility == Some(true)).then_some(Next::OpenWindow)
        }
    }

    /// Apply an event. Approvals, sign-in codes and sign-in errors need the window, which the pill
    /// cannot replace. Each asks once, so closing the window on one keeps it closed.
    fn handle(&mut self, event: BarEvent) -> Option<Next> {
        let sign_in = matches!(
            event,
            BarEvent::SignInProgress(SignInProgress::DeviceCode { .. }) | BarEvent::SignInFailed(_)
        );
        let next = self.apply(event);
        let new_confirm = self.take_new_confirm();
        next.or_else(|| (sign_in || new_confirm).then_some(Next::OpenWindow))
    }

    fn take_new_confirm(&mut self) -> bool {
        let confirm = self
            .state
            .pending_confirm
            .as_ref()
            .map(|req| req.command_id.clone());
        let new_confirm = confirm.is_some() && confirm != self.last_confirm_id;
        self.last_confirm_id = confirm;
        new_confirm
    }

    async fn wait(&mut self, pill: &Pill, compositor: &mut oneshot::Receiver<()>) -> Next {
        let mut notice = Notice::default();
        let mut last_tray = None;
        // One may have arrived while the window was closing.
        if self.take_new_confirm() {
            return Next::OpenWindow;
        }
        loop {
            notice.observe(&self.state, Instant::now());
            pill.show(view(&self.state, &notice));
            let tray = self.state.tray_state();
            if last_tray != Some(tray) {
                self.tray.update(tray);
                last_tray = Some(tray);
            }
            let expiry = notice.shown.as_ref().map(|(_, until)| *until);
            tokio::select! {
                _ = &mut *compositor => return Next::Quit,
                event = self.events.recv() => {
                    let Some(event) = event else { return Next::Quit };
                    if let Some(next) = self.handle(event) {
                        return next;
                    }
                }
                () = async { tokio::time::sleep_until(expiry.unwrap().into()).await }, if expiry.is_some() => {}
            }
        }
    }
}

/// Drops `alive` when the Wayland compositor exits. Without a window nothing else would notice, and
/// the instance lock would keep later key presses from reaching a new compositor.
fn watch_compositor(conn: Connection, alive: oneshot::Sender<()>) {
    std::thread::spawn(move || {
        let _alive = alive;
        let mut queue = conn.new_event_queue::<()>();
        while queue.blocking_dispatch(&mut ()).is_ok() {}
    });
}

pub(super) fn run(
    mut host: Host,
    start_session: bool,
    runtime: &Handle,
    repaint: &Arc<Mutex<Option<egui::Context>>>,
) -> Result<()> {
    let (alive, mut compositor) = oneshot::channel();
    // Held until the end on X11, which has nothing to watch.
    let _alive = match Connection::connect_to_env() {
        Ok(conn) => {
            watch_compositor(conn, alive);
            None
        }
        Err(err) if is_wayland_window_session() => {
            host.tray.shutdown();
            return Err(err).context("Could not reach the Wayland compositor");
        }
        Err(_) => Some(alive),
    };
    let pill = Pill::start(runtime);
    if start_session {
        host.apply(BarEvent::Tray(TrayCommand::ToggleSession));
    }
    loop {
        host.state.bar_visible = false;
        if runtime.block_on(host.wait(&pill, &mut compositor)) == Next::Quit {
            break;
        }
        // The open window shows the same state.
        pill.show(View::Hidden);
        host.state.bar_visible = true;
        let slot = Rc::new(RefCell::new(Some(host)));
        if let Err(err) = open_window(&slot, runtime, repaint, None, true) {
            eprintln!("freefall: {err:#}");
        }
        // The next window brings its own context.
        *repaint.lock().unwrap() = None;
        match slot.take() {
            Some(returned) if !returned.quitting => host = returned,
            _ => return Ok(()),
        }
    }
    let _ = host.actions.send(BarAction::Shutdown);
    host.tray.shutdown();
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use tokio::sync::mpsc;

    use super::*;
    use crate::{bar::ConfirmRequest, options::Options, session::SessionEvent, tray::TrayHandle};

    fn host() -> (Host, mpsc::UnboundedReceiver<BarAction>) {
        let opts = Options::parse_from(["freefall", "--mode", "linux", "--bar", "--background"]);
        let (actions, sent) = mpsc::unbounded_channel();
        let host = Host {
            state: BarState::new(opts),
            actions,
            events: mpsc::unbounded_channel().1,
            tray: TrayHandle::disabled(),
            last_confirm_id: None,
            quitting: false,
        };
        (host, sent)
    }

    fn state(state: ConnectionState) -> BarEvent {
        BarEvent::Session(SessionEvent::State(state))
    }

    #[test]
    fn toggling_starts_and_stops_a_session_without_a_window() {
        let (mut host, mut sent) = host();
        assert_eq!(view(&host.state, &Notice::default()), View::Hidden);

        assert_eq!(host.apply(BarEvent::Tray(TrayCommand::ToggleSession)), None);
        assert!(matches!(sent.try_recv(), Ok(BarAction::Connect { .. })));
        assert_eq!(view(&host.state, &Notice::default()), View::Connecting);

        host.apply(state(ConnectionState::Connected));
        host.apply(BarEvent::LiveMic(Some(true)));
        host.apply(BarEvent::Session(SessionEvent::MicLevel(0.5)));
        assert_eq!(
            view(&host.state, &Notice::default()),
            View::Live { level: Some(0.5) }
        );
        host.apply(BarEvent::LiveMic(Some(false)));
        assert_eq!(
            view(&host.state, &Notice::default()),
            View::Live { level: None }
        );

        assert_eq!(host.apply(BarEvent::Tray(TrayCommand::ToggleSession)), None);
        assert!(matches!(sent.try_recv(), Ok(BarAction::Disconnect)));
        assert_eq!(view(&host.state, &Notice::default()), View::Hidden);
    }

    #[test]
    fn only_a_failed_session_leaves_a_notice_and_it_expires() {
        let (mut host, _sent) = host();
        let mut notice = Notice::default();
        let start = Instant::now();
        let error = || BarEvent::Session(SessionEvent::Log("Backend error: no grim".into()));

        host.apply(error());
        notice.observe(&host.state, start);
        assert_eq!(view(&host.state, &notice), View::Hidden);

        host.apply(state(ConnectionState::Connecting));
        notice.observe(&host.state, start);
        host.apply(error());
        host.apply(state(ConnectionState::Disconnected));
        notice.observe(&host.state, start);
        assert_eq!(
            view(&host.state, &notice),
            View::Notice("Backend error: no grim".into())
        );
        notice.observe(&host.state, start + NOTICE_DURATION);
        assert_eq!(view(&host.state, &notice), View::Hidden);
    }

    #[test]
    fn the_window_opens_on_request_and_once_per_approval_or_sign_in_code() {
        let (mut host, _sent) = host();
        assert_eq!(host.apply(BarEvent::Activate), Some(Next::OpenWindow));
        assert_eq!(
            host.apply(BarEvent::Tray(TrayCommand::ShowBar)),
            Some(Next::OpenWindow)
        );
        assert_eq!(
            host.apply(BarEvent::Tray(TrayCommand::Quit)),
            Some(Next::Quit)
        );

        assert!(!host.take_new_confirm());
        host.state.pending_confirm = Some(ConfirmRequest {
            command_id: "one".into(),
            title: "Delete?".into(),
            detail: None,
        });
        assert!(host.take_new_confirm());
        assert!(!host.take_new_confirm());

        let code = BarEvent::SignInProgress(SignInProgress::DeviceCode {
            user_code: "ABCD".into(),
            verification_url: "https://example.com".into(),
        });
        assert_eq!(host.handle(code), Some(Next::OpenWindow));
        assert_eq!(host.handle(BarEvent::LiveMic(None)), None);
    }
}
