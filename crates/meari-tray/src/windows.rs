mod worker;

use std::path::PathBuf;
use std::sync::mpsc::Sender;

use meari_core::api::DaemonStatusResponse;
use meari_tray::{
    DaemonClient, ICON_SIZE, TrayModel, TrayState, View, icon_rgba, new_issue_message,
};
use tao::event::Event;
use tao::event_loop::{ControlFlow, DeviceEventFilter, EventLoopBuilder, EventLoopProxy};
use tao::platform::run_return::EventLoopExtRunReturn as _;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{
    BadIcon, Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
};

use self::worker::{Action, PollCommand, Workers, notify};

enum TrayEvent {
    Icon(TrayIconEvent),
    Menu(MenuEvent),
    Status(Option<DaemonStatusResponse>),
    ActionFinished(Action, Result<(), String>),
}

pub(super) fn run(state_dir: PathBuf, start_daemon: bool) -> Result<(), String> {
    let client = DaemonClient::new()?;
    let mut event_loop = EventLoopBuilder::<TrayEvent>::with_user_event().build();
    event_loop.set_device_event_filter(DeviceEventFilter::Always);

    let proxy = event_loop.create_proxy();
    register_event_handlers(&proxy);
    let mut tray = Tray::new()?;
    let workers = Workers::new(state_dir, client, proxy);
    let poll = workers
        .start_polling()
        .map_err(|error| format!("could not start daemon status polling: {error}"))?;
    if start_daemon {
        tray.request_action(Action::Start, &workers, &poll);
    }

    event_loop.run_return(|event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        if let Event::UserEvent(event) = event {
            tray.on_event(event, &workers, &poll, control_flow);
        }
    });
    drop(poll.send(PollCommand::Quit));
    drop(tray);
    Ok(())
}

fn register_event_handlers(proxy: &EventLoopProxy<TrayEvent>) {
    let icon_proxy = proxy.clone();
    TrayIconEvent::set_event_handler(Some(move |event| {
        drop(icon_proxy.send_event(TrayEvent::Icon(event)));
    }));
    let menu_proxy = proxy.clone();
    MenuEvent::set_event_handler(Some(move |event| {
        drop(menu_proxy.send_event(TrayEvent::Menu(event)));
    }));
}

struct Tray {
    icon: TrayIcon,
    open: MenuItem,
    start: MenuItem,
    stop: MenuItem,
    quit: MenuItem,
    model: TrayModel,
    view: View,
}

impl Tray {
    fn new() -> Result<Self, String> {
        let model = TrayModel::new();
        let view = model.view();
        let open = MenuItem::new("Open dashboard", view.can_open, None);
        let start = MenuItem::new("Start daemon", view.can_start, None);
        let stop = MenuItem::new("Stop daemon", view.can_stop, None);
        let quit = MenuItem::new("Quit tray", true, None);
        let menu = Menu::with_items(&[
            &open,
            &start,
            &stop,
            &PredefinedMenuItem::separator(),
            &quit,
        ])
        .map_err(|error| format!("could not create the tray menu: {error}"))?;
        let icon = make_icon(view.state)
            .map_err(|error| format!("could not create the tray icon: {error}"))?;
        let icon = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_icon(icon)
            .with_tooltip(&view.tooltip)
            .build()
            .map_err(|error| format!("could not build the tray: {error}"))?;
        Ok(Self {
            icon,
            open,
            start,
            stop,
            quit,
            model,
            view,
        })
    }

    fn on_event(
        &mut self,
        event: TrayEvent,
        workers: &Workers,
        poll: &Sender<PollCommand>,
        control_flow: &mut ControlFlow,
    ) {
        match event {
            TrayEvent::Icon(event) => {
                if self.view.can_open
                    && matches!(
                        event,
                        TrayIconEvent::Click {
                            button: MouseButton::Left,
                            button_state: MouseButtonState::Up,
                            ..
                        }
                    )
                {
                    self.request_action(Action::Open, workers, poll);
                }
            }
            TrayEvent::Menu(event) => {
                let id = event.id();
                if id == self.quit.id() {
                    *control_flow = ControlFlow::Exit;
                } else if id == self.open.id() && self.view.can_open {
                    self.request_action(Action::Open, workers, poll);
                } else if id == self.start.id() && self.view.can_start {
                    self.request_action(Action::Start, workers, poll);
                } else if id == self.stop.id() && self.view.can_stop {
                    self.request_action(Action::Stop, workers, poll);
                }
            }
            TrayEvent::Status(status) => {
                if let Some(count) = self.model.on_status(status) {
                    let (title, body) = new_issue_message(count);
                    notify(title, body);
                }
                self.update_view();
            }
            TrayEvent::ActionFinished(action, result) => self.finish_action(action, result, poll),
        }
    }

    fn request_action(&mut self, action: Action, workers: &Workers, poll: &Sender<PollCommand>) {
        if matches!(action, Action::Start) {
            self.model.on_start_requested();
            self.update_view();
        }
        if let Err(error) = workers.start_action(action) {
            let message = format!("could not start the action thread: {error}");
            self.finish_action(action, Err(message), poll);
        }
    }

    fn finish_action(
        &mut self,
        action: Action,
        result: Result<(), String>,
        poll: &Sender<PollCommand>,
    ) {
        let failure = result.err();
        if matches!(action, Action::Start) {
            self.model.on_start_finished(failure.clone());
            self.update_view();
        }
        if let Some(message) = failure {
            notify(action.failure_title(), message);
        }
        if matches!(action, Action::Start | Action::Stop) {
            drop(poll.send(PollCommand::Refresh));
        }
    }

    fn update_view(&mut self) {
        let view = self.model.view();
        if view.state != self.view.state
            && let Ok(icon) = make_icon(view.state)
            && self.icon.set_icon(Some(icon)).is_ok()
        {
            self.view.state = view.state;
        }
        if view.tooltip != self.view.tooltip && self.icon.set_tooltip(Some(&view.tooltip)).is_ok() {
            self.view.tooltip = view.tooltip;
        }
        if view.can_open != self.view.can_open {
            self.open.set_enabled(view.can_open);
            self.view.can_open = view.can_open;
        }
        if view.can_start != self.view.can_start {
            self.start.set_enabled(view.can_start);
            self.view.can_start = view.can_start;
        }
        if view.can_stop != self.view.can_stop {
            self.stop.set_enabled(view.can_stop);
            self.view.can_stop = view.can_stop;
        }
    }
}

fn make_icon(state: TrayState) -> Result<Icon, BadIcon> {
    Icon::from_rgba(icon_rgba(state), ICON_SIZE, ICON_SIZE)
}
