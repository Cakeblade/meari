use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::Duration;

use meari_core::api::APP_USER_MODEL_ID;
use meari_tray::{DaemonClient, StartOutcome, daemon_program, notification_app_id, start_daemon};
use notify_rust::Notification;
use tao::event_loop::EventLoopProxy;
use windows_registry::CURRENT_USER;

use super::TrayEvent;

const POLL_INTERVAL: Duration = Duration::from_secs(5);
const START_WATCH: Duration = Duration::from_secs(5);

pub(super) enum PollCommand {
    Refresh,
    Quit,
}

#[derive(Clone, Copy)]
pub(super) enum Action {
    Open,
    Start,
    Stop,
}

#[derive(Clone)]
pub(super) struct Workers {
    state_dir: PathBuf,
    client: DaemonClient,
    proxy: EventLoopProxy<TrayEvent>,
}

impl Workers {
    pub(super) fn new(
        state_dir: PathBuf,
        client: DaemonClient,
        proxy: EventLoopProxy<TrayEvent>,
    ) -> Self {
        Self {
            state_dir,
            client,
            proxy,
        }
    }

    pub(super) fn start_polling(&self) -> io::Result<Sender<PollCommand>> {
        let (sender, receiver) = mpsc::channel();
        let workers = self.clone();
        let handle = thread::Builder::new().spawn(move || workers.poll(&receiver))?;
        drop(handle);
        Ok(sender)
    }

    fn poll(&self, commands: &Receiver<PollCommand>) {
        loop {
            let status = self.client.status(&self.state_dir);
            if self.proxy.send_event(TrayEvent::Status(status)).is_err() {
                return;
            }
            match commands.recv_timeout(POLL_INTERVAL) {
                Ok(PollCommand::Refresh) | Err(RecvTimeoutError::Timeout) => {}
                Ok(PollCommand::Quit) | Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    pub(super) fn start_action(&self, action: Action) -> io::Result<()> {
        let workers = self.clone();
        let handle = thread::Builder::new().spawn(move || {
            let result = action.perform(&workers.client, &workers.state_dir);
            drop(
                workers
                    .proxy
                    .send_event(TrayEvent::ActionFinished(action, result)),
            );
        })?;
        drop(handle);
        Ok(())
    }
}

impl Action {
    fn perform(self, client: &DaemonClient, state_dir: &Path) -> Result<(), String> {
        match self {
            Self::Open => {
                let url = client.login_url(state_dir)?;
                open::that_detached(url)
                    .map_err(|_| "could not launch the default browser".to_owned())
            }
            Self::Start => start(state_dir),
            Self::Stop => client.shutdown(state_dir),
        }
    }

    pub(super) fn failure_title(self) -> &'static str {
        match self {
            Self::Open => "Meari: could not open the dashboard",
            Self::Start => "Meari: daemon failed to start",
            Self::Stop => "Meari: could not stop the daemon",
        }
    }
}

fn start(state_dir: &Path) -> Result<(), String> {
    let tray_exe = std::env::current_exe()
        .map_err(|error| format!("could not find the tray executable: {error}"))?;
    let tray_dir = tray_exe
        .parent()
        .ok_or_else(|| "could not find the tray executable folder".to_owned())?;
    match start_daemon(&daemon_program(tray_dir), state_dir, START_WATCH) {
        StartOutcome::AlreadyRunning | StartOutcome::Started => Ok(()),
        StartOutcome::Failed(message) => Err(message),
    }
}

pub(super) fn notify(title: impl AsRef<str> + Send + 'static, body: String) {
    // Toast delivery is best effort and can block even when there is no visible toast.
    drop(thread::Builder::new().spawn(move || {
        let mut notification = Notification::new();
        notification.summary(title.as_ref()).body(&body);
        let display_name = notification_display_name().ok();
        if let Some(app_id) = notification_app_id(display_name.as_deref()) {
            notification.app_id(app_id);
        }
        drop(notification.show());
    }));
}

fn notification_display_name() -> windows_registry::Result<String> {
    let key = format!(r"Software\Classes\AppUserModelId\{APP_USER_MODEL_ID}");
    CURRENT_USER.open(key)?.get_string("DisplayName")
}
