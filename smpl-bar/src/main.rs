mod panel;
mod providers;
mod sni;
mod system;

use chrono::Local;
use i_slint_backend_winit::winit::dpi::LogicalSize;
use i_slint_backend_winit::WinitWindowAccessor;
use panel::{PanelGeometry, PanelReservation, PanelUpdate, X11Panel};
use providers::{ProviderAction, ProviderHandle, ProviderState};
use serde::Deserialize;
use slint::{Image, ModelRc, PhysicalPosition, VecModel, WindowPosition};
use smpl_common::theme::{self, ThemePalette, ThemeRole};
use smpl_shell::compositor::{self, Action, CompositorHandle};
use smpl_shell::config::{
    self, BarConfigFile, ClockDateFormat, ClockFormat, ConfigPaths, Module, PanelEdge, PanelMode,
    WorkspaceStyle,
};
use smpl_shell::ipc::{self, Popup, PopupDirection, Request, Response, Server};
use smpl_shell::launch;
use smpl_shell::monitor::{CompositorKind, CompositorState, Window};
use smpl_shell::telemetry::Telemetry;
use sni::{SniAction, SniHandle, SniSnapshot, TrayIcon};
use std::cell::{Cell, RefCell};
use std::io;
use std::path::Path;
use std::process::{Child, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};
use system::{SystemSampler, SystemState, UsbDevice};

slint::include_modules!();

const INITIAL_WIDTH: f64 = 1600.0;
const BAR_CROSS_AXIS_SIZE: usize = 32;
const CONTROL_INTERVAL: Duration = Duration::from_millis(50);
const BRIGHTNESS_DEBOUNCE: Duration = Duration::from_millis(120);
const PROCESS_SAMPLE_INTERVAL: Duration = Duration::from_secs(5);
const APP_ID: &str = "smpl-bar";
const PREVIEW_APP_ID: &str = "smpl-bar-preview";

fn preview_app_id(preview: bool, compositor: CompositorKind) -> Result<&'static str, io::Error> {
    if preview && compositor != CompositorKind::Hyprland {
        return Err(io::Error::other(format!(
            "preview requires Hyprland; {} cannot safely place a side-by-side bar",
            compositor.as_str()
        )));
    }
    Ok(if preview { PREVIEW_APP_ID } else { APP_ID })
}

fn duplicate_handoff(hidden: bool) -> Option<Request> {
    (!hidden).then_some(Request::Show)
}

fn main() {
    if let Err(error) = real_main() {
        eprintln!("smpl-bar: {error}");
        std::process::exit(1);
    }
}

fn real_main() -> Result<(), Box<dyn std::error::Error>> {
    configure_allocator();
    let arguments = Arguments::parse(std::env::args().skip(1))?;
    if arguments.version {
        println!("smpl-bar v{}", env!("CARGO_PKG_VERSION"));
        println!(
            "features: resident hyprland x11 niri typed-config layer-reservation ewmh-strut telemetry sni"
        );
        return Ok(());
    }
    let paths = config_path()?;
    let config = config::load(&paths)?;
    if arguments.check {
        let mut sampler = SystemSampler::new();
        let system = sampler.sample();
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "config": config,
                "compositor": compositor::detect().as_str(),
                "modules": module_names(&config),
                "system": system_summary(&system),
                "ipc": ipc::socket_path(),
            }))?
        );
        return Ok(());
    }
    if let Some(request) = arguments.control_request {
        return control_existing(request);
    }
    run_resident(config, paths, arguments.hidden, arguments.preview)
}

fn config_path() -> Result<ConfigPaths, io::Error> {
    ConfigPaths::from_env()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME must be an absolute path"))
}

fn configure_allocator() {
    // Keep the resident process from creating one large glibc arena per
    // short-lived helper thread. The compositor adapter and module probe are
    // serialized and do not benefit from allocator parallelism.
    // SAFETY: mallopt accepts the documented GNU integer tuning keys.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
        libc::mallopt(libc::M_TRIM_THRESHOLD, 64 * 1024);
        libc::mallopt(libc::M_TOP_PAD, 0);
    }
}

fn control_existing(request: Request) -> Result<(), Box<dyn std::error::Error>> {
    let socket = ipc::socket_path().ok_or_else(|| io::Error::other("XDG runtime unavailable"))?;
    let response = ipc::send(&socket, &request)?;
    if !response.ok {
        return Err(
            io::Error::other(response.error.unwrap_or_else(|| "control failed".into())).into(),
        );
    }
    if let Some(status) = response.status {
        println!("{}", serde_json::to_string(&status)?);
    }
    Ok(())
}

fn run_resident(
    config: BarConfigFile,
    paths: ConfigPaths,
    hidden: bool,
    preview: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let process_started = Instant::now();
    let compositor_kind = compositor::detect();
    let app_id = preview_app_id(preview, compositor_kind)?;
    let socket =
        ipc::socket_path_for(app_id).ok_or_else(|| io::Error::other("XDG runtime unavailable"))?;
    let server = match Server::bind(&socket) {
        Ok(server) => server,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let Some(request) = duplicate_handoff(hidden) else {
                return Ok(());
            };
            let response = ipc::send(&socket, &request)?;
            if !response.ok {
                return Err(io::Error::other(
                    response
                        .error
                        .unwrap_or_else(|| "resident handoff failed".into()),
                )
                .into());
            }
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let telemetry = Telemetry::from_env("smpl-bar");
    telemetry.emit(
        "config_loaded",
        [
            ("workspace_count", serde_json::json!(config.workspace_count)),
            ("modules", serde_json::json!(module_names(&config))),
        ],
    );
    telemetry.emit(
        "ipc_bound",
        [(
            "path",
            serde_json::json!(server.path().display().to_string()),
        )],
    );

    smpl_common::init(app_id, INITIAL_WIDTH, BAR_CROSS_AXIS_SIZE as f64)?;
    slint::set_xdg_app_id(app_id)?;
    telemetry.emit(
        "backend_initialized",
        [("renderer", serde_json::json!("skia-software"))],
    );
    let bar = BarWindow::new()?;
    bar.set_window_title_label(panel_title(&config, preview).into());
    let mut ui_state = UiState::new(config, paths);
    ui_state.preview = preview;
    let state = Rc::new(RefCell::new(ui_state));
    let popups = Rc::new(RefCell::new(PopupWindows::default()));
    let children = Rc::new(RefCell::new(Vec::<Child>::new()));
    let panel_reservation = Rc::new(PanelReservation::spawn());
    state.borrow_mut().x11_panel = (compositor_kind == CompositorKind::X11)
        .then(X11Panel::connect)
        .flatten();
    let compositor = Rc::new(compositor::spawn(
        state.borrow().config.clone(),
        telemetry.clone(),
    ));
    let server = Rc::new(RefCell::new(server));
    let telemetry = Rc::new(telemetry);
    let sni = Rc::new(SniHandle::spawn((*telemetry).clone()));
    let providers = Rc::new(ProviderHandle::spawn((*telemetry).clone()));

    bind_bar_callbacks(&bar, &state, &children, &compositor, &sni, &providers);
    apply_config(&bar, &state.borrow().config);
    apply_system(&bar, &state.borrow().system, &state.borrow().config);
    apply_compositor(&bar, &state.borrow().compositor, &state.borrow().config);
    install_render_telemetry(bar.window(), &telemetry, None);

    let state_for_theme = state.clone();
    let bar_weak = bar.as_weak();
    let bar_theme = theme::watch(ThemeRole::Application, move |palette| {
        state_for_theme.borrow_mut().app_theme = palette.clone();
        if let Some(bar) = bar_weak.upgrade() {
            apply_app_theme(&bar, palette);
        }
    });
    let popups_for_theme = popups.clone();
    let state_for_popup_theme = state.clone();
    let popup_theme = theme::watch(ThemeRole::Popup, move |palette| {
        state_for_popup_theme.borrow_mut().popup_theme = palette.clone();
        apply_popup_theme(&popups_for_theme.borrow(), palette);
    });

    let mut tick = Instant::now();
    let mut last_sample = Instant::now() - PROCESS_SAMPLE_INTERVAL;
    let mut trimmed_heap = false;
    let preview_shown = Rc::new(Cell::new(false));
    let control_timer = slint::Timer::default();
    let bar_weak = bar.as_weak();
    control_timer.start(slint::TimerMode::Repeated, CONTROL_INTERVAL, {
        let state = state.clone();
        let popups = popups.clone();
        let children = children.clone();
        let compositor = compositor.clone();
        let server = server.clone();
        let telemetry = telemetry.clone();
        let preview_shown = preview_shown.clone();
        let panel_reservation = panel_reservation.clone();
        let sni = sni.clone();
        let providers = providers.clone();
        move || {
            let loop_started = Instant::now();
            let loop_gap = tick.elapsed();
            tick = Instant::now();
            if loop_gap > Duration::from_millis(120) {
                telemetry.emit(
                    "loop_stall",
                    [("late_us", serde_json::json!(loop_gap.as_micros()))],
                );
            }
            if let Some(bar) = bar_weak.upgrade() {
                if let Some(snapshot) = compositor.latest() {
                    state.borrow_mut().apply_compositor_snapshot(snapshot);
                    let snapshot = state.borrow().compositor.clone();
                    let config = state.borrow().config.clone();
                    apply_compositor(&bar, &snapshot, &config);
                    let geometry = fit_bar_to_monitor(&bar, &snapshot, &config, preview);
                    if geometry.is_some() && preview && !preview_shown.replace(true) {
                        let _ = bar.show();
                        bar.window().request_redraw();
                        telemetry.emit("preview_geometry_ready", []);
                    }
                }
                synchronize_panel(
                    &bar,
                    &state,
                    &compositor,
                    &panel_reservation,
                    preview,
                    &telemetry,
                );
                let revision = state.borrow().sni_revision;
                if let Some(snapshot) = sni.changed_since(revision) {
                    state.borrow_mut().sni_revision = snapshot.revision;
                    state.borrow_mut().sni_status = snapshot.status.clone();
                    let unrecolored = apply_sni(&bar, &snapshot);
                    state
                        .borrow_mut()
                        .sni_status
                        .unrecolored_icons
                        .clone_from(&unrecolored);
                    for title in unrecolored {
                        telemetry.emit(
                            "sni_icon_not_recolored",
                            [
                                ("title", serde_json::json!(title)),
                                (
                                    "reason",
                                    serde_json::json!(
                                        "colored or raster format; original pixels retained"
                                    ),
                                ),
                            ],
                        );
                    }
                    if let Some(menu) = snapshot.menu {
                        open_tray_menu(
                            &menu,
                            state.clone(),
                            &popups,
                            &compositor,
                            &sni,
                            &telemetry,
                        );
                    }
                }
                let provider_revision = state.borrow().provider_revision;
                let provider_changed = providers.changed_since(provider_revision);
                if let Some(snapshot) = provider_changed {
                    state.borrow_mut().provider_revision = snapshot.revision;
                    state.borrow_mut().provider_state = snapshot.state;
                    state.borrow_mut().provider_error = snapshot.error;
                    if let Some(sheet) = snapshot.keypad_sheet {
                        if let Err(error) =
                            apply_keypad_sheet(&sheet, &state, &popups, &compositor, &telemetry)
                        {
                            state.borrow_mut().provider_error = error;
                        }
                    }
                }
                state.borrow_mut().refresh_system();
                let system = state.borrow().system.clone();
                apply_system(&bar, &system, &state.borrow().config);
                if let Some(ui) = &popups.borrow().quick {
                    if !ui.get_volume_dragging() {
                        ui.set_volume(system.volume.into());
                    }
                    ui.set_volume_muted(system.volume_muted);
                    ui.set_dnd_on(system.notifications_paused);
                    ui.set_wifi_available(system.wifi_available);
                    ui.set_wifi_on(system.wifi_on);
                    ui.set_bluetooth_available(system.bluetooth_available);
                    ui.set_bluetooth_on(system.bluetooth_on);
                    ui.set_bluetooth_label(if system.bluetooth_on { "On" } else { "Off" }.into());
                    ui.set_wired_available(system.wired_available);
                    ui.set_wired_on(system.wired);
                    ui.set_vpn_on(system.vpn);
                    ui.set_airplane_on(system.airplane);
                    ui.set_nightlight_on(system.nightlight);
                    if !ui.get_brightness_dragging() {
                        ui.set_brightness(system.brightness.into());
                    }
                    ui.set_network_label(
                        if system.ssid.is_empty() {
                            if system.wifi_on {
                                "Connected".to_owned()
                            } else {
                                "Off".to_owned()
                            }
                        } else {
                            system.ssid.clone()
                        }
                        .into(),
                    );
                }
                state.borrow_mut().reap_quick_commands();
                state.borrow_mut().poll_brightness_write();
                reap_children(&mut children.borrow_mut());
                let requests = server.borrow().drain();
                for (request, mut stream) in requests {
                    let response = handle_request(
                        request,
                        &bar,
                        &state,
                        &popups,
                        &children,
                        &compositor,
                        &telemetry,
                    );
                    let _ = ipc::write_response(&mut stream, &response);
                }
                observe_wayland_window(&bar, &state, app_id, &telemetry);
            }
            if last_sample.elapsed() >= PROCESS_SAMPLE_INTERVAL {
                last_sample = Instant::now();
                telemetry.emit_process_sample("periodic");
            }
            if !trimmed_heap && last_sample.elapsed() >= Duration::from_secs(1) {
                trimmed_heap = true;
                trim_allocator_caches();
                telemetry.emit("allocator_trim", []);
            }
            let work = loop_started.elapsed();
            if work > Duration::from_millis(8) {
                telemetry.emit(
                    "ui_poll_work",
                    [("duration_us", serde_json::json!(work.as_micros()))],
                );
            }
        }
    });

    if hidden {
        telemetry.emit("resident_hidden", []);
    } else if !preview {
        resize_bar_window(bar.window(), INITIAL_WIDTH, BAR_CROSS_AXIS_SIZE as f64);
        bar.show()?;
        bar.window().request_redraw();
        if telemetry.enabled() {
            let weak = bar.as_weak();
            let paint_telemetry = telemetry.clone();
            slint::Timer::single_shot(Duration::from_millis(25), move || {
                if let Some(bar) = weak.upgrade() {
                    record_snapshot_paint(
                        bar.window(),
                        &paint_telemetry,
                        process_started,
                        "first_paint",
                    );
                }
            });
        }
        telemetry.emit("first_map_requested", []);
        telemetry.emit_process_sample("bar_shown");
    }
    let _theme_lifetimes = (bar_theme, popup_theme);
    slint::run_event_loop_until_quit()?;
    telemetry.emit("process_exit", []);
    Ok(())
}

fn bind_bar_callbacks(
    bar: &BarWindow,
    state: &Rc<RefCell<UiState>>,
    children: &Rc<RefCell<Vec<Child>>>,
    compositor: &Rc<CompositorHandle>,
    sni: &Rc<SniHandle>,
    providers: &Rc<ProviderHandle>,
) {
    let popup_coordinator = Rc::new(PopupCoordinator::new(children.clone()));
    let start = popup_coordinator.clone();
    bar.on_open_start(move || start.request(PopupTarget::Start));
    let compositor_action = compositor.clone();
    bar.on_select_workspace(move |workspace| {
        compositor_action.send(Action::SelectWorkspace(workspace));
    });
    let overview = popup_coordinator.clone();
    bar.on_open_overview(move || overview.request(PopupTarget::WorkspaceOverview));
    let quick = popup_coordinator.clone();
    bar.on_open_quick_settings(move || quick.request(PopupTarget::QuickSettings));
    let usb = popup_coordinator.clone();
    bar.on_open_usb(move || usb.request(PopupTarget::Usb));
    let keypad_providers = providers.clone();
    bar.on_open_keypad(move || {
        keypad_providers.send(ProviderAction::ToggleCheatsheet);
    });
    let sync_children = children.clone();
    bar.on_open_sync(move || spawn(&sync_children, ["sync-center-gui"]));
    let dictation_children = children.clone();
    bar.on_toggle_dictation(move || spawn(&dictation_children, ["dictation-toggle"]));
    let keyboard_compositor = compositor.clone();
    bar.on_next_keyboard(move || keyboard_compositor.send(Action::NextKeyboardLayout));
    let keyboard_children = children.clone();
    bar.on_open_keyboard_settings(move || {
        spawn(&keyboard_children, ["smplos-settings", "keyboard"])
    });
    let calendar = popup_coordinator.clone();
    bar.on_open_calendar(move || calendar.request(PopupTarget::Calendar));
    let notifications = popup_coordinator.clone();
    bar.on_open_notifications(move || notifications.request(PopupTarget::Notifications));
    let clear_children = children.clone();
    bar.on_clear_notifications(move || spawn(&clear_children, ["dunstctl", "history-clear"]));
    let volume_children = children.clone();
    let state_volume = state.clone();
    let bar_weak = bar.as_weak();
    bar.on_volume_scroll(move |delta| {
        let direction = if delta < 0.0 { "up" } else { "down" };
        state_volume.borrow_mut().system.volume = state_volume
            .borrow()
            .system
            .volume
            .saturating_add_signed(if direction == "up" { 5 } else { -5 });
        spawn(&volume_children, ["volume-ctl", direction, "5"]);
        if let Some(bar) = bar_weak.upgrade() {
            apply_system(
                &bar,
                &state_volume.borrow().system,
                &state_volume.borrow().config,
            );
        }
    });
    let activate = sni.clone();
    bar.on_sni_activate(move |key| {
        activate.send(SniAction::Activate {
            key: key.to_string(),
            x: 0,
            y: 0,
        });
    });
    let secondary = sni.clone();
    bar.on_sni_secondary(move |key| {
        secondary.send(SniAction::Secondary {
            key: key.to_string(),
            x: 0,
            y: 0,
        });
    });
    let scroll = sni.clone();
    bar.on_sni_scroll(move |key, delta| {
        scroll.send(SniAction::Scroll {
            key: key.to_string(),
            delta: delta.round() as i32,
            horizontal: false,
        });
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PopupTarget {
    Start,
    QuickSettings,
    Usb,
    WorkspaceOverview,
    Calendar,
    Notifications,
}

impl PopupTarget {
    fn argument(self) -> &'static str {
        match self {
            Self::Start => "start-menu",
            Self::QuickSettings => "quick-settings",
            Self::Usb => "usb-popup",
            Self::WorkspaceOverview => "workspace-overview",
            Self::Calendar => "calendar-popup",
            Self::Notifications => "notification-hub",
        }
    }
}

struct PopupCoordinator {
    children: Rc<RefCell<Vec<Child>>>,
}

impl PopupCoordinator {
    fn new(children: Rc<RefCell<Vec<Child>>>) -> Self {
        Self { children }
    }

    fn request(&self, target: PopupTarget) {
        if target == PopupTarget::Start {
            toggle_start_menu_after_global_close();
            return;
        }
        spawn(&self.children, ["popup-toggle", target.argument()]);
    }
}

fn toggle_start_menu_after_global_close() {
    let _ = std::thread::Builder::new()
        .name("popup-coordinator".into())
        .spawn(move || {
            if let Err(error) = launch::close_popups() {
                eprintln!("smpl-bar: cannot close popups before Start Menu: {error}");
                return;
            }
            if let Err(error) = signal_start_menu(libc::SIGUSR1) {
                let mut command = launch::command("toggle-start-menu");
                command
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
                if let Err(fallback) = command.spawn() {
                    eprintln!(
                        "smpl-bar: cannot toggle resident start menu ({error}) or launch fallback ({fallback})"
                    );
                }
            }
        });
}

fn signal_start_menu(signal: libc::c_int) -> io::Result<()> {
    let runtime = ipc_runtime();
    let path = runtime.join("smplos/start-menu.pid");
    let metadata = std::fs::symlink_metadata(&path)?;
    if !metadata.file_type().is_file() {
        return Err(io::Error::other("start-menu pidfile is not a regular file"));
    }
    if metadata.len() > 64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "start-menu pidfile is unreasonably large",
        ));
    }
    let source = std::fs::read_to_string(&path)?;
    let pid = source
        .trim()
        .parse::<libc::pid_t>()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if pid <= 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid start-menu pid",
        ));
    }
    let process = format!("/proc/{pid}");
    if std::fs::read_to_string(format!("{process}/comm"))?
        .trim()
        .ne("start-menu")
    {
        return Err(io::Error::other("start-menu pid does not own the process"));
    }
    if !process_uid(&process)?.is_some_and(|uid| uid == unsafe { libc::getuid() }) {
        return Err(io::Error::other("start-menu pid belongs to another user"));
    }
    // SAFETY: kill targets one validated positive PID from the user's private
    // runtime pidfile, and refuses reused/unowned processes above.
    if unsafe { libc::kill(pid, signal) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn ipc_runtime() -> std::path::PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| {
            std::path::PathBuf::from(format!("/run/user/{}", unsafe { libc::getuid() }))
        })
}

fn process_uid(process: &str) -> io::Result<Option<libc::uid_t>> {
    let status = std::fs::read_to_string(Path::new(process).join("status"))?;
    Ok(status.lines().find_map(|line| {
        line.strip_prefix("Uid:")
            .and_then(|value| value.split_whitespace().next())
            .and_then(|value| value.parse().ok())
    }))
}

fn handle_request(
    request: Request,
    bar: &BarWindow,
    state: &Rc<RefCell<UiState>>,
    popups: &Rc<RefCell<PopupWindows>>,
    children: &Rc<RefCell<Vec<Child>>>,
    compositor: &Rc<CompositorHandle>,
    telemetry: &Rc<Telemetry>,
) -> Response {
    match request {
        Request::Show => {
            let _ = bar.show();
            Response::ok(None)
        }
        Request::Hide => {
            popups.borrow_mut().close_all();
            let _ = bar.hide();
            Response::ok(None)
        }
        Request::Toggle => {
            let visible = bar.window().is_visible();
            let _ = if visible {
                popups.borrow_mut().close_all();
                bar.hide()
            } else {
                bar.show()
            };
            Response::ok(None)
        }
        Request::Apply => match reload_state_config(state) {
            Ok(config) => {
                let (preview, compositor_state) = {
                    let state = state.borrow();
                    (state.preview, state.compositor.clone())
                };
                bar.set_window_title_label(panel_title(&config, preview).into());
                apply_config(bar, &config);
                apply_compositor(bar, &compositor_state, &config);
                telemetry.emit("config_reloaded", []);
                Response::ok(None)
            }
            Err(error) => Response::error(error.to_string()),
        },
        Request::ClosePopups => {
            popups.borrow_mut().close_all();
            Response::ok(None)
        }
        Request::Popup { name, direction } => {
            match name {
                Popup::QuickSettings => {
                    if popups
                        .borrow()
                        .quick
                        .as_ref()
                        .is_some_and(|window| window.window().is_visible())
                    {
                        popups.borrow_mut().close_all();
                    } else {
                        open_quick_settings(state, popups, children, compositor, telemetry);
                    }
                }
                Popup::Usb => open_usb(state, popups, children, compositor, telemetry),
                Popup::WorkspaceOverview => {
                    open_overview(state, popups, children, compositor, telemetry)
                }
                Popup::KeypadCheatsheet => {
                    let sheet = match retained_keypad_sheet(state) {
                        Ok(sheet) => sheet,
                        Err(error) => return Response::error(error),
                    };
                    if let Err(error) =
                        apply_keypad_sheet(&sheet, state, popups, compositor, telemetry)
                    {
                        return Response::error(error);
                    }
                }
                Popup::WindowSwitcher => {
                    if let Err(error) = open_window_switcher(
                        direction.unwrap_or(PopupDirection::Next),
                        state,
                        popups,
                        compositor,
                        telemetry,
                    ) {
                        return Response::error(error);
                    }
                }
            }

            Response::ok(None)
        }
        Request::Identify => {
            open_identify(state, popups, compositor, telemetry);
            Response::ok(None)
        }
        Request::SetKeypadPresent { present } => {
            {
                let mut state = state.borrow_mut();
                state.keypad_override = Some(present);
                state.system.keypad_present = present;
            }
            apply_system(bar, &state.borrow().system, &state.borrow().config);
            Response::ok(None)
        }
        Request::KeypadSheet { sheet } => {
            state.borrow_mut().keypad_sheet = Some(sheet.clone());
            match apply_keypad_sheet(&sheet, state, popups, compositor, telemetry) {
                Ok(()) => Response::ok(None),
                Err(error) => Response::error(error),
            }
        }

        Request::TelemetrySample => {
            telemetry.emit_process_sample("ipc");
            Response::ok(None)
        }
        Request::Status => Response::ok(Some(status_json(state))),
        Request::Quit => {
            compositor.send(Action::Quit);
            let _ = slint::quit_event_loop();
            Response::ok(None)
        }
    }
}

fn retained_keypad_sheet(state: &Rc<RefCell<UiState>>) -> Result<serde_json::Value, &'static str> {
    state
        .borrow()
        .keypad_sheet
        .clone()
        .ok_or("no keypad cheatsheet is available")
}

fn apply_config(bar: &BarWindow, config: &BarConfigFile) {
    let modules: std::collections::HashSet<_> =
        config.left.iter().chain(&config.right).copied().collect();
    let contains = |module| modules.contains(&module);
    bar.set_show_start(contains(Module::Start));
    bar.set_show_workspaces(contains(Module::Workspaces));
    bar.set_show_title(contains(Module::WindowTitle));
    bar.set_show_usb(contains(Module::Usb));
    bar.set_show_keypad(contains(Module::Keypad));
    bar.set_show_sync(contains(Module::Sync));
    bar.set_show_dictation(contains(Module::Dictation));
    bar.set_show_keyboard(contains(Module::Keyboard));
    bar.set_show_bluetooth(contains(Module::Bluetooth));
    bar.set_show_wifi(contains(Module::Wifi));
    bar.set_show_network(contains(Module::Network));
    bar.set_show_volume(contains(Module::Volume));
    bar.set_show_battery(contains(Module::Battery));
    bar.set_show_sni(contains(Module::Sni));
    bar.set_show_clock(contains(Module::Clock));
    bar.set_show_notifications(contains(Module::Notifications));
    bar.set_workspace_squares(config.workspace_style == WorkspaceStyle::Squares);
    bar.set_workspace_spacing(config.workspace_spacing as f32);
    bar.set_workspace_center(matches!(
        config.workspace_position,
        config::WorkspacePosition::Center
    ));
    bar.set_vertical(matches!(config.edge, PanelEdge::Left | PanelEdge::Right));
    update_clock(bar, config);
}

fn apply_system(bar: &BarWindow, system: &SystemState, config: &BarConfigFile) {
    bar.set_battery_visible(system.battery_present);
    bar.set_battery(system.battery_level.into());
    bar.set_battery_low(system.battery_low);
    bar.set_battery_charging(system.battery_charging);
    bar.set_volume(system.volume.into());
    bar.set_volume_muted(system.volume_muted);
    bar.set_usb_visible(!system.usb.is_empty());
    bar.set_keypad_visible(system.keypad_present);
    bar.set_sync_visible(system.sync_active);
    bar.set_dictation_visible(system.dictation_available);
    bar.set_wifi_available(system.wifi_available);
    bar.set_wifi_on(system.wifi_on);
    bar.set_network_online(system.online);
    bar.set_vpn_on(system.vpn);
    bar.set_bluetooth_available(system.bluetooth_available);
    bar.set_bluetooth_on(system.bluetooth_on);
    bar.set_notification_count(system.notification_count as i32);
    bar.set_notifications_paused(system.notifications_paused);
    update_clock(bar, config);
}

fn apply_provider_state(system: &mut SystemState, provider: &ProviderState) {
    if let Some(value) = provider.wifi_available {
        system.wifi_available = value;
    }
    if let Some(value) = provider.wifi_on {
        system.wifi_on = value;
    }
    if let Some(value) = provider.wired_available {
        system.wired_available = value;
    }
    if let Some(value) = provider.wired {
        system.wired = value;
    }
    if let Some(value) = provider.online {
        system.online = value;
    }
    if let Some(value) = provider.vpn {
        system.vpn = value;
    }
    if let Some(value) = provider.ssid.as_ref() {
        system.ssid = value.clone();
    }
    if let Some(value) = provider.bluetooth_available {
        system.bluetooth_available = value;
    }
    if let Some(value) = provider.bluetooth_on {
        system.bluetooth_on = value;
    }
    if let Some(value) = provider.airplane {
        system.airplane = value;
    }
    if let Some(value) = provider.nightlight {
        system.nightlight = value;
    }
    if let Some(value) = provider.volume {
        system.volume = value;
    }
    if let Some(value) = provider.volume_muted {
        system.volume_muted = value;
    }
    if let Some(value) = provider.notification_count {
        system.notification_count = value;
    }
    if let Some(value) = provider.notifications_paused {
        system.notifications_paused = value;
    }
    if let Some(value) = provider.sync_active {
        system.sync_active = value;
    }
    if let Some(value) = provider.keypad_present {
        system.keypad_present = value;
    }
    if provider.airplane.is_none() {
        system.airplane = system.wifi_available && !system.wifi_on && !system.bluetooth_on;
    }
}

fn apply_compositor(bar: &BarWindow, state: &CompositorState, config: &BarConfigFile) {
    bar.set_window_title(state.active_window_title.clone().into());
    bar.set_compositor(state.kind.as_str().into());
    bar.set_monitor_label(
        if state.focused_monitor.is_empty() {
            state
                .monitors
                .first()
                .map(|monitor| monitor.connector.as_str())
                .unwrap_or("WS")
        } else {
            &state.focused_monitor
        }
        .into(),
    );
    bar.set_keyboard_code(state.keyboard.code.clone().into());
    bar.set_keyboard_visible(state.keyboard.visible);
    let workspaces: Vec<_> = state
        .workspace_for_bar(config.workspace_count)
        .into_iter()
        .map(|workspace| WorkspaceUi {
            id: workspace.id,
            label: workspace.label(config.workspace_style).into(),
            occupied: workspace.occupied,
            visible: workspace.visible,
            focused: workspace.focused,
            temporary: workspace.temporary,
        })
        .collect();
    bar.set_workspaces(ModelRc::new(VecModel::from_slice(&workspaces)));
}

fn apply_sni(bar: &BarWindow, snapshot: &SniSnapshot) -> Vec<String> {
    let mut unrecolored = Vec::new();
    let items: Vec<_> = snapshot
        .items
        .iter()
        .filter(|item| item.visible())
        .map(|item| {
            let (icon_image, has_icon) = tray_image(&item.icon);
            let (overlay_image, has_overlay) = tray_image(&item.overlay);
            let themed_icon = has_icon && item.icon.is_recolorable();
            let title = if item.title.trim().is_empty() {
                item.id.clone()
            } else {
                item.title.clone()
            };
            if has_icon && !themed_icon {
                unrecolored.push(title.clone());
            }
            TrayItemUi {
                key: item.key.clone().into(),
                title: title.into(),
                icon_image,
                has_icon,
                themed_icon,
                overlay_image,
                has_overlay,
                attention: item.needs_attention(),
                item_is_menu: item.item_is_menu,
            }
        })
        .collect();
    bar.set_sni_items(ModelRc::new(VecModel::from_slice(&items)));
    unrecolored
}

fn tray_image(icon: &TrayIcon) -> (Image, bool) {
    match icon {
        TrayIcon::Empty => (Image::default(), false),
        TrayIcon::File(path) => Image::load_from_path(path)
            .map(|image| (image, true))
            .unwrap_or_else(|_| (Image::default(), false)),
        TrayIcon::Pixmap {
            width,
            height,
            rgba,
        } => {
            let mut buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(*width, *height);
            if buffer.make_mut_bytes().len() != rgba.len() {
                return (Image::default(), false);
            }
            buffer.make_mut_bytes().copy_from_slice(rgba);
            (Image::from_rgba8(buffer), true)
        }
    }
}

fn trim_allocator_caches() {
    // The IPC snapshots and first module probe allocate short-lived JSON and
    // command buffers. Releasing glibc's top chunk keeps a resident preload
    // from retaining those one-time pages.
    // SAFETY: malloc_trim has no pointer arguments and is process-local.
    unsafe {
        libc::malloc_trim(0);
    }
}

fn fit_bar_to_monitor(
    bar: &BarWindow,
    state: &CompositorState,
    config: &BarConfigFile,
    preview: bool,
) -> Option<PanelGeometry> {
    let monitor = state.primary_monitor()?;
    let mut geometry = PanelGeometry::for_monitor(
        monitor,
        config.edge,
        config.mode,
        config.margin,
        BAR_CROSS_AXIS_SIZE,
    );
    if preview {
        if matches!(config.edge, PanelEdge::Left | PanelEdge::Right) {
            geometry.height = (geometry.height as f64 * 0.72).round().max(480.0) as u32;
            geometry.x = monitor.x + config.preview_offset_y as i32;
        } else {
            geometry.width = (geometry.width as f64 * 0.72).round().max(640.0) as u32;
            geometry.y = monitor.y + config.preview_offset_y as i32;
        }
    }
    resize_bar_window(bar.window(), geometry.width as f64, geometry.height as f64);
    if preview {
        set_window_position(bar.window(), geometry.x, geometry.y);
    }
    Some(geometry)
}

fn panel_title(config: &BarConfigFile, preview: bool) -> String {
    if preview {
        return "smpl-bar-preview".to_owned();
    }
    if config.edge == PanelEdge::Bottom && config.mode == PanelMode::Pinned {
        return APP_ID.to_owned();
    }
    format!(
        "smpl-bar:panel-{}-{}",
        match config.edge {
            PanelEdge::Top => "top",
            PanelEdge::Bottom => "bottom",
            PanelEdge::Left => "left",
            PanelEdge::Right => "right",
        },
        match config.mode {
            PanelMode::Pinned => "pinned",
            PanelMode::Floating => "floating",
        }
    )
}

fn set_window_position(window: &slint::Window, x: i32, y: i32) {
    window.set_position(WindowPosition::Physical(PhysicalPosition::new(x, y)));
}

fn observe_wayland_window(
    window: &BarWindow,
    state: &Rc<RefCell<UiState>>,
    app_id: &str,
    telemetry: &Rc<Telemetry>,
) {
    use i_slint_backend_winit::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let token = window.window().with_winit_window(
        |native: &i_slint_backend_winit::winit::window::Window| {
            native
                .window_handle()
                .ok()
                .and_then(|handle| match handle.as_raw() {
                    RawWindowHandle::Wayland(handle) => Some(handle.surface.as_ptr() as usize),
                    _ => None,
                })
        },
    );
    let token = token.flatten();
    let mut state = state.borrow_mut();
    if state.wayland_window_token == token {
        return;
    }
    let previous = state.wayland_window_token;
    state.wayland_window_token = token;
    if previous.is_some() && token.is_none() {
        telemetry.emit(
            "wayland_window_destroyed",
            [("app_id", serde_json::json!(app_id))],
        );
    } else if let Some(token) = token {
        let recreated = state.wayland_window_seen;
        state.wayland_window_seen = true;
        telemetry.emit(
            "wayland_window_created",
            [
                ("app_id", serde_json::json!(app_id)),
                ("surface_token", serde_json::json!(token as u64)),
                ("recreated", serde_json::json!(recreated)),
            ],
        );
    }
}

fn synchronize_panel(
    bar: &BarWindow,
    state: &Rc<RefCell<UiState>>,
    compositor: &Rc<CompositorHandle>,
    reservation: &Rc<PanelReservation>,
    preview: bool,
    telemetry: &Rc<Telemetry>,
) {
    let Some(geometry) = ({
        let state = state.borrow();
        state.compositor.primary_monitor().map(|monitor| {
            PanelGeometry::for_monitor(
                monitor,
                state.config.edge,
                state.config.mode,
                state.config.margin,
                BAR_CROSS_AXIS_SIZE,
            )
        })
    }) else {
        return;
    };
    let update = PanelUpdate {
        geometry: geometry.clone(),
        visible: !preview && bar.window().is_visible(),
    };
    let changed = {
        let mut state = state.borrow_mut();
        if state.panel_update.as_ref() == Some(&update) {
            false
        } else {
            state.panel_update = Some(update.clone());
            true
        }
    };
    if changed {
        telemetry.emit(
            "panel_contract",
            [
                ("visible", serde_json::json!(update.visible)),
                ("monitor", serde_json::json!(geometry.monitor)),
                (
                    "edge",
                    serde_json::json!(match geometry.edge {
                        PanelEdge::Top => "top",
                        PanelEdge::Bottom => "bottom",
                        PanelEdge::Left => "left",
                        PanelEdge::Right => "right",
                    }),
                ),
                (
                    "mode",
                    serde_json::json!(match geometry.mode {
                        PanelMode::Pinned => "pinned",
                        PanelMode::Floating => "floating",
                    }),
                ),
            ],
        );
        reservation.update(update.clone());
        if update.visible {
            resize_bar_window(bar.window(), geometry.width as f64, geometry.height as f64);
            state.borrow_mut().panel_retry_at = Instant::now() + Duration::from_millis(150);
            send_panel_placement(compositor, &geometry);
            bar.window().with_winit_window(
                |window: &i_slint_backend_winit::winit::window::Window| {
                    if state.borrow().compositor.kind == CompositorKind::X11 {
                        set_window_position(bar.window(), geometry.x, geometry.y);
                    }
                    if let Some(panel) = state.borrow_mut().x11_panel.as_mut() {
                        if let Err(error) = panel.apply(window, &geometry, true) {
                            telemetry.emit(
                                "panel_error",
                                [("error", serde_json::json!(error.to_string()))],
                            );
                        }
                    }
                },
            );
        } else if preview {
            resize_bar_window(bar.window(), geometry.width as f64, geometry.height as f64);
            state.borrow_mut().panel_retry_at = Instant::now() + Duration::from_millis(150);
            send_panel_placement(compositor, &geometry);
        } else if let Some(panel) = state.borrow_mut().x11_panel.as_mut() {
            let _ = panel.hide();
        }
    }

    if update.visible || preview {
        let target = compositor::PanelPlacementTarget {
            monitor: geometry.monitor.clone(),
            x: geometry.x,
            y: geometry.y,
            width: geometry.width,
            height: geometry.height,
        };
        let retry = Instant::now() >= state.borrow().panel_retry_at;
        if retry && !compositor.panel_acknowledged(&target) {
            state.borrow_mut().panel_retry_at = Instant::now() + Duration::from_millis(150);
            send_panel_placement(compositor, &geometry);
        }
    }
    if let Some(status) = reservation.latest_status() {
        let changed = state.borrow_mut().panel_status.as_ref() != Some(&status);
        state.borrow_mut().panel_status = Some(status.clone());
        if changed {
            telemetry.emit(
                "panel_transport",
                [
                    ("active", serde_json::json!(status.active)),
                    ("transport", serde_json::json!(status.transport)),
                    ("message", serde_json::json!(status.message)),
                ],
            );
        }
    }
}

fn send_panel_placement(compositor: &CompositorHandle, geometry: &PanelGeometry) {
    compositor.send(Action::PlacePanel {
        monitor: geometry.monitor.clone(),
        x: geometry.x,
        y: geometry.y,
        width: geometry.width,
        height: geometry.height,
        edge: geometry.edge,
        mode: geometry.mode,
    });
}

fn resize_window(window: &slint::Window, width: f64, height: f64) {
    window.with_winit_window(|winit: &i_slint_backend_winit::winit::window::Window| {
        let _ = winit.request_inner_size(LogicalSize::new(width, height));
    });
}

fn resize_bar_window(window: &slint::Window, width: f64, height: f64) {
    window.with_winit_window(|winit: &i_slint_backend_winit::winit::window::Window| {
        let size = LogicalSize::new(width, height);
        winit.set_resizable(false);
        winit.set_min_inner_size(None::<LogicalSize<f64>>);
        winit.set_max_inner_size(None::<LogicalSize<f64>>);
        winit.set_min_inner_size(Some(size));
        winit.set_max_inner_size(Some(size));
        let _ = winit.request_inner_size(size);
    });
}

fn size_popup_after_show(window: &slint::Window, width: f64, height: f64) {
    window.set_size(slint::LogicalSize::new(width as f32, height as f32));
    resize_window(window, width, height);
}

fn popup_monitor(compositor: &CompositorState) -> Option<&smpl_shell::monitor::Monitor> {
    compositor
        .monitors
        .iter()
        .find(|monitor| {
            !compositor.focused_monitor.is_empty()
                && monitor.connector == compositor.focused_monitor
        })
        .or_else(|| compositor.primary_monitor())
}

fn fit_popup_to_monitor(compositor: &CompositorState, width: f64, height: f64) -> (f64, f64) {
    let monitor = popup_monitor(compositor);
    let Some(monitor) = monitor else {
        return (width, height);
    };
    let scale = monitor.scale.max(0.5);
    let usable_width = (monitor.width as f64 / scale - 20.0).max(1.0);
    let usable_height = (monitor.height as f64 / scale - 48.0).max(1.0);
    (width.min(usable_width), height.min(usable_height))
}

fn show_popup_at_anchor(
    window: &slint::Window,
    title: &str,
    state: &Rc<RefCell<UiState>>,
    compositor: &Rc<CompositorHandle>,
    width: f64,
    height: f64,
) -> (f64, f64) {
    let state = state.borrow();
    let (width, height) = fit_popup_to_monitor(&state.compositor, width, height);
    size_popup_after_show(window, width, height);
    if let Some(monitor) = popup_monitor(&state.compositor) {
        let scale = monitor.scale.max(0.5);
        let logical_width = monitor.width as f64 / scale;
        let logical_height = monitor.height as f64 / scale;
        let inset = 10.0;
        let (x, y) = match state.config.edge {
            PanelEdge::Left => (
                BAR_CROSS_AXIS_SIZE as f64 + state.config.margin as f64 + inset,
                (logical_height - height - inset).max(inset),
            ),
            PanelEdge::Right => (
                (logical_width
                    - BAR_CROSS_AXIS_SIZE as f64
                    - state.config.margin as f64
                    - width
                    - inset)
                    .max(inset),
                (logical_height - height - inset).max(inset),
            ),
            PanelEdge::Bottom => (
                (logical_width - width - inset).max(inset),
                (logical_height
                    - BAR_CROSS_AXIS_SIZE as f64
                    - state.config.margin as f64
                    - height
                    - inset)
                    .max(inset),
            ),
            PanelEdge::Top => (
                (logical_width - width - inset).max(inset),
                BAR_CROSS_AXIS_SIZE as f64 + state.config.margin as f64 + inset,
            ),
        };
        let x = monitor.x + x.round() as i32;
        let y = monitor.y + y.round() as i32;
        set_window_position(window, x, y);
        compositor.send(Action::PlacePopup {
            title: title.to_owned(),
            monitor: monitor.connector.clone(),
            x,
            y,
            width: width.round() as u32,
            height: height.round() as u32,
        });
    }
    (width, height)
}

fn show_popup_centered(
    window: &slint::Window,
    title: &str,
    state: &Rc<RefCell<UiState>>,
    compositor: &Rc<CompositorHandle>,
    width: f64,
    height: f64,
) -> (f64, f64) {
    let state = state.borrow();
    let (width, height) = fit_popup_to_monitor(&state.compositor, width, height);
    size_popup_after_show(window, width, height);
    if let Some(monitor) = popup_monitor(&state.compositor) {
        let scale = monitor.scale.max(0.5);
        let logical_width = monitor.width as f64 / scale;
        let logical_height = monitor.height as f64 / scale;
        let x = monitor.x + ((logical_width - width) / 2.0).round() as i32;
        let y = monitor.y + ((logical_height - height) / 2.0).round() as i32;
        set_window_position(window, x, y);
        compositor.send(Action::PlacePopup {
            title: title.to_owned(),
            monitor: monitor.connector.clone(),
            x,
            y,
            width: width.round() as u32,
            height: height.round() as u32,
        });
    }
    (width, height)
}

fn update_clock(bar: &BarWindow, config: &BarConfigFile) {
    let now = Local::now();
    let time_format = if config.clock_24h {
        "%H:%M"
    } else {
        "%-I:%M %p"
    };
    let date = match config.clock_format {
        ClockFormat::Time => String::new(),
        ClockFormat::Dow => now.format("%a").to_string(),
        ClockFormat::Date => now
            .format(match config.clock_date_format {
                ClockDateFormat::MonthDay => "%-m/%-d",
                ClockDateFormat::DayMonth => "%-d/%-m",
                ClockDateFormat::Iso => "%Y-%m-%d",
                ClockDateFormat::MonthNameDay => "%b %-d",
            })
            .to_string(),
    };
    bar.set_clock_main(now.format(time_format).to_string().into());
    bar.set_clock_sub(date.into());
}

fn apply_app_theme(bar: &BarWindow, palette: &ThemePalette) {
    let theme = bar.global::<Theme>();
    apply_theme_values(&theme, palette);
}

fn apply_popup_theme(windows: &PopupWindows, palette: &ThemePalette) {
    if let Some(window) = &windows.quick {
        apply_theme_values(&window.global::<Theme>(), palette);
    }
    if let Some(window) = &windows.usb {
        apply_theme_values(&window.global::<Theme>(), palette);
    }
    if let Some(window) = &windows.overview {
        apply_theme_values(&window.global::<Theme>(), palette);
    }
    if let Some(window) = &windows.keypad {
        apply_theme_values(&window.global::<Theme>(), palette);
    }
    for window in &windows.identify {
        apply_theme_values(&window.global::<Theme>(), palette);
    }
    if let Some(window) = &windows.tray_menu {
        apply_theme_values(&window.global::<Theme>(), palette);
    }
    if let Some(window) = &windows.window_switcher {
        apply_theme_values(&window.ui.global::<Theme>(), palette);
    }
}

fn apply_theme_values(theme: &Theme, palette: &ThemePalette) {
    theme.set_bg(palette.bg);
    theme.set_fg(palette.fg);
    theme.set_fg_dim(palette.fg_dim);
    theme.set_accent(palette.accent);
    theme.set_bg_light(palette.bg_light);
    theme.set_bg_lighter(palette.bg_lighter);
    theme.set_danger(palette.danger);
    theme.set_success(palette.success);
    theme.set_warning(palette.warning);
    theme.set_info(palette.info);
    theme.set_opacity(palette.opacity);
    theme.set_popup_opacity(palette.opacity);
}

fn install_render_telemetry(
    window: &slint::Window,
    telemetry: &Rc<Telemetry>,
    popup_started: Option<Instant>,
) {
    if !telemetry.enabled() {
        return;
    }
    let notifier_telemetry = telemetry.clone();
    let error_telemetry = telemetry.clone();
    let first_paint = Rc::new(Cell::new(false));
    if let Err(error) = window.set_rendering_notifier(move |state, _graphics| match state {
        slint::RenderingState::RenderingSetup => {
            notifier_telemetry.emit("renderer_ready", []);
            notifier_telemetry.emit_process_sample("renderer_ready");
        }
        slint::RenderingState::AfterRendering if !first_paint.replace(true) => {
            if let Some(started) = popup_started {
                notifier_telemetry.duration_since(started, "popup_first_paint", &[]);
            } else {
                notifier_telemetry.emit("first_paint", []);
            }
            notifier_telemetry.emit_process_sample("first_paint");
        }
        slint::RenderingState::RenderingTeardown => {
            notifier_telemetry.emit("renderer_teardown", [])
        }
        _ => {}
    }) {
        error_telemetry.emit(
            "renderer_notifier_unavailable",
            [("error", serde_json::json!(error.to_string()))],
        );
    }
}

fn record_snapshot_paint(
    window: &slint::Window,
    telemetry: &Telemetry,
    started: Instant,
    event: &'static str,
) {
    match window.take_snapshot() {
        Ok(snapshot) => {
            let (pixels, remainder) = snapshot.as_bytes().as_chunks::<4>();
            debug_assert!(remainder.is_empty());
            let (opaque, partial, transparent) = pixels.iter().fold(
                (0_u64, 0_u64, 0_u64),
                |(opaque, partial, transparent), pixel| match pixel[3] {
                    0 => (opaque, partial, transparent + 1),
                    255 => (opaque + 1, partial, transparent),
                    _ => (opaque, partial + 1, transparent),
                },
            );
            let width = snapshot.width() as usize;
            let height = snapshot.height() as usize;
            let background_alpha: Vec<u8> = [
                (2.min(width.saturating_sub(1)), height.saturating_sub(1)),
                (width.saturating_sub(3), height.saturating_sub(1)),
                (width / 2, 0),
            ]
            .into_iter()
            .filter(|(x, y)| *x < width && *y < height)
            .map(|(x, y)| pixels[y * width + x][3])
            .collect();
            let opaque_content = pixels
                .chunks(width)
                .enumerate()
                .skip(3.min(height))
                .take(height.saturating_sub(6))
                .flat_map(|(_, row)| {
                    row.iter()
                        .skip(12.min(width))
                        .take(width.saturating_sub(24))
                })
                .filter(|pixel| pixel[3] == 255)
                .count();
            telemetry.duration_since(
                started,
                event,
                &[
                    ("source", serde_json::json!("slint-snapshot")),
                    ("width", serde_json::json!(snapshot.width())),
                    ("height", serde_json::json!(snapshot.height())),
                    ("opaque_pixels", serde_json::json!(opaque)),
                    ("partial_alpha_pixels", serde_json::json!(partial)),
                    ("transparent_pixels", serde_json::json!(transparent)),
                    (
                        "background_alpha_samples",
                        serde_json::json!(background_alpha),
                    ),
                    ("opaque_content_pixels", serde_json::json!(opaque_content)),
                ],
            );
        }
        Err(error) => telemetry.emit(
            "paint_snapshot_failed",
            [("error", serde_json::json!(error.to_string()))],
        ),
    }
}

fn open_quick_settings(
    state: &Rc<RefCell<UiState>>,
    popups: &Rc<RefCell<PopupWindows>>,
    children: &Rc<RefCell<Vec<Child>>>,
    compositor: &Rc<CompositorHandle>,
    telemetry: &Rc<Telemetry>,
) {
    let started = Instant::now();
    {
        let mut windows = popups.borrow_mut();
        windows.close_all();
        let ui = QuickSettingsWindow::new().expect("Slint window construction");
        bind_quick(&ui, state, children, popups, telemetry);
        apply_theme_values(&ui.global::<Theme>(), &state.borrow().popup_theme);
        windows.quick = Some(ui);
        let ui = windows.quick.as_ref().expect("quick settings was created");
        let system = state.borrow().system.clone();
        ui.set_wifi_available(system.wifi_available);
        ui.set_bluetooth_available(system.bluetooth_available);
        ui.set_wired_available(system.wired_available);
        ui.set_wifi_on(system.wifi_on);
        ui.set_bluetooth_on(system.bluetooth_on);
        ui.set_wired_on(system.wired);
        ui.set_vpn_on(system.vpn);
        ui.set_airplane_on(system.airplane);
        ui.set_nightlight_on(system.nightlight);
        ui.set_nightlight_available(
            state.borrow().compositor.kind != smpl_shell::monitor::CompositorKind::X11,
        );
        ui.set_dnd_on(system.notifications_paused);
        ui.set_dictation_on(system.dictation_active);
        ui.set_dictation_available(system.dictation_available);
        ui.set_volume(system.volume.into());
        ui.set_volume_muted(system.volume_muted);
        ui.set_brightness(system.brightness.into());
        ui.set_network_label(
            if system.ssid.is_empty() {
                if system.wifi_on {
                    "Connected".to_owned()
                } else {
                    "Off".to_owned()
                }
            } else {
                system.ssid.clone()
            }
            .into(),
        );
        ui.set_bluetooth_label(if system.bluetooth_on { "On" } else { "Off" }.into());
        install_render_telemetry(ui.window(), telemetry, Some(started));
        let _ = ui.show();
        show_popup_at_anchor(
            ui.window(),
            "smpl-bar:quick-settings",
            state,
            compositor,
            430.0,
            500.0,
        );
        ui.window()
            .with_winit_window(|window: &i_slint_backend_winit::winit::window::Window| {
                window.focus_window()
            });
        if telemetry.enabled() {
            let weak = ui.as_weak();
            let paint_telemetry = telemetry.clone();
            slint::Timer::single_shot(Duration::from_millis(25), move || {
                if let Some(ui) = weak.upgrade() {
                    record_snapshot_paint(
                        ui.window(),
                        &paint_telemetry,
                        started,
                        "popup_first_paint",
                    );
                }
            });
        }
    }
    telemetry.emit(
        "popup_open_requested",
        [
            ("popup", serde_json::json!("quick-settings")),
            (
                "duration_us",
                serde_json::json!(started.elapsed().as_micros()),
            ),
        ],
    );
}

fn open_window_switcher(
    direction: PopupDirection,
    state: &Rc<RefCell<UiState>>,
    popups: &Rc<RefCell<PopupWindows>>,
    compositor: &Rc<CompositorHandle>,
    telemetry: &Rc<Telemetry>,
) -> Result<(), String> {
    if popups
        .borrow()
        .window_switcher
        .as_ref()
        .is_some_and(|popup| popup.ui.window().is_visible())
    {
        if direction == PopupDirection::Commit {
            let selected = popups
                .borrow()
                .window_switcher
                .as_ref()
                .map(|popup| popup.selected);
            if !selected.is_some_and(|index| commit_window_switcher(popups, compositor, index)) {
                return Err("window switcher selection is unavailable".to_owned());
            }
            return Ok(());
        }
        {
            let mut popups = popups.borrow_mut();
            let popup = popups
                .window_switcher
                .as_mut()
                .expect("visible switcher is retained");
            popup.navigate(direction);
            refresh_window_switcher(popup);
        }
        return Ok(());
    }
    if direction == PopupDirection::Commit {
        return Err("window switcher is not open".to_owned());
    }

    let windows = state.borrow().compositor.windows.clone();
    if windows.is_empty() {
        return Err("no normal mapped windows are available".to_owned());
    }
    let selected = initial_window_switcher_index(&windows, direction);
    let started = Instant::now();
    popups.borrow_mut().close_all();
    let ui = WindowSwitcherWindow::new().expect("Slint window construction");
    bind_window_switcher(&ui, popups, compositor);
    apply_theme_values(&ui.global::<Theme>(), &state.borrow().popup_theme);
    let popup = WindowSwitcherPopup {
        ui,
        windows,
        selected,
    };
    refresh_window_switcher(&popup);
    install_render_telemetry(popup.ui.window(), telemetry, Some(started));
    let _ = popup.ui.show();
    show_popup_centered(
        popup.ui.window(),
        "smpl-bar:window-switcher",
        state,
        compositor,
        760.0,
        182.0,
    );
    popup
        .ui
        .window()
        .with_winit_window(|window: &i_slint_backend_winit::winit::window::Window| {
            window.focus_window()
        });
    popups.borrow_mut().window_switcher = Some(popup);
    watch_window_switcher_alt(popups, compositor);
    telemetry.emit(
        "popup_open_requested",
        [
            ("popup", serde_json::json!("window-switcher")),
            (
                "windows",
                serde_json::json!(popups
                    .borrow()
                    .window_switcher
                    .as_ref()
                    .map_or(0, |popup| popup.windows.len())),
            ),
        ],
    );
    Ok(())
}

/// The chooser can map after a quick Alt-Tab has already released Alt, so a
/// missed key-release must not leave it open. The compositor reports the live
/// modifier state as soon as keyboard focus enters the chooser.
fn watch_window_switcher_alt(
    popups: &Rc<RefCell<PopupWindows>>,
    compositor: &Rc<CompositorHandle>,
) {
    use i_slint_backend_winit::winit::event::WindowEvent as WinitEvent;
    use i_slint_backend_winit::EventResult;

    let focused = Rc::new(Cell::new(false));
    {
        let popups_ref = popups.borrow();
        let Some(popup) = popups_ref.window_switcher.as_ref() else {
            return;
        };
        let popups = popups.clone();
        let compositor = compositor.clone();
        let focused = focused.clone();
        popup
            .ui
            .window()
            .on_winit_window_event(move |window, event| {
                match event {
                    WinitEvent::Focused(true) => focused.set(true),
                    WinitEvent::Focused(false) => focused.set(false),
                    WinitEvent::ModifiersChanged(modifiers)
                        if focused.get() && !modifiers.state().alt_key() =>
                    {
                        let target = window as *const slint::Window;
                        let popups = popups.clone();
                        let compositor = compositor.clone();
                        // Defer: the commit hides this window, which must not happen inside its own event filter.
                        slint::Timer::single_shot(Duration::ZERO, move || {
                            commit_current_window_switcher(&popups, &compositor, target);
                        });
                    }
                    _ => {}
                }
                EventResult::Propagate
            });
    }
    let target = popups
        .borrow()
        .window_switcher
        .as_ref()
        .map(|popup| popup.ui.window() as *const slint::Window);
    let popups = popups.clone();
    slint::Timer::single_shot(Duration::from_millis(750), move || {
        if focused.get() {
            return;
        }
        let stale = popups
            .borrow()
            .window_switcher
            .as_ref()
            .is_some_and(|popup| {
                Some(popup.ui.window() as *const slint::Window) == target
                    && popup.ui.window().is_visible()
            });
        // Without keyboard focus the chooser can never observe Alt being released.
        if stale {
            popups.borrow_mut().close_all();
        }
    });
}

fn commit_current_window_switcher(
    popups: &Rc<RefCell<PopupWindows>>,
    compositor: &Rc<CompositorHandle>,
    target: *const slint::Window,
) {
    let selected = popups
        .borrow()
        .window_switcher
        .as_ref()
        .filter(|popup| std::ptr::eq(popup.ui.window(), target) && popup.ui.window().is_visible())
        .map(|popup| popup.selected);
    if let Some(index) = selected {
        let _ = commit_window_switcher(popups, compositor, index);
    }
}

fn initial_window_switcher_index(windows: &[Window], direction: PopupDirection) -> usize {
    if windows.len() < 2 {
        return 0;
    }
    let focused = windows.iter().position(|window| window.focused);
    match (focused, direction) {
        (Some(index), PopupDirection::Next) => (index + 1) % windows.len(),
        (Some(0), PopupDirection::Prev) => windows.len() - 1,
        (Some(index), PopupDirection::Prev) => index - 1,
        (None, PopupDirection::Prev) => windows.len() - 1,
        (None, PopupDirection::Next | PopupDirection::Commit)
        | (Some(_), PopupDirection::Commit) => 0,
    }
}

fn refresh_window_switcher(popup: &WindowSwitcherPopup) {
    let items = popup
        .windows
        .iter()
        .enumerate()
        .map(|(index, window)| WindowSwitcherItemUi {
            app: window.app.clone().into(),
            title: window.title.clone().into(),
            workspace: if window.workspace > 0 {
                format!("WS {}", window.workspace)
            } else {
                String::new()
            }
            .into(),
            selected: index == popup.selected,
        })
        .collect::<Vec<_>>();
    popup
        .ui
        .set_items(ModelRc::new(VecModel::from_slice(&items)));
    popup.ui.set_selected_index(popup.selected as i32);
}

fn bind_window_switcher(
    ui: &WindowSwitcherWindow,
    popups: &Rc<RefCell<PopupWindows>>,
    compositor: &Rc<CompositorHandle>,
) {
    let close = popups.clone();
    ui.on_close(move || close.borrow_mut().close_all());
    let navigate = popups.clone();
    ui.on_navigate(move |delta| {
        let mut popups = navigate.borrow_mut();
        let Some(popup) = popups.window_switcher.as_mut() else {
            return;
        };
        popup.navigate(if delta < 0 {
            PopupDirection::Prev
        } else {
            PopupDirection::Next
        });
        refresh_window_switcher(popup);
    });
    let choose = popups.clone();
    let focus = compositor.clone();
    ui.on_choose(move |index| {
        let visible = choose
            .borrow()
            .window_switcher
            .as_ref()
            .is_some_and(|popup| popup.ui.window().is_visible());
        if visible {
            let _ = commit_window_switcher(&choose, &focus, index.max(0) as usize);
        }
    });
}

fn commit_window_switcher(
    popups: &Rc<RefCell<PopupWindows>>,
    compositor: &Rc<CompositorHandle>,
    index: usize,
) -> bool {
    let handle = popups
        .borrow()
        .window_switcher
        .as_ref()
        .and_then(|popup| popup.windows.get(index))
        .map(|window| window.handle.clone());
    let Some(handle) = handle else {
        return false;
    };
    popups.borrow_mut().close_all();
    compositor.send(Action::FocusWindow(handle.clone()));
    // Closing the chooser lets the compositor restore its previous focus asynchronously.
    for delay in [60, 200] {
        let compositor = compositor.clone();
        let popups = popups.clone();
        let handle = handle.clone();
        slint::Timer::single_shot(Duration::from_millis(delay), move || {
            if !popups.borrow().has_visible_popup() {
                compositor.send(Action::FocusWindow(handle));
            }
        });
    }
    true
}

fn quick_toggle_command(name: &str) -> Option<&'static str> {
    match name {
        "wifi" => Some("wifi-toggle"),
        "bluetooth" => Some("bt-toggle"),
        "wired" => Some("wired-toggle"),
        "airplane" => Some("airplane-toggle"),
        "nightlight" => Some("nightlight-toggle"),
        "dnd" => Some("dnd-toggle"),
        "dictation" => Some("dictation-toggle"),
        _ => None,
    }
}

fn volume_set_command(value: &str) -> [&str; 3] {
    ["volume-ctl", "set", value]
}

fn brightness_set_command(value: &str) -> [&str; 3] {
    ["brightness-ctl", value, "set"]
}

fn bind_quick(
    ui: &QuickSettingsWindow,
    state: &Rc<RefCell<UiState>>,
    children: &Rc<RefCell<Vec<Child>>>,
    popups: &Rc<RefCell<PopupWindows>>,
    telemetry: &Rc<Telemetry>,
) {
    let children_toggle = children.clone();
    let state_toggle = state.clone();
    let weak = ui.as_weak();
    ui.on_toggle(move |name| {
        if name.as_str() == "volume" {
            spawn(&children_toggle, ["volume-ctl", "toggle"]);
            if let Some(ui) = weak.upgrade() {
                ui.set_volume_muted(!ui.get_volume_muted());
                state_toggle.borrow_mut().system.volume_muted = ui.get_volume_muted();
            }
            return;
        }
        let Some(command) = quick_toggle_command(name.as_str()) else {
            return;
        };
        spawn(&children_toggle, [command]);
        if let Some(ui) = weak.upgrade() {
            match name.as_str() {
                "wifi" => {
                    ui.set_wifi_on(!ui.get_wifi_on());
                    state_toggle.borrow_mut().system.wifi_on = ui.get_wifi_on();
                }
                "bluetooth" => {
                    ui.set_bluetooth_on(!ui.get_bluetooth_on());
                    state_toggle.borrow_mut().system.bluetooth_on = ui.get_bluetooth_on();
                }
                "wired" => {
                    ui.set_wired_on(!ui.get_wired_on());
                    state_toggle.borrow_mut().system.wired = ui.get_wired_on();
                }
                "airplane" => {
                    ui.set_airplane_on(!ui.get_airplane_on());
                    state_toggle.borrow_mut().system.airplane = ui.get_airplane_on();
                }
                "nightlight" => {
                    ui.set_nightlight_on(!ui.get_nightlight_on());
                    state_toggle.borrow_mut().system.nightlight = ui.get_nightlight_on();
                }
                "dnd" => {
                    ui.set_dnd_on(!ui.get_dnd_on());
                    state_toggle.borrow_mut().system.notifications_paused = ui.get_dnd_on();
                }
                "dictation" => {
                    ui.set_dictation_on(!ui.get_dictation_on());
                    state_toggle.borrow_mut().system.dictation_active = ui.get_dictation_on();
                }
                _ => {}
            }
        }
    });
    let children_tools = children.clone();
    let state_tools = state.clone();
    let weak_tools = ui.as_weak();
    ui.on_open_tool(move |tool| match tool.as_str() {
        "settings" => spawn_quick_command(
            &state_tools,
            weak_tools.clone(),
            "Opening Settings",
            SETTINGS_COMMAND,
        ),
        "network" => spawn(&children_tools, ["nm-connection-editor"]),
        _ => {}
    });
    let children_action = children.clone();
    let state_action = state.clone();
    let weak_action = ui.as_weak();
    ui.on_action(move |action| match action.as_str() {
        "logout-request" => {
            if let Some(ui) = weak_action.upgrade() {
                ui.set_logout_confirmation(true);
            }
        }
        "logout-cancel" => {
            if let Some(ui) = weak_action.upgrade() {
                ui.set_logout_confirmation(false);
            }
        }
        "logout-confirmed" => {
            if let Some(ui) = weak_action.upgrade() {
                ui.set_logout_confirmation(false);
            }
            spawn_quick_command(
                &state_action,
                weak_action.clone(),
                "Logging out",
                LOGOUT_COMMAND,
            );
        }
        "poweroff" => spawn(&children_action, ["systemctl", "poweroff"]),
        _ => {}
    });
    let children_volume = children.clone();
    let state_volume = state.clone();
    ui.on_set_volume(move |value| {
        state_volume.borrow_mut().system.volume = value as u8;
        let value = value.to_string();
        spawn(&children_volume, volume_set_command(&value));
    });
    let state_brightness = state.clone();
    let weak_brightness = ui.as_weak();
    ui.on_set_brightness(move |value| {
        let brightness = value.clamp(1, 100) as u8;
        let mut state = state_brightness.borrow_mut();
        state.system.brightness = brightness;
        state.sampler.remember_brightness(brightness);
        state.brightness_write.schedule(brightness, Instant::now());
        state.brightness_ui = weak_brightness.clone();
        drop(state);
        if let Some(ui) = weak_brightness.upgrade() {
            ui.set_brightness(brightness.into());
        }
    });
    let telemetry = telemetry.clone();
    ui.on_close({
        let popups = popups.clone();
        move || {
            popups.borrow_mut().close_all();
            telemetry.emit(
                "popup_closed",
                [("popup", serde_json::json!("quick-settings"))],
            );
        }
    });
}

fn open_usb(
    state: &Rc<RefCell<UiState>>,
    popups: &Rc<RefCell<PopupWindows>>,
    children: &Rc<RefCell<Vec<Child>>>,
    compositor: &Rc<CompositorHandle>,
    telemetry: &Rc<Telemetry>,
) {
    let started = Instant::now();
    let mut windows = popups.borrow_mut();
    windows.close_all();
    if windows.usb.is_none() {
        let ui = UsbWindow::new().expect("USB Slint window");
        apply_theme_values(&ui.global::<Theme>(), &state.borrow().popup_theme);
        let close = popups.clone();
        ui.on_close(move || close.borrow_mut().close_all());
        let children_eject = children.clone();
        ui.on_eject(move |name, mounted| {
            if mounted {
                spawn(
                    &children_eject,
                    [
                        "udisksctl",
                        "unmount",
                        "--block-device",
                        &format!("/dev/{name}"),
                        "--no-user-interaction",
                    ],
                );
            } else {
                spawn(
                    &children_eject,
                    [
                        "udisksctl",
                        "power-off",
                        "--block-device",
                        &format!("/dev/{name}"),
                    ],
                );
            }
        });
        windows.usb = Some(ui);
    }
    let ui = windows.usb.as_ref().expect("USB window");
    let devices: Vec<_> = state
        .borrow()
        .system
        .usb
        .iter()
        .cloned()
        .map(usb_model)
        .collect();
    ui.set_devices(ModelRc::new(VecModel::from_slice(&devices)));
    install_render_telemetry(ui.window(), telemetry, Some(started));
    let _ = ui.show();
    show_popup_at_anchor(
        ui.window(),
        "smpl-bar:usb",
        state,
        compositor,
        360.0,
        (150 + devices.len().saturating_mul(58)) as f64,
    );
    if telemetry.enabled() {
        let weak = ui.as_weak();
        let paint_telemetry = telemetry.clone();
        slint::Timer::single_shot(Duration::from_millis(25), move || {
            if let Some(ui) = weak.upgrade() {
                record_snapshot_paint(ui.window(), &paint_telemetry, started, "popup_first_paint");
            }
        });
    }
    telemetry.emit(
        "popup_open_requested",
        [("popup", serde_json::json!("usb"))],
    );
}

fn open_overview(
    state: &Rc<RefCell<UiState>>,
    popups: &Rc<RefCell<PopupWindows>>,
    children: &Rc<RefCell<Vec<Child>>>,
    compositor: &Rc<CompositorHandle>,
    telemetry: &Rc<Telemetry>,
) {
    let started = Instant::now();
    let mut windows = popups.borrow_mut();
    windows.close_all();
    if windows.overview.is_none() {
        let ui = WorkspaceOverviewWindow::new().expect("workspace overview");
        apply_theme_values(&ui.global::<Theme>(), &state.borrow().popup_theme);
        let close = popups.clone();
        ui.on_close(move || close.borrow_mut().close_all());
        let children_select = children.clone();
        let close = popups.clone();
        ui.on_select(move |workspace| {
            spawn(
                &children_select,
                ["workspace-group", &workspace.to_string()],
            );
            close.borrow_mut().close_all();
        });
        windows.overview = Some(ui);
    }
    let ui = windows.overview.as_ref().expect("overview window");
    let snapshot = state.borrow().compositor.clone();
    ui.set_focused_monitor(snapshot.focused_monitor.clone().into());
    ui.set_error(snapshot.error.clone().into());
    let monitors: Vec<_> = snapshot
        .monitors
        .iter()
        .map(|monitor| MonitorUi {
            connector: monitor.connector.clone().into(),
            description: monitor.description.clone().into(),
            active_workspace: monitor.active_workspace,
            focused: monitor.focused,
        })
        .collect();
    ui.set_monitors(ModelRc::new(VecModel::from_slice(&monitors)));
    let workspaces: Vec<_> = snapshot
        .workspace_for_bar(state.borrow().config.workspace_count)
        .into_iter()
        .map(|workspace| WorkspaceUi {
            id: workspace.id,
            label: workspace.id.to_string().into(),
            occupied: workspace.occupied,
            visible: workspace.visible,
            focused: workspace.focused,
            temporary: workspace.temporary,
        })
        .collect();
    ui.set_workspaces(ModelRc::new(VecModel::from_slice(&workspaces)));
    install_render_telemetry(ui.window(), telemetry, Some(started));
    let _ = ui.show();
    show_popup_at_anchor(
        ui.window(),
        "smpl-bar:workspace-overview",
        state,
        compositor,
        620.0,
        (170 + monitors.len().saturating_mul(50)) as f64,
    );
    if telemetry.enabled() {
        let weak = ui.as_weak();
        let paint_telemetry = telemetry.clone();
        slint::Timer::single_shot(Duration::from_millis(25), move || {
            if let Some(ui) = weak.upgrade() {
                record_snapshot_paint(ui.window(), &paint_telemetry, started, "popup_first_paint");
            }
        });
    }
    telemetry.emit(
        "popup_open_requested",
        [("popup", serde_json::json!("workspace-overview"))],
    );
}

fn open_identify(
    state: &Rc<RefCell<UiState>>,
    popups: &Rc<RefCell<PopupWindows>>,
    compositor: &Rc<CompositorHandle>,
    telemetry: &Rc<Telemetry>,
) {
    let started = Instant::now();
    let monitors = state.borrow().compositor.monitors.clone();
    {
        let mut windows = popups.borrow_mut();
        windows.close_all();
        windows.identify.clear();
    }
    let mut identify = Vec::with_capacity(monitors.len());
    for (index, monitor) in monitors.iter().enumerate() {
        let ui = IdentifyWindow::new().expect("identify window");
        apply_theme_values(&ui.global::<Theme>(), &state.borrow().popup_theme);
        let title = format!("smpl-bar:identify:{}", monitor.connector);
        ui.set_window_title_label(title.clone().into());
        ui.set_label(
            if monitor.connector.is_empty() {
                format!("M{}", index + 1)
            } else {
                monitor.connector.clone()
            }
            .into(),
        );
        install_render_telemetry(ui.window(), telemetry, Some(started));
        let _ = ui.show();
        size_popup_after_show(ui.window(), 380.0, 140.0);
        let scale = monitor.scale.max(0.5);
        let logical_width = monitor.width as f64 / scale;
        let logical_height = monitor.height as f64 / scale;
        let x = monitor.x + ((logical_width - 380.0) / 2.0).round() as i32;
        let y = monitor.y + ((logical_height - 140.0) / 2.0).round() as i32;
        set_window_position(ui.window(), x, y);
        compositor.send(Action::PlacePopup {
            title,
            monitor: monitor.connector.clone(),
            x,
            y,
            width: 380,
            height: 140,
        });
        if telemetry.enabled() {
            let weak = ui.as_weak();
            let paint_telemetry = telemetry.clone();
            slint::Timer::single_shot(Duration::from_millis(25), move || {
                if let Some(ui) = weak.upgrade() {
                    record_snapshot_paint(
                        ui.window(),
                        &paint_telemetry,
                        started,
                        "popup_first_paint",
                    );
                }
            });
        }
        identify.push(ui);
    }
    popups.borrow_mut().identify = identify;
    slint::Timer::single_shot(Duration::from_secs(3), {
        let popups = popups.clone();
        move || {
            for window in &popups.borrow().identify {
                let _ = window.hide();
            }
        }
    });
}

fn apply_keypad_sheet(
    value: &serde_json::Value,
    state: &Rc<RefCell<UiState>>,
    popups: &Rc<RefCell<PopupWindows>>,
    compositor: &Rc<CompositorHandle>,
    telemetry: &Rc<Telemetry>,
) -> Result<(), String> {
    let sheet: KeypadSheet =
        serde_json::from_value(value.clone()).map_err(|error| error.to_string())?;
    let click_through = sheet
        .options
        .as_ref()
        .and_then(|option| option.click_through)
        .unwrap_or(false);
    let kind = state.borrow().compositor.kind;
    if click_through && kind != CompositorKind::X11 {
        if let Some(window) = popups.borrow().keypad.as_ref() {
            let _ = window.hide();
        }
        let message =
            "keypad click-through rejected: this Wayland backend cannot safely set an empty input region"
                .to_owned();
        telemetry.emit(
            "keypad_click_through_rejected",
            [("compositor", serde_json::json!(kind.as_str()))],
        );
        return Err(message);
    }
    let mut windows = popups.borrow_mut();
    if !sheet.visible {
        if let Some(window) = &windows.keypad {
            window.window().with_winit_window(
                |native: &i_slint_backend_winit::winit::window::Window| {
                    if let Some(panel) = state.borrow_mut().x11_panel.as_mut() {
                        let _ = panel.set_input_passthrough(native, false, 720, 360);
                    }
                },
            );
            let _ = window.hide();
        }
        return Ok(());
    }
    windows.close_all();
    if windows.keypad.is_none() {
        let ui = KeypadCheatsheetWindow::new().expect("keypad sheet window");
        apply_theme_values(&ui.global::<Theme>(), &state.borrow().popup_theme);
        let close = popups.clone();
        ui.on_close(move || close.borrow_mut().close_all());
        windows.keypad = Some(ui);
    }
    let ui = windows.keypad.as_ref().expect("keypad sheet");
    ui.set_sheet_title(sheet.title.into());
    ui.set_notice(sheet.notice.unwrap_or_default().into());
    ui.set_click_through(click_through);
    let mut keys: Vec<_> = sheet
        .keys
        .into_iter()
        .map(|item| KeypadItemUi {
            control: item.control.into(),
            label: item.label.into(),
            icon: item.icon.unwrap_or_default().into(),
            active: item.active,
            bound: item.bound,
            state: item.state.unwrap_or_default().into(),
            row: item.row,
            column: item.column,
        })
        .collect();
    for knob in sheet.knobs {
        for (offset, direction, binding) in [
            (0, "ccw", knob.ccw),
            (1, "press", knob.press),
            (2, "cw", knob.cw),
        ] {
            keys.push(KeypadItemUi {
                control: format!("{} {direction}", knob.control).into(),
                label: binding.label.into(),
                icon: binding.icon.unwrap_or_default().into(),
                active: binding.active,
                bound: binding.bound,
                state: binding.state.unwrap_or_default().into(),
                row: knob.row * 3 + offset,
                column: 6 + knob.column,
            });
        }
    }
    ui.set_keys(ModelRc::new(VecModel::from_slice(&keys)));
    let started = Instant::now();
    install_render_telemetry(ui.window(), telemetry, Some(started));
    let _ = ui.show();
    let (width, height) = show_popup_at_anchor(
        ui.window(),
        "smpl-bar:keypad-cheatsheet",
        state,
        compositor,
        720.0,
        360.0,
    );
    ui.window()
        .with_winit_window(|native: &i_slint_backend_winit::winit::window::Window| {
            if let Some(panel) = state.borrow_mut().x11_panel.as_mut() {
                if let Err(error) =
                    panel.set_input_passthrough(native, click_through, width as u32, height as u32)
                {
                    telemetry.emit(
                        "keypad_input_region_failed",
                        [("error", serde_json::json!(error.to_string()))],
                    );
                }
            }
        });
    if telemetry.enabled() {
        let weak = ui.as_weak();
        let paint_telemetry = telemetry.clone();
        slint::Timer::single_shot(Duration::from_millis(25), move || {
            if let Some(ui) = weak.upgrade() {
                record_snapshot_paint(ui.window(), &paint_telemetry, started, "popup_first_paint");
            }
        });
    }
    telemetry.emit(
        "module_discovery",
        [("module", serde_json::json!("keypad-sheet"))],
    );
    Ok(())
}

fn open_tray_menu(
    menu: &sni::TrayMenu,
    state: Rc<RefCell<UiState>>,
    popups: &Rc<RefCell<PopupWindows>>,
    compositor: &Rc<CompositorHandle>,
    sni: &Rc<SniHandle>,
    telemetry: &Rc<Telemetry>,
) {
    let started = Instant::now();
    let mut windows = popups.borrow_mut();
    windows.close_all();
    if windows.tray_menu.is_none() {
        let ui = TrayMenuWindow::new().expect("tray menu window");
        apply_theme_values(&ui.global::<Theme>(), &state.borrow().popup_theme);
        let close = popups.clone();
        ui.on_close(move || close.borrow_mut().close_all());
        let action_sni = sni.clone();
        let weak = ui.as_weak();
        ui.on_select({
            let close = popups.clone();
            move |item_id| {
                let Some(ui) = weak.upgrade() else {
                    return;
                };
                action_sni.send(SniAction::MenuEvent {
                    key: ui.get_item_key().to_string(),
                    item_id,
                });
                close.borrow_mut().close_all();
            }
        });
        windows.tray_menu = Some(ui);
    }
    let ui = windows.tray_menu.as_ref().expect("tray menu window");
    ui.set_menu_title(menu.title.clone().into());
    ui.set_item_key(menu.item_key.clone().into());
    let entries: Vec<_> = menu
        .entries
        .iter()
        .map(|entry| TrayMenuEntryUi {
            item_id: entry.item_id,
            label: entry.label.clone().into(),
            enabled: entry.enabled,
            checked: entry.checked,
            separator: entry.separator,
            level: entry.level as i32,
        })
        .collect();
    ui.set_entries(ModelRc::new(VecModel::from_slice(&entries)));
    install_render_telemetry(ui.window(), telemetry, Some(started));
    let _ = ui.show();
    show_popup_at_anchor(
        ui.window(),
        "smpl-bar:tray-menu",
        &state,
        compositor,
        300.0,
        (80 + menu.entries.len().saturating_mul(34)).min(520) as f64,
    );
    telemetry.emit(
        "popup_open_requested",
        [("popup", serde_json::json!("tray-menu"))],
    );
}

fn usb_model(device: UsbDevice) -> UsbUi {
    UsbUi {
        name: device.name.into(),
        label: device.label.into(),
        path: device.path.into(),
        size: device.size.into(),
        mounted: device.mounted,
    }
}

fn spawn<const N: usize>(children: &Rc<RefCell<Vec<Child>>>, arguments: [&str; N]) {
    if arguments.is_empty() {
        return;
    }
    let mut command = launch::command(arguments[0]);
    command
        .args(&arguments[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    match command.spawn() {
        Ok(child) => {
            let mut children = children.borrow_mut();
            if children.len() > 32 {
                children.retain_mut(|child| child.try_wait().ok().flatten().is_none());
            }
            children.push(child);
        }
        Err(error) => eprintln!("smpl-bar: cannot launch {}: {error}", arguments[0]),
    }
}

const SETTINGS_COMMAND: &[&str] = &["smplos-settings"];
const LOGOUT_COMMAND: &[&str] = &["smplos-session-logout", "--confirmed"];

struct QuickCommand {
    child: Child,
    label: String,
    ui: slint::Weak<QuickSettingsWindow>,
}

#[derive(Default)]
struct BrightnessWrite {
    pending: Option<u8>,
    ready_at: Option<Instant>,
    retain_ui: bool,
}

impl BrightnessWrite {
    fn schedule(&mut self, value: u8, now: Instant) {
        self.pending = Some(value);
        self.ready_at = Some(now + BRIGHTNESS_DEBOUNCE);
        self.retain_ui = true;
    }

    fn take_ready(&mut self, now: Instant) -> Option<u8> {
        if self.ready_at.is_some_and(|ready_at| now >= ready_at) {
            self.ready_at = None;
            self.pending.take()
        } else {
            None
        }
    }
}

fn spawn_quick_command(
    state: &Rc<RefCell<UiState>>,
    ui: slint::Weak<QuickSettingsWindow>,
    label: &str,
    arguments: &[&str],
) {
    let Some(program) = arguments.first() else {
        return;
    };
    let mut command = launch::command(program);
    command
        .args(&arguments[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(window) = ui.upgrade() {
        window.set_action_error("".into());
    }
    match command.spawn() {
        Ok(child) => state.borrow_mut().quick_commands.push(QuickCommand {
            child,
            label: label.to_owned(),
            ui,
        }),
        Err(error) => {
            if let Some(ui) = ui.upgrade() {
                ui.set_action_error(format!("{label} failed: {error}").into());
            }
        }
    }
}

fn reap_children(children: &mut Vec<Child>) {
    children.retain_mut(|child| child.try_wait().ok().flatten().is_none());
}

fn reload_config(paths: &ConfigPaths) -> Result<BarConfigFile, config::ConfigError> {
    config::load(paths)
}

fn reload_state_config(state: &Rc<RefCell<UiState>>) -> Result<BarConfigFile, config::ConfigError> {
    let paths = state.borrow().paths.clone();
    let config = reload_config(&paths)?;
    state.borrow_mut().config = config.clone();
    Ok(config)
}

fn status_json(state: &Rc<RefCell<UiState>>) -> serde_json::Value {
    let state = state.borrow();
    serde_json::json!({
        "resident": true,
        "app_id": if state.preview { PREVIEW_APP_ID } else { APP_ID },
        "config": state.config,
        "compositor": state.compositor.kind.as_str(),
        "focused_workspace": state.compositor.focused_workspace,
        "window_title": state.compositor.active_window_title,
        "keyboard": {
            "visible": state.compositor.keyboard.visible,
            "code": state.compositor.keyboard.code,
            "layout": state.compositor.keyboard.layout,
            "xkb_layout": state.compositor.keyboard.xkb_layout,
            "xkb_variant": state.compositor.keyboard.xkb_variant,
        },
        "system": system_summary(&state.system),
        "compositor_error": state.compositor.error,
        "panel": state.panel_status,
        "providers_error": state.provider_error,
        "sni": {
            "watcher_owned": state.sni_status.watcher_owned,
            "host_registered": state.sni_status.host_registered,
            "items": state.sni_status.item_count,
            "error": state.sni_status.error,
            "unrecolored_icons": state.sni_status.unrecolored_icons,
        },
    })
}

fn system_summary(state: &SystemState) -> serde_json::Value {
    serde_json::json!({
        "battery": state.battery_level,
        "battery_present": state.battery_present,
        "brightness": state.brightness,
        "network_online": state.online,
        "wifi": state.wifi_on,
        "bluetooth": state.bluetooth_on,
        "wired": state.wired,
        "wired_available": state.wired_available,
        "vpn": state.vpn,
        "airplane": state.airplane,
        "nightlight": state.nightlight,
        "volume": state.volume,
        "volume_muted": state.volume_muted,
        "notifications": state.notification_count,
        "usb": state.usb.len(),
        "keypad": state.keypad_present,
    })
}

fn module_names(config: &BarConfigFile) -> Vec<&'static str> {
    config
        .left
        .iter()
        .chain(&config.right)
        .map(|module| match module {
            Module::Start => "start",
            Module::Workspaces => "workspaces",
            Module::WindowTitle => "window-title",
            Module::Usb => "usb",
            Module::Keypad => "keypad",
            Module::Sync => "sync",
            Module::Dictation => "dictation",
            Module::Keyboard => "keyboard",
            Module::Bluetooth => "bluetooth",
            Module::Wifi => "wifi",
            Module::Network => "network",
            Module::Volume => "volume",
            Module::Battery => "battery",
            Module::Clock => "clock",
            Module::Notifications => "notifications",
            Module::Sni => "sni",
        })
        .collect()
}

#[derive(Default)]
struct PopupWindows {
    quick: Option<QuickSettingsWindow>,
    usb: Option<UsbWindow>,
    overview: Option<WorkspaceOverviewWindow>,
    keypad: Option<KeypadCheatsheetWindow>,
    identify: Vec<IdentifyWindow>,
    tray_menu: Option<TrayMenuWindow>,
    window_switcher: Option<WindowSwitcherPopup>,
}

impl PopupWindows {
    fn has_visible_popup(&self) -> bool {
        self.quick
            .as_ref()
            .is_some_and(|window| window.window().is_visible())
            || self
                .usb
                .as_ref()
                .is_some_and(|window| window.window().is_visible())
            || self
                .overview
                .as_ref()
                .is_some_and(|window| window.window().is_visible())
            || self
                .keypad
                .as_ref()
                .is_some_and(|window| window.window().is_visible())
            || self
                .identify
                .iter()
                .any(|window| window.window().is_visible())
            || self
                .tray_menu
                .as_ref()
                .is_some_and(|window| window.window().is_visible())
            || self
                .window_switcher
                .as_ref()
                .is_some_and(|window| window.ui.window().is_visible())
    }

    fn close_all(&mut self) {
        if let Some(window) = &self.quick {
            let _ = window.hide();
        }
        if let Some(window) = &self.usb {
            let _ = window.hide();
        }
        if let Some(window) = &self.overview {
            let _ = window.hide();
        }
        if let Some(window) = &self.keypad {
            let _ = window.hide();
        }
        for window in &self.identify {
            let _ = window.hide();
        }
        if let Some(window) = &self.tray_menu {
            let _ = window.hide();
        }
        if let Some(window) = &self.window_switcher {
            let _ = window.ui.hide();
        }
        let marker = ipc_runtime().join("smplos/native-popup.active");
        let _ = std::fs::remove_file(marker);
    }
}

struct WindowSwitcherPopup {
    ui: WindowSwitcherWindow,
    windows: Vec<Window>,
    selected: usize,
}

impl WindowSwitcherPopup {
    fn navigate(&mut self, direction: PopupDirection) {
        if self.windows.is_empty() {
            return;
        }
        self.selected = match direction {
            PopupDirection::Next => (self.selected + 1) % self.windows.len(),
            PopupDirection::Prev => {
                if self.selected == 0 {
                    self.windows.len() - 1
                } else {
                    self.selected - 1
                }
            }
            PopupDirection::Commit => self.selected,
        };
    }
}

struct UiState {
    config: BarConfigFile,
    paths: ConfigPaths,
    sampler: SystemSampler,
    system: SystemState,
    compositor: CompositorState,
    app_theme: ThemePalette,
    popup_theme: ThemePalette,
    keypad_override: Option<bool>,
    keypad_sheet: Option<serde_json::Value>,
    panel_update: Option<PanelUpdate>,
    panel_status: Option<panel::PanelStatus>,
    panel_retry_at: Instant,
    x11_panel: Option<X11Panel>,
    preview: bool,
    wayland_window_token: Option<usize>,
    wayland_window_seen: bool,
    sni_revision: u64,
    sni_status: sni::SniStatus,
    provider_revision: u64,
    provider_state: ProviderState,
    provider_error: String,
    last_system_sample: Instant,
    quick_commands: Vec<QuickCommand>,
    brightness_write: BrightnessWrite,
    brightness_command: Option<QuickCommand>,
    brightness_ui: slint::Weak<QuickSettingsWindow>,
}

impl UiState {
    fn new(config: BarConfigFile, paths: ConfigPaths) -> Self {
        let mut sampler = SystemSampler::new();
        Self {
            system: sampler.sample(),
            config,
            paths,
            sampler,
            compositor: CompositorState::default(),
            app_theme: ThemePalette::default(),
            popup_theme: ThemePalette::default(),
            keypad_override: None,
            keypad_sheet: None,
            panel_update: None,
            panel_status: None,
            panel_retry_at: Instant::now(),
            x11_panel: None,
            preview: false,
            wayland_window_token: None,
            wayland_window_seen: false,
            sni_revision: 0,
            sni_status: sni::SniStatus::default(),
            provider_revision: 0,
            provider_state: ProviderState::default(),
            provider_error: String::new(),
            last_system_sample: Instant::now(),
            quick_commands: Vec::new(),
            brightness_write: BrightnessWrite::default(),
            brightness_command: None,
            brightness_ui: slint::Weak::default(),
        }
    }

    fn reap_quick_commands(&mut self) {
        self.quick_commands
            .retain_mut(|command| match command.child.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() {
                        if let Some(ui) = command.ui.upgrade() {
                            ui.set_action_error(
                                format!("{} failed with exit status {status}", command.label)
                                    .into(),
                            );
                        }
                    }
                    false
                }
                Ok(None) => true,
                Err(error) => {
                    if let Some(ui) = command.ui.upgrade() {
                        ui.set_action_error(
                            format!("{} could not be checked: {error}", command.label).into(),
                        );
                    }
                    false
                }
            });
    }

    fn poll_brightness_write(&mut self) {
        let finished =
            self.brightness_command
                .as_mut()
                .and_then(|command| match command.child.try_wait() {
                    Ok(Some(status)) if !status.success() => {
                        Some(Err(format!("exit status {status}")))
                    }
                    Ok(Some(_)) => Some(Ok(())),
                    Ok(None) => None,
                    Err(error) => Some(Err(format!("could not be checked: {error}"))),
                });
        if let Some(result) = finished {
            let command = self
                .brightness_command
                .take()
                .expect("finished brightness command");
            match result {
                Ok(()) => {
                    self.brightness_write.retain_ui = self.brightness_write.pending.is_some();
                }
                Err(error) => {
                    self.brightness_write.retain_ui = true;
                    if let Some(ui) = command.ui.upgrade() {
                        ui.set_action_error(format!("{} failed: {error}", command.label).into());
                    }
                }
            }
        }
        if self.brightness_command.is_some() {
            return;
        }
        let Some(value) = self.brightness_write.take_ready(Instant::now()) else {
            return;
        };
        let value = value.to_string();
        let arguments = brightness_set_command(&value);
        let mut process = launch::command(arguments[0]);
        process
            .args(&arguments[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Some(ui) = self.brightness_ui.upgrade() {
            ui.set_action_error("".into());
        }
        match process.spawn() {
            Ok(child) => {
                self.brightness_command = Some(QuickCommand {
                    child,
                    label: "Setting brightness".to_owned(),
                    ui: self.brightness_ui.clone(),
                });
            }
            Err(error) => {
                if let Some(ui) = self.brightness_ui.upgrade() {
                    ui.set_action_error(format!("Setting brightness failed: {error}").into());
                }
            }
        }
    }

    fn refresh_system(&mut self) {
        if self.last_system_sample.elapsed() < Duration::from_millis(1_000) {
            apply_provider_state(&mut self.system, &self.provider_state);
            return;
        }
        self.last_system_sample = Instant::now();
        let retain_brightness = self.brightness_write.retain_ui
            || self.brightness_command.is_some()
            || self.brightness_write.pending.is_some();
        let brightness = self.system.brightness;
        self.system = self.sampler.sample();
        if retain_brightness {
            self.system.brightness = brightness;
            self.sampler.remember_brightness(brightness);
        }
        apply_provider_state(&mut self.system, &self.provider_state);
        if let Some(present) = self.keypad_override {
            self.system.keypad_present = present;
        }
    }

    fn apply_compositor_snapshot(&mut self, mut snapshot: CompositorState) {
        if snapshot.active_window_title.trim().is_empty() {
            snapshot.active_window_title = self.compositor.active_window_title.clone();
        }
        self.compositor = snapshot;
    }
}

#[derive(Clone, Deserialize, Debug)]
struct KeypadSheet {
    #[serde(default)]
    visible: bool,
    #[serde(default)]
    title: String,
    #[serde(default)]
    notice: Option<String>,
    #[serde(default)]
    keys: Vec<KeypadBinding>,
    #[serde(default)]
    knobs: Vec<KeypadKnob>,
    #[serde(default)]
    options: Option<KeypadOptions>,
}

#[derive(Clone, Default, Deserialize, Debug)]
struct KeypadBinding {
    #[serde(default)]
    control: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    icon: Option<String>,
    #[serde(default)]
    active: bool,
    #[serde(default)]
    bound: bool,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    row: i32,
    #[serde(default)]
    column: i32,
}

#[derive(Clone, Deserialize, Debug)]
struct KeypadKnob {
    control: String,
    #[serde(default)]
    row: i32,
    #[serde(default)]
    column: i32,
    #[serde(default)]
    ccw: KeypadBinding,
    #[serde(default)]
    press: KeypadBinding,
    #[serde(default)]
    cw: KeypadBinding,
}

#[derive(Clone, Deserialize, Debug)]
struct KeypadOptions {
    #[serde(rename = "clickThrough", default)]
    click_through: Option<bool>,
}

struct Arguments {
    hidden: bool,
    preview: bool,
    version: bool,
    check: bool,
    control_request: Option<Request>,
}

impl Arguments {
    fn parse(arguments: impl Iterator<Item = String>) -> Result<Self, io::Error> {
        let arguments: Vec<_> = arguments.collect();
        let joined = arguments.iter().map(String::as_str).collect::<Vec<_>>();
        let mut result = Self {
            hidden: joined.contains(&"--hidden"),
            preview: joined.contains(&"--preview") || joined.contains(&"--side-by-side"),
            version: joined.contains(&"--version"),
            check: joined.contains(&"--check"),
            control_request: None,
        };
        let command = joined.iter().find(|value| !value.starts_with('-')).copied();
        result.control_request = match command {
            None | Some("--resident") => None,
            Some("start") | Some("show") | Some("open") => Some(Request::Show),
            Some("hide") | Some("close") | Some("stop") => Some(Request::Hide),
            Some("toggle") => Some(Request::Toggle),
            Some("apply") | Some("reload") => Some(Request::Apply),
            Some("close-popups") => Some(Request::ClosePopups),
            Some("ensure") => Some(Request::Status),
            Some("redraw") | Some("refresh") => Some(Request::Apply),
            Some("identify") => Some(Request::Identify),
            Some("quit") | Some("kill") => Some(Request::Quit),
            Some("status") => Some(Request::Status),
            Some("set-keypad-present") => {
                let value = joined
                    .get(1)
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "set-keypad-present yes|no required",
                        )
                    })?
                    .to_ascii_lowercase();
                let present = match value.as_str() {
                    "yes" | "true" | "on" => true,
                    "no" | "false" | "off" => false,
                    _ => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!("invalid keypad presence {value}"),
                        ));
                    }
                };
                Some(Request::SetKeypadPresent { present })
            }
            Some("keypad-sheet") => {
                let source = joined.get(1).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "keypad-sheet FILE|JSON|- required",
                    )
                })?;
                let raw = if *source == "-" {
                    let mut input = String::new();
                    use std::io::Read;
                    std::io::stdin().read_to_string(&mut input)?;
                    input
                } else if Path::new(source).is_file() {
                    std::fs::read_to_string(source)?
                } else {
                    (*source).to_owned()
                };
                let sheet = serde_json::from_str(&raw).map_err(|error| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("invalid keypad sheet JSON: {error}"),
                    )
                })?;
                Some(Request::KeypadSheet { sheet })
            }
            Some("quick-settings") => Some(Request::Popup {
                name: Popup::QuickSettings,
                direction: None,
            }),
            Some("usb") => Some(Request::Popup {
                name: Popup::Usb,
                direction: None,
            }),
            Some("workspace-overview") => Some(Request::Popup {
                name: Popup::WorkspaceOverview,
                direction: None,
            }),
            Some("popup") => {
                let name = joined.get(1).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "popup NAME required")
                })?;
                if *name == "--close" {
                    return Ok(Self {
                        control_request: Some(Request::ClosePopups),
                        ..result
                    });
                }
                let popup = match *name {
                    "quick-settings" => Popup::QuickSettings,
                    "usb" => Popup::Usb,
                    "workspace-overview" => Popup::WorkspaceOverview,
                    "keypad-cheatsheet" => Popup::KeypadCheatsheet,
                    "window-switcher" => Popup::WindowSwitcher,
                    _ => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!("unknown popup {name}"),
                        ));
                    }
                };
                let direction = match joined.get(2).copied() {
                    None => None,
                    Some("next") => Some(PopupDirection::Next),
                    Some("prev") => Some(PopupDirection::Prev),
                    Some("commit") => Some(PopupDirection::Commit),
                    Some(value) => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!("invalid popup direction {value}"),
                        ));
                    }
                };
                if direction.is_some() && popup != Popup::WindowSwitcher {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "popup direction is only valid for window-switcher",
                    ));
                }
                Some(Request::Popup {
                    name: popup,
                    direction,
                })
            }
            Some(value) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unknown argument or command: {value}"),
                ));
            }
        };
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Once;

    static RENDERER_INIT: Once = Once::new();

    fn init_layout_renderer() {
        RENDERER_INIT.call_once(|| smpl_common::init(APP_ID, 800.0, 32.0).unwrap());
    }

    fn snapshot_after_layout(bar: &BarWindow) -> slint::SharedPixelBuffer<slint::Rgba8Pixel> {
        let result = Rc::new(RefCell::new(None));
        let result_for_timer = result.clone();
        let weak = bar.as_weak();
        slint::Timer::single_shot(Duration::from_millis(50), move || {
            if let Some(bar) = weak.upgrade() {
                *result_for_timer.borrow_mut() = bar.window().take_snapshot().ok();
            }
            let _ = slint::quit_event_loop();
        });
        slint::run_event_loop().unwrap();
        let snapshot = result.borrow_mut().take().expect("Slint renderer snapshot");
        snapshot
    }

    #[test]
    fn popup_callbacks_use_the_authoritative_os_coordinator() {
        assert_eq!(PopupTarget::QuickSettings.argument(), "quick-settings");
        assert_eq!(PopupTarget::Usb.argument(), "usb-popup");
        assert_eq!(
            PopupTarget::WorkspaceOverview.argument(),
            "workspace-overview"
        );
        assert_eq!(PopupTarget::Calendar.argument(), "calendar-popup");
        assert_eq!(PopupTarget::Notifications.argument(), "notification-hub");
        assert_eq!(PopupTarget::Start.argument(), "start-menu");
    }

    #[test]
    fn preview_is_only_supported_with_explicit_hyprland_geometry() {
        assert_eq!(
            preview_app_id(true, CompositorKind::Hyprland).unwrap(),
            PREVIEW_APP_ID
        );
        assert!(preview_app_id(true, CompositorKind::Niri).is_err());
        assert!(preview_app_id(true, CompositorKind::X11).is_err());
        assert!(preview_app_id(true, CompositorKind::Unavailable).is_err());
        assert_eq!(
            preview_app_id(false, CompositorKind::Unavailable).unwrap(),
            APP_ID
        );
    }

    #[test]
    fn hidden_duplicate_handoff_does_not_show_the_resident() {
        assert_eq!(duplicate_handoff(true), None);
        assert_eq!(duplicate_handoff(false), Some(Request::Show));
    }

    #[test]
    fn apply_reload_updates_resident_config_without_panicking_on_state_borrow() {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let paths = ConfigPaths::from_home(Some(manifest)).unwrap();
        let mut old_config = BarConfigFile::default();
        old_config.edge = PanelEdge::Top;
        let state = Rc::new(RefCell::new(UiState::new(old_config, paths)));

        let config = reload_state_config(&state).unwrap();

        assert_eq!(config.edge, PanelEdge::Bottom);
        assert_eq!(state.borrow().config.edge, PanelEdge::Bottom);
        assert!(state.try_borrow_mut().is_ok());
    }

    #[test]
    fn popup_dimensions_never_exceed_the_focused_monitor() {
        let mut compositor = CompositorState {
            focused_monitor: "DP-1".to_owned(),
            ..CompositorState::default()
        };
        compositor.monitors = vec![
            smpl_shell::monitor::Monitor {
                connector: "DP-1".to_owned(),
                width: 300,
                height: 360,
                scale: 1.0,
                ..smpl_shell::monitor::Monitor::default()
            },
            smpl_shell::monitor::Monitor {
                connector: "DP-2".to_owned(),
                width: 1920,
                height: 1080,
                scale: 1.0,
                ..smpl_shell::monitor::Monitor::default()
            },
        ];
        let (width, height) = fit_popup_to_monitor(&compositor, 430.0, 340.0);
        assert!((width - 280.0).abs() < f64::EPSILON);
        assert!((height - 312.0).abs() < f64::EPSILON);
        assert!(width <= 300.0 / 1.0 - 20.0);
        assert!(height <= 360.0 / 1.0 - 48.0);
    }

    #[test]
    fn panel_title_preserves_default_rules_and_names_dynamic_positions() {
        let mut config = BarConfigFile::default();
        assert_eq!(panel_title(&config, false), "smpl-bar");
        config.edge = PanelEdge::Top;
        assert_eq!(panel_title(&config, false), "smpl-bar:panel-top-pinned");
        config.edge = PanelEdge::Left;
        assert_eq!(panel_title(&config, false), "smpl-bar:panel-left-pinned");
        config.edge = PanelEdge::Right;
        assert_eq!(panel_title(&config, false), "smpl-bar:panel-right-pinned");
        config.mode = PanelMode::Floating;
        assert_eq!(panel_title(&config, true), "smpl-bar-preview");
    }

    #[test]
    fn keypad_popup_rejects_without_a_retained_sheet() {
        let state = Rc::new(RefCell::new(UiState::new(
            BarConfigFile::default(),
            ConfigPaths::from_home(Some(Path::new("/tmp"))).unwrap(),
        )));
        assert!(retained_keypad_sheet(&state).is_err());
        state.borrow_mut().keypad_sheet = Some(serde_json::json!({"visible": true}));
        assert!(retained_keypad_sheet(&state).is_ok());
    }

    #[test]
    fn arguments_accept_bar_ctl_and_popup_compatibility() {
        let arguments =
            Arguments::parse(["--resident", "--hidden"].into_iter().map(str::to_owned)).unwrap();
        assert!(arguments.hidden);
        assert!(arguments.control_request.is_none());
        let arguments = Arguments::parse(["popup", "usb"].into_iter().map(str::to_owned)).unwrap();
        assert_eq!(
            arguments.control_request,
            Some(Request::Popup {
                name: Popup::Usb,
                direction: None,
            })
        );
        for direction in [
            (None, PopupDirection::Next),
            (Some("next"), PopupDirection::Next),
            (Some("prev"), PopupDirection::Prev),
            (Some("commit"), PopupDirection::Commit),
        ] {
            let mut arguments = vec!["popup", "window-switcher"];
            if let Some(value) = direction.0 {
                arguments.push(value);
            }
            let parsed = Arguments::parse(arguments.into_iter().map(str::to_owned)).unwrap();
            assert_eq!(
                parsed.control_request,
                Some(Request::Popup {
                    name: Popup::WindowSwitcher,
                    direction: direction.0.map(|_| direction.1),
                })
            );
        }
        let arguments =
            Arguments::parse(["set-keypad-present", "yes"].into_iter().map(str::to_owned)).unwrap();
        assert_eq!(
            arguments.control_request,
            Some(Request::SetKeypadPresent { present: true })
        );
    }

    #[test]
    fn quick_settings_preserves_system_action_contracts() {
        for (name, command) in [
            ("wifi", "wifi-toggle"),
            ("bluetooth", "bt-toggle"),
            ("wired", "wired-toggle"),
            ("airplane", "airplane-toggle"),
            ("nightlight", "nightlight-toggle"),
            ("dnd", "dnd-toggle"),
            ("dictation", "dictation-toggle"),
        ] {
            assert_eq!(quick_toggle_command(name), Some(command));
        }

        assert_eq!(quick_toggle_command("vpn"), None);
        assert_eq!(volume_set_command("37"), ["volume-ctl", "set", "37"]);
        assert_eq!(
            brightness_set_command("64"),
            ["brightness-ctl", "64", "set"]
        );
        assert_eq!(SETTINGS_COMMAND, ["smplos-settings"]);
        assert_eq!(LOGOUT_COMMAND, ["smplos-session-logout", "--confirmed"]);
    }

    #[test]
    fn window_switcher_cycles_both_directions_and_starts_after_focus() {
        let windows = vec![
            Window {
                focused: true,
                ..Window::default()
            },
            Window::default(),
            Window::default(),
        ];
        assert_eq!(
            initial_window_switcher_index(&windows, PopupDirection::Next),
            1
        );
        assert_eq!(
            initial_window_switcher_index(&windows, PopupDirection::Prev),
            2
        );
        if std::env::var_os("SMPL_BAR_LAYOUT_RENDER").is_none() {
            return;
        }
        init_layout_renderer();
        let mut popup = WindowSwitcherPopup {
            ui: WindowSwitcherWindow::new().unwrap(),
            windows,
            selected: 1,
        };
        popup.navigate(PopupDirection::Next);
        assert_eq!(popup.selected, 2);
        popup.navigate(PopupDirection::Next);
        assert_eq!(popup.selected, 0);
        popup.navigate(PopupDirection::Prev);
        assert_eq!(popup.selected, 2);
    }

    fn verify_escape_closes_quick_settings_without_closing_persistent_panel() {
        let quick = QuickSettingsWindow::new().unwrap();
        let closes = Rc::new(Cell::new(0));
        let closes_for_callback = closes.clone();
        quick.on_close(move || closes_for_callback.set(closes_for_callback.get() + 1));
        quick.show().unwrap();
        quick
            .window()
            .dispatch_event(slint::platform::WindowEvent::KeyPressed {
                text: slint::platform::Key::Escape.into(),
            });
        assert_eq!(closes.get(), 1);

        let panel = BarWindow::new().unwrap();
        panel.show().unwrap();
        panel
            .window()
            .dispatch_event(slint::platform::WindowEvent::KeyPressed {
                text: slint::platform::Key::Escape.into(),
            });
        assert!(panel.window().is_visible());
        let _ = quick.hide();
        let _ = panel.hide();
    }

    fn verify_workspace_position_and_clock_settings() {
        let bar = BarWindow::new().unwrap();
        let mut config = BarConfigFile::default();
        config.left = vec![config::Module::Workspaces];
        config.right.clear();
        bar.show().unwrap();
        resize_window(bar.window(), 1000.0, 32.0);
        let theme = bar.global::<Theme>();
        theme.set_bg(slint::Color::from_argb_u8(0, 0, 0, 0));
        theme.set_accent(slint::Color::from_rgb_u8(255, 0, 0));
        theme.set_fg(slint::Color::from_rgb_u8(0, 0, 0));
        theme.set_fg_dim(slint::Color::from_argb_u8(0, 0, 0, 0));
        theme.set_opacity(0.0);
        bar.set_workspaces(ModelRc::new(VecModel::from_slice(&[
            WorkspaceUi {
                id: 1,
                label: "1".into(),
                occupied: true,
                visible: true,
                focused: true,
                temporary: false,
            },
            WorkspaceUi {
                id: 2,
                label: "2".into(),
                occupied: false,
                visible: false,
                focused: false,
                temporary: false,
            },
        ])));

        config.workspace_position = config::WorkspacePosition::Left;
        apply_config(&bar, &config);
        let left = snapshot_after_layout(&bar);
        let left_x = (0..left.width())
            .flat_map(|x| (0..left.height()).map(move |y| (x, y)))
            .find_map(|(x, y)| {
                let pixels = left.as_bytes();
                let offset = (y * left.width() + x) as usize * 4;
                (pixels[offset..offset + 4] == [255, 0, 0, 255]).then_some(x as f32)
            })
            .expect("left workspace button did not render");
        assert!(left_x < 30.0, "left workspace button started at {left_x}px");

        config.workspace_position = config::WorkspacePosition::Center;
        apply_config(&bar, &config);
        let center = snapshot_after_layout(&bar);
        let center_x = (0..center.width())
            .flat_map(|x| (0..center.height()).map(move |y| (x, y)))
            .find_map(|(x, y)| {
                let pixels = center.as_bytes();
                let offset = (y * center.width() + x) as usize * 4;
                (pixels[offset..offset + 4] == [255, 0, 0, 255]).then_some(x as f32)
            })
            .expect("centered workspace button did not render");
        let centered_first_button_x = center.width() as f32 / 2.0 - 42.0;
        assert!(
            (center_x - centered_first_button_x).abs() < 30.0,
            "centered workspace button started at {center_x}px in a {}px bar",
            center.width()
        );

        config.clock_24h = false;
        config.clock_format = config::ClockFormat::Time;
        apply_config(&bar, &config);
        assert!(bar.get_clock_main().ends_with(" AM") || bar.get_clock_main().ends_with(" PM"));
        assert!(bar.get_clock_sub().is_empty());

        config.clock_24h = true;
        config.clock_format = config::ClockFormat::Date;
        config.clock_date_format = config::ClockDateFormat::Iso;
        apply_config(&bar, &config);
        assert_eq!(bar.get_clock_main().chars().count(), 5);
        assert_eq!(bar.get_clock_sub().split('-').count(), 3);
        let _ = bar.hide();
    }

    #[test]
    fn brightness_writes_wait_and_keep_only_the_latest_value() {
        let mut writes = BrightnessWrite::default();
        let started = Instant::now();
        writes.schedule(35, started);
        writes.schedule(62, started + Duration::from_millis(40));

        assert_eq!(writes.take_ready(started + BRIGHTNESS_DEBOUNCE), None);
        assert_eq!(
            writes.take_ready(started + BRIGHTNESS_DEBOUNCE + Duration::from_millis(40)),
            Some(62)
        );
        assert_eq!(writes.take_ready(started + Duration::from_secs(1)), None);
    }

    #[test]
    fn keypad_sheet_is_strictly_typed_but_tolerates_unbound_rows() {
        let value = serde_json::json!({
            "visible": true,
            "title": "Editor",
            "keys": [{
                "control": "key1",
                "label": "Save",
                "active": true,
                "bound": true,
                "row": 0,
                "column": 0
            }, {
                "control": "key2",
                "row": 0,
                "column": 1
            }],
            "knobs": [{
                "control": "knob1",
                "row": 0,
                "ccw": {"label": "Down", "bound": true},
                "press": {"label": "Reset", "bound": true},
                "cw": {"label": "Up", "bound": true}
            }]
        });
        let sheet: KeypadSheet = serde_json::from_value(value).unwrap();
        assert_eq!(sheet.keys.len(), 2);
        assert_eq!(sheet.keys[1].control, "key2");
        assert_eq!(sheet.knobs.len(), 1);
    }

    #[test]
    fn compositor_updates_retain_real_title_during_shell_focus_transitions() {
        let mut state = UiState::new(
            BarConfigFile::default(),
            ConfigPaths::from_home(Some(Path::new("/tmp"))).unwrap(),
        );
        let real = CompositorState {
            active_window_title: "GitHub Copilot".to_owned(),
            ..CompositorState::default()
        };
        state.apply_compositor_snapshot(real);
        state.apply_compositor_snapshot(CompositorState::default());
        assert_eq!(
            state.compositor.active_window_title, "GitHub Copilot",
            "bar and popup self-focus must not erase the last real client"
        );
        state.apply_compositor_snapshot(CompositorState {
            active_window_title: "Terminal".to_owned(),
            ..CompositorState::default()
        });
        assert_eq!(state.compositor.active_window_title, "Terminal");
    }

    #[test]
    fn renderer_keeps_fixed_icons_inside_a_32px_bar() {
        if std::env::var_os("SMPL_BAR_LAYOUT_RENDER").is_none() {
            return;
        }
        init_layout_renderer();
        let bar = BarWindow::new().unwrap();
        bar.set_show_start(true);
        bar.set_show_workspaces(false);
        bar.set_show_title(true);
        bar.set_window_title("".into());
        bar.set_show_usb(false);
        bar.set_show_keypad(false);
        bar.set_show_sync(false);
        bar.set_show_dictation(false);
        bar.set_show_keyboard(false);
        bar.set_show_bluetooth(false);
        bar.set_show_wifi(false);
        bar.set_show_network(false);
        bar.set_show_battery(false);
        bar.set_show_sni(false);
        bar.set_show_clock(false);
        bar.set_show_volume(true);
        bar.set_volume(50);
        bar.set_volume_muted(false);
        bar.set_show_notifications(true);
        let theme = bar.global::<Theme>();
        theme.set_bg(slint::Color::from_argb_u8(0, 0, 0, 0));
        theme.set_bg_light(slint::Color::from_argb_u8(0, 0, 0, 0));
        theme.set_bg_lighter(slint::Color::from_argb_u8(0, 0, 0, 0));
        theme.set_fg(slint::Color::from_rgb_u8(255, 255, 255));
        theme.set_accent(slint::Color::from_rgb_u8(255, 255, 255));
        theme.set_opacity(0.0);

        bar.window().set_size(slint::LogicalSize::new(800.0, 32.0));
        bar.show().unwrap();
        let result = Rc::new(RefCell::new(None));
        let weak = bar.as_weak();
        let result_for_timer = result.clone();
        slint::Timer::single_shot(Duration::from_millis(150), move || {
            let Some(bar) = weak.upgrade() else {
                slint::quit_event_loop().unwrap();
                return;
            };
            *result_for_timer.borrow_mut() = bar.window().take_snapshot().ok();
            slint::quit_event_loop().unwrap();
        });
        slint::run_event_loop().unwrap();
        let snapshot = result.borrow().clone().expect("Slint renderer snapshot");
        assert_eq!((snapshot.width(), snapshot.height()), (800, 32));

        let pixels = snapshot.as_bytes();
        let alpha = |x: u32, y: u32| pixels[(y * 800 + x) as usize * 4 + 3];
        let visible = |x_range: std::ops::Range<u32>| {
            (0..32)
                .flat_map(|y| x_range.clone().map(move |x| (x, y)))
                .filter(|(x, y)| alpha(*x, *y) > 8)
                .collect::<Vec<_>>()
        };
        let left = visible(0..36);
        let right = visible(720..800);
        let all_visible = visible(0..800);
        assert!(
            !all_visible.is_empty(),
            "no Slint foreground pixels rendered: {all_visible:?}"
        );
        for (name, bounds) in [("start", left), ("right controls", right)] {
            assert!(
                !bounds.is_empty(),
                "{name} icon did not paint; visible points: {all_visible:?}"
            );
            assert!(bounds.iter().all(|(x, _)| *x > 0 && *x < 799));
            assert!(bounds.iter().all(|(_, y)| *y > 0 && *y < 31));
        }
        renderer_bounds_quick_settings_and_scrolls_short_viewports();
        verify_workspace_position_and_clock_settings();
        verify_escape_closes_quick_settings_without_closing_persistent_panel();
        verify_window_switcher_keyboard_contract();
    }

    fn verify_window_switcher_keyboard_contract() {
        let switcher = WindowSwitcherWindow::new().unwrap();
        let closes = Rc::new(Cell::new(0));
        let chooses = Rc::new(RefCell::new(Vec::<i32>::new()));
        let navigations = Rc::new(RefCell::new(Vec::<i32>::new()));
        let closes_for_callback = closes.clone();
        let chooses_for_callback = chooses.clone();
        let navigations_for_callback = navigations.clone();
        switcher.on_close(move || closes_for_callback.set(closes_for_callback.get() + 1));
        switcher.on_choose(move |index| chooses_for_callback.borrow_mut().push(index));
        switcher.on_navigate(move |delta| navigations_for_callback.borrow_mut().push(delta));
        switcher.set_selected_index(1);
        switcher.show().unwrap();
        switcher
            .window()
            .dispatch_event(slint::platform::WindowEvent::KeyPressed {
                text: slint::platform::Key::RightArrow.into(),
            });
        switcher
            .window()
            .dispatch_event(slint::platform::WindowEvent::KeyPressed {
                text: slint::platform::Key::Return.into(),
            });
        switcher
            .window()
            .dispatch_event(slint::platform::WindowEvent::KeyPressed {
                text: slint::platform::Key::Escape.into(),
            });
        switcher
            .window()
            .dispatch_event(slint::platform::WindowEvent::KeyReleased {
                text: slint::platform::Key::Alt.into(),
            });
        assert_eq!(&*navigations.borrow(), &[1]);
        assert_eq!(&*chooses.borrow(), &[1, 1]);
        assert_eq!(closes.get(), 1);
    }

    fn renderer_bounds_quick_settings_and_scrolls_short_viewports() {
        renderer_bounds_quick_settings_case(430.0, 500.0, 2, false);
        renderer_bounds_quick_settings_case(430.0, 340.0, 2, true);
        renderer_bounds_quick_settings_case(280.0, 300.0, 1, true);
    }

    fn renderer_bounds_quick_settings_case(
        width: f32,
        height: f32,
        expected_columns: i32,
        should_scroll: bool,
    ) {
        let quick = QuickSettingsWindow::new().unwrap();
        let volume_changes = Rc::new(RefCell::new(Vec::<i32>::new()));
        let volume_changes_for_callback = volume_changes.clone();
        quick.on_set_volume(move |value| {
            volume_changes_for_callback.borrow_mut().push(value);
        });
        quick.set_wifi_available(true);
        quick.set_bluetooth_available(true);
        quick.set_wired_available(true);
        quick.set_nightlight_available(true);
        quick.set_dictation_available(true);
        quick.set_network_label("An intentionally long wireless network name".into());
        quick.set_bluetooth_label("Controller connected".into());

        let volume_input_phase = Rc::new(Cell::new(0_u8));
        let volume_input_attempts = Rc::new(Cell::new(0_u8));
        let failures = Rc::new(RefCell::new(Vec::<String>::new()));
        quick.show().unwrap();
        size_popup_after_show(quick.window(), width as f64, height as f64);

        let timer = slint::Timer::default();
        let weak = quick.as_weak();
        let timer_failures = failures.clone();
        let timer_volume_input_phase = volume_input_phase.clone();
        let timer_volume_input_attempts = volume_input_attempts.clone();
        timer.start(slint::TimerMode::Repeated, Duration::from_millis(140), move || {
            let Some(quick) = weak.upgrade() else {
                timer_failures.borrow_mut().push("quick settings window disappeared".into());
                let _ = slint::quit_event_loop();
                return;
            };
            let snapshot = quick.window().take_snapshot();
            if let Ok(snapshot) = snapshot {
                if snapshot.width() != width as u32 || snapshot.height() != height as u32 {
                    timer_failures.borrow_mut().push(format!(
                        "{width}x{height}: snapshot was {}x{}",
                        snapshot.width(),
                        snapshot.height()
                    ));
                }
            } else {
                timer_failures
                    .borrow_mut()
                    .push(format!("{width}x{height}: renderer returned no snapshot"));
            }

            if quick.get_layout_columns() != expected_columns {
                timer_failures.borrow_mut().push(format!(
                    "{width}x{height}: expected {expected_columns} columns, got {}",
                    quick.get_layout_columns()
                ));
            }
            for (name, actual, expected) in [
                ("slider icon width", quick.get_layout_slider_icon_size(), 30.0),
                (
                    "slider glyph width",
                    quick.get_layout_slider_glyph_width(),
                    30.0,
                ),
                (
                    "slider glyph height",
                    quick.get_layout_slider_glyph_height(),
                    30.0,
                ),
                ("card icon width", quick.get_layout_card_icon_size(), 34.0),
                (
                    "card glyph width",
                    quick.get_layout_card_glyph_width(),
                    34.0,
                ),
                (
                    "card glyph height",
                    quick.get_layout_card_glyph_height(),
                    34.0,
                ),
                ("action icon width", quick.get_layout_action_icon_size(), 26.0),
                (
                    "action glyph width",
                    quick.get_layout_action_glyph_width(),
                    26.0,
                ),
                (
                    "action glyph height",
                    quick.get_layout_action_glyph_height(),
                    26.0,
                ),
            ] {
                if (actual - expected).abs() > 0.5 {
                    timer_failures.borrow_mut().push(format!(
                        "{width}x{height}: {name}={actual}, expected {expected}"
                    ));
                }
            }
            for (name, actual, expected) in [
                (
                    "volume icon column",
                    quick.get_layout_slider_icon_column_width(),
                    30.0,
                ),
                (
                    "volume label column",
                    quick.get_layout_slider_label_column_width(),
                    64.0,
                ),
                (
                    "volume value column",
                    quick.get_layout_slider_value_column_width(),
                    38.0,
                ),
                (
                    "brightness icon column",
                    quick.get_layout_brightness_icon_column_width(),
                    30.0,
                ),
                (
                    "brightness label column",
                    quick.get_layout_brightness_label_column_width(),
                    64.0,
                ),
                (
                    "brightness value column",
                    quick.get_layout_brightness_value_column_width(),
                    38.0,
                ),
            ] {
                if (actual - expected).abs() > 0.5 {
                    timer_failures.borrow_mut().push(format!(
                        "{width}x{height}: {name}={actual}, expected {expected}"
                    ));
                }
            }
            if quick.get_layout_slider_track_column_width() < 72.0
                || quick.get_layout_brightness_track_column_width() < 72.0
                || !quick.get_layout_sliders_valid()
                || !quick.get_layout_cards_valid()
                || !quick.get_layout_actions_valid()
            {
                timer_failures.borrow_mut().push(format!(
                    "{width}x{height}: control geometry invalid; sliders={}, cards={}, actions={}, volume-track={}, brightness-track={}",
                    quick.get_layout_sliders_valid(),
                    quick.get_layout_cards_valid(),
                    quick.get_layout_actions_valid(),
                    quick.get_layout_slider_track_column_width(),
                    quick.get_layout_brightness_track_column_width(),
                ));
            }
            for (name, actual) in [
                ("slider glyph x", quick.get_layout_slider_glyph_x()),
                ("slider glyph y", quick.get_layout_slider_glyph_y()),
                ("card glyph x", quick.get_layout_card_glyph_x()),
                ("card glyph y", quick.get_layout_card_glyph_y()),
                ("action glyph x", quick.get_layout_action_glyph_x()),
                ("action glyph y", quick.get_layout_action_glyph_y()),
                (
                    "slider icon center offset",
                    quick.get_layout_slider_icon_offset_y(),
                ),
                (
                    "card icon center offset",
                    quick.get_layout_card_icon_offset_y(),
                ),
                (
                    "action icon center offset",
                    quick.get_layout_action_icon_offset_y(),
                ),
            ] {
                if actual.abs() > 0.5 {
                    timer_failures.borrow_mut().push(format!(
                        "{width}x{height}: {name} is off-center by {actual}"
                    ));
                }
            }
            let content_width = quick.get_layout_content_width();
            let viewport_width = quick.get_layout_viewport_width();
            if quick.get_layout_overflows_width()
                || content_width > viewport_width + 0.5
                || viewport_width > width
            {
                timer_failures.borrow_mut().push(format!(
                    "{width}x{height}: horizontal overflow content={content_width} viewport={viewport_width}"
                ));
            }
            if !should_scroll {
                use slint::platform::{PointerEventButton, WindowEvent};

                let track_x = quick.get_layout_volume_track_x();
                let track_y = quick.get_layout_volume_track_y();
                let track_width = quick.get_layout_volume_track_width();
                assert!(
                    track_width >= 72.0,
                    "volume track is unusably narrow: {track_width}"
                );
                let y = track_y + 14.0;
                let start = slint::LogicalPosition::new(track_x + track_width * 0.25, y);
                let dragged = slint::LogicalPosition::new(
                    track_x + track_width * 0.75,
                    y,
                );
                match timer_volume_input_phase.get() {
                    0 => {
                        quick.window().dispatch_event(WindowEvent::PointerMoved {
                            position: start,
                        });
                        quick.window().dispatch_event(WindowEvent::PointerPressed {
                            position: start,
                            button: PointerEventButton::Left,
                        });
                        timer_volume_input_phase.set(1);
                    }
                    1 => {
                        if !quick.get_volume_dragging()
                            && timer_volume_input_attempts.get() < 8
                        {
                            timer_volume_input_attempts
                                .set(timer_volume_input_attempts.get() + 1);
                            quick.window().dispatch_event(WindowEvent::PointerMoved {
                                position: start,
                            });
                            quick.window().dispatch_event(WindowEvent::PointerPressed {
                                position: start,
                                button: PointerEventButton::Left,
                            });
                            return;
                        }
                        assert!(
                            quick.get_volume_dragging(),
                            "pointer press did not reach volume track at {track_x},{track_y} width {track_width}; value={}",
                            quick.get_volume()
                        );
                        assert!(
                            !volume_changes.borrow().is_empty(),
                            "pointer press did not invoke the volume callback"
                        );
                        quick.window().dispatch_event(WindowEvent::PointerMoved {
                            position: dragged,
                        });
                        timer_volume_input_phase.set(2);
                    }
                    2 => {
                        assert!(
                            (quick.get_volume() - 75).abs() <= 1,
                            "pointer drag did not update volume: {}",
                            quick.get_volume()
                        );
                        assert!(
                            volume_changes.borrow().len() >= 2,
                            "pointer drag did not invoke the volume callback"
                        );
                        quick.window().dispatch_event(WindowEvent::PointerReleased {
                            position: dragged,
                            button: PointerEventButton::Left,
                        });
                        timer_volume_input_phase.set(3);
                    }
                    3 => {
                        assert_eq!(quick.get_volume_dragging(), false);
                        assert_eq!(
                            volume_changes.borrow().last().copied(),
                            Some(quick.get_volume()),
                            "pointer release did not invoke the volume callback"
                        );
                        quick.window().dispatch_event(WindowEvent::PointerScrolled {
                            position: dragged,
                            delta_x: 0.0,
                            delta_y: -60.0,
                        });
                        timer_volume_input_phase.set(4);
                    }
                    4 => {
                        assert_eq!(quick.get_volume_dragging(), false);
                        assert_eq!(
                            volume_changes.borrow().last().copied(),
                            Some(quick.get_volume()),
                            "wheel event did not invoke the volume callback"
                        );
                        timer_volume_input_phase.set(5);
                    }
                    _ => timer_volume_input_phase.set(6),
                }
            }
            let content_height = quick.get_layout_content_height();
            let viewport_height = quick.get_layout_viewport_height();
            let content_exceeds_viewport = content_height > viewport_height + 0.5;
            if quick.get_layout_scrolls() != content_exceeds_viewport {
                timer_failures.borrow_mut().push(format!(
                    "{width}x{height}: scroll={}; content={content_height}, viewport={viewport_height}",
                    quick.get_layout_scrolls()
                ));
            }
            if content_exceeds_viewport && !quick.get_layout_scrolls() {
                timer_failures.borrow_mut().push(format!(
                    "{width}x{height}: clipped content is not scrollable"
                ));
            }
            if should_scroll && !quick.get_layout_scrolls() {
                timer_failures.borrow_mut().push(format!(
                    "{width}x{height}: constrained viewport must expose vertical scrolling"
                ));
            }
            if !should_scroll && quick.get_layout_scrolls() {
                timer_failures.borrow_mut().push(format!(
                    "{width}x{height}: 430x500 should contain all quick settings without scrolling"
                ));
            }
            if quick.get_layout_scroll_indicator_visible() != should_scroll {
                timer_failures.borrow_mut().push(format!(
                    "{width}x{height}: scroll indicator visible={}, expected {should_scroll}",
                    quick.get_layout_scroll_indicator_visible()
                ));
            }
            if !should_scroll
                && (viewport_height <= 0.0
                    || content_height <= 0.0
                    || content_height > height
                    || quick.get_layout_scrolls())
            {
                timer_failures.borrow_mut().push(format!(
                    "{width}x{height}: intended content is not wholly laid out; content={content_height}, viewport={viewport_height}"
                ));
            }

            if !should_scroll && timer_volume_input_phase.get() < 6 {
                return;
            }
            let _ = slint::quit_event_loop();
        });
        slint::run_event_loop().unwrap();
        drop(timer);
        assert!(
            failures.borrow().is_empty(),
            "quick settings layout failures: {}",
            failures.borrow().join("; ")
        );
    }
}
