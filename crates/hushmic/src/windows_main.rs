//! Windows CLI and GUI entrypoint (`main()`), sharing `hushmic` UI, config,
//! CLI help, and pure-Rust file cleaning with the Linux build.

use std::cell::{Cell, RefCell};
use std::io::Write;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, PeekMessageW, PostMessageW, PostThreadMessageW,
    TranslateMessage, MSG, PM_NOREMOVE, WM_NULL,
};

use eframe::egui;
use hushmic::appstate::{Action, AppState, Page, TrayHost};
use hushmic::config::Config;
use hushmic::config_cli;
use hushmic::platform::desktop::{
    DesktopWindow, Instance, Tray, TrayAction, TrayMic, TraySnapshot,
};
use hushmic::platform::runtime::{RuntimeOptions, WindowsRuntime};
use hushmic::platform::{self, audio::devices};
use hushmic::window::{self, Link, WinHost};
use hushmic::windowstate;

pub fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();

    if args.len() > 1 && args[0] == "clean" && args[1] == "--worker" {
        std::process::exit(hushmic::files::worker::main(&args[2..]));
    }

    match help_request(&args) {
        Help::None => {}
        Help::Text(text) => {
            let _ = std::io::stdout().write_all(text.as_bytes());
            return;
        }
        Help::Unknown(msg) => {
            eprintln!("{msg}");
            std::process::exit(1);
        }
    }

    if matches!(args.as_slice(), [v] if v == "-V" || v == "version") {
        args = vec!["--version".into()];
    }

    if args.first().is_some_and(|a| a == "clean") {
        std::process::exit(hushmic::files::cli::main(&args[1..]));
    }

    if args.first().is_some_and(|a| a == "open-files") {
        std::process::exit(hushmic::files::cli::open_files(&args[1..]));
    }

    if args.first().is_some_and(|a| a == "devices") {
        let (code, out) = cli_devices(&args);
        emit_cli_and_exit(code, &out);
    }

    if args.first().is_some_and(|a| a == "config") {
        let (code, out) = cli_config(&args);
        emit_cli_and_exit(code, &out);
    }

    if args.as_slice() == ["cable-status"] {
        match devices::cable_health() {
            devices::CableHealth::Ready(_) => {
                let _ = std::io::stdout().write_all(b"ready\n");
                std::process::exit(0);
            }
            devices::CableHealth::NotInstalled => {
                let _ = std::io::stdout().write_all(b"not-installed\n");
                std::process::exit(1);
            }
            devices::CableHealth::Error(e) => {
                eprintln!("{e}");
                std::process::exit(2);
            }
            devices::CableHealth::RegisteredNoPair => {
                let _ = std::io::stdout().write_all(b"registered-no-pair\n");
                std::process::exit(3);
            }
        }
    }

    if matches!(
        args.first().map(String::as_str),
        Some(
            "status"
                | "mode"
                | "toggle"
                | "unmute-to"
                | "quit"
                | "watch"
                | "refresh"
                | "retry"
                | "shortcuts"
                | "miccheck"
                | "notice"
                | "profile"
        )
    ) || (cfg!(feature = "speakers") && args.first().is_some_and(|s| s == "speakers"))
    {
        cli_control_and_exit(&args);
    }

    if args.first().map(String::as_str) == Some("--window") {
        let opts = match window::parse_args(&args[1..]) {
            Ok(o) => o,
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        };
        window::set_panic_exits();
        let result = window::run(opts, hushmic::pages::layer);
        let code = window::exit_code(&result, window::first_frame_shown());
        if let Err(e) = &result {
            eprintln!("hushmic: the window failed: {e}");
            std::process::exit(code);
        }
        return;
    }

    let tray_mode = args.iter().any(|a| a == "--tray");
    let headless = args.iter().any(|a| a == "--headless");
    let enable_once = args.iter().any(|a| a == "--enable-once");
    let version = args.iter().any(|a| a == "--version");
    let doctor = args.iter().any(|a| a == "--doctor");
    let open_setup = args.iter().any(|a| a == "--setup");
    const KNOWN_FLAGS: [&str; 6] = [
        "--tray",
        "--headless",
        "--enable-once",
        "--version",
        "--doctor",
        "--setup",
    ];
    if let Some(msg) = flags_problem(&args, &KNOWN_FLAGS) {
        eprintln!("{msg}");
        std::process::exit(1);
    }

    if version {
        let paths = platform::Paths::resolve();
        let out = format!(
            "hushmic {}\nconfig: {}\nmodels: {}\nonnxruntime: {}\n",
            env!("CARGO_PKG_VERSION"),
            Config::path().display(),
            paths.model_dir.display(),
            paths.dylib.display(),
        );
        let _ = std::io::stdout().write_all(out.as_bytes());
        return;
    }

    if doctor {
        let (report, healthy) = platform::doctor_report();
        let _ = std::io::stdout().write_all(report.as_bytes());
        std::process::exit(if healthy { 0 } else { 1 });
    }

    if let Err(e) = platform::desktop::register_app_id() {
        eprintln!("[hushmic] warning: AppUserModelID registration failed: {e}");
    }

    let instance = match Instance::acquire(open_setup) {
        Ok(Some(inst)) => inst,
        Ok(None) => {
            if tray_mode || headless || enable_once {
                eprintln!("hushmic is already running");
                std::process::exit(3);
            }
            return;
        }
        Err(e) => {
            eprintln!("hushmic: single-instance initialization failed: {e}");
            std::process::exit(1);
        }
    };

    let cfg = Config::load();
    let ui = windowstate::at_start(windowstate::load(), Config::path().is_file());
    let enable_tray = cfg.tray && !headless;
    let tray_host = if enable_tray {
        TrayHost::Registered
    } else {
        TrayHost::Disabled
    };

    let rt_opts = RuntimeOptions {
        headless,
        tray_host,
        probe_audio: true,
        persist: true,
        files_cache_dir: None,
    };
    let initial_state = WindowsRuntime::initial_state(&cfg, &ui, &rt_opts);
    let wake = DesktopWake::new();
    let (link, backend) = Link::in_process(initial_state, wake.callback());
    let mut rt_handle = match WindowsRuntime::start(cfg, ui, backend, rt_opts) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("hushmic: {e}");
            std::process::exit(1);
        }
    };

    window::set_panic_exits();
    let result = run_desktop(
        instance,
        link,
        wake,
        rt_handle.quit_signal(),
        DesktopOptions {
            enable_tray,
            headless,
            tray_mode,
            open_setup,
        },
    );
    rt_handle.shutdown();

    let code = window::exit_code(&result, window::first_frame_shown());
    if let Err(e) = &result {
        eprintln!("hushmic: the window failed: {e}");
        std::process::exit(code);
    }
    let _ = enable_once;
}

// The audio runtime outlives each eframe window. Never retain a previous
// window's repaint callback or HWND after the window is closed.
#[derive(Clone)]
struct DesktopWake {
    thread: u32,
    hwnd: Arc<AtomicIsize>,
    context: Arc<Mutex<Option<egui::Context>>>,
}

impl DesktopWake {
    fn new() -> Self {
        // Create the thread message queue before any worker can post to it.
        unsafe {
            let _ = PeekMessageW(&mut MSG::default(), None, 0, 0, PM_NOREMOVE);
        }
        Self {
            thread: unsafe { GetCurrentThreadId() },
            hwnd: Arc::new(AtomicIsize::new(0)),
            context: Default::default(),
        }
    }

    fn set_hwnd(&self, hwnd: isize) {
        self.hwnd.store(hwnd, Ordering::Release);
    }

    fn callback(&self) -> impl Fn() + Send + Sync + 'static {
        let wake = self.clone();
        move || {
            let ctx = wake
                .context
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(ctx) = ctx {
                // Non-zero delay avoids egui's two-frame double-repaint behavior.
                ctx.request_repaint_after(Duration::from_millis(1));
            } else {
                let hwnd = wake.hwnd.load(Ordering::Acquire);
                unsafe {
                    if hwnd != 0 {
                        let _ = PostMessageW(
                            Some(HWND(hwnd as *mut std::ffi::c_void)),
                            WM_NULL,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    } else {
                        let _ = PostThreadMessageW(wake.thread, WM_NULL, WPARAM(0), LPARAM(0));
                    }
                }
            }
        }
    }
}

struct ClearWakeHwnd<'a>(&'a DesktopWake);

impl Drop for ClearWakeHwnd<'_> {
    fn drop(&mut self) {
        self.0.set_hwnd(0);
    }
}

struct Desktop {
    instance: Instance,
    tray: RefCell<Option<Tray>>,
    quit: Arc<AtomicBool>,
    wake: DesktopWake,
    last_tray_sync: Cell<Option<(u64, bool)>>,
}

struct DesktopOptions {
    enable_tray: bool,
    headless: bool,
    tray_mode: bool,
    open_setup: bool,
}

#[derive(Default)]
struct WindowRequest {
    show: bool,
    setup: bool,
    hide: bool,
    quit_clicked: bool,
}

impl Desktop {
    fn events(&self, link: &Link, visible: bool, state: Option<&AppState>) -> WindowRequest {
        let mut request = WindowRequest::default();
        if self.instance.take_show() {
            request.show = true;
            request.setup = self.instance.take_setup();
        }
        if let Some(tray) = self.tray.borrow_mut().as_mut() {
            let key = (link.changes(), visible);
            if self.last_tray_sync.get() != Some(key) {
                if let Some(state) = state {
                    tray.publish(&tray_snapshot(state, visible));
                    self.last_tray_sync.set(Some(key));
                } else if let Some(state) = link.state() {
                    tray.publish(&tray_snapshot(&state, visible));
                    self.last_tray_sync.set(Some(key));
                }
            }
            while let Some(action) = tray.try_recv() {
                match action {
                    TrayAction::Show => request.show = true,
                    TrayAction::Hide => request.hide = true,
                    TrayAction::Setup => {
                        request.setup = true;
                        request.show = true;
                    }
                    TrayAction::Quit => {
                        request.quit_clicked = true;
                        link.send(Action::FilesAskQuit);
                    }
                    TrayAction::SetMode(m) => link.send(Action::SetMode(m)),
                    TrayAction::SetModel(m) => link.send(Action::SetModel(m)),
                    TrayAction::SetStrength(s) => link.send(Action::SetStrength(s)),
                    TrayAction::SelectMicrophone(mic) => link.send(Action::SelectMic(mic)),
                }
            }
        }
        if request.setup {
            link.send(Action::UiFirstRun(Some(1)));
            link.send(Action::UiPage(Page::FirstRun));
        }
        request
    }
}

struct WindowsUiHost {
    desktop: Rc<Desktop>,
    window: Option<DesktopWindow>,
}

impl WinHost for WindowsUiHost {
    fn on_init(&mut self, cc: &eframe::CreationContext<'_>, _link: &Link) {
        self.window = DesktopWindow::from_creation_context(cc);
        *self
            .desktop
            .wake
            .context
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(cc.egui_ctx.clone());
    }

    fn on_update(&mut self, ctx: &egui::Context, link: &Link, state: Option<&AppState>) -> bool {
        let request = self.desktop.events(link, true, state);
        if request.show {
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            if let Some(win) = self.window {
                win.restore();
            }
        }
        !request.hide && !self.desktop.quit.load(Ordering::Acquire)
    }
}

fn run_desktop(
    mut instance: Instance,
    link: Link,
    wake: DesktopWake,
    quit: Arc<AtomicBool>,
    options: DesktopOptions,
) -> Result<(), String> {
    let DesktopOptions {
        enable_tray,
        headless,
        tray_mode,
        open_setup,
    } = options;
    if !headless {
        instance.start_listener(wake.callback())?;
    }
    let mut show = !headless && (!tray_mode || !enable_tray);
    let mut asked = open_setup.then_some(Page::FirstRun);
    let tray = if enable_tray {
        let state = link.state().expect("in-process link has initial state");
        match Tray::spawn(tray_snapshot(&state, show), wake.callback()) {
            Ok(tray) => {
                wake.set_hwnd(tray.hwnd());
                Some(tray)
            }
            Err(e) => {
                eprintln!("[hushmic] tray icon error: {e}");
                show = true;
                None
            }
        }
    } else {
        None
    };
    let desktop = Rc::new(Desktop {
        instance,
        tray: RefCell::new(tray),
        quit,
        wake,
        last_tray_sync: Cell::new(None),
    });
    let _clear_wake_hwnd = ClearWakeHwnd(&desktop.wake);
    let mut prompted = false;
    while !desktop.quit.load(Ordering::Acquire) {
        if show {
            let opts = window::Options {
                size: link.state().and_then(|s| s.ui.size),
                page: asked,
                ..Default::default()
            };
            let host = WindowsUiHost {
                desktop: desktop.clone(),
                window: None,
            };
            let result = window::run_with_link(
                opts,
                link.clone(),
                asked.take(),
                Default::default(),
                Some(Box::new(host)),
                hushmic::pages::layer,
            );
            *desktop
                .wake
                .context
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = None;
            if desktop.tray.borrow().is_none() && !headless {
                return result;
            }
            if let Err(e) = result {
                eprintln!("[hushmic] window failed: {e}");
            }
            link.send(Action::UiFocused(false));
            link.send(Action::UiShows(None));
            prompted = link.state().is_some_and(|s| s.files.ask_quit);
            if prompted {
                link.send(Action::FilesQuit(false));
            }
            show = false;
            continue;
        }

        // In tray mode there is no OpenGL window, animation or repaint timer.
        // Keep servicing the native tray menu and single-instance signals.
        let request = desktop.events(&link, false, None);
        if request.quit_clicked {
            prompted = false;
        }
        let ask_quit = link.state().is_some_and(|s| s.files.ask_quit);
        if (!headless && request.show) || (ask_quit && !prompted) {
            show = true;
            asked = request.setup.then_some(Page::FirstRun);
            continue;
        }
        prompted = ask_quit;
        let mut msg = MSG::default();
        unsafe {
            match GetMessageW(&mut msg, None, 0, 0).0 {
                -1 => return Err(windows::core::Error::from_thread().to_string()),
                0 => break,
                _ => {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
    }
    Ok(())
}

fn tray_snapshot(s: &AppState, window_visible: bool) -> TraySnapshot {
    TraySnapshot {
        mode: s.mode,
        model: s.sound.current.model,
        strength: s.sound.current.strength,
        microphones: s
            .mic
            .devices
            .iter()
            .filter(|d| d.present)
            .map(|d| TrayMic {
                id: d.name.clone(),
                label: d.description.clone(),
            })
            .collect(),
        selected_microphone: s.mic.selected.clone(),
        window_visible,
        attention: s.engine.error.clone(),
    }
}

fn emit_cli_and_exit(code: i32, out: &str) -> ! {
    if !out.is_empty() {
        let text = if out.ends_with('\n') {
            out.to_string()
        } else {
            format!("{out}\n")
        };
        if code == 0 {
            let _ = std::io::stdout().write_all(text.as_bytes());
        } else {
            let _ = std::io::stderr().write_all(text.as_bytes());
        }
    }
    std::process::exit(code);
}

fn cli_control_and_exit(args: &[String]) -> ! {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let cmd = words[0];
    let valid = match words.as_slice() {
        ["status"] | ["status", "--json"] => true,
        ["mode"] | ["mode", "suppress" | "bypass" | "mute" | "off"] => true,
        ["toggle", "mute" | "bypass"] => true,
        ["unmute-to", "suppress" | "bypass"] => true,
        ["quit"] | ["quit", "--force"] => true,
        ["watch"] | ["refresh"] | ["retry"] | ["miccheck"] => true,
        ["shortcuts", "setup"] => true,
        ["notice", "hide", _] | ["notice", "hide", _, _] | ["notice", "show", _] => true,
        ["profile", "reset", _] => true,
        #[cfg(feature = "speakers")]
        ["speakers"]
        | ["speakers", "on" | "off"]
        | ["speakers", "strength", _]
        | ["speakers", "output", _] => true,
        _ => false,
    };
    if !valid {
        let msg = hushmic::cli_help::usage(cmd)
            .unwrap_or_else(|| format!("hushmic: invalid arguments for '{cmd}'"));
        emit_cli_and_exit(1, &msg);
    }
    if cmd == "status" {
        let json = words.len() == 2;
        let (code, out) = cli_status(json);
        if json && code != 1 {
            let _ = writeln!(std::io::stdout(), "{out}");
            if code == 2 {
                eprintln!("hushmic is not running (start hushmic first)");
            }
            std::process::exit(code);
        }
        emit_cli_and_exit(code, &out);
    }
    match Instance::is_running() {
        Ok(true) => emit_cli_and_exit(
            1,
            &format!(
                "hushmic: '{cmd}' control is unavailable on Windows. Use the window or tray menu."
            ),
        ),
        Ok(false) => emit_cli_and_exit(
            2,
            &format!(
                "hushmic is not running ('{cmd}' control is unavailable on Windows; use the window or tray menu)"
            ),
        ),
        Err(error) => emit_cli_and_exit(1, &format!("hushmic: {error}")),
    }
}

fn cli_status(json: bool) -> (i32, String) {
    match Instance::is_running() {
        Ok(true) if json => (0, "{\"running\":true}".into()),
        Ok(true) => (0, "hushmic is running (audio health not checked)".into()),
        Ok(false) if json => (2, "{\"running\":false}".into()),
        Ok(false) => (2, "hushmic is not running (start hushmic first)".into()),
        Err(error) => (1, format!("hushmic: {error}")),
    }
}

fn cli_devices(args: &[String]) -> (i32, String) {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["devices"] | ["devices", "--json"] => {
            let json = words.len() == 2;
            let cfg = Config::load();
            match devices::enumerate_microphones() {
                Ok(mics) => (
                    0,
                    config_cli::render_devices(&mics, cfg.mic.as_deref(), json),
                ),
                Err(e) => (1, format!("hushmic: {e}")),
            }
        }
        #[cfg(feature = "speakers")]
        ["devices", "outputs"] | ["devices", "outputs", "--json"] => {
            let json = words.len() == 3;
            let cfg = Config::load();
            let selected = cfg.speakers.as_ref().and_then(|s| s.output.as_deref());
            match platform::audio::speaker_devices::SpeakerDevices::enumerate() {
                Ok(devs) => {
                    if json {
                        let rows: Vec<_> = devs
                            .physical_renders
                            .iter()
                            .map(|ep| {
                                serde_json::json!({
                                    "name": ep.id.0,
                                    "description": ep.label,
                                    "selected": selected == Some(ep.id.0.as_str()),
                                })
                            })
                            .collect();
                        (
                            0,
                            serde_json::to_string_pretty(&rows).unwrap_or_else(|_| "[]".into()),
                        )
                    } else {
                        let mut out = String::new();
                        for ep in &devs.physical_renders {
                            let mark = if selected == Some(ep.id.0.as_str()) {
                                "* "
                            } else {
                                "  "
                            };
                            out.push_str(&format!("{mark}{}\t{}\n", ep.id.0, ep.label));
                        }
                        (0, out)
                    }
                }
                Err(e) => (1, format!("hushmic: {e}")),
            }
        }
        _ => (1, hushmic::cli_help::usage("devices").unwrap_or_default()),
    }
}

fn cli_config(args: &[String]) -> (i32, String) {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    if words == ["config", "path"] {
        return (0, Config::path().display().to_string());
    }
    let model_dir = platform::Paths::resolve().model_dir;
    let cfg = Config::load();
    let device = config_cli::offline_device(&cfg);
    let res = match words.as_slice() {
        ["config"] => config_cli::offline_get(&cfg, None, false, device.as_deref()),
        ["config", "--json"] => config_cli::offline_get(&cfg, None, true, device.as_deref()),
        ["config", "get", k] => config_cli::offline_get(&cfg, Some(k), false, device.as_deref()),
        ["config", "get", k, "--json"] => {
            config_cli::offline_get(&cfg, Some(k), true, device.as_deref())
        }
        ["config", "set", "--defaults", k, rest @ ..] if !rest.is_empty() => {
            config_cli::offline_set(k, &rest.join(" "), &model_dir, true)
        }
        ["config", "set", k, rest @ ..] if !rest.is_empty() && !k.starts_with("--") => {
            config_cli::offline_set(k, &rest.join(" "), &model_dir, false)
        }
        _ => Err(hushmic::cli_help::usage("config").unwrap_or_default()),
    };
    match res {
        Ok(s) => (0, s),
        Err(e) => (1, e),
    }
}

#[derive(Debug, PartialEq)]
enum Help {
    None,
    Text(String),
    Unknown(String),
}

fn help_request(args: &[String]) -> Help {
    let is_help = |a: &String| a == "--help" || a == "-h";
    let unknown =
        |w: &str| Help::Unknown(format!("hushmic: no command '{w}' (see hushmic --help)"));
    match args {
        [] => Help::None,
        [h] if is_help(h) || h == "help" => Help::Text(usage_text()),
        [h, cmd] if h == "help" => command_help(cmd).map_or_else(|| unknown(cmd), Help::Text),
        [cmd, rest @ ..] if cmd == "clean" && rest.iter().any(is_help) => {
            Help::Text(hushmic::files::cli::HELP.to_string())
        }
        [cmd, rest @ ..] if !cmd.starts_with('-') || cmd == "--window" => {
            if rest.iter().any(is_help) {
                command_help(cmd).map_or(Help::None, Help::Text)
            } else {
                Help::None
            }
        }
        _ if args.iter().any(is_help) => Help::Text(usage_text()),
        _ => Help::None,
    }
}

fn flags_problem(args: &[String], known: &[&str]) -> Option<String> {
    if let Some(a) = args.iter().find(|a| !known.contains(&a.as_str())) {
        let what = if a.starts_with('-') {
            "option"
        } else {
            "command"
        };
        return Some(format!(
            "hushmic: unknown {what} '{a}' (see hushmic --help)"
        ));
    }
    let mut modes: Vec<&str> = Vec::new();
    for a in args {
        if !modes.contains(&a.as_str()) {
            modes.push(a);
        }
    }
    (modes.len() > 1).then(|| {
        format!(
            "hushmic: {} can't be used together (one at a time)",
            modes.join(" and ")
        )
    })
}

fn window_help() -> String {
    let scenarios: Vec<&str> = hushmic::appstate::mock::Scenario::ALL
        .iter()
        .map(|s| s.word())
        .collect();
    let mut list = String::new();
    let mut line = String::from(" ");
    for w in scenarios {
        if line.len() + 1 + w.len() > 78 {
            list.push_str(&line);
            list.push('\n');
            line = String::from(" ");
        }
        line.push(' ');
        line.push_str(w);
    }
    list.push_str(&line);
    format!(
        "{}\n\nThe window alone: the running HushMic opens it, and closing it\n\
         leaves HushMic running. --mock shows a sample state instead (for\n\
         screenshots), one of:\n{list}\n",
        window::usage(),
    )
}

fn usage_text() -> String {
    let text = "usage: hushmic                 start the tray and open the window
                               (an already-running instance opens it instead)
       hushmic --tray          run the system-tray app (no window; autostart)
       hushmic --headless      run without a tray icon or window
       hushmic --enable-once   enable the mic until terminated
       hushmic --window [--page PAGE] [--mock SCENARIO] [--size WxH]
                    [--theme dark|light] [--reduced-motion]
                               the window alone (--mock shows a sample state)
       hushmic --version, -V   print the version and install paths
       hushmic --doctor        print a diagnostics report (exits 1 on problems)
       hushmic --help, -h      this text (COMMAND --help or help COMMAND: that
                               command's own help)

control:
       hushmic status [--json]      check whether the app is running

control commands currently unavailable on Windows:
       hushmic mode [STATE]         suppress|bypass|mute|off
       hushmic toggle mute|bypass
       hushmic unmute-to suppress|bypass
       hushmic quit [--force]
       hushmic watch
       hushmic refresh
       hushmic retry
       hushmic shortcuts setup
       hushmic miccheck
       hushmic notice hide APP [NAME] | show APP
       hushmic profile reset DEVICE

recordings:
       hushmic open-files FILE|FOLDER… [-r]
       hushmic clean FILE|FOLDER… [-r] [--strength gentle|medium|strong|maximum]
                    [--model quality|light] [--track N|all] [--out DIR] [--json]
                    [--quiet]

settings:
       hushmic config [--json]           every key = value
       hushmic config get KEY [--json]
       hushmic config set [--defaults] KEY VALUE
       hushmic config path
       hushmic devices [--json]          microphones usable as `mic`
  keys: mic model attn_limit output_gain_db set_default autostart tray tray_icon
        notifications inference voice_hold appearance

exit codes: 0 ok, 1 usage error or failed, 2 not running (control commands),
            3 already running (--tray, --headless, --enable-once)
"
    .to_string();
    #[cfg(feature = "speakers")]
    let text = text
        .replace(
            "       hushmic profile reset DEVICE\n",
            "       hushmic profile reset DEVICE\n       hushmic speakers [on|off]\n",
        )
        .replace(
            "       hushmic devices [--json]",
            "       hushmic devices outputs [--json]  outputs usable as `speakers.output`
       hushmic devices [--json]",
        )
        .replace(
            "        notifications inference voice_hold appearance\n",
            "        notifications inference voice_hold appearance speakers.enabled speakers.output speakers.attn_limit\n",
        );
    text
}

fn command_help(cmd: &str) -> Option<String> {
    match cmd {
        "clean" => return Some(hushmic::files::cli::HELP.to_string()),
        "open-files" => return Some(hushmic::files::cli::OPEN_FILES_HELP.to_string()),
        "--window" => return Some(window_help()),
        _ => {}
    }
    if let Some(h) = hushmic::cli_help::help(cmd) {
        return Some(h);
    }
    let text = usage_text();
    let mut lines: Vec<&str> = Vec::new();
    let mut taking = false;
    let mut keys = false;
    for line in text.lines() {
        let body = line.strip_prefix("usage: ").unwrap_or(line);
        let t = body.trim_start();
        if let Some(rest) = t.strip_prefix("hushmic ") {
            taking = rest.split([' ', ',']).next() == Some(cmd);
        } else if t.starts_with("keys:") {
            keys = cmd == "config";
            taking = false;
        } else if !body.starts_with("        ") {
            taking = false;
            keys = false;
        }
        if taking {
            lines.push(body.get(7..).unwrap_or(t));
        } else if keys {
            lines.push(body.get(2..).unwrap_or(t));
        }
    }
    if lines.is_empty() {
        return None;
    }
    let codes: Vec<&str> = text
        .lines()
        .skip_while(|l| !l.starts_with("exit codes:"))
        .collect();
    let mut out = String::from("usage:\n");
    for l in lines {
        out.push_str(&format!("  {l}\n"));
    }
    out.push('\n');
    for l in codes {
        out.push_str(l);
        out.push('\n');
    }
    Some(out)
}
